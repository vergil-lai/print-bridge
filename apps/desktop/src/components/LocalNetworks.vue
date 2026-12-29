<script setup lang="ts">
import { onMounted, shallowRef } from 'vue';
import { useI18n } from 'vue-i18n';
import { RefreshCw } from '@lucide/vue';
import { getLocalNetworks } from '@/api';
import { Button } from '@/components/ui/button';
import { Badge } from '@/components/ui/badge';

defineProps<{ allowedIps: string[]; busy?: boolean }>();
const emit = defineEmits<{ allow: [cidr: string] }>();
const { t } = useI18n();
const networks = shallowRef<Awaited<ReturnType<typeof getLocalNetworks>> | null>();
const changed = shallowRef(false);

async function refresh() {
  changed.value = false;
  networks.value = undefined;
  try {
    networks.value = await getLocalNetworks();
  } catch {
    networks.value = null;
  }
}

async function allow(cidr: string) {
  if (!networks.value) return;
  await refresh();
  if (!networks.value) return;
  if (networks.value.some((network) => network.cidr === cidr)) emit('allow', cidr);
  else changed.value = true;
}

onMounted(refresh);
</script>

<template>
  <div class="grid gap-2 rounded-md border p-3">
    <div class="flex items-center justify-between gap-2">
      <p class="text-xs text-muted-foreground" role="status">
        <template v-if="networks === undefined">{{ t('loading') }}</template>
        <template v-else-if="networks === null">{{ t('lanFailed') }}</template>
        <template v-else-if="changed">{{ t('lanChanged') }}</template>
        <template v-else>{{ t(networks.length ? 'lanHint' : 'lanEmpty') }}</template>
      </p>
      <Button
        variant="ghost"
        size="icon-sm"
        :aria-label="t('refresh')"
        :disabled="busy || networks === undefined"
        @click="refresh"
      >
        <RefreshCw class="size-4" :class="{ 'animate-spin': networks === undefined }" />
      </Button>
    </div>
    <div
      v-for="{ cidr, ip, interface: name } in networks"
      :key="cidr"
      class="flex flex-wrap items-center justify-between gap-2"
    >
      <div class="min-w-0 wrap-anywhere">
        <p class="text-sm font-medium">{{ cidr }}</p>
        <p class="text-xs text-muted-foreground">{{ name }} · {{ ip }}</p>
      </div>
      <Badge v-if="allowedIps.includes(cidr)" variant="secondary">{{ t('lanAdded') }}</Badge>
      <Button
        v-else
        size="sm"
        variant="outline"
        :disabled="busy"
        :aria-label="`${t('allowLan')} ${cidr}`"
        @click="allow(cidr)"
      >
        {{ t('allowLan') }}
      </Button>
    </div>
  </div>
</template>
