// @vitest-environment jsdom
import { defineComponent, nextTick } from 'vue';
import { flushPromises, shallowMount } from '@vue/test-utils';
import { beforeEach, describe, expect, it, vi } from 'vitest';

const api = vi.hoisted(() => ({
  exportConfigFile: vi.fn(),
  fetchPapers: vi.fn(),
  fetchPrinters: vi.fn(),
  clearTaskHistory: vi.fn(),
  getConfig: vi.fn(),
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
vi.mock('@/updater', () => ({
  checkForAppUpdate: vi.fn(),
  downloadAndInstallAppUpdate: vi.fn(),
  relaunchApp: vi.fn(),
  toUpdateInfo: vi.fn(),
}));
vi.mock('@/onboarding', () => ({ useOnboarding: () => ({ replayOnboarding: vi.fn() }) }));

import App from './App.vue';
import PrinterCompatibility from '@/components/PrinterCompatibility.vue';
import { Button } from '@/components/ui/button';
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

  it('keeps diagnostics tied to the selected attempt when a business ID is reused', async () => {
    const row = {
      job_id: 'order',
      source: 'remote',
      current_status: 'failed',
      updated_at: '2026-01-01',
    };
    const event = { event_id: 'detail', attempt_id: 'retry', status: 'failed' };
    api.getTaskHistory.mockResolvedValue([
      { ...row, tracking: null },
      { ...row, tracking: event },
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
    api.getConfig.mockResolvedValueOnce(windows);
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
    const wrapper = mountApp();
    await flushPromises();

    await wrapper.get('[data-testid="status-doctor-trigger"]').trigger('click');
    expect(wrapper.getComponent(StatusDoctorSheetStub).props('open')).toBe(true);

    wrapper.getComponent(StatusDoctorSheetStub).vm.$emit('status-change', false);
    await nextTick();
    expect(wrapper.get('[data-testid="status-doctor-trigger"]').text()).toContain('已就绪');
    expect(wrapper.getComponent(BadgeStub).props('variant')).toBe('success');

    wrapper.getComponent(StatusDoctorSheetStub).vm.$emit('status-change', true);
    await nextTick();
    expect(wrapper.get('[data-testid="status-doctor-trigger"]').text()).toContain('需处理');
    expect(wrapper.getComponent(BadgeStub).props('variant')).toBe('destructive');
  });

  it('keeps existing page errors higher priority than Doctor readiness', async () => {
    api.getConfig.mockRejectedValueOnce(new Error('config unavailable'));
    const wrapper = mountApp();
    await flushPromises();

    const sheet = wrapper.getComponent(StatusDoctorSheetStub);
    sheet.vm.$emit('status-change', false);
    await nextTick();

    expect(wrapper.get('[data-testid="status-doctor-trigger"]').text()).toContain('需处理');
  });
});
