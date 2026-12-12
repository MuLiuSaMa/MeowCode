const { spawn } = require("node:child_process");
const fs = require("node:fs");
const path = require("node:path");

/**
 * Rust 旁路：把已通过逐字段契约测试的路由交给 `meow-agent-server.exe`，其余请求仍由
 * Node 服务端处理。默认开启：按「环境变量 > 打包内 > 开发态构建产物」找可执行文件，
 * 找不到时 `url()` 保持 null，请求自动回落到 Node 服务端。
 *
 * 为什么是旁路而不是替换：agent 的回合、工具、MCP、事件流都还在 Node 里，Rust 侧目前
 * 只覆盖契约测试守住的部分——会话只读路由与跨会话记忆
 * （见 `meowcode-rs/meow-server/tests/contract.rs`、`tests/disk_contract.rs` 与
 * `scripts/rust-parity.mjs`）。
 *
 * 进程协议（与 `meowcode-rs/meow-server/src/control.rs` 对齐）：
 *  - 就绪：stdout 一行 `{"type":"ready","url":"http://127.0.0.1:<port>","version":"…"}`；
 *  - stdout 上只有协议消息，一行一条；不是协议的输出只当噪音记进日志；
 *  - 关停：stdin 写一行 `{"type":"shutdown"}`，Rust 侧自行退出；3 秒没退就 kill
 *    （与 `stopServer()` 对 Node 服务端的处理一致）。
 *  - 跨进程失效钩子：Rust 写完盘后往 stdout 写一行 `{"type":"hook","kind":"…"}`
 *    （`meowcode-rs/meow-server/src/hooks.rs`），这里原样转给 `setHookSink()` 注册的出口，
 *    由主进程 `serverProcess.send()` 给 Node 服务端。**只转发，不解释、不合并**：
 *    hook 的合并语义（transform 链、block 短路、permission 折叠）全部留在 Rust。
 *
 * 失败策略：旁路起不来或中途退出都不影响主流程——`url()` 变回 null，路由表里的请求
 * 自动回落到 Node 服务端。曾经在就绪后意外退出的，按退避重试拉起（见 `RESTART_BACKOFF_MS`）。
 *
 * 主路模式（默认开启，见 `sidecarPrimaryMode`）：**整张路由表**都交给 Rust，只有
 * `NODE_ONLY_ROUTES`（插件 rpc，需要 JS 宿主）与 CORS 预检留给 Node。三种档位：
 * `graceful`（未设置）= 旁路没起来就回落 Node；`strict`（显式 `1`）= 不回落，直接回
 * 502 + `sidecar_unavailable` 诊断，用来验收「只靠 Rust 也接得住」；`off` = 回到旁路阶段。
 *
 * 之所以要把事件流（`GET /event`）与提示词提交（`POST /session/prompt`）一起改道：
 * 回合在 Rust 的会话线程里跑、事件从 Rust 的 `/event` 广播，接口分家就会「回合跑完、
 * 界面不动」。接管后 Node 只剩插件 rpc 与它自己的宿主进程。
 * 钩子帧同理：没接出口、Node 已退出、通道断了，都只记一次日志——写操作在 Rust 那边已经
 * 落盘，通知丢了不该让任何一边出错。
 */

/** 交给 Rust 旁路的路由：方法与路径都要精确匹配（不含查询串）。只列已通过契约测试的。 */
const SIDECAR_ROUTES = Object.freeze([
  { method: "GET", path: "/sessions" },
  { method: "GET", path: "/sessions/search" },
  {
    // 「当前会话」由 Node 落盘的 state.json 决定；带 sessionId 的查询要在 Node 的活跃
    // runtime 里找，Rust 无从判断，这类请求不接管。
    method: "GET",
    path: "/session/messages",
    unless: (params) => params.has("sessionId"),
  },
  // 资源流：<img> / <video> 带 query token 直连（auth.rs 只对这两条路径认 query token）。
  // 渲染层从 meow:asset-base 的 assetServerUrl 取旁路地址；插件面板 `/plugin-ui/*` 也走旁路
  // （前缀匹配条目，见下面的路由表）。
  { method: "GET", path: "/session/asset" },
  // 插件面板：`/plugin-ui/<id>/<path>`，任意方法（Node 的该分支不判方法），按前缀接管。
  { method: "*", path: "/plugin-ui/", prefix: true },
  { method: "GET", path: "/workspace/stream" },
  // 插件 KV 存储：纯磁盘（`~/.meowcode/plugin-storage/<id>.json`），不碰插件运行时，
  // 读写都接管。`/plugins/{id}/rpc` 仍在 Node，两者互不影响。
  { method: "GET", pattern: /^\/plugins\/[^/]+\/storage$/ },
  { method: "POST", pattern: /^\/plugins\/[^/]+\/storage$/ },
  { method: "DELETE", pattern: /^\/plugins\/[^/]+\/storage$/ },
  // 工作区文件查看器：目录浏览 / 文本读取 / 原始字节（工作区取当前会话的 cwd）。
  // `/workspace/files`（Ctrl+P 快速打开）不接管：开销在 ripgrep 子进程。
  { method: "GET", path: "/workspace/dir" },
  { method: "GET", path: "/workspace/file" },
  { method: "GET", path: "/workspace/raw" },
  // 跨会话记忆：只依赖磁盘与环境变量（cwd 来自 query/body，user 层在 home），
  // 不碰活跃会话 runtime，所以读写都能整体交给旁路。
  { method: "GET", path: "/memory" },
  { method: "DELETE", path: "/memory" },
  { method: "GET", path: "/memory/file" },
  { method: "PUT", path: "/memory/file" },
  { method: "DELETE", path: "/memory/file" },
  // 项目规则：读写都接管。写完由 Rust 往 stdout 发一帧 hook，主进程转给 Node 失效指令缓存
  // （`meowcode-rs/meow-server/src/hooks.rs`）。cwd 缺省时靠 state.json 推 Node 的当前会话。
  { method: "GET", path: "/rules" },
  { method: "GET", path: "/rules/file" },
  { method: "PUT", path: "/rules/file" },
  { method: "DELETE", path: "/rules/file" },
  // 技能发现：只读，排序用 ICU4X 复刻 localeCompare（内置根来自 MEOWCODE_MARKETPLACE_DIR）
  { method: "GET", path: "/skills" },
  // Claude Code hooks 配置摘要：只读三层 settings.json + env（scope / runMode / 插件禁用清单），
  // 不碰 pluginSystem 内存态。`/plugins/*` 的写路由仍留 Node —— 禁用列表与 MCP 连接都在进程里。
  { method: "GET", path: "/hooks/config" },
  // 内置角色 / 主 Agent 档位注册表：纯静态载荷，不碰活跃会话 runtime
  { method: "GET", path: "/agent-definitions" },
  // 学习产物：只读写两层学习根（磁盘），不碰会话 runtime；consolidate 要调模型，留 Node
  { method: "GET", path: "/learning/items" },
  { method: "POST", path: "/learning/skill" },
  { method: "POST", path: "/learning/clear" },
  // 当前会话的只读投影：重新解析 state.json 指向的会话文件
  { method: "GET", path: "/session/plan" },
  { method: "GET", path: "/session/checkpoints" },
  { method: "GET", path: "/session/changes" },
  // 会话/代码双回滚：引擎是 meow-snapshot；当前会话取自 state.json 指向的会话文件，
  // 显式 filePath 只接受 sessions 目录顶层。Node 的 runtime 侧副作用（派生会话 / rewind
  // 留痕 / state.json 切换）在 Rust 里按同一口径落盘。
  { method: "POST", path: "/session/rewind" },
  { method: "GET", path: "/session/rewind/undoable" },
  { method: "POST", path: "/session/rewind/undo" },
  // 侧栏会话：只接管按 `sessions/side` + `state.json` 独立指针重放的三条。
  // prompt / queue / steer / abort / model / permissions / mode / context / compact / new
  // 都要 `sideRuntime` 的内存态，仍由 Node 处理。
  { method: "GET", path: "/side/session" },
  { method: "GET", path: "/side/session/messages" },
  { method: "POST", path: "/side/session/recovered/discard" },
  // 项目级审批规则：纯本地读 / 删（新增规则仍在审批流程里由 Node 处理）
  // 改当前会话标题（写会话文件并广播 session_title）。
  { method: "PUT", path: "/session/title" },
  // 中止当前回合（回合线程轮询同一份中止旗标）。
  { method: "POST", path: "/session/abort" },
  // 丢弃重启后恢复出来的待发送消息：只读 `state.json` 指向的会话文件并追加一条
  // `queued_prompt_removed`，与侧栏的同名路由同一份磁盘逻辑。
  // `/session/steer` 与 `/session/subagents/*` 仍由 Node 处理：它们要活跃回合的队列 /
  // 活跃子 Agent 表（Rust 没有可寻址的 runtime 状态，接管会拿到错误的成功回执或状态）。
  { method: "POST", path: "/session/recovered/discard" },
  // 会话导出：只读会话文件（entries 逐条写盘，另一个进程读得到），三种格式都在 Rust 里。
  // 建会话 / 切会话 / ask 回答 / 队列编辑仍留 Node —— 它们是 Node runtime 的内存态：
  // `/session/prompt` 还在 Node，旁路接管会让回合跑在旧会话上。
  { method: "POST", path: "/session/export" },
  // 交互审批的结算：把用户决定送到正在等的回合（Rust 侧挂起表）。
  { method: "POST", path: "/approval/response" },
  { method: "GET", path: "/approval-rules" },
  { method: "DELETE", path: "/approval-rules" },
  // 第三方来源（clawhub / skillhub）：只接管读；install 要动插件系统
  { method: "GET", path: "/marketplace/thirdparty" },
  { method: "GET", path: "/marketplace/thirdparty/detail" },
  // 官方市场与社区来源：只接管读；install / uninstall / mine 要动插件系统
  { method: "GET", path: "/marketplace" },
  { method: "GET", path: "/marketplace/detail" },
  { method: "GET", path: "/marketplace/community" },
  { method: "GET", path: "/marketplace/community/detail" },
  // 市场的写路由：写完盘发 plugins_changed（只在 Node 真会重载时发）
  { method: "POST", path: "/marketplace/install" },
  { method: "POST", path: "/marketplace/uninstall" },
  { method: "POST", path: "/marketplace/community/install" },
  { method: "POST", path: "/marketplace/thirdparty/install" },
  { method: "POST", path: "/marketplace/manual/import" },
  { method: "POST", path: "/marketplace/manual/mcp" },
  { method: "POST", path: "/marketplace/manual/mcp-toggle" },
  { method: "POST", path: "/marketplace/mcp/remove" },
  // 导入的只读部分：探测来源与生成计划；apply 要动插件系统与记忆
  { method: "GET", path: "/import/sources" },
  { method: "POST", path: "/import/plan" },
  // 导入的写路由：写完发 plugins_changed / instructions_changed
  { method: "POST", path: "/import/apply-one" },
  { method: "POST", path: "/import/apply" },
  // 架构图：读写全接管。写完按 Node 的口径决定要不要发 hook 帧（只有保存当前档位的图才
  // refreshHarness）。workspace 缺省时靠 state.json 推当前会话。
  { method: "GET", path: "/harness" },
  { method: "PUT", path: "/harness" },
  { method: "POST", path: "/harness/create" },
  { method: "POST", path: "/harness/rename" },
  { method: "GET", path: "/harness/list" },
  { method: "DELETE", path: "/harness/architecture" },
  // Git：14 条。`/git/commit-message` 仍留 Node —— 它要调 runtime.generateCommitMessage。
  // 写操作成功后 Rust 发 git_changed 钩子帧，由 Node 代为广播 SSE（与它原来的 broadcast 一致）。
  { method: "GET", path: "/git/status" },
  { method: "GET", path: "/git/diff" },
  { method: "POST", path: "/git/stage" },
  { method: "POST", path: "/git/unstage" },
  { method: "POST", path: "/git/discard" },
  { method: "POST", path: "/git/commit" },
  { method: "GET", path: "/git/commit" },
  { method: "GET", path: "/git/branches" },
  { method: "POST", path: "/git/branches/switch" },
  { method: "POST", path: "/git/branches/create" },
  { method: "GET", path: "/git/log" },
  { method: "POST", path: "/git/pull" },
  { method: "POST", path: "/git/push" },
  { method: "POST", path: "/git/resolve" },
  { method: "POST", path: "/git/commit-message" },
]);

const READY_TIMEOUT_MS = 15_000;
const STOP_TIMEOUT_MS = 3_000;
/** 就绪后意外退出的重启退避；用完即放弃，之后一直由 Node 服务端兜底。 */
const RESTART_BACKOFF_MS = Object.freeze([1_000, 2_000, 4_000]);
const SIDECAR_EXE = process.platform === "win32" ? "meow-agent-server.exe" : "meow-agent-server";

function requestMethod(init) {
  // fetch 的缺省方法是 GET；渲染层对 GET 请求常常不传 init.method
  return (typeof init?.method === "string" ? init.method : "GET").toUpperCase();
}

/** 路由表只看路径部分：查询串属于同一个路由。 */
function requestPathname(requestPath) {
  return String(requestPath).split("?", 1)[0].split("#", 1)[0];
}

/** 查询串里的参数名集合（只看键，不看值）。 */
function requestParamNames(requestPath) {
  const withoutHash = String(requestPath).split("#", 1)[0];
  const query = withoutHash.slice(withoutHash.indexOf("?") + 1);
  if (!withoutHash.includes("?") || !query) return new Set();
  return new Set(query.split("&").filter(Boolean).map((pair) => pair.split("=", 1)[0]));
}

/** 这个请求是否应该走旁路：只看路由表，不看旁路是否在跑（那是调用方的事）。 */
function shouldUseSidecar(requestPath, init) {
  if (typeof requestPath !== "string") return false;
  const method = requestMethod(init);
  const pathname = requestPathname(requestPath);
  const params = requestParamNames(requestPath);
  return SIDECAR_ROUTES.some(
    (route) =>
      // `method: "*"` = 任意方法（Node 的 `/plugin-ui` 分支不判方法，连 HEAD / POST 都回文件）
      (route.method === "*" || route.method === method) &&
      // 三种匹配：`pattern`（带参路径，如 `/plugins/<id>/storage`）、`prefix`（任意层级前缀）、
      // 精确路径。带参路径的段名不参与匹配，只按位置对齐——与 Node 的 `/:id/` 同义。
      (route.pattern
        ? route.pattern.test(pathname)
        : route.prefix
          ? pathname.startsWith(route.path)
          : route.path === pathname) &&
      !(route.unless && route.unless(params)),
  );
}

/**
 * 主路模式：`MEOWCODE_SIDECAR_PRIMARY` 控制 Rust 服务端是否接管**整张路由表**。
 *
 * - 未设置（默认）：`strict` —— Rust 是唯一服务端，不回落 Node；拿不到旁路地址直接 502；
 * - `graceful/auto`：能起的旁路优先，起不来就回落 Node（功能优先的过渡档）；
 * - `1/true/on/yes`：`strict`（显式写法）；
 * - `0/off/false/no` 或空串：`off` —— 回到旁路阶段，只路由 `SIDECAR_ROUTES` 里那批。
 *
 * 三种模式共用同一份「谁给 Node 留着」的名单：`NODE_ONLY_ROUTES`（插件 rpc 需要 JS 宿主）。
 */
function sidecarPrimaryMode(env = process.env) {
  const raw = env?.MEOWCODE_SIDECAR_PRIMARY;
  if (typeof raw !== "string") return "strict";
  const value = raw.trim().toLowerCase();
  if (value === "") return "off";
  if (["graceful", "auto"].includes(value)) return "graceful";
  if (["1", "true", "on", "yes"].includes(value)) return "strict";
  return "off";
}

/** 主路模式是否开启（`graceful` / `strict` 都算）。 */
function sidecarPrimaryEnabled(env = process.env) {
  return sidecarPrimaryMode(env) !== "off";
}

/**
 * 主路模式下仍然留给 Node 的路由：Rust 没有实现，或必须由 Node 的插件宿主执行。
 *
 * 现在只有一条：`POST /plugins/{id}/rpc`（用 jiti 执行插件代码，见
 * `docs/plan/rust-migration-gaps.md` §1）。插件面板本身（`/plugin-ui/*`）与
 * `/plugins` 列表都在 Rust 里，rpc 留在 Node 只影响「插件自定义方法」。
 */
const NODE_ONLY_ROUTES = Object.freeze([
  { method: "POST", pattern: /^\/plugins\/[^/]+\/rpc$/ },
]);

/** 这个请求是否必须留给 Node（主路模式下也不改道）。 */
function nodeOnlyRoute(requestPath, init) {
  if (typeof requestPath !== "string") return false;
  const method = requestMethod(init);
  const pathname = requestPathname(requestPath);
  return NODE_ONLY_ROUTES.some(
    (route) => route.method === method && route.pattern.test(pathname),
  );
}

/**
 * 主路模式接管「路由表之外」的全部路径：事件流（`GET /event`）与提示词提交
 * （`POST /session/prompt`）必须和回合落在同一个进程里，否则就是「回合在 Rust 里跑完、
 * 界面一动不动」；其余已实现的路由同理，分开跑只会让两边的会话状态各走各的。
 *
 * 只有 `NODE_ONLY_ROUTES` 例外。返回 false 时请求仍由 Node 处理（`off` 模式恒为 false）。
 */
function primaryReroute(requestPath, init, env = process.env) {
  if (!sidecarPrimaryEnabled(env)) return false;
  if (typeof requestPath !== "string") return false;
  // CORS 预检由 Node 的 CORS 层统一回，别把它当成一条 API 路由
  if (requestMethod(init) === "OPTIONS") return false;
  if (nodeOnlyRoute(requestPath, init)) return false;
  return !shouldUseSidecar(requestPath, init);
}

/** 旁路状态快照：只放进程级事实，**不带 token**（诊断体与 perf 面板共用同一口径）。 */
function sidecarStatus(sidecar, env = process.env) {
  return {
    primary: sidecarPrimaryEnabled(env),
    ready: Boolean(sidecar?.url?.()),
    pid: sidecar?.pid?.() ?? null,
    version: sidecar?.version?.() ?? null,
  };
}

/**
 * 主路模式下旁路没接住请求时的 502 响应体。
 *
 * 路径只留 pathname：`/session/asset`、`/workspace/stream` 的查询串里带 query token，
 * 诊断信息会进日志与界面，绝不能把整条 URL 原样带出去。`detail` 只收错误码一类
 * 的短标识（如 `ECONNREFUSED`），不收可能夹带 URL 的原始 message。
 */
function sidecarUnavailableBody({
  requestPath,
  init,
  sidecar,
  env = process.env,
  reason,
  detail = null,
}) {
  return {
    error: {
      code: "sidecar_unavailable",
      message: "Rust sidecar is primary for this route but did not serve the request.",
      reason,
      detail,
      method: requestMethod(init),
      path: requestPathname(requestPath),
      sidecar: sidecarStatus(sidecar, env),
    },
  };
}

/** 请求已经交给旁路、fetch 却抛了（进程刚好退出 / 端口没了）时的 502 响应体。 */
function sidecarFailureBody({ requestPath, init, sidecar, env = process.env, error }) {
  const code = error?.cause?.code ?? error?.code;
  return sidecarUnavailableBody({
    requestPath,
    init,
    sidecar,
    env,
    reason: "request_failed",
    detail: typeof code === "string" ? code : null,
  });
}

/**
 * 一次请求的落点判定（主进程 `meow:request` 与事件流共用的**唯一**判定点）。
 *
 * - 不在路由表、也不是主路会话入口：`{ base: <node>, via: "node" }`，与以前一样；
 * - 命中（路由表或 `primaryReroute`）且旁路有地址：`{ base: <sidecar>, via: "sidecar" }`；
 * - 命中但旁路没地址：主路模式关 → 回落 Node；开 → `{ unavailable: <502 body> }`。
 *
 * `nodeBase` 是取 Node 地址的异步函数（主进程传 `waitForServerReady`），只有真要回落时才调。
 */
async function routeRequest({
  requestPath,
  init,
  sidecar,
  env = process.env,
  waitMs = 0,
  nodeBase,
  waitForSidecar,
}) {
  const targeted =
    typeof requestPath === "string" &&
    (shouldUseSidecar(requestPath, init) || primaryReroute(requestPath, init, env));
  if (!targeted) return { base: await nodeBase(), via: "node" };
  let base = await sidecar?.urlOrWait?.(waitMs);
  // 首屏请求可能早于旁路拉起：strict 下等首轮旁路启动落定再判定，
  // 避免把「还没开始拉」误报成 sidecar_unavailable。
  if (!base && sidecarPrimaryMode(env) === "strict" && typeof waitForSidecar === "function") {
    await waitForSidecar();
    base = await sidecar?.urlOrWait?.(0);
  }
  if (base) return { base, via: "sidecar" };
  // strict：主路验收模式，不回落；graceful / off：功能优先，回落 Node
  if (sidecarPrimaryMode(env) !== "strict") return { base: await nodeBase(), via: "node" };
  return {
    unavailable: sidecarUnavailableBody({
      requestPath,
      init,
      sidecar,
      env,
      reason: "not_ready",
    }),
    via: "sidecar-primary",
  };
}

/**
 * 渲染层事件流（SSE）的地址判定：主进程 `startEventStream()` 的唯一入口。
 *
 * 这里只固定请求形状，判定本身仍在 `routeRequest` 一处：
 * - 关闭主路 → Node 地址（调用方传 `nodeBase`，解析出来的就是 `serverUrl`，与以前一致）；
 * - 打开主路 → 旁路地址；旁路没就绪返回 `{ unavailable }`（reason `not_ready`，与
 *   `meow:request` 的 502 同口径），调用方据此重试而**不回落 Node**——回落到 Node 会
 *   订阅一个不跑回合的进程，界面永远收不到事件。
 */
function eventStreamBase({ sidecar, env = process.env, waitMs = 0, nodeBase, waitForSidecar }) {
  return routeRequest({
    requestPath: "/event",
    init: { method: "GET" },
    sidecar,
    env,
    waitMs,
    nodeBase,
    waitForSidecar,
  });
}

/**
 * 旁路可执行文件；找不到返回 null（此时请求全部回落 Node）。
 *
 * 三级回落：显式环境变量 > 打包内 `resources/agent-server-rust/` > 开发态 `meowcode-rs/target/release/`。
 * `MEOWCODE_RUST_SERVER=off` 强制关闭，用来对照「只跑 Node 服务端」的行为。
 */
function sidecarExecutable(env = process.env) {
  const configured = typeof env.MEOWCODE_RUST_SERVER === "string" ? env.MEOWCODE_RUST_SERVER.trim() : "";
  if (configured) return configured.toLowerCase() === "off" ? null : configured;

  const packaged = process.resourcesPath
    ? path.join(process.resourcesPath, "agent-server-rust", SIDECAR_EXE)
    : null;
  if (packaged && fs.existsSync(packaged)) return packaged;

  const dev = path.join(__dirname, "..", "meowcode-rs", "target", "release", SIDECAR_EXE);
  return fs.existsSync(dev) ? dev : null;
}

/**
 * 旁路进程的句柄。`exe` / `args` 仅供测试注入；生产环境从环境变量取路径、不带参数。
 *
 * `onHook`：接收 Rust 发来的失效钩子帧 `{"type":"hook","kind":"…"}`（见文件头）。也可以
 * 之后用 `setHookSink()` 补接——主进程要先有 `serverProcess` 句柄才能转发，所以晚接是常态。
 */
function createRustSidecar({ exe, args = [], log = console, onHook = null } = {}) {
  let child = null;
  let url = null;
  let version = null;
  let starting = null;
  /** 最近一次 perf 快照与它的序号：探针靠序号变化判断回包到了。 */
  let lastPerf = null;
  let perfSeq = 0;
  /** 重启用：最近一次 start 的环境、是否曾经就绪过、是否正在关停、待执行的重启定时器。 */
  let lastEnv = null;
  /** 与 Node 服务端 fork 相同的 cwd（见 `start`）。 */
  let lastCwd = null;
  /** 薄 Node 插件宿主的地址：Node 就绪后由主进程 setPeer() 注入，重启旁路后补发。 */
  let peerUrl = null;
  let everReady = false;
  let stopping = false;
  let restartTimer = null;
  let restartAttempts = 0;
  /** 钩子帧的出口；没接之前收到的帧只记一次日志，免得刷屏。 */
  let hookSink = typeof onHook === "function" ? onHook : null;
  let warnedNoHookSink = false;

  /**
   * 把一帧钩子交给出口。出口不存在 / 抛错 / 通道已关都只记日志：
   * 写操作在 Rust 那边已经成功，通知丢了不该让任何一边出错。
   */
  /** 把当前 peer 地址写给 Rust（不在 / 已退出时只记账，等 spawn 后再补发）。 */
  function syncPeer() {
    const proc = child;
    if (!proc || !proc.stdin || proc.exitCode !== null) return;
    try {
      proc.stdin.write(`${JSON.stringify({ type: "peer", url: peerUrl })}\n`);
    } catch {
      // 通道已关：Rust 会按「没有宿主」处理，插件功能走本地静态兜底
    }
  }

  function forwardHook(frame) {
    if (!hookSink) {
      if (!warnedNoHookSink) {
        warnedNoHookSink = true;
        log.warn?.(
          "[MeowCode] rust sidecar reported a hook but no sink is attached; call setHookSink().",
          frame.kind,
        );
      }
      return;
    }
    try {
      hookSink(frame);
    } catch (error) {
      log.warn?.("[MeowCode] rust sidecar hook sink threw:", error?.message ?? error);
    }
  }

  function stop() {
    const proc = child;
    child = null;
    url = null;
    version = null;
    lastPerf = null;
    stopping = true;
    if (restartTimer) {
      clearTimeout(restartTimer);
      restartTimer = null;
    }
    if (!proc || proc.exitCode !== null || proc.signalCode !== null) return Promise.resolve();
    return new Promise((resolve) => {
      let settled = false;
      let timer = null;
      const finish = () => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve();
      };
      proc.once("exit", finish);
      try {
        proc.stdin.end('{"type":"shutdown"}\n');
      } catch {
        proc.kill();
      }
      timer = setTimeout(() => {
        proc.kill();
        setTimeout(finish, 500);
      }, STOP_TIMEOUT_MS);
    });
  }

  /** 拉起旁路。已就绪或已在拉起时复用；起不来返回 null，不抛。 */
  function start(env, options = {}) {
    if (url) return Promise.resolve(url);
    if (starting) return starting;
    stopping = false;
    lastEnv = env;
    // 与 Node 服务端的 fork cwd 保持一致：相对路径（`manual/import` 的 path、
    // `MEOWCODE_WORKSPACE` 缺省时的 process.cwd()）两边必须解析到同一个目录。
    // 重启时沿用它，避免退回到继承来的主进程 cwd。
    if (typeof options.cwd === "string" && options.cwd) lastCwd = options.cwd;
    const executable = exe ?? sidecarExecutable();
    if (!executable) return Promise.resolve(null);
    starting = new Promise((resolve) => {
      let settled = false;
      let timer = null;
      let buffer = "";
      const finish = (value) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve(value);
      };
      const proc = spawn(executable, args, {
        env,
        ...(lastCwd ? { cwd: lastCwd } : {}),
        stdio: ["pipe", "pipe", "pipe"],
        windowsHide: true,
      });
      child = proc;
      syncPeer();
      const exitedUnexpectedly = (code, signal) => {
        if (child === proc) {
          child = null;
          url = null;
          version = null;
          lastPerf = null;
        }
        finish(null);
        // 只有「曾经就绪过」才重启：起不来的情况（没装、路径错、立刻崩）重试也没意义，
        // 而且那正是首屏期，重试只会白占资源。
        if (!everReady || stopping) return;
        const delay = RESTART_BACKOFF_MS[restartAttempts];
        if (delay === undefined) {
          log.warn?.(
            `[MeowCode] rust sidecar exited (code ${code}, signal ${signal}); giving up after ${restartAttempts} restarts.`,
          );
          return;
        }
        restartAttempts += 1;
        log.warn?.(
          `[MeowCode] rust sidecar exited (code ${code}, signal ${signal}); restarting in ${delay}ms (attempt ${restartAttempts}).`,
        );
        restartTimer = setTimeout(() => {
          restartTimer = null;
          if (stopping) return;
          void start(lastEnv ?? process.env);
        }, delay);
        restartTimer.unref?.();
      };
      proc.stdout.setEncoding("utf8");
      proc.stdout.on("data", (chunk) => {
        buffer += chunk;
        let newline;
        while ((newline = buffer.indexOf("\n")) >= 0) {
          const line = buffer.slice(0, newline).trim();
          buffer = buffer.slice(newline + 1);
          if (!line) continue;
          let message = null;
          try {
            message = JSON.parse(line);
          } catch {
            // 不是协议消息
          }
          if (message?.type === "ready" && typeof message.url === "string") {
            url = message.url;
            version = typeof message.version === "string" ? message.version : null;
            everReady = true;
            restartAttempts = 0;
            finish(url);
          } else if (message?.type === "perf") {
            lastPerf = message;
            perfSeq += 1;
          } else if (message?.type === "hook" && typeof message.kind === "string") {
            // 跨进程失效钩子：原样转发，语义都在 Rust 与 Node 两侧，这里不做任何解释
            forwardHook({ type: "hook", kind: message.kind });
          } else {
            log.warn?.("[MeowCode] rust sidecar printed a non-protocol line:", line.slice(0, 200));
          }
        }
      });
      proc.stderr.setEncoding("utf8");
      proc.stderr.on("data", (chunk) => log.warn?.(`[rust-sidecar] ${chunk.trimEnd()}`));
      proc.on("error", (error) => {
        log.warn?.("[MeowCode] rust sidecar failed to start:", error?.message ?? error);
        exitedUnexpectedly(null, null);
      });
      proc.on("exit", (code, signal) => exitedUnexpectedly(code, signal));
      timer = setTimeout(() => {
        log.warn?.("[MeowCode] rust sidecar did not become ready in time; staying on the Node server.");
        finish(null);
        void stop();
      }, READY_TIMEOUT_MS);
    }).finally(() => {
      starting = null;
    });
    return starting;
  }

  /**
   * 要一份资源快照（stdin `{"type":"perf"}`，stdout 回 `{"type":"perf",…}`）。
   * 回包由 start() 里那个唯一的 stdout 行处理器记账（`perfSeq` 递增），这里只等序号变化，
   * 不再挂第二个 data 监听——否则两个消费者会各自维护缓冲、在分片边界上互相丢行。
   * 探针超时或进程不在时回 null，不抛：采样代码不允许影响主流程。
   */
  function probe(timeoutMs = 2_000) {
    const proc = child;
    if (!proc || !proc.stdin || proc.exitCode !== null) return Promise.resolve(null);
    const before = perfSeq;
    return new Promise((resolve) => {
      const timer = setTimeout(() => {
        clearInterval(poll);
        resolve(null);
      }, timeoutMs);
      const poll = setInterval(() => {
        if (perfSeq !== before) {
          clearTimeout(timer);
          clearInterval(poll);
          resolve(lastPerf);
        }
      }, 5);
      timer.unref?.();
      poll.unref?.();
      try {
        proc.stdin.write('{"type":"perf"}\n');
      } catch {
        clearTimeout(timer);
        clearInterval(poll);
        resolve(null);
      }
    });
  }

  /**
   * 就绪地址；正在拉起时最多等 `timeoutMs`。启动期首屏的只读请求用它：旁路 20–40ms 就绪，
   * 而 Node 要 700ms 以上，直接回落到 Node 等于白等。
   * 没在拉起（未配置 / 已经失败）时立刻返回 null，由调用方回落到 Node。
   */
  async function urlOrWait(timeoutMs) {
    if (url) return url;
    if (!starting) return null;
    const pending = starting;
    if (!(timeoutMs > 0)) return pending;
    return new Promise((resolve) => {
      const timer = setTimeout(() => resolve(url), timeoutMs);
      timer.unref?.();
      void pending.then((value) => {
        clearTimeout(timer);
        resolve(value);
      });
    });
  }

  return {
    start,
    stop,
    url: () => url,
    urlOrWait,
    pid: () => child?.pid ?? null,
    probe,
    version: () => version,
    lastPerf: () => lastPerf,
    /**
     * 接上钩子帧的出口（主进程：`serverProcess.send(frame)`）。传 null 摘掉。
     * 接上之前已经发出的帧不补发——失效是幂等的，Node 下一轮读指令时自然会重读。
     */
    setHookSink: (sink) => {
      hookSink = typeof sink === "function" ? sink : null;
      if (hookSink) warnedNoHookSink = false;
    },
    /**
     * 告诉 Rust 薄 Node 插件宿主的地址（Node 就绪后）。传 null = Node 退出 / 重启中，
     * Rust 回落到本地静态兜底。旁路没起来时只记账，下次 spawn 后补发。
     */
    setPeer: (url) => {
      peerUrl = typeof url === "string" && url.trim() ? url.trim().replace(/\/+$/, "") : null;
      syncPeer();
    },
    /**
     * 把一帧 Node 侧事件灌进 Rust 的 `/event`（stdin `{"type":"emit","event":…}`）。
     * 主路模式下渲染层只连 Rust，Node 插件宿主广播的帧要靠这里转进去。
     * 返回 false = 旁路不在跑（丢帧即可，这类帧都是幂等的对账信号）。
     */
    emit: (event) => {
      const proc = child;
      if (!proc || !proc.stdin || proc.exitCode !== null) return false;
      try {
        proc.stdin.write(`${JSON.stringify({ type: "emit", event })}\n`);
        return true;
      } catch {
        return false;
      }
    },
  };
}

module.exports = {
  SIDECAR_ROUTES,
  NODE_ONLY_ROUTES,
  shouldUseSidecar,
  primaryReroute,
  sidecarExecutable,
  createRustSidecar,
  sidecarPrimaryMode,
  sidecarPrimaryEnabled,
  nodeOnlyRoute,
  sidecarStatus,
  sidecarUnavailableBody,
  sidecarFailureBody,
  routeRequest,
  eventStreamBase,
};
