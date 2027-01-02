<script setup lang="ts">
import { computed, reactive, ref, watch } from 'vue';
import { useI18n } from 'vue-i18n';
import { DialogTitle } from 'reka-ui';
import { Button } from '@/components/ui/button';
import DesktopDialog from './DesktopDialog.vue';
import { fetchPapers, inspectProfiles } from '@/api';
import type { PrintProfile, PrinterInfo, PaperInfo } from '@/types';
const props = defineProps<{
  draft: PrintProfile;
  index: number;
  profiles: PrintProfile[];
  printers: PrinterInfo[];
  windows: boolean;
  busy: boolean;
  error: string;
  message: string;
}>();
const emit = defineEmits<{
  save: [profile: PrintProfile];
  test: [profile: PrintProfile];
  cancel: [];
}>();
const { t } = useI18n();
const form = reactive({ ...props.draft, paper: { ...props.draft.paper } });
const locked = ref(props.index >= 0);
const warning = ref(false);
const papers = ref<PaperInfo[]>([]);
const paperError = ref(false);
const check = ref('');
const fields = {
  orientation: ['auto', 'portrait', 'landscape'],
  color_mode: ['default', 'monochrome', 'color'],
  scale: ['actual', 'fit', 'shrink'],
  duplex: ['default', 'simplex', 'long-edge', 'short-edge'],
  compatibility: ['default', 'hdc', 'bitmap'],
};
const missing = computed(() => !props.printers.some((p) => p.name === form.printer_name));
const validSize = computed(() =>
  [form.paper.width_mm, form.paper.height_mm].every((n) => Number.isFinite(n) && n > 0),
);
const invalid = computed(() => {
  if (
    !/^[A-Za-z0-9_-]{1,64}$/.test(form.id) ||
    !form.name.trim() ||
    !form.printer_name ||
    !validSize.value
  )
    return 'invalid';
  if (
    props.profiles.some(
      (p, i) =>
        i !== props.index &&
        (p.id.toLowerCase() === form.id.toLowerCase() || p.name.trim() === form.name.trim()),
    )
  )
    return 'duplicate';
  return '';
});
const size = computed(() => {
  const { width_mm: w, height_mm: h } = form.paper;
  return (form.orientation === 'portrait' && w > h) || (form.orientation === 'landscape' && w < h)
    ? [h, w]
    : [w, h];
});
const customPaper = ref(false);
const selected = computed({
  get: () =>
    customPaper.value
      ? -1
      : papers.value.findIndex(
          (p) => p.width_mm === form.paper.width_mm && p.height_mm === form.paper.height_mm,
        ),
  set: (i: number) => {
    customPaper.value = i === -1;
    const p = papers.value[i];
    if (p) form.paper = { width_mm: p.width_mm, height_mm: p.height_mm };
  },
});
function value(): PrintProfile {
  return { ...form, name: form.name.trim(), paper: { ...form.paper } };
}
watch(
  [() => form.printer_name, missing],
  async ([name], _, cleanup) => {
    customPaper.value = false;
    papers.value = [];
    paperError.value = false;
    if (!name || missing.value) return;
    let active = true;
    cleanup(() => {
      active = false;
    });
    try {
      const list = await fetchPapers(name);
      if (active) papers.value = list;
    } catch {
      if (active) paperError.value = true;
    }
  },
  { immediate: true },
);
watch(
  [value, missing],
  ([p], _, cleanup) => {
    check.value = '';
    if (!p.printer_name) return;
    if (missing.value) {
      check.value = 'PRINTER_NOT_FOUND';
      return;
    }
    if (invalid.value) return;
    check.value = 'checking';
    let active = true;
    const timer = setTimeout(async () => {
      try {
        const [result] = await inspectProfiles([p]);
        if (active) check.value = result.error_code ?? (result.available ? '' : 'PRINT_FAILED');
      } catch {
        if (active) check.value = 'PRINT_FAILED';
      }
    }, 250);
    cleanup(() => {
      active = false;
      clearTimeout(timer);
    });
  },
  { immediate: true },
);
</script>
<template>
  <DesktopDialog :busy="busy" @cancel="emit('cancel')">
    <form
      class="mx-auto grid max-w-xl gap-4 rounded-xl border bg-background p-5 text-sm"
      @submit.prevent="!busy && !invalid && !check && emit('save', value())"
    >
      <DialogTitle class="text-base font-semibold">{{
        t(index < 0 ? 'pf.create' : 'pf.edit')
      }}</DialogTitle>
      <fieldset :disabled="busy" class="grid grid-cols-2 gap-3">
        <label
          >{{ t('pf.id')
          }}<input
            v-model="form.id"
            required
            :readonly="locked"
            placeholder="product-label"
            :title="t('pf.idHint')"
        /></label>
        <label>{{ t('pf.name') }}<input v-model="form.name" required /></label>
        <div class="col-span-2 text-xs text-muted-foreground">
          <span v-if="!locked">{{ t('pf.idHint') }}</span>
          <button v-else-if="!warning" class="underline" type="button" @click="warning = true">
            {{ t('pf.rename') }}
          </button>
          <span v-else class="text-amber-700 dark:text-amber-400"
            >{{ t('pf.renameHint') }}
            <button class="underline" type="button" @click="locked = false">
              {{ t('pf.unlock') }}
            </button></span
          >
        </div>
        <label
          >{{ t('printer')
          }}<select v-model="form.printer_name" required>
            <option disabled value="">{{ t('pf.printer') }}</option>
            <option v-if="form.printer_name && missing" disabled :value="form.printer_name">
              {{ form.printer_name }}
            </option>
            <option v-for="p in printers" :key="p.name">{{ p.name }}</option>
          </select></label
        >
        <label
          >{{ t('pf.paper')
          }}<select v-model="selected">
            <option :value="-1">{{ t('pf.custom') }}</option>
            <option v-for="(p, i) in papers" :key="p.id" :value="i">
              {{ p.name }} · {{ p.width_mm }} × {{ p.height_mm }}
            </option>
          </select></label
        >
        <span v-if="paperError" class="col-span-2 text-amber-700">{{
          t('refreshPapersFailed')
        }}</span>
        <label
          >{{ t('pf.width')
          }}<input v-model.number="form.paper.width_mm" required type="number" step="any" min="0"
        /></label>
        <label
          >{{ t('pf.height')
          }}<input v-model.number="form.paper.height_mm" required type="number" step="any" min="0"
        /></label>
        <template v-for="(values, key) in fields" :key="key"
          ><label v-if="windows || key !== 'compatibility'"
            >{{ t('pf.' + key)
            }}<select v-model="form[key]">
              <option v-for="option in values" :key="option" :value="option">
                {{ t('pf.' + option) }}
              </option>
            </select></label
          ></template
        >
        <div
          v-if="validSize"
          class="flex items-center justify-center gap-2 rounded-md bg-muted p-2 text-xs"
          :class="{ 'col-span-2': windows }"
        >
          <span
            class="grid place-items-center border border-muted-foreground bg-background"
            aria-hidden="true"
            :style="{
              width: (44 * size[0]) / Math.max(...size) + 'px',
              height: (44 * size[1]) / Math.max(...size) + 'px',
            }"
            >↑</span
          >
          {{ t('pf.' + form.orientation) }} · {{ size[0] }} × {{ size[1] }} mm
        </div>
      </fieldset>
      <p
        v-if="invalid || check || error || message"
        role="status"
        class="text-xs wrap-anywhere"
        :class="{ 'text-destructive': invalid || error || (check && check !== 'checking') }"
      >
        {{ invalid ? t('pf.' + invalid) : check ? t('pf.' + check) : error || message }}
      </p>
      <div class="flex gap-2">
        <Button
          variant="outline"
          type="button"
          :disabled="busy || !!invalid || !!check"
          @click="emit('test', value())"
          >{{ t('testPrint') }}</Button
        >
        <Button
          class="ml-auto"
          variant="outline"
          type="button"
          :disabled="busy"
          @click="emit('cancel')"
          >{{ t('cancel') }}</Button
        >
        <Button type="submit" :disabled="busy || !!invalid || !!check">{{ t('save') }}</Button>
      </div>
    </form>
  </DesktopDialog>
</template>
<style scoped>
label {
  display: grid;
  gap: 0.375rem;
  min-width: 0;
}
input,
select {
  border: 1px solid var(--input);
  background: var(--background);
  border-radius: 0.375rem;
  min-width: 0;
  width: 100%;
  height: 2.25rem;
  padding: 0 0.625rem;
}
input:read-only {
  background: var(--muted);
}
</style>
