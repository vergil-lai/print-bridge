import { invoke } from '@tauri-apps/api/core';
import type {
  AgentConfig,
  DeviceAction,
  DeviceReport,
  JobEvent,
  CliIntegrationStatus,
  DoctorReport,
  ExportConfigOptions,
  ImportPreview,
  PaperInfo,
  PrinterInfo,
  PrintProfile,
  ProfileInfo,
  TaskHistoryEvent,
  TaskHistoryJob,
  TaskHistoryQuery,
  TaskLogEntry,
} from '@/types';

export function heartbeatStatus() {
  return invoke<{ last_success_at: string | null; last_error: string | null; paused: boolean }>(
    'heartbeat_status',
  );
}
export function testHeartbeat(config: AgentConfig) {
  return invoke<void>('test_heartbeat', { config });
}
export function retryHeartbeat() {
  return invoke<void>('retry_heartbeat');
}

/** 通过 Tauri 读取已持久化的 Agent 配置。 */
export function getConfig(): Promise<AgentConfig> {
  return invoke<AgentConfig>('get_config');
}

/** 读取本机可供选择的局域网网段。 */
export function getLocalNetworks() {
  return invoke<{ interface: string; ip: string; cidr: string }[]>('get_local_networks');
}

/** 运行与 CLI 共用的 Desktop 只读环境检测。 */
export function runDoctor(): Promise<DoctorReport> {
  return invoke<DoctorReport>('run_doctor');
}

/** 导出近期打印诊断和当前打印机纸型探测结果。 */
export function exportDiagnosticReport(path: string): Promise<void> {
  return invoke<void>('export_diagnostic_report', { path });
}

/** 生成 UUIDv7，保留在编辑草稿中直到保存。 */
export function generateDeviceId(): Promise<string> {
  return invoke<string>('generate_device_id');
}

/** 通过 Tauri 保存 Agent 配置。 */
export function saveConfig(config: AgentConfig, expected: AgentConfig): Promise<AgentConfig> {
  return invoke<AgentConfig>('save_config', { config, expected });
}

/** 导出加密配置文件。 */
export function exportConfigFile(
  path: string,
  password: string,
  options: ExportConfigOptions,
): Promise<void> {
  return invoke<void>('export_config_file', { path, password, options });
}

/** 预览加密配置文件导入后的变更。 */
export function previewConfigImport(
  path: string,
  password: string,
  replaceProfileBindings = false,
): Promise<ImportPreview> {
  return invoke<ImportPreview>('preview_config_import', { path, password, replaceProfileBindings });
}

/** 导入加密配置文件并返回保存后的 Agent 配置。 */
export function importConfigFile(
  path: string,
  password: string,
  expectedFileHash: string,
  replaceProfileBindings = false,
): Promise<AgentConfig> {
  return invoke<AgentConfig>('import_config_file', {
    path,
    password,
    expectedFileHash,
    replaceProfileBindings,
  });
}

/** 使用当前远程任务配置执行连接测试。 */
export function testRemoteConnection(config: AgentConfig): Promise<void> {
  return invoke<void>('test_remote_connection', { config });
}

/** 读取当前桌面应用是否为 debug 构建。 */
export function isDebugBuild(): Promise<boolean> {
  return invoke<boolean>('is_debug_build');
}

export function getCliIntegrationStatus(): Promise<CliIntegrationStatus> {
  return invoke<CliIntegrationStatus>('get_cli_integration_status');
}

export function installCliIntegration(): Promise<CliIntegrationStatus> {
  return invoke<CliIntegrationStatus>('install_cli_integration');
}

export function uninstallCliIntegration(): Promise<CliIntegrationStatus> {
  return invoke<CliIntegrationStatus>('uninstall_cli_integration');
}

/** 读取本地 Agent 保留的最近任务日志。 */
export function getLogs(): Promise<TaskLogEntry[]> {
  return invoke<TaskLogEntry[]>('get_logs');
}

/** 读取最近任务历史。 */
export function getTaskHistory(
  query: TaskHistoryQuery,
  limit: number,
  startup = false,
): Promise<TaskHistoryJob[]> {
  return invoke<TaskHistoryJob[]>('get_task_history', { query, limit, startup });
}

/** 读取指定任务的历史事件。 */
export function getTaskHistoryEvents(
  jobId: string,
  attemptId?: string,
): Promise<TaskHistoryEvent[]> {
  return invoke<TaskHistoryEvent[]>('get_task_history_events', { jobId, attemptId });
}

/** 清空本地任务历史。 */
export function clearTaskHistory(): Promise<void> {
  return invoke<void>('clear_task_history');
}

/** 读取设置页所需的打印机队列和默认标记。 */
export function fetchPrinters(): Promise<PrinterInfo[]> {
  return invoke<PrinterInfo[]>('list_printers');
}

/** 通过共享命令服务读取指定打印机的纸张尺寸。 */
export function fetchPapers(printerName: string): Promise<PaperInfo[]> {
  return invoke<PaperInfo[]>('list_papers', { printerName });
}

/** 使用当前表单设置提交标准测试页或连续定位页。 */
export function inspectProfiles(profiles: PrintProfile[], refresh = false): Promise<ProfileInfo[]> {
  return invoke('inspect_profiles', { profiles, refresh });
}

export function printProfileTest(profile: PrintProfile): Promise<void> {
  return invoke('print_profile_test', { profile });
}

export function printTestPage(config: AgentConfig, continuous: boolean): Promise<void> {
  return invoke<void>('print_test', { config, continuous });
}

export function printerStatus(printerName: string, action: DeviceAction) {
  return invoke<DeviceReport>('printer_status', { printerName, action });
}
export function trackingEvents(attemptId: string) {
  return invoke<JobEvent[]>('tracking_events', { attemptId });
}
