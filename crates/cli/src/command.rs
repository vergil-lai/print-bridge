use std::path::PathBuf;

use print_bridge_core::config::AgentConfig;
use serde::{Deserialize, Serialize};

use crate::{config_transfer::ExportConfigOptions, CommandPolicy, ProductKind};

/// 可由 CLI、桌面 IPC 或本地 Agent IPC 执行的功能命令。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", content = "payload", rename_all = "snake_case")]
pub enum Command {
    GetConfig,
    SaveConfigIfCurrent {
        config: Box<AgentConfig>,
        expected: Box<AgentConfig>,
    },
    ListPrinters,
    Device {
        printer_name: String,
        action: print_bridge_core::tracking::DeviceAction,
    },
    TrackingEvents {
        attempt_id: String,
    },
    ListPapers {
        printer_name: String,
    },
    GetLogs,
    GetTaskHistory,
    GetTaskHistoryEvents {
        #[serde(default)]
        attempt_id: Option<String>,
        job_id: String,
    },
    ClearTaskHistory,
    ExportConfig {
        path: PathBuf,
        password: String,
        options: ExportConfigOptions,
    },
    PreviewConfigImport {
        #[serde(default)]
        replace_profile_bindings: bool,
        path: PathBuf,
        password: String,
    },
    ImportConfig {
        #[serde(default)]
        replace_profile_bindings: bool,
        path: PathBuf,
        password: String,
        expected_file_hash: String,
    },
    HeartbeatStatus,
    RetryHeartbeat,
    TestHeartbeat {
        config: AgentConfig,
    },
    TestRemoteConnection {
        config: AgentConfig,
    },
    TestPrint {
        config: AgentConfig,
    },
    TestPrintAlignment {
        config: AgentConfig,
    },
    ValidateConfig {
        path: Option<PathBuf>,
    },
    Doctor {
        product: ProductKind,
    },
    Status,
}

impl Command {
    /// 独立的定位命令防止旧 Agent 忽略新增字段后误打一页。
    pub fn test_print(config: AgentConfig, continuous: bool) -> Self {
        if continuous {
            Self::TestPrintAlignment { config }
        } else {
            Self::TestPrint { config }
        }
    }

    /// 返回命令对运行中 Agent 的依赖策略。
    pub fn policy(&self) -> CommandPolicy {
        match self {
            Self::Device { .. }
            | Self::TrackingEvents { .. }
            | Self::GetLogs
            | Self::RetryHeartbeat
            | Self::HeartbeatStatus
            | Self::TestHeartbeat { .. }
            | Self::TestRemoteConnection { .. }
            | Self::TestPrint { .. }
            | Self::TestPrintAlignment { .. }
            | Self::Status => CommandPolicy::OnlineOnly,
            Self::GetConfig
            | Self::SaveConfigIfCurrent { .. }
            | Self::ListPrinters
            | Self::ListPapers { .. }
            | Self::GetTaskHistory
            | Self::GetTaskHistoryEvents { .. }
            | Self::ClearTaskHistory
            | Self::ExportConfig { .. }
            | Self::PreviewConfigImport { .. }
            | Self::ImportConfig { .. }
            | Self::Doctor { .. } => CommandPolicy::OnlinePreferred,
            Self::ValidateConfig { .. } => CommandPolicy::OfflineAllowed,
        }
    }
}
