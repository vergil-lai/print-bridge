pub use print_bridge_core::printing::{
    PaperInfo, PrintBackend, PrintError, PrintOptions, PrintResult, PrintSubmission,
    PrintTrackingOutcome, PrinterInfo, PrinterMediaTypeInfo, PrinterTrayInfo, QueueQuery,
    RawPrintOptions,
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod cups;
#[cfg(unix)]
mod cups_query;
#[cfg(unix)]
pub(crate) use cups_query::queue_snapshot;
/// Handle a read-only worker invocation before launching the GUI or the Agent.
pub fn run_queue_worker_if_requested() {
    use std::io::Read;
    if std::env::args_os().nth(1).as_deref() != Some(std::ffi::OsStr::new("--queue-status-worker"))
    {
        return;
    }
    let Ok(name) = serde_json::from_reader::<_, String>(std::io::stdin().take(16384)) else {
        std::process::exit(2);
    };
    if name.trim().is_empty() || name.contains('\0') {
        std::process::exit(2);
    }
    let result = serde_json::to_writer(std::io::stdout().lock(), &queue_snapshot(&name));
    std::process::exit(i32::from(result.is_err()));
}

/// Run blocking spooler calls outside the Agent so a deadline can stop a hung driver.
async fn isolated_queue_snapshot(
    queue: String,
) -> Option<print_bridge_core::tracking::PrinterSnapshot> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let mut command = tokio::process::Command::new(std::env::current_exe().ok()?);
    #[cfg(windows)]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let mut child = command
        .arg("--queue-status-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    child
        .stdin
        .take()?
        .write_all(&serde_json::to_vec(&queue).ok()?)
        .await
        .ok()?;
    let output = child.wait_with_output().await.ok()?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice(&output.stdout).ok()
}

pub mod diagnostics;
#[cfg(any(test, windows))]
#[path = "windows/layout.rs"]
mod layout;
#[cfg(any(test, windows))]
#[path = "windows/paper.rs"]
mod paper;
#[cfg(any(test, windows))]
#[path = "windows/transport.rs"]
mod transport;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(windows)]
pub(crate) use windows::watch::{early_watch, queue_snapshot};
#[cfg(any(test, windows))]
#[path = "windows/status.rs"]
mod spool;
#[cfg(any(test, target_os = "windows"))]
mod windows_buffer;
#[cfg(windows)]
pub use windows::run_print_worker;

/// 将像素测量值对应到表单的有序尺寸，保留纸张方向并容忍设备像素量化。
#[cfg(any(test, target_os = "windows"))]
pub(crate) fn windows_physical_paper_dimensions(
    form_width: f64,
    form_height: f64,
    physical_width: f64,
    physical_height: f64,
) -> Option<(f64, f64)> {
    let error = |width: f64, height: f64| {
        (width - physical_width)
            .abs()
            .max((height - physical_height).abs())
    };
    let direct = error(form_width, form_height);
    let rotated = error(form_height, form_width);
    if direct < 1.0 && direct <= rotated {
        Some((form_width, form_height))
    } else if rotated < 1.0 {
        Some((form_height, form_width))
    } else {
        None
    }
}

/// 返回当前目标平台的打印后端。
pub fn default_backend() -> Box<dyn PrintBackend + Send + Sync> {
    #[cfg(target_os = "macos")]
    {
        Box::new(cups::CupsPrintBackend::macos())
    }

    #[cfg(target_os = "linux")]
    {
        Box::new(cups::CupsPrintBackend::linux())
    }

    #[cfg(target_os = "windows")]
    {
        Box::new(windows::WindowsPrintBackend::default())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Box::new(UnsupportedPrintBackend)
    }
}

/// 只有桌面 Agent 提供工作进程入口，离线 CLI 只需枚举驱动。
#[cfg(windows)]
pub fn windows_backend(worker: std::path::PathBuf) -> Box<dyn PrintBackend + Send + Sync> {
    Box::new(windows::WindowsPrintBackend::new(worker))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
struct UnsupportedPrintBackend;

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
impl PrintBackend for UnsupportedPrintBackend {
    /// 报告不支持的平台，而不是返回假的打印机。
    fn list_printers(&self) -> PrintResult<Vec<PrinterInfo>> {
        Err(PrintError::UnsupportedPlatform)
    }

    /// 报告不支持的平台，而不是返回假的纸张。
    fn list_papers(&self, _printer_name: &str) -> PrintResult<Vec<PaperInfo>> {
        Err(PrintError::UnsupportedPlatform)
    }

    /// 报告不支持的平台，而不是静默忽略打印任务。
    fn print_pdf(
        &self,
        _path: &std::path::Path,
        _options: &PrintOptions,
    ) -> PrintResult<PrintSubmission> {
        Err(PrintError::UnsupportedPlatform)
    }

    /// 报告不支持的平台，而不是静默忽略 raw 打印任务。
    fn print_raw(&self, _data: &[u8], _options: &RawPrintOptions) -> PrintResult<PrintSubmission> {
        Err(PrintError::UnsupportedPlatform)
    }
}

/// 返回当前 UTC RFC3339 时间，用于记录平台提交时间。
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows"))]
pub(crate) fn submitted_at_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

/// 后端无法枚举纸张时使用的内置常见标签纸尺寸。
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(crate) fn common_label_papers() -> Vec<PaperInfo> {
    vec![
        PaperInfo {
            id: "label_40x30".to_string(),
            name: "40 x 30 mm".to_string(),
            width_mm: 40.0,
            height_mm: 30.0,
        },
        PaperInfo {
            id: "label_50x30".to_string(),
            name: "50 x 30 mm".to_string(),
            width_mm: 50.0,
            height_mm: 30.0,
        },
        PaperInfo {
            id: "label_60x40".to_string(),
            name: "60 x 40 mm".to_string(),
            width_mm: 60.0,
            height_mm: 40.0,
        },
        PaperInfo {
            id: "label_80x50".to_string(),
            name: "80 x 50 mm".to_string(),
            width_mm: 80.0,
            height_mm: 50.0,
        },
        PaperInfo {
            id: "label_100x150".to_string(),
            name: "100 x 150 mm".to_string(),
            width_mm: 100.0,
            height_mm: 150.0,
        },
    ]
}

/// 返回 CUPS 介质 token；已有驱动 token 时保持原值。
#[cfg(any(test, target_os = "macos", target_os = "linux"))]
pub(crate) fn cups_media_option(paper: &PaperInfo) -> String {
    if is_cups_media_token(&paper.id) {
        paper.id.clone()
    } else {
        custom_media_option(paper.width_mm, paper.height_mm)
    }
}

/// 根据纸张尺寸构造自定义 CUPS 介质选项。
#[cfg(any(test, target_os = "macos", target_os = "linux"))]
pub(crate) fn custom_media_option(width_mm: f64, height_mm: f64) -> String {
    format!("Custom.{}x{}mm", format_mm(width_mm), format_mm(height_mm))
}

/// 根据毫米尺寸构造可读纸张名称。
pub(crate) fn paper_name(width_mm: f64, height_mm: f64) -> String {
    format!("{} x {} mm", format_mm(width_mm), format_mm(height_mm))
}

/// 格式化毫米值，去掉不必要的小数尾零。
fn format_mm(value: f64) -> String {
    if value.fract().abs() < f64::EPSILON {
        format!("{value:.0}")
    } else {
        format!("{value:.2}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }
}

/// 查找尺寸与请求尺寸匹配的驱动纸张。
#[cfg(any(test, target_os = "macos", target_os = "linux"))]
pub(crate) fn find_matching_paper<'a>(
    papers: &'a [PaperInfo],
    paper: &PaperInfo,
) -> Option<&'a PaperInfo> {
    papers.iter().find(|candidate| {
        (candidate.width_mm - paper.width_mm).abs() < 0.01
            && (candidate.height_mm - paper.height_mm).abs() < 0.01
    })
}

/// 有匹配的驱动纸张时使用它，否则保留自定义请求。
#[cfg(any(test, target_os = "macos", target_os = "linux"))]
pub(crate) fn resolve_paper_for_print(papers: &[PaperInfo], paper: &PaperInfo) -> PaperInfo {
    find_matching_paper(papers, paper)
        .cloned()
        .unwrap_or_else(|| paper.clone())
}

/// 检测 CUPS 自定义介质 token。
#[cfg(any(test, target_os = "macos", target_os = "linux"))]
fn is_cups_media_token(value: &str) -> bool {
    value.starts_with("Custom.")
}

#[cfg(test)]
mod tests {
    use super::{cups_media_option, resolve_paper_for_print, PaperInfo};

    #[test]
    fn windows_paper_uses_measured_orientation_and_nominal_dimensions() {
        assert_eq!(
            super::windows_physical_paper_dimensions(210.0, 297.0, 296.9, 209.9),
            Some((297.0, 210.0))
        );
        assert_eq!(
            super::windows_physical_paper_dimensions(230.0, 140.0, 229.9, 140.1),
            Some((230.0, 140.0))
        );
        assert_eq!(
            super::windows_physical_paper_dimensions(230.0, 140.0, 210.0, 297.0),
            None
        );
        assert_eq!(
            super::windows_physical_paper_dimensions(230.0, 230.5, 230.5, 230.0),
            Some((230.5, 230.0))
        );
    }

    #[test]
    fn cups_media_prefers_driver_token_and_ignores_label_ids() {
        let driver_paper = PaperInfo {
            id: "Custom.62x38mm".to_string(),
            name: "62 x 38 mm".to_string(),
            width_mm: 62.0,
            height_mm: 38.0,
        };
        let builtin_paper = PaperInfo {
            id: "label_60x40".to_string(),
            name: "60 x 40 mm".to_string(),
            width_mm: 60.0,
            height_mm: 40.0,
        };

        assert_eq!(cups_media_option(&driver_paper), "Custom.62x38mm");
        assert_eq!(cups_media_option(&builtin_paper), "Custom.60x40mm");
    }

    #[test]
    fn resolve_paper_for_print_uses_custom_size_when_driver_has_no_match() {
        let driver_paper = PaperInfo {
            id: "Custom.62x38mm".to_string(),
            name: "62 x 38 mm".to_string(),
            width_mm: 62.0,
            height_mm: 38.0,
        };
        let requested = PaperInfo {
            id: "custom_37x19mm".to_string(),
            name: "37 x 19 mm".to_string(),
            width_mm: 37.0,
            height_mm: 19.0,
        };

        let resolved = resolve_paper_for_print(&[driver_paper], &requested);

        assert_eq!(resolved, requested);
        assert_eq!(cups_media_option(&resolved), "Custom.37x19mm");
    }
}
