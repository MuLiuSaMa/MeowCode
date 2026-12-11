# Rust 迁移：未迁移清单与下一步

> 状态：2026-12-05。旁路已接管 56 条路由，`meowcode-rs/` 有 115,658 行 Rust（92,026 源码 + 23,632 测试，29 个 crate）。
> 路由契约用例：会话 27 + 磁盘 53 + 模型流 137 + 技能 40 + 架构图 77 + 规则写 19 + 网络 116
> + 市场 79 + 第三方 42 + 导入 69 + 市场写 73 + 导入写 47 + 资源 53 + Git 64 + 工作区 42 = 938 条。
> P3 边沿件另有约 1.1 万条模块契约（各 crate 的 fixtures，见第三节表）。
> 本文只回答两件事：**还有什么没迁**、**接下来先迁什么**；
> 一页纸的总体完成度见 [`rust-migration-status.md`](rust-migration-status.md)。
> 已落地的细节见 [`rust-phase-1-implementation.md`](rust-phase-1-implementation.md)；
> 最初的闸门与目标架构见 [`rust-migration-feasibility.md`](rust-migration-feasibility.md)。

## 一、已迁移（Rust 已实现 81 条路径；旁路表上线 70 条）

| 路由 | 方向 | 说明 |
|---|---|---|
| `GET /sessions`、`GET /sessions/search`、`GET /session/messages` | 只读 | 会话列表、全文检索、当前会话历史（带 `sessionId` 时不接管） |
| `GET`/`DELETE /memory`、`GET`/`PUT`/`DELETE /memory/file` | 读写 | 跨会话记忆，含 `MEMORY.md` 索引同步 |
| `GET /rules`、`GET`/`PUT`/`DELETE /rules/file` | 读写 | 项目规则；写完经 hook 协议让 Node 失效指令缓存 |
| `GET /skills` | 只读 | 技能发现；排序用 ICU4X 复刻 `localeCompare(b.name, "en")` |
| `GET`/`PUT /harness`、`POST /harness/create`、`POST /harness/rename` | 读写 | 架构图文档校验、角色补全、三档内置种子 |
| `GET /harness/list`、`DELETE /harness/architecture` | 读 + 删 | 主 Agent 架构图 |
| `GET /marketplace`、`GET /marketplace/detail` | 只读 | 官方市场列表与详情（含本地 SKILL.md / builtin manifest 两级兜底） |
| `GET /marketplace/community`、`GET /marketplace/community/detail` | 只读 | 社区来源；列表用官方 id 去重，失败回 502 `community_source_failed` |
| `GET /marketplace/thirdparty`、`GET /marketplace/thirdparty/detail` | 只读 | clawhub / skillhub 双源、游标分页、限流重试 |
| `GET /import/sources`、`POST /import/plan` | 只读 | 八个来源的探测与导入计划（sqlite / zstd / toml） |
| `POST /marketplace/install`、`uninstall`、`community/install`、`thirdparty/install`、`manual/import`、`manual/mcp`、`manual/mcp-toggle`、`mcp/remove` | 写 | 市场安装与 MCP 管理；按 Node 的真实重载条件发 `plugins_changed`（skill 单独安装不重载、第三方源安装 Node 从不重载） |
| `POST /import/apply-one`、`POST /import/apply` | 写 | 导入落盘；按落盘内容发 `plugins_changed` / `instructions_changed` |
| `GET /session/asset`、`GET /workspace/stream` | 只读 | 会话图片资产与视频 Range 流；两条路径由 `<img>` / `<video>` 带 query token 直连 |
| `GET /workspace/dir`、`GET /workspace/file`、`GET /workspace/raw` | 只读 | 文件查看器：目录浏览（目录优先 + primary 强度排序）、1MB 文本、二进制 base64（20MB 上限） |
| `GET`/`POST /git/commit`、`GET /git/status`、`/git/diff`、`/git/branches`、`/git/log`、`POST /git/stage`、`/git/unstage`、`/git/discard`、`/git/branches/switch`、`/git/branches/create`、`/git/pull`、`/git/push`、`/git/resolve` | 读 + 写 | 14 条 Git 路由；写成功发 `git_changed` 钩子帧由 Node 广播 SSE。`POST /git/commit-message` 仍留 Node（要调活跃模型的文案生成） |

Rust 侧已实现但**未接管**：`GET /global/health`（桌面端不调用）、`GET /event`（事件源仍在 Node）。

防漂移现状：路由层 938 条契约用例（会话 27 / 磁盘 53 / 模型流 137 / 技能 40 / 架构图 77 / 规则写 19 / 网络 116 / 市场 79 / 第三方 42 / 导入 69 / 市场写 73 / 导入写 47 / 资源 53 / Git 64 / 工作区 42），模块层另有约 1.1 万条（见第三节），
另有 `rust-parity.mjs` 的真实会话对照。写路由的契约除响应外还比**请求之后的文件树**与**逐帧钩子**。

## 二、未迁移：按阻塞原因分类

`src/server/server.ts` 有 159 处路由分支，旁路只覆盖 56 条。剩下的按**卡在什么上**分五类——
这决定了它们各自的前置条件。

### A. 绑 Node 的活跃 runtime（要等回合循环迁走）

这些路由读或改 `runtime` / `sideRuntime` / `backgroundRuntimes` 的内存状态。Rust 是独立进程，
没有这些状态。

| 路由族 | 位置 | 条数 |
|---|---|---|
| 会话只读（`/session`、`/session/plan`、`/context`、`/tools`、`/changes`、`/checkpoints`、`/permissions` GET、`/rewind/undoable`） | `server.ts:1350-1517`、`:2035`、`:2041`、`:2464` | ~10 |
| 会话写（`prompt`、`abort`、`steer`、`answer`、`compact`、`rewind`、`export`、`new`、`switch`、`queue/*`、`approval/response`、`sessions/delete`、`branch`、`title`） | `server.ts:2017-3472` | ~20 |
| 子 Agent（`/session/subagents/{id}/messages\|abort\|prompt\|steer`） | `server.ts:2826-2967` | 4 |
| 侧栏会话（`/side/session/*`） | `server.ts:5141-5431` | 18 |
| 学习（`/learning/items\|skill\|clear\|consolidate`） | `server.ts:4860-4903` | 4 |
| 配置（`/config/*`） | `server.ts:3891`、`:4629-5092` | 22 |
| 审批规则（`/approval-rules`） | `server.ts:3422-3435` | 2 |

**`/config/*` 值得单独说**：它虽然是「无会话态」，但本质是 **Node runtime 的控制面**——服务端从不
读写 `settings.json`（所有者是 Electron 主进程 `main.cjs:372/1053/1072`），初值全来自 env，
GET 读进程内模块级变量，PUT 直接遍历三个 runtime 改状态。只迁 GET 会造成状态分裂，整体搬要等 P3。

### B. 需要跨进程失效钩子 —— **已落地**

hook 协议已通：Rust 写完盘往 stdout 写一行 `{"type":"hook","kind":"…"}` → 侧车原样转发 →
主进程 `serverProcess.send()` → Node 执行 handler（合并语义全留在 Rust）。
四类钩子都已有路由在用：

| 路由 | 钩子（按 Node 的真实条件） |
|---|---|
| `/marketplace/install`、`uninstall`、`community/install` | `plugins_changed` —— 仅当装的不是 skill（Node `server.ts:4248` / `:4279` / `:4354`） |
| `/marketplace/thirdparty/install` | **不发** —— Node 该分支从不重载插件（`server.ts:4428`） |
| `/marketplace/manual/import` | `plugins_changed` —— 仅当不是 skill（`server.ts:4490`） |
| `/marketplace/manual/mcp`、`manual/mcp-toggle`、`mcp/remove` | `plugins_changed` —— 每次都重载（`server.ts:4517` / `:4542` / `:4574`） |
| `/import/apply-one`、`/import/apply` | `plugins_changed`（落了 MCP）/ `instructions_changed`（落了指令） |
| `/git/stage`、`unstage`、`discard`、`commit`、`branches/switch`、`branches/create`、`pull`、`push`、`resolve` | `git_changed` —— 写成功恰好一帧，Node 收到后广播 SSE（与它原来的 `broadcast` 一致） |

### C. 读插件系统的内存态（属 A 类）

| 路由 | 缺什么 |
|---|---|
| `GET /marketplace/mine` | 读 `pluginSystem.descriptors()` 与 `pluginSystem.mcp.statuses()` 拼装；首次打开还会触发 `backfillSkillMarkers`（写） |
| `GET /marketplace/mcp/installed` | 同上，依赖插件系统的运行时状态 |

Rust 是独立进程，没有这些状态——要么整体搬插件系统，要么留到 P3。

### D. 资源流与文件查看器 —— **已完成（`/plugin-ui/*` 除外）**

`/session/asset`、`/workspace/stream` 已迁移：query token 鉴权在 `auth.rs` 落地（只对这两条路径生效），
渲染层通过 `meow:asset-base` 新增的 `assetServerUrl` 走旁路（plugin-ui 仍用 Node 的 `serverUrl`）。
`/workspace/dir|file|raw` 也已接管（`/workspace/files` 走 ripgrep，刻意不迁）。
`/plugin-ui/*` 仍留 Node：它要先在 `pluginSystem.descriptors()` 里找到「已加载」的插件，
那是 Node 插件系统的内存态。

**跨路由修正**：`state.json` 不可用时 Node 会回落「工作区里最近更新的会话」
（`runtime.restore()` → `loadLatestForWorkspace`），所以「无活动会话」其实很少见。
`meow-store` 新增 `active_cwd(sessions_dir, workspace)` 复刻这条回落，规则 / 架构图 / Git /
资源流 / 工作区五条路由族统一改用它——之前只读 `state.json` 会把一批请求误判成 404。

### E. 外部进程

- `/git/*` 15 条：**14 条已完成**（新 crate `meow-git` + `routes_git.rs`），写操作成功经
  `git_changed` 钩子让 Node 广播 SSE。`/git/commit-message` 留下：它调
  `runtime.generateCommitMessage`（活跃模型配置 + LLM），属于回合循环那一档。
- `/workspace/files`：开销在 ripgrep 子进程，**不该迁**。
- `/provider/models`：**暂缓**。body 缺密钥时 Node 回退到 `runtime.providersConfig`，而后者会被
  `PUT /config/providers` 热更新；Rust 只能读启动时的 env，用户改完服务商后两边会不一致。要迁得先有
  配置同步机制。
- `/diagnostics/*`：读 `runtime` 的内存环形缓冲（trace / prompt 轨迹），归 A 类。

### F. 非 HTTP 职责（`src/` 非测试 67,060 行）

| 职责 | 位置 | 行数 |
|---|---|---|
| Agent 主循环 / LLM 流式 | `src/agent/runtime.ts` 10,312、`agent-loop.ts` 724、`provider.ts` 667、`anthropic.ts` 895、`responses.ts` 488、`sse.ts` 173 | 13,259 |
| 工具执行（29 个工具） | `src/agent/tools.ts`（`toolDefinitions` 在 `:310`） | 2,830 |
| 沙箱 `run_command` | `src/agent/sandbox/`（koffi Win32 FFI） | 2,766 |
| 文件读写 / 编辑 | `edit-content.ts` 411、`patch.ts` 309、`diff.ts` 314、`read-slice.ts` 78 | 1,112 |
| MCP 客户端 | `src/plugins/mcp.ts` 1,008、`mcp-oauth.ts` 553 | 1,561 |
| 会话存储 | `src/agent/session-store.ts` 2,187、`snapshot-store.ts` 394、`learning/store.ts` 898 | 3,479 |
| LSP | `src/lsp/` | 1,715 |
| Git | `src/git/git.ts` | 1,328 |
| 后台任务 | `jobs.ts` 423、`job-tools.ts` 209、`job-watch.ts` 95 | 727 |
| 浏览器自动化 | `browser-host.ts` 171、`browser-tools.ts` 294 | 465 |
| Code Mode | `src/agent/code-mode.ts` | 489 |
| 文件监听 | `workspace-watcher.ts` | 129 |

### G. 明确不迁：Electron 主进程

`desktop/*.cjs` 共 13,416 行（`main.cjs` 6,210、`browser-host.cjs` 795、`computer-host.cjs` 682、
`scheduler.cjs` 755、`terminals.cjs` 445、`notifications.cjs` 253）。窗口、托盘、更新器、通知、
PTY、webview、电脑控制、壁纸都是 Electron 或 Win32 的本职，JS 堆只有 11–33MB，迁走不省内存
反而多一层 IPC。**保持 JS。**

## 三、接下来迁什么（按依赖与风险排序）

### 第 1 步：补完 P2 的入站解析（三个协议）—— **已完成**

- **做了什么**：`meow-providers` 的 `chat_completions`、`anthropic_messages`、`responses`
  三个模块，SSE 分块 → 结果。
- **验证**：41 条 replay 契约用例全过（17 / 12 / 12），比的是序列化后的字符串（键序是契约）。
- **踩到的**：responses 的工具调用按 `call_id` / `id` 合并时有两个 JS 语义必须照搬——
  Map 保留**插入顺序**（`function_call_arguments.delta` 取最后一个插入的，不是 key 最大的），
  以及对象别名（两个 key 可指向同一对象，`values()` 会产出两次），后者用 `Rc<RefCell<>>` 建模。
- **前置已就位**：replay 契约框架、录制层（`MEOWCODE_RECORD`）。

### 第 2 步：出站请求体构建 —— **已完成**

- **做了什么**：`meow-providers` 的三个协议出站全部落地：`chat_completions::build_body`（12 条）、
  `responses::build_body` / `to_responses_input` / `responses_tools` / `responses_instructions`
  （18 条）、`anthropic_outbound`（`to_anthropic_messages` + `build_body` + 三级降级档 +
  `resolve_thinking_budget`，28 条），加上 `cache_plan::resolve_cache_plan`（21 条）与
  `anthropic_tools::anthropic_tools`（7 条）。
- **验证方式**：出站是录制器在 fetch 桩里抓下 Node 实际发出的 body；缓存计划与工具目录是直接调
  Node 导出的 `resolveCachePlan` / `anthropicTools`（含 `noteGatewayMinimalCache` 造降级态）。
  都比序列化后的字符串。responses 与 anthropic 出站走**真实调用路径**（`streamChatCompletion`），
  所以 `instructions` / `input` / `system` / `messages` / `tools` / `retention` 全由 Node 自己算；
  链失效与缓存降级用例把前几次请求用 400 拒掉，录下**每一具**请求体分别比对。
- **踩到的**：`provider.ts` 对「一次性请求」（无工具、无 assistant/tool 轮、user ≤1）直接
  `withoutCacheWrites` 关掉全部断点 —— 标题、记忆、工具纪要都属于这一类。契约里补上
  `is_one_shot_request` / `without_cache_writes` 之前，11 个用例的断点全部对不上。
- **剩下**：无。第 3 步（网络层）接手「发请求 + 失败重试 + 降级阶梯的判定」。

### 第 3 步：网络层 —— **已完成（能力就位，等 P3 接手）**

- **做了什么**：`meow-providers/src/net.rs`（2457 行）：`Transport` trait + `ReqwestTransport`
  （reqwest + rustls，显式 `no_proxy()`）、`Client::stream_model`（出站请求体 → 发出去 → 读回帧 →
  `replay_for` 分派）；HTTP 语义对齐 `http.ts`（`build_auth_headers` 4 种 authStyle、
  `merge_extra_headers` **大小写敏感**覆盖、每次尝试独立 `x-request-id` + UA、`is_retryable_status`、
  `parse_retry_after` 含 HTTP-date 与时区缩写、传输层退避**不**夹 maxDelay）；代理三个纯函数；
  `LineSplitter` + `read_sse_frames`（`/\r?\n/`、跨 chunk 多字节安全、`[DONE]` 后 cancel 并 return、
  300s/90s/600s 三个预算）；降级判定做成纯函数（`anthropic_degrade_step` 三阶段、
  `responses_should_resend_full`、`DegradeMemory`）。
  另有 `model_request.rs`：把三块接成一条线 —— `completion_url`（`/v1` 补全规则、已带后缀原样、
  `v1beta`/`openai` 只补后缀）、`protocol_headers`（三个 streamer 的头部块，键序与 Node 一致）、
  `build_stream_request`（URL + 头 + 请求体分派，含一次性请求关写入）、`ProgressTracker`
  （三个协议的「这一帧有没有新内容」，决定首帧/空闲/无进展三个预算怎么续）。
- **没用 `eventsource-stream`**：它按 WHATWG 在空行派发，`readSseFrames` 是逐 `data:` 行派发，
  语义不同，硬套会错帧。
- **验证**：116 条网络用例（降级阶梯与重试退避时长）+ 137 条模型流用例 —— 后者的出站 68 条
  现在除了请求体，还逐字比 **URL 与请求头**（`x-request-id` 归一化；用户自配的 `X-Request-Id`
  大小写不同，Node 的存在性检查不区分大小写，所以不会再补一个）。
- **还没接**：Rust 旁路目前不主动发模型请求，所以 `net` / `model_request` 没有调用方 ——
  接它们的是 P3 回合循环（第 9 步）。
- **刻意留给调用方**：`promptCacheKey` 的「一次性请求且估算 ≥1024 token 就丢掉」需要
  `estimateMessagesTokens`（`src/agent/context.ts:104`，含文档页数估算），不在本刀范围；
  `protocol_headers` 因此把 key 与 `anthropic-beta` 的开关都做成显式参数。
- **已知偏差**：asctime 按 UTC 解析（V8 按本地时区）；V8 legacy `Date.parse` 专属输入（如 `"1 2"`）
  Rust 不解析。两条都已在用例里标注。

### 第 4 步：hook 跨进程失效协议 —— **已完成**

- **做了什么**：Rust 往 stdout 写一行 JSON（与控制协议同一条通道、同一个写入口）：
  `{"type":"hook","kind":"instructions_changed"}`；侧车 `desktop/rust-sidecar.cjs` 在既有 stdout 行
  处理器里认出 `type === "hook"` **原样转发**；主进程 `serverProcess.send()`；Node 的
  `onProcessMessage` 收到后执行 handler（`invalidateInstructions` / `refreshHarness` / 重载插件）。
- **失败策略**：帧丢了只记日志 —— 写操作在 Rust 那边已经成功，失效是幂等的。Node 侧全 try/catch，
  不认识的 `kind` 忽略；旁路没起来时一切照旧。
- **解锁**：`/rules` 的写、`/harness` 的读写、市场与导入的写都搬完了；三类钩子都有路由在用。
- **注意**：合并语义留在 Rust（`src/plugins/hooks.ts:126-188` 的 transform 链、block 短路、
  permission 折叠 deny>ask>allow 都是纯函数），Node 侧车只执行 handler。

### 第 5 步：`/harness/create` + `/harness/rename` —— **已完成**

- **做了什么**：`meow-store/src/harness_document.rs` 的 `validateHarnessDocument` /
  `completeHarnessRoles` / load / save / create / rename，外加 `node_json`（`JSON.stringify`
  逐字节复刻：键序 + JS 数字写法 + 转义集）。
- **种子图不手抄**：`scripts/rust-harness-contract.mjs export` 从 `dist/` 导出到
  `fixtures/harness/builtin/`，Rust `include_str!` 读。Node 改种子/角色名/档位提示词后要重跑 export。
- **验证**：77 条用例（seed 5 / get 20 / put 23 / create 14 / rename 15），每步都比状态码、头、
  响应序列化串与文件树。
- **顺带**：`/harness` 的 GET / PUT 一起接了；Node 的 body 上限是 10MB（`server.ts:597`），
  axum 默认只有 2MB，已用 `DefaultBodyLimit` 放宽。

### 第 6 步：`/skills` —— **已完成**

- **做了什么**：`meow-store/src/skills.rs` 的三根发现 + frontmatter 解析 + 图标 base64。
- **排序**：用 **ICU4X**（`icu_collator` + `locale!("en")`，`caseFirst=false` / `numeric=false`，
  即 `new Intl.Collator("en")` 的默认）而不是手写三级排序；排序是**稳定**的，保住规范等价名的
  发现顺序。
- **验证**：40 条用例，覆盖中英混排 / 大小写 / 重音 / 标点+数字、frontmatter 的 CRLF / 引号 /
  键大小写 / 重复键 / 孤立 `\r` / 非法 UTF-8、图标 padding 与 64KiB 上限。
- **注意**：内置根来自 `MEOWCODE_MARKETPLACE_DIR`（`desktop/main.cjs` 总是注入）。两条用例钉住
  Windows 行为（NTFS 目录枚举序、大小写不敏感的 `ICON.SVG`），换平台重跑要重新录制。

### 第 7 步：市场与导入（读写）—— **已完成**

- **做了什么**：新 crate `meow-marketplace`（官方 bundles / 社区 / 第三方）与 `meow-import`
  （八来源探测 + 导入计划 + 落盘），加 `meow-server` 的五个路由模块。
  - `marketplace.rs` + `community.rs`：`MarketplaceStore` 的 `ids` / `list` / `detail`、
    `CommunitySource` 的 `list` / `detail`；detail 的两级兜底（本地 SKILL.md → builtin manifest）、
    `sendMarketplaceError` 映射；社区用官方 id 去重，失败回 502 `community_source_failed`。
    **79 条契约**。
  - `thirdparty.rs`：clawhub / skillhub 双源、游标分页、429 限流重试、409 owner 记忆重试、
    图标下载、`localeCompare` 并列排序。**42 条契约**。
  - `meow-import`：八来源探测、四套 MCP 解析、SQLite 元数据、dsh 多帧 zstd、JSONC、TOML。
    **69 条 HTTP 契约 + 14 条单测**。
  - `routes_marketplace_write.rs` / `routes_import_write.rs`：8 条市场写 + 2 条导入写。
    install / uninstall / community / manual 的插件落盘复用 `marketplace/install.rs`，
    导入落盘复用 `import/apply.rs`；**73 + 47 条契约**，除响应外比请求之后的文件树与逐帧钩子。
- **HTTP 层**：`meow-marketplace` 复用 `meow-providers::net`（reqwest + rustls），没有第二套客户端；
  录制一律桩掉 `fetch`（`node --import` 注入），Rust 侧注入 `net::Transport` 桩，零真实网络。
- **sqlite / zstd 的口径是实测出来的**（不是照文档猜）：
  `node:sqlite` 读超 ±(2^53-1) 的 INTEGER 抛 RangeError 且**整条 `.all()` 作废**；TEXT 坏 UTF-8
  Node 用 U+FFFD 补；非字符串 `title` 触发 `title?.trim()` TypeError（qoder/zcode 整批作废，
  opencode/workbuddy 保留已读行）；`zstdDecompressSync` **只解第一帧、忽略尾随数据**。
  rusqlite 必须开 `bundled`（Windows 无系统 sqlite3）。
- **刻意未复刻**（都已在用例或报告里注明）：V8 `JSON.parse` 的报错文案；不带时区的 ISO 时间
  （Node 按本地时区、Rust 判过期/NaN）；JSON 里的孤立代理；UTF-16 slice 切在代理对中间；
  官方 store 每请求新建（Node 每进程一个），图标缓存不跨请求。
- **剩下的写路由也已落地**：install / uninstall / manual / apply 的磁盘写与 `plugins_changed` /
  `instructions_changed` 全部接管，通知条件逐条对齐 Node（见第二节 B 表）。
  仍未接管的只有读插件内存态的 `/marketplace/mine`、`/marketplace/mcp/installed`（A 类）。

### 第 8 步：资源流与 Git —— **已完成**

- **资源流**（`routes_assets.rs`，53 条契约）：资产路由复刻 `path.win32` 的 basename/extname 边界；
  视频流复刻 Range 的三处怪癖（`bytes=-N` 是 `0..=N`、`bytes=-` 是整文件的 206、头不匹配回 200），
  文件按 64KB 分块 + 有界通道流式输出，客户端断开即停止读盘。渲染层改从
  `meow:asset-base.assetServerUrl` 取旁路地址，plugin-ui 继续用 Node 的 `serverUrl`。
- **Git**（新 crate `meow-git` + `routes_git.rs`，64 条契约）：porcelain v2 / numstat / log 解析、
  三 scope diff、写操作进程级串行锁、`taskkill /T /F` 进程树清理全部照搬。契约用固定身份与时间
  构造同一个仓库，Node 与 Rust 的 commit sha 逐位一致；写路由用「动作 + 紧随其后的 status/diff」
  两步钉住盘上效果，同时逐帧比 `git_changed`。
- **偏差（已注明）**：分支排序把 Node 的缺省 locale `localeCompare` 钉成 ICU 的 en（CJK 名称同
  skills 排序的已知差异）；机器人贡献者的运行时开关不作用于旁路（只读启动 env）；畸形 body
  的 V8 文案无法复刻。

### 第 9 步：P3 回合循环（解锁 A 类全部）—— **第一步已落地**

- **2026-12-05**：新 crate `meow-core`（`turn` / `events` / `session_log` / `tools` / `approval`）+ 真实回合契约。
  三个用例（text / read-tool / approval）的事件、请求体与会话文件全部逐字节一致。
  - `scripts/rust-turn-contract.mjs` 用真实 `AgentRuntime` + 桩 `fetch` 跑三个回合（text / read-tool /
    approval），录事件原文、广播帧、请求体与会话文件（`fixtures/turn/`）。
  - `meow-events` 按真实 emit 改四处键序（`usage` / `turn_complete` / `tool_call_progress` /
    `approval_required`），并补广播帧 `traceId`。`meow-events/tests/turn_emit.rs` 逐字节复现 38 + 38 条。
  - `text` 回合：`tests/turn_contract.rs` 逐字节比事件与请求体；`session_log` 对 `text` / `read-tool`
    的整份会话文件逐字节一致（`tests/session_log.rs`）。
  - 工具批调度：全只读并发（结果按调用顺序回填）、混合批串行、中止补配对结果、panic 隔离。
- **已完成（2026-12-05 第二刀）**：流中提前执行只读工具（`midstreamToolExec`）、审批往返
  （`approval_required` / `approval_resolved` + `approval_requested` / `approval` 条目）、
  `file_changed` 与 `file_change` 条目、`tokensPerSecond` / `firstTokenMs`、`cacheReason` 去重；
  `GET /agent-definitions` 已由旁路接管（第 57 条路由）。
- **已完成（2026-12-06 第三刀）**：
  1. **partial 检查点**已接进 `turn.rs`（`derive(runtime.ts:3644/3660/3684/3693)`：轮首写、增量节流、
     assistant 落盘后清、异常时 `finalize_partial`），契约 `fixtures/partial/`。
  2. **上下文治理**：`meow-context` 的 `trim.rs` / `prefix.rs`（前缀快照与 diff）/ `compaction.rs`
     已落地，108 条 governance 用例逐字节对齐；`classifyCache` 的 `cacheReason` 已进回合循环。
  3. **审批预览 diff**：`approval.rs::preview_diff` 覆盖五种写类工具（`diff.ts:262` 分派）。
  4. **`task` 子 Agent**：`meow-core/src/task.rs` + 契约已就绪，**接线进行中**（第 14 号切片）。
  5. **A 类路由第二批**：`/learning/{items,skill,clear}`、`/session/{plan,checkpoints,changes}`、
     `GET/DELETE /approval-rules` 已接管（57 个唯一路径 / 65 个端点）。
- **已完成（2026-12-06 第四刀，最终闸门 144 个测试二进制全绿）**：
  1. `task` 已接进回合循环（父/子会话 + 真实 task 回合契约）。
  2. compaction 尾项：`fitSummaryInput` 四级降级、`summarizeToolOutputs`、`buildSummaryRequestMessages`、前缀 sha1。
  3. 插件只读层 `meow-plugin`（清单 / 扫描 / 启用状态 / 贡献项），扩展面数据。
  4. **回合循环接进 `meow-server`**：`TurnHost` + `stream.rs` + `session_actor.rs` + `POST /session/prompt`，
     事件走 `/event`，同会话 FIFO / 跨会话并行；`/session/rewind*` 三条回滚路由接管。
  5. 快照与回滚 `meow-snapshot`、`state.json` 写路径、worktree 管理、学习 recall/signals/consolidate、
     data-import 三处缺口、workflow 治理状态机。
- **下一步（按依赖顺序）**（2026-12-06 收尾时的实际状态，逐条可核对）：
  0. **切主路前的硬事**（原三件，治理已接）：
     a. ~~治理接进生产宿主~~ —— **已完成（2026-12-06）**：`ServerTurnHost::with_governance`，
        `routes_prompt` 的会话线程跨回合持有 `Governance`；契约见
        `meow-server/tests/prompt_governance.rs` 与 `meow-core/tests/admit_definition.rs`；
     b. 主进程的 SSE（`/event`）与 `meow:asset-base` 仍连 Node，切主路要改成连 Rust；
     c. ~~`queued_prompt` 落盘~~ —— **已完成（2026-12-06）**：忙时入队走 `SessionQueue` + 代写槽
        落 `queued_prompt` 条目，`turn_start` 带 `queueId`；重启后条目由 `recoveredQueue`
        读回（与 Node 同口径：不自动重投，由用户重发）；契约见 `meow-server/tests/prompt_queue.rs`
        与 `meow-server/tests/prompt.rs` 的排队用例。
  1. **还没接线的成品**（引擎已就绪、缺调用点）：压缩前三档降级、压缩熔断与三条 context note、
     stage 0/1.5 的后台预热压缩（0.5 投影、1 抽尾、2 工具纪要、3 全量压缩与熔断都已接线）、
     上下文注入类备注（`file` / `plugin` / `job` / 召回）的接线、`usageAnchor` 清除、
     `task` 的 background/resume/fork/wait（`list` 已接，读会话条目即可；其余要活跃子 Agent
     管理器）、`run_command` 的沙箱逃逸审批重试、
     `job` 工具族的 jobs 管理器装配、MCP 多 server 并发与断线摘除契约。
  2. 绑定 runtime 的剩余路由（会话写、配置、侧栏、插件 UI `/plugin-ui/*`），以及 A 类剩余约 50 条。
  3. 插件写路径（安装 / 卸载 / MCP 管理）与 Node 插件宿主边界（jiti / ESM 执行层没有 Rust 等价）。
  4. 删源前的硬前提：把 `meowcode-rs/`、fixtures、契约脚本提交进 git（目前全部未跟踪，
     Node 一删就无法重录）；详见 `docs/plan/rust-deletion-plan.md`。

#### 第 9 步的原始计划（保留作参照）

- **做什么**：`meow-core`（回合循环、审批、压缩、缓存前缀、harness、子代理）+ 工具执行器。
- **解锁**：A 类约 60 条路由 + `src/agent/` 的 46,433 行。
- **前置**：第 1–8 步全部完成（provider 能发请求、hook 协议能失效缓存与广播 SSE）—— 只差第 3 步的接线。
- **量级**：2–3 个月，期间后端行为冻结。
- **做法**：不串行磨，按模块并行移植「边沿件」，每件自带契约；等边沿件齐了再写回合编排（`meow-core`）。

#### P3 边沿件并行批次（2026-12-05，**全部完成**）

| 模块 | crate | Node 源 | 状态 |
|---|---|---|---|
| 工具定义注册表（29 条，逐字节）+ `ask_user` 题目归一化 | `meow-tools` | `src/agent/tools.ts` 的 `toolDefinitions`、`ask-questions.ts` | **已完成**（定义逐字节；ask 归一化 432 条契约） |
| 上下文估算与压缩阈值 + 工具输出 token 裁剪 | `meow-context` | `src/agent/context.ts`、`tool-budget.ts` | **已完成**（259 + 1440 条契约） |
| hook 合并语义（transform 链 / block 短路 / permission 折叠） | `meow-hooks` | `src/plugins/hooks.ts` | **已完成**（92 条契约，含 handler 入参快照） |
| 角色与主 Agent 档位注册表（含 `/agent-definitions` 载荷） | `meow-agents` | `src/agent/agent-definition.ts`、`agent-profiles.ts` | **已完成**（29 段静态 + 706 条函数用例） |
| 原子写盘与 JSON 读写 | `meow-fs` | `src/agent/atomic-json.ts` | **已完成**（单测；Windows rename 退避重试照搬） |
| 提示词增量段与 shell 展示名 | `meow-prompt` | `src/agent/prompt-segments.ts`、`exec/posix-shell.ts` | **已完成**（410 条契约） |
| 读文件切片与 diff 渲染 | `meow-edit` | `src/agent/read-slice.ts`、`diff.ts` | **已完成**（3907 条契约） |
| @文件提及与附件引用解析 | `meow-mentions` | `src/agent/file-mentions.ts`（纯解析部分） | **已完成**（79 条契约 + 6 单测；`buildFileMentionContext` 留给注入执行器） |
| 补丁解析与文本编辑 | `meow-patch` | `src/agent/patch.ts`、`edit-content.ts`、`multi-edit.ts` | **已完成**（纯函数 1693 + 文件档 105 条契约） |
| 会话存储写路径（`append*` 家族、partial、read coverage） | `meow-session` | `src/agent/session-store.ts` | **已完成**（31 条契约 + 28 单测；索引与快照刻意不迁） |
| MCP 客户端（配置解析 → 传输 → OAuth 三档） | `meow-mcp` | `src/plugins/mcp.ts`、`mcp-oauth.ts` | **已完成**（纯函数 98 例 + 传输 10 场景；交互式 OAuth 未迁、`authorize` 显式报错） |
| 命令沙箱（策略 / 拒绝理由 / 运行参数 → 执行器） | `meow-sandbox` | `src/agent/sandbox/` | **已完成**（纯逻辑 1086 条 + 执行器 17 条双跑；隔离手段逐条对照无缺失） |
| LSP 客户端（分帧 / 配置 → 进程管理 → 工具封装） | `meow-lsp` | `src/lsp/` | **已完成**（纯逻辑 435+ 条 + 进程 7 场景；41 个 Rust 测试） |
| 审批规则与命令风险 | `meow-approval` | `src/agent/approval-rules.ts`、`command-policy.ts`、`command-risk.ts` | **已完成**（298 条契约 + 23 单测） |
| 子 Agent 结果契约（fail-closed 校验） | `meow-agents`（`child_result` 模块） | `src/agent/child-result.ts` | **已完成**（480 条契约） |

本批同时补完三条工作区文件路由（`/workspace/dir|file|raw`，42 条契约，见第一节）。

刻意不迁的相邻模块：`snapshot-store.ts`（文件快照 blob / GC / rewind journal，留在后续批次）、
`flushSessionIndex`（索引只允许一个写者，`meow-store` 的硬规则）、MCP 的交互式 OAuth
（`authorize` 显式报「未迁」）。

## 四、当前阻塞与风险

1. **打包端到端已跑通（2026-12-06），不再是阻塞**。`pnpm package` 成功，产物
   `desktop/release/MeowCode Setup 1.6.0.exe`（172,743,080 字节）；7-Zip 解开安装包后
   `resources/agent-server-rust/meow-agent-server.exe` 为 14,315,008 字节，sha256 与
   `.tmp/agent-rust/meow-agent-server.exe`、`meowcode-rs/target/release/meow-agent-server.exe` 一致。
   此前两次 `EBUSY ... win-unpacked.tmp/resources/default_app.asar` 出在 electron-builder 解压
   Electron 发行包的固定 staging（`app-builder-lib/out/util/electronGet.js`：解压到 `win-unpacked.tmp`
   → rename 成 `win-unpacked`，rename 失败退化为 copy+delete）：只要有进程以「不可删除共享」打开
   目录里的文件，rename 会先连续报 EPERM，随后 copy/unlink 就在该文件上报 EBUSY（本机用独占句柄锁住
   `default_app.asar` 复现出同一段错误文本）。Defender 实时防护在本机是关闭的
   （`DisableRealtimeMonitoring=True`），builder 自带的 lockfile 也会串行化并发解压（实测两个
   `extractArchive` 并发均成功），所以不是 Defender、也不是并发构建；历史占用进程在失败后已被清掉，
   无法回溯点名。解法：`package:win` / `package:msix` 改走 `scripts/package-win.mjs`——
   `desktop/release` 进程锁、开跑前带退避清理 staging、失败时用 Restart Manager 点名占用进程并自动重试
   （≤3 次）。自测时首轮按原样 EBUSY 失败并点名占用进程，清理后第二轮成功。
   复现命令：`node D:/nodejs/node_modules/corepack/dist/pnpm.js package`（本机 pnpm shim 不可用）。
2. **全部产物未进 git（阻断级）**。`meowcode-rs/`（34 个 crate）、`scripts/rust-*.mjs`（59 个契约脚本）、
   `docs/plan/rust-*.md`、`desktop/rust-sidecar.*` 都是未跟踪状态——60 条路由、938 条路由契约 + 约 1.5 万条
   模块契约只存在于工作区。**这是删 Node 源的硬前提**：fixtures 由 `scripts/rust-*.mjs` 直接 import 当前
   Node 源码录制，Node 一删就无法重录，丢一次整套防漂移体系失效。删除顺序与每批验证见
   [`rust-deletion-plan.md`](rust-deletion-plan.md)。
3. **构建 I/O 已限流**。`meowcode-rs/.cargo/config.toml`：`jobs = 4`、`debug = 0`（不写 PDB）、
   `incremental = false`；`cargo clean` 后 `target` 从 41 GB 降到 2.6 GB，一次 meow-server 测试目标
   重建 54 秒。测全仓请按 crate 分批（`cargo test -p a -p b`），不要一次性 `--workspace`。
4. **设备与构建环境不稳**。本机（Windows）出现过 cargo 死锁（14 个 `rustc` 卡 50 分钟不动）、
   设备反复掉线（一次空转 8 小时）。批量并行子代理时 `cargo` 共享 `target` 锁会成为吞吐上限
   （实测 8 路并发时 28 个 cargo/rustc 争一把锁）。

## 五、旁路 → 主路：开关与验证（2026-12-06）

默认仍是「Node 主服务 + Rust 旁路」：命中 `SIDECAR_ROUTES` 的请求优先给 Rust，拿不到地址就回落
Node。新增的开关只用于在删 Node 源之前验证「只靠 Rust 也接得住」，**不改变默认行为**。

- **开关**：`MEOWCODE_SIDECAR_PRIMARY=1`（也认 `true` / `on` / `yes`；缺省、空串、`0`、`off` 均为关闭）。
- **开启后**：命中 `SIDECAR_ROUTES` 的请求不再回落 Node。旁路没就绪（`urlOrWait` 超时/为空）或
  请求已交给旁路但 fetch 失败，主进程直接回 `502`，body 为
  `{ error: { code: "sidecar_unavailable", reason: "not_ready" | "request_failed", method, path, sidecar } }`。
  `path` 只留 pathname（`/session/asset`、`/workspace/stream` 的 query token 不进诊断）；
  `sidecar` 只有 `{ primary, ready, pid, version }`，不含 token。
- **关闭后**：与旧逻辑等价——`sidecarBase ?? waitForServerReady()`，失败原样抛给渲染层。
- **落点判定**：`desktop/rust-sidecar.cjs` 的 `routeRequest()`（纯函数，主进程唯一入口）；
  开关与诊断体分别是 `sidecarPrimaryEnabled()` / `sidecarUnavailableBody()` / `sidecarFailureBody()`。

验证方式：

```bash
# 开关语义与主路行为（含「关闭仍回落」「开启回 502」「开启且就绪走旁路」）
node node_modules/vitest/vitest.mjs run desktop/
# 发布包冒烟：以 MEOWCODE_SIDECAR_PRIMARY=1 拉起 resources/agent-server-rust，
# 逐条比对 5 个已接管路径（/global/health、/sessions、/rules、/marketplace、/git/status）
# 与 Node 的状态码，且断言没有一条回 502
node scripts/release-smoke.mjs
```

切默认（把开关改成默认开启、随后删 Node 源）之前还缺：A 类约 60 条绑活跃 runtime 的路由
（`/session/prompt`、队列、模型切换等）仍只有 Node 实现，主路模式一旦覆盖到这些路径就只能回 502；
`/plugin-ui/*`、`/marketplace/mine`、`/marketplace/mcp/installed`、`/git/commit-message` 也仍在 Node。
主路开关只对 `SIDECAR_ROUTES` 生效，所以现在开启它不会影响这些路径——删 Node 源要等它们迁完。
