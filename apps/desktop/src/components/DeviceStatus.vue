<script setup lang="ts">
import { computed, ref, watch } from 'vue';
import { useI18n } from 'vue-i18n';
import { printerStatus } from '@/api';
import type { DeviceAction, DeviceReport, PrinterInfo } from '@/types';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Label } from '@/components/ui/label';
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '@/components/ui/select';

const props = defineProps<{ printers: PrinterInfo[]; defaultPrinter: string }>();
const { t, te } = useI18n();
const open = ref(false);
const selected = ref('');
const queue = computed(() => {
  const name = selected.value || props.defaultPrinter;
  return (
    props.printers.find((p) => p.name === name)?.name ??
    props.printers.find((p) => p.name.toLowerCase() === name.toLowerCase())?.name ??
    ''
  );
});
const endpoint = ref('');
const username = ref('');
const secret = ref('');
const report = ref<DeviceReport>();
const message = ref('');
const busy = ref(false);
let seq = 0;
const savedEndpoint = ref('');
const savedUsername = ref('');
const dirty = computed(
  () =>
    endpoint.value !== savedEndpoint.value ||
    username.value !== savedUsername.value ||
    !!secret.value,
);
defineExpose({ dirty, busy, save: () => run('save') });
const samples = computed(() => [report.value?.system, report.value?.device].filter((s) => !!s));
function reason(value: string) {
  const [key, ...extra] = value.split(':');
  return [key, ...extra]
    .map((k) =>
      k === 'warning' ? t('monitor.warningLevel') : te('monitor.' + k) ? t('monitor.' + k) : k,
    )
    .join(' · ');
}
async function run(action: DeviceAction['action']) {
  const id = ++seq;
  if (!queue.value) return;
  message.value = '';
  busy.value = true;
  try {
    const req: DeviceAction =
      action === 'test' || action === 'save'
        ? {
            action,
            link: {
              endpoint: endpoint.value.trim(),
              username: username.value,
              secret: secret.value,
            },
          }
        : { action };
    const next = await printerStatus(queue.value, req);
    if (seq !== id) return false;
    if (action === 'test') {
      report.value = {
        ...next,
        endpoint: report.value?.endpoint ?? null,
        has_secret: report.value?.has_secret ?? false,
      };
    } else {
      report.value = next;
      if (action !== 'refresh') {
        endpoint.value = next.endpoint ?? '';
        username.value = next.username ?? '';
        savedEndpoint.value = endpoint.value;
        savedUsername.value = username.value;
        secret.value = '';
        if (action !== 'inspect') message.value = t('monitor.saved');
      }
    }
    return true;
  } catch {
    if (id === seq) message.value = t('monitor.failedQuery');
    return false;
  } finally {
    if (id === seq) busy.value = false;
  }
}
watch([queue, open], ([name, expanded], [previous]) => {
  if (name === previous && (!expanded || dirty.value || busy.value)) return;
  savedEndpoint.value = '';
  savedUsername.value = '';
  seq++;
  busy.value = false;
  report.value = undefined;
  secret.value = '';
  endpoint.value = '';
  username.value = '';
  message.value = '';
  if (open.value && queue.value) void run('inspect');
});
</script>
<template>
  <details @toggle="open = ($event.target as HTMLDetailsElement).open">
    <summary class="cursor-pointer text-sm font-medium">{{ t('monitor.settings') }}</summary>
    <div v-if="open" class="mt-3 grid gap-3 text-sm">
      <Select :model-value="queue" @update:model-value="selected = String($event ?? '')">
        <SelectTrigger :aria-label="t('monitor.queue')" class="w-full"
          ><SelectValue :placeholder="t('selectPrinter')"
        /></SelectTrigger>
        <SelectContent
          ><SelectItem v-for="p in printers" :key="p.name" :value="p.name">{{
            p.name
          }}</SelectItem></SelectContent
        >
      </Select>
      <template v-if="queue">
        <p v-if="report && !report.endpoint" class="text-muted-foreground">
          {{ t('monitor.unbound') }}
        </p>
        <Label for="device-endpoint">{{ t('monitor.endpoint') }}</Label>
        <Input
          id="device-endpoint"
          v-model="endpoint"
          placeholder="ipps://printer.local:631/ipp/print · snmp://192.168.1.5:161"
          :disabled="busy"
          @input="
            secret = '';
            username = '';
          "
        />
        <template v-if="endpoint.startsWith('ipps://')">
          <Label for="device-user">{{ t('monitor.account') }}</Label>
          <Input
            id="device-user"
            v-model="username"
            :disabled="busy"
            autocomplete="off"
            @input="secret = ''"
          />
        </template>
        <template v-if="endpoint.startsWith('snmp://') || endpoint.startsWith('ipps://')">
          <p v-if="endpoint.startsWith('snmp://')" class="text-amber-700 dark:text-amber-400">
            {{ t('monitor.warning') }}
          </p>
          <Label for="device-secret">{{ t('monitor.pass') }}</Label>
          <Input
            id="device-secret"
            v-model="secret"
            type="password"
            :disabled="busy"
            autocomplete="new-password"
            :placeholder="
              report?.has_secret && report.endpoint === endpoint ? t('monitor.keep') : ''
            "
          />
        </template>
        <div class="flex flex-wrap gap-2">
          <Button variant="outline" :disabled="busy || !endpoint" @click="run('test')">{{
            t('monitor.test')
          }}</Button>
          <Button :disabled="busy || !endpoint" @click="run('save')">{{
            t('monitor.save')
          }}</Button>
          <Button variant="outline" :disabled="busy || !report?.endpoint" @click="run('disable')">{{
            t('monitor.disable')
          }}</Button>
          <Button variant="outline" :disabled="busy" @click="run('refresh')">{{
            t('monitor.refresh')
          }}</Button>
        </div>
        <p v-if="report?.agent_online" class="text-xs text-muted-foreground">
          {{ t('monitor.online') }}
        </p>
        <p role="status">{{ message }}</p>
        <div v-for="s in samples" :key="s.source" class="grid gap-1 rounded-md border p-3">
          <strong
            >{{ t('monitor.' + s.source) }} ·
            {{ t('monitor.' + (s.state === 'unknown' ? 'na' : s.state)) }}</strong
          >
          <span
            >{{ t('monitor.' + (s.reachability === 'unknown' ? 'na' : s.reachability)) }} ·
            {{
              t(
                'monitor.' +
                  (s.accepting_jobs === null
                    ? 'na'
                    : s.accepting_jobs
                      ? 'accepting'
                      : 'notAccepting'),
              )
            }}
            · {{ t('monitor.queued') }} {{ s.queued_jobs ?? '—' }}</span
          >
          <span v-for="r in s.reasons" :key="r">{{ reason(r) }}</span>
          <span v-if="s.error" class="text-destructive"
            >{{ t('monitor.failedQuery') }} ({{ s.error }})</span
          >
          <span class="text-xs text-muted-foreground"
            >{{ new Date(s.observed_at).toLocaleString() }}
            {{ s.stale ? t('monitor.stale') : '' }}</span
          >
        </div>
        <p class="text-xs text-muted-foreground">{{ t('monitor.noMapping') }}</p>
      </template>
    </div>
  </details>
</template>
