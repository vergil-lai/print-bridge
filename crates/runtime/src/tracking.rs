//! Submit once. Observers carry only spool identifiers and never the printable payload.
use crate::{
    printing::{PrintError, PrintOptions, PrintSubmission, RawPrintOptions},
    queue::QueuedJob,
    remote_client::RemoteClient,
    state::AgentState,
};
use print_bridge_core::tracking::*;
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use time::OffsetDateTime;
use tokio::sync::{broadcast, Semaphore};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const LIFE: i64 = 1800;
const MAX_MISSES: u8 = 6;
pub(crate) struct Monitor {
    pub events: broadcast::Sender<JobEvent>,
    pub stop: CancellationToken,
    permits: Arc<Semaphore>,
    pub(crate) probes: Arc<Semaphore>,
    preparing: Mutex<std::collections::HashMap<String, Attempt>>,
}
impl Default for Monitor {
    fn default() -> Self {
        Self {
            events: broadcast::channel(256).0,
            stop: CancellationToken::new(),
            permits: Arc::new(Semaphore::new(128)),
            probes: Arc::new(Semaphore::new(6)),
            preparing: Mutex::default(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Attempt {
    pub event: JobEvent,
    pub remote: bool,
    pub target: Option<String>,
    #[serde(default)]
    pub(crate) receipt_target: String,
    expires: i64,
    #[serde(skip)]
    live: bool,
}

/// Do not persist credentials, query parameters or endpoint URLs in task history.
pub fn destination(config: &crate::config::RemoteConfig) -> String {
    print_bridge_cli::config_transfer::sha256_hex(
        format!(
            "{}\n{}",
            config.endpoint_url.as_deref().unwrap_or_default().trim(),
            config.effective_device_id().unwrap_or_default()
        )
        .as_bytes(),
    )
}
/// Seconds since epoch for recovery and outbox scheduling.
fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

impl Attempt {
    /// Create one identity per accepted child, including batch and RAW jobs.
    async fn new(s: &AgentState, j: &QueuedJob) -> Self {
        let cfg = s.config.read().await;
        let raw = j.job.format == crate::protocol::SupportedFormat::Raw;
        let target = if j.remote && cfg.printing.report_job_status && cfg.remote.enabled {
            Some(j.remote_target.clone())
        } else {
            None
        };
        let printer_id = j.job.printer_name.clone().unwrap_or_default();
        Self {
            remote: j.remote,
            receipt_target: j.remote_target.clone(),
            target,
            expires: now() + LIFE,
            live: true,
            event: JobEvent {
                schema_version: 1,
                attempt_id: j.attempt_id.clone(),
                job_id: j.job.job_id.clone(),
                request_id: j.request_id.clone(),
                batch_id: j.batch_id.clone(),
                event_id: String::new(),
                seq: 0,
                printer_id,
                device_id: j.remote_device_id.clone(),
                backend: Some(s.printing.backend_id(raw).into()),
                system_job_id: None,
                submission: Submission::Pending,
                confirmation: Confirmation::Agent,
                tracking: Tracking::Active,
                observation: Observation::new(Progress::Queued, Source::Agent),
                occurred_at: String::new(),
                observed_at: String::new(),
                stale: false,
                submitted_at: None,
                tracking_ended_at: None,
                completed_at: None,
            },
        }
    }
    /// 常规回执与详细回执只带可公开的错误码。
    pub(crate) fn error_code(&self) -> Option<&'static str> {
        if self.event.submission != Submission::Rejected {
            return None;
        }
        self.event
            .observation
            .reasons
            .iter()
            .find_map(|reason| match reason.as_str() {
                DUPLEX_NOT_SUPPORTED => Some(DUPLEX_NOT_SUPPORTED),
                COLOR_MODE_NOT_SUPPORTED => Some(COLOR_MODE_NOT_SUPPORTED),
                "printer_not_found" => Some("PRINTER_NOT_FOUND"),
                "paper_not_found" => Some("PAPER_NOT_FOUND"),
                _ => None,
            })
    }

    /// Only allowlisted data crosses the reporting boundary.
    pub fn payload(&self, kind: &str) -> serde_json::Value {
        let mut body = serde_json::to_value(&self.event).expect("serializable event");
        body["event"] = kind.into();
        if let Some(code) = self.error_code() {
            body["error_code"] = code.into();
        }
        body
    }
    /// Pending receipts are retained even if monitoring is subsequently disabled.
    pub fn active(&self) -> bool {
        self.event.tracking == Tracking::Active
    }
    /// Preserve ordering across retries, restarts and repeated paper outages.
    fn emit(&mut self, s: &AgentState) {
        let e = &mut self.event;
        e.seq += 1;
        e.event_id = Uuid::now_v7().to_string();
        e.occurred_at = crate::printing::submitted_at_rfc3339();
        if !e.stale {
            e.observed_at = e.occurred_at.clone();
        }
        if e.tracking != Tracking::Active {
            e.tracking_ended_at = Some(e.occurred_at.clone());
        }
        if e.observation.status == Progress::Completed {
            e.completed_at = Some(e.observed_at.clone());
        }
        if let Some(h) = &s.task_history {
            match h.save_attempt(self, self.target.is_some()) {
                Err(err) => log::warn!("tracking storage: {err}"),
                Ok(false) => return,
                Ok(true) => {}
            }
        }
        if self.live && !self.remote {
            let _ = s.monitor.events.send(self.event.clone());
        }
    }
    /// End observation without guessing a paper result.
    fn stop(&mut self, s: &AgentState, reason: &str) {
        self.event.tracking = Tracking::Stopped;
        self.event.observation = Observation::new(Progress::Unknown, Source::Agent);
        self.event.observation.reasons.push(reason.into());
        self.event.confirmation = Confirmation::Agent;
        self.event.stale = true;
        self.emit(s);
    }
    /// Dedupe only adjacent equivalent observations. No device mapping is inferred.
    fn apply(&mut self, s: &AgentState, probe: Probe, misses: &mut u8) {
        if !self.active() {
            return;
        }
        match probe {
            Probe::Unsupported => {
                self.event.tracking = Tracking::Unsupported;
                self.emit(s);
            }
            Probe::IdentityMismatch => self.stop(s, "identity_mismatch"),
            Probe::Missing | Probe::Unavailable => {
                *misses += 1;
                if *misses >= MAX_MISSES {
                    self.stop(
                        s,
                        if matches!(probe, Probe::Missing) {
                            "job_disappeared"
                        } else {
                            "tracking_unavailable"
                        },
                    );
                } else if !self.event.stale {
                    self.event.stale = true;
                    self.emit(s);
                }
            }
            Probe::Observed(mut o) => {
                *misses = 0;
                o.reasons.sort();
                o.reasons.dedup();
                if o == self.event.observation && !self.event.stale {
                    return;
                }
                self.event.stale = false;
                if o.terminal() {
                    self.event.tracking = Tracking::Stopped;
                }
                self.event.confirmation = Confirmation::Spooler;
                self.event.observation = o;
                self.emit(s);
            }
        }
    }
}

/// Keep the small preparation record separate from temporary files and HTML.
pub(crate) async fn queued(s: &AgentState, j: &QueuedJob) {
    let mut a = Attempt::new(s, j).await;
    a.emit(s);
    s.monitor
        .preparing
        .lock()
        .unwrap()
        .insert(j.attempt_id.clone(), a);
}

pub(crate) const DUPLEX_NOT_SUPPORTED: &str = "DUPLEX_NOT_SUPPORTED";
pub(crate) const COLOR_MODE_NOT_SUPPORTED: &str = "COLOR_MODE_NOT_SUPPORTED";

/// Preparation failures are definitive, unlike a broken submission pipe.
pub(crate) fn rejected(s: &AgentState, j: &QueuedJob) {
    if let Some(mut a) = s.monitor.preparing.lock().unwrap().remove(&j.attempt_id) {
        a.event.submission = Submission::Rejected;
        a.event.observation.status = Progress::Failed;
        a.event
            .observation
            .reasons
            .push("preparation_failed".into());
        a.event.tracking = Tracking::Stopped;
        a.emit(s);
    }
}
pub(crate) enum Input {
    Pdf(PathBuf, PrintOptions, tokio::sync::OwnedSemaphorePermit),
    Raw(Vec<u8>, RawPrintOptions),
}

/// Protect only the actual submission. Early ID persistence does not depend on receiving EndDoc.
pub(crate) async fn submit(
    s: &AgentState,
    j: &QueuedJob,
    input: Input,
    guard: tokio::sync::OwnedRwLockReadGuard<()>,
) -> Result<PrintSubmission, PrintError> {
    let pending = s.monitor.preparing.lock().unwrap().remove(&j.attempt_id);
    let mut a = match pending {
        Some(a) => a,
        None => Attempt::new(s, j).await,
    };
    a.event.printer_id = match &input {
        Input::Pdf(_, o, _) => o.printer_name.clone(),
        Input::Raw(_, o) => o.printer_name.clone(),
    };
    a.event.observation.status = Progress::Preparing;
    a.emit(s);
    let enabled = s.config.read().await.printing.track_jobs;
    let mut watch = if enabled { early_watch(s, &a) } else { None };
    let signal = watch.as_mut().map(|v| v.0.clone());
    let state = s.clone();
    let shared = Arc::new(Mutex::new(a));
    let job = shared.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        let id = job.lock().unwrap().event.attempt_id.clone();
        let started = |id: String| {
            if let Some(tx) = &signal {
                tx.send_replace(Some(id.clone()));
            }
            let mut a = job.lock().unwrap();
            a.event.system_job_id = Some(id);
            a.emit(&state);
        };
        let ctx = SubmitContext {
            attempt_id: &id,
            started: &started,
        };
        match input {
            Input::Pdf(path, opt, _permit) => state.printing.submit_pdf(&path, &opt, &ctx),
            Input::Raw(data, opt) => state.printing.submit_raw(&data, &opt, &ctx),
        }
    })
    .await
    .unwrap_or_else(|_| {
        Err(PrintError::Uncertain {
            stage: "worker",
            system_job_id: None,
            reason: "worker terminated".into(),
        })
    });
    let mut a = shared.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let e = &mut a.event;
    match &result {
        Ok(sub) => {
            e.submission = Submission::Submitted;
            e.submitted_at = Some(sub.submitted_at.clone());
            e.observation.status = Progress::Submitted;
            e.backend = Some(sub.backend.clone());
            e.system_job_id = sub.system_job_id.clone();
            if !sub.tracking_supported || e.system_job_id.is_none() {
                e.tracking = Tracking::Unsupported;
            }
        }
        Err(PrintError::Uncertain {
            system_job_id,
            stage,
            ..
        }) => {
            e.system_job_id = system_job_id.clone().or(e.system_job_id.take());
            e.submission = Submission::Uncertain;
            e.observation.status = Progress::Unknown;
            e.observation.reasons = vec!["submission_uncertain".into(), stage.to_string()];
            if e.system_job_id.is_none() {
                e.tracking = Tracking::Stopped;
            }
        }
        Err(err) => {
            e.submission = Submission::Rejected;
            e.observation.status = Progress::Failed;
            let reason = match err {
                PrintError::PaperNotFound(_) => "paper_not_found",
                PrintError::DuplexNotSupported => DUPLEX_NOT_SUPPORTED,
                PrintError::ColorModeNotSupported => COLOR_MODE_NOT_SUPPORTED,
                PrintError::PrinterNotFound(_) => "printer_not_found",
                _ => "submission_rejected",
            };
            e.observation.reasons.push(reason.into());
            e.tracking = Tracking::Stopped;
        }
    }
    if !enabled && e.tracking == Tracking::Active {
        e.tracking = Tracking::Stopped;
        e.observation.reasons.push("tracking_disabled".into());
    }
    if !s.config.read().await.printing.report_job_status {
        a.target = None;
    }
    a.expires = now() + LIFE;
    a.emit(s);
    if a.active() {
        // Closing the ID sender signals the end of submission to the native listener.
        launch(s.clone(), a, watch.map(|(_, receiver)| receiver));
    }
    result
}

pub(crate) type Early = (
    tokio::sync::watch::Sender<Option<String>>,
    tokio::sync::mpsc::Receiver<Probe>,
);
/// Subscribe before starting the worker; a failed listener never gates submission.
fn early_watch(_s: &AgentState, _a: &Attempt) -> Option<Early> {
    #[cfg(windows)]
    if _a
        .event
        .backend
        .as_deref()
        .is_some_and(|v| v.starts_with("windows-"))
    {
        return crate::printing::early_watch(
            &_a.event,
            _s.monitor.probes.clone(),
            _s.monitor.stop.clone(),
        );
    }
    None
}

/// Isolate native calls. A hung driver retains its permit even after the waiter times out.
pub(crate) async fn blocking<T: Send + 'static>(
    permits: Arc<Semaphore>,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let permit = permits.acquire_owned().await.ok()?;
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let _permit = permit;
            let _ = tx.send(f());
        })
        .ok()?;
    rx.await.ok()
}

/// Polling never owns the print lock or a path. Native notification samples are consumed first.
fn launch(s: AgentState, mut a: Attempt, mut early: Option<tokio::sync::mpsc::Receiver<Probe>>) {
    let Ok(permit) = s.monitor.permits.clone().try_acquire_owned() else {
        a.stop(&s, "tracking_capacity");
        return;
    };
    tokio::spawn(async move {
        let _permit = permit;
        let mut misses = 0;
        let remaining = (a.expires - now()).clamp(0, LIFE) as u64;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(remaining);
        while a.active() {
            if !s.config.read().await.printing.track_jobs {
                a.stop(&s, "tracking_disabled");
                break;
            }
            let observe = async {
                if let Some(rx) = &mut early {
                    // A slow notification provider must not consume the whole query timeout.
                    if let Ok(Some(p)) =
                        tokio::time::timeout(Duration::from_secs(2), rx.recv()).await
                    {
                        return p;
                    }
                    early = None;
                }
                let (backend, queue, id, token) = (
                    s.printing.clone(),
                    a.event.printer_id.clone(),
                    a.event.system_job_id.clone().unwrap_or_default(),
                    a.event.attempt_id.clone(),
                );
                blocking(s.monitor.probes.clone(), move || {
                    backend.observe_job(&queue, &id, &token)
                })
                .await
                .unwrap_or(Probe::Unavailable)
            };
            let probe = tokio::select! {
                biased;
                _=s.monitor.stop.cancelled()=>return,
                _=tokio::time::sleep_until(deadline)=>{a.stop(&s,"tracking_timeout");return},
                p=tokio::time::timeout(Duration::from_secs(6),observe)=>match p{Ok(p)=>p,Err(_)=>{a.stop(&s,"tracking_timeout");return}},
            };
            if !s.config.read().await.printing.report_job_status {
                a.target = None;
            }
            a.apply(&s, probe, &mut misses);
            if a.active() && early.is_none() {
                tokio::select! {_=s.monitor.stop.cancelled()=>return,_=tokio::time::sleep(Duration::from_secs(2))=>{}}
            }
        }
    });
}

/// Restore observations only. A pending handshake after restart cannot prove submission.
pub(crate) fn recover(s: &AgentState) {
    if let Some(h) = &s.task_history {
        match h.unfinished() {
            Ok(rows) => {
                for mut a in rows {
                    if a.event.submission == Submission::Pending {
                        a.event.submission = Submission::Uncertain;
                        a.event.observation.status = Progress::Unknown;
                        a.event.observation.reasons = vec!["restart_without_receipt".into()];
                        a.emit(s);
                    }
                    if a.expires <= now() || a.event.system_job_id.is_none() {
                        a.stop(s, "restart_unverifiable");
                    } else {
                        launch(s.clone(), a, None);
                    }
                }
            }
            Err(e) => log::warn!("cannot recover tracking: {e}"),
        }
    }
}
/// Cancel delivery independently from printer submission.
pub(crate) async fn run(s: AgentState) {
    let client = RemoteClient::default();
    loop {
        tokio::select! {_=s.monitor.stop.cancelled()=>break,_=tokio::time::sleep(Duration::from_secs(1))=>{}}
        tokio::select! {_=s.monitor.stop.cancelled()=>break,res=report(&s,&client)=>if let Err(e)=res{log::warn!("job_status store: {e}");}}
    }
}

/// Independent delivery loop, so an unsupported callback cannot block legacy polling.
pub(crate) async fn report(s: &AgentState, client: &RemoteClient) -> rusqlite::Result<()> {
    let Some(h) = &s.task_history else {
        return Ok(());
    };
    let config = s.config.read().await.clone();
    let remote = &config.remote;
    if !remote.enabled || !config.printing.report_job_status {
        return Ok(());
    }
    let target = match &s.remote_store {
        Some(store) => store.task_target(remote)?,
        None => destination(remote),
    };
    for (id, body) in h.pending_details(&target, now())? {
        let current = s.config.read().await;
        if !current.printing.report_job_status || !current.remote.same_task_settings(remote) {
            break;
        }
        drop(current);
        let ok = client.report_detail(remote, body).await.is_ok();
        h.sent_detail(
            &id,
            ok,
            now() + remote.poll_interval_seconds.clamp(1, 3600) as i64,
            remote.max_report_retries.max(1),
        )?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "tracking_tests.rs"]
mod tests;
