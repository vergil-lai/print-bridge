import { Channel, invoke } from '@tauri-apps/api/core';
import { relaunch } from '@tauri-apps/plugin-process';

export type UpdateState =
  | 'idle'
  | 'current'
  | 'installed'
  | { available: { version: string; currentVersion: string; body: string | null } };

export interface UpdateProgress {
  downloadedBytes: number;
  contentLength: number | null;
}

/** 更新状态统一从主窗口通道接收。 */
export function checkForAppUpdate(): Promise<void> {
  return invoke('check_for_update');
}

/** 后端重新检查，仅安装用户选中的版本。 */
export function downloadAndInstallAppUpdate(
  version: string,
  onProgress: (progress: UpdateProgress) => void,
): Promise<void> {
  return invoke('install_update', { version, progress: new Channel(onProgress) });
}

/** 更新安装完成后重启桌面应用。 */
export function relaunchApp(): Promise<void> {
  return relaunch();
}
