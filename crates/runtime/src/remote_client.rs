use crate::{
    config::RemoteConfig,
    remote_protocol::{parse_remote_tasks, RemoteProtocolError, RemoteTask},
    remote_store::RemoteStatusEvent,
};
use reqwest::{RequestBuilder, Url};
use serde::Serialize;
use thiserror::Error;
use uuid::Uuid;

/// 负责和远程任务服务通信的 HTTP 客户端。
#[derive(Debug, Clone)]
pub struct RemoteClient {
    client: reqwest::Client,
}

/// 远程任务服务请求或协议解析失败时返回的错误。
#[derive(Debug, Error)]
pub enum RemoteClientError {
    #[error("remote endpoint url is missing")]
    MissingEndpoint,
    #[error("invalid remote endpoint url")]
    InvalidEndpoint(#[from] url::ParseError),
    #[error("remote server returned HTTP {0}")]
    HttpStatus(u16),
    #[error(transparent)]
    Request(#[from] reqwest::Error),
    #[error(transparent)]
    Protocol(#[from] RemoteProtocolError),
}

impl Default for RemoteClient {
    fn default() -> Self {
        Self {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("HTTP client"),
        }
    }
}

impl RemoteClient {
    /// Only the selected target receives the allowlisted snapshot. Never consume a response body.
    pub(crate) async fn report_heartbeat(
        &self,
        target: &crate::config::HeartbeatTarget<'_>,
        body: &serde_json::Value,
        test: bool,
    ) -> Result<(), crate::heartbeat::Failure> {
        use crate::heartbeat::Failure;
        let response = headers(
            self.client.post(target.url.clone()),
            target.token,
            (!target.device_id.is_empty()).then_some(target.device_id),
            target.device_name,
            test,
        )
        .timeout(std::time::Duration::from_secs(5))
        .json(body)
        .send()
        .await
        .map_err(|e| {
            Failure::Transient(
                if e.is_timeout() {
                    "heartbeat timeout"
                } else {
                    "heartbeat request failed"
                }
                .into(),
                None,
            )
        })?;
        let code = response.status().as_u16();
        let message = format!("HTTP {code}");
        match code {
            200..=299 => Ok(()),
            429 => {
                let after = response
                    .headers()
                    .get("Retry-After")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| {
                        v.parse::<u64>().ok().or_else(|| {
                            let date = time::OffsetDateTime::parse(
                                v,
                                &time::format_description::well_known::Rfc2822,
                            )
                            .ok()?;
                            (date - time::OffsetDateTime::now_utc())
                                .whole_seconds()
                                .try_into()
                                .ok()
                        })
                    });
                Err(Failure::Transient(message, after.map(|n| n.clamp(1, 3600))))
            }
            408 | 500..=599 => Err(Failure::Transient(message, None)),
            _ => Err(Failure::Paused(message)),
        }
    }

    /// Send only the serialized allowlisted outbox entry, with the same authentication.
    pub(crate) async fn report_detail(
        &self,
        cfg: &RemoteConfig,
        body: String,
    ) -> Result<(), RemoteClientError> {
        let response = with_common_headers(self.client.post(endpoint_url(cfg)?), cfg, false)
            .timeout(std::time::Duration::from_secs(5))
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        if !response.status().is_success() {
            return Err(RemoteClientError::HttpStatus(response.status().as_u16()));
        }
        Ok(())
    }

    /// 从远程任务服务拉取待处理任务。
    pub async fn fetch_tasks(
        &self,
        config: &RemoteConfig,
    ) -> Result<Vec<RemoteTask>, RemoteClientError> {
        let url = endpoint_url(config)?;
        let response = with_common_headers(self.client.get(url), config, false)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        let status = response.status();
        if status == reqwest::StatusCode::NO_CONTENT {
            return Ok(Vec::new());
        }
        if !status.is_success() {
            return Err(RemoteClientError::HttpStatus(status.as_u16()));
        }

        parse_remote_tasks(&response.text().await.map_err(reqwest::Error::without_url)?)
            .map_err(RemoteClientError::Protocol)
    }

    /// 向远程任务服务回报单个任务状态事件。
    pub async fn report_status(
        &self,
        config: &RemoteConfig,
        event: &RemoteStatusEvent,
    ) -> Result<(), RemoteClientError> {
        let url = endpoint_url(config)?;
        let response = with_common_headers(self.client.post(url), config, false)
            .json(&StatusReportBody::new(config, event))
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            Err(RemoteClientError::HttpStatus(status.as_u16()))
        }
    }

    /// 使用当前远程配置执行连接探测。
    pub async fn test_connection(&self, config: &RemoteConfig) -> Result<(), RemoteClientError> {
        let url = endpoint_url(config)?;
        let get_response = with_common_headers(self.client.get(url.clone()), config, true)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        if !get_response.status().is_success() {
            return Err(RemoteClientError::HttpStatus(
                get_response.status().as_u16(),
            ));
        }

        let post_response = with_common_headers(self.client.post(url), config, true)
            .json(&ConnectionTestBody::new(config))
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        if post_response.status().is_success() {
            Ok(())
        } else {
            Err(RemoteClientError::HttpStatus(
                post_response.status().as_u16(),
            ))
        }
    }
}

impl RemoteClientError {
    /// 判断错误是否表示远程配置需要用户修正。
    pub fn is_configuration_status(&self) -> bool {
        matches!(self, Self::HttpStatus(401 | 403 | 404))
    }
}

#[derive(Debug, Serialize)]
struct StatusReportBody<'a> {
    event: &'static str,
    event_id: &'a str,
    request_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    batch_id: Option<&'a str>,
    job_id: &'a str,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    error_code: Option<crate::protocol::ErrorCode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'a str>,
    occurred_at: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_name: Option<&'a str>,
}

impl<'a> StatusReportBody<'a> {
    fn new(config: &'a RemoteConfig, event: &'a RemoteStatusEvent) -> Self {
        Self {
            event: "status",
            event_id: &event.event_id,
            request_id: &event.request_id,
            batch_id: event.batch_id.as_deref(),
            job_id: &event.job_id,
            status: event.status.as_str(),
            error_code: match (event.status, event.message.as_deref()) {
                (
                    crate::remote_store::RemoteReportStatus::Failed,
                    Some(crate::tracking::DUPLEX_NOT_SUPPORTED),
                ) => Some(crate::protocol::ErrorCode::DuplexNotSupported),
                (
                    crate::remote_store::RemoteReportStatus::Failed,
                    Some(crate::tracking::COLOR_MODE_NOT_SUPPORTED),
                ) => Some(crate::protocol::ErrorCode::ColorModeNotSupported),
                (crate::remote_store::RemoteReportStatus::Failed, Some(code)) => {
                    use crate::protocol::ErrorCode::*;
                    serde_json::from_value(serde_json::json!(code))
                        .ok()
                        .filter(|c| {
                            matches!(
                                c,
                                InvalidProfile
                                    | ProfileNotFound
                                    | BatchTooLarge
                                    | CopiesOutOfRange
                                    | PrinterNotFound
                                    | PaperNotFound
                                    | PrintFailed
                            )
                        })
                }
                _ => None,
            },
            // Pending events from older versions may contain a URL or a driver error.
            message: if event.status == crate::remote_store::RemoteReportStatus::Failed {
                Some("print failed")
            } else {
                event.message.as_deref()
            },
            occurred_at: &event.occurred_at,
            device_id: config.effective_device_id(),
            device_name: configured_value(config.device_name.as_deref()),
        }
    }
}

#[derive(Debug, Serialize)]
struct ConnectionTestBody<'a> {
    event: &'static str,
    event_id: String,
    status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_name: Option<&'a str>,
}

impl<'a> ConnectionTestBody<'a> {
    fn new(config: &'a RemoteConfig) -> Self {
        Self {
            event: "connection_test",
            event_id: Uuid::now_v7().to_string(),
            status: "test",
            device_id: config.effective_device_id(),
            device_name: configured_value(config.device_name.as_deref()),
        }
    }
}

fn endpoint_url(config: &RemoteConfig) -> Result<Url, RemoteClientError> {
    let value = configured_value(config.endpoint_url.as_deref())
        .ok_or(RemoteClientError::MissingEndpoint)?;
    Ok(Url::parse(value)?)
}

fn with_common_headers(
    request: RequestBuilder,
    config: &RemoteConfig,
    is_test: bool,
) -> RequestBuilder {
    headers(
        request,
        configured_value(config.bearer_token.as_deref()),
        config.effective_device_id(),
        configured_value(config.device_name.as_deref()),
        is_test,
    )
}

/// Apply only explicitly selected identity and authentication headers.
fn headers(
    mut request: RequestBuilder,
    token: Option<&str>,
    id: Option<&str>,
    name: Option<&str>,
    is_test: bool,
) -> RequestBuilder {
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    if let Some(device_id) = id {
        request = request.header("X-PrintBridge-Device-Id", device_id.as_bytes());
    }
    if let Some(device_name) = name {
        request = request.header("X-PrintBridge-Device-Name", device_name.as_bytes());
    }
    if is_test {
        request = request.header("X-PrintBridge-Test", "true");
    }

    request
}

fn configured_value(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

#[test]
fn legacy_failure_does_not_forward_sensitive_pending_errors() {
    use crate::remote_store::{RemoteDeliveryState, RemoteReportStatus};
    let event = RemoteStatusEvent {
        event_id: "event".into(),
        job_id: "job".into(),
        request_id: "req".into(),
        batch_id: None,
        status: RemoteReportStatus::Failed,
        message: Some(
            "download failed for https://printer.invalid/?sig=PRIVATE /tmp/order.pdf".into(),
        ),
        occurred_at: "t".into(),
        delivery_state: RemoteDeliveryState::Pending,
        retry_count: 0,
        next_retry_at: "t".into(),
        last_error: None,
    };
    let cfg = crate::config::AgentConfig::default();
    let body = serde_json::to_value(StatusReportBody::new(&cfg.remote, &event)).unwrap();
    assert_eq!(body["message"], "print failed");
    assert!(!body.to_string().contains("PRIVATE"));
    assert!(body.get("error_code").is_none());
    let event = RemoteStatusEvent {
        message: Some(crate::tracking::DUPLEX_NOT_SUPPORTED.into()),
        ..event
    };
    let body = serde_json::to_value(StatusReportBody::new(&cfg.remote, &event)).unwrap();
    assert_eq!(body["error_code"], "DUPLEX_NOT_SUPPORTED");
    let event = RemoteStatusEvent {
        message: Some(crate::tracking::COLOR_MODE_NOT_SUPPORTED.into()),
        ..event
    };
    let body = serde_json::to_value(StatusReportBody::new(&cfg.remote, &event)).unwrap();
    assert_eq!(body["error_code"], "COLOR_MODE_NOT_SUPPORTED");
    let event = RemoteStatusEvent {
        message: Some("PROFILE_NOT_FOUND".into()),
        ..event
    };
    let body = serde_json::to_value(StatusReportBody::new(&cfg.remote, &event)).unwrap();
    assert_eq!(body["error_code"], "PROFILE_NOT_FOUND");
}
