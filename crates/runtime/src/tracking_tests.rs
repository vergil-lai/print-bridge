use super::*;
use crate::{
    config::AgentConfig,
    printing::*,
    protocol::{PrintJobInput, SupportedFormat},
    queue::process_job,
    remote_store::{NewRemoteJob, RemoteReportStatus, RemoteStore},
    task_history::TaskHistoryStore,
};
use print_bridge_core::printing::ColorMode;
use std::{
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

struct Fake {
    calls: Arc<AtomicUsize>,
    uncertain: bool,
    samples: AtomicUsize,
}
impl PrintBackend for Fake {
    fn list_printers(&self) -> PrintResult<Vec<PrinterInfo>> {
        Ok(vec![])
    }
    fn list_papers(&self, _: &str) -> PrintResult<Vec<PaperInfo>> {
        Ok(vec![])
    }
    fn print_pdf(&self, _: &Path, options: &PrintOptions) -> PrintResult<PrintSubmission> {
        if options.color_mode == ColorMode::Color {
            return Err(PrintError::ColorModeNotSupported);
        }
        assert!(options.duplex.is_double_sided());
        Err(PrintError::DuplexNotSupported)
    }
    fn print_raw(&self, _: &[u8], opt: &RawPrintOptions) -> PrintResult<PrintSubmission> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.uncertain {
            return Err(PrintError::Uncertain {
                stage: "end_doc",
                system_job_id: Some("72".into()),
                reason: "lost".into(),
            });
        }
        Ok(PrintSubmission {
            submitted_at: crate::printing::submitted_at_rfc3339(),
            system_job_id: Some("72".into()),
            tracking_supported: opt.printer_name == "A",
            backend: "mock".into(),
        })
    }
    fn observe_job(&self, queue: &str, id: &str, attempt: &str) -> Probe {
        assert_eq!((queue, id), ("A", "72"));
        if attempt == "reused" {
            return Probe::IdentityMismatch;
        }
        let status = match self.samples.fetch_add(1, Ordering::SeqCst) {
            0 | 2 | 4 => Progress::Printing,
            1 | 3 => Progress::Blocked,
            _ => Progress::Completed,
        };
        let mut o = Observation::new(status, Source::WindowsSpooler);
        if status == Progress::Blocked {
            o.reasons.push("paper_out".into());
        }
        Probe::Observed(o)
    }
}

fn state(uncertain: bool) -> (AgentState, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut cfg = AgentConfig::default();
    cfg.remote.enabled = true;
    cfg.remote.endpoint_url = Some("https://api.invalid/a".into());
    cfg.remote.bearer_token = Some("DO_NOT_REPORT".into());
    cfg.printing.report_job_status = true;
    (
        AgentState::with_printing(
            cfg,
            Box::new(Fake {
                calls: calls.clone(),
                uncertain,
                samples: AtomicUsize::new(0),
            }),
        )
        .with_task_history_store(TaskHistoryStore::open_in_memory().unwrap())
        .with_remote_store(RemoteStore::open_in_memory().unwrap()),
        calls,
    )
}
fn input(id: &str, printer: &str) -> QueuedJob {
    QueuedJob {
        attempt_id: id.into(),
        request_id: "request-1".into(),
        batch_id: Some("batch".into()),
        remote: false,
        remote_target: String::new(),
        remote_device_id: None,
        html_local_origin: None,
        job: PrintJobInput {
            job_id: format!("job-{id}"),
            format: SupportedFormat::Raw,
            printer_name: Some(printer.into()),
            data_base64: Some("c2VjcmV0".into()),
            file_url: None,
            html: None,
            renderer: None,
            wait_ms: None,
            duplex: None,
            color_mode: None,
            profile: None,
            resolved_profile: None,
            copies: None,
            paper: None,
        },
    }
}
async fn remote(s: &AgentState, id: &str) -> QueuedJob {
    let mut j = input(id, "A");
    j.remote = true;
    j.remote_device_id = s.config.read().await.remote.device_id.clone();
    j.remote_target = destination(&s.config.read().await.remote);
    s.remote_store
        .as_ref()
        .unwrap()
        .record_job_at(
            &NewRemoteJob {
                job_id: &j.job.job_id,
                request_id: &j.request_id,
                batch_id: Some("batch"),
                first_seen_at: "2026-01-01",
            },
            Some(&destination(&s.config.read().await.remote)),
        )
        .unwrap();
    j
}

#[tokio::test]
async fn duplex_rejection_survives_queue_and_remote_receipt_recovery() {
    check_rejection(
        None,
        crate::protocol::ErrorCode::DuplexNotSupported,
        DUPLEX_NOT_SUPPORTED,
    )
    .await;
}

#[tokio::test]
async fn color_rejection_survives_queue_and_remote_receipt_recovery() {
    check_rejection(
        Some(ColorMode::Color),
        crate::protocol::ErrorCode::ColorModeNotSupported,
        COLOR_MODE_NOT_SUPPORTED,
    )
    .await;
}

async fn check_rejection(
    color: Option<ColorMode>,
    expected: crate::protocol::ErrorCode,
    reason: &str,
) {
    use crate::protocol::{EffectivePaper, JobStatus};
    let (s, _) = state(false);
    let mut local = input("local", "A");
    let mut remote_job = remote(&s, "remote").await;
    let target = remote_job.remote_target.clone();
    for j in [&mut local, &mut remote_job] {
        j.job.format = SupportedFormat::Pdf;
        j.job.file_url = Some("data:application/pdf;base64,JVBERi0xLjcKJSVFT0Y=".into());
        j.job.data_base64 = None;
        j.job.paper = Some(EffectivePaper {
            width_mm: 210.,
            height_mm: 297.,
        });
        if color.is_some() {
            j.job.color_mode = color;
        } else {
            j.job.duplex = Some(print_bridge_core::printing::Duplex::ShortEdge);
        }
    }
    let mut statuses = s.subscribe_status_events();
    process_job(&s, local).await;
    let mut last = statuses.try_recv().unwrap();
    while let Ok(next) = statuses.try_recv() {
        last = next;
    }
    assert_eq!(last.status, JobStatus::Failed);
    assert_eq!(last.error_code, Some(expected));

    process_job(&s, remote_job).await;
    let store = s.remote_store.as_ref().unwrap();
    let pending = store.pending_at("9999", 10, Some(&target)).unwrap();
    let failed = pending
        .iter()
        .find(|e| e.status == RemoteReportStatus::Failed)
        .unwrap();
    assert_eq!(failed.message.as_deref(), Some(reason));
    let history = s.task_history.as_ref().unwrap();
    let recovered = RemoteStore::open_in_memory().unwrap();
    history.compensate(&recovered).unwrap();
    let receipts = recovered.pending_at("9999", 10, Some(&target)).unwrap();
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].message, failed.message);
}

#[tokio::test(start_paused = true)]
async fn repeated_blocks_are_not_reprints_or_legacy_failures() {
    let (s, calls) = state(false);
    let history = s.task_history.as_ref().unwrap();
    let j = remote(&s, "one").await;
    let mut events = s.monitor.events.subscribe();
    process_job(&s, j).await;
    for step in 0..6 {
        // Wait for the native test thread without auto-advancing the timeout.
        for _ in 0..10000 {
            if history.observations("one").unwrap().len() >= 4 + step {
                break;
            }
            tokio::task::yield_now().await;
        }
        if step == 1 {
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert!(events.try_recv().is_err());
            assert_eq!(
                history.observations("one").unwrap()[0].observation.status,
                Progress::Blocked
            );
            process_job(&s, input("two", "B")).await;
            let b = history.observations("two").unwrap();
            assert_eq!(b[0].tracking, Tracking::Unsupported);
            assert!(b[0].submitted_at.is_some() && b[0].completed_at.is_none());
        }
        tokio::time::advance(Duration::from_secs(2)).await;
    }
    let mut rows = history.observations("one").unwrap();
    rows.reverse();
    use Progress::*;
    assert_eq!(
        rows.iter()
            .map(|e| e.observation.status)
            .collect::<Vec<_>>(),
        [Queued, Preparing, Submitted, Printing, Blocked, Printing, Blocked, Printing, Completed]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert!(rows[8].completed_at.is_some());
    let target = destination(&s.config.read().await.remote);
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row.seq, i as u64 + 1);
        let pending = history.pending_details(&target, 10).unwrap();
        assert_eq!(pending.len(), 1);
        let (id, json) = &pending[0];
        assert_eq!(*id, row.event_id);
        assert!(!json.contains("DO_NOT_REPORT") && !json.contains("c2VjcmV0"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(json).unwrap()["event"],
            "job_status"
        );
        history.sent_detail(id, false, 20, 5).unwrap();
        assert!(history.pending_details(&target, 10).unwrap().is_empty());
        assert_eq!(history.pending_details(&target, 20).unwrap(), pending);
        history.sent_detail(id, true, 0, 5).unwrap();
    }
    assert!(history.pending_details(&target, 100).unwrap().is_empty());
    let reports = s
        .remote_store
        .as_ref()
        .unwrap()
        .pending_status_events("9999", 10)
        .unwrap();
    assert_eq!(reports.len(), 2);
    assert!(reports
        .iter()
        .any(|e| e.status == RemoteReportStatus::Success));
}
#[tokio::test]
async fn uncertain_id_recovery_and_clear_are_observation_only() {
    let (s, calls) = state(true);
    let j = remote(&s, "reused").await;
    process_job(&s, j).await;
    let history = s.task_history.as_ref().unwrap();
    let rows = history.observations("reused").unwrap();
    assert_eq!(rows[0].submission, Submission::Uncertain);
    assert_eq!(rows[0].system_job_id.as_deref(), Some("72"));
    let legacy = s
        .remote_store
        .as_ref()
        .unwrap()
        .pending_status_events("9999", 10)
        .unwrap();
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].status, RemoteReportStatus::Accepted);
    assert!(history.pending_details("other", now()).unwrap().is_empty());
    let mut a = Attempt::new(&s, &input("reused", "A")).await;
    a.event.seq = 99;
    history.clear().unwrap();
    a.emit(&s);
    assert!(history.recent_jobs(10).unwrap().is_empty());
    assert!(history.observations("reused").unwrap().is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn stale_missing_and_disappeared_jobs_never_complete() {
    let (s, _) = state(false);
    let mut a = Attempt::new(&s, &input("x", "A")).await;
    a.event.submission = Submission::Submitted;
    let mut n = 0;
    let status = || Probe::Observed(Observation::new(Progress::Printing, Source::Cups));
    a.apply(&s, status(), &mut n);
    a.apply(&s, status(), &mut n);
    assert_eq!(a.event.seq, 1);
    a.apply(&s, Probe::Unavailable, &mut n);
    assert!(a.event.stale);
    assert_eq!(a.event.observation.status, Progress::Printing);
    a.apply(&s, status(), &mut n);
    assert!(!a.event.stale);
    for _ in 0..MAX_MISSES {
        a.apply(&s, Probe::Missing, &mut n);
    }
    a.apply(&s, status(), &mut n);
    assert_eq!(a.event.observation.status, Progress::Unknown);
    assert_eq!(a.event.submission, Submission::Submitted);
    assert_eq!(a.event.tracking, Tracking::Stopped);
}
#[tokio::test]
async fn restart_in_handshake_verifies_token_and_rejects_old_sequence() {
    let (mut s, calls) = state(false);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.sqlite3");
    s = s.with_task_history_store(TaskHistoryStore::open(&path).unwrap());
    let j = input("reused", "A");
    let h = s.task_history.as_ref().unwrap();
    h.record_for(
        Some("reused"),
        &crate::task_history::NewTaskHistoryEvent {
            job_id: "same",
            request_id: None,
            batch_id: None,
            source: crate::task_history::TaskHistorySource::WebSocket,
            status: crate::task_history::TaskHistoryStatus::Queued,
            message: None,
            printer_name: Some("A"),
            paper_name: None,
            copies: None,
            occurred_at: "2026-01-01",
        },
    )
    .unwrap();
    let mut a = Attempt::new(&s, &j).await;
    a.event.system_job_id = Some("72".into());
    a.emit(&s);
    assert!(!h.save_attempt(&a, false).unwrap());
    let reopened = s
        .clone()
        .with_task_history_store(TaskHistoryStore::open(&path).unwrap());
    recover(&reopened);
    for _ in 0..2000 {
        if h.unfinished().unwrap().is_empty() {
            break;
        }
        tokio::task::yield_now().await;
    }
    let result = h.observations("reused").unwrap();
    assert_eq!(result[0].observation.reasons, ["identity_mismatch"]);
    assert_eq!(result[0].submission, Submission::Uncertain);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn remote_delivery_rejection_is_isolated_and_does_not_cross_endpoints() {
    use axum::{
        http::{HeaderMap, StatusCode},
        routing::post,
        Json, Router,
    };
    let (s, calls) = state(false);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::channel(12);
    let server = Router::new().route(
        "/a",
        post(
            move |headers: HeaderMap, Json(body): Json<serde_json::Value>| {
                let tx = tx.clone();
                async move {
                    assert_eq!(
                        headers.get("authorization").unwrap(),
                        "Bearer DO_NOT_REPORT"
                    );
                    let is_detail = body["event"] == "job_status";
                    tx.send(body).await.unwrap();
                    if is_detail {
                        StatusCode::NOT_FOUND
                    } else {
                        StatusCode::NO_CONTENT
                    }
                }
            },
        ),
    );
    let handle = tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
    let url = format!("http://{addr}/a");
    s.config.write().await.remote.endpoint_url = Some(url.clone());
    let config = s.config.read().await.remote.clone();
    let target = destination(&config);
    let mut j = remote(&s, "first").await;
    j.job.printer_name = Some("B".into());
    process_job(&s, j).await;
    let h = s.task_history.as_ref().unwrap();
    let client = RemoteClient::default();
    let mut upgraded = s.config.read().await.clone();
    upgraded.remote.heartbeat.enabled = true;
    let upgraded = s.save_config(upgraded).await.unwrap();
    assert_ne!(target, destination(&upgraded.remote));
    report(&s, &client).await.unwrap();
    let first = rx.try_recv().unwrap();
    assert_eq!(first["event"], "job_status");
    assert_eq!(
        Uuid::parse_str(first["event_id"].as_str().unwrap())
            .unwrap()
            .get_version_num(),
        7
    );
    assert_eq!(first["seq"], 1);
    let retained = h.pending_details(&target, now() + 4000).unwrap();
    assert_eq!(retained[0].0, first["event_id"]);
    s.config.write().await.remote.endpoint_url = Some(format!("http://{addr}/other"));
    report(&s, &client).await.unwrap();
    crate::remote_worker::report_pending_once(&s, &client)
        .await
        .unwrap();
    assert!(rx.try_recv().is_err());
    s.config.write().await.remote = config;
    crate::remote_worker::report_pending_once(&s, &client)
        .await
        .unwrap();
    let mut delivered = [rx.try_recv().unwrap(), rx.try_recv().unwrap()];
    delivered.sort_by_key(|e| e["status"].as_str().unwrap().to_owned());
    assert_eq!(delivered[0]["status"], "accepted");
    assert_eq!(delivered[1]["status"], "success");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.pending_details(&target, now() + 4000).unwrap(), retained);
    handle.abort();
}

#[tokio::test]
async fn legacy_history_migration_and_disabled_reporting() {
    let (mut s, calls) = state(false);
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("legacy.sqlite3");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE task_history_jobs(job_id TEXT PRIMARY KEY,request_id TEXT,batch_id TEXT,source TEXT NOT NULL,current_status TEXT NOT NULL,current_message TEXT,printer_name TEXT,paper_name TEXT,copies INTEGER,created_at TEXT,updated_at TEXT,finished_at TEXT);
        INSERT INTO task_history_jobs(job_id,source,current_status,created_at,updated_at,finished_at) VALUES('job-old','remote','submitted','t','t','t');").unwrap();
    drop(db);
    s = s.with_task_history_store(TaskHistoryStore::open(&path).unwrap());
    let h = s.task_history.as_ref().unwrap();
    let old = h.recent_jobs(1).unwrap();
    assert!(old[0].tracking.is_none() && old[0].finished_at.is_none());
    rusqlite::Connection::open(&path).unwrap().execute(
        "INSERT INTO task_history_events(job_id,status,message,occurred_at) VALUES('job-old','submitted','legacy only','t')",[]).unwrap();
    s.config.write().await.printing.report_job_status = false;
    s.config.write().await.printing.track_jobs = false;
    process_job(&s, remote(&s, "old").await).await;
    assert_eq!(h.recent_jobs(10).unwrap().len(), 2);
    let legacy = h.events_for_attempt("job-old", None).unwrap();
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].message.as_deref(), Some("legacy only"));
    let current = h.events_for_attempt("job-old", Some("old")).unwrap();
    assert!(current.len() >= 3);
    assert_eq!(h.events_for_job("job-old").unwrap(), current);
    use print_bridge_cli::{Command, CommandExecutor, CommandResult};
    let executor = crate::RuntimeCommandExecutor::new(s.clone(), "127.0.0.1:0".parse().unwrap());
    let result = executor
        .execute(Command::GetTaskHistoryEvents {
            job_id: "job-old".into(),
            attempt_id: None,
        })
        .await
        .unwrap();
    assert!(matches!(result, CommandResult::TaskHistoryEvents(events) if events == current));
    assert!(current
        .iter()
        .all(|v| v.message.as_deref() != Some("legacy only")));
    assert!(h
        .events_for_attempt("job-old", Some("unrelated"))
        .unwrap()
        .is_empty());
    let status = h.observations("old").unwrap();
    assert_eq!(status[0].tracking, Tracking::Stopped);
    assert!(status[0].completed_at.is_none());
    assert!(h
        .pending_details(&destination(&s.config.read().await.remote), now())
        .unwrap()
        .is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn clear_keeps_live_subscribers_outbox_and_receipt_recovery() {
    use crate::task_history::{NewTaskHistoryEvent, TaskHistorySource, TaskHistoryStatus};
    let (s, calls) = state(false);
    let h = s.task_history.as_ref().unwrap();
    let mut rx = s.monitor.events.subscribe();
    let mut remote_job = remote(&s, "rem").await;
    remote_job.job.printer_name = Some("B".into());
    let target = remote_job.remote_target.clone();
    for j in [input("local", "B"), remote_job] {
        h.record_for(
            Some(&j.attempt_id),
            &NewTaskHistoryEvent {
                job_id: &j.job.job_id,
                request_id: Some(&j.request_id),
                batch_id: None,
                source: if j.remote {
                    TaskHistorySource::Remote
                } else {
                    TaskHistorySource::WebSocket
                },
                status: TaskHistoryStatus::Queued,
                message: None,
                printer_name: None,
                paper_name: None,
                copies: None,
                occurred_at: "t",
            },
        )
        .unwrap();
        if !j.remote {
            h.clear().unwrap();
        }
        queued(&s, &j).await;
        h.clear().unwrap();
        assert!(h.recent_jobs(20).unwrap().is_empty());
        assert_eq!(h.unfinished().unwrap().len(), 1);
        submit(
            &s,
            &j,
            Input::Raw(
                vec![1],
                RawPrintOptions {
                    printer_name: "B".into(),
                },
            ),
            s.print_lock.clone().read_owned().await,
        )
        .await
        .unwrap();
        assert!(h.observations(&j.attempt_id).unwrap().is_empty());
        assert!(h.unfinished().unwrap().is_empty());
    }
    h.clear().unwrap();
    assert!(h.recent_jobs(20).unwrap().is_empty());
    let mut live = Vec::new();
    while let Ok(e) = rx.try_recv() {
        assert_eq!(e.attempt_id, "local");
        live.push(e.observation.status);
    }
    assert_eq!(
        live,
        [Progress::Queued, Progress::Preparing, Progress::Submitted]
    );
    for seq in 1..=3 {
        let events = h.pending_details(&target, now()).unwrap();
        let (id, payload) = &events[0];
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(payload).unwrap()["seq"],
            seq
        );
        h.sent_detail(id, true, 0, 1).unwrap();
    }
    let store = s.remote_store.as_ref().unwrap();
    h.compensate(store).unwrap();
    h.compensate(store).unwrap();
    assert_eq!(
        store.pending_at("9999", 10, Some(&target)).unwrap().len(),
        1
    );
    assert!(store
        .pending_at("9999", 10, Some("other"))
        .unwrap()
        .is_empty());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn equivalent_ids_on_two_services_have_independent_queue_and_receipts() {
    let (s, calls) = state(false);
    let mut queue = crate::queue::QueueState::default();
    let store = s.remote_store.as_ref().unwrap();
    let mut targets = Vec::new();
    for endpoint in ["https://api.invalid/a", "https://api.invalid/b"] {
        let device = endpoint.rsplit('/').next();
        s.config.write().await.remote.endpoint_url = Some(endpoint.into());
        s.config.write().await.remote.device_id = device.map(str::to_owned);
        let target = destination(&s.config.read().await.remote);
        let job = input("one", "B").job;
        let entry = NewRemoteJob {
            job_id: &job.job_id,
            request_id: "req",
            batch_id: Some("batch"),
            first_seen_at: "t",
        };
        assert!(store.record_job_at(&entry, Some(&target)).unwrap());
        assert!(!store.record_job_at(&entry, Some(&target)).unwrap());
        queue
            .accept_remote_batch(
                "req".into(),
                "batch".into(),
                vec![job.clone()],
                &target,
                device,
            )
            .unwrap();
        assert!(queue
            .accept_remote_batch("req".into(), "batch".into(), vec![job], &target, device)
            .is_err());
        targets.push((target, device.unwrap()));
    }
    let mut ws = s.status_events.subscribe();
    // Both were accepted before the worker started, while the active endpoint is now B.
    while let Some(j) = queue.pop_next() {
        process_job(&s, j).await;
    }
    let history = s.task_history.as_ref().unwrap();
    history.compensate(store).unwrap();
    for (target, device) in &targets {
        let details = history.pending_details(target, now()).unwrap();
        assert_eq!(details.len(), 1);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&details[0].1).unwrap()["device_id"],
            *device
        );
        let rows = store.pending_at("9999", 20, Some(target)).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|e| e.status == RemoteReportStatus::Success));
        assert!(rows
            .iter()
            .any(|e| e.status == RemoteReportStatus::Accepted));
    }
    assert!(ws.try_recv().is_err());
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}
