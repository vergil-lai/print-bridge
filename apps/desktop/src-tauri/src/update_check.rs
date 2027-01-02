use crate::{config::UiLanguage, main_window, state::AgentState};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tauri::{ipc::Channel, AppHandle, Manager, WebviewWindow};
use tauri_plugin_log::log::warn;
use tauri_plugin_updater::UpdaterExt;
use tokio::sync::{watch, Mutex};
use tokio::time::{self, Interval, MissedTickBehavior};

const HOUR: Duration = Duration::from_secs(3600);

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub(crate) enum UpdateState {
    #[default]
    Idle,
    Current,
    Available {
        version: String,
        current_version: String,
        body: Option<String>,
        #[serde(skip)]
        automatic: bool,
    },
    Installed,
}

impl UpdateState {
    /// 只有自动检查触发系统提醒，手动检查和安装仍同步窗口状态。
    fn reminder(&self) -> Option<&str> {
        match self {
            Self::Available {
                version,
                automatic: true,
                ..
            } => Some(version),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(crate) struct Updates {
    gate: Mutex<()>,
    latest: watch::Sender<UpdateState>,
}

impl Updates {
    /// 主窗口重建时恢复进程内最后一次成功检查或安装的结果。
    pub(crate) fn current(&self) -> UpdateState {
        self.latest.borrow().clone()
    }

    /// 所有检查与安装串行执行，安装后只等待进程重启。
    async fn begin(&self) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        let guard = self.gate.lock().await;
        (!matches!(*self.latest.borrow(), UpdateState::Installed)).then_some(guard)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Progress {
    downloaded_bytes: u64,
    content_length: Option<u64>,
}

enum Request {
    Automatic,
    Manual,
    Install {
        version: String,
        progress: Channel<Progress>,
    },
}

impl Request {
    /// 只有用户选中的版本仍然可用时才进入下载。
    fn confirmed_download(self, latest: &str) -> Option<Channel<Progress>> {
        match self {
            Self::Install { version, progress } if version == latest => Some(progress),
            _ => None,
        }
    }
}

/// 只允许主窗口发起手动检查。
#[tauri::command]
pub(crate) async fn check_for_update(window: WebviewWindow) -> Result<(), String> {
    if window.label() != "main" {
        return Err("unexpected window".into());
    }
    refresh(window.app_handle(), Request::Manual).await
}

/// 只接受目标版本，下载地址和签名均以本次检查为准。
#[tauri::command]
pub(crate) async fn install_update(
    window: WebviewWindow,
    version: String,
    progress: Channel<Progress>,
) -> Result<(), String> {
    if window.label() != "main" {
        return Err("unexpected window".into());
    }
    refresh(window.app_handle(), Request::Install { version, progress }).await
}

/// 版本变更或撤回时只刷新界面，等待用户重新确认。
async fn refresh(app: &AppHandle, request: Request) -> Result<(), String> {
    let updates = app.state::<Updates>();
    let Some(_guard) = updates.begin().await else {
        return Ok(());
    };
    let update = app
        .updater_builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?
        .check()
        .await
        .map_err(|e| e.to_string())?;
    let publish = |state: UpdateState| {
        updates.latest.send_replace(state.clone());
        main_window::set_update(app, state);
    };
    let Some(update) = update else {
        publish(UpdateState::Current);
        return Ok(());
    };
    publish(UpdateState::Available {
        version: update.version.clone(),
        current_version: update.current_version.clone(),
        body: update.body.clone(),
        automatic: matches!(request, Request::Automatic),
    });
    let Some(progress) = request.confirmed_download(&update.version) else {
        return Ok(());
    };
    let mut downloaded_bytes = 0;
    update
        .download_and_install(
            |chunk, content_length| {
                downloaded_bytes += chunk as u64;
                let _ = progress.send(Progress {
                    downloaded_bytes,
                    content_length,
                });
            },
            || {},
        )
        .await
        .map_err(|e| e.to_string())?;
    publish(UpdateState::Installed);
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct Reminder {
    version: String,
    sent_at: SystemTime,
}

impl Reminder {
    /// 兼容旧版只保存最后一条提醒的文件。
    fn load(path: &Path) -> Vec<Self> {
        match fs::read(path).and_then(|bytes| {
            serde_json::from_slice(&bytes)
                .or_else(|_| serde_json::from_slice(&bytes).map(|one| vec![one]))
                .map_err(io::Error::from)
        }) {
            Ok(records) => records,
            Err(err) if err.kind() == io::ErrorKind::NotFound => vec![],
            Err(err) => {
                warn!("cannot read update reminder: {err}");
                vec![]
            }
        }
    }

    /// 每个版本独立限频，系统时钟回拨时不沿用未来的时间戳。
    fn recent(&self, now: SystemTime) -> bool {
        now.duration_since(self.sent_at)
            .is_ok_and(|elapsed| elapsed < 24 * HOUR)
    }

    /// 在同一目录原子替换，避免中断写入丢失其他版本的记录。
    fn save(path: &Path, records: &[Self]) -> io::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        serde_json::to_writer(&mut file, records)?;
        file.persist(path)?;
        Ok(())
    }
}

/// 首次立即触发，电脑唤醒后跳过错过的轮次。
fn check_interval() -> Interval {
    let mut interval = time::interval(HOUR);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    interval
}

/// 授权可能一直未决，定时检查与界面刷新不等待用户操作。
pub(crate) async fn run(app: AppHandle, path: PathBuf) {
    let latest = app.state::<Updates>().latest.subscribe();
    let poll = async {
        let mut interval = check_interval();
        loop {
            interval.tick().await;
            if let Err(err) = refresh(&app, Request::Automatic).await {
                warn!("automatic update check failed: {err}");
            }
        }
    };
    let deliver = |version| send(&app, version);
    tokio::join!(poll, remind(&path, latest, authorize, deliver));
}

/// macOS 首次必须等用户决定后再投递。
async fn authorize() -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    return mac_usernotifications::request_auth()
        .await
        .map_err(|e| e.to_string());
    #[cfg(not(target_os = "macos"))]
    Ok(true)
}

/// 等待平台返回投递结果，失败时不消耗提醒额度。
async fn send(app: &AppHandle, version: String) -> Result<(), String> {
    let language = app.state::<AgentState>().config.read().await.app.language;
    let (title, body) = match language {
        UiLanguage::ZhCn => (
            format!("PrintBridge {version} 已发布"),
            "打开「关于」即可查看更新说明并安装。",
        ),
        UiLanguage::En => (
            format!("PrintBridge {version} is available"),
            "Open About to review and install the update.",
        ),
    };
    #[cfg(target_os = "macos")]
    return mac_usernotifications::send(
        mac_usernotifications::Notification::new()
            .title(title)
            .message(body),
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string());

    #[cfg(not(target_os = "macos"))]
    {
        #[cfg(windows)]
        let identifier = app.config().identifier.clone();
        tokio::task::spawn_blocking(move || {
            let mut notification = notify_rust::Notification::new();
            notification.summary(&title).body(body).auto_icon();
            #[cfg(windows)]
            if !tauri::is_dev() {
                notification.app_id(&identifier);
            }
            notification.show().map(|_| ()).map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

/// 授权期间只保留最新结果，撤回或已安装的版本不补发。
async fn remind<A, S>(
    path: &Path,
    mut latest: watch::Receiver<UpdateState>,
    authorize: impl Fn() -> A,
    send: impl Fn(String) -> S,
) where
    A: std::future::Future<Output = Result<bool, String>>,
    S: std::future::Future<Output = Result<(), String>>,
{
    let mut records = Reminder::load(path);
    while latest.changed().await.is_ok() {
        let Some(version) = latest.borrow_and_update().reminder().map(str::to_owned) else {
            continue;
        };
        let now = SystemTime::now();
        records.retain(|r| r.recent(now));
        if records.iter().any(|r| r.version == version) {
            continue;
        }
        match authorize().await {
            Ok(true) if latest.borrow().reminder() == Some(version.as_str()) => {}
            Ok(_) => continue,
            Err(err) => {
                warn!("cannot request notification authorization: {err}");
                continue;
            }
        }
        if let Err(err) = send(version.clone()).await {
            warn!("cannot send update reminder: {err}");
            continue;
        }
        records.push(Reminder {
            version,
            sent_at: SystemTime::now(),
        });
        if let Err(err) = Reminder::save(path, &records) {
            warn!("cannot save update reminder: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn checks_immediately_then_hourly_without_catching_up_after_sleep() {
        let start = time::Instant::now();
        let mut interval = check_interval();
        assert_eq!(interval.tick().await, start);
        assert_eq!(interval.tick().await, start + HOUR);
        time::advance(4 * HOUR).await;
        interval.tick().await;
        assert_eq!(interval.tick().await, start + 6 * HOUR);
    }

    fn available(version: &str) -> UpdateState {
        UpdateState::Available {
            version: version.into(),
            current_version: "0.1.0".into(),
            body: None,
            automatic: true,
        }
    }

    #[test]
    fn only_downloads_a_freshly_confirmed_version() {
        let install = || Request::Install {
            version: "1.0.0".into(),
            progress: Channel::new(|_| Ok(())),
        };
        assert!(Request::Automatic.confirmed_download("1.0.0").is_none());
        assert!(Request::Manual.confirmed_download("1.0.0").is_none());
        assert!(install().confirmed_download("1.1.0").is_none());
        assert!(install().confirmed_download("1.0.0").is_some());
    }

    #[tokio::test]
    async fn installation_survives_window_recreation_and_stops_queued_checks() {
        let updates = Updates::default();
        let guard = updates.begin().await.unwrap();
        updates.latest.send_replace(available("1.0.0"));
        assert_eq!(
            serde_json::to_value(updates.current()).unwrap(),
            serde_json::json!({"available":{"version":"1.0.0","currentVersion":"0.1.0","body":null}})
        );
        let queued = updates.begin();
        tokio::pin!(queued);
        tokio::select! {
            biased;
            _ = &mut queued => panic!("another check entered while installing"),
            _ = std::future::ready(()) => {}
        }
        updates.latest.send_replace(UpdateState::Installed);
        drop(guard);
        assert!(queued.await.is_none());
        assert_eq!(
            serde_json::to_value(updates.current()).unwrap(),
            "installed"
        );
        assert!(updates.current().reminder().is_none());
    }

    #[test]
    fn expires_per_version_at_exactly_one_day() {
        let sent_at = SystemTime::now();
        let record = Reminder {
            version: "1.0.0".into(),
            sent_at,
        };
        for (seconds, expected) in [(86399, true), (86400, false), (86401, false)] {
            assert_eq!(
                record.recent(sent_at + Duration::from_secs(seconds)),
                expected
            );
        }
        assert!(!record.recent(sent_at - HOUR));
    }

    #[tokio::test]
    async fn remembers_both_versions_after_rollback_and_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update-reminder.json");
        let previous = Reminder {
            version: "A".into(),
            sent_at: SystemTime::now() - HOUR,
        };
        fs::write(&path, serde_json::to_vec(&previous).unwrap()).unwrap();
        let sent = std::cell::RefCell::new(Vec::new());
        for version in ["B", "A", "B"] {
            let (tx, rx) = watch::channel(UpdateState::Idle);
            tx.send_replace(available(version));
            drop(tx);
            remind(
                &path,
                rx,
                || async { Ok(true) },
                |v| async {
                    sent.borrow_mut().push(v);
                    Ok(())
                },
            )
            .await;
        }
        assert_eq!(*sent.borrow(), ["B"]);
        assert_eq!(Reminder::load(&path).len(), 2);
    }

    #[tokio::test]
    async fn waits_for_permission_rechecks_version_and_only_records_success() {
        use std::cell::Cell;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("update-reminder.json");
        let (tx, rx) = watch::channel(UpdateState::Idle);
        let decision = tokio::sync::Notify::new();
        let asks = Cell::new(0);
        let sends = Cell::new(0);
        let worker = remind(
            &path,
            rx,
            || async {
                asks.set(asks.get() + 1);
                decision.notified().await;
                match asks.get() {
                    1 => Ok(false),
                    2 => Err("authorization failed".into()),
                    _ => Ok(true),
                }
            },
            |version| {
                assert_eq!(version, "B");
                sends.set(sends.get() + 1);
                std::future::ready(if sends.get() == 1 {
                    Err("delivery failed".into())
                } else {
                    Ok(())
                })
            },
        );
        tokio::join!(biased; worker, async {
            for attempt in 1..=6 {
                if attempt != 5 {
                    tx.send_replace(available(if attempt <= 4 { "A" } else { "B" }));
                    tokio::task::yield_now().await;
                }
                assert_eq!(asks.get(), attempt);
                assert!(!path.exists());
                match attempt {
                    3 => { tx.send_replace(UpdateState::Current); }
                    4 => { tx.send_replace(available("B")); }
                    6 => { tx.send_replace(available("B")); }
                    _ => {}
                }
                decision.notify_one();
                tokio::task::yield_now().await;
            }
            assert_eq!(Reminder::load(&path)[0].version, "B");
            tx.send_replace(available("B"));
            tokio::task::yield_now().await;
            assert_eq!(asks.get(), 6);
            assert_eq!(sends.get(), 2);
            drop(tx);
        });
    }
}
