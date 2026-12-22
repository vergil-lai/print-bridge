#![cfg(unix)]

use print_bridge_runtime::config::AgentConfig;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    process::Command,
    time::{sleep, timeout},
};

fn cli(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_print-bridge"));
    cmd.env("PRINT_BRIDGE_CONFIG_PATH", root.join("config.json"))
        .env("PRINT_BRIDGE_DATA_DIR", root.join("data"))
        .env("PRINT_BRIDGE_RUNTIME_DIR", root.join("run"))
        .env_remove("NOTIFY_SOCKET")
        .kill_on_drop(true);
    cmd
}

#[tokio::test]
async fn two_offline_commands_cannot_restore_a_revoked_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let cfg = root.join("config.json");
    let mut c = AgentConfig::default();
    c.remote.heartbeat.endpoint_url = Some("https://a.test/h".into());
    c.remote.heartbeat.enabled = true;
    c.remote.device_id = Some("station".into());
    c.save(&cfg).unwrap();

    let pipe = root.join("credential");
    assert!(Command::new("mkfifo")
        .arg(&pipe)
        .status()
        .await
        .unwrap()
        .success());
    let mut first = cli(root)
        .args(["heartbeat", "set", "--token-file"])
        .arg(&pipe)
        .spawn()
        .unwrap();
    // The first command opens the FIFO only after obtaining its configuration snapshot.
    let mut writer = timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(sender) = tokio::net::unix::pipe::OpenOptions::new().open_sender(&pipe) {
                break sender;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let second = cli(root)
        .args([
            "heartbeat",
            "set",
            "--url",
            "https://b.test/h",
            "--clear-token",
            "--enabled",
            "false",
        ])
        .output()
        .await
        .unwrap();
    assert!(second.status.success());
    writer.write_all(b"test-only").await.unwrap();
    drop(writer);
    assert_eq!(first.wait().await.unwrap().code(), Some(5));
    let saved = AgentConfig::load(&cfg).unwrap().remote.heartbeat;
    assert!(!saved.enabled);
    assert!(saved.bearer_token.is_none());
    assert_eq!(saved.endpoint_url.as_deref(), Some("https://b.test/h"));
}

async fn snapshot(listener: &TcpListener) -> String {
    timeout(Duration::from_secs(8), async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut data = vec![];
        loop {
            assert_ne!(stream.read_buf(&mut data).await.unwrap(), 0);
            let request = String::from_utf8_lossy(&data);
            if let Some((head, body)) = request.split_once("\r\n\r\n") {
                let len: usize = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")?
                            .parse()
                            .ok()
                    })
                    .unwrap();
                if body.len() >= len {
                    stream
                        .write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n")
                        .await
                        .unwrap();
                    return body.to_string();
                }
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn hung_inventory_process_is_killed_before_the_next_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for name in ["lp", "lpoptions", "soffice", "chromium"] {
        fs::write(root.join(name), "").unwrap();
    }
    let lpstat = root.join("lpstat");
    fs::write(
        &lpstat,
        r#"#!/bin/sh
if [ "$1" = "-v" ] && [ ! -e stalled ]; then
    echo $$ > stalled
    exec /bin/sleep 60
fi
exit 0
"#,
    )
    .unwrap();
    fs::set_permissions(lpstat, fs::Permissions::from_mode(0o700)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut c = AgentConfig::default();
    c.service.port = 0;
    c.remote.device_id = Some("station".into());
    c.remote.heartbeat.enabled = true;
    c.remote.heartbeat.endpoint_url =
        Some(format!("http://{}/monitor", listener.local_addr().unwrap()));
    c.save(&root.join("config.json")).unwrap();
    let mut server = cli(root)
        .current_dir(root)
        .env("PATH", root)
        .arg("serve")
        .spawn()
        .unwrap();
    assert!(snapshot(&listener)
        .await
        .contains("\"snapshot_complete\":false"));
    let pid = fs::read_to_string(root.join("stalled")).unwrap();
    timeout(Duration::from_secs(3), async {
        while Command::new("/bin/kill")
            .args(["-0", pid.trim()])
            .output()
            .await
            .unwrap()
            .status
            .success()
        {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap();
    assert!(cli(root)
        .args(["heartbeat", "set", "--interval", "31"])
        .output()
        .await
        .unwrap()
        .status
        .success());
    let next = snapshot(&listener).await;
    assert!(next.contains("\"snapshot_complete\":true") && next.contains("\"printers\":[]"));
    server.kill().await.unwrap();
}
