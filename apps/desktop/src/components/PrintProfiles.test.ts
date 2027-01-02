// @vitest-environment jsdom
import { flushPromises, mount } from '@vue/test-utils';
import { afterEach, expect, it, vi } from 'vitest';
import { i18n, setI18nLocale } from '@/i18n';
import { fetchPrinters, inspectProfiles, printProfileTest } from '@/api';
import type { PrintProfile, PrinterInfo } from '@/types';
import PrintProfiles from './PrintProfiles.vue';
vi.mock('@/api', () => ({
  fetchPrinters: vi.fn(),
  fetchPapers: vi.fn().mockResolvedValue([]),
  inspectProfiles: vi.fn(),
  printProfileTest: vi.fn(),
}));
const label: PrintProfile = {
  id: 'label',
  name: '标签',
  printer_name: 'Old',
  paper: { width_mm: 60, height_mm: 40 },
  orientation: 'auto',
  scale: 'shrink',
  color_mode: 'color',
  duplex: 'simplex',
  compatibility: 'bitmap',
};
function setup() {
  setI18nLocale('zh-CN');
  vi.mocked(fetchPrinters).mockResolvedValue([{ name: 'New' } as PrinterInfo]);
  vi.mocked(inspectProfiles).mockImplementation(async (profiles) =>
    profiles.map((p) => {
      const error_code =
        p.printer_name === 'Old'
          ? 'PRINTER_NOT_FOUND'
          : p.color_mode === 'color'
            ? 'COLOR_MODE_NOT_SUPPORTED'
            : undefined;
      return { id: p.id, name: p.name, available: !error_code, error_code };
    }),
  );
  const persist = vi.fn().mockResolvedValue(undefined);
  const wrapper = mount(PrintProfiles, {
    props: { profiles: [label], windows: true, persist },
    global: {
      plugins: [i18n],
      stubs: {
        DesktopDialog: { template: '<div><slot/></div>' },
        DialogTitle: { template: '<h2><slot/></h2>' },
      },
    },
  });
  const button = (text: string) => wrapper.findAll('button').find((b) => b.text() === text)!;
  return { wrapper, persist, button };
}
afterEach(() => vi.clearAllMocks());
it('preserves the lost binding, blocks incompatible color and tests a draft without saving it', async () => {
  const { wrapper, persist, button } = setup();
  await flushPromises();
  expect(wrapper.text()).toContain('未找到绑定的打印机');
  expect(button('打印测试页').element.disabled).toBe(true);
  await button('重新绑定打印机').trigger('click');
  expect(wrapper.get('form input').attributes('readonly')).toBeDefined();
  const selects = wrapper.findAll('form select');
  await selects[0].setValue('New');
  await vi.waitFor(() => expect(wrapper.text()).toContain('不支持此色彩模式'));
  expect(wrapper.get('button[type="submit"]').attributes('disabled')).toBeDefined();
  await selects[3].setValue('monochrome');
  await selects[2].setValue('portrait');
  await vi.waitFor(() =>
    expect(wrapper.get('button[type="submit"]').attributes('disabled')).toBeUndefined(),
  );
  expect(wrapper.text()).toContain('40 × 60 mm');
  const draft = {
    ...label,
    printer_name: 'New',
    color_mode: 'monochrome',
    orientation: 'portrait',
  };
  await wrapper
    .get('form')
    .findAll('button')
    .find((b) => b.text() === '打印测试页')!
    .trigger('click');
  await flushPromises();
  expect(printProfileTest).toHaveBeenCalledWith(draft);
  expect(persist).not.toHaveBeenCalled();
  await wrapper.get('form').trigger('submit');
  expect(persist).toHaveBeenCalledWith([draft]);
  expect(label.printer_name).toBe('Old');
  wrapper.unmount();
});
it('requires unique identifiers, confirms deletion, and refreshes a restored printer', async () => {
  const { wrapper, persist, button } = setup();
  await flushPromises();
  await button('复制方案').trigger('click');
  const inputs = wrapper.findAll<HTMLInputElement>('form input');
  expect(inputs[0].element.value).toBe('');
  await inputs[0].setValue('LABEL');
  await inputs[1].setValue('新名称');
  expect(wrapper.text()).toContain('方案标识或名称已存在');
  await button('取消').trigger('click');
  await button('重新绑定打印机').trigger('click');
  await button('修改标识').trigger('click');
  expect(wrapper.text()).toContain('原有业务调用');
  await button('继续修改').trigger('click');
  expect(wrapper.get('form input').attributes('readonly')).toBeUndefined();
  await button('取消').trigger('click');
  vi.mocked(fetchPrinters).mockResolvedValue([{ name: 'OLD' } as PrinterInfo]);
  vi.mocked(inspectProfiles).mockResolvedValue([{ ...label, available: true }]);
  await button('刷新').trigger('click');
  await flushPromises();
  expect(vi.mocked(inspectProfiles)).toHaveBeenLastCalledWith([label], true);
  expect(wrapper.text()).not.toContain('未找到绑定的打印机');
  expect(wrapper.text()).toContain('OLD');
  await button('复制方案').trigger('click');
  expect(wrapper.get<HTMLSelectElement>('form select').element.value).toBe('OLD');
  await button('取消').trigger('click');
  await button('删除方案').trigger('click');
  expect(wrapper.text()).toContain('业务调用将失效');
  expect(persist).not.toHaveBeenCalled();
  await wrapper.findAll('button').pop()!.trigger('click');
  expect(persist).toHaveBeenCalledWith([]);
  wrapper.unmount();
});
