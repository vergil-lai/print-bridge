<script setup lang="ts">
import { ref, watch } from 'vue';
import { useI18n } from 'vue-i18n';
import { Copy, Plus, RefreshCw, TriangleAlert, CircleCheck } from '@lucide/vue';
import { DialogTitle } from 'reka-ui';
import { Button } from '@/components/ui/button';
import DesktopDialog from './DesktopDialog.vue';
import ProfileEditor from './ProfileEditor.vue';
import ProfileSettings from './ProfileSettings.vue';
import { fetchPrinters, inspectProfiles, printProfileTest } from '@/api';
import type { PrintProfile, PrinterInfo, ProfileInfo } from '@/types';
const props = defineProps<{
  profiles: PrintProfile[];
  windows: boolean;
  persist: (profiles: PrintProfile[]) => Promise<void>;
}>();
const { t } = useI18n();
const printers = ref<PrinterInfo[]>([]);
const checks = ref<Record<string, ProfileInfo>>({});
const editing = ref<{ index: number; draft: PrintProfile } | null>(null);
const deleting = ref<PrintProfile | null>(null);
const waiting = ref(false);
const refreshing = ref(false);
const error = ref('');
const message = ref('');
let generation = 0;
function installedName(name: string) {
  if (!props.windows) return name;
  return printers.value.find((p) => p.name.toLowerCase() === name.toLowerCase())?.name ?? name;
}
async function refresh(manual = false) {
  const version = ++generation;
  refreshing.value = true;
  error.value = '';
  checks.value = {};
  try {
    const devices = await fetchPrinters();
    if (version !== generation) return;
    printers.value = devices;
    const infos = props.profiles.length ? await inspectProfiles(props.profiles, manual) : [];
    if (version === generation) checks.value = Object.fromEntries(infos.map((p) => [p.id, p]));
  } catch {
    if (version === generation) error.value = t('pf.PRINT_FAILED');
  } finally {
    if (version === generation) refreshing.value = false;
  }
}
watch(
  () => props.profiles,
  () => refresh(),
  { immediate: true },
);
function open(source?: PrintProfile, duplicate = false) {
  error.value = '';
  message.value = '';
  const draft: PrintProfile = source
    ? { ...source, printer_name: installedName(source.printer_name), paper: { ...source.paper } }
    : {
        id: '',
        name: '',
        printer_name: '',
        paper: { width_mm: 210, height_mm: 297 },
        orientation: 'auto',
        color_mode: 'default',
        scale: 'fit',
        duplex: 'default',
        compatibility: 'default',
      };
  if (duplicate) {
    draft.id = '';
    draft.name = '';
  }
  editing.value = { index: source && !duplicate ? props.profiles.indexOf(source) : -1, draft };
}
async function run(action: () => Promise<void>) {
  if (waiting.value) return;
  waiting.value = true;
  error.value = '';
  message.value = '';
  try {
    await action();
  } catch (e) {
    const code = e instanceof Error ? e.message : String(e);
    error.value = t('pf.' + code, code);
  } finally {
    waiting.value = false;
  }
}
function save(profile: PrintProfile) {
  const index = editing.value!.index;
  const next = [...props.profiles];
  next[index < 0 ? next.length : index] = profile;
  return run(async () => {
    await props.persist(next);
    editing.value = null;
  });
}
function remove() {
  return run(async () => {
    await props.persist(props.profiles.filter((p) => p.id !== deleting.value?.id));
    deleting.value = null;
  });
}
function test(profile: PrintProfile) {
  return run(async () => {
    await printProfileTest(profile);
    message.value = t('testPrintSubmitted');
  });
}
function copy(id: string) {
  return run(async () => {
    await navigator.clipboard.writeText(id);
    message.value = t('pf.copied');
  });
}
</script>
<template>
  <section class="grid gap-3">
    <div class="flex justify-between gap-2">
      <Button variant="outline" :disabled="refreshing || waiting" @click="refresh(true)"
        ><RefreshCw :class="{ 'animate-spin': refreshing }" />{{ t('refresh') }}</Button
      >
      <Button :disabled="waiting" @click="open()"><Plus />{{ t('pf.create') }}</Button>
    </div>
    <p
      v-if="!editing && !deleting && (error || message)"
      role="status"
      class="text-sm"
      :class="{ 'text-destructive': error }"
    >
      {{ error || message }}
    </p>
    <p
      v-if="!profiles.length"
      class="rounded-lg border border-dashed px-5 py-10 text-center text-sm text-muted-foreground"
    >
      {{ t('pf.empty') }}
    </p>
    <article
      v-for="p in profiles"
      :key="p.id"
      class="grid min-w-0 gap-3 rounded-xl border bg-card p-4 text-sm wrap-anywhere"
    >
      <div class="flex flex-wrap items-center justify-between gap-2">
        <div class="flex flex-wrap items-center gap-2">
          <h2 class="font-semibold">{{ p.name }}</h2>
          <button
            class="inline-flex items-center gap-1 rounded bg-muted px-2 py-1 font-mono text-xs hover:underline"
            :title="t('pf.copyId')"
            @click="copy(p.id)"
          >
            {{ p.id }}<Copy class="size-3" />
          </button>
        </div>
        <span
          v-if="checks[p.id]?.available"
          class="flex items-center gap-1 text-xs text-emerald-700 dark:text-emerald-400"
          ><CircleCheck class="size-4" />{{ t('pf.available') }}</span
        >
        <span v-else-if="refreshing">{{ t('pf.checking') }}</span>
        <span v-else class="flex items-center gap-1 text-xs text-amber-700 dark:text-amber-400"
          ><TriangleAlert class="size-4 text-yellow-500" />{{
            t('pf.' + (checks[p.id]?.error_code ?? 'PRINT_FAILED'))
          }}</span
        >
      </div>
      <span>{{ installedName(p.printer_name) }}</span>
      <ProfileSettings :profile="p" :windows="windows" />
      <div class="flex flex-wrap gap-2">
        <Button variant="outline" size="sm" @click="open(p)">{{
          t(checks[p.id]?.error_code === 'PRINTER_NOT_FOUND' ? 'pf.rebind' : 'pf.edit')
        }}</Button>
        <Button variant="outline" size="sm" @click="open(p, true)">{{ t('pf.copy') }}</Button>
        <Button
          variant="outline"
          size="sm"
          :disabled="waiting || !checks[p.id]?.available"
          @click="test(p)"
          >{{ t('testPrint') }}</Button
        >
        <Button
          class="ml-auto text-destructive"
          variant="ghost"
          size="sm"
          @click="
            error = '';
            deleting = p;
          "
          >{{ t('pf.remove') }}</Button
        >
      </div>
    </article>
    <ProfileEditor
      v-if="editing"
      v-bind="editing"
      :profiles="profiles"
      :printers="printers"
      :windows="windows"
      :busy="waiting"
      :error="error"
      :message="message"
      @cancel="
        editing = null;
        error = '';
        message = '';
      "
      @save="save"
      @test="test"
    />
    <DesktopDialog v-if="deleting" :busy="waiting" @cancel="deleting = null">
      <div class="mx-auto grid max-w-md gap-4 rounded-lg border bg-background p-5 text-sm">
        <DialogTitle class="font-semibold">{{ t('pf.remove') }} · {{ deleting.name }}</DialogTitle>
        <p class="wrap-anywhere">{{ deleting.id }} — {{ t('pf.removeHint') }}</p>
        <p v-if="error" role="alert" class="text-destructive">{{ error }}</p>
        <div class="flex justify-end gap-2">
          <Button variant="outline" :disabled="waiting" @click="deleting = null">{{
            t('cancel')
          }}</Button
          ><Button variant="destructive" :disabled="waiting" @click="remove">{{
            t('pf.remove')
          }}</Button>
        </div>
      </div>
    </DesktopDialog>
  </section>
</template>
