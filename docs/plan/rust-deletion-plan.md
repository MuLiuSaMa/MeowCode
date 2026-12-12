# 删除 Node 源：可执行清单

> 日期：2026-12-06 · 范围：`src/agent`、`src/server`、`src/plugins`、`src/lsp`、`src/git`
> 性质：只读分析，未改任何源码、未跑任何 git 命令。
> 配套文档：[`rust-migration-status.md`](rust-migration-status.md)（完成度）、[`rust-migration-remaining.md`](rust-migration-remaining.md)（未迁清单）、[`../../meowcode-rs/README.md`](../../meowcode-rs/README.md)（已知偏差）。

## 0. 结论摘要

**当前不能把 Node 源删完，也不应该现在开始删。** 可达的终点不是「零 Node」，而是「Rust 服务端 + 一个薄 Node 插件宿主 + Electron 主进程」：

- 插件执行层（jiti 加载 ESM 插件、执行 hook、注册动态工具）**没有 Rust 等价**，`meow-plugin` 的文档明确写了「不执行插件模块」；而插件注册表又反向依赖 `src/agent/tools.ts` 的 `registerDynamicTool`。这两条边决定了 `plugins/` 与 `tools.ts` 会活到最后。
- Electron 主进程（`desktop/*.cjs`，29 个文件 13,569 行）本来就明确不迁；`src/agent/browser-host.ts` 是它的回环控制面客户端。
- 渲染层直接 import 了 4 个 `src/` 文件（`stage.ts`、`reasoning-catalog.ts`、`ui-slots.ts`、`tool-contract.ts` 仅测试），这些必须先搬进 `desktop/src` 才能谈删除。

按本清单的判定（166 个非测试模块，另有 1 个 8 行 `.d.ts`，合计约 67.3k 行）：

| 分组 | 文件数 | 占比 | 行数（本表口径） | 占比 |
|---|---:|---:|---:|---:|
| **A 可立即删**（死代码） | 4 | 2.4% | 398 | 0.6% |
| **B 条件满足后可删** | 129 | 77.2% | 37,344 | 55.4% |
| ├ B1 路由已接管，只差去掉 Node 分支与回退 | 4 | 2.4% | 3,488 | 5.2% |
| ├ B2 等 `meow-core` 回合 / 工具执行器 / 插件边界 | 103 | 61.7% | 29,636 | 44.0% |
| └ B3 Rust 侧还需新增模块（当前无等价） | 22 | 13.2% | 4,220 | 6.3% |
| **C 必须留到最后**（Electron / JS 插件执行 / 无等价核心） | 34 | 20.4% | 29,671 | 44.0% |

> 文件数按表内 167 行计（166 个非测试模块 + 1 个 8 行 `turndown-plugin-gfm.d.ts`）；行数按表内 `wc -l` 求和，与目录实际 67,336 行差 77 行（±1/文件的排版口径），不影响量级判断。

三个最危险的结论性判断（展开见 §4.4）：

1. **契约将变成不可再生资产**：938 条路由契约与约 1.1 万条模块契约的 fixtures 目前**不在 git 跟踪里**（按文档约定未提交），而 12 个 `scripts/rust-*-contract.mjs` 直接 `import` Node 源、其余 fork `dist/server/server.js`。Node 一删，就再也无法重录；fixtures 丢一次，整个防漂移体系就断了。
2. **旁路还是主路**：现在 Electron 仍是「fork Node 主服务 + spawn Rust 旁路」，`meow:request` 只在命中 60 条路径时优先旁路、失败回落 Node。**只要保留回落，任何一个 Node 路由模块都不能删**。删除的前置不是某个 crate，而是「Rust 成为唯一实现、失败不再回落」这个发布策略。
3. **删除不是线性的**：`runtime.ts` 直接导入 69 个模块（自身只被 `server.ts` 引用），`tools.ts` 被插件注册表反向依赖，`server.ts` 有 159 个路由分支。真正的删除单位是三刀——`runtime.ts`、`tools.ts`、`server.ts`——而不是逐文件推进；提前删任何一个「看起来独立」的纯函数（如 `context.ts`、`types.ts`）都会让 Node 侧编译失败。

**如果只做一件事**：先做批次 0——把 `meowcode-rs/`、`fixtures/`、`scripts/rust-*.mjs` 提交进 git 并重录一遍契约。这件事不做，后面每一次删除都在消耗不可再生的对照资产。

## 1. 事实基线（可核对）

| 项 | 数值 | 核对方式 |
|---|---|---|
| 五个目录的非测试源码 | **166 个模块 + 1 个 `.d.ts`，67,336 行**（`agent` 46,675 / `server` 11,019 / `plugins` 6,599 / `lsp` 1,715 / `git` 1,328） | `find … -name '*.ts' -not -name '*.test.ts' ｜ xargs cat ｜ wc -l` |
| 五个目录的测试 | **166 个文件，45,317 行**（`agent` 133 / `server` 15 / `plugins` 14 / `lsp` 3 / `git` 1） | 同上，`-name '*.test.ts'` |
| `desktop` 渲染层测试 | 71 个文件，9,112 行 | `find desktop -name '*.test.ts'` |
| Rust 工作区 | **34 个 crate**，源码 128,337 行 + 测试 37,704 行，1,224 个 `#[test]`/`#[tokio::test]` | `meowcode-rs/Cargo.toml` 的 members；`find … -name '*.rs'` |
| Rust 路由接管 | **60 个唯一路径 / 67 个方法+路径条目**（`desktop/rust-sidecar.cjs` 的 `SIDECAR_ROUTES`） | `grep -o 'method: "[A-Z]*", path: …'`；旧文档写 57/65，是 12-05 的快照 |
| Rust 已实现但**未**接管 | `GET /global/health`、`GET /event`、`POST /session/prompt` | `meowcode-rs/meow-server/src/lib.rs:88-105` |
| Node 路由分支 | **159 个** | `grep -c 'pathname === "' src/server/server.ts` |
| 契约 fixtures | 58 个目录 + `cases.json`（`ls` 共 59 项），59 个 `scripts/rust-*.mjs` | `ls meowcode-rs/fixtures`、`ls scripts/rust-*.mjs` |

**运行模型（决定删除前置）**：

```
Electron main (desktop/main.cjs)
  ├─ fork  dist/server/server.js        ← Node 主服务；package.json main、extraResources "agent-server"
  ├─ spawn meow-agent-server.exe        ← Rust 旁路；extraResources "agent-server-rust"
  └─ ipcMain "meow:request"
       命中 SIDECAR_ROUTES → 先等旁路 url，失败/超时 → waitForServerReady() 回落 Node
```

- 旁路默认开启（`MEOWCODE_RUST_SERVER` 只用于指定路径或 `off` 强制关闭），就绪超时 15s，就绪后崩溃按 1s/2s/4s 重启三次。
- 失效钩子走 `Rust stdout → 侧车 → serverProcess.send() → Node`，四类：`instructions_changed` / `harness_changed` / `plugins_changed` / `git_changed`。
- 打包时 `desktop/brand-packaged.cjs` 先 `pnpm deploy` 出 `.tmp/agent-release`，再 `cargo build --release` 暂存 `.tmp/agent-rust`；`MEOWCODE_SKIP_RUST=1` 会静默产出一个没有 Rust 的安装包（构建侧仍允许）。

## 2. 判定规则

**「可删」的单位是导入边，不是文件。** 一个文件只有在「最后一个非测试导入者消失」且「没有路由分支引用」时才可删；测试不算导入者。据此分三类、五个子类：

- **A 可立即删**：没有任何生产导入者、没有路由、没有被 `scripts/` 或 `desktop/` 引用；删掉只会少掉它自己的测试。
- **B 条件满足后可删**：Rust 侧已有（或只差接线）等价实现，前置条件可以点名。
  - **B1**：对应路由已被 Rust 接管，只差「旁路改主路 + 删 `server.ts` 分支」。
  - **B2**：实现已在 Rust crate 里且契约绿，但 Node 侧仍被 `runtime.ts` / `tools.ts` / 插件系统引用，等回合循环或工具执行器整体迁走。
  - **B3**：Rust 侧**还没有**对应模块，需要新增（但方向明确、无外部依赖阻塞）。
- **C 必须留到最后**：Electron 宿主、JS 插件执行、渲染层共享，或没有任何 Rust 等价的核心单点（`runtime.ts`、`server.ts`、`tools.ts`）。其中插件执行层可能**永远留在 Node**。

一个必须先说清的事实：`server.ts` 里的 159 个分支中，只有 60 条路径会被旁路截走；其余仍由 Node 处理。因此 B1 的删除前置里有一条是全局的——**先把旁路改成主路**（`meow:request` 对已接管路径不再回落），否则删掉 Node 分支等于在旁路崩溃时让这些路由 404。

**删除一个文件的最小闭环**（每一批都按这个顺序做）：删文件 → 删它的测试 → 用 `grep -rn 'from "\./<name>\.js"' src` 找并删掉所有 import 边 → `pnpm build:agent` 必须过（TS 会把悬空 import 变成编译错误）→ `pnpm test`。`tsc` 抓不到两类引用：按路径 `spawn` 的子进程入口（`sandbox/windows/runner.ts`）与 jiti 动态加载的插件（`plugins/builtin/*`），它们只能靠本表的「风险」列人工确认。

## 3. 逐文件清单

> 约定：`组` 列见 §2；`Rust 等价` 只写能指到文件的实现（crate/文件），没有就写「无」；`调用方` 只列非测试的直接导入者（括号里是 `server.ts` 的路由行号）；`前置/风险` 两列都是删除该文件之前必须成立的条件与删掉会失去的东西。
> 行数是 `wc -l` 的当前值（2026-12-06 扫描），与文档里旧数字的偏差来自增量提交。
>
> 删除一个文件会断掉三类东西，表里的「调用方/风险」分别对应：**编译期**（`pnpm build:agent` 的 import 图）、**运行期**（路由分支、工具执行、事件流）、**验证期**（同目录测试与 `scripts/rust-*.mjs` 的录制能力）。第三类最容易被忽略：测试会随模块一起删，但契约脚本一旦 import 了已删文件，下一次想重录就没有入口了。

### 3.1 `src/agent` 顶层：89 个模块（另 1 个 `.d.ts`）

| 文件 | 行 | 组 | Rust 等价 | 调用方 | 删除前置 | 风险 |
|---|---:|---|---|---|---|---|
| `agent-definition.ts` | 355 | B2 | `meow-agents/src/roles.rs`（`BUILTIN_AGENTS`、`EXPLORE_TOOLS`、`role_denies_tool`） | runtime、tools、harness-document、agent-profiles、server:3478 | `/agent-definitions` 已接管；模块仍被 runtime/tools 引用，等 meow-core 接手角色装配 | 角色标签与工具白名单就是权限边界，漏一条即越权 |
| `agent-loop.ts` | 730 | B2 | `meow-core/src/stream.rs` + `turn.rs`（薄循环） | runtime | 等 `meow-core` 补齐重连、治理 hook、中断/中止 | 重连预算、`MAX_TURN_STOP_BLOCKS`、hooks 调用顺序 |
| `agent-profiles.ts` | 226 | B2 | `meow-agents/src/profiles.rs` | runtime、harness-document、session-recovery、server:4798 | 等 `/config/*` 与 runtime 迁走 | 档位默认值、`MAX_SUBAGENTS_PER_TURN` 子代理配额 |
| `anthropic.ts` | 895 | B2 | `meow-providers/src/anthropic_outbound.rs` + `anthropic_messages.rs` | provider、native-compaction | 等 `meow-core` 把 `net.rs` 接进回合 | 原生压缩路径直连；thinking 三级降级 |
| `approval-rules.ts` | 194 | B2 | `meow-approval/src/rules.rs` + `meow-server/routes_approval.rs` | runtime、server:3418 | `/approval-rules` 已接管；等 runtime 审批流迁走 | 规则匹配顺序、`commandPrefix` 前缀语义 |
| `ask-questions.ts` | 83 | B2 | `meow-tools/src/ask.rs`（432 条契约） | runtime | 等 runtime | 空选项、超长文本、描述截断的归一化边角 |
| `atomic-json.ts` | 61 | B2 | `meow-fs/src/lib.rs` | 17 个模块（含 server/data-import、plugins/mcp-oauth） | 等所有调用方消失 | Windows rename 退避重试、原子写语义 |
| `browser-host.ts` | 171 | C | 无（Electron main 的回环 HTTP 控制面） | browser-tools、runtime、server | 需 Rust 重写客户端并保留 Electron 宿主协议 | env 缺失即禁用；截图/预览临时目录清理 |
| `browser-tools.ts` | 294 | C | 无 | runtime | 同上 | 浏览器写操作恒审批、外站导航审批 |
| `cache-diagnostics.ts` | 213 | B2 | `meow-context/src/cache_diagnostics.rs` + `prefix.rs` | runtime | 等 runtime | 前缀快照时序、同状态不重复发 `cacheReason` |
| `cache-profile.ts` | 297 | B2 | `meow-providers/src/cache_plan.rs` | anthropic、provider、native-compaction、runtime | 等回合循环 | 网关降级是进程级全局状态，重启才复位 |
| `child-result.ts` | 299 | B2 | `meow-agents/src/child_result.rs`（480 条） | agent-definition、runtime、workflow-runtime | 等 `task` 子代理迁走 | fail-closed 校验：缺证据/缺角色即拒 |
| `code-mode.ts` | 489 | B2 | `meow-tool-exec/src/code_mode.rs`（QuickJS） | tools | 等工具执行器全迁 | 超时、调用上限、host 工具桥 |
| `command-policy.ts` | 172 | B2 | `meow-approval/src/policy.rs` | runtime | 等 runtime | 策略文件合并顺序（后写覆盖前写） |
| `command-risk.ts` | 217 | B2 | `meow-approval/src/risk.rs` | runtime | 等 runtime | 删除类命令启发式；误判即漏审批 |
| `commit-message.ts` | 219 | B3 | 无（要调活跃模型；Rust 没有 `generate_commit_message`） | runtime、server:1950 | 先决定 `/git/commit-message` 是保留还是 Rust 新增 | 提示词与清洗是产品行为，不是纯函数 |
| `compaction.ts` | 423 | B2 | `meow-context/src/compaction.rs`（纯函数）+ `meow-core/src/resume.rs` | agent-loop、native-compaction、provider-fallback、runtime | 等上下文治理接进 `turn.rs` | `createCompactionSummary` 是模型调用，未迁 |
| `context.ts` | 752 | B2 | `meow-context`（`estimate.rs`/`breakdown.rs`/`trim.rs`/`prefix.rs`） | 15 个模块 | 等 runtime/provider 迁走 | 文档页数估算、UTF-16 码元口径 |
| `diff.ts` | 314 | B2 | `meow-edit/src/diff.rs` + `meow-core/src/approval.rs::preview_diff` | runtime、session-store、tools、server/rewind | 等这些调用方 | 五种审批预览形状（write/edit/multi/delete/move/patch） |
| `edit-content.ts` | 411 | B2 | `meow-patch/src/text.rs` + 编辑定位 | code-mode、diff、tools | 等 tools | CRLF/BOM、代理对偏移、定位歧义 |
| `file-mentions.ts` | 495 | B3 | `meow-mentions/src/lib.rs`（纯解析 79 条） | runtime | 纯解析已迁；`buildFileMentionContext` 注入未迁 | 注入预算、附件根收集、引用头剥离 |
| `git-tools.ts` | 282 | B2 | `meow-tool-misc/src/git.rs` | runtime、tools | 等 tools | 变更类动作的审批判定 |
| `harness-document.ts` | 995 | B2 | `meow-store/src/harness_document.rs` | runtime、workflow-runtime、server:3516-3649 | `/harness*` 已接管；等 runtime 治理层 | 校验错误文案、三档内置种子 |
| `http.ts` | 169 | B2 | `meow-providers/src/net.rs`（auth/retry/`parse_retry_after`） | agent-loop、anthropic、compaction、models-list、native-compaction、provider、responses、sse、web-search | 等 provider 栈接线 | 传输层退避不夹 `maxDelay`；abort 传播 |
| `instructions.ts` | 318 | B3 | 无（规则文件加载在 `meow-store/rules.rs`，指令装配未迁） | runtime、server:4906 | 需新增指令发现/优先级/签名失效 | `AGENTS.md` 优先级、签名变化触发缓存重建 |
| `job-tools.ts` | 209 | B2 | `meow-tool-exec/src/job_tools.rs` | tools | 等 tools | 后台命令的审批与输出上限 |
| `job-watch.ts` | 95 | B2 | `meow-tool-exec/src/jobs.rs`（`spawn_exit_watcher`） | runtime | 等 tools/jobs | 退出摘要截断 1500 字符 |
| `jobs.ts` | 423 | B2 | `meow-tool-exec/src/jobs.rs` | job-tools、job-watch、promoted-jobs、runtime、tools | 等 tools | `adopt` 归属探测、输出环、跨进程 id |
| `logging.ts` | 149 | B3 | 无（Rust 用 tracing） | server | 等 `/diagnostics` 与日志接口由 Rust 提供 | 日志轮转与裁剪 |
| `loop-guard.ts` | 466 | B3 | 无 | runtime | 需新增循环检测（3/5/8 分级 + 第 9 次硬阻断） | 双条件（参数相同且输出逐字节相同）判定 |
| `memory-extraction.ts` | 389 | C | 无（模型蒸馏） | learning/index、runtime | 需 Rust 实现蒸馏回合与阈值 | 回合间隔/最小 token 门限 |
| `memory.ts` | 376 | B2 | `meow-store/src/memory.rs` | instructions、learning/guard、memory-extraction、tools、server:5432 | 等这些调用方 | `MEMORY.md` 索引同步 |
| `models-list.ts` | 152 | C | 无（路由刻意留 Node） | server:5096、http、proxy | 需配置同步机制（`runtime.providersConfig` 会被热更新） | 缺密钥时回退进程内配置 |
| `multi-edit.ts` | 64 | B2 | `meow-patch/src/multi_edit.rs` | diff、plan-freshness、runtime、tool-input、tools | 等这些 | 跨文件路径逐个判定 |
| `native-compaction.ts` | 332 | C | 无（provider 原生压缩） | runtime | 需 Rust 新增 Anthropic/Responses 原生压缩 | 触发阈值、失败降级 |
| `output-budget.ts` | 101 | B2 | `meow-context/src/budget.rs` | agent-loop、context、runtime | 等回合循环 | 预留与安全边界 |
| `patch.ts` | 309 | B2 | `meow-patch/src/patch.rs` | diff、runtime、tools | 等这些 | 补丁解析错误文案（逐字节契约） |
| `paths.ts` | 168 | B2 | `meow-store/src/paths.rs` + `meow-tool-*/paths` + `meow-lsp/src/config.rs` | code-mode、diff、file-mentions、instructions、loop-guard、patch、rules、search、verify、runtime、tools、git、lsp、server | 等这些 | Windows 大小写/UNC/工作区边界 |
| `pdf.ts` | 418 | B2 | `meow-tool-media/src/pdf.rs` | file-mentions、tools、server（读页数） | 等 tools | pdfjs 文本层 vs Rust 解析的页/字差异 |
| `plan-freshness.ts` | 131 | B3 | 无 | runtime | 需新增清单新鲜度权重与收尾闸 | 变更权重（multi_edit 算一次还是四次） |
| `promoted-jobs.ts` | 201 | B2 | `meow-tool-exec/src/jobs.rs`（`has_adopt`/`adopt`） | runtime、jobs | 等 tools | 提升命令的归属探测与顺序回退 |
| `prompt-polish.ts` | 131 | C | 无（模型调用，路由 `/prompt/polish`） | runtime、server:4588 | 需 Rust 或保留路由 | 输入上限 4k、清洗规则 |
| `prompt-segments.ts` | 70 | B2 | `meow-prompt/src/lib.rs` | runtime | 等 runtime | 环境段键序 |
| `prompt-suggestion.ts` | 156 | C | 无 | runtime | 需 Rust | 候选可用性过滤 |
| `prompt-trajectory.ts` | 198 | C | 无（内存诊断） | runtime | 需 Rust `/diagnostics/prompt` | 每会话 20 条上限、内存驻留 |
| `provider-error.ts` | 77 | B3 | 无（`net.rs` 只有状态码分类） | agent-loop、anthropic、compaction、http、provider-fallback、provider、responses、sse | 需统一错误类型与重试判定 | 超时/请求错误/中止的区分 |
| `provider-fallback.ts` | 89 | B3 | 无（`net.rs` 有降级阶梯，没有 failover 链） | runtime、server:4754 | 需 failover 计划 | 跳数上限、墙钟上限 |
| `provider.ts` | 667 | B2 | `meow-providers/src/model_request.rs` + `net.rs` | agent-loop、commit-message、compaction、learning/learner、memory-extraction、native-compaction、prompt-polish、runtime、title-generator、web-search | 等 `meow-core` 接 `net` | 一次性请求关缓存写入；降级记忆 |
| `proxy.ts` | 174 | B3 | `meow-providers/src/net.rs`（纯函数） | http、models-list、server:4840 | `setProxyConfig` 是进程状态，需 Rust 可热更 | 环境变量优先级、no_proxy 语义 |
| `read-slice.ts` | 78 | B2 | `meow-edit/src/read_slice.rs` | file-mentions、tools | 等 tools | 行号、截断与省略标记 |
| `read-state.ts` | 61 | B2 | `meow-tool-read/src/read_state.rs` | code-mode、loop-guard、runtime、tools | 等这些 | 进程级共享表（读写工具共用） |
| `reasoning-catalog.ts` | 107 | C | 无（渲染层直接 import） | runtime、desktop/effort.ts、ModelSettingsDialog | 先搬到 `desktop/src` 或 `meow-protocol`，再删 | 档位取值是产品契约（DeepSeek 只认 low/high/max） |
| `redact.ts` | 48 | B3 | 无 | logging | 需 Rust 日志脱敏 | 密钥模式匹配 |
| `request-projection.ts` | 283 | B3 | `meow-session/src/projection.rs`（仅 retained thinking） | runtime、session-store | 需补图片/文档/附件迟滞投影 | 3 张图片/文档上限、8MB→4MB 迟滞 |
| `request-snapshot.ts` | 131 | A | 无（死代码） | 仅 `request-snapshot.test.ts` | 直接删（连同测试） | 无；若仍想要提示词快照防线，应改成 Rust fixture |
| `responses.ts` | 488 | B2 | `meow-providers/src/responses.rs` | native-compaction、provider、runtime | 等回合循环 | 函数调用合并顺序、对象别名 |
| `rules.ts` | 203 | B2 | `meow-store/src/rules.rs` | instructions、server:5529-5588 | `/rules*` 已接管；等 instructions/runtime | 规则名校验、文件边界 |
| `runtime.ts` | 10329 | C | `meow-core`（`turn.rs`/`stream.rs`/`session_log.rs`/`tools.rs`，部分） | server 与几乎所有 agent 模块（69 个直接导入者） | 等 meow-core 补齐 A 类路由所需全部状态：交互审批、配置面、侧会话、子代理模式、压缩、附件 | 单点耦合 69 个文件；删它=同时删掉半个 `src/agent` |
| `search.ts` | 471 | B2 | `meow-tool-read/src/search.rs` + `meow-tool-exec/src/search.rs` | code-mode、tools、server:1581 | `/workspace/files` 刻意不迁；等 tools | ripgrep 参数、排序、忽略规则 |
| `session-export-html.ts` | 147 | B3 | 无 | session-export、server:2760 | 需 Rust 新增导出渲染 | HTML 转义、样式内联 |
| `session-export-markdown.ts` | 231 | B3 | 无 | session-export-html、server | 同上 | 工具结果折叠、代码块围栏 |
| `session-export.ts` | 362 | B3 | 无 | 上面两个、server | 同上；导出路由仍在 A 类 | 消息重建口径（thinking/工具对） |
| `session-recovery.ts` | 229 | B2 | `meow-core/src/resume.rs`（resume 契约 8 组） | runtime | 等 runtime | 恢复时的队列/中断态 |
| `session-search.ts` | 610 | B2 | `meow-store/src/search.rs` | tools、server:2041 | `/sessions/search` 已接管；等 tools | 影子索引只允许一个写者 |
| `session-store.ts` | 2187 | B2 | `meow-session/src/store.rs` + `meow-store/src/history.rs` | runtime、session-recovery、server/data-import、server/rewind、server、server/session-derive | 等 runtime + 服务端写路由 | 索引 flush、快照/回滚日志刻意未迁 |
| `snapshot-store.ts` | 394 | B2 | `meow-snapshot`（`store.rs`/`rewind.rs`） | runtime、server/rewind | 等 runtime 的 checkpoint 调用 | blob GC、journal 保留 5 份/7 天 |
| `speech-style.ts` | 56 | B3 | 无 | runtime、server:4947 | 需 Rust 配置项 | 只影响措辞，不影响权限 |
| `sse.ts` | 173 | B2 | `meow-providers/src/net.rs`（`read_sse_frames`） | anthropic、provider、responses | 等 provider 栈 | 逐 `data:` 行派发，不是 WHATWG 空行派发 |
| `stage.ts` | 192 | C | 无（渲染层 import） | desktop 5 处、测试 | 先搬到 `desktop/src`，再删 | 阶段枚举与 `needsHuman` 两轴 |
| `stream-recorder.ts` | 96 | B2 | 无直接等价（录制层随 provider 一起死） | anthropic、provider、responses | 等 provider 栈；先把 fixtures 冻结进 git | `MEOWCODE_RECORD` 只影响测试 |
| `thinking-budget.ts` | 193 | B2 | `meow-providers/src/anthropic_outbound.rs`（`resolve_thinking_budget`） | anthropic、runtime | 等回合循环 | 三档降级与预算换算 |
| `title-generator.ts` | 194 | C | 无（模型调用） | runtime、server:2028 | 需 Rust 新增 | 一次性请求、缓存写入关闭 |
| `tool-budget.ts` | 121 | B2 | `meow-context/src/tool_budget.rs` | commit-message、instructions、learning/learner、pdf、rules、runtime、tools | 等这些 | 工具输出裁剪口径 |
| `tool-catalog.ts` | 109 | B2 | `meow-context/src/prefix.rs`（`fingerprint_tools`） | runtime | 等 runtime | delta 目录（新工具注入）未迁 |
| `tool-contract.ts` | 132 | B2 | `meow-tool-core/src/contract.rs` | tool-input、tools、types、plugins/mcp、plugins/types | 等 tools/plugins | 契约表逐字节 |
| `tool-feedback.ts` | 70 | B3 | 无 | runtime | 需 Rust 新增拒绝文案 | `invalid_arguments`/`unavailable` 两类 |
| `tool-input.ts` | 146 | B2 | `meow-tool-core`（参数校验） | runtime | 等 runtime | 宽松解析与默认值 |
| `tool-output.ts` | 75 | B2 | `meow-tool-core/src/output.rs`（落盘/7 天清理） | code-mode、runtime、tools、plugins/mcp | 等这些 | 溢出落盘命名与清理 |
| `tool-progress.ts` | 81 | B2 | `meow-core/src/stream.rs`（`ToolCallProgress`） | agent-loop、anthropic、provider、responses | 等回合循环 | `path` 在 `chars` 前的键序 |
| `tools.ts` | 2803 | C | `meow-tools/src/definitions.rs` + `meow-tool-*/` 执行器 | runtime、browser-tools、verify、plugins/mcp、plugins/registry、server | 插件注册表反向依赖 `registerDynamicTool`，需先给插件宿主换薄注册表 | 工具顺序/描述是缓存前缀的一部分；动态注册是插件唯一入口 |
| `trace.ts` | 148 | C | 无（`/diagnostics` 环形缓冲） | runtime、server | 需 Rust 诊断接口 | span 结构与截断 |
| `turn-budget.ts` | 149 | B3 | 无 | agent-loop | 需新增轮次预算与交替提醒 | 缓存读权重 0.1、签名规格 |
| `turndown-plugin-gfm.d.ts` | 8 | B3 | 类型垫片（随导出模块死） | session-export-html | 与导出一起删 | 无 |
| `types.ts` | 1509 | B2 | `meow-protocol` + `meow-events`（类型与归一化） | 55 个生产模块（另有 43 个测试） | 等所有 importers | 归一化函数（approval/session mode）与类型同形 |
| `verify.ts` | 383 | B3 | 无 | runtime | 需新增写后自动验证 | 绝不 throw 阻断写流程 |
| `video.ts` | 409 | B2 | `meow-tool-media/src/video.rs` | tools | 等 tools | ffmpeg 封装、Range 流 |
| `web-fetch.ts` | 433 | B2 | `meow-tool-misc/src/web.rs` | runtime、tools | 等 tools | 重定向链、大小上限 |
| `web-search.ts` | 595 | B2 | `meow-tool-misc/src/web.rs` | runtime、tools、web-fetch、server:4810 | 等 tools/config | 多后端归一化、`normalizeWebConfig` |
| `workflow-runtime.ts` | 717 | B2 | `meow-workflow/src/runtime.rs` | runtime | 等 runtime | 门禁回跳、角色绑定 |
| `workspace-watcher.ts` | 129 | C | 无（`fs.watch`） | server（无独立路由，向 `/event` 广播 `workspace_changed`） | 需 Rust `notify` + `/event` 接管；否则保留 Node | 400ms 去抖、200 条上限、`.git` 变化 2s 节流、Linux 非递归回退 |

### 3.2 `src/agent/exec`：12 个模块

| 文件 | 行 | 组 | Rust 等价 | 调用方 | 删除前置 | 风险 |
|---|---:|---|---|---|---|---|
| `exec/ansi.ts` | 89 | B2 | `meow-sandbox/src/capture.rs`（`AnsiStripper`） | exec/capture、job-tools、promoted-jobs | 等工具执行器迁走 | 控制序列边角 |
| `exec/capture.ts` | 129 | B2 | `meow-tool-exec/src/capture.rs`（`run_capture`） | exec/index、exec/shell、sandbox/runner-client | 等这些 | 合并 stdout/stderr 的顺序 |
| `exec/encoding.ts` | 207 | B2 | `meow-tool-exec/src/encoding.rs` | capture、index、shell、runner-client、tools | 等这些 | 旧代码页解码、UTF-8 前置声明 |
| `exec/env.ts` | 86 | B2 | `meow-tool-exec/src/env.rs` + `meow-git/src/env.rs` | encoding、index、powershell、process-tree、shell、jobs、runner-client、tools、git | 等这些 | 环境变量白名单、Python UTF-8 |
| `exec/git-identity.ts` | 37 | B2 | `meow-git/src/env.rs`（`with_bot_identity_env`） | shell、jobs、git、builtin/claude-code-hooks、server | 等这些 | 机器人贡献者开关的热更 |
| `exec/index.ts` | 20 | A | 无（barrel，零引用） | 无 | 直接删 | 无 |
| `exec/posix-shell.ts` | 61 | B2 | `meow-tool-exec/src/posix_shell.rs` + `meow-prompt/src/lib.rs` | agent-profiles、index、shell-guidance、shell | 等这些 | shell 可执行探测 |
| `exec/powershell.ts` | 78 | B2 | `meow-tool-exec/src/powershell.rs` | index、shell | 等这些 | `-NoProfile` 等参数、UTF-8 前言 |
| `exec/process-tree.ts` | 54 | B2 | `meow-tool-exec/src/process_tree.rs` + `meow-git/src/exec.rs` | capture、index、jobs、promoted-jobs、tools | 等这些 | Windows 进程树终止 |
| `exec/shell-guidance.ts` | 73 | B2 | `meow-tool-exec/src/guidance.rs` | index、tools | 等 tools | 工具描述是缓存前缀的一部分 |
| `exec/shell.ts` | 110 | B2 | `meow-tool-exec/src/shell.rs` | index、tools | 等 tools | 超时、输出上限、信号 |
| `exec/types.ts` | 59 | B2 | `meow-sandbox/src/exec.rs` + `meow-tool-exec/src/types.rs` | capture、index、shell、runner-client | 等这些 | 类型口径 |

### 3.3 `src/agent/learning`：7 个模块

| 文件 | 行 | 组 | Rust 等价 | 调用方 | 删除前置 | 风险 |
|---|---:|---|---|---|---|---|
| `learning/guard.ts` | 199 | B2 | `meow-learning/src/guard.rs` | learner、store | 等 learner/store 退场 | 学习产物的脱敏与裁剪 |
| `learning/index.ts` | 575 | C | 部分（`meow-learning` 有 store/recall/consolidate，编排没有） | runtime | 需 Rust 学习编排（信号采集→召回→蒸馏→落盘） | 学习阶段与回合事件耦合 |
| `learning/learner.ts` | 354 | C | 部分（`meow-learning/src/consolidate.rs` 只有提示词） | learning/index | 需 Rust 调模型完成蒸馏 | 模型调用与失败降级 |
| `learning/recall.ts` | 189 | B2 | `meow-learning/src/recall.rs` | instructions、index、runtime | 等这些 | 偏好摘要的排序 |
| `learning/signals.ts` | 299 | B2 | `meow-learning/src/signals.rs` | index、learner、prompt-optimize/evaluate、runtime | 等这些 | 信号提取的阈值 |
| `learning/store.ts` | 899 | B2 | `meow-learning/src/store.rs`（两层根、文件树逐字节） | instructions、index | 等这些 | 写入边界（只允许两层学习根） |
| `learning/types.ts` | 266 | B2 | `meow-learning/src/types.rs` | guard、index、learner、recall、signals、store | 等这些 | 枚举与磁盘格式 |

### 3.4 `src/agent/sandbox`：18 个模块（6 个顶层 + 12 个 Windows）

| 文件 | 行 | 组 | Rust 等价 | 调用方 | 删除前置 | 风险 |
|---|---:|---|---|---|---|---|
| `sandbox/denial.ts` | 71 | B2 | `meow-sandbox/src/denial.rs` | tools | 等 tools | 拒绝理由分类 |
| `sandbox/errors.ts` | 45 | B2 | `meow-sandbox/src/errors.rs` | runner-client | 等这些 | 错误文案 |
| `sandbox/policy.ts` | 89 | B2 | `meow-sandbox/src/policy.rs` | exec/shell、runtime、tools、server | 等这些 | 策略合并与默认值 |
| `sandbox/runner-args.ts` | 197 | B2 | `meow-sandbox/src/runner_args.rs` | runner-client、windows/runner、windows/spawn | 等这些 | 参数序列化 |
| `sandbox/runner-client.ts` | 252 | B2 | `meow-sandbox/src/exec.rs` | exec/shell、server | 等这些 | 子进程协议、超时 |
| `sandbox/types.ts` | 42 | B2 | `meow-sandbox/src/types.rs` | runtime、denial、policy、runner-client、types | 等这些 | 类型口径 |
| `sandbox/windows/abi.ts` | 91 | B2 | `meow-sandbox/src/abi.rs` | acl、ffi、index、job、spawn、token | 等这些 | 结构体布局（x64） |
| `sandbox/windows/acl.ts` | 443 | B2 | `meow-sandbox/src/win/acl.rs` | index、token | 等这些 | ACL 继承与 SID |
| `sandbox/windows/errors.ts` | 13 | B2 | `meow-sandbox/src/errors.rs` | ffi | 等这些 | Win32 错误映射 |
| `sandbox/windows/ffi.ts` | 583 | B2 | `meow-sandbox/src/win/ffi.rs` | acl、index、job、probe、runner、spawn、token | 等这些 | koffi 调用约定 vs Rust extern |
| `sandbox/windows/index.ts` | 263 | B2 | `meow-sandbox/src/win/mod.rs` | runner | 等这些 | 受限令牌/作业对象组合 |
| `sandbox/windows/job.ts` | 59 | B2 | `meow-sandbox/src/win/job.rs` | runner、spawn | 等这些 | 作业对象超时 |
| `sandbox/windows/path-boundary.ts` | 33 | B2 | `meow-sandbox/src/boundary.rs` | index、runner | 等这些 | 可写根边界 |
| `sandbox/windows/probe.ts` | 45 | B2 | `meow-sandbox/src/win/probe.rs` | runner | 等这些 | 沙箱可用性探测 |
| `sandbox/windows/runner.ts` | 147 | B2 | `meow-sandbox/src/bin/runner.rs` | 由 `runner-client` 以子进程拉起 | 等 `meow-sandbox` 执行器接进 Rust 工具 | 子进程入口路径、env 契约 |
| `sandbox/windows/sid.ts` | 35 | B2 | `meow-sandbox/src/sid.rs` | index | 等这些 | SID 字符串 |
| `sandbox/windows/spawn.ts` | 155 | B2 | `meow-sandbox/src/win/spawn.rs` | runner | 等这些 | 创建标志、句柄继承 |
| `sandbox/windows/token.ts` | 221 | B2 | `meow-sandbox/src/win/token.rs` | index | 等这些 | 令牌权限集 |

### 3.5 `src/agent/prompt-optimize`：2 个模块

| 文件 | 行 | 组 | Rust 等价 | 调用方 | 删除前置 | 风险 |
|---|---:|---|---|---|---|---|
| `prompt-optimize/candidate.ts` | 88 | A | 无（死代码） | 仅 `prompt-optimize.test.ts` | 直接删 | 无；离线评估能力一并消失 |
| `prompt-optimize/evaluate.ts` | 159 | A | 无（死代码） | 仅 `prompt-optimize.test.ts` | 直接删 | 无 |
### 3.6 `src/server`：10 个模块

| 文件 | 行 | 组 | Rust 等价 | 调用方 | 删除前置 | 风险 |
|---|---:|---|---|---|---|---|
| `server/data-import.ts` | 1669 | B1 | `meow-import/src/lib.rs` + `apply.rs`（69 + 47 条契约） | server（`/import/*`，3941-4001） | 4 条读写路由已接管；去掉 Node 分支与回退 | 八来源解析（sqlite/zstd/toml）；落盘后的 `plugins_changed`/`instructions_changed` |
| `server/extensions.ts` | 321 | C | 无（插件权限与扩展宿主） | server（`/plugins*`，3726-4168） | 插件系统整体搬迁前不能删 | 权限默认值、代码/面板大小上限 |
| `server/marketplace-community.ts` | 532 | B1 | `meow-marketplace/src/community.rs` | server（`/marketplace/community*`，4298-4341） | 3 条路由已接管 | 与官方 id 去重、502 `community_source_failed` |
| `server/marketplace-thirdparty.ts` | 707 | B1 | `meow-marketplace/src/thirdparty.rs` | server（`/marketplace/thirdparty*`，4366-4421） | 3 条路由已接管 | 游标分页、限流重试 |
| `server/marketplace.ts` | 771 | C | `meow-marketplace/src/marketplace.rs` + `install.rs` | data-import、extensions、community、thirdparty、server（`/marketplace*`、`/manual/*`、`/mcp/remove`，4190-4566） | 读+写已接管，但 `/marketplace/mine` 要读 `pluginSystem.descriptors()`，`/mcp/installed` 未迁 | 安装落盘与「何时发 plugins_changed」的条件 |
| `server/perf-probe.ts` | 56 | B3 | `meow-server/src/control.rs`（`PerfProbe`） | server（控制协议） | 控制协议迁到 Rust 后可删 | 采样序号与 perf 帧 |
| `server/rewind.ts` | 580 | B1 | `meow-snapshot` + `meow-server/src/routes_rewind.rs` | server（`/session/rewind*`，2498-2715） | 3 条路由已接管 | 派生会话、rewind 留痕、`state.json` 切换 |
| `server/server.ts` | 5827 | C | `meow-server/src/lib.rs`（路由表/SSE/鉴权） | Electron main fork、渲染层 IPC | 必须等 A 类约 60 条 + `/event` + `/config` 22 条 + 插件路由全部迁走，且 `main.cjs` 改为只拉 Rust | 159 个路由分支；最后的单点 |
| `server/session-derive.ts` | 164 | B2 | `meow-snapshot`（`derive_session_at_checkpoint`）+ `routes_rewind.rs` | server（`/session/rewind` 2430、`/session/branch` 2583） | rewind 部分已迁；`/session/branch` 未迁 | 派生会话命名/落盘 |
| `server/worktree.ts` | 402 | B2 | `meow-git/src/worktree.rs` | server（`/session/branch`，3007-3049） | `/session/branch` 迁走 | 清理/剪枝、Windows 路径 |

### 3.7 `src/plugins`：13 个顶层 + 5 个 builtin

| 文件 | 行 | 组 | Rust 等价 | 调用方 | 删除前置 | 风险 |
|---|---:|---|---|---|---|---|
| `plugins/builtin-meta.ts` | 165 | C | 部分（`meow-server/routes_marketplace.rs::builtin_detail_fallback`） | loader、extensions、server | 插件系统 | 图标/显示名/`rev` 指纹 |
| `plugins/builtin/claude-code-hooks/config.ts` | 508 | C | 无（hook 配置解析与存储） | builtin/index、server:3891 | 插件系统 | 配置 schema 与默认值 |
| `plugins/builtin/claude-code-hooks/index.ts` | 812 | C | 无（执行外部 hook 命令） | jiti 动态加载 | 插件系统；执行层不迁 | 子进程、超时、输出截断 |
| `plugins/builtin/computer-control/index.ts` | 516 | C | 无（Electron 电脑控制） | jiti 动态加载 | 桌面端能力，不迁 | 截图/输入注入 |
| `plugins/builtin/extension-authoring/guide.ts` | 357 | C | 无（API 速查文本） | builtin/index | 插件系统 | 文案与 API 漂移 |
| `plugins/builtin/extension-authoring/index.ts` | 191 | C | 无（创作工具） | jiti 动态加载 | 插件系统 | 代码模板 |
| `plugins/commands.ts` | 115 | B3 | `meow-plugin/src/commands.rs` | plugins/index | 插件执行层保留时仍需 Node 执行命令模板 | 合并顺序、模板展开 |
| `plugins/frontmatter.ts` | 26 | B2 | `meow-store/src/skills.rs` + `meow-marketplace/src/marketplace.rs`（`parse_markdown_frontmatter`） | learning/store、commands、skills、extensions、server | 等这些 | YAML 边角（多行、引号） |
| `plugins/hooks.ts` | 194 | B3 | `meow-hooks/src/lib.rs`（合并语义 92 条） | runtime、plugins/index | Node 仍要执行 handler；合并可交 Rust | transform 链、block 短路、permission 折叠 |
| `plugins/index.ts` | 106 | C | 无（插件系统门面） | server | 插件执行宿主 | 生命周期与重载 |
| `plugins/loader.ts` | 472 | C | `meow-plugin`（只读发现/描述符） | plugins/index | 执行（jiti）未迁且不打算迁 | 工厂异常、回滚、内置插件根 |
| `plugins/mcp-oauth.ts` | 554 | C | `meow-mcp/src/oauth.rs`（token 存取/刷新） | plugins/mcp | 交互式 OAuth（拉浏览器/回环回调）未迁 | 0600 token 文件、5 分钟超时 |
| `plugins/mcp.ts` | 1009 | C | `meow-mcp`（config/transport/manager） | plugins/index | 活客户端生命周期与工具注册仍绑插件宿主 | stdio/HTTP/SSE、工具目录归一化 |
| `plugins/registry.ts` | 291 | C | `meow-plugin/src/contrib.rs`（归属/冲突） | runtime、commands、hooks、index、loader | 动态工具注册绑 `tools.ts` | 冲突解决、权限拒绝 |
| `plugins/skills.ts` | 184 | B2 | `meow-store/src/skills.rs` + `meow-plugin/src/skills.rs` | instructions、learning/index、server/marketplace、server | 等这些 | 根顺序与去重 |
| `plugins/storage.ts` | 53 | C | 无（插件数据 JSON） | registry、server | 插件宿主 | 原子写、路径穿越 |
| `plugins/types.ts` | 631 | C | 无（插件 API 类型） | runtime、loader、registry、index、commands、hooks、storage、extensions + 3 个 builtin | 插件宿主 | 与渲染层/插件作者的契约 |
| `plugins/ui-slots.ts` | 433 | C | 无（渲染层 import） | desktop/plugins、extension-authoring | 先搬到 `desktop/src` | 槽位目录是宿主与插件作者的唯一真源 |

### 3.8 `src/lsp`：9 个模块

| 文件 | 行 | 组 | Rust 等价 | 调用方 | 删除前置 | 风险 |
|---|---:|---|---|---|---|---|
| `lsp/client.ts` | 320 | B2 | `meow-lsp/src/client.rs` | language-server、typescript | 等 `meow-lsp` 接进 Rust 工具 | 分帧、取消、进程退出 |
| `lsp/config.ts` | 278 | B2 | `meow-lsp/src/config.rs` + `path/win32.rs` | language-server、manager、tool | 等这些 | 可执行探测、工作区边界 |
| `lsp/format.ts` | 113 | B2 | `meow-lsp/src/format.rs` | runtime、tool | 等这些 | 诊断格式化（行列/严重级） |
| `lsp/framing.ts` | 77 | B2 | `meow-lsp/src/framing.rs` | client | 等这些 | `Content-Length` 解析 |
| `lsp/language-server.ts` | 300 | B2 | `meow-lsp/src/language_server.rs` | manager | 等这些 | 初始化/重启/关闭 |
| `lsp/manager.ts` | 326 | B2 | `meow-lsp/src/manager.rs` | runtime、tool、server | 等 runtime/tools | 单例、文件归属、空闲回收 |
| `lsp/tool.ts` | 111 | B2 | `meow-lsp/src/tool.rs` | tools | 等 tools | `diagnostics` 工具输出 |
| `lsp/types.ts` | 25 | B2 | `meow-lsp/src/types.rs` | 5 个 lsp 文件 | 等这些 | 类型口径 |
| `lsp/typescript.ts` | 174 | B2 | `meow-lsp/src/typescript.rs` | manager | 等这些 | tsserver 启动参数 |

### 3.9 `src/git`：1 个模块

| 文件 | 行 | 组 | Rust 等价 | 调用方 | 删除前置 | 风险 |
|---|---:|---|---|---|---|---|
| `git/git.ts` | 1329 | B2 | `meow-git`（`parse.rs`/`status.rs`/`diff.rs`/`read.rs`/`write.rs`/`worktree.rs`） | git-tools、server（`/git/*`）、server/worktree | 14 条路由已接管；工具与 `/session/branch` 未迁 | 写锁串行、进程树、中文路径（`core.quotepath=false`） |

## 4. 分组结论

### 4.1 A 类：可立即删（4 个文件 / 398 行）

| 文件 | 行 | 证据 | 删掉会断什么 |
|---|---:|---|---|
| `src/agent/request-snapshot.ts` | 131 | 唯一导入者是 `request-snapshot.test.ts`；`src/`、`scripts/`、`desktop/` 全仓搜索无其他引用 | 只断 213 行的测试；提示词快照这道 CI 防线消失。若仍需要，应改成 `meow-protocol` 的 Rust 快照 |
| `src/agent/prompt-optimize/candidate.ts` | 88 | 只被 `prompt-optimize.test.ts` 引用 | 离线候选池能力消失（当前没有入口调用它） |
| `src/agent/prompt-optimize/evaluate.ts` | 159 | 只被 `prompt-optimize.test.ts` 引用 | 离线评估能力消失 |
| `src/agent/exec/index.ts` | 20 | barrel 文件，零引用（`grep exec/index` 无命中） | 无 |

这四个是**唯一一批不依赖任何前置条件**的删除。验证：`pnpm lint`、`pnpm build:agent`、`pnpm test`（少 4 个测试文件），Rust 闸门不受影响。

> 注意：不要顺手删 `sandbox/windows/runner.ts`——它虽然「没有导入者」，但是由 `runner-client.ts` 以子进程方式拉起的入口；`plugins/builtin/*` 同理由 jiti 动态加载。

### 4.2 B 类：条件满足后可删（129 个文件，含 1 个 `.d.ts` / 37,344 行）

#### B1 — 路由已接管，只差去回退 + 删分支（4 个文件 / 3,488 行）

| 文件 | 行 | 对应路由（Node 行号） | Rust 实现 |
|---|---:|---|---|
| `src/server/data-import.ts` | 1,669 | `/import/{sources,plan,apply-one,apply}`（3941-4001） | `meow-import/src/lib.rs`、`apply.rs` |
| `src/server/marketplace-community.ts` | 532 | `/marketplace/community`、`/detail`、`/install`（4298-4341） | `meow-marketplace/src/community.rs` |
| `src/server/marketplace-thirdparty.ts` | 707 | `/marketplace/thirdparty`、`/detail`、`/install`（4366-4421） | `meow-marketplace/src/thirdparty.rs` |
| `src/server/rewind.ts` | 580 | `/session/rewind`、`/undoable`、`/undo`（2498-2715） | `meow-snapshot` + `meow-server/src/routes_rewind.rs` |

共同前置（缺一不可）：

1. **旁路改主路**：`desktop/main.cjs` 的 `meow:request` 对 `SIDECAR_ROUTES` 内的路径不再 `?? waitForServerReady()` 回落；`MEOWCODE_RUST_SERVER=off` 只保留为开发对照，不再作为发布回退。没有这一步，删 Node 分支 = 旁路崩溃时这些路由 404。
2. 对应 Rust 路由契约全绿（`cargo test -p meow-server`，fixtures 在 `fixtures/import*`、`marketplace*`、`rewind-routes`），且 `release-smoke` 跑过一遍。
3. 删除 `server.ts` 对应分支与 import；确认 `marketplace.ts` 仍被 `/marketplace/mine` 等分支使用（它属 C 类，本批不删），删除这 4 个文件不会让 `marketplace.ts` 失去最后一个消费者。

风险：导入的八来源解析（sqlite/zstd/toml）、市场安装后「何时发 `plugins_changed`」的条件、rewind 的派生会话与 `state.json` 切换——这些都在 Rust 契约里逐字节钉过，但契约覆盖不到真实用户数据里的畸形文件。

#### B2 — 等回合循环 / 工具执行器 / 插件边界（103 个文件 / 29,636 行）

按依赖再分三束，它们的**删除时点不同**：

| 束 | 内容 | 真正的阻塞 |
|---|---|---|
| **B2-a 工具执行器树** | `tools.ts` 的下游：`code-mode`、`jobs*`、`job-tools`、`job-watch`、`promoted-jobs`、`git-tools`、`pdf`、`video`、`web-fetch`、`web-search`、`search`、`sandbox/*`、`exec/*`、`patch`、`edit-content`、`read-slice`、`read-state`、`multi-edit`、`diff`、`tool-*`、`lsp/*` | Rust 工具执行器已全部移植且契约绿；但 `tools.ts` 仍被插件注册表依赖（见批次 3） |
| **B2-b 回合与 provider 树** | `runtime.ts` 的下游：`agent-loop`、`provider`、`anthropic`、`responses`、`sse`、`http`、`context`、`compaction`、`cache-*`、`thinking-budget`、`output-budget`、`tool-budget`、`prompt-segments`、`types`、`agent-definition`、`agent-profiles`、`approval-rules`、`command-*`、`ask-questions`、`child-result`、`workflow-runtime`、`harness-document`、`memory`、`rules`、`session-*`、`snapshot-store`、`learning/{store,recall,signals,guard,types}`、`server/session-derive`、`server/worktree` | `meow-core` 补齐 A 类路由需要的全部状态：交互审批、上下文治理、附件、`task` 全模式、`promptTooLarge`；以及插件工具的调用边界 |
| **B2-c 存储/路由辅助** | `session-store`、`session-search`、`session-recovery`、`snapshot-store`、`learning/store`、`server/session-derive`、`server/worktree` | 存储层已迁（`meow-session` + `meow-store`），但索引只允许一个写者、`flushSessionIndex` 刻意未迁；这一束与 B2-b 有重叠，只是删除时点相同 |

关键点：**B2 不能按文件逐个删**。`runtime.ts` 直接导入 69 个模块（自身只被 `server.ts` 引用），`context.ts` 有 15 个导入者，`types.ts` 被 55 个生产模块导入；它们的最后一个导入者几乎都是 `runtime.ts` 或 `tools.ts`。B2 的实际删除单位是批次 4 的两大块，而不是 103 次提交。

#### B3 — Rust 侧还需新增模块（21 个模块 + 1 个 `.d.ts` / 4,220 行）

这些文件**当前没有 Rust 等价**，删除前提是先在 Rust 里补出同名能力（不是「接线」，是「新写」）：

| 能力 | Node 文件 | 说明 |
|---|---|---|
| 指令装配 | `instructions.ts` | 规则文件读写已迁（`meow-store/rules.rs`），但 `AGENTS.md`/`CLAUDE.md` 的发现、优先级、签名失效未迁 |
| 回合治理 | `loop-guard.ts`、`plan-freshness.ts`、`verify.ts`、`turn-budget.ts` | 循环检测 3/5/8 分级、清单新鲜度权重、写后自动验证、轮次预算与交替提醒 |
| 错误与降级 | `provider-error.ts`、`provider-fallback.ts` | `net.rs` 只有状态码分类与三协议降级阶梯，没有 failover 计划/跳数上限 |
| 投影 | `request-projection.ts` | `meow-session/projection.rs` 只覆盖 retained thinking；图片/文档/附件迟滞未迁 |
| 导出 | `session-export.ts`、`session-export-markdown.ts`、`session-export-html.ts`、`turndown-plugin-gfm.d.ts` | 无 Rust 实现；`/session/export` 仍在 A 类 |
| 提及注入 | `file-mentions.ts`（注入部分） | 纯解析已迁（79 条）；`buildFileMentionContext` 未迁 |
| 其它 | `commit-message.ts`、`perf-probe.ts`、`redact.ts`、`speech-style.ts`、`proxy.ts`（热更）、`tool-feedback.ts`、`plugins/commands.ts`、`plugins/hooks.ts`（执行部分） | 分别缺：模型文案、控制协议迁移、日志脱敏、配置项、进程内代理热更、拒绝文案、命令模板执行、hook handler 执行 |

### 4.3 C 类：必须留到最后（34 个文件 / 29,671 行）

按「为什么不能删」分四组：

**C-1 Electron 宿主（2）**：`browser-host.ts`、`browser-tools.ts`。浏览器工具通过回环 HTTP 调 Electron main 的浏览器宿主；Rust 要接，得先有一个 Rust 侧的客户端实现和同一套宿主协议。

**C-2 JS 插件执行与 UI（16）**：`plugins/` 的 13 个 C 类模块（`builtin-meta`、`claude-code-hooks/{config,index}`、`computer-control`、`extension-authoring/{guide,index}`、`index`、`loader`、`mcp-oauth`、`mcp`、`registry`、`storage`、`types`——`ui-slots` 归 C-3），再加 `tools.ts`（动态工具注册）、`server/extensions.ts`（插件权限宿主）、`server/marketplace.ts`（`/marketplace/mine` 读插件内存态）。

**C-3 渲染层共享（3）**：`stage.ts`、`reasoning-catalog.ts`、`ui-slots.ts`。`desktop/src` 直接 import（5 处 + 2 处 + 2 处），它们不是「服务端代码」，删除前必须先搬进 `desktop/src`（或 `meow-protocol` 的 TS 绑定）。

**C-4 没有 Rust 等价的核心/模型能力（13）**：`runtime.ts`（回合编排，`meow-core` 只有最小回合）、`learning/index.ts`、`learning/learner.ts`（学习编排与蒸馏）、`memory-extraction.ts`、`title-generator.ts`、`prompt-polish.ts`、`prompt-suggestion.ts`、`prompt-trajectory.ts`、`native-compaction.ts`、`models-list.ts`、`trace.ts`、`workspace-watcher.ts`、`server/server.ts`（HTTP 宿主）。`commit-message.ts` 归 B3（需 Rust 新写模型文案）。

其中 `runtime.ts` / `server.ts` / `tools.ts` 是三个「删除单点」：

- `runtime.ts`（10,329 行）直接导入 69 个模块；删它必须同时删掉半个 `src/agent`。
- `tools.ts`（2,803 行）被 `plugins/registry.ts` 反向导入（`registerDynamicTool` / `unregisterDynamicTool`）；插件宿主还在，它就不能死。
- `server.ts`（5,827 行）承载 159 个分支，是 Electron fork 的入口；它死了，`package.json` 的 `main`、`extraResources.agent-server`、`release-smoke.mjs` 都要改。

### 4.4 三个最危险的点

**① 契约会变成不可再生资产（阻断级）**

- `meowcode-rs/fixtures/` 有 58 个目录（加 `cases.json`）、938 条路由契约、约 1.1 万条模块契约，但按现有文档与工作区状态**没有进 git**（本次任务禁止 git 操作，无法用 `git status` 复核，标「待确认」）。
- 12 个 `scripts/rust-*-contract.mjs` 直接 `import` Node 源（`context.ts`、`runtime.ts`、`session-store.ts`、`session-recovery.ts`、`pdf.ts`、`video.ts`、`tools.ts`、`tool-contract.ts`、`tool-output.ts`、`lsp/*`、`mcp.ts`、`child-result.ts`、`types.ts`），其余 fork `dist/server/server.js`。
- 后果：删掉 Node 源后无法「重录」任何契约；fixtures 一旦丢失/损坏，Rust 侧只剩下测试代码里手写的期望值。**删除前必须把 `meowcode-rs/`、`fixtures/`、`scripts/rust-*.mjs`、`desktop/rust-sidecar.*` 提交进 git，并打一个 baseline tag。**

**② 旁路与主路的歧义（架构级）**

当前 `ipcMain meow:request` 的语义是「旁路优先、失败回落」。这带来两个隐藏事实：

- 只要 sidecar 没起来（首次启动 15s 超时、崩溃重启、`MEOWCODE_RUST_SERVER=off`、打包漏了 exe），请求就回 Node。删掉 Node 分支后，这些路径在同样场景下直接 404/500。
- `release-smoke.mjs` 目前只验证**Node** 服务端（fork `dist/server/server.js`），并不验证旁路；打包验证也只比对 exe 的 sha256，没有跑一条 Rust 路由。**在改主路之前，先给 release-smoke 加旁路用例**。

**③ 三刀纠缠 + 陈旧 `dist` 陷阱（执行级）**

- `runtime.ts` 向下导入 69 个模块、`tools.ts` 被插件反向依赖、`server.ts` 159 个分支：任何「先删小文件」的尝试都会在 `pnpm build:agent` 处断掉。
- `dist/` 是构建产物且当前存在（176 个 `.js`）；Electron 生产路径只读 `dist/server/server.js`。删了 `src/` 但没重新 build/package，安装包会继续跑旧 JS——看起来「删成功了」，实际发布物没变。凡触及运行时代码或路由的批次都必须 `pnpm package` 并从安装包跑 `release-smoke`，不能只看 `pnpm test`。

---

## 5. 删除顺序建议（依赖倒序）

> 每批的验证都分三层：**Rust 闸门** → **Node 侧剩余测试** → **打包/冒烟**。批次 0 不删任何文件，但它是唯一一批「不先做就永远做不了」的。

### 批次 0 — 冻结契约（0 行删除）✅ 2026-12-12 已提交（打包冒烟待补）

**动作**：把 Rust 工作区、fixtures、59 个契约脚本、侧车与文档提交进 git；在删除任何源之前用当前 Node 重录一遍契约并确认与 Rust 回放一致；记录 60 条路径的基线清单。

**验证**：
```bash
pnpm build:agent
node scripts/rust-contract.mjs record      # 其余 rust-*.mjs 同理，按模块
cargo fmt --all --check --manifest-path meowcode-rs/Cargo.toml
cargo clippy --workspace --all-targets --manifest-path meowcode-rs/Cargo.toml -- -D warnings
pnpm test:rust
pnpm typecheck:protocol
pnpm test
pnpm package
node scripts/release-smoke.mjs
```

**出口条件**：fixtures 已入库；`pnpm package` 产物里 `resources/agent-server-rust/meow-agent-server.exe` 存在且 sha256 与 `meowcode-rs/target/release/` 一致；`release-smoke` 绿。

### 批次 1 — 死代码（4 个文件 / 398 行）✅ 2026-12-12 已删（build/lint 通过）

**删**：§4.1 的 4 个文件 + 4 个测试文件。
**前置**：无（已核对零生产引用）。
**验证**：`pnpm lint`、`pnpm build:agent`、`pnpm test`、`pnpm test:rust`。本批不动路由、不动产物，不需要打包。

### 批次 2 — 路由辅助层 + 旁路改主路（4 个文件 / 3,488 行）🟡 2026-12-12 代码已删（strict 默认已切；打包/安装包冒烟待跑）

**前置**：
1. `meow:request` 对 `SIDECAR_ROUTES` 不再回落；sidecar 启动失败视为致命错误（或降级为「明确错误页」而不是静默走 Node）。
2. 60 条路径的 Rust 路由契约绿，`/import*`、`/marketplace/community*`、`/marketplace/thirdparty*`、`/session/rewind*` 逐条跑过真实请求。
3. `server.ts` 删除对应分支（3941-4001、4298-4341、4366-4421、2498-2715）及其 import。

**删**：`server/data-import.ts`、`marketplace-community.ts`、`marketplace-thirdparty.ts`、`rewind.ts`。
**验证**：
- Rust 闸门全套；
- 60 条路径的 method+path 冒烟矩阵（全部应命中 Rust，含 404/405 语义）；
- `pnpm test`（server 侧少 4 个测试文件，`server.rewind.test.ts` 此时应已无意义——它的 525 行只测 Node 的 rewind）；
- `pnpm package` + `release-smoke` + 安装包内启动一次导入/市场/回滚。

### 批次 3 — 插件宿主边界（不删，先加一层）🟡 2026-12-12 动态工具边已切断、薄宿主入口已完成（真机/打包冒烟待跑）

**动作**：把「jiti 执行插件、动态工具注册、MCP 客户端生命周期」从 `server.ts` / `tools.ts` 拆到一个独立的 plugin-host（独立进程或 Electron main 内的模块），Rust 侧通过 IPC 调用它；Rust 的 `meow-tool-shared` 已有 `DynamicTool` 注册表，补一个「外部工具提供者」适配层。

**为什么必须先做**：`tools.ts` 被 `plugins/registry.ts` 导入，插件工具也只能注册进 Node 的工具表。不先切断这条边，批次 4 无法删 `tools.ts`。

**验证**：写一个最小插件（注册一个工具 + 一个 hook），在 **Rust 回合**里调用成功；MCP stdio server 的工具也能出现在 Rust 的工具目录里；hook 的 transform/block 语义与 `meow-hooks` 契约一致。

### 批次 4 — 回合循环与工具执行器（约 30k 行）✅ 2026-12-12 已删（runtime / agent-loop / provider 栈 / tools / agent 树 / server.ts；真机与打包冒烟待跑）

**前置**（这是全清单里最硬的一组）：
- `meow-core` 补齐：附件（图片/PDF——当前合法附件会 400）、交互审批（当前 `ask` 模式全部拒绝）、`promptTooLarge`、上下文治理（裁剪/压缩/缓存前缀完整 `classifyCache`）、`task` 的 resume/fork/wait/list/interrupt/stop、写类工具审批门禁。
- A 类路由逐族切到 Rust：会话只读 ~10、会话写 ~20、子 Agent 4、侧栏 18、学习 1（`consolidate`；其余 3 条已接管）、配置 22、其它 ~10；`/event` 由 Rust `EventHub` 提供（已实现，未接管）。
- 批次 3 的插件边界已通。

**删**：`runtime.ts`、`agent-loop.ts`、`provider` 栈（`provider.ts`/`anthropic.ts`/`responses.ts`/`sse.ts`/`http.ts`）、`tools.ts` 与 B2-a/B2-b 的 agent 树、`lsp/*`、`git/git.ts`（在 `/session/branch` 迁走后）、`server/session-derive.ts`、`server/worktree.ts`。

**验证**：
- 三个真实回合契约（text / read-tool / approval）+ 新增附件/审批/task 用例；
- A 类路由契约逐族回放；
- `/event` 的 SSE 重放（5000 条/4M 字符上限、`server.resync`）；
- `pnpm test`（此时 agent 侧测试应已只剩 C 类模块的测试）；
- `pnpm package` + 安装包跑真实回合（含一次审批、一次压缩、一次子代理）。

### 批次 5 — HTTP 宿主与配置面（约 7k 行）✅ 2026-12-12 随批次 4 完成（server.ts 已删，Node 只剩薄插件宿主；release-smoke 已重写为「Rust + 薄宿主」）

**前置**：A 类路由全部迁完；`/config/*` 22 条有 Rust 控制面（当前 Node 的配置是进程内变量，`settings.json` 归 Electron main）；插件路由 `/plugins*`、`/marketplace/mine`、`/plugin-ui/*` 有 plugin-host 出口（`/mcp/installed` 只读市场存储，可直接补一条 Rust 路由）；`/provider/models`、`/workspace/files`、`/git/commit-message` 三条「明确不迁/暂缓」的路由已做产品决策（保留 Node 代理或删除功能）。

**删**：`server/server.ts`、`server/extensions.ts`、`server/marketplace.ts`、`server/perf-probe.ts`；`package.json` 的 `main`、`extraResources.agent-server`、`release-smoke.mjs` 的 fork 路径同步改。

**验证**：安装包启动 → 新建会话 → 发一条消息 → 审批一次 → 切会话 → 回滚 → 装一个市场插件 → 启停插件 → 导入一次 → 关窗退出；`release-smoke` 改造成「只拉 Rust + plugin-host」；CI 加一条「不含 Node server 的包」冒烟。

### 批次 6 — 渲染层共享与插件残余（约 5k 行，可能永远不完成）✅ 2026-12-12 共享件已搬迁（stage/reasoning → desktop/src/lib，ui-slots → plugin-host/support 与宿主共用；src/agent 目录删除）

- 把 `stage.ts`、`reasoning-catalog.ts`、`ui-slots.ts` 搬进 `desktop/src`（或 `meow-protocol` 的 TS 绑定），改 9 处 import，再删 `src/` 原件。
- `plugins/` 剩余部分收敛成一个最小 plugin-host：`loader`（jiti）+ `registry`（工具/hook 注册）+ `mcp`（活客户端）+ `storage` + `types`；其余（`builtin/*` 的 UI 元数据、`extension-authoring`、`ui-slots`）随桌面端功能决定去留。
- `learning/{index,learner}`、`memory-extraction`、`title-generator`、`commit-message`、`prompt-*`、`native-compaction`、`models-list` 这些模型能力，要么在 Rust 里新写，要么保留一个 Node 的「文案/蒸馏」小服务——**不建议为了删而删**。

**验证**：`pnpm --filter @meowcode/desktop typecheck`、`pnpm --filter @meowcode/desktop build`、桌面端手测 9 处 stage/effort/槽位，插件创作流程跑通。

### 批次依赖图

```
批次 0（冻结）
   ├─ 批次 1（死代码）
   ├─ 批次 2（路由辅助 + 改主路）──┐
   └─ 批次 3（插件宿主边界）──────┴─ 批次 4（回合 + 工具 + agent 树）
                                        └─ 批次 5（server.ts + 配置面）
                                               └─ 批次 6（渲染层共享 + 插件残余）
```

批次 2 与批次 3 可以并行；批次 4 必须等两者都完成。批次 5 必须等批次 4 的路由切换完成（否则 `server.ts` 还在服务 A 类路由）。

---

## 6. 测试迁移

### 6.1 存量

| 目录 | 测试文件 | 行数 | 处置 |
|---|---:|---:|---|
| `src/agent` | 133 | 35,008 | 大部分随模块删；`runtime.*` 21 个文件 10,769 行必须先移植 |
| `src/server` | 15 | 6,025 | 路由测试随分支删；插件/重启/并发类保留 |
| `src/plugins` | 14 | 3,595 | **全部保留**（JS 插件执行层） |
| `src/lsp` | 3 | 257 | 随 `meow-lsp` 接线删 |
| `src/git` | 1 | 432 | 随 `meow-git` 接线删（契约已有 64 条） |
| `desktop` | 71 | 9,112 | **全部保留**：都是 `desktop/src` 渲染层测试；主进程 `desktop/*.cjs` 没有单测，靠 `release-smoke` 覆盖 |

### 6.2 已有 Rust 契约、可随模块删（T1，约 70 个文件）

判定标准：`meowcode-rs/fixtures/<dir>` 存在且 `tests/contract.rs` 回放同一批用例。对应关系：

| Node 测试 | Rust 契约目录 | 备注 |
|---|---|---|
| `agent-definition`、`agent-profiles` | `fixtures/agents`、`fixtures/agent-definitions` | 29 段静态 + 706 条函数用例 |
| `approval-rules`、`command-policy`、`command-risk` | `fixtures/approval` | 298 条 + 23 单测 |
| `ask-questions` | `fixtures/ask` | 432 条 |
| `context`、`output-budget`、`tool-budget`、`compaction`（纯函数部分） | `fixtures/context` | 259 + 1,440 |
| `diff`、`edit-content`、`read-slice`、`multi-edit`、`patch` | `fixtures/edit`、`fixtures/patch` | 3,907 + 1,693 + 105 |
| `file-mentions`（纯解析） | `fixtures/mentions` | 79 + 6 单测 |
| `harness-document` | `fixtures/harness` | 77 条 |
| `memory` | `fixtures/disk` | 53 条 |
| `prompt-segments` | `fixtures/prompt` | 410 条 |
| `rules` | `fixtures/rules-write` | 19 条 |
| `session-store`（3 个测试）、`session-search` | `fixtures/session`、`session-state`、`disk` | 31 + 28 单测；索引/快照刻意未迁 |
| `session-recovery` | `fixtures/resume` | 8 组 |
| `snapshot-store` | `fixtures/snapshot`、`fixtures/rewind-routes` | blob/GC 未逐字节 |
| `learning/{guard,recall,signals,store}` | `fixtures/learning` | 55 个文件 |
| `sandbox/{denial,policy,runner-args}`、`sandbox/e2e` | `fixtures/sandbox` | 1,086 + 17 场景 |
| `exec/{ansi,capture,posix-shell}` | `fixtures/sandbox`、`meow-tool-exec` 单测 | 部分为单测而非契约 |
| `lsp/{config,framing,manager}` | `fixtures/lsp` | 435 + 7 场景 |
| `git/git` | `fixtures/git` | 64 条 |
| `code-mode`、`jobs`、`job-tools` | `fixtures/tool-exec` | 256 + 429 |
| `pdf`、`video` | `fixtures/tool-media` | 15 组 |
| `web-fetch`、`web-search` | `fixtures/tool-misc`、`fixtures/providers` | 网络层 137 + 116 |
| `workflow-runtime` | `fixtures/workflow` | 门禁/回跳 |
| `http`、`sse`、`provider`、`anthropic`、`responses` | `fixtures/net`、`fixtures/providers`、`fixtures/cache` | 请求体/URL/头逐字比 |
| `server/data-import`、`marketplace*`、`server.rewind`、`worktree` | `fixtures/import*`、`marketplace*`、`rewind-routes`、`worktree` | 路由 + 文件树 |

**规则**：T1 测试只能在「模块删除的同一次提交」里删；删之前先跑 `cargo test` 确认对应 fixtures 回放绿。不要先删测试再删模块——那会失去最后一层 Node 侧对照。

### 6.3 必须先移植断言、再删（T2）

| 测试 | 文件/行 | 为什么不能直接删 |
|---|---:|---|
| `runtime.*`（21 个） | 10,769 | 回合状态机、审批、压缩、checkpoint、子代理、稳定性、工作流——`meow-core` 只有最小回合（text/read-tool/approval），这些断言是 Rust 端尚未覆盖的行为清单 |
| `agent-loop.test.ts` | 723 | 重连、stop block、hooks、midstream 执行 |
| `verify.test.ts`、`verify.runtime.test.ts` | 740 | 写后验证的启发式与「绝不阻断写」 |
| `native-compaction.test.ts`、`runtime.native-compaction` | 481 | provider 原生压缩 |
| `loop-guard`、`plan-freshness`、`runtime.plan-*` | 1,000+ | 循环检测与清单治理 |
| `instructions.test.ts` | 290 | 指令优先级/签名 |
| `provider-fallback`、`provider-error`、`turn-budget` | 333 | failover/错误分类/轮次预算 |
| `prompt-budget`、`prompt-cache-prefix` | 546 | 上下文预算与前缀 |

处理方式：把断言改写成 Rust 测试（或在 Rust 契约里加用例），绿了之后再删 Node 测试。

### 6.4 只能删、无契约（T3）

这些**测试**没有对应契约（模块本身可能属 B2/B3）：`request-snapshot`（A）、`prompt-optimize`（A）、`stage`（搬去 desktop 后删）、`reasoning-catalog`（同上）、`speech-style`、`logging`、`trace`、`redact`、`workspace-watcher`、`session-export`（3 个）、`prompt-polish`、`prompt-suggestion`、`prompt-trajectory`、`title-generator`、`commit-message`、`memory-extraction`、`models-list`、`tool-feedback`、`tool-catalog`、`request-projection`。

这些要么是产品文案/诊断，要么是 Rust 不打算复刻的能力；删除即接受能力消失（或由 Rust 新写，届时补新测试）。

### 6.5 必须保留（T4）

- `src/plugins/**/*.test.ts` 14 个 / 3,595 行：jiti 加载、hook 执行、MCP 生命周期、OAuth、UI 槽位、命令/技能发现——这是 Node 宿主的回归防线。
- `desktop/**/*.test.ts` 71 个 / 9,112 行：全部在 `desktop/src`（渲染层），不在删除范围；主进程只有 `release-smoke`。
- `src/server/server.plugins.test.ts`、`server.restart.test.ts`、`server.concurrency.test.ts`、`sandbox-routes.test.ts`、`extensions.test.ts`、`perf-probe.test.ts`、`magpie-providers.test.ts`：插件/进程/并发/沙箱路由，迁到 plugin-host 后仍需对应测试。
- `src/agent/browser-*.test.ts`、`sandbox/e2e.test.ts`（Windows 真实进程）、`src/git/git.test.ts`（若要保留 Node git 回退）。
- `scripts/release-smoke.mjs`：发布冒烟，必须改造成覆盖 Rust 主路 + plugin-host。

### 6.6 契约脚本（不是测试，但同等级）

59 个 `scripts/rust-*.mjs` 中，12 个直接 import Node 源（见 §4.4），其余 fork `dist/server/server.js`。删除任何 Node 模块前：

1. 用当前 Node 重录并提交 fixtures；
2. 在 `meowcode-rs/` 里补一条「只回放 fixtures」的测试（已有）；
3. 把对应 `rust-*-contract.mjs` 标记为 `@deprecated (fixture frozen at <commit>)` 或删除——**不能留着让它 import 已删除的文件**，否则 `pnpm test` 之外的本地脚本会静默失效。

---

## 7. 还没覆盖的部分（删除的硬边界）

| 未覆盖项 | 量级 | 位置 | 影响 |
|---|---:|---|---|
| A 类会话路由 | ~60 条 | `server.ts:1350-1517`、`:2017-3472`、`:5141-5431` | 依赖 `runtime` 内存态；不迁就无法删 `runtime.ts` |
| `/config/*` 控制面 | 22 条 | `server.ts:4629-5092` | 配置是进程内变量，`settings.json` 归 Electron main；只迁 GET 会造成状态分裂 |
| 侧栏会话 `/side/session/*` | 18 条 | `server.ts:5141-5431` | 第二套 runtime（`sideRuntime`） |
| 插件路由 | ~10 条 | `/plugins*`、`/marketplace/mine`、`/plugin-ui/*`、`/hooks/config`（`/mcp/installed` 只读市场存储，可直接补 Rust 路由） | 读插件系统内存态 |
| `/event` | 1 条 | `server.ts:1283` | Rust `EventHub` 已实现但未接管；桌面端 `startEventStream` 仍连 Node |
| 回合循环缺口 | — | `meow-core/src/turn.rs` 头注释、`routes_prompt.rs` 头注释 | 附件（合法图片/PDF 会 400）、交互审批（`ask` 全拒）、`promptTooLarge`、上下文治理、`task` 全模式 |
| 模型文案 | 6 个模块 | `title-generator`、`commit-message`、`prompt-polish`、`prompt-suggestion`、`memory-extraction`、`learning/learner` | 无 Rust 实现 |
| 诊断/观测 | 3 条 + 3 模块 | `/diagnostics/{summary,traces,prompt}`、`trace.ts`、`logging.ts`、`prompt-trajectory.ts` | 读 Node 内存环形缓冲 |
| 导出 | 1 条 + 4 文件 | `/session/export`、`session-export{,-markdown,-html}.ts`、`turndown-plugin-gfm.d.ts` | 无 Rust 实现 |
| 明确不迁/暂缓 | 3 条 | `/workspace/files`（ripgrep 无收益）、`/provider/models`（配置热更）、`/git/commit-message`（活跃模型） | 需要产品决策 |
| 其它单条 | ~8 条 | `/review/start`、`/session/branch`、`/session/queue/*`、`/session/permissions`、`/session/{mode,model,architecture}` | 依赖 runtime/verify/workflow |

**结论**：在这些缺口填平之前，`runtime.ts` 与 `server.ts` 都不能删；`plugins/` 的 14 个 C 类文件在当前架构下没有删除路径（除非把插件 API 改成 Rust 原生扩展）。

---

## 8. 待确认（不要当成事实使用）

1. **fixtures 的 git 状态**：本次禁止 git 操作，无法用 `git status` 复核；「未跟踪」来自 `rust-migration-remaining.md` 的自述（2026-12-05）。删除前必须由人确认并提交。
2. **旁路路径数的口径**：旧文档写 57 个唯一路径 / 65 个端点；本次扫描 `SIDECAR_ROUTES` 得到 60 个唯一路径 / 67 个条目。差异来自 12-05 之后新增的 rewind/learning 路由，需以代码为准。
3. **插件宿主是否允许长期保留**：这是产品/架构决策，不是技术缺口。若答案是「不允许」，则 `meow-plugin` 需要接受「用 QuickJS 执行 JS 插件」或重定义插件 API，工作量另计。
4. **`desktop/src` 直接 import `src/**` 是否长期允许**：当前 4 个文件（stage、reasoning-catalog、ui-slots、tool-contract 测试）跨包引用；删除前必须先决定搬到 desktop 还是抽成 `meow-protocol` 的 TS 绑定。
5. **行数口径**：本文按 `wc -l` 近似到个位，表内合计 67,413 行，与目录实际 67,336 行差 77 行（部分文件按 +1 计入，属排版口径，不影响量级判断）。
