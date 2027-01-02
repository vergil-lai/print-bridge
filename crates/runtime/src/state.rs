use crate::{
    config::{AgentConfig, MIN_REMOTE_MAX_REPORT_RETRIES, MIN_REMOTE_POLL_INTERVAL_SECONDS},
    html::{default_html_renderer, HtmlRenderer},
    ip_whitelist::validate_allowed_ip_entry,
    logs::LogStore,
    logs::TaskLogEntry,
    printing::{default_backend, PrintBackend},
    protocol::validate_origin,
    queue::QueueState,
    remote_store::RemoteStore,
    resources::Resources,
    task_history::TaskHistoryStore,
};
use std::{io, path::PathBuf, sync::Arc};
use tokio::sync::{broadcast, Mutex, Notify, RwLock, Semaphore};

const STATUS_EVENT_CAPACITY: usize = 128;

/// Tauri 命令、HTTP 路由和 worker 共享的运行时状态。
#[derive(Clone)]
pub struct AgentState {
    pub(crate) heartbeat: Arc<crate::heartbeat::Heartbeat>,
    pub(crate) devices: Arc<crate::devices::Devices>,
    pub(crate) monitor: Arc<crate::tracking::Monitor>,
    pub config: Arc<RwLock<AgentConfig>>,
    pub config_path: Option<PathBuf>,
    pub logs: Arc<Mutex<LogStore>>,
    pub status_events: broadcast::Sender<TaskLogEntry>,
    pub queue: Arc<Mutex<QueueState>>,
    pub queue_notify: Arc<Notify>,
    pub remote_notify: tokio::sync::watch::Sender<()>,
    pub print_lock: Arc<RwLock<()>>,
    pub(crate) duplex_slots: Arc<Semaphore>,
    pub(crate) download_slots: Arc<Semaphore>,
    pub(crate) conversion_downloads: Arc<Semaphore>,
    pub(crate) pdf_submissions: Arc<Semaphore>,
    pub(crate) resources: Arc<Resources>,
    pub(crate) office_lock: Arc<Mutex<()>>,
    pub printing: Arc<dyn PrintBackend + Send + Sync>,
    pub html_renderer: Arc<dyn HtmlRenderer>,
    pub(crate) office_worker: Arc<crate::office::NativeWorker>,
    pub remote_store: Option<Arc<RemoteStore>>,
    pub task_history: Option<Arc<TaskHistoryStore>>,
}

impl AgentState {
    /// 手动刷新时立即检查已保存方案，仅在可用状态变化后上报。
    pub fn refresh_profile_status(&self) {
        self.heartbeat.refresh_profiles.notify_one();
    }

    /// 使用当前平台默认打印后端创建应用状态。
    pub fn new(config: AgentConfig) -> Self {
        Self::with_printing(config, default_backend())
    }

    /// 创建会把配置持久化到指定路径的应用状态。
    pub fn with_config_path(config: AgentConfig, config_path: PathBuf) -> Self {
        Self::with_config_path_and_printing(config, config_path, default_backend())
    }

    /// 使用注入的打印后端创建可持久化的应用状态。
    pub fn with_config_path_and_printing(
        config: AgentConfig,
        config_path: PathBuf,
        printing: Box<dyn PrintBackend + Send + Sync>,
    ) -> Self {
        Self::with_config_path_printing_and_html_renderer(
            config,
            config_path,
            printing,
            default_html_renderer(),
        )
    }

    /// 使用注入的打印后端创建不绑定配置文件的应用状态。
    pub fn with_printing(
        config: AgentConfig,
        printing: Box<dyn PrintBackend + Send + Sync>,
    ) -> Self {
        Self::with_printing_and_html_renderer(config, printing, default_html_renderer())
    }

    /// 使用注入的打印和 HTML 渲染后端创建不绑定配置文件的应用状态。
    pub fn with_printing_and_html_renderer(
        config: AgentConfig,
        printing: Box<dyn PrintBackend + Send + Sync>,
        html_renderer: Arc<dyn HtmlRenderer>,
    ) -> Self {
        Self::with_printing_and_config_path(
            config,
            printing,
            html_renderer,
            None,
            Resources::detect(),
        )
    }

    /// 使用注入的打印和 HTML 渲染后端创建可持久化的应用状态。
    pub fn with_config_path_printing_and_html_renderer(
        config: AgentConfig,
        config_path: PathBuf,
        printing: Box<dyn PrintBackend + Send + Sync>,
        html_renderer: Arc<dyn HtmlRenderer>,
    ) -> Self {
        Self::with_printing_and_config_path(
            config,
            printing,
            html_renderer,
            Some(config_path),
            Resources::detect(),
        )
    }

    /// 构造所有公开构造函数共用的状态容器。
    pub(crate) fn with_printing_and_config_path(
        config: AgentConfig,
        printing: Box<dyn PrintBackend + Send + Sync>,
        html_renderer: Arc<dyn HtmlRenderer>,
        config_path: Option<PathBuf>,
        resources: Resources,
    ) -> Self {
        let (status_events, _) = broadcast::channel(STATUS_EVENT_CAPACITY);
        Self {
            heartbeat: Arc::default(),
            monitor: Arc::default(),
            devices: Arc::default(),
            config: Arc::new(RwLock::new(config.normalized())),
            config_path,
            logs: Arc::new(Mutex::new(LogStore::default())),
            status_events,
            queue: Arc::new(Mutex::new(QueueState::with_byte_limit(
                resources.queue_bytes,
            ))),
            queue_notify: Arc::new(Notify::new()),
            remote_notify: tokio::sync::watch::channel(()).0,
            // 普通提交各占一个读名额，校准页和关机仍可独占。
            print_lock: Arc::new(RwLock::with_max_readers((), resources.submissions as u32)),
            duplex_slots: Arc::new(Semaphore::new(6)),
            download_slots: Arc::new(Semaphore::new(resources.downloads)),
            conversion_downloads: Arc::new(Semaphore::new(resources.downloads - 1)),
            pdf_submissions: Arc::new(Semaphore::new(resources.submissions - 1)),
            resources: Arc::new(resources),
            office_lock: Arc::default(),
            printing: Arc::from(printing),
            html_renderer,
            office_worker: Arc::default(),
            remote_store: None,
            task_history: None,
        }
    }

    /// 注入远程任务 SQLite 存储，供生产启动和相关测试使用。
    pub fn with_remote_store(mut self, remote_store: RemoteStore) -> Self {
        self.remote_store = Some(Arc::new(remote_store));
        self
    }

    /// 注入任务历史 SQLite 存储，供生产启动和相关测试使用。
    pub fn with_task_history_store(mut self, task_history: TaskHistoryStore) -> Self {
        self.task_history = Some(Arc::new(task_history));
        self
    }

    /// 校验、按需持久化并应用新配置。
    pub async fn save_config(&self, config: AgentConfig) -> Result<AgentConfig, io::Error> {
        self.save_config_if_current(config, None).await
    }

    /// Compare the caller's snapshot with both the running Agent and any offline writers.
    pub async fn save_config_if_current(
        &self,
        config: AgentConfig,
        expected: Option<&AgentConfig>,
    ) -> Result<AgentConfig, io::Error> {
        for origin in &config.security.allowed_origins {
            validate_origin(origin)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        }
        for entry in &config.security.allowed_ips {
            validate_allowed_ip_entry(entry)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        }
        let mut config = config.normalized();
        print_bridge_core::profiles::validate_profiles(&config.printing.profiles)?;
        let mut current = self.config.write().await;
        if expected.is_some_and(|snapshot| snapshot != &*current) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "configuration changed; reload before saving",
            ));
        }
        let _file_lock = if let Some(path) = &self.config_path {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut lock_path = path.as_os_str().to_owned();
            lock_path.push(".lock");
            let lock = match std::fs::File::create_new(&lock_path) {
                Ok(file) => {
                    #[cfg(unix)]
                    inherit_config_access(&file, path)?;
                    file
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    std::fs::File::options().write(true).open(lock_path)?
                }
                Err(e) => return Err(e),
            };
            lock.try_lock()?;
            if (path.exists() || expected.is_some()) && AgentConfig::load(path)? != *current {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "configuration changed on disk; reload before saving",
                ));
            }
            Some(lock)
        } else {
            None
        };
        let previous = &current.remote;
        let heartbeat_edited = !config.remote.same_heartbeat_settings(previous);
        let needs_id = (config.remote.enabled && !previous.enabled)
            || (config.remote.heartbeat.enabled && previous.heartbeat != config.remote.heartbeat);
        let generated_id = if needs_id
            && config
                .remote
                .device_id
                .as_deref()
                .is_none_or(|id| id.trim().is_empty())
        {
            config.remote.device_id.clone_from(&previous.device_id);
            config.remote.ensure_device_id();
            config
                .remote
                .device_id
                .as_deref()
                .filter(|_| previous.device_id != config.remote.device_id)
        } else {
            None
        };
        // Enabling tasks can assign a shared ID without editing a broken heartbeat.
        if heartbeat_edited {
            config
                .remote
                .validate_heartbeat_change(previous)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        }
        if config.remote.poll_interval_seconds < MIN_REMOTE_POLL_INTERVAL_SECONDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("轮询时间必须大于等于 {MIN_REMOTE_POLL_INTERVAL_SECONDS} 秒"),
            ));
        }
        if config.remote.max_report_retries < MIN_REMOTE_MAX_REPORT_RETRIES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("上报重试次数必须大于等于 {MIN_REMOTE_MAX_REPORT_RETRIES}"),
            ));
        }

        if let (Some(id), Some(store)) = (generated_id, &self.remote_store) {
            store
                .bind_anonymous_target(previous, id)
                .map_err(io::Error::other)?;
        }
        if let Some(path) = &self.config_path {
            let temp = tempfile::NamedTempFile::new_in(
                path.parent().unwrap_or_else(|| std::path::Path::new(".")),
            )?;
            config.save(temp.path())?;
            #[cfg(unix)]
            inherit_config_access(temp.as_file(), path)?;
            temp.persist(path).map_err(|error| error.error)?;
        }

        let changed = !previous.same_heartbeat_settings(&config.remote)
            || previous.enabled != config.remote.enabled
            || (config.remote.enabled
                && (current.printing.profiles != config.printing.profiles
                    || previous.endpoint_url != config.remote.endpoint_url
                    || previous.bearer_token != config.remote.bearer_token));
        let tasks_changed = !previous.same_task_settings(&config.remote);
        *current = config.clone();
        if changed {
            *self.heartbeat.status.lock().unwrap() = Default::default();
            self.heartbeat.changed.send_replace(());
        }
        if tasks_changed {
            self.remote_notify.send_replace(());
        }
        Ok(config)
    }

    /// 为单个 WebSocket 连接订阅 worker 状态事件。
    pub fn subscribe_status_events(&self) -> broadcast::Receiver<TaskLogEntry> {
        self.status_events.subscribe()
    }

    /// 向活跃订阅者广播状态事件。
    pub fn broadcast_status(&self, entry: TaskLogEntry) {
        let _ = self.status_events.send(entry);
    }
}

/// 离线 CLI 可能以 root 运行，原子替换配置和新建锁都要保留服务账户的访问权。
#[cfg(unix)]
fn inherit_config_access(file: &std::fs::File, path: &std::path::Path) -> io::Result<()> {
    use std::os::unix::fs::{fchown, MetadataExt, PermissionsExt};

    let created = file.metadata()?;
    let (owner, mode) = match path.metadata() {
        Ok(meta) => {
            let mode = meta.mode() & 0o660;
            (meta, mode)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if created.uid() != 0 {
                return Ok(());
            }
            let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
            (parent.metadata()?, 0o600)
        }
        Err(e) => return Err(e),
    };
    if (created.uid(), created.gid()) != (owner.uid(), owner.gid()) {
        fchown(file, Some(owner.uid()), Some(owner.gid()))?;
    }
    file.set_permissions(std::fs::Permissions::from_mode(mode))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AgentConfig, MIN_REMOTE_POLL_INTERVAL_SECONDS};

    #[tokio::test]
    async fn first_save_creates_the_config_directory_before_locking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/config.json");
        let old = AgentConfig::default();
        let state = AgentState::with_config_path(old.clone(), path.clone());
        let mut draft = old.clone();
        draft.remote.enabled = true;
        let saved = state
            .save_config_if_current(draft, Some(&old))
            .await
            .unwrap();
        assert!(saved.remote.device_id.is_some());
        assert_eq!(AgentConfig::load(&path).unwrap(), saved);
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn offline_save_preserves_config_access() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let cfg = AgentConfig::default();
        cfg.save(&path).unwrap();
        #[cfg(target_os = "linux")]
        if path.metadata().unwrap().uid() == 0 {
            std::os::unix::fs::chown(&path, Some(65534), Some(65534)).unwrap();
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        let original = path.metadata().unwrap();
        let state = AgentState::with_config_path(cfg.clone(), path.clone());
        state.save_config(cfg.clone()).await.unwrap();
        let saved = path.metadata().unwrap();
        let lock = dir.path().join("config.json.lock").metadata().unwrap();
        assert_eq!(saved.mode() & 0o777, 0o640);
        assert_eq!((saved.uid(), saved.gid()), (original.uid(), original.gid()));
        assert_eq!((lock.uid(), lock.gid()), (original.uid(), original.gid()));
        assert_eq!(AgentConfig::load(&path).unwrap(), cfg);
    }

    #[tokio::test]
    async fn disk_lock_and_reload_protect_independent_offline_writers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut old = AgentConfig::default();
        old.remote.heartbeat.endpoint_url = Some("https://a.test/monitor".into());
        old.remote.heartbeat.bearer_token = Some("revoked".into());
        old.save(&path).unwrap();
        let first = AgentState::with_config_path(old.clone(), path.clone());
        let second = AgentState::with_config_path(old.clone(), path.clone());
        let mut edited = old.clone();
        edited.remote.heartbeat.endpoint_url = Some("https://b.test/monitor".into());
        edited.remote.heartbeat.bearer_token = None;
        let held = std::fs::File::create(dir.path().join("config.json.lock")).unwrap();
        held.lock().unwrap();
        assert_eq!(
            second
                .save_config_if_current(edited.clone(), Some(&old))
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(held);
        second
            .save_config_if_current(edited.clone(), Some(&old))
            .await
            .unwrap();
        let mut stale = old.clone();
        stale.app.autostart = true;
        assert_eq!(
            first
                .save_config_if_current(stale, Some(&old))
                .await
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(AgentConfig::load(&path).unwrap(), edited);
    }

    #[tokio::test]
    async fn invalid_manual_heartbeat_allows_shutdown_and_independent_saves() {
        for (url, interval) in [("bad", 30), ("https://a.test", 9), ("https://a.test", 3601)] {
            let mut cfg = AgentConfig::default();
            cfg.remote.enabled = true;
            cfg.remote.heartbeat.enabled = true;
            cfg.remote.heartbeat.endpoint_url = Some(url.into());
            cfg.remote.heartbeat.interval_seconds = interval;
            let state = AgentState::new(cfg.clone());
            cfg.remote.enabled = false;
            let saved = state.save_config(cfg.clone()).await.unwrap();
            assert!(!saved.remote.enabled && saved.remote.device_id.is_none());
            cfg.remote.enabled = true;
            cfg = state.save_config(cfg).await.unwrap();
            assert!(cfg.remote.enabled && cfg.remote.device_id.is_some());
            cfg.remote.heartbeat.enabled = false;
            state.save_config(cfg.clone()).await.unwrap();
            cfg.app.autostart = true;
            state.save_config(cfg.clone()).await.unwrap();
            cfg.remote.heartbeat.enabled = true;
            assert!(state.save_config(cfg.clone()).await.is_err());
            cfg.remote.heartbeat.interval_seconds = 30;
            cfg.remote.heartbeat.endpoint_url = Some("https://b.test".into());
            assert!(state
                .save_config(cfg)
                .await
                .unwrap()
                .remote
                .device_id
                .is_some());
        }
    }

    #[tokio::test]
    async fn save_config_rejects_remote_poll_interval_below_minimum() {
        let state = AgentState::new(AgentConfig::default());
        let mut config = AgentConfig::default();
        config.remote.poll_interval_seconds = MIN_REMOTE_POLL_INTERVAL_SECONDS - 1;

        let error = state.save_config(config).await.unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[tokio::test]
    async fn save_config_rejects_invalid_allowed_ips() {
        let state = AgentState::new(AgentConfig::default());
        let mut config = AgentConfig::default();
        config.security.allowed_ips = vec!["127.0.0.1".to_string(), "0.0.0.0".to_string()];

        let error = state.save_config(config).await.unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
