import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

export type DownloadProgress = { done: number; total: number; bytes: number };
export type DownloadResult = { path: string; bytes: number };

/** 把当前这一集下载成 MPEG-TS：落点由主进程决定（视频\HGhub），进度经事件回传。 */
export async function downloadEpisode(
  url: string,
  name: string,
  onProgress?: (progress: DownloadProgress) => void,
): Promise<DownloadResult> {
  const stop = onProgress
    ? await listen<DownloadProgress>("hgdl-progress", event => onProgress(event.payload))
    : undefined;
  try {
    return await invoke<DownloadResult>("download_episode", { url, name });
  } finally {
    stop?.();
  }
}

/** 在资源管理器里定位刚下好的文件。 */
export async function revealDownload(path: string): Promise<void> {
  await invoke("reveal_download", { path });
}

/** 保存对话框里的建议文件名：去掉路径分隔符与系统保留字符。 */
export function downloadName(title: string, episode?: string): string {
  const base = [title, episode].filter(Boolean).join(" ");
  const safe = base
    .replace(/[\\/:*?"<>|]+/g, " ")
    .replace(/\s+/g, " ")
    .trim()
    .slice(0, 80);
  return `${safe || "视频"}.ts`;
}
