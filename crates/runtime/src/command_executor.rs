use std::net::SocketAddr;

use async_trait::async_trait;
use print_bridge_cli::{
    config_transfer::{
        build_transfer_payload, decrypt_payload, encrypt_payload, plan_import,
        read_encrypted_file_with_hash, sha256_hex, write_encrypted_file, ConfigTransferPayload,
    },
    AgentStatus, Command, CommandError, CommandErrorKind, CommandExecutor, CommandResult,
};

use crate::{
    config::AgentConfig, remote_client::RemoteClient, state::AgentState,
    test_print::print_calibration_page_with_config,
};

/// 方案预览同时绑定本地列表和重绑选择。无方案的旧文件仍使用原文件摘要。
fn import_token(
    file_hash: String,
    current: &AgentConfig,
    payload: &ConfigTransferPayload,
    replace: bool,
) -> String {
    if payload.config.profiles.is_empty() {
        return file_hash;
    }
    let bindings =
        serde_json::to_vec(&(&current.printing.profiles, replace)).expect("validated profiles");
    format!("{file_hash}:{}", sha256_hex(&bindings))
}

/// 使用运行中 AgentState 执行共享功能命令。
pub struct RuntimeCommandExecutor {
    state: AgentState,
    listen_addr: SocketAddr,
}

impl RuntimeCommandExecutor {
    /// 创建运行时命令执行器。
    pub fn new(state: AgentState, listen_addr: SocketAddr) -> Self {
        Self { state, listen_addr }
    }

    /// Distinguish concurrent changes from invalid input and storage failures.
    fn save_error(error: std::io::Error) -> CommandError {
        let kind = match error.kind() {
            std::io::ErrorKind::WouldBlock => CommandErrorKind::Conflict,
            std::io::ErrorKind::InvalidInput => CommandErrorKind::InvalidInput,
            _ => CommandErrorKind::Runtime,
        };
        CommandError::new(kind, error.to_string())
    }

    fn runtime_error(error: impl ToString) -> CommandError {
        CommandError::new(CommandErrorKind::Runtime, error.to_string())
    }
}

#[async_trait]
impl CommandExecutor for RuntimeCommandExecutor {
    async fn execute(&self, command: Command) -> Result<CommandResult, CommandError> {
        match command {
            Command::GetConfig => Ok(CommandResult::Config(Box::new(
                self.state.config.read().await.clone(),
            ))),
            Command::SaveConfigIfCurrent { config, expected } => self
                .state
                .save_config_if_current(*config, Some(&expected))
                .await
                .map(|config| CommandResult::Config(Box::new(config)))
                .map_err(Self::save_error),
            Command::Device {
                printer_name,
                action,
            } => crate::devices::manage(&self.state, printer_name, action)
                .await
                .map(|v| CommandResult::Device(Box::new(v)))
                .map_err(Self::runtime_error),
            Command::TrackingEvents { attempt_id } => self
                .state
                .task_history
                .as_ref()
                .ok_or_else(|| Self::runtime_error("history unavailable"))?
                .observations(&attempt_id)
                .map(CommandResult::TrackingEvents)
                .map_err(Self::runtime_error),
            Command::ListPrinters => self
                .state
                .printing
                .list_printers()
                .map(CommandResult::Printers)
                .map_err(Self::runtime_error),
            Command::ListPapers { printer_name } => self
                .state
                .printing
                .list_papers(&printer_name)
                .map(CommandResult::Papers)
                .map_err(Self::runtime_error),
            Command::GetLogs => Ok(CommandResult::Logs(self.state.logs.lock().await.recent())),
            Command::GetTaskHistory => {
                let jobs = self
                    .state
                    .task_history
                    .as_ref()
                    .map(|store| store.recent_jobs(500))
                    .transpose()
                    .map_err(Self::runtime_error)?
                    .unwrap_or_default();
                Ok(CommandResult::TaskHistory(jobs))
            }
            Command::GetTaskHistoryEvents { job_id, attempt_id } => {
                let events = self
                    .state
                    .task_history
                    .as_ref()
                    .map(|store| match attempt_id.as_deref() {
                        Some(id) => store.events_for_attempt(&job_id, Some(id)),
                        None => store.events_for_job(&job_id),
                    })
                    .transpose()
                    .map_err(Self::runtime_error)?
                    .unwrap_or_default();
                Ok(CommandResult::TaskHistoryEvents(events))
            }
            Command::ClearTaskHistory => {
                self.state.logs.lock().await.clear();
                if let Some(store) = &self.state.task_history {
                    store.clear().map_err(Self::runtime_error)?;
                }
                Ok(CommandResult::Empty)
            }
            Command::ExportConfig {
                path,
                password,
                options,
            } => {
                let current = self.state.config.read().await.clone();
                let payload = build_transfer_payload(&current, &options);
                let encrypted =
                    encrypt_payload(&payload, &password).map_err(Self::runtime_error)?;
                write_encrypted_file(&path, &encrypted).map_err(Self::runtime_error)?;
                Ok(CommandResult::Empty)
            }
            Command::PreviewConfigImport {
                path,
                password,
                replace_profile_bindings,
            } => {
                let current = self.state.config.read().await.clone();
                let (encrypted, file_hash) =
                    read_encrypted_file_with_hash(&path).map_err(Self::runtime_error)?;
                let payload =
                    decrypt_payload(&encrypted, &password).map_err(Self::runtime_error)?;
                let (next, mut preview) = plan_import(&current, &payload, replace_profile_bindings)
                    .map_err(Self::runtime_error)?;
                let candidates: Vec<_> = preview
                    .profiles
                    .iter()
                    .filter(|i| i.action != "skip")
                    .filter_map(|i| {
                        next.printing
                            .profiles
                            .iter()
                            .find(|p| p.id.eq_ignore_ascii_case(&i.id))
                            .cloned()
                    })
                    .collect();
                let checks = crate::profiles::inspect(&self.state, &candidates).await;
                for item in preview.profiles.iter_mut().filter(|i| i.action != "skip") {
                    let error = match &checks {
                        Ok(infos) => infos
                            .iter()
                            .find(|info| info.id == item.id)
                            .and_then(|info| info.error_code),
                        Err(code) => Some(*code),
                    };
                    item.error =
                        error.map(|c| serde_json::json!(c).as_str().unwrap_or_default().into());
                }
                preview.file_hash =
                    import_token(file_hash, &current, &payload, replace_profile_bindings);
                Ok(CommandResult::ImportPreview(preview))
            }
            Command::ImportConfig {
                path,
                password,
                replace_profile_bindings,
                expected_file_hash,
            } => {
                let current = self.state.config.read().await.clone();
                let (encrypted, file_hash) =
                    read_encrypted_file_with_hash(&path).map_err(Self::runtime_error)?;
                if expected_file_hash.split(':').next() != Some(file_hash.as_str()) {
                    return Err(CommandError::new(
                        CommandErrorKind::Conflict,
                        "配置文件已变化，请重新预览后导入",
                    ));
                }
                let payload =
                    decrypt_payload(&encrypted, &password).map_err(Self::runtime_error)?;
                if import_token(file_hash, &current, &payload, replace_profile_bindings)
                    != expected_file_hash
                {
                    return Err(CommandError::new(
                        CommandErrorKind::Conflict,
                        "本地打印方案或导入选项已变化，请重新预览后导入",
                    ));
                }
                let (merged, _) = plan_import(&current, &payload, replace_profile_bindings)
                    .map_err(Self::runtime_error)?;
                self.state
                    .save_config_if_current(merged, Some(&current))
                    .await
                    .map(|config| CommandResult::Config(Box::new(config)))
                    .map_err(Self::save_error)
            }
            Command::RetryHeartbeat => {
                if self.state.heartbeat.status.lock().unwrap().paused {
                    self.state.heartbeat.changed.send_replace(());
                }
                Ok(CommandResult::Empty)
            }
            Command::HeartbeatStatus => Ok(CommandResult::Heartbeat(
                self.state.heartbeat.status.lock().unwrap().clone(),
            )),
            Command::TestHeartbeat { config } => {
                crate::heartbeat::test(&self.state, config.remote)
                    .await
                    .map_err(Self::runtime_error)?;
                Ok(CommandResult::Empty)
            }
            Command::TestRemoteConnection { config } => {
                if config.remote.enabled {
                    RemoteClient::default()
                        .test_connection(&config.remote)
                        .await
                        .map_err(Self::runtime_error)?;
                    if self
                        .state
                        .config
                        .read()
                        .await
                        .remote
                        .same_task_settings(&config.remote)
                    {
                        self.state.remote_notify.send_replace(());
                    }
                }
                Ok(CommandResult::Empty)
            }
            Command::TestPrint { config } => {
                print_calibration_page_with_config(&self.state, config, false)
                    .await
                    .map_err(Self::runtime_error)?;
                Ok(CommandResult::Empty)
            }
            Command::TestPrintAlignment { config } => {
                print_calibration_page_with_config(&self.state, config, true)
                    .await
                    .map_err(Self::runtime_error)?;
                Ok(CommandResult::Empty)
            }
            Command::ValidateConfig { path } => {
                let path = path
                    .or_else(|| self.state.config_path.clone())
                    .ok_or_else(|| {
                        CommandError::new(CommandErrorKind::InvalidInput, "config path is required")
                    })?;
                AgentConfig::load(&path)
                    .map_err(Self::runtime_error)?
                    .remote
                    .validate_heartbeat()
                    .map_err(Self::runtime_error)?;
                Ok(CommandResult::Empty)
            }
            Command::Doctor { product } => Ok(CommandResult::Doctor(
                crate::doctor::run_doctor(&self.state, self.listen_addr, product).await,
            )),
            Command::Status => Ok(CommandResult::Status(AgentStatus {
                running: true,
                listen_addr: Some(self.listen_addr),
            })),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn profile_import_rejects_changed_preview_and_binding_choice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        let mut config = AgentConfig::default();
        config.printing.profiles = serde_json::from_value(serde_json::json!([
            {"id":"label","name":"标签","printer_name":"Old","paper":{"width_mm":60,"height_mm":40}}
        ]))
        .unwrap();
        let state = AgentState::new(config);
        let executor =
            RuntimeCommandExecutor::new(state.clone(), "127.0.0.1:17890".parse().unwrap());
        executor
            .execute(Command::ExportConfig {
                path: path.clone(),
                password: "pass".into(),
                options: print_bridge_cli::config_transfer::ExportConfigOptions::all(),
            })
            .await
            .unwrap();
        let preview = executor
            .execute(Command::PreviewConfigImport {
                path: path.clone(),
                password: "pass".into(),
                replace_profile_bindings: true,
            })
            .await
            .unwrap();
        let CommandResult::ImportPreview(preview) = preview else {
            panic!()
        };
        let confirm = |replace| Command::ImportConfig {
            path: path.clone(),
            password: "pass".into(),
            replace_profile_bindings: replace,
            expected_file_hash: preview.file_hash.clone(),
        };
        assert_eq!(
            executor.execute(confirm(false)).await.unwrap_err().kind,
            CommandErrorKind::Conflict
        );
        executor.execute(confirm(true)).await.unwrap();
        state.config.write().await.printing.profiles[0].printer_name = "New".into();
        assert_eq!(
            executor.execute(confirm(true)).await.unwrap_err().kind,
            CommandErrorKind::Conflict
        );
        assert_eq!(
            state.config.read().await.printing.profiles[0].printer_name,
            "New"
        );
    }
}
