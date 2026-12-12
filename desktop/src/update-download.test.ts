import { createRequire } from "node:module";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { afterEach, describe, expect, it } from "vitest";

/**
 * 更新包下载逻辑在主进程（desktop/update-download.cjs，CJS）。
 * 用 createRequire 直接加载 —— 不依赖 electron。
 */
const require = createRequire(import.meta.url);
const {
  defaultAssetFileName,
  pickInstallerAsset,
  normalizeAssetUrl,
  safeAssetFileName,
  normalizeAssets,
  downloadToFile,
} = require("../update-download.cjs") as {
  defaultAssetFileName: (platform?: string) => string;
  pickInstallerAsset: (
    assets: Array<{ name: string }> | null,
    platform?: string,
  ) => { name: string } | null;
  normalizeAssetUrl: (url: string) => string;
  safeAssetFileName: (name: string, platform?: string) => string;
  normalizeAssets: (assets: unknown) => Array<{ name: string; url: string; size: number }>;
  downloadToFile: (options: {
    url: string;
    target: string;
    onProgress?: (progress: { received: number; total: number; percent: number }) => void;
    fetchImpl?: typeof fetch;
    connections?: number;
    minPartBytes?: number;
    signal?: AbortSignal;
  }) => Promise<{ path: string; received: number; total: number }>;
};

/** 构造 fetch 的 Response 形状（够 downloadToFile 用：ok/status/url/headers/body） */
function fakeResponse(options: {
  status: number;
  body: Uint8Array | null;
  headers?: Record<string, string>;
  url?: string;
}) {
  const headers = options.headers || {};
  return {
    ok: options.status >= 200 && options.status < 300,
    status: options.status,
    url: options.url || "",
    headers: {
      get: (name: string) => headers[name.toLowerCase()] ?? null,
    },
    body: options.body
      ? new ReadableStream<Uint8Array>({
          start(controller) {
            controller.enqueue(options.body as Uint8Array);
            controller.close();
          },
        })
      : null,
  } as unknown as Response;
}

const tempDirs: string[] = [];

afterEach(async () => {
  await Promise.all(tempDirs.splice(0).map((dir) => rm(dir, { recursive: true, force: true })));
});

describe("安装包挑选", () => {
  const assets = [
    { name: "MeowCode-1.0.0.dmg" },
    { name: "MeowCode-1.0.0.exe" },
    { name: "MeowCode-1.0.0.msi" },
    { name: "MeowCode-1.0.0.AppImage" },
  ];

  it("Windows 优先 exe，其次 msi", () => {
    expect(pickInstallerAsset(assets, "win32")?.name).toBe("MeowCode-1.0.0.exe");
    expect(pickInstallerAsset([{ name: "a.msi" }], "win32")?.name).toBe("a.msi");
  });

  it("macOS 优先 dmg，Linux 优先 AppImage", () => {
    expect(pickInstallerAsset(assets, "darwin")?.name).toBe("MeowCode-1.0.0.dmg");
    expect(pickInstallerAsset(assets, "linux")?.name).toBe("MeowCode-1.0.0.AppImage");
  });

  it("没有匹配就返回 null", () => {
    expect(pickInstallerAsset([{ name: "readme.txt" }], "win32")).toBeNull();
    expect(pickInstallerAsset(null, "win32")).toBeNull();
  });
});

describe("下载地址", () => {
  it("把不可达的 test.gitcode.net 换成主站", () => {
    expect(normalizeAssetUrl("https://test.gitcode.net/a/b.exe")).toBe("https://gitcode.com/a/b.exe");
    expect(normalizeAssetUrl("https://file-cdn.gitcode.com/x.exe")).toBe(
      "https://file-cdn.gitcode.com/x.exe",
    );
  });

  it("规整 release 资产列表", () => {
    expect(
      normalizeAssets([
        { name: "a.exe", browser_download_url: "https://test.gitcode.net/a.exe", size: 10 },
        { name: "b.txt" },
        null,
      ]),
    ).toEqual([
      { name: "a.exe", url: "https://gitcode.com/a.exe", size: 10 },
      { name: "b.txt", url: "", size: 0 },
    ]);
  });
});

describe("文件名清洗", () => {
  it("去掉路径与非法字符，并按平台给出默认兜底文件名", () => {
    expect(safeAssetFileName("../../evil.exe")).toBe("evil.exe");
    expect(safeAssetFileName("a:b*c?.exe")).toBe("a_b_c_.exe");
    expect(safeAssetFileName("", "win32")).toBe("MeowCode-Setup.exe");
    expect(safeAssetFileName("", "darwin")).toBe("MeowCode.dmg");
    expect(safeAssetFileName("", "linux")).toBe("MeowCode.AppImage");
    expect(safeAssetFileName("")).toBe(defaultAssetFileName());
  });
});

describe("downloadToFile", () => {
  it("写盘并回报进度", async () => {
    const dir = await mkdtemp(path.join(tmpdir(), "meowcode-dl-"));
    tempDirs.push(dir);
    const target = path.join(dir, "MeowCode-Setup.exe");
    const payload = new TextEncoder().encode("hello installer");

    const fetchImpl = (async () => ({
      ok: true,
      status: 200,
      headers: { get: () => String(payload.length) },
      body: new ReadableStream({
        start(controller) {
          controller.enqueue(payload);
          controller.close();
        },
      }),
    })) as unknown as typeof fetch;

    const progress: number[] = [];
    const result = await downloadToFile({
      url: "https://test.gitcode.net/a/Setup.exe",
      target,
      onProgress: (event) => progress.push(event.percent),
      fetchImpl,
    });

    expect(result.received).toBe(payload.length);
    expect(result.total).toBe(payload.length);
    expect(await readFile(target, "utf8")).toBe("hello installer");
    expect(progress.at(-1)).toBe(100);
  });

  it("HTTP 失败时抛错", async () => {
    const dir = await mkdtemp(path.join(tmpdir(), "meowcode-dl-"));
    tempDirs.push(dir);
    const fetchImpl = (async () => ({
      ok: false,
      status: 404,
      headers: { get: () => "0" },
      body: null,
    })) as unknown as typeof fetch;

    await expect(
      downloadToFile({ url: "https://gitcode.com/a.exe", target: path.join(dir, "x.exe"), fetchImpl }),
    ).rejects.toThrow(/HTTP 404/);
  });

  it("支持 Range 时并行分片下载并按序拼回完整文件", async () => {
    const dir = await mkdtemp(path.join(tmpdir(), "meowcode-dl-"));
    tempDirs.push(dir);
    const target = path.join(dir, "MeowCode-Setup.exe");
    const payload = new TextEncoder().encode("0123456789abcdef".repeat(4));
    const requestRanges: string[] = [];

    const fetchImpl = (async (_url: string, init?: RequestInit) => {
      const range = (init?.headers as Record<string, string> | undefined)?.Range;
      requestRanges.push(range || "GET");
      if (range === "bytes=0-0") {
        return fakeResponse({
          status: 206,
          body: payload.slice(0, 1),
          headers: { "content-range": `bytes 0-0/${payload.length}` },
          url: "https://cdn.example.com/final.exe",
        });
      }
      const match = /bytes=(\d+)-(\d+)/.exec(range || "");
      if (!match) return fakeResponse({ status: 200, body: payload, headers: { "content-length": String(payload.length) } });
      const start = Number(match[1]);
      const end = Number(match[2]);
      return fakeResponse({
        status: 206,
        body: payload.slice(start, end + 1),
        headers: { "content-range": `bytes ${start}-${end}/${payload.length}` },
      });
    }) as unknown as typeof fetch;

    const progress: number[] = [];
    const result = await downloadToFile({
      url: "https://gitcode.com/a/Setup.exe",
      target,
      fetchImpl,
      connections: 2,
      minPartBytes: 8,
      onProgress: (event) => progress.push(event.percent),
    });

    expect(requestRanges).toEqual([
      "bytes=0-0",
      "bytes=0-31",
      "bytes=32-63",
    ]);
    expect(result.received).toBe(payload.length);
    expect(result.total).toBe(payload.length);
    expect(await readFile(target)).toEqual(Buffer.from(payload));
    expect(progress.at(-1)).toBe(100);
  });

  it("分片失败时回退单连接重下，最终文件完整", async () => {
    const dir = await mkdtemp(path.join(tmpdir(), "meowcode-dl-"));
    tempDirs.push(dir);
    const target = path.join(dir, "MeowCode-Setup.exe");
    const payload = new TextEncoder().encode("fallback installer payload");
    const requests: string[] = [];

    const fetchImpl = (async (_url: string, init?: RequestInit) => {
      const range = (init?.headers as Record<string, string> | undefined)?.Range;
      requests.push(range || "GET");
      if (range === "bytes=0-0") {
        return fakeResponse({
          status: 206,
          body: payload.slice(0, 1),
          headers: { "content-range": `bytes 0-0/${payload.length}` },
          url: "https://cdn.example.com/final.exe",
        });
      }
      if (range) {
        return fakeResponse({ status: 500, body: null });
      }
      return fakeResponse({
        status: 200,
        body: payload,
        headers: { "content-length": String(payload.length) },
      });
    }) as unknown as typeof fetch;

    const result = await downloadToFile({
      url: "https://gitcode.com/a/Setup.exe",
      target,
      fetchImpl,
      connections: 2,
      minPartBytes: 8,
    });

    expect(result.received).toBe(payload.length);
    expect(await readFile(target)).toEqual(Buffer.from(payload));
    // 分片请求全部失败后，最后一定有一条不带 Range 的单连接请求
    expect(requests.at(-1)).toBe("GET");
    expect(requests.filter((range) => range === "GET")).toHaveLength(1);
  });
});
