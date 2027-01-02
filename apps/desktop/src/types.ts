/** Agent 配置中保存的实际纸张尺寸。 */
export interface EffectivePaper {
  width_mm: number;
  height_mm: number;
}

export type CliIntegrationStatusKind =
  | 'not_installed'
  | 'installed'
  | 'installed_system'
  | 'stale'
  | 'conflict'
  | 'unavailable'
  | 'unsupported';

export interface CliIntegrationStatus {
  kind: CliIntegrationStatusKind;
  command_path: string | null;
  path_ready: boolean;
}

export type DoctorStatus = 'PASS' | 'WARN' | 'FAIL';

export interface DoctorCheck {
  code: string;
  status: DoctorStatus;
  message: string;
  suggestion?: string;
}

export interface DoctorSummary {
  pass: number;
  warn: number;
  fail: number;
}

export interface DoctorReport {
  checks: DoctorCheck[];
  summary: DoctorSummary;
}

/** Tauri UI 和本地 Agent 共享的完整配置。 */
export interface AgentConfig {
  service: {
    host: string;
    port: number;
  };
  security: {
    allowed_origins: string[];
    allowed_ips: string[];
  };
  printing: {
    profiles?: PrintProfile[];
    default_printer: string | null;
    default_paper: EffectivePaper | null;
    default_copies: number;
    track_jobs?: boolean;
    report_job_status?: boolean;
    bitmap_printers?: string[];
  };
  limits: {
    max_file_size_mb: number;
    max_batch_jobs: number;
    max_copies: number;
    download_timeout_seconds: number;
  };
  app: {
    autostart: boolean;
    language: 'zh-CN' | 'en';
  };
  remote: {
    heartbeat: {
      enabled: boolean;
      endpoint_url: string | null;
      bearer_token: string | null;
      interval_seconds: number;
      include_printers: boolean;
      include_virtual_printers: boolean;
    };
    enabled: boolean;
    endpoint_url: string | null;
    bearer_token: string | null;
    device_id: string | null;
    device_name: string | null;
    poll_interval_seconds: number;
    max_report_retries: number;
    history_retention_days: number;
  };
}

/** 本地服务返回的打印机摘要。 */
export interface PrintProfile {
  id: string;
  name: string;
  printer_name: string;
  paper: EffectivePaper;
  orientation: 'auto' | 'portrait' | 'landscape';
  scale: 'actual' | 'fit' | 'shrink';
  duplex: 'default' | 'simplex' | 'long-edge' | 'short-edge';
  color_mode: 'default' | 'monochrome' | 'color';
  compatibility: 'default' | 'hdc' | 'bitmap';
}

export interface ProfileInfo {
  id: string;
  name: string;
  available: boolean;
  error_code?: string;
}

export interface PrinterInfo {
  name: string;
  is_default: boolean;
  dpi: number | null;
  port: string | null;
  is_local: boolean | null;
  is_network: boolean | null;
  is_virtual: boolean | null;
}

/** 本地服务返回的纸张尺寸摘要。 */
export interface PaperInfo {
  id: string;
  name: string;
  width_mm: number;
  height_mm: number;
}

/** 桌面 UI 展示的最近任务日志记录。 */
export interface TaskLogEntry {
  timestamp: string;
  request_id: string | null;
  batch_id: string | null;
  job_id: string | null;
  origin: string | null;
  status: string;
  message: string;
}

export type TaskHistoryStatus =
  | 'queued'
  | 'downloading'
  | 'printing'
  | 'submitted'
  | 'completed'
  | 'failed'
  | 'unknown'
  | 'cancelled';

export type TaskHistorySource = 'web_socket' | 'remote' | 'test';

export type TaskCursor = Pick<TaskHistoryJob, 'updated_at' | 'job_id' | 'row_key'>;
export type TaskHistoryQuery = 'latest' | { before: TaskCursor } | { rows: string[] };

export interface TaskHistoryJob {
  profile?: Pick<PrintProfile, 'id' | 'name' | 'printer_name'> & Partial<PrintProfile>;
  row_key: string;
  tracking?: JobEvent | null;
  job_id: string;
  request_id: string | null;
  batch_id: string | null;
  source: TaskHistorySource;
  current_status: TaskHistoryStatus;
  current_message: string | null;
  printer_name: string | null;
  paper_name: string | null;
  copies: number | null;
  created_at: string;
  updated_at: string;
  finished_at: string | null;
}

export interface TaskHistoryEvent {
  id: number;
  job_id: string;
  status: TaskHistoryStatus;
  message: string | null;
  occurred_at: string;
}

export interface ExportConfigOptions {
  profiles: boolean;
  service_port: boolean;
  allowed_origins: boolean;
  allowed_ips: boolean;
  heartbeat: boolean;
  heartbeat_token: boolean;
  remote_enabled: boolean;
  remote_endpoint_url: boolean;
  remote_bearer_token: boolean;
  remote_poll_interval_seconds: boolean;
  remote_max_report_retries: boolean;
}

export interface ImportPreviewItem {
  key: string;
  label: string;
  current: string;
  next: string;
}

export interface ImportPreview {
  profiles: Array<{
    id: string;
    name: string;
    printer_name: string;
    action: 'add' | 'update' | 'skip';
    error: string | null;
  }>;
  file_hash: string;
  items: ImportPreviewItem[];
}

export interface JobEvent {
  event_id: string;
  attempt_id: string;
  seq: number;
  status: string;
  confirmation: string;
  submission: string;
  source: string;
  tracking: string;
  system_job_id: string | null;
  reasons: string[];
  total_pages: number | null;
  printed_pages: number | null;
  observed_at: string;
  occurred_at: string;
  outcome: string | null;
  stale: boolean;
}
export interface PrinterSnapshot {
  printer_id: string;
  source: string;
  observed_at: string;
  stale: boolean;
  reachability: string;
  state: string;
  accepting_jobs: boolean | null;
  queued_jobs: number | null;
  reasons: string[];
  error: string | null;
}
export interface DeviceReport {
  agent_online: boolean;
  endpoint: string | null;
  username: string | null;
  has_secret: boolean;
  system: PrinterSnapshot | null;
  device: PrinterSnapshot | null;
}
export type DeviceAction =
  | { action: 'inspect' | 'refresh' | 'disable' }
  | { action: 'test' | 'save'; link: { endpoint: string; username: string; secret: string } };
