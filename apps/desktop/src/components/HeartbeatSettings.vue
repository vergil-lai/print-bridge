<script setup lang="ts">
import { computed, onMounted, onBeforeUnmount, ref, watch } from 'vue';
import { useI18n } from 'vue-i18n';
import type { AgentConfig } from '@/types';
import { heartbeatStatus, testHeartbeat, retryHeartbeat } from '@/api';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import { Switch } from '@/components/ui/switch';

const props = defineProps<{ config: AgentConfig }>();
const h = defineModel<AgentConfig['remote']['heartbeat']>({ required: true });
const { t } = useI18n();
const inherited = computed(() => h.value.endpoint_url === null);
const target = computed(() => {
  const url = h.value.endpoint_url ?? props.config.remote.endpoint_url;
  if (!url?.trim()) return '';
  try {
    const u = new URL(url);
    return ['https:', 'http:'].includes(u.protocol) && !u.username && !u.password && !u.hash
      ? u.origin + u.pathname
      : '';
  } catch {
    return '';
  }
});
const auth = computed(() =>
  inherited.value
    ? props.config.remote.bearer_token?.trim()
      ? t('hb.taskToken')
      : t('hb.none')
    : h.value.bearer_token?.trim()
      ? t('hb.token')
      : t('hb.none'),
);
const result = ref('');
const busy = ref(false);
const status = ref<Awaited<ReturnType<typeof heartbeatStatus>>>();
let timer: ReturnType<typeof setInterval>;
let revision = 0;
watch(
  () => props.config.remote,
  () => {
    revision++;
    result.value = '';
  },
  { deep: true, flush: 'sync' },
);

function changeUrl(url: string | null) {
  if (h.value.endpoint_url !== url) h.value = { ...h.value, endpoint_url: url, bearer_token: null };
  result.value = '';
}
async function refresh() {
  try {
    status.value = await heartbeatStatus();
  } catch {
    status.value = undefined;
  }
}
async function submit(retry: boolean) {
  const tested = revision;
  busy.value = true;
  result.value = '';
  try {
    if (retry) await retryHeartbeat();
    else await testHeartbeat(props.config);
    if (tested !== revision) return;
    result.value = t(retry ? 'hb.retried' : 'hb.passed');
    await refresh();
  } catch (e) {
    if (tested === revision) result.value = String((e as Error)?.message ?? t('hb.failed'));
  } finally {
    busy.value = false;
  }
}
onMounted(() => {
  void refresh();
  timer = setInterval(refresh, 5000);
});
onBeforeUnmount(() => clearInterval(timer));
</script>
<template>
  <section
    class="grid min-w-0 gap-3 border-t pt-5 md:border-t-0 md:border-l md:pt-0 md:pl-5"
    aria-labelledby="heartbeat-title"
  >
    <div class="flex flex-wrap items-center gap-3">
      <h2 id="heartbeat-title">
        <Label for="hb-enabled" class="text-base font-semibold">{{ t('hb.title') }}</Label>
      </h2>
      <Switch id="hb-enabled" v-model="h.enabled" />
      <span v-if="!h.enabled" class="text-xs text-muted-foreground">{{ t('offHint') }}</span>
    </div>
    <p class="text-muted-foreground text-sm">{{ t('hb.privacy') }}</p>
    <p v-if="h.enabled && !config.remote.enabled" class="text-sm font-medium">{{ t('hb.only') }}</p>
    <div class="flex items-center justify-between gap-3">
      <Label for="hb-share">{{ t('hb.share') }}</Label>
      <Switch
        id="hb-share"
        :model-value="inherited"
        @update:model-value="changeUrl($event ? null : '')"
      />
    </div>
    <template v-if="!inherited">
      <Label for="hb-url">{{ t('hb.url') }}</Label>
      <Input
        id="hb-url"
        type="url"
        :model-value="h.endpoint_url ?? ''"
        @update:model-value="changeUrl(String($event))"
        placeholder="https://monitor.example.net/heartbeat"
      />
      <Label for="hb-token">{{ t('hb.token') }}</Label>
      <Input
        id="hb-token"
        type="password"
        autocomplete="new-password"
        :model-value="h.bearer_token ?? ''"
        @update:model-value="h.bearer_token = String($event) || null"
        :placeholder="t('hb.hint')"
      />
    </template>
    <p v-if="target" class="text-muted-foreground text-sm wrap-anywhere">
      {{ target }} · {{ auth }}
    </p>
    <p v-else-if="h.enabled || !inherited" class="text-destructive text-sm">
      {{ t('hb.missing') }}
    </p>
    <Label for="hb-seconds">{{ t('hb.range') }}</Label>
    <Input
      id="hb-seconds"
      type="number"
      min="10"
      max="3600"
      :model-value="h.interval_seconds"
      @update:model-value="h.interval_seconds = Number($event)"
    />
    <div class="flex items-center justify-between">
      <Label for="hb-printers">{{ t('hb.printers') }}</Label
      ><Switch id="hb-printers" v-model="h.include_printers" />
    </div>
    <div class="flex items-center justify-between">
      <Label for="hb-virtual">{{ t('hb.virtual') }}</Label
      ><Switch
        id="hb-virtual"
        v-model="h.include_virtual_printers"
        :disabled="!h.include_printers"
      />
    </div>
    <div class="text-muted-foreground text-sm wrap-anywhere">
      <p>
        {{ t('hb.success') }} ·
        {{ status?.last_success_at ? new Date(status.last_success_at).toLocaleString() : '—' }}
      </p>
      <p>
        {{ t('hb.error') }} · {{ status?.last_error ?? '—' }}
        {{ status?.paused ? t('hb.paused') : '' }}
      </p>
    </div>
    <div class="flex gap-2">
      <Button type="button" variant="outline" :disabled="busy || !target" @click="submit(false)">{{
        t('hb.test')
      }}</Button>
      <Button
        v-if="status?.paused"
        type="button"
        variant="outline"
        :disabled="busy"
        @click="submit(true)"
        >{{ t('hb.retry') }}</Button
      >
    </div>
    <p v-if="result" role="status" class="text-sm wrap-anywhere">{{ result }}</p>
  </section>
</template>
