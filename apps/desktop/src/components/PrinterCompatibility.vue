<script setup lang="ts">
import { computed, shallowRef } from 'vue';
import { useI18n } from 'vue-i18n';
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select';
import type { PrinterInfo } from '@/types';

const props = defineProps<{ printers: PrinterInfo[]; defaultPrinter: string }>();
const bitmapPrinters = defineModel<string[]>({ required: true });
const { t } = useI18n();
const selection = shallowRef('');
const printer = computed(() => {
  const name = (selection.value || props.defaultPrinter).toLowerCase();
  return props.printers.find((item) => item.name.toLowerCase() === name)?.name ?? '';
});

const printAsImage = computed({
  get: () => Boolean(printer.value) && bitmapPrinters.value.some(matchesPrinter),
  set: (enabled: boolean) => {
    if (!printer.value) return;
    const others = bitmapPrinters.value.filter((name) => !matchesPrinter(name));
    bitmapPrinters.value = enabled ? [...others, printer.value] : others;
  },
});

function matchesPrinter(name: string): boolean {
  return name.toLowerCase() === printer.value.toLowerCase();
}
</script>

<template>
  <fieldset class="grid min-w-0 gap-2">
    <legend class="mb-2 text-sm font-medium">{{ t('printCompatibility') }}</legend>
    <div class="grid gap-3 md:grid-cols-[minmax(0,1fr)_auto] md:items-center">
      <Select
        :model-value="printer"
        :disabled="!printers.length"
        @update:model-value="selection = String($event ?? '')"
      >
        <SelectTrigger class="w-full min-w-0" :aria-label="t('printer')">
          <SelectValue :placeholder="t('selectPrinter')" />
        </SelectTrigger>
        <SelectContent>
          <SelectItem v-for="item in printers" :key="item.name" :value="item.name">
            {{ item.name }}
          </SelectItem>
        </SelectContent>
      </Select>
      <label class="flex items-center gap-2 text-sm">
        <input
          v-model="printAsImage"
          type="checkbox"
          :disabled="!printer"
          aria-describedby="print-compatibility-hint"
        />
        {{ t('printPdfAsImage') }}
      </label>
    </div>
    <p id="print-compatibility-hint" class="text-xs text-muted-foreground">
      {{ t('printPdfAsImageHint') }}
    </p>
  </fieldset>
</template>
