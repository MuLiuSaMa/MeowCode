# MeowCode 架构说明

> 版本 1.7.0 · 2026-12-12 · 仓库 `D:\MeowCode`
> 本文以源码为准，关键结论附 `文件:行号` 证据。行号对应撰写时的工作树。
>
> **2026-12-12 起 Rust 服务端（`meow-agent-server`）是唯一 Agent Server**：完整 Node 服务端
> （`src/server/server.ts`）已删除，Node 只剩薄插件宿主（`src/plugin-host/main.ts`）。
> §4、§5 是迁移前 Node 实现的规格记录（源码已删，行号只对当时快照有效），当前实现见
> [`meowcode-rs/README.md`](meowcode-rs/README.md) 与 §6；其余章节已按现架构更新。

---

## 1. 总览

MeowCode 是一个 Windows 优先的桌面 AI 编码 Agent。它由三个可独立描述的部分和一组契约资产组成：

| 部分 | 位置 | 语言 / 运行时 | 职责 |
| --- | --- | --- | --- |
| 桌面外壳 | `desktop/` | Electron 44 + React 19 + Vite | 窗口、托盘、终端、浏览器/电脑控制宿主、OAuth、更新、定时任务；唯一与用户交互的界面 |
| Agent 服务端 | `meowcode-rs/` | Rust 2024（axum + tokio） | 唯一业务服务端：回合、工具、会话、事件流、配置、插件注册表、Git、市场、导入；对桌面端暴露 HTTP + SSE |
| 插件宿主 | `src/plugin-host/`、`src/plugins/`、`src/server/` | Node.js + TypeScript（jiti 加载插件） | 执行插件 JS、插件 rpc、动态工具定义与执行、需要插件内存态的路由；由 Electron 主进程 fork，Rust 经回环 HTTP 转发到它 |
| 契约资产 | `meowcode-rs/fixtures/`、`scripts/rust-*-contract.mjs` | JSON / 迁移期 Node 录制 | 76 个 fixture 目录、77 个契约脚本；Node 服务端删除后作为只读回归基线 |

```
┌──────────────────────── Electron 桌面端 (desktop/) ─────────────────────────┐
│  渲染层 React (desktop/src)  ◀── IPC (window.meow) ──▶  主进程 (main.cjs)     │
│  会话 · 审批 diff · 终端 · 浏览器 · Git · 市场 · 设置 · 架构图                │
└───────────────────────────────────┬─────────────────────────────────────────┘
                                    │ 主进程代发 HTTP；SSE 由主进程消费后转发
┌───────────────────────────────────▼─────────────────────────────────────────┐
│  meow-agent-server (Rust, 127.0.0.1:随机端口, Bearer token)                 │
│  路由 · EventHub · 会话 actor · TurnHost · 工具/审批 · 市场/配置 · Git       │
└──────────┬──────────────────────────────────────────┬───────────────────────┘
           │ 三种线上协议                                │ stdin peer / 回环 HTTP
           ▼                                          ▼
  Anthropic Messages                          plugin-host (Node, 127.0.0.1)
  OpenAI Chat Completions                     插件 rpc · /internal/* · 插件内存态
  OpenAI Responses                            自己的 /event（中继进 Rust）
```

迁移前「Node 服务端 + Rust 只读旁路」的双进程结构与回落逻辑已不存在：Rust 起不来时请求
直接回 `502 sidecar_unavailable`，没有第二套服务端可接。

### 1.1 规模（便于判断「这是哪一层在膨胀」）

| 单元 | 规模 |
| --- | --- |
| `meowcode-rs/` | 37 个 crate、501 个 `.rs`（含测试）、约 23.7 万行（含测试）；路由表 147 / 148 条路径（169 / 170 个方法分支），唯一缺口是 `POST /plugins/{id}/rpc` |
| 契约资产 | 938 条路由契约 + 约 1.5 万条模块契约；76 个 fixtures 目录、77 个契约脚本 |
| `desktop/main.cjs` | 6,742 行；渲染层 `desktop/src/` 598 个文件（275 个 TS/TSX） |
| `src/`（插件宿主） | 51 个 `.ts`：`plugin-host/main.ts` 675 行 + `src/plugins`（加载 / MCP / 技能）+ `src/server` 两个辅助模块 |

---

## 2. 进程与通信模型

### 2.1 四个进程

| 进程 | 启动方式 | 生命周期 |
| --- | --- | --- |
| Electron 主进程 | `electron .`（`desktop/package.json` 的 `main: main.cjs`） | 应用级；单实例锁（`main.cjs:6014`） |
| 渲染进程 | 主窗口 `loadURL(VITE_DEV_SERVER_URL)` 或 `loadFile(renderer/index.html)`（`main.cjs:3380`） | 随窗口 |
| meow-agent-server（Rust） | `spawn(meow-agent-server.exe)`（`rust-sidecar.cjs`） | 应用级；随设置保存重启；就绪后意外退出按 1s / 2s / 4s 退避重启，三次用完放弃 |
| plugin-host（Node） | `child_process.fork(dist/plugin-host/main.js)`，`stdio: ["ignore","pipe","pipe","ipc"]`（`main.cjs:2457`） | 应用级；随设置保存重启；ready 之前 code 0 退出重试一次，ready 之后崩溃不自动拉起 |

plugin-host 就绪后，主进程经 stdin `{"type":"peer","url":…}` 把地址注入 Rust；Rust 需要插件
内存态时经本机回环 HTTP 转发。隐藏的 agent 浏览器窗口（`browser-host.cjs:156`）是主进程内的
第二个 `BrowserWindow`，懒创建、`show:false`、`partition: persist:meow-browser-agent`。

### 2.2 一条请求的完整往返

```
用户输入
  → 渲染层 api(path, init)                     desktop/src/api.ts
  → window.meow.request (IPC meow:request)     desktop/preload.cjs
  → 主进程 routeRequest：origin 校验、注入 Bearer token，判定 Rust / 插件宿主
                                               desktop/rust-sidecar.cjs；main.cjs:3684
  → meow-agent-server 路由                       meowcode-rs/meow-server/src/lib.rs
  → routes_prompt → 会话 actor → 回合循环        meow-server/src/routes_prompt.rs；meow-core

事件回流
  → EventHub 广播（全局 seq）                    meow-server/src/events.rs
  → GET /event（SSE，id+data 帧，15s 注释心跳）  meow-server/src/routes.rs
  → 主进程 startEventStream + Last-Event-ID      main.cjs:2699
  → event-batcher（16ms 微批，4 类高频事件）      desktop/event-batcher.cjs:18
  → IPC meow:event → 渲染层 handleEvent → timeline reducer

插件路径
  → POST /plugins/{id}/rpc 由主进程转发到插件宿主   plugin-host（main.cjs 路由判定）
  → 动态工具 / 命令展开经 Rust 的 /internal/*     meow-server/src/node_peer.rs
  → 插件宿主自己的 /event 经 stdin emit 并入 Rust main.cjs 中继
```

关键约束：

- **渲染层从不直连服务端，也从不自己开 SSE。** 传输全部是 IPC（`api.ts` 只有
  `window.meow.request`）；重连与 `Last-Event-ID` 完全在主进程（`main.cjs:2699` 的循环 +
  1s 退避）。渲染层因此永远拿不到 `serverToken`，只有 preload 造的 query-token URL
  （`<img>`/`<video>`/`<iframe>` 无法带 `Authorization` 头）。
- **鉴权在主进程注入**：`main.cjs:3711` 设置 `authorization: Bearer ${serverToken}`；token
  每次启动随机生成一次，跨服务端重启复用（`main.cjs:113`）。
- **主进程与渲染层之间有一层微批**：`assistant_delta` / `thinking_delta` / `tool_output` /
  `tool_call_progress` 四类按 16ms 合批；终态事件（回合结束、审批、错误、resync）先 flush
  再直发以保持全局顺序；未知类型默认直发。

### 2.3 端口与鉴权

| 项 | 值 | 证据 |
| --- | --- | --- |
| 监听地址 | `127.0.0.1`（两端都硬编码，不可配置） | `meow-server/src/main.rs`；`plugin-host/main.ts` |
| 端口 | `MEOWCODE_SERVER_PORT`，桌面端固定注入 `"0"`（系统分配）；两个进程各拿一个随机端口 | `main.cjs:1907`；`config.rs` |
| 就绪握手 | Rust：stdout 一行 `{"type":"ready",url,version}`；插件宿主：`process.send({type:"ready"})` | `control.rs`；`plugin-host/main.ts` |
| 鉴权 | `Authorization: Bearer <token>`，整串逐字节相等 + 常量时间比较 | `auth.rs`；`plugin-host/main.ts` |
| query token 例外 | 仅 `/session/asset`、`/workspace/stream`、`/plugin-ui/*` | `auth.rs` |
| 密钥卫生 | 敏感键经环境变量注入两个子进程；`run_command` 的子进程环境由 `meow-tool-exec` 过滤（`SENSITIVE_WORDS` / 前缀） | `meow-tool-exec/src/env.rs` |

鉴权失败统一 `401`，且在所有路由之前，包括 `/global/health`（`auth.rs` 的全局中间件）。

---

## 3. 目录结构

```
src/plugin-host      薄 Node 插件宿主：main.ts（rpc / internal / 插件内存态）+ support/
src/plugins          插件加载（jiti）、动态工具、MCP 客户端、命令/技能、内置插件
src/server           插件宿主共用的 extensions / marketplace 存储实现
meowcode-rs/         Rust 工作区：37 个 crate（meow-protocol / meow-store / meow-providers /
                     meow-core / meow-server / meow-tool-* / meow-mcp / meow-git / meow-lsp …）
desktop              Electron 应用：主进程 *.cjs、preload、React 渲染层
resources/marketplace 内置市场 bundles（168 技能 / 8 插件 / 10 MCP / 275 图标）
scripts              构建、图标生成、市场构建、契约脚本、发布冒烟
docs                 本文档、plan/、reference/
```

---

## 4. Agent 内核规格（迁移前 Node 实现，源码已删除）

> 2026-12-12 的删源批次删除了 `src/agent/`。以下 4.x 是该实现的规格记录，Rust 侧按这些
> 语义逐字节复刻（代码与测试见 `meowcode-rs/` 各 crate，特别是 `meow-core` / `meow-loop` /
> `meow-context` / `meow-approval` / `meow-tools`）。引用的 `runtime.ts` 等行号只对迁移前
> 快照有效，作为契约 fixture 的口径参考。

### 4.1 回合生命周期

```
AgentRuntime.prompt(text, queueId?, images?, documents?, interrupt=false)   runtime.ts:3530
  └─ 压缩中拒绝；有回合在跑 → promptQueue + appendQueuedPrompt
     interrupt=true → steerQueuedPrompt(id)                                  （插话，最多 8 条）
AgentRuntime.runPrompt()                                                   runtime.ts:3709
  ├─ 复位每回合计数器、起 turn trace span
  ├─ prompt_submit 插件钩子（可改写文本 / 阻断）
  ├─ 提示词含技能引用 → 本回合强制 approvalMode = "full"
  ├─ 写回合检查点 → 追加用户消息 → message_start + checkpoint_created
  ├─ 注入 @file 附件、记忆/学习通知、harness 架构文档（每会话一次）
  ├─ reset workflow；context_inject 钩子；beginLearningTurn；retireFinishedPlan
  ├─ runTurn(session)
  └─ 最多 MAX_WORKFLOW_CONTINUATIONS = 2 次 { handlePostPrompt(); runTurn() }
  finally: finalizePartial → turn_end → 结算挂起审批/提问 → turn_complete
          {durationMs, turnUsage, files, checkpointId, canRewind}
          → 记忆蒸馏、学习收尾、缓存保活（仅 completed）、读覆盖落盘、空闲压缩、标题生成
AgentRuntime.runTurn(session)                                              runtime.ts:4594
  syncNativeReplay → awaitMcpReadyOnce → refreshInstructions → ensurePlanContext
  → ensureModeContext → ensureSpeechStyleContext → maybeShrinkColdResume
  → rebuildToolCatalogAtTurnBoundary → resetLoopState
  → runAgentLoop(this.createLoopHost(session, provider))                    agent-loop.ts:252
```

**「瘦循环 + 胖宿主」**：`runAgentLoop` 只管轮次迭代、流式、工具批分派与消息记账；审批、上下文治理、持久化、子 Agent 编排全在 `AgentRuntime`。`AgentLoopHost` / `AgentLoopHooks` 的每个成员都是可选的，去掉钩子后循环退化为经典 `while(true)` 工具循环。

### 4.2 单轮循环（`agent-loop.ts:252`）

```
 1  budget.beginRound()                     仅在显式 token 上限处硬停        :313
 2  messages = repairToolPairs(messages)    每轮无条件修复工具配对            :323
 3  roundTools = host.tools(); 估算工具定义 token；预算前先算 overflowBaseline :327
 4  clampOutputTokens / trimMessages（若 provider.contextWindow 已知）
    输入+输出+CONTEXT_SAFETY_TOKENS 超窗 → 抛 PromptTooLargeError            :338
 5  host.onRoundStart(); resolveRequestProvider(...)                        :361
 6  内层流重试：仅当 未见任何输出/工具调用 且 isReconnectableStreamError      :368-448
 7  外层 catch：
      (a) isContextOverflow → escalateOnOverflow → budget.rebase → continue   :458
      (b) host.fallbackProvider → 切 provider → continue                    :477
      (c) 其它 → 抛出
 8  commitResponseChain（增量链）; 持久化助手消息; recordUsage + 速度          :488
 9  无工具调用：
      takeSteer() 优先 → 作为用户消息推入
      finishReason === "length" → rememberTruncatedSegment + recoverOutputLimit
      beforeTurnEnd 停止钩子（最多 MAX_TURN_STOP_BLOCKS = 3）
      否则 onMessageComplete + persistMetrics + 返回
10  截断且带工具调用：工具不执行，为每个调用合成 tool 消息说明未执行，再恢复上限  :558
11  交替循环检测：budget.observeCall(签名, 是否可并行)                          :585
12  分派：
      有 task 调用 → update_plan 串行优先；task 立即并发启动；
                    其余调用「全部可并行才并行，否则串行」
      无 task → 全部 parallelSafe 则 Promise.all，否则串行 + 中止检查
13  shouldStopAfterTurn → prepareNextTurn
```

关键常量：`MAX_TURN_STOP_BLOCKS = 3`、`MAX_RECONNECT_ATTEMPTS = 5`、`RECONNECT_DELAYS_MS = [2000,4000,8000,16000]`、`MAX_OUTPUT_LIMIT_RECOVERIES = 3`、`ESCALATED_OUTPUT_TOKENS = 64_000`（`agent-loop.ts:120-129`）。**runtime 的 `turnBudget` 显式不做累计 token 上限，也不做轮次上限**（`runtime.ts` 中 `turnBudget: () => ({})`）。

### 4.3 失败与恢复的六层

| 层 | 位置 | 策略 |
| --- | --- | --- |
| L1 传输重试 | `http.ts:98` `fetchWithRetry` | 默认 3 次，指数退避 600ms 起、30s 封顶，45s 响应头超时 → `ProviderTimeoutError`；**只在收到响应头之前重试**；可重试状态 `{408,429,500,502,503,504,529}` |
| L2 SSE 预算 | `sse.ts:52` `readSseFrames` | 三档：首字 300s、空闲 90s、无进展 600s；只有 `data:` 帧续数据计时器；`[DONE]` 取消 reader |
| L3 流重连 | `agent-loop.ts:368` | 仅传输层；最多 5 次，2/4/8/16s；一旦见过输出或工具调用即不再重连 |
| L4 服务商故障转移 | `agent-loop.ts:477` + `provider-fallback.ts` | 仅 `timeout`/`rate_limit`/`server`；最多 2 跳；45s 墙钟；切时重置 `usageAnchor`、丢弃 `responsesChains`、`syncNativeReplay`、发 `provider_switched` |
| L5 上下文溢出升级 | `runtime.ts:7461` `escalateOnOverflow` | 见 §4.7 |
| L6 max_tokens 恢复 | `agent-loop.ts:292/523/558` | 最多 3 次；`maxTokens` 升到 64k；「截断且带工具调用」绝不执行工具 |

### 4.4 两个互不重叠的循环检测器

| | `TurnBudget`（`turn-budget.ts`） | `LoopGuard`（`loop-guard.ts`） |
| --- | --- | --- |
| 目标 | 交替 A/B 模式 | 完全相同参数 + 完全相同输出 |
| 窗口 | `ALTERNATING_WINDOW = 12` | 结果去重跨 6 回合、LRU 128 |
| 动作 | 只提醒（`count ≥ 3` 发提醒） | 提醒(3) → 警告(5) → 强提醒(8) → **第 8 次硬阻断** |
| 细节 | 缓存读按 0.1 权重计；`rebase` 只降不升；**跳过相邻重复**，以免抢先触发 LoopGuard 阈值 | 只在 key 与输出哈希都相同才计数；另管读覆盖（每文件 8 段、64 文件、≥0.5 部分覆盖裁剪） |

### 4.5 Provider 层

**三种线上协议**（`provider.ts:101` `completionUrl` 决定端点后缀）：`anthropic-messages`、`openai-responses`、`openai-chat-completions`（默认）。分派在 `streamChatCompletion`（`provider.ts:510`）。

| 协议 | 实现 | 要点 |
| --- | --- | --- |
| Anthropic Messages | `anthropic.ts` | `anthropic-version: 2023-06-01`；`system` 抽成顶层块并打 `system0`/`system1` 断点；并行 `tool_result` 合并进紧邻的纯工具结果用户消息；`anchor` 断点钉在最后一条真实用户消息；思考块带签名；三级缓存降级（full 4 断点 → minimal → off）；`context_management.edits` 上下文编辑 |
| OpenAI Responses | `responses.ts` | `instructions` + 扁平 `input`；`prompt_cache_key` + 官方模型 `prompt_cache_retention: "24h"`；**增量链**（`previous_response_id` + `store:true`，仅当消息对象身份逐一相同）；按 `call_id` 合并工具调用以兼容只在 `output_item.done` 吐完整调用的网关 |
| Chat Completions | `provider.ts:209` | 恒发 `parallel_tool_calls: true`；`prompt_cache_key` 仅官方端点；400 降级循环（`stream_options` / `prompt_cache_key` / `parallel_tool_calls` 按 provider 记忆）；usage 归一化含 DeepSeek `prompt_cache_hit_tokens` |

**辅助模型**：`utilityProvider()`（`provider.ts:494`）剥离 `reasoningEffort` / `thinkingBudget`，供压缩、标题、记忆、学习等所有辅助请求使用。

**思考强度**：`reasoning-catalog.ts` 按模型正则给档位（DeepSeek/GLM/Kimi 为 `low/high/max`、GPT-5.6 为 `none…ultra` 等），`thinking-budget.ts` 把档位映射到 `budget_tokens`（1024/1024/2048/4096/8192/16384），并按 `explicit budget > complexity boost > mode floor > user effort` 决出最终策略（`thinking-budget.ts:164`）。

**代理**：`proxy.ts` 支持 `direct` / `system` / `manual`，基于 undici `ProxyAgent`，`system` 读 `MEOWCODE_PROXY_URL` → `HTTPS_PROXY` → `HTTP_PROXY` → `ALL_PROXY` 并遵守 `NO_PROXY`。

**错误分类**：`provider-error.ts` 把状态码映射到 `timeout | rate_limit | server | auth | bad_request | not_found | unknown`，故障转移只认前三类。

### 4.6 工具系统

#### 4.6.1 内置工具（30 个，`tools.ts:310-947`）

| 分类 | 工具 |
| --- | --- |
| 只读 | `list_dir` `read_file` `read_many` `read_video` `show_video` `glob` `grep` `tool_search` `diagnostics` `memory_read` `session_search` `context_status` |
| 网络 | `web_search`（仅在 `webSearchSupported()` 时暴露）`web_fetch` |
| 写入 | `write_file` `edit_file` `multi_edit` `apply_patch` `delete_file` `move_file` |
| 执行 | `run_command`（PowerShell、后台作业、命令沙箱）`run_code`（`node:vm` 沙箱 + `meow.*` 桥）`job` `git` |
| 编排 | `task`（子 Agent：spawn/resume/fork/wait/list/interrupt/stop）`update_plan` `admit`（治理准入，仅治理开启时注册） |
| 交互 | `ask_user`（1–4 题、每题 2–4 选项） |
| 记忆 | `memory_write` `memory_delete` |

另有 **8 个浏览器工具**（`browser-tools.ts:15-152`），仅当 `browserHost` 存在时追加：`browser_navigate` `browser_snapshot` `browser_click` `browser_type` `browser_screenshot` `browser_back` `browser_reload` `browser_preview`。

#### 4.6.2 Schema 如何到达模型（`computeTools()`，`runtime.ts:2155`）

```
toolDefinitions
  → 去掉 memory_*（记忆关闭）/ web_search（不支持）/ task（禁用）
  → 治理开启且启用 task → 追加 admitToolDefinition
  → allowedTools 过滤 → 档位白名单过滤（task/admit 永远保留）
  → 给 task 装饰子 Agent 角色/预算提示
  → browserHost 存在 → 追加浏览器工具
  → 追加动态工具（按名称排序，保证缓存稳定）
```

#### 4.6.3 懒加载与缓存稳定的分工

- **`tool-catalog.ts` 不是懒加载目录，而是缓存稳定快照**：`createToolCatalog` 记录 `anchorIndex = length - 1`；`reconcileToolCatalog` 只允许**追加**（按 `localeCompare(name,"en")` 固定 locale 排序），`anchorIndex` 一旦设定不再移动；删除/改写只记进 `delta`，在回合边界才重建（`runtime.ts:2259`）。
- **动态工具懒加载在 `tools.ts:1012-1265`**：注册即冻结（`fitDynamicDefinition`，`DYNAMIC_TOOL_MAX_TOKENS = 400`，四级描述收缩）；`ALWAYS_VISIBLE_DYNAMIC_TOOLS = {plugin_authoring_guide, create_plugin, create_skill}` 常驻；`PINNED_DYNAMIC_TOOL_MAX = 8` 的 FIFO 钉住；其余进 `deferredDynamicTools`——**已注册、可调用，但 schema 不发给模型**，由 `tool_search` 关键词命中后 `promoteDynamicTool` 提升到下一回合。保留名包含全部内置名 + `task`/`update_plan`/`admit` + `browser_` 前缀（`tools.ts:1130`）。

#### 4.6.4 契约、预算、校验

- `tool-contract.ts` 给每个工具标注 `readOnly` / `parallelSafe` / `sideEffects`（`none|workspace|network|system`）/ `timeoutMs` / 参数规格。`isParallelSafeContract` 要求 `readOnly && parallelSafe` 两者皆真；`run_code` 明确**非只读**（它有写回后门）。
- `tool-budget.ts`：按 token 做头/尾截断（CJK 记 1 token，其余 0.25），为省略说明预留 8%。
- `tool-input.ts`：区分「JSON 坏了」与「缺字段」，对 `multi_edit` / `read_many` / `context_status` / `task`（7 种模式）做专门校验；`observerCopy` 用 `structuredClone` 防止监听器改到执行中的参数。
- `tool-output.ts`：超长输出溢写到 `.meowcode/tool-output/`，保留 7 天，文件名 `<tool>-<ISO>-<uuid8>.log`。
- `tool-feedback.ts`：工具被拒时回灌 5 行结构化错误（kind / tool / reason / 截断到 240 字符的参数 / 修法 / 可用工具列表）。

### 4.7 上下文治理

#### 4.7.1 系统提示词的三段结构（`systemMessages()`，`runtime.ts:9952`）

```
system[0]  基础提示词（agent-profiles 的 BASE / MINIMAL / COMPLEX，或 harness 根 Agent 覆盖）
system[1]  指令（instructions.ts：AGENTS.md、.meowcode/AGENTS.md、CLAUDE.md、CLAUDE.local.md、
           .meowcode/rules、已学偏好、@path 引入、技能索引、祖先 AGENTS.md、记忆段）
system[2…] prompt-segments.ts 的增量段（行为准则 + 环境事实）
```

结果按 `{sessionId, prompt, instructions, segments}` 缓存并**返回同一批对象引用**，因为增量 Responses 链靠对象身份校验复用（`runtime.ts:9937`）。

**所有易变内容都作为「历史内的 context note」注入，而不是改写 system**——模式提示、语色、计划快照、工作流前沿、harness 架构文档、学习召回、记忆通知全部走 `appendContextNote`。唯一例外是 `system[1]`，仅在其 `(mtime,size)` 签名变化时重载（`runtime.ts:10057`）。这是缓存命中率的核心设计。

指令优先级（高→低，`instructions.ts:45`）：工作区根 `AGENTS.md` → `.meowcode/AGENTS.md` → `CLAUDE.md` → `.meowcode/rules` → 已学偏好 → 祖先 `AGENTS.md` → 技能索引。预算：`MAX_INSTRUCTIONS_TOKENS = 4_000`、祖先 1,000、`@include` 最多 4 个各 1,200、祖先最多 5 层。

#### 4.7.2 缓存断点与档位（`cache-profile.ts`）

```
anthropic-native   → [tools, system1, anchor, tail]      （4 个断点上限）
anthropic-gateway  → [tools, system1, anchor, tail]      （降级记忆 → minimal = [system0, tail]）
qwen               → [system0, tail]
none               → []
```

1 小时 TTL 仅在「anthropic-native + 实测主机（`api.anthropic.com`）+ `cacheTtl==="1h"` 或 `pace==="interactive"`」时启用。`cache-diagnostics.ts` 按 `read>0 → warm`、`prefixChanged → cold/prefix_changed`、低于最小可缓存量、`idle > TTL → evicted` 等优先级给每次请求分类，并输出 `tools[name]` / `system[i]` 级别的漂移段。

`request-snapshot.ts` 只存「长度 + 12 字符 sha1 + 80 字符头」，从不落全文；插件钩子改写后由 `rebaseRequestMeta()` 替换基线并标记 `plugin_rewrite`。

#### 4.7.3 压缩

触发（`runtime.ts`）：预热比例 0.8（上限 0.95）、主动比例 0.85、失败上限 3 次、冷却 10 分钟、快速回填熔断（180s 内 2 次 → 冷却 + 告警）。

**溢出升级阶梯**（`escalateOnOverflow`，`runtime.ts:7461`）：

```
stage 0    采用已就绪的预热摘要                       → 3
stage 0.5  projectForRequest（图片/文档/思考投影）      → 1
stage 1    shrinkWithSpill                             → 1
stage 1.5  等待进行中的预热                             → 3
stage 2    summarizeToolOutputs（辅助模型摘要旧工具输出）  → 2
else       performCompaction(allowEmergency=true)      → 3
```

`compaction.ts` 的摘要体是固定 9 节（目标、进展、文件与 `path:line`、错误与修复、命令与结果、决策与约束、待办、当前工作、下一步），`<analysis>` 块丢弃。两条路径：`reusePrefix`（复用完整 system + 对话 + 尾部指令，命中前缀缓存）与专用路径（`tools: []`）；输入裁剪有 4 级阶梯。

**原生压缩**（`native-compaction.ts`）：Anthropic in-band（`context_management.edits[type=compact_20260112]`，触发阈值 `max(50000, min(window*0.5, estimated*0.9))`）与 OpenAI `POST {base}/responses/compact`（返回整个 `output` 数组作为 `native.items`，必须按序重放）。失败 2 次后不再尝试。

**压缩后保留什么**（`commitCompaction`，`runtime.ts:7920`）：摘要条目（或 `native_compaction`）、「继续无缝」提示、计划快照、最近触碰路径的增删行数（≤1200 字符）、命令台账（最近 12 条）；随后清空 `usageAnchor`、重建工具目录、若仍 ≥80% 则计入无效压缩（2 次进冷却）。

**缓存保活**（`runtime.ts:8198`）：空闲 290s 后以 `max_tokens=1` 重放 `system + tools + 全部历史` 刷新 5 分钟 TTL；仅 Anthropic 协议且有断点时启用；不落盘、不广播。

#### 4.7.4 请求投影（`request-projection.ts`）

历史里最多保留 3 条用户图片消息、3 条文档消息、1 轮思考；附件按 8MiB 触发 / 4MiB 目标的滞回裁剪；**未变化的消息保持对象身份**（增量链的硬要求）。主路径只投影图片与文档，**不投影思考**——否则每轮都会移动缓存边界。

### 4.8 会话与持久化

```
<appDataRoot = ~/.meowcode>/
  sessions/
    <cwd-slug>_<timestamp>.jsonl     追加式条目日志（header + entries）
    .recovery/<name>.<stamp>.partial 坏尾备份
    .search/<fileName>.json          全文检索影子索引
    <session>.readstate.json         读覆盖表
    <session>.partial                部分检查点（上限 64,000 字符）
  snapshots/<ownerId>/
    blobs/<aa>/<sha256>              内容寻址文件 blob
    base.json / index/<id>.json / journal/<id>.json
<workspace>/.meowcode/{approvals.json, policy.json, verify.json, harness.json,
                       harness/, rules/, memory/, learning/, tool-output/}
```

- **`SessionStore`（2,187 行）**：header 含 `version: 2`、`parentSessionId`、`rootSessionId`、`agentKind`、`forkedFrom`、`worktree`、`traceId`。30+ 个 `appendXxx` 方法（消息、回合起止、工具开始、审批、排队提示、压缩、检查点、rewind、计划、用量、指标、子 Agent、context note、准入、门禁报告、子结果）。`appendEntry` 走串行 `writeChain`；`flush()` 等 `writeChain` + `datasync`。
- **`repairTail()`**：向后找最后一个换行，尾行不是合法 JSON 时备份到 `.recovery/` 并截断。
- **`effectiveMessages`**：从最后一个压缩点重建（摘要变成 `role:"user"` 的「Earlier conversation summary: …」，`keepRecentMessages` 重放尾部，`native_compaction` 以原生角色重放，`context_note` 变用户消息），最后 `repairToolPairs(applyToolDigests(...))`。
- **原子写**（`atomic-json.ts`）：tmp → `datasync` → `rename`，Windows `EPERM/EACCES/EBUSY` 重试 5 次；不做目录 fsync（Windows 会失败）。
- **快照/rewind**（`snapshot-store.ts` + `src/server/rewind.ts`）：blob 上限 4MiB、保留 120 个检查点、5 份 journal、journal 7 天。`planRewind` 产出每个文件的 `restore`/`delete`/`unchanged` + `conflict: "modified_on_disk"`，支持 `dryRun`；`applyRewind` 后可 `findUndoable` / `applyUndo`。
- **会话检索**（`session-search.ts`）：纯本地子串匹配、零模型调用；偏移按 UTF-16 码元；影子索引 `INDEX_VERSION = 1`，并发 6，内存 LRU 12M 字符 / 200 条；片段只返回 `{start,end}` 区间。该模块**从不 import provider/runtime，也从不写会话 JSONL**。
- **导出**：`buildExportDoc` → `renderJson` / `renderMarkdown` / `renderHtml`。服务端只产内容，路径选择与写盘在主进程（`meow:export-session`）。

### 4.9 审批与安全

#### 4.9.1 四档权限

`read-only` / `ask`（默认）/ `auto` / `full`（`runtime.ts:237`）。提示词带技能引用时该回合强制 `full`。`GIT_FORCE_APPROVAL_ACTIONS = {discard, push, pull}` **无论哪一档都必须审批**（`git-tools.ts:59`）。

#### 4.9.2 审批管线（`executeToolCall`，`runtime.ts:8738`）

```
validateToolInput → tool_started（observerCopy 参数）→ toolAllowed 检查
→ tool_call 插件钩子（可阻断 / 设 permission:"ask" / 改写参数后重校验）
→ 虚拟工具（ask_user、context_status）、plan 模式拒绝 task
→ task → runSubagentTask；update_plan → 校验 + 落盘 + plan_updated；admit → 工作流准入
── 审批闸门 ──────────────────────────────────────────────
requiresApproval = APPROVAL_TOOLS ∪ 浏览器写操作 ∪ 动态工具 ∪ git 变更动作
plan 模式只放行 plans/ 写入；read-only 模式阻断一切需审批工具
可写根越界（非 full 模式直接拒绝，不弹窗）
assessCommandRisk → autoApprovalReason → matchCommandPolicy（deny 即拒）
forceDeleteConfirm / forceBackgroundConfirm / forceGitConfirm
tryRememberedApproval → awaitApprovalWithPermissionHooks（文件仍在变化则重问一次）
rememberApproval → appendApproval → loopBlockNotice（相同参数硬阻断）
── 执行 ──────────────────────────────────────────────────
快照 noteBefore → runToolWithSandboxEscape(executeTool)
tool_execution_start/end 钩子 → applyToolResultHook
trimCoveredRead / noteMutatedPath / git_changed / plan_documented
快照 noteAfter + appendFileChange + file_changed
dedupeRepeatedResult / noteLoopResult → runPostWriteVerification（写入类工具）
pushToolMessage → tool_output / tool_finished
```

**沙箱逃逸**（`runtime.ts:1908`）：先 `sandbox:"enforce"`；若返回 `sandboxDenial` 且 `kind !== "unknown_denied"`，弹一次确认；同意后以 `"bypass"` 重跑并前置说明；拒绝则记 `reason:"sandbox_denied"`。

#### 4.9.3 三套规则文件

| 文件 | 作用 | 关键点 |
| --- | --- | --- |
| `.meowcode/approvals.json`（`approval-rules.ts`） | 「不再询问」记忆 | 四种规则 `tool` / `path` / `command-exact` / `command-prefix`；上限 200 条；`commandPrefix` 遇 shell 元字符或 <2 token 拒绝生成；包管理器只收窄到 `npm run <script>`；**文件工具永不回落工具级规则**；路径规则在文件哈希变化后自动失效 |
| `.meowcode/policy.json`（`command-policy.ts`） | 手写 allow/ask/deny | **只影响 `run_command`**（含 `run_code` 宿主桥）；打分 `severity*10 + specificity` → deny > ask > allow，同动作内 exact > 最长前缀；`path`/`tool` 种类解析但不生效；解析失败保留上一份快照，**绝不 fail-open** |
| `.meowcode/verify.json`（`verify.ts`） | 写入后验证 | 默认覆盖 ts/tsx/js/jsx 等；命令优先级 `scripts.typecheck` → `type-check` → `tsc` → `npx --no-install tsc --noEmit`；每文件 ≤5 条、全局 ≤20 条；解析失败回落启发式且永不抛错 |

`command-risk.ts` 是 `auto` 模式的启发式护栏（不是沙箱）：按 `;`/换行/`|`/`&&` 拆段**逐段判定**，覆盖凭据路径、环境导出、远程执行、内联执行、提权、进程终止、破坏性 git、递归删除、发布部署等类别。

#### 4.9.4 Windows 命令沙箱

设计原则：**子进程永不被无限制地 spawn**（`sandbox/windows/runner.ts:5-12`）。

```
run_command
  → exec/shell.ts:54  settings.enabled && sandbox !== "bypass" → wrapExecSpec
  → runner-client.ts:101  重写为  node runner.js --workspace … --writable … [--temp] --mode workspace-write -- <exe> <args…>
  → sandbox/windows/runner.ts
       assertLocalNtfs / assertTempRootOutsideWorkspace / mkdtempSync("mb-")
       SetConsoleCtrlHandler(null,1)   （清理前不可被 Ctrl-C）
       SandboxSession.init()           （能力 SID + 受限令牌 + Low 完整性）
       SetEnvironmentVariableW("TMP"/"TEMP", 私有临时目录)
       spawnInheritedJobProcess → CreateProcessAsUserW + job 对象
       waitForProcessExit → 完整 32 位退出码
       finally: CloseHandle(job) / dispose / rmSync(私有临时目录)
```

- **能力 SID** 由 `sha256(workspaceRoot)` 派生为 `S-1-4-<u32>-<u32>`，同一工作区跨会话/重启得到同一身份，ACL 只需传播一次；临时目录 SID 第三子授权固定 `-1`，永不与工作区 SID 相交（`windows/sid.ts:13-29`）。
- **受限令牌**：`DISABLE_MAX_PRIVILEGE | WRITE_RESTRICTED`，限制 SID 列表为 `[logon, Everyone, workspaceSid, tempSid?]`；logon + Everyone 是保活组（缺了 pwsh 会以 `0xC0000142` 退出），刻意排除 Authenticated Users / INTERACTIVE / LOCAL（`windows/token.ts:174-199`）。完整性降到 Low，默认 DACL 合并能力 SID 的 `FILE_ALL_ACCESS`（否则匿名管道/同步对象 EPERM）。
- **ACL**（`windows/acl.ts`，442 行）：一次 `SetNamedSecurityInfoW` 同时做三件事——能力 SID 写/删 ACE、**DENY Everyone `FILE_DELETE_CHILD`（仅容器继承）**、Low 不可向上写标签。授权掩码刻意排除 `WRITE_DAC`/`WRITE_OWNER`（否则受限进程能改回 DACL）。`grantWrite` 幂等；`withPathLock` 用 `LockFileEx` 串行化「读-合并-写」。
- **spawn**（`windows/spawn.ts`）：stdio 句柄重新标记可继承（Node 启动时清掉了继承位），`CREATE_SUSPENDED` + `AssignProcessToJobObject` + `ResumeThread`；**不能加 `CREATE_NO_WINDOW`**（受限令牌下会破坏 DLL 初始化）。
- **FFI**（`windows/ffi.ts`，582 行）：koffi 懒加载，约 40 个 `__stdcall` 绑定（kernel32 + advapi32），`STARTUPINFOW`/`PROCESS_INFORMATION` 结构体带尺寸断言。**服务端进程从不 import `ffi.ts`**——只有 runner 子进程加载，所以生产进程不依赖 koffi（`windows/ffi.ts:6`）。
- **配置**：`MEOWCODE_SANDBOX` JSON 注入；`normalizeSandboxSettings` 任何非法值都回落「关闭」，绝不静默开启；`read-only` 只是类型槽位，runner 拒绝执行。进程级单例，被前台/后台/子 Agent 统一读取。**配置不可用时命令根本不执行，不做无沙箱静默回落。**
- **拒绝分类**（`denial.ts`）：裸拒绝（无写/删上下文）归为 `unknown_denied`，runtime 不提供「在沙箱外重试」。

#### 4.9.5 密钥处理

1. **spawn 前剥离环境**（`exec/env.ts:32`）：删除全部 `MEOWCODE_*`、名称匹配 `KEY|TOKEN|SECRET|PASSWORD|CREDENTIAL|AUTH|COOKIE|SESSION` 的变量、`KUBECONFIG`/`PGPASSFILE`/`NETRC`；保留 `SAFE_ENV_NAMES` 白名单（PATH、SYSTEMROOT、COMSPEC、TEMP、USERPROFILE…）。
2. **凭据访问是高风险信号**：`~/.ssh|.aws|.azure|.kube|.docker|.config\gcloud|.gnupg` 与 `id_rsa|.git-credentials|.netrc|.npmrc` 等在 `auto` 模式强制审批。
3. **日志脱敏**（`redact.ts`）：`redactText` / `redactRecord` **只被 `logging.ts:112` 使用**。工具输出进入模型上下文与 `.meowcode/tool-output/` 溢写文件时**不经过脱敏**——脱敏是日志关切，不是输出过滤器。
4. `run_code` 的 VM 内没有 `require` / `process` / `fetch` / `import`，无法外传。

### 4.10 子 Agent、治理与代码模式

#### 4.10.1 角色（`agent-definition.ts`）

角色是**编排产物而非常驻对象**：`task` 递归实例化一个子 runtime，只换系统提示词与工具白名单；**白名单里永远不含 `task`**（不允许嵌套派发）。

| 角色 | 工具 | 标志 | 门禁 |
| --- | --- | --- | --- |
| `general` | 父级全集 | `injectInstructions` | — |
| `explore` / `planner` / `scoper` / `depth-prober` / `reviewer` / `juror` / `sweeper` / `goal-checker` | EXPLORE | 只读 | G2 / G3.5 / G5 / G7 / sweep / goal-check |
| `implementer` | EXPLORE + 写工具 + `run_command` | — | G4 |
| `verifier` / `fresh-verifier` | VERIFIER（EXPLORE + `run_command`） | `writeDenied`（不是只读，需要能跑检查） | G6 |
| `custom` | 图定义 | — | — |

`WRITE_TOOLS` 刻意不含 `run_code`——它的写后门由 `AgentRuntime.denyHostWrites` 单独管。

#### 4.10.2 档位（`agent-profiles.ts`）

| 档位 | 可派发角色 | 工具 | 并发子 Agent | 深度 |
| --- | --- | --- | --- | --- |
| `standard` | STANDARD_ROLES | 不限 | 3 | 2 |
| `minimal` | `general`、`explore` | 仅 `read_file` + `run_command` | 1 | 1 |
| `complex` | 全部 13 个 | 不限 | 5 | 3（十道门禁 G0→G1→G2→G3.5→G4→G5→G6→G7→sweep→goal-check） |

`MINIMAL_SYSTEM_PROMPT` 明确禁止 `Set-Content`/`Out-File`/`>`（会改行尾、加 BOM、产出 UTF-16 或截断）。

#### 4.10.3 子结果契约（`child-result.ts`）

契约角色的系统提示词追加一段 fenced-JSON 块——「No block, no credit.」管线：状态映射 → 宽松解析**最后一个** ```json 块 → `mergeHostObservations`（**宿主观测覆盖模型自报**的 `filesChanged`/`commands`）→ `validateChildResult` fail-closed：

```
缺块 → MISSING_RESULT_BLOCK          reviewer 失败但无 findings → REVIEW_FAILED_WITHOUT_FINDINGS
completed 但摘要空 → EMPTY_SUMMARY    implementer 完成但无文件变更 → IMPLEMENTER_COMPLETED_WITHOUT_FILE_CHANGES
verifier 完成但无命令 → VERIFIER_COMPLETED_WITHOUT_COMMANDS
juror 无裁决 → JUROR_MISSING_VERDICT  juror 判 FAIL → JUROR_FAILED_CANNOT_COMPLETE
证据角色完成但 checked 空 → COMPLETED_WITHOUT_CHECKED_EVIDENCE
```

#### 4.10.4 治理状态机（`workflow-runtime.ts`，纯内存无 IO）

门禁序列、角色绑定、失败跳转全部来自 `.meowcode/harness.json`（默认种子 G4→G5→G6，失败回环 G4）。`admit` fail-closed：无进行中运行、`tier ∈ {T0,T1,T2}`、非空 `task_shape`、每个门禁都有 `gate-role` 绑定。T1 隐式单泳道 `main`；T2 最多 6 泳道、id 正则、唯一、依赖无环、**`owned_paths` 两两不相交**。

门禁裁决：`implementer` 要求 completed 且有文件变更；`reviewer` 无 critical；`juror`/`goal-checker` 无 critical 且无 major（默认 FAIL）；`verifier` 要求有命令且全部 exit 0。**独立性规则**：同一泳道本门禁的关闭者不得等于此前任何关闭者。失败时 `repairCount++`，`onFail === "block"` 或超限（默认 3）则泳道 blocked 并重置全部门禁。

`deriveGateSteps` 排序时**固定 locale**（`"en"`），因为前沿文本会进入每次请求，locale 漂移会破坏前缀缓存。

#### 4.10.5 `run_code` 代码模式（`code-mode.ts`）

目的：模型写异步 JS 在受限 `node:vm` 里跑，**中间子工具结果留在沙箱内存、绝不进入模型上下文**，只有最终（截断的）返回值进入。多轮「grep → read → grep」压成 1 轮。

- 双层桥：只读（`read`/`readMany`/`grep`/`glob`/`listDir`）在沙箱内实现、零审批；宿主工具（`write`/`edit`/`multiEdit`/`run`）走 runtime 注入的 `hostToolBridge`，**与普通工具调用同样的路径守卫与审批**；未注入桥时（只读子 Agent）这四个方法直接抛错，不做静默降级。
- 安全边界：只暴露 `meow` 桥与受限 `console`；宿主函数只在闭包里存在、跨边界以 JSON 字符串传递（直接挂到 context 上可被 `fn.constructor("return process")()` 逃逸）。
- 预算：30s 超时、结果 12,000 字符、单次读 200,000 字符、200 次调用、日志 40,000 字符；每次桥调用前检查预算。

#### 4.10.6 作业（jobs）

- `JobManager` 三种实现：`createHttpJobManager`（桌面 job-host PTY）、`createLocalJobManager`（`shell: true`、过滤环境、尾部缓冲、进程树 kill）、`combineJobManagers`（桌面 PTY 优先）。
- **提升作业**（`promoted-jobs.ts`）：前台命令超时**不杀**，转成可 offset 读 / wait / kill 的作业（缓冲 256KiB、保留 10 分钟、上限 8）；它们不是 PTY，无终端页签、无 stdin。
- `job-watch.ts` 每 2s 轮询退出；模型已见过退出则不再通知。

### 4.11 自我学习（`src/agent/learning`）

**默认关闭**（`DEFAULT_LEARNING_CONFIG.enabled = false`），因为它改写「模型未来如何行为」，必须用户同意。

```
观察（零 token）      signals.ts   纠正 / 显式保存 / 命令失败 / 恢复 / 重回合 / 技能召回
   └─ detectSignals 返回空数组 → 根本不调模型
门禁（便宜→贵）        enabled → 非 busy → detectSignals → 游标有增量 → consumeDailyBudget → 模型
蒸馏                  learner.ts   TURN_SYSTEM_PROMPT（发现）/ IDLE_SYSTEM_PROMPT（合并裁剪晋升）
守卫                  guard.ts     内容 / 尺寸 / 路径三类
写入                  store.ts     逐 op try/catch，单条失败只记 rejected
评估                  ledger + outcomes + journal，试用期与退役
召回                  recall.ts    profile → system[1]；触发式 guideline → 回合尾部 context note
```

设计上的三个刻意取舍（`learning/types.ts:1-10`）：

1. 产物**只有 Markdown 与自有 JSON，绝不产出可执行工具/hook**（插件经 jiti 加载，让学习器写代码等于提权）。
2. 召回**不做关键词匹配**——常驻技能索引 + 模型自己 `read_file` 读全文更好。
3. 每条产物带 `status`（`tentative`/`active`/`retired`），退役从不删文件。

关键机制：

- **试用期**：被召回后帮上忙 3 次且无帮倒忙才转正；帮倒忙 2 次退役。**15% 回合作为确定性对照组**（`hash(sessionId:turnIndex) % 100 < 15`），对照组不因自身噪声被记 hurt。
- **守卫**：禁止控制面（`update_plan`/`ask_user`/`harness.json`/`approvalMode`…，裸 `task` 不禁——太常见的英文词）、禁止绕过验证（`--no-verify`、`--dangerously`、中英文「跳过验证」）、禁止配置文件与 `MEOWCODE_*`、密钥只替换值；`looksLikeLossyUpdate` 拒绝「缩到 <60% 且丢掉原有 `--flag`」的更新。
- **召回的缓存考量**：`system[1]` 是会话级快照，每回合重写会作废整个前缀缓存；因此 profile 进 `system[1]`，触发式 guideline 进历史尾部，技能不召回（索引已在 `system[1]`，模型按需读全文）。
- **成本与熔断**：单飞执行、每日 40 次模型调用、技能上限 20、每批最多 6 个 op；任何一步失败都静默降级，不影响当前对话。
- 落盘：`~/.meowcode/learning/`（用户层）与 `<workspace>/.meowcode/learning/`（项目层优先），含 `profile.json`、`guidelines.json`、`ledger.json`、`journal.jsonl`、`outcomes.jsonl`、`state.json`、`skills/`、`proposals/`、`history/`。

### 4.12 其他内核模块

| 模块 | 要点 |
| --- | --- |
| `memory.ts` / `memory-extraction.ts` | Claude Code 风格自动记忆；索引 `MEMORY.md` 是**派生缓存**，各 fact 文件的 frontmatter 才是真值；回合后蒸馏（每 3 回合、≥4000 token）走**无工具**的独立小请求，输出只经白名单校验；空索引也注入指南段（否则模型从不主动写记忆） |
| `prompt-suggestion.ts` | 下一句预测；系统提示词明确「你不是助手、不要回答对话」；≤100 字符 / 12 词 / 80 CJK |
| `title-generator.ts` | 会话标题；同样的「独立小请求、无工具、无增量、双预算重试」形状 |
| `speech-style.ts` | 三种语色，注入为历史内 note（明确「只作用于你对用户说出的对话文字」），从不进 `system[0]` |
| `trace.ts` | `turn`/`llm`/`tool`/`subagent`/`approval` 五类 span，环形缓冲 500；**不为流式 delta 建 span** |
| `logging.ts` | JSONL 按天分文件、10MiB×3 轮转、50ms 批量 flush、队列超 2000 丢最旧、写失败只警告一次且不冒泡 |
| `plan-freshness.ts` | 从 runtime 抽出的纯函数，修过三个测量 bug（按工具调用计数而非变更量；收尾闸用「自上次计划更新以来的变更」被 `update_plan` 自己清零；无计划会话从不提醒） |
| `workspace-watcher.ts` | 递归 `fs.watch`，400ms 防抖，200 路径上限；**只合并「哪些路径变了」，从不读内容、从不碰 git** |
| `file-mentions.ts` | `@file` 附件：最多 8 个文件、2MB/文件、默认 8,000 token 预算（单文件 800–5,000）；目录树最多 300 项 / 4 层 / 2,500 token |
| `harness-document.ts`（995 行） | 可编辑架构图：节点 `agent|tier|gate|role`，边 `agent-tier|agent-role|tier-gate|gate-role|role-delegation|string`；**只校验结构不校验语义**（删掉 G6 或 `reviewer` 是合法用户决定）；唯一 MeowCode 特定规则是角色节点 id 必须命中内置注册表 |
| `stage.ts` | UI 阶段派生：`deriveStage` / `aggregateStage`，机器序 `repair>blocked>gate>queued`，结果序 `failed>interrupted>aborted>cancelled>completed` |
| `ask-questions.ts` | 宽容归一模型吐出的任意 `ask_user` 形状（`label/text/title/value/option/name` 皆可） |

---

## 5. HTTP API 规格（迁移前 Node 实现；现由 `meow-agent-server` 提供）

> `src/server/server.ts` 已删除。当前服务端是 Rust 的 `meow-agent-server`（§6）：路由表、
> SSE、鉴权、错误体与响应头均按下面的规格复刻；引用的 `server.ts` 行号只对迁移前快照有效，
> 用于对照契约 fixture。插件宿主只保留 `src/server/` 下 `extensions.ts` / `marketplace.ts`
> 两个辅助模块。

### 5.1 框架与约定

- **手写 `node:http`，无 express**（`server.ts:1`、`1246`）；路径判断约 166 处。
- 请求体 10MB 上限；响应固定 `application/json; charset=utf-8` + `cache-control: no-store`；错误形状 `{ error: { code, message } }`。
- 未匹配路由 → `404 not_found`；**方法不匹配也回 404，不是 405**；handler 异常统一 catch 成 `400 invalid_request`。
- 导出 `startServer({port?, token?})`，返回 `http.Server & { shutdown(reason?) }`（`server.ts:701`）。
- 入口判定 `isEntrypoint()` 两边都 `realpathSync` 后比较（`server.ts:5757`）——MSIX 安装目录是 junction，`import.meta.url` 已 realpath 而 `argv[1]` 还是 junction 路径。

### 5.2 路由总览（按域）

| 域 | 代表路由 |
| --- | --- |
| 健康 / 诊断 | `GET /global/health`、`GET /session`、`GET /session/context`、`GET /session/tools`、`GET /session/changes`、`GET /diagnostics/{summary,traces,prompt}` |
| 事件 | `GET /event`（唯一 SSE） |
| 回合控制 | `POST /session/{new,switch,prompt,suggestion,steer,abort,answer,compact}`、`POST /session/queue/{remove,reorder,edit}`、`PUT /session/{title,model,mode,agent-profile,architecture}`、`GET/PUT /session/permissions` |
| 会话管理 | `GET /sessions`、`GET /sessions/search`、`PUT /sessions/title`、`POST /sessions/{delete,branch}` |
| 检查点 / 回滚 | `GET /session/checkpoints`、`POST /session/checkpoint`、`POST /session/checkpoints/restore`、`POST /session/rewind`、`GET /session/rewind/undoable`、`POST /session/rewind/undo`、`GET /session/messages`、`POST /session/export`、`GET /session/asset` |
| 子 Agent | `GET /session/subagents/:agentId/messages`、`POST …/{abort,prompt,steer}` |
| 审批 | `POST /approval/response`（按 callId 在前台 + 全部后台 runtime 级联查找）、`GET/DELETE /approval-rules` |
| 工作区 | `GET /workspace/{files,dir,file,raw,stream}`（`stream` 支持 Range 206/416，仅 mp4/webm/mov/m4v/ogv） |
| Git | `/git/{status,diff,log,branches,commit}`、`POST /git/{stage,unstage,discard,commit,pull,push,resolve,commit-message}`、`POST /git/branches/{switch,create}` |
| 插件 / MCP / 技能 | `GET /plugins`、`POST /plugins/:id/rpc`、`/plugins/:id/storage`、`POST /plugins/:id/ui-error`、`GET /plugin-ui/:id/*`、`POST /plugins/{disabled,reload,mcp-credentials,mcp/authorize,mcp/revoke}`、`GET /skills` |
| 市场 | `/marketplace`、`/marketplace/{detail,install,uninstall}`、`/marketplace/community*`、`/marketplace/thirdparty*`、`/marketplace/mine`、`/marketplace/manual/{import,mcp,mcp-toggle}`、`/marketplace/mcp/{installed,remove}` |
| 配置（热更新） | `/config/{providers,memory,learning,provider-fallback,aux-model,agent-limits,web-options,bot-contributor,proxy,instructions,speech-style,hooks,sandbox}`、`POST /config/sandbox/{probe,revoke}`、`POST /prompt/polish`、`POST /provider/models` |
| 架构图 | `GET /agent-definitions`、`GET/PUT /harness`、`GET /harness/list`、`POST /harness/{create,rename}`、`DELETE /harness/architecture` |
| 侧边聊天 | `/side/*` 全套（独立 runtime，事件同一条 SSE 带 `side: true`） |
| 记忆 / 规则 / 学习 | `GET/DELETE /memory`、`/memory/file`、`GET /rules`、`/rules/file`、`GET /learning/items`、`POST /learning/{skill,clear,consolidate}` |
| 数据导入 | `GET /import/sources`、`POST /import/{plan,apply-one,apply}` |

**明确不存在的路由**：没有 `/perf`（走 IPC `{type:"perf"}`）；没有独立 worktree 路由（只经 `POST /session/new` 的 `worktree: true`）；没有 `/restart`（由桌面端整进程重启）。

### 5.3 SSE 事件流

```
帧格式   id: <seq>\ndata: <payload>\n\n      只用 id/data，不用 event: 字段
载荷     JSON.stringify({ ...event, seq })  seq 追加在末尾（与 Rust 侧 preserve_order 对齐）
序号     全局单调递增 lastSeq
重放缓冲 5000 条 / 4,000,000 字符，任一超限从最旧淘汰
握手     1) 立即写一帧不带 id、不占序号的 server.connected{version,lastSeq}
         2) 游标取 Last-Event-ID，其次 ?lastEventId=
         3) 缺口已被淘汰 → server.resync{reason:"gap"}；可补 → 逐条重放；游标超前 → resync{reason:"restart"}
         4) 重放完成后才把客户端加入 clients（避免补发与实时事件交错重复）
心跳     每 15s 写注释帧 ": ping\n\n"（前端忽略，但能及时发现半开连接）
背压     Node 端没有——直接 response.write，写失败即摘除客户端；无限缓冲
```

事件类型联合定义在 `src/agent/types.ts:84+`。服务端自身还广播 `plugins_changed`、`git_changed`、`session_title`、`workspace_changed`。

### 5.4 多 runtime 并发

- 每个会话一个独立 `AgentRuntime`；`backgroundRuntimes: Map<sessionId, AgentRuntime>` 保存有运行/排队/审批/错误的会话。
- `resolveRuntime(sessionId)`：不带 id = 前台；带 id 先查前台再查后台。
- `hasPendingWork` = 运行中 ∨ 压缩中 ∨ 后台作业 ∨ 存活子 Agent ∨ 有排队提示 ∨ 有挂起审批。
- 空闲且无错误的 runtime 直接丢弃，切回来时重读会话文件。
- 侧边 runtime 懒创建，会话目录 `sessions/side`，不传 workspace，`enableTaskTool: false`（不派生子 Agent）。

### 5.5 优雅关停（`shutdown`，`server.ts:5625`）

清插件 watcher → 关闭所有 watcher → 所有 SSE 客户端 `end()` → `server.close()` 与 500ms 竞速 → `closeAllConnections()` → 所有 runtime `shutdown()`（**保留排队消息**，下次启动显示为「待发送」）→ 最多等 1.5s 让回合写 `turn_end` → 未闭合回合强制补 `turn_end{status:"aborted"}` → `flush()` + `closeSession()` → 等 `stateWriteChain` → 释放插件系统与 LSP → 关 workspace watcher 与日志。

进程信号：`{type:"shutdown"}` → exit 0；`{type:"perf"}` → 回资源快照；`disconnect`/`SIGINT`/`SIGTERM` → exit 0；`unhandledRejection` **只记日志继续服务**；`uncaughtException` 先 shutdown 再 exit 1。

### 5.6 服务端辅助模块

| 模块 | 职责 |
| --- | --- |
| `data-import.ts` | 从 Qoder CN / WorkBuddy / Codex 等导入 MCP、记忆、技能、会话；**不改动来源应用数据**，同名同 ID 跳过，插件不导；两段式 `planImport` → `applyImportItem`；依赖 `node:sqlite` 与 zstd |
| `extensions.ts` | AI 自建技能/插件的宿主能力；id/version/名称/描述/正文/代码长度上限；覆盖保护要求「有 manual 标记且无市场标记」 |
| `marketplace.ts` | 官方 bundles 存储（只读 `index.json`，安装目标固定 `~/.meowcode/`），安装/卸载/标记、manual 导入、MCP 本地管理 |
| `marketplace-community.ts` | GitCode 收录仓库；三层缓存（内存 → 磁盘 → 网络），**网络失败用过期缓存兜底** |
| `marketplace-thirdparty.ts` | ClawHub + SkillHub 聚合，仅技能；id 前缀 `clawhub-`/`skillhub-`（Windows 文件名不能含冒号）；单源失败不拖垮列表 |
| `rewind.ts` | 会话/代码双回滚引擎：`planRewind`（dryRun）→ `cachePlan` → `applyRewind` → `findUndoable` → `applyUndo` |
| `session-derive.ts` | 从检查点派生新会话（截断语义）；header 带 `snapshotOwnerId` **共享源会话快照 blob 不复制**；剔除尾部未配对 `turn_start`；写文件 `flag:"wx"` + 4 次重试；**返回前不切 runtime** |
| `worktree.ts` | 会话级 git worktree 创建/回滚/剪枝；只负责创建与回滚，**合并与删除由用户手动 git 完成**；清理前把 HEAD 存到 `refs/meowcode-backup/` |
| `perf-probe.ts` | agent server 自身资源探针（因为它是 fork 出的子进程，不在 `app.getAppMetrics()` 里） |

---

## 6. Rust 服务端（`meowcode-rs/`）

### 6.1 定位

`meow-agent-server` 是唯一业务服务端。按迁移期 Node 路由表的口径（148 条路径 / 170 个方法
分支），Rust 实现 147 / 169 条；唯一缺口是 `POST /plugins/{id}/rpc`，由薄插件宿主执行。
此后补的子 Agent、审批、审查等路由也都在 `meow-server/src/routes_*.rs`。

进程关系：

- 桌面端同时拉起 Rust 与插件宿主，共用同一份 env 与 cwd；Rust 20–40ms 就绪，插件宿主更慢
  （加载插件 + MCP）。
- 首屏请求最多等 Rust 300ms；`strict` 下等不到直接 `502 sidecar_unavailable`，没有回落。
- 插件宿主就绪后，主进程经 stdin `{"type":"peer","url":…}` 注入地址；需要插件内存态的请求
  由 Rust 回环转发，宿主离线时退回磁盘口径。
- 写操作的失效钩子由 Rust 发 stdout `{"type":"hook","kind":…}`，主进程转给插件宿主
  （`plugins_changed` 重载、`git_changed` 广播）。

迁移历史（阶段划分、决策与踩坑）见
[`docs/plan/rust-migration-feasibility.md`](docs/plan/rust-migration-feasibility.md)、
[`docs/plan/rust-migration-status.md`](docs/plan/rust-migration-status.md)、
[`docs/plan/rust-deletion-plan.md`](docs/plan/rust-deletion-plan.md)。

### 6.2 crate 划分

| 层 | crate |
| --- | --- |
| 契约与事件 | `meow-protocol`、`meow-events` |
| 存储与数据 | `meow-store`、`meow-session`、`meow-snapshot`、`meow-learning`、`meow-fs` |
| 模型与网络 | `meow-providers`、`meow-cache` |
| 回合与工具 | `meow-core`、`meow-loop`、`meow-context`、`meow-tools`、`meow-tool-*`（7 个执行器）、`meow-approval`、`meow-hooks`、`meow-prompt`、`meow-agents` |
| 能力域 | `meow-git`、`meow-lsp`、`meow-sandbox`、`meow-mcp`、`meow-marketplace`、`meow-import`、`meow-plugin`、`meow-workflow`、`meow-edit`、`meow-patch`、`meow-mentions` |
| 服务 | `meow-server`（可执行文件）、`meow-audio-pulse`（Windows 原生声音律动助手） |

逐 crate 的职责、已知偏差与契约数量见 [`meowcode-rs/README.md`](meowcode-rs/README.md)
「布局」。

**会话索引只读**：不维护 `index.json`、不写 `.search/` 影子索引；缓存全在进程内（检索上限
5000 条），旧安装留下的索引只读复用。记忆 / 规则 / 架构图 / 技能的写路径是这条规则之外的
部分：Rust 是这些文件的唯一 HTTP 写入方，写完发 hook 帧让插件宿主失效内存态。

### 6.3 路由覆盖

| 域 | 路由（代表） |
| --- | --- |
| 健康与事件 | `GET /global/health`、`GET /event` |
| 会话与回合 | `POST /session/prompt`、`GET /session/messages`、`/session/{plan,checkpoints,changes,context,tools,checkpoint}` |
| 会话写侧 | `/session/{new,switch,title,abort,export,answer,steer,recovered/discard}`、`/sessions/{delete,branch}`、`/session/queue/*` |
| 回滚与压缩 | `/session/{rewind,rewind/undoable,rewind/undo,compact}`、`/session/checkpoints/restore` |
| 侧栏会话 | `/side/session*` |
| 子 Agent 与审批 | `/session/subagents/{id}/{messages,abort,prompt,steer}`、`/approval/response`、`/approval-rules` |
| 配置 | `/config/*`（17 条）、`/config/providers`、`/provider/models` |
| 记忆 / 规则 / 技能 / 架构图 / 学习 | `/memory*`、`/rules*`、`/skills`、`/harness*`、`/learning/*` |
| 市场 / 导入 / 插件 | `/marketplace*`、`/import/*`、`/plugins*`、`/plugin-ui/*`、`/hooks/config` |
| Git / 工作区 / 资源 | `/git/*`（15 条，含 `commit-message`）、`/workspace/{dir,file,raw,files}`、`/session/asset`、`/workspace/stream` |
| 诊断 / 一次性调用 / 审查 | `/diagnostics/{summary,traces,prompt}`、`/session/suggestion`、`/prompt/polish`、`/learning/consolidate`、`/review/start` |

`GET /session/messages` 只服务 `state.json` 指向的当前会话；带非空 `sessionId` 仍回
`400 invalid_request`。所有路由都要 Bearer token，只有 `/session/asset`、`/workspace/stream`、
`/plugin-ui/*` 认 query token；JSON body 上限 10MB；方法不匹配回 404 而不是 405。

### 6.4 进程协议、鉴权与差异

- stdout 一行一条 JSON：`ready`、`perf`、`hook`；其余输出走 stderr。
- stdin 一行一条 JSON：`perf`、`peer`（注入 / 撤销插件宿主，`null` / 空串 = 无宿主）、
  `emit`（宿主事件进 `/event`）、`shutdown`；stdin 关闭等同 shutdown。
- 鉴权见 §2.3；资源路由的 query token 由 `auth.rs` 的路径白名单等价校验。
- **背压**：Rust 用 mpsc 64 帧 + broadcast 1024 帧；`Lagged` 时发 `server.resync(gap)` 让
  客户端整流，而不是悄悄缺一段。**订阅原子性**：`subscribe()` 在同一把锁里取
  `(last_seq, replay, receiver)`，补发最后一帧与订阅第一帧之间不漏不重。
- **进程内检索缓存上限 5000 条**——不写影子索引，上限必须容得下全部会话。
- 关停宽限 200ms 后直接 `std::process::exit(0)`（长连接 SSE 不会自己断）。
- `PerfProbe` 用 Win32 `GetProcessTimes` + `GetProcessMemoryInfo`。
- 与迁移前 Node 实现刻意不同的边界（排序并列用字节序、UTF-16 截断切到代理对时输出
  U+FFFD、未配对代理项整行跳过、残缺会话头按坏文件跳过、`Last-Event-ID: 0x10` 按 NaN、
  416 的 content-length、`current_cwd` 启动偏差、`/harness/*` 没有工作区边界等）集中列在
  [`meowcode-rs/README.md`](meowcode-rs/README.md)「与迁移前 Node 实现刻意不同的地方」。
- **「无活动会话」的回落**：`meow-store` 的 `active_cwd(sessions_dir, workspace)` 复刻
  迁移前 `state.json` 不可用时取工作区最近会话的行为，规则 / 架构图 / Git / 资源流 /
  工作区五条路由族统一用它。

### 6.5 契约资产

- **类型层**：`meow-protocol/tests/snapshots.rs` 对线上类型导出 TS 绑定与 JSON Schema，并与
  `bindings/`、`schema/` 比对（`UPDATE_SNAPSHOTS=1` 才写）；方向是 Rust → TS + JSON Schema。
- **路由与磁盘契约**：`fixtures/` 是迁移期从真实 Node 服务端录制的期望值（76 个目录、
  77 个脚本），逐字节比对状态码、响应头、响应体与请求之后的文件树；写路径还比逐帧钩子，
  资源比逐字节 body，Git 用「动作 + 紧随其后的 status/diff」钉住盘上效果。
- **模型流契约**：137 条 replay 用例（入站 41 / 出站 68 / 缓存计划 21 / 工具目录 7），键序
  与 `JSON.stringify` 文本就是契约——键序变了，模型请求与缓存前缀都会变。
- **模块契约**：各 crate 自带的 Node 录制 fixtures 约 1.5 万条（工具定义、上下文治理、
  hook 合并、角色档位、审批、补丁/编辑、MCP、沙箱、LSP、loop 护栏、缓存诊断等）。
- **冻结**：Node 服务端源码删除后，`scripts/rust-*-contract.mjs` 的 `record` 入口不能再运行
  （它们 fork 的 `dist/server/server.js` 已不存在），fixtures 保持只读；有意改变行为时按
  普通 PR 修改 fixture 并写明理由，不要悄悄放宽断言。
- **历史验收**：迁移期 `rust-parity.mjs` 303 个会话 / 29 个用例全部一致，
  `rust-dev-parity.mjs` 27/27 一致；脚本保留作历史参考。

### 6.6 桌面端如何监督服务端

`desktop/rust-sidecar.cjs`（文件名沿用迁移期）是 Rust 的启动器与路由判定：按
「`MEOWCODE_RUST_SERVER` > 打包内 `resources/agent-server-rust/` > 开发态
`meowcode-rs/target/release/`」查找可执行文件；`start()` 不抛错，`urlOrWait(300)` 供首屏
等待；就绪后意外退出按 1s / 2s / 4s 退避重启，三次用完放弃；`READY_TIMEOUT_MS = 15_000`、
`STOP_TIMEOUT_MS = 3_000`；stdout 只认 `ready` / `perf` / `hook` 协议行，其余当噪音 warn；
`hook` 帧转给 `setHookSink()` 注册的出口（主进程 `serverProcess.send()` 给插件宿主）。

`MEOWCODE_SIDECAR_PRIMARY` 不设置就是 `strict`；`graceful` / `off` 与 `SIDECAR_ROUTES`
清单是迁移期档位，完整 Node 服务端删除后已无意义，正常使用不要设置。
`MEOWCODE_RUST_SERVER=off` 只会让业务 API 全部 502，只适合确认启动器行为。

资源基址：`meow:asset-base` 返回 `assetServerUrl`（Rust，图片 / 视频 / plugin-ui 首选）与
`serverUrl`（插件宿主地址，供直连宿主的资源兜底）；`auth.rs` 对 query token 的白名单与
迁移前一致。

`main.cjs` 接线：`bootServerOnce()` 先 `void rustSidecar.start(serverEnv, { cwd: serverCwd })`、
再 fork 插件宿主；两者共用 `serverCwd = devRepoRoot() ?? process.resourcesPath`，否则
`manual/import` 的相对路径与 `MEOWCODE_WORKSPACE` 的缺省值会解析到不同目录；启动期可路由的
请求用 `urlOrWait(300)`；`stopServer()` 先摘 peer、停 Rust，再停插件宿主。迁移期实测：
Rust 就绪 17–38ms、常驻 8–9MB、exe 2.0MB；旧 Node 服务端 694–856ms / 85MB。

perf 采样：`perf-monitor.cjs` 的 `procs` 里按 `type` 区分 `agent-server`（插件宿主）与
`rust-sidecar`；Rust 的 perf 回包由唯一的 stdout 行处理器记账（`perfSeq` 递增），探针只等
序号变化——挂第二个 `data` 监听会因两个消费者各自维护缓冲而在分片边界互相丢行。

---

## 7. 桌面端（`desktop/`）

### 7.1 启动顺序

模块顶层（`app.whenReady` 之前）：

1. require Electron 与 20+ 个本地辅助模块（`main.cjs:1-95`）
2. `appendSwitch("disable-features","CalculateNativeWinOcclusion")`（`main.cjs:110`）
3. 生成 `serverToken`（每次启动一次，跨服务端重启复用，`main.cjs:113`）
4. `app.setName("MeowCode")` + **`app.setPath("userData", readDataLocation(APP_DATA_DIR))`**（`main.cjs:238`，数据目录重定向必须在最前面）
5. `app.setAppUserModelId(devRepoRoot() ? process.execPath : "app.meowcode.desktop")`（dev 用 exe 路径，否则改名后的 exe 没有开始菜单快捷方式会静默吞掉 toast）
6. 注册 `meow-media://` 特权 scheme（`main.cjs:5666`）
7. 单实例锁（`main.cjs:6014`）——两个进程会互相覆盖 `settings.json` 与会话 JSONL

`whenReady` 内：`ensureDirs` → 清理已移除的设置字段 → perf 监控 → 定时任务调度 → 默认工作区 → 启动统计 → 权限处理器（主窗口全放行；`persist:meow-browser*` 分区全拒）→ 预热模型规则缓存 → `createWindow` / `createTray` / 通知激活 → 公告与赞助者控制器 → `browserHost.start()` / `computerHost.start()`（失败只记日志，工具降级为不可用）→ `startServer()`（失败则往 `meow:event` 发一条合成 error）。

### 7.2 窗口

全仓只有两处 `new BrowserWindow`：

1. **主窗口**（`main.cjs:3271`）：`frame:false` 自绘标题栏、`show:false` 等 `ready-to-show`、Win11 用 `backgroundMaterial:"acrylic"` + 透明背景；`contextIsolation:true`、`nodeIntegration:false`、`sandbox:false`、**`devTools:false`**、`webviewTag:true`；另有 `before-input-event` 拦 F12/Ctrl+Shift+I 作为第二层；`will-attach-webview` 剥离 guest 的 preload 并强制隔离。
2. **隐藏 agent 浏览器窗口**（`browser-host.cjs:156`）：`show:false`、`skipTaskbar`、`backgroundThrottling:false`（节流会让截图过期）、`partition: persist:meow-browser-agent`、`sandbox:true`，首次用浏览器工具时懒创建。

**已不存在**：悬浮岛窗口（`main.cjs:976-997` 主动从设置里清除 `floatingIsland` / `islandProviderId`）；magpie overlay 不是窗口（是服务商列表的设置覆盖层）；壁纸不是窗口（`wallpaper.cjs` 是自定义协议处理器）；`desktop/preview.html` 从不被 Electron 加载（只是 Vite dev server 下可访问的视觉预览桩，不进生产构建）。

窗口状态：`agent/window-state.json`，最小尺寸按主显示器自适应（`minWidth = max(1100, min(workArea.width, round(workArea.width*1600/2560)))`），resize/move 500ms 防抖；关闭行为遵循 `settings.closeAction`（`ask` / `tray` / `quit`）。渲染层 UI 状态另存 `agent/ui-state.json`（上限 32 页签、200 草稿、4,000,000 字符）。

### 7.3 服务进程生命周期

`bootServerOnce()`（`main.cjs:2417`）：`ensureDirs` → 刷新 OAuth token（best-effort）→ 默认工作区 → **先 `stopServer()`** → 解析 `serverScriptPath()`（现在是 `dist/plugin-host/main.js`，缺失则抛「Agent server is not built」）→ **先 `jobHost.start()` 再 fork**（agent 从 env 读 `MEOWCODE_JOB_HOST`，控制面必须已在监听）→ `buildServerEnv(settings)` → 并行：`rustSidecar.start(serverEnv, { cwd })` + `fork(plugin-host)`（cwd 用 `devRepoRoot() ?? process.resourcesPath`，因为打包后 `app.getAppPath()` 是 `app.asar` 文件路径不能当 cwd）→ Rust 从 stdout `ready`、插件宿主从 IPC `{type:"ready",url}` → 插件宿主的 URL 经 `setPeer()` 注入 Rust → `startEventStream()` + 刷新托盘会话。

- **端口**：`MEOWCODE_SERVER_PORT: "0"`，两个进程各拿一个系统分配端口；真实 URL 只从各自的 `ready` 得知；没有固定端口、没有端口文件。
- **重启**：`meow:save-settings` 走重路径（两个进程一起重启）；`meow:save-providers` / `meow:set-plugins-state` / `meow:save-hooks-settings` 走轻路径（`PUT /config/providers`、推禁用列表、推 hooks 配置，**不重启**，因为重启会杀掉运行中的回合与后台会话）；`meow:save-preferences` / `meow:save-provider-prefs` 只写盘。
- **崩溃处理**：Rust 就绪后意外退出按 1s / 2s / 4s 退避重启，三次用完放弃；strict 下请求直接 502。插件宿主只在「ready 之前以 code 0 退出」（通常是关停竞态）时重试一次；ready 之后崩溃不自动拉起，`serverUrl` 置 null、Rust 的 peer 被摘掉，插件能力退回本地兜底。
- **优雅停止**（`main.cjs:2520`）：先摘 peer、停 Rust（stdin `{"type":"shutdown"}`，3s 后 kill）→ 中止 SSE → **重置 `lastEventId = 0`**（新服务端序号从 0 重开）→ 插件宿主发 `{type:"shutdown"}` IPC（Windows 上 `child.kill()` 是 `TerminateProcess`，服务端无法 flush；IPC 路径让它中止回合、写 `turn_end`、关会话文件）→ 3s 后 `kill()` 兜底 → 再等 500ms。

### 7.4 环境变量注入（`buildServerEnv`，`main.cjs:1872-2004`）

约 45 个变量，可归为几类：

| 类 | 变量 |
| --- | --- |
| 基础设施 | `MEOWCODE_SERVER_PORT`（`"0"`）、`MEOWCODE_SESSIONS_DIR`、`MEOWCODE_WORKTREES_DIR`、`MEOWCODE_HOME_DIR`、`MEOWCODE_LOG_DIR`、`MEOWCODE_SERVER_TOKEN`、`ELECTRON_RUN_AS_NODE=1` |
| 模型 | `MEOWCODE_PROVIDERS`（**剔除 magpie**）、`MEOWCODE_MAGPIE_FILE`（文件路径而非内联——上百个模型塞 env 会撞 Windows 32767 字符上限）、`MEOWCODE_PROVIDER_PREFS`、`MEOWCODE_PROVIDER_ID`、`MEOWCODE_AUX_PROVIDER_ID`、`MEOWCODE_PROVIDER_FALLBACK` |
| 能力开关 | `MEOWCODE_MEMORY`、`MEOWCODE_SELF_LEARNING`、`MEOWCODE_BOT_CONTRIBUTOR`、`MEOWCODE_SPEECH_STYLE`、`MEOWCODE_WEB_SEARCH_PROVIDER`、`MEOWCODE_WEB_FETCH_PROVIDER`、`MEOWCODE_WEB_SEND_ORIGINAL_QUESTION`、`MEOWCODE_WEB_DEEPSEEK_API_KEY`、`MEOWCODE_AGENT_LIMITS`、`MEOWCODE_INCLUDE_AGENTS_MD`、`MEOWCODE_INCLUDE_CLAUDE_MD`、`MEOWCODE_REWIND*`、`MEOWCODE_SANDBOX`、`MEOWCODE_PLUGINS`（默认禁用 `computer-control`）、`MEOWCODE_HOOKS_RUN_MODE`、`MEOWCODE_CC_HOOKS_SCOPE` |
| 网络 | `MEOWCODE_PROXY_MODE`、`MEOWCODE_PROXY_URL`（`system` 模式启动时查注册表解析） |
| 宿主桥 | `MEOWCODE_BROWSER_HOST`/`_TOKEN`、`MEOWCODE_COMPUTER_HOST`/`_TOKEN`、`MEOWCODE_JOB_HOST`/`_TOKEN`（仅宿主控制器起来时注入） |
| 资源 | `MEOWCODE_MARKETPLACE_DIR`、`MEOWCODE_RIPGREP_PATH`（dev 为空，打包指向 `agent-server/ripgrep/rg.exe`）、`MEOWCODE_BUILTIN_PLUGINS_DIR` |
| MCP 凭据 | `MEOWCODE_GITHUB_TOKEN`、`MEOWCODE_GITEE_TOKEN`、`MEOWCODE_GITCODE_TOKEN`、`MEOWCODE_FIGMA_TOKEN`、`MEOWCODE_LARK_APP_ID`/`_SECRET` 等，从 `settings.mcpCredentials` 解密；平台 OAuth token 覆盖手动 PAT |

密钥静态存储用 Electron `safeStorage`（不可用时 base64 兜底并告警，`main.cjs:1082`）。

同一份 env 同时注入 Rust 服务端与插件宿主；Rust 的 `config.rs` 只读取令牌、端口、会话目录、
workspace、home，其余键原样忽略。

### 7.5 IPC 面

`preload.cjs` 暴露**单个扁平对象** `window.meow`（无命名空间），类型手写在 `desktop/src/global.d.ts`（22KB）。全仓约 **104 个唯一通道**（`main.cjs` 91 个 handle + 3 个 on，`terminals.cjs` 7 个，`community-submit.cjs` 3 个）。

渲染层 → 主进程（按组）：

| 组 | 代表通道 |
| --- | --- |
| Agent HTTP 代理 | `meow:request`（唯一出口，注入 token + origin 校验）、`meow:asset-base` |
| 设置（重） | `meow:get-settings`、`meow:save-settings`（**会重启 agent server**）、`meow:save-providers`、`meow:set-plugins-state`、`meow:save-hooks-settings`、`meow:open-hooks-file` |
| 偏好（轻） | `meow:get-preferences`、`meow:save-preferences`（白名单逐字段 patch，写盘后广播 `meow:preferences-changed`） |
| UI 状态 | `meow:get-ui-state`、`meow:save-ui-state` |
| 工作区 / 文件 | `meow:workspace-exists`、`meow:pick-workspace`、`meow:pick-attachment-folders`、`meow:open-path`、`meow:open-with*`（PowerShell 枚举 + 图标提取 + 磁盘缓存）、`meow:show-in-folder`、`meow:workspace-trash`、`meow:workspace-paste`、`meow:export-session` |
| 存储 / worktree / 统计 | `meow:storage-usage`、`meow:worktrees-list`、`meow:worktree-delete`、`meow:usage-stats` |
| 数据位置 | `meow:get-data-location`、`meow:pick-data-directory`、`meow:change-data-location`（复制后 `app.exit(0)` 重启） |
| SSH | `meow:ssh-command`、`meow:ssh-test`、`meow:pick-private-key` |
| 自绘标题栏 | `meow:window-minimize`、`meow:window-start-drag`/`-end-drag`、`meow:window-toggle-maximize`、`meow:window-close`、`meow:window-state`、`meow:set-window-title` |
| 托盘 / 关闭 | `meow:tray-sessions`、`meow:tray-ready`、`meow:close-decision` |
| 终端（node-pty） | `meow:term-{create,write,resize,kill,attach,read,list}`（`term-read` 支持 256KB 环形缓冲增量读） |
| OAuth | `meow:github-{auth-status,device-start,device-poll,disconnect}`（device flow，`deviceCode` 只留主进程内存）、`meow:oauth-{status,save-app,verify-app,connect-start,connect-poll,connect-cancel,disconnect}`（Gitee/GitCode，回环 `127.0.0.1:53682`） |
| MCP 手动凭据 | `meow:set-mcp-credentials`（在线校验后加密并热更新）、`meow:clear-mcp-token` |
| 社区市场 | `meow:community-{user,submit,delete}`（fork → 分支 → 上传 → PR） |
| 模型目录 | `meow:model-profiles`、`meow:models-dev` |
| 定时任务 | `meow:automations-{list,save,delete,toggle,run-now,open-session}` |
| 外观 | `meow:list-custom-fonts`、`meow:import-font`、`meow:import-wallpapers`、`meow:save-wallpaper-thumbnail`、`meow:startup-wallpaper`（**sendSync**，首帧背景） |
| 应用信息 / 更新 | `meow:get-app-info`、`meow:store-managed`（sendSync，MSIX 判定）、`meow:check-update`、`meow:download-update`、`meow:open-installer` |

主进程 → 渲染层（推送）：`meow:event`（SSE 事件，单条或 `{batch:[...]}`）、`meow:window-state`、`meow:close-request`、`meow:tray-switch-session`、`meow:tray-new-session`、`meow:open-settings`、`meow:term-data` / `meow:term-exit`、`meow:job-ensure-tab`、`meow:model-profiles`、`meow:models-dev`、`meow:announcement`、`meow:sponsors`、`meow:preferences-changed`、`meow:automations-changed`、`meow:update-progress`、`meow:notification-reply-failed`、`meow:community-progress`。

Webview guest 约束：拒绝一切新窗口（http/https 转 `shell.openExternal`），`will-navigate` 只放行 http/https（`main.cjs:5084`）。

### 7.6 主进程辅助模块

| 模块 | 要点 |
| --- | --- |
| `browser-host.cjs`（795 行） | agent `browser_*` 工具的回环 HTTP + token 控制面；9 个操作（navigate / preview / snapshot / click / type / screenshot / back / reload / shrink_image）；`preview` 把模型给的 HTML 写进每次启动清空的临时 scratch 根，绝不碰用户仓库 |
| `computer-host.cjs`（682 行） | `computer_*` 工具的控制面；截图走 `desktopCapturer`（物理分辨率、缩到 1280 宽）；输入/窗口/剪贴板走**常驻 PowerShell 助手**（SendInput、`PER_MONITOR_AWARE_V2`、物理像素坐标；打字用「剪贴板 + Ctrl+V」绕开合成 Unicode/输入法问题） |
| `terminals.cjs`（445 行） | node-pty 会话管理；shell 候选阶梯 pwsh 7 → PowerShell 5.1 → ComSpec → cmd；两种模式（交互 shell / 一次性 job 终端，PowerShell 用 `-EncodedCommand` base64 UTF-16LE）；256KB 环形缓冲 + 退出后保留 5 分钟；机器人贡献者模式注入 `GIT_CONFIG_* core.hooksPath` |
| `job-host.cjs`（187 行） | 把终端管理器的安全子集暴露给 agent server（`/job/{start,read,wait,attach,input,resize,kill,list}`）；渲染层与 agent 共享同一 PTY |
| `scheduler.cjs`（755 行） | 定时任务引擎**放在主进程**（服务端每次保存设置都重启会重置计时器）；cron-parser，30s tick，错过记 missed **从不补跑**，`openSession` 与 `deliver` 分两步以便投递失败时对同一 sessionId 重试 |
| `persist.cjs` | 原子 JSON：写 tmp + fsync + rename（Windows EPERM/EACCES/EBUSY 重试 5 次）；读时坏文件隔离为 `.corrupt-<ISO>.json` 再回落 `.bak` |
| `data-location.cjs` | 可重定位数据目录；指针文件放在 userData **之外**（`%APPDATA%/MeowCode-location.json`）；迁移条目含 `Local State`（safeStorage DPAPI 密钥必须跟着 `settings.json` 密文一起搬，否则解不开） |
| `notifications.cjs` | 纯逻辑（不依赖 Electron，便于单测）：摘要、3s 去重、Windows toast 内联回复 XML、审批/提问/回合文案、激活参数解析 |
| `tray-sessions.cjs` | 托盘「最近对话」纯函数：最近 3 条 + 更多 20 条，标签截断并把 `&` 转 `&&`（Windows 助记符） |
| `notice.cjs` / `sponsors.cjs` | 公告与赞助者控制器；数据源在 NexBox 数据仓（Gitee 域名，国内可达）；先给磁盘缓存再后台拉取，每 3h 刷新；**拉取失败不扰动启动**；赞助者只展示昵称不展示金额 |
| `github-oauth.cjs` | GitHub device flow（公开 Client ID，无需 secret）；错误码映射中文文案；token 加密存设置并注入 `MEOWCODE_GITHUB_TOKEN`，提前 5 分钟刷新 |
| `oauth-platforms.cjs` | Gitee / GitCode 授权码流；内置官方 Client ID **与 Client Secret**（这两家 token 端点强制要求 secret 且无 PKCE），用户可在设置页或 env 覆盖 |
| `models-dev.cjs` | `models.dev/api.json` 提取：同一模型在多家转售商重复出现且数值冲突，用**多数投票**收敛（离群值几乎总是偏大） |
| `update-check.cjs` / `update-download.cjs` | 更新检查走 **GitCode Releases**（国内可达）；只读 token 从 env 或本地文件解析、绝不硬编码；按平台优先扩展名选安装包，流式下载带字节进度 |
| `wallpaper.cjs` | `meow-media://wallpaper/<file>` 协议（支持 Range，让 `<video>` 能起播与 seek）；之所以不用 `file://` 是因为 Chromium 文件同源策略挡住应用数据目录直链，且视频几十上百 MB 不可能 base64 |
| `window-drag.cjs` | 自绘标题栏拖动的位置数学；唯一硬约束：**拖动绝不改窗口尺寸**（只调 `setPosition` 会让 Electron 每帧读-改-写当前尺寸，125%/150% DPI 下每帧 +1px，两秒后肉眼可见变胖） |
| `event-batcher.cjs` | SSE→IPC 微批（见 §2.2） |
| `perf-monitor.cjs` | 10s 采样（`percentCPUUsage` 是「自上次调用以来的均值」，采样间隔本身就是窗口）、60s 落盘、环形 360 条、CPU>30% 告警；**故意不用 `writeJsonAtomic`**（fsync 会让采样器自己制造 IO 尖峰）；每次采样 try/catch |
| `mcp-token-checks.cjs` | 手动 MCP 凭据在线校验；成组凭据（飞书 App ID + Secret）必须一起提交 |
| `magpie-overlay.cjs` | magpie 插件只能写一个文件（`agent/magpie.json`），MeowCode 把它当**启动时合并进服务商列表、写回时剥离**的覆盖层，不触碰用户自己的服务商与加密密钥；只允许回环 URL |
| `community-submit.cjs` | 社区市场提交/删除（GitCode API v5）；单文件 1MB 上限、路径片段正则校验、429 按 `Retry-After` 退避 |
| `main-i18n.cjs` | 主进程原生 UI 文案（托盘 + 文件对话框），11 语，回落 `zh-CN` |
| `brand-packaged.cjs` | electron-builder `beforePack`（`pnpm deploy --prod` 产出薄插件宿主载荷 + `cargo build --release` 产出 Rust 服务端与声音助手）与 `afterPack`（重写 `MeowCode.exe` 版本资源 + 跑发布冒烟） |

### 7.7 渲染层

- **入口** `main.tsx`（24 行）：先按 `window.meow.acrylic` 设 `data-backdrop`，再 `setupI18n()`（必须早于首帧，否则非中文用户会先看到一屏中文），再 `createRoot().render(<App/>)`。
- **`App.tsx` 6,465 行、单个默认导出组件**，无内部子组件拆分；28 个 `useState`、16 个 `useRef`、42 个 `useEffect`。视图路由是本地联合类型 `CoreView = chat|settings|plugins|architecture|git|automation` 与 `View = CoreView | \`plugin:${string}\``。
- **状态管理：纯 React hooks + 3 个 context，没有 zustand/redux/jotai/mobx**。三个 context 是 `ThemeProvider`、`PluginRuntimeProvider`（插件槽位用 `useSyncExternalStore` 订阅 `PluginSlotRegistry`）；另有少量模块级 external store（壁纸视频）。
- **`api.ts`（3,170 行）**：唯一传输是 `window.meow.request`；`api()` 是导出函数而非对象；`ApiError` 带 `code` 与 `status`（Git 面板按 `code` 分支「不是仓库 / 无上游 / 需要凭据」）。
- **事件消费**：`handleEvent`（`App.tsx:2689`）先把 `event.agentId` 分流到子 Agent 处理器；对任何非 delta 事件先 `flushPendingDeltasNow()`，保证 `message_complete`/`tool_started`/`turn_complete` 看到最新文本。渲染层自己还有一层 delta 缓冲（主进程 16ms 批之上）。
- **时间线模型**：
  - `timeline.ts` 从持久化会话重建（归档里工具调用只有 `assistant.tool_calls` 没有输出，重建为 `replayed` 行；重新插入压缩分隔线、检查点分隔线、「已编辑 N 个文件」卡片、回合耗时条）。
  - `timeline-events.ts` 是就地 reducer：`thinking_delta`/`assistant_delta` 追加到最后一个流式项或新建；`tool_started` 先收尾流式助手再推工具行；`tool_output` 按 `callId` 挂输出/截断/溢写/图片/视频；`tool_finished` 设 `ok`。未知类型是 no-op。导出 `applyTimelineEvent`（拷贝一次）与 `applyTimelineEvents`（拷贝一次、应用多条，用于批 delta）。
- **流式 Markdown**（`streaming-markdown.ts`）：把文本切成 `stable` 前缀与增长的 `tail`，每帧只重解析 tail（避免每个 delta 都跑全量 `marked` + DOMPurify + hljs）。边界取保守位置（已闭合围栏的收尾行，或围栏外空行且下一非空行是「安全顶层块」），列表与引用绝不被临时切开。
- **文档级 Markdown**（`markdown-document.ts`）：独立于聊天渲染器，markdown-it + 16 个插件 + KaTeX + DOMPurify；**额外禁止 `style`/`link`/`meta`/`base`**（文档 CSS 不得重塑整个应用）。
- **用量计量**（`usage-meter.ts`）：同一 `roundId` 会被流多次上报，所以样本**替换而非累加**；缺失字段表示「未上报」而非 0。
- **跨包引用只剩槽位目录**：`desktop/src/plugins/slot-registry.ts` 引 `src/plugin-host/support/ui-slots`；其余内核定义在 Rust，渲染层使用本地展示副本（`lib/reasoning-catalog`、`agentProfiles` / `agentRoles` 等），靠契约测试防漂移。

### 7.8 组件分区

| 目录 | 内容 |
| --- | --- |
| `architecture/` | 可编辑架构图页面 + `HarnessEditor` 画布编辑器（节点/边），壁纸玻璃感知 |
| `automation/` | 定时任务 UI：导航、编辑弹窗、运行历史 vs 决策日志、DatePicker（周一起始）、TimeSelect（两个 `CustomSelect` 代替原生 `<input type=time>`） |
| `git/` | 源码管理：导航、diff 视图、历史分页、提交框（Ctrl/Cmd+Enter，AI 生成文案需确认）、分支对话框、确认对话框 |
| `marketplace/` | 插件/技能/MCP 市场（20 文件）：卡片、详情弹窗、插件详情页、我的、MCP 行（连接徽标）、本地 MCP 合成、各类连接对话框 |
| `onboarding/` | 首次启动流程 |
| `panel/` | 右侧检查器页签（27 文件）：主页、内嵌浏览器（`<webview>`）、工作区、文件预览、审阅、侧聊、计划、终端（xterm，保持挂载用 `display:none` 保活）、子 Agent、插件 iframe 页签、轨迹视图、Ctrl+P 快速打开 |
| `settings/` | 21 个核心分区 + 插件贡献分区（见 §7.9） |
| `stage/` | 单一 `Stage → 图标` 映射（等待人/工作中/机器/空闲/已结束），存在原因：`TaskToolRow` 与 `SubagentsTab` 曾重复实现同一套分支 |
| `toolviews/` | 语义化工具展开体（见下） |
| `ui/` | 设计系统原子：Button、CustomSelect、Dialog（原生 `<dialog>`，`aria-labelledby` 是**必填联合类型**，让 tsc 抓出没接线的弹窗）、Markdown、ProviderIcon、GlobalTooltip、ShotGallery（原生 `<dialog>` 灯箱）、InlineVideo/VideoPlayer（自绘控件 + 服务端 Range）、StatusLogoParticles（斐波那契球 ↔ 猫头点云形变）、`usePopover`、`usePresence` |

**toolviews**：注册表把 **29 个工具名**映射到专属展开体，回退到 `GenericActionView`（MCP/插件/未知工具）。辅助模块：`parse.ts`（解析服务端固定输出格式，解析失败必须回落纯文本、绝不丢内容）、`diff.ts`（聊天级 diff：去公共前后缀、中间 LCS、超限降级为整块增删；行号跟随原文以便与 `read_file` 对齐）、`parts.tsx`（大块只显示前缀并指向右栏）、`paths.ts`（盘符/POSIX 根/UNC 判绝对路径）、`summary.ts`（一行摘要）。`RESULT_ONLY` 列表决定哪些行只有拿到结果才值得展开。

**settings**：21 个核心分区（`general`、`appearance`、`shortcuts`、`projects`、`storage`、`connections`、`usage`、`agents` | `models`、`webSearch`、`memory`、`learning`(β)、`archive`、`worktree`、`rewind`、`rules`、`approvals`、`hooks`、`sandbox`(β)、`dataImport` | `about`）。导航渲染进 AppShell 的会话列表槽位；标签只存 key（模块顶层调 `t()` 会在导入时求值、语言切换不刷新）；方向键只移动焦点不切分区（22 个分区切换会重绘整个 body）；插件分区来自 `usePluginSlot("settings.sections")`。

### 7.9 i18n

- **11 语**：`zh-CN, zh-TW, en, ja, ko, ru, de, fr, es, pt, hi`（`languages.ts:10`），语言名 `nativeName` 刻意不翻译。
- **命名空间**：声明 12 个、实际每语 11 个 JSON——**`errors` 命名空间声明了但没有任何资源文件**，回落 `common`。
- **加载**：全静态 eager（`import.meta.glob(..., {eager:true})`）；理由是 11 语 JSON 打包后只有几十 KB，不值得异步。
- **回落**：`fallbackLng: ["zh-CN"]`，明确注释「漏翻要显示中文，别用英文兜底——那会把没翻伪装成翻好了」。
- **首帧语言**：`localStorage` 镜像 `meow:language`（异步设置必然先渲染中文），与 `desktop/index.html` 内联防闪脚本的解析规则重复实现一遍。
- **HMR**：locale 文件变更时整页 `location.reload()`（字符串只在启动时注入 i18next，普通 HMR 会留下旧文案）。
- `scripts/i18n-scan.mjs` 扫描渲染层硬编码中文（排除注释——本项目注释全中文；`// i18n-allow` 豁免）。

### 7.10 主题与壁纸

- **两个正交维度**：明暗（`data-theme`）+ 调色板（`data-palette`，6 个值）。`applyTheme` 在一次调用里同时写两者（分两步写会渲染出「目标亮度 + 旧调色板」的中间帧）。
- `classic` 调色板刻意在 `palettes.css` 里不写任何全局规则，完全穿透到 `tokens.css`，保证与调色板功能之前的版本像素一致。
- 调色板只允许覆盖叶子令牌；派生令牌（`--card`、`--accent-soft`…）是 `color-mix(... var(--bg))` 表达式，不允许重复定义；语义色与品牌色保持中性。
- **玻璃**：Win11（build ≥ 22000）启用 `backgroundMaterial:"acrylic"` + 透明背景，经 `--meow-backdrop=acrylic` 告诉渲染层，渲染层在首帧前设 `data-backdrop`。
- **壁纸**：`AppBackground.tsx` 渲染 `position:fixed; z-index:-1` 层，把面板不透明度/亮度/模糊写成 `:root` 上的 CSS 变量（拖滑杆无需重渲染）；面板通过 `:root[data-wallpaper="true"]` 规则用 `color-mix(--bg, transparent)` 变半透明；轮播只在同类型内循环（图片跟图片、视频跟视频），700ms 交叉淡入，位置不写回设置以免每次轮播写盘。
- **视频壁纸副本同步**（`wallpaper-video.ts`）：消息流里放一份 `fixed` 全屏**副本**，因为流根部的毛玻璃遮罩只能采样自身子树像素；两个独立播放的 `<video>` 会漂移（侧聊/子 Agent 里后挂载的副本从 0s 开始）。模块登记主元素并让副本跟随 `currentTime`/loop/pause/rate，容差 1/30 秒（一次 seek 比一帧误差更贵），轮询 1s（暂停时 `requestVideoFrameCallback` 不触发）。

### 7.11 渲染层插件系统

- **槽位目录是单一真值**：`src/plugins/ui-slots.ts` 是无 React/Node 依赖的纯数据模块，渲染层与 agent 侧创作工具都直接 import，两处不可能漂移。
- **44 个槽位**，种类 `list | keyed | single | wrap | page | tab`，分组 `navigation | shell | chat | composer | inspector | settings | files`，风险标注 `none | shadows-built-in | wraps-built-in`。`wrap` 是包裹内置子树（返回 `children` 即保留 UI，丢弃即替换整个窗口）；`single` 是替换内置元素；`list` 是叠加。
- **注册表**（`slot-registry.ts`）：未知槽位名直接抛带指引的错误（而不是静默注册一个永不渲染的槽位）；`keyed` 槽位缺 `entry.key` 抛错；同 `pluginId + entry.id` 替换旧贡献（防热重载残留重复 UI）；`order` 平局用注册序号 `seq` 兜底；快照 memo 化以保证 `useSyncExternalStore` 引用稳定。
- **每贡献一个错误边界**：抛错时上报 `/plugin-ui-error` 并从注册表移除该条目，不影响其他插件；`single` 回落内置 UI、`wrap` 回落 children、`list` 回落 `null`。
- **客户端加载不是沙箱**：`client-loader.ts` 用 `new Function` + 遮蔽 18 个全局（`window/document/fetch/require/process/Function`…）做语法预检与防误用，文件自己写明「**防误用边界，不是安全沙箱**」。真正的隔离是插件面板走 **iframe**（`PluginFrameTab.tsx`）——渲染层是预构建 bundle，不能 import 运行时下载的 JSX/TS，且把第三方代码放进渲染层与 `devTools:false` 的姿态冲突。
- **能力门禁**：`slots/pages/tabs.register` → `ui`；`actions.sendPrompt|stopTurn|insertComposerText` → `prompt`；`rpc.call` → `rpc`；`storage.*` → `storage`；`timers.*` → `ui`。
- **同意与重载**：同意记录只有在未拒绝、版本一致、声明的权限全部覆盖时才有效；同意写 `savePreferences` 而非 `saveSettings`（后者会重启服务端杀掉回合）；内置与 AI 自建插件自动批准；`rev` 指纹（`entry:mtimeMs:ctimeMs:size:version:permissions`）变化时销毁重装；`plugins_changed` 事件触发刷新；`localStorage["meowcode.safeUiPlugins"] === "1"` 卸载全部 UI 插件。

---

## 8. 插件、MCP、技能与市场

> 插件执行仍留在 Node：`src/plugins` 现在由薄插件宿主（`src/plugin-host/main.ts`）加载，
> 不再是完整 Node 服务端的一部分。Rust 负责 `/plugins` 注册表、`/plugin-ui/*` 静态资源与
> 落盘类运行态路由；需要插件内存态时由 Rust 回环转发给宿主。市场的 HTTP 路由与安装落盘在
> Rust（`meow-marketplace`、`routes_marketplace*`），插件宿主保留 `src/server/marketplace.ts`
> 供 `/marketplace/mine` 与 backfill 使用。

### 8.1 插件宿主（`src/plugins`）

**插件是什么**：插件根目录下**一层深**的单个文件或目录。清单 `plugin.json` 与入口同级，校验包括 `apiVersion === 2`、`id` 必须等于目录名、`main` 不得越出插件目录、`client` 必须在 `ui/` 下且存在（并需要 `ui` 权限）。无清单的插件获得「全权限」的 legacy 清单。

**加载机制：jiti、进程内、不隔离**（`loader.ts:234`，`fsCache:false`、`moduleCache:false`）。没有子进程、没有 vm/worker。入口解析顺序：`plugin.json` 的 `main` → `index.{ts,mts,js,mjs,cjs}` → `package.json` 的 `main`。

**磁盘位置与优先级**：

| 来源 | 路径 | 优先级 |
| --- | --- | --- |
| project | `<workspace>/.meowcode/plugins` | 3（最高） |
| user | `~/.meowcode/plugins` | 2 |
| builtin | `src/plugins/builtin`（可用 `MEOWCODE_BUILTIN_PLUGINS_DIR` 覆盖） | 1 |
| 市场安装 | `~/.meowcode/plugins/<id>.ts`（单文件） | — |
| AI 自建 | `~/.meowcode/plugins/<id>/{index.ts,plugin.json,ui/client.js,ui/index.html}`（目录） | — |

被遮蔽的插件仍以 `enabled:false, error:"shadowed by …"` 返回，不静默消失。

**插件能贡献什么**：

| 贡献 | API | 权限 |
| --- | --- | --- |
| 工具 | `api.registerTool` → `registerDynamicTool` | `tools` |
| 钩子 | `api.on`（23 个事件） | `hooks` |
| 斜杠命令 | `api.registerCommand`（重名先到先得） | `commands` |
| RPC 方法 | `api.registerRpc` → `POST /plugins/<id>/rpc` | `rpc` |
| KV 存储 | `api.storage.get/set/delete` → `~/.meowcode/plugin-data/<id>.json` | `storage` |
| UI 客户端脚本 | `plugin.json` 的 `client` | `ui`（+ ctx 用到的 `rpc`/`storage`/`prompt`） |
| UI 面板 | `<dir>/ui/index.html` | `ui` |
| 宿主能力 | `api.host`（创建技能/插件） | — |

**插件不能贡献**：Agent 角色（来自 `agent-definition.ts` 与 `.meowcode/harness*.json`）、MCP 服务器（只经 `mcp.json` 与市场 bundle）。

**钩子系统**：23 个事件（v1 八个：tool_call / tool_result / prompt_submit / permission_request / turn_start / turn_stop / turn_end / session_start；v2 十五个：session_end / session_info_changed / model_switch / subagent_start / subagent_stop / compaction_start / compaction_end / interrupt / tool_execution_start / tool_execution_end / assistant_message_start / assistant_message_end / context_inject / before_provider_request）。`runHook`（`hooks.ts:53`）在无处理器时快速返回；阻断短路；`permission_request` 阻断 → `{permission:"deny"}`；权限折叠 **ask > allow**；transform 链可就地改写 `tool_call`/`tool_result`/`prompt_submit`/`before_provider_request` 的 event；`context_inject` 的 note 累积。默认超时 5s（`MEOWCODE_HOOK_TIMEOUT_MS` 可覆盖），timer `unref()`。

**生命周期**：发现加载 → `registry.addPlugin` → `importPluginFactory` → `factory(api)`（factory 抛错则 `rollbackPlugin` 移除该插件的全部工具/钩子/命令/RPC）→ 启用/禁用热更新（`POST /plugins/disabled`，只改禁用列表 + 重载，**不重启 server**）→ `POST /plugins/reload`（`unregisterAll` + 重载 + 按需重启 MCP）→ 文件 watcher 自动热重载（两个插件根递归、350ms 防抖、800ms 内忽略显式重载的回声、VITEST 下禁用）→ 市场变更后 `reloadAfterMarketChange()` → `dispose()`。

### 8.2 内置插件

**`claude-code-hooks`**：把 Claude Code 的钩子配置桥接到 MeowCode 钩子。

- 事件映射：`PreToolUse→tool_call`、`PostToolUse→tool_result`、`PermissionRequest→permission_request`、`UserPromptSubmit→prompt_submit`、`Stop`/`SubagentStop→turn_stop`、`SessionStart→session_start`、`SessionEnd→session_end`、`SubagentStart→subagent_start`、`PreCompact→compaction_start`、`PostCompact→compaction_end`。
- 工具名别名双向映射（`run_command↔Bash`、`read_file↔Read`、`write_file↔Write`、`edit_file↔Edit`、`multi_edit↔MultiEdit`、`glob↔Glob`、`grep↔Grep`、`list_dir↔LS`、`task↔Task|Agent`、`update_plan↔TodoWrite`），入参键 `file_path↔path`、`old_string↔oldString` 等双向映射。
- 权限模式翻译：`full→bypassPermissions`、`auto→acceptEdits`、`read-only→plan`、plan 会话模式→`plan`、默认→`default`。
- 三层配置：`<home>/.claude/settings.json`（user）、`<workspace>/.claude/settings.json`（project）、`<workspace>/.claude/settings.local.json`（local）；**所有匹配的组都会跑**，matcher 是工具名正则（空/`*`/缺省 = 全部，非法正则跳过）。
- `MEOWCODE_CC_HOOKS_SCOPE` 默认 `{user:true, workspace:false}`，工作区层必须显式 `true`；`MEOWCODE_HOOKS_RUN_MODE` 精确等于 `ask` 才是询问模式，否则 `auto`；两者都可在运行中经 `POST /config/hooks` 热更新。
- 执行：`spawn(command, {shell:true})`，payload 写 stdin，默认 60s（exit 124 视为非阻断）；**exit 2 = 立即阻断**，其它非零非阻断；解析 stdout JSON 的 `hookSpecificOutput`/`additionalContext`/`permissionDecision`/`updatedInput`；命令串行执行，`deny` 短路。**`PreToolUse` 的 `allow` 被刻意忽略**以保持门禁单调性。

**`computer-control`**（默认禁用）：插件 → HTTP + token → `computer-host.cjs`。**启用插件即授权机器控制，没有逐次审批**；无桌面桥时**不注册任何工具**。它**确实移动真实鼠标**（SendInput；UIPI 下管理员窗口会忽略非提权输入）。只接受 `127.0.0.1`/`localhost` 主机；坐标按最近一次截图的像素空间映射到物理坐标，未截图过则返回 `NEED_SHOT`。10 个工具：`computer_screenshot`（返回 JPEG base64）、`computer_click`、`computer_type`（剪贴板 + Ctrl+V）、`computer_key`、`computer_scroll`（1–30）、`computer_drag`、`computer_window_list`、`computer_window_activate`、`computer_clipboard`（读截断 8000 字符）、`computer_wait`（100–10000ms）。

**`extension-authoring`**：需要 `api.host`（缺失则什么都不注册）；`context_inject` 在用户文本匹配 `/插件|plugin/i` 时注入提示；三个工具 `plugin_authoring_guide`（章节 all/backend/client/slots/pages/examples，槽位章节由 `PLUGIN_UI_SLOTS` 自动生成，文件里明确写「不要读仓库源码推断 API」）、`create_skill`、`create_plugin`（**需审批**）。宿主实现 `src/server/extensions.ts` 有 id/version/名称/描述/正文/代码/面板 HTML 全部长度上限；`createPlugin` 要求代码含 `export default`、按代码内容推断权限、客户端代码过 `new Function` 语法预检、拒绝内置插件 id、5 个文件全量备份与失败回滚、写 `manual-plugin-<id>.json` + `ai-plugin-<id>.json`。

### 8.3 MCP 客户端（`src/plugins/mcp.ts`）

**只有两种传输**：`StdioClientTransport` 与 `StreamableHTTPClientTransport`。**没有 SSE 传输。**

**配置**：先读 `~/.meowcode/mcp.json`，再读 `<workspace>/.meowcode/mcp.json`，**项目按服务器名覆盖用户**。`${VAR}` 从 `process.env` 展开，缺失→空串；`unresolvedEnvVars` 扫描 command/args/url/headers/env，任一缺失即标记 `unconfigured` 且**不尝试连接**。配置项：`auth`（OAuth）、`trust`（默认 **true = 不审批**；`false` = 逐次审批）、`timeoutMs`（默认 60s）、`enabled`。

**工具如何呈现给模型**：

- 命名 `mcp__<server>__<tool>`；已注册名跳过。
- `readOnly` 来自 `tool.annotations.readOnlyHint`，驱动 `parallelSafe`；`requiresApproval` 来自 `trust === false`。
- Schema 预算：描述 ≤240 字符、属性描述 ≤120 字符、深度 ≤3、丢弃 `$schema/$id/$comment/examples/example/deprecated`。
- 内容映射：text 拼接；image/audio → 工具图片附件 + 尺寸说明；resource 内联或 `[resource: uri]`；`resource_link` → `[resource link: uri (name)]`。
- **注册顺序按名称排序**（MCP 服务器并发连接、注册顺序不确定，排序才能保证缓存稳定）。
- **默认延迟暴露**：只有常驻的三个创作工具 + 钉住的工具会发 schema，其余进 `deferredDynamicTools`。
- **Resources**：仅当 `capabilities.resources` 存在时注册 `mcp__<server>__list_resources` / `mcp__<server>__read_resource`；超过 64KB 的文本或二进制溢写到 `.meowcode/tool-output/`。

**生命周期**：所有生命周期操作经 `McpManager.lifecycle` 串行化——文件注释记录了它修掉的历史 bug（并发 `start` + `restart` → 重复服务器进程、`ready: 0 tools`）。`restart(servers)` 是 diff 式的：只拆掉被移除/禁用/配置变/指纹变的，重连新的、变的和此前失败的。`expansionFingerprint` 对**展开后**的 env/headers 取哈希，所以轮换 token 即使 `mcp.json` 没变也能被检出。`handleClose` 指数退避 `[1s,4s,16s]`，最多 3 次后 `failed`；401 → `needs_auth` 而非 `failed`。

**OAuth**（`mcp-oauth.ts`）：授权码 + PKCE、公开客户端、回环回调。客户端身份优先级 CIMD（SEP-991）→ DCR → 预注册 `clientId`；CIMD 候选依次为 meowcode.cn、jsDelivr、raw.githubusercontent，兜底 `opencode.ai/oauth/opencode/client.json`；AS 支持 DCR 时跳过 CIMD。状态存 `~/.meowcode/mcp-oauth/<server>.json`（非 Windows `chmod 0600`），`issuer` 不匹配即丢弃。Windows 上开浏览器用 `rundll32 url.dll,FileProtocolHandler <url>`（`cmd /c start` 遇 `&` 会坏、`explorer.exe` 会打开资源管理器）。**连接时绝不自动开浏览器**（带 `authProvider` 会让 SDK 开浏览器并挂住），401 抛 `McpAuthRequiredError`；交互式授权只经 `McpManager.authorize(name, {force})`（`POST /plugins/mcp/authorize` 同步最长 5 分钟）与 `revoke`（`POST /plugins/mcp/revoke`）。

### 8.4 技能（Skills）

`SKILL.md` = 目录 + 扁平 frontmatter（`frontmatter.ts` 只支持单行 `key: value`，不支持嵌套/多行）+ Markdown 正文。加载器实际消费的字段只有 `description`（**必需**，缺失则跳过）、`name`（回落目录名）、`always`（常驻）、`status: retired`（学习产物跳过）。shipped 技能里的其它键（如 `keywords`）加载器不读。

**发现顺序（先到先得）**：项目手写 → 项目学习产物 → 用户手写 → 用户学习产物 → 内置（`MEOWCODE_MARKETPLACE_DIR/builtin-skills`）。排序固定 locale `"en"` 以保证缓存稳定。

**索引注入 vs 全文按需**：预算 `MAX_SKILL_INDEX_CHARS = 3_000`、`MAX_ALWAYS_BODY_CHARS = 4_000`。索引头是「Available skills (use read_file on the SKILL.md path for details)」，每行 `- <name>: <description> (read <path> for details)`——**模型自己 `read_file` 读全文**；`always` 技能既保留索引行又内联全文；超预算追加「N more skills omitted」。索引作为 `skills index (<n>)` 段落并入指令文本。

### 8.5 市场

| 通道 | 来源 | 类型 | 实现 |
| --- | --- | --- | --- |
| 官方 | `resources/marketplace/`（打包后 `process.resourcesPath/marketplace`），经 `MEOWCODE_MARKETPLACE_DIR` 注入；**未设置 = 市场功能为空** | 技能 / 插件 / MCP | `marketplace.ts` |
| 社区 | GitCode 仓库 `MuLiuSaMa/MeowCode-Plugins` | 技能 / 插件 / MCP | `marketplace-community.ts` |
| 第三方 | ClawHub（`clawhub.ai`）+ SkillHub（`api.skillhub.cn`） | **仅技能** | `marketplace-thirdparty.ts` |

**目录格式**：`index.json` = `{version:1, generatedAt, items:[{id, type, name, description, category, source, tags, version, entry, entryKind, icon?, usage?, requiresEnv?}]}`。bundle 内容：168 个技能目录、8 个单文件插件、10 个 MCP JSON、275 个图标、`builtin-skills/extension-authoring/`。分类为 `开发工具 / 界面设计 / 内容创作 / 效率提升 / 数据分析`。

`scripts/build-marketplace.ts`（1574 行）幂等重建 `skills/`、`mcp/`、`index.json`，**`plugins/` 手工维护、脚本从不触碰**；去重优先级 Trae(skills) > Trae(builtin) > Trae(plugins embedded) > ZCode > dsh > codex。

**安装 / 卸载 / 更新**：

- 安装目标固定：技能 → `~/.meowcode/skills/<id>`；插件 → `~/.meowcode/plugins/<id>.ts`；MCP → 合并进 `~/.meowcode/mcp.json`。
- 标记：`~/.meowcode/.marketplace/<type>-<id>.json`（市场）与 `manual-<type>-<id>.json`（手动/AI 自建）。卸载要求至少存在其一，否则 `not_managed`。`markerIds` 用大小写敏感的文件名比较绕开 Windows 大小写不敏感。
- **没有 update 端点**。社区条目通过比较标记里的 `version` 与远端版本得出 `updateAvailable`；更新 = 重装（覆盖并重写标记）。第三方标记不带版本。
- 重载耦合：插件安装 await 重载；MCP 安装 fire-and-forget 重载；技能无需重载（每回合重扫）。

**社区源细节**：GitCode 树枚举 + 内容寻址 blob 直链；单文件 2MiB、15s 超时、并发 12、缓存 10 分钟、重试 3 次；三级缓存**网络失败用过期缓存兜底**；列表跳过与官方同 id 的条目。

**第三方源细节**：id 前缀 `clawhub-` / `skillhub-`（Windows 文件名不能含冒号）；总量 20MiB / 200 文件 / 单文件 2MiB；安装先下到 `os.tmpdir()` 并做 sha256 校验，再 `rename`（EXDEV 时回落 `cp`）；列表返回 `sources: Record<source, "ok"|"failed">`——**单源失败不拖垮列表**。

**社区提交在主进程**（`desktop/community-submit.cjs`），不经 agent server：fork → 分支 `item/<type>-<id>-<ts>` → 上传文件 → 对 `MuLiuSaMa/MeowCode-Plugins` 开 PR；失败删临时分支；删除走 `delete/<id>-<ts>` 分支开 PR，仅作者或仓库主可删。

---

## 9. Git 与 worktree

> `src/git/` 与 `src/server/worktree.ts` 已随 Node 源删除；Git 服务在
> `meowcode-rs/meow-git`，路由在 `meow-server/src/routes_git*.rs`，worktree 管理也在
> `meow-git::worktree`。以下 9.1 / 9.3 是迁移前实现记录，9.2 / 9.4 的工具与渲染层行为仍适用。

### 9.1 `src/git/git.ts`（1,328 行）

**只用 `spawn(git, [args])`，永不经过 shell**；统一 `--` 分隔；一次 `status --porcelain=v2 -z --branch`；`core.quotepath=false`；`GIT_TERMINAL_PROMPT=0`；写操作经 `withLock` 串行，读不加锁。环境固定 `GIT_PAGER=cat`、`GIT_EDITOR=true`、`GIT_MERGE_AUTOEDIT=no`、`GIT_OPTIONAL_LOCKS=0`。

上限：`MAX_PATCH_BYTES = 512KB`、`MAX_UNTRACKED_BYTES = 512KB`、`MAX_UNTRACKED_LINES = 3,000`、`MAX_STDOUT_BYTES = 4MB`、`MAX_STDERR_BYTES = 64KB`、`MAX_STATUS_ENTRIES = 1,000`；超时读 15s / 写 30s / 提交 120s / 远程 60s。

导出操作与 HTTP 路由、Agent `git` 动作一一对应（`getStatus`/`getDiff`/`listBranches`/`listLog`/`showCommit`/`stage`/`unstage`/`stageAll`/`unstageAll`/`discard`/`commit`/`createBranch`/`switchBranch`/`pull`/`push`/`resolveConflict`/`collectCommitContext`）。非仓库工作区返回 200 + `isRepo:false`。

**diff 生成**（`getDiff`）：commit 域用 `git show --format= --no-ext-diff --no-textconv -U3`，merge commit 回落 `diff <sha>^1 <sha>`；**未跟踪文件合成新文件 patch**（先用 `ls-files --error-unmatch` 确认确实未跟踪）；二进制检测；`truncatePatch` 避免切碎多字节字符。会话 diff 端点把 `index` 与 `worktree` 两个域的 patch 合并。

### 9.2 Agent 侧 `git` 工具

16 个动作（`status, diff, log, branches, stage, unstage, stage_all, unstage_all, discard, commit, branch_create, branch_switch, pull, push, resolve, commit_context`），其中 11 个是变更动作（plan/只读模式拒绝，`ask` 模式询问），`{discard, push, pull}` **任何模式都强制审批**。

### 9.3 worktree（`src/server/worktree.ts`）

会话级独立检出 + 独立分支，主工作区不动。**只负责创建与回滚；合并与删除由用户用 git 手动完成。**

- `createSessionWorktree`：解析仓库根 → 可选 best-effort `git fetch --prune`（永不阻塞）→ base SHA 取 HEAD，仅当 `merge-base --is-ancestor HEAD upstream` 成立才升到上游 → 分支 `meowcode/<slug>-<timestamp>-<4hex>` → `git worktree add -b` → 失败则删 worktree 与分支并重试（最多 3 次）→ 会话 cwd = worktree 根 + 原相对子目录 → **符号链接 `node_modules`**（Windows 用 junction）。
- `pruneSessionWorktrees`：保留被引用（含归档）与 dirty 的 worktree（dirty 判定忽略 `node_modules`/`.meowcode`）；**删除前把 HEAD 写入 `refs/meowcode-backup/<dirname>`**（用户可随时恢复），再删 `meowcode/` 前缀分支。
- 桌面端可配 worktree 根目录；`POST /session/new` 带 `worktree: true` 时创建，可选 `autoCleanup` + `maxKeep` 剪枝。

**备份 ref 只存在于 worktree 剪枝**——Git 服务本身（`meow-git`）没有备份 ref 机制。

### 9.4 渲染层 Git

`patch.ts`（git patch 行是 `+content` 无前导空格，不能复用自带 diff 解析器）、`change-filter.ts`（只保留仍未提交的会话变更；状态列表被截断时整体放行）、`useGitView.ts`（完整 Git 面板状态，提交详情最多 500 文件）、`useWorkspaceGit.ts`（聊天页轻量状态：只查 status 不查 log，10s 轮询 + 300ms 防抖）。

---

## 10. LSP

> `src/lsp/` 已随 Node 源删除；LSP 分帧、配置、语言服务器进程管理与工具封装在
> `meowcode-rs/meow-lsp`。下表的协议与反馈语义仍适用，模块名按 `meow-lsp` 对应理解。

| 模块 | 要点 |
| --- | --- |
| `config.ts` | 配置 `.meowcode/lsp.json`（`disabled`、`timeoutMs` 默认 4s、`typescript`、`servers`）；`loadLspConfig` 永不抛错，`servers.<name> = false` 可删除内置；`serverForFile` 给 TypeScript 最高优先级；`resolveTypeScriptServer` 向上找 8 层 `node_modules/typescript/lib/tsserver.js`，并能顺着 worktree 的 `.git` 文件 `gitdir:` 回到主仓库 |
| `manager.ts` | `MAX_ENTRIES = 4`、`IDLE_MS = 10min`、`FAILURE_COOLDOWN_MS = 30s`；按工作区建条目、串行 `chain` + 超时；失败丢弃条目并进冷却；无可用服务器时返回 `unavailable` 原因 |
| `framing.ts` | 头 8KB、帧 16MB 上限；同时容忍 `\r\n\r\n` 与 `\n\n` |
| `client.ts` | `RpcProtocol = "jsonrpc" \| "tsserver"`；Windows 用 `taskkill /pid /T /F` 杀进程树 |
| `language-server.ts` | LSP JSON-RPC；诊断 0-based → 1-based，severity 1→error、2→warning；缓存 `publishDiagnostics` |
| `typescript.ts` | 走 **tsserver 协议**（不是 LSP）；错误码前缀 `TS<code>` |
| `tool.ts` | `diagnostics` 工具：目录扫描最多 20 文件 / 6 层深（跳点文件与忽略项），超时 6s，结果数 1–100 默认 50 |
| `format.ts` | `<relpath>(line,col): <severity> <code>: <message>`，消息截 240 字符；`formatLspFeedback` 总量 20、每文件 5 条，空则返回 `null` |

**内置服务器**（仅当命令在 PATH 上存在才启动）：TypeScript（特例优先）、`pyright-langserver --stdio`、`gopls`、`rust-analyzer`、`clangd`。

**诊断如何回到 Agent**（两条路径）：

1. 显式工具 `diagnostics`。
2. **写入后自动反馈**（`runtime.ts:9724`）：LSP 诊断（6s）与命令式验证**并行**跑；LSP 反馈每回合上限 2 次；与 `parseTscErrors` 的输出**去重**；只有当 LSP 有反馈而命令验证没有时，才追加 `[Automatic verification feedback. Fix these errors in this turn before finishing.]`。

---

## 11. 配置与数据落盘位置

### 11.1 Electron `userData`

`app.setPath("userData", readDataLocation(APP_DATA_DIR))` 在最前面执行；默认 `%APPDATA%\MeowCode`。重定向指针文件在 userData **之外**：`%APPDATA%\MeowCode-location.json`（不随数据一起被搬走）。迁移条目：`agent`、`fonts`、`oauth-apps.json`、`model-profiles.json`、`open-with-cache.json`、`statistics-sent.json` **加 `Local State`**（safeStorage DPAPI 密钥）。刻意不迁 Chromium Cache/GPUCache（正在使用、可重建、Windows 上 EBUSY）。Inno Setup 卸载器默认保留 `%APPDATA%\MeowCode` 与指针文件。

`%APPDATA%\MeowCode` 下：

| 路径 | 内容 |
| --- | --- |
| `agent/settings.json` | 主设置 |
| `agent/sessions/` | 会话 JSONL、`state.json`、`side/`、`assets/<sessionId>/`、`index.json`、`.search/`、`subagents/<parentId>/`、`snapshots/<ownerId>/` |
| `agent/logs/`、`agent/worktrees/` | 诊断日志、会话 worktree |
| `agent/window-state.json`、`agent/ui-state.json`、`agent/automations.json` | 窗口、UI 状态、定时任务 |
| `agent/announcement.json`、`agent/sponsors.json`、`agent/<magpie>.json` | 公告/赞助者缓存、magpie 覆盖层 |
| `oauth-apps.json`、`model-profiles.json`、`models-dev.json`、`open-with-cache.json`、`statistics-sent.json` | 各类缓存 |
| `git-hooks/`、`fonts/`、`wallpapers/`、`perf/` | 机器人贡献者钩子、用户字体与壁纸、性能采样 |
| `Local State` | Chromium profile + safeStorage 密钥 |

独立运行 `meow-agent-server` 时必须提供 `MEOWCODE_SESSIONS_DIR`（Rust 侧必填），没有旧 Node 服务端的硬编码默认路径。

### 11.2 `~/.meowcode`（应用数据根，可被 `MEOWCODE_HOME_DIR` 覆盖）

它是**受信任根**，与工作区并列——`resolveToolPath` 在非 full 模式下也允许访问（`paths.ts:125-156`）。

| 路径 | 内容 |
| --- | --- |
| `plugins/`、`plugin-data/<id>.json` | 用户插件、插件 KV |
| `skills/<id>/SKILL.md` | 用户技能（含市场安装） |
| `learning/` | 用户层学习产物 |
| `memory/` | 用户层记忆（`MEMORY.md` + `<name>.md`） |
| `mcp.json`、`mcp-oauth/<server>.json` | MCP 配置与 OAuth 状态 |
| `.marketplace/{<type>-<id>,manual-…,ai-plugin-…,community-cache}.json` | 安装标记与社区缓存 |

### 11.3 `<workspace>/.meowcode`

`plugins/`、`skills/`、`learning/{,skills/}`、`commands/*.md`、`mcp.json`、`lsp.json`、`AGENTS.md`、`rules/<name>.md`、`harness.json`（legacy）、`harness/<id>.json`、`approvals.json`、`policy.json`、`verify.json`、`tool-output/`（7 天保留）、`cache/pdf/`、`prompt-candidates/`、`memory/`。

`.meowcode` 同时在目录列表忽略集、搜索忽略 glob 与仓库 `.gitignore` 里。

### 11.4 环境变量（按用途归类）

| 用途 | 变量 |
| --- | --- |
| 服务端必填 | `MEOWCODE_SERVER_TOKEN`、`MEOWCODE_SESSIONS_DIR`（Rust 侧必填）；同一份 env 同时交给 Rust 与插件宿主 |
| 路径覆盖 | `MEOWCODE_HOME_DIR`、`MEOWCODE_LOG_DIR`、`MEOWCODE_WORKTREES_DIR`、`MEOWCODE_MARKETPLACE_DIR`、`MEOWCODE_BUILTIN_PLUGINS_DIR`、`MEOWCODE_CC_HOOKS_HOME` |
| 模型 | `MEOWCODE_PROVIDERS`、`MEOWCODE_MAGPIE_FILE`、`MEOWCODE_PROVIDER_PREFS`、`MEOWCODE_PROVIDER_ID`、`MEOWCODE_AUX_PROVIDER_ID`、`MEOWCODE_PROVIDER_FALLBACK` |
| 能力 | `MEOWCODE_MEMORY` / `MEOWCODE_MEMORY_EXTRACTION`、`MEOWCODE_SELF_LEARNING`、`MEOWCODE_EXPERIMENTAL`、`MEOWCODE_AGENT_LIMITS`、`MEOWCODE_SPEECH_STYLE`、`MEOWCODE_INCLUDE_AGENTS_MD`、`MEOWCODE_INCLUDE_CLAUDE_MD`、`MEOWCODE_WEB_*`、`MEOWCODE_REWIND*`、`MEOWCODE_BOT_CONTRIBUTOR`、`MEOWCODE_GIT_HOOKS_DIR` |
| 安全 | `MEOWCODE_SANDBOX`（JSON）、`MEOWCODE_PLUGINS`（`{disabled:[…]}`）、`MEOWCODE_HOOKS_RUN_MODE`、`MEOWCODE_CC_HOOKS_SCOPE`、`MEOWCODE_HOOK_TIMEOUT_MS`、`MEOWCODE_SANDBOX_DEBUG`、`MEOWCODE_SANDBOX_KOFFI` |
| 网络 / 工具 | `MEOWCODE_PROXY_MODE`、`MEOWCODE_PROXY_URL`、`MEOWCODE_RIPGREP_PATH` |
| 宿主桥 | `MEOWCODE_BROWSER_HOST`/`_TOKEN`、`MEOWCODE_COMPUTER_HOST`/`_TOKEN`、`MEOWCODE_JOB_HOST`/`_TOKEN` |
| 仅主进程 | `MEOWCODE_RUST_SERVER`、`MEOWCODE_MSIX_*`、`MEOWCODE_MODEL_PROFILES_URL`、`MEOWCODE_MODELS_DEV_URL`、`MEOWCODE_*_CLIENT_SECRET`、各平台 token |

---

## 12. 构建、测试与打包

### 12.1 脚本

| 命令 | 作用 |
| --- | --- |
| `pnpm build:agent` | `tsc -p tsconfig.json` → `dist/`（ES2022 / NodeNext / strict，`declaration:false`、`sourceMap:true`，排除 `*.test.ts`） |
| `pnpm build` | `build:agent` + 桌面端 `vite build`（单入口 `desktop/index.html`，输出 `desktop/renderer/`） |
| `cargo build --release --manifest-path meowcode-rs/Cargo.toml` | 构建 `meow-agent-server`（及声音助手）；`.cargo/config.toml` 固定 `jobs=8` / `debug=0` / `incremental=false`（省盘优先） |
| `pnpm dev:desktop` | `concurrently`：Vite（端口 5273，`strictPort`）+ `brand-electron --soft` + `wait-on` + `dev-electron.mjs`（过滤 Chromium 的 libpng iCCP 警告）；**不会自动构建 Rust** |
| `pnpm test` | `vitest run`（`src/**/*.test.ts` + `desktop/**/*.test.ts`，node 环境，4 workers，15s/20s/10s 超时，CI 重试 1 次；只覆盖 Node 侧） |
| `pnpm lint` | `oxlint src desktop/src`（**无配置文件，用默认规则**） |
| `cargo test -p meow-server -p meow-core -p meow-git` | Rust 测试；本机建议按 crate 分批，`--workspace` 慢且占盘 |
| `pnpm package` / `package:msix` | 构建后 electron-builder 打 NSIS / MSIX；`beforePack` 会编译 Rust 并暂存 |
| `pnpm test:release` | `scripts/release-smoke.mjs` |

`vitest.setup.ts` 强制 `MEOWCODE_MEMORY=1`、`MEOWCODE_MEMORY_DISTILL=0`、`MEOWCODE_SELF_LEARNING=0`，避免后台蒸馏/学习吃掉排队的 mock 响应或写进真实 `~/.meowcode`。

### 12.2 打包链路

```
pnpm build  →  dist/ + desktop/renderer/
electron-builder --win --x64 --dir
   beforePack:  rm .tmp/agent-release → pnpm --filter meowcode deploy --prod --inject-workspace-packages --node-linker=hoisted
                cargo build --release → .tmp/agent-rust（meow-agent-server + meow-audio-pulse）
   extraResources:
     .tmp/agent-release                → resources/agent-server
     .tmp/agent-release/node_modules   → resources/agent-server/node_modules
     .tmp/agent-rust                   → resources/agent-server-rust
     @vscode/ripgrep-win32-x64/bin/rg.exe → resources/agent-server/ripgrep/rg.exe
     ../resources (排除 marketplace)   → resources/icons
     ../resources/marketplace          → resources/marketplace
     ../MeowCode.ico                   → resources/icons/MeowCode.ico
   files: *.cjs（排除 brand-packaged.cjs）+ renderer/** + package.json
   asarUnpack: node-pty、pdfjs-dist
   afterPack: 重写 MeowCode.exe 版本资源（lang 2052）+ 跑 release-smoke
ISCC.exe installer.iss  →  installer-output/MeowCode-<版本>-setup.exe   （正式版路径）
```

- **版本号来源唯一**：Inno Setup 从打包后的 `MeowCode.exe` 读版本（`installer.iss:17`），不在脚本里重复。
- 安装器：`PrivilegesRequired=admin`、`ArchitecturesAllowed=x64compatible`、`MinVersion=10.0`、lzma2/ultra64、简体中文；`[Run]` 用 `runasoriginaluser` 启动，避免 asInvoker 应用跟着管理员安装器被提权；`IsAppRunning` 用 `tasklist` 而不是 AppMutex（Electron 单实例锁名不稳定）。
- MSIX：`electron-builder.msix.config.cjs` 继承基础配置，`identityName`/`publisher`/`publisherDisplayName` 可用 `MEOWCODE_MSIX_*` 覆盖；产物**保持未签名**上传 Partner Center。
- **发布冒烟**（`release-smoke.mjs`）：在打包产物的 Electron Node 运行时里自举（清空 `NODE_OPTIONS`/`NODE_PATH`，避免 V8 IPC 序列化错配）；Low 完整性下拒绝运行；起 Rust 服务端 + 薄插件宿主，断言版本一致、无 token 401、有 token 200 + `{healthy:true}`、整张业务路由无 502、`/plugins` 能列出内置插件、`/session/tools` 带插件创作三件套，finally 发 `shutdown`。
- `pnpm-workspace.yaml`：`packages: [desktop]`；electron/electron-builder 走 npmmirror；`overrides: {"@electron/get": "5.1.0"}`（electron-builder 26.17 声明 ^3.0.0 但用了 4.x 才有的 `ElectronDownloadCacheMode`）；`patchedDependencies: node-pty@1.1.0`（给 `conpty_console_list_agent.js` 的 `getConsoleProcessList` 与 `process.send` 加 try/catch）。
- `.gitattributes` 只有两条：`resources/marketplace/** linguist-vendored`、`meowcode-rs/fixtures/** -text`（契约 fixture 的行尾是测试内容的一部分，含 CRLF 与撕裂尾行）。本地 `core.autocrlf=false`。

---

## 13. 跨层不变量（改代码前先读这一节）

1. **前缀字节只追加。** 工具目录只追加不重排、`anchorIndex` 一旦设定不移动、system 消息缓存并按引用返回、所有易变指令走历史内 context note；唯一例外 `system[1]` 仅在 `(mtime,size)` 签名变化时重载。
2. **对象身份是正确性约束。** `request-projection.ts` 与 `systemMessages()` 刻意保持对象引用，因为增量 Responses 链用 `messages[i] === chain.sentRefs[i]` 校验复用。
3. **排序必须固定 locale。** 工具目录、技能索引、治理门禁步骤都用 `localeCompare(x, "en")`——这些文本会进入每次请求，locale 漂移即缓存失效。
4. **失败永远降级，绝不静默放开。** 沙箱配置错误、`verify.json` / `policy.json` 解析错误都保留上一份好状态或回落安全侧；runner 拒绝无限制 spawn；`redact.ts` 只服务日志，不是输出过滤器。
5. **两个循环检测器刻意不重叠。** `TurnBudget` 只提醒（交替模式），`LoopGuard` 在第 8 次硬阻断（相同参数 + 相同输出）；`TurnBudget.observeCall` 跳过相邻重复就是为了不抢先触发后者的阈值。
6. **能力与权限是「声明 + 门禁」双层。** 插件 manifest 声明权限（宿主强制）、客户端 ctx 按权限门禁（渲染层强制）、MCP `trust` 控制逐次审批、沙箱是最后一道执行边界——任何一层都不能单独当作安全保证。
7. **轻量偏好走轻量写入。** 会重启 agent server 的保存路径（`meow:save-settings`）只用于真正需要重启的配置；插件同意、偏好、hooks、服务商、插件禁用都有热更新通道，因为重启会杀掉运行中的回合与后台会话。
8. **观测不得影响主流程。** 日志队列有上限、写失败只警告一次；perf 采样每次 try/catch 且不 fsync；插件 UI 错误进环形缓冲不阻断其他插件。
9. **跨层共享定义靠 import 而非复制。** 插件 UI 槽位目录由 `desktop/src/plugins/slot-registry.ts` 直接从 `src/plugin-host/support/ui-slots` 引用；其余内核定义在 Rust，渲染层保留与协议同步的展示副本（如 `agentProfiles` / `agentRoles`），靠契约测试守齐。
10. **写入方唯一。** 会话文件、`state.json`、快照与索引只由 Rust 服务端写；会话索引（`index.json` / `.search/`）不维护，缓存全在进程内。插件宿主只写自己的插件目录、storage 与市场标记。

---

## 14. 已知缺口与刻意不做项

### 14.1 结构性缺口

| 项 | 现状 |
| --- | --- |
| 插件宿主崩溃后不自动拉起 | Rust 就绪后意外退出按 1s / 2s / 4s 退避重启；插件宿主只在「ready 之前 code 0 退出」重试一次，ready 之后崩溃则摘掉 peer，插件能力退回本地兜底 |
| 插件宿主 `/event` 无背压 | 只用于插件广播、量小；Rust 的 `/event` 有 mpsc 64 + broadcast 1024 背压与 `resync(gap)` |
| CI 脚本与 package.json 不一致 | CI 已跑 `cargo fmt` / `clippy`，并调用 `pnpm test:rust` / `pnpm typecheck:protocol`；根 `package.json` 目前未定义这两个脚本，需要补齐 |
| 迁移期录制脚本不可再生 | `scripts/rust-*-contract.mjs` 的 `record` 依赖已删除的 `dist/server/server.js`；fixtures 只读保留，新行为只能手改 fixture 并写明理由 |
| `errors` i18n 命名空间 | 声明了但 11 语都没有资源文件，回落 `common` |
| 渲染层状态管理 | 无外部 store 库，状态集中在单个 6,737 行 `App.tsx`（`api.ts` 3,222 行） |
| `scripts/plugins-e2e-check.ts` | 引用了不存在的 `examples/plugins/hello-tool.ts` 与 `guard.ts`，当前已失效 |
| oxlint 配置 | 仓库根与 `desktop/` 都没有 `.oxlintrc*`，`pnpm lint` 用默认规则 |

### 14.2 刻意不做

- **不迁 Electron 主进程、不照搬 codex 的声明式插件模型**；插件执行继续留在 Node（jiti），没有改成 Rust 原生扩展（迁移期「不做一次性重写」的约束已完成，记录见 `docs/plan/rust-migration-feasibility.md` §6）。
- **学习产物绝不产出可执行工具/hook**，因为插件经 jiti 加载、让学习器写代码等于提权。
- **插件客户端不做强沙箱**（只做遮蔽），真正的隔离靠面板走 iframe。
- **渲染层不开 SSE、不直连服务端**，鉴权与重连都由主进程承担。
- **worktree 只创建与回滚**，合并与删除交回用户用 git 完成。
- **会话检索不做向量/模型检索**，纯本地子串匹配。
- **工具调用截断时绝不执行工具**，即使模型已经给出了完整调用。
- **沙箱不可用时命令根本不执行**，不做无沙箱静默回落。
- **定时任务错过的运行从不补跑**，只记 missed。
- **`.meowcode` 目录默认被忽略**（列表、搜索、git 三处），避免 Agent 读到自己的产物。

