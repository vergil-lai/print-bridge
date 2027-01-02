use serde::{Deserialize, Serialize};
use std::path::Path;
use thiserror::Error;

/// 平台后端返回的打印机摘要。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrinterInfo {
    pub name: String,
    pub is_default: bool,
    pub dpi: Option<u32>,
    pub port: Option<String>,
    pub is_local: Option<bool>,
    pub is_network: Option<bool>,
    pub is_virtual: Option<bool>,
}

impl PrinterInfo {
    /// 构造只有名称和默认状态的摘要，未知平台字段保持为空。
    pub fn new(name: String, is_default: bool) -> Self {
        Self {
            name,
            is_default,
            dpi: None,
            port: None,
            is_local: None,
            is_network: None,
            is_virtual: None,
        }
    }
}

/// 打印机支持或自定义兜底的纸张尺寸。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaperInfo {
    pub id: String,
    pub name: String,
    pub width_mm: f64,
    pub height_mm: f64,
}

/// 打印机纸盒或进纸来源选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrinterTrayInfo {
    pub id: String,
    pub name: String,
}

/// 打印机介质类型选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrinterMediaTypeInfo {
    pub id: String,
    pub name: String,
}

/// Windows 作业在进入打印子进程前确定渲染方式。
#[cfg(windows)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RenderMode {
    #[default]
    Hdc,
    Bitmap,
}

/// 单个任务的单双面设置，默认保留打印队列或驱动的设置。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Duplex {
    #[default]
    Default,
    Simplex,
    LongEdge,
    ShortEdge,
}

impl Duplex {
    /// 仅显式请求双面时要求驱动确认支持。
    pub fn is_double_sided(self) -> bool {
        matches!(self, Self::LongEdge | Self::ShortEdge)
    }
}

/// 单个文件任务的色彩模式，默认保留打印队列或驱动设置。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorMode {
    #[default]
    Default,
    Monochrome,
    Color,
}

/// 后端提交单个 PDF 打印任务所需的选项。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrintOptions {
    #[serde(default)]
    pub profile: Option<Box<crate::profiles::PrintProfile>>,
    /// 连续定位测试必须单面、原尺寸输出。
    #[serde(default)]
    pub alignment_test: bool,
    #[cfg(windows)]
    #[serde(default)]
    pub render_mode: RenderMode,
    pub printer_name: String,
    pub paper: PaperInfo,
    pub copies: u16,
    #[serde(default)]
    pub duplex: Duplex,
    #[serde(default)]
    pub color_mode: ColorMode,
}

/// 后端提交单个 raw 打印任务所需的选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawPrintOptions {
    pub printer_name: String,
}

/// 平台打印命令成功提交后的可追踪信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrintSubmission {
    pub submitted_at: String,
    pub backend: String,
    pub system_job_id: Option<String>,
    pub tracking_supported: bool,
}

/// 平台队列追踪的保守结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrintTrackingOutcome {
    Completed { message: String },
    Failed { message: String },
    Unknown { message: String },
}

/// 平台打印后端返回的错误。
#[derive(Debug, Error)]
pub enum PrintError {
    #[error("printer not found: {0}")]
    PrinterNotFound(String),
    #[error("paper not found: {0}")]
    PaperNotFound(String),
    #[error("printer does not support the requested duplex mode")]
    DuplexNotSupported,
    #[error("printer does not support the requested color mode")]
    ColorModeNotSupported,
    #[error("print command failed: {command}: {message}")]
    CommandFailed { command: String, message: String },
    #[error("submission outcome uncertain at {stage} (job {system_job_id:?}), check the printer queue before retrying: {reason}")]
    Uncertain {
        system_job_id: Option<String>,
        stage: &'static str,
        reason: String,
    },
    #[error("printing is not supported on this platform")]
    UnsupportedPlatform,
}

/// 平台打印后端统一返回结果。
pub type PrintResult<T> = Result<T, PrintError>;

/// Dropping a heartbeat query must stop the work without occupying a native thread.
pub type QueueQuery<T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send>>;

/// 队列 worker 和功能入口使用的平台打印抽象。
pub trait PrintBackend {
    /// 方案绑定必须与本地设备选择器使用同一命名空间。
    fn profile_queues(&self) -> QueueQuery<PrintResult<Vec<PrinterInfo>>> {
        self.list_queues()
    }

    /// 只读检查方案与设备的兼容性，平台可进一步验证驱动设置。
    fn check_profile(&self, options: PrintOptions) -> QueueQuery<PrintResult<()>> {
        let duplex = options.duplex;
        if duplex.is_double_sided() {
            let query = self.duplex_modes(options.printer_name, Some(options.paper));
            return Box::pin(async move {
                if !query.await?.is_some_and(|m| m.contains(&duplex)) {
                    return Err(PrintError::DuplexNotSupported);
                }
                Ok(())
            });
        }
        Box::pin(async { Ok(()) })
    }
    /// 返回已确认的翻转方向。空列表表示仅单面，None 表示无法判断。
    fn duplex_modes(
        &self,
        _printer_name: String,
        _paper: Option<PaperInfo>,
    ) -> QueueQuery<PrintResult<Option<Vec<Duplex>>>> {
        Box::pin(async { Ok(None) })
    }

    /// Provide a unique spool token and a channel for early receipts.
    fn submit_pdf(
        &self,
        path: &Path,
        options: &PrintOptions,
        _context: &crate::tracking::SubmitContext<'_>,
    ) -> PrintResult<PrintSubmission> {
        self.print_pdf(path, options)
    }
    /// Same submission contract for raw data.
    fn submit_raw(
        &self,
        data: &[u8],
        options: &RawPrintOptions,
        _context: &crate::tracking::SubmitContext<'_>,
    ) -> PrintResult<PrintSubmission> {
        self.print_raw(data, options)
    }
    /// Query an existing spool job without submitting data.
    fn observe_job(&self, _queue: &str, _id: &str, _attempt: &str) -> crate::tracking::Probe {
        crate::tracking::Probe::Unsupported
    }
    /// Human-readable backend identifier before a final receipt is available.
    fn backend_id(&self, _raw: bool) -> &'static str {
        "system"
    }

    /// Enumerate queue names and flags without querying print settings.
    fn list_queues(&self) -> QueueQuery<PrintResult<Vec<PrinterInfo>>> {
        Box::pin(async { Err(PrintError::UnsupportedPlatform) })
    }
    /// 设置页只需队列和默认标记，不逐台查询驱动参数。
    fn settings_printers(&self) -> QueueQuery<PrintResult<Vec<PrinterInfo>>> {
        self.list_queues()
    }
    /// 可取消的纸张查询，避免阻塞桌面运行时。
    fn settings_papers(&self, _name: String) -> QueueQuery<PrintResult<Vec<PaperInfo>>> {
        Box::pin(async { Err(PrintError::UnsupportedPlatform) })
    }
    /// Query the spooler without inferring physical device health.
    fn observe_queue(
        &self,
        _queue: String,
    ) -> QueueQuery<Option<crate::tracking::PrinterSnapshot>> {
        Box::pin(async { None })
    }

    /// 列出已安装打印机。
    fn list_printers(&self) -> PrintResult<Vec<PrinterInfo>>;
    /// 列出指定打印机的纸张。
    fn list_papers(&self, printer_name: &str) -> PrintResult<Vec<PaperInfo>>;
    /// 列出指定打印机可用纸盒；平台不支持枚举时返回空列表。
    fn list_trays(&self, _printer_name: &str) -> PrintResult<Vec<PrinterTrayInfo>> {
        Ok(Vec::new())
    }
    /// 列出指定打印机可用介质类型；平台不支持枚举时返回空列表。
    fn list_media_types(&self, _printer_name: &str) -> PrintResult<Vec<PrinterMediaTypeInfo>> {
        Ok(Vec::new())
    }
    /// 把 PDF 文件发送到平台打印队列。
    fn print_pdf(&self, path: &Path, options: &PrintOptions) -> PrintResult<PrintSubmission>;
    /// 把原始打印指令字节发送到平台打印队列。
    fn print_raw(&self, data: &[u8], options: &RawPrintOptions) -> PrintResult<PrintSubmission>;
    /// 查询平台队列对本次提交的保守状态。
    fn track_submission(
        &self,
        _submission: &PrintSubmission,
        _options: &PrintOptions,
    ) -> PrintTrackingOutcome {
        PrintTrackingOutcome::Unknown {
            message: "platform does not provide trackable print status".to_string(),
        }
    }
    /// 查询平台队列对 raw 提交的保守状态。
    fn track_raw_submission(
        &self,
        _submission: &PrintSubmission,
        _options: &RawPrintOptions,
    ) -> PrintTrackingOutcome {
        PrintTrackingOutcome::Unknown {
            message: "platform does not provide trackable raw print status".to_string(),
        }
    }
}
