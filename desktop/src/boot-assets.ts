import { wallpaperUrl, type WallpaperSettings } from "./api";

const THUMB_TIMEOUT_MS = 1500;
const VIDEO_FRAME_TIMEOUT_MS = 2500;

function decodeImage(url: string, timeoutMs: number): Promise<boolean> {
  return new Promise((resolve) => {
    if (typeof Image !== "function") {
      resolve(false);
      return;
    }
    const image = new Image();
    let settled = false;
    const finish = (ok: boolean) => {
      if (settled) return;
      settled = true;
      window.clearTimeout(timer);
      image.onload = null;
      image.onerror = null;
      resolve(ok);
    };
    const timer = window.setTimeout(() => finish(false), timeoutMs);
    image.onload = () => finish(true);
    image.onerror = () => finish(false);
    image.src = url;
  });
}

function waitVideoFirstFrame(url: string, timeoutMs: number): Promise<boolean> {
  return new Promise((resolve) => {
    const video = document.createElement("video");
    video.preload = "auto";
    video.muted = true;
    video.playsInline = true;
    video.style.display = "none";
    let settled = false;
    const finish = (ok: boolean) => {
      if (settled) return;
      settled = true;
      window.clearTimeout(timer);
      video.remove();
      resolve(ok);
    };
    const timer = window.setTimeout(() => finish(false), timeoutMs);
    video.addEventListener("loadeddata", () => finish(true), { once: true });
    video.addEventListener("error", () => finish(false), { once: true });
    video.src = url;
    document.body.appendChild(video);
  });
}

/**
 * 首屏显示前把字体与当前壁纸预加载完：主界面第一次出现就带完整背景，
 * 不再出现标题栏先画、内容区后补的两段式加载。
 */
export async function preloadBootVisuals(
  wallpaper: WallpaperSettings | null | undefined,
): Promise<void> {
  try {
    // 字体异常时最多等 3 秒，不能把启动画面卡死
    await Promise.race([
      document.fonts?.ready,
      new Promise((resolve) => window.setTimeout(resolve, 3000)),
    ]);
  } catch {
    // 字体加载失败不能卡住启动
  }
  const item = wallpaper?.enabled
    ? (wallpaper.items.find((entry) => entry.fileName === wallpaper.active) ??
      wallpaper.items[0] ??
      null)
    : null;
  if (!item) return;
  if (item.kind === "image") {
    await decodeImage(wallpaperUrl(item.fileName), 3000);
    return;
  }
  const thumb = await decodeImage(
    wallpaperUrl(`${item.fileName}.thumb.jpg`),
    THUMB_TIMEOUT_MS,
  );
  if (!thumb) {
    await waitVideoFirstFrame(wallpaperUrl(item.fileName), VIDEO_FRAME_TIMEOUT_MS);
  }
}
