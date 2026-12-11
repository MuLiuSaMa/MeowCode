// 社区来源契约录制的 `fetch` 桩（由 `scripts/rust-marketplace-contract.mjs` 通过
// `node --import` 注入到 Node 服务端进程里）。
//
// 只拦 GitCode 的两个 host；其它请求原样交给真正的 `fetch`，免得把服务端的启动流程搞坏。
// 规则来自 `MEOWCODE_MARKETPLACE_STUB` 指向的 JSON：
//
//   {
//     "log": "<把每个被拦下的 URL 追加进去的文件>",
//     "hosts": ["api.gitcode.com", "raw.gitcode.com"],
//     "rules": [
//       { "match": "/git/trees/main", "responses": [ { "status": 200, "body": "…" } ] }
//     ]
//   }
//
// `responses` 按顺序消耗，用完就重复最后一条（用来造「一直失败」与「限流一次后成功」）。
// `body` 是文本，`bodyHex` 是二进制（图标）。每个 URL 都记进 `log`——契约要比对
// 「这一步发了哪些请求」，缓存命中与限流重试全靠它。
import { appendFileSync, readFileSync } from "node:fs";

const configPath = process.env.MEOWCODE_MARKETPLACE_STUB;
if (configPath) {
  const config = JSON.parse(readFileSync(configPath, "utf8"));
  const original = globalThis.fetch;
  const counters = new Map();

  globalThis.fetch = async (input, init) => {
    const url = typeof input === "string" ? input : String(input?.url ?? input);
    if (!config.hosts.some((host) => url.includes(host))) return original(input, init);
    appendFileSync(config.log, `${url}\n`, "utf8");

    const index = config.rules.findIndex((rule) => url.includes(rule.match));
    if (index < 0) return new Response("no stub rule", { status: 599 });
    const rule = config.rules[index];
    const used = counters.get(index) ?? 0;
    counters.set(index, used + 1);
    const response = rule.responses[Math.min(used, rule.responses.length - 1)];
    const body = response.bodyHex
      ? Buffer.from(response.bodyHex, "hex")
      : (response.body ?? "");
    return new Response(body, { status: response.status ?? 200 });
  };
}
