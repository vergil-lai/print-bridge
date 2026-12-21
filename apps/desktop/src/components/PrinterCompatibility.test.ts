// @vitest-environment jsdom
import { nextTick } from 'vue';
import { shallowMount } from '@vue/test-utils';
import { describe, expect, it } from 'vitest';
import { i18n } from '@/i18n';
import { Select } from '@/components/ui/select';
import PrinterCompatibility from './PrinterCompatibility.vue';

const printers = ['标签机 A', '标签机 B'].map((name) => ({
  name,
  is_default: false,
  dpi: null,
  port: null,
  is_local: null,
  is_network: null,
  is_virtual: null,
}));

describe('PrinterCompatibility', () => {
  it('keeps independent settings across selection, refresh and default printer changes', async () => {
    const wrapper = shallowMount(PrinterCompatibility, {
      global: { plugins: [i18n] },
      props: {
        printers,
        defaultPrinter: '标签机 A',
        modelValue: ['离线打印机'],
        'onUpdate:modelValue': (names: string[]) => wrapper.setProps({ modelValue: names }),
      },
    });
    const checkbox = wrapper.get<HTMLInputElement>('input[type=checkbox]');
    const select = wrapper.getComponent(Select);
    expect(checkbox.element.checked).toBe(false);
    expect(select.props('modelValue')).toBe('标签机 A');
    await checkbox.setValue(true);
    expect(wrapper.props('modelValue')).toEqual(['离线打印机', '标签机 A']);
    select.vm.$emit('update:modelValue', '标签机 B');
    await nextTick();
    expect(checkbox.element.checked).toBe(false);
    expect(wrapper.props('defaultPrinter')).toBe('标签机 A');
    await checkbox.setValue(true);
    await wrapper.setProps({ printers: [...printers].reverse(), defaultPrinter: '标签机 B' });
    expect(checkbox.element.checked).toBe(true);
    select.vm.$emit('update:modelValue', '标签机 A');
    await nextTick();
    await checkbox.setValue(false);
    expect(wrapper.props('modelValue')).toEqual(['离线打印机', '标签机 B']);
    await wrapper.setProps({ printers: [] });
    expect(checkbox.element.disabled).toBe(true);
    await wrapper.setProps({ printers });
    expect(checkbox.element.checked).toBe(false);
  });

  it('keeps the active queue when the default or refreshed name changes case', async () => {
    const wrapper = shallowMount(PrinterCompatibility, {
      global: { plugins: [i18n] },
      props: { printers, defaultPrinter: '标签机 a', modelValue: ['标签机 A', '标签机 B'] },
    });
    const select = wrapper.getComponent(Select);
    const checkbox = wrapper.get<HTMLInputElement>('input[type=checkbox]');
    expect(select.props('modelValue')).toBe('标签机 A');
    expect(checkbox.element.checked).toBe(true);
    select.vm.$emit('update:modelValue', '标签机 B');
    await wrapper.setProps({ printers: [{ ...printers[1], name: '标签机 b' }] });
    expect(select.props('modelValue')).toBe('标签机 b');
    expect(checkbox.element.disabled).toBe(false);
    await checkbox.setValue(false);
    expect(wrapper.emitted('update:modelValue')).toEqual([[['标签机 A']]]);
  });

  it('uses the saved Windows queue name even if its case changed', async () => {
    const wrapper = shallowMount(PrinterCompatibility, {
      global: { plugins: [i18n] },
      props: { printers, defaultPrinter: '标签机 A', modelValue: ['标签机 a', '标签机 B'] },
    });
    const checkbox = wrapper.get<HTMLInputElement>('input[type=checkbox]');
    expect(checkbox.element.checked).toBe(true);
    await checkbox.setValue(false);
    expect(wrapper.emitted('update:modelValue')).toEqual([[['标签机 B']]]);
  });
});
