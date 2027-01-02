use super::*;
use crate::{
    config::AgentConfig, printing::*, remote_store::*, remote_worker,
    task_history::TaskHistoryStore,
};
use axum::{
    body::Bytes,
    http::{HeaderMap, Method, StatusCode, Uri},
    Router,
};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering::SeqCst},
        Arc,
    },
};
use tokio::{net::TcpListener, sync::mpsc, time::advance};

struct Request(Method, String, HeaderMap, Value);
struct Server {
    url: String,
    rx: mpsc::UnboundedReceiver<Request>,
    code: Arc<AtomicUsize>,
}
impl Server {
    async fn start(location: String) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::unbounded_channel();
        let code = Arc::new(AtomicUsize::new(204));
        let response = code.clone();
        let app = Router::new().fallback(
            move |method: Method, path: Uri, headers: HeaderMap, body: Bytes| {
                let code = response.load(SeqCst);
                let location = location.clone();
                let tx = tx.clone();
                async move {
                    let payload = serde_json::from_slice(&body).unwrap_or_default();
                    tx.send(Request(method, path.to_string(), headers, payload))
                        .unwrap();
                    if code == 0 {
                        std::future::pending::<()>().await;
                    }
                    let mut reply = axum::http::Response::builder()
                        .status(StatusCode::from_u16(code as u16).unwrap());
                    if code == 429 {
                        reply = reply.header("retry-after", "75");
                    }
                    if matches!(code, 307 | 308) {
                        reply = reply.header("location", location);
                    }
                    let task = json!({"type":"print","job_id":"never","request_id":"unexpected",
                        "format":"pdf","file_url":"https://invalid.test/secret.pdf"});
                    let body = if code == 200 {
                        task.to_string()
                    } else {
                        String::new()
                    };
                    reply.body(axum::body::Body::from(body)).unwrap()
                }
            },
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, rx, code }
    }
    async fn next(&mut self) -> Request {
        for _ in 0..20000 {
            if let Ok(v) = self.rx.try_recv() {
                return v;
            }
            tokio::task::yield_now().await;
        }
        panic!("missing request")
    }
    fn empty(&mut self) {
        assert!(self.rx.try_recv().is_err());
    }
}
async fn settle() {
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
}
fn config(a: &Server) -> AgentConfig {
    let mut cfg = AgentConfig::default();
    cfg.remote.endpoint_url = Some(format!("{}/tasks?key=private", a.url));
    cfg.remote.bearer_token = Some("token-a".into());
    cfg.remote.device_id = Some("warehouse".into());
    cfg.remote.device_name = Some("仓库打印工作站".into());
    cfg.remote.heartbeat.enabled = true;
    cfg.remote.heartbeat.include_printers = false;
    cfg.remote.heartbeat.interval_seconds = 10;
    cfg
}
#[tokio::test]
async fn shutdown_interrupts_a_stalled_remote_poll() {
    let mut server = Server::start(String::new()).await;
    server.code.store(0, SeqCst);
    let mut cfg = config(&server);
    cfg.remote.enabled = true;
    cfg.remote.heartbeat.enabled = false;
    let state = AgentState::new(cfg).with_remote_store(RemoteStore::open_in_memory().unwrap());
    let stop = state.monitor.stop.clone();
    let worker = tokio::spawn(remote_worker::run_worker_until(state, stop.child_token()));
    assert_eq!(server.next().await.0, Method::GET);
    stop.cancel();
    timeout(Duration::from_secs(2), worker)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn shutdown_while_waiting_for_queue_does_not_claim_remote_job() {
    let mut server = Server::start(String::new()).await;
    server.code.store(200, SeqCst);
    let mut cfg = config(&server);
    cfg.remote.enabled = true;
    let state =
        AgentState::new(cfg.clone()).with_remote_store(RemoteStore::open_in_memory().unwrap());
    let mut queue = state.queue.lock().await;
    let worker = state.clone();
    let client = RemoteClient::default();
    let poll = tokio::spawn(async move { remote_worker::poll_once(&worker, &client).await });
    server.next().await;
    // 单线程运行时中，锁交给等待中的轮询任务后，在它恢复执行前触发退出。
    loop {
        tokio::task::yield_now().await;
        assert!(!poll.is_finished());
        drop(queue);
        let Ok(guard) = state.queue.try_lock() else {
            break;
        };
        queue = guard;
    }
    state.monitor.stop.cancel();
    let outcome = poll.await.unwrap().unwrap();
    assert_eq!((outcome.received, outcome.enqueued), (1, 0));
    let mut restarted = AgentState::new(cfg);
    restarted.remote_store = state.remote_store;
    let retry = remote_worker::poll_once(&restarted, &RemoteClient::default())
        .await
        .unwrap();
    assert_eq!((retry.enqueued, retry.duplicated), (1, 0));
}

#[tokio::test]
async fn trimming_device_id_does_not_requeue_the_same_remote_job() {
    let mut server = Server::start(String::new()).await;
    server.code.store(200, SeqCst);
    let mut cfg = config(&server);
    cfg.remote.enabled = true;
    cfg.remote.device_id = Some(" warehouse ".into());
    let state =
        AgentState::new(cfg.clone()).with_remote_store(RemoteStore::open_in_memory().unwrap());
    let client = RemoteClient::default();
    let first = remote_worker::poll_once(&state, &client).await.unwrap();
    assert_eq!(first.enqueued, 1);
    assert_eq!(
        server.next().await.2["x-printbridge-device-id"],
        "warehouse"
    );
    cfg.remote.device_id = Some("warehouse".into());
    state.save_config(cfg).await.unwrap();
    let second = remote_worker::poll_once(&state, &client).await.unwrap();
    assert_eq!(
        server.next().await.2["x-printbridge-device-id"],
        "warehouse"
    );
    assert_eq!((second.enqueued, second.duplicated), (0, 1));
    let mut queue = state.queue.lock().await;
    assert_eq!(
        queue.pop_next().unwrap().remote_device_id.as_deref(),
        Some("warehouse")
    );
    assert!(queue.pop_next().is_none());
}

#[tokio::test]
async fn anonymous_upgrade_keeps_dedup_and_receipts_after_restart() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("remote.db");
    let path = tmp.path().join("config.json");
    let mut a = Server::start(String::new()).await;
    a.code.store(200, SeqCst);
    let mut cfg = config(&a);
    cfg.remote.enabled = true;
    cfg.remote.device_id = None;
    cfg.remote.heartbeat.enabled = false;
    let old = destination(&cfg.remote);
    let state = AgentState::with_config_path(cfg.clone(), path.clone())
        .with_remote_store(RemoteStore::open(&db).unwrap());
    let client = RemoteClient::default();
    assert_eq!(
        remote_worker::poll_once(&state, &client)
            .await
            .unwrap()
            .enqueued,
        1
    );
    a.next().await;
    cfg.app.autostart = !cfg.app.autostart;
    assert!(state
        .save_config(cfg.clone())
        .await
        .unwrap()
        .remote
        .device_id
        .is_none());
    let original_url = cfg.remote.endpoint_url.clone();
    cfg.remote.endpoint_url = Some(format!("{}/other", a.url));
    cfg = state.save_config(cfg).await.unwrap();
    assert!(cfg.remote.device_id.is_none());
    cfg.remote.heartbeat.enabled = true;
    let mut saved = state.save_config(cfg).await.unwrap();
    saved.remote.endpoint_url = original_url;
    let saved = state.save_config(saved).await.unwrap();
    let id = saved.remote.device_id.as_deref().unwrap();
    assert_eq!(Uuid::parse_str(id).unwrap().get_version_num(), 7);
    state
        .remote_store
        .as_ref()
        .unwrap()
        .insert_status_at(
            &NewRemoteStatusEvent {
                job_id: "never",
                request_id: "unexpected",
                batch_id: None,
                status: RemoteReportStatus::Success,
                message: None,
                occurred_at: "1970-01-01T00:00:00Z",
                next_retry_at: "1970-01-01T00:00:00Z",
            },
            &old,
        )
        .unwrap();
    drop(state);
    let state = AgentState::new(AgentConfig::load(&path).unwrap())
        .with_remote_store(RemoteStore::open(&db).unwrap());
    assert_eq!(
        remote_worker::poll_once(&state, &client)
            .await
            .unwrap()
            .duplicated,
        1
    );
    assert_eq!(a.next().await.2["x-printbridge-device-id"], id);
    remote_worker::report_pending_once(&state, &client)
        .await
        .unwrap();
    assert_eq!(a.next().await.3["event"], "status");
    let store = state.remote_store.as_ref().unwrap();
    let mut other = saved.remote.clone();
    other.endpoint_url = Some(format!("{}/other", a.url));
    assert_ne!(store.task_target(&other).unwrap(), old);
    other = saved.remote.clone();
    other.device_id = Some("custom".into());
    assert_ne!(store.task_target(&other).unwrap(), old);
}

#[tokio::test]
async fn stale_desktop_save_cannot_restore_a_revoked_token() {
    use print_bridge_cli::{Command, CommandExecutor};
    let mut before = AgentConfig::default();
    before.remote.heartbeat.endpoint_url = Some("https://example.test/h".into());
    before.remote.heartbeat.bearer_token = Some("revoked".into());
    let s = AgentState::new(before.clone());
    let executor = crate::RuntimeCommandExecutor::new(s.clone(), "127.0.0.1:0".parse().unwrap());
    let mut current = before.clone();
    current.remote.heartbeat.bearer_token = None;
    let current = s.save_config(current).await.unwrap();
    let result = executor
        .execute(Command::SaveConfigIfCurrent {
            config: Box::new(before.clone()),
            expected: Box::new(before),
        })
        .await;
    assert!(result.is_err());
    assert_eq!(*s.config.read().await, current);
    executor
        .execute(Command::SaveConfigIfCurrent {
            config: Box::new(current.clone()),
            expected: Box::new(current),
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn successful_saved_endpoint_test_resumes_paused_task_worker() {
    use print_bridge_cli::{Command, CommandExecutor};
    let mut a = Server::start(String::new()).await;
    a.code.store(401, SeqCst);
    let mut c = config(&a);
    c.remote.enabled = true;
    let s = AgentState::new(c.clone()).with_remote_store(RemoteStore::open_in_memory().unwrap());
    let stop = CancellationToken::new();
    let worker = tokio::spawn(remote_worker::run_worker_until(s.clone(), stop.clone()));
    assert_eq!(a.next().await.0, Method::GET);
    settle().await;
    c.remote.heartbeat.interval_seconds = 60;
    s.save_config(c.clone()).await.unwrap();
    let executor = crate::RuntimeCommandExecutor::new(s.clone(), "127.0.0.1:0".parse().unwrap());
    a.code.store(204, SeqCst);
    for unsaved in [true, false] {
        let mut draft = c.clone();
        if unsaved {
            draft.remote.bearer_token = None;
        }
        executor
            .execute(Command::TestRemoteConnection { config: draft })
            .await
            .unwrap();
        assert_eq!(a.next().await.2["x-printbridge-test"], "true");
        assert_eq!(a.next().await.3["event"], "connection_test");
        settle().await;
        if unsaved {
            a.empty();
        }
    }
    let Request(method, _, headers, _) = a.next().await;
    assert_eq!(method, Method::GET);
    assert!(!headers.contains_key("x-printbridge-test"));
    stop.cancel();
    worker.await.unwrap();
}

#[tokio::test]
async fn disabled_draft_and_active_target_share_interval_validation() {
    let mut a = Server::start(String::new()).await;
    let mut cfg = config(&a).remote;
    let state = AgentState::new(AgentConfig::default());
    cfg.device_id = Some("8786a217-f97a-4694-93de-8e11dea04a19".into());
    let mut legacy = AgentConfig::default();
    legacy.remote.clone_from(&cfg);
    let saved = state.save_config(legacy).await.unwrap();
    assert_eq!(saved.remote.device_id, cfg.device_id);
    cfg.heartbeat.enabled = false;
    for (seconds, valid) in [(9, false), (10, true), (3600, true), (3601, false)] {
        cfg.heartbeat.interval_seconds = seconds;
        assert_eq!(cfg.resolve_heartbeat_target().is_ok(), valid);
        assert_eq!(cfg.validate_heartbeat().is_ok(), valid);
        assert_eq!(test(&state, cfg.clone()).await.is_ok(), valid);
        if valid {
            assert_eq!(a.next().await.3["interval_seconds"], seconds);
        }
        a.empty();
    }
}

#[tokio::test]
async fn draft_posts_once_with_explicit_or_inherited_credentials() {
    let mut a = Server::start(String::new()).await;
    let mut b = Server::start(a.url.clone()).await;
    let mut cfg = config(&a).remote;
    let s = AgentState::new(AgentConfig::default());
    for raw in [
        "{}",
        r#"{"endpoint_url":null}"#,
        r#"{"endpoint_url":""}"#,
        r#"{"endpoint_url":"   "}"#,
    ] {
        cfg.heartbeat = serde_json::from_str(raw).unwrap();
        assert!(
            !cfg.heartbeat.enabled
                && cfg.heartbeat.include_printers
                && !cfg.heartbeat.include_virtual_printers
        );
        assert_eq!(cfg.heartbeat.interval_seconds, 30);
        cfg.heartbeat.include_printers = false;
        cfg.heartbeat.bearer_token = Some("ignored".into());
        test(&s, cfg.clone()).await.unwrap();
        let Request(method, path, headers, body) = a.next().await;
        assert_eq!(method, Method::POST);
        assert_eq!(path, "/tasks?key=private");
        assert_eq!(headers["authorization"], "Bearer token-a");
        assert_eq!(headers["x-printbridge-test"], "true");
        assert_eq!(headers["content-type"], "application/json");
        assert_eq!(headers["x-printbridge-device-id"], "warehouse");
        assert_eq!(
            headers["x-printbridge-device-name"].as_bytes(),
            "仓库打印工作站".as_bytes()
        );
        assert_eq!(body["device_name"], "仓库打印工作站");
        assert_eq!(body["event"], "heartbeat");
        assert_eq!(body["printers_included"], false);
        assert!(body.get("printers").is_none() && body.get("snapshot_complete").is_none());
        assert!(!body.to_string().contains("token"));
    }
    cfg.bearer_token = None;
    test(&s, cfg.clone()).await.unwrap();
    assert!(!a.next().await.2.contains_key("authorization"));
    cfg.bearer_token = Some("token-a".into());
    for raw in [
        "{}",
        r#"{"bearer_token":null}"#,
        r#"{"bearer_token":""}"#,
        r#"{"bearer_token":"   "}"#,
    ] {
        cfg.heartbeat = serde_json::from_str(raw).unwrap();
        cfg.heartbeat.include_printers = false;
        cfg.heartbeat.endpoint_url = cfg.endpoint_url.clone();
        test(&s, cfg.clone()).await.unwrap();
        assert!(!a.next().await.2.contains_key("authorization"));
    }
    cfg.heartbeat.endpoint_url = Some(format!("{}/heartbeat", a.url));
    cfg.heartbeat.bearer_token = Some("token-b".into());
    test(&s, cfg.clone()).await.unwrap();
    let Request(_, path, headers, _) = a.next().await;
    assert_eq!(path, "/heartbeat");
    assert_eq!(headers["authorization"], "Bearer token-b");
    cfg.heartbeat.endpoint_url = Some("file:///tmp/unsafe".into());
    assert!(test(&s, cfg.clone()).await.is_err());
    let unused = TcpListener::bind("127.0.0.1:0").await.unwrap();
    cfg.heartbeat.endpoint_url = Some(format!(
        "http://{}/unavailable",
        unused.local_addr().unwrap()
    ));
    drop(unused);
    assert!(test(&s, cfg.clone()).await.is_err());
    a.empty();
    cfg.endpoint_url = None;
    cfg.heartbeat.endpoint_url = Some(format!("{}/heartbeat?secret=b", b.url));
    for code in [307, 308, 401, 403, 404, 500, 204] {
        b.code.store(code, SeqCst);
        let r = test(&s, cfg.clone()).await;
        assert_eq!(r.is_ok(), code == 204);
        assert!(!format!("{r:?}").contains("secret"));
        let Request(m, path, h, _) = b.next().await;
        assert_eq!(m, Method::POST);
        assert_eq!(path, "/heartbeat?secret=b");
        assert_eq!(h["authorization"], "Bearer token-b");
        assert_eq!(h["x-printbridge-test"], "true");
        a.empty();
        b.empty();
    }
    assert_eq!(*s.config.read().await, AgentConfig::default());
    assert_eq!(
        *s.heartbeat.status.lock().unwrap(),
        HeartbeatStatus::default()
    );
}

#[tokio::test(start_paused = true)]
async fn switches_hot_reload_backoff_and_receipts_are_independent() {
    let mut a = Server::start(String::new()).await;
    let mut b = Server::start(a.url.clone()).await;
    let mut c = config(&a);
    c.remote = serde_json::from_value({
        let mut v = json!(c.remote);
        v.as_object_mut().unwrap().remove("heartbeat");
        v
    })
    .unwrap();
    let s = AgentState::new(c.clone())
        .with_remote_store(RemoteStore::open_in_memory().unwrap())
        .with_task_history_store(TaskHistoryStore::open_in_memory().unwrap());
    let stop = CancellationToken::new();
    let worker = tokio::spawn(run(s.clone(), stop.clone()));
    let tasks = tokio::spawn(remote_worker::run_worker_until(s.clone(), stop.clone()));
    settle().await;
    advance(Duration::from_secs(60)).await;
    settle().await;
    a.empty();
    b.empty();
    c.remote.heartbeat = config(&a).remote.heartbeat;
    c.remote.heartbeat.bearer_token = Some("ignored".into());
    s.save_config(c.clone()).await.unwrap();
    let Request(method, _, headers, first) = a.next().await;
    assert_eq!(method, Method::POST);
    assert_eq!(headers["authorization"], "Bearer token-a");
    assert!(!headers.contains_key("x-printbridge-test"));
    assert!(first.get("profiles").is_none());
    settle().await;
    a.empty();
    c.remote.heartbeat.endpoint_url = Some(format!("{}/monitor", b.url));
    c.remote.heartbeat.bearer_token = Some("token-b".into());
    b.code.store(429, SeqCst);
    s.save_config(c.clone()).await.unwrap();
    let Request(_, _, h, second) = b.next().await;
    assert_eq!(h["authorization"], "Bearer token-b");
    for field in ["event_id", "session_id"] {
        assert_eq!(
            Uuid::parse_str(first[field].as_str().unwrap())
                .unwrap()
                .get_version_num(),
            7
        );
    }
    assert_eq!(second["session_id"], first["session_id"]);
    assert_eq!(second["seq"], 2);
    assert_ne!(second["event_id"], first["event_id"]);
    settle().await;
    advance(Duration::from_secs(74)).await;
    settle().await;
    b.empty();
    a.empty();
    b.code.store(500, SeqCst);
    advance(Duration::from_secs(1)).await;
    b.next().await;
    settle().await;
    advance(Duration::from_secs(39)).await;
    settle().await;
    b.empty();
    b.code.store(0, SeqCst);
    advance(Duration::from_secs(1)).await;
    b.next().await;
    settle().await;
    c.remote.enabled = true;
    let store = s.remote_store.as_ref().unwrap();
    store
        .insert_status_at(
            &NewRemoteStatusEvent {
                job_id: "j",
                request_id: "r",
                batch_id: None,
                status: RemoteReportStatus::Success,
                message: None,
                occurred_at: "1970-01-01T00:00:00Z",
                next_retry_at: "1970-01-01T00:00:00Z",
            },
            &destination(&c.remote),
        )
        .unwrap();
    s.save_config(c.clone()).await.unwrap();
    // 开启远程打印后，独立心跳和任务接口各收到一次全量列表。
    let monitor = b.next().await.3;
    assert_eq!(monitor["profiles"], json!([]));
    let mut requests = vec![a.next().await, a.next().await, a.next().await];
    assert_eq!(requests.iter().filter(|r| r.0 == Method::GET).count(), 1);
    let task = &requests
        .iter()
        .find(|r| r.3["profiles"] == json!([]))
        .unwrap()
        .3;
    assert_eq!(task["session_id"], monitor["session_id"]);
    assert_ne!(task["seq"], monitor["seq"]);
    let Request(_, _, h, receipt) = requests.swap_remove(
        requests
            .iter()
            .position(|r| r.3["event"] == "status")
            .unwrap(),
    );
    assert_eq!(h["authorization"], "Bearer token-a");
    assert_eq!(receipt["event"], "status");
    settle().await;
    advance(Duration::from_secs(6)).await;
    settle().await;
    b.empty();
    assert!(s
        .heartbeat
        .status
        .lock()
        .unwrap()
        .last_error
        .as_deref()
        .unwrap()
        .contains("timeout"));
    b.code.store(401, SeqCst);
    advance(Duration::from_secs(75)).await;
    b.next().await;
    settle().await;
    assert!(s.heartbeat.status.lock().unwrap().paused);
    assert_eq!(a.next().await.0, Method::GET);
    advance(Duration::from_secs(100)).await;
    settle().await;
    b.empty();
    assert_eq!(a.next().await.0, Method::GET);
    c.remote.heartbeat.endpoint_url = None;
    let saved = s.save_config(c.clone()).await.unwrap();
    assert!(saved.remote.heartbeat.bearer_token.is_none());
    assert_eq!(a.next().await.2["authorization"], "Bearer token-a");
    settle().await;
    c.remote.heartbeat.enabled = false;
    s.save_config(c).await.unwrap();
    assert_eq!(a.next().await.3["profiles"], json!([]));
    settle().await;
    advance(Duration::from_secs(30)).await;
    assert_eq!(a.next().await.0, Method::GET);
    settle().await;
    a.empty();
    b.empty();
    assert!(store
        .pending_status_events("9999-01-01T00:00:00Z", 10)
        .unwrap()
        .is_empty());
    assert!(s
        .task_history
        .as_ref()
        .unwrap()
        .recent_jobs(10)
        .unwrap()
        .is_empty());
    stop.cancel();
    worker.await.unwrap();
    tasks.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn invalid_start_inflight_switch_disable_and_retry() {
    use print_bridge_cli::{Command, CommandExecutor};
    // 模拟服务收到请求时客户端还未处理响应，等待状态更新且不推进暂停的 Tokio 时钟。
    async fn wait_for_status(state: &AgentState, ready: fn(&HeartbeatStatus) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !ready(&state.heartbeat.status.lock().unwrap()) {
            assert!(
                std::time::Instant::now() < deadline,
                "heartbeat status did not update"
            );
            tokio::task::yield_now().await;
        }
    }

    let mut a = Server::start(String::new()).await;
    let mut b = Server::start(a.url.clone()).await;
    let mut c = config(&a);
    c.remote.device_id = None;
    let s = AgentState::new(c.clone());
    let executor = crate::RuntimeCommandExecutor::new(s.clone(), "127.0.0.1:0".parse().unwrap());
    let stop = CancellationToken::new();
    let worker = tokio::spawn(run(s.clone(), stop.clone()));
    settle().await;
    assert!(s.heartbeat.status.lock().unwrap().paused);
    a.empty();
    for n in [9, 3601] {
        c.remote.heartbeat.interval_seconds = n;
        assert!(s.save_config(c.clone()).await.is_err());
    }
    c.remote.heartbeat.interval_seconds = 11;
    a.code.store(0, SeqCst);
    c = s.save_config(c).await.unwrap();
    a.next().await;
    c.remote.heartbeat.endpoint_url = Some(b.url.clone());
    b.code.store(403, SeqCst);
    s.save_config(c.clone()).await.unwrap();
    let Request(_, _, headers, _) = b.next().await;
    assert!(!headers.contains_key("authorization"));
    wait_for_status(&s, |status| status.paused).await;
    b.code.store(204, SeqCst);
    executor.execute(Command::RetryHeartbeat).await.unwrap();
    b.next().await;
    wait_for_status(&s, |status| status.last_success_at.is_some()).await;
    b.code.store(0, SeqCst);
    advance(Duration::from_secs(11)).await;
    b.next().await;
    c.remote.heartbeat.enabled = false;
    s.save_config(c).await.unwrap();
    settle().await;
    assert!(s.heartbeat.request.try_lock().is_ok());
    advance(Duration::from_secs(120)).await;
    settle().await;
    a.empty();
    b.empty();
    stop.cancel();
    worker.await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn cli_uses_live_ipc_and_test_does_not_save_or_start_worker() {
    use print_bridge_cli::{
        client::LocalClientExecutor, parser::run_cli_from, CommandService, TerminalInteraction,
        UnsupportedProductCommandAdapter,
    };
    let tmp = tempfile::tempdir().unwrap();
    let paths = crate::RuntimePaths::new(
        tmp.path().join("config.json"),
        tmp.path().into(),
        tmp.path().into(),
    );
    let socket = crate::ipc::socket_path(&paths.runtime_dir);
    let mut b = Server::start(String::new()).await;
    let runtime = crate::RuntimeBuilder::new(paths).build().unwrap();
    let s = runtime.state();
    let mut c = AgentConfig::default();
    c.service.port = 0;
    c.remote.bearer_token = Some("secret-task".into());
    s.save_config(c).await.unwrap();
    let handle = runtime.start().await.unwrap();
    let client = Arc::new(LocalClientExecutor::new(socket.clone()));
    let service = Arc::new(CommandService::new(Some(client.clone()), client));
    let run = |args: Vec<&str>| {
        run_cli_from(
            args.into_iter().map(str::to_owned).collect::<Vec<_>>(),
            service.clone(),
            Arc::new(UnsupportedProductCommandAdapter::new("unsupported")),
            Arc::new(TerminalInteraction),
        )
    };
    let token = tmp.path().join("token");
    std::fs::write(&token, "secret-monitor\n").unwrap();
    let endpoint = format!("{}/saved?secret-query", b.url);
    run(vec![
        "print-bridge",
        "heartbeat",
        "set",
        "--url",
        &endpoint,
        "--token-file",
        token.to_str().unwrap(),
        "--printers",
        "false",
    ])
    .await
    .unwrap();
    assert_eq!(
        s.config
            .read()
            .await
            .remote
            .heartbeat
            .bearer_token
            .as_deref(),
        Some("secret-monitor")
    );
    for args in [
        vec!["print-bridge", "config"],
        vec!["print-bridge", "remote"],
        vec!["print-bridge", "heartbeat", "status"],
    ] {
        assert!(!run(args).await.unwrap().stdout.contains("secret"));
    }
    run(vec!["print-bridge", "heartbeat", "test", "--url", &b.url])
        .await
        .unwrap();
    let Request(m, path, h, _) = b.next().await;
    assert_eq!(m, Method::POST);
    assert_eq!(path, "/");
    assert_eq!(h["x-printbridge-test"], "true");
    assert!(!h.contains_key("authorization"));
    assert_eq!(
        s.config.read().await.remote.heartbeat.endpoint_url.as_ref(),
        Some(&endpoint)
    );
    run(vec!["print-bridge", "heartbeat", "set", "--clear-token"])
        .await
        .unwrap();
    assert!(s
        .config
        .read()
        .await
        .remote
        .heartbeat
        .bearer_token
        .is_none());
    run(vec!["print-bridge", "heartbeat", "set", "--inherit"])
        .await
        .unwrap();
    assert!(s
        .config
        .read()
        .await
        .remote
        .heartbeat
        .endpoint_url
        .is_none());
    handle.shutdown().await.unwrap();
    assert!(!socket.exists());
    b.empty();
}

#[tokio::test(start_paused = true)]
async fn legacy_anonymous_remote_sync_does_not_change_identity() {
    let mut server = Server::start(String::new()).await;
    let mut cfg = config(&server);
    cfg.remote.enabled = true;
    cfg.remote.device_id = None;
    cfg.remote.heartbeat.enabled = false;
    let state = AgentState::new(cfg);
    let stop = CancellationToken::new();
    let task = tokio::spawn(run(state.clone(), stop.clone()));
    let Request(_, _, headers, body) = server.next().await;
    assert!(!headers.contains_key("x-printbridge-device-id"));
    assert!(body.get("device_id").is_none());
    assert_eq!(body["profiles"], json!([]));
    assert!(state.config.read().await.remote.device_id.is_none());
    stop.cancel();
    task.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn profiles_sync_without_periodic_heartbeat_and_retry_only_latest() {
    let mut server = Server::start(String::new()).await;
    let mut c = config(&server);
    c.remote.enabled = true;
    c.remote.heartbeat.enabled = false;
    let mode = Arc::new(AtomicUsize::new(3));
    let state = AgentState::with_printing(c.clone(), Box::new(Fake(mode.clone())));
    let stop = CancellationToken::new();
    let worker = tokio::spawn(run(state.clone(), stop.clone()));
    assert_eq!(server.next().await.3["profiles"], json!([]));
    settle().await;
    advance(Duration::from_secs(90)).await;
    settle().await;
    server.empty();
    c.printing.profiles=serde_json::from_value(json!([{"id":"label","name":"标签","printer_name":"Label","paper":{"width_mm":60,"height_mm":40}}])).unwrap();
    state.save_config(c.clone()).await.unwrap();
    let body = server.next().await.3;
    assert_eq!(
        body["profiles"],
        json!([{"id":"label","name":"标签","available":false,"error_code":"PRINTER_NOT_FOUND"}])
    );
    assert!(body.get("printers").is_none());
    settle().await;
    state.refresh_profile_status();
    settle().await;
    server.empty();
    mode.store(0, SeqCst);
    state.refresh_profile_status();
    assert_eq!(server.next().await.3["profiles"][0]["available"], true);
    settle().await;
    mode.store(3, SeqCst);
    advance(Duration::from_secs(15)).await;
    assert_eq!(server.next().await.3["profiles"][0]["available"], false);
    server.code.store(500, SeqCst);
    c.printing.profiles[0].name = "changed".into();
    state.save_config(c.clone()).await.unwrap();
    assert_eq!(server.next().await.3["profiles"][0]["name"], "changed");
    c.printing.profiles.clear();
    state.save_config(c.clone()).await.unwrap();
    assert_eq!(server.next().await.3["profiles"], json!([]));
    settle().await;
    server.code.store(204, SeqCst);
    advance(Duration::from_secs(10)).await;
    assert_eq!(server.next().await.3["profiles"], json!([]));
    settle().await;
    advance(Duration::from_secs(120)).await;
    settle().await;
    server.empty();
    c.remote.heartbeat.enabled = true;
    state.save_config(c.clone()).await.unwrap();
    let regular = server.next().await.3;
    assert_eq!(regular["profiles"], json!([]));
    assert_eq!(regular["session_id"], body["session_id"]);
    assert!(regular["seq"].as_u64() > body["seq"].as_u64());
    settle().await;
    server.empty();
    advance(Duration::from_secs(10)).await;
    let mut last = server.next().await.3;
    for enabled in [false, true] {
        c.remote.heartbeat.enabled = enabled;
        state.save_config(c.clone()).await.unwrap();
        let next = server.next().await.3;
        assert_eq!(next["session_id"], regular["session_id"]);
        assert!(next["seq"].as_u64() > last["seq"].as_u64());
        last = next;
    }
    stop.cancel();
    worker.await.unwrap();
}

#[test]
fn reachable_device_can_be_stopped_without_disclosing_raw_reasons() {
    use print_bridge_core::tracking::{DeviceState, Reachability, Source};
    let mut snap = crate::devices::snapshot("secret", Source::Ipp);
    snap.reachability = Reachability::Reachable;
    snap.state = DeviceState::Stopped;
    snap.reasons = vec![
        "paper_out:error".into(),
        "paper_jam:warning".into(),
        "secret".into(),
    ];
    let d = observation(&snap, true);
    assert_eq!(d["state"], "stopped");
    assert_eq!(d["reachability"], "reachable");
    assert_eq!(d["reasons"], json!(["paper_out", "paper_jam"]));
    assert!(!d.to_string().contains("secret"));
}

struct Fake(Arc<AtomicUsize>);
impl PrintBackend for Fake {
    fn list_printers(&self) -> PrintResult<Vec<PrinterInfo>> {
        panic!("heavy enumeration")
    }
    fn list_queues(&self) -> QueueQuery<PrintResult<Vec<PrinterInfo>>> {
        let mode = self.0.load(SeqCst);
        Box::pin(async move {
            match mode {
                5 => std::future::pending().await,
                2 => Err(PrintError::UnsupportedPlatform),
                3 => Ok(vec![]),
                4 => Ok((0..5)
                    .map(|i| PrinterInfo::new(format!("p{i}"), false))
                    .collect()),
                _ => {
                    let mut p = PrinterInfo::new("Label".into(), true);
                    p.port = Some("PRIVATE".into());
                    let mut v = PrinterInfo::new("PDF".into(), false);
                    v.is_virtual = Some(true);
                    Ok(vec![p, v, PrinterInfo::new("Slow".into(), false)])
                }
            }
        })
    }
    fn observe_queue(&self, name: String) -> QueueQuery<Option<PrinterSnapshot>> {
        let mode = self.0.load(SeqCst);
        Box::pin(async move {
            if name == "Slow" || (mode == 4 && name != "p4") {
                return std::future::pending().await;
            }
            let mut snap =
                crate::devices::snapshot(&name, print_bridge_core::tracking::Source::Cups);
            snap.accepting_jobs = Some(true);
            if mode == 0 {
                snap.reasons = vec!["paper_out:error".into(), "PRIVATE".into()];
            }
            Some(snap)
        })
    }
    fn list_papers(&self, _: &str) -> PrintResult<Vec<PaperInfo>> {
        unreachable!()
    }
    fn print_pdf(&self, _: &Path, _: &PrintOptions) -> PrintResult<PrintSubmission> {
        unreachable!()
    }
    fn print_raw(&self, _: &[u8], _: &RawPrintOptions) -> PrintResult<PrintSubmission> {
        unreachable!()
    }
}

#[tokio::test(start_paused = true)]
async fn stalled_inventory_is_dropped_and_next_tick_can_enumerate() {
    let mode = Arc::new(AtomicUsize::new(5));
    let state = AgentState::with_printing(AgentConfig::default(), Box::new(Fake(mode.clone())));
    let mut entries = vec![];
    let cfg = RemoteConfig::default();
    assert!(!collect(&state, &cfg, "a", 1, &mut entries).await);
    mode.store(4, SeqCst);
    assert!(collect(&state, &cfg, "a", 2, &mut entries).await);
    assert_eq!(entries.len(), 5);
    assert_eq!(entries[4]["queue"]["source"], "cups");
}

#[tokio::test]
async fn later_queues_and_bound_devices_get_a_turn_after_budget_exhaustion() {
    let tmp = tempfile::tempdir().unwrap();
    let mut device = Server::start(String::new()).await;
    device.code.store(0, SeqCst);
    let mut links = serde_json::Map::new();
    for i in 0..5 {
        links.insert(
            format!("p{i}"),
            json!(print_bridge_core::tracking::Link {
                endpoint: format!("{}/p{i}", device.url.replace("http:", "ipp:")),
                ..Default::default()
            }),
        );
    }
    std::fs::write(
        tmp.path().join("printer-links.json"),
        serde_json::to_vec(&links).unwrap(),
    )
    .unwrap();
    let cfg = AgentConfig::default();
    let s = AgentState::with_config_path_and_printing(
        cfg.clone(),
        tmp.path().join("config.json"),
        Box::new(Fake(Arc::new(AtomicUsize::new(4)))),
    );
    let mut entries = vec![];
    assert!(collect(&s, &cfg.remote, "a", 1, &mut entries).await);
    for _ in 0..4 {
        assert_ne!(device.next().await.1, "/p4");
    }
    device.empty();
    assert_eq!(entries[4]["queue"]["source"], Value::Null);
    assert!(collect(&s, &cfg.remote, "a", 2, &mut entries).await);
    assert!((0..4).any(|_| device.rx.try_recv().is_ok_and(|v| v.1 == "/p4")));
    assert_eq!(entries[4]["name"], "p4");
    assert_eq!(entries[4]["queue"]["source"], "cups");
}

#[tokio::test]
async fn lifecycle_stable_identity_partial_inventory_and_no_print() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = crate::RuntimePaths::new(
        tmp.path().join("config.json"),
        tmp.path().into(),
        tmp.path().into(),
    );
    let mode = Arc::new(AtomicUsize::new(0));
    let build = || {
        crate::RuntimeBuilder::new(paths.clone())
            .print_backend(Box::new(Fake(mode.clone())))
            .build()
            .unwrap()
    };
    let mut b = Server::start(String::new()).await;
    b.code.store(200, SeqCst);
    let mut c = config(&b);
    c.service.port = 0;
    c.remote.device_id = None;
    c.remote.endpoint_url = None;
    c.remote.heartbeat.endpoint_url = Some(b.url.clone());
    c.remote.heartbeat.include_printers = true;
    let runtime = build();
    let s = runtime.state();
    let saved = s.save_config(c).await.unwrap();
    let handle = runtime.start().await.unwrap();
    let Request(method, _, _, first) = timeout(Duration::from_secs(5), b.rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(method, Method::POST);
    assert_eq!(
        first["device_id"],
        saved.remote.device_id.as_ref().unwrap().as_str()
    );
    assert_eq!(first["snapshot_complete"], true);
    assert_eq!(first["printers"].as_array().unwrap().len(), 2);
    let p = &first["printers"][0];
    assert_eq!(p["queue"]["reasons"], json!(["paper_out"]));
    assert_eq!(p["queue"]["queued_jobs"], Value::Null);
    assert_eq!(p["device"]["reachability"], "unknown");
    assert_eq!(first["printers"][1]["queue"]["observed_at"], Value::Null);
    assert!(!first.to_string().contains("PRIVATE"));
    assert!(s.queue.lock().await.pop_next().is_none());
    let mut entries = first["printers"].as_array().unwrap().clone();
    let id = first["device_id"].as_str().unwrap();
    let mut observed = Value::Null;
    for step in 1..=3 {
        mode.store(step, SeqCst);
        let mut draft = saved.remote.clone();
        draft.heartbeat.include_virtual_printers = true;
        let complete = collect(&s, &draft, id, 1, &mut entries).await;
        assert_eq!(complete, step != 2);
        if step == 1 {
            assert_eq!(entries.len(), 3);
            assert_eq!(entries[1]["is_virtual"], true);
            assert_eq!(entries[0]["printer_id"], p["printer_id"]);
            assert_eq!(entries[0]["queue"]["reasons"], json!([]));
            observed = entries[0]["queue"]["observed_at"].clone();
        } else if step == 2 {
            assert_eq!(entries[0]["queue"]["stale"], true);
            assert_eq!(entries[0]["queue"]["observed_at"], observed);
        } else {
            assert!(entries.is_empty())
        }
    }
    handle.shutdown().await.unwrap();
    b.empty();
    let restarted = build().start().await.unwrap();
    let last = timeout(Duration::from_secs(5), b.rx.recv())
        .await
        .unwrap()
        .unwrap()
        .3;
    assert_eq!(last["device_id"], first["device_id"]);
    assert_ne!(last["session_id"], first["session_id"]);
    assert_eq!(last["printers"], json!([]));
    restarted.shutdown().await.unwrap();
    b.empty();
}
