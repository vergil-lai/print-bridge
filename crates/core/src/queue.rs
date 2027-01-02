use crate::protocol::{
    validate_html_file_url, JobStatus, PrintJobInput, PrintQueueJobInfo, SupportedFormat,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use thiserror::Error;

/// 已进入本地 FIFO 队列的打印任务。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueuedJob {
    #[serde(skip)]
    pub attempt_id: String,
    pub request_id: String,
    pub batch_id: Option<String>,
    pub job: PrintJobInput,
    #[serde(default)]
    pub html_local_origin: Option<String>,
    #[serde(default)]
    pub remote: bool,
    #[serde(skip)]
    pub remote_target: String,
    #[serde(skip)]
    pub remote_device_id: Option<String>,
}

impl QueuedJob {
    /// 入队与释放使用相同的估算，包含 Base64、内联 HTML 和 PDF data URL。
    fn bytes(&self) -> usize {
        job_bytes(
            &self.job,
            &self.request_id,
            self.batch_id.as_deref(),
            &self.remote_target,
        )
    }

    /// 队列查询只需要标识和进度，不复制打印内容。
    fn summary(&self) -> PrintQueueJobInfo {
        PrintQueueJobInfo {
            request_id: self.request_id.clone(),
            batch_id: self.batch_id.clone(),
            job_id: self.job.job_id.clone(),
            status: JobStatus::Queued,
            message: Some("queued".into()),
        }
    }
}

/// 按实际保存的字符串长度计费，短 URL 任务也计入队列结构体的开销。
fn job_bytes(job: &PrintJobInput, request: &str, batch: Option<&str>, target: &str) -> usize {
    std::mem::size_of::<QueuedJob>()
        + request.len()
        + batch.map_or(0, str::len)
        + target.len()
        + job.job_id.len()
        + job.resolved_profile.as_ref().map_or(0, |p| {
            std::mem::size_of_val(&**p) + p.id.len() + p.name.len() + p.printer_name.len()
        })
        + [
            &job.profile,
            &job.printer_name,
            &job.file_url,
            &job.data_base64,
            &job.html,
        ]
        .into_iter()
        .map(|field| field.as_ref().map_or(0, String::len))
        .sum::<usize>()
}

/// 可映射回协议错误码的队列接收错误。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum QueueError {
    #[error("duplicate job id")]
    DuplicateJobId,
    #[error("duplicate batch id")]
    DuplicateBatchId,
    #[error("invalid message")]
    InvalidMessage,
    #[error("print queue byte limit exceeded; retry later or reduce the batch size")]
    Full,
}

/// 内存队列状态，以及任务和批次的重复保护。
#[derive(Debug, Default, Clone)]
pub struct QueueState {
    pending: VecDeque<QueuedJob>,
    dispatched: Vec<(String, PrintQueueJobInfo, usize)>,
    byte_limit: Option<usize>,
    used_bytes: usize,
    seen_job_ids: HashSet<(String, String)>,
    seen_batch_ids: HashSet<(String, String)>,
}

impl QueueState {
    /// 创建按等待和已派发任务总字节数限流的队列。
    pub fn with_byte_limit(limit: usize) -> Self {
        Self {
            byte_limit: Some(limit),
            ..Self::default()
        }
    }

    /// 在持有队列锁时预检整批任务，避免容量不足时消耗去重 ID。
    pub fn check_acceptance(
        &self,
        request: &str,
        batch: Option<&str>,
        jobs: &[PrintJobInput],
        target: &str,
    ) -> Result<usize, QueueError> {
        if batch.is_some_and(|id| {
            self.seen_batch_ids
                .contains(&(target.to_owned(), id.to_owned()))
        }) {
            return Err(QueueError::DuplicateBatchId);
        }
        let mut ids = HashSet::new();
        let mut bytes = 0usize;
        for job in jobs {
            if job.profile.is_some() && job.resolved_profile.is_none() {
                return Err(QueueError::InvalidMessage);
            }
            validate_html_source(job)?;
            if self
                .seen_job_ids
                .contains(&(target.to_owned(), job.job_id.clone()))
                || (jobs.len() > 1 && !ids.insert(&job.job_id))
            {
                return Err(QueueError::DuplicateJobId);
            }
            bytes = bytes.saturating_add(job_bytes(job, request, batch, target));
        }
        if bytes
            > self
                .byte_limit
                .unwrap_or(usize::MAX)
                .saturating_sub(self.used_bytes)
        {
            return Err(QueueError::Full);
        }
        Ok(bytes)
    }

    /// 检查任务 ID 是否重复后接收单个任务。
    pub fn accept_job(&mut self, request_id: String, job: PrintJobInput) -> Result<(), QueueError> {
        self.accept_queued_job(QueuedJob {
            attempt_id: uuid::Uuid::now_v7().to_string(),
            request_id,
            batch_id: None,
            job,
            html_local_origin: None,
            remote: false,
            remote_target: String::new(),
            remote_device_id: None,
        })
    }

    /// 接收远程服务拉取到的单个任务。
    pub fn accept_remote_job(
        &mut self,
        request_id: String,
        job: PrintJobInput,
        target: &str,
        device_id: Option<&str>,
    ) -> Result<(), QueueError> {
        self.accept_queued_job(QueuedJob {
            attempt_id: uuid::Uuid::now_v7().to_string(),
            request_id,
            batch_id: None,
            job,
            html_local_origin: None,
            remote: true,
            remote_target: target.to_owned(),
            remote_device_id: device_id.map(str::to_owned),
        })
    }

    /// 预检通过后再登记单个任务。
    fn accept_queued_job(&mut self, queued_job: QueuedJob) -> Result<(), QueueError> {
        self.used_bytes += self.check_acceptance(
            &queued_job.request_id,
            None,
            std::slice::from_ref(&queued_job.job),
            &queued_job.remote_target,
        )?;
        self.seen_job_ids.insert((
            queued_job.remote_target.clone(),
            queued_job.job.job_id.clone(),
        ));

        self.pending.push_back(queued_job);
        Ok(())
    }

    /// 仅当批次和每个任务 ID 都唯一时接收整批任务。
    pub fn accept_batch(
        &mut self,
        request_id: String,
        batch_id: String,
        jobs: Vec<PrintJobInput>,
    ) -> Result<(), QueueError> {
        self.accept_batch_with_html_origin(request_id, batch_id, jobs, "", None, None)
    }

    /// 接收来自浏览器连接的任务，并保存已验证的本机 HTML Origin。
    pub fn accept_job_with_html_local_origin(
        &mut self,
        request_id: String,
        job: PrintJobInput,
        html_local_origin: Option<String>,
    ) -> Result<(), QueueError> {
        let job_html_local_origin = html_local_origin_for_job(&job, &html_local_origin);
        self.accept_queued_job(QueuedJob {
            attempt_id: uuid::Uuid::now_v7().to_string(),
            request_id,
            batch_id: None,
            job,
            html_local_origin: job_html_local_origin,
            remote: false,
            remote_target: String::new(),
            remote_device_id: None,
        })
    }

    /// 接收来自浏览器连接的批量任务，并保存已验证的本机 HTML Origin。
    pub fn accept_batch_with_html_local_origin(
        &mut self,
        request_id: String,
        batch_id: String,
        jobs: Vec<PrintJobInput>,
        html_local_origin: Option<String>,
    ) -> Result<(), QueueError> {
        self.accept_batch_with_html_origin(request_id, batch_id, jobs, "", None, html_local_origin)
    }

    /// 接收远程服务拉取到的整批任务。
    pub fn accept_remote_batch(
        &mut self,
        request_id: String,
        batch_id: String,
        jobs: Vec<PrintJobInput>,
        target: &str,
        device_id: Option<&str>,
    ) -> Result<(), QueueError> {
        self.accept_batch_with_html_origin(request_id, batch_id, jobs, target, device_id, None)
    }

    /// 预检通过后一次性接收整批任务。
    fn accept_batch_with_html_origin(
        &mut self,
        request_id: String,
        batch_id: String,
        jobs: Vec<PrintJobInput>,
        target: &str,
        device_id: Option<&str>,
        html_local_origin: Option<String>,
    ) -> Result<(), QueueError> {
        self.used_bytes += self.check_acceptance(&request_id, Some(&batch_id), &jobs, target)?;

        self.seen_batch_ids
            .insert((target.to_owned(), batch_id.clone()));
        for job in jobs {
            self.seen_job_ids
                .insert((target.to_owned(), job.job_id.clone()));
            let job_html_local_origin = html_local_origin_for_job(&job, &html_local_origin);
            self.pending.push_back(QueuedJob {
                attempt_id: uuid::Uuid::now_v7().to_string(),
                request_id: request_id.clone(),
                batch_id: Some(batch_id.clone()),
                job,
                html_local_origin: job_html_local_origin,
                remote: !target.is_empty(),
                remote_target: target.to_owned(),
                remote_device_id: device_id.map(str::to_owned),
            });
        }

        Ok(())
    }

    /// Called while the accepting socket still holds the queue mutex.
    pub fn last_attempts(&self, count: usize) -> Vec<String> {
        self.pending
            .iter()
            .rev()
            .take(count)
            .map(|j| j.attempt_id.clone())
            .collect()
    }

    /// 按 FIFO 顺序弹出下一个 worker 要处理的任务。
    pub fn pop_next(&mut self) -> Option<QueuedJob> {
        let job = self.pending.pop_front()?;
        self.used_bytes -= job.bytes();
        Some(job)
    }

    /// 取出最早可执行的任务，保留其余任务的相对顺序。
    pub fn dispatch_next(&mut self, ready: impl FnMut(&QueuedJob) -> bool) -> Option<QueuedJob> {
        let index = self.pending.iter().position(ready)?;
        let job = self.pending.remove(index)?;
        self.dispatched
            .push((job.attempt_id.clone(), job.summary(), job.bytes()));
        Some(job)
    }

    /// 按内部尝试 ID 更新，避免不同远程来源使用相同 job_id 时串单。
    pub fn update_progress(&mut self, attempt_id: &str, status: JobStatus, message: &str) {
        if let Some((_, info, _)) = self.dispatched.iter_mut().find(|(id, ..)| id == attempt_id) {
            info.status = status;
            info.message = Some(message.into());
        }
    }

    /// 任务退出时移除摘要，也适用于异常退出。
    pub fn finish(&mut self, attempt_id: &str) {
        if let Some(index) = self.dispatched.iter().position(|(id, ..)| id == attempt_id) {
            self.used_bytes -= self.dispatched.remove(index).2;
        }
    }

    /// 返回已派发和仍在等待派发的任务。
    pub fn snapshot(&self) -> Vec<PrintQueueJobInfo> {
        self.dispatched
            .iter()
            .map(|(_, info, _)| info.clone())
            .chain(self.pending.iter().map(QueuedJob::summary))
            .collect()
    }

    /// 返回当前尚未被 worker 取走的内存队列快照。
    pub fn pending_jobs(&self) -> Vec<QueuedJob> {
        self.pending.iter().cloned().collect()
    }
}

/// 只把已验证的本机 Origin 附加到与其完全同源的 HTML 作业。
fn html_local_origin_for_job(
    job: &PrintJobInput,
    html_local_origin: &Option<String>,
) -> Option<String> {
    let file_url = job.file_url.as_deref()?;
    let origin = validate_html_file_url(file_url)
        .ok()?
        .origin()
        .ascii_serialization();
    html_local_origin
        .as_ref()
        .filter(|allowed_origin| **allowed_origin == origin)
        .cloned()
}

fn validate_html_source(job: &PrintJobInput) -> Result<(), QueueError> {
    if job.format != SupportedFormat::Html {
        return Ok(());
    }

    let file_url = job
        .file_url
        .as_deref()
        .filter(|value| !value.is_empty())
        .ok_or(QueueError::InvalidMessage)?;
    validate_html_file_url(file_url)
        .map(|_| ())
        .map_err(|_| QueueError::InvalidMessage)
}
