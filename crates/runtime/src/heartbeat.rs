//! Latest-only monitoring, independent of the task outbox.
use crate::{
    config::{HeartbeatTarget, RemoteConfig},
    printing::submitted_at_rfc3339 as now,
    remote_client::RemoteClient,
    state::AgentState,
};
use futures_util::{stream, StreamExt};
use print_bridge_cli::HeartbeatStatus;
use print_bridge_core::tracking::PrinterSnapshot;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::Duration,
};
use tokio::{
    sync::watch,
    time::{sleep_until, timeout, Instant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[cfg(test)]
#[path = "heartbeat_tests.rs"]
mod tests;

pub(crate) struct Heartbeat {
    pub changed: watch::Sender<()>,
    pub refresh_profiles: tokio::sync::Notify,
    session: Uuid,
    sequence: AtomicU64,
    pub status: Mutex<HeartbeatStatus>,
    request: tokio::sync::Mutex<()>,
}

impl Default for Heartbeat {
    /// Scheduled and manual snapshots share one in-flight request.
    fn default() -> Self {
        Self {
            changed: watch::channel(()).0,
            refresh_profiles: Default::default(),
            session: Uuid::now_v7(),
            sequence: AtomicU64::new(0),
            status: Mutex::default(),
            request: Default::default(),
        }
    }
}

#[derive(Debug)]
pub(crate) enum Failure {
    Transient(String, Option<u64>),
    Paused(String),
}

/// Only expose registered reasons, never vendor text or probe errors.
fn observation(s: &PrinterSnapshot, device: bool) -> Value {
    let mut reasons = Vec::new();
    for v in &s.reasons {
        let key = match v.split(':').next().unwrap_or_default() {
            "cover_open" => "door_open",
            "media_low" => "paper_low",
            k @ ("paper_out" | "paper_low" | "paper_jam" | "door_open" | "offline" | "paused"
            | "toner_low" | "toner_empty" | "media_needed" | "user_intervention"
            | "interlock_open") => k,
            _ => continue,
        };
        if !reasons.contains(&key) {
            reasons.push(key);
        }
    }
    let mut o = json!({"source":s.source,"observed_at":s.observed_at,"stale":s.stale||s.error.is_some(),"state":s.state,"reasons":reasons});
    if device {
        o["reachability"] = json!(s.reachability);
    } else {
        o["queued_jobs"] = json!(s.queued_jobs);
        o["accepting_jobs"] = json!(s.accepting_jobs);
    }
    o
}

/// Rotate work without changing the reported order when slow probes exhaust the budget.
fn rotate<T>(items: &mut [T], seq: u64) {
    if !items.is_empty() {
        items.rotate_left((seq.saturating_sub(1) % items.len() as u64) as usize);
    }
}

/// A failed enumeration can only yield an incomplete, stale inventory.
async fn collect(
    state: &AgentState,
    cfg: &RemoteConfig,
    id: &str,
    seq: u64,
    entries: &mut Vec<Value>,
) -> bool {
    for p in entries.iter_mut() {
        for field in ["queue", "device"] {
            p[field]["stale"] = json!(true);
        }
    }
    let inventory = state.printing.list_queues();
    let Ok((Ok(list), (links, revision))) = timeout(Duration::from_millis(1500), async {
        tokio::join!(inventory, crate::devices::bindings(state))
    })
    .await
    else {
        return false;
    };
    let mut queues = list
        .into_iter()
        .filter(|p| cfg.heartbeat.include_virtual_printers || p.is_virtual != Some(true));
    let mut names = Vec::new();
    let mut bound = Vec::new();
    entries.clear();
    for p in queues.by_ref().take(512) {
        let name = crate::devices::queue_key(&p.name);
        let digest = Sha256::digest(format!("{id}\0{name}"));
        let printer_id = Uuid::from_bytes(digest[..16].try_into().unwrap());
        entries.push(json!({"printer_id":printer_id,"name":p.name,"is_default":p.is_default,"is_virtual":p.is_virtual,
            "queue":{"accepting_jobs":null,"queued_jobs":null,"state":"unknown","reasons":[],"source":null,"observed_at":null,"stale":false},
            "device":{"reachability":"unknown","state":"unknown","reasons":[],"source":null,"observed_at":null,"stale":false}}));
        if let Some(link) = links.get(&name) {
            bound.push((names.len(), link.clone()));
        }
        names.push((names.len(), p.name));
    }
    let complete = queues.next().is_none();
    rotate(&mut names, seq);
    rotate(&mut bound, seq);
    let revision = &revision;
    let system = stream::iter(names)
        .map(|(i, name)| async move {
            let snap = state.printing.observe_queue(name).await?;
            Some((i, "queue", observation(&snap, false)))
        })
        .buffer_unordered(4);
    let direct = stream::iter(bound)
        .map(|(i, link)| async move {
            let snap = crate::devices::read_device(state, link, false, revision)
                .await
                .ok()?;
            Some((i, "device", observation(&snap, true)))
        })
        .buffer_unordered(4);
    let mut results = stream::select(system, direct);
    let _ = timeout(Duration::from_millis(1500), async {
        while let Some(result) = results.next().await {
            if let Some((i, field, value)) = result {
                entries[i][field] = value;
            }
        }
    })
    .await;
    complete
}

/// 同一轮上报共用一次设备检查，避免独立地址和心跳同时创建驱动查询进程。
#[derive(Default)]
struct Inventory<'a> {
    entries: Vec<Value>,
    profiles: Option<&'a Value>,
}

/// Serialize only the wire contract, never configuration or printer metadata.
async fn send(
    state: &AgentState,
    client: &RemoteClient,
    cfg: &RemoteConfig,
    target: &HeartbeatTarget<'_>,
    round: u64,
    inventory: &mut Inventory<'_>,
) -> Result<(), Failure> {
    let _guard = if round == 0 {
        Some(
            timeout(Duration::from_secs(9), state.heartbeat.request.lock())
                .await
                .map_err(|_| Failure::Transient("heartbeat busy, retry shortly".into(), None))?,
        )
    } else if cfg.heartbeat.enabled {
        Some(state.heartbeat.request.lock().await)
    } else {
        None
    };
    let h = &cfg.heartbeat;
    let mut body = json!({
        "event":"heartbeat",
        "schema_version":1,
        "event_id":Uuid::now_v7(),
        "session_id":if round == 0 {Uuid::now_v7()} else {state.heartbeat.session},
        "interval_seconds":h.interval_seconds,
        "printers_included":h.include_printers
    });
    if !target.device_id.is_empty() {
        body["device_id"] = json!(target.device_id);
    }
    if let Some(name) = target.device_name {
        body["device_name"] = json!(name);
    }
    if h.include_printers {
        body["snapshot_complete"] =
            json!(collect(state, cfg, target.device_id, round, &mut inventory.entries).await);
        body["printers"] = Value::Array(inventory.entries.clone());
    }
    if let Some(profiles) = inventory.profiles {
        body["profiles"] = profiles.clone();
    }
    body["occurred_at"] = json!(now());
    // 独立地址也可能共用同一设备表，在采集结束后按发送顺序编号。
    body["seq"] = json!(if round == 0 {
        0
    } else {
        state.heartbeat.sequence.fetch_add(1, Ordering::Relaxed) + 1
    });
    client.report_heartbeat(target, &body, round == 0).await
}

/// Test an unsaved draft with a disposable identity if necessary.
pub(crate) async fn test(state: &AgentState, mut cfg: RemoteConfig) -> Result<(), String> {
    let mut changes = state.heartbeat.changed.subscribe();
    cfg.ensure_device_id();
    let target = cfg.resolve_heartbeat_target()?;
    let mut entries = Inventory::default();
    let client = RemoteClient::default();
    tokio::select! {
        biased;
        _=state.monitor.stop.cancelled()=>Err("agent stopped".into()),
        _=changes.changed()=>Err("heartbeat configuration changed".into()),
        result=send(state,&client,&cfg,&target,0,&mut entries)=>result.map_err(|e| match e{Failure::Transient(msg,_)|Failure::Paused(msg)=>msg})
    }
}

/// One watch revision owns its collection cache, request and timers.
pub(crate) async fn run(state: AgentState, stop: CancellationToken) {
    let mut changes = state.heartbeat.changed.subscribe();
    let client = RemoteClient::default();
    let mut seq = 0;
    loop {
        changes.borrow_and_update();
        let (cfg, profiles) = {
            let current = state.config.read().await;
            (current.remote.clone(), current.printing.profiles.clone())
        };
        let snapshot = if cfg.enabled {
            tokio::select! {
                biased;
                _=stop.cancelled()=>return,
                _=changes.changed()=>continue,
                result=crate::profiles::inspect(&state,&profiles)=>result.ok().map(|infos|json!(infos))
            }
        } else {
            None
        };
        {
            let mut status = state.heartbeat.status.lock().unwrap();
            status.last_error = None;
            status.paused = false;
        }
        tokio::select! {
            biased;
            _=stop.cancelled()=>return,
            _=changes.changed()=>continue,
            _=monitor_profiles(&state,&profiles,snapshot.as_ref()),if cfg.enabled && !profiles.is_empty()=>continue,
            _=async {
                tokio::join!(
                    sync_task_profiles(&state,&client,&cfg,snapshot.as_ref()),
                    schedule(&state,&client,&cfg,&mut seq,snapshot.as_ref())
                );
                std::future::pending::<()>().await;
            }=>return,
        }
    }
}

/// 只在绑定可用性变化时唤醒上报循环，不为关闭心跳的设备开启定时网络请求。
async fn monitor_profiles(
    state: &AgentState,
    profiles: &[print_bridge_core::profiles::PrintProfile],
    first: Option<&Value>,
) {
    loop {
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(15)) => {},
            _ = state.heartbeat.refresh_profiles.notified() => {},
        }
        // 枚举失败不代表绑定被删除，恢复后再上报完整列表。
        if let Ok(infos) = crate::profiles::inspect(state, profiles).await {
            if Some(&json!(infos)) != first {
                return;
            }
        }
    }
}

/// 独立任务地址也需要方案列表。配置变化取消旧重试，重新读取最新快照。
async fn sync_task_profiles(
    state: &AgentState,
    client: &RemoteClient,
    cfg: &RemoteConfig,
    profiles: Option<&Value>,
) {
    let Some(profiles) = profiles else { return };
    let Ok(target) = cfg.task_profile_target() else {
        return;
    };
    let mut task = cfg.clone();
    task.heartbeat = Default::default();
    task.heartbeat.include_printers = false;
    let mut inventory = Inventory {
        profiles: Some(profiles),
        ..Default::default()
    };
    if cfg.heartbeat.enabled
        && cfg
            .resolve_heartbeat_target()
            .is_ok_and(|h| h.url == target.url)
    {
        return;
    }
    for seq in 1_u64.. {
        match send(state, client, &task, &target, seq, &mut inventory).await {
            Ok(()) | Err(Failure::Paused(_)) => return,
            Err(Failure::Transient(_, delay)) => {
                tokio::time::sleep(Duration::from_secs(
                    delay.unwrap_or((5 << seq.min(6)).min(300)),
                ))
                .await
            }
        }
    }
}

/// Skip missed ticks and discard failures instead of queueing snapshots.
async fn schedule(
    state: &AgentState,
    client: &RemoteClient,
    cfg: &RemoteConfig,
    seq: &mut u64,
    profiles: Option<&Value>,
) {
    if !cfg.heartbeat.enabled {
        return;
    }
    let status = &state.heartbeat.status;
    let target = match cfg.resolve_heartbeat_target() {
        Err(e) => {
            let mut status = status.lock().unwrap();
            status.last_error = Some(e.into());
            status.paused = true;
            return;
        }
        Ok(target) => target,
    };
    let mut entries = Inventory {
        profiles,
        ..Default::default()
    };
    let mut failures = 0;
    let period = cfg.heartbeat.interval_seconds;
    loop {
        let start = Instant::now();
        *seq += 1;
        let result = send(state, client, cfg, &target, *seq, &mut entries).await;
        let due = {
            let mut status = status.lock().unwrap();
            match result {
                Ok(()) => {
                    failures = 0;
                    status.last_success_at = Some(now());
                    status.last_error = None;
                    start + Duration::from_secs(period)
                }
                Err(Failure::Paused(e)) => {
                    status.paused = true;
                    status.last_error = Some(e);
                    return;
                }
                Err(Failure::Transient(e, after)) => {
                    failures = (failures + 1).min(3);
                    status.last_error = Some(e);
                    match after {
                        Some(n) => (Instant::now() + Duration::from_secs(n))
                            .max(start + Duration::from_secs(period)),
                        None => start + Duration::from_secs((period << failures).min(3600)),
                    }
                }
            }
        };
        sleep_until(if due <= Instant::now() {
            Instant::now() + Duration::from_secs(period)
        } else {
            due
        })
        .await;
    }
}
