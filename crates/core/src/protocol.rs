use crate::printing::{
    ColorMode, Duplex, PaperInfo, PrinterInfo, PrinterMediaTypeInfo, PrinterTrayInfo,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr};
use thiserror::Error;
use url::Url;

pub const DEFAULT_HTML_WAIT_MS: u64 = 1_000;
pub const MAX_HTML_WAIT_MS: u64 = 30_000;

/// HTML 和 Office 作业的渲染方式，省略时使用内置引擎。
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RendererKind {
    #[default]
    Native,
    Browser,
    System,
}

/// 允许省略字段，显式传值时只接受枚举中的字符串。
fn deserialize_optional_enum<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    let value = String::deserialize(deserializer)?;
    T::deserialize(serde::de::value::StringDeserializer::new(value)).map(Some)
}

/// 浏览器侧打印任务可提交的文件格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SupportedFormat {
    Pdf,
    Image,
    Png,
    Jpg,
    Jpeg,
    Docx,
    Xlsx,
    Pptx,
    Raw,
    Html,
    #[serde(rename = "raw-html")]
    RawHtml,
}

/// 字符串无法解析为支持格式时返回的错误。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseSupportedFormatError;

impl fmt::Display for ParseSupportedFormatError {
    /// 写入稳定的可读解析错误。
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unsupported file format")
    }
}

impl std::error::Error for ParseSupportedFormatError {}

impl FromStr for SupportedFormat {
    type Err = ParseSupportedFormatError;

    /// 解析浏览器 SDK 使用的小写传输格式名称。
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "pdf" => Ok(Self::Pdf),
            "image" => Ok(Self::Image),
            "png" => Ok(Self::Png),
            "jpg" => Ok(Self::Jpg),
            "jpeg" => Ok(Self::Jpeg),
            "docx" => Ok(Self::Docx),
            "xlsx" => Ok(Self::Xlsx),
            "pptx" => Ok(Self::Pptx),
            "raw" => Ok(Self::Raw),
            "html" => Ok(Self::Html),
            "raw-html" => Ok(Self::RawHtml),
            _ => Err(ParseSupportedFormatError),
        }
    }
}

/// 浏览器 Origin、文件 URL 和纸张尺寸的校验错误。
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtocolError {
    #[error("invalid origin")]
    InvalidOrigin,
    #[error("unsupported origin scheme")]
    UnsupportedOriginScheme,
    #[error("invalid file url")]
    InvalidFileUrl,
    #[error("unsupported file url scheme")]
    UnsupportedFileUrlScheme,
    #[error("paper dimensions must be positive")]
    InvalidPaperDimensions,
}

/// 单个打印任务字段组合不符合协议时返回的错误。
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum JobValidationError {
    #[error("raw job requires data_base64")]
    MissingRawData,
    #[error("raw job does not accept file_url")]
    RawFileUrlNotAllowed,
    #[error("raw job does not accept paper")]
    RawPaperNotAllowed,
    #[error("raw job does not accept copies")]
    RawCopiesNotAllowed,
    #[error("raw job does not accept duplex")]
    RawDuplexNotAllowed,
    #[error("raw job does not accept color_mode")]
    RawColorModeNotAllowed,
    #[error("file job requires file_url")]
    MissingFileUrl,
    #[error("file job does not accept data_base64")]
    FileRawDataNotAllowed,
    #[error("invalid raw data_base64")]
    InvalidRawData,
    #[error("file too large")]
    FileTooLarge,
    #[error("html job requires file_url")]
    MissingHtmlFileUrl,
    #[error("html job file_url must be an absolute http or https url")]
    InvalidHtmlFileUrl,
    #[error("html job does not accept inline html")]
    HtmlInlineNotAllowed,
    #[error("raw-html job requires html")]
    MissingRawHtml,
    #[error("raw-html job does not accept file_url")]
    RawHtmlFileUrlNotAllowed,
    #[error("html jobs do not accept data_base64")]
    HtmlDataBase64NotAllowed,
    #[error("non-html job does not accept html")]
    NonHtmlHtmlNotAllowed,
    #[error("non-html job does not accept wait_ms")]
    NonHtmlWaitNotAllowed,
    #[error("renderer is not supported for this job format")]
    RendererNotAllowed,
    #[error("html wait_ms must be between 0 and 30000")]
    HtmlWaitOutOfRange,
}

/// 任务和配置合并后的纸张尺寸。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EffectivePaper {
    pub width_mm: f64,
    pub height_mm: f64,
}

impl EffectivePaper {
    /// 确保纸张宽高都为正数。
    pub fn validate(&self) -> Result<(), ProtocolError> {
        if self.width_mm > 0.0 && self.height_mm > 0.0 {
            Ok(())
        } else {
            Err(ProtocolError::InvalidPaperDimensions)
        }
    }
}

/// 显式 null 或非字符串不能降级到传统打印，留给请求层返回关联错误码。
fn deserialize_profile<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(Some(match serde_json::Value::deserialize(d)? {
        serde_json::Value::String(s) => s,
        _ => String::new(),
    }))
}

/// 从浏览器客户端收到的单个打印任务。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(remote = "Self")]
pub struct PrintJobInput {
    #[serde(
        default,
        deserialize_with = "deserialize_profile",
        skip_serializing_if = "Option::is_none"
    )]
    pub profile: Option<String>,
    /// 仅 Agent 可写，客户端不能伪造已解析的快照。
    #[serde(skip)]
    pub resolved_profile: Option<Box<crate::profiles::PrintProfile>>,
    pub job_id: String,
    pub format: SupportedFormat,
    #[serde(default)]
    pub printer_name: Option<String>,
    #[serde(default)]
    pub file_url: Option<String>,
    #[serde(default)]
    pub data_base64: Option<String>,
    #[serde(default)]
    pub html: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_enum",
        skip_serializing_if = "Option::is_none"
    )]
    pub renderer: Option<RendererKind>,
    #[serde(default)]
    pub wait_ms: Option<u64>,
    #[serde(default)]
    pub copies: Option<u16>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_enum",
        skip_serializing_if = "Option::is_none"
    )]
    pub duplex: Option<Duplex>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_enum",
        skip_serializing_if = "Option::is_none"
    )]
    pub color_mode: Option<ColorMode>,
    #[serde(default)]
    pub paper: Option<EffectivePaper>,
}

impl Serialize for PrintJobInput {
    /// 使用派生的协议字段定义。
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, s)
    }
}

impl<'de> Deserialize<'de> for PrintJobInput {
    /// 在类型校验前移除方案覆盖的参数，RAW 仍须拒绝页面参数。
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let mut job = serde_json::Map::deserialize(d)?;
        if job.contains_key("profile") {
            job.remove("printer_name");
            if job.get("format").and_then(|v| v.as_str()) != Some("raw") {
                for key in ["paper", "duplex", "color_mode"] {
                    job.remove(key);
                }
            }
        }
        Self::deserialize(serde_json::Value::Object(job)).map_err(serde::de::Error::custom)
    }
}

impl PrintJobInput {
    /// 校验任务字段组合是否可被接收进入队列。
    pub fn validate_for_acceptance(&self, max_file_size_mb: u64) -> Result<(), JobValidationError> {
        if let Some(renderer) = self.renderer {
            let allowed = match self.format {
                SupportedFormat::Html | SupportedFormat::RawHtml => {
                    matches!(renderer, RendererKind::Native | RendererKind::Browser)
                }
                SupportedFormat::Docx | SupportedFormat::Xlsx | SupportedFormat::Pptx => {
                    matches!(renderer, RendererKind::Native | RendererKind::System)
                }
                _ => false,
            };
            if !allowed {
                return Err(JobValidationError::RendererNotAllowed);
            }
        }
        match self.format {
            SupportedFormat::Raw => self.validate_raw(max_file_size_mb),
            SupportedFormat::Pdf
            | SupportedFormat::Image
            | SupportedFormat::Png
            | SupportedFormat::Jpg
            | SupportedFormat::Jpeg
            | SupportedFormat::Docx
            | SupportedFormat::Xlsx
            | SupportedFormat::Pptx => self.validate_file_job(),
            SupportedFormat::Html => self.validate_html_file_job(),
            SupportedFormat::RawHtml => self.validate_raw_html(max_file_size_mb),
        }
    }

    fn validate_raw(&self, max_file_size_mb: u64) -> Result<(), JobValidationError> {
        if self.file_url.is_some() {
            return Err(JobValidationError::RawFileUrlNotAllowed);
        }
        if self.paper.is_some() {
            return Err(JobValidationError::RawPaperNotAllowed);
        }
        if self.copies.is_some() {
            return Err(JobValidationError::RawCopiesNotAllowed);
        }
        if self.duplex.is_some() {
            return Err(JobValidationError::RawDuplexNotAllowed);
        }
        if self.color_mode.is_some() {
            return Err(JobValidationError::RawColorModeNotAllowed);
        }
        self.validate_non_html_fields()?;

        let data_base64 = self
            .data_base64
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or(JobValidationError::MissingRawData)?;
        let bytes = STANDARD
            .decode(data_base64)
            .map_err(|_| JobValidationError::InvalidRawData)?;
        let max_bytes = max_file_size_mb.saturating_mul(1024 * 1024);
        if bytes.len() as u64 > max_bytes {
            return Err(JobValidationError::FileTooLarge);
        }

        Ok(())
    }

    fn validate_file_job(&self) -> Result<(), JobValidationError> {
        if self
            .file_url
            .as_deref()
            .filter(|value| !value.is_empty())
            .is_none()
        {
            return Err(JobValidationError::MissingFileUrl);
        }
        if self.data_base64.is_some() {
            return Err(JobValidationError::FileRawDataNotAllowed);
        }
        self.validate_non_html_fields()?;

        Ok(())
    }

    /// 校验仅 HTML 作业才能携带的字段未出现在其他格式中。
    fn validate_non_html_fields(&self) -> Result<(), JobValidationError> {
        if self.html.is_some() {
            return Err(JobValidationError::NonHtmlHtmlNotAllowed);
        }
        if self.wait_ms.is_some() {
            return Err(JobValidationError::NonHtmlWaitNotAllowed);
        }

        Ok(())
    }

    /// 校验通过 URL 访问的 HTML 作业字段组合。
    fn validate_html_file_job(&self) -> Result<(), JobValidationError> {
        let file_url = self
            .file_url
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or(JobValidationError::MissingHtmlFileUrl)?;
        validate_html_file_url(file_url).map_err(|_| JobValidationError::InvalidHtmlFileUrl)?;
        if self.html.is_some() {
            return Err(JobValidationError::HtmlInlineNotAllowed);
        }
        if self.data_base64.is_some() {
            return Err(JobValidationError::HtmlDataBase64NotAllowed);
        }
        self.validate_html_wait()
    }

    /// 校验直接携带 HTML 文本的作业字段组合。
    fn validate_raw_html(&self, max_file_size_mb: u64) -> Result<(), JobValidationError> {
        if self.file_url.is_some() {
            return Err(JobValidationError::RawHtmlFileUrlNotAllowed);
        }
        if self.data_base64.is_some() {
            return Err(JobValidationError::HtmlDataBase64NotAllowed);
        }
        let html = self
            .html
            .as_deref()
            .filter(|value| !value.trim().is_empty())
            .ok_or(JobValidationError::MissingRawHtml)?;
        let max_bytes = max_file_size_mb.saturating_mul(1024 * 1024);
        if html.len() as u64 > max_bytes {
            return Err(JobValidationError::FileTooLarge);
        }

        self.validate_html_wait()
    }

    /// 校验 HTML 页面渲染前允许的等待时间。
    fn validate_html_wait(&self) -> Result<(), JobValidationError> {
        if matches!(self.wait_ms, Some(wait_ms) if wait_ms > MAX_HTML_WAIT_MS) {
            return Err(JobValidationError::HtmlWaitOutOfRange);
        }

        Ok(())
    }
}

/// WebSocket 协议接受的浏览器客户端消息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ClientMessage {
    #[serde(rename = "subscribe_job_tracking")]
    SubscribeJobTracking { request_id: String, enabled: bool },
    #[serde(rename = "ping")]
    Ping { time: i64 },
    #[serde(rename = "get_profiles")]
    GetProfiles { request_id: String },
    #[serde(rename = "get_printers_list")]
    GetPrintersList { request_id: String },
    #[serde(rename = "get_printer_info")]
    GetPrinterInfo {
        request_id: String,
        printer_name: String,
    },
    #[serde(rename = "get_print_queue")]
    GetPrintQueue { request_id: String },
    #[serde(rename = "print")]
    Print {
        request_id: String,
        #[serde(flatten)]
        job: PrintJobInput,
    },
    #[serde(rename = "print_batch")]
    PrintBatch {
        request_id: String,
        batch_id: String,
        jobs: Vec<PrintJobInput>,
    },
}

/// 本地 Agent 返回给浏览器客户端的消息。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ServerMessage {
    #[serde(rename = "job_tracking_subscription")]
    TrackingSubscription { request_id: String, enabled: bool },
    #[serde(rename = "job_tracking")]
    JobTracking {
        #[serde(flatten)]
        event: Box<crate::tracking::JobEvent>,
    },
    #[serde(rename = "pong")]
    Pong {
        time: i64,
        agent_status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capabilities: Option<serde_json::Value>,
    },
    #[serde(rename = "profiles")]
    Profiles {
        request_id: String,
        profiles: Vec<crate::profiles::ProfileInfo>,
    },
    #[serde(rename = "printers_list")]
    PrintersList {
        request_id: String,
        printers: Vec<PrinterInfo>,
    },
    #[serde(rename = "printer_info")]
    PrinterInfo {
        request_id: String,
        printer: PrinterDetails,
    },
    #[serde(rename = "print_queue")]
    PrintQueue {
        request_id: String,
        jobs: Vec<PrintQueueJobInfo>,
    },
    #[serde(rename = "job_status")]
    JobStatus {
        request_id: Option<String>,
        job_id: String,
        status: JobStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        error_code: Option<ErrorCode>,
        message: Option<String>,
    },
    #[serde(rename = "error")]
    Error {
        request_id: Option<String>,
        error_code: ErrorCode,
        message: String,
    },
}

/// 单台打印机及其可用纸张的 WebSocket 响应体。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrinterDetails {
    pub name: String,
    pub is_default: bool,
    pub dpi: Option<u32>,
    pub port: Option<String>,
    pub is_local: Option<bool>,
    pub is_network: Option<bool>,
    pub is_virtual: Option<bool>,
    pub papers: Vec<PaperInfo>,
    pub trays: Vec<PrinterTrayInfo>,
    pub media_types: Vec<PrinterMediaTypeInfo>,
    pub duplex_modes: Option<Vec<Duplex>>,
}

/// 当前内存打印队列中的任务摘要。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrintQueueJobInfo {
    pub request_id: String,
    pub batch_id: Option<String>,
    pub job_id: String,
    pub status: JobStatus,
    pub message: Option<String>,
}

/// 协议和本地日志中暴露的打印任务状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Downloading,
    Printing,
    Submitted,
    Completed,
    Failed,
    Unknown,
    Cancelled,
}

/// 以 SCREAMING_SNAKE_CASE 字符串序列化的协议错误码。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    InvalidProfile,
    ProfileNotFound,
    ProfileNotSupported,
    OriginNotAllowed,
    InvalidMessage,
    PrinterNotConfigured,
    PrinterNotFound,
    PaperNotConfigured,
    PaperNotFound,
    DownloadFailed,
    FileTooLarge,
    UnsupportedFormat,
    FormatMismatch,
    OfficeConvertFailed,
    PrintFailed,
    DuplexNotSupported,
    ColorModeNotSupported,
    JobDuplicated,
    BatchDuplicated,
    BatchTooLarge,
    QueueFull,
    CopiesOutOfRange,
    ServicePortInUse,
    InternalError,
}

/// 检查传入 WebSocket Origin 是否精确匹配允许列表。
pub fn is_allowed_origin(origin: Option<&str>, allowed_origins: &[String]) -> bool {
    origin.is_some_and(|origin| allowed_origins.iter().any(|allowed| allowed == origin))
}

/// 校验并规范化允许的浏览器 Origin 字符串。
pub fn validate_origin(value: &str) -> Result<(), ProtocolError> {
    let url = Url::parse(value).map_err(|_| ProtocolError::InvalidOrigin)?;

    match url.scheme() {
        "http" | "https" => {}
        _ => return Err(ProtocolError::UnsupportedOriginScheme),
    }

    if url.origin().ascii_serialization() == value {
        Ok(())
    } else {
        Err(ProtocolError::InvalidOrigin)
    }
}

/// 校验打印文件 URL 是否可通过 HTTP(S) 下载或以内联 PDF data URL 提供。
pub fn validate_file_url(value: &str) -> Result<Url, ProtocolError> {
    let url = Url::parse(value).map_err(|_| ProtocolError::InvalidFileUrl)?;

    match url.scheme() {
        "http" | "https" => Ok(url),
        "data" if is_pdf_data_url(value) => Ok(url),
        _ => Err(ProtocolError::UnsupportedFileUrlScheme),
    }
}

/// 校验 HTML 页面 URL 必须是带 authority 的绝对 HTTP(S) 地址。
///
/// 主机名和 IP 是否可访问由渲染时的 `ResourcePolicy` 继续判断。
pub fn validate_html_file_url(value: &str) -> Result<Url, ProtocolError> {
    let url = Url::parse(value).map_err(|_| ProtocolError::InvalidFileUrl)?;

    if !matches!(url.scheme(), "http" | "https") {
        return Err(ProtocolError::UnsupportedFileUrlScheme);
    }
    if url.host_str().is_none() {
        return Err(ProtocolError::InvalidFileUrl);
    }

    Ok(url)
}

/// 判断 file_url 是否是 PrintBridge 接受的 base64 PDF data URL。
pub fn is_pdf_data_url(value: &str) -> bool {
    let Some(payload) = value.strip_prefix("data:") else {
        return false;
    };
    let Some((metadata, data)) = payload.split_once(',') else {
        return false;
    };
    if data.is_empty() {
        return false;
    }

    let mut parts = metadata.split(';');
    let Some(media_type) = parts.next() else {
        return false;
    };

    media_type.eq_ignore_ascii_case("application/pdf")
        && parts.any(|part| part.eq_ignore_ascii_case("base64"))
}

#[cfg(test)]
mod tests {
    use super::{ErrorCode, JobValidationError, PrintJobInput, SupportedFormat};
    use std::str::FromStr;

    #[test]
    fn parses_office_supported_formats() {
        assert_eq!(
            SupportedFormat::from_str("docx").unwrap(),
            SupportedFormat::Docx
        );
        assert_eq!(
            SupportedFormat::from_str("xlsx").unwrap(),
            SupportedFormat::Xlsx
        );
        assert_eq!(
            SupportedFormat::from_str("pptx").unwrap(),
            SupportedFormat::Pptx
        );
    }

    #[test]
    fn serializes_office_convert_failed_error_code() {
        let value = serde_json::to_value(ErrorCode::OfficeConvertFailed).unwrap();
        assert_eq!(value, serde_json::json!("OFFICE_CONVERT_FAILED"));
    }

    #[test]
    fn raw_job_accepts_inline_base64_and_optional_printer_name() {
        let job: PrintJobInput = serde_json::from_str(
            r#"{
                "job_id":"RAW-001",
                "format":"raw",
                "printer_name":"Zebra ZD421",
                "data_base64":"XlhB"
            }"#,
        )
        .unwrap();

        assert_eq!(job.format, SupportedFormat::Raw);
        assert_eq!(job.printer_name.as_deref(), Some("Zebra ZD421"));
        assert_eq!(job.data_base64.as_deref(), Some("XlhB"));
        assert!(job.file_url.is_none());
        assert!(job.paper.is_none());
        assert!(job.copies.is_none());
        assert_eq!(job.validate_for_acceptance(20), Ok(()));
    }

    #[test]
    fn file_job_accepts_printer_name_and_existing_fields() {
        let job: PrintJobInput = serde_json::from_str(
            r#"{
                "job_id":"PDF-001",
                "format":"pdf",
                "printer_name":"Office Printer",
                "file_url":"https://example.com/a.pdf",
                "copies":2,
                "paper":{"width_mm":60,"height_mm":40}
            }"#,
        )
        .unwrap();

        assert_eq!(job.format, SupportedFormat::Pdf);
        assert_eq!(job.printer_name.as_deref(), Some("Office Printer"));
        assert_eq!(job.copies, Some(2));
        assert_eq!(job.validate_for_acceptance(20), Ok(()));
    }

    #[test]
    fn profile_overrides_are_ignored_before_decoding_local_and_remote_jobs() {
        let mut job = serde_json::json!({"type":"print","request_id":"r","format":"pdf","job_id":"j",
            "profile":"label","printer_name":false,"duplex":123,"color_mode":null,"paper":"invalid","copies":3});
        let parse = |v| serde_json::from_value::<super::ClientMessage>(v);
        let super::ClientMessage::Print { job: parsed, .. } = parse(job.clone()).unwrap() else {
            panic!()
        };
        assert_eq!(parsed.copies, Some(3));
        assert!(
            parsed.printer_name.is_none()
                && parsed.color_mode.is_none()
                && parsed.duplex.is_none()
                && parsed.paper.is_none()
        );
        let batch =
            serde_json::json!({"type":"print_batch","request_id":"r","batch_id":"b","jobs":[job]});
        assert!(crate::remote_protocol::parse_remote_tasks(&batch.to_string()).is_ok());
        job["format"] = "raw".into();
        assert!(parse(job.clone()).is_err());
        job["format"] = "pdf".into();
        job.as_object_mut().unwrap().remove("profile");
        assert!(parse(job).is_err());
    }

    #[test]
    fn color_mode_is_optional_strict_and_forbidden_on_raw() {
        let mut input = serde_json::json!({
            "job_id":"PDF", "format":"pdf", "file_url":"https://example.com/a.pdf"
        });
        let parse = |value| serde_json::from_value::<PrintJobInput>(value);
        let legacy = parse(input.clone()).unwrap();
        assert!(serde_json::to_value(legacy)
            .unwrap()
            .get("color_mode")
            .is_none());
        for mode in ["default", "monochrome", "color"] {
            input["color_mode"] = mode.into();
            let mut job = parse(input.clone()).unwrap();
            assert_eq!(job.validate_for_acceptance(20), Ok(()));
            assert_eq!(serde_json::to_value(&job).unwrap()["color_mode"], mode);
            job.format = SupportedFormat::Raw;
            job.file_url = None;
            job.data_base64 = Some("XlhB".into());
            assert_eq!(
                job.validate_for_acceptance(20),
                Err(JobValidationError::RawColorModeNotAllowed)
            );
        }
        for value in [
            serde_json::json!("gray"),
            true.into(),
            serde_json::Value::Null,
        ] {
            input["color_mode"] = value;
            assert!(parse(input.clone()).is_err());
        }
    }

    #[test]
    fn duplex_accepts_only_supported_strings_and_rejects_raw() {
        for value in ["default", "simplex", "long-edge", "short-edge"] {
            let mut job: PrintJobInput = serde_json::from_value(serde_json::json!({
                "job_id":"PDF", "format":"pdf", "file_url":"https://example.com/a.pdf",
                "duplex":value
            }))
            .unwrap();
            assert_eq!(job.validate_for_acceptance(20), Ok(()));
            assert_eq!(serde_json::to_value(&job).unwrap()["duplex"], value);
            job.format = SupportedFormat::Raw;
            job.file_url = None;
            job.data_base64 = Some("XlhB".into());
            assert_eq!(
                job.validate_for_acceptance(20),
                Err(JobValidationError::RawDuplexNotAllowed)
            );
        }
        for value in [
            serde_json::json!("both"),
            serde_json::json!(true),
            serde_json::Value::Null,
        ] {
            assert!(serde_json::from_value::<PrintJobInput>(serde_json::json!({
                "job_id":"PDF", "format":"pdf", "duplex":value
            }))
            .is_err());
        }
    }

    #[test]
    fn raw_job_rejects_file_fields() {
        let mut job = PrintJobInput {
            job_id: "RAW-INVALID".to_string(),
            format: SupportedFormat::Raw,
            printer_name: None,
            file_url: Some("https://example.com/raw.bin".to_string()),
            data_base64: Some("XlhB".to_string()),
            html: None,
            renderer: None,
            wait_ms: None,
            copies: None,
            duplex: None,
            color_mode: None,
            profile: None,
            resolved_profile: None,
            paper: None,
        };

        assert_eq!(
            job.validate_for_acceptance(20),
            Err(JobValidationError::RawFileUrlNotAllowed)
        );

        job.file_url = None;
        job.copies = Some(1);
        assert_eq!(
            job.validate_for_acceptance(20),
            Err(JobValidationError::RawCopiesNotAllowed)
        );
    }
}
