import { describe, expect, it } from "vitest";
import type { TimelineItem } from "./api";
import { collectTurnImages, collectTurnVideos } from "./timeline-shots";

const shot = (data: string) => ({ mimeType: "image/png", dataUrl: `data:image/png;base64,${data}` });

const tool = (key: string, images?: Array<{ mimeType: string; dataUrl: string }>) =>
  ({ kind: "tool", key, callId: key, tool: "browser_screenshot", input: {}, ...(images ? { images } : {}) }) as TimelineItem;

const user = (key: string) =>
  ({ kind: "message", key, role: "user", content: "改一下首页" }) as TimelineItem;

const assistant = (key: string) =>
  ({ kind: "message", key, role: "assistant", content: "改好了" }) as TimelineItem;

describe("collectTurnImages", () => {
  it("取本回合工具产出的图，按发生顺序", () => {
    const items = [
      user("u1"),
      tool("t1", [shot("A")]),
      assistant("a1"),
      tool("t2", [shot("B")]),
      assistant("a2"),
    ];
    expect(collectTurnImages(items).map((image) => image.dataUrl)).toEqual([
      "data:image/png;base64,A",
      "data:image/png;base64,B",
    ]);
  });

  it("只取最后一个用户回合之后的图", () => {
    const items = [user("u1"), tool("t1", [shot("old")]), assistant("a1"), user("u2"), tool("t2", [shot("new")]), assistant("a2")];
    expect(collectTurnImages(items).map((image) => image.dataUrl)).toEqual([
      "data:image/png;base64,new",
    ]);
  });

  it("同一张图不重复出现", () => {
    const items = [user("u1"), tool("t1", [shot("A")]), tool("t2", [shot("A")])];
    expect(collectTurnImages(items)).toHaveLength(1);
  });

  it("没有图时返回空数组", () => {
    expect(collectTurnImages([user("u1"), tool("t1"), assistant("a1")])).toEqual([]);
  });

  it("强制插话时按边界截断扫描：插话消息之前工具产出的图仍算本回合", () => {
    const items = [user("u1"), tool("t1", [shot("A")]), user("u2")];
    // 默认扫描撞上插话消息即停，收不到本轮画廊
    expect(collectTurnImages(items)).toEqual([]);
    // 边界退到插话消息之前（App.tsx turn_complete 的 turnEnd）
    expect(collectTurnImages(items, 2).map((image) => image.dataUrl)).toEqual([
      "data:image/png;base64,A",
    ]);
  });
});

const video = (path: string) => ({
  path,
  mimeType: "video/mp4",
  name: path.split("/").at(-1) ?? path,
  sizeBytes: 10,
  src: `http://127.0.0.1/workspace/stream?path=${path}`,
});

const videoTool = (key: string, paths: string[]) =>
  ({ kind: "tool", key, callId: key, tool: "show_video", input: {}, videos: paths.map(video) }) as TimelineItem;

describe("collectTurnVideos", () => {
  it("取本回合展示过的视频，按发生顺序", () => {
    const items = [
      user("u1"),
      videoTool("t1", ["a.mp4"]),
      assistant("a1"),
      videoTool("t2", ["b.mp4"]),
    ];
    expect(collectTurnVideos(items).map((item) => item.path)).toEqual(["a.mp4", "b.mp4"]);
  });

  it("只取最后一个用户回合之后的视频", () => {
    const items = [user("u1"), videoTool("t1", ["old.mp4"]), user("u2"), videoTool("t2", ["new.mp4"])];
    expect(collectTurnVideos(items).map((item) => item.path)).toEqual(["new.mp4"]);
  });

  it("同一个文件不重复出现", () => {
    const items = [user("u1"), videoTool("t1", ["a.mp4"]), videoTool("t2", ["a.mp4"])];
    expect(collectTurnVideos(items)).toHaveLength(1);
  });

  it("没有视频时返回空数组", () => {
    expect(collectTurnVideos([user("u1"), tool("t1"), assistant("a1")])).toEqual([]);
  });

  it("强制插话时按边界截断扫描：插话消息之前工具展示的视频仍算本回合", () => {
    const items = [user("u1"), videoTool("t1", ["a.mp4"]), user("u2")];
    expect(collectTurnVideos(items)).toEqual([]);
    expect(collectTurnVideos(items, 2).map((item) => item.path)).toEqual(["a.mp4"]);
  });
});