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
        if matches!(poll_result, Err(RemoteWorkerError::Queue(QueueError::Full))) {
            log::warn!("remote print queue full; unaccepted jobs can be retried on the next poll");
        }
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
        let (request_id, batch_id, mut jobs) = match task {
            RemoteTask::Print { request_id, job } => (request_id, None, vec![job]),
            RemoteTask::PrintBatch {
                request_id,
                batch_id,
                jobs,
            } => (request_id, Some(batch_id), jobs),
        };
        let failure = crate::profiles::prepare(state, &mut jobs)
            .await
            .err()
            .map(|code| serde_json::json!(code));
        if failure.is_none() {
            validate_remote_jobs(state, &jobs).await?;
        }
        let count = jobs.len();
        // 持锁到入队完成，避免本地请求在预检和事务提交之间抢占容量。
        let mut queue = state.queue.lock().await;
        // 预检期间可能已停止派发，保留任务供重启后重新拉取。
        if state.monitor.stop.is_cancelled() {
            break;
        }
        let mut new_jobs = store.with_job_records(|conn| -> Result<_, RemoteWorkerError> {
            let mut fresh = Vec::new();
            for job in jobs {
                let record = NewRemoteJob {
                    request_id: &request_id,
                    batch_id: batch_id.as_deref(),
                    job_id: &job.job_id,
                    first_seen_at: &now,
                };
                if RemoteStore::insert_job(conn, &record, Some(&target))? {
                    if let Some(code) = &failure {
                        RemoteStore::insert_status_locked(
                            conn,
                            &crate::remote_store::NewRemoteStatusEvent {
                                job_id: &job.job_id,
                                request_id: &request_id,
                                batch_id: batch_id.as_deref(),
                                status: crate::remote_store::RemoteReportStatus::Failed,
                                message: code.as_str(),
                                occurred_at: &now,
                                next_retry_at: &now,
                            },
                            &target,
                        )?;
                    }
                    fresh.push(job);
                }
            }
            if failure.is_none() && !fresh.is_empty() {
                queue.check_acceptance(&request_id, batch_id.as_deref(), &fresh, &target)?;
            }
            Ok(fresh)
        })?;
        outcome.duplicated += count - new_jobs.len();
        if failure.is_some() {
            continue;
        }
        outcome.enqueued += new_jobs.len();
        let device = config.effective_device_id();
        if new_jobs.is_empty() {
            continue;
        }
        if let Some(batch_id) = batch_id {
            queue.accept_remote_batch(request_id, batch_id, new_jobs, &target, device)?;
        } else if let Some(job) = new_jobs.pop() {
            queue.accept_remote_job(request_id, job, &target, device)?;
        }
        state.queue_notify.notify_one();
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
