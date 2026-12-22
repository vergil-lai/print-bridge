use super::*;
use crate::{config::AgentConfig, printing::*};
use axum::{body::Bytes, extract::State, routing::post, Router};
use std::{
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};
use tokio::net::TcpListener;
async fn read_device(
    s: &AgentState,
    link: Link,
    force: bool,
) -> Result<PrinterSnapshot, &'static str> {
    let revision = s.devices.config.lock().await.clone();
    super::read_device(s, link, force, &revision).await
}
struct Printer;
impl PrintBackend for Printer {
    fn list_printers(&self) -> PrintResult<Vec<PrinterInfo>> {
        Ok(vec![PrinterInfo::new("A".into(), true)])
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
fn setup() -> (tempfile::TempDir, AgentState) {
    let tmp = tempfile::tempdir().unwrap();
    let mut cfg = AgentConfig::default();
    cfg.remote.bearer_token = Some("API-SECRET".into());
    let s = AgentState::with_config_path_and_printing(
        cfg,
        tmp.path().join("config.json"),
        Box::new(Printer),
    );
    (tmp, s)
}
async fn ipp(
    State(count): State<Arc<AtomicUsize>>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Vec<u8> {
    assert!(!headers.contains_key("authorization"));
    assert_eq!(&body[2..4], &[0, 11]);
    count.fetch_add(1, Ordering::SeqCst);
    let mut b = vec![1, 1, 0, 0];
    b.extend_from_slice(&body[4..8]);
    b.extend_from_slice(&[4, 0x23, 0, 13]);
    b.extend_from_slice(b"printer-state");
    b.extend_from_slice(&[0, 4, 0, 0, 0, 3, 3]);
    b
}
#[tokio::test]
async fn read_only_cache_is_shared_but_binding_secrets_are_never_echoed() {
    let (tmp, s) = setup();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/ipp", post(ipp))
        .route(
            "/denied",
            post(|| async { axum::http::StatusCode::UNAUTHORIZED }),
        )
        .route(
            "/redirect",
            post(|| async { axum::response::Redirect::temporary("/ipp") }),
        )
        .with_state(count.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let link = Link {
        endpoint: format!("ipp://{addr}/ipp"),
        ..Default::default()
    };
    assert!(manage(
        &s,
        "missing".into(),
        DeviceAction::Save { link: link.clone() }
    )
    .await
    .is_err());
    manage(&s, "A".into(), DeviceAction::Save { link: link.clone() })
        .await
        .unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 0);
    let (a, b) = tokio::join!(
        read_device(&s, link.clone(), false),
        read_device(&s, link.clone(), false)
    );
    assert_eq!(a.unwrap().state, DeviceState::Idle);
    assert_eq!(b.unwrap().reachability, Reachability::Reachable);
    assert_eq!(count.load(Ordering::SeqCst), 1);
    for (path, err) in [("denied", "authentication"), ("redirect", "unsupported")] {
        let snap = read_device(
            &s,
            Link {
                endpoint: format!("ipp://{addr}/{path}"),
                ..Default::default()
            },
            false,
        )
        .await
        .unwrap();
        assert_eq!(snap.error.as_deref(), Some(err));
        assert_eq!(snap.reachability, Reachability::Unknown);
    }
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let (mut pending, revision) = bindings(&s).await;
    manage(&s, "A".into(), DeviceAction::Disable {})
        .await
        .unwrap();
    let revoked = pending.remove(&queue_key("A")).unwrap();
    assert_eq!(
        super::read_device(&s, revoked, false, &revision)
            .await
            .unwrap_err(),
        "disabled"
    );
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let secret = Link {
        endpoint: "snmp://127.0.0.1:161".into(),
        secret: "never-export".into(),
        ..Default::default()
    };
    let saved = manage(
        &s,
        "A".into(),
        DeviceAction::Save {
            link: secret.clone(),
        },
    )
    .await
    .unwrap();
    assert!(saved.has_secret);
    assert!(!serde_json::to_string(&saved)
        .unwrap()
        .contains("never-export"));
    assert!(!format!("{secret:?}").contains("never-export"));
    assert!(!serde_json::to_string(&s.config.read().await.clone())
        .unwrap()
        .contains("never-export"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(tmp.path().join("printer-links.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0
        );
    }
    let _ = tmp;
    manage(&s, "A".into(), DeviceAction::Disable {})
        .await
        .unwrap();
    assert!(manage(&s, "A".into(), DeviceAction::Inspect {})
        .await
        .unwrap()
        .endpoint
        .is_none());
    server.abort();
}

#[test]
fn binding_requires_explicit_protocol_and_credentials() {
    for endpoint in [
        "http://example.org",
        "ipp://host:9100/print",
        "ipp://host/path?auth=hidden",
        "ipps://user:pass@host",
        "snmp://host:161",
        "ipp://host#frag",
    ] {
        assert!(validate(&Link {
            endpoint: endpoint.into(),
            ..Default::default()
        })
        .is_err());
    }
    assert!(serde_json::from_str::<DeviceAction>(
        r#"{"action":"refresh","endpoint":"ipp://host"}"#
    )
    .is_err());
    assert!(serde_json::from_str::<crate::protocol::ClientMessage>(
        r#"{"type":"printer_status","endpoint":"ipp://host"}"#
    )
    .is_err());
}

fn tlv(tag: u8, data: &[u8]) -> Vec<u8> {
    assert!(data.len() < 128);
    [vec![tag, data.len() as u8], data.to_vec()].concat()
}

fn snmp_reply(request_id: &[u8], suffix: &[u8], value: Vec<u8>) -> Vec<u8> {
    let oid = tlv(6, &[&[43, 6, 1, 2, 1][..], suffix].concat());
    let vars = tlv(0x30, &tlv(0x30, &[oid, value].concat()));
    let pdu = tlv(
        0xa2,
        &[tlv(2, request_id), tlv(2, &[0]), tlv(2, &[0]), vars].concat(),
    );
    tlv(0x30, &[tlv(2, &[1]), tlv(4, b"test-ro"), pdu].concat())
}

#[tokio::test]
async fn dropping_probe_stops_the_native_walk_before_its_next_request() {
    let (_tmp, s) = setup();
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let link = Link {
        endpoint: format!("snmp://{}", socket.local_addr().unwrap()),
        secret: "test-ro".into(),
        ..Default::default()
    };
    let mut buf = [0; 1024];
    let (n, peer) = {
        let probe = read_device(&s, link, false);
        tokio::select! {
            _ = probe => panic!("walk ended before its first request"),
            packet = socket.recv_from(&mut buf) => packet.unwrap(),
        }
    };
    let request = snmp2::Pdu::from_bytes(&buf[..n]).unwrap();
    let reply = snmp_reply(
        &request.req_id.to_be_bytes(),
        &[25, 3, 5, 1, 1, 7],
        tlv(2, &[3]),
    );
    socket.send_to(&reply, peer).await.unwrap();
    let _idle = tokio::time::timeout(Duration::from_secs(2), s.devices.native.acquire_many(4))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        socket.try_recv(&mut buf).unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn expired_cache_is_stale_on_timeout_and_never_guesses_offline() {
    let (_tmp, s) = setup();
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let link = Link {
        endpoint: format!("snmp://{}", socket.local_addr().unwrap()),
        secret: "explicit".into(),
        ..Default::default()
    };
    let key: [u8; 32] = Sha256::digest(serde_json::to_vec(&link).unwrap()).into();
    let mut old = snapshot("", Source::Snmp);
    old.state = DeviceState::Idle;
    s.devices.cache.lock().await.insert(
        key,
        Arc::new(Mutex::new(Some((
            Instant::now() - Duration::from_secs(20),
            old.clone(),
        )))),
    );
    let snap = read_device(&s, link, false).await.unwrap();
    assert!(snap.stale);
    assert_eq!(snap.state, DeviceState::Idle);
    assert_eq!(snap.observed_at, old.observed_at);
    assert_eq!(snap.reachability, Reachability::Unreachable);
    let mut buf = [0; 1024];
    let (n, _) = socket.recv_from(&mut buf).await.unwrap();
    assert!(buf[..n].contains(&0xa1)); // GetNextRequest
}

#[tokio::test]
async fn ipps_never_downgrades_to_cleartext() {
    let (_tmp, s) = setup();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let link = Link {
        endpoint: format!("ipps://{}/ipp", listener.local_addr().unwrap()),
        ..Default::default()
    };
    let server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut b = [0; 1024];
        let n = stream.read(&mut b).await.unwrap();
        assert!(n > 0 && b[0] == 22);
        stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await.unwrap();
    });
    assert_eq!(
        read_device(&s, link, false).await.unwrap().error.as_deref(),
        Some("transport")
    );
    server.await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
#[ignore = "requires Python 3 and OpenSSL for an untrusted loopback TLS server"]
async fn ipps_rejects_untrusted_certificate_before_sending_credentials() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let (tmp, s) = setup();
    let mut server = tokio::process::Command::new("python3")
        .current_dir(tmp.path())
        .args([
            "-u",
            "-c",
            r#"
import socket, ssl, subprocess
subprocess.run(["openssl","req","-x509","-newkey","rsa:2048","-nodes","-days","1",
                "-subj","/CN=127.0.0.1","-keyout","key","-out","cert"],
               check=True, stderr=subprocess.DEVNULL)
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain("cert","key")
with socket.socket() as sock:
    sock.bind(("127.0.0.1",0))
    sock.listen()
    sock.settimeout(8)
    print(sock.getsockname()[1])
    conn, _ = sock.accept()
    conn.settimeout(6)
    try:
        ctx.wrap_socket(conn, server_side=True)
    except ssl.SSLError as e:
        assert "ALERT" in str(e), e
    else:
        raise AssertionError("untrusted TLS connection was accepted")
"#,
        ])
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut port = String::new();
    BufReader::new(server.stdout.take().unwrap())
        .read_line(&mut port)
        .await
        .unwrap();
    let link = Link {
        endpoint: format!("ipps://127.0.0.1:{}/ipp", port.trim()),
        username: "operator".into(),
        secret: "never-sent".into(),
    };
    assert_eq!(
        read_device(&s, link, false).await.unwrap().error.as_deref(),
        Some("transport")
    );
    assert!(server.wait().await.unwrap().success());
}

#[tokio::test]
async fn snmp_walk_uses_actual_indices_and_only_reports_device_alerts() {
    // Build a small BER fixture for an agent exposing printer index 7 and tray 5.
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let uri = format!("snmp://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for count in [10, 13, 0] {
            let empty = count != 0;
            let mut entries = vec![
                (0, vec![25, 3, 5, 1, 1, 7], tlv(2, &[3])),
                (
                    0,
                    vec![25, 3, 5, 1, 2, 7],
                    tlv(4, &[if empty { 64 } else { 0 }]),
                ),
                (0, vec![26], tlv(2, &[1])),
            ];
            if empty {
                for (column, n) in [(7, 808u16), (2, 3), (4, 8), (5, 5)] {
                    for id in 12..12 + count.min(12) {
                        entries.push((
                            column,
                            vec![43, 18, 1, 1, column, 7, id],
                            tlv(2, &n.to_be_bytes()),
                        ));
                    }
                    if count < 12 {
                        entries.push((column, vec![43, 18, 1, 1, column + 1, 7, 12], tlv(2, &[1])));
                    }
                }
            } else {
                entries.push((7, vec![44], tlv(2, &[1])));
            }
            for (column, suffix, value) in entries {
                let mut buffer = [0; 1024];
                let (n, peer) = socket.recv_from(&mut buffer).await.unwrap();
                let mut p = snmp2::Pdu::from_bytes(&buffer[..n]).unwrap();
                let (key, _) = p.varbinds.next().unwrap();
                let requested = key.iter().unwrap().collect::<Vec<_>>();
                if column != 0 {
                    assert!(requested.starts_with(&[
                        1,
                        3,
                        6,
                        1,
                        2,
                        1,
                        43,
                        18,
                        1,
                        1,
                        u64::from(column)
                    ]));
                }
                assert_eq!(p.community, b"test-ro");
                assert!(buffer[..n].contains(&0xa1));
                let message = snmp_reply(&p.req_id.to_be_bytes(), &suffix, value);
                socket.send_to(&message, peer).await.unwrap();
            }
        }
    });
    let (_tmp, s) = setup();
    let link = Link {
        endpoint: uri,
        secret: "test-ro".into(),
        ..Default::default()
    };
    let first = read_device(&s, link.clone(), false).await.unwrap();
    assert_eq!(
        first
            .reasons
            .iter()
            .filter(|v| v.as_str() == "paper_out:error:group-8-5:code-808")
            .count(),
        10
    );
    assert_eq!(first.reasons.len(), 11);
    s.devices.cache.lock().await.clear();
    let limited = read_device(&s, link.clone(), false).await.unwrap();
    assert!(limited
        .reasons
        .contains(&"alerts_incomplete:warning".into()));
    assert_eq!(limited.reasons.len(), 14);
    assert!(!first.device_job_confirmation);
    s.devices.cache.lock().await.clear();
    let next = read_device(&s, link, false).await.unwrap();
    assert_eq!(next.state, DeviceState::Idle);
    assert!(next.reasons.is_empty());
    server.await.unwrap();
}
