<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import { useI18n } from 'vue-i18n';
import { CircleCheck, CircleX, RefreshCw, TriangleAlert, X } from '@lucide/vue';
import {
  DialogClose,
  DialogContent,
  DialogDescription,
  DialogOverlay,
  DialogPortal,
  DialogRoot,
  DialogTitle,
} from 'reka-ui';
import { exportDiagnosticReport, runDoctor } from '@/api';
import { save } from '@tauri-apps/plugin-dialog';
import { groupDoctorChecks } from '@/doctor-display';
import { Button } from '@/components/ui/button';
import type { DoctorReport } from '@/types';

const open = defineModel<boolean>('open', { required: true });
const emit = defineEmits<{ 'status-change': [needsAttention: boolean] }>();
const { locale, t } = useI18n();

const loading = ref(false);
const exporting = ref(false);
defineExpose({ exporting });
const exportMessage = ref('');
const exportFailed = ref(false);
const report = ref<DoctorReport | null>(null);
const callFailed = ref(false);
const completedAt = ref<Date | null>(null);
const checks = computed(() => {
  const all = groupDoctorChecks(report.value?.checks ?? []).flatMap((group) => group.checks);
  return {
    issues: [
      ...all.filter(({ check }) => check.status === 'FAIL'),
      ...all.filter(({ check }) => check.status === 'WARN'),
    ],
    passed: all.filter(({ check }) => check.status === 'PASS'),
  };
});
const completedTime = computed(() =>
  completedAt.value
    ? new Intl.DateTimeFormat(locale.value, {
        hour: '2-digit',
        minute: '2-digit',
        second: '2-digit',
      }).format(completedAt.value)
    : '',
);

async function detect(): Promise<void> {
  if (loading.value) return;
  loading.value = true;
  completedAt.value = null;
  callFailed.value = false;
  report.value = null;
  try {
    report.value = await runDoctor();
    completedAt.value = new Date();
    emit('status-change', report.value.summary.fail > 0);
  } catch {
    callFailed.value = true;
    emit('status-change', true);
  } finally {
    loading.value = false;
  }
}

async function exportReport(): Promise<void> {
  if (exporting.value) return;
  exporting.value = true;
  exportMessage.value = '';
  exportFailed.value = false;
  try {
    const path = await save({
      defaultPath: 'printbridge-diagnostics.json',
      filters: [{ name: 'PrintBridge Diagnostics', extensions: ['json'] }],
    });
    if (!path) return;
    await exportDiagnosticReport(path);
    exportMessage.value = 'doctor.exported';
  } catch {
    exportFailed.value = true;
    exportMessage.value = 'doctor.exportFailed';
  } finally {
    exporting.value = false;
  }
}

watch(
  open,
  (isOpen) => {
    if (isOpen && !loading.value) void detect();
  },
  { immediate: true },
);
</script>

<template>
  <DialogRoot v-model:open="open">
    <DialogPortal>
      <DialogOverlay class="fixed inset-0 z-50 bg-black/40" />
      <DialogContent
        class="fixed inset-y-0 right-0 z-50 flex w-full max-w-md flex-col border-l bg-background shadow-xl"
      >
        <header class="flex items-start justify-between gap-4 border-b p-5">
          <div>
            <DialogTitle class="text-lg font-semibold">{{ t('doctor.title') }}</DialogTitle>
            <DialogDescription class="mt-1 text-sm text-muted-foreground">
              {{
                completedTime
                  ? t('doctor.completedAt', { time: completedTime })
                  : t('doctor.description')
              }}
            </DialogDescription>
          </div>
          <DialogClose as-child>
            <button type="button" class="rounded-md p-1" :aria-label="t('doctor.close')">
              <X class="size-4" />
            </button>
          </DialogClose>
        </header>

        <div class="min-h-0 flex-1 overflow-y-auto p-5">
          <p v-if="loading" data-testid="doctor-loading" class="text-sm text-muted-foreground">
            {{ t('doctor.running') }}
          </p>
          <div
            v-else-if="callFailed"
            class="rounded-md border border-destructive/30 bg-destructive/10 p-4 text-sm text-destructive"
          >
            {{ t('doctor.runFailed') }}
          </div>
          <template v-else-if="report">
            <div class="flex flex-wrap gap-x-5 gap-y-1 text-sm font-medium tabular-nums">
              <span class="flex items-center gap-1.5 text-red-800 dark:text-red-300">
                <CircleX class="size-4" />{{ t('doctor.failCount') }} {{ report.summary.fail }}
              </span>
              <span class="flex items-center gap-1.5 text-amber-800 dark:text-amber-300">
                <TriangleAlert class="size-4" />{{ t('doctor.warnCount') }}
                {{ report.summary.warn }}
              </span>
              <span class="flex items-center gap-1.5 text-emerald-800 dark:text-emerald-300">
                <CircleCheck class="size-4" />{{ t('doctor.passCount') }} {{ report.summary.pass }}
              </span>
            </div>

            <section
              v-for="item in checks.issues"
              :key="item.check.code"
              class="mt-4 rounded-lg p-3 text-sm wrap-anywhere"
              :class="item.check.status === 'FAIL' ? 'bg-red-500/10' : 'bg-amber-500/10'"
            >
              <h3
                class="flex items-center gap-2 font-semibold"
                :class="
                  item.check.status === 'FAIL'
                    ? 'text-red-800 dark:text-red-300'
                    : 'text-amber-800 dark:text-amber-300'
                "
              >
                <CircleX v-if="item.check.status === 'FAIL'" class="size-4 shrink-0" />
                <TriangleAlert v-else class="size-4 shrink-0" />
                {{ t('doctor.groups.' + item.group) }} · {{ t(item.titleKey) }}
              </h3>
              <p class="mt-1">{{ t(item.resultKey) }}</p>
              <code v-if="item.technicalCode" class="block text-xs">{{ item.technicalCode }}</code>
              <p v-if="item.suggestionKey" class="mt-1 text-muted-foreground">
                {{ t(item.suggestionKey) }}
              </p>
            </section>

            <details
              v-if="checks.passed.length"
              :open="!checks.issues.length"
              class="mt-5 border-t pt-3 text-sm"
            >
              <summary class="cursor-pointer font-medium">
                {{ t('doctor.passedChecks') }} ({{ checks.passed.length }})
              </summary>
              <div v-for="item in checks.passed" :key="item.check.code" class="mt-3 wrap-anywhere">
                <p class="font-medium">
                  {{ t('doctor.groups.' + item.group) }} · {{ t(item.titleKey) }}
                </p>
                <p class="text-muted-foreground">{{ t(item.resultKey) }}</p>
                <code v-if="item.technicalCode" class="text-xs">{{ item.technicalCode }}</code>
              </div>
            </details>
          </template>
        </div>

        <footer class="border-t px-5 py-3">
          <p class="mb-3 text-xs text-muted-foreground">{{ t('doctor.exportHint') }}</p>
          <p
            v-if="exportMessage"
            role="status"
            class="mb-3 text-sm"
            :class="{ 'text-destructive': exportFailed }"
          >
            {{ t(exportMessage) }}
          </p>
          <div class="flex flex-wrap gap-2">
            <Button
              data-testid="doctor-export"
              variant="outline"
              class="flex-1"
              :disabled="loading || exporting"
              @click="exportReport"
            >
              {{ t(exporting ? 'doctor.exporting' : 'doctor.exportReport') }}
            </Button>
            <Button
              data-testid="doctor-retry"
              variant="outline"
              :disabled="loading || exporting"
              @click="detect"
            >
              <RefreshCw class="size-4" :class="{ 'animate-spin': loading }" />
              {{ t('doctor.retry') }}
            </Button>
          </div>
        </footer>
      </DialogContent>
    </DialogPortal>
  </DialogRoot>
</template>
