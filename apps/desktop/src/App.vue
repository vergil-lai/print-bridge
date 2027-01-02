<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, shallowRef, watch } from 'vue';
import { useI18n } from 'vue-i18n';
import {
  Settings2,
  Cloud,
  Globe,
  Network,
  ListChecks,
  Info,
  FileText,
  EthernetPort,
  Power,
  History,
  ChevronRight,
  Download,
  CircleHelp,
  CircleCheck,
  CircleX,
  Copy,
  Crosshair,
  TriangleAlert,
  ExternalLink,
  FileDown,
  FileUp,
  Monitor,
  Moon,
  Printer,
  Layers,
  RefreshCw,
  RotateCw,
  Save,
  Shuffle,
  Sun,
  Trash2,
  X,
} from '@lucide/vue';
import { Channel, invoke } from '@tauri-apps/api/core';
import { DialogClose, DialogTitle, DialogDescription } from 'reka-ui';
import DesktopDialog from '@/components/DesktopDialog.vue';
import { useAppearance, type ThemeMode } from '@/appearance';
import { getVersion } from '@tauri-apps/api/app';
import { open as openDialog, save as saveDialog } from '@tauri-apps/plugin-dialog';
import { openUrl } from '@tauri-apps/plugin-opener';
import appIcon from '@/assets/app-icon.png';
import {
  exportConfigFile,
  fetchPapers,
  fetchPrinters,
  clearTaskHistory,
  getConfig,
  generateDeviceId,
  getCliIntegrationStatus,
  getTaskHistory,
  getTaskHistoryEvents,
  trackingEvents,
  importConfigFile,
  isDebugBuild,
  installCliIntegration,
  printTestPage,
  previewConfigImport,
  saveConfig,
  testRemoteConnection,
  uninstallCliIntegration,
} from '@/api';
import type {
  AgentConfig,
  CliIntegrationStatus,
  EffectivePaper,
  ExportConfigOptions,
  ImportPreview,
  PaperInfo,
  PrinterInfo,
  PrintProfile,
  JobEvent,
  TaskHistoryEvent,
  TaskHistoryJob,
  TaskHistoryQuery,
  TaskCursor,
  TaskHistorySource,
  TaskHistoryStatus,
} from '@/types';
import {
  checkForAppUpdate,
  downloadAndInstallAppUpdate,
  relaunchApp,
  toUpdateInfo,
  type UpdateInfo,
  type UpdateProgress,
  type UpdateStatus,
} from '@/updater';
import type { Update } from '@tauri-apps/plugin-updater';
import { Alert, AlertDescription } from '@/components/ui/alert';
import { Badge } from '@/components/ui/badge';
import HeartbeatSettings from '@/components/HeartbeatSettings.vue';
import LocalNetworks from '@/components/LocalNetworks.vue';
import { Button } from '@/components/ui/button';
import { Card, CardContent, CardHeader, CardTitle } from '@/components/ui/card';
import { Input } from '@/components/ui/input';
import { Textarea } from '@/components/ui/textarea';
import { Label } from '@/components/ui/label';
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select';
import { Separator } from '@/components/ui/separator';
import { Switch } from '@/components/ui/switch';
import {
  Table,
  TableBody,
  TableCell,
  TableEmpty,
  TableHead,
  TableHeader,
  TableRow,
} from '@/components/ui/table';
import { Tabs, TabsContent, TabsList, TabsTrigger } from '@/components/ui/tabs';
import DeviceStatus from '@/components/DeviceStatus.vue';
import TrackingSummary from '@/components/TrackingSummary.vue';
import PrintProfiles from '@/components/PrintProfiles.vue';
import ProfileSettings from '@/components/ProfileSettings.vue';
import PrinterCompatibility from '@/components/PrinterCompatibility.vue';
import CliIntegrationRow from '@/components/CliIntegrationRow.vue';
import StatusDoctorSheet from '@/components/StatusDoctorSheet.vue';
import { DEFAULT_UI_LANGUAGE, isUiLanguage, setI18nLocale, type UiLanguage } from '@/i18n';
import { useOnboarding } from '@/onboarding';

const DEFAULT_PAPER: EffectivePaper = {
  width_mm: 60,
  height_mm: 40,
};
const DEFAULT_REMOTE_CONFIG: AgentConfig['remote'] = {
  enabled: false,
  endpoint_url: null,
  bearer_token: null,
  device_id: null,
  device_name: null,
  poll_interval_seconds: 10,
  max_report_retries: 10,
  history_retention_days: 3,
  heartbeat: {
    enabled: false,
    endpoint_url: null,
    bearer_token: null,
    interval_seconds: 30,
    include_printers: true,
    include_virtual_printers: false,
  },
};

const GITHUB_REPOSITORY_URL = 'https://github.com/vergil-lai/print-bridge';
const GITHUB_RELEASES_URL = 'https://github.com/vergil-lai/print-bridge/releases';
const MIN_SERVICE_PORT = 10000;
const MAX_SERVICE_PORT = 65535;
const MIN_REMOTE_POLL_INTERVAL_SECONDS = 3;
const MIN_REMOTE_MAX_REPORT_RETRIES = 1;
const REQUIRED_LOOPBACK_IP = '127.0.0.1';

const DEFAULT_APP_CONFIG: AgentConfig['app'] = {
  autostart: false,
  language: DEFAULT_UI_LANGUAGE,
};

const config = ref<AgentConfig | null>(null);
let baseline: AgentConfig;

/** 配置从 IPC 以 JSON 传递，快照不保留 Vue 代理或嵌套引用。 */
function snapshot(value: AgentConfig): AgentConfig {
  return JSON.parse(JSON.stringify(value));
}

function loadSnapshot(value: AgentConfig) {
  baseline = normalizeConfig(snapshot(value));
  config.value = snapshot(baseline);
}

/** 同一分区有并发编辑时拒绝覆盖，地址和凭证始终来自同一份配置。 */
function mergeDraft(draft: AgentConfig, original: AgentConfig, current: AgentConfig) {
  const merged = normalizeConfig(snapshot(current));
  for (const key of Object.keys(original) as (keyof AgentConfig)[]) {
    const before = JSON.stringify(original[key]);
    const edited = JSON.stringify(draft[key]);
    if (before === edited) continue;
    const latest = JSON.stringify(merged[key]);
    if (latest !== before && latest !== edited) throw new Error(t('configConflict'));
    Object.assign(merged, { [key]: draft[key] });
  }
  return merged;
}
const pages = [
  { value: 'settings', label: 'settings', icon: Settings2 },
  { value: 'profiles', label: 'pf.title', icon: Layers },
  { value: 'remote', label: 'remote', icon: Cloud },
  { value: 'website-whitelist', label: 'websiteWhitelist', icon: Globe },
  { value: 'ip-whitelist', label: 'ipWhitelist', icon: Network },
  { value: 'logs', label: 'tasks', icon: ListChecks },
  { value: 'updates', label: 'about', icon: Info },
];
const activeTab = ref('settings');
const doctorOpen = ref(false);
const doctorNeedsAttention = ref<boolean>();
const printers = ref<PrinterInfo[]>([]);
const papers = ref<PaperInfo[]>([]);
const TASK_PAGE_SIZE = 30;
const taskHistory = ref<TaskHistoryJob[]>([]);
const taskList = ref<HTMLElement>();
const taskCursor = shallowRef<TaskCursor | null>(null);
const selectedTaskJobId = ref<string | null>(null);
const observations = ref<JobEvent[]>([]);
const selectedTaskEvents = ref<TaskHistoryEvent[]>([]);
const { themeMode } = useAppearance();
const deviceStatus = ref<InstanceType<typeof DeviceStatus>>();
const doctor = ref<InstanceType<typeof StatusDoctorSheet>>();
const originDraft = ref('');
const originErrorMessage = ref('');
const ipDraft = ref('');
const ipErrorMessage = ref('');
const errorMessage = ref('');
const successMessage = ref('');
const loadingConfig = ref(true);
const loadingPrinters = ref(false);
const loadingPapers = ref(false);
const loadingTaskHistory = ref(false);
const printerError = ref('');
const paperError = ref('');
const historyError = ref('');
const loadingTaskEvents = ref(false);
const taskError = ref('');
const clearingTaskHistory = ref(false);
const confirmingClearTaskHistory = ref(false);
const saving = ref(false);
const restarting = ref(false);
const savingWhitelist = ref(false);
const exportingConfig = ref(false);
const importingConfig = ref(false);
const previewingConfigImport = ref(false);
const showExportDialog = ref(false);
const showImportDialog = ref(false);
const showEmptyPasswordTokenConfirm = ref(false);
const exportPassword = ref('');
const importPassword = ref('');
const importPath = ref('');
const keepBindings = ref(true);
const savingProfiles = ref(false);
const savedProfiles = computed(() => config.value?.printing.profiles ?? []);
const importPreview = ref<ImportPreview | null>(null);
const importErrorMessage = ref('');
const exportOptions = ref<ExportConfigOptions>(defaultExportOptions());
const selectedTokenCount = computed(() => {
  const options = exportOptions.value;
  return Number(options.remote_bearer_token) + Number(options.heartbeat && options.heartbeat_token);
});
const testingPrint = ref(false);
const showTestPrintDialog = shallowRef(false);
const testingRemote = ref(false);
const cliIntegrationStatus = ref<CliIntegrationStatus | null>(null);
const changingCliIntegration = ref(false);
const {
  __PB_GENERATION__: generation,
  __PB_PORT__: listeningPort,
  __PB_WEBVIEW__: webview,
  __PB_OS__: os,
} = window as Window & {
  __PB_GENERATION__?: number;
  __PB_PORT__?: number;
  __PB_WEBVIEW__?: string | null;
  __PB_OS__?: string;
};
const webviewLabel = webview ?? 'WebView -';
const activePort = ref<number | null>(listeningPort ?? null);
const appVersion = ref<string | null>();
const manualCopyInfo = ref('');
const updateStatus = ref<UpdateStatus>('idle');
const updateMessage = ref('');
const availableUpdate = shallowRef<Update | null>(null);
const updateInfo = ref<UpdateInfo | null>(null);
const updateProgress = ref<UpdateProgress>({
  downloadedBytes: 0,
  contentLength: null,
});
let taskHistoryRequestId = 0;
let pollingHistory = false;
let taskEventsRequestId = 0;

const { t } = useI18n();
const pageTitle = computed(() =>
  t(pages.find((page) => page.value === activeTab.value)?.label ?? 'settings'),
);
const onboardingReady = computed(() => config.value !== null && !loadingConfig.value);
const { replayOnboarding, stopOnboarding } = useOnboarding({
  activeTab,
  ready: onboardingReady,
  t: (key) => t(key),
});

/** UI 请求当前使用的本地服务端口。 */
const servicePort = computed(() => activePort.value ?? config.value?.service.port ?? 0);
/** 保存的配置端口是否还未在当前服务中生效。 */
const hasPendingPortChange = computed(
  () =>
    activePort.value !== null &&
    config.value !== null &&
    config.value.service.port !== activePort.value,
);
const statusVariant = computed(() => {
  if (loadingConfig.value) return 'secondary';
  return !config.value || doctorNeedsAttention.value ? 'destructive' : 'success';
});
const statusLabel = computed(() => {
  if (statusVariant.value === 'secondary') return t('loading');
  return statusVariant.value === 'success' ? t('ready') : t('needsAttention');
});
/** 仅在需要显式提交的设置页显示保存按钮。 */
const showsSaveButton = computed(
  () => activeTab.value === 'settings' || activeTab.value === 'remote',
);
/** 更新器当前是否正在检查新版本。 */
const checkingUpdate = computed(() => updateStatus.value === 'checking');
/** 当前是否正在下载或安装更新。 */
const installingUpdate = computed(() => updateStatus.value === 'downloading');
/** 更新安装下载进度百分比。 */
const updateProgressPercent = computed(() => {
  const contentLength = updateProgress.value.contentLength;
  if (!contentLength) return 0;

  return Math.min(100, Math.round((updateProgress.value.downloadedBytes / contentLength) * 100));
});
/** 更新安装时显示的下载进度文本。 */
const updateProgressText = computed(() => {
  const { downloadedBytes, contentLength } = updateProgress.value;
  if (!contentLength) return formatBytes(downloadedBytes);

  return `${formatBytes(downloadedBytes)} / ${formatBytes(contentLength)}`;
});
/** 更新面板中显示的当前版本。 */
const currentAppVersion = computed(() => updateInfo.value?.currentVersion ?? appVersion.value);
const appVersionLabel = computed(() => {
  const version = currentAppVersion.value;
  if (version === undefined) return t('loading');
  return version ? `${t('version')} v${version}` : t('versionUnavailable');
});
/** 更新面板中显示的可用版本。 */
const availableUpdateVersion = computed(() => updateInfo.value?.version ?? '-');
/** 根据当前更新状态生成主按钮文案。 */
const updateButtonLabel = computed(() => {
  if (installingUpdate.value) return t('updating');
  if (updateInfo.value?.version) return `${t('updateToVersion')} v${updateInfo.value.version}`;

  return t('downloadAndInstall');
});
/** 推荐值只用于预览，后台枚举不能修改用户正在编辑的配置。 */
const suggestedPrinter = computed(() =>
  config.value?.printing.default_printer
    ? ''
    : (printers.value.find((printer) => printer.is_default)?.name ?? printers.value[0]?.name ?? ''),
);
/** 默认打印机选择项的双向计算值。 */
const selectedPrinter = computed({
  get: () => config.value?.printing.default_printer || suggestedPrinter.value,
  set: (value: string) => {
    if (!config.value) return;
    config.value.printing.default_printer = value || null;
  },
});
const canTestPrint = computed(() =>
  Boolean(selectedPrinter.value && config.value?.printing.default_paper),
);

/** 测试打印和保存只使用点击时可见的打印机。 */
function printDraft(value: AgentConfig) {
  const draft = snapshot(value);
  draft.printing.default_printer = selectedPrinter.value || null;
  return draft;
}

/** 纸张预设或自定义纸张选择项的双向计算值。 */
const selectedPaper = computed({
  get: () => {
    const currentPaper = config.value?.printing.default_paper;
    if (!currentPaper) return 'custom';

    return matchingPaper(currentPaper)?.id ?? 'custom';
  },
  set: (paperId: string) => {
    const paper = papers.value.find((item) => item.id === paperId);
    if (!paper || !config.value) return;

    config.value.printing.default_paper = {
      width_mm: paper.width_mm,
      height_mm: paper.height_mm,
    };
  },
});
/** 当前选中的任务摘要。 */
const selectedTask = computed(
  () => taskHistory.value.find((item) => item.row_key === selectedTaskJobId.value) ?? null,
);

/** 当前设置的 UI 语言。 */
const currentLanguage = computed(() => config.value?.app.language ?? DEFAULT_APP_CONFIG.language);

watch(activeTab, (tab, _, onCleanup) => {
  if (tab !== 'logs') return;
  if (!loadingConfig.value && !loadingTaskHistory.value) void refreshTaskHistory();
  const timer = window.setInterval(() => {
    if (
      !loadingTaskHistory.value &&
      !confirmingClearTaskHistory.value &&
      !clearingTaskHistory.value &&
      !document.hidden
    )
      void refreshTaskHistory('auto');
  }, 5000);
  onCleanup(() => window.clearInterval(timer));
});
watch(currentLanguage, (language) => setI18nLocale(language), { immediate: true });
watch(selectedPrinter, refreshPapers);

/** 确保加载后的配置始终有可用的默认纸张对象。 */
function normalizeConfig(value: AgentConfig): AgentConfig {
  return {
    ...value,
    app: {
      ...DEFAULT_APP_CONFIG,
      ...value.app,
      language: isUiLanguage(value.app?.language)
        ? value.app.language
        : DEFAULT_APP_CONFIG.language,
    },
    security: {
      ...value.security,
      allowed_ips: normalizeAllowedIps(value.security.allowed_ips ?? []),
    },
    printing: {
      track_jobs: true,
      report_job_status: false,
      ...value.printing,
      default_paper: value.printing.default_paper ?? { ...DEFAULT_PAPER },
    },
    remote: {
      ...DEFAULT_REMOTE_CONFIG,
      ...value.remote,
      heartbeat: { ...DEFAULT_REMOTE_CONFIG.heartbeat, ...value.remote?.heartbeat },
    },
  };
}

function defaultExportOptions(): ExportConfigOptions {
  return {
    profiles: true,
    service_port: true,
    allowed_origins: true,
    allowed_ips: true,
    heartbeat: true,
    heartbeat_token: true,
    remote_enabled: true,
    remote_endpoint_url: true,
    remote_bearer_token: true,
    remote_poll_interval_seconds: true,
    remote_max_report_retries: true,
  };
}

/** 更新 UI 语言，随保存配置持久化。 */
function setLanguage(value: string): void {
  if (!config.value) return;
  config.value.app.language = isUiLanguage(value) ? value : DEFAULT_APP_CONFIG.language;
}

/** 生成单个颜色模式按钮的样式类。 */
function segmentedOptionClass(isActive: boolean): string {
  return [
    'inline-flex h-8 items-center justify-center gap-2 rounded-md px-3 text-sm font-medium transition-colors',
    'focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background',
    isActive
      ? 'bg-primary text-primary-foreground shadow-sm'
      : 'text-muted-foreground hover:bg-accent hover:text-accent-foreground',
  ].join(' ');
}

function themeOptionClass(mode: ThemeMode): string {
  return segmentedOptionClass(themeMode.value === mode);
}

function languageOptionClass(language: UiLanguage): string {
  return segmentedOptionClass(currentLanguage.value === language);
}

/** 返回可编辑的纸张配置，必要时创建默认纸张。 */
function currentPaper(): EffectivePaper {
  if (!config.value) return DEFAULT_PAPER;
  if (!config.value.printing.default_paper) {
    config.value.printing.default_paper = { ...DEFAULT_PAPER };
  }

  return config.value.printing.default_paper;
}

/** 查找与给定纸张尺寸相同的打印机纸张预设。 */
function matchingPaper(paper: EffectivePaper): PaperInfo | undefined {
  return papers.value.find(
    (item) =>
      Math.abs(item.width_mm - paper.width_mm) < 0.01 &&
      Math.abs(item.height_mm - paper.height_mm) < 0.01,
  );
}

/** 输入值有效时更新配置中的服务端口。 */
function setPort(value: string | number): void {
  if (!config.value) return;
  const port = Number(value);
  if (Number.isInteger(port)) {
    config.value.service.port = Math.min(MAX_SERVICE_PORT, Math.max(MIN_SERVICE_PORT, port));
  }
}

/** 输入值有效时更新一个自定义纸张尺寸。 */
function setPaperDimension(key: keyof EffectivePaper, value: string | number): void {
  const dimension = Number(value);
  if (Number.isFinite(dimension) && dimension > 0) {
    currentPaper()[key] = dimension;
  }
}

/** 更新远程任务配置中的可空字符串。 */
function setRemoteString(
  key: 'endpoint_url' | 'bearer_token' | 'device_id' | 'device_name',
  value: string | number,
): void {
  if (!config.value) return;
  const nextValue = String(value).trim();
  if (key === 'endpoint_url' && config.value.remote.endpoint_url !== nextValue)
    config.value.remote.bearer_token = null;
  config.value.remote[key] = nextValue || null;
}

/** 更新远程任务配置中的正整数。 */
function setRemoteNumber(
  key: 'poll_interval_seconds' | 'max_report_retries',
  value: string | number,
): void {
  if (!config.value) return;
  const nextValue = Number(value);
  if (Number.isInteger(nextValue)) {
    const minValue =
      key === 'poll_interval_seconds'
        ? MIN_REMOTE_POLL_INTERVAL_SECONDS
        : MIN_REMOTE_MAX_REPORT_RETRIES;
    config.value.remote[key] = Math.max(minValue, nextValue);
  }
}

/** 关闭顶部提示消息。 */
function dismissMessage(kind: 'error' | 'success'): void {
  if (kind === 'error') {
    errorMessage.value = '';
  } else {
    successMessage.value = '';
  }
}

function openExportDialog(): void {
  exportOptions.value = defaultExportOptions();
  exportPassword.value = '';
  showEmptyPasswordTokenConfirm.value = false;
  showExportDialog.value = true;
}

async function handleExportConfig(): Promise<void> {
  if (selectedTokenCount.value > 0 && exportPassword.value.length === 0) {
    showEmptyPasswordTokenConfirm.value = true;
    return;
  }

  await runExportConfig();
}

async function confirmEmptyPasswordExport(): Promise<void> {
  showEmptyPasswordTokenConfirm.value = false;
  await runExportConfig();
}

async function runExportConfig(): Promise<void> {
  if (busy.value) return;
  exportingConfig.value = true;
  errorMessage.value = '';
  successMessage.value = '';

  try {
    const path = await saveDialog({
      defaultPath: 'printbridge-config.json',
      filters: [{ name: 'PrintBridge Config', extensions: ['json'] }],
    });
    if (!path) return;

    await exportConfigFile(path, exportPassword.value, exportOptions.value);
    showExportDialog.value = false;
    successMessage.value = t('configExported');
  } catch (error) {
    errorMessage.value = error instanceof Error ? error.message : t('exportConfigFailed');
  } finally {
    exportingConfig.value = false;
  }
}

function openImportDialog(): void {
  keepBindings.value = true;
  importPassword.value = '';
  importPath.value = '';
  importPreview.value = null;
  importErrorMessage.value = '';
  showImportDialog.value = true;
}

function resetImportPreview(): void {
  importPreview.value = null;
  importErrorMessage.value = '';
}

async function chooseImportFile(): Promise<void> {
  const path = await openDialog({
    multiple: false,
    filters: [{ name: 'PrintBridge Config', extensions: ['json'] }],
  });
  if (typeof path === 'string') {
    importPath.value = path;
    resetImportPreview();
  }
}

async function handlePreviewConfigImport(): Promise<void> {
  if (!importPath.value) return;
  previewingConfigImport.value = true;
  importErrorMessage.value = '';
  errorMessage.value = '';
  successMessage.value = '';

  try {
    importPreview.value = await previewConfigImport(
      importPath.value,
      importPassword.value,
      !keepBindings.value,
    );
  } catch (error) {
    importPreview.value = null;
    importErrorMessage.value = error instanceof Error ? error.message : t('importPreviewFailed');
  } finally {
    previewingConfigImport.value = false;
  }
}

async function handleImportConfig(): Promise<void> {
  if (busy.value || !importPath.value || !importPreview.value) return;
  importingConfig.value = true;
  importErrorMessage.value = '';
  errorMessage.value = '';
  successMessage.value = '';

  try {
    loadSnapshot(
      await importConfigFile(
        importPath.value,
        importPassword.value,
        importPreview.value.file_hash,
        !keepBindings.value,
      ),
    );
    showImportDialog.value = false;
    successMessage.value = t('configImported');
  } catch (error) {
    importErrorMessage.value = error instanceof Error ? error.message : t('importConfigFailed');
  } finally {
    importingConfig.value = false;
  }
}

/** 仅在用户没有继续编辑时填入新 ID。 */
async function generateRemoteDeviceId(): Promise<void> {
  const remote = config.value?.remote;
  if (!remote) return;
  const previous = remote.device_id;
  try {
    const id = await generateDeviceId();
    if (remote.device_id === previous) remote.device_id = id;
  } catch {
    errorMessage.value = t('generateIdFailed');
  }
}

/** 后端在 15 秒取消查询，额外留 2 秒给 IPC 返回结果。 */
async function readSettings<T>(request: Promise<T>): Promise<T> {
  let timer: number | undefined;
  try {
    return await Promise.race([
      request,
      new Promise<never>((_, reject) => {
        timer = window.setTimeout(() => reject(new Error('SETTINGS_TIMEOUT')), 17000);
      }),
    ]);
  } finally {
    window.clearTimeout(timer);
  }
}

function readError(error: unknown, label: string): string {
  const message = error && typeof error === 'object' && 'message' in error ? error.message : error;
  if (message === 'SETTINGS_TIMEOUT') return `${label} · ${t('readTimeout')}`;
  return typeof message === 'string' && message ? `${label} · ${message}` : label;
}

/** 只有配置决定页面是否可用，纸张由所选打印机驱动。 */
async function loadConfig(): Promise<void> {
  loadingConfig.value = true;
  errorMessage.value = '';

  try {
    loadSnapshot(await readSettings(getConfig()));
    activePort.value ??= baseline.service.port;
  } catch (error) {
    errorMessage.value = readError(error, t('loadConfigFailed'));
    return;
  } finally {
    loadingConfig.value = false;
  }
  void refreshPrinters();
  void refreshTaskHistory('startup');
}

/** 从 Tauri 读取当前桌面应用版本。 */
async function loadAppVersion(): Promise<void> {
  try {
    appVersion.value = await getVersion();
  } catch {
    appVersion.value = null;
  }
}

/** 只保存方案，不把设置页的未保存内容或建议打印机一并写回。 */
async function persistProfiles(profiles: PrintProfile[]) {
  if (!config.value || busy.value) throw new Error(t('configConflict'));
  savingProfiles.value = true;
  try {
    const current = await getConfig();
    if (
      JSON.stringify(current.printing.profiles ?? []) !==
      JSON.stringify(baseline.printing.profiles ?? [])
    )
      throw new Error(t('configConflict'));
    const next = snapshot(current);
    next.printing.profiles = profiles;
    const saved = await saveConfig(next, current);
    baseline.printing.profiles = snapshot(saved).printing.profiles;
    config.value.printing.profiles = saved.printing.profiles;
  } finally {
    savingProfiles.value = false;
  }
}

/** 刷新打印机列表，保留已有选择。 */
async function refreshPrinters(): Promise<void> {
  if (!config.value || loadingPrinters.value) return;
  loadingPrinters.value = true;
  printerError.value = '';

  try {
    printers.value = await readSettings(fetchPrinters());
  } catch (error) {
    printerError.value = readError(error, t('refreshPrintersFailed'));
  } finally {
    loadingPrinters.value = false;
  }
}

let paperRequestId = 0;
/** 切换打印机时丢弃旧请求的结果，包含错误和加载状态。 */
async function refreshPapers(): Promise<void> {
  const requestId = ++paperRequestId;
  const name = selectedPrinter.value;
  papers.value = [];
  paperError.value = '';
  loadingPapers.value = Boolean(name);
  if (!name) return;

  try {
    const rows = await readSettings(fetchPapers(name));
    if (requestId === paperRequestId) papers.value = rows;
  } catch (error) {
    if (requestId === paperRequestId) paperError.value = readError(error, t('refreshPapersFailed'));
  } finally {
    if (requestId === paperRequestId) loadingPapers.value = false;
  }
}

/** 通过 Tauri 保存当前设置；端口变化时重启应用让新监听端口生效。 */
async function persistConfig(): Promise<'saved' | 'restarting' | 'failed'> {
  if (!config.value || busy.value) return 'failed';
  saving.value = true;
  errorMessage.value = '';
  successMessage.value = '';

  try {
    const original = baseline;
    const submitted = printDraft(config.value);
    const current = await getConfig();
    const draft = mergeDraft(submitted, original, current);
    const savedPort = draft.service.port;
    const portChanged = activePort.value !== null && savedPort !== activePort.value;
    const remote = draft.remote;
    const h = remote.heartbeat;
    const previous = current.remote.heartbeat;
    const heartbeatEdited =
      JSON.stringify(h) !== JSON.stringify({ ...previous, enabled: h.enabled });
    const enabling = h.enabled && !previous.enabled;
    if (
      (h.endpoint_url !== null && !h.endpoint_url.trim()) ||
      (h.enabled &&
        h.endpoint_url === null &&
        !remote.endpoint_url?.trim() &&
        (heartbeatEdited || enabling || current.remote.endpoint_url !== remote.endpoint_url))
    )
      throw new Error(t('hb.missing'));
    if (
      (heartbeatEdited || enabling) &&
      (!Number.isInteger(h.interval_seconds) ||
        h.interval_seconds < 10 ||
        h.interval_seconds > 3600)
    )
      throw new Error(t('hb.range'));
    if (remote.enabled) {
      const saved = current.remote;
      if (
        !saved.enabled ||
        saved.endpoint_url !== remote.endpoint_url ||
        saved.bearer_token !== remote.bearer_token ||
        saved.device_name !== remote.device_name ||
        saved.device_id !== remote.device_id
      )
        await testRemoteConnection(draft);
    }
    const saved = await saveConfig(draft, current);
    const latest = printDraft(config.value);
    if (JSON.stringify(latest) === JSON.stringify(submitted)) {
      loadSnapshot(saved);
    } else {
      baseline = normalizeConfig(saved);
      for (const key of Object.keys(submitted) as (keyof AgentConfig)[]) {
        if (JSON.stringify(latest[key]) === JSON.stringify(submitted[key])) {
          Object.assign(config.value, { [key]: snapshot(baseline)[key] });
        } else if (JSON.stringify(draft[key]) !== JSON.stringify(submitted[key])) {
          Object.assign(baseline, { [key]: original[key] });
        }
      }
    }
    if (portChanged) {
      if (await isDebugBuild()) {
        successMessage.value = t('settingsSavedDev');
        return 'saved';
      }
      successMessage.value = t('settingsSavedRestarting');
      restarting.value = true;
      await relaunchApp();
      return 'restarting';
    }
    successMessage.value = t('settingsSaved');
    return 'saved';
  } catch (error) {
    restarting.value = false;
    errorMessage.value = error instanceof Error ? error.message : t('saveOrRestartFailed');
    return 'failed';
  } finally {
    saving.value = false;
  }
}

/** 手动测试远程任务 URL 的 GET/POST 连通性。 */
async function handleTestRemoteConnection(): Promise<void> {
  if (!config.value || !config.value.remote.enabled) return;
  testingRemote.value = true;
  errorMessage.value = '';
  successMessage.value = '';

  try {
    await testRemoteConnection(config.value);
    successMessage.value = t('remoteConnectionPassed');
  } catch (error) {
    errorMessage.value = error instanceof Error ? error.message : t('remoteConnectionFailed');
  } finally {
    testingRemote.value = false;
  }
}

/** 使用当前表单设置提交一个测试作业。 */
async function handleTestPrint(continuous: boolean): Promise<void> {
  if (!config.value || !canTestPrint.value || testingPrint.value) return;
  showTestPrintDialog.value = false;
  testingPrint.value = true;
  errorMessage.value = '';
  successMessage.value = '';

  try {
    await printTestPage(printDraft(config.value), continuous);
    successMessage.value = t('testPrintSubmitted');
  } catch (error) {
    errorMessage.value = error instanceof Error ? error.message : t('testPrintFailed');
  } finally {
    testingPrint.value = false;
  }
}

function onTaskScroll(event: Event) {
  const list = event.currentTarget as HTMLElement;
  if (loadingTaskHistory.value || clearingTaskHistory.value || confirmingClearTaskHistory.value)
    return;
  if (list.scrollTop === 0) void refreshTaskHistory('auto');
  else if (list.scrollTop + list.clientHeight >= list.scrollHeight - 1) loadMoreTasks();
}

function loadMoreTasks() {
  if (
    taskCursor.value &&
    !loadingTaskHistory.value &&
    !clearingTaskHistory.value &&
    !confirmingClearTaskHistory.value
  )
    void refreshTaskHistory('more');
}

/** 阅读历史时只刷新可见行，避免插入新任务或重排列表。 */
function visibleTasks(list: HTMLElement) {
  const visible = new Map<string, TaskHistoryJob>();
  if (selectedTask.value) visible.set(selectedTask.value.row_key, selectedTask.value);
  const bounds = list.getBoundingClientRect();
  const top = list.querySelector('thead')?.getBoundingClientRect().bottom ?? bounds.top;
  const rows = list.querySelectorAll<HTMLElement>('[data-task-key]');
  // 行高随消息长度变化，二分定位首个可见行，避免逐行测量已滚过的任务。
  let start = 0;
  let end = rows.length;
  while (start < end) {
    const mid = (start + end) >>> 1;
    if (rows[mid].getBoundingClientRect().bottom <= top) start = mid + 1;
    else end = mid;
  }
  for (let i = start; i < rows.length && rows[i].getBoundingClientRect().top < bounds.bottom; i++) {
    const job = taskHistory.value[i];
    visible.set(job.row_key, job);
  }
  return visible;
}

/** 游标保存加载时的排序值，不能随状态更新而移动。 */
function mergeTaskPage(rows: TaskHistoryJob[], append: boolean) {
  const page = rows.slice(0, TASK_PAGE_SIZE);
  const current = taskHistory.value;
  let more = rows.length > TASK_PAGE_SIZE;
  if (append) {
    const seen = new Set(current.map((row) => row.row_key));
    current.push(...page.filter((row) => !seen.has(row.row_key)));
  } else {
    // 保留已展开的页数，避免停在顶部时每次刷新都累积更多 DOM 行。
    if (
      more &&
      current.length > TASK_PAGE_SIZE &&
      page.some((row) => row.row_key === current[0].row_key)
    ) {
      const fresh = new Set(page.map((row) => row.row_key));
      const tail = current.filter((row) => !fresh.has(row.row_key));
      page.push(...tail.slice(0, current.length - TASK_PAGE_SIZE));
      more = taskCursor.value !== null || tail.length > current.length - TASK_PAGE_SIZE;
    }
    taskHistory.value = page;
  }
  const last = page[page.length - 1];
  taskCursor.value = more
    ? { updated_at: last.updated_at, job_id: last.job_id, row_key: last.row_key }
    : null;
}

async function refreshTaskHistory(
  mode: 'startup' | 'refresh' | 'auto' | 'more' = 'refresh',
): Promise<void> {
  if (mode === 'auto' && (pollingHistory || loadingTaskHistory.value)) return;
  const list = taskList.value;
  const scrollTop = list?.scrollTop ?? 0;
  const visible = mode === 'auto' && list && scrollTop > 0 ? visibleTasks(list) : null;
  let query: TaskHistoryQuery = 'latest';
  if (mode === 'more' && taskCursor.value) query = { before: taskCursor.value };
  if (visible) query = { rows: [...visible.keys()] };
  confirmingClearTaskHistory.value = false;
  const requestId = ++taskHistoryRequestId;
  if (mode === 'auto') pollingHistory = true;
  loadingTaskHistory.value = mode !== 'auto';

  try {
    const rows = await readSettings(getTaskHistory(query, TASK_PAGE_SIZE + 1, mode === 'startup'));
    if (requestId !== taskHistoryRequestId) return;
    historyError.value = '';
    if (mode === 'auto' && (list !== taskList.value || list?.scrollTop !== scrollTop)) return;

    if (visible) {
      for (const update of rows) {
        const row = visible.get(update.row_key);
        if (row) Object.assign(row, update);
      }
    } else {
      mergeTaskPage(rows, mode === 'more');
    }
    if (mode === 'more') return;
    if (selectedTaskJobId.value) {
      const stillExists = taskHistory.value.some(
        (item) => item.row_key === selectedTaskJobId.value,
      );
      if (stillExists) {
        await selectTask(selectedTaskJobId.value);
      } else {
        selectedTaskJobId.value = null;
        selectedTaskEvents.value = [];
        observations.value = [];
      }
    }
  } catch (error) {
    if (requestId !== taskHistoryRequestId) return;
    historyError.value = readError(error, t('taskHistoryLoadFailed'));
  } finally {
    if (mode === 'auto') pollingHistory = false;
    if (requestId === taskHistoryRequestId) {
      loadingTaskHistory.value = false;
    }
  }
}

/** 读取单个任务的状态事件。 */
async function selectTask(key: string): Promise<void> {
  const requestId = ++taskEventsRequestId;
  if (selectedTaskJobId.value !== key) {
    selectedTaskJobId.value = key;
    selectedTaskEvents.value = [];
    observations.value = [];
    taskError.value = '';
    loadingTaskEvents.value = true;
  }

  try {
    const task = selectedTask.value;
    if (!task) return;
    const attempt = task.tracking?.attempt_id;
    const [detail, nextEvents] = await Promise.all([
      attempt ? trackingEvents(attempt) : [],
      getTaskHistoryEvents(task.job_id, attempt),
    ]);
    if (requestId !== taskEventsRequestId || selectedTaskJobId.value !== key) return;

    observations.value = detail;
    selectedTaskEvents.value = nextEvents;
    taskError.value = '';
  } catch (error) {
    if (requestId !== taskEventsRequestId || selectedTaskJobId.value !== key) return;
    taskError.value = error instanceof Error ? error.message : t('taskStatusLoadFailed');
  } finally {
    if (requestId === taskEventsRequestId && selectedTaskJobId.value === key) {
      loadingTaskEvents.value = false;
    }
  }
}

/** 清空本地任务历史。 */
async function handleClearTaskHistory(): Promise<void> {
  if (!confirmingClearTaskHistory.value) {
    confirmingClearTaskHistory.value = true;
    errorMessage.value = '';
    successMessage.value = '';
    return;
  }

  clearingTaskHistory.value = true;
  errorMessage.value = '';
  successMessage.value = '';

  try {
    await clearTaskHistory();
    taskHistoryRequestId++;
    taskEventsRequestId++;
    taskHistory.value = [];
    taskCursor.value = null;
    selectedTaskJobId.value = null;
    selectedTaskEvents.value = [];
    observations.value = [];
    confirmingClearTaskHistory.value = false;
    successMessage.value = t('taskHistoryCleared');
  } catch (error) {
    confirmingClearTaskHistory.value = false;
    errorMessage.value = error instanceof Error ? error.message : t('taskHistoryClearFailed');
  } finally {
    clearingTaskHistory.value = false;
  }
}

/** 保存白名单，且不提交设置和远程面板中尚未确认的改动。 */
async function persistWhitelistChanges(
  previousSecurity: AgentConfig['security'],
): Promise<boolean> {
  if (!config.value) return false;
  savingWhitelist.value = true;
  errorMessage.value = '';
  successMessage.value = '';

  try {
    const edited = snapshot(config.value).security;
    const current = await getConfig();
    const persistedConfig = snapshot(current);
    // Only replay this edit. The CLI may have revoked other entries since the page opened.
    for (const key of ['allowed_origins', 'allowed_ips'] as const) {
      const entries = new Set(current.security[key]);
      for (const item of previousSecurity[key])
        if (!edited[key].includes(item)) entries.delete(item);
      for (const item of edited[key]) if (!previousSecurity[key].includes(item)) entries.add(item);
      persistedConfig.security[key] = [...entries];
    }
    const savedConfig = normalizeConfig(await saveConfig(persistedConfig, current));
    baseline.security = snapshot(savedConfig).security;
    config.value.security = savedConfig.security;
    return true;
  } catch (error) {
    config.value.security = previousSecurity;
    errorMessage.value = error instanceof Error ? error.message : t('saveOrRestartFailed');
    return false;
  } finally {
    savingWhitelist.value = false;
  }
}

/** 把校验通过的浏览器 Origin 加入允许列表并立即保存。 */
async function addOrigin(): Promise<void> {
  if (busy.value || !config.value) return;
  const origin = originDraft.value.trim();
  originErrorMessage.value = '';

  if (!origin) return;
  if (!isValidOrigin(origin)) {
    originErrorMessage.value = t('invalidOrigin');
    return;
  }
  if (config.value.security.allowed_origins.includes(origin)) return;

  const previousSecurity = {
    allowed_origins: [...config.value.security.allowed_origins],
    allowed_ips: [...config.value.security.allowed_ips],
  };
  config.value.security.allowed_origins.push(origin);
  originDraft.value = '';
  if (!(await persistWhitelistChanges(previousSecurity))) originDraft.value = origin;
}

/** 校验 Origin 字符串必须只包含协议和主机。 */
function isValidOrigin(value: string): boolean {
  try {
    const url = new URL(value);
    if (url.protocol !== 'http:' && url.protocol !== 'https:') return false;

    return `${url.protocol}//${url.host}` === value;
  } catch {
    return false;
  }
}

/** 从允许列表移除一个浏览器 Origin 并立即保存。 */
async function removeOrigin(origin: string): Promise<void> {
  if (busy.value || !config.value) return;
  const previousSecurity = {
    allowed_origins: [...config.value.security.allowed_origins],
    allowed_ips: [...config.value.security.allowed_ips],
  };
  config.value.security.allowed_origins = config.value.security.allowed_origins.filter(
    (item) => item !== origin,
  );
  await persistWhitelistChanges(previousSecurity);
}

/** 规范化 IP 白名单，确保默认回环地址始终存在。 */
function normalizeAllowedIps(entries: string[]): string[] {
  const normalized = [REQUIRED_LOOPBACK_IP];
  for (const rawEntry of entries) {
    const entry = rawEntry.trim();
    if (!entry || entry === REQUIRED_LOOPBACK_IP) continue;
    if (!normalized.includes(entry)) normalized.push(entry);
  }

  return normalized;
}

/** 判断 IP 白名单项是否为不可删除的默认项。 */
function isFixedAllowedIp(entry: string): boolean {
  return entry === REQUIRED_LOOPBACK_IP;
}

/** 判断输入是否为禁止的任意地址项。 */
function isAnyAddressEntry(entry: string): boolean {
  return ['0.0.0.0', '::', '0.0.0.0/0', '::/0'].includes(entry);
}

/** 前端轻量校验 IP 或 CIDR，最终以后端校验为准。 */
function isValidAllowedIpEntry(value: string): boolean {
  const entry = value.trim();
  if (!entry || isAnyAddressEntry(entry)) return false;

  if (entry.includes('/')) {
    const [address, prefixText, extra] = entry.split('/');
    if (!address || !prefixText || extra !== undefined) return false;
    const prefix = Number(prefixText);
    if (!Number.isInteger(prefix)) return false;

    const maxPrefix = address.includes(':') ? 128 : 32;
    if (prefix <= 0 || prefix > maxPrefix) return false;

    return isValidIpAddress(address);
  }

  return isValidIpAddress(entry);
}

/** 前端基础 IP 格式检查，避免明显错误；后端负责完整 IPv6/CIDR 解析。 */
function isValidIpAddress(value: string): boolean {
  if (value.includes(':')) {
    return /^[0-9a-fA-F:]+$/.test(value) && value.includes(':');
  }

  const parts = value.split('.');
  return (
    parts.length === 4 &&
    parts.every((part) => {
      if (!/^\d+$/.test(part)) return false;
      const number = Number(part);
      return number >= 0 && number <= 255 && part === String(number);
    })
  );
}

/** 把校验通过的 IP 或 CIDR 加入允许列表并立即保存。 */
async function addAllowedIp(subnet?: string): Promise<void> {
  if (busy.value || !config.value) return;
  const entry = subnet ?? ipDraft.value.trim();
  if (!subnet) ipErrorMessage.value = '';

  if (!entry) return;
  if (!isValidAllowedIpEntry(entry)) {
    ipErrorMessage.value = isAnyAddressEntry(entry) ? t('invalidAnyIp') : t('invalidIp');
    return;
  }
  if (config.value.security.allowed_ips.includes(entry)) return;

  const previousSecurity = {
    allowed_origins: [...config.value.security.allowed_origins],
    allowed_ips: [...config.value.security.allowed_ips],
  };
  config.value.security.allowed_ips.push(entry);
  config.value.security.allowed_ips = normalizeAllowedIps(config.value.security.allowed_ips);
  if (!subnet) ipDraft.value = '';
  if (!(await persistWhitelistChanges(previousSecurity)) && !subnet) ipDraft.value = entry;
}

/** 从 IP 白名单移除一个用户添加项并立即保存。 */
async function removeAllowedIp(entry: string): Promise<void> {
  if (busy.value || !config.value) return;
  if (isFixedAllowedIp(entry)) {
    ipErrorMessage.value = t('loopbackFixed');
    return;
  }

  const previousSecurity = {
    allowed_origins: [...config.value.security.allowed_origins],
    allowed_ips: [...config.value.security.allowed_ips],
  };
  config.value.security.allowed_ips = normalizeAllowedIps(
    config.value.security.allowed_ips.filter((item) => item !== entry),
  );
  await persistWhitelistChanges(previousSecurity);
}

/** 格式化 RFC3339 时间用于展示。 */
function formatDateTime(value: string): string {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return value;

  return date.toLocaleString();
}

// 保留编号末尾的流水号，前缀按单元格可用宽度省略。
function jobParts(id: string) {
  const chars = Array.from(id);
  return chars.length > 10 ? [chars.slice(0, -6).join(''), chars.slice(-6).join('')] : [id];
}

function taskStatusIcon(status: string) {
  if (status === 'failed') return CircleX;
  if (status === 'completed') return CircleCheck;
  if (status === 'blocked' || status === 'unknown') return TriangleAlert;
  return null;
}

/** 返回任务状态标签。 */
function taskStatusLabel(status: TaskHistoryStatus): string {
  const labels: Record<UiLanguage, Record<TaskHistoryStatus, string>> = {
    'zh-CN': {
      queued: '已排队',
      downloading: '下载中',
      printing: '提交中',
      submitted: '已提交系统队列',
      completed: '系统队列已完成',
      failed: '失败',
      unknown: '无法确认后续状态',
      cancelled: '已取消',
    },
    en: {
      queued: 'Queued',
      downloading: 'Downloading',
      printing: 'Submitting',
      submitted: 'Submitted to system queue',
      completed: 'System queue completed',
      failed: 'Failed',
      unknown: 'Unable to confirm next status',
      cancelled: 'Cancelled',
    },
  };

  return labels[currentLanguage.value][status];
}

/** 返回任务来源标签。 */
function taskSourceLabel(source: TaskHistorySource): string {
  const labels: Record<UiLanguage, Record<TaskHistorySource, string>> = {
    'zh-CN': {
      web_socket: '网页',
      remote: '远程',
      test: '测试',
    },
    en: {
      web_socket: 'Web',
      remote: 'Remote',
      test: 'Test',
    },
  };

  return labels[currentLanguage.value][source];
}

/** 格式化字节数用于更新下载进度展示。 */
function formatBytes(value: number): string {
  if (value < 1024) return `${value} B`;
  const kib = value / 1024;
  if (kib < 1024) return `${kib.toFixed(1)} KB`;

  return `${(kib / 1024).toFixed(1)} MB`;
}

/** 格式化毫米尺寸，设置页用整数毫米展示。 */
function formatMillimeters(value: number): string {
  return Math.round(value).toString();
}

/** 生成纸张下拉项文案，避免尺寸型名称重复显示。 */
function formatPaperLabel(paper: PaperInfo): string {
  const sizeLabel = `${formatMillimeters(paper.width_mm)} x ${formatMillimeters(paper.height_mm)} mm`;
  if (/^\d+(?:\.\d+)? x \d+(?:\.\d+)? mm$/.test(paper.name)) {
    return sizeLabel;
  }

  return `${paper.name} · ${sizeLabel}`;
}

/** 检查是否有可用的桌面应用更新。 */
async function checkForUpdate(): Promise<void> {
  if (checkingUpdate.value || busy.value) return;
  updateStatus.value = 'checking';
  updateMessage.value = '';
  releaseUpdate();
  updateInfo.value = null;
  updateProgress.value = {
    downloadedBytes: 0,
    contentLength: null,
  };

  try {
    const update = await checkForAppUpdate();
    if (!update) {
      updateStatus.value = 'not-available';
      updateMessage.value = t('latestVersion');
      return;
    }

    availableUpdate.value = update;
    updateInfo.value = toUpdateInfo(update);
    updateStatus.value = 'available';
    updateMessage.value = `${t('updateAvailablePrefix')}${update.version}`;
  } catch (error) {
    updateStatus.value = 'error';
    updateMessage.value = error instanceof Error ? error.message : t('checkUpdateFailed');
  }
}

/** 下载并安装当前可用的更新。 */
async function installAvailableUpdate(): Promise<void> {
  if (busy.value || !availableUpdate.value) return;

  updateStatus.value = 'downloading';
  updateMessage.value = t('downloadingInstallingUpdate');
  updateProgress.value = {
    downloadedBytes: 0,
    contentLength: null,
  };

  try {
    updateProgress.value = await downloadAndInstallAppUpdate(availableUpdate.value, (progress) => {
      updateProgress.value = progress;
    });
    updateStatus.value = 'installed';
    updateMessage.value = t('updateInstalled');
  } catch (error) {
    updateStatus.value = 'error';
    updateMessage.value = error instanceof Error ? error.message : t('installUpdateFailed');
  }
}

/** 更新安装完成后重启应用。 */
async function restartAfterUpdate(): Promise<void> {
  if (busy.value) return;
  restarting.value = true;
  try {
    await relaunchApp();
  } catch (error) {
    restarting.value = false;
    updateStatus.value = 'error';
    updateMessage.value = error instanceof Error ? error.message : t('restartAppFailed');
  }
}

async function copyEnvironmentInfo(): Promise<void> {
  if (!currentAppVersion.value) return;
  successMessage.value = '';
  const info = `- ${os ?? 'OS -'}\n- PrintBridge v${currentAppVersion.value}\n- ${webviewLabel}`;
  try {
    await navigator.clipboard.writeText(info);
    manualCopyInfo.value = '';
    successMessage.value = t('environmentCopied');
  } catch {
    manualCopyInfo.value = info;
  }
}

/** 用默认浏览器打开项目仓库。 */
async function openGitHubRepository(): Promise<void> {
  try {
    await openUrl(GITHUB_REPOSITORY_URL);
  } catch (error) {
    updateStatus.value = 'error';
    updateMessage.value = error instanceof Error ? error.message : t('openGithubFailed');
  }
}

/** 用默认浏览器打开 GitHub Releases 页面。 */
async function openReleaseNotes(): Promise<void> {
  try {
    await openUrl(GITHUB_RELEASES_URL);
  } catch (error) {
    updateStatus.value = 'error';
    updateMessage.value = error instanceof Error ? error.message : t('openReleaseNotesFailed');
  }
}

async function loadCliIntegrationStatus(): Promise<void> {
  try {
    cliIntegrationStatus.value = await getCliIntegrationStatus();
  } catch (error) {
    errorMessage.value = error instanceof Error ? error.message : t('cliOperationFailed');
  }
}

async function changeCliIntegration(action: 'install' | 'uninstall'): Promise<void> {
  changingCliIntegration.value = true;
  errorMessage.value = '';
  successMessage.value = '';
  try {
    cliIntegrationStatus.value =
      action === 'install' ? await installCliIntegration() : await uninstallCliIntegration();
    successMessage.value = t(action === 'install' ? 'cliInstalled' : 'cliUninstalled');
  } catch (error) {
    errorMessage.value = error instanceof Error ? error.message : t('cliOperationFailed');
  } finally {
    changingCliIntegration.value = false;
  }
}

const busy = computed(
  () =>
    restarting.value ||
    saving.value ||
    savingProfiles.value ||
    savingWhitelist.value ||
    importingConfig.value ||
    exportingConfig.value ||
    installingUpdate.value ||
    changingCliIntegration.value ||
    clearingTaskHistory.value ||
    doctor.value?.exporting ||
    deviceStatus.value?.busy,
);
const closeRequest = ref<number | null>(null);
const closeDialog = ref(false);
const closeBlocked = ref(false);
watch(busy, () => {
  if (!busy.value) closeBlocked.value = false;
});
const closeError = ref('');
const closing = ref(false);
type WindowAction = { navigate: 'settings' | 'logs' } | { close: number };

function hasConfigDraft() {
  const draft = config.value;
  if (!draft) return false;
  return (['printing', 'app', 'service', 'remote'] as const).some(
    (key) => JSON.stringify(draft[key]) !== JSON.stringify(baseline[key]),
  );
}

function releaseUpdate() {
  const update = availableUpdate.value;
  availableUpdate.value = null;
  void update?.close().catch(() => {});
}

async function answerClose(close: boolean) {
  if (closeRequest.value === null || closing.value) return;
  closing.value = true;
  try {
    if (close) releaseUpdate();
    await invoke('resolve_main_close', { generation, request: closeRequest.value, close });
  } catch {
    errorMessage.value = t('closeFailed');
  } finally {
    closeDialog.value = false;
    closeRequest.value = null;
    closing.value = false;
  }
}

async function saveAndClose() {
  if (busy.value || closing.value) return;
  closeError.value = '';
  if (deviceStatus.value?.dirty && !(await deviceStatus.value.save())) {
    closeError.value = t('monitor.failedQuery');
    return;
  }
  if (hasConfigDraft()) {
    const result = await persistConfig();
    if (result === 'restarting') return;
    if (result === 'failed') {
      closeError.value = errorMessage.value;
      return;
    }
  }
  if (!hasConfigDraft() && !deviceStatus.value?.dirty) await answerClose(true);
}

function handleWindowAction(action: WindowAction) {
  if ('navigate' in action) {
    stopOnboarding(action.navigate === 'logs');
    activeTab.value = action.navigate;
    return;
  }
  if (closeRequest.value !== null) return;
  closeRequest.value = action.close;
  if (busy.value) {
    closeBlocked.value = true;
    void answerClose(false);
  } else if (hasConfigDraft() || deviceStatus.value?.dirty) {
    closeError.value = '';
    closeDialog.value = true;
  } else {
    void answerClose(true);
  }
}

onMounted(() => {
  if (generation !== undefined) {
    const channel = new Channel<WindowAction>(handleWindowAction);
    void invoke('main_ready', { generation, channel }).catch(() => {
      errorMessage.value = t('loadConfigFailed');
    });
  }
  void loadConfig();
  void loadAppVersion();
  void loadCliIntegrationStatus();
});
onBeforeUnmount(releaseUpdate);
</script>

<template>
  <Tabs as="main" class="pb-shell" orientation="vertical" v-model="activeTab">
    <aside class="pb-sidebar">
      <div class="pb-brand"><img :src="appIcon" alt="" />PrintBridge</div>
      <TabsList class="pb-nav" aria-label="PrintBridge">
        <TabsTrigger
          v-for="page in pages"
          :key="page.value"
          :value="page.value"
          :disabled="!config"
        >
          <component :is="page.icon" aria-hidden="true" />
          {{ t(page.label) }}
        </TabsTrigger>
      </TabsList>
      <button
        type="button"
        data-tour="app-status"
        data-testid="status-doctor-trigger"
        class="pb-status"
        :data-state="statusVariant"
        :title="t('doctor.open')"
        :aria-label="t('doctor.open')"
        :aria-description="[statusLabel, t('localPort'), servicePort || '—'].join(' ')"
        @click="doctorOpen = true"
      >
        <span>{{ statusLabel }}</span>
        <span>{{ t('localPort') }} {{ servicePort || '—' }}</span>
        <ChevronRight aria-hidden="true" />
      </button>
    </aside>
    <div
      class="pb-workspace"
      :class="{ 'pb-bounded-page': activeTab === 'logs' || activeTab === 'updates' }"
    >
      <header class="flex flex-wrap items-center justify-between gap-2">
        <h1 class="text-xl font-semibold">{{ pageTitle }}</h1>
        <div data-tour="config-transfer" class="flex flex-wrap items-center gap-2">
          <Button v-if="showsSaveButton" :disabled="!config || busy" @click="persistConfig">
            <Save class="size-4" />
            {{ saving ? t('saving') : t('save') }}
          </Button>
          <Button variant="outline" :disabled="!config || busy" @click="openExportDialog">
            <FileDown class="size-4" />
            {{ t('exportConfig') }}
          </Button>
          <Button variant="outline" :disabled="!config || busy" @click="openImportDialog">
            <FileUp class="size-4" />
            {{ t('importConfig') }}
          </Button>
        </div>
      </header>

      <div v-if="errorMessage || successMessage" class="grid gap-2 text-sm">
        <Alert
          v-if="errorMessage"
          variant="error"
          class="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-3"
        >
          <AlertDescription class="min-w-0 wrap-anywhere">
            {{ errorMessage }}
          </AlertDescription>
          <Button
            variant="ghost"
            size="icon-sm"
            class="shrink-0 text-destructive hover:bg-destructive/15 hover:text-destructive"
            :aria-label="t('closeError')"
            @click="dismissMessage('error')"
          >
            <X class="size-4" />
          </Button>
        </Alert>
        <Alert
          v-if="successMessage"
          variant="success"
          class="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-3"
        >
          <AlertDescription class="min-w-0 wrap-anywhere">
            {{ successMessage }}
          </AlertDescription>
          <Button
            variant="ghost"
            size="icon-sm"
            class="shrink-0 text-emerald-800 hover:bg-emerald-500/15 hover:text-emerald-900 dark:text-emerald-200 dark:hover:text-emerald-100"
            :aria-label="t('closeSuccess')"
            @click="dismissMessage('success')"
          >
            <X class="size-4" />
          </Button>
        </Alert>
      </div>

      <Card v-if="loadingConfig">
        <CardContent class="py-12 text-center text-sm text-muted-foreground">
          {{ t('loadingSettings') }}
        </CardContent>
      </Card>

      <Button v-else-if="!config" variant="outline" @click="loadConfig">{{
        t('retryRead')
      }}</Button>
      <template v-else-if="config">
        <TabsContent v-show="activeTab === 'settings'" force-mount value="settings">
          <Card>
            <CardContent class="grid" :class="config.printing.bitmap_printers ? 'gap-2' : 'gap-4'">
              <div data-tour="print-settings" class="grid gap-3">
                <div
                  class="grid grid-cols-2 gap-2 md:grid-cols-[minmax(0,1fr)_auto_auto] md:items-end"
                >
                  <div class="col-span-2 grid gap-2 md:col-span-1">
                    <Label for="default-printer"
                      ><Printer aria-hidden="true" class="pb-field-icon" />{{
                        t('defaultPrinter')
                      }}</Label
                    >
                    <Select
                      :model-value="selectedPrinter"
                      @update:model-value="selectedPrinter = String($event)"
                    >
                      <SelectTrigger id="default-printer" class="w-full">
                        <SelectValue
                          :placeholder="loadingPrinters ? t('loading') : t('selectPrinter')"
                        />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem
                          v-for="printer in printers"
                          :key="printer.name"
                          :value="printer.name"
                        >
                          {{ printer.name
                          }}{{ printer.is_default ? ` (${t('systemDefault')})` : '' }}
                        </SelectItem>
                      </SelectContent>
                    </Select>
                  </div>
                  <Button
                    class="whitespace-nowrap"
                    variant="outline"
                    :disabled="loadingPrinters"
                    @click="refreshPrinters"
                  >
                    <RefreshCw class="size-4" :class="{ 'animate-spin': loadingPrinters }" />
                    {{ t('refresh') }}
                  </Button>
                  <Button
                    class="whitespace-nowrap"
                    variant="outline"
                    :title="t('testPrintHint')"
                    :aria-description="t('testPrintHint')"
                    :disabled="!canTestPrint || testingPrint"
                    @click="showTestPrintDialog = true"
                  >
                    <Printer class="size-4" />
                    {{ testingPrint ? t('submitting') : t('testPrint') }}
                  </Button>
                </div>
                <p v-if="printerError" role="alert" class="text-xs text-destructive">
                  {{ printerError }}
                </p>
                <p v-if="suggestedPrinter" role="status" class="text-xs text-muted-foreground">
                  {{ t('suggestedPrinter', { name: suggestedPrinter }) }}
                </p>

                <div
                  class="grid grid-cols-2 items-start gap-4 md:grid-cols-[minmax(0,1.35fr)_minmax(140px,0.45fr)_minmax(140px,0.45fr)]"
                >
                  <div class="col-span-2 grid gap-2 md:col-span-1">
                    <Label for="default-paper"
                      ><FileText aria-hidden="true" class="pb-field-icon" />{{
                        t('defaultPaper')
                      }}</Label
                    >
                    <Select
                      :model-value="selectedPaper"
                      @update:model-value="selectedPaper = String($event)"
                    >
                      <SelectTrigger id="default-paper" class="w-full">
                        <SelectValue :placeholder="t('selectPaper')" />
                      </SelectTrigger>
                      <SelectContent>
                        <SelectItem value="custom"> {{ t('customSize') }} </SelectItem>
                        <SelectItem v-for="paper in papers" :key="paper.id" :value="paper.id">
                          {{ formatPaperLabel(paper) }}
                        </SelectItem>
                      </SelectContent>
                    </Select>
                    <div class="flex items-center justify-between gap-2">
                      <span v-if="paperError" role="alert" class="text-xs text-destructive">{{
                        paperError
                      }}</span>
                      <span v-else class="text-xs text-muted-foreground">
                        {{
                          loadingPapers
                            ? t('loadingPapers')
                            : papers.length
                              ? t('paperListReady')
                              : t('paperListEmpty')
                        }}
                      </span>
                      <Button
                        v-if="selectedPrinter"
                        variant="outline"
                        size="sm"
                        :disabled="loadingPapers"
                        @click="refreshPapers"
                      >
                        {{ paperError ? t('retryRead') : t('refreshPapers') }}
                      </Button>
                    </div>
                  </div>
                  <div class="grid gap-2">
                    <Label for="paper-width">{{ t('widthMm') }}</Label>
                    <Input
                      id="paper-width"
                      type="number"
                      min="1"
                      step="0.1"
                      :model-value="
                        config.printing.default_paper?.width_mm ?? DEFAULT_PAPER.width_mm
                      "
                      @update:model-value="setPaperDimension('width_mm', $event)"
                    />
                  </div>
                  <div class="grid gap-2">
                    <Label for="paper-height">{{ t('heightMm') }}</Label>
                    <Input
                      id="paper-height"
                      type="number"
                      min="1"
                      step="0.1"
                      :model-value="
                        config.printing.default_paper?.height_mm ?? DEFAULT_PAPER.height_mm
                      "
                      @update:model-value="setPaperDimension('height_mm', $event)"
                    />
                  </div>
                </div>
              </div>

              <Separator />

              <div class="flex items-center justify-between gap-3">
                <Label for="track-jobs"
                  ><History aria-hidden="true" class="pb-field-icon" />{{
                    t('monitor.track')
                  }}</Label
                ><Switch id="track-jobs" v-model="config.printing.track_jobs" />
              </div>
              <DeviceStatus
                ref="deviceStatus"
                :printers="printers"
                :default-printer="selectedPrinter"
              />
              <Separator />
              <template v-if="config.printing.bitmap_printers">
                <PrinterCompatibility
                  v-model="config.printing.bitmap_printers"
                  :printers="printers"
                  :default-printer="selectedPrinter"
                />
                <Separator />
              </template>

              <div data-tour="service-settings" class="grid gap-4 md:grid-cols-2">
                <div class="grid gap-2">
                  <Label for="service-port"
                    ><EthernetPort aria-hidden="true" class="pb-field-icon" />{{
                      t('localPort')
                    }}</Label
                  >
                  <Input
                    id="service-port"
                    type="number"
                    :min="MIN_SERVICE_PORT"
                    :max="MAX_SERVICE_PORT"
                    :model-value="config.service.port"
                    @update:model-value="setPort"
                  />
                  <p v-if="hasPendingPortChange" class="text-xs text-muted-foreground">
                    {{ t('portPendingPrefix') }} {{ activePort }}{{ t('portPendingSuffix') }}
                  </p>
                </div>
                <div class="grid gap-2">
                  <Label for="autostart"
                    ><Power aria-hidden="true" class="pb-field-icon" />{{ t('autostart') }}</Label
                  >
                  <div class="flex min-h-9 items-center justify-between gap-3">
                    <p class="text-xs text-muted-foreground">{{ t('autostartHint') }}</p>
                    <Switch id="autostart" v-model="config.app.autostart" />
                  </div>
                </div>
              </div>

              <Separator />

              <div data-tour="preferences-cli" class="grid gap-3">
                <div class="pb-preferences grid gap-3 rounded-md border px-3 py-2">
                  <div class="grid gap-2">
                    <div class="flex flex-wrap items-baseline gap-x-2">
                      <Label>{{ t('appearance') }}</Label>
                      <span id="appearance-hint" class="text-xs text-muted-foreground">{{
                        t('appliesNow')
                      }}</span>
                    </div>
                    <div
                      class="grid w-full grid-cols-3 gap-1 rounded-lg border bg-muted/40 p-1"
                      role="group"
                      :aria-label="t('appearance')"
                      aria-describedby="appearance-hint"
                    >
                      <button
                        type="button"
                        :class="themeOptionClass('system')"
                        :aria-pressed="themeMode === 'system'"
                        @click="themeMode = 'system'"
                      >
                        <Monitor class="size-4" />
                        <span>{{ t('system') }}</span>
                      </button>
                      <button
                        type="button"
                        :class="themeOptionClass('light')"
                        :aria-pressed="themeMode === 'light'"
                        @click="themeMode = 'light'"
                      >
                        <Sun class="size-4" />
                        <span>{{ t('light') }}</span>
                      </button>
                      <button
                        type="button"
                        :class="themeOptionClass('dark')"
                        :aria-pressed="themeMode === 'dark'"
                        @click="themeMode = 'dark'"
                      >
                        <Moon class="size-4" />
                        <span>{{ t('dark') }}</span>
                      </button>
                    </div>
                  </div>
                  <div class="grid gap-2">
                    <div class="flex flex-wrap items-baseline gap-x-2">
                      <Label>{{ t('language') }}</Label>
                      <span id="language-hint" class="text-xs text-muted-foreground">{{
                        t('saveToKeep')
                      }}</span>
                    </div>
                    <div
                      class="grid w-full grid-cols-2 gap-1 rounded-lg border bg-muted/40 p-1"
                      role="group"
                      :aria-label="t('language')"
                      aria-describedby="language-hint"
                    >
                      <button
                        type="button"
                        :class="languageOptionClass('zh-CN')"
                        :aria-pressed="currentLanguage === 'zh-CN'"
                        @click="setLanguage('zh-CN')"
                      >
                        <span>{{ t('chinese') }}</span>
                      </button>
                      <button
                        type="button"
                        :class="languageOptionClass('en')"
                        :aria-pressed="currentLanguage === 'en'"
                        @click="setLanguage('en')"
                      >
                        <span>{{ t('english') }}</span>
                      </button>
                    </div>
                  </div>
                </div>

                <CliIntegrationRow
                  v-if="cliIntegrationStatus"
                  :status="cliIntegrationStatus"
                  :loading="changingCliIntegration"
                  @install="changeCliIntegration('install')"
                  @uninstall="changeCliIntegration('uninstall')"
                />
              </div>
            </CardContent>
          </Card>
        </TabsContent>

        <TabsContent value="profiles">
          <PrintProfiles
            v-if="config"
            :profiles="savedProfiles"
            :windows="!!config.printing.bitmap_printers"
            :persist="persistProfiles"
          />
        </TabsContent>
        <TabsContent value="remote">
          <Card>
            <CardContent
              data-tour="remote-settings"
              class="grid items-start gap-5 pt-2 md:grid-cols-2"
            >
              <section class="grid min-w-0 gap-3" aria-labelledby="remote-title">
                <div class="flex flex-wrap items-center gap-3">
                  <h2 id="remote-title">
                    <Label class="text-base font-semibold" for="remote-enabled">{{
                      t('enableRemoteTasks')
                    }}</Label>
                  </h2>
                  <Switch id="remote-enabled" v-model="config.remote.enabled" />
                  <span v-if="!config.remote.enabled" class="text-xs text-muted-foreground">{{
                    t('remoteOff')
                  }}</span>
                </div>
                <div class="flex items-center justify-between gap-3">
                  <Label for="detail-report" class="leading-5">{{ t('monitor.report') }}</Label
                  ><Switch id="detail-report" v-model="config.printing.report_job_status" />
                </div>
                <div class="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-2">
                  <Label for="remote-url">{{ t('taskUrl') }}</Label>
                  <Input
                    id="remote-url"
                    class="col-span-2"
                    type="url"
                    placeholder="https://api.example.com/print-task"
                    :model-value="config.remote.endpoint_url ?? ''"
                    @update:model-value="setRemoteString('endpoint_url', $event)"
                  />
                  <Button
                    class="col-start-2 row-start-1 h-8 whitespace-nowrap"
                    variant="outline"
                    :disabled="!config.remote.enabled || testingRemote"
                    @click="handleTestRemoteConnection"
                  >
                    <RefreshCw class="size-4" :class="{ 'animate-spin': testingRemote }" />
                    {{ testingRemote ? t('testing') : t('testConnection') }}
                  </Button>
                </div>

                <div class="grid gap-2">
                  <Label for="remote-token">Authorization Bearer Token</Label>
                  <Input
                    id="remote-token"
                    type="password"
                    autocomplete="off"
                    :model-value="config.remote.bearer_token ?? ''"
                    @update:model-value="setRemoteString('bearer_token', $event)"
                  />
                </div>

                <h3 class="mt-1 border-t pt-3 text-sm font-semibold">{{ t('devicePolling') }}</h3>
                <div class="grid gap-2">
                  <Label for="remote-device-id">{{ t('deviceId') }}</Label>
                  <div class="flex gap-2">
                    <Input
                      id="remote-device-id"
                      class="min-w-0 flex-1"
                      :model-value="config.remote.device_id ?? ''"
                      @update:model-value="setRemoteString('device_id', $event)"
                    />
                    <Button
                      class="whitespace-nowrap"
                      variant="outline"
                      type="button"
                      @click="generateRemoteDeviceId"
                    >
                      <Shuffle class="size-4" />
                      {{ t('randomGenerate') }}
                    </Button>
                  </div>
                </div>
                <div class="grid gap-2">
                  <Label for="remote-device-name">{{ t('deviceName') }}</Label>
                  <Input
                    id="remote-device-name"
                    :model-value="config.remote.device_name ?? ''"
                    @update:model-value="setRemoteString('device_name', $event)"
                  />
                </div>

                <div class="grid gap-4 md:grid-cols-2">
                  <div class="grid gap-2">
                    <Label for="remote-poll-interval">{{ t('pollIntervalSeconds') }}</Label>
                    <Input
                      id="remote-poll-interval"
                      type="number"
                      :min="MIN_REMOTE_POLL_INTERVAL_SECONDS"
                      :model-value="config.remote.poll_interval_seconds"
                      @update:model-value="setRemoteNumber('poll_interval_seconds', $event)"
                    />
                  </div>
                  <div class="grid gap-2">
                    <Label for="remote-max-retries">{{ t('reportRetries') }}</Label>
                    <Input
                      id="remote-max-retries"
                      type="number"
                      :min="MIN_REMOTE_MAX_REPORT_RETRIES"
                      :model-value="config.remote.max_report_retries"
                      @update:model-value="setRemoteNumber('max_report_retries', $event)"
                    />
                  </div>
                </div>
              </section>
              <HeartbeatSettings v-model="config.remote.heartbeat" :config="config" />
            </CardContent>
          </Card>
        </TabsContent>

        <TabsContent value="website-whitelist">
          <Card>
            <CardContent data-tour="website-whitelist" class="grid gap-4 pt-6">
              <form class="flex items-start gap-2" @submit.prevent="addOrigin">
                <div class="grid flex-1 gap-1">
                  <Input
                    v-model="originDraft"
                    :aria-label="t('websiteWhitelist')"
                    placeholder="https://example.com"
                    autocomplete="off"
                    :aria-invalid="originErrorMessage ? 'true' : 'false'"
                  />
                  <p v-if="originErrorMessage" class="text-xs text-destructive">
                    {{ originErrorMessage }}
                  </p>
                </div>
                <Button type="submit" :disabled="busy"> {{ t('add') }} </Button>
              </form>
              <p class="text-xs text-muted-foreground">{{ t('whitelistHint') }}</p>
              <div class="pb-allowlist grid gap-2">
                <div
                  v-for="origin in config.security.allowed_origins"
                  :key="origin"
                  class="flex items-center justify-between gap-3 rounded-md border px-3 py-2 text-sm"
                >
                  <span class="min-w-0 wrap-anywhere">{{ origin }}</span>
                  <Button
                    variant="ghost"
                    size="icon-sm"
                    :aria-label="t('deleteOrigin')"
                    :disabled="busy"
                    @click="removeOrigin(origin)"
                  >
                    <Trash2 class="size-4" />
                  </Button>
                </div>
                <p
                  v-if="config.security.allowed_origins.length === 0"
                  class="rounded-md border border-dashed px-3 py-6 text-center text-sm text-muted-foreground"
                >
                  {{ t('noWhitelistOrigins') }}
                </p>
              </div>
            </CardContent>
          </Card>
        </TabsContent>

        <TabsContent value="ip-whitelist">
          <Card>
            <CardContent data-tour="ip-whitelist" class="grid gap-4 pt-6">
              <LocalNetworks
                :allowed-ips="config.security.allowed_ips"
                :busy="busy"
                @allow="addAllowedIp"
              />
              <form class="flex items-start gap-2" @submit.prevent="addAllowedIp()">
                <div class="grid flex-1 gap-1">
                  <Input
                    v-model="ipDraft"
                    :aria-label="t('ipWhitelist')"
                    :placeholder="t('ipPlaceholder')"
                    autocomplete="off"
                    :aria-invalid="ipErrorMessage ? 'true' : 'false'"
                  />
                  <p v-if="ipErrorMessage" class="text-xs text-destructive">
                    {{ ipErrorMessage }}
                  </p>
                </div>
                <Button type="submit" :disabled="busy"> {{ t('add') }} </Button>
              </form>
              <p class="text-xs text-muted-foreground">{{ t('whitelistHint') }}</p>
              <div class="pb-allowlist grid gap-2">
                <div
                  v-for="entry in config.security.allowed_ips"
                  :key="entry"
                  class="flex items-center justify-between gap-3 rounded-md border px-3 py-2 text-sm"
                >
                  <span class="min-w-0 wrap-anywhere">{{ entry }}</span>
                  <Button
                    v-if="!isFixedAllowedIp(entry)"
                    variant="ghost"
                    size="icon-sm"
                    :aria-label="t('deleteIpWhitelist')"
                    :disabled="busy"
                    @click="removeAllowedIp(entry)"
                  >
                    <Trash2 class="size-4" />
                  </Button>
                  <Badge v-else variant="secondary"> {{ t('default') }} </Badge>
                </div>
              </div>
            </CardContent>
          </Card>
        </TabsContent>

        <TabsContent value="updates" class="flex min-h-0 flex-col">
          <div data-tour="about" class="flex min-h-0 flex-col">
            <Card class="min-h-0">
              <CardContent class="flex min-h-0 flex-col gap-5 p-5">
                <div class="grid gap-4">
                  <div class="flex min-w-0 items-start gap-3">
                    <img :src="appIcon" alt="" class="mt-1 size-10 rounded-md" />
                    <div class="min-w-0">
                      <div class="flex flex-wrap items-center gap-2">
                        <h3 class="text-xl font-semibold tracking-normal">PrintBridge</h3>
                        <Badge variant="outline">{{ appVersionLabel }}</Badge>
                        <Badge variant="outline" class="select-text">{{ webviewLabel }}</Badge>
                      </div>
                      <p class="mt-2 text-sm text-muted-foreground">{{ t('aboutDescription') }}</p>
                    </div>
                  </div>

                  <div class="flex flex-wrap gap-2">
                    <Button class="pb-about-link" variant="outline" @click="replayOnboarding">
                      <CircleHelp class="size-4" />
                      {{ t('replayOnboarding') }}
                    </Button>
                    <Button
                      class="pb-about-link"
                      variant="outline"
                      :disabled="!currentAppVersion"
                      @click="copyEnvironmentInfo"
                    >
                      <Copy class="size-4" />
                      {{ t('copyEnvironment') }}
                    </Button>
                    <Button class="pb-about-link" variant="outline" @click="openGitHubRepository">
                      <ExternalLink class="size-4" />
                      GitHub
                    </Button>
                    <Button class="pb-about-link" variant="outline" @click="openReleaseNotes">
                      <ExternalLink class="size-4" />
                      {{ t('releaseNotes') }}
                    </Button>
                    <Button
                      variant="outline"
                      :disabled="checkingUpdate || busy"
                      @click="checkForUpdate"
                    >
                      <RefreshCw class="size-4" :class="{ 'animate-spin': checkingUpdate }" />
                      {{ checkingUpdate ? t('checking') : t('checkUpdates') }}
                    </Button>
                    <Button
                      v-if="availableUpdate && updateStatus !== 'installed'"
                      :disabled="busy"
                      @click="installAvailableUpdate"
                    >
                      <Download class="size-4" />
                      {{ updateButtonLabel }}
                    </Button>
                    <Button
                      v-if="updateStatus === 'installed'"
                      variant="outline"
                      :disabled="busy"
                      @click="restartAfterUpdate"
                    >
                      <RotateCw class="size-4" />
                      {{ t('restartApp') }}
                    </Button>
                  </div>
                </div>

                <Alert v-if="manualCopyInfo" variant="error">
                  <label class="grid gap-2">
                    {{ t('copyEnvironmentFailed') }}
                    <Textarea
                      readonly
                      rows="3"
                      :model-value="manualCopyInfo"
                      @focus="($event.target as HTMLTextAreaElement).select()"
                    />
                  </label>
                </Alert>

                <div
                  class="rounded-md border px-4 py-3 text-sm"
                  :class="{
                    'border-primary/40 bg-primary/10 text-primary': updateStatus === 'available',
                    'border-destructive/30 bg-destructive/10 text-destructive':
                      updateStatus === 'error',
                    'bg-muted/40 text-muted-foreground':
                      updateStatus !== 'available' && updateStatus !== 'error',
                  }"
                >
                  <span v-if="updateStatus === 'available'">
                    {{ t('updateAvailablePrefix') }}{{ availableUpdateVersion }}
                  </span>
                  <span v-else-if="updateMessage">{{ updateMessage }}</span>
                  <span v-else>{{ t('updateStatusIdle') }}</span>
                </div>

                <div v-if="installingUpdate" class="grid gap-2">
                  <div class="h-2 overflow-hidden rounded-full bg-muted">
                    <div
                      class="h-full rounded-full bg-primary"
                      :style="{ width: `${updateProgressPercent}%` }"
                    />
                  </div>
                  <p class="text-xs text-muted-foreground">
                    {{ updateProgressText }}
                  </p>
                </div>

                <div v-if="updateInfo?.body" class="flex min-h-0 flex-col gap-2">
                  <Label id="update-notes-title">{{ t('updateNotes') }}</Label>
                  <div
                    role="region"
                    aria-labelledby="update-notes-title"
                    tabindex="0"
                    class="overflow-y-auto overscroll-contain wrap-anywhere whitespace-pre-wrap rounded-md border bg-muted/20 px-3 py-2 text-sm"
                  >
                    {{ updateInfo.body }}
                  </div>
                </div>
              </CardContent>
            </Card>
          </div>
        </TabsContent>

        <TabsContent value="logs" class="flex min-h-0 flex-col">
          <Card data-tour="task-history" class="min-h-0 flex-1">
            <CardHeader class="flex flex-row items-center justify-between pb-3">
              <CardTitle class="text-base"> {{ t('printTasks') }} </CardTitle>
              <div class="flex items-center gap-2">
                <Button
                  variant="outline"
                  size="sm"
                  :disabled="loadingTaskHistory || clearingTaskHistory"
                  @click="refreshTaskHistory()"
                >
                  <RefreshCw class="size-4" :class="{ 'animate-spin': loadingTaskHistory }" />
                  {{ t('refresh') }}
                </Button>
                <Button
                  :variant="confirmingClearTaskHistory ? 'destructive' : 'outline'"
                  size="sm"
                  :disabled="loadingTaskHistory || clearingTaskHistory || taskHistory.length === 0"
                  @click="handleClearTaskHistory"
                >
                  <Trash2 class="size-4" />
                  {{ confirmingClearTaskHistory ? t('confirmClear') : t('clear') }}
                </Button>
              </div>
            </CardHeader>
            <CardContent class="flex min-h-0 flex-1 flex-col">
              <p v-if="historyError" role="alert" class="text-sm text-destructive">
                {{ historyError }}
              </p>
              <div
                ref="taskList"
                class="pb-tasks min-h-0 overflow-auto rounded-md border bg-background"
                @scroll.passive="onTaskScroll"
              >
                <Table class="table-fixed">
                  <TableHeader>
                    <TableRow>
                      <TableHead class="w-[15%]"> {{ t('time') }} </TableHead>
                      <TableHead class="w-[20%]"> {{ t('status') }} </TableHead>
                      <TableHead class="w-[9%]"> {{ t('source') }} </TableHead>
                      <TableHead class="w-[14%]">{{ t('jobId') }}</TableHead>
                      <TableHead class="w-[17%]"> {{ t('printer') }} </TableHead>
                      <TableHead> {{ t('message') }} </TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    <TableEmpty v-if="taskHistory.length === 0" :colspan="6">
                      {{ loadingTaskHistory ? t('loadingTasks') : t('noTasks') }}
                    </TableEmpty>
                    <TableRow
                      v-for="entry in taskHistory"
                      v-else
                      :key="entry.row_key"
                      :data-task-key="entry.row_key"
                      class="cursor-pointer"
                      tabindex="0"
                      aria-haspopup="dialog"
                      @keydown.enter.prevent="selectTask(entry.row_key)"
                      @keydown.space.prevent="selectTask(entry.row_key)"
                      :class="{ 'bg-muted/60': selectedTaskJobId === entry.row_key }"
                      @click="selectTask(entry.row_key)"
                    >
                      <TableCell class="whitespace-nowrap text-muted-foreground">
                        {{ formatDateTime(entry.updated_at) }}
                      </TableCell>
                      <TableCell>
                        <Badge
                          variant="outline"
                          :data-status="entry.tracking?.status ?? entry.current_status"
                        >
                          <component
                            :is="taskStatusIcon(entry.tracking?.status ?? entry.current_status)"
                            aria-hidden="true"
                          />
                          {{
                            entry.tracking
                              ? t('monitor.' + entry.tracking.status)
                              : taskStatusLabel(entry.current_status)
                          }}
                        </Badge>
                      </TableCell>
                      <TableCell class="whitespace-nowrap text-muted-foreground">
                        {{ taskSourceLabel(entry.source) }}
                      </TableCell>
                      <TableCell class="font-mono text-xs" :title="entry.job_id">
                        <span class="flex whitespace-nowrap" dir="ltr">
                          <span
                            v-for="(part, i) in jobParts(entry.job_id)"
                            :key="i"
                            :class="i === 0 ? 'truncate' : 'shrink-0'"
                            >{{ part }}</span
                          >
                        </span>
                      </TableCell>
                      <TableCell class="max-w-[150px] truncate text-muted-foreground">
                        {{ entry.printer_name ?? '-' }}
                      </TableCell>
                      <TableCell class="whitespace-normal wrap-anywhere">
                        <div class="flex items-center justify-between gap-1">
                          <div class="min-w-0">
                            <TrackingSummary v-if="entry.tracking" :event="entry.tracking" />
                            <template v-else>{{ entry.current_message ?? '-' }}</template>
                          </div>
                          <ChevronRight
                            aria-hidden="true"
                            class="size-4 shrink-0 text-muted-foreground"
                          />
                        </div>
                      </TableCell>
                    </TableRow>
                  </TableBody>
                </Table>
                <Button
                  v-if="taskCursor"
                  variant="ghost"
                  class="w-full"
                  :disabled="
                    loadingTaskHistory || clearingTaskHistory || confirmingClearTaskHistory
                  "
                  @click="loadMoreTasks"
                >
                  {{ loadingTaskHistory ? t('loadingTasks') : t('loadMoreTasks') }}
                </Button>
              </div>

              <DesktopDialog v-if="selectedTask" @cancel="selectedTaskJobId = null">
                <div
                  class="max-w-xl rounded-xl border bg-popover p-5 text-popover-foreground shadow-lg"
                >
                  <div class="flex items-center justify-between">
                    <DialogTitle class="font-semibold">{{ t('taskDetails') }}</DialogTitle>
                    <DialogClose as-child>
                      <Button variant="ghost" size="icon-sm" :aria-label="t('closeDetails')"
                        ><X
                      /></Button>
                    </DialogClose>
                  </div>
                  <DialogDescription class="mt-2 grid gap-1 border-b pb-3 text-sm wrap-anywhere">
                    <span class="font-mono">{{ selectedTask.job_id }}</span>
                    <template v-if="selectedTask.profile">
                      <strong
                        >{{ selectedTask.profile.name }} · {{ selectedTask.profile.id }}</strong
                      >
                      <ProfileSettings
                        v-if="selectedTask.profile.paper"
                        :profile="selectedTask.profile"
                        :windows="!!config?.printing.bitmap_printers"
                      />
                    </template>
                    <span v-if="selectedTask.profile"
                      >{{ selectedTask.profile.printer_name
                      }}<template v-if="selectedTask.profile.paper">
                        · {{ selectedTask.copies }} {{ t('copiesUnit') }}</template
                      ></span
                    >
                    <span v-else
                      >{{ selectedTask.printer_name ?? '-' }} ·
                      {{ selectedTask.paper_name ?? '-' }} · {{ selectedTask.copies ?? '-' }}
                      {{ t('copiesUnit') }}</span
                    >
                    <span
                      >{{ formatDateTime(selectedTask.updated_at) }} ·
                      {{ taskSourceLabel(selectedTask.source) }} ·
                      {{ taskStatusLabel(selectedTask.current_status) }}</span
                    >
                    <span
                      :class="{
                        'font-medium text-destructive': selectedTask.current_status === 'failed',
                      }"
                      >{{ selectedTask.current_message }}</span
                    >
                  </DialogDescription>
                  <div class="wrap-anywhere">
                    <p v-if="taskError" role="alert" class="py-3 text-sm text-destructive">
                      {{ taskError }}
                    </p>
                    <div
                      v-else-if="loadingTaskEvents"
                      class="px-3 py-8 text-sm text-muted-foreground"
                    >
                      {{ t('loadingStatus') }}
                    </div>
                    <div v-else-if="observations.length" class="grid gap-3 p-3">
                      <p
                        v-for="failure in selectedTaskEvents.filter(
                          (e) => e.status === 'failed' && e.message,
                        )"
                        :key="failure.id"
                        class="wrap-anywhere text-destructive"
                      >
                        {{ failure.message }}
                      </p>
                      <TrackingSummary
                        v-for="event in observations"
                        :key="event.event_id"
                        :event="event"
                      />
                    </div>
                    <div
                      v-else-if="selectedTaskEvents.length === 0"
                      class="px-3 py-8 text-sm text-muted-foreground"
                    >
                      {{ t('noStatusRecords') }}
                    </div>
                    <div v-else class="grid gap-3 p-3">
                      <div
                        v-for="event in selectedTaskEvents"
                        :key="event.id"
                        class="grid min-w-0 grid-cols-1 gap-1 border-l-2 border-muted-foreground/30 pl-3"
                      >
                        <div class="flex flex-wrap items-center gap-2">
                          <Badge variant="outline">
                            {{ taskStatusLabel(event.status) }}
                          </Badge>
                          <span class="text-xs text-muted-foreground">
                            {{ formatDateTime(event.occurred_at) }}
                          </span>
                        </div>
                        <div class="wrap-anywhere text-sm">
                          {{ event.message ?? '-' }}
                        </div>
                      </div>
                    </div>
                  </div>
                </div>
              </DesktopDialog>
            </CardContent>
          </Card>
        </TabsContent>
      </template>

      <DesktopDialog
        v-if="showTestPrintDialog && config?.printing.default_paper"
        @cancel="showTestPrintDialog = false"
      >
        <div
          class="grid max-w-md gap-3 rounded-xl border bg-popover p-5 text-popover-foreground shadow-lg"
        >
          <div>
            <DialogTitle class="font-semibold">{{ t('testPrint') }}</DialogTitle>
            <DialogDescription class="mt-1 text-sm wrap-anywhere text-muted-foreground">
              {{ selectedPrinter }} · {{ config.printing.default_paper.width_mm }} ×
              {{ config.printing.default_paper.height_mm }} mm
            </DialogDescription>
          </div>
          <Button
            v-for="continuous in [false, true]"
            :key="String(continuous)"
            variant="outline"
            class="h-auto justify-start gap-3 p-3 text-left whitespace-normal"
            @click="handleTestPrint(continuous)"
          >
            <component :is="continuous ? Crosshair : FileText" aria-hidden="true" />
            <span class="grid gap-1">
              {{ t(continuous ? 'continuousTestPrint' : 'standardTestPrint') }}
              <span class="font-normal text-muted-foreground">
                {{ t(continuous ? 'continuousTestHint' : 'standardTestHint') }}
              </span>
            </span>
          </Button>
          <Button class="justify-self-end" variant="ghost" @click="showTestPrintDialog = false">
            {{ t('cancel') }}
          </Button>
        </div>
      </DesktopDialog>

      <DesktopDialog
        v-if="showExportDialog"
        :busy="exportingConfig"
        @cancel="showExportDialog = false"
      >
        <Card class="max-w-lg gap-4">
          <CardHeader>
            <DialogTitle class="text-base font-semibold">{{ t('exportConfig') }}</DialogTitle>
          </CardHeader>
          <CardContent class="grid gap-4">
            <fieldset class="grid gap-2 text-sm">
              <legend class="mb-2 font-semibold">{{ t('pf.title') }}</legend>
              <label class="flex items-center gap-2"
                ><input type="checkbox" v-model="exportOptions.profiles" />{{
                  t('pf.all', { count: config?.printing.profiles?.length ?? 0 })
                }}</label
              >
            </fieldset>
            <div class="grid gap-4 sm:grid-cols-2">
              <fieldset class="grid content-start gap-3">
                <legend class="mb-3 text-sm font-semibold">{{ t('exportLocal') }}</legend>
                <label class="flex items-center gap-2 text-sm">
                  <input v-model="exportOptions.service_port" type="checkbox" />
                  {{ t('localPort') }}
                </label>
                <label class="flex items-center gap-2 text-sm">
                  <input v-model="exportOptions.allowed_origins" type="checkbox" />
                  {{ t('websiteWhitelist') }}
                </label>
                <label class="flex items-center gap-2 text-sm">
                  <input v-model="exportOptions.allowed_ips" type="checkbox" />
                  {{ t('ipWhitelist') }}
                </label>
                <label class="flex items-center gap-2 text-sm">
                  <input v-model="exportOptions.heartbeat" type="checkbox" />{{ t('hb.title') }}
                </label>
              </fieldset>
              <fieldset class="grid content-start gap-3">
                <legend class="mb-3 text-sm font-semibold">{{ t('remoteTasks') }}</legend>
                <label class="flex items-center gap-2 text-sm">
                  <input v-model="exportOptions.remote_enabled" type="checkbox" />
                  {{ t('remoteTaskSwitch') }}
                </label>
                <label class="flex items-center gap-2 text-sm">
                  <input v-model="exportOptions.remote_endpoint_url" type="checkbox" />
                  {{ t('remoteTaskUrl') }}
                </label>
                <label class="flex items-center gap-2 text-sm">
                  <input v-model="exportOptions.remote_poll_interval_seconds" type="checkbox" />
                  {{ t('pollInterval') }}
                </label>
                <label class="flex items-center gap-2 text-sm">
                  <input v-model="exportOptions.remote_max_report_retries" type="checkbox" />
                  {{ t('reportRetries') }}
                </label>
              </fieldset>
            </div>
            <fieldset
              class="grid gap-2 rounded-lg bg-muted/60 p-3"
              aria-labelledby="export-credentials"
            >
              <h3 id="export-credentials" class="text-sm font-semibold">{{ t('credentials') }}</h3>
              <p class="text-sm text-muted-foreground" role="status">
                {{
                  selectedTokenCount
                    ? t('exportSensitive', { count: selectedTokenCount })
                    : t('exportNoTokens')
                }}
              </p>
              <label class="flex items-center gap-2 text-sm">
                <input v-model="exportOptions.remote_bearer_token" type="checkbox" />
                {{ t('remoteTaskAuthorizationToken') }}
              </label>
              <label
                class="flex items-center gap-2 text-sm"
                :class="{ 'text-muted-foreground': !exportOptions.heartbeat }"
              >
                <input
                  v-model="exportOptions.heartbeat_token"
                  :disabled="!exportOptions.heartbeat"
                  type="checkbox"
                />{{ t('hb.token') }}
              </label>
            </fieldset>
            <div class="grid gap-2">
              <Label for="export-password">{{ t('password') }}</Label>
              <Input id="export-password" v-model="exportPassword" type="password" />
            </div>

            <Alert v-if="showEmptyPasswordTokenConfirm" variant="warning">
              <AlertDescription>
                {{ t('exportEmptyPasswordWarning') }}
              </AlertDescription>
            </Alert>

            <div class="flex flex-wrap justify-end gap-2">
              <Button
                variant="outline"
                :disabled="exportingConfig"
                @click="showExportDialog = false"
              >
                {{ t('cancel') }}
              </Button>
              <Button
                v-if="showEmptyPasswordTokenConfirm"
                variant="outline"
                :disabled="exportingConfig"
                @click="confirmEmptyPasswordExport"
              >
                {{ t('confirmEmptyPasswordExport') }}
              </Button>
              <Button :disabled="exportingConfig" @click="handleExportConfig">
                {{ exportingConfig ? t('exporting') : t('export') }}
              </Button>
            </div>
          </CardContent>
        </Card>
      </DesktopDialog>

      <DesktopDialog
        v-if="showImportDialog"
        :busy="previewingConfigImport || importingConfig"
        @cancel="showImportDialog = false"
      >
        <Card class="max-w-xl">
          <CardHeader class="shrink-0 pb-3">
            <DialogTitle class="text-base font-semibold">{{ t('importConfig') }}</DialogTitle>
          </CardHeader>
          <CardContent class="flex min-h-0 flex-1 flex-col gap-4">
            <div class="grid gap-2">
              <Label for="import-path">{{ t('configFile') }}</Label>
              <div class="flex gap-2">
                <Input id="import-path" class="min-w-0 flex-1" :model-value="importPath" readonly />
                <Button
                  variant="outline"
                  :disabled="previewingConfigImport"
                  @click="chooseImportFile"
                >
                  {{ t('choose') }}
                </Button>
              </div>
            </div>

            <div class="grid gap-2">
              <Label for="import-password">{{ t('password') }}</Label>
              <Input
                id="import-password"
                v-model="importPassword"
                :disabled="previewingConfigImport || importingConfig"
                type="password"
                @update:model-value="resetImportPreview"
              />
            </div>

            <Alert v-if="importErrorMessage" variant="error">
              <AlertDescription class="min-w-0 wrap-anywhere">
                {{ importErrorMessage }}
              </AlertDescription>
            </Alert>

            <div
              v-if="importPreview"
              class="flex min-h-0 flex-col gap-2 rounded-md border bg-muted/20 p-3"
            >
              <div class="shrink-0 text-sm font-medium">{{ t('importChanges') }}</div>
              <label v-if="importPreview.profiles?.length" class="flex items-center gap-2 text-sm"
                ><input
                  v-model="keepBindings"
                  type="checkbox"
                  :disabled="previewingConfigImport || importingConfig"
                  @change="handlePreviewConfigImport"
                />{{ t('pf.keep') }}</label
              >
              <div
                v-if="!importPreview.profiles?.length && importPreview.items.length === 0"
                class="text-sm text-muted-foreground"
              >
                {{ t('noImportChanges') }}
              </div>
              <div v-else class="grid max-h-[35vh] min-h-0 gap-2 overflow-y-auto pr-1">
                <div
                  v-for="(item, index) in importPreview.profiles"
                  :key="index"
                  class="grid gap-1 text-sm wrap-anywhere"
                >
                  <strong>{{ t('pf.' + item.action) }} · {{ item.name }} ({{ item.id }})</strong>
                  <span>{{ item.printer_name }}</span>
                  <span v-if="item.error" class="text-amber-700 dark:text-amber-400">{{
                    t('pf.' + item.error, item.error)
                  }}</span>
                </div>
                <div v-for="item in importPreview.items" :key="item.key" class="grid gap-1 text-sm">
                  <div class="font-medium">{{ item.label }}</div>
                  <div class="wrap-anywhere text-muted-foreground">
                    {{ item.current }} -> {{ item.next }}
                  </div>
                </div>
              </div>
            </div>

            <div class="flex shrink-0 flex-wrap justify-end gap-2">
              <Button
                variant="outline"
                :disabled="previewingConfigImport || importingConfig"
                @click="showImportDialog = false"
              >
                {{ t('cancel') }}
              </Button>
              <Button
                variant="outline"
                :disabled="!importPath || previewingConfigImport || importingConfig"
                @click="handlePreviewConfigImport"
              >
                {{ previewingConfigImport ? t('previewing') : t('preview') }}
              </Button>
              <Button
                :disabled="
                  !importPreview ||
                  (!importPreview.items.length &&
                    !importPreview.profiles?.some((p) => p.action !== 'skip')) ||
                  previewingConfigImport ||
                  importingConfig
                "
                @click="handleImportConfig"
              >
                {{ importingConfig ? t('importing') : t('confirmImport') }}
              </Button>
            </div>
          </CardContent>
        </Card>
      </DesktopDialog>
    </div>
    <StatusDoctorSheet
      ref="doctor"
      v-model:open="doctorOpen"
      @status-change="doctorNeedsAttention = $event"
    />
    <Teleport to="body">
      <p
        v-if="closeBlocked"
        role="alert"
        class="fixed top-4 left-1/2 z-[1000000012] -translate-x-1/2 rounded-lg border bg-popover px-4 py-2 text-sm text-popover-foreground shadow-lg"
      >
        {{ t('closeBusy') }}
      </p>
    </Teleport>
    <DesktopDialog
      v-if="closeDialog"
      confirmation
      :busy="busy || closing"
      @cancel="answerClose(false)"
    >
      <div
        class="grid max-w-[30rem] gap-4 rounded-xl border bg-popover p-5 text-popover-foreground shadow-lg"
      >
        <DialogTitle class="font-semibold">{{ t('unsavedChanges') }}</DialogTitle>
        <DialogDescription class="text-sm text-muted-foreground">{{
          t('closePrompt')
        }}</DialogDescription>
        <p v-if="closeError" role="alert" class="text-sm wrap-anywhere text-destructive">
          {{ closeError }}
        </p>
        <div class="flex flex-wrap justify-end gap-2">
          <Button variant="outline" :disabled="busy || closing" @click="answerClose(false)">{{
            t('cancel')
          }}</Button>
          <Button
            variant="ghost"
            class="text-destructive"
            :disabled="busy || closing"
            @click="answerClose(true)"
            >{{ t('discard') }}</Button
          >
          <Button :disabled="busy || closing" @click="saveAndClose">{{
            saving ? t('saving') : t('saveClose')
          }}</Button>
        </div>
      </div>
    </DesktopDialog>
  </Tabs>
</template>
