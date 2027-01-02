use super::diagnostics::record;
use super::{
    layout, paper, submitted_at_rfc3339,
    windows_buffer::{read_buffer, BufferRead},
    windows_physical_paper_dimensions, PaperInfo, PrintBackend, PrintError, PrintOptions,
    PrintResult, PrintSubmission, PrinterInfo, RawPrintOptions,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    ffi::OsStr,
    os::windows::{ffi::OsStrExt, process::CommandExt},
    path::{Path, PathBuf},
    process::Command,
    ptr,
};
use windows_sys::Win32::Graphics::Printing::{
    ClosePrinter, DocumentPropertiesW, EndDocPrinter, EndPagePrinter, EnumFormsW, EnumPrintersW,
    GetPrinterW, OpenPrinterW, StartDocPrinterW, StartPagePrinter, WritePrinter, DOC_INFO_1W,
    FORM_INFO_1W, PRINTER_ENUM_CONNECTIONS, PRINTER_ENUM_LOCAL, PRINTER_HANDLE, PRINTER_INFO_4W,
};
use windows_sys::Win32::{
    Foundation::{
        GetLastError, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_PRINTER_NAME,
        ERROR_PRINTER_NOT_FOUND,
    },
    Graphics::Gdi::{
        CreateICW, DeleteDC, GetDeviceCaps, DEVMODEW, DM_FORMNAME, DM_IN_BUFFER, DM_OUT_BUFFER,
        DM_PAPERLENGTH, DM_PAPERSIZE, DM_PAPERWIDTH, LOGPIXELSX, LOGPIXELSY, PHYSICALHEIGHT,
        PHYSICALWIDTH,
    },
};

const CREATE_NO_WINDOW: u32 = 0x08000000;

mod gdi;
mod pdfium;
pub(crate) mod watch;
mod worker;
use print_bridge_core::printing::Duplex;
use print_bridge_core::tracking::{Probe, SubmitContext};
pub use worker::run_print_worker;

#[derive(Debug, Clone, Default)]
pub struct WindowsPrintBackend {
    worker: Option<PathBuf>,
    #[cfg(test)]
    query_fixture: Option<fn(&str) -> String>,
}

impl WindowsPrintBackend {
    /// 创建仅由桌面 Agent 启动的打印后端。
    pub fn new(worker: PathBuf) -> Self {
        Self {
            worker: Some(worker),
            #[cfg(test)]
            query_fixture: None,
        }
    }

    /// 让 PowerShell 以不带 BOM 的 UTF-8 输出打印机列表，避免系统代码页损坏队列名。
    fn printer_query(&self, script: &str) -> Command {
        let script = format!(
            "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); {script}"
        );
        #[cfg(test)]
        let script = match self.query_fixture {
            Some(fixture) => fixture(&script),
            None => script,
        };
        let mut command = hidden_command("powershell");
        command.args(["-NoProfile", "-Command"]).arg(script);
        command
    }
}

/// 详情使用驱动默认配置，任务预检使用与送印相同的纸张选择逻辑。
pub(super) fn duplex_modes(
    name: &str,
    paper: Option<&PaperInfo>,
) -> PrintResult<Option<Vec<Duplex>>> {
    gdi::duplex_modes(&open_printer(name)?, paper)
}

pub(super) use gdi::check_profile;
impl PrintBackend for WindowsPrintBackend {
    /// 将不可中断的驱动调用限制在可终止的查询进程内。
    fn settings_papers(&self, name: String) -> super::QueueQuery<PrintResult<Vec<PaperInfo>>> {
        Box::pin(async move {
            type Reply = (Result<Vec<PaperInfo>, String>, Vec<serde_json::Value>);
            let (papers, events) = super::isolated_query::<Reply>("--papers-worker", &name)
                .await
                .ok_or_else(|| command_error("papers-worker", "no response".into()))?;
            super::diagnostics::append_worker_events(events);
            papers.map_err(|message| command_error("papers-worker", message))
        })
    }

    fn check_profile(&self, options: PrintOptions) -> super::QueueQuery<PrintResult<()>> {
        Box::pin(async move {
            use crate::protocol::ErrorCode;
            match super::isolated_query::<Result<(), ErrorCode>>("--profile-worker", &options).await
            {
                Some(Ok(())) => Ok(()),
                Some(Err(ErrorCode::PrinterNotFound)) => {
                    Err(PrintError::PrinterNotFound(options.printer_name))
                }
                Some(Err(ErrorCode::PaperNotFound)) => {
                    Err(PrintError::PaperNotFound(options.paper.name))
                }
                Some(Err(ErrorCode::DuplexNotSupported)) => Err(PrintError::DuplexNotSupported),
                Some(Err(ErrorCode::ColorModeNotSupported)) => {
                    Err(PrintError::ColorModeNotSupported)
                }
                _ => Err(PrintError::UnsupportedPlatform),
            }
        })
    }
    /// 在独立进程中验证驱动配置。
    fn duplex_modes(
        &self,
        name: String,
        paper: Option<PaperInfo>,
    ) -> super::QueueQuery<PrintResult<Option<Vec<Duplex>>>> {
        Box::pin(super::isolated_duplex_modes(name, paper))
    }

    /// Read spooler status without consulting print preferences.
    fn observe_queue(
        &self,
        queue: String,
    ) -> super::QueueQuery<Option<print_bridge_core::tracking::PrinterSnapshot>> {
        Box::pin(super::isolated_queue_snapshot(queue))
    }

    /// Enumerate configured queues only, without DPI or paper queries.
    fn list_queues(&self) -> super::QueueQuery<PrintResult<Vec<PrinterInfo>>> {
        let query = self.printer_query(
            "Get-CimInstance Win32_Printer | Select-Object Name,Default,PortName,DriverName | ConvertTo-Json",
        );
        Box::pin(async move {
            let output = tokio::process::Command::from(query)
                .kill_on_drop(true)
                .output()
                .await
                .map_err(|error| command_error("powershell", error.to_string()))?;
            if !output.status.success() {
                return Err(command_error(
                    "powershell",
                    "queue enumeration failed".into(),
                ));
            }
            parse_printers_json(&output.stdout)
        })
    }

    /// Read full print settings for local clients.
    fn list_printers(&self) -> PrintResult<Vec<PrinterInfo>> {
        let output = self.printer_query(
            "Get-Printer | ForEach-Object { $config = Get-PrintConfiguration -PrinterName $_.Name -ErrorAction SilentlyContinue; [PSCustomObject]@{ Name=$_.Name; Default=$_.Default; PortName=$_.PortName; Type=[string]$_.Type; DeviceType=[string]$_.DeviceType; DriverName=$_.DriverName; PrintQuality=if ($config) { $config.PrintQuality } else { $null } } } | ConvertTo-Json",
        )
        .output()
        .map_err(|error| command_error("powershell", error.to_string()))?;

        if !output.status.success() {
            return Err(command_error(
                "powershell",
                String::from_utf8_lossy(&output.stderr).trim().to_string(),
            ));
        }

        parse_printers_json(&output.stdout)
    }

    /// 读取可用纸型编号及当前驱动方向下已验证的物理毫米尺寸。
    fn list_papers(&self, printer_name: &str) -> PrintResult<Vec<PaperInfo>> {
        read_driver_papers(printer_name)
    }

    /// 将 PDF 和打印机验证一起交给受超时保护的工作进程。
    fn print_pdf(&self, path: &Path, options: &PrintOptions) -> PrintResult<PrintSubmission> {
        self.submit_pdf(
            path,
            options,
            &SubmitContext {
                attempt_id: "calibration",
                started: &|_| {},
            },
        )
    }

    fn backend_id(&self, raw: bool) -> &'static str {
        if raw {
            "windows-raw-spooler"
        } else {
            "windows-pdfium"
        }
    }
    fn observe_job(&self, queue: &str, id: &str, attempt: &str) -> Probe {
        watch::query(queue, id, attempt)
    }

    fn submit_pdf(
        &self,
        path: &Path,
        options: &PrintOptions,
        ctx: &SubmitContext<'_>,
    ) -> PrintResult<PrintSubmission> {
        let worker = self
            .worker
            .as_deref()
            .ok_or_else(|| command_error("print worker", "desktop Agent required".into()))?;
        worker::submit(worker, path, options, ctx)
    }

    /// 使用 Windows RAW spooler 把原始打印指令提交给打印机。
    fn print_raw(&self, data: &[u8], options: &RawPrintOptions) -> PrintResult<PrintSubmission> {
        self.submit_raw(
            data,
            options,
            &SubmitContext {
                attempt_id: "raw",
                started: &|_| {},
            },
        )
    }
    fn submit_raw(
        &self,
        data: &[u8],
        options: &RawPrintOptions,
        ctx: &SubmitContext<'_>,
    ) -> PrintResult<PrintSubmission> {
        let id = submit_raw_to_windows_printer(&options.printer_name, data, ctx)?;

        Ok(PrintSubmission {
            submitted_at: submitted_at_rfc3339(),
            backend: "windows-raw-spooler".to_string(),
            system_job_id: Some(id.to_string()),
            tracking_supported: true,
        })
    }
}

struct DriverForm {
    paper: PaperInfo,
    mode: Vec<u64>,
}

struct PrinterHandle(PRINTER_HANDLE);

struct Printer {
    handle: PrinterHandle,
    name: Vec<u16>,
    default_mode: Vec<u64>,
}

impl Drop for PrinterHandle {
    /// 关闭打开的驱动句柄。
    fn drop(&mut self) {
        unsafe { ClosePrinter(self.0) };
    }
}

/// 只接受枚举结果中的完整队列名，返回系统提供的原始拼写。
fn installed_name(buffer: &[u64], count: usize, requested: &str) -> PrintResult<Vec<u16>> {
    let invalid = || command_error("EnumPrintersW", "invalid printer data".into());
    let bytes = std::mem::size_of_val(buffer);
    let stride = std::mem::size_of::<PRINTER_INFO_4W>();
    if count > bytes / stride {
        return Err(invalid());
    }
    let requested_lower = requested.to_lowercase();
    // 缓冲区按 u64 对齐。只用内嵌指针计算偏移，再从缓冲区内读取 UTF-16。
    let words = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u16>(), bytes / 2) };
    for index in 0..count {
        let info = unsafe { &*buffer.as_ptr().cast::<PRINTER_INFO_4W>().add(index) };
        let offset = (info.pPrinterName as usize)
            .checked_sub(buffer.as_ptr() as usize)
            .filter(|n| *n >= count * stride && n.is_multiple_of(2))
            .ok_or_else(invalid)?;
        let tail = words.get(offset / 2..).ok_or_else(invalid)?;
        let len = tail.iter().position(|&c| c == 0).ok_or_else(invalid)?;
        let name = String::from_utf16(&tail[..len]).map_err(|_| invalid())?;
        if len > 0 && name.to_lowercase() == requested_lower {
            return Ok(tail[..=len].to_vec());
        }
    }
    Err(PrintError::PrinterNotFound(requested.to_owned()))
}

/// OpenPrinterW 也接受服务器路径，只允许打开本机已安装或已连接的队列。
fn open_installed_printer(printer_name: &str) -> PrintResult<(PrinterHandle, Vec<u16>)> {
    let (buffer, count) = read_buffer("EnumPrintersW", |buffer| {
        let mut needed = 0;
        let mut count = 0;
        let output = if buffer.is_empty() {
            ptr::null_mut()
        } else {
            buffer.as_mut_ptr().cast()
        };
        let ok = unsafe {
            EnumPrintersW(
                PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS,
                ptr::null(),
                4,
                output,
                std::mem::size_of_val(buffer) as u32,
                &mut needed,
                &mut count,
            )
        };
        buffer_read_result(ok, needed, count)
    })?;
    let name = installed_name(&buffer, count, printer_name)?;
    let mut printer = PRINTER_HANDLE {
        Value: ptr::null_mut(),
    };
    if unsafe { OpenPrinterW(name.as_ptr(), &mut printer, ptr::null()) } == 0 {
        let code = unsafe { GetLastError() };
        if matches!(code, ERROR_INVALID_PRINTER_NAME | ERROR_PRINTER_NOT_FOUND) {
            return Err(PrintError::PrinterNotFound(printer_name.to_owned()));
        }
        return Err(command_error(
            "OpenPrinterW",
            std::io::Error::from_raw_os_error(code as i32).to_string(),
        ));
    }
    Ok((PrinterHandle(printer), name))
}

/// 打开队列并读取驱动默认设置。
fn open_printer(printer_name: &str) -> PrintResult<Printer> {
    let (handle, name) = open_installed_printer(printer_name)?;
    let default_mode = read_default_devmode(|output, flags| unsafe {
        DocumentPropertiesW(
            ptr::null_mut(),
            handle.0,
            name.as_ptr(),
            output,
            ptr::null(),
            flags,
        )
    })?;
    Ok(Printer {
        handle,
        name,
        default_mode,
    })
}

/// 枚举已验证的表单并生成桌面选择器使用的唯一 ID。
fn read_driver_papers(printer_name: &str) -> PrintResult<Vec<PaperInfo>> {
    let operation = uuid::Uuid::now_v7().to_string();
    record(&operation, printer_name, "enumeration_started", json!({}));
    let result = open_printer(printer_name).and_then(|printer| {
        read_validated_papers(
            &printer,
            None,
            &mut |stage, details| {
                record(&operation, printer_name, stage, details);
                Ok(())
            },
            |form| form.paper,
        )
        .map(|mut papers| {
            paper::assign_form_ids(&mut papers);
            papers
        })
    });
    match &result {
        Ok(papers) => record(
            &operation,
            printer_name,
            "enumeration_completed",
            json!({"papers": papers, "count": papers.len()}),
        ),
        Err(error) => record(
            &operation,
            printer_name,
            "enumeration_failed",
            json!({"error": error.to_string()}),
        ),
    }
    result
}

/// 枚举时只返回公开字段，提交时为尺寸匹配的候选保留驱动验证过的完整配置。
fn read_validated_papers<T>(
    settings: &Printer,
    request: Option<&PaperInfo>,
    trace: &mut dyn FnMut(&str, serde_json::Value) -> PrintResult<()>,
    collect: impl Fn(DriverForm) -> T,
) -> PrintResult<Vec<T>> {
    let printer = settings.handle.0;
    let name = &settings.name;
    trace("default_devmode", devmode_summary(&settings.default_mode))?;
    let (forms, count) = read_buffer("EnumFormsW", |buffer| {
        let mut needed = 0;
        let mut count = 0;
        let output = if buffer.is_empty() {
            ptr::null_mut()
        } else {
            buffer.as_mut_ptr().cast()
        };
        let ok = unsafe {
            EnumFormsW(
                printer,
                1,
                output,
                (buffer.len() * 8) as u32,
                &mut needed,
                &mut count,
            )
        };
        buffer_read_result(ok, needed, count)
    })?;
    if count > forms.len() * 8 / std::mem::size_of::<FORM_INFO_1W>() {
        return Err(command_error("EnumFormsW", "invalid form count".into()));
    }
    trace("forms_enumerated", json!({"count": count}))?;
    let mut papers = Vec::new();
    for index in 0..count {
        let form = unsafe { &*forms.as_ptr().cast::<FORM_INFO_1W>().add(index) };
        let form_width = f64::from(form.Size.cx) / 1000.0;
        let form_height = f64::from(form.Size.cy) / 1000.0;
        let mut paper = PaperInfo {
            id: String::new(),
            name: String::new(),
            width_mm: form_width,
            height_mm: form_height,
        };
        if request.is_some_and(|p| paper::candidate(p, &paper).is_none()) {
            continue;
        }
        trace(
            "form_read",
            json!({"index":index,"width_mm":form_width,"height_mm":form_height}),
        )?;
        if form.Size.cx <= 0 || form.Size.cy <= 0 || form.pName.is_null() {
            trace(
                "form_rejected",
                json!({"index": index, "reason": "invalid_dimensions_or_missing_name"}),
            )?;
            continue;
        }
        let start = form.pName as usize;
        let base = forms.as_ptr() as usize;
        let end = base + forms.len() * 8;
        if start < base || start >= end || !start.is_multiple_of(2) {
            return Err(command_error("EnumFormsW", "invalid form name".into()));
        }
        let raw_name =
            unsafe { std::slice::from_raw_parts(form.pName, ((end - start) / 2).min(32)) };
        let Some(length) = raw_name.iter().position(|value| *value == 0) else {
            trace(
                "form_rejected",
                json!({"index": index, "reason": "name_exceeds_devmode_capacity", "name_prefix": String::from_utf16_lossy(raw_name)}),
            )?;
            continue;
        };
        paper.name = String::from_utf16_lossy(&raw_name[..length]);
        trace("form_name", json!({"index":index,"name":paper.name}))?;
        let mut candidate = settings.default_mode.clone();
        let mode = unsafe { &mut *candidate.as_mut_ptr().cast::<DEVMODEW>() };
        mode.dmFormName.fill(0);
        mode.dmFormName[..length].copy_from_slice(&raw_name[..length]);
        mode.dmFields &= !(DM_PAPERSIZE | DM_PAPERWIDTH | DM_PAPERLENGTH);
        mode.dmFields |= DM_FORMNAME;
        let status = validate_devmode(printer, name, &mut candidate);
        if status != 1 {
            let error = last_os_error();
            trace(
                "form_rejected",
                json!({"index": index, "reason": "form_name_validation_failed", "return_code": status, "last_os_error": error}),
            )?;
            continue;
        }
        trace(
            "form_name_resolved",
            json!({"index": index, "devmode": devmode_summary(&candidate)}),
        )?;
        let validated = unsafe { &*candidate.as_ptr().cast::<DEVMODEW>() };
        let fields = unsafe { validated.Anonymous1.Anonymous1 };
        let kind = fields.dmPaperSize;
        let dimensions = DM_PAPERWIDTH | DM_PAPERLENGTH;
        let explicit = (validated.dmFields & dimensions == dimensions)
            .then_some((fields.dmPaperWidth, fields.dmPaperLength));
        if !paper::valid_kind(kind, explicit, &paper) {
            trace(
                "form_rejected",
                json!({"index":index,"kind":kind,"reason":"invalid_paper_kind"}),
            )?;
            continue;
        }
        let (width_mm, height_mm) = match physical_paper_size(name, &candidate) {
            Ok(size) => size,
            Err(error) => {
                trace(
                    "form_rejected",
                    json!({"index": index, "kind": kind, "reason": "physical_size_unavailable", "error": error.to_string()}),
                )?;
                continue;
            }
        };
        trace(
            "physical_size",
            json!({"index": index, "kind": kind, "width_mm": width_mm, "height_mm": height_mm}),
        )?;
        let Some((width_mm, height_mm)) =
            windows_physical_paper_dimensions(form_width, form_height, width_mm, height_mm)
        else {
            trace(
                "form_rejected",
                json!({"index": index, "kind": kind, "reason": "physical_size_mismatch", "form_width_mm": form_width, "form_height_mm": form_height, "physical_width_mm": width_mm, "physical_height_mm": height_mm}),
            )?;
            continue;
        };
        paper.id = kind.to_string();
        paper.width_mm = width_mm;
        paper.height_mm = height_mm;
        trace("form_accepted", json!({"index":index,"paper":paper}))?;
        papers.push(collect(DriverForm {
            paper,
            mode: candidate,
        }));
    }
    Ok(papers)
}

/// 仅提取公开选纸字段，不导出驱动私有字节或指针。
fn devmode_summary(mode: &[u64]) -> serde_json::Value {
    let mode = unsafe { &*mode.as_ptr().cast::<DEVMODEW>() };
    let paper = unsafe { mode.Anonymous1.Anonymous1 };
    let length = mode
        .dmFormName
        .iter()
        .position(|value| *value == 0)
        .unwrap_or(mode.dmFormName.len());
    json!({"fields": mode.dmFields, "paper_kind": paper.dmPaperSize,
        "paper_width_tenth_mm": paper.dmPaperWidth, "paper_length_tenth_mm": paper.dmPaperLength,
        "orientation": paper.dmOrientation, "form_name": String::from_utf16_lossy(&mode.dmFormName[..length]),
        "driver_version": mode.dmDriverVersion, "driver_extra_bytes": mode.dmDriverExtra})
}

/// 读取 Windows 版本、打印机驱动关联及驱动版本，不包含用户身份或凭据。
pub(super) fn diagnostic_environment() -> PrintResult<serde_json::Value> {
    let output = hidden_command("powershell").args([
        "-NoProfile", "-Command",
        "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[System.Text.Encoding]::UTF8; [PSCustomObject]@{ OS=(Get-CimInstance Win32_OperatingSystem | Select-Object Caption,Version,BuildNumber); Printers=@(Get-Printer | Select-Object Name,DriverName); Drivers=@(Get-PrinterDriver | ForEach-Object { [PSCustomObject]@{ Name=$_.Name; Manufacturer=$_.Manufacturer; MajorVersion=$_.MajorVersion; FileVersion=if ($_.DriverPath -and (Test-Path -LiteralPath $_.DriverPath)) { [System.Diagnostics.FileVersionInfo]::GetVersionInfo($_.DriverPath).FileVersion } else { $null } } }) } | ConvertTo-Json -Depth 4",
    ]).output().map_err(|error| command_error("powershell diagnostics", error.to_string()))?;
    if !output.status.success() {
        return Err(command_error(
            "powershell diagnostics",
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    serde_json::from_slice(&output.stdout)
        .map_err(|error| command_error("powershell diagnostics JSON", error.to_string()))
}

/// 把带容量 Win32 查询的返回值转换为重试或失败结果。
fn buffer_read_result(ok: i32, needed: u32, count: u32) -> BufferRead {
    if ok != 0 {
        BufferRead::Complete(count as usize)
    } else if unsafe { GetLastError() } == ERROR_INSUFFICIENT_BUFFER {
        BufferRead::Resize(needed as usize)
    } else {
        BufferRead::Failed(last_os_error())
    }
}

/// 按信息级别读取包含驱动内嵌指针的完整缓冲区。
fn printer_info(printer: PRINTER_HANDLE, level: u32) -> PrintResult<Vec<u64>> {
    read_buffer("GetPrinterW", |buffer| {
        let mut needed = 0;
        let output = if buffer.is_empty() {
            ptr::null_mut()
        } else {
            buffer.as_mut_ptr().cast()
        };
        let ok = unsafe {
            GetPrinterW(
                printer,
                level,
                output,
                (buffer.len() * 8) as u32,
                &mut needed,
            )
        };
        buffer_read_result(ok, needed, 1)
    })
    .map(|(buffer, _)| buffer)
}

/// 查询默认配置所需字节数并让驱动填充，保留后续合并私有数据的容量。
fn read_default_devmode(mut query: impl FnMut(*mut DEVMODEW, u32) -> i32) -> PrintResult<Vec<u64>> {
    // dmSize 和 dmDriverExtra 都是 WORD，后续 DocumentPropertiesW 不接收缓冲区长度。
    const MAX_BYTES: usize = 2 * u16::MAX as usize;
    let required = query(ptr::null_mut(), 0);
    if required <= 0 {
        return Err(command_error("DocumentPropertiesW", last_os_error()));
    }
    let minimum = std::mem::size_of::<DEVMODEW>();
    if !(minimum..=MAX_BYTES).contains(&(required as usize)) {
        return Err(command_error(
            "DocumentPropertiesW",
            "invalid DEVMODE size".into(),
        ));
    }
    let mut mode = vec![0u64; MAX_BYTES.div_ceil(8)];
    let output = mode.as_mut_ptr().cast::<DEVMODEW>();
    if query(output, DM_OUT_BUFFER) != 1 {
        return Err(command_error("DocumentPropertiesW", last_os_error()));
    }
    if usize::from(unsafe { (*output).dmSize }) < minimum {
        return Err(command_error(
            "DocumentPropertiesW",
            "incomplete DEVMODE".into(),
        ));
    }
    Ok(mode)
}

/// 在内存中让驱动验证完整 DEVMODE，不保存到打印机默认设置。
fn validate_devmode(printer: PRINTER_HANDLE, name: &[u16], mode: &mut [u64]) -> i32 {
    let pointer = mode.as_mut_ptr().cast::<DEVMODEW>();
    unsafe {
        DocumentPropertiesW(
            ptr::null_mut(),
            printer,
            name.as_ptr(),
            pointer,
            pointer,
            DM_IN_BUFFER | DM_OUT_BUFFER,
        )
    }
}

/// 读取等效打印配置的物理页面毫米尺寸，不创建打印任务。
fn physical_paper_size(name: &[u16], mode: &[u64]) -> PrintResult<(f64, f64)> {
    let dc = unsafe {
        CreateICW(
            ptr::null(),
            name.as_ptr(),
            ptr::null(),
            mode.as_ptr().cast(),
        )
    };
    if dc.is_null() {
        return Err(command_error("CreateICW", last_os_error()));
    }
    let width = unsafe { GetDeviceCaps(dc, PHYSICALWIDTH as i32) };
    let height = unsafe { GetDeviceCaps(dc, PHYSICALHEIGHT as i32) };
    let dpi_x = unsafe { GetDeviceCaps(dc, LOGPIXELSX as i32) };
    let dpi_y = unsafe { GetDeviceCaps(dc, LOGPIXELSY as i32) };
    unsafe { DeleteDC(dc) };
    if width <= 0 || height <= 0 || dpi_x <= 0 || dpi_y <= 0 {
        return Err(command_error("GetDeviceCaps", format!("invalid physical page: width={width}, height={height}, dpi_x={dpi_x}, dpi_y={dpi_y}")));
    }
    Ok((
        f64::from(width) * 25.4 / f64::from(dpi_x),
        f64::from(height) * 25.4 / f64::from(dpi_y),
    ))
}

/// 向 Windows 队列写入未经渲染的原始指令。
fn submit_raw_to_windows_printer(
    printer_name: &str,
    data: &[u8],
    ctx: &SubmitContext<'_>,
) -> PrintResult<u32> {
    use windows_sys::Win32::Graphics::Printing::AbortPrinter;
    let size = u32::try_from(data.len())
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(|| command_error("WritePrinter", "invalid RAW length".into()))?;
    let (handle, _) = open_installed_printer(printer_name)?;
    let printer = handle.0;
    let document_name_w = wide_null(&format!("PrintBridge {}", ctx.attempt_id));
    let data_type_w = wide_null("RAW");

    unsafe {
        let doc_info = DOC_INFO_1W {
            pDocName: document_name_w.as_ptr() as *mut _,
            pOutputFile: ptr::null_mut(),
            pDatatype: data_type_w.as_ptr() as *mut _,
        };

        let id = StartDocPrinterW(printer, 1, &doc_info as *const _ as *mut _);
        if id == 0 {
            return Err(command_error("StartDocPrinterW", last_os_error()));
        }
        (ctx.started)(id.to_string());
        let mut written = 0;
        let page = StartPagePrinter(printer) != 0;
        let wrote = page && WritePrinter(printer, data.as_ptr().cast(), size, &mut written) != 0;
        let ended = wrote && written == size && EndPagePrinter(printer) != 0;
        let done = ended && EndDocPrinter(printer) != 0;
        if let Err(err) = super::spool::raw_receipt(id, size, page, wrote, written, ended, done) {
            AbortPrinter(printer);
            return Err(err);
        }
        Ok(id)
    }
}

/// 构造 Win32 使用的零结尾 UTF-16 名称。
fn wide_null(value: &str) -> Vec<u16> {
    OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// 格式化最近一次 Windows 调用的错误。
fn last_os_error() -> String {
    std::io::Error::last_os_error().to_string()
}

/// PowerShell 的 ConvertTo-Json 可能返回单个对象或数组。
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum PrinterJson {
    One(PowerShellPrinter),
    Many(Vec<PowerShellPrinter>),
}

/// PowerShell 返回的原始打印机结构。
#[derive(Debug, Deserialize)]
struct PowerShellPrinter {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Default", default)]
    default: Option<bool>,
    #[serde(rename = "PortName", default)]
    port_name: Option<String>,
    #[serde(rename = "Type", default)]
    printer_type: Option<String>,
    #[serde(rename = "DeviceType", default)]
    device_type: Option<String>,
    #[serde(rename = "DriverName", default)]
    driver_name: Option<String>,
    #[serde(rename = "PrintQuality", default)]
    print_quality: Option<serde_json::Value>,
}

/// 把 PowerShell 打印机 JSON 解析为平台无关的打印机摘要。
fn parse_printers_json(stdout: &[u8]) -> PrintResult<Vec<PrinterInfo>> {
    let value = std::str::from_utf8(stdout).map_err(|error| {
        command_error("powershell", format!("invalid printer list UTF-8: {error}"))
    })?;
    if value.trim().is_empty() {
        return Ok(Vec::new());
    }

    let printers = serde_json::from_str::<PrinterJson>(value).map_err(|error| {
        command_error(
            "powershell",
            format!("failed to parse printer json: {error}"),
        )
    })?;

    Ok(match printers {
        PrinterJson::One(printer) => vec![printer.into()],
        PrinterJson::Many(printers) => printers.into_iter().map(Into::into).collect(),
    })
}

impl From<PowerShellPrinter> for PrinterInfo {
    /// 把 PowerShell 字段名转换为共享打印机类型。
    fn from(value: PowerShellPrinter) -> Self {
        let dpi = value
            .print_quality
            .as_ref()
            .and_then(parse_print_quality_dpi);
        let port = value.port_name.clone();
        let (is_local, is_network, is_virtual) = classify_windows_printer(
            value.name.as_str(),
            value.printer_type.as_deref(),
            value.device_type.as_deref(),
            value.driver_name.as_deref(),
            port.as_deref(),
        );

        Self {
            name: value.name,
            is_default: value.default.unwrap_or(false),
            dpi,
            port,
            is_local,
            is_network,
            is_virtual,
        }
    }
}

/// 从驱动打印质量字段提取分辨率。
fn parse_print_quality_dpi(value: &serde_json::Value) -> Option<u32> {
    match value {
        serde_json::Value::Number(number) => {
            number.as_u64().and_then(|value| value.try_into().ok())
        }
        serde_json::Value::String(value) => parse_dpi_text(value),
        _ => None,
    }
}

/// 解析驱动返回的 DPI 文本。
fn parse_dpi_text(value: &str) -> Option<u32> {
    let lower = value.to_ascii_lowercase();
    let dpi_index = lower.find("dpi").unwrap_or(lower.len());
    lower[..dpi_index]
        .split(|character: char| !character.is_ascii_digit())
        .filter_map(|part| part.parse::<u32>().ok())
        .max()
}

/// 根据端口和驱动信息判断打印机类型。
fn classify_windows_printer(
    name: &str,
    printer_type: Option<&str>,
    device_type: Option<&str>,
    driver_name: Option<&str>,
    port: Option<&str>,
) -> (Option<bool>, Option<bool>, Option<bool>) {
    let text = [Some(name), printer_type, device_type, driver_name, port]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let port = port.unwrap_or_default().to_ascii_lowercase();

    let is_virtual = text.contains("pdf")
        || text.contains("xps")
        || text.contains("onenote")
        || text.contains("fax")
        || text.contains("document writer");
    let is_network = port.starts_with("\\\\")
        || port.starts_with("ip_")
        || port.starts_with("tcp")
        || port.starts_with("http")
        || port.starts_with("wsd")
        || text.contains("connection")
        || text.contains("network");
    let is_local = port.starts_with("usb")
        || port.starts_with("lpt")
        || port.starts_with("com")
        || text.contains("local");

    if is_virtual {
        (Some(false), Some(false), Some(true))
    } else if is_network {
        (Some(false), Some(true), Some(false))
    } else if is_local {
        (Some(true), Some(false), Some(false))
    } else {
        (None, None, None)
    }
}

/// 创建不打开独立控制台窗口的 Windows 子进程。
fn hidden_command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    command.creation_flags(CREATE_NO_WINDOW);
    command
}

/// 为失败的平台命令构造 PrintError。
fn command_error(command: &str, message: String) -> PrintError {
    PrintError::CommandFailed {
        command: command.to_string(),
        message,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        installed_name, parse_printers_json, read_default_devmode, wide_null, PrintBackend,
        PrintError, WindowsPrintBackend, DEVMODEW, DM_OUT_BUFFER, PRINTER_INFO_4W,
    };

    #[test]
    fn only_installed_local_and_connected_queues_can_be_opened() {
        let mut buffer = [0u64; 32];
        let base = buffer.as_mut_ptr().cast::<u8>();
        let mut next = 2 * std::mem::size_of::<PRINTER_INFO_4W>();
        for (index, name) in ["标签机 A", r"\\server\Queue"].iter().enumerate() {
            let wide = wide_null(name);
            unsafe {
                let target = base.add(next).cast::<u16>();
                std::ptr::copy_nonoverlapping(wide.as_ptr(), target, wide.len());
                (*base.cast::<PRINTER_INFO_4W>().add(index)).pPrinterName = target;
            }
            next += wide.len() * 2;
        }
        assert_eq!(
            installed_name(&buffer, 2, "标签机 a").unwrap(),
            wide_null("标签机 A")
        );
        assert_eq!(
            installed_name(&buffer, 2, r"\\SERVER\queue").unwrap(),
            wide_null(r"\\server\Queue")
        );
        for name in [
            "",
            "标签机",
            "标签机 A\0x",
            r"\\server",
            r"\\other\Queue",
            "标签机 A, Job 1",
        ] {
            assert!(
                matches!(installed_name(&buffer, 2, name), Err(PrintError::PrinterNotFound(n)) if n == name)
            );
        }
        assert!(matches!(
            installed_name(&[], 0, "A"),
            Err(PrintError::PrinterNotFound(_))
        ));
    }

    #[test]
    fn malformed_printer_records_fail_before_opening_a_queue() {
        let mut buffer = [u64::MAX; 8];
        let base = buffer.as_mut_ptr().cast::<u8>();
        for offset in [0, 33, 62, 64, 66] {
            unsafe {
                (*base.cast::<PRINTER_INFO_4W>()).pPrinterName = base.wrapping_add(offset).cast()
            };
            assert!(matches!(
                installed_name(&buffer, 1, "A"),
                Err(PrintError::CommandFailed { .. })
            ));
        }
        assert!(matches!(
            installed_name(&buffer, usize::MAX, "A"),
            Err(PrintError::CommandFailed { .. })
        ));
    }

    #[test]
    fn default_mode_queries_size_then_reads_driver_private_data() {
        let size = std::mem::size_of::<DEVMODEW>();
        let mut calls = Vec::new();
        let mode = read_default_devmode(|output, flags| {
            calls.push((output.is_null(), flags));
            if output.is_null() {
                return size as i32 + 1;
            }
            unsafe {
                (*output).dmSize = size as u16;
                (*output).dmDriverExtra = 1;
                *output.cast::<u8>().add(size) = 42;
            }
            1
        })
        .unwrap();
        assert_eq!(calls, [(true, 0), (false, DM_OUT_BUFFER)]);
        assert_eq!(unsafe { *mode.as_ptr().cast::<u8>().add(size) }, 42);
        assert!(mode.len() * 8 >= 2 * usize::from(u16::MAX));
        for required in [-1, 0, size as i32 - 1, 2 * i32::from(u16::MAX) + 1] {
            assert!(read_default_devmode(|out, _| {
                assert!(out.is_null());
                required
            })
            .is_err());
        }
        for status in [-1, 1] {
            assert!(read_default_devmode(|out, _| if out.is_null() {
                size as i32
            } else {
                status
            })
            .is_err());
        }
    }

    #[tokio::test]
    async fn settings_only_query_queue_names_and_default_flags() {
        let backend = WindowsPrintBackend {
            query_fixture: Some(|script| {
                assert!(!script.contains("Get-PrintConfiguration"));
                format!("function Get-CimInstance {{ [PSCustomObject]@{{ Name='标签机'; Default=$true }} }}; {script}")
            }),
            ..Default::default()
        };
        let printers = backend.settings_printers().await.unwrap();
        assert_eq!(printers[0].name, "标签机");
        assert!(printers[0].is_default);
    }

    #[test]
    fn list_printers_preserves_chinese_names_without_driver_settings() {
        const PRINTER: &str = r#"
                [Console]::OutputEncoding = [Text.Encoding]::ASCII
                function Get-Printer {
                    [PSCustomObject]@{ Name='芯烨 XP-420B'; Type='Local' }
                }
                function Get-PrintConfiguration {
                    [CmdletBinding()] param([string] $PrinterName)
                    Write-Error 'No driver settings'
                }
        "#;
        let backend = WindowsPrintBackend {
            query_fixture: Some(|script| format!("{PRINTER}{script}")),
            ..Default::default()
        };
        let printers = backend.list_printers().unwrap();
        assert_eq!(printers.len(), 1);
        assert_eq!(printers[0].name, "芯烨 XP-420B");
        assert_eq!(printers[0].dpi, None);
    }

    #[test]
    fn list_printers_stops_when_encoding_setup_fails() {
        let backend = WindowsPrintBackend {
            query_fixture: Some(|script| {
                let (setup, _) = script.split_once("[Console]::OutputEncoding").unwrap();
                format!("{setup}Write-Error 'encoding failed'; exit 0")
            }),
            ..Default::default()
        };
        let error = backend.list_printers().unwrap_err();
        assert!(
            matches!(error, PrintError::CommandFailed { message, .. } if message.contains("encoding failed"))
        );
    }

    #[test]
    fn parse_printers_json_rejects_gbk_instead_of_corrupting_names() {
        let gbk = b"{\"Name\":\"\xd0\xbe\xec\xc7 XP-420B\"}";
        assert!(parse_printers_json(gbk).is_err());
    }

    #[test]
    fn parse_printers_json_accepts_null_default_flag() {
        let printers = parse_printers_json(
            br#"[{"Name":"Printer A","Default":null,"PortName":"USB001","Type":"Local","DeviceType":"Print","DriverName":"Driver"}]"#,
        )
        .unwrap();

        assert_eq!(printers.len(), 1);
        assert!(!printers[0].is_default);
        assert_eq!(printers[0].name, "Printer A");
    }
}
