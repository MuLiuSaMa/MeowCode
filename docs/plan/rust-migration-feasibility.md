# MeowCode 后端转向 Rust：可行性评估与分阶段方案

> **状态（2026-12-05）：评估完成；阶段 0（基线与闸门）已落地；用户在闸门结果边际的情况下决定继续，阶段 1a（只读旁路）与 1b（`/session/messages`）已落地。**
>
> | 结论 | 一句话 |
> |---|---|
> | 技术可行性 | 可行，没有硬阻塞；阶段 1a/1b 已用真实数据验证 |
> | 对「内存 / 冷启动」动机 | 收益有明确上限，实测后偏弱（见 §1） |
> | 已落地的旁路 | Rust 进程就绪 17–38ms、常驻 8–9MB；`/sessions`、`/sessions/search`、`/session/messages` 在 303 个真实会话上与 Node 逐字段一致 |
>
> 依据：对仓库的只读核查、`codex-main/codex-rs` 的架构对照，以及应用自己的采样日志与本机实测（`scripts/agent-server-baseline.mjs`）。
> 关联文档：`docs/electron-performance.md`（性能基线与执行记录）、`docs/plan/optimization-agent-vs-codex.md`（Agent 能力对照）。

## 怎么读

- **§0 是一页决策表**，只看结论读它。
- **§1 是实测基线**，所有数字都可复现（命令在 §1.3）。
- **§2–§5** 是事实、目标架构、分期与风险，进入实施时再读。
- 本文只做评估与设计，不含 Rust 代码。

---

## §0 一页决策表

| 项 | 结论 | 依据 |
|---|---|---|
| 范围 | `src/` agent server + Electron 主进程逻辑（Electron 只留窗口壳） | 用户选定 |
| 动机 | 内存占用 / 冷启动；性能与稳定性 | 用户选定 |
| 技术可行性 | **可行**：Node 专属依赖都有成熟 Rust 对应物；两处必须跑 JS 的地方有 codex 先例 | §3 |
| 内存收益 | **约 60–70MB 稳态**（agent server 85MB → 估 15–25MB），占整机常驻约 7% | §1 |
| 冷启动收益 | **约 0.4–0.9 秒**（fork→ready 445–896ms → 估几十毫秒），大多被窗口创建掩盖 | §1 |
| 代价 | 重写约 9.6 万行非测试 TS + 重做 2,022 个用例，期间后端功能基本冻结 | §2 |
| 闸门结果 | 三项阈值只有「空闲 RSS」勉强达标（85MB 对 80MB），重会话稳态与就绪耗时均未达 | §1.4 |
| **建议** | **不做一次性重写，不迁 Electron 主进程**；agent server 按「可回退的分阶段替换」推进，每阶段用契约测试守住一致性 | §1.4、§4 |
| **阶段 1a/1b 实测** | Rust 旁路：就绪 17–38ms（Node 802–856ms）、常驻 8–9MB（Node 85MB）、exe 2.0MB；27 个合成用例与 303 个真实会话上的 29 个用例（含 3 个最大会话的历史回放）全部与 Node 逐字段一致 | §4.1 |

若内存是首要目标：渲染层占整机常驻约 80%（§1.1），`docs/electron-performance.md` 里的虚拟化、输入状态下沉、隐藏 webview 卸载三项，性价比远高于换语言。

---

## §1 实测基线

### 1.1 整机构成（应用自己的采样日志 `D:\MC\1\perf\`）

| 场景 | 合计 | Electron 主进程 | 渲染页签 | GPU | 网络 + 音频 |
|---|---|---|---|---|---|
| 主窗口打开 | 904MB | 178MB（JS 堆 11MB） | 392MB | 207MB | 127MB |
| 峰值 | 1,739MB | 200MB（堆 12MB） | 626MB | 764MB | 149MB |

- 约 **80% 是 Chromium 自身**（渲染 + GPU + 工具进程），换后端语言碰不到。
- Electron 主进程 178–200MB 里 JS 堆只有 11–33MB：**迁走主进程逻辑最多省几十 MB，很可能为零**。

### 1.2 agent server（2026-12-05 实测，Electron 44.7.0 自带 Node，隔离目录）

| 指标 | 数值 | 说明 |
|---|---|---|
| fork → ready | **445–492ms**（另在 Node 24 下首次冷跑为 896ms） | 从 342 个文件的 `dist/` 加载模块与依赖 |
| 空闲 RSS | **84–85MB**（堆 20MB） | 无模型配置、无 MCP |
| 空闲 CPU | 0 | |
| 列会话后 1.5s | 130MB（堆 68MB） | 首次建索引的瞬时分配 |
| 打开 5.3MB 会话后 1.5s | 129–229MB（堆 74–149MB） | 加载产生的垃圾，尚未回收 |
| 同一状态 10–20s 后 | **80MB（堆 28MB）** | 真正被留住的只有约 8MB |
| 观察到的瞬时峰值 | 270MB | 大会话连续切换时 |

要点：

- agent server **稳态只有约 85MB**；大会话本身留住的对象很小，峰值来自加载 / 建索引的分配，V8 在 10–20 秒后才回收。
- 最大的 12 个会话（共 23MB）**base64 合计 0 字节**：`docs/electron-performance.md` 里的 P0-7（图片常驻）在这台机器上量不到效果，已暂缓。

### 1.3 复现

```bash
cd D:/MeowCode && pnpm build:agent
# 桌面端同款运行时（脚本会自己在 Electron 的 Node 里重新拉起）
node scripts/agent-server-baseline.mjs --electron --seconds 20
node scripts/agent-server-baseline.mjs --electron --seconds 10 --sessions-from "D:/MC/1/agent/sessions" --warm 2 --settle 20
```

日常数据：`perf/YYYY-MM-DD.jsonl` 里 `type:"agent-server"` 的行（`desktop/perf-monitor.cjs` 每 10s 经 IPC 采样一次），以及 `kind:"server-ready"` 行记录每次 fork→ready 的耗时。

### 1.4 闸门

阈值（建议值）：空闲 RSS ≥ 80MB、重会话 RSS ≥ 250MB、就绪 ≥ 600ms，三项都低于则止步。

| 指标 | 实测 | 判定 |
|---|---|---|
| 空闲 RSS | 85MB | 勉强达到（超出 5MB） |
| 重会话 RSS | 稳态 80MB；瞬时 270MB | 未达到（稳态远低于阈值，瞬时峰值已由 P1 缓解） |
| 就绪耗时 | 445–492ms | 未达到 |

**读法**：只有一项以 5MB 之差达标。Rust 能带来的确定性收益约为稳态 60–70MB 与启动 0.4 秒，对应整机约 7% 的常驻内存——这两个动机不足以支撑阶段 3 的投入。

---

## §2 现状事实

| 项 | 现状 | 出处 |
|---|---|---|
| 传输边界 | 业务请求全部走 `window.meow.request` → IPC → `main.cjs` → 回环 HTTP+SSE；只有资源类路由（`/session/asset`、`/workspace/stream`、`/plugin-ui/*`）由渲染层带 query token 直连 | `desktop/main.cjs` 的 `meow:request`、`src/server/server.ts:1256-1266` |
| 服务端契约 | `node:http` 手写路径判断 160 余处；SSE `/event` 带 seq、Last-Event-ID 重放、`server.resync`、15s 心跳；40 余个 `MEOWCODE_*` 环境变量传配置；就绪握手是子进程 IPC `{type:"ready",url}` | `src/server/server.ts` 的 `createServer` 与 `onProcessMessage` |
| 代码规模 | `src/` 非测试约 9.6 万行、测试约 4.1 万行（163 个测试文件、2022 用例）；`runtime.ts` 单文件 1.03 万行、约 213 个方法；`desktop/*.cjs` 12,764 行 | — |
| 进程内 JS 依赖 ① | 插件是 jiti 加载的 TS 模块，进程内注册 22 个 hook；`before_provider_request` / `tool_call` / `tool_result` 可直接改写消息与参数 | `src/plugins/loader.ts`、`src/plugins/types.ts`、`src/plugins/hooks.ts` |
| 进程内 JS 依赖 ② | `run_code` 是 Node `vm` 沙箱，边界只传 JSON 字符串，没有 require/process/fetch | `src/agent/code-mode.ts` |
| Node 专属库 | MCP 官方 SDK（stdio / Streamable HTTP / OAuth）、undici ProxyAgent、pdfjs-dist、turndown、smol-toml；koffi 只用于 Windows 沙箱 runner 的 Win32 FFI；node:sqlite / zstd 只用于 data-import | `src/plugins/mcp.ts`、`src/agent/sandbox/windows/ffi.ts`、`src/server/data-import.ts` |
| 分发 | agent server 以 extraResources 整目录打包：5,996 个文件、122MB | `desktop/package.json` 的 `extraResources` |
| 生命周期 | `meow:save-settings` 每次整进程重启 agent server，会杀掉运行中的回合；崩溃后无自动重启 | `desktop/main.cjs` 的 `startServer` |
| 工具链 | 本机 `stable-x86_64-pc-windows-msvc` 可用，MSVC 目标 hello-world 1.8s 编过 | — |

---

## §3 codex-rs 对照

codex-rs：175 个 crate、约 252 万行、6,306 个 `.rs` 文件、约 2.4 万个测试函数；工具链 1.99.1。

| MeowCode 需要 | codex-rs 里的先例 | 可借鉴 | 不可借鉴 |
|---|---|---|---|
| 协议类型 | `protocol`、`app-server-protocol`：serde + schemars + ts-rs，TS 绑定提交进仓库 | 类型生成与防漂移的测试方式 | — |
| 外部接入 | `app-server`：JSON-RPC over WebSocket(axum) / stdio | 分层方向 | MeowCode 现有 HTTP+SSE 契约即可，无需换协议 |
| MCP | `rmcp-client`、`codex-mcp`：rmcp（stdio / streamable HTTP / OAuth + keyring） | 客户端封装结构 | — |
| 模型协议 | **只支持 Responses**（Chat Completions 已移除，无原生 Anthropic） | reqwest + eventsource-stream 的流式写法 | **多协议 provider 层没有参考**，需自行设计 |
| 工具 / 回合循环 | `core`（src 约 29.7 万行）：`ToolExecutor` trait、`ToolRouter`、`SessionTask` | 工具注册表与回合任务拆分 | 体量不在一个量级 |
| Code Mode | `code-mode-runtime`：直接用 rusty_v8，每个 cell 独立线程 + isolate，工具调用回传会话 | JSON 边界与「工具调用回传宿主」的模型 | — |
| 插件 | 两套：编译期 Rust 扩展（`ext/extension-api` 的 contributor trait）；声明式 `plugin.json`（skills / mcpServers / hooks），无进程内原生代码 | contributor trait 的切分与 MeowCode 的 22 个 hook 高度对应 | 声明式插件会破坏 MeowCode 现有 TS 插件生态 |
| 进程外宿主 | `plugin-host`：长度前缀 JSON 帧（Initialize / Dispatch） | 帧协议 | — |
| Hooks | `hooks`：14 个事件，command / mcp_tool 两种 handler，引擎名即 `ClaudeHooksEngine` | 事件建模与输出解析 | — |
| Windows 沙箱 | `windows-sandbox-rs`（约 3 万行）、`mxc-sandbox` | 受限令牌 / Job Object 的组织 | — |
| 持久化 | `rollout`（JSONL，后台写线程）+ `state`（sqlx，sqlite） | JSONL 追加 + 派生索引分层 | — |
| LSP | **没有** | — | 需自行实现（MeowCode 现有 client 约 1,600 行） |
| 构建 | cargo 与 bazel 并存；MSVC 静态 CRT + 8MiB 栈；nextest + insta | rustflags、测试组织 | bazel 不需要 |

---

## §4 目标架构与分期（仅在决定继续时适用）

### crate 划分

| crate | 职责 |
|---|---|
| `meow-protocol` | `MeowEvent` 与路由载荷的 serde 类型；ts-rs 生成 TS，与 `src/agent/types.ts` 做 schema 比对 |
| `meow-server` | axum：鉴权、`/event` SSE（seq / 重放 / resync / 心跳）、路由 |
| `meow-store` | 会话 JSONL、索引、内容寻址快照（只读现有格式起步） |
| `meow-providers` | anthropic-messages / openai-responses / openai-chat-completions + Bedrock 鉴权 |
| `meow-core`、`meow-tools` | 回合循环、28 个工具、审批与策略、压缩、缓存前缀、harness、子代理 |
| `meow-mcp` | rmcp 封装 |
| `meow-sandbox` | `windows` crate 实现受限令牌 / ACL / Job Object，替换 koffi FFI runner |
| `meow-code-mode` | 内嵌 JS 引擎（先试 rquickjs）+ `meow` 桥，边界仍只传 JSON |
| `meow-hooks` | Claude Code 命令式 hooks 引擎；内置插件 claude-code-hooks / computer-control / extension-authoring 原生化 |
| `extension-host/`（Node） | 用户 / 项目 / 社区 TS 插件的宿主，`src/plugins/{loader,registry,hooks}` 基本原样搬入，按需拉起 |

### 分期

| 阶段 | 内容 | 量级 | 闸门 / 验收 |
|---|---|---|---|
| 0 | 采样 + 基线 + 低成本 TS 修复 | 1–2 天 | **已完成**，结论见 §1.4 |
| 1 | 骨架 + 协议 + 只读旁路（`/global/health`、`/sessions`、`/sessions/search`、`/session/messages`）；`main.cjs` 加第二条 spawn 路径与路由转发表，默认关闭 | 1–2 周 | **已完成（1a + 1b）**：同一批真实会话下 Rust 与 Node 只读响应一致；渲染层零改动 |
| 2 | 无状态模块：会话导出（markdown/html/json）、设置页用量与磁盘占用聚合、PDF 文本提取、HTML→Markdown、data-import | 2–3 周 | §1 指标前后对比 |
| 3 | Agent 核心：providers、回合循环、工具、MCP、沙箱、code mode、hooks、插件宿主 | 约 2–3 个月，后端行为冻结 | 录制模型流的双跑差分；按能力切换，TS 保留一个版本回退 |

#### 阶段 2 的候选与取舍（2026-12-05 实测）

阶段 1 收尾时把渲染层实际会打的只读路由逐个量了一遍（303 个真实会话、5.3MB 最大会话）：

| 候选 | 实测开销 | 结论 |
|---|---|---|
| `POST /session/export` | 197ms（md）/ 240ms（html），产物 2.3–2.8MB | **值得迁**：唯一还在「整文件 `Value` 树 + 多次字符串拼接」路径上的只读路由 |
| 设置页用量统计（`meow:usage-stats`） | 182–290ms，扫 303 个文件 24MB | **值得迁**：与 `/session/export` 同构（逐行预筛 + 解析），且在主进程里同步阻塞 |
| 设置页磁盘占用（`meow:storage-usage`） | 282–290ms，87MB 目录树 | 可迁，但它是纯 `stat` 遍历，Rust 只能省一部分；优先级低于上两项 |
| `/sessions`、`/sessions/search`、`/session/messages` | 10ms / 1–2ms / 36–202ms | 已接管（阶段 1） |
| `/session`、`/session/plan`、`/session/context`、`/session/changes`、`/session/checkpoints`、`/plugins`、`/skills`、`/config/*`、`/marketplace` 等 20 余条 | 全部 0–2ms | **不值得迁**：读的是 Node 内存里的活跃 runtime，Rust 没有对应状态，迁过去要重建整个会话模型 |
| `/workspace/files` | 57–237ms | **不该迁**：开销在 ripgrep 子进程，不在 Node；Rust 也要 spawn 同一个二进制 |
| `/workspace/dir`、`/workspace/file` | 1ms | 不值得迁（同上，是文件系统本身的开销） |

`/session/export` 与用量统计都依赖「会话 JSONL → 结构化条目」，而 `meow-store` 已经有了只读解析与 JS 语义对齐，属于同一套底座的延伸，不需要新的基础设施。

### 不迁的部分

Electron 主进程保持 JS。窗口、托盘、更新器、通知、PTY、webview、电脑控制、壁纸都是 Electron 或 Win32 的本职，JS 堆只有 11–33MB，迁走不省内存，反而多一层 IPC。

### 4.1 阶段 1 落地记录（2026-12-05）

代码在 `meowcode-rs/`（说明见 `meowcode-rs/README.md`），桌面端接线在 `desktop/rust-sidecar.cjs`，默认开启。

| 项 | 结果 |
|---|---|
| 工作区 | `meow-protocol`（线上类型 + ts-rs 绑定 + JSON Schema 快照）、`meow-store`（只读的会话列表、全文检索、历史回放）、`meow-server`（`meow-agent-server.exe`） |
| 接管的路由 | `GET /sessions`、`GET /sessions/search`、`GET /session/messages`（仅当前会话；带 `sessionId` 时回 400） |
| 接入方式 | 旁路进程与 Node 并存，同环境、同生命周期；`meow:request` 按路由表转发；旁路失败自动回落到 Node |
| 契约 | 27 个合成用例逐字段一致（`cargo test -p meow-server --test contract`）；303 个真实会话上 `/sessions` + 25 个检索用例 + 3 个最大会话的历史回放全部一致（`node scripts/rust-parity.mjs`） |
| 类型防漂移 | ts-rs 生成的 TS 与手写 TS 互相同形（`pnpm typecheck:protocol`），已验证能抓到可选字段漂移 |
| Rust 侧开销 | 就绪 17–38ms；常驻 8–9MB（跑完 303 会话的检索后仍是 8.4MB）；exe 2.0MB |
| 旁路内存采样 | 已接入 `desktop/perf-monitor.cjs`（`procs` 里 type = `rust-sidecar`），与 agent server 并列计入合计 |
| 启动顺序 | 旁路在 fork Node 之前就并行拉起。旁路 20–40ms 就绪而 Node 要 700ms 以上，等 Node 就绪再拉会让首屏的只读请求全落到 Node 上；可路由的请求在启动期最多等旁路 300ms，等不到才回落 |
| 未做 | 阶段 2 及以后未启动（CI 与打包已在 P0 接入：`.github/workflows/ci.yml` 的 `rust` job、`beforePack` 编译 + `extraResources` 的 `agent-server-rust`） |

`/session/messages` 的做法：会话文件本来就是 `JSON.stringify` 的产物，消息体原样拼进响应
（`serde_json::value::RawValue` 借用），不做 `Value` 树重建，因此结果与 Node 逐字节相同。
七个派生投影（压缩、检查点、回合改动、回合耗时、用量采样、压缩质量）在 `meow-store/src/history.rs`
里各自对齐 Node 的语义，包括 JS `Date` 的 ISO 解析与 `turn_durations` 对中断回合的终点修正。
实测 5MB 会话回放：中位数与 Node 持平（202ms 对 200ms），最小值更快（67ms 对 85ms），
主要收益是不再产生约 40MB 的临时 GC 垃圾。

防漂移的关键实现细节：`mtimeMs` 必须用与 libuv 相同的算式，才能与 Node 落盘的索引值逐位相等（`meow-store/src/js.rs`，有测试直接调用 node 比对）；浮点解析要开 `float_roundtrip`，否则真实会话里的 `tokensPerSecond` 会差 1 ULP。

---

## §5 风险与对策

| 风险 | 对策 |
|---|---|
| 重写期功能冻结 | 闸门 + 分阶段，每阶段可用 flag 回退 |
| 插件生态不兼容 | Node 侧车保住现有 TS 插件；hook 跨进程后「直接改写对象」变为「传 JSON、合并结果」 |
| 多协议 provider 层无参考实现 | 阶段 3 先做协议层并单独验收，三种协议各一套录制流 fixture |
| 行为漂移（缓存前缀、压缩、审批链等隐性知识） | 协议类型由 Rust 生成；双跑差分；现有用例转成 fixture |
| Node 侧车抵消内存收益 | 按需拉起；内置插件原生化 |
| 打包链路变化 | exe 进 extraResources，替换现有的 5,996 个文件 |

---

## §6 明确不做的事

1. **不做一次性重写**——现有 96k 行后端承载着大量调优过的隐性知识（prompt cache 保活、滞回投影、压缩降级、harness 治理），一次性重写等于全部重新验证。
2. **不为「内存 / 冷启动」而迁 Electron 主进程**——那里只有 11–33MB 的 JS 堆。
3. **不照搬 codex 的声明式插件模型**——会破坏现有市场插件与 AI 自建插件；需要时另立方案。

---

_与 `codex-main` 的对照仅作设计参考。本文的数字均来自本机实测，换机器需重跑 §1.3。_
