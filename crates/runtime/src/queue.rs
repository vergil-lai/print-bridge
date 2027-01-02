use crate::{
    config::AgentConfig,
    document::{detect_format, scaled_image_to_pdf, DocumentError, DocumentFormat},
    download::{download_to_temp, DownloadError},
    html::{HtmlRenderError, HtmlRenderRequest, HtmlSource},
    logs::TaskLogEntry,
    office::{
        detect_office_format, office_format_from_supported, office_to_pdf, OfficeConvertError,
        OfficeFormat,
    },
    printing::{paper_name, PaperInfo, PrintError, PrintOptions, RawPrintOptions},
    protocol::{
        validate_html_file_url, EffectivePaper, ErrorCode, JobStatus, SupportedFormat,
        DEFAULT_HTML_WAIT_MS,
    },
    remote_store::{NewRemoteStatusEvent, RemoteReportStatus},
    resources::Resources,
    state::AgentState,
    task_history::{NewTaskHistoryEvent, TaskHistorySource, TaskHistoryStatus},
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};
use thiserror::Error;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub use print_bridge_core::queue::{QueueError, QueueState, QueuedJob};

/// 转换为状态日志前的 worker 内部错误。
#[derive(Debug, Error)]
enum ProcessJobError {
    #[error("printer not configured")]
    PrinterNotConfigured,
    #[error("paper not configured")]
    PaperNotConfigured,
    #[error("copies out of range")]
    CopiesOutOfRange,
    #[error("unsupported document format")]
    UnsupportedFormat,
    #[error("{0}")]
    InvalidMessage(String),
    #[error("file too large")]
    FileTooLarge,
    #[error("format mismatch: expected {expected}, got {actual}")]
    FormatMismatch {
        expected: &'static str,
        actual: &'static str,
    },
    #[error("download failed: {0}")]
    Download(#[from] DownloadError),
    #[error("document normalization failed: {0}")]
    Document(#[from] DocumentError),
    #[error("{0}")]
    OfficeConvert(#[from] OfficeConvertError),
    #[error("HTML rendering failed: {0}")]
    Html(#[from] HtmlRenderError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("print failed: {0}")]
    Print(#[from] PrintError),
}

impl ProcessJobError {
    // Only stable diagnostics cross the log, history and WebSocket boundaries.
    fn diagnostic(&self) -> String {
        match self {
            Self::Download(DownloadError::Request(e)) => match e.status() {
                Some(status) => format!("download failed (HTTP {})", status.as_u16()),
                None if e.is_timeout() => "download timed out".into(),
                None => "download failed".into(),
            },
            Self::Download(DownloadError::Io(_)) | Self::Io(_) => {
                "temporary file I/O failed".into()
            }
            Self::InvalidMessage(_) => "invalid print request".into(),
            Self::Document(_) => "document normalization failed".into(),
            Self::OfficeConvert(e) => match e {
                OfficeConvertError::MissingFormula | OfficeConvertError::OmittedContent => {
                    return e.to_string()
                }
                OfficeConvertError::ConverterUnavailable { .. }
                | OfficeConvertError::ConvertersUnavailable { .. } => {
                    "office converter unavailable"
                }
                OfficeConvertError::TimedOut { .. } => "office conversion timed out",
                OfficeConvertError::InvalidPdf { .. } => "office converter produced an invalid PDF",
                _ => "office conversion failed",
            }
            .into(),
            Self::Html(e) => match e {
                HtmlRenderError::RendererUnavailable { .. } => "HTML renderer unavailable",
                HtmlRenderError::BlockedResource { .. } => "HTML resource blocked",
                HtmlRenderError::Download(_) => "HTML document download failed",
                HtmlRenderError::Unsupported(reason) => reason,
                HtmlRenderError::Navigation { .. } => "HTML navigation failed",
                HtmlRenderError::Timeout { .. } => "HTML rendering timed out",
                HtmlRenderError::PdfExport { .. } => "HTML PDF export failed",
                _ => "HTML rendering failed",
            }
            .into(),
            Self::Print(e) => match e {
                PrintError::PrinterNotFound(_) => "printer not found",
                PrintError::PaperNotFound(_) => "paper not found",
                PrintError::DuplexNotSupported | PrintError::ColorModeNotSupported => {
                    return e.to_string()
                }
                _ => "print submission failed",
            }
            .into(),
            Self::PrinterNotConfigured
            | Self::PaperNotConfigured
            | Self::CopiesOutOfRange
            | Self::UnsupportedFormat
            | Self::FileTooLarge
            | Self::FormatMismatch { .. }
            | Self::Download(DownloadError::InvalidFileUrl | DownloadError::FileTooLarge) => {
                self.to_string()
            }
        }
    }
}

/// 已规范化的可打印 PDF，以及产生它的 Office 转换器。
struct PreparedPdf {
    path: PathBuf,
    office_converter: Option<&'static str>,
}

/// 运行后台 worker 循环，等待并处理队列任务。
pub async fn run_worker(state: AgentState) {
    run_worker_until(state, CancellationToken::new()).await;
}

struct Dispatched {
    printer: String,
    attempt_id: String,
    format: SupportedFormat,
}

/// 转换任务只多预取下一份，RAW 和直接打印的 PDF 使用独立容量。
fn dispatch_next(
    queue: &mut QueueState,
    config: &AgentConfig,
    active: &HashMap<tokio::task::Id, Dispatched>,
    resources: &Resources,
) -> Option<QueuedJob> {
    let mut raw = resources.submissions;
    let mut pdf = resources.downloads + resources.submissions;
    let mut conversions = 0;
    let mut office = 0;
    let mut busy = HashSet::new();
    for task in active.values() {
        busy.insert(task.printer.clone());
        match task.format {
            SupportedFormat::Raw => raw -= 1,
            SupportedFormat::Pdf => pdf -= 1,
            format => {
                conversions += 1;
                office += usize::from(office_format_from_supported(format).is_some());
            }
        }
    }
    queue.dispatch_next(|job| {
        let name = resolve_printer_name(job, config)
            .unwrap_or_default()
            .to_lowercase();
        // 即使首个任务没有预取名额，后面同打印机的任务也不能越过它。
        busy.insert(name)
            && match job.job.format {
                SupportedFormat::Raw => raw > 0,
                SupportedFormat::Pdf => pdf > 0,
                format => {
                    conversions <= resources.conversion_limit()
                        && (office_format_from_supported(format).is_none() || office <= 1)
                }
            }
    })
}

/// 每台打印机只派发最早的任务，关闭时等待已派发的任务完成。
pub async fn run_worker_until(state: AgentState, shutdown: CancellationToken) {
    let mut tasks = JoinSet::new();
    let mut active = HashMap::new();
    loop {
        let stopping = shutdown.is_cancelled();
        if stopping && tasks.is_empty() {
            break;
        }
        if !stopping {
            let config = state.config.read().await;
            let mut queue = state.queue.lock().await;
            if shutdown.is_cancelled() {
                continue;
            }
            if let Some(job) = dispatch_next(&mut queue, &config, &active, &state.resources) {
                let info = Dispatched {
                    printer: resolve_printer_name(&job, &config)
                        .unwrap_or_default()
                        .to_lowercase(),
                    attempt_id: job.attempt_id.clone(),
                    format: job.job.format,
                };
                let config = config.clone();
                let state = state.clone();
                let task = tasks.spawn(async move {
                    process_job_with_config(&state, job, config).await;
                });
                active.insert(task.id(), info);
                continue;
            }
        }

        tokio::select! {
            _ = shutdown.cancelled(), if !stopping => {}
            _ = state.queue_notify.notified(), if !stopping => {}
            Some(result) = tasks.join_next_with_id(), if !tasks.is_empty() => {
                let id = match result {
                    Ok((id, ())) => id,
                    Err(error) => {
                        log::error!("print worker failed: {error}");
                        error.id()
                    }
                };
                if let Some(task) = active.remove(&id) {
                    state.queue.lock().await.finish(&task.attempt_id);
                }
            }
        }
    }
}

/// 处理一个队列任务，并在任务日志中记录成功或失败。
pub async fn process_job(state: &AgentState, queued_job: QueuedJob) {
    let config = state.config.read().await.clone();
    process_job_with_config(state, queued_job, config).await;
}

/// 使用派发时的配置，避免默认打印机在排队和提交之间改变。
async fn process_job_with_config(
    state: &AgentState,
    mut queued_job: QueuedJob,
    config: AgentConfig,
) {
    if queued_job.job.printer_name.is_none() {
        queued_job
            .job
            .printer_name
            .clone_from(&config.printing.default_printer);
    }
    push_log(state, &queued_job, JobStatus::Queued, "queued").await;

    crate::tracking::queued(state, &queued_job).await;
    if let Err(error) = process_job_inner(state, &queued_job, config).await {
        crate::tracking::rejected(state, &queued_job);
        if matches!(error, ProcessJobError::Print(PrintError::Uncertain { .. })) {
            push_log(
                state,
                &queued_job,
                JobStatus::Unknown,
                "submission uncertain, check queue before retrying",
            )
            .await;
        } else {
            let code = match error {
                ProcessJobError::Print(PrintError::PrinterNotFound(_)) => {
                    Some(ErrorCode::PrinterNotFound)
                }
                ProcessJobError::Print(PrintError::PaperNotFound(_)) => {
                    Some(ErrorCode::PaperNotFound)
                }
                ProcessJobError::Print(PrintError::DuplexNotSupported) => {
                    Some(ErrorCode::DuplexNotSupported)
                }
                ProcessJobError::Print(PrintError::ColorModeNotSupported) => {
                    Some(ErrorCode::ColorModeNotSupported)
                }
                _ => None,
            };
            record_status(
                state,
                &queued_job,
                JobStatus::Failed,
                &error.diagnostic(),
                None,
                code,
            )
            .await;
        }
    }
}

/// 解析配置、下载文件、执行打印，并清理下载文件。
async fn process_job_inner(
    state: &AgentState,
    queued_job: &QueuedJob,
    config: AgentConfig,
) -> Result<(), ProcessJobError> {
    if matches!(
        queued_job.job.format,
        SupportedFormat::Html | SupportedFormat::RawHtml
    ) {
        let options = resolve_print_options(queued_job, &config)?;
        return print_html_job(state, queued_job, &options, config.limits).await;
    }

    if queued_job.job.format == SupportedFormat::Raw {
        let options = resolve_raw_print_options(queued_job, &config)?;
        return print_raw_job(state, queued_job, &options, &config).await;
    }

    let file_url =
        queued_job.job.file_url.as_deref().ok_or_else(|| {
            ProcessJobError::InvalidMessage("file job requires file_url".to_string())
        })?;
    let options = resolve_print_options(queued_job, &config)?;
    let downloaded_path = {
        // 先取分类名额，再取共享名额，避免等待预取时占用 PDF 的下载容量。
        let _prefetch = if queued_job.job.format != SupportedFormat::Pdf {
            Some(
                state
                    .conversion_downloads
                    .acquire()
                    .await
                    .expect("conversion download slots never close"),
            )
        } else {
            None
        };
        let _slot = state
            .download_slots
            .acquire()
            .await
            .expect("download slots never close");
        push_log(state, queued_job, JobStatus::Downloading, "downloading").await;
        download_to_temp(file_url, &config.limits).await?
    };
    let result = print_downloaded_file(state, queued_job, &options, &downloaded_path).await;
    cleanup_file(&downloaded_path).await;
    result
}

/// 解码并提交 raw 打印指令，跳过下载和 PDF 规范化。
async fn print_raw_job(
    state: &AgentState,
    queued_job: &QueuedJob,
    options: &RawPrintOptions,
    config: &AgentConfig,
) -> Result<(), ProcessJobError> {
    let data_base64 = queued_job.job.data_base64.as_deref().ok_or_else(|| {
        ProcessJobError::InvalidMessage("raw job requires data_base64".to_string())
    })?;
    // 排队等待系统提交时不提前展开大块 RAW 数据。
    let guard = state.print_lock.clone().read_owned().await;
    let data = STANDARD
        .decode(data_base64)
        .map_err(|_| ProcessJobError::InvalidMessage("invalid raw data_base64".to_string()))?;
    let max_bytes = config.limits.max_file_size_mb.saturating_mul(1024 * 1024);
    if data.len() as u64 > max_bytes {
        return Err(ProcessJobError::FileTooLarge);
    }

    push_log_with_raw_metadata(
        state,
        queued_job,
        JobStatus::Printing,
        "printing raw",
        options,
    )
    .await;
    crate::tracking::submit(
        state,
        queued_job,
        crate::tracking::Input::Raw(data, options.clone()),
        guard,
    )
    .await?;
    push_log_with_raw_metadata(
        state,
        queued_job,
        JobStatus::Submitted,
        "submitted to system print queue",
        options,
    )
    .await;

    Ok(())
}

/// 渲染 HTML 作业为临时 PDF，并复用现有 PDF 提交和状态追踪流程。
async fn print_html_job(
    state: &AgentState,
    queued_job: &QueuedJob,
    options: &PrintOptions,
    limits: crate::config::LimitsConfig,
) -> Result<(), ProcessJobError> {
    let source = match queued_job.job.format {
        SupportedFormat::Html => {
            let file_url = queued_job.job.file_url.as_deref().ok_or_else(|| {
                ProcessJobError::InvalidMessage("html job requires file_url".to_string())
            })?;
            HtmlSource::Url(validate_html_file_url(file_url).map_err(|error| {
                ProcessJobError::InvalidMessage(format!("invalid html file_url: {error}"))
            })?)
        }
        SupportedFormat::RawHtml => {
            HtmlSource::Inline(queued_job.job.html.clone().ok_or_else(|| {
                ProcessJobError::InvalidMessage("raw-html job requires html".to_string())
            })?)
        }
        _ => return Err(ProcessJobError::UnsupportedFormat),
    };
    let output_path =
        std::env::temp_dir().join(format!("print-bridge-html-{}.pdf", Uuid::now_v7()));
    let request = HtmlRenderRequest {
        source,
        renderer: queued_job.job.renderer.unwrap_or_default(),
        limits,
        allowed_loopback_origin: queued_job
            .html_local_origin
            .as_deref()
            .and_then(|origin| url::Url::parse(origin).ok()),
        paper: queued_job.job.paper.clone().unwrap_or(EffectivePaper {
            width_mm: options.paper.width_mm,
            height_mm: options.paper.height_mm,
        }),
        wait_ms: queued_job.job.wait_ms.unwrap_or(DEFAULT_HTML_WAIT_MS),
        output_path: output_path.clone(),
    };

    let render_result = {
        let _conversion = acquire_conversion(state, queued_job).await;
        state.html_renderer.render(request).await
    };
    let rendered = match render_result {
        Ok(rendered) => rendered,
        Err(error) => {
            cleanup_file(&output_path).await;
            return Err(error.into());
        }
    };
    push_log_with_metadata(
        state,
        queued_job,
        JobStatus::Printing,
        &format!("rendering html with {}", rendered.renderer),
        Some(options),
    )
    .await;
    let result = submit_pdf_and_track(state, queued_job, options, &rendered.output_path).await;
    cleanup_file(&rendered.output_path).await;
    if rendered.output_path != output_path {
        cleanup_file(&output_path).await;
    }
    result
}

/// 必要时转换下载文件，并提交给打印后端。
async fn print_downloaded_file(
    state: &AgentState,
    queued_job: &QueuedJob,
    options: &PrintOptions,
    downloaded_path: &Path,
) -> Result<(), ProcessJobError> {
    let printable =
        prepare_printable_pdf(state, downloaded_path, queued_job, &options.paper).await?;

    if let Some(converter) = printable.office_converter {
        push_log_with_metadata(
            state,
            queued_job,
            JobStatus::Printing,
            &format!("converted office with {converter}"),
            Some(options),
        )
        .await;
    }

    let result = submit_pdf_and_track(state, queued_job, options, &printable.path).await;

    // 转换后的图片会生成第二个临时 PDF，原始 PDF 则复用下载路径。
    if printable.path != downloaded_path {
        cleanup_file(&printable.path).await;
    }

    result
}

/// 校准页独占提交锁，等待方取消后阻塞作业仍持锁直到子进程退出。
pub(crate) async fn submit_pdf(
    state: &AgentState,
    path: &Path,
    options: &PrintOptions,
) -> Result<crate::printing::PrintSubmission, PrintError> {
    let guard = state.print_lock.clone().write_owned().await;
    if state.monitor.stop.is_cancelled() {
        return Err(PrintError::CommandFailed {
            command: "calibration".into(),
            message: "agent is shutting down".into(),
        });
    }
    #[cfg(windows)]
    {
        let backend = state.printing.clone();
        let path = path.to_owned();
        let options = options.clone();
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            backend.print_pdf(&path, &options)
        })
        .await
        .map_err(|error| PrintError::CommandFailed {
            command: "PDF print worker".into(),
            message: error.to_string(),
        })?
    }
    #[cfg(not(windows))]
    {
        let _guard = guard;
        state.printing.print_pdf(path, options)
    }
}

/// 把 PDF 提交给系统打印队列，并复用既有状态追踪和历史记录逻辑。
async fn submit_pdf_and_track(
    state: &AgentState,
    queued_job: &QueuedJob,
    options: &PrintOptions,
    pdf_path: &Path,
) -> Result<(), ProcessJobError> {
    // 直接打印与转换后的 PDF 共用此限制，为 RAW 留一个提交名额。
    let permit = state
        .pdf_submissions
        .clone()
        .acquire_owned()
        .await
        .expect("PDF slots never close");
    push_log_with_metadata(
        state,
        queued_job,
        JobStatus::Printing,
        "printing",
        Some(options),
    )
    .await;
    crate::tracking::submit(
        state,
        queued_job,
        crate::tracking::Input::Pdf(pdf_path.to_owned(), options.clone(), permit),
        state.print_lock.clone().read_owned().await,
    )
    .await?;
    push_log_with_metadata(
        state,
        queued_job,
        JobStatus::Submitted,
        "submitted to system print queue",
        Some(options),
    )
    .await;

    Ok(())
}

/// 解析队列任务的打印机、纸张、份数和单双面设置。
fn resolve_print_options(
    queued_job: &QueuedJob,
    config: &AgentConfig,
) -> Result<PrintOptions, ProcessJobError> {
    let printer_name = resolve_printer_name(queued_job, config)?.to_owned();
    let paper = queued_job
        .job
        .paper
        .clone()
        .or_else(|| config.printing.default_paper.clone())
        .ok_or(ProcessJobError::PaperNotConfigured)?;
    let copies = queued_job.job.copies.unwrap_or(1);

    if copies == 0 || copies > config.limits.max_copies {
        return Err(ProcessJobError::CopiesOutOfRange);
    }

    if let Some(p) = &queued_job.job.resolved_profile {
        return Ok(crate::profiles::options(p, copies));
    }
    Ok(PrintOptions {
        profile: None,
        alignment_test: false,
        duplex: queued_job.job.duplex.unwrap_or_default(),
        color_mode: queued_job.job.color_mode.unwrap_or_default(),
        #[cfg(windows)]
        render_mode: config.printing.render_mode(&printer_name),
        printer_name,
        paper: paper_info_from_effective(&paper),
        copies,
    })
}

/// 解析 raw 打印任务的打印机设置。
fn resolve_raw_print_options(
    queued_job: &QueuedJob,
    config: &AgentConfig,
) -> Result<RawPrintOptions, ProcessJobError> {
    Ok(RawPrintOptions {
        printer_name: resolve_printer_name(queued_job, config)?.to_owned(),
    })
}

/// 调度与提交共用同一打印机选择规则。
fn resolve_printer_name<'a>(
    queued_job: &'a QueuedJob,
    config: &'a AgentConfig,
) -> Result<&'a str, ProcessJobError> {
    queued_job
        .job
        .printer_name
        .as_deref()
        .or(config.printing.default_printer.as_deref())
        .ok_or(ProcessJobError::PrinterNotConfigured)
}

/// 只更新查询快照，不为转换阶段重复发送排队事件。
async fn acquire_conversion(
    state: &AgentState,
    job: &QueuedJob,
) -> (
    crate::resources::ConversionPermit,
    Option<tokio::sync::OwnedMutexGuard<()>>,
) {
    state.queue.lock().await.update_progress(
        &job.attempt_id,
        JobStatus::Queued,
        "awaiting conversion",
    );
    // Office 共用一个原生子进程，系统自动化也需串行。先排队，避免占用其他转换名额。
    let office = if office_format_from_supported(job.job.format).is_some() {
        Some(state.office_lock.clone().lock_owned().await)
    } else {
        None
    };
    let guard = state.resources.acquire_conversion().await;
    // 等待期间预算可能先降后升，唤醒调度器补充新的可并行任务。
    state.queue_notify.notify_one();
    state
        .queue
        .lock()
        .await
        .update_progress(&job.attempt_id, JobStatus::Queued, "converting");
    (guard, office)
}

/// 确保下载文档是可打印 PDF，并与请求格式一致。
async fn prepare_printable_pdf(
    state: &AgentState,
    downloaded_path: &Path,
    queued_job: &QueuedJob,
    paper: &PaperInfo,
) -> Result<PreparedPdf, ProcessJobError> {
    let job = &queued_job.job;
    let expected_format = job.format;
    if let Some(expected_office_format) = office_format_from_supported(expected_format) {
        let _conversion = acquire_conversion(state, queued_job).await;
        let actual_office_format = detect_office_format(downloaded_path)?;
        if actual_office_format != Some(expected_office_format) {
            return Err(ProcessJobError::FormatMismatch {
                expected: office_format_name(expected_office_format),
                actual: actual_office_format.map_or("unsupported", office_format_name),
            });
        }

        let output_path = downloaded_path.with_extension("pdf");
        let converter = office_to_pdf(
            &state.office_worker,
            downloaded_path,
            expected_office_format,
            &output_path,
            job,
        )
        .await?;
        return Ok(PreparedPdf {
            path: output_path,
            office_converter: Some(converter),
        });
    }

    let actual_format =
        detect_format(downloaded_path)?.ok_or(ProcessJobError::UnsupportedFormat)?;
    if !format_matches(expected_format, actual_format) {
        return Err(ProcessJobError::FormatMismatch {
            expected: supported_format_name(expected_format),
            actual: document_format_name(actual_format),
        });
    }

    match actual_format {
        DocumentFormat::Pdf => Ok(PreparedPdf {
            path: normalize_pdf_path(downloaded_path).await?,
            office_converter: None,
        }),
        DocumentFormat::Png | DocumentFormat::Jpeg => {
            let guard = acquire_conversion(state, queued_job).await;
            let input = downloaded_path.to_owned();
            let paper = EffectivePaper {
                width_mm: paper.width_mm,
                height_mm: paper.height_mm,
            };
            let profile = queued_job.job.resolved_profile.as_deref();
            let scale = profile.map(|p| p.scale).unwrap_or_default();
            let auto = profile
                .is_some_and(|p| p.orientation == print_bridge_core::profiles::Orientation::Auto);
            tokio::task::spawn_blocking(move || {
                let _conversion = guard;
                let path = input.with_extension("pdf");
                scaled_image_to_pdf(&input, &paper, &path, scale, auto)?;
                Ok(PreparedPdf {
                    path,
                    office_converter: None,
                })
            })
            .await
            .map_err(std::io::Error::other)?
        }
    }
}

/// 为无扩展名的已下载 PDF 提供 .pdf 路径，适配需要扩展名的打印工具。
async fn normalize_pdf_path(downloaded_path: &Path) -> Result<PathBuf, ProcessJobError> {
    if downloaded_path
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
    {
        return Ok(downloaded_path.to_path_buf());
    }

    let output_path = downloaded_path.with_extension("pdf");
    tokio::fs::copy(downloaded_path, &output_path).await?;
    Ok(output_path)
}

/// 检查任务声明格式是否与检测到的文档字节一致。
fn format_matches(expected: SupportedFormat, actual: DocumentFormat) -> bool {
    matches!(
        (expected, actual),
        (SupportedFormat::Pdf, DocumentFormat::Pdf)
            | (
                SupportedFormat::Image,
                DocumentFormat::Png | DocumentFormat::Jpeg
            )
            | (SupportedFormat::Png, DocumentFormat::Png)
            | (
                SupportedFormat::Jpg | SupportedFormat::Jpeg,
                DocumentFormat::Jpeg
            )
    )
}

/// 返回请求格式在协议中的拼写。
fn supported_format_name(format: SupportedFormat) -> &'static str {
    match format {
        SupportedFormat::Pdf => "pdf",
        SupportedFormat::Image => "image",
        SupportedFormat::Png => "png",
        SupportedFormat::Jpg => "jpg",
        SupportedFormat::Jpeg => "jpeg",
        SupportedFormat::Docx => "docx",
        SupportedFormat::Xlsx => "xlsx",
        SupportedFormat::Pptx => "pptx",
        SupportedFormat::Raw => "raw",
        SupportedFormat::Html => "html",
        SupportedFormat::RawHtml => "raw-html",
    }
}

/// 返回格式不匹配错误中使用的检测格式名称。
fn document_format_name(format: DocumentFormat) -> &'static str {
    match format {
        DocumentFormat::Pdf => "pdf",
        DocumentFormat::Png => "png",
        DocumentFormat::Jpeg => "jpeg",
    }
}

fn office_format_name(format: OfficeFormat) -> &'static str {
    match format {
        OfficeFormat::Docx => "docx",
        OfficeFormat::Xlsx => "xlsx",
        OfficeFormat::Pptx => "pptx",
    }
}

/// 把协议中的纸张尺寸转换为打印后端使用的纸张结构。
pub(crate) fn paper_info_from_effective(paper: &EffectivePaper) -> PaperInfo {
    PaperInfo {
        id: format!(
            "custom_{}x{}mm",
            format_paper_dimension(paper.width_mm),
            format_paper_dimension(paper.height_mm)
        ),
        name: paper_name(paper.width_mm, paper.height_mm),
        width_mm: paper.width_mm,
        height_mm: paper.height_mm,
    }
}

/// 格式化纸张尺寸，去掉不必要的小数尾零。
fn format_paper_dimension(value: f64) -> String {
    if value.fract().abs() < f64::EPSILON {
        format!("{value:.0}")
    } else {
        format!("{value:.2}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string()
    }
}

/// 删除临时文件，并忽略清理失败。
async fn cleanup_file(path: &Path) {
    let _ = tokio::fs::remove_file(path).await;
}

/// 保存任务日志记录，并广播给已订阅的 WebSocket 客户端。
async fn push_log(state: &AgentState, queued_job: &QueuedJob, status: JobStatus, message: &str) {
    push_log_with_metadata(state, queued_job, status, message, None).await;
}

async fn push_log_with_metadata(
    state: &AgentState,
    queued_job: &QueuedJob,
    status: JobStatus,
    message: &str,
    options: Option<&PrintOptions>,
) {
    record_status(
        state,
        queued_job,
        status,
        message,
        options.map(file_metadata),
        None,
    )
    .await;
}

async fn push_log_with_raw_metadata(
    state: &AgentState,
    queued_job: &QueuedJob,
    status: JobStatus,
    message: &str,
    options: &RawPrintOptions,
) {
    record_status(
        state,
        queued_job,
        status,
        message,
        Some(raw_metadata(options)),
        None,
    )
    .await;
}

#[derive(Debug, Clone, Copy)]
struct PrintLogMetadata<'a> {
    printer_name: Option<&'a str>,
    paper_name: Option<&'a str>,
    copies: Option<u16>,
}

fn file_metadata(options: &PrintOptions) -> PrintLogMetadata<'_> {
    PrintLogMetadata {
        printer_name: Some(&options.printer_name),
        paper_name: Some(&options.paper.name),
        copies: Some(options.copies),
    }
}

fn raw_metadata(options: &RawPrintOptions) -> PrintLogMetadata<'_> {
    PrintLogMetadata {
        printer_name: Some(&options.printer_name),
        paper_name: None,
        copies: None,
    }
}

/// 同步任务日志、状态广播和远程回执。
async fn record_status(
    state: &AgentState,
    queued_job: &QueuedJob,
    status: JobStatus,
    message: &str,
    metadata: Option<PrintLogMetadata<'_>>,
    error_code: Option<ErrorCode>,
) {
    let entry = TaskLogEntry {
        timestamp: OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string()),
        request_id: Some(queued_job.request_id.clone()),
        batch_id: queued_job.batch_id.clone(),
        job_id: Some(queued_job.job.job_id.clone()),
        origin: None,
        status,
        error_code,
        message: message.to_string(),
    };
    let occurred_at = entry.timestamp.clone();
    {
        let mut queue = state.queue.lock().await;
        match status {
            JobStatus::Queued | JobStatus::Downloading | JobStatus::Printing => {
                queue.update_progress(&queued_job.attempt_id, status, message);
            }
            _ => queue.finish(&queued_job.attempt_id),
        }
    }
    state.logs.lock().await.push(entry.clone());
    if !queued_job.remote {
        state.broadcast_status(entry);
    }

    if let Some(task_history) = &state.task_history {
        let job = &queued_job.job;
        let profile = job.resolved_profile.as_deref();
        let snapshot = profile.filter(|_| status == JobStatus::Queued).map(|p| {
            if job.format == SupportedFormat::Raw {
                serde_json::json!({"id":p.id,"name":p.name,"printer_name":p.printer_name})
                    .to_string()
            } else {
                serde_json::json!(p).to_string()
            }
        });
        let result = task_history.record_for_profile(
            Some(&queued_job.attempt_id),
            &NewTaskHistoryEvent {
                job_id: &queued_job.job.job_id,
                request_id: Some(&queued_job.request_id),
                batch_id: queued_job.batch_id.as_deref(),
                source: task_history_source(queued_job),
                status: task_history_status(status),
                message: if message.is_empty() {
                    None
                } else {
                    Some(message)
                },
                printer_name: metadata
                    .and_then(|value| value.printer_name)
                    .or_else(|| profile.map(|p| p.printer_name.as_str())),
                paper_name: metadata.and_then(|value| value.paper_name),
                copies: metadata.and_then(|value| value.copies).or_else(|| {
                    profile
                        .filter(|_| job.format != SupportedFormat::Raw)
                        .map(|_| job.copies.unwrap_or(1))
                }),
                occurred_at: &occurred_at,
            },
            snapshot,
        );
        if let Err(error) = result {
            log::error!("failed to record task history event: {error}");
        }
    }

    let remote_message = match error_code {
        Some(ErrorCode::PrinterNotFound) => "PRINTER_NOT_FOUND",
        Some(ErrorCode::PaperNotFound) => "PAPER_NOT_FOUND",
        Some(ErrorCode::DuplexNotSupported) => crate::tracking::DUPLEX_NOT_SUPPORTED,
        Some(ErrorCode::ColorModeNotSupported) => crate::tracking::COLOR_MODE_NOT_SUPPORTED,
        _ => message,
    };
    enqueue_remote_status_event(state, queued_job, status, remote_message).await;
}

fn task_history_status(status: JobStatus) -> TaskHistoryStatus {
    match status {
        JobStatus::Queued => TaskHistoryStatus::Queued,
        JobStatus::Downloading => TaskHistoryStatus::Downloading,
        JobStatus::Printing => TaskHistoryStatus::Printing,
        JobStatus::Submitted => TaskHistoryStatus::Submitted,
        JobStatus::Completed => TaskHistoryStatus::Completed,
        JobStatus::Failed => TaskHistoryStatus::Failed,
        JobStatus::Unknown => TaskHistoryStatus::Unknown,
        JobStatus::Cancelled => TaskHistoryStatus::Cancelled,
    }
}

fn task_history_source(queued_job: &QueuedJob) -> TaskHistorySource {
    if queued_job.remote {
        TaskHistorySource::Remote
    } else {
        TaskHistorySource::WebSocket
    }
}

async fn enqueue_remote_status_event(
    state: &AgentState,
    queued_job: &QueuedJob,
    status: JobStatus,
    message: &str,
) {
    if !queued_job.remote {
        return;
    }
    let Some(remote_status) = remote_status_for_job_status(status) else {
        return;
    };
    let Some(store) = &state.remote_store else {
        return;
    };
    let occurred_at = OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string());
    if let Err(e) = store.insert_status_at(
        &NewRemoteStatusEvent {
            job_id: &queued_job.job.job_id,
            request_id: &queued_job.request_id,
            batch_id: queued_job.batch_id.as_deref(),
            status: remote_status,
            message: if message.is_empty() {
                None
            } else {
                Some(message)
            },
            occurred_at: &occurred_at,
            next_retry_at: &occurred_at,
        },
        &queued_job.remote_target,
    ) {
        log::error!("remote receipt persistence: {e}");
    }
}

fn remote_status_for_job_status(status: JobStatus) -> Option<RemoteReportStatus> {
    match status {
        JobStatus::Queued => Some(RemoteReportStatus::Accepted),
        JobStatus::Submitted => Some(RemoteReportStatus::Success),
        JobStatus::Failed | JobStatus::Cancelled => Some(RemoteReportStatus::Failed),
        JobStatus::Downloading
        | JobStatus::Printing
        | JobStatus::Completed
        | JobStatus::Unknown => None,
    }
}

#[cfg(test)]
mod worker_tests {
    use super::{process_job, resolve_print_options, ProcessJobError, QueuedJob};
    use crate::{
        config::{AgentConfig, PrintingConfig},
        html::{
            HtmlRenderError, HtmlRenderFuture, HtmlRenderRequest, HtmlRenderResult, HtmlRenderer,
            HtmlSource,
        },
        printing::{
            PaperInfo, PrintBackend, PrintOptions, PrintResult, PrintSubmission,
            PrintTrackingOutcome, PrinterInfo, RawPrintOptions,
        },
        protocol::{EffectivePaper, JobStatus, PrintJobInput, SupportedFormat},
        remote_store::{RemoteReportStatus, RemoteStore},
        state::AgentState,
        task_history::{TaskHistoryStatus, TaskHistoryStore},
    };
    use image::{ImageBuffer, ImageFormat, Rgb};
    use print_bridge_core::printing::{ColorMode, Duplex};
    use std::{
        fs,
        io::Write,
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };
    use zip::{write::SimpleFileOptions, ZipWriter};

    #[test]
    fn resolve_print_options_prefers_job_paper_over_default_paper() {
        let config = config_with_defaults(Some(EffectivePaper {
            width_mm: 80.0,
            height_mm: 50.0,
        }));
        let queued = queued_job(job_with(
            "job-paper",
            SupportedFormat::Pdf,
            "http://127.0.0.1/file.pdf",
            2,
            Some(EffectivePaper {
                width_mm: 40.0,
                height_mm: 30.0,
            }),
        ));

        let options = resolve_print_options(&queued, &config).unwrap();

        assert_eq!(options.printer_name, "Printer A");
        assert!(!options.alignment_test);
        assert_eq!(options.duplex, Duplex::Default);
        assert_eq!(options.color_mode, ColorMode::Default);
        assert_eq!(options.copies, 2);
        assert_eq!(options.paper.width_mm, 40.0);
        assert_eq!(options.paper.height_mm, 30.0);
    }

    #[test]
    fn resolve_print_options_enforces_copy_limits_and_defaults_to_one() {
        let mut config = config_with_defaults(Some(default_paper()));
        config.limits.max_copies = 3;
        let mut queued = queued_job(job_with(
            "copies",
            SupportedFormat::Pdf,
            "http://127.0.0.1/file.pdf",
            3,
            None,
        ));
        assert_eq!(resolve_print_options(&queued, &config).unwrap().copies, 3);
        queued.job.copies = None;
        assert_eq!(resolve_print_options(&queued, &config).unwrap().copies, 1);
        for copies in [0, 4] {
            queued.job.copies = Some(copies);
            assert!(matches!(
                resolve_print_options(&queued, &config),
                Err(ProcessJobError::CopiesOutOfRange)
            ));
        }
    }

    #[test]
    fn resolve_print_options_uses_default_paper_when_job_has_none() {
        let config = config_with_defaults(Some(EffectivePaper {
            width_mm: 80.0,
            height_mm: 50.0,
        }));
        let queued = queued_job(job_with(
            "default-paper",
            SupportedFormat::Pdf,
            "http://127.0.0.1/file.pdf",
            1,
            None,
        ));

        let options = resolve_print_options(&queued, &config).unwrap();

        assert_eq!(options.paper.width_mm, 80.0);
        assert_eq!(options.paper.height_mm, 50.0);
    }

    #[test]
    fn resolve_print_options_prefers_job_printer_over_default_printer() {
        let config = config_with_defaults(Some(default_paper()));
        let mut job = job_with(
            "printer-override",
            SupportedFormat::Pdf,
            "http://127.0.0.1/file.pdf",
            1,
            None,
        );
        job.printer_name = Some("Printer B".to_string());
        let queued = queued_job(job);

        let options = resolve_print_options(&queued, &config).unwrap();

        assert_eq!(options.printer_name, "Printer B");
    }

    #[tokio::test]
    async fn failed_job_keeps_the_printer_from_the_dispatch_snapshot() {
        let state = AgentState::with_printing(
            config_with_defaults(Some(default_paper())),
            Box::new(MockPrintBackend::default()),
        );
        let snapshot = state.config.read().await.clone();
        state.config.write().await.printing.default_printer = Some("Printer B".into());
        let mut events = state.monitor.events.subscribe();
        let job = queued_job(raw_job_with("bad", "!"));
        super::process_job_with_config(&state, job, snapshot).await;
        assert_eq!(events.try_recv().unwrap().printer_id, "Printer A");
        assert_eq!(events.try_recv().unwrap().printer_id, "Printer A");
    }

    #[tokio::test]
    async fn busy_printer_keeps_fifo_while_other_printers_submit() {
        let (release, wait) = std::sync::mpsc::channel();
        let backend = MockPrintBackend {
            hold_first_raw: Mutex::new(Some(wait)),
            ..Default::default()
        };
        let calls = backend.raw_calls.clone();
        let state = AgentState::with_printing(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
        );
        let mut events = state.subscribe_status_events();
        state.config.write().await.printing.default_printer = Some("Épson".into());
        state
            .queue
            .lock()
            .await
            .accept_job("first".into(), raw_job_with("first", "QQ=="))
            .unwrap();
        let worker = tokio::spawn(super::run_worker_until(
            state.clone(),
            state.monitor.stop.child_token(),
        ));
        let timeout = std::time::Duration::from_secs(3);
        tokio::time::timeout(timeout, async {
            while calls.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
            let jobs =
                [("second", "épson"), ("label", "B"), ("receipt", "C")].map(|(id, printer)| {
                    let mut job = raw_job_with(id, "Qg==");
                    job.printer_name = Some(printer.into());
                    job
                });
            state
                .queue
                .lock()
                .await
                .accept_batch("req".into(), "batch".into(), jobs.into())
                .unwrap();
            state.queue_notify.notify_one();
            let mut submitted = Vec::new();
            while submitted.len() < 2 {
                let event = events.recv().await.unwrap();
                assert_ne!(event.job_id.as_deref(), Some("second"));
                if event.status == JobStatus::Submitted {
                    submitted.push(event.job_id.unwrap());
                }
            }
            submitted.sort();
            assert_eq!(submitted, ["label", "receipt"]);
            release.send(()).unwrap();
            for id in ["first", "second"] {
                loop {
                    let event = events.recv().await.unwrap();
                    if event.status == JobStatus::Submitted {
                        assert_eq!(event.job_id.as_deref(), Some(id));
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();
        state.monitor.stop.cancel();
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn queue_snapshot_distinguishes_waiting_from_active_conversion() {
        let state = AgentState::with_printing(
            config_with_defaults(Some(default_paper())),
            Box::new(MockPrintBackend::default()),
        );
        let job = {
            let mut queue = state.queue.lock().await;
            queue
                .accept_job(
                    "req".into(),
                    job_with(
                        "report",
                        SupportedFormat::Xlsx,
                        "http://example.test/a.xlsx",
                        1,
                        None,
                    ),
                )
                .unwrap();
            queue.dispatch_next(|_| true).unwrap()
        };
        let busy = state.office_lock.lock().await;
        let task = super::acquire_conversion(&state, &job);
        tokio::pin!(task);
        assert!(futures_util::poll!(&mut task).is_pending());
        assert_eq!(
            state.queue.lock().await.snapshot()[0].message.as_deref(),
            Some("awaiting conversion")
        );
        drop(busy);
        let _guard = task.await;
        assert_eq!(
            state.queue.lock().await.snapshot()[0].message.as_deref(),
            Some("converting")
        );
    }

    #[tokio::test]
    async fn waiting_office_job_leaves_other_conversion_slots_available() {
        let state = AgentState::with_printing_and_config_path(
            config_with_defaults(Some(default_paper())),
            Box::new(MockPrintBackend::default()),
            Arc::new(FakeHtmlRenderer::default()),
            None,
            super::Resources::new(4, 8 << 30, 4 << 30, || 4 << 30),
        );
        let office = queued_job(job_with("report", SupportedFormat::Xlsx, "", 1, None));
        let html = queued_job(job_with("label", SupportedFormat::RawHtml, "", 1, None));
        let image = queued_job(job_with("poster", SupportedFormat::Png, "", 1, None));
        let first = super::acquire_conversion(&state, &office).await;
        let next = super::acquire_conversion(&state, &office);
        tokio::pin!(next);
        assert!(futures_util::poll!(&mut next).is_pending());
        let html_slot = super::acquire_conversion(&state, &html);
        tokio::pin!(html_slot);
        let std::task::Poll::Ready(html_guard) = futures_util::poll!(&mut html_slot) else {
            panic!("waiting Office job took the second conversion slot");
        };
        let image_slot = super::acquire_conversion(&state, &image);
        tokio::pin!(image_slot);
        assert!(futures_util::poll!(&mut image_slot).is_pending());
        drop(html_guard);
        let _image_guard = image_slot.await;
        drop(first);
        let _office_guard = next.await;
    }

    #[tokio::test]
    async fn conversion_backlog_does_not_block_raw_or_pdf_on_other_printers() {
        let release = Arc::new(tokio::sync::Notify::new());
        let renderer = FakeHtmlRenderer {
            release: Some(release.clone()),
            fail_after_write: true,
            ..Default::default()
        };
        let calls = renderer.calls.clone();
        let state = AgentState::with_printing_and_config_path(
            config_with_defaults(Some(default_paper())),
            Box::new(MockPrintBackend::default()),
            Arc::new(renderer),
            None,
            super::Resources::new(8, 16 << 30, 8 << 30, || 512 << 20),
        );
        let mut events = state.subscribe_status_events();
        let mut jobs = Vec::new();
        for name in ["A", "B", "C", "D", "E", "F", "G", "H"] {
            let mut job = job_with(name, SupportedFormat::RawHtml, "", 1, None);
            job.printer_name = Some(name.into());
            job.file_url = None;
            job.html = Some("<p>test</p>".into());
            jobs.push(job);
        }
        jobs.push(raw_job_with("raw", "QQ=="));
        jobs.push(pdf_job());
        state
            .queue
            .lock()
            .await
            .accept_batch("req".into(), "batch".into(), jobs)
            .unwrap();
        let worker = tokio::spawn(super::run_worker_until(
            state.clone(),
            state.monitor.stop.child_token(),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let mut printed = Vec::new();
            while printed.len() < 2 {
                let event = events.recv().await.unwrap();
                if event.status == JobStatus::Submitted {
                    printed.push(event.job_id.unwrap());
                }
            }
            printed.sort();
            assert_eq!(printed, ["pdf", "raw"]);
            assert_eq!(state.resources.conversion_limit(), 1);
            assert_eq!(calls.lock().unwrap().len(), 1);
            assert_eq!(state.queue.lock().await.snapshot().len(), 8);
            for _ in 0..8 {
                release.notify_one();
                while events.recv().await.unwrap().status != JobStatus::Failed {}
            }
            state.monitor.stop.cancel();
            worker.await.unwrap();
            assert_eq!(calls.lock().unwrap().len(), 8);
            assert!(state.queue.lock().await.snapshot().is_empty());
            drop(state.resources.acquire_conversion().await);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn office_jobs_release_download_slots_before_waiting_for_conversion() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/report.xlsx", listener.local_addr().unwrap());
        let responses = Arc::new(tokio::sync::Semaphore::new(0));
        let gate = responses.clone();
        let app = axum::Router::new().route(
            "/report.xlsx",
            axum::routing::get(move || async move {
                let _permit = gate.acquire().await.unwrap();
                // 放行转换后触发格式校验失败，避免启动真实 Office。
                "invalid workbook"
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let state = AgentState::with_printing_and_config_path(
            config_with_defaults(Some(default_paper())),
            Box::new(MockPrintBackend::default()),
            Arc::new(FakeHtmlRenderer::default()),
            None,
            super::Resources::new(2, 4 << 30, 2 << 30, || 2 << 30),
        );
        let conversion = state.office_lock.lock().await;
        let mut events = state.subscribe_status_events();
        let mut jobs = Vec::new();
        for id in 0..8 {
            let mut job = job_with(&id.to_string(), SupportedFormat::Xlsx, &url, 1, None);
            job.printer_name = Some(format!("office-{id}"));
            jobs.push(job);
        }
        let mut later = raw_job_with("same-printer", "QQ==");
        later.printer_name = Some("office-4".into());
        jobs.push(later);
        jobs.push(raw_job_with("raw", "QQ=="));
        state
            .queue
            .lock()
            .await
            .accept_batch("req".into(), "batch".into(), jobs)
            .unwrap();
        let worker = tokio::spawn(super::run_worker_until(
            state.clone(),
            state.monitor.stop.child_token(),
        ));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut downloading = 0;
            let mut raw_done = false;
            // 低配机器的第二份 Office 预取不能抢占最后一个下载名额。
            while downloading < 1 || !raw_done {
                let event = events.recv().await.unwrap();
                match event.status {
                    JobStatus::Downloading => downloading += 1,
                    JobStatus::Submitted => {
                        assert_eq!(event.job_id.as_deref(), Some("raw"));
                        raw_done = true;
                    }
                    JobStatus::Failed => panic!("{event:?}"),
                    _ => {}
                }
            }
            assert_eq!(state.download_slots.available_permits(), 1);
            {
                let queue = state.queue.lock().await;
                let jobs = queue.snapshot();
                assert_eq!(jobs.len(), 9);
                assert_eq!(
                    jobs.iter()
                        .filter(|j| j.status == JobStatus::Downloading)
                        .count(),
                    1
                );
                assert_eq!(queue.pending_jobs().len(), 7);
            }
            state
                .queue
                .lock()
                .await
                .accept_job("pdf".into(), pdf_job())
                .unwrap();
            state.queue_notify.notify_one();
            loop {
                let event = events.recv().await.unwrap();
                assert_ne!(event.status, JobStatus::Failed);
                if event.status == JobStatus::Submitted {
                    assert_eq!(event.job_id.as_deref(), Some("pdf"));
                    break;
                }
            }
            responses.add_permits(1);
            while downloading < 2 {
                if events.recv().await.unwrap().status == JobStatus::Downloading {
                    downloading += 1;
                }
            }
            drop(
                state
                    .download_slots
                    .acquire_many(state.resources.downloads as u32)
                    .await
                    .unwrap(),
            );
            drop(conversion);
            let mut failed = 0;
            let mut first_finished = false;
            let mut later_finished = false;
            while failed < 8 || !later_finished {
                let event = events.recv().await.unwrap();
                match event.status {
                    JobStatus::Failed => {
                        failed += 1;
                        first_finished |= event.job_id.as_deref() == Some("4");
                    }
                    JobStatus::Downloading => downloading += 1,
                    JobStatus::Submitted => {
                        assert!(first_finished);
                        assert_eq!(event.job_id.as_deref(), Some("same-printer"));
                        later_finished = true;
                    }
                    _ => {}
                }
            }
            assert_eq!(downloading, 8);
            state.monitor.stop.cancel();
            worker.await.unwrap();
            assert!(state.queue.lock().await.snapshot().is_empty());
        })
        .await
        .unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn pdf_backlog_keeps_one_submission_for_raw() {
        let backend = MockPrintBackend::default();
        let calls = backend.raw_calls.clone();
        let state = AgentState::with_printing_and_config_path(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
            Arc::new(FakeHtmlRenderer::default()),
            None,
            super::Resources::new(2, 4 << 30, 2 << 30, || 2 << 30),
        );
        let first = state.pdf_submissions.acquire().await.unwrap();
        let _printing = state.print_lock.read().await;
        let job = queued_job(pdf_job());
        let options = resolve_print_options(&job, &*state.config.read().await).unwrap();
        let file = tempfile::NamedTempFile::new().unwrap();
        let second = super::submit_pdf_and_track(&state, &job, &options, file.path());
        tokio::pin!(second);
        assert!(futures_util::poll!(&mut second).is_pending());
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            process_job(&state, queued_job(raw_job_with("raw", "QQ=="))),
        )
        .await
        .unwrap();
        assert_eq!(calls.lock().unwrap().len(), 1);
        drop(first);
        second.await.unwrap();
    }

    #[tokio::test]
    async fn raw_waits_only_for_a_free_submission_slot() {
        let backend = MockPrintBackend::default();
        let calls = backend.raw_calls.clone();
        let state = AgentState::with_printing_and_config_path(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
            Arc::new(FakeHtmlRenderer::default()),
            None,
            super::Resources::new(2, 4 << 30, 2 << 30, || 2 << 30),
        );
        let _downloads = state
            .download_slots
            .try_acquire_many(state.resources.downloads as u32)
            .unwrap();
        let _conversion = state.resources.acquire_conversion().await;
        let mut submissions: Vec<_> = (0..state.resources.submissions)
            .map(|_| state.print_lock.try_read().unwrap())
            .collect();
        assert!(state.print_lock.try_read().is_err());
        let task = process_job(&state, queued_job(raw_job_with("raw", "QQ==")));
        tokio::pin!(task);
        assert!(futures_util::poll!(&mut task).is_pending());
        assert!(calls.lock().unwrap().is_empty());
        submissions.pop();
        tokio::time::timeout(std::time::Duration::from_secs(3), task)
            .await
            .unwrap();
        assert_eq!(calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn shutdown_finishes_the_current_job_before_stopping_the_queue() {
        let backend = MockPrintBackend::default();
        let calls = backend.raw_calls.clone();
        let state = AgentState::with_printing(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
        );
        let mut events = state.subscribe_status_events();
        let guard = state.print_lock.write().await;
        for id in ["current", "next"] {
            state
                .queue
                .lock()
                .await
                .accept_job(id.into(), raw_job_with(id, "aGVsbG8="))
                .unwrap();
        }
        let worker = tokio::spawn(super::run_worker_until(
            state.clone(),
            state.monitor.stop.child_token(),
        ));
        assert_eq!(events.recv().await.unwrap().status, JobStatus::Queued);
        state.monitor.stop.cancel();
        drop(guard);
        worker.await.unwrap();
        assert_eq!(events.try_recv().unwrap().status, JobStatus::Printing);
        assert_eq!(events.try_recv().unwrap().status, JobStatus::Submitted);
        assert_eq!(calls.lock().unwrap().len(), 1);
        assert_eq!(
            state.queue.lock().await.pop_next().unwrap().job.job_id,
            "next"
        );
    }

    #[tokio::test]
    async fn continuous_test_print_submits_one_numbered_three_page_pdf() {
        let backend = MockPrintBackend::default();
        let calls = backend.calls.clone();
        let mut config = config_with_defaults(Some(default_paper()));
        config.printing.default_copies = 4;
        let state = AgentState::with_printing(config, Box::new(backend));
        crate::test_print::print_calibration_page(&state, true)
            .await
            .unwrap();

        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let call = &calls[0];
        assert_eq!(call.options.copies, 1);
        assert!(call.options.alignment_test);
        assert_eq!(call.options.printer_name, "Printer A");
        assert!(!call.path.exists());
        let doc = lopdf::Document::load_mem(&call.path_bytes).unwrap();
        assert_eq!(doc.get_pages().len(), 3);
        for (number, page) in doc.get_pages() {
            let content = doc.get_page_content(page);
            let text = String::from_utf8_lossy(&content);
            assert!(text.contains(&format!("{number} / 3")));
            assert!(text.contains("80 x 50 mm"));
            // 读取实际 PDF 路径，将点换成毫米并保留 0.01 mm 精度。
            let mut paths = Vec::<Vec<(f64, f64)>>::new();
            for op in lopdf::content::Content::decode(&content)
                .unwrap()
                .operations
            {
                if op.operator == "m" {
                    paths.push(Vec::new());
                }
                if matches!(op.operator.as_str(), "m" | "l") {
                    let mm = |i: usize| {
                        (op.operands[i].as_float_f64().unwrap() * 25.4 / 72.0 * 100.0).round()
                            / 100.0
                    };
                    paths.last_mut().unwrap().push((mm(0), mm(1)));
                }
            }
            assert_eq!(paths.len(), 4 + 2 + 20);
            for (x, end_x) in [(4., 12.), (76., 68.)] {
                for (y, end_y) in [(4., 12.), (46., 38.)] {
                    assert!(paths.contains(&vec![(end_x, y), (x, y), (x, end_y)]));
                }
            }
            assert!(paths.contains(&vec![(4., 25.), (76., 25.)]));
            assert!(paths.contains(&vec![(40., 4.), (40., 46.)]));
            for d in [-5., -4., -3., -2., -1., 1., 2., 3., 4., 5.] {
                let tick = if f64::abs(d) == 5. { 2. } else { 1. };
                assert!(paths.contains(&vec![(40. + d, 25. - tick), (40. + d, 25. + tick)]));
                assert!(paths.contains(&vec![(40. - tick, 25. + d), (40. + tick, 25. + d)]));
            }
        }
    }

    #[tokio::test]
    async fn shutdown_rejects_late_calibration_before_submission() {
        let backend = MockPrintBackend::default();
        let calls = backend.calls.clone();
        let state = AgentState::with_printing(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
        );
        state.monitor.stop.cancel();
        let result = crate::test_print::print_calibration_page(&state, false).await;
        assert!(matches!(
            result,
            Err(crate::test_print::TestPrintError::Print(_))
        ));
        assert!(calls.lock().unwrap().is_empty());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn render_mode_follows_the_target_printer_and_calibration_draft() {
        use print_bridge_core::printing::RenderMode;
        let mut config = config_with_defaults(Some(default_paper()));
        config.printing.bitmap_printers.push("Printer A".into());
        let mut job = job_with(
            "mode",
            SupportedFormat::Pdf,
            "http://127.0.0.1/file.pdf",
            1,
            None,
        );
        job.printer_name = None;
        let default = resolve_print_options(&queued_job(job.clone()), &config).unwrap();
        assert_eq!(default.render_mode, RenderMode::Bitmap);
        job.printer_name = Some("Printer B".into());
        let options = resolve_print_options(&queued_job(job), &config).unwrap();
        assert_eq!(options.render_mode, RenderMode::Hdc);
        let backend = MockPrintBackend::default();
        let calls = backend.calls.clone();
        let state = AgentState::with_printing(config.clone(), Box::new(backend));
        config.printing.bitmap_printers.clear();
        crate::test_print::print_calibration_page_with_config(&state, config, true)
            .await
            .unwrap();
        crate::test_print::print_calibration_page(&state, false)
            .await
            .unwrap();
        let calls = calls.lock().unwrap();
        assert_eq!(calls[0].options.render_mode, RenderMode::Hdc);
        assert_eq!(calls[1].options.render_mode, RenderMode::Bitmap);
    }

    #[tokio::test]
    async fn process_raw_job_decodes_base64_and_calls_raw_backend() {
        let backend = MockPrintBackend::default();
        let raw_calls = backend.raw_calls.clone();
        let state = AgentState::with_printing(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
        );
        let queued = queued_job(raw_job_with("raw-job", "aGVsbG8="));

        process_job(&state, queued).await;

        let calls = raw_calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].data, b"hello");
        assert_eq!(calls[0].options.printer_name, "Printer A");
    }

    #[tokio::test]
    async fn process_html_url_renders_then_submits_pdf_and_cleans_up() {
        let renderer = FakeHtmlRenderer::default();
        let render_calls = renderer.calls.clone();
        let backend = MockPrintBackend::default();
        let print_calls = backend.calls.clone();
        let state = AgentState::with_printing_and_html_renderer(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
            Arc::new(renderer),
        );
        let mut queued = queued_job(job_with(
            "html-url-job",
            SupportedFormat::Html,
            "http://127.0.0.1:6688/label",
            3,
            None,
        ));
        queued.html_local_origin = Some("http://127.0.0.1:6688".to_string());

        process_job(&state, queued).await;

        {
            let requests = render_calls.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert!(matches!(requests[0].source, HtmlSource::Url(_)));
            assert_eq!(requests[0].renderer, crate::protocol::RendererKind::Native);
            assert_eq!(
                requests[0]
                    .allowed_loopback_origin
                    .as_ref()
                    .map(url::Url::as_str),
                Some("http://127.0.0.1:6688/")
            );
            assert_eq!(requests[0].wait_ms, crate::protocol::DEFAULT_HTML_WAIT_MS);
            assert_eq!(requests[0].paper, default_paper());
            assert!(!requests[0].output_path.exists());
        }

        {
            let calls = print_calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].options.copies, 3);
            assert_eq!(calls[0].options.paper.width_mm, 80.0);
            assert!(calls[0].path_bytes.starts_with(b"%PDF-"));
            assert!(!calls[0].path.exists());
        }

        let logs = state.logs.lock().await.recent();
        assert!(logs
            .iter()
            .any(|entry| entry.message == "rendering html with fake-html"));
        assert!(logs
            .iter()
            .any(|entry| entry.status == JobStatus::Submitted));
    }

    #[tokio::test]
    async fn default_url_job_fetches_static_html_and_submits_native_pdf() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let app = axum::Router::new().route(
            "/label",
            axum::routing::get(|| async { axum::response::Html("<main>静态标签</main>") }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let backend = MockPrintBackend::default();
        let calls = backend.calls.clone();
        let state = AgentState::with_printing(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
        );
        let mut queued = queued_job(job_with(
            "native-url",
            SupportedFormat::Html,
            &format!("{origin}/label"),
            1,
            None,
        ));
        queued.html_local_origin = Some(origin);
        queued.job.wait_ms = Some(30_000);
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            process_job(&state, queued),
        )
        .await
        .unwrap();
        server.abort();
        let logs = state.logs.lock().await.recent();
        assert!(
            logs.iter()
                .any(|entry| entry.message == "rendering html with turbo-html2pdf"),
            "{logs:?}"
        );
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let doc = lopdf::Document::load_mem(&calls[0].path_bytes).unwrap();
        assert!(doc.extract_text(&[1]).unwrap().contains("静态标签"));
        assert!(!calls[0].path.exists());
    }

    #[tokio::test]
    async fn process_raw_html_uses_inline_source_and_wait_override() {
        let renderer = FakeHtmlRenderer::default();
        let render_calls = renderer.calls.clone();
        let backend = MockPrintBackend::default();
        let print_calls = backend.calls.clone();
        let state = AgentState::with_printing_and_html_renderer(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
            Arc::new(renderer),
        );
        let mut job = job_with("raw-html-job", SupportedFormat::RawHtml, "", 2, None);
        job.file_url = None;
        job.html = Some("<h1>Label</h1>".to_string());
        job.renderer = Some(crate::protocol::RendererKind::Browser);
        job.wait_ms = Some(2_400);

        process_job(&state, queued_job(job)).await;

        let requests = render_calls.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert!(matches!(
            &requests[0].source,
            HtmlSource::Inline(html) if html == "<h1>Label</h1>"
        ));
        assert_eq!(requests[0].wait_ms, 2_400);
        assert_eq!(requests[0].renderer, crate::protocol::RendererKind::Browser);
        drop(requests);
        assert_eq!(print_calls.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn process_html_render_failure_cleans_up_pdf_and_logs_failure() {
        let renderer = FakeHtmlRenderer {
            fail_after_write: true,
            ..FakeHtmlRenderer::default()
        };
        let render_calls = renderer.calls.clone();
        let backend = MockPrintBackend::default();
        let print_calls = backend.calls.clone();
        let state = AgentState::with_printing_and_html_renderer(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
            Arc::new(renderer),
        );
        let queued = queued_job(job_with(
            "html-render-failure",
            SupportedFormat::Html,
            "https://example.com/fails",
            1,
            None,
        ));

        process_job(&state, queued).await;

        {
            let requests = render_calls.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert!(!requests[0].output_path.exists());
        }
        assert!(print_calls.lock().unwrap().is_empty());
        let logs = state.logs.lock().await.recent();
        assert!(logs.iter().any(|entry| {
            entry.status == JobStatus::Failed && entry.message == "HTML navigation failed"
        }));
    }

    #[tokio::test]
    async fn process_html_submission_failure_cleans_up_pdf() {
        let renderer = FakeHtmlRenderer::default();
        let render_calls = renderer.calls.clone();
        let backend = MockPrintBackend {
            print_error: true,
            ..MockPrintBackend::default()
        };
        let state = AgentState::with_printing_and_html_renderer(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
            Arc::new(renderer),
        );
        let queued = queued_job(job_with(
            "html-submission-failure",
            SupportedFormat::Html,
            "https://example.com/submit-fails",
            1,
            None,
        ));

        process_job(&state, queued).await;

        {
            let requests = render_calls.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert!(!requests[0].output_path.exists());
        }
        let logs = state.logs.lock().await.recent();
        assert!(logs.iter().any(|entry| {
            entry.status == JobStatus::Failed && entry.message == "print submission failed"
        }));
    }

    #[tokio::test]
    async fn process_job_logs_failed_without_panicking_when_printer_or_paper_is_missing() {
        let mut missing_printer_config = AgentConfig::default();
        missing_printer_config.printing.default_paper = Some(EffectivePaper {
            width_mm: 80.0,
            height_mm: 50.0,
        });
        let missing_printer_state = AgentState::with_printing(
            missing_printer_config,
            Box::new(MockPrintBackend::default()),
        );

        process_job(
            &missing_printer_state,
            queued_job(job_with(
                "missing-printer",
                SupportedFormat::Pdf,
                "http://127.0.0.1/file.pdf",
                1,
                None,
            )),
        )
        .await;

        let printer_logs = missing_printer_state.logs.lock().await.recent();
        assert!(printer_logs
            .iter()
            .any(|entry| entry.status == JobStatus::Failed
                && entry.message.contains("printer not configured")));

        let missing_paper_config = config_with_defaults(None);
        let missing_paper_state =
            AgentState::with_printing(missing_paper_config, Box::new(MockPrintBackend::default()));

        process_job(
            &missing_paper_state,
            queued_job(job_with(
                "missing-paper",
                SupportedFormat::Pdf,
                "http://127.0.0.1/file.pdf",
                1,
                None,
            )),
        )
        .await;

        let paper_logs = missing_paper_state.logs.lock().await.recent();
        assert!(paper_logs
            .iter()
            .any(|entry| entry.status == JobStatus::Failed
                && entry.message.contains("paper not configured")));
    }

    #[tokio::test]
    async fn remote_process_job_creates_remote_status_events() {
        let mut missing_printer_config = AgentConfig::default();
        missing_printer_config.printing.default_paper = Some(EffectivePaper {
            width_mm: 80.0,
            height_mm: 50.0,
        });
        let store = RemoteStore::open_in_memory().unwrap();
        let state = AgentState::with_printing(
            missing_printer_config,
            Box::new(MockPrintBackend::default()),
        )
        .with_remote_store(store);
        let queued = QueuedJob {
            attempt_id: uuid::Uuid::now_v7().to_string(),
            request_id: "REQ-001".to_string(),
            batch_id: None,
            job: job_with(
                "JOB-001",
                SupportedFormat::Pdf,
                "http://127.0.0.1/file.pdf",
                1,
                None,
            ),
            html_local_origin: None,
            remote: true,
            remote_device_id: None,
            remote_target: "test".into(),
        };

        process_job(&state, queued).await;

        let events = state
            .remote_store
            .as_ref()
            .unwrap()
            .pending_status_events("9999-01-01T00:00:00Z", 10)
            .unwrap();
        assert_eq!(events.len(), 2);
        assert!(events
            .iter()
            .any(|event| event.status == RemoteReportStatus::Accepted));
        assert!(events
            .iter()
            .any(|event| event.status == RemoteReportStatus::Failed));
    }

    #[test]
    fn remote_status_for_job_status_maps_submitted_to_success() {
        assert_eq!(
            super::remote_status_for_job_status(JobStatus::Submitted),
            Some(RemoteReportStatus::Success)
        );
    }

    #[test]
    fn remote_status_for_job_status_ignores_completed_and_unknown() {
        assert_eq!(
            super::remote_status_for_job_status(JobStatus::Completed),
            None
        );
        assert_eq!(
            super::remote_status_for_job_status(JobStatus::Unknown),
            None
        );
    }

    #[tokio::test]
    async fn process_downloaded_job_prints_pdf_with_mock_backend() {
        let pdf_path = temp_path("worker-pdf-source.tmp");
        let _ = fs::remove_file(&pdf_path);
        let pdf_output_path = pdf_path.with_extension("pdf");
        let _ = fs::remove_file(&pdf_output_path);
        fs::write(&pdf_path, b"%PDF-1.7\n%%EOF").unwrap();

        let backend = MockPrintBackend::default();
        let calls = backend.calls.clone();
        let state = AgentState::with_printing(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
        );
        let mut queued = queued_job(job_with(
            "pdf-job",
            SupportedFormat::Pdf,
            "http://127.0.0.1/file.pdf",
            3,
            None,
        ));
        queued.job.duplex = Some(Duplex::LongEdge);
        queued.job.color_mode = Some(ColorMode::Monochrome);
        let config = state.config.read().await.clone();
        let options = resolve_print_options(&queued, &config).unwrap();

        super::print_downloaded_file(&state, &queued, &options, &pdf_path)
            .await
            .unwrap();

        {
            let calls = calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].options.copies, 3);
            assert_eq!(calls[0].options.duplex, Duplex::LongEdge);
            assert_eq!(calls[0].options.color_mode, ColorMode::Monochrome);
            assert_eq!(calls[0].options.paper.width_mm, 80.0);
            assert_eq!(calls[0].path.extension().unwrap(), "pdf");
            assert!(calls[0].path_bytes.starts_with(b"%PDF-"));
        }

        let logs = state.logs.lock().await.recent();
        assert!(logs
            .iter()
            .any(|entry| entry.status == JobStatus::Submitted));
        let _ = fs::remove_file(&pdf_path);
        let _ = fs::remove_file(&pdf_output_path);
    }

    #[tokio::test]
    async fn profile_test_uses_unsaved_draft_and_preserves_local_config() {
        let cfg = config_with_defaults(Some(default_paper()));
        let backend = MockPrintBackend::default();
        let calls = backend.calls.clone();
        let state = AgentState::with_printing(cfg.clone(), Box::new(backend));
        let draft=serde_json::from_str(r#"{"id":"a","name":"试印","printer_name":"Label","paper":{"width_mm":60,"height_mm":40},"orientation":"portrait","scale":"actual","color_mode":"color"}"#).unwrap();
        crate::test_print::print_profile(&state, draft)
            .await
            .unwrap();
        assert_eq!(state.config.read().await.printing, cfg.printing);
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].options.printer_name, "Label");
        assert_eq!(calls[0].options.color_mode, ColorMode::Color);
        assert_eq!(calls[0].options.paper.width_mm, 40.);
        assert!(!calls[0].path.exists());
    }

    #[tokio::test]
    async fn profile_snapshot_reaches_pdf_backend_and_history_after_removal() {
        use serde_json::json;
        let mut cfg = config_with_defaults(Some(default_paper()));
        cfg.printing.profiles=serde_json::from_value(json!([{"id":"label","name":"标签","printer_name":"Label","paper":{"width_mm":60,"height_mm":40},"color_mode":"monochrome","scale":"shrink"}])).unwrap();
        let backend = MockPrintBackend::default();
        let calls = backend.calls.clone();
        let state = AgentState::with_printing(cfg, Box::new(backend))
            .with_task_history_store(TaskHistoryStore::open_in_memory().unwrap());
        let mut job = pdf_job();
        job.profile = Some("Label".into());
        job.copies = Some(3);
        crate::profiles::prepare(&state, std::slice::from_mut(&mut job))
            .await
            .unwrap();
        state.config.write().await.printing.profiles.clear();
        process_job(&state, queued_job(job)).await;
        let calls = calls.lock().unwrap();
        assert_eq!(calls[0].options.printer_name, "Label");
        assert_eq!(calls[0].options.color_mode, ColorMode::Monochrome);
        let jobs = state
            .task_history
            .as_ref()
            .unwrap()
            .recent_jobs(10)
            .unwrap();
        assert_eq!(jobs[0].copies, Some(3));
        let profile = jobs[0].profile.as_ref().unwrap();
        assert_eq!(profile["scale"], "shrink");
        assert_eq!(profile["name"], "标签");
    }

    #[tokio::test]
    async fn process_downloaded_job_keeps_submitted_status_when_tracking_is_unsupported() {
        let pdf_path = temp_path("worker-history-source.tmp");
        let _ = fs::remove_file(&pdf_path);
        let pdf_output_path = pdf_path.with_extension("pdf");
        let _ = fs::remove_file(&pdf_output_path);
        fs::write(&pdf_path, b"%PDF-1.7\n%%EOF").unwrap();

        let state = AgentState::with_printing(
            config_with_defaults(Some(default_paper())),
            Box::new(MockPrintBackend::default()),
        )
        .with_task_history_store(TaskHistoryStore::open_in_memory().unwrap());
        let queued = queued_job(job_with(
            "print-ok",
            SupportedFormat::Pdf,
            "http://127.0.0.1/file.pdf",
            2,
            None,
        ));
        let config = state.config.read().await.clone();
        let options = resolve_print_options(&queued, &config).unwrap();

        super::push_log(&state, &queued, JobStatus::Queued, "queued").await;
        crate::tracking::queued(&state, &queued).await;
        super::print_downloaded_file(&state, &queued, &options, &pdf_path)
            .await
            .unwrap();

        let jobs = state
            .task_history
            .as_ref()
            .unwrap()
            .recent_jobs(500)
            .unwrap();
        assert_eq!(jobs[0].current_status, TaskHistoryStatus::Submitted);
        assert!(jobs[0].finished_at.is_none());
        assert_eq!(
            jobs[0].tracking.as_ref().unwrap().tracking,
            print_bridge_core::tracking::Tracking::Unsupported
        );
        assert_eq!(jobs[0].printer_name.as_deref(), Some("Printer A"));
        assert_eq!(jobs[0].paper_name.as_deref(), Some("80 x 50 mm"));
        assert_eq!(jobs[0].copies, Some(2));
        let events = state
            .task_history
            .as_ref()
            .unwrap()
            .events_for_job("print-ok")
            .unwrap();
        assert!(events
            .iter()
            .any(|event| event.status == TaskHistoryStatus::Submitted));
        assert!(!events
            .iter()
            .any(|event| event.status == TaskHistoryStatus::Unknown));

        let _ = fs::remove_file(&pdf_path);
        let _ = fs::remove_file(&pdf_output_path);
    }

    #[tokio::test]
    async fn remote_downloaded_job_does_not_report_tracking_failure_after_submitted() {
        let pdf_path = temp_path("worker-remote-success-source.tmp");
        let _ = fs::remove_file(&pdf_path);
        let pdf_output_path = pdf_path.with_extension("pdf");
        let _ = fs::remove_file(&pdf_output_path);
        fs::write(&pdf_path, b"%PDF-1.7\n%%EOF").unwrap();

        let backend = MockPrintBackend {
            tracking_outcome: Some(PrintTrackingOutcome::Failed {
                message: "system queue failed after submission".to_string(),
            }),
            ..MockPrintBackend::default()
        };
        let state = AgentState::with_printing(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
        )
        .with_remote_store(RemoteStore::open_in_memory().unwrap());
        let mut queued = queued_job(job_with(
            "remote-print-ok",
            SupportedFormat::Pdf,
            "http://127.0.0.1/file.pdf",
            1,
            None,
        ));
        queued.remote = true;
        let config = state.config.read().await.clone();
        let options = resolve_print_options(&queued, &config).unwrap();

        super::push_log(&state, &queued, JobStatus::Queued, "queued").await;
        super::print_downloaded_file(&state, &queued, &options, &pdf_path)
            .await
            .unwrap();

        let events = state
            .remote_store
            .as_ref()
            .unwrap()
            .pending_status_events("9999-01-01T00:00:00Z", 10)
            .unwrap();
        assert_eq!(events.len(), 2);
        assert!(events
            .iter()
            .any(|event| event.status == RemoteReportStatus::Accepted));
        assert!(events
            .iter()
            .any(|event| event.status == RemoteReportStatus::Success));
        assert!(!events
            .iter()
            .any(|event| event.status == RemoteReportStatus::Failed));

        let _ = fs::remove_file(&pdf_path);
        let _ = fs::remove_file(&pdf_output_path);
    }

    #[tokio::test]
    async fn process_downloaded_job_converts_image_to_pdf_before_printing() {
        let image_path = temp_path("worker-image-source.tmp");
        let _ = fs::remove_file(&image_path);
        let image = ImageBuffer::from_pixel(2, 1, Rgb([255_u8, 0, 0]));
        image
            .save_with_format(&image_path, ImageFormat::Png)
            .unwrap();

        let backend = MockPrintBackend::default();
        let calls = backend.calls.clone();
        let state = AgentState::with_printing(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
        );
        let queued = queued_job(job_with(
            "image-job",
            SupportedFormat::Png,
            "http://127.0.0.1/file.png",
            1,
            None,
        ));
        let config = state.config.read().await.clone();
        let options = resolve_print_options(&queued, &config).unwrap();

        super::print_downloaded_file(&state, &queued, &options, &image_path)
            .await
            .unwrap();

        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].path_bytes.starts_with(b"%PDF-"));
        let _ = fs::remove_file(&image_path);
    }

    #[tokio::test]
    async fn process_downloaded_job_rejects_format_mismatch() {
        let image_path = temp_path("worker-format-mismatch.png");
        let _ = fs::remove_file(&image_path);
        let image = ImageBuffer::from_pixel(2, 1, Rgb([255_u8, 0, 0]));
        image.save(&image_path).unwrap();

        let backend = MockPrintBackend::default();
        let calls = backend.calls.clone();
        let state = AgentState::with_printing(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
        );
        let queued = queued_job(job_with(
            "format-mismatch",
            SupportedFormat::Pdf,
            "http://127.0.0.1/file.pdf",
            1,
            None,
        ));
        let config = state.config.read().await.clone();
        let options = resolve_print_options(&queued, &config).unwrap();

        let error = super::print_downloaded_file(&state, &queued, &options, &image_path)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("format mismatch"));
        assert!(calls.lock().unwrap().is_empty());
        let _ = fs::remove_file(&image_path);
    }

    #[tokio::test]
    async fn process_downloaded_job_rejects_office_format_mismatch() {
        let xlsx_path = temp_path("worker-office-mismatch.xlsx");
        let _ = fs::remove_file(&xlsx_path);
        write_zip(&xlsx_path, &["xl/workbook.xml"]);

        let backend = MockPrintBackend::default();
        let calls = backend.calls.clone();
        let state = AgentState::with_printing(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
        );
        let queued = queued_job(job_with(
            "office-format-mismatch",
            SupportedFormat::Docx,
            "http://127.0.0.1/file.xlsx",
            1,
            None,
        ));
        let config = state.config.read().await.clone();
        let options = resolve_print_options(&queued, &config).unwrap();

        let error = super::print_downloaded_file(&state, &queued, &options, &xlsx_path)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("format mismatch"));
        assert!(calls.lock().unwrap().is_empty());
        let _ = fs::remove_file(&xlsx_path);
    }

    #[tokio::test]
    async fn process_downloaded_job_reports_office_conversion_failure() {
        let docx_path = temp_path("worker-office-convert-fails.docx");
        let _ = fs::remove_file(&docx_path);
        let pdf_output_path = docx_path.with_extension("pdf");
        let _ = fs::remove_file(&pdf_output_path);
        write_zip(&docx_path, &["word/document.xml"]);

        let backend = MockPrintBackend::default();
        let calls = backend.calls.clone();
        let state = AgentState::with_printing(
            config_with_defaults(Some(default_paper())),
            Box::new(backend),
        );
        let queued = queued_job(job_with(
            "office-convert-fails",
            SupportedFormat::Docx,
            "http://127.0.0.1/file.docx",
            1,
            None,
        ));
        let config = state.config.read().await.clone();
        let options = resolve_print_options(&queued, &config).unwrap();

        let error = super::print_downloaded_file(&state, &queued, &options, &docx_path)
            .await
            .unwrap_err();

        assert!(matches!(error, ProcessJobError::OfficeConvert(_)));
        assert!(calls.lock().unwrap().is_empty());
        let _ = fs::remove_file(&docx_path);
        let _ = fs::remove_file(&pdf_output_path);
    }

    #[derive(Default)]
    struct MockPrintBackend {
        hold_first_raw: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        calls: Arc<Mutex<Vec<PrintCall>>>,
        raw_calls: Arc<Mutex<Vec<RawPrintCall>>>,
        tracking_outcome: Option<PrintTrackingOutcome>,
        print_error: bool,
    }

    struct PrintCall {
        path: PathBuf,
        path_bytes: Vec<u8>,
        options: PrintOptions,
    }

    struct RawPrintCall {
        data: Vec<u8>,
        options: RawPrintOptions,
    }

    impl PrintBackend for MockPrintBackend {
        fn list_printers(&self) -> PrintResult<Vec<PrinterInfo>> {
            Ok(vec![PrinterInfo::new("Label".into(), false)])
        }

        fn list_papers(&self, _printer_name: &str) -> PrintResult<Vec<PaperInfo>> {
            Ok(vec![])
        }

        fn print_pdf(&self, path: &Path, options: &PrintOptions) -> PrintResult<PrintSubmission> {
            self.calls.lock().unwrap().push(PrintCall {
                path: path.to_path_buf(),
                path_bytes: fs::read(path).unwrap(),
                options: options.clone(),
            });
            if self.print_error {
                return Err(crate::printing::PrintError::CommandFailed {
                    command: "fake-print".to_string(),
                    message: "fake print submission failed".to_string(),
                });
            }
            Ok(mock_submission())
        }

        fn print_raw(
            &self,
            data: &[u8],
            options: &RawPrintOptions,
        ) -> PrintResult<PrintSubmission> {
            self.raw_calls.lock().unwrap().push(RawPrintCall {
                data: data.to_vec(),
                options: options.clone(),
            });
            let wait = self.hold_first_raw.lock().unwrap().take();
            if let Some(wait) = wait {
                let _ = wait.recv_timeout(std::time::Duration::from_secs(5));
            }
            Ok(mock_submission())
        }

        fn track_submission(
            &self,
            _submission: &PrintSubmission,
            _options: &PrintOptions,
        ) -> PrintTrackingOutcome {
            self.tracking_outcome
                .clone()
                .unwrap_or_else(|| PrintTrackingOutcome::Unknown {
                    message: "platform does not provide trackable print status".to_string(),
                })
        }
    }

    fn mock_submission() -> PrintSubmission {
        PrintSubmission {
            submitted_at: "2026-07-06T00:00:00Z".to_string(),
            backend: "mock".to_string(),
            system_job_id: None,
            tracking_supported: false,
        }
    }

    fn queued_job(job: PrintJobInput) -> QueuedJob {
        QueuedJob {
            attempt_id: uuid::Uuid::now_v7().to_string(),
            request_id: "request-1".to_string(),
            batch_id: None,
            job,
            html_local_origin: None,
            remote: false,
            remote_device_id: None,
            remote_target: String::new(),
        }
    }

    fn job_with(
        job_id: &str,
        format: SupportedFormat,
        file_url: &str,
        copies: u16,
        paper: Option<EffectivePaper>,
    ) -> PrintJobInput {
        PrintJobInput {
            job_id: job_id.to_string(),
            format,
            printer_name: None,
            file_url: Some(file_url.to_string()),
            data_base64: None,
            html: None,
            renderer: None,
            wait_ms: None,
            duplex: None,
            color_mode: None,
            profile: None,
            resolved_profile: None,
            copies: Some(copies),
            paper,
        }
    }

    fn pdf_job() -> PrintJobInput {
        let mut pdf = job_with(
            "pdf",
            SupportedFormat::Pdf,
            "data:application/pdf;base64,JVBERi0xLjcKJSVFT0Y=",
            1,
            None,
        );
        pdf.printer_name = Some("PDF printer".into());
        pdf
    }

    fn raw_job_with(job_id: &str, data_base64: &str) -> PrintJobInput {
        PrintJobInput {
            job_id: job_id.to_string(),
            format: SupportedFormat::Raw,
            printer_name: None,
            file_url: None,
            data_base64: Some(data_base64.to_string()),
            html: None,
            renderer: None,
            wait_ms: None,
            duplex: None,
            color_mode: None,
            profile: None,
            resolved_profile: None,
            copies: None,
            paper: None,
        }
    }

    #[derive(Default)]
    struct FakeHtmlRenderer {
        release: Option<Arc<tokio::sync::Notify>>,
        calls: Arc<Mutex<Vec<HtmlRenderRequest>>>,
        fail_after_write: bool,
    }

    impl HtmlRenderer for FakeHtmlRenderer {
        fn render(&self, request: HtmlRenderRequest) -> HtmlRenderFuture {
            let calls = self.calls.clone();
            let fail_after_write = self.fail_after_write;
            let release = self.release.clone();
            Box::pin(async move {
                calls.lock().unwrap().push(request.clone());
                if let Some(release) = release {
                    release.notified().await;
                }
                fs::write(&request.output_path, b"%PDF-1.7\n%%EOF")?;
                if fail_after_write {
                    return Err(HtmlRenderError::Navigation {
                        message: "fake render failed".to_string(),
                    });
                }
                Ok(HtmlRenderResult {
                    renderer: "fake-html",
                    output_path: request.output_path,
                })
            })
        }
    }

    fn config_with_defaults(default_paper: Option<EffectivePaper>) -> AgentConfig {
        AgentConfig {
            printing: PrintingConfig {
                profiles: vec![],
                track_jobs: true,
                report_job_status: false,
                default_printer: Some("Printer A".to_string()),
                default_paper,
                default_copies: 1,
                #[cfg(windows)]
                bitmap_printers: Vec::new(),
            },
            ..AgentConfig::default()
        }
    }

    fn default_paper() -> EffectivePaper {
        EffectivePaper {
            width_mm: 80.0,
            height_mm: 50.0,
        }
    }

    fn temp_path(file_name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "print-bridge-queue-worker-test-{}-{file_name}",
            std::process::id()
        ))
    }

    fn write_zip(path: &Path, entries: &[&str]) {
        let file = fs::File::create(path).unwrap();
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default();
        for entry in entries {
            zip.start_file(entry, options).unwrap();
            zip.write_all(b"<xml/>").unwrap();
        }
        zip.finish().unwrap();
    }
}
