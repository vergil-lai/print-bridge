// @vitest-environment jsdom
import { flushPromises, mount, shallowMount } from '@vue/test-utils';
import { describe, expect, it, vi } from 'vitest';
import { i18n } from '@/i18n';
import { printerStatus } from '@/api';
import type { JobEvent, DeviceReport } from '@/types';
import DeviceStatus from './DeviceStatus.vue';
import TrackingSummary from './TrackingSummary.vue';

vi.mock('@/api', () => ({ printerStatus: vi.fn() }));
const global = { plugins: [i18n] };
const printers = ['Label A', 'Label B'].map((name) => ({
  name,
  is_default: false,
  dpi: null,
  port: null,
  is_local: null,
  is_network: null,
  is_virtual: null,
}));
const blank: DeviceReport = {
  agent_online: true,
  endpoint: null,
  username: null,
  has_secret: false,
  system: null,
  device: null,
};

describe('Printer monitoring', () => {
  it('only inspects local configuration on open and discards old queue replies', async () => {
    const api = vi.mocked(printerStatus);
    let finish!: (response: DeviceReport) => void;
    api
      .mockImplementationOnce(
        () =>
          new Promise((resolve) => {
            finish = resolve;
          }),
      )
      .mockResolvedValueOnce({ ...blank, endpoint: 'ipp://b/print' });
    const wrapper = shallowMount(DeviceStatus, {
      global,
      props: { printers, defaultPrinter: 'Label a' },
    });
    expect(api).not.toHaveBeenCalled();
    const element = wrapper.get('details');
    (element.element as HTMLDetailsElement).open = true;
    await element.trigger('toggle');
    await flushPromises();
    expect(api).toHaveBeenCalledWith('Label A', { action: 'inspect' });
    await wrapper.setProps({ defaultPrinter: 'Label B' });
    await flushPromises();
    finish({ ...blank, endpoint: 'snmp://a:161', has_secret: true });
    await flushPromises();
    expect(wrapper.get('#device-endpoint').attributes('modelvalue')).toBe('ipp://b/print');
    expect(wrapper.find('#device-secret').exists()).toBe(false);
    wrapper.unmount();
  });
  it('separates job evidence from the submission and marks unavailable page counts', async () => {
    const event: JobEvent = {
      event_id: 'id',
      attempt_id: 'one',
      status: 'blocked',
      submission: 'submitted',
      system_job_id: '72',
      confirmation: 'spooler',
      source: 'windows_spooler',
      seq: 3,
      tracking: 'active',
      reasons: ['paper_out'],
      printed_pages: null,
      total_pages: 3,
      stale: false,
      observed_at: '2026-12-21T00:00:00Z',
      occurred_at: '2026-12-21T00:00:00Z',
      outcome: null,
    };
    const view = mount(TrackingSummary, { global, props: { event } });
    expect(view.text()).toContain('缺纸');
    expect(view.text()).toContain('#72');
    expect(view.text()).toContain('— / 3');
    await view.setProps({
      event: { ...event, status: 'completed', outcome: 'errors', reasons: [] },
    });
    expect(view.text()).toContain('系统队列报告完成');
    expect(view.text()).toContain('可能只输出部分内容');
    await view.setProps({
      event: {
        ...event,
        status: 'unknown',
        submission: 'uncertain',
        stale: true,
        reasons: ['job_disappeared'],
      },
    });
    expect(view.text()).toContain('核对后再补打');
    expect(view.text()).toContain('数据已过期');
  });
});
