/**
 * 更新包下载（主进程专用，纯 CJS 以便 main.cjs 直接 require）。
 *
 * 与 NexBox 的更新流程对齐：
 *  - 按平台挑安装包（Windows 认 .exe/.msi，macOS 认 .dmg，Linux 认 .AppImage…）；
 *  - GitCode 的资产 URL 可能落在不可达的 test.gitcode.net，换主站由 302 转到 file-cdn；
 *  - 下载过程中按字节推进度，交给主进程广播给渲染层。
 *
 * 下载策略：先发 1 字节的 Range 探测——
 *  - 服务端支持分片（206 + Content-Range）且文件够大：开 8 个连接并行拉取，
 *    各自定位写入同一个预分配的临时文件（GitHub / GitCode 的 CDN 都支持）；
 *  - 服务端忽略 Range（200）：直接复用这次响应流式落盘；
 *  - 分片过程中任何一片失败：整包退回单连接重下一次，保证最终能装上。
 *
 * 单独成文件：这段有分支（平台差异、URL 修正、分片/回退），拆出来才能单测。
 */
const fs = require("node:fs");
const fsp = require("node:fs/promises");
const { Readable, Transform } = require("node:stream");
const { pipeline } = require("node:stream/promises");

/** 各平台优先的安装包后缀（按顺序匹配） */
const PLATFORM_EXTENSIONS = {
  win32: [".exe", ".msi"],
  darwin: [".dmg", ".zip", ".pkg"],
  linux: [".appimage", ".deb", ".rpm", ".tar.gz"],
};

/** 分片下载参数：8 个连接、单片至少 2MiB、小于 4MiB 的文件不值得并行 */
const DEFAULT_CONNECTIONS = 8;
const MIN_PART_BYTES = 2 * 1024 * 1024;
const PART_ATTEMPTS = 2;
const PROGRESS_INTERVAL_MS = 200;

/** 按平台挑一个安装包；挑不到返回 null */
function pickInstallerAsset(assets, platform = process.platform) {
  if (!Array.isArray(assets) || !assets.length) return null;
  const preferred = PLATFORM_EXTENSIONS[platform] || PLATFORM_EXTENSIONS.win32;
  for (const extension of preferred) {
    const hit = assets.find(
      (asset) =>
        asset &&
        typeof asset.name === "string" &&
        asset.name.toLowerCase().endsWith(extension.toLowerCase()),
    );
    if (hit) return hit;
  }
  return null;
}

/**
 * GitCode API 返回的资产地址可能指向 test.gitcode.net（那个域名不可达），
 * 换成主站后由 302 跳到 file-cdn.gitcode.com 才能正常下载。
 */
function normalizeAssetUrl(url) {
  return String(url || "").replace("https://test.gitcode.net/", "https://gitcode.com/");
}

function defaultAssetFileName(platform = process.platform) {
  if (platform === "darwin") return "MeowCode.dmg";
  if (platform === "linux") return "MeowCode.AppImage";
  return "MeowCode-Setup.exe";
}

/** 把资产名清洗成安全的文件名（去掉路径分隔符与 Windows 非法字符） */
function safeAssetFileName(name, platform = process.platform) {
  const base = String(name || "")
    .split(/[\\/]/)
    .pop()
    .replace(/[<>:"/\\|?*\x00-\x1f]/g, "_")
    .trim();
  return base || defaultAssetFileName(platform);
}

/** 把 release.assets 规整成 {name,url,size} 列表 */
function normalizeAssets(assets) {
  if (!Array.isArray(assets)) return [];
  return assets
    .filter((asset) => asset && typeof asset.name === "string")
    .map((asset) => ({
      name: asset.name,
      url: normalizeAssetUrl(asset.browser_download_url || asset.url || ""),
      size: Number(asset.size) || 0,
    }));
}

/** `Content-Range: bytes 0-1023/1048576` → {start,end,total}（total 未知记 0） */
function parseContentRange(value) {
  const match = /^bytes\s+(\d+)-(\d+)\/(\d+|\*)$/i.exec(String(value || "").trim());
  if (!match) return null;
  return {
    start: Number(match[1]),
    end: Number(match[2]),
    total: match[3] === "*" ? 0 : Number(match[3]),
  };
}

function contentLength(response) {
  return Number(response?.headers?.get?.("content-length") || 0);
}

/** 把 [0,total) 均分成若干片；片数受连接数与单片字节下限约束 */
function planRanges(total, connections, minPartBytes) {
  if (!Number.isFinite(total) || total <= 0) return null;
  if (total < Math.max(minPartBytes * 2, 2)) return null;
  const count = Math.max(2, Math.min(connections, Math.ceil(total / minPartBytes)));
  const partSize = Math.ceil(total / count);
  const ranges = [];
  for (let start = 0; start < total; start += partSize) {
    ranges.push({ start, end: Math.min(total - 1, start + partSize - 1) });
  }
  return ranges.length >= 2 ? ranges : null;
}

/**
 * 单连接落盘（服务端不吃 Range / 文件太小 / 分片回退）。
 * 直接消费给定响应；不自己发请求。
 */
async function streamResponseToFile(response, target, onProgress) {
  if (!response?.body) {
    throw new Error("下载失败：响应没有内容");
  }
  const total = contentLength(response);
  let received = 0;
  let lastSent = 0;
  const counter = new Transform({
    transform(chunk, _encoding, callback) {
      received += chunk.length;
      const now = Date.now();
      // 进度事件按 200ms 节流：一次几百 MB 的下载不能把 IPC 淹了
      if (now - lastSent >= PROGRESS_INTERVAL_MS || (total > 0 && received === total)) {
        lastSent = now;
        onProgress?.({
          received,
          total,
          percent: total > 0 ? Math.min(100, Math.round((received / total) * 100)) : 0,
        });
      }
      callback(null, chunk);
    },
  });
  await pipeline(Readable.fromWeb(response.body), counter, fs.createWriteStream(target));
  onProgress?.({
    received,
    total,
    percent: total > 0 ? Math.min(100, Math.round((received / total) * 100)) : 0,
  });
  return { path: target, received, total };
}

/** 普通 GET（无 Range）流式下载 */
async function downloadSingle({ url, target, onProgress, fetchImpl, signal }) {
  const response = await fetchImpl(url, { redirect: "follow", signal });
  if (!response.ok) {
    throw new Error(`下载失败：HTTP ${response.status}`);
  }
  return streamResponseToFile(response, target, onProgress);
}

/**
 * 并行分片：预分配目标文件，每片用 `r+` 定位写入。
 * 任何一片最终失败都会抛错，由上层回退到单连接。
 */
async function downloadParts({
  url,
  target,
  total,
  ranges,
  onProgress,
  fetchImpl,
  signal,
}) {
  const handle = await fsp.open(target, "w");
  try {
    await handle.truncate(total);
  } finally {
    await handle.close();
  }

  const partBytes = ranges.map(() => 0);
  let lastSent = 0;
  let lastPercent = -1;
  const report = (force) => {
    const now = Date.now();
    if (!force && now - lastSent < PROGRESS_INTERVAL_MS) return;
    lastSent = now;
    const received = partBytes.reduce((sum, value) => sum + value, 0);
    const percent = total > 0 ? Math.min(100, Math.round((received / total) * 100)) : 0;
    if (force || percent !== lastPercent) {
      lastPercent = percent;
      onProgress?.({ received, total, percent });
    }
  };

  const controller = new AbortController();
  const onAbort = () => controller.abort();
  if (signal?.aborted) controller.abort();
  else signal?.addEventListener?.("abort", onAbort, { once: true });

  const parts = ranges.map((range, index) =>
    downloadPart({
      url,
      target,
      range,
      total,
      index,
      partBytes,
      report,
      fetchImpl,
      signal: controller.signal,
    }),
  );
  try {
    await Promise.all(parts);
    report(true);
    return {
      path: target,
      received: partBytes.reduce((sum, value) => sum + value, 0),
      total,
    };
  } catch (error) {
    // 一片失败就别让其余连接继续白跑
    controller.abort();
    await Promise.allSettled(parts);
    throw error;
  } finally {
    signal?.removeEventListener?.("abort", onAbort);
  }
}

async function downloadPart({
  url,
  target,
  range,
  total,
  index,
  partBytes,
  report,
  fetchImpl,
  signal,
}) {
  const expected = range.end - range.start + 1;
  let lastError;
  for (let attempt = 0; attempt < PART_ATTEMPTS; attempt += 1) {
    if (signal?.aborted) throw abortError();
    partBytes[index] = 0;
    try {
      const response = await fetchImpl(url, {
        redirect: "follow",
        signal,
        headers: { Range: `bytes=${range.start}-${range.end}` },
      });
      if (response.status !== 206) {
        throw new Error(`分片下载失败：HTTP ${response.status}`);
      }
      const parsed = parseContentRange(response.headers?.get?.("content-range"));
      if (
        !parsed ||
        parsed.start !== range.start ||
        parsed.end !== range.end ||
        (parsed.total > 0 && parsed.total !== total)
      ) {
        throw new Error("分片下载失败：Content-Range 不匹配");
      }
      if (!response.body) {
        throw new Error("分片下载失败：响应没有内容");
      }
      let received = 0;
      const counter = new Transform({
        transform(chunk, _encoding, callback) {
          received += chunk.length;
          partBytes[index] = received;
          report(false);
          callback(null, chunk);
        },
      });
      await pipeline(
        Readable.fromWeb(response.body),
        counter,
        fs.createWriteStream(target, { flags: "r+", start: range.start }),
      );
      if (received !== expected) {
        throw new Error("分片下载失败：分片长度不符");
      }
      return;
    } catch (error) {
      lastError = error;
      if (signal?.aborted) throw error;
      await new Promise((resolve) => setTimeout(resolve, 300 * (attempt + 1)));
    }
  }
  throw lastError || new Error("分片下载失败");
}

function abortError() {
  const error = new Error("下载已取消");
  error.name = "AbortError";
  return error;
}

function isAbort(error, signal) {
  return signal?.aborted === true || error?.name === "AbortError";
}

/**
 * 下载到 target（多连接优先）。
 * onProgress({ received, total, percent })：percent 在拿不到总大小时为 0。
 */
async function downloadToFile({
  url,
  target,
  onProgress,
  fetchImpl = fetch,
  signal,
  connections = DEFAULT_CONNECTIONS,
  minPartBytes = MIN_PART_BYTES,
}) {
  const normalized = normalizeAssetUrl(url);
  try {
    // 1 字节 Range 探测：206 = 支持分片；200 = 服务端忽略 Range，直接复用这条流
    const probe = await fetchImpl(normalized, {
      redirect: "follow",
      signal,
      headers: { Range: "bytes=0-0" },
    });
    if (!probe.ok) {
      // 少数 CDN 会拒绝 Range 探测（400/416），再试一次普通 GET
      return await downloadSingle({
        url: normalized,
        target,
        onProgress,
        fetchImpl,
        signal,
      });
    }
    if (probe.status !== 206) {
      return await streamResponseToFile(probe, target, onProgress);
    }
    const parsed = parseContentRange(probe.headers?.get?.("content-range"));
    const total = parsed?.total || 0;
    // 探测响应只有 1 字节，取消掉，别占着连接
    try {
      await probe.body?.cancel?.();
    } catch {
      // 忽略
    }
    // 重定向后的最终地址（GitCode → file-cdn、GitHub → objects.githubusercontent.com）
    const finalUrl = typeof probe.url === "string" && probe.url ? probe.url : normalized;
    const ranges = total > 0 ? planRanges(total, connections, minPartBytes) : null;
    if (!ranges) {
      return await downloadSingle({
        url: finalUrl,
        target,
        onProgress,
        fetchImpl,
        signal,
      });
    }
    try {
      return await downloadParts({
        url: finalUrl,
        target,
        total,
        ranges,
        onProgress,
        fetchImpl,
        signal,
      });
    } catch (error) {
      if (isAbort(error, signal)) throw error;
      // 分片路径失败：删掉半成品，退回归一化后的原始地址单连接重下一次
      await fsp.rm(target, { force: true }).catch(() => undefined);
      return await downloadSingle({
        url: normalized,
        target,
        onProgress,
        fetchImpl,
        signal,
      });
    }
  } catch (error) {
    if (!isAbort(error, signal)) {
      await fsp.rm(target, { force: true }).catch(() => undefined);
    }
    throw error;
  }
}

module.exports = {
  PLATFORM_EXTENSIONS,
  defaultAssetFileName,
  pickInstallerAsset,
  normalizeAssetUrl,
  safeAssetFileName,
  normalizeAssets,
  parseContentRange,
  planRanges,
  downloadToFile,
};
