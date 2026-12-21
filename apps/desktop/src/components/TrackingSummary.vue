<script setup lang="ts">
import { computed } from 'vue';
import { useI18n } from 'vue-i18n';
import type { JobEvent } from '@/types';
const props = defineProps<{ event: JobEvent }>();
const { t, te } = useI18n();
const label = computed(() => {
  const e = props.event;
  if (e.status === 'blocked' && e.reasons.includes('paper_out'))
    return t('monitor.paper_out') + ' · ' + t('monitor.blocked');
  if (e.status === 'completed')
    return t(e.confirmation === 'device' ? 'monitor.deviceDone' : 'monitor.spoolerDone');
  return t('monitor.' + e.status);
});
</script>
<template>
  <div class="grid gap-1 text-xs">
    <strong
      >{{ label }}
      <span v-if="event.outcome === 'warnings' || event.outcome === 'errors'"
        >· {{ t('monitor.' + event.outcome) }}</span
      ></strong
    >
    <span v-if="event.submission === 'uncertain'">{{ t('monitor.uncertain') }}</span>
    <span v-if="event.tracking === 'unsupported'">{{ t('monitor.unsupported') }}</span>
    <span
      v-for="reason in event.reasons.filter((r) => r !== 'paper_out' || event.status !== 'blocked')"
      :key="reason"
      >{{ te('monitor.' + reason) ? t('monitor.' + reason) : reason }}</span
    >
    <span
      >{{ t('monitor.' + event.source) }} · #{{ event.system_job_id ?? '—' }} ·
      {{ event.printed_pages ?? '—' }} / {{ event.total_pages ?? '—' }}</span
    >
    <span class="text-muted-foreground"
      >{{ new Date(event.observed_at).toLocaleString() }}
      {{ event.stale ? t('monitor.stale') : '' }}</span
    >
  </div>
</template>
