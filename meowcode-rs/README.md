# meowcode-rs — MeowCode 的 agent 服务端

`meow-agent-server` 是 MeowCode 桌面端背后的常驻 HTTP/SSE 服务端：回合、工具、会话、事件流、
配置、插件注册表、Git、市场、导入这些业务全在这里。**2026-12-12 起它不再是"与 Node 并存的
旁路"**——完整 Node 服务端（`src/server/server.ts`）已经删除，Node 只剩一个薄插件宿主
（`src/plugin-host/main.ts`，打包为 `dist/plugin-host/main.js`），因为插件是 jiti 加载的 ESM，
Rust 侧没有等价的 JS 执行层。

桌面端（`desktop/main.cjs`）同时拉起两个进程：

```text
Electron 渲染层
   │ meow:request（IPC）
   ▼
Electron 主进程 ── 路由判定 ──────────────► meow-agent-server（Rust）
   │                                        业务 API / SSE /event / 回合 / 工具 / 会话
   │                                        │ stdin {"type":"peer"} + 本机回环 HTTP
   │                                        ▼
   └──────── 插件 rpc / 插件内存态 ────────► plugin-host（Node）
                                             /plugins/:id/rpc · /internal/* · 自己的 /event
```

- **meow-agent-server**：唯一业务服务端。整张路由表都在 Rust；唯一不在 Rust 的应用路由是
  `POST /plugins/{id}/rpc`（jiti 执行插件代码，必须 Node 宿主）。插件运行态路由由 Rust 对外
  提供：需要插件内存态的部分在宿主在线时原样透传（描述符贡献 / MCP 连接状态），storage /
  ui-error 这类磁盘语义自己落盘；宿主不在线时统一退回磁盘口径。
- **plugin-host（Node）**：插件 JS 执行与插件内存态（描述符贡献、启停 / reload、MCP 凭据与
  OAuth、`/marketplace/mine`、`/marketplace/mcp/installed`），以及 `/internal/*`（命令展开、
  动态工具定义与执行）。它的 `/event` 由主进程中继进 Rust 的 `/event`；CORS 预检也在它这里。
- **Electron 主进程**：两个进程的生命周期、`meow:request` 路由判定、资产基址、钩子帧与宿主
  事件中继。

迁移期的背景、分期、缺口与删源记录（只作历史参考）：
[`docs/plan/rust-migration-feasibility.md`](../docs/plan/rust-migration-feasibility.md)、
[`docs/plan/rust-migration-status.md`](../docs/plan/rust-migration-status.md)、
[`docs/plan/rust-deletion-plan.md`](../docs/plan/rust-deletion-plan.md)。

## 布局

37 个 crate（`Cargo.toml` 的 workspace members）、76 个 fixtures 目录、77 个契约脚本。

| crate | 职责 |
|---|---|
| `meow-protocol` | 线上契约类型：`SessionSummary`、检索结果、记忆/规则/架构图载荷、模型流结果、错误体、SSE 协议帧、进程控制消息 |
| `meow-store` | 落盘数据的读取口径：`list_sessions`、`search`、`history`（↔ `/session/messages`）、`memory`（↔ `/memory*`）、`rules`（↔ `/rules*`）、`harness`（↔ `/harness/list`）、`paths`（工作区边界）、`current_cwd`（当前会话的 cwd）。会话索引只读：不维护 `index.json` / `.search` 影子索引，缓存全在进程内；`session_state` 模块负责 `state.json` 的读改写（键序与原子写） |
| `meow-providers` | 模型协议层。**入站**：三个协议的分块 → 结果。**出站**：三个协议的请求体（`chat_completions::build_body`、`responses::build_body` + `to_responses_input`、`anthropic_outbound` 的消息侧断点与三级降级档）、`cache_plan`（`resolveCachePlan` / 一次性请求关写入）、`anthropic_tools`、`resolve_thinking_budget`。**装配**：`model_request`（`completion_url` + `protocol_headers` + `build_stream_request` + `ProgressTracker`）。**网络**：`net`（`Transport` trait + reqwest/rustls、鉴权与重试、代理、SSE 分帧、降级判定纯函数）。调用方是回合循环与 `/git/commit-message` |
| `meow-marketplace` | 插件市场与技能来源：官方 bundles（`marketplace`）、社区（`community`）、第三方 clawhub / skillhub（`thirdparty`）；HTTP 复用 `meow-providers::net` |
| `meow-import` | 从其它 AI 客户端导入：八来源探测与导入计划（只读）；`rusqlite` / `zstd` / `toml` 对应迁移前 Node 的 `node:sqlite` / `zstd` / `smol-toml` |
| `meow-git` | Git 服务：spawn `git.exe` + 纯解析器（porcelain v2 / numstat / log / diff），写操作进程级串行；worktree 管理；生成提交信息的三份素材（`collect_commit_context`） |
| `meow-tools` | 29 个工具定义（逐字节）+ `ask_user` 题目归一化 |
| `meow-context` | token 估算、消息拆解、压缩阈值、工具输出 token 裁剪 |
| `meow-hooks` | 插件 hook 合并语义（transform 链 / block 短路 / permission 折叠 / 失败降级） |
| `meow-agents` | 内置角色与主 Agent 档位注册表、`/agent-definitions` 载荷、子 Agent 结果契约 |
| `meow-approval` | 审批规则匹配与命令风险判定（纯逻辑） |
| `meow-session` | 会话文件写路径（`append*` 家族、partial、read coverage、flush/close） |
| `meow-learning` | 学习产物存储层（经验 / 技能 / 用户模型的两层根，键序与文件树对齐迁移期 Node 实现） |
| `meow-plugin` | 插件清单解析、目录扫描、启用状态、贡献项归并、扩展面数据、安装 / 卸载写路径。不执行插件模块 |
| `meow-snapshot` | 内容寻址快照 blob、GC、rewind journal 与回滚 / 撤销计划 |
| `meow-workflow` | tier/lane/gate 治理状态机（迁移前 `workflow-runtime.ts` 的真实语义） |
| `meow-mcp` | MCP 配置解析、工具目录归一化、stdio / HTTP / SSE 传输与状态，工具装配进宿主 |
| `meow-sandbox` | 命令沙箱：策略 / 拒绝理由 / 运行参数 + Windows 执行器（受限令牌 + 作业对象） |
| `meow-lsp` | LSP 分帧、配置、语言服务器进程管理与工具封装 |
| `meow-patch` | 补丁解析、文本编辑定位与落盘整形 |
| `meow-edit` | 读文件切片器与 diff 渲染 / 统计 |
| `meow-mentions` | @文件提及与附件引用解析（纯解析部分） |
| `meow-prompt` | 提示词增量段（行为段 / 环境段）、指令装配（AGENTS / CLAUDE / 规则 / @引用 / 预算）与 shell 展示名 |
| `meow-events` | Agent 事件协议（44 变体）：键序 = 真实 emit 点、JS 数字写法、meta 合并、广播帧 `{ ...event, traceId, seq }` |
| `meow-loop` | 回合护栏与预算：`LoopGuard`（3/5/8 分级提醒 + 第 9 次硬阻断）、`TurnBudget`（缓存命中 0.1 折算 / rebase 只降不升）、thinking 预算、output budget 再导出 |
| `meow-cache` | 前缀缓存诊断的状态层：按「会话 × provider」存基线、hook 改写后换基线、`cacheState` / `cacheReason` 的原因覆盖与去重。指纹纯函数在 `meow-context`，缓存计划在 `meow-providers::cache_plan` |
| `meow-fs` | 原子写盘与 JSON 读写（Windows rename 退避重试） |
| `meow-tool-core` | 工具层共享基元：输出落盘与工具契约（对齐迁移前 `tool-output.ts` / `tool-contract.ts`） |
| `meow-tool-shared` | 输出整形、动态工具注册表、`tool_search`、`executeTool` 分发骨架（内置 case 由各执行器注入） |
| `meow-tool-read` | `list_dir` / `read_file` / `read_many` / `glob` / `grep` / read-state |
| `meow-tool-write` | `write_file` / `edit_file` / `multi_edit` / `delete_file` / `move_file` / `apply_patch` |
| `meow-tool-exec` | `run_command`（沙箱 + 作业对象）/ `run_code`（QuickJS 沙箱）/ `job` 后台任务 |
| `meow-tool-media` | 视频封装、PDF 文本层（loader 注入，不移植 pdfjs）、`read_file` 的图片附件分支 |
| `meow-tool-misc` | `git` / `memory_*` / `session_search` / `web_search` / `web_fetch` / `update_plan` / `context_status` / `diagnostics` / `ask_user` / `task` |
| `meow-core` | 回合编排：状态机、流式事件、工具批调度、会话落盘、审批往返、partial 检查点、task 派发、三协议流式接入、中断恢复、压缩 / 溢出降级。`fixtures/turn/` 的三个真实回合逐字节对齐 |
| `meow-server` | 可执行文件 `meow-agent-server`：唯一业务服务端。鉴权、路由、SSE 语义、就绪握手与控制协议、跨进程失效钩子、TurnHost 宿主、会话 actor、交互审批挂起表、插件宿主 peer 桥 |
| `meow-audio-pulse` | 独立的 Windows 原生助手：WASAPI loopback 频谱（rustfft 24 频段、60fps、stdout JSON），给对话跳转条律动；桌面端 `audio-pulse-host.cjs` 拉起，不进服务端路由 |
| `fixtures/` | 每个路由族 / 模块一套：会话、授权、回滚、侧栏、插件、子 Agent、提交信息、治理、压缩、恢复、MCP、快照、worktree 等，各带迁移期录制的 `node/*.json` 或期望文件树 |

## 谁在服务什么

按迁移期 Node 路由表的口径（148 条路径 / 170 个方法分支），Rust 已实现 147 / 169 条；
唯一缺口是 `POST /plugins/{id}/rpc`。此后补的子 Agent、审批、审查等路由也都在
`meow-server/src/routes_*.rs` 里。

| 域 | 路由（代表） | 说明 |
|---|---|---|
| 健康与事件 | `GET /global/health`、`GET /event` | `/event` 是 SSE：首帧 `server.connected`、按 `Last-Event-ID` 补发、心跳、慢连接整流 |
| 会话与回合 | `POST /session/prompt`、`GET /session/messages`、`/session/{plan,checkpoints,changes,context,tools,checkpoint}` | 回合在 Rust 的会话 actor 里跑，事件直接从 Rust 广播；202 立刻返回 |
| 会话写侧 | `/session/{new,switch,title,abort,export,answer,steer,recovered/discard}`、`/sessions/{delete,branch}`、`/session/queue/{remove,reorder,edit}` | 会话文件、`state.json`、派生会话、分支文件都在 Rust 落盘 |
| 回滚与压缩 | `/session/{rewind,rewind/undoable,rewind/undo,compact}`、`/session/checkpoints/restore` | 快照引擎是 `meow-snapshot`；压缩走 `meow-core::compaction_hook` |
| 侧栏会话 | `/side/session*`（messages / prompt / queue / steer / abort / permissions / mode / model / context / compact / new） | 独立指针与会话文件 |
| 子 Agent 与审批 | `/session/subagents/{id}/{messages,abort,prompt,steer}`、`/approval/response`、`/approval-rules` | 交互审批用进程内挂起表；子 Agent 的活跃态见「已知限制」 |
| 配置 | `/config/*`（17 条）、`/config/providers`、`/provider/models` | 进程内 `RuntimeSettings`，PUT 热切换；`/config/bot-contributor` 也热更 |
| 记忆 / 规则 / 技能 / 架构图 / 学习 | `/memory*`、`/rules*`、`/skills`、`/harness*`、`/learning/*` | 读写都带磁盘契约；写完发 `instructions_changed` / `harness_changed` 等钩子帧 |
| 市场 / 导入 / 插件 | `/marketplace*`、`/import/*`、`/plugins*`、`/plugin-ui/*`、`/hooks/config` | 插件运行态在宿主在线时透传，离线时磁盘兜底；`/plugin-ui/*` 不判方法 |
| Git / 工作区 / 资源 | `/git/*`（15 条，含 `commit-message`）、`/workspace/{dir,file,raw,files}`、`/session/asset`、`/workspace/stream` | `commit-message` 也由 Rust 调当前 provider；`/workspace/files` 走 ripgrep |
| 诊断 / 一次性调用 / 审查 | `/diagnostics/{summary,traces,prompt}`、`/session/suggestion`、`/prompt/polish`、`/learning/consolidate`、`/review/start` | 诊断读进程内环形缓冲；审查已接 reviewer 子 Agent 派发 |

几条容易踩的语义：

- `GET /session/messages` 只服务"当前会话"；带非空 `sessionId` 仍按迁移期契约回
  `400 invalid_request`（该查询原本要在 Node 的活跃 runtime 里找，Node 服务端删除后没有等价
  实现）。
- 所有路由都要 `Authorization: Bearer <token>`；只有 `/session/asset`、`/workspace/stream`
  与 `/plugin-ui/*` 额外认 query token（`<img>` / `<video>` / iframe 带不了请求头）。
- JSON body 上限 10MB（与迁移前 `server.ts` 一致）；方法不匹配的路径回 404 而不是 405。

## 启动与进程协议

- 可执行文件查找顺序：`MEOWCODE_RUST_SERVER`（显式路径）> 打包内
  `resources/agent-server-rust/` > 开发态 `meowcode-rs/target/release/`。
  `desktop/rust-sidecar.cjs` 是迁移期留下的文件名，现在它是服务端启动器与路由判定，不再是
  "旁路"。
- 环境变量与插件宿主同一组（`MEOWCODE_SERVER_TOKEN`、`MEOWCODE_SERVER_PORT`、
  `MEOWCODE_SESSIONS_DIR`、`MEOWCODE_WORKSPACE`、`MEOWCODE_HOME_DIR`），桌面端把同一份环境
  交给两个进程，cwd 也保持一致（相对路径两边必须解析到同一个目录）。
- 两个进程并行拉起：Rust 20–40ms 就绪；插件宿主更慢（要加载插件 + MCP）。启动期首屏请求
  最多等 Rust 300ms。
- 就绪后意外退出：按 1s / 2s / 4s 退避重启，三次用完放弃。`strict` 下请求直接回
  `502` + `sidecar_unavailable` 诊断——已经没有可回落的第二套服务端。
- `MEOWCODE_SIDECAR_PRIMARY` 不设置就是 `strict`；`1/true/on/yes` 也是 `strict`。
  `graceful` / `off` 是迁移期档位，完整 Node 服务端删除后已无意义，正常使用不要设置；
  `desktop/rust-sidecar.cjs` 里的 `SIDECAR_ROUTES` 清单同理，只作历史对照。
  `MEOWCODE_RUST_SERVER=off` 只会让业务 API 全部 502，只适合确认启动器行为。

进程协议（与 `meow-server/src/control.rs`、`desktop/rust-sidecar.cjs` 对齐）：

- stdout 一行一条 JSON：`{"type":"ready","url":"http://127.0.0.1:<port>","version":"…"}`、
  `{"type":"perf",…}` 资源快照、`{"type":"hook","kind":"…"}` 跨进程失效钩子；
  其余输出一律走 stderr。
- stdin 一行一条 JSON：`{"type":"perf"}` 回资源快照、`{"type":"peer","url":"…"}` 注入 /
  撤销插件宿主地址（`null` / 空串 = 无宿主）、`{"type":"emit","event":…}` 把宿主事件灌进
  Rust 的 `/event`、`{"type":"shutdown"}` 优雅退出；stdin 关闭等同 shutdown，不认识的行忽略。
- 钩子帧由主进程原样转给插件宿主（`serverProcess.send`）：`plugins_changed` 触发宿主的插件
  重载，`git_changed` 由宿主广播；合并语义（transform 链、block 短路、permission 折叠）
  全部留在 Rust。
- 服务端内存占用作为 `rust-sidecar` 一行进 `userData/perf/<date>.jsonl` 的 `procs`。

## 常用命令

```bash
# 发布构建：Windows 产出 meow-agent-server.exe，其它平台同名不带后缀
cargo build --release --manifest-path meowcode-rs/Cargo.toml

# 开发：先构建插件宿主与 Rust，再起桌面端（dev:desktop 不会替你 build Rust）
pnpm build:agent
cargo build --release --manifest-path meowcode-rs/Cargo.toml
pnpm dev:desktop
# 改完 Rust 要重新 build，并完全重启桌面端；渲染层热重载不会换掉已在跑的服务端

# 测试：本机（单块 NVMe）建议按 crate 分批；.cargo/config.toml 已固定
# jobs=8 / debug=0 / incremental=false（省盘优先）
cargo test -p meow-server -p meow-core -p meow-git
cargo test --workspace          # 全量，慢且占盘
cargo clippy --workspace --all-targets --manifest-path meowcode-rs/Cargo.toml
cargo fmt --all --manifest-path meowcode-rs/Cargo.toml

# ts-rs / schemars 快照更新
UPDATE_SNAPSHOTS=1 cargo test -p meow-protocol

# 打包后的发布冒烟：只起 Rust 服务端 + 薄插件宿主，验证整张业务路由无 502
pnpm package
pnpm test:release
```

打包由 electron-builder 的 `beforePack` 钩子（`desktop/brand-packaged.cjs`）调用
`cargo build --release`，把 `meow-agent-server` 与 `meow-audio-pulse` 暂存到
`.tmp/agent-rust/`。没装 Rust 的构建机必须显式 `MEOWCODE_SKIP_RUST=1`；这样产出的安装包
没有服务端，业务 API 全部 502。

## 契约资产：迁移期录制，现在是回归基线

`fixtures/` 里的期望值全部是迁移期从真实 Node 服务端录下来的，用来证明"Rust 与旧实现逐字节
一致"。Node 服务端源码删除后，这些 fixture 已经进 git、保持只读，**不再重录**：
`scripts/rust-*-contract.mjs` 的 `record` 入口仍然保留，但它们 fork 的
`dist/server/server.js` 已不存在，只能当历史工具读。行为要有意改变时，按普通 PR 修改 fixture
并在说明里写清偏差，不要悄悄放宽断言。

1. **类型层**（`meow-protocol`）：`cargo test -p meow-protocol` 用 ts-rs 生成 TS 绑定、
   用 schemars 生成 JSON Schema，与仓库内快照（`bindings/`、`schema/`）比对。
   要改线上类型：`UPDATE_SNAPSHOTS=1 cargo test -p meow-protocol`。
2. **路由契约**（`meow-server/tests/contract.rs`）：按 `fixtures/cases.json` 逐个请求，
   比对状态码、`content-type`、`cache-control` 与响应体的每个字段。迁移期共 938 条
   （状态文档口径；各套明细见下表）。
3. **磁盘契约**（`meow-server/tests/disk_contract.rs`）：53 条用例，覆盖 `/memory`、
   `/memory/file`、`/rules`、`/rules/file`、`/harness/list`、`/harness/architecture`。除响应
   外还比**请求之后的文件树**——写路径（索引同步、同名去重、保留非条目行、frontmatter 折叠、
   200 码元截断）只回 `{ success: true }`，只比响应等于没验。`session` 用例造一个会话文件 +
   `state.json`，验证 `cwd` 缺省时推出来的当前会话与迁移前 `runtime.current?.cwd` 一致；
   `junction` 用例验证 `.meowcode/rules` 被链接到工作区外时两边都拒绝。
4. **模型流契约**（`meow-providers/tests/replay.rs`）：137 条用例。
   - **入站** 41 条（chat-completions 17 / anthropic-messages 12 / openai-responses 12）：
     同一段 SSE 分块交给迁移前 Node 的 streamer 与 Rust 的解析器，比**序列化后的字符串**。
   - **出站** 68 条（chat-completions 22 / openai-responses 19 / anthropic-messages 28）：
     迁移期录下的**请求体 + URL + 请求头**必须与 Rust 构建的逐字节一致——`cache_control` /
     `prompt_cache_key` 的位置变一个字节，缓存前缀就变了。请求头里 `x-request-id` 每次尝试
     是随机 UUID，录制时归一化；用户自配的 `X-Request-Id` 大小写不同，存在性检查不区分
     大小写，所以不会再补一个。
     - chat：透传剥字段（保留其余键序）、图片/文档 content 数组、`native_compaction` 降级、
       `tool_choice: none`、`extraBody` 同名覆盖但保留原位置、`prompt_cache_key` 只在官方
       OpenAI 端点下发。
     - responses：`instructions` 由 system 消息拼成、`input` 摊平（附件块 / 工具调用项 /
       工具结果拆出跟进 user 消息 / 加密 item 逐字回放）、增量链（`previous_response_id` +
       只发新增项 + `store`）、链失效后的全量重发（比对**两具**请求体）、
       `prompt_cache_retention` 白名单、思考摘要 `none` 不下发。
     - anthropic：system0/system1 断点、anchor 固定在最后一个**真实** user（工具循环期间不漂）、
       tail 跳过空消息、并行 `tool_result` 合并进同一条 user 消息、工具附带的图片/文档、
       thinking 预算钳制（显式 > 档位，再与 `max_tokens` 夹）、历史 thinking 块按
       `useThinking` 保留或剥掉、context editing、prefix-reuse 让 anchor 与 tail 各前移一条、
       **三级缓存降级档**（full → minimal → off，逐级比对请求体）。
     - 两个协议都走真实调用路径 `streamChatCompletion`，所以 `instructions` / `input` /
       `system` / `messages` / `tools` / `retention` 全按迁移前 Node 自己算的语义复现；
       一次性请求（无工具、无 assistant/tool 轮、user ≤1）按同一规则关掉全部写入。
   - **缓存计划** 21 条：`resolveCachePlan` 的画像判定、网关降级档、TTL 三档、Responses 的
     `retention` 白名单。
   - **工具目录断点** 7 条：`anthropicTools` 的锚点（默认最后一个、显式给定夹到范围内）、
     Qwen 画像不打、1h 带 `ttl`、降级档没有 tools 断点。
   - 键序是契约：它决定 `JSON.stringify` 的输出，而输出会进模型请求、影响缓存前缀。
   - 覆盖三处最容易漂移的入站逻辑：chat 的 `exclusivePrompt` 判定与 `cached` 夹取、anthropic
     的用量 max 合并与「只有带签名的思考块才回灌」、responses 的工具调用按 `call_id` 合并与
     插入顺序（`function_call_arguments.delta` 取最后一个插入的）。

其余各套契约（各自独立 fixtures，全部为迁移期 Node 录制）：

| 层 | 用例 | 比什么 |
|---|---:|---|
| 技能 | 40 | 三根发现、frontmatter 全部边界、图标 base64、ICU4X 排序（中英混排 / 大小写 / 重音 / 标点） |
| 架构图 | 77 | 校验 / 角色补全 / 三档种子 / create / rename / PUT 键序与 JS 数字写法；每步比文件树 |
| 规则写 | 19 | PUT / DELETE 的响应、文件树与**逐帧钩子**（成功恰好一帧、失败零帧） |
| 网络 | 116 | 鉴权头、合并规则、重试退避时长、Retry-After 解析、降级阶梯的真实请求序列 |
| 市场 | 79 | 官方 bundles 与社区的列表 / 详情、两级兜底、officialIds 去重、双层缓存与过期兜底、429 重试、502 |
| 第三方 | 42 | 双源分页游标、限流重试、409 owner 重试、图标下载、并列排序、详情双源 |
| 导入 | 69 | 八来源探测、SQLite 元数据、dsh 多帧 zstd、JSONC / TOML、plan 的排序去重与 300 条上限 |
| 市场写 | 73 | 8 条安装 / 卸载 / MCP 路由：响应、请求之后的文件树、**逐帧钩子**（按迁移前真实重载条件） |
| 导入写 | 47 | apply-one / apply 的落盘内容与文件树、`plugins_changed` / `instructions_changed` 帧 |
| 资源 | 53 | 资产 MIME / 路径校验，视频 Range 的全部怪癖；**逐字节**比 body |
| Git | 64 | 固定身份与时间构造同一个仓库（sha 两边一致）；动作 + 紧随其后的 status/diff 钉住盘上效果，逐帧比 `git_changed` |
| 回合 | 6 用例 / 70 事件 + 70 帧 | 真实 `AgentRuntime` 语义跑完整回合：事件原文、广播帧、出站请求体、会话文件；含输出上限截断两条（正文截断续写 / 工具参数截断不执行）与断流重连一条（`reconnect` 三态 + 重发请求） |
| 工作区文件 | 42 | dir 排序与边界、file 的 1MB / 二进制 / UTF-8 坏字节、raw 的 20MB 上限；大响应只比长度 |
| 循环护栏 | 23 | `TurnBudget`（token 上限 / 缓存 0.1 折算 / `rebase` 只降不升 / 12 次只读窗口的 A-B 横跳）与 `LoopGuard`（3/5/8 分级 + 同参同输出指纹 + 第 9 次硬阻断）的场景逐步回放 |
| 请求投影 | 48 | 图片/文档保留数（含 `keep <= 0` 原样返回）、thinking 切点、滞回裁剪（自定义触发/目标线）、主路径组合、按协议组合、`stripThinkingBefore` 与保留段边界、`shrink_tool_outputs` / `collect_old_tool_outputs` 的边界 |
| 溢出降级 | 3 | 0.5 投影优先、1 抽尾的落盘 locator 复用、已收缩过就不再剪（配合 `compaction_turn` 的 stage 3 契约证明前两档是 no-op） |
| 工具纪要 | 1 | stage 2：选段口径、辅助请求体（system 提示词 + `#callId tool` 条目、`max_tokens` 2048）、`[summarized]` 改写、`tool_digest` 与 `source:"compaction"` 两条会话记录 |

2026-12-11 前后补的模块契约：

| 模块 | 测试 | 说明 |
|---|---|---|
| 会话管理 | `meow-server/tests/session_manage.rs`（9） | `POST /sessions/{delete,branch}`：分支文件逐行、`imageRefs` 改写、`state.json`、目录树 |
| 会话运行态 | `meow-server/tests/session_runtime.rs`（10） | `GET /session/{context,tools}` + `POST /session/checkpoint`：估算 / 锚点 / 工具目录键序 / 检查点落盘 |
| 会话设置 | `meow-server/tests/session_settings.rs`（14） | `permissions` / `mode` / `architecture` / `agent-profile` / `model`：条目键序、错误文案、模式注记幂等、两个广播 |
| 诊断 | `meow-core/src/diagnostics.rs`（17）+ `meow-server/tests/diagnostics.rs`（7） | `TraceRing` 环形缓冲与三条读路由：limit 夹取、`byKind` 顺序 |
| 一次性模型调用 | `meow-server/tests/model_ops.rs`（6） | `/session/suggestion` / `/prompt/polish` / `/learning/consolidate`：出站 body 逐字节 |
| 一键审查 | `meow-server/tests/review.rs` | `POST /review/start` 的判定、diff 收集、prompt 组装、reviewer 子 Agent 派发 |
| 插件注册表 | `meow-server/tests/plugin_registry.rs`（5） | `GET /plugins` / `GET /marketplace/mine`：遮蔽顺序、ICU 排序、backfill 去重 |
| 指令装配 | `meow-prompt/tests/instructions.rs`（15）+ `routes_prompt` 单测 | AGENTS / CLAUDE / 规则 / `@`引用 / 祖先 / 预算 / 截断 / 签名 |
| 记忆段 / 技能索引 | `meow-prompt/tests/{memory_section,skills_index}.rs`（4 + 7） | 两层索引 + 准则恒在、`always` 内联与截断、ICU 排序 |
| 工具面 | `meow-server/src/{tool_misc,tool_media,web_tools}.rs` 单测 + `tests/web_tools.rs`（24） | git / memory_* / session_search / update_plan / context_status、媒体分支、三种搜索后端与抓取守卫 |
| 服务商表 | `meow-server/src/{provider_registry,routes_config_providers}.rs` | 激活项回退顺序、`fallbackIds` 链、PUT 过滤条件 |
| `ask_user` | `meow-server/tests/ask_user_e2e.rs` + `meow-server/src/ask_broker.rs` | 挂起表、中止释放、`answerText` 强制转换；端到端回合（选项进事件、回答回到工具结果并继续回合） |
| 审批 | `meow-server/tests/{approval_e2e,approval_response}.rs` | 交互审批往返、规则匹配、`/approval/response` 结算 |
| 配置控制面 | `meow-server/src/{runtime_settings,routes_config}.rs` + `tests/config_contract.rs`（10） | 17 条 `/config/*`：GET 默认体、PUT 成功体与 400 分支逐字节，别名、PUT→GET 热切换、env 初值 |
| 插件运行态 | `meow-server/src/{plugin_storage,routes_plugin_runtime}.rs` + `tests/plugin_runtime_contract.rs`（10） | storage 落盘字节（键序、坏文件、`undefined`）、ui-error、disabled、reload、mcp-credentials、mcp 授权/撤销、`marketplace/mcp/installed`、`config/hooks` |
| 会话补漏 | `meow-server/src/routes_{session_extra,session_compact,session_restore,workspace_files}.rs` + `tests/session_extra_contract.rs` | `GET /session` 的磁盘可还原字段、`/session/compact`（接 `compaction_hook::perform`）、`checkpoints/restore` 的派生会话、`workspace/files`（rg 参数与忽略表）、`provider/models` |
| 侧栏写侧 | `meow-server/src/routes_side_write.rs` + `tests/side_write_contract.rs` | 14 条：新会话（`sessions/side`）、prompt（真回合 + SSE 慢速桩）、队列三条、steer/abort、审批响应、model/permissions/mode/context/compact |

P3 边沿件各有一套模块契约（约 1.5 万条）：`meow-tools`（定义逐字节 + ask 432）、
`meow-context`（259 + 1440）、`meow-hooks`（92）、`meow-agents`（735 + child-result 480）、
`meow-approval`（298）、`meow-prompt`（410）、`meow-edit`（3907）、`meow-mentions`（79）、
`meow-session`（31）、`meow-sandbox`（1086 + 执行器 17）、`meow-patch`（1693 + 105）、
`meow-mcp`（纯函数 98 + 传输 10 场景）、`meow-lsp`（435+ + 进程 7）、`meow-loop`、
`meow-cache`（多轮请求矩阵）。

写路由的契约除响应外都还比**请求之后的文件树**——写路径只回 `{ success: true }`，只比响应
等于没验；带不可见副作用（plugin reload / 指令缓存失效）的还比**逐帧钩子**。市场 / 第三方 /
导入的录制用 `node --import` 注入 `fetch` 桩，Rust 侧注入 `net::Transport` 桩：迁移期录制时
零真实网络。

### 模型流 fixture 的由来

迁移期用 `MEOWCODE_RECORD=<目录>` 打开 Node 侧的录制（`src/agent/stream-recorder.ts`）：每个
模型请求写一个 `<序号>-<协议>.json`，含出站请求体与入站 SSE 原始字节（**保留 chunk 边界**）。
刻意不录请求头（API key 在里面），URL 的查询串与片段整段丢掉。录制句柄挂在 Response 对象上
（WeakMap），所以缓存分级降级、context editing、thinking、400 降级、增量链失效这些**失败重试
的请求也留得下记录**——那正是最需要看的。

录制器随 Node 源删除；这些 JSON 现在是 `meow-providers/tests/replay.rs` 的固定输入。

### 迁移验收（历史）

`scripts/rust-parity.mjs` 曾把同一批真实会话交给两个活进程逐字段比对：首次落地时 302 个
会话、26 个检索用例全部一致；补上 `/session/messages` 后是 303 个会话、29 个用例（含 3 个
最大会话的历史回放）全部一致。`scripts/rust-dev-parity.mjs` 在同一个临时根上先后拉起真实
Node 服务端与 Rust，逐条比只读路由，2026-12-11 跑 **27/27 一致**（连跑三遍）。这两个脚本
现在依赖已删除的 Node 服务端，保留作历史参考。

那一批对照修掉的差异：`/session/tools` 补齐 `run_code` / `diagnostics` / `tool_search` /
`task` / 插件创作三件套并改成 base → `admit` → MCP → 插件动态工具的顺序；`/session/context`
用同一份工具目录；`/plugins` 补 `toolNames` / `commandNames` / `hookEvents` 与顶层
`commands`；`/rules` 的 `Stats.mtime` 小数毫秒改为四舍五入（新增 `mtime_date_ms`，保留
`mtime_ms` 的浮点语义给插件指纹）。

## 当前实现的已知限制

- **`GET /session/messages?sessionId=…` 回 400**：只认 `state.json` 指向的当前会话；迁移前
  这个查询走 Node 的活跃 runtime，Rust 没有等价表。
- **子 Agent 活跃态**：`GET /session/subagents/:id/messages` 的 `live` 恒为 `false`，正在跑的
  子 Agent 会按 `openTurn` 报 `interrupted`；`abort` 恒回 `409 not_running`，`steer` 恒回
  `404 subagent_steer_failed`——没有可供 HTTP 处理器查询的活跃子 Agent 注册表。子 Agent
  结束后状态一致。
- **插件运行态依赖宿主**：插件宿主在线时 Rust 原样透传它的内存态；宿主离线（契约测试、纯
  Rust 冒烟、插件宿主重启窗口）时退回磁盘口径——MCP 状态只回 `unconfigured`，
  `toolNames` / `commandNames` / `hookEvents` 这类插件工厂产物不出现。
- **`/git/commit-message` 的 provider**：迁移前是 `runtime.auxProvider() ??
  runtime.activeProvider()`，Rust 只认环境变量里的当前 provider（与 `/session/prompt`
  同一条来源）。
- **压缩**：`/session/compact` 走本地摘要（`native_compaction` 未接）；摘要请求发全量工具
  定义而不是按档位过滤后的 `activeTools`。`runtime.turnAbort` 无法观测，用进程级
  `COMPACTING` 复刻"整个 runtime 一个压缩闸门"。
- **审查与并发回合**：`/review/start` 与 `routes_prompt` 的会话线程不共享写者；同一会话正好
  有回合在跑时会两边同时追加同一个 `.jsonl`（审查面板在回合结束后调用，正常路径不触发）。

## 与迁移前 Node 实现刻意不同的地方

`meow-store` 的目标是"结果与迁移期录制逐字节一样"，但下面这些边界是有意不追的：

- **会话索引只读**：不维护 `index.json`、不写 `.search/` 影子索引。缓存全部在进程内，条目上限
  5000（迁移前 Node 是 200 条磁盘兜底）；旧安装留下的索引文件仍被只读复用。
- **排序**：并列时用字节序，不是 ICU 的 `localeCompare`。时间戳是 ISO 串，两者一致；
  只有文件路径里含非 ASCII 或大小写混排且其余键完全相同时才可能不同。
- **片段边界切开代理对**：迁移前 Node 输出落单的代理项，这里输出 U+FFFD。
- **落单的代理项**：`serde_json` 拒绝带未配对代理项转义的行，整行跳过；Node 能解析。
- **残缺的会话头**：缺 `id` / `cwd` / `createdAt` 的会话按坏文件跳过；Node 会带着 `undefined` 输出。
- **游标字面量**：`Last-Event-ID: 0x10` 按 NaN 处理（JS 的 `Number()` 会给 16）。
- **慢连接**：SSE 订阅端跟不上广播时发一帧 `server.resync(gap)` 让客户端整流；Node 端是无限缓冲。
- **历史回放零拷贝**：会话文件本来就是 `JSON.stringify` 的产物，`/session/messages` 把消息体
  原样拼接进响应，不做 `Value` 树重建。结果与迁移期录制逐字节相同，代价是恢复条目不做改写
  ——Node 在加载会话时会补写中断回合的 `turn_end`，而"当前会话"一定是已经加载过的那个，
  所以读原文件与旧实现的内存状态一致。
- **畸形 JSON body 的错误文本**：`PUT /memory/file` 收到解析不了的 body 时，两边都回
  400 `invalid_request`，但 message 不同——Node 给的是 V8 的位置信息
  （`Bad escaped character in JSON at position 99 (line 1 column 100)`），Rust 给不出逐字
  相同的文本。渲染层不会发畸形 body，这条只在契约测试意外构造时出现。
- **索引描述截断切到代理对**：description 折叠后按 UTF-16 码元截到 200，边界正好切开代理对时
  Rust 丢掉整个字符，Node 会留一个落单的代理项。规则标题的 120 码元截断同理。
- **`current_cwd` 的启动偏差**：规则与架构图路由在 `cwd` 缺省时用 `state.json` 的
  `lastSessionFile` 推当前会话。迁移前 Node 启动时 `runtime.restore()` 失败会让
  `runtime.current` 变成空，而 `state.json` 仍留着旧值——文件不存在或头部解析不了时两边一致，
  只有"文件能解析但 Node 加载失败"这一种情况 Rust 会给出 Node 不会给的 cwd。
- **`/harness/*` 没有工作区边界**：迁移前 Node 侧是裸 `path.join`，`.meowcode/harness` 被链接
  到工作区外时照读照删。Rust 刻意对齐，没有擅自加 `resolve_within_workspace`（加了就是行为
  漂移）。要收紧得先在产品层改。
- **架构 id 的数值排序**：`localeCompare(…, "en", { numeric: true })` 在 `[a-z0-9-]` 这个
  字母表上等价于"数字段按数值、其余按 `-` < 数字 < 字母"。数值相等时（`01` vs `1`）回退到
  原始数字串的字典序。
- **Git 分支排序的 locale**：迁移前 Node 的 `a.name.localeCompare(b.name)` 不带 locale，
  取宿主默认 locale（跨机器本就不稳定）；Rust 钉成 ICU 的 `en`（与技能排序同一取法）。ASCII
  分支名（含大小写混排）一致，CJK 名称可能与宿主默认排序不同。
- **Git 的畸形 body**：Node 的 `readJsonBody` 抛 V8 异常、被 `sendGitError` 包成 500
  `git_failed`（文案带 V8 位置信息）；Rust 也给 500，但 message 是稳定文案。JSON `null`
  根节点在 Node 会因读属性抛 TypeError（500），Rust 当空对象处理，可能落 400。
- **视频流的 sessionId 回退**：会话文件存在、但既不是前台也不在后台跑的 sessionId，迁移前
  Node 回退前台 cwd，Rust 用该会话文件里的 cwd（`routes_assets.rs` 的 `stream_workspace`
  注释里写明）。
- **416 的 content-length**：Node 对不可满足的 Range 用 chunked 空 body，axum 会补
  `content-length: 0`；契约不比较这个由传输层决定的头。
- **「无活动会话」的回落**：迁移前 Node 启动时 `state.json` 不可用会 `loadLatestForWorkspace`
  （工作区里最近更新的会话），所以几乎没有"无会话"状态；Rust 用
  `meow_store::active_cwd(sessions_dir, workspace)` 复刻，规则 / 架构图 / Git / 资源流 /
  工作区五条路由族统一改用它（路径比较用 `js::same_path`，比 Node 的逐字比较宽松一点）。
- **目录排序的 locale**：`/workspace/dir` 的 `localeCompare(name, undefined, {sensitivity:"base"})`
  同样钉 ICU 的 `en` + primary 强度；汉字与拉丁混排、汉字之间的顺序与宿主默认 locale（zh-CN）
  不同，契约里的 CJK 名字只出现在单条目目录里。

## 刻意对齐的 JS 语义

`meow-store/src/js.rs` 集中了这些，改之前先看测试：

- 偏移一律按 UTF-16 码元计（`String.prototype.length` / `slice` / `indexOf`）；
- `toLowerCase` 含希腊词尾 sigma 规则（`ΟΔΟΣ` → `οδος`），折叠改变长度时整体回退原文；
- `\s` 比 Rust 的 `char::is_whitespace` 多 U+FEFF、少 U+0085；
- `mtimeMs` 用与 libuv / Node 相同的算式 `秒 * 1e3 + 纳秒 / 1e6`，保证与落盘的索引值逐位相等。
