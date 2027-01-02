use super::{
    command_error, devmode_summary, last_os_error,
    layout::{Device, Layout},
    open_printer, paper,
    pdfium::{Document, Page},
    physical_paper_size, printer_info, read_validated_papers, validate_devmode, wide_null,
    DriverForm, PrintError, PrintOptions, PrintResult, Printer, PRINTER_HANDLE,
};
use crate::printing::{paper_name, transport::Event};
use print_bridge_core::printing::{ColorMode, Duplex, RenderMode};
use serde_json::{json, Value};
use std::ptr;
use windows_sys::Win32::{
    Graphics::Gdi::{
        CreateDCW, DeleteDC, GetDeviceCaps, StretchDIBits, BITMAPINFO, BITMAPINFOHEADER, BI_RGB,
        DEVMODEW, DIB_RGB_COLORS, DMCOLLATE_TRUE, DMCOLOR_COLOR, DMCOLOR_MONOCHROME,
        DMDUP_HORIZONTAL, DMDUP_SIMPLEX, DMDUP_VERTICAL, DM_COLLATE, DM_COLOR, DM_COPIES,
        DM_DUPLEX, DM_ORIENTATION, DM_SCALE, HDC, HORZRES, LOGPIXELSX, LOGPIXELSY, PHYSICALHEIGHT,
        PHYSICALOFFSETX, PHYSICALOFFSETY, PHYSICALWIDTH, SRCCOPY, VERTRES,
    },
    Graphics::Printing::PRINTER_INFO_5W,
    Storage::Xps::{
        AbortDoc, DeviceCapabilitiesW, EndDoc, EndPage, StartDocW, StartPage, DC_COLORDEVICE,
        DC_COPIES, DC_DUPLEX, DOCINFOW, PRINTER_DEVICE_CAPABILITIES,
    },
};

type Report<'a> = dyn FnMut(&str, Value) -> PrintResult<()> + 'a;

struct Dc(HDC);
impl Drop for Dc {
    /// 释放设备上下文。
    fn drop(&mut self) {
        unsafe { DeleteDC(self.0) };
    }
}

impl Dc {
    /// 读取创建后实际生效的物理尺寸、硬边距和分辨率。
    fn device(&self) -> Device {
        let cap = |id: u32| unsafe { GetDeviceCaps(self.0, id as i32) };
        Device {
            physical: [cap(PHYSICALWIDTH), cap(PHYSICALHEIGHT)],
            printable: [cap(HORZRES), cap(VERTRES)],
            offset: [cap(PHYSICALOFFSETX), cap(PHYSICALOFFSETY)],
            dpi: [cap(LOGPIXELSX), cap(LOGPIXELSY)],
        }
    }
}

struct Job<'a> {
    dc: &'a Dc,
    active: bool,
}

impl Drop for Job<'_> {
    /// 异常退出时尝试撤销尚未结束的作业。
    fn drop(&mut self) {
        if self.active {
            unsafe { AbortDoc(self.dc.0) };
        }
    }
}

/// 将 GDI 的非正返回值转换为带阶段的打印错误。
fn check(result: i32, stage: &str) -> PrintResult<()> {
    if result <= 0 {
        Err(command_error(stage, last_os_error()))
    } else {
        Ok(())
    }
}

/// 用已验证的打印机端口向驱动查询设备能力。
fn device_capability(
    printer: PRINTER_HANDLE,
    name: &[u16],
    capability: PRINTER_DEVICE_CAPABILITIES,
    mode: *const DEVMODEW,
) -> PrintResult<i32> {
    let info = printer_info(printer, 5)?;
    let bytes = std::mem::size_of_val(info.as_slice());
    if bytes < std::mem::size_of::<PRINTER_INFO_5W>() {
        return Err(command_error(
            "GetPrinterW",
            "incomplete printer port data".into(),
        ));
    }
    let port = unsafe { (*info.as_ptr().cast::<PRINTER_INFO_5W>()).pPortName };
    let start = port as usize;
    let base = info.as_ptr() as usize;
    let end = base + bytes;
    if start < base
        || start >= end
        || !start.is_multiple_of(2)
        || !unsafe { std::slice::from_raw_parts(port, (end - start) / 2) }.contains(&0)
    {
        return Err(command_error("GetPrinterW", "invalid printer port".into()));
    }
    Ok(unsafe { DeviceCapabilitiesW(name.as_ptr(), port, capability, ptr::null_mut(), mode) })
}

/// 纯黑白设备可能没有可写的 dmColor，此时只接受已确认的黑白输出。
fn driver_color(
    mode: ColorMode,
    fields: u32,
    capability: impl Fn() -> PrintResult<i32>,
) -> PrintResult<Option<i16>> {
    match mode {
        ColorMode::Default => Ok(None),
        ColorMode::Monochrome if fields & DM_COLOR != 0 => Ok(Some(DMCOLOR_MONOCHROME)),
        ColorMode::Monochrome if capability()? == 0 => Ok(None),
        ColorMode::Color if fields & DM_COLOR != 0 && capability()? == 1 => Ok(Some(DMCOLOR_COLOR)),
        _ => Err(PrintError::ColorModeNotSupported),
    }
}

/// 驱动重新生成 DEVMODE 后必须保留显式指定的色彩值及有效标记。
fn verify_color(requested: Option<i16>, actual: &DEVMODEW) -> PrintResult<()> {
    if requested.is_some_and(|value| actual.dmFields & DM_COLOR == 0 || actual.dmColor != value) {
        return Err(PrintError::ColorModeNotSupported);
    }
    Ok(())
}

/// 详情查询和实际送印使用相同的驱动翻转值。
fn driver_duplex(duplex: Duplex) -> Option<i16> {
    match duplex {
        Duplex::Default => None,
        Duplex::Simplex => Some(DMDUP_SIMPLEX),
        Duplex::LongEdge => Some(DMDUP_VERTICAL),
        Duplex::ShortEdge => Some(DMDUP_HORIZONTAL),
    }
}

/// DC_DUPLEX 只说明是否有双面能力，具体翻转方式需要驱动逐一确认。
pub(super) fn duplex_modes(
    printer: &Printer,
    paper: Option<&super::PaperInfo>,
) -> PrintResult<Option<Vec<Duplex>>> {
    let handle = printer.handle.0;
    let capability = device_capability(handle, &printer.name, DC_DUPLEX, ptr::null())?;
    if let (1, Some(paper)) = (capability, paper) {
        let mut report = |_: &str, _: Value| Ok(());
        let forms = matching_forms(printer, paper, &mut report)?;
        if forms.is_empty() {
            return Err(PrintError::PaperNotFound(paper.name.clone()));
        }
        let mut modes = Vec::new();
        for duplex in [Duplex::LongEdge, Duplex::ShortEdge] {
            let options = PrintOptions {
                profile: None,
                printer_name: String::new(),
                paper: paper.clone(),
                alignment_test: false,
                render_mode: RenderMode::default(),
                copies: 1,
                duplex,
                color_mode: ColorMode::Default,
            };
            // configure 只校验设备上下文，不调用 StartDocW。一个方向失败仍需验证另一个。
            if forms.iter().any(|(direction, form)| {
                configure(printer, form, false, *direction, &options, &mut report).is_ok()
            }) {
                modes.push(duplex);
            }
        }
        return Ok(Some(modes));
    }
    Ok(probe_duplex_modes(
        capability,
        &printer.default_mode,
        |mode| validate_devmode(handle, &printer.name, mode),
    ))
}

/// 每次从完整默认配置开始，避免驱动对前一次探测的修改影响下一次。
fn probe_duplex_modes(
    capability: i32,
    default: &[u64],
    mut validate: impl FnMut(&mut [u64]) -> i32,
) -> Option<Vec<Duplex>> {
    if capability == 0 {
        return Some(vec![]);
    }
    if capability != 1 || std::mem::size_of_val(default) < std::mem::size_of::<DEVMODEW>() {
        return None;
    }
    let mut modes = Vec::new();
    let mut failed = false;
    for edge in [Duplex::LongEdge, Duplex::ShortEdge] {
        let mut mode = default.to_vec();
        let fields = unsafe { &mut *mode.as_mut_ptr().cast::<DEVMODEW>() };
        if fields.dmFields & DM_DUPLEX == 0 {
            return None;
        }
        let requested = driver_duplex(edge)?;
        fields.dmDuplex = requested;
        if validate(&mut mode) != 1 {
            failed = true;
            continue;
        }
        let actual = unsafe { &*mode.as_ptr().cast::<DEVMODEW>() };
        if actual.dmFields & DM_DUPLEX != 0 && actual.dmDuplex == requested {
            modes.push(edge);
        }
    }
    (!failed || !modes.is_empty()).then_some(modes)
}

/// 以驱动验证过的表单为起点，仅在宽高交换命中时翻转驱动方向。
fn configure(
    settings: &Printer,
    form: &DriverForm,
    multi_page: bool,
    direction: paper::Match,
    options: &PrintOptions,
    report: &mut Report<'_>,
) -> PrintResult<(Dc, Device, u16, bool)> {
    let printer = settings.handle.0;
    let name = &settings.name;
    let original = unsafe { &*form.mode.as_ptr().cast::<DEVMODEW>() };
    let current = unsafe { original.Anonymous1.Anonymous1.dmOrientation };
    let orientation = paper::orientation(current, direction)
        .ok_or_else(|| PrintError::PaperNotFound("driver did not report an orientation".into()))?;
    let driver_copies = original.dmFields & DM_COPIES != 0;
    let can_collate = original.dmFields & DM_COLLATE != 0;
    let copies = if driver_copies && (!multi_page || can_collate) {
        i16::try_from(options.copies).unwrap_or(1)
    } else {
        1
    };
    let mut mode = form.mode.clone();
    let color = driver_color(options.color_mode, original.dmFields, || {
        device_capability(printer, name, DC_COLORDEVICE, original)
    })?;
    let duplex = driver_duplex(if options.alignment_test {
        Duplex::Simplex
    } else {
        options.duplex
    });
    let mut double_sided = false;
    let mut repeats = None;
    for requested in [copies, 1] {
        mode.copy_from_slice(&form.mode);
        let fields = unsafe { &mut *mode.as_mut_ptr().cast::<DEVMODEW>() };
        if let Some(value) = color {
            fields.dmColor = value;
        }
        if let Some(requested) = duplex {
            if fields.dmFields & DM_DUPLEX != 0 {
                fields.dmDuplex = requested;
            } else if requested != DMDUP_SIMPLEX {
                return Err(PrintError::DuplexNotSupported);
            }
        }
        if (options.alignment_test || options.profile.is_some()) && fields.dmFields & DM_SCALE != 0
        {
            fields.Anonymous1.Anonymous1.dmScale = 100;
        }
        if direction == paper::Match::Rotated {
            fields.dmFields |= DM_ORIENTATION;
            fields.Anonymous1.Anonymous1.dmOrientation = orientation;
        }
        if driver_copies {
            fields.dmFields |= DM_COPIES;
            fields.Anonymous1.Anonymous1.dmCopies = requested;
        }
        if multi_page && requested > 1 {
            fields.dmFields |= DM_COLLATE;
            fields.dmCollate = DMCOLLATE_TRUE;
        }
        if validate_devmode(printer, name, &mut mode) == 1 {
            let actual = unsafe { &*mode.as_ptr().cast::<DEVMODEW>() };
            verify_color(color, actual)?;
            let actual_duplex = (actual.dmFields & DM_DUPLEX != 0).then_some(actual.dmDuplex);
            if duplex.is_some_and(|requested| actual_duplex.unwrap_or(DMDUP_SIMPLEX) != requested) {
                if !options.alignment_test && options.duplex.is_double_sided() {
                    return Err(PrintError::DuplexNotSupported);
                }
                return Err(command_error(
                    "DocumentPropertiesW",
                    "driver rejected the requested duplex setting".into(),
                ));
            }
            if (options.alignment_test || options.profile.is_some())
                && actual.dmFields & DM_SCALE != 0
                && unsafe { actual.Anonymous1.Anonymous1.dmScale } != 100
            {
                return Err(command_error(
                    "DocumentPropertiesW",
                    "driver rejected actual-size alignment printing".into(),
                ));
            }
            let effective = (actual.dmFields & DM_COPIES != 0)
                .then_some(unsafe { actual.Anonymous1.Anonymous1.dmCopies });
            let ordered = !multi_page
                || (actual.dmFields & DM_COLLATE != 0 && actual.dmCollate == DMCOLLATE_TRUE);
            let single_only = effective.is_none()
                && requested == 1
                && device_capability(printer, name, DC_COPIES, actual)? == 1;
            repeats = paper::repetitions(options.copies, effective, ordered, single_only);
            report(
                "copy_validation",
                json!({"requested":requested,"driver":effective,"ordered":ordered,"single_only":single_only,"repetitions":repeats}),
            )?;
            if repeats.is_some() {
                double_sided = matches!(actual_duplex, Some(DMDUP_VERTICAL | DMDUP_HORIZONTAL));
                break;
            }
        }
        if requested == 1 {
            break;
        }
    }
    let repeats = repeats.ok_or_else(|| {
        command_error(
            "DocumentPropertiesW",
            "driver rejected print settings or copies".into(),
        )
    })?;
    let measured = physical_paper_size(name, &mode)?;
    report(
        "paper_validated",
        json!({"paper":form.paper,"requested_orientation":orientation,
        "devmode":devmode_summary(&mode),"measured_mm":measured,"repetitions":repeats}),
    )?;
    let verify = |actual: (f64, f64)| {
        if paper::verified(&options.paper, actual) {
            Ok(())
        } else {
            Err(PrintError::PaperNotFound(format!(
                "requested {}, driver returned {}",
                paper_name(options.paper.width_mm, options.paper.height_mm),
                paper_name(actual.0, actual.1)
            )))
        }
    };
    verify(measured)?;
    let handle = unsafe {
        CreateDCW(
            ptr::null(),
            name.as_ptr(),
            ptr::null(),
            mode.as_ptr().cast(),
        )
    };
    if handle.is_null() {
        return Err(command_error("CreateDCW", last_os_error()));
    }
    let dc = Dc(handle);
    let device = dc.device();
    report("printer_dc", json!(device))?;
    // CreateDCW 可能悄然采用默认配置，必须在 StartDocW 前重新验证。
    let [w, h] = device.physical.map(f64::from);
    let [x, y] = device.dpi.map(f64::from);
    verify((w * 25.4 / x, h * 25.4 / y))?;
    Ok((dc, device, repeats, double_sided))
}

/// 预检和实际送印共享候选表单及方向优先级。
fn matching_forms(
    printer: &Printer,
    request: &super::PaperInfo,
    report: &mut Report<'_>,
) -> PrintResult<Vec<(paper::Match, DriverForm)>> {
    let forms = read_validated_papers(printer, Some(request), report, |form| form)?;
    let mut matches: Vec<_> = forms
        .into_iter()
        .filter_map(|form| paper::candidate(request, &form.paper).map(|kind| (kind, form)))
        .collect();
    matches.sort_by_key(|(kind, _)| *kind);
    Ok(matches)
}

/// 只验证驱动返回的设置，不调用 StartDocW。
pub(crate) fn check_profile(options: &PrintOptions) -> PrintResult<()> {
    let printer = open_printer(&options.printer_name)?;
    select(&printer, options, false, &mut |_, _| Ok(())).map(|_| ())
}

/// 先试同向纸张，再尝试需要驱动翻转方向的表单。
fn select(
    printer: &Printer,
    options: &PrintOptions,
    multi_page: bool,
    report: &mut Report<'_>,
) -> PrintResult<(Dc, Device, u16, bool)> {
    let request = &options.paper;
    if !options.alignment_test
        && options.duplex.is_double_sided()
        && !matches!(
            device_capability(printer.handle.0, &printer.name, DC_DUPLEX, ptr::null()),
            Ok(1)
        )
    {
        return Err(PrintError::DuplexNotSupported);
    }
    let matches = matching_forms(printer, request, report)?;
    let mut error = PrintError::PaperNotFound(paper_name(request.width_mm, request.height_mm));
    for (direction, form) in matches {
        match configure(printer, &form, multi_page, direction, options, report) {
            Ok(config) => return Ok(config),
            Err(e) => {
                report(
                    "form_rejected",
                    json!({"form":form.paper.name,"reason":e.to_string()}),
                )?;
                if !matches!(
                    error,
                    PrintError::DuplexNotSupported | PrintError::ColorModeNotSupported
                ) {
                    error = e;
                }
            }
        }
    }
    Err(error)
}

/// 两种路径共用相同的设备坐标和旋转角度，打印途中不切换模式。
pub(super) fn render_page(
    page: &Page<'_>,
    dc: HDC,
    layout: &Layout,
    mode: RenderMode,
    printable_height: i32,
) -> PrintResult<()> {
    match mode {
        RenderMode::Hdc => page.render(dc, layout),
        RenderMode::Bitmap => page.render_bands(layout, |y, height, pixels| {
            // 先裁去硬边距内的扫描行，避免将驱动的正常裁切误判成写入失败。
            let top = layout.y + y;
            let skip = (-top).clamp(0, height);
            let height = height.min(printable_height - top) - skip;
            if height <= 0 {
                return Ok(());
            }
            let pixels = &pixels[(skip * layout.width) as usize..];
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: layout.width,
                    biHeight: -height, // PDFium 的第一行是顶行。
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    ..Default::default()
                },
                ..Default::default()
            };
            let copied = unsafe {
                StretchDIBits(
                    dc,
                    layout.x,
                    top + skip,
                    layout.width,
                    height,
                    0,
                    0,
                    layout.width,
                    height,
                    pixels.as_ptr().cast(),
                    &info,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                )
            };
            if copied != height {
                return Err(command_error(
                    "StretchDIBits",
                    format!("copied {copied} of {height} rows at row {y}"),
                ));
            }
            Ok(())
        }),
    }
}

/// 使用父进程按实际打印机确定的渲染模式提交文档。
pub(super) fn print(
    document: &Document,
    options: &PrintOptions,
    report: &mut dyn FnMut(Event) -> PrintResult<()>,
    attempt: &str,
) -> PrintResult<()> {
    let printer = open_printer(&options.printer_name)?;
    print_to(&printer, document, options, report, None, attempt)
}

/// 仅 Windows 虚拟打印回归测试指定输出路径，生产请求不接受任意输出文件。
pub(super) fn print_to(
    printer: &Printer,
    document: &Document,
    options: &PrintOptions,
    report: &mut dyn FnMut(Event) -> PrintResult<()>,
    output: Option<&std::path::Path>,
    attempt: &str,
) -> PrintResult<()> {
    use std::os::windows::ffi::OsStrExt;
    let output = output.map(|p| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>());
    let mode = options.render_mode;
    report(Event::Trace("render_mode".into(), json!({"mode":mode})))?;
    let (dc, device, repeats, double_sided) = select(
        printer,
        options,
        document.count > 1,
        &mut |stage, details| report(Event::Trace(stage.into(), details)),
    )?;
    let title = wide_null(&format!("PrintBridge {attempt}"));
    let info = DOCINFOW {
        cbSize: std::mem::size_of::<DOCINFOW>() as i32,
        lpszDocName: title.as_ptr(),
        lpszOutput: output.as_ref().map_or(ptr::null(), |v| v.as_ptr()),
        ..Default::default()
    };
    let mut job = Job {
        dc: &dc,
        active: false,
    };
    let mut id = 0;
    for (copy, index) in paper::page_order(document.count, repeats, double_sided) {
        let Some(index) = index else {
            check(unsafe { StartPage(dc.0) }, "StartPage")?;
            check(unsafe { EndPage(dc.0) }, "EndPage")?;
            continue;
        };
        let page = document.page(index)?;
        let size = page.size();
        let scale = if options.alignment_test {
            print_bridge_core::profiles::Scale::Actual
        } else {
            options
                .profile
                .as_ref()
                .map(|p| p.scale)
                .unwrap_or_default()
        };
        let auto_rotate = options
            .profile
            .as_ref()
            .is_none_or(|p| p.orientation == print_bridge_core::profiles::Orientation::Auto);
        let layout = device.layout(size, scale, auto_rotate).ok_or_else(|| {
            command_error(
                "layout",
                format!("invalid dimensions for page {}", index + 1),
            )
        })?;
        if copy == 0 && index < 10 {
            report(Event::Trace(
                "page_layout".into(),
                json!({"page":index+1,"points":size,"layout":layout}),
            ))?;
        }
        if !job.active {
            report(Event::Submitting(document.count))?;
            id = unsafe { StartDocW(dc.0, &info) };
            if let Err(error) = check(id, "StartDocW") {
                return report(Event::StartRejected(error.to_string()));
            }
            job.active = true;
            report(Event::JobStarted(id))?;
        }
        check(unsafe { StartPage(dc.0) }, "StartPage")?;
        render_page(&page, dc.0, &layout, mode, device.printable[1])?;
        check(unsafe { EndPage(dc.0) }, "EndPage")?;
    }
    check(unsafe { EndDoc(dc.0) }, "EndDoc")?;
    job.active = false;
    // 系统已接收，必须在 DeleteDC、ClosePrinter 等可能阻塞的清理之前确认。
    report(Event::Submitted(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn color_overrides_require_a_supported_driver_mode() {
        assert_eq!(
            driver_color(ColorMode::Default, DM_COLOR, || unreachable!()).unwrap(),
            None
        );
        assert_eq!(
            driver_color(ColorMode::Monochrome, DM_COLOR, || unreachable!()).unwrap(),
            Some(DMCOLOR_MONOCHROME)
        );
        assert_eq!(
            driver_color(ColorMode::Monochrome, 0, || Ok(0)).unwrap(),
            None
        );
        assert_eq!(
            driver_color(ColorMode::Color, DM_COLOR, || Ok(1)).unwrap(),
            Some(DMCOLOR_COLOR)
        );
        assert!(driver_color(ColorMode::Color, DM_COLOR, || Ok(0)).is_err());
        assert!(driver_color(ColorMode::Monochrome, 0, || Ok(-1)).is_err());
    }

    #[test]
    fn color_readback_rejects_driver_substitution_and_cleared_flags() {
        for (requested, other) in [
            (DMCOLOR_COLOR, DMCOLOR_MONOCHROME),
            (DMCOLOR_MONOCHROME, DMCOLOR_COLOR),
        ] {
            let mut actual = DEVMODEW {
                dmFields: DM_COLOR | DM_COPIES,
                dmColor: requested,
                ..Default::default()
            };
            verify_color(Some(requested), &actual).unwrap();
            verify_color(None, &actual).unwrap();
            assert!(matches!(
                verify_color(Some(other), &actual),
                Err(PrintError::ColorModeNotSupported)
            ));
            actual.dmFields &= !DM_COLOR;
            assert!(matches!(
                verify_color(Some(requested), &actual),
                Err(PrintError::ColorModeNotSupported)
            ));
            verify_color(None, &actual).unwrap();
        }
    }

    #[test]
    fn duplex_probe_checks_both_edges_against_fresh_driver_settings() {
        let mut default = vec![0u64; std::mem::size_of::<DEVMODEW>().div_ceil(8) + 1];
        unsafe { (*default.as_mut_ptr().cast::<DEVMODEW>()).dmFields = DM_DUPLEX };
        for (accepted, expected) in [
            (DMDUP_VERTICAL, Duplex::LongEdge),
            (DMDUP_HORIZONTAL, Duplex::ShortEdge),
        ] {
            let mut attempts = Vec::new();
            let modes = probe_duplex_modes(1, &default, |mode| {
                assert_eq!(*mode.last().unwrap(), 0);
                *mode.last_mut().unwrap() = 42;
                let fields = unsafe { &mut *mode.as_mut_ptr().cast::<DEVMODEW>() };
                attempts.push(fields.dmDuplex);
                if fields.dmDuplex != accepted {
                    fields.dmDuplex = DMDUP_SIMPLEX;
                }
                1
            });
            assert_eq!(attempts, [DMDUP_VERTICAL, DMDUP_HORIZONTAL]);
            assert_eq!(modes, Some(vec![expected]));
        }
        assert_eq!(
            probe_duplex_modes(1, &default, |_| 1),
            Some(vec![Duplex::LongEdge, Duplex::ShortEdge])
        );
        assert_eq!(probe_duplex_modes(1, &default, |_| -1), None);
        assert_eq!(
            probe_duplex_modes(0, &default, |_| unreachable!()),
            Some(vec![])
        );
        assert_eq!(probe_duplex_modes(-1, &default, |_| unreachable!()), None);
    }
}
