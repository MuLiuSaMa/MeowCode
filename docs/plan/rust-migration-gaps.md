# 还差什么没迁（2026-12-11 后半程核对）

> 这份文档只回答一个问题：**今天还差哪些东西没有迁到 Rust**。
> 完成度与逐条账目在 [`rust-migration-status.md`](rust-migration-status.md)，
> 删 Node 源的前置在 [`rust-deletion-plan.md`](rust-deletion-plan.md)，
> 已知偏差在 [`../../meowcode-rs/README.md`](../../meowcode-rs/README.md)。
> 所有数字都是本轮实测（`cargo test`、`node scripts/rust-dev-parity.mjs`、记账脚本扫 `routes_*.rs`）。

## 0. 一句话结论

**路由面已经到顶，双端只读对照 27/27 逐字节一致；剩下的全是「单个能力」而不是「一整块没写」。**

| 维度 | 现状 | 缺口 |
|---|---|---|
| 路由 | Node 148 条路径 / 170 个方法分支；Rust 已实现 **147 / 169** | 仅 `POST /plugins/{id}/rpc` |
| 主路接管 | **已开**：`MEOWCODE_SIDECAR_PRIMARY` 未设置即 strict（整张表给 Rust、不回落），只有 strict 可用（完整 Node 服务端已删，graceful/off 档位代码保留但无可用回落目标）；只有 `POST /plugins/{id}/rpc` 与 CORS 预检留给 Node | 真机桌面冒烟未跑；`rust-main-path-smoke.mjs` 35/35（只起 Rust） |
| 宿主能力 | 回合、工具、队列、压缩、审批、`ask_user`、`update_plan`、诊断、斜杠命令、`task` 子 Agent、`/review/start`、侧栏、PDF、缩图、子 Agent 续聊 | 见 §3（**全部接线**；插件 JS 经薄 Node 宿主桥） |
| 配置热切换 | 16 条 `/config/*` 路径（26 个分支）**全部有读取方**（含 bot-contributor） | 无 |
| 工具目录 | 31 条可执行 + `admit` + 插件三件套，顺序与 Node 一致 | `run_code` 在 `ask` 档只跑只读子集（见 §3） |
| 双端同跑对照 | `node scripts/rust-dev-parity.mjs`：**27/27**（连跑三遍） | 只有只读路由；写路由没有同跑对照 |
| 主路单跑冒烟 | `node scripts/rust-main-path-smoke.mjs`（`pnpm test:rust:main`）：只起 Rust，35/35（建会话 → 读面 → 工具/上下文 → 插件/配置 → `/event` → 提交 → 改名落盘） | 只在临时根上跑；真机桌面未跑 |
| 不能迁的 | — | 插件 JS 执行本体（终点形态：薄 Node 宿主；`/plugins/{id}/rpc` 由侧车直连，命令/动态工具/注册表经 Rust 本机回环转发）、Electron 主进程 |

## 1. 路由：只剩一条没实现

| 路由 | Node 出处 | 为什么没迁 |
|---|---|---|
| `POST /plugins/{id}/rpc` | `server.ts:3738` | 在 Node 进程内用 jiti 执行插件代码（`pluginSystem.registry.getRpc(id, method)`）。Rust 没有 JS 运行时。 |

两条备选路径（都不便宜）：

1. **内嵌 JS 引擎**（`deno_core` / `quickjs`）：要把插件 SDK、`api.fetch`、storage、UI 通道、hook 总线一起重做，等于重写插件宿主；
2. **保留 Node 里的薄插件宿主**：Rust 把 rpc 转回去。这也正是 `rust-deletion-plan.md` 已经写过的终点形态——**不是零 Node，而是「Rust 服务端 + 薄 Node 插件宿主 + Electron 主进程」**。

## 2. 接管：主路默认交给 Rust（2026-12-11 收口）

`desktop/rust-sidecar.cjs` 的判定现在分三档（`sidecarPrimaryMode`）：

| 档位 | 触发 | 行为 |
|---|---|---|
| `strict`（默认） | `MEOWCODE_SIDECAR_PRIMARY` 未设置 | **整张路由表**给 Rust；旁路没起来直接 502（不回落） |
| ~~`graceful`~~ | 已删除 | 完整 Node 服务端已删，回落目标只剩薄插件宿主，不再提供该档 |
| `strict` | `=1/true/on/yes` | 不回落；旁路没就绪直接 502 + `sidecar_unavailable`，用来验收「只靠 Rust 也接得住」 |
| ~~`off`~~ | 已删除 | 完整 Node 服务端已删，该档不再可用 |

例外只有 `NODE_ONLY_ROUTES`：`POST /plugins/{id}/rpc`（需要 JS 宿主，见 §1）与 CORS 预检（`OPTIONS`）。
`GET /event` 与 `POST /session/prompt` 不再需要单独的 `PRIMARY_ROUTES`——它们和其余写路由一样随整张表接管，
这样「回合在 Rust、事件在 Node」的分家从结构上消失。

**旁路表（`off` 档）仍是 72 条路径 / 83 个分支**；没进这张表的 76 条路径在 `graceful` / `strict` 下已经由
Rust 服务，不再存在「Rust 写成功、Node 不知道」的问题——Node 只剩插件 rpc 一条路由。

> 分组按路径计（方法分支合计 90），16 + 7 + 13 + 5 + 35 = 76。

| 分组 | 条数 | 未接管的原因 |
|---|---:|---|
| `/config/*`（开关族 + `hooks` + 沙箱探针） | 16 | 读写的是 **Rust 的** `RuntimeSettings`；Node 的 runtime 有自己的副本。要等主路开关 |
| 插件运行态（ui-error / disabled / reload / mcp-* / `marketplace/mcp/installed`） | 7 | `disabled` / `reload` / `mcp-credentials` 只改 Rust 进程的清单与环境；`storage` 已单独接管 |
| 侧栏写侧（`/side/session/*` + `/side/approval/response`） | 13 | Rust 侧侧栏会话文件、队列与回合线程都齐（事件进同一个 `EventHub`，Node 也没有独立的 `/side/event`）；没接管是因为 `off` 档下 Node 还在跑主路，两边的侧栏队列会各排各的 |
| 会话补漏（`GET /session`、`/session/compact`、`checkpoints/restore`、`workspace/files`、`provider/models`） | 5 | 前三条依赖活跃 runtime 的压缩闸门 / 快照栈；后两条是纯读，随主路一起切 |
| 其余（`/event`、`/session/prompt`、queue/*、子 Agent、诊断、设置族、管理、审查、模型单点、`/plugins`、学习） | 35 | 同上：跨进程状态对不上（回合、SSE、子 Agent 表、队列、插件注册表）。`/plugins` 本身已逐字节对齐（对照 27/27 里就有它），不接管是因为它与 `disabled` / `reload` 写路由成对使用 |

> 也就是说：**「没迁」几乎只剩 1 条；剩下的是「迁了但还没切」**。
> 切的动作是一次性的（打开 `MEOWCODE_SIDECAR_PRIMARY=1` 并把 `PRIMARY_ROUTES` 扩到整张表），
> 前提是 §3 的能力项与 §7 的验证缺口先收掉。

## 3. 宿主能力：全部接线（2026-12-11 深夜）

| 能力 | 现状 | 已知偏差 | 位置 |
|---|---|---|---|
| ~~`run_code` 的审批桥~~ **已补** | 事件出口（`approval_required` / `approval_resolved`，callId `${parentCallId}:host:${seq}`）、审批记录进会话日志、命令 policy / 删除确认 / 已记住审批 / auto 放行原因 / 拒绝文案；`ask` 档逐调用阻塞等 `POST /approval/response` | — | `tool_exec.rs`、`turn_host.rs`、`meow-core/src/turn.rs` |
| ~~计划模式守卫~~ **已补** | `withinPlansDir` 只放行 `<workspace>/plans/`，命令一律拒绝（`planModeRejection` 逐字）；`with_chat_mode` 接会话 mode | — | `tool_exec.rs`、`turn_host.rs` |
| ~~压缩预热生成端~~ **已补** | 阈值 / 熔断 / aux provider / `compaction_warmup` 事件 / 取消点 | — | `meow-core/src/compaction_hook.rs`、`turn.rs` |
| ~~插件启用态与命令执行~~ **已补：薄 Node 宿主桥** | Electron 在 Node 就绪后经 stdin `{"type":"peer","url":…}` 注入地址（`:None` / null = 宿主离线）。宿主在线时：`GET /plugins`、`GET /marketplace/mine`、`disabled` / `reload` / `mcp-credentials` / `mcp/authorize` / `mcp/revoke` / `marketplace/mcp/installed` / `ui-error` 原样转发；prompt 的插件代码命令走 `POST /internal/command-resolve`；动态工具定义进工具目录、按名执行走 `POST /internal/tools/execute`；`requiresApproval` 的调用与 `run_code` 同一个审批 broker / 事件 / 日志，只读会话拒绝，无审批通道 fail-closed | 插件 JS 仍在 Node（终点形态，见 §1）；宿主离线回落本地静态兜底；deferred 工具按 Node 的可见集发 schema | `node_peer.rs`、`routes_plugin_registry.rs`、`routes_plugin_runtime.rs`、`slash_commands.rs`、`turn_host.rs` |
| ~~PDF 文本层~~ **已补** | `pdf-extract 0.12` 的 `extract_text_from_mem_by_pages`，一次抽全页缓存，`HostToolRunner` 注入真引擎 | 文本换行 / 空格与 pdfjs 不逐字节一致（分页语义一致） | `pdf_engine.rs` |
| ~~图片缩图器~~ **已补** | `NativeShrinker`（`image 0.25`）逐条复刻 `nativeImage`：1568 / 4MiB、4 轮 ×0.7、JPEG 质量 88→50、PNG 两轮后转 JPEG | 缩放像素与编码字节与 Skia 不逐字节一致 | `meow-tool-media/src/native_shrink.rs` |
| ~~子 Agent 续聊入口~~ **已补** | `POST /session/subagents/{id}/prompt` 校验后投递到父会话 actor（`task mode=resume` 真实续聊），回 `200 {started:true}` | 无 live 表（不判 409 仍运行）；与父回合串行排队；启动期错误只记日志 | `routes_subagents.rs`、`routes_prompt.rs` |

## 4. 配置热切换：16 条全部有读取方（本轮收口）

| 设置 | Rust 侧谁在读 | 结论 |
|---|---|---|
| `sandbox` | `meow-tool-exec` 的 `run_command` / `shell` 读 `get_sandbox_settings()` | ✅ 生效 |
| `providers`（列表 + 激活项） | `provider_registry`（回合、`/session/context`、辅助任务、`git commit-message`） | ✅ 生效 |
| `provider-fallback` | `routes_model_ops` 的辅助调用失败 → `plan_fallbacks` 链首重试一次 | ✅ 生效（只一跳；Node 的辅助调用本来也不做故障转移） |
| `memory` | `settings_bridge::load_instructions` → `include_memory`；`tool_catalog` 同步撤下 `memory_*` | ✅ |
| `instructions` | 主路、`/session/compact`、`routes_side_write` 三处都走 `settings_bridge::load_instructions` | ✅ |
| `learning` | `/learning/consolidate` 与 `/learning/items` 的 `enabled` | ✅ |
| `aux-model` | `settings_bridge::utility_provider`（suggestion / polish / learning 三条辅助调用） | ✅ |
| `agent-limits` | `task_runtime::profile_runtime` → `subagent_limit_for ?? maxSubagents` | ✅ |
| `web-options` | `web_tools` 的三个读取点 + `search_available` | ✅ |
| `proxy` | 主回合 transport、`ServerTurnHost::new`、web 工具、辅助调用 | ✅ |
| `speech-style` | 回合开始按当前风格追加注记（等价 `ensureSpeechStyleContext`） | ✅ |
| `bot-contributor` | `meow-tool-exec::env::set_bot_hooks_override`（shell 与后台 job 共用），PUT 与启动时推进 | ✅ |

契约 / 集成测试逐用例切 env 时用 `RuntimeSettings::reseed_from_env()`（Node 那边每个用例是一个新进程）。

## 5. 工具目录：与 Node 同构

Node 的 `computeTools()`（`runtime.ts:2155`）发**全部**静态定义 − 不支持搜索时的 `web_search`
+ `admit` + MCP + 插件动态工具。Rust 现在发同一张表、同一顺序（base → `admit` → MCP → 插件三件套）：

- 静态 29 条里除 `task` 外都在 `EXECUTABLE_TOOLS`（31 条，含 `ask_user` / `context_status` /
  `session_search` / `diagnostics` / `tool_search` / `run_code` / 插件三件套）；
- `task` 由 `task_runtime::tool_catalog_with_task` 按会话档位重写后插回 `run_command` 与 `update_plan` 之间；
- `admit` 由治理层追加；插件三件套在装配层最后追加。

`/session/tools` 与 `/session/context` 用同一份目录，双端一致。剩下的差异只有 `run_code` 的执行面（§3）。

## 6. 明确不迁的

| 项 | 原因 |
|---|---|
| Electron 主进程（`desktop/*.cjs`） | 窗口、菜单、托盘、自动更新、路径解析都在这里；迁移收益为零 |
| 插件 JS 执行（`/plugins/{id}/rpc`、代码式命令、hook 脚本由插件触发） | 需要 JS 运行时，且插件注册表反向依赖 `src/agent/tools.ts` |
| `browser-host` / `computer-host` 客户端 | 它们本就是 Electron 回环控制面的客户端 |

## 7. 验证缺口（比功能缺口更值得先补）

| 项 | 现状 |
|---|---|
| 新迁模块的契约来源 | `/config/*`（S14）是从**真 Node 服务端**逐条录制的；插件运行态、会话补漏、侧栏写侧、诊断、斜杠命令、`task`、插件创作这七批的测试是从 Node **源码**读出来写的，没有录制对拍 |
| 双端同跑对照 | `node scripts/rust-dev-parity.mjs`（27 条只读路由，**27/27**）；没有覆盖写路由 |
| 端到端回合 | `ask_user` / `update_plan` / `promptTooLarge` / `task` 只有分支测试与 2 条集成，没有录制的回合 fixture |
| 指令装配 | `meow-prompt` 的 15 条契约由 S12 用 rustc 独立编译 + Node 差分验证；主线程只跑了 `cargo test`，没有对真 Node 的整段对拍 |
| 写路由对照 | 目前所有写路由靠「Node 录制 → Rust 回放」的单向契约，没有两个活进程同跑 |

## 8. 建议顺序

1. ~~**成批接管 + 主路冒烟**~~ ✅：接管已开（strict 唯一档），`rust-main-path-smoke.mjs` 35/35。剩下的是**真机桌面**跑一遍（Electron 没在 CI 里）。
2. ~~**`run_code` 的审批桥**~~ ✅ / ~~**压缩预热生成端**~~ ✅ / ~~**插件命令与动态工具**~~ ✅（薄 Node 宿主桥）。
3. **真机桌面冒烟**：Electron 里跑 strict（含插件安装、动态工具调用、PDF 读取、子 Agent 续聊）。
4. **提交资产**：`meowcode-rs/`、`fixtures/`、`scripts/rust-*.mjs` 目前仍未进 git（见 `rust-deletion-plan.md` §0）。契约是**不可再生资产**，删 Node 之前必须先落库。

## 9. 本轮补齐（2026-12-11 晚，均已复核）

| 项 | 内容 | 验证 |
|---|---|---|
| `run_code` ask 审批桥 + 计划模式守卫 | 见 §3（事件出口 / 审批日志 / callId / policy·删除确认·已记住·auto 原因全接） | `approval_e2e.rs` 2 条（批准落盘 + 日志、拒绝不落盘）与 `tool_exec` 单测全绿 |
| 批次契约（53+5+3） | `batches_contract` 逐字节对拍 Node 录制：53 条路由用例 + 5 条工具用例 + 3 条插件创作定义；无 ignore | `cargo test -p meow-server --test batches_contract` 全绿 |
| 薄 Node 宿主桥 | stdin `{"type":"peer"}` 注入 + `/internal/command-resolve` + `/internal/plugins/tools`（可见定义 + 全量审批标记）+ `/internal/tools/execute`；`/plugins`、`/marketplace/mine`、插件运行态写路由、`mcp/authorize` 等原样转发；动态工具进目录、执行走宿主，`requiresApproval` 走同一个审批 broker | `node_peer_e2e.rs` 1 条（透传 / 命令 / 只读拒绝 / fail-closed / 离线回退）；`server.plugins.test.ts` 新增 4 条内部接口用例；`rust-sidecar.test.ts` 38 条 |
| PDF 文本层 | `pdf-extract` 真引擎（按页缓存）+ `HostToolRunner` 注入 | `cargo test -p meow-server pdf` 通过（含最小 PDF 抽取与坏字节） |
| 图片缩图器 | `NativeShrinker` 复刻 `nativeImage` 语义 | `cargo test -p meow-tool-media native_shrink` 5 条 |
| 子 Agent 续聊 | `POST /session/subagents/{id}/prompt` 投递父会话 actor，真实 `task mode=resume` | `cargo test -p meow-server --test subagents` 契约不变通过 |
| magpie 覆盖层并入服务商表 | `provider_registry` 读 `MEOWCODE_MAGPIE_FILE` + `MEOWCODE_PROVIDER_PREFS`，按 `readMagpieProviders` 的回环/前缀/去重/字段映射规则合并；否则设置里选中的 `magpie/…` 会静默回落到第一条服务商 | `tests/provider_magpie.rs`（过滤/映射/去重/激活项） |
| 会话列表并发缓存 | 根因是 `IndexCache` 全局锁把并发请求串行化；改为 `Arc` 快照 + 目录指纹（文件名+size+mtime）命中直接复用已排序结果。实测（10 会话×60 条，并发 20）：**~4.3k QPS / p50 4ms**（修复前 ~1.2k / 16ms；Node ~2–2.9k / 9ms） | `meow-store` 单测 + 双端基准 |
| 首字 / 速度口径 | 首个正文/思考增量到达时记 `firstTokenMs` 与本轮速度起点的时刻；速度分母改为「本轮首个增量 → 结束」（decode 段），对齐 `agent-loop.ts:377/500-510`；纯工具轮两边都不出速度 | `task_turn_contract` / `turn_contract` 逐字节通过 |
| Anthropic / Responses 流式增量 | 实时帧采集器原来只认 OpenAI `choices[].delta`：`anthropic-messages` 的 `content_block_delta` 与 Responses 的 `response.output_text.delta` 不进 `assistant_delta`，界面「等半天一次性出现」且没有首字/速度。现已映射 text/thinking/工具参数增量与增量首字计时 | `tests/prompt_anthropic.rs`（≥2 条 `assistant_delta` + metrics 带 firstTokenMs/tokensPerSecond） |
| `/session/model` 切模型 | 只切 provider（不带 `modelId`）时原实现只落盘、不切注册表：设置页已显示 DeepSeek 官方，下一回合仍打旧模型（免费额度 429，表现为「一直等待」）。`setModel` / `setActiveProvider` 都按 Node 切 `this.providerId` | `tests/session_model_switch.rs` + `session_settings` 14 条 |
| 流式事件实时出口 | **核心原因**：流中产生的事件先攒在 `buffered`，等整个 `stream_model` 结束才统一 `emit`——任何协议都表现为「等半天一次性出现」。新增 `TurnHost::live_events()` 实时出口，`ServerTurnHost` 每帧处理完立即发布（含诊断与 traceId），测试宿主保持旧的收齐路径 | `prompt_anthropic.rs` 断言首个 `assistant_delta` 比 `turn_complete` 早 ≥60ms（桩尾部停 120ms） |
| 薄插件宿主（批次 3） | `src/plugins/dynamic-tools.ts` 承接动态工具注册表（插件系统值依赖已切断）；新增 `src/plugin-host/main.ts`：strict 下 Electron fork 它，提供 rpc、`/internal/*`、`/plugins*`、`/marketplace/mine`、`/event` 广播与 reload 串行化；主进程自身请求改走同一张路由表 | 宿主探针（健康/插件/动态工具/执行/命令/rpc/事件）；`pnpm test` 全绿 |
| 批次 4/5 删源完成 | `runtime.ts` / `agent-loop.ts` / provider 栈 / `tools.ts` / B2 agent 树 / `server.ts` 已删；Node 只剩 `src/plugin-host`（+插件系统）与桌面端；测试从 2711 条收敛到 891 条（删掉的是被删实现的单测，Rust 契约仍在） | `pnpm test` 891/891、`tsc`/桌面 typecheck、宿主探针全通 |
| 停止无法中断 | 流式请求没接宿主中止信号（`SendOptions.cancel=None`），停止要等整轮流完；且中止被当 error 收尾。现已接 `CancelToken`（主会话/侧栏/子 Agent 续聊），中止立即断流；按 Node 语义落 `status=aborted`、不发 error 事件、未执行工具补「aborted」配对结果 | `tests/session_abort.rs`（首段增量后中止，0.1s 内收尾，turn_end=aborted、无 error 事件） |
| 每条对话记住模型 | 旧会话的模型被新会话切换带走：回合原用全局激活项、只切服务商不落盘。现新增 `GET /session/model`，只切服务商也写 `session_settings`（有意偏离 Node），回合按会话存的 providerId/model/effort 解析；渲染层切会话读回并覆盖展示 | `session_settings` 15 条（含 GET / 落盘）；桌面 typecheck/vitest 891 |
| 批次 6 共享件搬迁 | `stage.ts` / `reasoning-catalog.ts` → `desktop/src/lib`；`ui-slots.ts` → `src/plugin-host/support`（宿主速查与渲染层共用）；`src/agent` 整个目录删除，`src/` 只剩 `plugin-host` / `plugins` / `server` | `pnpm test` 891/891、桌面 typecheck/build、宿主探针全通 |
| ask_user 无选项 | 两类原因：① 有的 Anthropic 网关把工具参数一次性放在 `content_block_start.input`、不发 `input_json_delta`，回放只认增量导致参数为空 → 落回「请补充说明你的需求」兜底；② 模型漏 `question` 字段时兜底丢掉了选项。现回放保留 start.input；兜底在缺题干时保底保留 options/descriptions | `ask_user_e2e`（对象选项+回答续回合）、anthropic 回放新用例、core 兜底单测 |
| 审查修复（宿主桥/事件/资源） | ① `peer_passthrough` / 插件工具目录 / 命令展开改走 `spawn_blocking`，宿主卡住不再占 tokio worker；② Electron 把 Node `/event` 帧经 stdin `emit` 灌进 Rust（插件宿主广播不再丢）；③ 宿主错误文案读 `{error:{message}}`；④ `requiresApproval` 非布尔按「要审批」处理，批准后宿主掉线明确报错而不是 `Unknown tool`；⑤ `stopServer` 显式清 peer，重启不残留旧端口；⑥ 资产基址独立于 Node、preload 缓存 5s 失效 | `node_peer_e2e`、`rust-sidecar.test.ts` 39 条 |
| 事件线上层 | `meow-events` 增加按**真实 emit 点**建模的线上形状（`approval_required` / `usage` / `turn_complete` / `tool_call_progress` 的实际键序、`traceId`、side 的 `side`、联合外的 `plugins_changed` / `workspace_changed`） | 47 条线上用例 + 12 个测试；`node scripts/rust-events-wire-contract.mjs check` 一致 |
| 循环护栏与预算 | `meow-loop`：`loop-guard` + `thinking-budget` + `turn-budget`（`output-budget` 复用 `meow-context`） | 265 条契约 + 21 个测试；`node scripts/rust-loop-contract.mjs check` 一致 |
| 缓存前缀诊断 | `meow-cache`：分段 → 指纹 → 变化原因（与 `meow-providers::cache_plan` 分工，不重复实现断点计划） | 129 场景 / 576 步 + 原有 300 条；3 个测试 |
| 工具层七 crate | `meow-tool-core`（契约表 + 输出落盘/7 天清理）、`meow-tool-shared`（截断/溢出/降级 + 动态工具注册表 + `tool_search` + 分发骨架）、`meow-tool-read`、`meow-tool-write`、`meow-tool-exec`（含 QuickJS 复刻 vm）、`meow-tool-misc`、`meow-tool-media` | 各自 Node 录制契约 + Rust 测试全绿（1489 / 364 / 288 / 256 / 429 / 15 组） |
| 清理 | 删掉与 `meow-core` 重复的空骨架 `meow-agent-loop` 及其 workspace 成员 | — |

> 这些新 crate 都带 Node 录制契约，不属于 §7「新迁模块没有录制对拍」那一类。
