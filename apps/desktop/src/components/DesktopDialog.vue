<script setup lang="ts">
import { DialogContent, DialogOverlay, DialogPortal, DialogRoot } from 'reka-ui';

defineProps<{ busy?: boolean; confirmation?: boolean }>();
const emit = defineEmits<{ cancel: [] }>();
const previous = document.activeElement;

function restoreFocus() {
  if (previous instanceof HTMLElement) previous.focus({ preventScroll: true });
}
</script>

<template>
  <DialogRoot :open="true" @update:open="!$event && !busy && emit('cancel')">
    <DialogPortal>
      <DialogOverlay
        class="fixed inset-0 bg-black/40"
        :class="confirmation ? 'z-[1000000010]' : 'z-50'"
      />
      <DialogContent
        as-child
        class="fixed top-1/2 left-1/2 max-h-[calc(100vh-2rem)] w-[calc(100vw-2rem)] -translate-x-1/2 -translate-y-1/2 overflow-y-auto"
        :class="confirmation ? 'z-[1000000011]' : 'z-50'"
        :aria-describedby="undefined"
        @close-auto-focus.prevent="restoreFocus"
      >
        <slot />
      </DialogContent>
    </DialogPortal>
  </DialogRoot>
</template>
