import type { TimelineImage, TimelineItem, TimelineVideo } from "./api";

/**
 * 收集「本回合」工具产出的截图：从 end（默认时间线末尾）往回扫，直到最近一条用户消息。
 *
 * 工具所在的组在回合结束后默认折叠，截图留在组里用户就看不到了；
 * 回合收尾时把它们取出来，在正文末尾整组展示一次。
 * 强制插话时时间线尾部已排着下一回合的用户消息：调用方把 end 退到它们之前，
 * 否则扫描会立刻撞上插话消息、一张图都收不到。
 */
export function collectTurnImages(items: TimelineItem[], end = items.length): TimelineImage[] {
  const images: TimelineImage[] = [];
  const seen = new Set<string>();
  for (let index = Math.min(end, items.length) - 1; index >= 0; index -= 1) {
    const item = items[index];
    if (item.kind === "message" && item.role === "user") break;
    if (item.kind !== "tool" || !item.images?.length) continue;
    for (const image of item.images) {
      const key = image.dataUrl ?? image.src ?? "";
      if (!key || seen.has(key)) continue;
      seen.add(key);
      images.unshift(image);
    }
  }
  return images;
}

/** 视频与截图同一口径：本回合工具展示过的视频，在正文末尾再放一次。 */
export function collectTurnVideos(items: TimelineItem[], end = items.length): TimelineVideo[] {
  const videos: TimelineVideo[] = [];
  const seen = new Set<string>();
  for (let index = Math.min(end, items.length) - 1; index >= 0; index -= 1) {
    const item = items[index];
    if (item.kind === "message" && item.role === "user") break;
    if (item.kind !== "tool" || !item.videos?.length) continue;
    for (const video of item.videos) {
      if (!video.path || seen.has(video.path)) continue;
      seen.add(video.path);
      videos.unshift(video);
    }
  }
  return videos;
}
