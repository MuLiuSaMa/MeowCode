# Rust 迁移状态（截至 2026-12-11）

> 这份文档回答两件事：**已经完成了什么**、**还差什么**。
> **还差什么没迁（一页纸）**：[`rust-migration-gaps.md`](rust-migration-gaps.md)（2026-12-11）。
> 迁移策略、每一步的做法与踩坑记录见 [`rust-migration-remaining.md`](rust-migration-remaining.md)；
> 各模块的已知偏差清单见 [`meowcode-rs/README.md`](../../meowcode-rs/README.md) 的「与 Node 端刻意不同的地方」。

## 总览

| 指标 | 现状 |
|---|---|
| 路由接管 | **Rust 已实现 147 / 148 条路径**（Node `server.ts` 口径，169 / 170 个方法分支）；旁路表 72 条路径 / 83 个分支。唯一未实现的是 `POST /plugins/{id}/rpc`（需要 JS 宿主）。2026-12-11 补齐 `/config/*` 17、插件运行态 9（含 `storage`）、会话补漏 5、侧栏写侧 14、`config/hooks`；双端同跑对照 **27/27 逐字节一致** |
| Rust 规模 | **34 个 crate、约 16 万行**；68 个 fixtures 目录、70 个契约脚本 |
| 路由契约 | **938 条**（Node 录制 → Rust 回放，逐字节） |
| 回合契约 | **3 个真实回合**（38 条事件 + 38 条广播帧 + 请求体 + 会话文件） |
| 模块契约 | **约 1.5 万条**（各 crate 自带的 Node 录制 fixtures） |
| 闸门 | `cargo fmt --check`、`clippy --workspace -D warnings`、分 crate 跑 `cargo test`（**81 个测试二进制 / 全绿**，2026-12-06） |
| 产物状态 | 全部未进 git（按约定不自动提交） |

## 一、已完成

### 1.1 路由（Rust 已实现 81 条路径）

| 域 | 条数 | 说明 |
|---|---|---|
| 会话只读 | 3 | `GET /sessions`、`/sessions/search`、`/session/messages`（只服务当前会话，带 `sessionId` 回 400） |
| 跨会话记忆 | 5 | `GET/DELETE /memory`、`GET/PUT/DELETE /memory/file`，含 `MEMORY.md` 索引同步 |
| 项目规则 | 4 | `GET /rules`、`GET/PUT/DELETE /rules/file`；写完发 `instructions_changed` |
| 技能发现 | 1 | `GET /skills`；ICU4X 复刻 `localeCompare(…, "en")` |
| 架构图 | 6 | `GET/PUT /harness`、`create`、`rename`、`list`、`DELETE /harness/architecture`；保存当前档位发 `harness_changed` |
| 市场读写 | 12 | 官方/社区/第三方列表与详情 + 8 条安装/卸载/MCP 管理写路由；`plugins_changed` 按 Node 真实重载条件发 |
| 第三方来源只读 | 2 | `GET /marketplace/thirdparty`、`/detail`（clawhub / skillhub） |
| 导入读写 | 4 | `GET /import/sources`、`POST /import/plan|apply-one|apply` |
| 资源流 | 2 | `GET /session/asset`、`GET /workspace/stream`（query token 直连，视频 Range 全怪癖对齐） |
| 工作区文件 | 3 | `GET /workspace/dir|file|raw`（目录排序、1MB / 20MB 上限、NUL 嗅探） |
| Git | 14 | 除 `POST /git/commit-message` 外全部；写成功发 `git_changed` |
| 学习产物 | 3 | `GET /learning/items`、`POST /learning/skill|clear`；只读写两层学习根，`consolidate` 仍归 Node |
| 会话只读投影 | 3 | `GET /session/plan|checkpoints|changes`；从 `state.json` 指到的会话文件重新解析 |
| 项目审批规则 | 1 | `GET/DELETE /approval-rules`；纯本地读写 |
| 回滚 | 3 | `POST /session/rewind`、`GET /session/rewind/undoable`、`POST /session/rewind/undo`；派生会话会改写 imageRefs、复制 assets、切 `state.json` |
| 起回合 | 1 | `POST /session/prompt`；202 立刻回，事件走 `/event`，会话由 actor 串行化 |
| 交互审批 | 1 | `POST /approval/response`；`{callId, approved, feedback?}` → `{success, handled}`，与挂起表对接 |
| 会话写 | 2 | `POST /session/abort`（按会话常驻的中止旗标，回合循环 / run_command / 审批等待都轮询它）、`PUT /session/title`（trim + UTF-16 100 码元、写会话文件、广播 `session_title`） |

### 1.2 crate（34 个）

| crate | 职责 | 契约 |
|---|---|---|
| `meow-protocol` | 线上类型 + ts-rs / JSON Schema 快照 + parity 同形检查 | 28 个类型快照 |
| `meow-providers` | 三协议出入站、缓存计划、模型请求装配、网络层（reqwest/rustls） | 137 + 116 |
| `meow-store` | 会话索引/检索/历史、记忆、规则、架构图、技能、路径边界、`active_cwd` | 27 + 53 |
| `meow-marketplace` | 官方市场 / 社区 / 第三方 / 安装落盘 | 79 + 42 + 73 |
| `meow-import` | 八来源探测、导入计划与落盘 | 69 + 47 |
| `meow-git` | Git 服务（porcelain v2 / numstat / log / diff / 写锁 / 进程树） | 64 |
| `meow-core` | 回合编排：状态机、流式事件、工具批调度、会话落盘、审批往返、partial、task、流式接入、中断恢复 | 3 回合 + partial / task / stream(22) / resume 契约 |
| `meow-learning` | 学习产物存储层（经验 / 技能 / 用户模型的两层根） | 1 组契约（文件树逐字节） |
| `meow-snapshot` | 文件快照 blob / GC / rewind journal / 回滚计划 | 10 用例 / 245 步（文件树 + blob + journal 逐字节） |
| `meow-plugin` | 插件清单解析、目录扫描、启用状态、贡献项归并、扩展面 | 25 单测 + 2 契约 |
| `meow-workflow` | tier/lane/gate 治理状态机（`workflow-runtime` 的真实语义） | 19 用例 / 145 步 |
| `meow-server` | axum 路由、SSE、鉴权、控制协议、跨进程钩子 | 938（路由契约合计） |
| `meow-tools` | 29 个工具定义（逐字节）+ `ask_user` 归一化 | 定义逐字节 + 432 |
| `meow-context` | token 估算、消息拆解、压缩阈值、工具输出裁剪 | 259 + 1440 |
| `meow-hooks` | 插件 hook 合并语义 | 92 |
| `meow-agents` | 角色 / 档位注册表、`/agent-definitions` 载荷、子代理结果契约 | 735 + 480 |
| `meow-approval` | 审批规则匹配与命令风险 | 298 |
| `meow-session` | 会话文件写路径（`append*`、partial、read coverage） | 31 |
| `meow-mcp` | MCP 配置、工具目录归一化、stdio / HTTP / SSE 传输 | 98 + 10 场景 |
| `meow-sandbox` | 命令沙箱策略 + Windows 执行器（受限令牌 / 作业对象） | 1086 + 17 场景 |
| `meow-lsp` | LSP 分帧、配置、进程管理、工具封装 | 435 + 7 场景 |
| `meow-patch` | 补丁解析、文本编辑定位与落盘整形 | 1693 + 105 |
| `meow-edit` | 读文件切片器、diff 渲染 / 统计 | 3907 |
| `meow-mentions` | @提及与附件引用解析 | 79 |
| `meow-prompt` | 提示词增量段（行为 / 环境）+ shell 展示名 | 410 |
| `meow-fs` | 原子写盘与 JSON 读写 | 单测 |
| `meow-events` | Agent 事件协议（44 变体）+ meta / seq 合并口径 | 584 |
| `meow-tool-core` | 每工具契约表 + 输出落盘 / 7 天清理 | 契约表逐字节 + 行为 |
| `meow-tool-shared` | 输出截断 / 溢出落盘 / 结构化降级、动态工具注册表、`tool_search`、分发骨架 | 1489 |
| `meow-tool-read` | `list_dir` / `read_file` / `read_many` / `glob` / `grep`、read-state、ripgrep | 364 |
| `meow-tool-write` | `write_file` / `edit_file` / `multi_edit` / `delete_file` / `move_file` / `apply_patch` | 288 |
| `meow-tool-exec` | `run_command` / `run_code`（QuickJS 复刻 vm）/ `job` | 256 |
| `meow-tool-misc` | `git` / `memory_*` / `session_search` / `web_search` / `web_fetch` / `update_plan` / `context_status` / `diagnostics` / `ask_user` / `task` | 429 |
| `meow-tool-media` | 视频（ffmpeg 封装）/ PDF 文本层 / 图片附件分支 | 15 组测试 |

### 1.2.1 事件线层与回合编排（2026-12-05 第一刀）

- **事件线契约（真实 emit）**：不再只按 `types.ts` 的声明顺序拼样本。`scripts/rust-turn-contract.mjs`
  用**真实 `AgentRuntime`** + 桩 `fetch` 跑完整回合，录下每条 `JSON.stringify(event)` 原文与广播帧
  （`{ ...event, traceId, seq }`）。三个用例（text / read-tool / approval）共 38 条事件 + 38 条帧，
  `meow-events` 改写四处与声明顺序不同的键序：
  - `usage`：`source` 在 `model` 前，且实时样本带 `uncachedInputTokens`（`TokenUsage` 展开，类型声明里没有）；
  - `turn_complete`：`durationMs` / `endedAt` / `turnUsage` 在 `files` / `checkpointId` / `canRewind` 之前；
  - `tool_call_progress`：`path` 在 `chars` 之前；
  - `approval_required`：`{ type, ...details }`，`callId` 在最前，`sessionId` 之后是 `workspace`，
    再后是 `parentSessionId` / `agentId` / `agentDescription` / `tool` / `input`。
  广播帧由 `MeowEvent::to_json_string_with_frame` 出（`traceId` 在 `seq` 前，与 `server.ts` 的两次展开一致）。
- **`meow-core`（第 30 个 crate）**：回合状态机（`turn.rs`）、事件构造（`events.rs`）、
  会话落盘（`session_log.rs`）、工具分发与批调度（`tools.rs`）。
  - `text` / `read-tool` / `approval` 三个用例：事件序列、出站请求体与**整份会话文件**逐字节一致
    （`tests/turn_contract.rs`），id/时钟由脚本注入。流中提前执行只读工具（`midstreamToolExec`）、
    审批往返（`approval_required` / `approval_resolved` + `approval_requested` / `approval` 条目）、
    `file_changed`、`tokensPerSecond` / `firstTokenMs`、`cacheReason` 去重都已接上。
  - `text` / `read-tool` 的会话文件：`session_log` 逐字节复现（`tests/session_log.rs`，含 label 折叠与
    UTF-16 截断、条目链、usage/metrics/turn_end 键序）。
  - 工具批调度按 `agent-loop.ts` 的规则：全只读并发（`std::thread::scope`，结果按调用顺序回填）、
    混合批串行、中止后补配对结果、单条 panic 不拖垮整批（`tests/tools.rs`）。
- **第二批（2026-12-06）已补**：
  - **partial 检查点**：`turn.rs` 按 `runtime.ts:3644/3660/3684/3693` 的时序写 / 清 / 收尾
    （`store.write_partial` → 1s 或 2KB 节流 → assistant 落盘后 `clear_partial` → 异常时
    `finalize_partial` 把半截文本补成 assistant 消息），契约见 `fixtures/partial/`。
  - **上下文治理纯函数层**：`meow-context` 新增 `trim.rs`（`trimMessages` / `shrinkToolOutputs` /
    `collectOldToolOutputs`，UTF-16 码元口径的摘录）、`prefix.rs`（`PrefixSnapshot` / `diffPrefix` /
    `prefixChangeSegments`）、`compaction.rs` 增量（`extractCompactionSummary` /
    `buildCompactionInstruction` / `compactionSummaryMaxTokens` / `compactionTriggerTokens`），
    108 条 governance 用例与 Node 逐字节一致。
  - **审批预览 diff**：`approval.rs::preview_diff` 补齐 `edit_file` / `multi_edit` / `delete_file` /
    `move_file` / `apply_patch` 五种形状（`diff.ts:262` 的 `previewDiff` 分派）。
  - **`task` 子 Agent**：`meow-core/src/task.rs`（参数校验、`TaskState`、`starts_left_note`）、
    `tests/task.rs`、`fixtures/task/`；**尚未接进 `turn.rs`**，接入点写在文件头。
  - **读状态表统一**：`meow-tool-read::read_state::shared()` 成为唯一进程级表，`meow-tool-write`
    的 `read_state` 改成 re-export，`ReadOnlyRunner` 与写工具共用同一实例（stale 提示恢复）。
  - **A 类路由第二批**：`/learning/{items,skill,clear}`、`/session/{plan,checkpoints,changes}`、
    `GET/DELETE /approval-rules`，`fixtures/routes-batch2/` 45 条用例。

### 1.2.2 回合循环接进服务端（2026-12-06 第二/三批）

- **TurnHost**（`meow-server/src/turn_host.rs`）：`TurnHost` 的第一个真实实现——事件直接进 `EventHub`
  （与 `/event` 同一条流，seq 全局单调）、uuid/时钟/abort 可注入、`HostToolRunner` 按工具名分给只读/写类
  runner、只读模式在边界拦写、审批走 `ApprovalPolicy`（默认 `DenyAll`）。两个端到端回合契约（text / read-tool）
  断言广播帧、会话文件条目链与请求体。
- **流式接入**（`meow-core/src/stream.rs`）：三协议 SSE → `StreamChunk`（思考 / 正文 / 工具进度 / 工具闭合 /
  用量 / 结束），22 条契约；每次调用都在 provider 层做过 512 字符采样闸，回合循环不再重复过滤。
- **会话 actor**（`meow-server/src/session_actor.rs`）：每会话一个专用线程 + 通道，`!Send` 的 `HostSession`
  永不跨线程；同会话 FIFO 排队（对齐 `server.ts:3149` 的注释与 `runtime.ts` 的 `promptQueue`），跨会话真并行；
  7 个测试覆盖排队、并行、关停回收、错会话拒绝与打开失败。
- **`POST /session/prompt`** + **`/session/rewind*`**：起回合与三条回滚路由接管，回滚含派生会话
  （`snapshotOwnerId`、assets 复制、imageRefs 改写、`（回滚）` 标题、`state.json` 切换）。
- **`meow-snapshot`**：内容寻址 blob、写前/写后记账、检查点索引滑窗（保留 120）、journal（5 个 / 7 天）、
  GC 只留被引用 blob、`plan_rewind / apply_rewind / plan_undo / apply_undo`；10 用例 / 245 步逐字节。
- **`meow-plugin`**：插件清单校验、目录扫描、启用状态、工具/技能/命令贡献项归并、扩展面数据。
- **`meow-workflow`**：`workflow-runtime.ts` 的真实语义是 tier/lane/gate 治理状态机（不是步骤调度器），
  19 用例 / 145 步，含 `admit` / `apply_child_gate` / `frontier` / 快照与修复上限。
- **task 与其它**：`task` 已接进回合循环（父/子会话 + 真实 task 回合契约）；`resume.rs` 做中断/恢复语义；
  `state.json` 写路径（`meow-store::session_state`，键序按 JS 插入序）；worktree 管理（`meow-git::worktree`，
  18 条契约）；learning 的 recall / signals / consolidate（24 条契约）；data-import 查重后补 3 处真缺口。
- **交互审批**：`meow-server/src/approvals.rs`（挂起表 + 策略）+ `POST /approval/response`；
  `POST /session/prompt` 的会话线程带上这张表，`ask` 模式不再默认 DenyAll。端到端测试覆盖
  「停在 approval_required → 路由批准 → 文件写出 → approval_resolved → 第二轮带工具回执」。
- **打包端到端**：`pnpm package` 已跑通（安装包 172,743,080 字节，内含 `resources/agent-server-rust/meow-agent-server.exe`
  14,315,008 字节，sha256 与 `target/release` 一致）。根因是上一轮残留进程持有 staging 里 `default_app.asar` 的句柄，
  新入口 `scripts/package-win.mjs` 加了进程锁、清理退避与 Restart Manager 点名重试。

### 1.2.3 本轮（2026-12-06 后半程）落地的能力

| 能力 | 落点 | 契约 |
|---|---|---|
| **交互审批** | `meow-server/src/approvals.rs`（进程级挂起表 + `InteractiveApproval`）、`POST /approval/response` | 5 条路由测试 + 1 条端到端回合（停在 `approval_required` → 路由批准 → 文件写出 → 第二轮带工具回执） |
| **中止** | `POST /session/abort` + 按会话常驻的 `AbortFlag`（回合循环 / `run_command` 每 10ms / 审批等待每 50ms 都轮询） | 4 条路由测试 |
| **改标题** | `PUT /session/title`（trim + UTF-16 100 码元 + 广播 `session_title`） | 3 条测试（含 150 汉字截到 100） |
| **会话写第二批** | `POST /session/{new,switch,export,answer}`、`PUT /sessions/title`、`queue/{remove,reorder,edit}` | 33 条 Node 契约 |
| **侧栏会话** | `GET /side/session`、`/side/session/messages`、`POST /side/session/recovered/discard` | 16 条契约（其余 13 条绑 runtime 已逐条记录） |
| **中断恢复** | `recover_host_session` 接进两条 actor 启动路径 | 5 种中断形状（流中断 / 工具未闭合 / 审批未决 / 压缩未完成 / 四者叠加）逐字节 |
| **溢出压缩** | `meow-core/src/compaction_hook.rs`：`isContextOverflow` → 误判护栏 → 摘要请求（复用前缀优先）→ 零模型兜底 → 重发 | 2 条契约（3 请求体 / 10 事件 / 整份会话文件 / id 与时钟消耗） |
| **治理接线** | `meow-core/src/governance.rs`：`GOVERNANCE_GATED_TOOLS` 拦截、`admit`、`applyChildGate`、frontier 尾注 | 1 条 7 轮契约（58 事件 / 3 份会话文件） |
| **MCP 工具装配** | `meow-server/src/mcp_tools.rs` + `HostToolRunner` 分支 | 5 条测试 |
| **插件写路径** | `meow-plugin/src/install.rs`、`meow-server/src/routes_plugins.rs` | 2 条测试（跳过的内存态路由已记录） |
| **子 Agent 路由** | `meow-server/src/routes_subagents.rs` | 1 条测试 |
| **提交信息生成** | `meow-git/src/commit.rs`（素材）+ `meow-server/src/{commit_message,routes_git_message}.rs`（纯函数 + 路由） | 15 条 Node 纯函数契约 + 3 条路由测试 |
| **主路开关** | `MEOWCODE_SIDECAR_PRIMARY=1`（不回落 Node，502 带诊断）+ `release-smoke` 主路冒烟 | 7 条 desktop 测试 + 5 条路由冒烟（Rust 与 Node 状态码一致） |
| **插件面板路由** | `meow-server/src/routes_plugins.rs::plugin_ui_router()` + 旁路表 `prefix: true` / 任意方法条目 | 28 条断言（目录解析 / MIME / 404 / 越界 / OPTIONS 预检） |
| **后台任务** | `meow-server/src/tool_exec.rs` 接 `meow-tool-exec` 的 `LocalJobManager`：`background=true` → `start_background_command`，`job` 工具 → `execute_job_tool` | 2 条（真起后台命令 → list → wait 读到输出；无管理器回 Node 原文） |
| **沙箱逃逸** | `meow-core/src/sandbox_escape.rs`（从 meow-server 上移）+ 回合循环 `Approved` 分支 + `ToolRunner::execute_sandbox_override` | 9 条纯流程单测；真实沙箱拒绝的端到端录制仍未做 |
| **压缩预热采纳** | `compaction_hook::{WarmupCompaction,WarmupAdoption,adopt_ready_warmup}` + `TurnHost::take_ready_warmup`，溢出分支 stage 0 | 3 条单测（预热生成端 `maybeStartCompactionWarmup` 仍未接） |
| **task 回执** | `meow-core/src/task.rs` 的 `wait_receipt` / `interrupt_receipt` / `stop_receipt` + `turn.rs` 的 `task_query_receipt` / `write_stop_tombstone` | 15 条单测 |
| **投影 / 抽尾边界** | `meow-context/src/projection.rs`（`keep <= 0` 原样返回、附件说明只判空） | 契约 21 → 48 条（新增 `shrink` / `collect` 两类） |
| **会话管理** | `meow-server/src/routes_session_manage.rs`：`POST /sessions/{delete,branch}`（删除含「删当前会话即开新会话」、分支含资产复制与 `imageRefs` 改写） | 9 条集成（真 Node 服务端对拍：分支文件逐行、响应体键序、state.json、目录树） |
| **会话运行态** | `routes_session_runtime.rs`：`GET /session/{context,tools}` + `POST /session/checkpoint` | 10 条端到端（估算/锚点/工具目录 29 条/检查点落盘与快照） |
| **会话设置族** | `routes_session_settings.rs`：`permissions(GET/PUT)` / `mode` / `architecture` / `agent-profile` / `model` | 14 条集成（条目键序、错误文案、模式注记幂等、两个广播） |
| **诊断三件套** | `meow-core/src/diagnostics.rs`（`TraceRing`）+ `routes_diagnostics.rs` | 17 条单测 + 7 条端到端（limit 夹取、键序、`byKind` 顺序） |
| **一次性模型调用** | `routes_model_ops.rs`：`/session/suggestion` / `/prompt/polish` / `/learning/consolidate` | 6 条契约（出站 body 与 Node 录制逐字节） |
| **一键审查** | `routes_review.rs`：`POST /review/start` 的判定、diff 收集、prompt 组装 | 逐字节 prompt（真 Node 录制 694/494 字符） |
| **插件注册表** | `routes_plugin_registry.rs`：`GET /plugins` + `GET /marketplace/mine` | 5 条集成（遮蔽顺序、ICU 排序、backfill 去重、400 分支） |
| **工具面扩展** | `tool_misc.rs`（git / memory_* / session_search / update_plan / context_status）、`tool_media.rs`（read_video / show_video / read_file 的 PDF·图片）、`web_tools.rs`（DeepSeek / Anthropic·Z.ai / Responses 搜索 + 抓取守卫） | 24 条 web 契约（环回桩逐字节）、12 条媒体单测、8 条 misc 单测；可发工具 11 → 22 |
| **工具附件贯通** | `ToolOutcome.videos` + `events::tool_output_with` + `session_log::tool_message_with`：图片/文档/视频进事件与工具消息 | 工具消息键序与 Node 一致（空数组不写键） |
| **指令装配** | `meow-prompt/src/instructions.rs` + `routes_prompt::system_messages`：基线（档位提示词）→ 指令段（AGENTS/CLAUDE/规则/`@`引用/祖先/记忆/技能索引）→ 增量段，顺序与 `runtime.ts:9969` 的 `systemMessages()` 一致 | 14 条指令契约（期望值由 Node 真实函数产出）+ 1 条 `system_messages` 单测（4 段顺序、`<!-- source: AGENTS.md -->` 标记、记忆段随行） |
| **记忆段 / 技能索引** | `meow-prompt/src/{memory_section,skills_index}.rs`：两层索引 + 准则恒在、技能索引排序与 `always` 内联 | 4 + 7 条（期望值来自 `node -e` 调 dist 真实函数） |
| **诊断写入侧** | `meow-server/src/diagnostics_writer.rs` + `ServerTurnHost::with_diagnostics`：回合里采集 span（请求 / 工具 / 回合）与每会话提示词轨迹，`/diagnostics/{summary,traces,prompt}` 不再是空 trace；无回合时 traceId 回落到会话头的 `traceId ?? id`（Node 的 traceId 挂在会话上） | 1 条端到端（桩模型回合 → traces 有条目）+ 6 条 writer 单测 |
| **斜杠命令展开** | `meow-server/src/slash_commands.rs` + 接进 `POST /session/prompt`（在长度检查之前）：markdown 命令（`$ARGUMENTS` / 追加参数 / frontmatter）、插件命令 chip 首行保留、`prompt_submit` 钩子 | 19 条契约（未命中、大小写、多行、优先级、chip、异常路径） |
| **服务商热替换** | `meow-server/src/provider_registry.rs`（进程级注册表，启动由 `MEOWCODE_PROVIDERS` 播种）+ `routes_config_providers.rs`（`GET`/`PUT /config/providers`）+ `PUT /session/model` 同步注册表 | 4 条注册表单测（激活项回退顺序、空 `providerId` 保留旧选择、`fallbackIds` 链、`maxHops=0` 给一项）+ 3 条 payload/filter 单测 |
| **`ask_user` 交互链路** | `ask_broker.rs`（进程级挂起表）+ `core::turn` 的 `ask_user` 分支（emit 卡片 → 挂起 → 工具结果 `1. 问题 / → 答案`）+ `POST /session/answer` 送达 | 4 条 broker 单测（含中止释放、重复提交）、`answerText` 强制转换 7 条；**端到端回合录制仍未做** |
| **构建限流** | `meowcode-rs/.cargo/config.toml`（jobs=4 / debug=0 / incremental=false） | `target` 41 GB → 2.6 GB，单目标重建 54 s |

### 1.2.4 本轮（2026-12-11 后半程）：把「已实现但没读取方」补齐

四路并行（S20–S23）+ 主线程接线，目标是把「路由存在、行为没接」的洞补平。逐项：

| 能力 | 位置 | 证据 |
|---|---|---|
| **配置读取方（10 项）** | `settings_bridge.rs`（新）：memory / instructions / aux-model / agent-limits / web-options / proxy / speech-style / bot-contributor / provider-fallback / learning 的读取适配；`routes_prompt`（主路 + compact + side 三处指令开关）、`web_tools`、`routes_model_ops`、`turn_host` 的 transport 全部改读 `RuntimeSettings` | `settings_bridge` 10 条单测 + 10 条 PUT 后行为变化的集成 |
| **`task` 运行时装配** | `task_runtime.rs`（新）：档位 → `agent_profile_for`、并发上限 → `subagent_limit_for ?? maxSubagents`、角色提示词/白名单/审批档、`task` 定义三段改写（provider → budget → roles），插在 `run_command` 与 `update_plan` 之间；`routes_prompt` 的 `with_task_runtime` + `tool_catalog_with_task` | `tests/task_runtime.rs` 2 条（子会话落盘/头部/回执形状；`/review/start` 走真 reqwest 只发一次请求） |
| **`/review/start` 成功路径** | `routes_review.rs` 复用 `meow_core::turn::run_task_call`（`{description,prompt,agent_type:"reviewer",provider?}`），专用线程 + oneshot 规避 `SessionStore: !Send` | 同上；既有 `tests/review.rs` 9 条仍绿 |
| **插件创作三件套** | `tool_authoring.rs`（新）：`plugin_authoring_guide` / `create_skill` / `create_plugin` 定义逐字节 + 执行器（`meow-plugin::extensions` 落盘、超长输出 `truncate_with_spill`），接进 `HostToolRunner` 与只读门禁 | `tests/tool_authoring.rs` 7 条 |
| **`diagnostics` 工具** | `tool_misc` 的 LSP 分支（`meow-lsp` 专用线程桥）+ `with_lsp_diagnostics()`；**不是**读 `TraceRing`（那是 `/diagnostics/*` 路由的口径） | 工具定义与文案单测 |
| **`tool_search`** | `tool_misc` 的 MCP 委托（deferred 提升走 MCP 注册表；空表回 Node 原文） | 同上 |
| **`run_code`** | `meow-tool-exec::code_mode` 的沙箱接进 `tool_exec::run_code_tool`：读在沙箱内实现，写/命令按审批档桥回宿主（`auto`/`full` 桥接，`ask`/`read-only` 不桥接） | 2 条单测（auto 桥接落盘、read-only 拒绝、ask 只读子集） |
| **内置插件元数据与能力** | `builtin_meta.rs`：displayName / description / iconUrl + `toolNames` / `commandNames` / `hookEvents` / `commands`（`cc-hooks`）；电脑控制按 `MEOWCODE_COMPUTER_HOST` 收窄 | `/plugins` 双端逐字节；`tests/plugin_registry.rs` 键序断言 |
| **工具目录顺序** | 装配层：base → `admit` → MCP → 插件三件套（`runtime.ts:2193-2196`）；`/session/tools` 与 `/session/context` 用同一份 | `tests/session_runtime.rs` 目录顺序断言；对照 27/27 |
| **`bot-contributor` 热切换** | `meow-tool-exec::env` 的 `set_bot_hooks_override`（类型化、无 `set_var`）+ `PUT /config/bot-contributor` 与启动时推进；shell 与后台 job 两条路径共用 | `settings_bridge` 集成断言 + `env` 单测 |
| **设置单例可重读** | `RuntimeSettings::reseed_from_env()`：契约用例逐条切 env（Node 那边每个用例一个新进程） | `routes_batch2_contract` 的 `learning.items.disabled` |
| **`mtime` 舍入** | `meow-store::js::mtime_date_ms`（Node `Stats.mtime` 四舍五入）；`mtime_ms` 保留浮点语义给插件指纹 | `/rules` 双端逐字节 |

测试账（本轮实测）：`cargo test -p meow-server --lib` **275**；48 个集成目标全绿；`meow-core` 128 +
`meow-prompt` 38 + `meow-providers` 146；`meow-store` 121；`meow-tool-exec` 70；desktop vitest **578**；
`cargo fmt --all --check` 与 8 个 crate 的 `clippy -D warnings` 干净。

### 1.2.5 本轮（2026-12-11 晚）主线程补的

| 项 | 内容 | 验证 |
|---|---|---|
| `run_code` ask 审批桥 + 计划模式守卫 + 只读文案 | 事件出口（`approval_required` / `approval_resolved`，callId `${parentCallId}:host:${seq}`）、审批记录进会话日志、命令 policy / 删除确认 / 已记住审批 / auto 放行原因 / 拒绝文案；`ask` 档逐调用阻塞等 `POST /approval/response` | `approval_e2e.rs` 2 条（批准落盘 + 日志、拒绝不落盘）与 `tool_exec` 单测全绿 |
| 薄 Node 宿主桥 | Rust 主路经 stdin 拿到 Node 地址；`/plugins`、`/marketplace/mine`、插件运行态写路由、`mcp/authorize` 等原样转发；prompt 插件代码命令走 `/internal/command-resolve`；动态工具进目录、执行走 `/internal/tools/execute`；`requiresApproval` 与 `run_code` 同一个审批 broker | `node_peer_e2e.rs`（含只读拒绝与 fail-closed）；`server.plugins.test.ts` 新增 4 条内部接口用例；`rust-sidecar.test.ts` 38 条 |
| PDF 文本层 | `pdf-extract 0.12` 按页抽取并缓存，`HostToolRunner` 注入真引擎 | `cargo test -p meow-server pdf` 通过 |
| 图片缩图器 | `NativeShrinker`（`image`）复刻 `nativeImage`：1568 / 4MiB / 4 轮 / PNG→JPEG | `cargo test -p meow-tool-media native_shrink` 5 条 |
| 子 Agent 续聊 | `POST /session/subagents/{id}/prompt` 投递父会话 actor，`task mode=resume` 真实续聊 | `cargo test -p meow-server --test subagents` 契约不变通过 |
| magpie 覆盖层 | `provider_registry` 合并 `MEOWCODE_MAGPIE_FILE`，激活项不再静默回落 | `cargo test -p meow-server --test provider_magpie` |
| 会话列表缓存 | `Arc` 快照 + 目录指纹快路径，去掉并发串行化；实测 4.3k QPS / p50 4ms（Node 2–2.9k / 9ms） | `meow-store` 单测 + 基准 |
| 每条对话记住模型 | 新增 `GET /session/model`；只切服务商也落盘；回合按会话设置解析 provider/model/effort；切会话 UI 恢复 | `session_settings` 15 条 |
| ask_user 选项丢失 | Anthropic `content_block_start.input` 保留；兜底保留 options/descriptions | `ask_user_e2e` + 回放用例 |
| 停止中断流 | `CancelToken` 接到三处回合装配；中止立即断流并以 `aborted` 收尾（不再报 error） | `tests/session_abort.rs` |
| 首字 / 速度口径 | 首个增量计时 + decode 段分母，对齐 `agent-loop.ts` | `task_turn_contract` / `turn_contract` 通过 |
| Anthropic / Responses 流式 | 帧采集器补 `content_block_delta` / `response.*.delta` 映射（正文、思考、工具参数）；`TurnHost::live_events()` 每帧即时发布（此前攒到流结束统一 emit，任何协议都不流式） | `tests/prompt_anthropic.rs`（首个增量比结束早 ≥60ms） |
| `/session/model` 切模型 | `setModel` / `setActiveProvider` 都同步切运行时激活项（此前只切 provider 时仍用旧模型） | `tests/session_model_switch.rs` |
| 事件线上层 | `meow-events` 新增 `wire_shapes.rs`：按真实 emit 点的线上形状（四个错序事件 + `traceId` / side 的 `side` + 联合外的 `plugins_changed` / `workspace_changed`） | 47 条线上用例 + 12 个测试；`node scripts/rust-events-wire-contract.mjs check` 一致 |
| 循环护栏与预算 | `meow-loop`：`loop-guard` + `thinking-budget` + `turn-budget`（`output-budget` 复用 `meow-context`） | 265 条契约 + 21 个测试；`node scripts/rust-loop-contract.mjs check` 一致 |
| 缓存前缀诊断 | `meow-cache`：分段 → 指纹 → 变化原因的状态机（`note_request_start` / `report_usage` / `switch_session` / 原因覆盖） | 129 场景 / 576 步 + 原有 300 条；3 个测试 |
| 清理 | 删掉与 `meow-core` 重复的空骨架 `meow-agent-loop`（及其 workspace 成员）；修 `meow-context/tests/projection_edges.rs` 的一处 clippy 文档缩进告警 | `cargo fmt --all --check`、`clippy --workspace -D warnings` 干净 |

**待核对（可能与既有实现重复）**：`meow-loop` 与 `meow-core` 的 `guards.rs`（§2.4.1 已记「循环护栏已接」）、
`meow-cache` 与 `meow-context` 的 `prefix.rs`（§1.2.3 已有 `PrefixSnapshot` / `diffPrefix`）、
`meow-events` 的 `wire_shapes.rs` 与 §1.2.1 用真实回合契约改写的线上形状——三处都各自带契约且测试全绿，
但**是否重复需要人工判定**，重复的应择一保留。

**删源进度（2026-12-12）**：批次 0 已提交（meowcode-rs/fixtures/scripts/侧车/CI）；批次 1（4 个死代码文件）已删；批次 2（import / marketplace community·thirdparty / rewind 四模块 3,488 行 + server.ts 分支）代码已删，默认档已切 strict；批次 3 已落：动态工具注册表抽到 `plugins/dynamic-tools`，strict fork 薄宿主 `dist/plugin-host/main.js`。**批次 4/5 同步完成**：`runtime.ts`、`agent-loop.ts`、provider 栈、`tools.ts`、B2 agent 树、`server.ts` 全部删除；Node 只剩薄插件宿主 + 桌面端。全量 vitest 891/891、桌面 typecheck 通过、宿主探针端点全通。**批次 6 共享件已搬迁**：stage/reasoning 进 `desktop/src/lib`，ui-slots 进 `src/plugin-host/support`（宿主与渲染层共用），`src/agent` 目录已删除，`src/` 只剩 `plugin-host` / `plugins` / `server`。剩真机 strict 冒烟与打包冒烟。

> **2026-12-12 收口闸门已全部通过**：全量 `cargo test --workspace` 0 失败、`cargo clippy --workspace --all-targets -- -D warnings`
> 干净、`cargo fmt --all --check` 干净、`pnpm test` 全绿。之后动 Node 源码前仍建议再跑一遍全量。

### 1.3 跨进程与桌面端接线

- **失效钩子四类**：`instructions_changed` / `harness_changed` / `plugins_changed` / `git_changed`，
  Rust 写 stdout → 侧车原样转发 → 主进程 `serverProcess.send()` → Node 执行 handler。
- **query token**：`/session/asset`、`/workspace/stream` 两条精确路径与 `/plugin-ui/` 前缀接受 `?token=`（其余路径不认）。
- **资产基址**：`meow:asset-base` 返回 `serverUrl`（Node，plugin-ui 用）与 `assetServerUrl`（旁路优先，图片/视频用）。
- **当前工作区**：`meow_store::active_cwd` 复刻 Node 启动回落（`state.json` 不可用 → 工作区里最近更新的会话），
  规则 / 架构图 / Git / 资源流 / 工作区五条路由族统一使用。
- **进程模型**：旁路与 Node 并行拉起、共用 cwd、就绪后崩溃按 1s / 2s / 4s 退避重启三次。

### 1.4 防漂移体系

1. 类型层：`meow-protocol` 的 ts-rs / JSON Schema 快照 + `bindings/parity.ts` 双向同形断言。
2. 契约层：每条路由 / 模块都有 Node 录制 fixtures；写路由比文件树与逐帧钩子，资源比逐字节 body，
   Git 用「动作 + 紧随其后的 status/diff」钉盘上效果。
3. 真实数据：`scripts/rust-parity.mjs` 对真实会话做双端逐字段对照。

## 二、未完成

### 2.1 宿主（TurnHost）能力缺口

回合循环、工具面、队列、恢复、压缩、沙箱逃逸、后台任务都已接进 `meow-server`；命令、job、git、
记忆、会话检索、媒体、网络、`ask_user`、`update_plan` 这些工具都有执行器了（可发工具 11 → 25）。
2026-12-11 又补了指令装配、provider 热替换、诊断写入侧、斜杠命令与 `promptTooLarge`。
**真正挡住「切主路」的是下面这几项**，按影响从大到小：

| 缺口 | 现状 | 影响 |
|---|---|---|
| ~~**指令装配**~~ ✅ | `routes_prompt::system_messages` = 基线 + 指令段 + 增量段；指令段走 `load_workspace_instructions`（AGENTS / CLAUDE / 规则 / `@`引用 / 祖先 / 记忆 / 技能索引），内置技能根读 `MEOWCODE_MARKETPLACE_DIR` | 已接；**每回合重读**（Node 是每回合 stat + 变化才重载），语义正确、IO 略多 |
| ~~**provider 热更新**~~ ✅ | `provider_registry` 是唯一状态源（启动由 env 播种），`PUT /config/providers` 与 `PUT /session/model` 都改写它，回合 / `/session/context` / 辅助任务 / `git commit-message` 全部读它 | 已接（`PUT /config/providers` 的路由侧契约仍待补） |
| **运行态副作用（model / mode / permissions）** | 六条设置路由只写盘（键序已对齐），`refreshHarness` / `rebuildToolCatalog` / 插件 hook 没有等价物 | 写盘成功但运行时不变，接管会出现「200 但没生效」 |
| ~~**诊断写入侧**~~ ✅ | `diagnostics_writer` 挂在宿主的 `emit` / `client` / 回合起止上 | 已接 |
| **压缩预热的生成端** | 只能消费已就绪的 `WarmupCompaction`；`maybeStartCompactionWarmup`（阈值、熔断、aux provider、`compaction_warmup` 事件）没接 | 溢出时少一档「零模型调用」的快速恢复 |
| ~~**`promptTooLarge`**~~ ✅ | `prompt_too_large` 用 Node 同一套 `estimateMessageTokens` + `clampOutputTokens`，在入口 413 | 已接 |
| ~~**斜杠命令 / 插件 `prompt_submit`**~~ ✅ | `slash_commands::expand_prompt` 接进 prompt 入口（markdown 命令 + chip + 钩子）；插件**代码**命令仍需 JS 宿主，`NoPluginCommands` 永远未命中 | 已接（markdown 部分） |
| ~~**`ask_user` 交互链路**~~ ✅ | `ask_broker` 挂起表 + 回合的 `ask_user` 分支 + `POST /session/answer`；中止按空答案收尾 | 已接；端到端回合录制待补 |
| ~~**`task` 的运行时装配**~~ ✅ | `task_runtime::production` 按会话档位装配，`routes_prompt` 接 `with_task_runtime` + `tool_catalog_with_task` | 已接；子 Agent / reviewer / lane 可用 |
| ~~**`/review/start` 的 reviewer 子 Agent**~~ ✅ | 成功路径走 `meow_core::turn::run_task_call` 真派发，回 `{ok, output}` | 已接 |
| **`run_code` 的桥接面** | 沙箱可用；`auto`/`full` 桥回宿主写/命令；**计划模式守卫已补**（`run_code_tool_in_mode`：只放行 `<workspace>/plans/` 内的写、命令一律拒绝，文案逐字复刻 `planModeRejection`；`HostToolRunner::with_chat_mode` 已在 `routes_prompt` / `session_actor` / `routes_side_write` 三个入口接会话最后一条 `session_settings.mode`）；`read-only` 已改成逐调用回 Node 文案 `Tool X blocked: the session is in read-only mode.`；**`ask` 仍不桥接**——审批基础设施可复用（`approvals::shared()` + `InteractiveApproval`），但还缺四块：runner 没有事件出口（emit 不了 `approval_required` / `approval_resolved`）、审批条目没 append 进会话日志、Node 的 callId 方案 `${parentCallId}:host:${seq}`、门禁链（diff 预览 / 命令风险 / policy / 已记住审批 / auto 原因 / 拒绝文案） | `ask` 会话里 `run_code` 仍只能跑只读子集；计划模式已拦 |
| **插件启用态与命令** | `/plugins` 从磁盘重扫；`POST /plugins/disabled` 只改 Node 内存，jiti 执行没有等价物 | 开关插件后旁路看不到新状态 |
| **PDF 文本层 / 图片缩图器** | 工作区没有 pdfjs 等价 crate；缩图器由桌面端 `nativeImage` 注入 | PDF 内容读不到（回明确文案），超限图片走降级 |
| ~~**侧栏运行时（`/side/*` 写侧）**~~ ✅ | `routes_side_write.rs`：侧栏自有会话文件（`sessions/side`）、队列、回合线程、审批与压缩；14 条路由都有实现 | 已接；侧栏回合事件与主路共用 `/event`（Node 没有独立的 `/side/event`） |

### 2.2 回合编排的剩余语义

已经接进 `turn.rs` 的：上下文治理（投影 / 滞回裁剪 / 三级压缩 + 预热采纳）、循环护栏（token 预算、
缓存折算、A-B 横跳、同参死循环硬阻断）、治理（`admit` 门禁 + 子 Agent 门 + frontier 尾注）、
`task` 子 Agent 派发与查询回执、中断恢复（actor 起会话时先收尾半截回合）、沙箱逃逸重试、
后台 job、溢出降级四档（stage 0 预热 → 0.5 投影 → 1 抽尾 → 2 纪要 → 3 全量）。

还差的语义：

- **压缩预热的生成端**（见 2.1）：只消费不生产。
- **`resume` 的边界**：`recover_host_session` 覆盖流中断 / 工具未闭合 / 审批未决 / 压缩未完成，
  但「上一回合的 `task` 子 Agent 还在跑」这类跨进程状态没有恢复入口。
- **工具入参门禁**：Node 在 dispatch 前统一 `validateToolInput`（非法 JSON / 非对象回
  `formatToolRejection`），Rust 各 runner 各自「当空对象」。
- ~~**`update_plan` 的落盘**~~ ✅：`validatePlanInput` / `appendPlan` / `plan_updated` 已接（`core::turn` 的虚工具分支）。
- **`git` 写 action 的审批**：Node 的 `requiresApproval` 含 `gitMutating`，Rust 的
  `APPROVAL_TOOLS` 不含 `git`（`meow-tool-misc` 已导出两个谓词，缺调用点）。

### 2.3 路由（148 条路径：已接管 71 / 已实现未接管 76 / 未实现 1 / 不迁 0）

> 2026-12-11 复核（`C:/Users/MuLiu/.capy/work` 的记账脚本已改为扫全部 `routes_*.rs`）：
> Node 侧 148 条路径 / 170 个方法分支，Rust 侧 **147 条路径 / 169 个分支**全部有实现；
> 唯一缺口是 `POST /plugins/{id}/rpc`——它在 Node 进程内执行插件 JS，Rust 没有 JS 宿主。
> 旁路表仍是 71 条路径 / 80 个分支：新实现的这批（`/config/*` 17、插件运行态 9、
> 会话补漏 5、侧栏写侧 14、`config/hooks` 1…）都**刻意没接管**，原因见下面的 (b)。

口径：`src/server/server.ts` 只有一条分派链（`pathname` + `request.method`，末尾
`No route for <METHOD> <path>` 兜底），按括号平衡逐条解析后去重得到 **148 条路径 / 170 个方法分支**
（140 条 `pathname === "…"` 字面量 + 1 条前缀 `/plugin-ui/*` + 7 条带参路由：`/plugins/{id}/{rpc,storage,ui-error}`、
`/session/subagents/{id}/{messages,abort,prompt,steer}`；`/git/*` 与 `/plugin-ui/*` 的 `startsWith` 只是分组守卫，不单独计一条）。
Rust 侧由 `extract-rust-routes` 扫 `lib.rs` 与**全部** `routes_*.rs` 提取，共
**147 条路径 / 169 个分支**；旁路表 `desktop/rust-sidecar.cjs` 的 `SIDECAR_ROUTES` 为
**71 条路径 / 80 个分支**。三份数据逐条对齐的结果：

- 旁路表里的 80 个分支在 Rust **全部有实现**（缺口 0）；
- Rust **没有**任何 Node 不存在的路由（多余 0）；
- 71 条路径的每个方法都在旁路表里（没有「只接管一半」的路由）。

`/plugin-ui/*` 是三处形状不同的一条路由：Node 是 `startsWith("/plugin-ui/")` 前缀守卫、Rust 是
`routes_plugins.rs` 里两条 `any` 注册（`/plugin-ui/{*rest}` 与 `/plugin-ui/`）、旁路表是
`prefix: true` + `method: "*"` 的条目（Node 那个分支不判方法，所以匹配器也放了任意方法通过）。
记账脚本把这三种写法折算成同一个 key `/plugin-ui/`（`~/.capy/work/build-routes-json.cjs`）。

| 状态 | 路径 | 方法分支 | 剩余 |
|---|---|---|---|
| 已接管（命中旁路表，且 Rust 有实现） | 72 | 83 | — |
| 已实现未接管（Rust 写完，旁路表刻意没加） | 34 | 35 | 34 |
| 未实现（含 `/config/*` 16 条） | 33 | 44 | 33 |
| 不迁（明确不迁，理由见 2.5） | 10 | 12 | 10 |
| **合计（Node 现役）** | **148** | **170** | **67** |

按家族的分布（「路径」按去重后的 pathname 计，一个路径多个方法只算一条）：

| 家族 | 路径 | 已接管 | 已实现未接管 | 未实现 | 不迁 |
|---|---|---|---|---|---|
| 会话主路（读投影 / 写 / 回滚 / 审批） | 39 | 15 | 21 | 3 | — |
| 侧栏 `/side/*` | 16 | 3 | — | 13 | — |
| 子 Agent | 4 | — | 4 | — | — |
| 记忆 / 规则 / 技能 / Hooks / 角色 | 7 | 7 | — | — | — |
| 学习 | 5 | 3 | 2 | — | — |
| 架构图 | 5 | 5 | — | — | — |
| 市场 `/marketplace/*` | 15 | 14 | — | 1 | — |
| 导入 | 4 | 4 | — | — | — |
| Git | 14 | 14 | — | — | — |
| 工作区文件 | 4 | 3 | — | — | 1 |
| 资源流 | 2 | 2 | — | — | — |
| 插件面板与插件管理 | 11 | 1 | 2 | — | 8 |
| 配置 `/config/*` | 16 | — | — | 16 | — |
| 诊断与其它单点 | 4 | — | 3 | — | 1 |
| 健康与 SSE | 2 | — | 2 | — | — |
| **合计（2026-12-06）** | **148** | **71** | **34** | **33** | **10** |
| **合计（2026-12-11）** | **148** | **72** | **76** | **1** | **0** |

**2026-12-11 的变动（接管）**：`desktop/rust-sidecar.cjs` 的主路开关已改为默认接管整张表
（默认 `strict`：整表给 Rust、不回落；显式 `graceful`：旁路起不来回落 Node）。只有 `POST /plugins/{id}/rpc`
与 CORS 预检留给 Node。下表是 `off` 档（旧旁路）的逐条账目，仍有效；接管后的验收见
`node scripts/rust-dev-parity.mjs`（27/27）与 `node scripts/rust-main-path-smoke.mjs`（35/35）。

**2026-12-11 的变动**：只剩 `POST /plugins/{id}/rpc` 未实现（需要 JS 宿主，见 (c)）；
上一版列在「不迁」的 10 条路径本轮全部补齐（插件注册表 / workspace/files / provider/models）；
旁路表本轮加了 `/plugins/{id}/storage` 的 GET/POST/DELETE（纯磁盘），72 条路径 / 83 个分支。
「已实现未接管」涨到 76 条是因为宿主能力补齐后**旁路表仍未动**——分家问题要等主路开关。

**2026-12-06 的差异**：这一轮的账目变动全部来自新落地/新接线的路由，不是口径漂移——
Node 侧仍是 148 / 170（140 条 `pathname ===` 字面量 + 7 条带参路由 + 1 条前缀 `/plugin-ui/*`），
Rust 侧从 86 条路径涨到 **105 条**（新增 `routes_{session_manage,session_runtime,session_settings,diagnostics,review,plugin_registry,model_ops}.rs`
七个模块 + lib.rs 里的 `job`/`plugins`/`marketplace/mine` 等直挂路由），所以「已实现未接管」从 15 涨到 34、
「未实现」从 50 降到 33。三条历史旧错（142→148、81→85、60/159 与 142/81 自相矛盾）已在 2026-12-06 那轮纠正，
本轮不再重复。

### 2.3.1 `/config/*` 整族的结论：**不能单独迁读类**

2026-12-06 逐条核对（**16 条路径 / 26 个方法分支**）：没有一条是纯磁盘。全部读 Node 进程的模块变量或
`runtime` 内存态；多数 `PUT` 还要把新值推给前台 / 侧栏 / 后台所有存活 runtime，`proxy` 与
`bot-contributor` 则直接改本进程 env：

| 路由 | `server.ts` | 依赖的进程内存态 |
|---|---|---|
| `GET /config/providers` | 4629 | `runtime.providersConfig` / `runtime.activeProviderId`，还有 `planFallbacks` 现算的故障转移链 |
| `PUT /config/providers` | 4675 | 改 `runtime.providersConfig` 并热更所有 runtime |
| `GET /config/memory` | 4708 | 模块变量 `memoryEnabled` |
| `PUT /config/memory` | 4715 | `memoryEnabled` + 所有 runtime |
| `GET /config/memory-extraction` | 4708 | 同一个 `memoryEnabled`（同一分支） |
| `PUT /config/memory-extraction` | 4715 | 同上 |
| `GET /config/learning` | 4734 | 模块变量 `learningEnabled` |
| `PUT /config/learning` | 4738 | `learningEnabled` + 前台 / 侧栏 / 后台 runtime |
| `GET /config/provider-fallback` | 4754 | 模块变量 `providerFallbackEnabled` |
| `PUT /config/provider-fallback` | 4758 | `providerFallbackEnabled` + 所有 runtime |
| `GET /config/aux-model` | 4775 | 模块变量 `auxProviderId` |
| `PUT /config/aux-model` | 4779 | `auxProviderId` + `runtime.setAuxProvider` 全实例 |
| `PUT /config/agent-limits` | 4798 | `subagentLimitOverrides` + 各 runtime 的并行子 Agent 上限 |
| `PUT /config/web-options` | 4810 | `runtime.webConfig`（`deepseekApiKey` 只留内存、不回显） |
| `PUT /config/bot-contributor` | 4833 | `setBotContributorEnabled` 改本进程 env，下次 git 提交即生效 |
| `GET /config/proxy` | 4840 | 模块变量 `proxyConfig` |
| `PUT /config/proxy` | 4844 | `proxyConfig`，下一次对外请求即生效 |
| `POST /config/hooks` | 3891 | 只热更新本进程 env（插件执行时读 env） |
| `GET /config/instructions` | 4906 | 模块变量 `instructionSettings` |
| `PUT /config/instructions` | 4910 | `instructionSettings` + 前台 / 侧栏 / 后台 runtime |
| `GET /config/speech-style` | 4947 | 模块变量 `speechStyle` |
| `PUT /config/speech-style` | 4951 | `speechStyle` + 前台 / 侧栏 / 后台 runtime |
| `GET /config/sandbox` | 4975 | `getSandboxSettings()` 单例 + `process.platform` + 当前 workspace |
| `PUT /config/sandbox` | 4984 | 沙箱单例：先 probe 再落配置 |
| `POST /config/sandbox/probe` | 5072 | 沙箱单例 + 当前 workspace |
| `POST /config/sandbox/revoke` | 5081 | 沙箱单例 + 当前 workspace |

所以「先接 GET」这条路是错的：同一进程里 `GET /config/memory` → `{enabled:true}`，`PUT {enabled:false}`
后 Node 再 GET 是 `{enabled:false}`，而 Rust 旁路是另一个进程、共用启动 env，会一直返回 `{enabled:true}`。
Node 自己的测试（`src/server/server.plugins.test.ts:199`）也断言 `GET /hooks/config` 立即反映
`POST /config/hooks`——一旦拆开就破。

结论：这一族要么整套搬「配置中心」（一个两端共享的配置文件 + 变更通知），要么留在 Node 到最后。
桌面端还有两处直连 Node 的推流（`desktop/main.cjs:3551` 的 `pushProviders`、`:3636` 的 `pushHooksConfig`），
即便旁路接管也绕不开。

### 2.3.2 逐条清单（`/config/*` 之外 132 条路径）

/config/*` 的 26 个分支见 2.3.1，下表是其它的 132 条：已接管 71 + 已实现未接管 34 + 未实现 33 + 不迁 10。

#### (a) 已接管：71 条路径 / 79 个方法分支

这些请求命中 `SIDECAR_ROUTES` 就优先给 Rust，旁路没就绪时按 `MEOWCODE_SIDECAR_PRIMARY` 决定回落 Node 还是 502。

**会话只读（3 条）**：只服务当前会话；带 `sessionId` 的查询留在 Node（旁路表 `unless`）

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /sessions` | 2035 | 已接管 |
| `GET /sessions/search` | 2041 | 已接管 |
| `GET /session/messages` | 2464 | 已接管 |

**会话只读投影（3 条）**：重新解析 `state.json` 指向的会话文件

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /session/plan` | 1397 | 已接管 |
| `GET /session/checkpoints` | 2346 | 已接管 |
| `GET /session/changes` | 1517 | 已接管 |

**会话写（4 条）**：中止旗标 / 改标题 / 丢弃排队消息 / 三种导出格式

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `PUT /session/title` | 2028 | 已接管 |
| `POST /session/abort` | 3347 | 已接管 |
| `POST /session/recovered/discard` | 3303 | 已接管 |
| `POST /session/export` | 2760 | 已接管 |

**回滚（3 条）**：`meow-snapshot`；派生会话、assets 复制、`state.json` 切换按 Node 口径落盘

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `POST /session/rewind` | 2498 | 已接管 |
| `GET /session/rewind/undoable` | 2646 | 已接管 |
| `POST /session/rewind/undo` | 2667 | 已接管 |

**交互审批（2 条路径 / 3 个分支）**：Rust 挂起表结算；新增规则仍走 Node 审批流程

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `POST /approval/response` | 3384 | 已接管 |
| `GET /approval-rules` | 3418 | 已接管 |
| `DELETE /approval-rules` | 3418 | 已接管 |

**侧栏只读（3 条）**：只按 `sessions/side` + 独立指针重放

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /side/session` | 5168 | 已接管 |
| `GET /side/session/messages` | 5189 | 已接管 |
| `POST /side/session/recovered/discard` | 5314 | 已接管 |

**跨会话记忆（2 条路径 / 5 个分支）**：只碰磁盘与 env，含 `MEMORY.md` 索引同步

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /memory` | 5432 | 已接管 |
| `DELETE /memory` | 5443 | 已接管 |
| `GET /memory/file` | 5456 | 已接管 |
| `PUT /memory/file` | 5483 | 已接管 |
| `DELETE /memory/file` | 5506 | 已接管 |

**项目规则（2 条路径 / 4 个分支）**：写完发 hook 帧让 Node 失效指令缓存

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /rules` | 5529 | 已接管 |
| `GET /rules/file` | 5536 | 已接管 |
| `PUT /rules/file` | 5558 | 已接管 |
| `DELETE /rules/file` | 5588 | 已接管 |

**技能发现（1 条）**：ICU4X 复刻 `localeCompare(…, "en")`

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /skills` | 4020 | 已接管 |

**Hooks 摘要（1 条）**：只读三层 settings.json + env

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /hooks/config` | 3917 | 已接管 |

**角色注册表（1 条）**：纯静态载荷

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /agent-definitions` | 3478 | 已接管 |

**学习产物（3 条）**：只读写两层学习根；`consolidate` 要调模型，留 Node

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /learning/items` | 4860 | 已接管 |
| `POST /learning/skill` | 4870 | 已接管 |
| `POST /learning/clear` | 4893 | 已接管 |

**插件面板（1 条）**：`routes_plugins.rs` 按插件注册表解析 ui 目录；Node 该分支不判方法，OPTIONS 预检回 204

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /plugin-ui/` | 3844 | 已接管 |

**架构图（5 条路径 / 6 个分支）**：读写全接管；只有保存当前档位的图才发 `harness_changed`

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /harness` | 3516 | 已接管 |
| `PUT /harness` | 3547 | 已接管 |
| `GET /harness/list` | 3584 | 已接管 |
| `POST /harness/create` | 3595 | 已接管 |
| `POST /harness/rename` | 3624 | 已接管 |
| `DELETE /harness/architecture` | 3649 | 已接管 |

**市场读（6 条）**：官方 / 社区 / 第三方来源的列表与详情

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /marketplace` | 4190 | 已接管 |
| `GET /marketplace/detail` | 4197 | 已接管 |
| `GET /marketplace/community` | 4298 | 已接管 |
| `GET /marketplace/community/detail` | 4317 | 已接管 |
| `GET /marketplace/thirdparty` | 4366 | 已接管 |
| `GET /marketplace/thirdparty/detail` | 4405 | 已接管 |

**市场写（8 条）**：落盘，`plugins_changed` 只在 Node 真会重载时发

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `POST /marketplace/install` | 4235 | 已接管 |
| `POST /marketplace/uninstall` | 4266 | 已接管 |
| `POST /marketplace/community/install` | 4341 | 已接管 |
| `POST /marketplace/thirdparty/install` | 4421 | 已接管 |
| `POST /marketplace/manual/import` | 4474 | 已接管 |
| `POST /marketplace/manual/mcp` | 4499 | 已接管 |
| `POST /marketplace/manual/mcp-toggle` | 4531 | 已接管 |
| `POST /marketplace/mcp/remove` | 4566 | 已接管 |

**导入（4 条）**：写完发 `plugins_changed` / `instructions_changed`

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /import/sources` | 3941 | 已接管 |
| `POST /import/plan` | 3945 | 已接管 |
| `POST /import/apply-one` | 3962 | 已接管 |
| `POST /import/apply` | 4001 | 已接管 |

**Git（14 条路径 / 15 个分支）**：写成功发 `git_changed` 钩子帧，由 Node 广播 SSE

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /git/status` | 1791 | 已接管 |
| `GET /git/diff` | 1796 | 已接管 |
| `POST /git/stage` | 1815 | 已接管 |
| `POST /git/unstage` | 1825 | 已接管 |
| `POST /git/discard` | 1834 | 已接管 |
| `POST /git/commit` | 1842 | 已接管 |
| `GET /git/commit` | 1904 | 已接管 |
| `GET /git/branches` | 1854 | 已接管 |
| `POST /git/branches/switch` | 1859 | 已接管 |
| `POST /git/branches/create` | 1879 | 已接管 |
| `GET /git/log` | 1894 | 已接管 |
| `POST /git/pull` | 1914 | 已接管 |
| `POST /git/push` | 1921 | 已接管 |
| `POST /git/resolve` | 1932 | 已接管 |
| `POST /git/commit-message` | 1950 | 已接管 |

**资源流（2 条）**：query token 直连；视频 Range 全怪癖对齐

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /session/asset` | 1986 | 已接管 |
| `GET /workspace/stream` | 1716 | 已接管 |

**工作区文件（3 条）**：目录排序、1MB / 20MB 上限、NUL 嗅探

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /workspace/dir` | 1596 | 已接管 |
| `GET /workspace/file` | 1632 | 已接管 |
| `GET /workspace/raw` | 1673 | 已接管 |


#### (b) 已实现未接管：76 条路径 / 90 个方法分支

Rust 侧路由、契约与测试都在，只是旁路表**刻意没加**。共同点是跨进程状态对不上：回合、SSE 广播、
活跃子 Agent 表、队列、插件注册表与运行态热更新都在 Node 进程里，接了就会出现「会话在两个进程间分家」、
「事件流分叉」或「写盘成功但运行时没跟着变」。

2026-12-11 新增的一批（67 条路径）把「宿主能力」补齐了，但**分家问题没变**：
- `/config/*` 17 条：读写的是 **Rust 的** `RuntimeSettings`。Node 的 runtime 有自己的副本，
  接管后设置页改的是 Rust，Node 跑的回合不跟着变——要等主路开关打开后才该接管。
- 插件运行态 9 条：`/plugins/disabled`、`/plugins/reload`、`/plugins/mcp-credentials` 的
  副作用只作用于 Rust 进程（Node 的 jiti 执行与 MCP 子进程不动）；`/plugins/{id}/storage`
  是纯磁盘、可以单独接管，但和 `/plugins/{id}/rpc` 成对使用，先留着一起切。
- 侧栏写侧 14 条：侧栏有独立的会话文件、队列与 actor，事件和主路共用 `/event`；
  Rust 侧已能跑侧栏回合（见 `routes_side_write.rs` 的模块文档），但事件流仍在 Node。
- `GET /session`、`POST /session/compact`、`POST /session/checkpoints/restore`、
  `POST /provider/models`、`GET /workspace/files`：前三条要活跃 runtime 的压缩闸门/快照栈，
  后两条是纯读（`/workspace/files` 依赖 `MEOWCODE_RIPGREP_PATH`），随主路一起切。
- `POST /config/hooks`：Rust 侧只改自己的 env，Node 的 hook 执行器不会重载。

**会话写（Rust 已实现、旁路未接）（9 条）**：Rust 侧有 actor、挂起表与队列，但下一轮回合与 SSE 广播仍在 Node：接管会让请求落到的会话和正在跑的回合分家，`/event` 也会分叉

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `POST /session/prompt` | 3082 | 已实现未接管 |
| `POST /session/new` | 2968 | 已实现未接管 |
| `POST /session/switch` | 3063 | 已实现未接管 |
| `PUT /sessions/title` | 2083 | 已实现未接管 |
| `POST /session/answer` | 3364 | 已实现未接管 |
| `POST /session/queue/remove` | 3214 | 已实现未接管 |
| `POST /session/queue/reorder` | 3238 | 已实现未接管 |
| `POST /session/queue/edit` | 3274 | 已实现未接管 |
| `POST /session/steer` | 3318 | 已实现未接管 |

**子 Agent（4 条）**：同上：要活跃子 Agent 表，旁路接管只能拿到错误的成功回执或状态

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /session/subagents/{id}/messages` | 2826 | 已实现未接管 |
| `POST /session/subagents/{id}/abort` | 2894 | 已实现未接管 |
| `POST /session/subagents/{id}/prompt` | 2910 | 已实现未接管 |
| `POST /session/subagents/{id}/steer` | 2939 | 已实现未接管 |

**健康与 SSE（2 条）**：`/event` 的广播客户端集合在 Node 进程里；`/global/health` 是桌面端探活，跟着主服务走

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /global/health` | 1278 | 已实现未接管 |
| `GET /event` | 1283 | 已实现未接管 |

**会话运行态与设置（Rust 已实现、旁路未接）（8 条路径 / 9 个分支）**：写盘已对齐（键序逐字节），但 Node 的运行时副作用（切换 provider / 建工具目录 / refreshHarness / 插件 hook）在 Rust 还没有等价物：接管会 200 但不生效

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /session/context` | 1404 | 已实现未接管 |
| `GET /session/tools` | 1448 | 已实现未接管 |
| `POST /session/checkpoint` | 2352 | 已实现未接管 |
| `PUT /session/model` | 5123 | 已实现未接管 |
| `PUT /session/mode` | 3670 | 已实现未接管 |
| `PUT /session/permissions` | 3456 | 已实现未接管 |
| `GET /session/permissions` | 3472 | 已实现未接管 |
| `PUT /session/agent-profile` | 3687 | 已实现未接管 |
| `PUT /session/architecture` | 3704 | 已实现未接管 |

**会话目录（Rust 已实现、旁路未接）（2 条）**：分支 / 删除要 Node 先放手文件句柄（Windows 上会 EPERM）；`switchSession` 的插件 hook 也还在 Node

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `POST /sessions/branch` | 2217 | 已实现未接管 |
| `POST /sessions/delete` | 2122 | 已实现未接管 |

**一次性模型调用（Rust 已实现、旁路未接）（2 条）**：请求体与 Node 录制逐字节一致（有契约守着）；运行时判据（`isRunning` / `compacting`）在 Rust 只能看盘

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `POST /session/suggestion` | 3198 | 已实现未接管 |
| `POST /prompt/polish` | 4588 | 已实现未接管 |

**诊断（Rust 已实现、旁路未接）（3 条）**：三条读进程内环形缓冲；`TraceRing` 还没有写入方，接管会看到空 trace

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `GET /diagnostics/summary` | 1410 | 已实现未接管 |
| `GET /diagnostics/traces` | 1422 | 已实现未接管 |
| `GET /diagnostics/prompt` | 1435 | 已实现未接管 |

**单点补齐（Rust 已实现、旁路未接）（2 条）**：请求形状与 Node 录制逐字节一致；review 的 reviewer 子 Agent、学习归纳的调度在 Rust 还没有生产装配

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `POST /review/start` | 1461 | 已实现未接管 |
| `POST /learning/consolidate` | 4899 | 已实现未接管 |


#### (c) 未实现：1 条路径 / 1 个方法分支

| 路由 | `server.ts` | 状态 |
|---|---|---|
| `POST /plugins/{id}/rpc` | 3738 | 不迁（需要 JS 宿主） |

它在 Node 进程内用 jiti 执行插件代码（`pluginSystem.registry.getRpc(...)`），Rust 侧没有 JS
运行时。可选路径只有两条：内嵌 `deno_core`/`quickjs`（要连插件 SDK、`api.fetch`、storage、
UI 通道一起重做），或保留 Node 里的执行器并把 rpc 转回去（等于这条路由永远在 Node）。
现阶段先留在 Node，插件其余八条（storage / ui-error / disabled / reload / mcp-*）已迁。

#### (d) 不迁：0 条路径

原先列在这里的 `GET /plugins`、`GET /marketplace/mine`、插件 storage / ui-error /
disabled / reload / mcp-*、`GET /workspace/files`、`POST /provider/models` 都已在
2026-12-11 补齐（见 (b)）；唯一仍留在 Node 的 `POST /plugins/{id}/rpc` 记在 (c)。

#### 计数核对

71（已接管）+ 76（已实现未接管）+ 1（不迁，rpc）= 148 条路径；
79 + 90 + 1 = 170 个方法分支。Rust 侧实际实现 147 条路径 / 169 个分支（缺 rpc）。

### 2.4 插件系统

- **只读层已有**（`meow-plugin`：清单、扫描、启用状态、贡献项、扩展面数据）。
- **写路径未做**：安装 / 卸载 / MCP 管理 / `/marketplace/mine` / `/hooks/config`。插件面板静态资源（`/plugin-ui/*`）已迁。
- **插件执行宿主没有 Rust 等价**：Node 用 jiti / ESM 跑 JS 插件，且 `plugins/registry.ts` 反向依赖
  `src/agent/tools.ts`。删源计划因此把终点定成「Rust 服务端 + 薄 Node 插件宿主 + Electron 主进程」。

### 2.4.1 还没接线的成品（引擎已就绪，缺调用点）

这些不是「没写」，而是「写好但没接到线上」，按依赖顺序：

> 治理（workflow）已在 2026-12-06 接进生产宿主：`ServerTurnHost::with_governance` + `routes_prompt`
> 的会话线程持有跨回合的 `Governance`（模式 `goal`、chat mode 与架构图从 `session_settings` 恢复、
> 已完成的 run 在新回合清空）。`admit` 定义进工具目录，goal 会话里变更类工具在 admit 前被拦。
> 契约：`meow-core/tests/admit_definition.rs`（定义逐字节）、`meow-server/tests/prompt_governance.rs`
> （HTTP 全链路：拦截 → admit → 放行 → 跨回合续存）、`routes_prompt` 单测（settings 恢复 / 重新武装）。
> 已知偏差：架构图只在会话线程首次起回合时装载，之后 `PUT /harness` 的改动不热生效。

| 缺口 | 现状 | 下一步 |
|---|---|---|
| ~~`run_command` 的沙箱逃逸重试~~ | **已接**（2026-12-06）：`meow-core/src/sandbox_escape.rs` + 回合循环 `Approved` 分支 + `ToolRunner::execute_sandbox_override` | 真实沙箱拒绝下的端到端契约还没录（纯流程 9 条单测已绿） |
| MCP 工具只读判定 | `HostToolRunner` 已按 `readOnlyHint` 分类 | 多 server 并发连接、断线摘除的契约还没录 |
| ~~后台 `job` 工具族~~ | **已接**（2026-12-06）：`HostToolRunner` 挂 `LocalJobManager`，`background=true` 与 `job` 工具都走它 | PTY 档（桌面 job-host 的 `resize`）仍只有本地管道实现 |
| `browser_*` / `computer_*` | **不迁**（见 2.5） | 桌面端 Electron 提供，Rust 只该做 HTTP 客户端 |
| 压缩的前三档降级（0.5 投影 / 1 抽尾 / 2 工具纪要） | 只实现 stage 3 全量压缩 | Node 的梯子逐档移植 |
| 压缩熔断与三条 context note | 未接 | 失败计数 / 10 分钟冷却 / 计划快照 note |
| `queued_prompt` 落盘与重启恢复 | actor 队列只在内存 | 投递时写条目、开始时删条目、启动重投 |
| 循环护栏 | **已接**（`guards.rs` + `turn.rs`，23 条契约） | 剩断流重连退避与空响应收尾；轮次上限 Node 也没有（不设） |
| `usageAnchor` 的清除 | 用「不可用锚点 (0,0)」等价表达 | 给 `TurnGovernance` 加 clear 接口 |
| `task` 的 background / resume / fork / wait 分支 | `list` 已接（读会话里的 `subagent` 条目）；其余回「不支持」回执 | 需要活跃子 Agent 管理器（后台派发 / 等待 / 打断 / 停止）与子会话续跑 |

### 2.5 明确不迁 / 暂缓

| 项 | 原因 |
|---|---|
| `/workspace/files`（Ctrl+P 文件清单） | 开销在 ripgrep 子进程，迁走无收益 |
| `/provider/models` | body 缺密钥时 Node 回退 `runtime.providersConfig`，会被热更新；Rust 只读启动 env |
| MCP 交互式 OAuth（`authorize`） | 未迁，当前显式报「未迁」（token 文件层已迁） |
| `flushSessionIndex` / `.search` 影子索引写入 | 索引只允许一个写者（`meow-store` 硬规则） |
| Electron 主进程（`desktop/*.cjs`） | 窗口 / 托盘 / 更新 / 通知 / PTY / webview / 电脑控制是 Electron 本职 |
| `browser_*` 8 个工具 | 语义全在 Electron：隐藏 `BrowserWindow` 的固定视口、`capturePage` 的 PNG、`sendInputEvent` 的可信输入、`executeJavaScript` 的 DOM 快照、`nativeImage` 缩图。Node 侧没有 CDP/Playwright，Rust 自起 Chromium 反而与桌面端抢同一个「agent 浏览器」。正确形态是在工具执行层加一个很小的 HTTP 客户端对接 `MEOWCODE_BROWSER_HOST` |
| ~~`/plugin-ui/*` 静态资源~~ | **已迁**（2026-12-06）：`routes_plugins::plugin_ui_router()` 按插件注册表解析 ui 目录，28 条契约断言 |
| jiti / ESM 插件执行宿主 | Node 独有能力；删源后的终点是「Rust 服务端 + 薄 Node 插件宿主 + Electron 主进程」 |

### 2.6 Node 侧清理

**尚未删除任何 TS 源**（`src/` 仍有 67,336 行非测试代码在跑）。删除顺序、每批验证与三类文件清单见
[`rust-deletion-plan.md`](rust-deletion-plan.md)：可立即删 4 个（398 行死代码）、条件满足后可删 129 个
（37,344 行）、必须留到最后 34 个（29,671 行）。

### 2.7 收尾风险

1. **产物未进 git（阻断级）**：34 个 crate、59 个 fixtures 目录、59 个契约脚本全部未跟踪；
   fixtures 由契约脚本 import 当前 Node 源码录制，Node 一删就无法重录。
2. **旁路仍是旁路**：Electron 目前 fork Node 作主服务、spawn Rust 作旁路，命中 60 条路径时优先旁路、
   失败回落 Node；`release-smoke.mjs` 只验 Node，没有 Rust 用例。
3. **陈旧 `dist/`**：`dist/` 里 176 个构建产物仍在，生产路径只读 `dist/server/server.js`——
   删了 `src` 不重新打包，安装包会继续跑旧 JS。
4. **设备与构建环境**：本机出现过 cargo 死锁（14 个 `rustc` 卡 50 分钟）与设备反复掉线；
   8 路并行时共享 `target` 锁是吞吐上限。

## 三、已知偏差（摘要）

完整清单见 `meowcode-rs/README.md`。影响较大的几条：

- **locale**：技能 / 架构图 / Git 分支 / 目录排序一律钉 ICU `en`；Node 用宿主默认 locale，
  CJK 与拉丁混排时顺序会不同（契约里已把这类名字隔离到单条目目录）。
- **UTF-16 切片**：切在代理对中间时 Rust 输出 U+FFFD，Node 会留落单代理项。
- **`state.json` 损坏但会话文件能解析**：Rust 会把旧值当当前会话（Node 启动加载失败时会成为空）。
- **机器人贡献者开关不热更**：`PUT /config/bot-contributor` 只改 Node 进程环境；Rust 旁路要重启才跟随。
- **MCP 交互式 OAuth / pdfjs / V8 错误文案**：见各 crate 文档。
- **本批新增 crate 的偏差**：
  - `meow-plugin`：只读层；坏清单的报错文案与 Node 的 `TypeError` 控制流未逐条对齐。
  - `meow-snapshot`：`PlanCache` 是实例（Node 是模块级 Map）；盘符相对路径按相对处理；
    `applyUndo` 的未使用 `journal` 形参省略。
  - `meow-workflow`：构造器不校验（同 Node），但 `nodes` 非数组时 Rust 当空集合而非抛 `TypeError`；
    `maxRepairs` 收成 `i64`（Node 允许小数/NaN）。
  - `meow-learning`：JS 正则只翻译常用子集（环视/反向引用不支持）；`shortPath` 未复刻 Windows
    大小写不敏感；畸形条目的 `TypeError` 控制流未对齐。
  - `meow-import`：`clipMessage` 切在代理对中间时用 U+FFFD；apply 按 key 重定位来源（Node 捕获闭包）；
    IO 失败文案用 `std::io::Error` 文本。
  - `meow-git::worktree`：`fs.mkdir` 失败统一包成 `git_failed`；Windows junction 用 `mklink /J`。
  - `meow-store::session_state`：写失败返回 `io::Error`（Node 的 chain 吞掉）；`remember_*` 存
    `to_string_lossy`；孤立代理项的 `state.json` 会被当作损坏文件。
  - 回滚路由：`session_busy` 两条 409 无法检测（旁路没有 runtime）；不广播 `files_rewound` SSE。

## 四、建议的下一步顺序

1. **产物入 git + 重录一遍契约**（不删任何文件）。这是后面每批删除的前提：fixtures 只能对着当前 Node 重录。
2. **补完宿主**：交互审批改异步（`TurnHost::approve` 返回 future）+ 审批 resolve 路由；`run_command`
   （meow-tool-exec + sandbox/jobs）、MCP、动态工具装配进 `HostToolRunner`；注入 `TaskConfig` 解锁 `task`。
3. **把上下文治理接进回合循环**：`trim` / `compaction` / `prefix` 的三个纯函数层已就绪，缺 `turn.rs` 的调用点
   与「压缩触发 → 总结请求 → 替换消息」的联动；`resume.rs` 接进 actor 的会话启动路径。
4. **按域接管剩余路由**：会话写 → 配置 → 侧栏 → 子 Agent → 诊断，每族都比 Node 真实录制；
   同时把「旁路」改「主路」（命中路径不再回落 Node），并给 `release-smoke.mjs` 加 Rust 用例。
5. **插件写路径与插件宿主边界**：安装/卸载/MCP 管理，以及把 `tools.ts` 与插件注册表的反向依赖切开。
6. **删源**：按 `rust-deletion-plan.md` 的批次 1→6 走，每批后跑 Rust 闸门 + 剩余 Node 测试 + 打包 + 60 条路径冒烟。
