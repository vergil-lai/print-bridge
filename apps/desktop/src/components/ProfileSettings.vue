<script setup lang="ts">
import { useI18n } from 'vue-i18n';
import type { PrintProfile } from '@/types';
defineProps<{ profile: Partial<PrintProfile>; windows: boolean }>();
const { t } = useI18n();
</script>
<template>
  <span v-if="profile.paper" class="flex flex-wrap gap-x-3 gap-y-1 text-xs text-muted-foreground">
    <span>{{ profile.paper.width_mm }} × {{ profile.paper.height_mm }} mm</span>
    <span
      v-for="key in ['orientation', 'scale', 'color_mode', 'duplex', 'compatibility'] as const"
      v-show="key !== 'compatibility' || windows"
      :key="key"
      >{{ t('pf.' + key) }} · {{ t('pf.' + profile[key]) }}</span
    >
  </span>
</template>
