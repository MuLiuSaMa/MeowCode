// 第三方市场契约录制的 `fetch` 桩（由 `scripts/rust-thirdparty-contract.mjs` 通过
// `node --import` 注入到 Node 服务端进程里，早于 `dist/server/server.js` 求值）。
//
// 服务端真实会请求 `https://clawhub.ai` 与 `https://api.skillhub.cn`——录制必须把它们全部
// 桩掉，一个字节都不许发出去。桩的输入是录制脚本写好的用例规格（`MEOWCODE_TP_STUB`），
// 输出是请求日志（`MEOWCODE_TP_LOG`，每行一个 JSON 字符串）：Rust 侧的桩传输必须产出
// **完全相同**的 URL 序列（重试次数、游标参数、owner 重试、图标下载都在里面）。
//
// 路由匹配规则（Rust 侧 `thirdparty_contract.rs` 里的桩传输逐条复刻）：
//   - `host` / `path` 必须相等（`path` 是 pathname，不含 query）；
//   - `params` 里的每个键必须存在且值相等（子集匹配）；
//   - `absent` 里的每个键必须**不存在**；
//   - `responses` 按调用次序消耗，用完就重复最后一个（用例可以写「先 429 再 200」）；
//   - 没命中任何路由：记一条日志并回 404（录制脚本会比对日志，漏配会直接红）。

import { appendFileSync, readFileSync } from "node:fs";

const spec = JSON.parse(readFileSync(process.env.MEOWCODE_TP_STUB, "utf8"));
const logPath = process.env.MEOWCODE_TP_LOG;
const counters = new Map();

function log(url) {
  appendFileSync(logPath, `${JSON.stringify(String(url))}\n`);
}

globalThis.fetch = async (input) => {
  const raw = typeof input === "string" ? input : String(input?.url ?? input);
  let url;
  try {
    url = new URL(raw);
  } catch {
    log(raw);
    throw new TypeError(`Failed to parse URL from ${raw}`);
  }
  log(raw);

  for (const route of spec.routes ?? []) {
    if (route.host && route.host !== url.hostname) continue;
    if (route.path !== url.pathname) continue;
    if (route.params) {
      let matched = true;
      for (const [key, value] of Object.entries(route.params)) {
        if (url.searchParams.get(key) !== value) {
          matched = false;
          break;
        }
      }
      if (!matched) continue;
    }
    if (route.absent && route.absent.some((key) => url.searchParams.has(key))) continue;

    const index = counters.get(route) ?? 0;
    counters.set(route, index + 1);
    const responses = route.responses ?? [{ status: 200, text: "" }];
    const entry = responses[Math.min(index, responses.length - 1)];
    if (entry.delayMs) await new Promise((resolve) => setTimeout(resolve, entry.delayMs));
    if (entry.throw) throw new Error(entry.throw);

    const headers = { ...(entry.headers ?? {}) };
    let body;
    if (entry.base64 !== undefined) body = Buffer.from(entry.base64, "base64");
    else if (entry.json !== undefined) body = JSON.stringify(entry.json);
    else body = entry.text ?? "";
    return new Response(body, { status: entry.status ?? 200, headers });
  }

  return new Response("not found", { status: 404 });
};
