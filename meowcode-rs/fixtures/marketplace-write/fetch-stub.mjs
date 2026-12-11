// 市场写路由契约录制的 `fetch` 桩（由 `scripts/rust-marketplace-write-contract.mjs` 通过
// `node --import` 注入到 Node 服务端进程里，早于 `dist/server/server.js` 求值）。
//
// 拦下三类 host，一个字节都不发到网络上：
//   - `api.gitcode.com` / `raw.gitcode.com` —— 社区来源（树 + raw blob）；
//   - `clawhub.ai` / `api.skillhub.cn` —— 第三方来源（详情 / 文件清单 / 文件内容）；
//   - `mcp.example.com` —— MCP 安装 / 启停后 Node 会去连的远程 server（回 500，不真连）。
//
// 规则来自 `MEOWCODE_MARKETPLACE_WRITE_STUB` 指向的 JSON：
//
//   {
//     "log": "<把每个被拦下的 URL 追加进去的文件>",
//     "hosts": ["api.gitcode.com", ...],
//     "rules": [ { "match": "/git/trees/main", "responses": [ { "status": 200, "body": "…" } ] } ]
//   }
//
// `match` 是 URL 的子串；`responses` 按顺序消耗，用完就重复最后一条。规则按数组顺序匹配，
// 所以更具体的（`…/file?path=…`、`…/versions/…`）必须写在详情（`…/skills/<slug>`）前面。
import { appendFileSync, readFileSync } from "node:fs";

const configPath = process.env.MEOWCODE_MARKETPLACE_WRITE_STUB;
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
    const body = response.body ?? "";
    return new Response(body, { status: response.status ?? 200 });
  };
}
