// @vitest-environment jsdom
import { defineComponent, nextTick, reactive } from 'vue';
import { flushPromises, mount, shallowMount } from '@vue/test-utils';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { getVersion } from '@tauri-apps/api/app';

const api = vi.hoisted(() => ({
  heartbeatStatus: vi.fn().mockResolvedValue({ paused: false }),
  testHeartbeat: vi.fn(),
  retryHeartbeat: vi.fn(),
  exportConfigFile: vi.fn(),
  fetchPapers: vi.fn(),
  fetchPrinters: vi.fn(),
  clearTaskHistory: vi.fn(),
  getConfig: vi.fn(),
  getLocalNetworks: vi.fn(),
  generateDeviceId: vi.fn(),
  getCliIntegrationStatus: vi.fn(),
  getTaskHistory: vi.fn(),
  getTaskHistoryEvents: vi.fn(),
  trackingEvents: vi.fn(),
  importConfigFile: vi.fn(),
  isDebugBuild: vi.fn(),
  installCliIntegration: vi.fn(),
  printTestPage: vi.fn(),
  previewConfigImport: vi.fn(),
  runDoctor: vi.fn(),
  saveConfig: vi.fn(),
  testRemoteConnection: vi.fn(),
  uninstallCliIntegration: vi.fn(),
}));

vi.mock('@/api', () => api);
vi.mock('@tauri-apps/api/app', () => ({ getVersion: vi.fn().mockResolvedValue('0.2.6') }));
vi.mock('@tauri-apps/plugin-dialog', () => ({ open: vi.fn(), save: vi.fn() }));
vi.mock('@tauri-apps/plugin-opener', () => ({ openUrl: vi.fn() }));
vi.mock('@tauri-apps/plugin-process', () => ({ relaunch: vi.fn() }));
vi.mock('@/onboarding', () => ({
  useOnboarding: () => ({ replayOnboarding: vi.fn(), stopOnboarding: vi.fn() }),
}));

import type { UpdateState } from '@/updater';
import { relaunch as relaunchApp } from '@tauri-apps/plugin-process';
import { open } from '@tauri-apps/plugin-dialog';
import App from './App.vue';
import HeartbeatSettings from '@/components/HeartbeatSettings.vue';
import PrinterCompatibility from '@/components/PrinterCompatibility.vue';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Select } from '@/components/ui/select';
import { Textarea } from '@/components/ui/textarea';
import { i18n, setI18nLocale } from '@/i18n';
import type { AgentConfig } from '@/types';

const config: AgentConfig = {
  service: { host: '127.0.0.1', port: 17890 },
  security: { allowed_origins: [], allowed_ips: ['127.0.0.1'] },
  printing: { default_printer: null, default_paper: null, default_copies: 1 },
  limits: {
    max_file_size_mb: 50,
    max_batch_jobs: 20,
    max_copies: 10,
    download_timeout_seconds: 30,
  },
  app: { autostart: false, language: 'zh-CN' },
  remote: {
    heartbeat: {
      enabled: false,
      endpoint_url: null,
      bearer_token: null,
      interval_seconds: 30,
      include_printers: true,
      include_virtual_printers: false,
    },
    enabled: false,
    endpoint_url: null,
    bearer_token: null,
    device_id: null,
    device_name: null,
    poll_interval_seconds: 10,
    max_report_retries: 10,
    history_retention_days: 3,
  },
};

const StatusDoctorSheetStub = defineComponent({
  name: 'StatusDoctorSheet',
  props: { open: Boolean },
  emits: ['update:open', 'status-change'],
  template: '<div data-testid="doctor-sheet-stub" />',
});

const BadgeStub = defineComponent({
  props: { variant: String },
  template: '<span><slot /></span>',
});

function mountApp(renderStubDefaultSlot = false) {
  return shallowMount(App, {
    global: {
      plugins: [i18n],
      renderStubDefaultSlot,
      stubs: { Badge: BadgeStub, StatusDoctorSheet: StatusDoctorSheetStub },
    },
  });
}

describe('App integration', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    setI18nLocale('zh-CN');
    Object.defineProperty(window, 'matchMedia', {
      configurable: true,
      value: vi.fn(() => ({
        matches: false,
        addEventListener: vi.fn(),
        removeEventListener: vi.fn(),
      })),
    });
    api.getConfig.mockResolvedValue(structuredClone(config));
    api.fetchPrinters.mockResolvedValue([]);
    api.fetchPapers.mockResolvedValue([]);
    api.getTaskHistory.mockResolvedValue([]);
    api.getCliIntegrationStatus.mockResolvedValue({
      kind: 'installed_system',
      command_path: '/usr/bin/print-bridge',
      path_ready: true,
    });
  });

  it('opens settings while all three background reads are pending and retries printers alone', async () => {
    vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
    const saved = structuredClone(config);
    saved.printing.default_printer = 'A';
    api.getConfig.mockResolvedValueOnce(saved);
    api.fetchPrinters.mockReturnValueOnce(new Promise(() => {}));
    api.fetchPapers.mockReturnValueOnce(new Promise(() => {}));
    api.getTaskHistory.mockReturnValueOnce(new Promise(() => {}));
    const app = mountApp(true);
    try {
      await flushPromises();
      expect(app.find('#service-port').exists()).toBe(true);
      expect(app.text()).not.toContain('正在加载设置');
      expect(api.fetchPapers).toHaveBeenCalledWith('A');
      expect(api.getTaskHistory).toHaveBeenCalledWith('latest', 31, true);
      await vi.advanceTimersByTimeAsync(20000);
      const panel = app.get('[data-tour="print-settings"]');
      expect(panel.text()).toContain('刷新打印机失败 · 读取超时');
      await panel.getComponent(Button).trigger('click');
      await flushPromises();
      expect(api.fetchPrinters).toHaveBeenCalledTimes(2);
      expect(api.fetchPapers).toHaveBeenCalledOnce();
      expect(api.getTaskHistory).toHaveBeenCalledOnce();
      expect(api.getConfig).toHaveBeenCalledOnce();
      expect(panel.text()).not.toContain('刷新打印机失败');
      expect(panel.text()).toContain('刷新纸张失败 · 读取超时');
      await app
        .findAllComponents(Button)
        .find((b) => b.text() === '重试')!
        .trigger('click');
      await flushPromises();
      expect(api.fetchPapers).toHaveBeenCalledTimes(2);
      expect(panel.text()).not.toContain('刷新纸张失败');
    } finally {
      app.unmount();
      vi.useRealTimers();
    }
  });

  it('recovers from a backend timeout without starting queries before config is ready', async () => {
    api.getConfig.mockRejectedValueOnce({ kind: 'runtime', message: 'SETTINGS_TIMEOUT' });
    const app = mountApp(true);
    await flushPromises();
    expect(app.text()).toContain('读取超时');
    expect(api.fetchPrinters).not.toHaveBeenCalled();
    expect(api.getTaskHistory).not.toHaveBeenCalled();
    await app
      .findAllComponents(Button)
      .find((b) => b.text() === '重试')!
      .trigger('click');
    await flushPromises();
    expect(app.find('#service-port').exists()).toBe(true);
    expect(api.fetchPrinters).toHaveBeenCalledOnce();
    app.unmount();
  });

  it('keeps the new printer papers when the suggested printer responds late', async () => {
    api.fetchPrinters.mockResolvedValueOnce([{ name: 'A' }, { name: 'B' }]);
    let finish!: () => void;
    api.fetchPapers.mockReturnValueOnce(
      new Promise((resolve) => {
        finish = () => resolve([]);
      }),
    );
    api.fetchPapers.mockResolvedValueOnce([
      { id: 'b', name: 'B-label', width_mm: 50, height_mm: 40 },
    ]);
    const app = mountApp(true);
    await flushPromises();
    expect(api.fetchPapers).toHaveBeenCalledWith('A');
    const panel = app.get('[data-tour="print-settings"]');
    panel.getComponent(Select).vm.$emit('update:modelValue', 'B');
    await flushPromises();
    finish();
    await flushPromises();
    expect(panel.text()).toContain('B-label');
    app.unmount();
  });

  it('submits the selected test layout once with the current printer and paper', async () => {
    api.fetchPrinters.mockResolvedValue([{ name: '标签打印机', is_default: true }]);
    const app = mountApp(true);
    await flushPromises();
    const button = (label: string) =>
      app.findAllComponents(Button).find((b) => b.text().startsWith(label))!;
    app
      .findAllComponents(Input)
      .find((input) => input.attributes('id') === 'paper-width')!
      .vm.$emit('update:modelValue', 75);
    for (const [label, continuous] of [
      ['打印标准测试页（1 页）', false],
      ['连续定位测试（3 页）', true],
    ] as const) {
      await button('打印测试页').trigger('click');
      expect(api.printTestPage).not.toHaveBeenCalled();
      await button(label).trigger('click');
      await flushPromises();
      expect(api.printTestPage).toHaveBeenCalledOnce();
      expect(api.printTestPage).toHaveBeenCalledWith(
        expect.objectContaining({
          printing: expect.objectContaining({
            default_printer: '标签打印机',
            default_paper: { width_mm: 75, height_mm: 40 },
          }),
        }),
        continuous,
      );
      api.printTestPage.mockClear();
    }
    expect(api.saveConfig).not.toHaveBeenCalled();
    app.unmount();
  });

  describe('window and appearance', () => {
    const invoke = vi.fn().mockResolvedValue(undefined);
    const release = { version: '0.3.1', currentVersion: '0.2.6', body: '改进打印效果' };
    let send: (action: { close: number } | { navigate: string } | { update: UpdateState }) => void;
    let app: ReturnType<typeof mountApp>;
    const choice = (text: string) => app.findAll('button').find((b) => b.text() === text)!;
    const action = (text: string) => app.findAllComponents(Button).find((b) => b.text() === text)!;
    const edit = (id: string, value: number) =>
      app
        .findAllComponents(Input)
        .find((i) => i.attributes('id') === id)!
        .vm.$emit('update:modelValue', value);
    const resolved = (close: boolean, request = 1) =>
      expect(invoke).toHaveBeenLastCalledWith(
        'resolve_main_close',
        { generation: 7, request, close },
        undefined,
      );
    const start = async () => {
      app = mountApp(true);
      await flushPromises();
      expect(invoke).toHaveBeenCalledWith(
        'main_ready',
        expect.objectContaining({ generation: 7 }),
        undefined,
      );
      send = invoke.mock.calls[invoke.mock.calls.length - 1][1].channel.onmessage;
    };

    beforeEach(() => {
      localStorage.clear();
      vi.stubGlobal('__PB_GENERATION__', 7);
      vi.stubGlobal('__TAURI_INTERNALS__', { invoke, transformCallback: () => 1 });
    });
    afterEach(() => {
      app?.unmount();
      vi.useRealTimers();
      vi.unstubAllGlobals();
      vi.restoreAllMocks();
      localStorage.clear();
    });

    it('shows the WebView runtime next to the app version in About', async () => {
      vi.stubGlobal('__PB_WEBVIEW__', 'WebView2 131.0.2903.86');
      await start();
      const about = app.get('[data-tour="about"]');
      expect(about.text()).toContain('版本 v0.2.6');
      expect(about.text()).toContain('WebView2 131.0.2903.86');
    });

    it('shows a placeholder when the WebView version is unavailable', async () => {
      await start();
      expect(app.get('[data-tour="about"]').text()).toContain('WebView -');
    });

    it('enables copying only after the app version loads', async () => {
      let resolveVersion!: (version: string) => void;
      vi.mocked(getVersion).mockReturnValueOnce(
        new Promise((resolve) => {
          resolveVersion = resolve;
        }),
      );
      await start();
      expect(action('复制环境信息').attributes('disabled')).toBe('true');
      resolveVersion('0.3.0');
      await flushPromises();
      expect(action('复制环境信息').attributes('disabled')).toBe('false');
      expect(app.get('[data-tour="about"]').text()).toContain('版本 v0.3.0');
    });

    it('keeps copying disabled if the app version is unavailable', async () => {
      vi.mocked(getVersion).mockRejectedValueOnce(new Error('unavailable'));
      await start();
      expect(app.get('[data-tour="about"]').text()).toContain('版本不可用');
      expect(action('复制环境信息').attributes('disabled')).toBe('true');
    });

    it('copies only the OS, app version and WebView from About', async () => {
      const writeText = vi.fn().mockResolvedValue(undefined);
      vi.stubGlobal('navigator', { clipboard: { writeText } });
      vi.stubGlobal('__PB_OS__', 'Windows 11 Pro');
      vi.stubGlobal('__PB_WEBVIEW__', 'WebView2 131.0.2903.86');
      await start();
      await action('复制环境信息').trigger('click');
      await flushPromises();
      expect(writeText).toHaveBeenCalledWith(
        '- Windows 11 Pro\n- PrintBridge v0.2.6\n- WebView2 131.0.2903.86',
      );
      expect(app.text()).toContain('环境信息已复制');
    });

    it('keeps all three lines selectable after clipboard failure until retry succeeds', async () => {
      const writeText = vi
        .fn()
        .mockRejectedValueOnce(new Error('denied'))
        .mockResolvedValue(undefined);
      vi.stubGlobal('navigator', { clipboard: { writeText } });
      await start();
      await action('复制环境信息').trigger('click');
      await flushPromises();
      expect(writeText).toHaveBeenCalledWith('- OS -\n- PrintBridge v0.2.6\n- WebView -');
      expect(app.text()).toContain('复制环境信息失败');
      expect(app.text()).not.toContain('环境信息已复制');
      const about = app.get('[data-tour="about"]');
      const fallback = about.getComponent(Textarea);
      expect(fallback.attributes('readonly')).toBeDefined();
      expect(fallback.props('modelValue')).toBe(writeText.mock.calls[0][0]);
      await action('复制环境信息').trigger('click');
      await flushPromises();
      expect(about.findComponent(Textarea).exists()).toBe(false);
      expect(app.text()).toContain('环境信息已复制');
    });

    it('shows the listening port above About independently of configured and draft ports', async () => {
      vi.stubGlobal('__PB_PORT__', 18234);
      await start();
      const status = app.get('[data-testid="status-doctor-trigger"]');
      expect(status.text()).toContain('本地端口 18234');
      edit('service-port', 19000);
      await nextTick();
      expect(status.text()).toContain('本地端口 18234');
      expect(app.get('.pb-shell').attributes('orientation')).toBe('vertical');
      expect(app.get('.pb-nav').element.lastElementChild?.textContent).toContain('关于');
    });

    it('keeps a slow automatic refresh in flight and lets a manual refresh supersede it', async () => {
      const row = {
        row_key: 'a',
        job_id: 'order',
        source: 'remote',
        current_status: 'printing',
        updated_at: '2026-01-01',
      };
      api.getTaskHistory.mockResolvedValue([row]);
      vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval', 'setTimeout', 'clearTimeout'] });
      await start();
      send({ navigate: 'logs' });
      await flushPromises();
      api.getTaskHistory
        .mockClear()
        .mockImplementation(
          () =>
            new Promise((resolve) =>
              setTimeout(() => resolve([{ ...row, current_status: 'submitted' }]), 5001),
            ),
        );
      await vi.advanceTimersByTimeAsync(10001);
      expect(api.getTaskHistory).toHaveBeenCalledOnce();
      expect(app.find('[data-status="submitted"]').exists()).toBe(true);
      await vi.advanceTimersByTimeAsync(4999);
      expect(api.getTaskHistory).toHaveBeenCalledTimes(2);
      api.getTaskHistory.mockResolvedValueOnce([{ ...row, current_status: 'failed' }]);
      await app.get('[data-tour="task-history"]').getComponent(Button).trigger('click');
      await flushPromises();
      await vi.advanceTimersByTimeAsync(5001);
      expect(api.getTaskHistory).toHaveBeenCalledTimes(3);
      expect(app.find('[data-status="failed"]').exists()).toBe(true);
    });

    it('refreshes visible keys in place and ignores a late response after scrolling', async () => {
      const row = {
        row_key: 'a',
        job_id: 'order',
        source: 'remote',
        current_status: 'printing',
        updated_at: '2026-01-01',
      };
      api.getTaskHistory.mockResolvedValue([row]);
      const intervals = vi.spyOn(window, 'setInterval');
      await start();
      send({ navigate: 'logs' });
      await flushPromises();
      const poll = intervals.mock.calls.find(([, ms]) => ms === 5000)![0] as () => void;
      const list = app.get<HTMLElement>('.pb-tasks').element;
      const visible = app.get<HTMLElement>('[data-task-key="a"]').element;
      list.scrollTop = 120;
      vi.spyOn(list, 'getBoundingClientRect').mockReturnValue(new DOMRect(0, 0, 600, 400));
      vi.spyOn(visible, 'getBoundingClientRect').mockReturnValue(new DOMRect(0, 60, 600, 45));
      api.getTaskHistory.mockResolvedValueOnce([{ ...row, current_status: 'submitted' }]);
      poll();
      await flushPromises();
      expect(api.getTaskHistory).toHaveBeenLastCalledWith({ rows: ['a'] }, 31, false);
      expect(visible.querySelector('[data-status="submitted"]')).not.toBeNull();
      expect(list.scrollTop).toBe(120);
      api.getTaskHistory.mockResolvedValueOnce([{ ...row, current_status: 'failed' }]);
      poll();
      list.scrollTop = 260;
      await flushPromises();
      expect(visible.querySelector('[data-status="submitted"]')).not.toBeNull();
      expect(list.scrollTop).toBe(260);
      list.scrollTop = 0;
      api.getTaskHistory.mockResolvedValueOnce([{ ...row, row_key: 'b' }, row]);
      await app.get('.pb-tasks').trigger('scroll');
      await flushPromises();
      expect(api.getTaskHistory).toHaveBeenLastCalledWith('latest', 31, false);
      expect(app.get('[data-task-key]').attributes('data-task-key')).toBe('b');
    });

    it.each([
      ['dark', 'classic', '深色'],
      ['light', 'glass', '浅色'],
      ['system', 'classic', '跟随系统'],
      ['invalid', 'invalid', '跟随系统'],
      [null, null, '跟随系统'],
    ])('restores color %s independently of retired style %s', async (theme, style, expected) => {
      if (theme) localStorage.setItem('printbridge.theme', theme);
      if (style) localStorage.setItem('printbridge.style', style);
      await start();
      expect(document.documentElement.hasAttribute('data-style')).toBe(false);
      expect(app.find('[aria-label="界面风格"]').exists()).toBe(false);
      expect(
        app
          .get('[aria-label="颜色模式"]')
          .findAll('button')
          .map((button) => button.text()),
      ).toEqual(['跟随系统', '浅色', '深色']);
      expect(document.documentElement.style.colorScheme).toBe(theme === 'dark' ? 'dark' : 'light');
      expect(choice(expected).attributes('aria-pressed')).toBe('true');
      expect(localStorage.getItem('printbridge.style')).toBe(style);
    });

    it('keeps drafts through all color modes and restores just the color preference', async () => {
      await start();
      edit('paper-width', 83);
      const input = app.get('#paper-width').element;
      for (const [color, mode] of [
        ['浅色', 'light'],
        ['跟随系统', 'system'],
        ['深色', 'dark'],
      ]) {
        await choice(color).trigger('click');
        expect(localStorage.getItem('printbridge.theme')).toBe(mode);
        expect(localStorage.getItem('printbridge.style')).toBeNull();
        expect(document.documentElement.classList.contains('dark')).toBe(mode === 'dark');
        expect(choice(color).attributes('aria-pressed')).toBe('true');
        expect(app.get('#paper-width').element).toBe(input);
        expect(app.get('#paper-width').attributes('modelvalue')).toBe('83');
      }
      expect(api.getConfig).toHaveBeenCalledOnce();
      expect(api.saveConfig).not.toHaveBeenCalled();
      expect(invoke).toHaveBeenCalledOnce();
      app.unmount();
      await start();
      expect(document.documentElement.classList.contains('dark')).toBe(true);
      expect(choice('深色').attributes('aria-pressed')).toBe('true');
    });

    it('follows the current system color only in system mode and unregisters on close', async () => {
      const query = { matches: true, addEventListener: vi.fn(), removeEventListener: vi.fn() };
      vi.mocked(window.matchMedia).mockReturnValue(query as unknown as MediaQueryList);
      await start();
      const listener = query.addEventListener.mock.calls[0][1];
      expect(document.documentElement.classList.contains('dark')).toBe(true);
      query.matches = false;
      listener();
      expect(document.documentElement.classList.contains('dark')).toBe(false);
      await choice('浅色').trigger('click');
      expect(query.removeEventListener).toHaveBeenCalledWith('change', listener);
      query.matches = true;
      listener();
      expect(document.documentElement.classList.contains('dark')).toBe(false);
      await choice('跟随系统').trigger('click');
      expect(document.documentElement.classList.contains('dark')).toBe(true);
      app.unmount();
      expect(query.removeEventListener).toHaveBeenCalledTimes(2);
    });

    it('remains usable when storage is blocked', async () => {
      vi.spyOn(Storage.prototype, 'getItem').mockImplementation(() => {
        throw new Error('blocked');
      });
      vi.spyOn(Storage.prototype, 'setItem').mockImplementation(() => {
        throw new Error('blocked');
      });
      await start();
      await choice('深色').trigger('click');
      send({ close: 1 });
      resolved(true);
    });

    it('shows a late recommendation as unsaved until explicitly saved', async () => {
      let finish!: () => void;
      api.fetchPrinters.mockReturnValueOnce(
        new Promise((resolve) => {
          finish = () => resolve([{ name: 'A', is_default: true }]);
        }),
      );
      api.saveConfig
        .mockImplementationOnce(async (value) => value)
        .mockImplementationOnce(async (value) => value);
      await start();
      edit('paper-width', 77);
      await action('保存').trigger('click');
      await flushPromises();
      finish();
      await flushPromises();
      expect(api.saveConfig).toHaveBeenCalledOnce();
      expect(api.saveConfig.mock.calls[0][0].printing.default_printer).toBeNull();
      expect(app.text()).toContain('推荐打印机 A，保存后才会设为默认打印机');
      api.getConfig.mockResolvedValueOnce(structuredClone(api.saveConfig.mock.calls[0][0]));
      await action('保存').trigger('click');
      await flushPromises();
      expect(api.saveConfig.mock.calls[1][0].printing.default_printer).toBe('A');
      expect(app.text()).not.toContain('推荐打印机 A');
      send({ close: 1 });
      resolved(true);
    });

    it('reloads driver papers for the only printer without refreshing other data', async () => {
      api.fetchPrinters.mockResolvedValue([{ name: 'A', is_default: true }]);
      api.fetchPapers
        .mockResolvedValueOnce([{ id: 'old', name: 'Old label', width_mm: 30, height_mm: 40 }])
        .mockResolvedValueOnce([{ id: 'new', name: 'New label', width_mm: 70, height_mm: 50 }]);
      await start();
      expect(app.text()).toContain('Old label');
      await action('刷新纸张').trigger('click');
      await flushPromises();
      expect(app.text()).toContain('New label');
      expect(app.text()).not.toContain('Old label');
      expect(api.fetchPapers).toHaveBeenCalledTimes(2);
      expect(api.fetchPrinters).toHaveBeenCalledOnce();
      expect(api.getTaskHistory).toHaveBeenCalledOnce();
    });

    it('ignores automatic printer selection and reverted edits', async () => {
      api.fetchPrinters.mockResolvedValue([{ name: 'Demo', is_default: true }]);
      await start();
      edit('paper-width', 82);
      edit('paper-width', 60);
      send({ close: 1 });
      resolved(true);
    });

    it('cancels only once, keeps drafts across navigation, then discards', async () => {
      await start();
      edit('service-port', 19200);
      send({ navigate: 'logs' });
      send({ navigate: 'settings' });
      send({ close: 1 });
      send({ close: 2 });
      await nextTick();
      await action('取消').trigger('click');
      await flushPromises();
      resolved(false);
      expect(app.get('#service-port').attributes('modelvalue')).toBe('19200');
      send({ close: 3 });
      await nextTick();
      await action('放弃更改').trigger('click');
      resolved(true, 3);
      expect(api.saveConfig).not.toHaveBeenCalled();
    });

    it('does not clear unrelated drafts on whitelist save, retries a failed save before closing', async () => {
      await start();
      edit('paper-width', 77);
      api.saveConfig.mockImplementationOnce(async (v) => v);
      app
        .findAllComponents(Input)
        .find((i) => i.attributes('placeholder') === 'https://example.com')!
        .vm.$emit('update:modelValue', 'https://demo.test');
      await app.get('[data-tour="website-whitelist"] form').trigger('submit');
      await flushPromises();
      api.getConfig.mockResolvedValue(structuredClone(api.saveConfig.mock.calls[0][0]));
      send({ close: 1 });
      await nextTick();
      api.saveConfig.mockRejectedValueOnce(new Error('Save failed'));
      await action('保存并关闭').trigger('click');
      await flushPromises();
      expect(app.get('[role=alert]').text()).toContain('Save failed');
      expect(invoke).toHaveBeenCalledOnce();
      api.saveConfig.mockImplementationOnce(async (v) => v);
      await action('保存并关闭').trigger('click');
      await flushPromises();
      resolved(true);
      expect(api.saveConfig.mock.calls[2][0].printing.default_paper.width_mm).toBe(77);
      expect(api.saveConfig.mock.calls[2][0].security.allowed_origins).toContain(
        'https://demo.test',
      );
    });

    it('rechecks the selected binding before applying a profiles-only import', async () => {
      await start();
      vi.mocked(open).mockResolvedValueOnce('profiles.json');
      const item = { id: 'label', name: '标签', action: 'update', printer_name: 'Local' };
      api.previewConfigImport
        .mockResolvedValueOnce({ file_hash: 'hash', items: [], profiles: [item] })
        .mockResolvedValueOnce({
          file_hash: 'hash',
          items: [],
          profiles: [{ ...item, printer_name: 'HQ', error: 'PRINTER_NOT_FOUND' }],
        });
      api.importConfigFile.mockResolvedValueOnce(structuredClone(config));
      await action('导入配置').trigger('click');
      await action('选择').trigger('click');
      await flushPromises();
      await action('预览').trigger('click');
      await flushPromises();
      expect(app.text()).toContain('Local');
      const checkbox = app
        .findAll('label')
        .find((l) => l.text().includes('保留已有方案'))!
        .get('input');
      expect(checkbox.element.checked).toBe(true);
      await checkbox.setValue(false);
      await flushPromises();
      expect(api.previewConfigImport).toHaveBeenLastCalledWith('profiles.json', '', true);
      expect(app.text()).toContain('未找到绑定的打印机');
      expect(app.text()).toContain('HQ');
      await action('确认导入').trigger('click');
      await flushPromises();
      expect(api.importConfigFile).toHaveBeenCalledWith('profiles.json', '', 'hash', true);
    });

    it('blocks close during import and uses the persisted result as the new baseline', async () => {
      await start();
      edit('paper-width', 77);
      vi.mocked(open).mockResolvedValueOnce('test.json');
      api.previewConfigImport.mockResolvedValueOnce({
        file_hash: 'hash',
        items: [{ key: 'port' }],
      });
      let finish!: (value: AgentConfig) => void;
      api.importConfigFile.mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            finish = resolve;
          }),
      );
      await action('导入配置').trigger('click');
      await action('选择').trigger('click');
      await flushPromises();
      await action('预览').trigger('click');
      await flushPromises();
      await action('确认导入').trigger('click');
      send({ close: 1 });
      resolved(false);
      const imported = structuredClone(config);
      imported.printing.default_paper = { width_mm: 91, height_mm: 50 };
      finish(imported);
      await flushPromises();
      expect(app.get('#paper-width').attributes('modelvalue')).toBe('91');
      send({ close: 2 });
      resolved(true, 2);
    });

    it('shows background releases in the sidebar and About until withdrawn', async () => {
      await start();
      const nav = app.get('.pb-nav');
      expect(nav.text()).not.toContain('新版本');
      send({ update: { available: release } });
      await nextTick();
      expect(nav.text()).toContain('新版本');
      expect(app.get('[data-tour="about"]').text()).toContain('检测到新版本：0.3.1');
      expect(app.text()).toContain(release.body);
      expect(action('更新到 v0.3.1')).toBeDefined();
      expect(invoke.mock.calls.map(([cmd]) => cmd)).not.toContain('check_for_update');

      send({ update: 'current' });
      await nextTick();
      expect(nav.text()).not.toContain('新版本');
      expect(app.text()).not.toContain('更新到 v0.3.1');
      expect(app.text()).not.toContain(release.body);
    });

    it('keeps a release received during a failed manual check and revalidates on install', async () => {
      await start();
      invoke.mockImplementationOnce(async () => {
        send({ update: { available: release } });
        throw new Error('offline');
      });
      await action('检查更新').trigger('click');
      await flushPromises();
      expect(app.text()).toContain('offline');
      expect(app.get('.pb-nav').text()).toContain('新版本');
      invoke.mockImplementationOnce(async () => {
        send({ update: { available: { ...release, version: '0.3.2' } } });
      });
      await action('更新到 v0.3.1').trigger('click');
      await flushPromises();
      expect(invoke).toHaveBeenLastCalledWith(
        'install_update',
        { version: '0.3.1', progress: expect.anything() },
        undefined,
      );
      expect(action('更新到 v0.3.2')).toBeDefined();
      expect(action('重启应用')).toBeUndefined();
    });

    it('restores pending restart on reopen and keeps it after a restart failure', async () => {
      await start();
      send({ update: 'installed' });
      await nextTick();
      vi.mocked(relaunchApp).mockRejectedValueOnce(new Error('restart failed'));
      await action('重启应用').trigger('click');
      await flushPromises();
      expect(app.text()).toContain('restart failed');
      expect(action('重启应用')).toBeDefined();
      expect(action('检查更新')).toBeUndefined();
      expect(app.get('.pb-nav').text()).not.toContain('新版本');
    });

    it('blocks close during installation and restarts only once', async () => {
      await start();
      invoke.mockImplementationOnce(async () => {
        send({ update: { available: release } });
      });
      let finish!: () => void;
      invoke.mockImplementationOnce(
        (_, { progress }) =>
          new Promise<void>((resolve) => {
            progress.onmessage({ downloadedBytes: 50, contentLength: 100 });
            finish = resolve;
          }),
      );
      await action('检查更新').trigger('click');
      await flushPromises();
      expect(invoke).toHaveBeenLastCalledWith('check_for_update', {}, undefined);
      expect(app.get('.pb-nav').text()).toContain('新版本');
      await action('更新到 v0.3.1').trigger('click');
      expect(app.find('[style*="width: 50%"]').exists()).toBe(true);
      send({ close: 1 });
      resolved(false);
      send({ update: 'installed' });
      finish();
      await flushPromises();
      expect(app.get('.pb-nav').text()).not.toContain('新版本');
      await action('重启应用').trigger('click');
      await action('重启应用').trigger('click');
      expect(relaunchApp).toHaveBeenCalledOnce();
    });

    it('hands a changed port to relaunch without destroying the window again', async () => {
      await start();
      edit('service-port', 19200);
      api.saveConfig.mockImplementationOnce(async (v) => v);
      api.isDebugBuild.mockResolvedValueOnce(false);
      send({ close: 1 });
      await nextTick();
      await action('保存并关闭').trigger('click');
      await flushPromises();
      expect(relaunchApp).toHaveBeenCalledOnce();
      expect(invoke).toHaveBeenCalledOnce();
    });
  });

  it('blocks an empty independent URL and saves a heartbeat edit without testing tasks', async () => {
    const c = structuredClone(config);
    c.remote.enabled = true;
    c.remote.endpoint_url = 'https://a.test/tasks';
    api.getConfig.mockImplementation(async () => structuredClone(c));
    api.saveConfig.mockImplementationOnce(async (value) => value);
    const app = mountApp(true);
    await flushPromises();
    const settings = app.getComponent(HeartbeatSettings);
    const save = app.findAllComponents(Button).find((b) => b.text() === '保存')!;
    settings.vm.$emit('update:modelValue', {
      ...c.remote.heartbeat,
      enabled: true,
      endpoint_url: '',
    });
    await save.trigger('click');
    await flushPromises();
    expect(api.saveConfig).not.toHaveBeenCalled();
    settings.vm.$emit('update:modelValue', {
      ...c.remote.heartbeat,
      enabled: true,
      endpoint_url: 'https://b.test/h',
    });
    await save.trigger('click');
    await flushPromises();
    expect(api.saveConfig).toHaveBeenCalledOnce();
    expect(api.testRemoteConnection).not.toHaveBeenCalled();
    app.unmount();
  });

  describe('IP whitelist', () => {
    function mountWhitelist() {
      return shallowMount(App, {
        global: {
          plugins: [i18n],
          renderStubDefaultSlot: true,
          stubs: {
            LocalNetworks: false,
            Badge: BadgeStub,
            StatusDoctorSheet: StatusDoctorSheetStub,
          },
        },
      });
    }

    it('saves only the selected LAN, preserves the manual draft and rolls back on failure', async () => {
      const networks = [
        { interface: 'en0', ip: '192.168.1.100', cidr: '192.168.1.0/24' },
        { interface: 'en1', ip: '10.0.0.2', cidr: '10.0.0.0/23' },
      ];
      api.getLocalNetworks
        .mockResolvedValueOnce(networks)
        .mockResolvedValueOnce(networks)
        .mockResolvedValueOnce(networks);
      const app = mountWhitelist();
      await flushPromises();
      const panel = app.get('[data-tour="ip-whitelist"]');
      expect(panel.text()).toContain('192.168.1.100');
      expect(api.saveConfig).not.toHaveBeenCalled();
      const input = panel.getComponent(Input);
      input.vm.$emit('update:modelValue', '192.168.2.3');
      const allow = '[aria-label="允许当前局域网访问 192.168.1.0/24"]';
      api.saveConfig.mockRejectedValueOnce(new Error('Save failed'));
      await panel.get(allow).trigger('click');
      await flushPromises();
      expect(panel.get('.pb-allowlist').text()).not.toContain('192.168.1.0/24');
      api.saveConfig.mockImplementationOnce(async (value) => value);
      await panel.get(allow).trigger('click');
      await flushPromises();
      expect(api.saveConfig.mock.calls[1][0].security.allowed_ips).toEqual([
        '127.0.0.1',
        '192.168.1.0/24',
      ]);
      expect(panel.find(allow).exists()).toBe(false);
      expect(panel.text()).toContain('已添加');
      expect(input.props('modelValue')).toBe('192.168.2.3');
      app.unmount();
    });

    it('does not save a stale network or allow one when rechecking fails', async () => {
      api.getLocalNetworks
        .mockResolvedValueOnce([{ interface: 'en0', ip: '192.168.1.100', cidr: '192.168.1.0/24' }])
        .mockResolvedValueOnce([{ interface: 'en1', ip: '10.0.0.2', cidr: '10.0.0.0/23' }])
        .mockRejectedValueOnce(new Error('offline'));
      const app = mountWhitelist();
      await flushPromises();
      const panel = app.get('[data-tour="ip-whitelist"]');
      await panel.get('[aria-label="允许当前局域网访问 192.168.1.0/24"]').trigger('click');
      await flushPromises();
      expect(api.saveConfig).not.toHaveBeenCalled();
      expect(panel.text()).not.toContain('192.168.1.100');
      await panel.get('[aria-label="允许当前局域网访问 10.0.0.0/23"]').trigger('click');
      await flushPromises();
      expect(panel.text()).toContain('无法读取本机网卡');
      expect(api.saveConfig).not.toHaveBeenCalled();
      app.unmount();
    });

    it('keeps manual entry available when detection fails or finds no LAN', async () => {
      api.getLocalNetworks.mockRejectedValueOnce(new Error('offline')).mockResolvedValueOnce([]);
      const app = mountWhitelist();
      await flushPromises();
      const panel = app.get('[data-tour="ip-whitelist"]');
      expect(panel.text()).toContain('无法读取本机网卡');
      await panel.get('[aria-label="刷新"]').trigger('click');
      await flushPromises();
      expect(panel.text()).toContain('未检测到可用的私有 IPv4 网段');
      expect(api.saveConfig).not.toHaveBeenCalled();
      api.saveConfig.mockImplementationOnce(async (value) => value);
      panel.getComponent(Input).vm.$emit('update:modelValue', '192.168.2.3');
      await panel.get('form').trigger('submit');
      await flushPromises();
      expect(api.saveConfig.mock.calls[0][0].security.allowed_ips).toEqual([
        '127.0.0.1',
        '192.168.2.3',
      ]);
      app.unmount();
    });
  });

  it('applies one whitelist change to the latest permissions after CLI revocation', async () => {
    const latest = structuredClone(config);
    latest.security.allowed_origins.push('https://removed.example');
    latest.security.allowed_ips.push('192.168.0.10');
    api.getConfig.mockImplementation(async () => structuredClone(latest));
    api.saveConfig.mockImplementationOnce(async (value) => value);
    const app = mountApp(true);
    await flushPromises();
    latest.security.allowed_origins = ['https://cli.example'];
    latest.security.allowed_ips = ['127.0.0.1'];
    const input = app
      .findAllComponents(Input)
      .find((i) => i.attributes('placeholder') === 'https://example.com')!;
    input.vm.$emit('update:modelValue', 'https://added.example');
    await app.get('[data-tour="website-whitelist"] form').trigger('submit');
    await flushPromises();
    const [draft, expected] = api.saveConfig.mock.calls[0];
    expect(expected).toEqual(latest);
    expect(draft.security).toEqual({
      allowed_origins: ['https://cli.example', 'https://added.example'],
      allowed_ips: ['127.0.0.1'],
    });
    expect(app.text()).not.toContain('removed.example');
    app.unmount();
  });

  it('allows disabling a broken heartbeat but refuses to re-enable it', async () => {
    const latest = structuredClone(config);
    Object.assign(latest.remote.heartbeat, {
      enabled: true,
      endpoint_url: 'bad',
      interval_seconds: 9,
    });
    api.getConfig.mockImplementation(async () => structuredClone(latest));
    api.saveConfig.mockImplementationOnce(async (value) => {
      latest.remote = structuredClone(value.remote);
      return value;
    });
    const app = mountApp(true);
    await flushPromises();
    const settings = app.getComponent(HeartbeatSettings);
    const save = app.findAllComponents(Button).find((b) => b.text() === '保存')!;
    for (const enabled of [false, true]) {
      settings.vm.$emit('update:modelValue', { ...latest.remote.heartbeat, enabled });
      await save.trigger('click');
      await flushPromises();
    }
    expect(api.saveConfig).toHaveBeenCalledOnce();
    expect(latest.remote.heartbeat.enabled).toBe(false);
    app.unmount();
  });

  it('keeps credentials revoked by CLI when saving other preferences', async () => {
    const latest = structuredClone(config);
    Object.assign(latest.remote.heartbeat, {
      enabled: true,
      endpoint_url: 'https://old.test/h',
      bearer_token: 'revoked',
    });
    api.getConfig.mockImplementation(async () => structuredClone(latest));
    api.saveConfig.mockImplementationOnce(async (value) => value);
    const app = mountApp(true);
    await flushPromises();
    Object.assign(latest.remote.heartbeat, { enabled: false, bearer_token: null });
    const settings = app.getComponent(HeartbeatSettings);
    settings.props('config').app.autostart = true;
    await app
      .findAllComponents(Button)
      .find((b) => b.text() === '保存')!
      .trigger('click');
    await flushPromises();
    const [draft, expected] = api.saveConfig.mock.calls[0];
    expect(draft.remote).toEqual(latest.remote);
    expect(draft.app.autostart).toBe(true);
    expect(expected).toEqual(latest);
    expect(settings.props('modelValue').bearer_token).toBeNull();
    expect(api.testRemoteConnection).not.toHaveBeenCalled();
    app.unmount();
  });

  it('refuses a remote edit when CLI has changed the credentials', async () => {
    const latest = structuredClone(config);
    api.getConfig.mockImplementation(async () => structuredClone(latest));
    const app = mountApp(true);
    await flushPromises();
    latest.remote.bearer_token = 'replacement';
    const settings = app.getComponent(HeartbeatSettings);
    settings.vm.$emit('update:modelValue', { ...latest.remote.heartbeat, interval_seconds: 60 });
    await app
      .findAllComponents(Button)
      .find((b) => b.text() === '保存')!
      .trigger('click');
    await flushPromises();
    expect(api.saveConfig).not.toHaveBeenCalled();
    expect(app.text()).toContain('配置已在其他地方修改');
    app.unmount();
  });

  it('saves the tested snapshot and leaves later edits in the form', async () => {
    const c = structuredClone(config);
    c.remote.enabled = true;
    c.remote.endpoint_url = 'https://a.test/tasks';
    api.getConfig.mockResolvedValue(c);
    api.saveConfig.mockImplementationOnce(async (value) => value);
    let finish!: () => void;
    api.testRemoteConnection.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          finish = resolve;
        }),
    );
    const app = mountApp(true);
    await flushPromises();
    const settings = app.getComponent(HeartbeatSettings);
    const id = '019f2770-1111-7000-8000-000000000001';
    api.generateDeviceId.mockResolvedValueOnce(id);
    await app
      .findAllComponents(Button)
      .find((b) => b.text() === '随机生成')!
      .trigger('click');
    await flushPromises();
    expect(settings.props('config').remote.device_id).toBe(id);
    const h = { ...c.remote.heartbeat, enabled: true, endpoint_url: 'https://b.test/h' };
    settings.vm.$emit('update:modelValue', h);
    await app
      .findAllComponents(Button)
      .find((b) => b.text() === '保存')!
      .trigger('click');
    await flushPromises();
    expect(api.testRemoteConnection).toHaveBeenCalledOnce();
    settings.vm.$emit('update:modelValue', { ...h, endpoint_url: '' });
    finish();
    await flushPromises();
    expect(api.saveConfig.mock.calls[0][0].remote.heartbeat).toEqual(h);
    expect(settings.props('modelValue').endpoint_url).toBe('');
    app.unmount();
  });

  it('invalidates a test result on token change and ignores late responses', async () => {
    const c = reactive(structuredClone(config));
    c.remote.heartbeat.endpoint_url = 'https://a.test/h';
    const wrapper = mount(HeartbeatSettings, {
      global: { plugins: [i18n] },
      props: { config: c, modelValue: c.remote.heartbeat },
    });
    const test = wrapper.findAll('button').find((b) => b.text() === '测试心跳')!;
    await test.trigger('click');
    await flushPromises();
    expect(wrapper.text()).toContain('心跳测试通过');
    await wrapper.get('#hb-token').setValue('changed');
    expect(wrapper.text()).not.toContain('心跳测试通过');
    let finish!: () => void;
    api.testHeartbeat.mockImplementationOnce(
      () =>
        new Promise<void>((resolve) => {
          finish = resolve;
        }),
    );
    await test.trigger('click');
    c.remote.heartbeat.endpoint_url = 'https://b.test/h';
    finish();
    await flushPromises();
    expect(wrapper.text()).not.toContain('心跳测试通过');
    wrapper.unmount();
  });

  it('tests a separate draft, clears credentials on switch and redacts the inherited preview', async () => {
    const c = structuredClone(config);
    c.remote.endpoint_url = 'https://a.test/tasks?private=1';
    c.remote.bearer_token = 'hidden';
    c.remote.heartbeat.enabled = true;
    const wrapper = mount(HeartbeatSettings, {
      global: { plugins: [i18n] },
      props: {
        config: c,
        modelValue: c.remote.heartbeat,
        'onUpdate:modelValue': (value: AgentConfig['remote']['heartbeat']) => {
          c.remote.heartbeat = value;
          void wrapper.setProps({ modelValue: value });
        },
      },
    });
    expect(wrapper.text()).toContain('仍会发送心跳');
    expect(wrapper.text()).not.toContain('private');
    expect(wrapper.text()).not.toContain('hidden');
    const share = wrapper.get('#hb-share');
    expect(share.attributes('role')).toBe('switch');
    expect(share.attributes('aria-checked')).toBe('true');
    expect(wrapper.get('label[for="hb-share"]').text()).toBe('使用远程任务接口');
    await share.trigger('click');
    expect(share.attributes('aria-checked')).toBe('false');
    expect(wrapper.find('#hb-url').exists()).toBe(true);
    await wrapper.get('#hb-url').setValue('https://b.test/h');
    await wrapper.get('#hb-token').setValue('separate');
    const button = wrapper.findAll('button').find((b) => b.text() === '测试心跳')!;
    await button.trigger('click');
    await flushPromises();
    expect(api.testHeartbeat).toHaveBeenCalledOnce();
    expect(api.testHeartbeat.mock.calls[0][0].remote.heartbeat.bearer_token).toBe('separate');
    expect(api.saveConfig).not.toHaveBeenCalled();
    await share.trigger('click');
    expect(c.remote.heartbeat.endpoint_url).toBeNull();
    expect(wrapper.find('#hb-url').exists()).toBe(false);
    await share.trigger('click');
    expect(c.remote.heartbeat.bearer_token).toBeNull();
    expect(button.attributes('disabled')).toBeDefined();
    wrapper.unmount();
  });

  it('loads older jobs once per bottom scroll, retains the expanded list on refresh and stops at the end', async () => {
    const jobs = Array.from({ length: 65 }, (_, i) => ({
      job_id: String(i),
      row_key: 'attempt-' + i,
      source: 'test',
      current_status: 'submitted',
      updated_at: '2026-01-01',
    }));
    api.getTaskHistory.mockImplementation(async (query, limit: number) => {
      const start =
        query === 'latest' ? 0 : jobs.findIndex((row) => row.row_key === query.before.row_key) + 1;
      return jobs.slice(start, start + limit);
    });
    const wrapper = mountApp(true);
    await flushPromises();
    const list = wrapper.get('.pb-tasks');
    const rows = () => list.findAll('[aria-haspopup="dialog"]');
    expect(rows()).toHaveLength(30);
    Object.defineProperties(list.element, {
      scrollHeight: { value: 1500 },
      clientHeight: { value: 400 },
    });
    list.element.scrollTop = 100;
    await list.trigger('scroll');
    expect(api.getTaskHistory).toHaveBeenCalledOnce();
    list.element.scrollTop = 1100;
    await Promise.all([list.trigger('scroll'), list.trigger('scroll')]);
    await flushPromises();
    expect(rows()).toHaveLength(60);
    expect(api.getTaskHistory).toHaveBeenCalledTimes(2);
    expect(api.getTaskHistory).toHaveBeenLastCalledWith(
      { before: { updated_at: '2026-01-01', job_id: '29', row_key: 'attempt-29' } },
      31,
      false,
    );
    const refresh = wrapper.get('[data-tour="task-history"]').findAllComponents(Button)[0]!;
    refresh.vm.$emit('click');
    await flushPromises();
    expect(rows()).toHaveLength(60);
    await list.trigger('scroll');
    await flushPromises();
    expect(rows()).toHaveLength(65);
    expect(api.getTaskHistory).toHaveBeenLastCalledWith(
      { before: { updated_at: '2026-01-01', job_id: '59', row_key: 'attempt-59' } },
      31,
      false,
    );
    await list.trigger('scroll');
    expect(api.getTaskHistory).toHaveBeenCalledTimes(4);
    wrapper.unmount();
  });

  it('keeps the job suffix visible and opens the full ID with the keyboard', async () => {
    const id = 'WAREHOUSE-240726-009';
    api.getTaskHistory.mockResolvedValueOnce([
      {
        row_key: 'legacy/' + id,
        job_id: id,
        source: 'remote',
        current_status: 'failed',
        updated_at: '2026-01-01',
      },
      {
        row_key: 'a',
        job_id: 'short',
        source: 'test',
        current_status: 'submitted',
        updated_at: '2026-01-01',
        tracking: { status: 'blocked', attempt_id: 'a' },
      },
    ]);
    api.getTaskHistoryEvents.mockResolvedValueOnce([]);
    const wrapper = mountApp(true);
    await flushPromises();
    const row = wrapper.get('.pb-tasks [aria-haspopup="dialog"]');
    const parts = row.get('[title="' + id + '"]').findAll('span > span');
    expect(parts.map((part) => part.text()).join('')).toBe(id);
    expect(parts[parts.length - 1].text()).toBe('26-009');
    expect(row.get('[data-status="failed"]').text()).toContain('失败');
    expect(wrapper.get('[data-status="blocked"]').text()).toContain('等待处理');
    await row.trigger('keydown.enter');
    await flushPromises();
    expect(api.getTaskHistoryEvents).toHaveBeenCalledWith(id, undefined);
    wrapper.unmount();
  });

  it('groups export tokens and keeps the heartbeat token tied to its settings', async () => {
    const wrapper = mountApp(true);
    await flushPromises();
    await wrapper
      .findAllComponents(Button)
      .find((button) => button.text() === '导出配置')!
      .trigger('click');
    const groups = wrapper.findAll('fieldset');
    const tokens = wrapper.get('[aria-labelledby="export-credentials"]').findAll('input');
    expect(tokens).toHaveLength(2);
    expect(wrapper.text()).toContain('已选择 2 项凭证');
    const profiles = groups.find((g) => g.text().includes('全部打印方案'))!;
    expect(profiles.get('input').element.checked).toBe(true);
    const heartbeat = groups
      .flatMap((g) => g.findAll('label'))
      .find(
        (l) => l.find('input').exists() && l.text().includes('心跳') && !l.text().includes('Token'),
      )!;
    await heartbeat.get('input').setValue(false);
    expect(wrapper.text()).toContain('已选择 1 项凭证');
    await tokens[0].setValue(false);
    expect(wrapper.text()).toContain('未选择认证凭证');
    expect(tokens[1].attributes('disabled')).toBeDefined();
    expect(tokens[0].attributes('disabled')).toBeUndefined();
    expect(wrapper.get('#export-password').attributes('type')).toBe('password');
    wrapper.unmount();
  });

  it('keeps diagnostics tied to the selected attempt when a business ID is reused', async () => {
    const row = {
      job_id: 'order',
      source: 'remote',
      current_status: 'failed',
      updated_at: '2026-01-01',
    };
    const event = { event_id: 'detail', attempt_id: 'retry', status: 'failed' };
    api.getTaskHistory.mockResolvedValue([
      { ...row, row_key: 'legacy/order', tracking: null },
      { ...row, row_key: 'retry', tracking: event },
    ]);
    api.trackingEvents.mockResolvedValue([event]);
    api.getTaskHistoryEvents
      .mockResolvedValueOnce([{ id: 1, status: 'failed', message: 'download failed (HTTP 403)' }])
      .mockResolvedValueOnce([{ id: 2, status: 'failed', message: 'legacy only' }]);
    const wrapper = mountApp(true);
    await flushPromises();
    const rows = wrapper.findAll('.cursor-pointer').filter((r) => r.text().includes('order'));
    expect(rows).toHaveLength(2);
    await rows[1].trigger('click');
    await flushPromises();
    expect(api.getTaskHistoryEvents).toHaveBeenCalledWith('order', 'retry');
    expect(api.trackingEvents).toHaveBeenCalledWith('retry');
    expect(wrapper.text()).toContain('download failed (HTTP 403)');
    await rows[0].trigger('click');
    await flushPromises();
    expect(api.getTaskHistoryEvents).toHaveBeenLastCalledWith('order', undefined);
    expect(wrapper.text()).toContain('legacy only');
    expect(wrapper.text()).not.toContain('download failed');
    wrapper.unmount();
  });

  it('does not show Windows compatibility settings without a Windows config', async () => {
    const wrapper = mountApp(true);
    await flushPromises();
    expect(wrapper.find('#default-printer').exists()).toBe(true);
    expect(wrapper.findComponent(PrinterCompatibility).exists()).toBe(false);
  });

  it('saves compatibility for another printer without switching the default', async () => {
    const windows = structuredClone(config);
    windows.printing.default_printer = 'A';
    windows.printing.bitmap_printers = [];
    api.getConfig.mockResolvedValue(windows);
    api.fetchPrinters.mockResolvedValueOnce([{ name: 'A' }, { name: 'B' }]);
    api.saveConfig.mockImplementationOnce(async (value) => value);
    const wrapper = mountApp(true);
    await flushPromises();
    const compatibility = wrapper.getComponent(PrinterCompatibility);
    expect(compatibility.props('defaultPrinter')).toBe('A');
    compatibility.vm.$emit('update:modelValue', ['B']);
    await nextTick();
    const save = wrapper.findAllComponents(Button).find((button) => button.text() === '保存');
    expect(save).toBeDefined();
    await save!.trigger('click');
    await flushPromises();
    expect(api.saveConfig.mock.calls[0]?.[0].printing).toMatchObject({
      default_printer: 'A',
      bitmap_printers: ['B'],
    });
    expect(compatibility.props('modelValue')).toEqual(['B']);
  });

  it('opens the sheet and reflects its attention state', async () => {
    const wrapper = mountApp(true);
    await flushPromises();

    expect(wrapper.get('[data-testid="status-doctor-trigger"]').text()).toContain('服务运行中');
    await wrapper.get('[data-testid="status-doctor-trigger"]').trigger('click');
    expect(wrapper.getComponent(StatusDoctorSheetStub).props('open')).toBe(true);

    wrapper.getComponent(StatusDoctorSheetStub).vm.$emit('status-change', false);
    await nextTick();
    expect(wrapper.get('[data-testid="status-doctor-trigger"]').text()).toContain('服务运行中');
    expect(wrapper.get('[data-testid="status-doctor-trigger"]').attributes('data-state')).toBe(
      'success',
    );

    wrapper.getComponent(StatusDoctorSheetStub).vm.$emit('status-change', true);
    await nextTick();
    expect(wrapper.get('[data-testid="status-doctor-trigger"]').text()).toContain('需处理');
    expect(wrapper.get('[data-testid="status-doctor-trigger"]').attributes('data-state')).toBe(
      'destructive',
    );
  });

  it('keeps existing page errors higher priority than Doctor readiness', async () => {
    api.getConfig.mockRejectedValueOnce(new Error('config unavailable'));
    const wrapper = mountApp(true);
    await flushPromises();

    const sheet = wrapper.getComponent(StatusDoctorSheetStub);
    sheet.vm.$emit('status-change', false);
    await nextTick();

    expect(wrapper.get('[data-testid="status-doctor-trigger"]').text()).toContain('需处理');
  });
});
