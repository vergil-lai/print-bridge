use print_bridge_core::tracking::*;
/// A failed collection leaves all unsupported fields unknown.
pub(crate) fn snapshot(queue: &str, source: Source) -> PrinterSnapshot {
    PrinterSnapshot {
        printer_id: queue.into(),
        source,
        observed_at: crate::printing::submitted_at_rfc3339(),
        stale: false,
        reachability: Reachability::Unknown,
        state: DeviceState::Unknown,
        accepting_jobs: None,
        queued_jobs: None,
        reasons: vec![],
        error: None,
        device_job_confirmation: false,
    }
}

use crate::state::AgentState;
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::Write,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, Semaphore};
use tokio_util::sync::CancellationToken;

type Cache = Arc<Mutex<Option<(Instant, PrinterSnapshot)>>>;
pub(crate) struct Devices {
    config: Mutex<CancellationToken>,
    cache: Mutex<HashMap<[u8; 32], Cache>>,
    slots: Arc<Semaphore>,
    native: Arc<Semaphore>,
}
impl Default for Devices {
    fn default() -> Self {
        Self {
            config: Mutex::default(),
            cache: Mutex::default(),
            slots: Arc::new(Semaphore::new(4)),
            native: Arc::new(Semaphore::new(4)),
        }
    }
}

/// Preserve severity on device-only warnings and errors.
pub(crate) fn ipp_reasons(values: Vec<String>) -> Vec<String> {
    values
        .into_iter()
        .filter(|v| {
            v != "none"
                && v.len() <= 128
                && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
        .map(|v| {
            let (key, level) = v
                .rsplit_once('-')
                .filter(|(_, s)| matches!(*s, "error" | "warning" | "report"))
                .unwrap_or((&v, "unknown"));
            let reason = match key {
                "media-empty" => "paper_out".into(),
                "media-jam" => "paper_jam".into(),
                _ => key.replace('-', "_"),
            };
            format!("{reason}:{level}")
        })
        .collect()
}
/// Map only registered printer-state values.
pub(crate) fn ipp_state(n: Option<u32>) -> DeviceState {
    match n {
        Some(3) => DeviceState::Idle,
        Some(4) => DeviceState::Processing,
        Some(5) => DeviceState::Stopped,
        _ => DeviceState::Unknown,
    }
}

/// Disallow implicit credentials, ambiguous endpoints, empty communities and raw ports.
fn validate(link: &Link) -> Result<url::Url, &'static str> {
    let invalid = "invalid_endpoint";
    let u = url::Url::parse(&link.endpoint).map_err(|_| invalid)?;
    if link.endpoint.len() > 2048
        || link.username.len() > 128
        || link.secret.len() > 512
        || u.host_str().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some()
        || matches!(u.port(), Some(0 | 9100))
        || link.endpoint.contains(['\\', '@'])
        || link.endpoint.chars().any(char::is_whitespace)
        || !link.endpoint.starts_with(&format!("{}://", u.scheme()))
    {
        return Err(invalid);
    }
    match u.scheme() {
        "snmp"
            if link.username.is_empty()
                && !link.secret.trim().is_empty()
                && matches!(u.path(), "" | "/") => {}
        "ipp" if link.username.is_empty() && link.secret.is_empty() => {}
        "ipps"
            if link.username.is_empty() == link.secret.is_empty()
                && !link.username.contains(':') => {}
        _ => return Err("invalid_credentials_or_protocol"),
    }
    Ok(u)
}

/// Use the same queue key for management and scheduled collection.
pub(crate) fn queue_key(name: &str) -> String {
    if cfg!(windows) {
        name.to_lowercase()
    } else {
        name.to_owned()
    }
}

/// Read local bindings while holding the binding revision lock.
async fn load_bindings(path: &std::path::Path) -> Result<HashMap<String, Link>, &'static str> {
    match tokio::fs::read(path).await {
        Ok(data) => serde_json::from_slice(&data).map_err(|_| "invalid device bindings"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(_) => Err("cannot read bindings"),
    }
}

/// Bind queued probes to the revision that authorized them.
pub(crate) async fn bindings(s: &AgentState) -> (HashMap<String, Link>, CancellationToken) {
    let revision = s.devices.config.lock().await;
    let links = match &s.config_path {
        Some(path) => load_bindings(&path.with_file_name("printer-links.json"))
            .await
            .unwrap_or_default(),
        None => HashMap::new(),
    };
    (links, revision.clone())
}

/// Serialize a probe per physical target, including authentication scope.
pub(crate) async fn read_device(
    s: &AgentState,
    link: Link,
    force: bool,
    revision: &CancellationToken,
) -> Result<PrinterSnapshot, &'static str> {
    let u = validate(&link)?;
    let cancel = revision.child_token();
    let _guard = cancel.clone().drop_guard();
    let key: [u8; 32] = Sha256::digest(serde_json::to_vec(&link).unwrap()).into();
    let mut cache = s.devices.cache.lock().await;
    if cache.len() >= 128 {
        cache.retain(|_, v| Arc::strong_count(v) > 1);
    }
    let slot = cache.entry(key).or_default().clone();
    drop(cache);
    let mut last = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err("disabled"),
        last = slot.lock() => last,
    };
    if let Some((time, snap)) = last.as_ref() {
        let ttl = if snap.error.is_some() {
            15
        } else if force {
            1
        } else {
            5
        };
        if time.elapsed() < Duration::from_secs(ttl) {
            return Ok(snap.clone());
        }
    }
    let _permit = s
        .devices
        .slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| "busy")?;
    let source = if u.scheme() == "snmp" {
        Source::Snmp
    } else {
        Source::Ipp
    };
    let read_cancel = cancel.clone();
    let read = async {
        if source == Source::Ipp {
            crate::ipp::probe(&link).await
        } else {
            crate::tracking::blocking(s.devices.native.clone(), move || {
                crate::snmp::probe(&u, &link.secret, &read_cancel)
            })
            .await
            .unwrap_or(Err("transport"))
        }
    };
    let result = tokio::select! {
        biased;
        _=s.monitor.stop.cancelled()=>return Err("disabled"),
        _=cancel.cancelled()=>return Err("disabled"),
        r=tokio::time::timeout(Duration::from_secs(5),read)=>r.unwrap_or(Err("timeout"))
    };
    let snap = match result {
        Ok(v) => v,
        Err(err) => {
            let mut old = last
                .as_ref()
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| snapshot("", source));
            old.stale = true;
            old.reachability = if err == "timeout" {
                Reachability::Unreachable
            } else {
                Reachability::Unknown
            };
            old.error = Some(err.into());
            old
        }
    };
    *last = Some((Instant::now(), snap.clone()));
    Ok(snap)
}

/// Local Tauri / IPC only. Probes cannot be addressed by WebSocket or remote job input.
pub async fn manage(
    s: &AgentState,
    queue: String,
    action: DeviceAction,
) -> Result<DeviceReport, String> {
    let path = s
        .config_path
        .as_ref()
        .ok_or("local configuration unavailable")?
        .with_file_name("printer-links.json");
    let mut lock = s.devices.config.lock().await;
    let mut bindings = load_bindings(&path).await?;
    let key = queue_key(&queue);
    let mut link = bindings.get(&key).cloned();
    let test = matches!(action, DeviceAction::Test { .. });
    let refresh = matches!(action, DeviceAction::Refresh {});
    let write = matches!(action, DeviceAction::Save { .. } | DeviceAction::Disable {});
    match action {
        DeviceAction::Disable {} => {
            bindings.remove(&key);
            link = None;
        }
        DeviceAction::Test {
            link: mut candidate,
        }
        | DeviceAction::Save {
            link: mut candidate,
        } => {
            if let Some(old) = &link {
                if candidate.secret.is_empty()
                    && old.endpoint == candidate.endpoint
                    && old.username == candidate.username
                {
                    candidate.secret = old.secret.clone();
                }
            }
            validate(&candidate)?;
            let backend = s.printing.clone();
            let list = tokio::time::timeout(
                Duration::from_secs(5),
                crate::tracking::blocking(s.devices.native.clone(), move || {
                    backend.list_printers()
                }),
            )
            .await
            .ok()
            .flatten()
            .and_then(Result::ok)
            .ok_or("queue_unavailable")?;
            if !list
                .iter()
                .any(|p| p.name == queue || (cfg!(windows) && p.name.to_lowercase() == key))
            {
                return Err("printer_not_installed".into());
            }
            bindings.insert(key, candidate.clone());
            link = Some(candidate);
        }
        _ => {}
    }
    if write {
        let save = || -> std::io::Result<()> {
            let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
            tmp.write_all(&serde_json::to_vec(&bindings)?)?;
            tmp.as_file().sync_all()?;
            tmp.persist(&path)?;
            Ok(())
        };
        save().map_err(|_| "cannot save local binding")?;
        std::mem::take(&mut *lock).cancel();
        s.devices.cache.lock().await.clear();
    }
    let revision = lock.clone();
    drop(lock);
    let mut result = DeviceReport {
        agent_online: !s.monitor.stop.is_cancelled(),
        endpoint: link.as_ref().map(|v| v.endpoint.clone()),
        username: link.as_ref().map(|v| v.username.clone()),
        has_secret: link.as_ref().is_some_and(|v| !v.secret.is_empty()),
        system: None,
        device: None,
    };
    if refresh || test {
        let system = async {
            let name = queue.clone();
            let probe = crate::tracking::blocking(s.devices.native.clone(), move || {
                crate::printing::queue_snapshot(&name)
            });
            tokio::time::timeout(Duration::from_secs(5), probe)
                .await
                .ok()
                .flatten()
        };
        let direct = async {
            if let Some(link) = link {
                let mut d = read_device(s, link, test, &revision).await?;
                d.printer_id = queue.clone();
                Ok::<_, String>(Some(d))
            } else {
                Ok(None)
            }
        };
        let (a, b) = tokio::join!(system, direct);
        result.system = Some(a.unwrap_or_else(|| {
            let mut unavailable = snapshot(
                &queue,
                if cfg!(windows) {
                    Source::WindowsSpooler
                } else {
                    Source::Cups
                },
            );
            unavailable.error = Some("queue_timeout".into());
            unavailable.stale = true;
            unavailable
        }));
        result.device = b?;
    }
    Ok(result)
}

#[cfg(test)]
#[path = "device_tests.rs"]
mod tests;
