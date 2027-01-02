use crate::{
    cli_integration::{self, CliIntegrationStatus},
    config::{AgentConfig, MAX_SERVICE_PORT, MIN_SERVICE_PORT},
    logs::TaskLogEntry,
    state::AgentState,
    task_history::{TaskHistoryEvent, TaskHistoryQuery, TaskHistoryRow},
    tray::apply_tray_language,
};
use print_bridge_cli::{
    config_transfer::{ExportConfigOptions, ImportPreview},
    Command, CommandError, CommandResult, CommandService, DoctorReport, ProductKind,
};
use print_bridge_core::printing::{PaperInfo, PrinterInfo};
use std::{
    net::{Ipv4Addr, TcpListener},
    path::PathBuf,
    sync::Arc,
};
use tauri::State;
use tauri_plugin_autostart::ManagerExt;

/// 为桌面读取设置统一的截止时间，取消时释放查询进程，日志不包含配置或队列名。
async fn settings_read<T, E: std::fmt::Display>(
    stage: Option<&str>,
    query: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, CommandError> {
    use std::time::{Duration, Instant};
    use tauri_plugin_log::log;
    let start = Instant::now();
    if let Some(stage) = stage {
        log::info!("settings stage={stage} start");
    }
    let result = tokio::time::timeout(Duration::from_secs(15), query).await;
    let elapsed = start.elapsed().as_millis();
    let status = match &result {
        Ok(Ok(_)) => "ok",
        Ok(Err(_)) => "error",
        Err(_) => "timeout",
    };
    if let Some(stage) = stage {
        log::info!("settings stage={stage} end status={status} elapsed_ms={elapsed}");
    }
    let error = |message| CommandError::new(print_bridge_cli::CommandErrorKind::Runtime, message);
    result
        .map_err(|_| error("SETTINGS_TIMEOUT".to_string()))?
        .map_err(|e| error(e.to_string()))
}

/// 返回当前 Agent 配置给 Tauri 前端。
#[tauri::command]
pub async fn get_config(
    service: State<'_, Arc<CommandService>>,
) -> Result<AgentConfig, CommandError> {
    match settings_read(Some("config"), service.execute(Command::GetConfig)).await? {
        CommandResult::Config(config) => Ok(*config),
        _ => unreachable!("GetConfig returned an unexpected result"),
    }
}

#[derive(serde::Serialize)]
pub struct LocalNetwork {
    interface: String,
    ip: Ipv4Addr,
    cidr: String,
}

/// 只推荐完整落在私有地址范围内、且包含其他主机的 IPv4 网段。
fn private_subnet(addr: &if_addrs::Ifv4Addr) -> Option<ipnet::Ipv4Net> {
    // Windows 的 OnLinkPrefixLength 对应当前 IP，网卡前缀列表可能同时包含 /32。
    let net = if cfg!(windows) {
        ipnet::Ipv4Net::new(addr.ip, addr.prefixlen)
    } else {
        ipnet::Ipv4Net::with_netmask(addr.ip, addr.netmask)
    }
    .ok()?
    .trunc();
    (net.prefix_len() < 32 && net.network().is_private() && net.broadcast().is_private())
        .then_some(net)
}

/// 列出活动非点对点网卡上的局域网，供用户逐个确认。
#[tauri::command]
pub async fn get_local_networks() -> Result<Vec<LocalNetwork>, String> {
    let mut networks = Vec::new();
    for interface in if_addrs::get_if_addrs().map_err(|error| error.to_string())? {
        if !interface.is_oper_up() || interface.is_p2p() {
            continue;
        }
        let if_addrs::IfAddr::V4(addr) = interface.addr else {
            continue;
        };
        if let Some(net) = private_subnet(&addr) {
            networks.push(LocalNetwork {
                interface: interface.name,
                ip: addr.ip,
                cidr: net.to_string(),
            });
        }
    }
    networks.sort_by(|a, b| a.cidr.cmp(&b.cidr));
    networks.dedup_by(|a, b| a.cidr == b.cidr);
    Ok(networks)
}

/// 运行 Desktop 产品的只读本地环境检测。
#[tauri::command]
pub async fn run_doctor(
    service: State<'_, Arc<CommandService>>,
) -> Result<DoctorReport, CommandError> {
    run_doctor_with_service(service.inner().as_ref()).await
}

/// 通过共享命令服务运行 Desktop Doctor，便于绕过 Tauri State 测试。
async fn run_doctor_with_service(service: &CommandService) -> Result<DoctorReport, CommandError> {
    match service
        .execute(Command::Doctor {
            product: ProductKind::Desktop,
        })
        .await?
    {
        CommandResult::Doctor(report) => Ok(report),
        _ => unreachable!("Doctor returned an unexpected result"),
    }
}

/// 在后台线程收集打印诊断并写入用户指定的报告文件。
#[tauri::command]
pub async fn export_diagnostic_report(
    path: String,
    state: State<'_, AgentState>,
) -> Result<(), String> {
    let printing = state.printing.clone();
    tauri::async_runtime::spawn_blocking(move || {
        print_bridge_runtime::printing::diagnostics::export_report(
            std::path::Path::new(&path),
            printing.as_ref(),
        )
        .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| error.to_string())?
}

/// 返回当前运行的桌面应用是否为 debug 构建。
#[tauri::command]
pub fn is_debug_build() -> bool {
    cfg!(debug_assertions)
}

/// 返回当前平台的命令行工具安装状态。
#[tauri::command]
pub async fn get_cli_integration_status() -> Result<CliIntegrationStatus, CommandError> {
    run_cli_integration(cli_integration::status).await
}

/// 安装当前用户可管理的命令行工具入口。
#[tauri::command]
pub async fn install_cli_integration() -> Result<CliIntegrationStatus, CommandError> {
    run_cli_integration(cli_integration::install).await
}

/// 移除当前用户可管理的命令行工具入口。
#[tauri::command]
pub async fn uninstall_cli_integration() -> Result<CliIntegrationStatus, CommandError> {
    run_cli_integration(cli_integration::uninstall).await
}

async fn run_cli_integration(
    operation: fn() -> Result<CliIntegrationStatus, String>,
) -> Result<CliIntegrationStatus, CommandError> {
    tauri::async_runtime::spawn_blocking(operation)
        .await
        .map_err(|error| {
            CommandError::new(
                print_bridge_cli::CommandErrorKind::Runtime,
                error.to_string(),
            )
        })?
        .map_err(|error| CommandError::new(print_bridge_cli::CommandErrorKind::Runtime, error))
}

/// 仅为编辑中的配置生成设备 ID。
#[tauri::command]
pub fn generate_device_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

/// 应用应用层设置，并保存完整 Agent 配置。
#[tauri::command]
pub async fn save_config(
    app: tauri::AppHandle,
    config: AgentConfig,
    expected: AgentConfig,
    state: State<'_, AgentState>,
    service: State<'_, Arc<CommandService>>,
) -> Result<AgentConfig, CommandError> {
    let current = state.config.read().await.clone();
    let current_port = current.service.port;
    if config.service.port != current_port {
        check_service_port_available_for_host("0.0.0.0", config.service.port).map_err(
            |message| CommandError::new(print_bridge_cli::CommandErrorKind::InvalidInput, message),
        )?;
    }

    apply_autostart(&app, config.app.autostart).map_err(|message| {
        CommandError::new(print_bridge_cli::CommandErrorKind::Runtime, message)
    })?;

    let saved = match service
        .execute(Command::SaveConfigIfCurrent {
            config: Box::new(config),
            expected: Box::new(expected),
        })
        .await
    {
        Ok(CommandResult::Config(config)) => *config,
        Ok(_) => unreachable!("SaveConfig returned an unexpected result"),
        Err(error) => {
            if let Err(rollback_error) =
                apply_autostart(&app, state.config.read().await.app.autostart)
            {
                return Err(CommandError::new(
                    print_bridge_cli::CommandErrorKind::Runtime,
                    format!(
                        "{error}; failed to restore the previous autostart setting: {rollback_error}"
                    ),
                ));
            }
            return Err(error);
        }
    };

    if let Err(error) = apply_tray_language(&app, saved.app.language) {
        tauri_plugin_log::log::warn!("failed to sync tray language after save: {error}");
    }

    Ok(saved)
}

/// 导出当前配置到加密文件。
#[tauri::command]
pub async fn export_config_file(
    path: String,
    password: String,
    options: ExportConfigOptions,
    service: State<'_, Arc<CommandService>>,
) -> Result<(), CommandError> {
    service
        .execute(Command::ExportConfig {
            path: PathBuf::from(path),
            password,
            options,
        })
        .await?;
    Ok(())
}

/// 共用 WebSocket、远程接口的设备能力检查，支持未保存草稿。
#[tauri::command]
pub async fn inspect_profiles(
    state: State<'_, AgentState>,
    profiles: Vec<print_bridge_core::profiles::PrintProfile>,
    refresh: Option<bool>,
) -> Result<Vec<print_bridge_core::profiles::ProfileInfo>, String> {
    for p in &profiles {
        p.validate()?;
    }
    if refresh == Some(true) {
        state.refresh_profile_status();
    }
    print_bridge_runtime::profiles::inspect(&state, &profiles)
        .await
        .map_err(|e| format!("{e:?}"))
}

/// 仅打印指定草稿，不持久化。
#[tauri::command]
pub async fn print_profile_test(
    state: State<'_, AgentState>,
    profile: print_bridge_core::profiles::PrintProfile,
) -> Result<(), String> {
    crate::test_print::print_profile(&state, profile).await
}

/// 解密配置文件并返回导入前差异预览。
#[tauri::command]
pub async fn preview_config_import(
    replace_profile_bindings: Option<bool>,
    path: String,
    password: String,
    service: State<'_, Arc<CommandService>>,
) -> Result<ImportPreview, CommandError> {
    match service
        .execute(Command::PreviewConfigImport {
            replace_profile_bindings: replace_profile_bindings.unwrap_or_default(),
            path: PathBuf::from(path),
            password,
        })
        .await?
    {
        CommandResult::ImportPreview(preview) => Ok(preview),
        _ => unreachable!("PreviewConfigImport returned an unexpected result"),
    }
}

/// 解密并导入配置文件，要求文件哈希和预览时一致。
#[tauri::command]
pub async fn import_config_file(
    replace_profile_bindings: Option<bool>,
    path: String,
    password: String,
    expected_file_hash: String,
    service: State<'_, Arc<CommandService>>,
) -> Result<AgentConfig, CommandError> {
    match service
        .execute(Command::ImportConfig {
            replace_profile_bindings: replace_profile_bindings.unwrap_or_default(),
            path: PathBuf::from(path),
            password,
            expected_file_hash,
        })
        .await?
    {
        CommandResult::Config(config) => Ok(*config),
        _ => unreachable!("ImportConfig returned an unexpected result"),
    }
}

/// Read only the current worker's redacted diagnostics.
#[tauri::command]
pub async fn heartbeat_status(
    service: State<'_, Arc<CommandService>>,
) -> Result<print_bridge_cli::HeartbeatStatus, CommandError> {
    match service.execute(Command::HeartbeatStatus).await? {
        CommandResult::Heartbeat(status) => Ok(status),
        _ => unreachable!("unexpected heartbeat status"),
    }
}

/// Retry a paused worker with its saved configuration.
#[tauri::command]
pub async fn retry_heartbeat(service: State<'_, Arc<CommandService>>) -> Result<(), CommandError> {
    service.execute(Command::RetryHeartbeat).await?;
    Ok(())
}

/// Validate an unsaved draft using only a test POST.
#[tauri::command]
pub async fn test_heartbeat(
    config: AgentConfig,
    service: State<'_, Arc<CommandService>>,
) -> Result<(), CommandError> {
    service.execute(Command::TestHeartbeat { config }).await?;
    Ok(())
}

/// 使用远程配置执行 GET/POST 连接测试。
#[tauri::command]
pub async fn test_remote_connection(
    config: AgentConfig,
    service: State<'_, Arc<CommandService>>,
) -> Result<(), CommandError> {
    service
        .execute(Command::TestRemoteConnection { config })
        .await?;
    Ok(())
}

/// 通过 AgentState 保存配置，便于测试绕过 Tauri app handle。
#[cfg(test)]
pub(crate) async fn save_config_for_state(
    config: AgentConfig,
    state: &AgentState,
) -> Result<AgentConfig, String> {
    state
        .save_config(config)
        .await
        .map_err(|error| error.to_string())
}

/// 通过 Tauri 自启动插件启用或禁用系统开机自启。
fn apply_autostart(app: &tauri::AppHandle, enabled: bool) -> Result<(), String> {
    let autolaunch = app.autolaunch();
    let is_enabled = autolaunch.is_enabled().map_err(|error| error.to_string())?;
    if enabled == is_enabled {
        return Ok(());
    }
    if enabled {
        autolaunch.enable()
    } else {
        autolaunch.disable()
    }
    .map_err(|error| error.to_string())
}

fn check_service_port_available_for_host(host: &str, port: u16) -> Result<(), String> {
    if !(MIN_SERVICE_PORT..=MAX_SERVICE_PORT).contains(&port) {
        return Err(format!(
            "本地端口必须在 {MIN_SERVICE_PORT} 到 {MAX_SERVICE_PORT} 之间"
        ));
    }

    TcpListener::bind((host, port))
        .map(drop)
        .map_err(|_| format!("本地端口 {port} 已被占用，请换一个端口"))
}

/// 返回最近任务日志给 Tauri 前端。
#[tauri::command]
pub async fn get_logs(
    service: State<'_, Arc<CommandService>>,
) -> Result<Vec<TaskLogEntry>, CommandError> {
    match service.execute(Command::GetLogs).await? {
        CommandResult::Logs(logs) => Ok(logs),
        _ => unreachable!("GetLogs returned an unexpected result"),
    }
}

/// 返回本地任务历史摘要给 Tauri 前端。
#[tauri::command]
pub async fn get_task_history(
    state: State<'_, AgentState>,
    query: TaskHistoryQuery,
    limit: u32,
    startup: Option<bool>,
) -> Result<Vec<TaskHistoryRow>, String> {
    let state = state.inner().clone();
    // 仅记录首次读取，避免日志页每五秒轮询刷屏。
    read_history(
        startup.unwrap_or(false).then_some("task_history"),
        move || get_task_history_for_state(&state, &query, limit),
    )
    .await
}

/// 在线程中执行 SQLite 查询，等待时间也计入截止时间。
async fn read_history<T: Send + 'static>(
    stage: Option<&str>,
    read: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    static HISTORY_READ: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    settings_read(stage, async move {
        let permit = HISTORY_READ.acquire().await.map_err(|e| e.to_string())?;
        tauri::async_runtime::spawn_blocking(move || {
            // 请求超时不会停止已开始的 SQLite 调用，许可必须由实际读取线程持有。
            let _permit = permit;
            read()
        })
        .await
        .map_err(|error| error.to_string())?
    })
    .await
    .map_err(|error| error.message)
}

/// 返回指定任务的历史状态事件给 Tauri 前端。
#[tauri::command]
pub async fn get_task_history_events(
    attempt_id: Option<String>,
    job_id: String,
    state: State<'_, AgentState>,
) -> Result<Vec<TaskHistoryEvent>, String> {
    let state = state.inner().clone();
    read_history(None, move || {
        get_task_history_events_for_state(&job_id, attempt_id.as_deref(), &state)
    })
    .await
}

/// 清空本地任务日志和任务历史。
#[tauri::command]
pub async fn clear_task_history(
    service: State<'_, Arc<CommandService>>,
) -> Result<(), CommandError> {
    service.execute(Command::ClearTaskHistory).await?;
    Ok(())
}

/// 按游标读取一页任务，或只刷新当前可见的记录。
fn get_task_history_for_state(
    state: &AgentState,
    query: &TaskHistoryQuery,
    limit: u32,
) -> Result<Vec<TaskHistoryRow>, String> {
    let Some(store) = &state.task_history else {
        return Ok(Vec::new());
    };
    store
        .query_jobs(query, limit)
        .map_err(|error| error.to_string())
}

/// 桌面端按所选历史行读取，不能用同号的新任务替代旧记录。
pub(crate) fn get_task_history_events_for_state(
    job_id: &str,
    attempt_id: Option<&str>,
    state: &AgentState,
) -> Result<Vec<TaskHistoryEvent>, String> {
    let Some(store) = &state.task_history else {
        return Ok(Vec::new());
    };
    store
        .events_for_attempt(job_id, attempt_id)
        .map_err(|error| error.to_string())
}

/// 通过 AgentState 清空任务历史，便于测试绕过 Tauri State。
#[cfg(test)]
pub(crate) async fn clear_task_history_for_state(state: &AgentState) -> Result<(), String> {
    state.logs.lock().await.clear();

    let Some(store) = &state.task_history else {
        return Ok(());
    };
    store.clear().map_err(|error| error.to_string())
}

/// 使用当前表单设置提交标准测试页或连续定位页。
#[tauri::command]
pub async fn print_test(
    config: AgentConfig,
    continuous: bool,
    service: State<'_, Arc<CommandService>>,
) -> Result<(), CommandError> {
    service
        .execute(Command::test_print(config, continuous))
        .await?;
    Ok(())
}

/// 返回系统打印机列表。
#[tauri::command]
pub async fn list_printers(state: State<'_, AgentState>) -> Result<Vec<PrinterInfo>, CommandError> {
    settings_read(Some("printers"), state.printing.settings_printers()).await
}

/// 返回指定打印机支持的纸张。
#[tauri::command]
pub async fn list_papers(
    printer_name: String,
    state: State<'_, AgentState>,
) -> Result<Vec<PaperInfo>, CommandError> {
    read_papers(
        &printer_name,
        state.printing.settings_papers(printer_name.clone()),
    )
    .await
}

/// 纸张读取可能在子进程返回任何数据之前超时。
async fn read_papers(
    printer_name: &str,
    query: crate::printing::QueueQuery<crate::printing::PrintResult<Vec<PaperInfo>>>,
) -> Result<Vec<PaperInfo>, CommandError> {
    use crate::printing::diagnostics::record_query;
    let operation = uuid::Uuid::now_v7().to_string();
    let start = tokio::time::Instant::now();
    record_query(&operation, printer_name, "query_started", 0);
    let result = settings_read(Some("papers"), query).await;
    let stage = match &result {
        Ok(_) => "query_completed",
        Err(error) if error.message == "SETTINGS_TIMEOUT" => "query_timeout",
        Err(_) => "query_failed",
    };
    record_query(&operation, printer_name, stage, start.elapsed().as_millis());
    result
}

#[cfg(test)]
mod tests {
    use super::{
        check_service_port_available_for_host, clear_task_history_for_state,
        get_task_history_events_for_state, get_task_history_for_state, run_doctor_with_service,
        save_config_for_state, MAX_SERVICE_PORT, MIN_SERVICE_PORT,
    };
    use crate::{
        config::AgentConfig,
        logs::TaskLogEntry,
        protocol::JobStatus,
        state::AgentState,
        task_history::{
            NewTaskHistoryEvent, TaskHistoryQuery, TaskHistorySource, TaskHistoryStatus,
            TaskHistoryStore,
        },
    };
    use async_trait::async_trait;
    use print_bridge_cli::{
        Command, CommandError, CommandExecutor, CommandResult, CommandService, DoctorCheck,
        DoctorReport, DoctorStatus, ProductKind,
    };
    use std::{
        fs,
        sync::{Arc, Mutex},
    };

    #[tokio::test(start_paused = true)]
    async fn settings_timeout_drops_the_query_and_allows_retry() {
        let (sender, mut receiver) = tokio::sync::oneshot::channel::<()>();
        let query = async move {
            let _sender = sender;
            std::future::pending::<Result<(), String>>().await
        };
        let error = super::settings_read(Some("printers"), query)
            .await
            .unwrap_err();
        assert_eq!(error.message, "SETTINGS_TIMEOUT");
        assert_eq!(
            receiver.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Closed)
        );
        assert_eq!(
            super::settings_read(Some("printers"), async { Ok::<_, String>(1) })
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn history_timeout_holds_the_slot_until_the_blocking_read_exits() {
        let (started, running) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let first = tokio::spawn(super::read_history(None, move || {
            started.send(()).unwrap();
            wait.recv().unwrap();
            Ok(())
        }));
        running.await.unwrap();
        tokio::time::pause();
        tokio::time::advance(std::time::Duration::from_secs(16)).await;
        assert_eq!(first.await.unwrap().unwrap_err(), "SETTINGS_TIMEOUT");
        let retry = tokio::spawn(super::read_history(None, || Ok(42)));
        tokio::task::yield_now().await;
        tokio::time::advance(std::time::Duration::from_secs(16)).await;
        assert_eq!(retry.await.unwrap().unwrap_err(), "SETTINGS_TIMEOUT");
        tokio::time::resume();
        release.send(()).unwrap();
        assert_eq!(super::read_history(None, || Ok(42)).await.unwrap(), 42);
    }

    #[tokio::test(start_paused = true)]
    async fn paper_diagnostics_survive_an_unresponsive_or_failed_worker() {
        let printer = uuid::Uuid::now_v7().to_string();
        let timeout = super::read_papers(&printer, Box::pin(std::future::pending()))
            .await
            .unwrap_err();
        assert_eq!(timeout.message, "SETTINGS_TIMEOUT");
        let failed = Box::pin(async { Err(crate::printing::PrintError::UnsupportedPlatform) });
        super::read_papers(&printer, failed).await.unwrap_err();
        let events: Vec<_> = crate::printing::diagnostics::snapshot()
            .into_iter()
            .filter(|event| event["printer"] == printer)
            .collect();
        let stages: Vec<_> = events
            .iter()
            .map(|e| e["stage"].as_str().unwrap())
            .collect();
        assert_eq!(
            stages,
            [
                "query_started",
                "query_timeout",
                "query_started",
                "query_failed"
            ]
        );
        assert_eq!(events[0]["operation"], events[1]["operation"]);
        assert_eq!(events[2]["operation"], events[3]["operation"]);
        assert_ne!(events[0]["operation"], events[2]["operation"]);
        assert!(events[1]["details"]["elapsed_ms"].as_u64().unwrap() >= 15000);
    }

    struct RecordingDoctorExecutor {
        calls: Arc<Mutex<Vec<Command>>>,
        report: DoctorReport,
    }

    #[async_trait]
    impl CommandExecutor for RecordingDoctorExecutor {
        async fn execute(&self, command: Command) -> Result<CommandResult, CommandError> {
            self.calls.lock().unwrap().push(command);
            Ok(CommandResult::Doctor(self.report.clone()))
        }
    }

    #[test]
    fn private_subnet_uses_the_interface_mask_and_rejects_unsafe_ranges() {
        let subnet = |ip: &str, mask: &str, prefixlen| {
            super::private_subnet(&if_addrs::Ifv4Addr {
                ip: ip.parse().unwrap(),
                netmask: mask.parse().unwrap(),
                prefixlen,
                broadcast: None,
            })
            .map(|net| net.to_string())
        };
        assert_eq!(
            subnet("192.168.1.100", "255.255.255.0", 24).as_deref(),
            Some("192.168.1.0/24")
        );
        assert_eq!(
            subnet("172.16.19.42", "255.255.252.0", 22).as_deref(),
            Some("172.16.16.0/22")
        );
        for ip in ["127.0.0.1", "169.254.1.1", "203.0.113.1"] {
            assert_eq!(subnet(ip, "255.255.255.0", 24), None);
        }
        for (mask, prefix) in [("0.0.0.0", 0), ("255.0.0.0", 8), ("255.255.255.255", 32)] {
            assert_eq!(subnet("192.168.1.100", mask, prefix), None);
        }
        if cfg!(windows) {
            assert_eq!(
                subnet("10.0.0.42", "255.255.255.255", 24).as_deref(),
                Some("10.0.0.0/24")
            );
        } else {
            assert_eq!(subnet("192.168.1.100", "255.0.255.0", 16), None);
        }
    }

    #[tokio::test]
    async fn desktop_doctor_uses_the_shared_desktop_command() {
        let report = DoctorReport::new(vec![DoctorCheck {
            code: "service.port".to_string(),
            status: DoctorStatus::Pass,
            message: "Service port is active.".to_string(),
            suggestion: None,
        }]);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let executor: Arc<dyn CommandExecutor> = Arc::new(RecordingDoctorExecutor {
            calls: calls.clone(),
            report: report.clone(),
        });
        let service = CommandService::new(Some(executor.clone()), executor);

        let actual = run_doctor_with_service(&service).await.unwrap();

        assert_eq!(actual, report);
        assert_eq!(
            *calls.lock().unwrap(),
            vec![Command::Doctor {
                product: ProductKind::Desktop,
            }]
        );
    }

    #[test]
    fn desktop_generates_uuid_v7() {
        assert_eq!(
            uuid::Uuid::parse_str(&super::generate_device_id())
                .unwrap()
                .get_version_num(),
            7
        );
    }

    #[tokio::test]
    async fn save_config_persists_to_state_config_path() {
        let path = std::env::temp_dir().join(format!(
            "print-bridge-command-save-config-{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let state = AgentState::with_config_path(AgentConfig::default(), path.clone());
        let mut config = AgentConfig::default();
        config.service.port = 19090;

        save_config_for_state(config.clone(), &state).await.unwrap();

        let loaded = AgentConfig::load(&path).unwrap();
        assert_eq!(loaded, config);

        let _ = fs::remove_file(&path);
    }

    #[tokio::test]
    async fn save_config_for_state_normalizes_service_host_before_persisting() {
        let path = std::env::temp_dir().join(format!(
            "print-bridge-command-save-config-normalized-{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let state = AgentState::with_config_path(AgentConfig::default(), path.clone());
        let mut config = AgentConfig::default();
        config.service.host = "0.0.0.0".to_string();
        config.service.port = 19091;

        let saved = save_config_for_state(config, &state).await.unwrap();

        assert_eq!(saved.service.host, "127.0.0.1");
        assert_eq!(state.config.read().await.service.host, "127.0.0.1");
        let loaded = AgentConfig::load(&path).unwrap();
        assert_eq!(loaded.service.host, "127.0.0.1");
        assert_eq!(loaded.service.port, 19091);

        let _ = fs::remove_file(&path);
    }

    #[tokio::test]
    async fn save_config_for_state_rejects_invalid_allowed_origins() {
        let path = std::env::temp_dir().join(format!(
            "print-bridge-command-save-config-invalid-origin-{}.json",
            std::process::id()
        ));
        let _ = fs::remove_file(&path);
        let state = AgentState::with_config_path(AgentConfig::default(), path.clone());
        let mut config = AgentConfig::default();
        config.security.allowed_origins = vec!["not-a-url".to_string()];

        let error = save_config_for_state(config, &state).await.unwrap_err();

        assert_eq!(error, "invalid origin");
        assert!(!path.exists());

        let _ = fs::remove_file(&path);
    }

    #[test]
    fn check_service_port_available_rejects_occupied_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let error = check_service_port_available_for_host("127.0.0.1", port).unwrap_err();

        assert_eq!(error, format!("本地端口 {port} 已被占用，请换一个端口"));
    }

    #[test]
    fn check_service_port_available_rejects_ports_below_minimum() {
        let error =
            check_service_port_available_for_host("127.0.0.1", MIN_SERVICE_PORT - 1).unwrap_err();

        assert_eq!(
            error,
            format!("本地端口必须在 {MIN_SERVICE_PORT} 到 {MAX_SERVICE_PORT} 之间")
        );
    }

    #[tokio::test]
    async fn task_history_commands_return_empty_without_store() {
        let state = AgentState::new(AgentConfig::default());

        assert!(
            get_task_history_for_state(&state, &TaskHistoryQuery::Latest, 31)
                .unwrap()
                .is_empty()
        );
        assert!(get_task_history_events_for_state("job-1", None, &state)
            .unwrap()
            .is_empty());
        clear_task_history_for_state(&state).await.unwrap();
    }

    #[tokio::test]
    async fn task_history_commands_read_events_and_clear_store() {
        let store = TaskHistoryStore::open_in_memory().unwrap();
        store
            .record_event(&NewTaskHistoryEvent {
                job_id: "job-1",
                request_id: Some("request-1"),
                batch_id: None,
                source: TaskHistorySource::Test,
                status: TaskHistoryStatus::Queued,
                message: Some("queued"),
                printer_name: Some("Office Printer"),
                paper_name: Some("A4"),
                copies: Some(1),
                occurred_at: "2026-07-06T10:00:00Z",
            })
            .unwrap();
        let state = AgentState::new(AgentConfig::default()).with_task_history_store(store);

        assert!(
            get_task_history_for_state(&state, &TaskHistoryQuery::Latest, 0)
                .unwrap()
                .is_empty()
        );
        let jobs = get_task_history_for_state(&state, &TaskHistoryQuery::Latest, 31).unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].job.job_id, "job-1");
        assert_eq!(jobs[0].job.source, TaskHistorySource::Test);

        let events = get_task_history_events_for_state("job-1", None, &state).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].status, TaskHistoryStatus::Queued);

        clear_task_history_for_state(&state).await.unwrap();
        assert!(
            get_task_history_for_state(&state, &TaskHistoryQuery::Latest, 31)
                .unwrap()
                .is_empty()
        );
        assert!(get_task_history_events_for_state("job-1", None, &state)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn clear_task_history_for_state_clears_recent_logs() {
        let state = AgentState::new(AgentConfig::default());
        state.logs.lock().await.push(TaskLogEntry {
            timestamp: "2026-07-06T10:00:00Z".to_string(),
            request_id: Some("request-1".to_string()),
            batch_id: None,
            job_id: Some("job-1".to_string()),
            origin: Some("http://localhost:5173".to_string()),
            status: JobStatus::Queued,
            error_code: None,
            message: "queued".to_string(),
        });

        clear_task_history_for_state(&state).await.unwrap();

        assert!(state.logs.lock().await.recent().is_empty());
    }
}

/// Local desktop-only printer status and binding controls.
#[tauri::command]
pub async fn printer_status(
    state: State<'_, AgentState>,
    printer_name: String,
    action: print_bridge_core::tracking::DeviceAction,
) -> Result<print_bridge_core::tracking::DeviceReport, String> {
    print_bridge_runtime::devices::manage(&state, printer_name, action).await
}
/// Read the selected attempt's history without mixing repeated business identifiers.
#[tauri::command]
pub fn tracking_events(
    state: State<'_, AgentState>,
    attempt_id: String,
) -> Result<Vec<print_bridge_core::tracking::JobEvent>, String> {
    state
        .task_history
        .as_ref()
        .ok_or("history unavailable")?
        .observations(&attempt_id)
        .map_err(|e| e.to_string())
}
