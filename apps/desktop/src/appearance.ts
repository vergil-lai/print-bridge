import { onBeforeUnmount, ref, watch } from 'vue';

export type ThemeMode = 'system' | 'light' | 'dark';

function read(key: string) {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
}

function write(key: string, value: string) {
  try {
    localStorage.setItem(key, value);
  } catch {
    // 存储受限时仍保留本次窗口的选择。
  }
}

/** 在首次渲染前应用偏好，Portal 与主页面共用根元素。 */
export function useAppearance() {
  const stored = read('printbridge.theme');
  const themeMode = ref<ThemeMode>(stored === 'light' || stored === 'dark' ? stored : 'system');
  const query = window.matchMedia('(prefers-color-scheme: dark)');
  const root = document.documentElement;

  function applyColor() {
    const dark = themeMode.value === 'dark' || (themeMode.value === 'system' && query.matches);
    root.classList.toggle('dark', dark);
    root.style.colorScheme = dark ? 'dark' : 'light';
  }

  watch(
    themeMode,
    (mode, previous) => {
      applyColor();
      if (previous !== undefined) write('printbridge.theme', mode);
      if (mode === 'system') query.addEventListener('change', applyColor);
      else query.removeEventListener('change', applyColor);
    },
    { immediate: true, flush: 'sync' },
  );
  onBeforeUnmount(() => query.removeEventListener('change', applyColor));
  return { themeMode };
}
