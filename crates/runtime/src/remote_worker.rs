use crate::{
    config::RemoteConfig,
    protocol::PrintJobInput,
    queue::QueueError,
    remote_client::{RemoteClient, RemoteClientError},
    remote_protocol::RemoteTask,
    remote_store::{DeliveryFailureOutcome, NewRemoteJob, RemoteStore},
    state::AgentState,
};
use thiserror::Error;
use time::{format_description::well_known::Rfc3339, Duration, OffsetDateTime};
use tokio_util::sync::CancellationToken;

/// 单次远程任务拉取的处理结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PollOutcome {
    pub received: usize,
    pub enqueued: usize,
    pub duplicated: usize,
}

/// 单次远程状态回报的处理结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReportOutcome {
    pub delivered: usize,
    pub will_retry: usize,
    pub abandoned: usize,
}

/// 远程 worker 拉取任务或回报状态时返回的错误。
#[derive(Debug, Error)]
pub enum RemoteWorkerError {
    #[error(transparent)]
    Client(#[from] RemoteClientError),
    #[error(transparent)]
    Store(#[from] rusqlite::Error),
    #[error(transparent)]
    Queue(#[from] QueueError),
    #[error("remote store is not initialized")]
    MissingStore,
    #[error("invalid remote task: {0}")]
    InvalidTask(String),
}

/// 运行远程任务轮询和状态回报后台循环。
pub async fn run_worker(state: AgentState) {
    run_worker_until(state, CancellationToken::new()).await;
}

/// 运行远程 worker，并在取消后停止下一轮轮询。
pub async fn run_worker_until(state: AgentState, shutdown: CancellationToken) {
    let client = RemoteClient::default();
    let mut changes = state.remote_notify.subscribe();

    loop {
        if shutdown.is_cancelled() {
            break;
        }
        changes.borrow_and_update();
        let config = state.config.read().await.remote.clone();
        if !config.enabled {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = changes.changed() => {}
            }
            continue;
        }

        let poll_result = poll_once(&state, &client).await;
        let Some(report_result) = shutdown
            .run_until_cancelled(report_pending_once(&state, &client))
            .await
        else {
            break;
        };
        if is_configuration_error(&poll_result) || is_configuration_error(&report_result) {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = changes.changed() => {}
            }
            continue;
        }

        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = tokio::time::sleep(std::time::Duration::from_secs(
                config.poll_interval_seconds.max(1),
            )) => {}
        }
    }
}

/// 执行一次远程任务拉取并把新任务加入本地队列。
pub async fn poll_once(
    state: &AgentState,
    client: &RemoteClient,
) -> Result<PollOutcome, RemoteWorkerError> {
    let config = state.config.read().await.remote.clone();
    if !config.enabled {
        return Ok(PollOutcome::default());
    }
    let store = state
        .remote_store
        .as_ref()
        .ok_or(RemoteWorkerError::MissingStore)?;
    let now = now_string();
    let target = store.task_target(&config)?;
    // 只取消网络等待，避免在写入去重记录与入队之间中断。
    let tasks = tokio::select! {
        biased;
        _ = state.monitor.stop.cancelled() => return Ok(PollOutcome::default()),
        result = client.fetch_tasks(&config) => result?,
    };
    let mut outcome = PollOutcome {
        received: tasks.len(),
        ..PollOutcome::default()
    };

    for task in tasks {
        match task {
            RemoteTask::Print { request_id, job } => {
                validate_remote_jobs(state, std::slice::from_ref(&job)).await?;
                if enqueue_remote_job(
                    state,
                    store,
                    &target,
                    &now,
                    request_id,
                    config.effective_device_id(),
                    job,
                )
                .await?
                {
                    outcome.enqueued += 1;
                } else {
                    outcome.duplicated += 1;
                }
            }
            RemoteTask::PrintBatch {
                request_id,
                batch_id,
                jobs,
            } => {
                // 整批校验通过后才能写去重记录，否则重试会跳过尚未入队的任务。
                validate_remote_jobs(state, &jobs).await?;
                let mut new_jobs = Vec::new();
                for job in jobs {
                    if record_remote_job(store, &target, &now, &request_id, Some(&batch_id), &job)?
                    {
                        new_jobs.push(job);
                    } else {
                        outcome.duplicated += 1;
                    }
                }
                if !new_jobs.is_empty() {
                    outcome.enqueued += new_jobs.len();
                    state.queue.lock().await.accept_remote_batch(
                        request_id,
                        batch_id,
                        new_jobs,
                        &target,
                        config.effective_device_id(),
                    )?;
                    state.queue_notify.notify_one();
                }
            }
        }
    }

    Ok(outcome)
}

/// 使用同一份大小限制校验本次远程任务。
async fn validate_remote_jobs(
    state: &AgentState,
    jobs: &[PrintJobInput],
) -> Result<(), RemoteWorkerError> {
    let max_file_size_mb = state.config.read().await.limits.max_file_size_mb;
    jobs.iter().try_for_each(|job| {
        job.validate_for_acceptance(max_file_size_mb)
            .map_err(|error| RemoteWorkerError::InvalidTask(error.to_string()))
    })
}

/// 执行一次待回报状态事件投递。
pub async fn report_pending_once(
    state: &AgentState,
    client: &RemoteClient,
) -> Result<ReportOutcome, RemoteWorkerError> {
    let config = state.config.read().await.remote.clone();
    if !config.enabled {
        return Ok(ReportOutcome::default());
    }
    let store = state
        .remote_store
        .as_ref()
        .ok_or(RemoteWorkerError::MissingStore)?;
    let now = now_string();
    if let Some(history) = &state.task_history {
        if let Err(e) = history.compensate(store) {
            log::warn!("receipt reconciliation: {e}");
        }
    }
    let events = store.pending_at(&now, 20, Some(&store.task_target(&config)?))?;
    let mut outcome = ReportOutcome::default();

    for event in events {
        if !state.config.read().await.remote.same_task_settings(&config) {
            break;
        }
        match client.report_status(&config, &event).await {
            Ok(()) => {
                store.mark_delivered(&event.event_id, &now)?;
                outcome.delivered += 1;
            }
            Err(error) if error.is_configuration_status() => {
                return Err(RemoteWorkerError::Client(error));
            }
            Err(error) => {
                let retry_at = retry_at_string(&config);
                match store.mark_delivery_failed(
                    &event.event_id,
                    &retry_at,
                    &error.to_string(),
                    config.max_report_retries.max(1),
                )? {
                    DeliveryFailureOutcome::WillRetry => outcome.will_retry += 1,
                    DeliveryFailureOutcome::Abandoned => outcome.abandoned += 1,
                }
            }
        }
    }

    Ok(outcome)
}

async fn enqueue_remote_job(
    state: &AgentState,
    store: &RemoteStore,
    target: &str,
    now: &str,
    request_id: String,
    device_id: Option<&str>,
    job: PrintJobInput,
) -> Result<bool, RemoteWorkerError> {
    if !record_remote_job(store, target, now, &request_id, None, &job)? {
        return Ok(false);
    }

    state
        .queue
        .lock()
        .await
        .accept_remote_job(request_id, job, target, device_id)?;
    state.queue_notify.notify_one();
    Ok(true)
}

fn record_remote_job(
    store: &RemoteStore,
    target: &str,
    now: &str,
    request_id: &str,
    batch_id: Option<&str>,
    job: &PrintJobInput,
) -> Result<bool, RemoteWorkerError> {
    Ok(store.record_job_at(
        &NewRemoteJob {
            request_id,
            batch_id,
            job_id: &job.job_id,
            first_seen_at: now,
        },
        Some(target),
    )?)
}

fn is_configuration_error<T>(result: &Result<T, RemoteWorkerError>) -> bool {
    matches!(
        result,
        Err(RemoteWorkerError::Client(error)) if error.is_configuration_status()
    )
}

fn now_string() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}

fn retry_at_string(config: &RemoteConfig) -> String {
    let seconds = config.poll_interval_seconds.max(1).min(i64::MAX as u64) as i64;
    (OffsetDateTime::now_utc() + Duration::seconds(seconds))
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string())
}
