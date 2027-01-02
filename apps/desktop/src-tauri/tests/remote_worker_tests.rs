use print_bridge_lib::{
    config::{AgentConfig, RemoteConfig},
    printing::default_backend,
    remote_client::RemoteClient,
    remote_store::{NewRemoteStatusEvent, RemoteReportStatus, RemoteStore},
    remote_worker::{poll_once, report_pending_once},
    state::AgentState,
};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    thread,
    time::Duration,
};

#[tokio::test]
async fn missing_remote_profile_rejects_whole_batch_and_records_receipts() {
    let server = TestServer::start(response(
        "200 OK",
        r#"[{"type":"print","request_id":"r","job_id":"a","profile":"deleted","format":"raw","data_base64":"QQ=="},
      {"type":"print_batch","batch_id":"batch","request_id":"b","jobs":[{"job_id":"1","format":"raw","data_base64":"QQ=="},{"job_id":"2","format":"raw","profile":"deleted","data_base64":"QQ=="}]}]"#,
    ));
    let state = state(server.url());
    let outcome = poll_once(&state, &RemoteClient::default()).await.unwrap();
    assert_eq!(outcome.enqueued, 0);
    assert!(state.queue.lock().await.snapshot().is_empty());
    let pending = state
        .remote_store
        .as_ref()
        .unwrap()
        .pending_status_events("9999-01-01T00:00:00Z", 10)
        .unwrap();
    assert_eq!(pending.len(), 3);
    assert!(pending
        .iter()
        .all(|event| event.status == RemoteReportStatus::Failed
            && event.message.as_deref() == Some("PROFILE_NOT_FOUND")));
}

#[tokio::test]
async fn invalid_legacy_copies_fail_every_job_in_a_remote_profile_batch() {
    let server = TestServer::start(response(
        "200 OK",
        r#"{
        "type":"print_batch","request_id":"b","batch_id":"batch","jobs":[
            {"job_id":"1","format":"pdf","file_url":"https://example.com/a.pdf","profile":"label","color_mode":null},
            {"job_id":"2","format":"pdf","file_url":"https://example.com/b.pdf","copies":101}
        ]}"#,
    ));
    let state = state(server.url());
    state.config.write().await.printing.profiles = serde_json::from_value(serde_json::json!([
        {"id":"label","name":"标签","printer_name":"Label","paper":{"width_mm":60,"height_mm":40}}
    ]))
    .unwrap();
    assert_eq!(
        poll_once(&state, &RemoteClient::default())
            .await
            .unwrap()
            .enqueued,
        0
    );
    assert!(state.queue.lock().await.snapshot().is_empty());
    let events = state
        .remote_store
        .as_ref()
        .unwrap()
        .pending_status_events("9999-01-01T00:00:00Z", 10)
        .unwrap();
    assert_eq!(events.len(), 2);
    assert!(events.iter().all(|e| e.status == RemoteReportStatus::Failed
        && e.message.as_deref() == Some("COPIES_OUT_OF_RANGE")));
}

#[tokio::test]
async fn poll_once_enqueues_new_remote_jobs() {
    let server = TestServer::start(response(
        "200 OK",
        r#"{
        "type": "print",
        "request_id": "REQ-001",
        "job_id": "JOB-001",
        "format": "pdf",
        "file_url": "https://example.com/label.pdf",
        "copies": 1
    }"#,
    ));
    let state = state(server.url());

    let outcome = poll_once(&state, &RemoteClient::default()).await.unwrap();
    let queued = state.queue.lock().await.pop_next().unwrap();

    assert_eq!(outcome.enqueued, 1);
    assert!(queued.remote);
    assert_eq!(queued.request_id, "REQ-001");
    assert_eq!(queued.job.job_id, "JOB-001");
}

#[tokio::test]
async fn full_queue_rolls_back_remote_single_and_batch_deduplication() {
    use print_bridge_lib::queue::{QueueError, QueueState};
    use print_bridge_lib::remote_worker::RemoteWorkerError;
    let single =
        r#"{"type":"print","request_id":"s","job_id":"A","format":"raw","data_base64":"QQ=="}"#;
    let batch = r#"{"type":"print_batch","request_id":"r","batch_id":"batch","jobs":[
        {"job_id":"A","format":"raw","data_base64":"QQ=="},
        {"job_id":"B","format":"raw-html","html":"<p>B</p>"},
        {"job_id":"C","format":"pdf","file_url":"https://example.com/c.pdf"}]}"#;
    let server = TestServer::with_responses(
        [single, single, batch, batch, batch].map(|body| response("200 OK", body)),
    );
    let state = state(server.url());
    let client = RemoteClient::default();
    for (count, duplicates) in [(1, 0), (2, 1)] {
        *state.queue.lock().await = QueueState::with_byte_limit(1);
        assert!(matches!(
            poll_once(&state, &client).await,
            Err(RemoteWorkerError::Queue(QueueError::Full))
        ));
        assert!(state.queue.lock().await.snapshot().is_empty());
        *state.queue.lock().await = QueueState::default();
        let retry = poll_once(&state, &client).await.unwrap();
        assert_eq!((retry.enqueued, retry.duplicated), (count, duplicates));
    }
    let repeated = poll_once(&state, &client).await.unwrap();
    assert_eq!((repeated.enqueued, repeated.duplicated), (0, 3));
}

#[tokio::test]
async fn invalid_batch_does_not_consume_job_ids_before_retry() {
    let batch = r#"{
        "type":"print_batch","request_id":"REQ","batch_id":"B",
        "jobs":[
            {"job_id":"A","format":"raw-html","html":"<p>A</p>"},
            {"job_id":"B","format":"pdf","file_url":"https://example.com/b.pdf","renderer":"native"}
        ]
    }"#;
    let corrected = batch.replace(r#","renderer":"native""#, "");
    let server =
        TestServer::with_responses([response("200 OK", batch), response("200 OK", &corrected)]);
    let state = state(server.url());
    let client = RemoteClient::default();
    let first = poll_once(&state, &client).await;
    let pending = state.queue.lock().await.pop_next();
    let retry = poll_once(&state, &client).await.unwrap();

    assert!(matches!(
        first,
        Err(print_bridge_lib::remote_worker::RemoteWorkerError::InvalidTask(_))
    ));
    assert!(pending.is_none());
    assert_eq!((retry.enqueued, retry.duplicated), (2, 0));
    let mut queue = state.queue.lock().await;
    assert_eq!(queue.pop_next().unwrap().job.job_id, "A");
    assert_eq!(queue.pop_next().unwrap().job.job_id, "B");
    assert!(queue.pop_next().is_none());
}

#[tokio::test]
async fn report_pending_once_marks_2xx_events_delivered() {
    let server = TestServer::start(response("204 No Content", ""));
    let state = state(server.url());
    let store = state.remote_store.as_ref().unwrap();
    let target = print_bridge_lib::remote_store::destination(&state.config.read().await.remote);
    store
        .insert_status_at(
            &NewRemoteStatusEvent {
                job_id: "JOB-001",
                request_id: "REQ-001",
                batch_id: None,
                status: RemoteReportStatus::Success,
                message: None,
                occurred_at: "1970-01-01T00:00:00Z",
                next_retry_at: "1970-01-01T00:00:00Z",
            },
            &target,
        )
        .unwrap();

    let outcome = report_pending_once(&state, &RemoteClient::default())
        .await
        .unwrap();

    assert_eq!(outcome.delivered, 1);
    assert!(store
        .pending_status_events("9999-01-01T00:00:00Z", 10)
        .unwrap()
        .is_empty());
}

fn state(endpoint_url: String) -> AgentState {
    let config = AgentConfig {
        remote: RemoteConfig {
            heartbeat: Default::default(),
            enabled: true,
            endpoint_url: Some(endpoint_url),
            bearer_token: None,
            device_id: None,
            device_name: None,
            poll_interval_seconds: 10,
            max_report_retries: 10,
            history_retention_days: 3,
        },
        ..AgentConfig::default()
    };

    AgentState::with_printing(config, default_backend())
        .with_remote_store(RemoteStore::open_in_memory().unwrap())
}

struct TestServer {
    address: SocketAddr,
    handle: Option<thread::JoinHandle<()>>,
}

impl TestServer {
    fn start(response: String) -> Self {
        Self::with_responses([response])
    }

    fn with_responses<const N: usize>(responses: [String; N]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = read_request(&mut stream);
                stream.write_all(response.as_bytes()).unwrap();
            }
        });

        Self {
            address,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}/print-task", self.address)
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            handle.join().unwrap();
        }
    }
}

fn read_request(stream: &mut TcpStream) -> String {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 1024];
    loop {
        let count = stream.read(&mut buffer).unwrap();
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..count]);
        if let Some(header_end) = find_header_end(&bytes) {
            let headers = String::from_utf8_lossy(&bytes[..header_end]).to_lowercase();
            let content_length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            while bytes.len().saturating_sub(header_end + 4) < content_length {
                let count = stream.read(&mut buffer).unwrap();
                if count == 0 {
                    break;
                }
                bytes.extend_from_slice(&buffer[..count]);
            }
            break;
        }
    }
    String::from_utf8_lossy(&bytes).to_string()
}

fn find_header_end(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|window| window == b"\r\n\r\n")
}

fn response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}
