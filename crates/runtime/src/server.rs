use crate::{
    config::AgentConfig,
    ip_whitelist::is_client_ip_allowed,
    logs::TaskLogEntry,
    printing::PrintError,
    protocol::{
        is_allowed_origin, validate_html_file_url, ClientMessage, ErrorCode, JobStatus,
        JobValidationError, PrintJobInput, PrinterDetails, ServerMessage, SupportedFormat,
    },
    queue::QueueError,
    state::AgentState,
};
use axum::{
    extract::{
        connect_info::ConnectInfo,
        ws::{Message, WebSocket, WebSocketUpgrade},
        Request, State,
    },
    http::{header::ORIGIN, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use futures_util::{SinkExt, StreamExt};
use print_bridge_core::printing::Duplex;
use std::{
    collections::{HashMap, HashSet},
    net::{AddrParseError, IpAddr, SocketAddr},
    str::FromStr,
};
use thiserror::Error;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
const BIND_HOST: &str = "0.0.0.0";

/// 绑定或启动本地服务时可能出现的错误。
#[derive(Debug, Error)]
pub enum ServerError {
    #[error("server bind failed: {0}")]
    Bind(#[from] std::io::Error),
    #[error("invalid server address: {0}")]
    InvalidAddress(#[from] AddrParseError),
}

/// 构建只暴露 PrintBridge WebSocket 协议的网络路由。
pub fn router(state: AgentState) -> Router {
    Router::new()
        .route("/ws", get(ws_handler))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            ip_whitelist_middleware,
        ))
        .with_state(state)
}

/// 解析服务绑定地址。Agent 固定监听所有网卡，供局域网客户端连接。
pub fn configured_addr(config: &AgentConfig) -> Result<SocketAddr, AddrParseError> {
    SocketAddr::from_str(&format!("{}:{}", BIND_HOST, config.service.port))
}

/// 在当前任务中运行本地服务。
pub async fn bind_listener(config: &AgentConfig) -> Result<(SocketAddr, TcpListener), ServerError> {
    let addr = configured_addr(config)?;
    let listener = TcpListener::bind(addr).await?;
    let addr = listener.local_addr()?;
    Ok((addr, listener))
}

/// 使用已经绑定的监听器运行本地服务。
pub async fn serve_listener(state: AgentState, listener: TcpListener) -> Result<(), ServerError> {
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await?;
    Ok(())
}

/// 使用已经绑定的监听器运行服务，收到取消信号后优雅停止。
pub async fn serve_listener_until(
    state: AgentState,
    listener: TcpListener,
    shutdown: CancellationToken,
) -> Result<(), ServerError> {
    axum::serve(
        listener,
        router(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown.cancelled_owned())
    .await?;
    Ok(())
}

/// 在当前任务中运行本地服务。
pub async fn run_server(state: AgentState) -> Result<(), ServerError> {
    let config = state.config.read().await.clone();
    let (_, listener) = bind_listener(&config).await?;
    serve_listener(state, listener).await
}

/// 把允许的浏览器连接升级为 PrintBridge WebSocket 协议。
async fn ws_handler(
    State(state): State<AgentState>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let origin = headers
        .get(ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if !is_ws_origin_allowed(&state, origin.as_deref()).await {
        return StatusCode::FORBIDDEN.into_response();
    }

    ws.on_upgrade(move |socket| handle_socket(state, socket, origin))
}

/// 检查 WebSocket 请求 Origin 是否被当前配置允许。
pub async fn is_ws_origin_allowed(state: &AgentState, origin: Option<&str>) -> bool {
    let config = state.config.read().await;
    is_allowed_origin(origin, &config.security.allowed_origins)
}

/// 检查客户端 IP 是否被当前配置允许。
pub async fn is_client_ip_allowed_for_state(state: &AgentState, client_ip: IpAddr) -> bool {
    let config = state.config.read().await;
    is_client_ip_allowed(client_ip, &config.security.allowed_ips)
}

/// 在所有 HTTP/WebSocket 路由前拦截未进入 IP 白名单的客户端。
async fn ip_whitelist_middleware(
    State(state): State<AgentState>,
    request: Request,
    next: Next,
) -> Response {
    let Some(ConnectInfo(addr)) = request.extensions().get::<ConnectInfo<SocketAddr>>() else {
        return next.run(request).await;
    };

    if is_client_ip_allowed_for_state(&state, addr.ip()).await {
        next.run(request).await
    } else {
        client_ip_error_response()
    }
}

/// 构造客户端 IP 未进入白名单时的 HTTP 错误响应。
fn client_ip_error_response() -> Response {
    StatusCode::FORBIDDEN.into_response()
}

/// 处理单个 WebSocket 连接，并只转发该连接接受的任务。
async fn handle_socket(state: AgentState, socket: WebSocket, origin: Option<String>) {
    let (mut sender, mut receiver) = socket.split();
    let mut status_events = state.subscribe_status_events();
    // 每个浏览器连接只接收自己提交任务的状态事件。
    let mut accepted_job_ids = HashSet::new();
    let mut tracking = state.monitor.events.subscribe();
    let mut subscribed = false;
    let mut attempts = HashSet::new();

    loop {
        tokio::select! {
            _ = state.monitor.stop.cancelled() => break,
            result = receiver.next() => {
                let Some(result) = result else {
                    break;
                };
                let message = match result {
                    Ok(message) => message,
                    Err(error) => {
                        log::debug!("websocket receive failed: {error}");
                        break;
                    }
                };

                let outcome = match message {
                    Message::Text(text) => handle_client_text(&state, &text, origin.as_deref()).await,
                    Message::Ping(payload) => {
                        if sender.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    Message::Close(_) => break,
                    _ => continue,
                };

                if let ServerMessage::TrackingSubscription { enabled, .. } = &outcome.response {
                    subscribed = *enabled;
                }
                attempts.extend(outcome.attempts);
                accepted_job_ids.extend(outcome.accepted_job_ids);
                match serde_json::to_string(&outcome.response) {
                    Ok(json) => {
                        if sender.send(Message::Text(json.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        log::error!(
                            "websocket response serialization failed: {error}"
                        );
                        break;
                    }
                }
            }
            detail = tracking.recv() => {
                let Ok(event) = detail else { continue };
                if !attempts.contains(&event.attempt_id) { continue; }
                if event.tracking != print_bridge_core::tracking::Tracking::Active {
                    attempts.remove(&event.attempt_id);
                }
                if subscribed {
                    let response = ServerMessage::JobTracking { event: Box::new(event) };
                    let Ok(json) = serde_json::to_string(&response) else { continue };
                    if sender.send(Message::Text(json.into())).await.is_err() { break; }
                }
            }
            event = status_events.recv() => {
                match event {
                    Ok(entry) => {
                        let Some(response) = status_message_for_connection(&entry, &accepted_job_ids) else {
                            continue;
                        };
                        match serde_json::to_string(&response) {
                            Ok(json) => {
                                if sender.send(Message::Text(json.into())).await.is_err() {
                                    break;
                                }
                            }
                            Err(error) => {
                                log::error!(
                                    "websocket status serialization failed: {error}"
                                );
                                break;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        log::debug!(
                            "websocket status receiver skipped {skipped} events"
                        );
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}

/// 单条客户端消息的处理结果，包含新绑定到该 socket 的任务。
struct ClientTextOutcome {
    response: ServerMessage,
    accepted_job_ids: Vec<String>,
    attempts: Vec<String>,
}

impl ClientTextOutcome {
    /// 构造未接受新任务的响应结果。
    fn response(response: ServerMessage) -> Self {
        Self {
            response,
            accepted_job_ids: Vec::new(),
            attempts: vec![],
        }
    }
}

/// 解析单条客户端文本帧，并返回协议响应。
async fn handle_client_text(
    state: &AgentState,
    text: &str,
    origin: Option<&str>,
) -> ClientTextOutcome {
    let message = match serde_json::from_str::<ClientMessage>(text) {
        Ok(message) => message,
        Err(error) => {
            return ClientTextOutcome::response(ServerMessage::Error {
                request_id: None,
                error_code: ErrorCode::InvalidMessage,
                message: error.to_string(),
            });
        }
    };

    let request_id = match &message {
        ClientMessage::GetProfiles { request_id }
        | ClientMessage::Print { request_id, .. }
        | ClientMessage::PrintBatch { request_id, .. } => request_id.clone(),
        _ => return handle_message(state, message, origin).await,
    };
    // 枚举、等待驱动槽位以及混合批次的全部预检共用一次 SDK 时间预算。
    tokio::time::timeout_at(preflight_deadline(), handle_message(state, message, origin))
        .await
        .unwrap_or_else(|_| {
            ClientTextOutcome::response(ServerMessage::Error {
                request_id: Some(request_id),
                error_code: ErrorCode::PrintFailed,
                message: "Printer preflight timed out".into(),
            })
        })
}

/// 处理已解析的请求，取得队列锁后同步完成入队和响应。
async fn handle_message(
    state: &AgentState,
    message: ClientMessage,
    origin: Option<&str>,
) -> ClientTextOutcome {
    match message {
        ClientMessage::SubscribeJobTracking {
            request_id,
            enabled,
        } => ClientTextOutcome::response(ServerMessage::TrackingSubscription {
            request_id,
            enabled,
        }),
        ClientMessage::Ping { time } => ClientTextOutcome::response(ServerMessage::Pong {
            time,
            agent_status: "ready".to_string(),
            agent_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            capabilities: Some(serde_json::json!({"printProfiles":true})),
        }),
        ClientMessage::GetProfiles { request_id } => {
            let profiles = state.config.read().await.printing.profiles.clone();
            ClientTextOutcome::response(match crate::profiles::inspect(state, &profiles).await {
                Ok(profiles) => ServerMessage::Profiles {
                    request_id,
                    profiles,
                },
                Err(error_code) => ServerMessage::Error {
                    request_id: Some(request_id),
                    error_code,
                    message: "Cannot enumerate printers".into(),
                },
            })
        }
        ClientMessage::GetPrintersList { request_id } => match state.printing.list_printers() {
            Ok(mut printers) => {
                if let Some(default_printer) =
                    state.config.read().await.printing.default_printer.clone()
                {
                    for printer in &mut printers {
                        printer.is_default = printer.name == default_printer;
                    }
                }

                ClientTextOutcome::response(ServerMessage::PrintersList {
                    request_id,
                    printers,
                })
            }
            Err(error) => {
                ClientTextOutcome::response(print_error_response(Some(request_id), error))
            }
        },
        ClientMessage::GetPrinterInfo {
            request_id,
            printer_name,
        } => {
            let printer = match state.printing.list_printers() {
                Ok(printers) => printers
                    .into_iter()
                    .find(|printer| printer.name == printer_name),
                Err(error) => {
                    return ClientTextOutcome::response(print_error_response(
                        Some(request_id),
                        error,
                    ));
                }
            };

            let Some(printer) = printer else {
                return ClientTextOutcome::response(print_error_response(
                    Some(request_id),
                    PrintError::PrinterNotFound(printer_name),
                ));
            };

            let papers = match state.printing.list_papers(&printer.name) {
                Ok(papers) => papers,
                Err(error) => {
                    return ClientTextOutcome::response(print_error_response(
                        Some(request_id),
                        error,
                    ));
                }
            };
            let trays = match state.printing.list_trays(&printer.name) {
                Ok(trays) => trays,
                Err(error) => {
                    return ClientTextOutcome::response(print_error_response(
                        Some(request_id),
                        error,
                    ));
                }
            };
            let media_types = match state.printing.list_media_types(&printer.name) {
                Ok(media_types) => media_types,
                Err(error) => {
                    return ClientTextOutcome::response(print_error_response(
                        Some(request_id),
                        error,
                    ));
                }
            };

            let duplex_modes = query_duplex_modes(state, &printer.name, None, preflight_deadline())
                .await
                .unwrap_or_default();
            ClientTextOutcome::response(ServerMessage::PrinterInfo {
                request_id,
                printer: PrinterDetails {
                    name: printer.name,
                    is_default: printer.is_default,
                    dpi: printer.dpi,
                    port: printer.port,
                    is_local: printer.is_local,
                    is_network: printer.is_network,
                    is_virtual: printer.is_virtual,
                    papers,
                    trays,
                    media_types,
                    duplex_modes,
                },
            })
        }
        ClientMessage::GetPrintQueue { request_id } => {
            let jobs = state.queue.lock().await.snapshot();

            ClientTextOutcome::response(ServerMessage::PrintQueue { request_id, jobs })
        }
        ClientMessage::Print {
            request_id,
            mut job,
        } => {
            if let Err(error_code) =
                crate::profiles::prepare(state, std::slice::from_mut(&mut job)).await
            {
                return ClientTextOutcome::response(ServerMessage::Error {
                    request_id: Some(request_id),
                    error_code,
                    message: format!("Print preflight: {error_code:?}"),
                });
            }
            let max_file_size_mb = state.config.read().await.limits.max_file_size_mb;
            if let Err(error) = job.validate_for_acceptance(max_file_size_mb) {
                return ClientTextOutcome::response(job_validation_error_response(
                    Some(request_id),
                    error,
                ));
            }
            let html_local_origin = match html_local_origin(std::slice::from_ref(&job), origin) {
                Ok(origin) => origin,
                Err(message) => {
                    return ClientTextOutcome::response(invalid_message_response(
                        Some(request_id),
                        message,
                    ))
                }
            };

            if let Err(error) = check_duplex(state, std::slice::from_ref(&job)).await {
                return ClientTextOutcome::response(print_error_response(Some(request_id), error));
            }
            let job_id = job.job_id.clone();
            let mut queue = state.queue.lock().await;
            let result =
                queue.accept_job_with_html_local_origin(request_id.clone(), job, html_local_origin);
            match result {
                Ok(()) => {
                    state.queue_notify.notify_one();
                    ClientTextOutcome {
                        accepted_job_ids: vec![job_id.clone()],
                        attempts: queue.last_attempts(1),
                        response: ServerMessage::JobStatus {
                            request_id: Some(request_id),
                            job_id,
                            status: JobStatus::Queued,
                            error_code: None,
                            message: Some("queued".to_string()),
                        },
                    }
                }
                Err(error) => {
                    ClientTextOutcome::response(queue_error_response(Some(request_id), error))
                }
            }
        }
        ClientMessage::PrintBatch {
            request_id,
            batch_id,
            mut jobs,
        } => {
            let max_batch_jobs = state.config.read().await.limits.max_batch_jobs;
            if jobs.len() > max_batch_jobs {
                return ClientTextOutcome::response(ServerMessage::Error {
                    request_id: Some(request_id),
                    error_code: ErrorCode::BatchTooLarge,
                    message: "batch contains too many jobs".to_string(),
                });
            }
            let max_file_size_mb = state.config.read().await.limits.max_file_size_mb;
            if let Err(error_code) = crate::profiles::prepare(state, &mut jobs).await {
                return ClientTextOutcome::response(ServerMessage::Error {
                    request_id: Some(request_id),
                    error_code,
                    message: format!("Print preflight: {error_code:?}"),
                });
            }
            for job in &jobs {
                if let Err(error) = job.validate_for_acceptance(max_file_size_mb) {
                    return ClientTextOutcome::response(job_validation_error_response(
                        Some(request_id),
                        error,
                    ));
                }
            }
            let html_local_origin = match html_local_origin(&jobs, origin) {
                Ok(origin) => origin,
                Err(message) => {
                    return ClientTextOutcome::response(invalid_message_response(
                        Some(request_id),
                        message,
                    ))
                }
            };

            if let Err(error) = check_duplex(state, &jobs).await {
                return ClientTextOutcome::response(print_error_response(Some(request_id), error));
            }

            // 保存所有已接受的任务 ID，便于后续 worker 状态广播
            // 只过滤回当前这个 WebSocket 连接。
            let queued = jobs.len();
            let job_ids = jobs
                .iter()
                .map(|job| job.job_id.clone())
                .collect::<Vec<_>>();
            let response_job_id = batch_id.clone();
            let mut queue = state.queue.lock().await;
            let result = queue.accept_batch_with_html_local_origin(
                request_id.clone(),
                batch_id,
                jobs,
                html_local_origin,
            );
            match result {
                Ok(()) => {
                    state.queue_notify.notify_one();
                    ClientTextOutcome {
                        attempts: queue.last_attempts(job_ids.len()),
                        accepted_job_ids: job_ids,
                        response: ServerMessage::JobStatus {
                            request_id: Some(request_id),
                            job_id: response_job_id,
                            status: JobStatus::Queued,
                            error_code: None,
                            message: Some(format!("batch accepted: {queued} jobs queued")),
                        },
                    }
                }
                Err(error) => {
                    ClientTextOutcome::response(queue_error_response(Some(request_id), error))
                }
            }
        }
    }
}

/// 返回可放行的本机 HTML Origin；只接受与 WebSocket 发起页完全同源的地址。
fn html_local_origin(
    jobs: &[PrintJobInput],
    origin: Option<&str>,
) -> Result<Option<String>, String> {
    let loopback_urls = jobs
        .iter()
        .filter(|job| job.format == SupportedFormat::Html)
        .filter_map(|job| job.file_url.as_deref())
        .filter_map(|file_url| validate_html_file_url(file_url).ok())
        .filter(is_exact_loopback_url)
        .collect::<Vec<_>>();
    if loopback_urls.is_empty() {
        return Ok(None);
    }

    let Some(origin) = origin else {
        return Err("loopback HTML URLs require a matching loopback WebSocket Origin".to_string());
    };
    let origin = url::Url::parse(origin)
        .ok()
        .filter(is_exact_loopback_url)
        .ok_or_else(|| {
            "loopback HTML URLs require a matching loopback WebSocket Origin".to_string()
        })?;
    if loopback_urls
        .iter()
        .any(|file_url| file_url.origin() != origin.origin())
    {
        return Err("loopback HTML URL must match the WebSocket Origin exactly".to_string());
    }

    Ok(Some(origin.origin().ascii_serialization()))
}

/// 为 SDK 的默认请求超时留出收发消息的时间。
fn preflight_deadline() -> tokio::time::Instant {
    tokio::time::Instant::now() + std::time::Duration::from_secs(2)
}

/// 详情查询和入队检查共用受限的驱动查询，超时视为能力未知。
async fn query_duplex_modes(
    state: &AgentState,
    printer: &str,
    paper: Option<&crate::protocol::EffectivePaper>,
    deadline: tokio::time::Instant,
) -> Result<Option<Vec<Duplex>>, PrintError> {
    let query = async {
        let Ok(_slot) = state.duplex_slots.acquire().await else {
            return Ok(None);
        };
        let paper = paper.map(crate::queue::paper_info_from_effective);
        state.printing.duplex_modes(printer.to_owned(), paper).await
    };
    match tokio::time::timeout_at(deadline, query).await {
        Ok(
            result @ (Ok(_) | Err(PrintError::PrinterNotFound(_) | PrintError::PaperNotFound(_))),
        ) => result,
        _ => Ok(None),
    }
}

/// 同批次中只复用打印机和有效纸张尺寸均相同的结果。
async fn check_duplex(state: &AgentState, jobs: &[PrintJobInput]) -> Result<(), PrintError> {
    let (default, default_paper) = {
        let config = state.config.read().await;
        (
            config.printing.default_printer.clone(),
            config.printing.default_paper.clone(),
        )
    };
    let mut checked = HashMap::new();
    let deadline = preflight_deadline();
    for job in jobs {
        if job.resolved_profile.is_some() {
            continue;
        }
        let Some(duplex) = job.duplex.filter(|mode| mode.is_double_sided()) else {
            continue;
        };
        let Some(printer) = job.printer_name.as_ref().or(default.as_ref()) else {
            // 未配置打印机时保留原有的任务失败流程。
            continue;
        };
        let paper = job.paper.as_ref().or(default_paper.as_ref());
        let key = (
            printer,
            paper.map(|p| (p.width_mm.to_bits(), p.height_mm.to_bits())),
        );
        if let std::collections::hash_map::Entry::Vacant(entry) = checked.entry(key) {
            let modes = query_duplex_modes(state, printer, paper, deadline)
                .await?
                .ok_or(PrintError::DuplexNotSupported)?;
            entry.insert(modes);
        }
        if !checked[&key].contains(&duplex) {
            return Err(PrintError::DuplexNotSupported);
        }
    }
    Ok(())
}

/// 判断 URL 是否使用受支持的精确 loopback 地址。
fn is_exact_loopback_url(url: &url::Url) -> bool {
    matches!(url.host_str(), Some("127.0.0.1") | Some("::1"))
}

/// 把任务日志记录转换为单个连接的 WebSocket 状态消息。
fn status_message_for_connection(
    entry: &TaskLogEntry,
    accepted_job_ids: &HashSet<String>,
) -> Option<ServerMessage> {
    let job_id = entry.job_id.as_ref()?;
    if !accepted_job_ids.contains(job_id) {
        return None;
    }

    Some(ServerMessage::JobStatus {
        request_id: entry.request_id.clone(),
        job_id: job_id.clone(),
        status: entry.status,
        error_code: entry.error_code,
        message: Some(entry.message.clone()),
    })
}

/// 把队列接收失败映射为协议错误消息。
fn queue_error_response(request_id: Option<String>, error: QueueError) -> ServerMessage {
    let error_code = match error {
        QueueError::DuplicateJobId => ErrorCode::JobDuplicated,
        QueueError::DuplicateBatchId => ErrorCode::BatchDuplicated,
        QueueError::InvalidMessage => ErrorCode::InvalidMessage,
        QueueError::Full => ErrorCode::QueueFull,
    };

    ServerMessage::Error {
        request_id,
        error_code,
        message: error.to_string(),
    }
}

/// 构造协议字段无效时的错误响应。
fn invalid_message_response(request_id: Option<String>, message: String) -> ServerMessage {
    ServerMessage::Error {
        request_id,
        error_code: ErrorCode::InvalidMessage,
        message,
    }
}

/// 把任务字段校验失败映射为 WebSocket 协议错误消息。
fn job_validation_error_response(
    request_id: Option<String>,
    error: JobValidationError,
) -> ServerMessage {
    let error_code = match error {
        JobValidationError::FileTooLarge => ErrorCode::FileTooLarge,
        JobValidationError::MissingRawData
        | JobValidationError::RawFileUrlNotAllowed
        | JobValidationError::RawPaperNotAllowed
        | JobValidationError::RawCopiesNotAllowed
        | JobValidationError::RawDuplexNotAllowed
        | JobValidationError::RawColorModeNotAllowed
        | JobValidationError::MissingFileUrl
        | JobValidationError::FileRawDataNotAllowed
        | JobValidationError::InvalidRawData
        | JobValidationError::MissingHtmlFileUrl
        | JobValidationError::InvalidHtmlFileUrl
        | JobValidationError::HtmlInlineNotAllowed
        | JobValidationError::MissingRawHtml
        | JobValidationError::RawHtmlFileUrlNotAllowed
        | JobValidationError::HtmlDataBase64NotAllowed
        | JobValidationError::NonHtmlHtmlNotAllowed
        | JobValidationError::NonHtmlWaitNotAllowed
        | JobValidationError::RendererNotAllowed
        | JobValidationError::HtmlWaitOutOfRange => ErrorCode::InvalidMessage,
    };

    ServerMessage::Error {
        request_id,
        error_code,
        message: error.to_string(),
    }
}

/// 把打印后端错误映射为 WebSocket 协议错误消息。
fn print_error_response(request_id: Option<String>, error: PrintError) -> ServerMessage {
    let error_code = match error {
        PrintError::PrinterNotFound(_) => ErrorCode::PrinterNotFound,
        PrintError::PaperNotFound(_) => ErrorCode::PaperNotFound,
        PrintError::DuplexNotSupported => ErrorCode::DuplexNotSupported,
        PrintError::ColorModeNotSupported => ErrorCode::ColorModeNotSupported,
        PrintError::Uncertain { .. }
        | PrintError::UnsupportedPlatform
        | PrintError::CommandFailed { .. } => ErrorCode::PrintFailed,
    };

    ServerMessage::Error {
        request_id,
        error_code,
        message: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        config::{AgentConfig, SecurityConfig, ServiceConfig},
        logs::TaskLogEntry,
        printing::{
            PaperInfo, PrintBackend, PrintOptions, PrintResult, PrintSubmission, PrinterInfo,
            RawPrintOptions,
        },
        protocol::{ErrorCode, JobStatus, JobValidationError, ServerMessage},
        queue::QueueError,
        server::{configured_addr, is_client_ip_allowed_for_state, is_ws_origin_allowed},
        state::AgentState,
    };
    use axum::{
        body::Body,
        extract::connect_info::ConnectInfo,
        http::{Method, Request, StatusCode},
    };
    use std::{
        collections::HashSet,
        net::{IpAddr, Ipv4Addr, SocketAddr},
        path::Path,
    };
    use tower::ServiceExt;

    #[tokio::test(start_paused = true)]
    async fn duplex_timeout_releases_query_capacity() {
        let state = AgentState::with_printing(
            AgentConfig::default(),
            Box::new(ListingPrintBackend::default()),
        );
        let capacity = state.duplex_slots.available_permits();
        let result =
            super::query_duplex_modes(&state, "Stalled", None, super::preflight_deadline()).await;
        assert_eq!(result.unwrap(), None);
        assert_eq!(state.duplex_slots.available_permits(), capacity);
    }

    #[tokio::test]
    async fn duplex_preflight_uses_effective_paper_and_independent_capacity() {
        let mut config = AgentConfig::default();
        config.printing.default_printer = Some("Paper".into());
        config.printing.default_paper = Some(crate::protocol::EffectivePaper {
            width_mm: 210.0,
            height_mm: 297.0,
        });
        let state = AgentState::with_printing(config, Box::new(ListingPrintBackend::default()));
        let _busy = state.monitor.probes.acquire_many(6).await.unwrap();
        let batch = r#"{"type":"print_batch","request_id":"r","batch_id":"b","jobs":[
            {"job_id":"1","format":"raw-html","html":"1","duplex":"long-edge"},
            {"job_id":"2","format":"raw-html","html":"2","duplex":"short-edge","paper":{"width_mm":100,"height_mm":150}}
        ]}"#;
        let denied = super::handle_client_text(&state, batch, None).await;
        assert!(matches!(
            denied.response,
            ServerMessage::Error {
                error_code: ErrorCode::DuplexNotSupported,
                ..
            }
        ));
        assert!(state.queue.lock().await.snapshot().is_empty());
        let rotated = batch.replace("100", "297").replace("150", "210");
        assert!(super::handle_client_text(&state, &rotated, None)
            .await
            .accepted_job_ids
            .is_empty());
        let accepted = batch.replace("100", "210").replace("150", "297");
        assert_eq!(
            super::handle_client_text(&state, &accepted, None)
                .await
                .attempts
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn duplex_preflight_distinguishes_missing_printer_from_failed_probe() {
        let state = AgentState::with_printing(
            AgentConfig::default(),
            Box::new(ListingPrintBackend::default()),
        );
        for (printer, expected) in [
            ("Broken", ErrorCode::DuplexNotSupported),
            ("Missing", ErrorCode::PrinterNotFound),
        ] {
            let msg = serde_json::json!({"type":"print","request_id":"r","job_id":"1","format":"raw-html","html":"1","printer_name":printer,"duplex":"long-edge"});
            let reply = super::handle_client_text(&state, &msg.to_string(), None).await;
            assert!(
                matches!(reply.response, ServerMessage::Error {error_code, ..} if error_code == expected)
            );
            assert!(state.queue.lock().await.snapshot().is_empty());
        }
    }

    #[tokio::test]
    async fn unsupported_duplex_rejects_single_and_entire_batch_before_queueing() {
        let mut config = AgentConfig::default();
        config.printing.default_printer = Some("Mono".into());
        let state = AgentState::with_printing(config, Box::new(ListingPrintBackend::default()));
        let single = r#"{"type":"print","request_id":"r","job_id":"a","format":"raw-html","html":"a","duplex":"long-edge"}"#;
        let batch = r#"{"type":"print_batch","request_id":"r","batch_id":"batch","jobs":[{"job_id":"a","format":"raw-html","html":"a"},{"job_id":"b","format":"raw-html","html":"b","printer_name":"Mono","duplex":"short-edge"}]}"#;
        for text in [single, batch] {
            let reply = super::handle_client_text(&state, text, None).await;
            let json = serde_json::to_value(reply.response).unwrap();
            assert_eq!(json["error_code"], "DUPLEX_NOT_SUPPORTED");
            assert_eq!(json["request_id"], "r");
            assert!(reply.accepted_job_ids.is_empty());
            assert!(state.queue.lock().await.snapshot().is_empty());
        }
        let retry = batch.replace("short-edge", "simplex");
        assert_eq!(
            super::handle_client_text(&state, &retry, None)
                .await
                .attempts
                .len(),
            2
        );
        let supported = r#"{"type":"print","request_id":"s","job_id":"c","format":"raw-html","html":"c","printer_name":"Short","duplex":"short-edge"}"#;
        for invalid in [
            supported.replace("short-edge", "long-edge"),
            supported.replace("Short", "Unknown"),
        ] {
            assert!(matches!(
                super::handle_client_text(&state, &invalid, None)
                    .await
                    .response,
                ServerMessage::Error {
                    error_code: ErrorCode::DuplexNotSupported,
                    ..
                }
            ));
        }
        assert_eq!(
            super::handle_client_text(&state, supported, None)
                .await
                .attempts
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn queue_full_rejects_whole_batch_and_preserves_ids_for_retry() {
        let s = AgentState::new(AgentConfig::default());
        let batch = r#"{"type":"print_batch","request_id":"r","batch_id":"b","jobs":[{"job_id":"one","format":"raw","data_base64":"QQ=="},{"job_id":"two","format":"raw-html","html":"<p>B</p>"}]}"#;
        let single = r#"{"type":"print","request_id":"s","job_id":"pdf","format":"pdf","file_url":"data:application/pdf;base64,JVBERi0xLjcKJSVFT0Y="}"#;
        // 两个任务及其实际字符串长度恰好装满队列。
        let limit = 2 * (std::mem::size_of::<crate::queue::QueuedJob>() + 1 + 1 + 3) + 4 + 8;
        *s.queue.lock().await = crate::queue::QueueState::with_byte_limit(limit);
        assert_eq!(
            super::handle_client_text(&s, single, None)
                .await
                .attempts
                .len(),
            1
        );
        let active = s.queue.lock().await.dispatch_next(|_| true).unwrap();
        let rejected = super::handle_client_text(&s, batch, None).await;
        assert!(rejected.attempts.is_empty());
        assert!(matches!(
            rejected.response,
            ServerMessage::Error {
                error_code: ErrorCode::QueueFull,
                ..
            }
        ));
        {
            let mut queue = s.queue.lock().await;
            assert!(queue.pop_next().is_none());
            queue.finish(&active.attempt_id);
            queue.finish(&active.attempt_id);
        }
        assert_eq!(
            super::handle_client_text(&s, batch, None)
                .await
                .attempts
                .len(),
            2
        );
        let second = single.replacen(r#""pdf""#, r#""new""#, 1);
        let rejected = super::handle_client_text(&s, &second, None).await;
        assert_eq!(
            serde_json::to_value(rejected.response).unwrap()["error_code"],
            "QUEUE_FULL"
        );
        s.queue.lock().await.pop_next().unwrap();
        s.queue.lock().await.pop_next().unwrap();
        assert_eq!(
            super::handle_client_text(&s, &second, None)
                .await
                .attempts
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn tracking_requires_subscription_and_exact_accepted_attempts() {
        let s = AgentState::new(AgentConfig::default());
        let sub = super::handle_client_text(
            &s,
            r#"{"type":"subscribe_job_tracking","enabled":true,"request_id":"sub"}"#,
            None,
        )
        .await;
        assert!(matches!(
            sub.response,
            ServerMessage::TrackingSubscription { enabled: true, .. }
        ));
        assert!(sub.attempts.is_empty());
        let batch = r#"{"type":"print_batch","request_id":"r","batch_id":"b","jobs":[{"job_id":"one","format":"raw","data_base64":"QQ=="},{"job_id":"two","format":"raw","data_base64":"Qg=="}]}"#;
        let a = super::handle_client_text(&s, batch, None).await;
        assert_eq!(a.attempts.len(), 2);
        assert_ne!(a.attempts[0], a.attempts[1]);
        let other=super::handle_client_text(&s,r#"{"type":"print","request_id":"r","job_id":"one","format":"raw","data_base64":"QQ=="}"#,None).await;
        assert!(other.attempts.is_empty());
        assert!(other.accepted_job_ids.is_empty());
        let next = s.queue.lock().await.pop_next().unwrap();
        assert!(a.attempts.contains(&next.attempt_id));
    }

    #[test]
    fn router_builds_with_state() {
        let _router = super::router(AgentState::new(AgentConfig::default()));
    }

    #[test]
    fn html_source_validation_errors_map_to_invalid_message() {
        assert!(matches!(
            super::job_validation_error_response(
                Some("request-1".to_string()),
                JobValidationError::InvalidHtmlFileUrl,
            ),
            ServerMessage::Error {
                error_code: ErrorCode::InvalidMessage,
                ..
            }
        ));
        assert!(matches!(
            super::queue_error_response(Some("request-1".to_string()), QueueError::InvalidMessage),
            ServerMessage::Error {
                error_code: ErrorCode::InvalidMessage,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn rest_routes_are_not_exposed() {
        for path in ["/health", "/printers", "/config", "/logs", "/print/test"] {
            let response = super::router(AgentState::new(AgentConfig::default()))
                .oneshot(
                    Request::builder()
                        .method(Method::GET)
                        .uri(path)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
    }

    #[test]
    fn configured_addr_binds_all_interfaces_and_uses_configured_port() {
        let config = AgentConfig {
            service: ServiceConfig {
                host: "127.0.0.1".to_string(),
                port: 19001,
            },
            ..AgentConfig::default()
        };

        let addr = configured_addr(&config).unwrap();

        assert_eq!(addr.to_string(), "0.0.0.0:19001");
    }

    #[test]
    fn status_event_for_connection_filters_unaccepted_jobs() {
        let mut accepted = HashSet::new();
        accepted.insert("job-1".to_string());
        let matching = TaskLogEntry {
            timestamp: "2026-07-04T00:00:00Z".to_string(),
            request_id: Some("request-1".to_string()),
            batch_id: None,
            job_id: Some("job-1".to_string()),
            origin: None,
            status: JobStatus::Printing,
            error_code: None,
            message: "printing".to_string(),
        };
        let other = TaskLogEntry {
            job_id: Some("job-2".to_string()),
            ..matching.clone()
        };

        assert_eq!(
            super::status_message_for_connection(&matching, &accepted),
            Some(ServerMessage::JobStatus {
                request_id: Some("request-1".to_string()),
                job_id: "job-1".to_string(),
                status: JobStatus::Printing,
                error_code: None,
                message: Some("printing".to_string()),
            })
        );
        assert_eq!(
            super::status_message_for_connection(&other, &accepted),
            None
        );
    }

    #[test]
    fn job_status_message_serializes_submitted_status() {
        let json = serde_json::to_string(&ServerMessage::JobStatus {
            request_id: Some("request-1".to_string()),
            job_id: "job-1".to_string(),
            status: JobStatus::Submitted,
            error_code: None,
            message: Some("submitted to system print queue".to_string()),
        })
        .unwrap();

        assert!(json.contains(r#""status":"submitted""#));
        assert!(!json.contains(r#""status":"success""#));
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_profile_checks_time_out_before_sdk_without_late_admission() {
        let mut config = AgentConfig::default();
        config.printing.profiles = serde_json::from_value(serde_json::json!([
            {"id":"label","name":"标签","printer_name":"Mono","paper":{"width_mm":60,"height_mm":40}}
        ])).unwrap();
        let state = AgentState::with_printing(
            config,
            Box::new(ListingPrintBackend {
                printers: vec![PrinterInfo::new("Mono".into(), false)],
                ..Default::default()
            }),
        );
        let slots = state
            .duplex_slots
            .acquire_many(state.duplex_slots.available_permits() as u32)
            .await
            .unwrap();
        for request in [
            r#"{"type":"get_profiles","request_id":"q"}"#,
            r#"{"type":"print","request_id":"q","job_id":"a","format":"raw-html","html":"a","profile":"label"}"#,
            r#"{"type":"print_batch","request_id":"q","batch_id":"b","jobs":[{"job_id":"a","format":"raw-html","html":"a","profile":"label"}]}"#,
        ] {
            let start = tokio::time::Instant::now();
            let result = super::handle_client_text(&state, request, None).await;
            assert!(start.elapsed().as_millis() < 3000);
            let response = serde_json::json!(result.response);
            assert_eq!(response["request_id"], "q");
            assert_eq!(response["error_code"], "PRINT_FAILED");
        }
        drop(slots);
        assert!(state.queue.lock().await.snapshot().is_empty());
    }

    #[tokio::test]
    async fn profile_routing_is_atomic_and_raw_uses_only_device() {
        use serde_json::json;
        let mut config = AgentConfig::default();
        config.printing.default_printer = Some("Other".into());
        config.printing.profiles=serde_json::from_value(json!([
          {"id":"Label","name":"标签","printer_name":if cfg!(windows) {"MONO"} else {"Mono"},"paper":{"width_mm":60,"height_mm":40},"color_mode":"monochrome","orientation":"portrait","scale":"actual"},
          {"id":"lost","name":"丢失","printer_name":"Removed","paper":{"width_mm":60,"height_mm":40}},
          {"id":"two","name":"双面","printer_name":"Mono","paper":{"width_mm":60,"height_mm":40},"duplex":"long-edge"}
        ])).unwrap();
        let state = AgentState::with_printing(
            config,
            Box::new(ListingPrintBackend {
                printers: vec![PrinterInfo::new("Mono".into(), false)],
                ..Default::default()
            }),
        );
        let response =
            super::handle_client_text(&state, r#"{"type":"get_profiles","request_id":"q"}"#, None)
                .await;
        let data = json!(response.response);
        assert_eq!(
            data["profiles"][0],
            json!({"id":"Label","name":"标签","available":true})
        );
        assert_eq!(data["profiles"][1]["error_code"], "PRINTER_NOT_FOUND");
        assert_eq!(data["profiles"][2]["error_code"], "DUPLEX_NOT_SUPPORTED");
        let mut request = json!({"type":"print_batch","request_id":"r","batch_id":"b","jobs":[
            {"job_id":"1","format":"raw-html","html":"abc","printer_name":"Other","profile":"LABEL","paper":{"width_mm":210,"height_mm":297},"copies":3,"color_mode":"color","duplex":"long-edge"},
            {"job_id":"2","format":"raw","data_base64":"QQ==","profile":"two"},
            {"job_id":"3","format":"raw","data_base64":"Qg==","printer_name":"Other"}
        ]});
        for (id, code) in [
            (json!(null), "INVALID_PROFILE"),
            (json!(3), "INVALID_PROFILE"),
            (json!(""), "INVALID_PROFILE"),
            (json!("missing"), "PROFILE_NOT_FOUND"),
            (json!("lost"), "PRINTER_NOT_FOUND"),
        ] {
            request["jobs"][1]["profile"] = id;
            let out = super::handle_client_text(&state, &request.to_string(), None).await;
            assert_eq!(json!(out.response)["error_code"], code);
            assert!(state.queue.lock().await.snapshot().is_empty());
        }
        request["jobs"][1]["profile"] = json!("two");
        let mut mixed = request.clone();
        for n in [0, 101] {
            mixed["jobs"][2] = json!({"job_id":"3","format":"raw-html","html":"legacy","copies":n});
            let out = super::handle_client_text(&state, &mixed.to_string(), None).await;
            assert_eq!(json!(out.response)["error_code"], "COPIES_OUT_OF_RANGE");
            assert!(state.queue.lock().await.snapshot().is_empty());
        }
        for n in [1, 99, 100] {
            mixed["jobs"][2]["copies"] = json!(n);
            let mut jobs: Vec<crate::protocol::PrintJobInput> =
                serde_json::from_value(mixed["jobs"].clone()).unwrap();
            crate::profiles::prepare(&state, &mut jobs).await.unwrap();
        }
        let out = super::handle_client_text(&state, &request.to_string(), None).await;
        assert_eq!(out.attempts.len(), 3);
        state.config.write().await.printing.profiles.clear();
        let mut q = state.queue.lock().await;
        let doc = q.pop_next().unwrap().job;
        assert_eq!(doc.printer_name.as_deref(), Some("Mono"));
        assert_eq!(doc.copies, Some(3));
        assert_eq!(doc.paper.unwrap().width_mm, 40.);
        assert_eq!(json!(doc.color_mode), "monochrome");
        assert_eq!(json!(doc.duplex), "default");
        assert_eq!(doc.resolved_profile.unwrap().name, "标签");
        let raw = q.pop_next().unwrap().job;
        assert_eq!(raw.printer_name.as_deref(), Some("Mono"));
        assert!(raw.color_mode.is_none() && raw.paper.is_none() && raw.duplex.is_none());
        assert_eq!(
            q.pop_next().unwrap().job.printer_name.as_deref(),
            Some("Other")
        );
    }

    #[tokio::test]
    async fn pong_reports_the_running_agent_version() {
        let state = AgentState::new(AgentConfig::default());
        let reply = super::handle_client_text(&state, r#"{"type":"ping","time":42}"#, None).await;
        assert_eq!(
            serde_json::to_value(reply.response).unwrap(),
            serde_json::json!({
                "type": "pong", "time": 42, "agent_status": "ready",
                "agent_version": env!("CARGO_PKG_VERSION"),"capabilities":{"printProfiles":true}
            })
        );
    }

    #[tokio::test]
    async fn websocket_get_printers_list_marks_configured_default_printer() {
        let mut config = AgentConfig::default();
        config.printing.default_printer = Some("Zebra ZD421".to_string());
        let state = AgentState::with_printing(
            config,
            Box::new(ListingPrintBackend {
                printers: vec![
                    PrinterInfo {
                        name: "Windows system default".to_string(),
                        is_default: true,
                        dpi: None,
                        port: None,
                        is_local: None,
                        is_network: None,
                        is_virtual: None,
                    },
                    PrinterInfo {
                        name: "Zebra ZD421".to_string(),
                        is_default: false,
                        dpi: Some(203),
                        port: Some("usb://Zebra/ZD421".to_string()),
                        is_local: Some(true),
                        is_network: Some(false),
                        is_virtual: Some(false),
                    },
                ],
                papers: vec![],
                trays: vec![],
                media_types: vec![],
            }),
        );

        let outcome = super::handle_client_text(
            &state,
            r#"{"type":"get_printers_list","request_id":"REQ-PRINTERS"}"#,
            None,
        )
        .await;

        assert_eq!(
            outcome.response,
            ServerMessage::PrintersList {
                request_id: "REQ-PRINTERS".to_string(),
                printers: vec![
                    PrinterInfo {
                        name: "Windows system default".to_string(),
                        is_default: false,
                        dpi: None,
                        port: None,
                        is_local: None,
                        is_network: None,
                        is_virtual: None,
                    },
                    PrinterInfo {
                        name: "Zebra ZD421".to_string(),
                        is_default: true,
                        dpi: Some(203),
                        port: Some("usb://Zebra/ZD421".to_string()),
                        is_local: Some(true),
                        is_network: Some(false),
                        is_virtual: Some(false),
                    },
                ],
            }
        );
    }

    #[tokio::test]
    async fn duplex_modes_are_only_returned_on_printer_details() {
        for (name, expected) in [
            ("Duplex", serde_json::json!(["long-edge", "short-edge"])),
            ("Short", serde_json::json!(["short-edge"])),
            ("Mono", serde_json::json!([])),
            ("Unknown", serde_json::Value::Null),
        ] {
            let state = AgentState::with_printing(
                AgentConfig::default(),
                Box::new(ListingPrintBackend {
                    printers: vec![PrinterInfo::new(name.into(), true)],
                    ..Default::default()
                }),
            );
            let query =
                serde_json::json!({"type":"get_printer_info","request_id":"i","printer_name":name});
            let info = super::handle_client_text(&state, &query.to_string(), None).await;
            let json = serde_json::to_value(info.response).unwrap();
            assert_eq!(json["printer"].get("duplex_modes"), Some(&expected));
            let listing = super::handle_client_text(
                &state,
                r#"{"type":"get_printers_list","request_id":"l"}"#,
                None,
            )
            .await;
            let list = serde_json::to_value(listing.response).unwrap();
            assert!(list["printers"][0].get("duplex_modes").is_none());
        }
    }

    #[tokio::test]
    async fn websocket_get_printer_info_returns_backend_papers() {
        let state = AgentState::with_printing(
            AgentConfig::default(),
            Box::new(ListingPrintBackend {
                printers: vec![PrinterInfo {
                    name: "Zebra ZD421".to_string(),
                    is_default: true,
                    dpi: Some(203),
                    port: Some("usb://Zebra/ZD421".to_string()),
                    is_local: Some(true),
                    is_network: Some(false),
                    is_virtual: Some(false),
                }],
                papers: vec![PaperInfo {
                    id: "label_60x40".to_string(),
                    name: "60 x 40 mm".to_string(),
                    width_mm: 60.0,
                    height_mm: 40.0,
                }],
                trays: vec![crate::printing::PrinterTrayInfo {
                    id: "tray-1".to_string(),
                    name: "Tray 1".to_string(),
                }],
                media_types: vec![crate::printing::PrinterMediaTypeInfo {
                    id: "thermal-label".to_string(),
                    name: "Thermal Label".to_string(),
                }],
            }),
        );

        let outcome = super::handle_client_text(
            &state,
            r#"{"type":"get_printer_info","request_id":"REQ-INFO","printer_name":"Zebra ZD421"}"#,
            None,
        )
        .await;

        assert_eq!(
            outcome.response,
            ServerMessage::PrinterInfo {
                request_id: "REQ-INFO".to_string(),
                printer: super::PrinterDetails {
                    name: "Zebra ZD421".to_string(),
                    is_default: true,
                    dpi: Some(203),
                    port: Some("usb://Zebra/ZD421".to_string()),
                    is_local: Some(true),
                    is_network: Some(false),
                    is_virtual: Some(false),
                    papers: vec![PaperInfo {
                        id: "label_60x40".to_string(),
                        name: "60 x 40 mm".to_string(),
                        width_mm: 60.0,
                        height_mm: 40.0,
                    }],
                    trays: vec![crate::printing::PrinterTrayInfo {
                        id: "tray-1".to_string(),
                        name: "Tray 1".to_string(),
                    }],
                    media_types: vec![crate::printing::PrinterMediaTypeInfo {
                        id: "thermal-label".to_string(),
                        name: "Thermal Label".to_string(),
                    }],
                    duplex_modes: None,
                },
            }
        );
    }

    #[tokio::test]
    async fn websocket_get_print_queue_returns_pending_jobs() {
        let state = AgentState::new(AgentConfig::default());
        state
            .queue
            .lock()
            .await
            .accept_job(
                "REQ-QUEUE-ITEM".to_string(),
                crate::protocol::PrintJobInput {
                    job_id: "JOB-QUEUE-ITEM".to_string(),
                    format: crate::protocol::SupportedFormat::Pdf,
                    printer_name: None,
                    file_url: Some("https://example.com/label.pdf".to_string()),
                    data_base64: None,
                    html: None,
                    renderer: None,
                    wait_ms: None,
                    duplex: None,
                    color_mode: None,
                    profile: None,
                    resolved_profile: None,
                    copies: Some(1),
                    paper: None,
                },
            )
            .unwrap();

        let outcome = super::handle_client_text(
            &state,
            r#"{"type":"get_print_queue","request_id":"REQ-QUEUE"}"#,
            None,
        )
        .await;

        assert_eq!(
            outcome.response,
            ServerMessage::PrintQueue {
                request_id: "REQ-QUEUE".to_string(),
                jobs: vec![crate::protocol::PrintQueueJobInfo {
                    request_id: "REQ-QUEUE-ITEM".to_string(),
                    batch_id: None,
                    job_id: "JOB-QUEUE-ITEM".to_string(),
                    status: JobStatus::Queued,
                    message: Some("queued".to_string()),
                }],
            }
        );

        let job = state.queue.lock().await.dispatch_next(|_| true).unwrap();
        state.queue.lock().await.update_progress(
            &job.attempt_id,
            JobStatus::Downloading,
            "downloading",
        );
        let result = super::handle_client_text(
            &state,
            r#"{"type":"get_print_queue","request_id":"REQ-ACTIVE"}"#,
            None,
        )
        .await;
        let ServerMessage::PrintQueue { jobs, .. } = result.response else {
            panic!()
        };
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job_id, "JOB-QUEUE-ITEM");
        assert_eq!(jobs[0].status, JobStatus::Downloading);
        state.queue.lock().await.finish(&job.attempt_id);
        assert!(state.queue.lock().await.snapshot().is_empty());
    }

    #[tokio::test]
    async fn websocket_allows_html_from_its_exact_loopback_origin() {
        let state = AgentState::new(AgentConfig::default());
        let outcome = super::handle_client_text(
            &state,
            r#"{"type":"print","request_id":"REQ-LOCAL","job_id":"JOB-LOCAL","format":"html","file_url":"http://127.0.0.1:6688/static/Sample.html","copies":1}"#,
            Some("http://127.0.0.1:6688"),
        )
        .await;

        assert!(matches!(
            outcome.response,
            ServerMessage::JobStatus {
                status: JobStatus::Queued,
                ..
            }
        ));
        let queued = state.queue.lock().await.pending_jobs();
        assert_eq!(
            queued[0].html_local_origin.as_deref(),
            Some("http://127.0.0.1:6688")
        );
    }

    #[tokio::test]
    async fn websocket_rejects_html_from_a_different_loopback_origin() {
        let state = AgentState::new(AgentConfig::default());
        let outcome = super::handle_client_text(
            &state,
            r#"{"type":"print","request_id":"REQ-LOCAL","job_id":"JOB-LOCAL","format":"html","file_url":"http://127.0.0.1:6688/static/Sample.html","copies":1}"#,
            Some("http://127.0.0.1:5173"),
        )
        .await;

        assert!(matches!(
            outcome.response,
            ServerMessage::Error {
                error_code: ErrorCode::InvalidMessage,
                ..
            }
        ));
        assert!(state.queue.lock().await.pending_jobs().is_empty());
    }

    #[tokio::test]
    async fn websocket_batch_does_not_grant_loopback_access_to_public_html() {
        let state = AgentState::new(AgentConfig::default());
        let outcome = super::handle_client_text(
            &state,
            r#"{"type":"print_batch","request_id":"REQ-BATCH","batch_id":"BATCH-LOCAL","jobs":[{"job_id":"JOB-LOCAL","format":"html","file_url":"http://127.0.0.1:6688/static/Sample.html","copies":1},{"job_id":"JOB-PUBLIC","format":"html","file_url":"https://example.com/Sample.html","copies":1}]}"#,
            Some("http://127.0.0.1:6688"),
        )
        .await;

        assert!(matches!(
            outcome.response,
            ServerMessage::JobStatus {
                status: JobStatus::Queued,
                ..
            }
        ));
        let queued = state.queue.lock().await.pending_jobs();
        assert_eq!(
            queued[0].html_local_origin.as_deref(),
            Some("http://127.0.0.1:6688")
        );
        assert_eq!(queued[1].html_local_origin, None);
    }

    #[derive(Default)]
    struct ListingPrintBackend {
        printers: Vec<PrinterInfo>,
        papers: Vec<PaperInfo>,
        trays: Vec<crate::printing::PrinterTrayInfo>,
        media_types: Vec<crate::printing::PrinterMediaTypeInfo>,
    }

    impl PrintBackend for ListingPrintBackend {
        fn duplex_modes(
            &self,
            name: String,
            paper: Option<PaperInfo>,
        ) -> crate::printing::QueueQuery<PrintResult<Option<Vec<super::Duplex>>>> {
            use super::Duplex::{LongEdge, ShortEdge};
            use crate::printing::PrintError;
            Box::pin(async move {
                Ok(match name.as_str() {
                    "Paper" if paper.is_some_and(|p| (p.width_mm, p.height_mm) == (210., 297.)) => {
                        Some(vec![LongEdge, ShortEdge])
                    }
                    "Broken" => {
                        return Err(PrintError::CommandFailed {
                            command: "DocumentPropertiesW".into(),
                            message: "failed".into(),
                        })
                    }
                    "Missing" => return Err(PrintError::PrinterNotFound(name)),
                    "Stalled" => return std::future::pending().await,
                    "Duplex" => Some(vec![LongEdge, ShortEdge]),
                    "Short" => Some(vec![ShortEdge]),
                    "Mono" => Some(vec![]),
                    _ => None,
                })
            })
        }

        fn list_printers(&self) -> PrintResult<Vec<PrinterInfo>> {
            Ok(self.printers.clone())
        }

        fn list_papers(&self, _printer_name: &str) -> PrintResult<Vec<PaperInfo>> {
            Ok(self.papers.clone())
        }

        fn list_trays(
            &self,
            _printer_name: &str,
        ) -> PrintResult<Vec<crate::printing::PrinterTrayInfo>> {
            Ok(self.trays.clone())
        }

        fn list_media_types(
            &self,
            _printer_name: &str,
        ) -> PrintResult<Vec<crate::printing::PrinterMediaTypeInfo>> {
            Ok(self.media_types.clone())
        }

        fn print_pdf(&self, _path: &Path, _options: &PrintOptions) -> PrintResult<PrintSubmission> {
            Ok(mock_submission())
        }

        fn print_raw(
            &self,
            _data: &[u8],
            _options: &RawPrintOptions,
        ) -> PrintResult<PrintSubmission> {
            Ok(mock_submission())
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

    #[tokio::test]
    async fn ws_origin_gate_uses_configured_allowed_origins() {
        let config = AgentConfig {
            security: SecurityConfig {
                allowed_origins: vec!["http://localhost:5173".to_string()],
                allowed_ips: vec!["127.0.0.1".to_string()],
            },
            ..AgentConfig::default()
        };
        let state = AgentState::new(config);

        assert!(is_ws_origin_allowed(&state, Some("http://localhost:5173")).await);
        assert!(!is_ws_origin_allowed(&state, Some("https://evil.example")).await);
        assert!(!is_ws_origin_allowed(&state, None).await);
    }

    #[tokio::test]
    async fn client_ip_gate_allows_loopback_even_when_missing_from_config() {
        let config = AgentConfig {
            security: SecurityConfig {
                allowed_origins: Vec::new(),
                allowed_ips: Vec::new(),
            },
            ..AgentConfig::default()
        };
        let state = AgentState::new(config);

        assert!(
            is_client_ip_allowed_for_state(&state, IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))).await
        );
    }

    #[tokio::test]
    async fn client_ip_gate_uses_single_ip_and_cidr_entries() {
        let config = AgentConfig {
            security: SecurityConfig {
                allowed_origins: Vec::new(),
                allowed_ips: vec![
                    "127.0.0.1".to_string(),
                    "192.168.1.0/24".to_string(),
                    "10.0.0.8".to_string(),
                ],
            },
            ..AgentConfig::default()
        };
        let state = AgentState::new(config);

        assert!(
            is_client_ip_allowed_for_state(&state, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20)))
                .await
        );
        assert!(
            is_client_ip_allowed_for_state(&state, IpAddr::V4(Ipv4Addr::new(10, 0, 0, 8))).await
        );
        assert!(
            !is_client_ip_allowed_for_state(&state, IpAddr::V4(Ipv4Addr::new(192, 168, 2, 20)))
                .await
        );
    }

    #[tokio::test]
    async fn websocket_route_rejects_disallowed_client_ip() {
        let config = AgentConfig {
            security: SecurityConfig {
                allowed_origins: Vec::new(),
                allowed_ips: vec!["127.0.0.1".to_string()],
            },
            ..AgentConfig::default()
        };
        let app = super::router(AgentState::new(config));
        let mut request = Request::builder()
            .method(Method::GET)
            .uri("/ws")
            .body(Body::empty())
            .unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 168, 1, 20], 50000))));

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }
}
