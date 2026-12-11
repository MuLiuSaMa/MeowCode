# meowcode-rs — agent server 的 Rust 旁路

一个与 Node 服务端（`src/server/server.ts`）并存的 Rust 进程，接管已通过逐字段契约测试的
56 条路由：会话只读 3、跨会话记忆 5（含写）、项目规则 4（含写）、技能发现 1、架构图 6（含写）、
市场读写 12（含第三方安装）、第三方只读 2、导入读写 4、资源流 2、工作区文件 3、Git 14（commit-message 除外）。
另有 22 个 P3 边沿件 / 工具层 crate（工具注册表、上下文估算、hook 合并、角色档位、会话写路径、MCP、
沙箱、LSP、审批、补丁编辑、@提及、提示词段、原子写盘、读切片/diff、事件协议，以及 7 个工具执行器 crate），
各自带契约，等回合编排（`meow-core`）接线。
背景、闸门与后续分期见
[`docs/plan/rust-migration-feasibility.md`](../docs/plan/rust-migration-feasibility.md)；
阶段 1 的实施记录见
[`docs/plan/rust-phase-1-implementation.md`](../docs/plan/rust-phase-1-implementation.md)。

## 布局

| crate | 职责 |
|---|---|
| `meow-protocol` | 线上契约类型：`SessionSummary`、检索结果、记忆/规则/架构图载荷、模型流结果、错误体、SSE 协议帧、进程控制消息 |
| `meow-store` | 落盘数据的取口：`list_sessions`、`search`、`history`（↔ `/session/messages`）、`memory`（↔ `/memory*`）、`rules`（↔ `/rules*`）、`harness`（↔ `/harness/list`）、`paths`（工作区边界）、`current_cwd`（当前会话的 cwd） |
| `meow-providers` | 模型协议层。**入站**：三个协议的分块 → 结果。**出站**：三个协议的请求体（`chat_completions::build_body`、`responses::build_body` + `to_responses_input`、`anthropic_outbound` 的消息侧断点与三级降级档）、`cache_plan`（`resolveCachePlan` / 一次性请求关写入）、`anthropic_tools`、`resolve_thinking_budget`。**装配**：`model_request`（`completion_url` + `protocol_headers` + `build_stream_request` + `ProgressTracker`）。**网络**：`net`（`Transport` trait + reqwest/rustls、鉴权与重试、代理、SSE 分帧、降级判定纯函数）。调用方是回合循环与 `/git/commit-message` |
| `meow-marketplace` | 插件市场与技能来源：官方 bundles（`marketplace`）、社区（`community`）、第三方 clawhub / skillhub（`thirdparty`）；HTTP 复用 `meow-providers::net` |
| `meow-import` | 从其它 AI 客户端导入：八来源探测与导入计划（只读）；`rusqlite` / `zstd` / `toml` 对应 Node 的 `node:sqlite` / `zstd` / `smol-toml` |
| `meow-git` | Git 服务：spawn `git.exe` + 纯解析器（porcelain v2 / numstat / log / diff），写操作进程级串行；worktree 管理；生成提交信息的三份素材（`collect_commit_context`） |
| `meow-tools` | 29 个工具定义（逐字节）+ `ask_user` 题目归一化 |
| `meow-context` | token 估算、消息拆解、压缩阈值、工具输出 token 裁剪 |
| `meow-hooks` | 插件 hook 合并语义（transform 链 / block 短路 / permission 折叠 / 失败降级） |
| `meow-agents` | 内置角色与主 Agent 档位注册表、`/agent-definitions` 载荷、子 Agent 结果契约 |
| `meow-approval` | 审批规则匹配与命令风险判定（纯逻辑） |
| `meow-session` | 会话文件写路径（`append*` 家族、partial、read coverage、flush/close） |
| `meow-learning` | 学习产物存储层（经验 / 技能 / 用户模型的两层根，键序与文件树逐字节对齐 Node） |
| `meow-plugin` | 插件清单解析、目录扫描、启用状态、贡献项归并、扩展面数据、安装 / 卸载写路径 |
| `meow-snapshot` | 内容寻址快照 blob、GC、rewind journal 与回滚 / 撤销计划 |
| `meow-workflow` | tier/lane/gate 治理状态机（`workflow-runtime.ts` 的真实语义） |
| `meow-mcp` | MCP 配置解析、工具目录归一化、stdio / HTTP / SSE 传输与状态，工具装配进宿主 |
| `meow-sandbox` | 命令沙箱：策略 / 拒绝理由 / 运行参数 + Windows 执行器（受限令牌 + 作业对象） |
| `meow-lsp` | LSP 分帧、配置、语言服务器进程管理与工具封装 |
| `meow-patch` | 补丁解析、文本编辑定位与落盘整形 |
| `meow-edit` | 读文件切片器与 diff 渲染 / 统计 |
| `meow-mentions` | @文件提及与附件引用解析（纯解析部分） |
| `meow-prompt` | 提示词增量段（行为段 / 环境段）与 shell 展示名 |
| `meow-events` | Agent 事件协议（44 变体）：键序 = 真实 emit 点、JS 数字写法、meta 合并、广播帧 `{ ...event, traceId, seq }` |
| `meow-core` | 回合编排：状态机、流式事件、工具批调度、会话落盘、审批往返、partial 检查点、task 派发、三协议流式接入、中断恢复。三个真实回合的事件、请求体与会话文件逐字节对齐 `fixtures/turn/` |
| `meow-fs` | 原子写盘与 JSON 读写（Windows rename 退避重试） |
| `meow-server` | 可执行文件 `meow-agent-server`：鉴权、路由、SSE 语义、就绪握手与控制协议、跨进程失效钩子、TurnHost 宿主、会话 actor、交互审批挂起表、`MEOWCODE_SIDECAR_PRIMARY` 主路开关 |
| `fixtures/` | 每个路由族 / 模块一套（59 个目录）：会话、授权、回滚、侧栏、插件、子 Agent、提交信息、治理、压缩、恢复、MCP、快照、worktree 等，各带 Node 录制的 `node/*.json` 或期望文件树 |

## 常用命令

```bash
pnpm build:rust          # cargo build --release → meowcode-rs/target/release/meow-agent-server.exe
# 本机（单块 NVMe）：按 crate 分批测，别一次 --workspace；每条命令前 export CARGO_BUILD_JOBS=2
export CARGO_BUILD_JOBS=2
cargo test -p meow-server -p meow-core -p meow-git   # 或按 .cargo/config.toml 的 jobs=4 跑单个 crate
pnpm typecheck:protocol  # ts-rs 生成的 TS 类型与手写 TS 类型同形检查
cargo clippy --workspace --all-targets --manifest-path meowcode-rs/Cargo.toml
cargo fmt --all --manifest-path meowcode-rs/Cargo.toml

# 重新录制契约（都要先 pnpm build:agent）
node scripts/rust-contract.mjs record           # 会话只读
node scripts/rust-disk-contract.mjs record      # 记忆 / 规则 / 架构图
node scripts/rust-provider-contract.mjs record  # 模型流 replay
# 技能 / 架构图 / 规则写 / 网络 / 市场 / 第三方 / 导入 / 写路由：
# scripts/ 下同名的 rust-*-contract.mjs（见「防漂移」各表）
```

桌面端默认开启旁路：按「`MEOWCODE_RUST_SERVER` > 打包内 `resources/agent-server-rust/` >
开发态 `meowcode-rs/target/release/`」找可执行文件，三处都没有就整体回落到 Node 服务端。

```bash
pnpm build:agent && pnpm build:rust && pnpm dev:desktop
MEOWCODE_RUST_SERVER=off pnpm dev:desktop          # 强制关掉旁路，只跑 Node 服务端
```

旁路在 fork Node 服务端之前就并行拉起（它 20–40ms 就绪，Node 要 700ms 以上）；启动期可路由的
请求最多等它 300ms，等不到才回落到 Node。它的内存占用会作为 `rust-sidecar` 一行进
`userData/perf/<date>.jsonl` 的 `procs`。曾经在就绪后意外退出的，按 1s / 2s / 4s 退避重启，
三次用完就放弃，之后一直由 Node 兜底。

## 接管了什么

**2026-12-11 起默认接管整张路由表**：`MEOWCODE_SIDECAR_PRIMARY` 不设置就是 `strict`（整张表给 Rust、不回落；`graceful` 是显式过渡档，
旁路起不来回落 Node），`=1` 是 `strict`（不回落，用来验收），`=0` 回到旧旁路。只剩
`POST /plugins/{id}/rpc`（需要 JS 宿主）与 CORS 预检留给 Node。验收命令：

```bash
pnpm test:rust:parity    # 两个活进程逐条比只读路由：27/27
pnpm test:rust:main      # 只起 Rust，按桌面端调用顺序走 35 项：35/35
```

下表是旁路阶段最早接管的一批（`off` 档的路由表仍按这张清单 + 之后各批次走）；逐条清单见
[`docs/plan/rust-migration-status.md`](../docs/plan/rust-migration-status.md) 的 2.3 节：

| 路由 | Rust | 说明 |
|---|---|---|
| `GET /sessions` | ✅ | |
| `GET /sessions/search` | ✅ | |
| `GET /session/messages` | ✅ | 只服务「当前会话」；带非空 `sessionId` 时明确回 400 |
| `GET /memory` | ✅ | user / project 两层列表；`cwd` 来自 query |
| `DELETE /memory` | ✅ | 清空一层，回 `{ scope, cleared }` |
| `GET /memory/file` | ✅ | 单条原文；`description` 不在响应里 |
| `PUT /memory/file` | ✅ | 写文件并同步 `MEMORY.md` 索引 |
| `DELETE /memory/file` | ✅ | 删文件并清索引行 |
| `GET /rules` | ✅ | 项目规则列表；`cwd` 缺省时靠 `state.json` 推 Node 的当前会话 |
| `GET /rules/file` | ✅ | 单条规则原文 |
| `PUT` / `DELETE /rules/file` | ✅ | 写完发 `instructions_changed` 帧让 Node 失效指令缓存 |
| `GET /skills` | ✅ | 技能发现；排序用 ICU4X 复刻 `localeCompare(b.name, "en")` |
| `GET /harness/list` | ✅ | 内置三档 + 自定义架构；自定义按 `localeCompare(…, "en", {numeric:true})` 排序 |
| `DELETE /harness/architecture` | ✅ | 删自定义架构；内置三档与非法 id 回 400 |
| `GET` / `PUT /harness`、`POST /harness/create`、`POST /harness/rename` | ✅ | 文档校验、角色补全、三档种子；保存当前档位时发 `harness_changed` |
| `GET /marketplace`、`GET /marketplace/detail` | ✅ | 官方 bundles；本地 SKILL.md → builtin manifest 两级兜底 |
| `GET /marketplace/community`、`GET /marketplace/community/detail` | ✅ | 社区来源；官方 id 去重，失败 502 |
| `GET /marketplace/thirdparty`、`GET /marketplace/thirdparty/detail` | ✅ | clawhub / skillhub 双源、游标分页、限流重试 |
| `POST /marketplace/install`、`uninstall`、`community/install`、`thirdparty/install`、`manual/import`、`manual/mcp`、`manual/mcp-toggle`、`mcp/remove` | ✅ | 装完按 Node 的真实条件发 `plugins_changed`（skill 单独安装不重载；第三方源安装 Node 从不重载） |
| `GET /import/sources`、`POST /import/plan` | ✅ | 八来源探测与导入计划 |
| `POST /import/apply-one`、`POST /import/apply` | ✅ | 导入落盘；按内容发 `plugins_changed` / `instructions_changed` |
| `GET /session/asset`、`GET /workspace/stream` | ✅ | 图片资产与视频 Range 流；`<img>` / `<video>` 带 query token 直连旁路（`meow:asset-base.assetServerUrl`） |
| `GET /workspace/dir`、`GET /workspace/file`、`GET /workspace/raw` | ✅ | 文件查看器：目录浏览（目录优先 + primary 强度排序）、1MB 文本、20MB 二进制 base64；`/workspace/files` 走 ripgrep 不迁 |
| 14 条 `/git/*`（status、diff、stage、unstage、discard、commit GET/POST、branches、branches/switch、branches/create、log、pull、push、resolve） | ✅ | 写成功发 `git_changed` 钩子帧由 Node 广播 SSE；`/git/commit-message` 仍留 Node（要调活跃模型） |
| `GET /global/health` | ✅ | 桌面端不调用它，主路验收用来探活 |
| `GET /event` | ✅ | 主路模式下事件源就是 Rust；旁路模式（`off`）仍由 Node 推 |

「当前会话」取自 Node 落盘的 `state.json`（`lastSessionFile`），只认顶层 `.jsonl`。带
`sessionId` 的查询要在 Node 的活跃 runtime 里找，Rust 无从判断，所以路由表把它挡在旁路外，
Rust 侧也会明确回 400 而不是猜一段历史。

旁路模式（`off`）下其余请求（回合、工具、侧栏会话、配置、git……）仍由 Node 处理；主路模式
（默认 strict / 显式 graceful）下它们全部由 Rust 处理，Node 只剩插件 rpc。`graceful` 档在旁路起不来时整体回落 Node，
不影响主流程；`strict` 档则会直接回 502 + `sidecar_unavailable` 诊断。

## 进程协议

与 `meowcode-rs/meow-server/src/control.rs`、`desktop/rust-sidecar.cjs` 对齐：

- 就绪：stdout 输出一行 `{"type":"ready","url":"http://127.0.0.1:<port>","version":"…"}`；
- stdout 上只有协议消息，一行一条；日志一律走 stderr；
- stdin 一行一条 JSON：`{"type":"perf"}` 回一份资源快照，`{"type":"shutdown"}` 优雅退出；
- stdin 关闭等同 shutdown；不认识的行忽略。

环境变量与 Node 服务端同一组（`MEOWCODE_SERVER_TOKEN`、`MEOWCODE_SERVER_PORT`、
`MEOWCODE_SESSIONS_DIR`），桌面端把同一份环境同时交给两个进程。

## 防漂移的三层

1. **类型层**（`meow-protocol`）：`cargo test -p meow-protocol` 用 ts-rs 生成 TS 绑定、
   用 schemars 生成 JSON Schema，与仓库内快照（`bindings/`、`schema/`）比对；
   `pnpm typecheck:protocol` 再要求生成的 TS 类型与 `src/agent/*.ts` 里手写的类型互相同形。
   要改线上类型：`UPDATE_SNAPSHOTS=1 cargo test -p meow-protocol`。
2. **契约层**（`meow-server/tests/contract.rs`）：按 `fixtures/cases.json` 逐个请求，
   与 Node 录制的响应比对状态码、`content-type`、`cache-control` 与响应体的每个字段。
   Node 端的只读路由改了：`node scripts/rust-contract.mjs record` 重新录制，再跑 Rust 测试。
3. **磁盘契约层**（`meow-server/tests/disk_contract.rs`）：53 条用例，覆盖 `/memory`、
   `/memory/file`、`/rules`、`/rules/file`、`/harness/list`、`/harness/architecture`。除响应外还比
   **请求之后的文件树**——写路径（索引同步、同名去重、保留非条目行、frontmatter 折叠、200 码元截断）
   只回 `{ success: true }`，只比响应等于没验。`session` 用例造一个会话文件 + `state.json`，
   验证 `cwd` 缺省时 Rust 推出来的当前会话与 Node 的 `runtime.current?.cwd` 一致；
   `junction` 用例验证 `.meowcode/rules` 被链接到工作区外时两边都拒绝。
   `node scripts/rust-disk-contract.mjs record` 重新录制。
4. **模型流契约层**（`meow-providers/tests/replay.rs`）：137 条用例。
   - **入站** 41 条（chat-completions 17 / anthropic-messages 12 / openai-responses 12）：
     同一段 SSE 分块交给 Node 的 streamer 与 Rust 的解析器，比**序列化后的字符串**。
   - **出站** 68 条（chat-completions 22 / openai-responses 19 / anthropic-messages 28）：Node
     实际发出的**请求体 + URL + 请求头**（录制器在 fetch 桩里抓下来的）必须与 Rust 构建的
     逐字节一致——`cache_control` / `prompt_cache_key` 的位置变一个字节，缓存前缀就变了。
     请求头里 `x-request-id` 每次尝试是随机 UUID，录制时归一化；用户自配的 `X-Request-Id`
     大小写不同，Node 的存在性检查不区分大小写，所以不会再补一个。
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
       `system` / `messages` / `tools` / `retention` 全由 Node 自己算；一次性请求
       （无工具、无 assistant/tool 轮、user ≤1）按 Node 的规则关掉全部写入。
   - **缓存计划** 21 条：`resolveCachePlan` 的画像判定、网关降级档、TTL 三档、Responses 的
     `retention` 白名单。
   - **工具目录断点** 7 条：`anthropicTools` 的锚点（默认最后一个、显式给定夹到范围内）、
     Qwen 画像不打、1h 带 `ttl`、降级档没有 tools 断点。
   - 键序是契约：它决定 `JSON.stringify` 的输出，而输出会进模型请求、影响缓存前缀。
   - 覆盖三处最容易漂移的入站逻辑：chat 的 `exclusivePrompt` 判定与 `cached` 夹取、anthropic 的
     用量 max 合并与「只有带签名的思考块才回灌」、responses 的工具调用按 `call_id` 合并与
     插入顺序（`function_call_arguments.delta` 取最后一个插入的）。
5. **真实数据**（`scripts/rust-parity.mjs`）：同一批真实会话交给两个服务端，逐字段比对。
   首次落地时 302 个会话、26 个检索用例全部一致；补上 `/session/messages` 后是 303 个会话、
   29 个用例（含 3 个最大会话的历史回放）全部一致。

其余各套契约（各自独立脚本与 fixtures）：

| 层 | 脚本 | 用例 | 比什么 |
|---|---|---|---|
| 技能 | `scripts/rust-skills-contract.mjs` | 40 | 三根发现、frontmatter 全部边界、图标 base64、ICU4X 排序（中英混排 / 大小写 / 重音 / 标点） |
| 架构图 | `scripts/rust-harness-contract.mjs` | 77 | 校验 / 角色补全 / 三档种子 / create / rename / PUT 键序与 JS 数字写法；每步比文件树 |
| 规则写 | `scripts/rust-rules-write-contract.mjs` | 19 | PUT / DELETE 的响应、文件树与**逐帧钩子**（成功恰好一帧、失败零帧） |
| 网络 | `scripts/rust-net-contract.mjs` | 116 | 鉴权头、合并规则、重试退避时长、Retry-After 解析、降级阶梯的真实请求序列 |
| 市场 | `scripts/rust-marketplace-contract.mjs` | 79 | 官方 bundles 与社区的列表 / 详情、两级兜底、officialIds 去重、双层缓存与过期兜底、429 重试、502 |
| 第三方 | `scripts/rust-thirdparty-contract.mjs` | 42 | 双源分页游标、限流重试、409 owner 重试、图标下载、并列排序、详情双源 |
| 导入 | `scripts/rust-import-contract.mjs` | 69 | 八来源探测、SQLite 元数据、dsh 多帧 zstd、JSONC / TOML、plan 的排序去重与 300 条上限 |
| 市场写 | `scripts/rust-marketplace-write-contract.mjs` | 73 | 8 条安装 / 卸载 / MCP 路由：响应、请求之后的文件树、**逐帧钩子**（按 Node 真实重载条件） |
| 导入写 | `scripts/rust-import-write-contract.mjs` | 47 | apply-one / apply 的落盘内容与文件树、`plugins_changed` / `instructions_changed` 帧 |
| 资源 | `scripts/rust-assets-contract.mjs` | 53 | 资产 MIME / 路径校验，视频 Range 的全部怪癖；**逐字节**比 body |
| Git | `scripts/rust-git-contract.mjs` | 64 | 固定身份与时间构造同一个仓库（sha 两边一致）；动作 + 紧随其后的 status/diff 钉住盘上效果，逐帧比 `git_changed` |
| 回合 | `scripts/rust-turn-contract.mjs` | 6 用例 / 70 事件 + 70 帧 | 真实 `AgentRuntime` + 桩 `fetch` 跑完整回合：事件原文、广播帧、出站请求体、会话文件；含输出上限截断两条（正文截断续写 / 工具参数截断不执行）与断流重连一条（`reconnect` 三态 + 重发请求）；`meow-core` 的回合循环必须逐字节复现 |
| 工作区文件 | `scripts/rust-workspace-contract.mjs` | 42 | dir 排序与边界、file 的 1MB / 二进制 / UTF-8 坏字节、raw 的 20MB 上限；大响应只比长度 |
| 循环护栏 | `scripts/rust-guards-contract.mjs` | 23 | `TurnBudget`（token 上限 / 缓存 0.1 折算 / `rebase` 只降不升 / 12 次只读窗口的 A-B 横跳）与 `LoopGuard`（3/5/8 分级 + 同参同输出指纹 + 第 9 次硬阻断）的场景逐步回放 |
| 请求投影 | `scripts/rust-projection-contract.mjs` | 48 | 图片/文档保留数（含 `keep <= 0` 原样返回）、thinking 切点、滞回裁剪（自定义触发/目标线）、主路径组合、按协议组合、`stripThinkingBefore` 与保留段边界、`shrink_tool_outputs` / `collect_old_tool_outputs` 的边界 |
| 溢出降级 | `meow-core/src/escalation.rs`（单测） | 3 | 0.5 投影优先、1 抽尾的落盘 locator 复用、已收缩过就不再剪（配合 `compaction_turn` 的 stage 3 契约证明前两档是 no-op） |
| 工具纪要 | `meow-core/tests/tool_digest.rs` | 1 | stage 2：选段口径、辅助请求体（system 提示词 + `#callId tool` 条目、`max_tokens` 2048）、`[summarized]` 改写、`tool_digest` 与 `source:"compaction"` 两条会话记录 |

本轮新增的模块契约（2026-12-11）：

| 模块 | 测试 | 说明 |
|---|---|---|
| 会话管理 | `meow-server/tests/session_manage.rs`（9） | `POST /sessions/{delete,branch}`：分支文件逐行、`imageRefs` 改写、`state.json`、目录树，与真 Node 服务端对拍 |
| 会话运行态 | `meow-server/tests/session_runtime.rs`（10） | `GET /session/{context,tools}` + `POST /session/checkpoint`：估算 / 锚点 / 工具目录键序 / 检查点落盘 |
| 会话设置 | `meow-server/tests/session_settings.rs`（14） | `permissions` / `mode` / `architecture` / `agent-profile` / `model`：条目键序、错误文案、模式注记幂等、两个广播 |
| 诊断 | `meow-core/src/diagnostics.rs`（17）+ `meow-server/tests/diagnostics.rs`（7） | `TraceRing` 环形缓冲与三条读路由：limit 夹取、`byKind` 顺序 |
| 一次性模型调用 | `meow-server/tests/model_ops.rs`（6） | `/session/suggestion` / `/prompt/polish` / `/learning/consolidate`：出站 body 与 Node 录制逐字节 |
| 一键审查 | `meow-server/tests/review.rs` | `POST /review/start` 的判定、diff 收集、prompt 组装（成功路径固定 500 见模块文档） |
| 插件注册表 | `meow-server/tests/plugin_registry.rs`（5） | `GET /plugins` / `GET /marketplace/mine`：遮蔽顺序、ICU 排序、backfill 去重 |
| 指令装配 | `meow-prompt/tests/instructions.rs`（15）+ `routes_prompt` 单测 | AGENTS / CLAUDE / 规则 / `@`引用 / 祖先 / 预算 / 截断 / 签名；期望值由 Node 真实函数产出 |
| 记忆段 / 技能索引 | `meow-prompt/tests/{memory_section,skills_index}.rs`（4 + 7） | 两层索引 + 准则恒在、`always` 内联与截断、ICU 排序 |
| 工具面 | `meow-server/src/{tool_misc,tool_media,web_tools}.rs` 单测 + `tests/web_tools.rs`（24） | git / memory_* / session_search / update_plan / context_status、媒体分支、三种搜索后端与抓取守卫 |
| 服务商表 | `meow-server/src/{provider_registry,routes_config_providers}.rs` | 激活项回退顺序、`fallbackIds` 链、PUT 过滤条件 |
| `ask_user` | `meow-server/src/ask_broker.rs` + `meow-core` 分支 | 挂起表、中止释放、`answerText` 强制转换；端到端回合录制待补 |
| 配置控制面 | `meow-server/src/{runtime_settings,routes_config}.rs` + `tests/config_contract.rs`（10） | 17 条 `/config/*`：GET 默认体、PUT 成功体与 400 分支逐字节，别名、PUT→GET 热切换、env 初值；期望值由真 Node 服务端逐条录制 |
| 插件运行态 | `meow-server/src/{plugin_storage,routes_plugin_runtime}.rs` + `tests/plugin_runtime_contract.rs`（10） | storage 落盘字节（键序、坏文件、`undefined`）、ui-error、disabled、reload、mcp-credentials、mcp 授权/撤销、`marketplace/mcp/installed`、`config/hooks` |
| 会话补漏 | `meow-server/src/routes_{session_extra,session_compact,session_restore,workspace_files}.rs` + `tests/session_extra_contract.rs` | `GET /session` 的磁盘可还原字段、`/session/compact`（接 `compaction_hook::perform`）、`checkpoints/restore` 的派生会话、`workspace/files`（rg 参数与忽略表）、`provider/models` |
| 侧栏写侧 | `meow-server/src/routes_side_write.rs` + `tests/side_write_contract.rs` | 14 条：新会话（`sessions/side`）、prompt（真回合 + SSE 慢速桩）、队列三条、steer/abort、审批响应、model/permissions/mode/context/compact |

P3 边沿件各有一套模块契约（约 1.1 万条）：`meow-tools`（定义逐字节 + ask 432）、`meow-context`（259 + 1440）、
`meow-hooks`（92）、`meow-agents`（735 + child-result 480）、`meow-approval`（298）、`meow-prompt`（410）、
`meow-edit`（3907）、`meow-mentions`（79）、`meow-session`（31）、`meow-sandbox`（1086 + 执行器 17）、
`meow-patch`（1693 + 105）、`meow-mcp`（纯函数 98 + 传输 10 场景）、`meow-lsp`（435+ + 进程 7）。

写路由的契约除响应外都还比**请求之后的文件树**——写路径只回 `{ success: true }`，只比响应等于没验；
带不可见副作用（plugin reload / 指令缓存失效）的还比**逐帧钩子**。
市场 / 第三方 / 导入的录制用 `node --import` 注入 `fetch` 桩，Rust 侧注入 `net::Transport` 桩：零真实网络。

## 模型流录制（给阶段 2/3 做双跑差分）

`MEOWCODE_RECORD=<目录>` 打开 Node 侧的录制（`src/agent/stream-recorder.ts`）：每个模型请求写一个
`<序号>-<协议>.json`，含出站请求体与入站 SSE 原始字节（**保留 chunk 边界**）。未设置时所有入口
都是空操作。刻意不录请求头（API key 在里面），URL 的查询串与片段整段丢掉。

录制句柄挂在 Response 对象上（WeakMap），所以缓存分级降级、context editing、thinking、
400 降级、增量链失效这些**失败重试的请求也留得下记录**——那正是最需要看的。

事件流（`AgentEvent` + seq）由 runtime 产出，等阶段 3 迁回合循环时再补。

## 双端同跑对照（开发期）

`node scripts/rust-dev-parity.mjs`（`pnpm test:rust:parity`）：在同一个临时根上先后拉起
**真实的 Node 服务端**与 **Rust 旁路**，逐条比只读路由的状态码与响应体（绝对路径换 `<root>`，
时间戳 / uuid 等易变字段换占位符）。和录制式的契约脚本互补——它问的是两个活进程，
用来发现「新迁的路由在真实工作区里到底一样不一样」。

2026-12-11 跑 **27/27 一致**（连跑三遍）。这一批修掉的差异：

| 路由 | 修法 |
|---|---|
| `/session/tools` | 工具目录补齐 `run_code`（QuickJS 沙箱）/ `diagnostics` / `tool_search` / `task`（按会话档位重写）/ 插件创作三件套，并改成 Node 的顺序：base → `admit` → MCP → 插件动态工具 |
| `/session/context` | 用同一份目录算 `tools` 桶；`system` / `skills` / `other` / `skillCount` 本来就一致 |
| `/plugins` | 补 `toolNames` / `commandNames` / `hookEvents` 与顶层 `commands`（取自内置插件源码的注册表；电脑控制插件按 `MEOWCODE_COMPUTER_HOST` 收窄） |
| `/rules` | Node 的 `Stats.mtime` 把小数毫秒四舍五入，Rust 之前截断（差 1ms）；新增 `mtime_date_ms` 供需要 Date 语义的读取点，`mtime_ms` 保留浮点语义给插件指纹 |

## 与 Node 端刻意不同的地方

`meow-store` 的目标是「结果与 Node 逐字节一样」，但下面这些边界是有意不追的：

- **只读**：不写 `index.json`、不写 `.search/` 影子索引。两个进程并存时同一个缓存文件不该有
  两个写入方。代价是没有磁盘兜底，所以进程内缓存的条目上限是 5000（Node 是 200）。
- **排序**：并列时用字节序，不是 ICU 的 `localeCompare`。时间戳是 ISO 串，两者一致；
  只有文件路径里含非 ASCII 或大小写混排且其余键完全相同时才可能不同。
- **片段边界切开代理对**：Node 输出落单的代理项，这里输出 U+FFFD。
- **落单的代理项**：`serde_json` 拒绝带未配对代理项转义的行，整行跳过；Node 能解析。
- **残缺的会话头**：缺 `id` / `cwd` / `createdAt` 的会话按坏文件跳过；Node 会带着 `undefined` 输出。
- **游标字面量**：`Last-Event-ID: 0x10` 按 NaN 处理（JS 的 `Number()` 会给 16）。
- **慢连接**：SSE 订阅端跟不上广播时发一帧 `server.resync(gap)` 让客户端整流；Node 端是无限缓冲。
- **历史回放零拷贝**：会话文件本来就是 `JSON.stringify` 的产物，`/session/messages` 把消息体原样
  拼接进响应，不做 `Value` 树重建。结果与 Node 逐字节相同，代价是恢复条目不做改写——Node 在
  加载会话时会补写中断回合的 `turn_end`，而「当前会话」一定是已经加载过的那个，所以读原文件
  与 Node 的内存状态一致。
- **畸形 JSON body 的错误文本**：`PUT /memory/file` 收到解析不了的 body 时，两边都回
  400 `invalid_request`，但 message 不同——Node 给的是 V8 的位置信息
  （`Bad escaped character in JSON at position 99 (line 1 column 100)`），Rust 给不出逐字相同的文本。
  渲染层不会发畸形 body，这条只在契约测试意外构造时出现。
- **索引描述截断切到代理对**：description 折叠后按 UTF-16 码元截到 200，边界正好切开代理对时
  Rust 丢掉整个字符，Node 会留一个落单的代理项。规则标题的 120 码元截断同理。
- **`current_cwd` 的启动偏差**：规则与架构图路由在 `cwd` 缺省时用 `state.json` 的
  `lastSessionFile` 推 Node 的当前会话。Node 启动时 `runtime.restore()` 失败会让
  `runtime.current` 变成空，而 `state.json` 仍留着旧值——文件不存在或头部解析不了时两边一致，
  只有「文件能解析但 Node 加载失败」这一种情况 Rust 会给出 Node 不会给的 cwd。
- **`/harness/*` 没有工作区边界**：Node 侧是裸 `path.join`，`.meowcode/harness` 被链接到
  工作区外时照读照删。Rust 刻意对齐，没有擅自加 `resolve_within_workspace`（加了就是行为漂移）。
  要收紧得先在 Node 侧改。
- **架构 id 的数值排序**：`localeCompare(…, "en", { numeric: true })` 在 `[a-z0-9-]` 这个
  字母表上等价于「数字段按数值、其余按 `-` < 数字 < 字母」。数值相等时（`01` vs `1`）回退到
  原始数字串的字典序。
- **Git 分支排序的 locale**：Node 的 `a.name.localeCompare(b.name)` 不带 locale，取宿主默认
  locale（跨机器本就不稳定）；Rust 钉成 ICU 的 `en`（与技能排序同一取法）。ASCII 分支名
  （含大小写混排）一致，CJK 名称可能与宿主默认排序不同。
- **Git 的畸形 body**：Node 的 `readJsonBody` 抛 V8 异常、被 `sendGitError` 包成 500
  `git_failed`（文案带 V8 位置信息）；Rust 也给 500，但 message 是稳定文案。JSON `null`
  根节点在 Node 会因读属性抛 TypeError（500），Rust 当空对象处理，可能落 400。
- **机器人贡献者开关不热更**：`PUT /config/bot-contributor` 只改 Node 进程的环境变量；Rust
  旁路只读启动时的环境，git 身份注入要重启旁路才跟随。
- **视频流的 sessionId 回退**：会话文件存在、但 Node 那边既不是前台也不在后台跑的 sessionId，
  Node 回退前台 cwd，Rust 用该会话文件里的 cwd（`routes_assets.rs` 的 `stream_workspace`
  注释里写明）。
- **416 的 content-length**：Node 对不可满足的 Range 用 chunked 空 body，axum 会补
  `content-length: 0`；契约不比较这个由传输层决定的头。
- **「无活动会话」的回落**：Node 启动时 `state.json` 不可用会 `loadLatestForWorkspace`
  （工作区里最近更新的会话），所以几乎没有「无会话」状态；Rust 用
  `meow_store::active_cwd(sessions_dir, workspace)` 复刻，规则 / 架构图 / Git / 资源流 /
  工作区五条路由族统一改用它（路径比较用 `js::same_path`，比 Node 的逐字比较宽松一点）。
- **目录排序的 locale**：`/workspace/dir` 的 `localeCompare(name, undefined, {sensitivity:"base"})`
  同样钉 ICU 的 `en` + primary 强度；汉字与拉丁混排、汉字之间的顺序与宿主默认 locale（zh-CN）不同，
  契约里的 CJK 名字只出现在单条目目录里。

## 刻意对齐的 JS 语义

`meow-store/src/js.rs` 集中了这些，改之前先看测试：

- 偏移一律按 UTF-16 码元计（`String.prototype.length` / `slice` / `indexOf`）；
- `toLowerCase` 含希腊词尾 sigma 规则（`ΟΔΟΣ` → `οδος`），折叠改变长度时整体回退原文；
- `\s` 比 Rust 的 `char::is_whitespace` 多 U+FEFF、少 U+0085；
- `mtimeMs` 用与 libuv / Node 相同的算式 `秒 * 1e3 + 纳秒 / 1e6`，保证与落盘的索引值逐位相等。
