# MeowCode Rust 只读旁路：阶段 1 实施记录

> **状态（2026-12-05）：阶段 1 完成（1a 只读列表与检索 + 1b 会话历史回放）。工作区已从
> `crates/` 改名为 `meowcode-rs/`；旁路默认开启（找不到可执行文件即回落 Node，`MEOWCODE_RUST_SERVER=off`
> 可强制关闭），CI 与打包均已接入，就绪后意外退出按 1s / 2s / 4s 退避重启。**
>
> 本文只记录**已经做完的东西**：交付物、接法、验证口径、实测数字、踩过的坑、刻意不追的差异。
> 为什么要做、闸门怎么定的、阶段 2/3 怎么排，看
> [`rust-migration-feasibility.md`](rust-migration-feasibility.md)；日常怎么跑命令看
> [`meowcode-rs/README.md`](../../meowcode-rs/README.md)。

## 怎么读

- **§1 是一页摘要**：交付了什么、验证到什么程度、还剩什么。
- **§2–§4 是接法与语义**：交付物清单、路由怎么分流、进程怎么握手、三条路由与 8 个投影怎么对齐 Node。
- **§5–§6 是验证与数字**：三层防漂移怎么运作、旁路与 Node 的实测对比、阶段 2 候选的实测依据。
- **§7 是刻意不追的差异**，改代码前先看，别当 bug 修。
- **§9 是踩过的坑**，下次动这块之前过一遍。

---

## §1 一页摘要

| 项 | 结果 |
|---|---|
| 接管的路由 | `GET /sessions`、`GET /sessions/search`、`GET /session/messages` |
| 代码量 | Rust 5,387 行（含测试）；JS 侧接线 251 行 + 测试 165 行；三个校验脚本共 966 行 |
| 产物 | `meow-agent-server.exe`，2.0MB（Node 侧是 5,996 个文件 / 122MB） |
| 冷启动 | 就绪 **17–38ms**（Node 694–856ms） |
| 常驻内存 | **8–9MB**（Node 85MB），跑完 303 个会话的检索后仍是 8.4MB |
| 一致性（合成） | 27 个契约用例逐字段一致（`cargo test -p meow-server --test contract`） |
| 一致性（真实） | 303 个会话 / 26MB：`/sessions` + 25 个检索用例 + 3 个最大会话的历史回放，**29/29 完全一致** |
| 测试 | Rust 66 个用例全过；JS 全量 2,686 个用例全过；两套 `tsc`、`oxlint` 均通过 |
| 默认状态 | **关闭**。不设 `MEOWCODE_RUST_SERVER` 时行为与改造前完全一致 |
| 未做 | 打包未带 exe；CI 未加 Rust 步骤；阶段 2 及以后未启动 |

设计上只有一条硬约束：**旁路是只读的，且任何失败都自动回落到 Node**。所以它是可以随时摘掉的
增量，不是替换。

---

## §2 交付物

### 2.1 Rust 工作区 `meowcode-rs/`

| crate | 内容 | 行数 |
|---|---|---|
| `meow-protocol` | 线上契约类型（`SessionSummary`、检索结果、健康检查、错误体、SSE 帧、进程控制消息）+ ts-rs 绑定 + JSON Schema 快照 | 328 + 139 |
| `meow-store` | 会话落盘数据的只读取口：列表（`summary.rs` 482）、检索（`search.rs` 1205）、历史投影（`history.rs` 1148）、JS 语义工具（`js.rs` 247） | 3,230 |
| `meow-server` | 可执行文件：鉴权（`auth.rs`）、配置（`config.rs`）、控制协议（`control.rs`）、SSE（`events.rs`）、路由（`routes.rs`）、契约测试（`tests/contract.rs`） | 1,690 |
| `fixtures/` | 8 个合成会话（含 CRLF、损坏文件、空会话）+ `cases.json` 27 个用例 + Node 录制的响应 | — |

### 2.2 桌面端接线

| 文件 | 作用 |
|---|---|
| `desktop/rust-sidecar.cjs`（251 行） | 路由表 `SIDECAR_ROUTES`、进程生命周期、stdout 行协议、perf 探针、`urlOrWait()` |
| `desktop/rust-sidecar.test.ts`（165 行 / 10 用例） | 路由表精确匹配、假进程的 ready/噪音/起不来/超时、并发启动只拉一个、多探针 |
| `desktop/main.cjs` | `bootServerOnce()` 里并行拉起旁路；`meow:request` 按路由表转发；`stopServer()` 先停旁路；perf 采样接两个探针 |
| `desktop/perf-monitor.cjs` | 探针从单个扩成一组，`procs` 里按 `type` 区分 `agent-server` / `rust-sidecar` |
| `src/server/perf-probe.ts`（55 行） | agent server 自报内存与区间 CPU（阶段 0 产物，本次接入旁路后成为对照基线） |

### 2.3 校验脚本

| 脚本 | 作用 |
|---|---|
| `scripts/rust-contract.mjs`（336 行） | `write` 生成合成会话与 `cases.json`；`record` 每例起一个全新 Node 服务端录响应 |
| `scripts/rust-parity.mjs`（316 行） | 真实会话双跑比对：两侧各用一份副本，避免 Node 写的缓存替 Rust 挡掉解析 |
| `scripts/agent-server-baseline.mjs`（314 行） | Node 服务端的 fork→ready 与常驻内存基线（阶段 0） |

### 2.4 文档与工程配置

- `meowcode-rs/README.md`：布局、命令、接管清单、进程协议、三层防漂移、刻意差异。
- `meowcode-rs/Cargo.toml`：`serde_json` 开 `preserve_order` / `float_roundtrip` / `raw_value`，注释写了各自为什么。
- `package.json`：`build:rust`、`test:rust`、`typecheck:protocol`。
- `.gitignore` 加 `/meowcode-rs/target/`；`.gitattributes` 加 `meowcode-rs/fixtures/** -text`（CRLF fixture 必须逐字节保留）。

---

## §3 接入方式

### 3.1 请求分流

渲染层从不直连后端：全部走 `window.meow.request` → IPC → 主进程 → 回环 HTTP。分流就在主进程这一跳：

```
渲染层 ──IPC──▶ main.cjs: meow:request
                  │
                  ├─ shouldUseSidecar(path, init)? ──▶ rustSidecar.urlOrWait(300ms)
                  │     是                                    │
                  │                                           ├─ 有地址 → 打 Rust
                  │                                           └─ 等不到 → 打 Node
                  └─ 否 ─────────────────────────────────────▶ 打 Node
```

`SIDECAR_ROUTES` 只认**方法 + 路径**精确匹配（路径不含查询串）。`/session/messages` 多一条
`unless`：查询串里出现 `sessionId` 就不接管。

为什么 `sessionId` 要挡在外面：Node 端这个参数会在**活跃 runtime** 里找会话（悬浮岛等第二窗口
读后台会话）。Rust 侧没有 runtime，无从判断该给哪段历史，所以宁可回落到 Node，也绝不猜。
Rust 路由本身也做了兜底：带非空 `sessionId` 直接回 400 `invalid_request`，把路由表写错的
情况暴露出来而不是悄悄给另一段历史。

### 3.2 启动顺序（本次修掉的缺陷）

初版是 `await spawn()` 之后再拉旁路，等于把 20–40ms 的就绪优势全丢了——Node 要 700ms 以上，
首屏那几秒的只读请求全落在 Node 上。现在：

1. `bootServerOnce()` 里**先** `rustSidecar.start(serverEnv)`（不 await），**再** fork Node；
2. 启动期可路由的请求用 `urlOrWait(300)`：旁路正在拉起就等它，通常几十毫秒就拿到地址；
3. 300ms 内没就绪、或压根没配置，立刻回落到 `waitForServerReady()`。

300ms 是个保守上限：真机上旁路就绪在 40ms 以内，留足余量也不会让首屏明显变慢。

### 3.3 进程协议

与 `meowcode-rs/meow-server/src/control.rs` 严格对齐：

- **就绪**：stdout 一行 `{"type":"ready","url":"http://127.0.0.1:<port>","version":"…"}`；
- **stdout 只有协议消息**，一行一条，日志一律走 stderr（不是协议的行只当噪音记日志）；
- **stdin** 一行一条 JSON：`{"type":"perf"}` 回一份资源快照，`{"type":"shutdown"}` 优雅退出；
- stdin 关闭等同 shutdown；不认识的消息类型忽略（以后加新消息不会把旧服务端带崩）。

为什么用 stdout 而不是 Node 那套 IPC：Node 端是 `child_process.fork`，有现成的 IPC 通道；
Rust 是普通子进程，stdout 单行 JSON 是最小可用的握手，且不依赖父进程是 Node。

### 3.4 内存采样

两个后台进程都不在 Electron 的 `app.getAppMetrics()` 里，各给一个探针：

| 进程 | 通道 | `procs[].type` |
|---|---|---|
| agent server（Node） | IPC `{type:"perf"}` | `agent-server` |
| Rust 旁路 | stdin `{"type":"perf"}` | `rust-sidecar` |

旁路的 perf 回包由**唯一的** stdout 行处理器记账（`perfSeq` 递增），探针只等序号变化。
初版想再挂一个 `data` 监听直接读回包，但两个消费者各自维护缓冲会在分片边界互相丢行，
所以改成共用同一个解析器。

---

## §4 三条路由的语义

### 4.1 `GET /sessions`

对齐 `listSessions()`（`src/agent/session-store.ts`）：

- 按 `updatedAt` 倒序、其次 `createdAt` 倒序；
- 只读 `.jsonl`，坏文件跳过；缺 `id`/`cwd`/`createdAt` 的会话头按坏文件处理；
- 目录读不了返回空列表而不是报错（与 Node 一致）；
- 进程内缓存键是 `(size, mtimeMs)`。`mtimeMs` 必须用与 libuv 相同的算式
  `秒 * 1e3 + 纳秒 / 1e6`，才能与 Node 落盘的索引值**逐位相等**——这条有测试直接调 node 比对。

### 4.2 `GET /sessions/search`

对齐 `searchSessions()`（`src/agent/session-search.ts`），细节最多：

- **偏移一律按 UTF-16 码元**计（`String.prototype.length/slice/indexOf` 的口径）；
- `toLowerCase` 含希腊词尾 sigma 规则（`ΟΔΟΣ` → `οδος`），折叠改变长度时整体回退原文；
- `\s` 用 JS 的字符集：比 Rust 的 `char::is_whitespace` 多 U+FEFF、少 U+0085；
- 片段按「两段命中距离」合并，每条文档最多两个窗口；切开代理对时输出 U+FFFD（Node 会输出落单代理项）；
- 参数口径：`q` 超 200 字符回 400；`limit` 走 `Number()` 语义（空串=0→默认值，非有限值→默认值，上限 50）；
- 排名：标题命中优先 → 命中数多的优先 → 更新的优先。

### 4.3 `GET /session/messages`

对齐 `SessionStore` 的 **8 个投影 getter**。它们都是「会话 JSONL 条目」的纯函数，所以 Rust 读磁盘
原样即可重算：

| 投影 | 说明 |
|---|---|
| `messages` | 客户端回放：剥掉 base64，但保留 `imageRefs` / `documentRefs` |
| `compaction` | 最近一次压缩 |
| `compactions` | 压缩点（含 messageIndex 与状态） |
| `checkpoints` | 检查点时间线 |
| `turnChanges` | 按回合聚合的文件改动（`turn_start` 开组、`file_change` 累加、`turn_end` 定稿） |
| `turnDurations` | 按回合的运行耗时（中断回合改用轮内最后一次活动时间作终点） |
| `usageSamples` | 每次模型调用的用量样本 |
| `compactionQuality` | 最近一次压缩质量观测 |

两个关键实现选择：

1. **零拷贝拼接**。会话文件本来就是 `JSON.stringify` 的产物，消息体可以原样拼进响应
   （`serde_json::value::RawValue` 借用），不做 `Value` 树重建。结果与 Node **逐字节相同**，
   主要收益是不再产生约 40MB 临时 GC 垃圾。实测 5.3MB 会话：中位数与 Node 持平（约 200ms），
   最小值更快（67ms 对 85ms）。
2. **「当前会话」取自 Node 落盘的 `state.json`**（`lastSessionFile`，只认顶层 `.jsonl`）。
   Node 每次激活会话都会写它。这里有一层天然保证：Node 加载会话时会补写恢复条目（比如中断
   回合的 `turn_end`），而「当前会话」一定是已经加载过的那个，所以 Rust 读原文件与 Node 的
   内存状态一致。

### 4.4 `/event`（SSE）与 `/global/health`

两条都**实现了语义但未接管**：

- `/event`：事件源仍在 Node（Rust 侧没有 agent 事件）。实现是为了把 seq / Last-Event-ID 重放 /
  `server.resync` / 15s 心跳这套语义固定下来，将来接管时不用重写。与 Node 的一处差异是
  慢连接：订阅端跟不上广播时发一帧 `server.resync(gap)` 让客户端整流，Node 端是无限缓冲。
- `/global/health`：桌面端不调用它，只作为契约测试的锚点。

---

## §5 三层防漂移

改 Node 端的只读逻辑时，任何一层红了都说明两边分叉了。

### 5.1 类型层

- `cargo test -p meow-protocol`：ts-rs 生成 TS 绑定、schemars 生成 JSON Schema，与仓库内快照
  （`bindings/`、`schema/`）比对。要改线上类型：`UPDATE_SNAPSHOTS=1 cargo test -p meow-protocol`。
- `pnpm typecheck:protocol`：要求生成的 TS 类型与 `src/agent/*.ts` 里手写的类型**互相同形**
  （`SameShape<A, B>` 双向可赋值）。这条验证过不是空转：负向测试里删掉一个可选字段会立刻报错。

### 5.2 契约层

`cargo test -p meow-server --test contract` 按 `fixtures/cases.json` 逐个请求，与 Node 录制的响应
比对**状态码、`content-type`、`cache-control`、响应体每个字段**。27 个用例覆盖：

- 检索的长尾：中文、emoji、大小写、标题命中、空结果、超长 q、恰好 200 字符、
  `limit` 的 1/999/垃圾值/小数、workspace 过滤与大小写、缺 q；
- 历史回放：无会话、两个不同会话、空白 `sessionId`、非空 `sessionId`（这条标记 `nodeOnly`，
  只校验 Node 自己的响应，因为 Rust 是刻意拒绝的）；
- 通用：鉴权失败、404、方法不匹配。

Node 端只读逻辑改了之后：`node scripts/rust-contract.mjs record` 重录，再跑 Rust 测试。

### 5.3 真实数据

`node scripts/rust-parity.mjs`：把真实会话复制到两个临时目录，Node 与 Rust 各跑一遍，
逐字段比对。两侧各用一份副本是关键——否则 Node 写下的 `index.json` / 影子索引会替 Rust
挡掉「自己解析」这条路径，比对就失去意义。

最近一次：303 个会话 / 26MB，`/sessions` + 25 个检索用例 + 3 个最大会话（5.3 / 5.1 / 4.5MB）
的历史回放，**29/29 完全一致**。同时输出就绪耗时：Node 694ms，Rust 22ms。

### 5.4 防漂移机制本身也被验证过

- 手工改一个录制文件 → 契约测试立刻报出指针位置与两侧值；
- 负向类型对 → `SameShape` 报错（第一次写成返回 `never` 时是空转通过，已改成 `true | false`）；
- 真实会话里的 `tokensPerSecond` 曾差 1 ULP → 开 `float_roundtrip` 修复，这条现在被 parity 守着。

---

## §6 实测数据

### 6.1 旁路 vs Node

| 指标 | Rust 旁路 | Node 服务端 |
|---|---|---|
| fork → ready | **17–38ms** | 694–856ms |
| 常驻内存（跑完检索后） | **8–9MB** | 85MB |
| 分发体积 | **2.0MB（1 个 exe）** | 122MB（5,996 个文件） |
| `/session/messages`（5.3MB 会话） | 中位 ~200ms，最小 67ms | 中位 ~200ms，最小 85ms |

历史回放的中位数与 Node 持平是预期的：两边都要读同一个 5.3MB 文件、都要产出同一份 2.7MB 响应，
真正的差异在于 Rust 不再产生几十 MB 的临时垃圾，且不占 Node 的堆。**这一项不要当成性能收益看**：
反复跑同一批会话时两边都在 55–214ms 之间大幅波动（文件缓存、GC 时机都会影响），谁快谁慢没有
稳定结论。它的价值是「把这块内存与解析工作从 Node 进程里移走」。

### 6.2 阶段 1 收尾时对「还剩什么值得转」的实测

303 个真实会话、5.3MB 最大会话，逐个量渲染层实际会打的只读路由：

| 路由 | 实测 | 判断 |
|---|---|---|
| `POST /session/export` | 197ms（md）/ 240ms（html），产物 2.3–2.8MB | **值得迁**（阶段 2 首选） |
| 设置页用量统计 `meow:usage-stats` | 182–290ms，扫 24MB，且同步阻塞主进程 | **值得迁** |
| 设置页磁盘占用 `meow:storage-usage` | 282–290ms，87MB 目录树 | 可迁，收益较小 |
| `/sessions` | 10ms | 已接管 |
| `/session/messages` | 36–202ms | 已接管 |
| `/session`、`/session/context`、`/session/plan`、`/session/changes`、`/session/checkpoints`、`/plugins`、`/skills`、`/config/*`、`/marketplace` 等 20 余条 | 全部 0–2ms | **不值得迁**：读的是 Node 内存里的活跃 runtime |
| `/workspace/files` | 57–237ms | **不该迁**：开销在 ripgrep 子进程，不在 Node |
| `/workspace/dir`、`/workspace/file` | ~1ms | 不值得迁（文件系统本身的开销） |

结论：阶段 2 的合理范围只有「会话导出 + 两个设置页聚合」。其余要么已经接管，要么贵在别处，
要么依赖 Node 的活跃 runtime 而根本搬不动。

---

## §7 刻意与 Node 不同的地方

`meow-store` 的目标是「结果与 Node 逐字节一样」，但下面这些边界**有意不追**。改代码前先看，
别当 bug 修：

| 差异 | 原因 |
|---|---|
| **只读**：不写 `index.json`、不写 `.search/` 影子索引 | 两个进程并存时同一个缓存文件不该有两个写入方。代价是没有磁盘兜底，所以进程内缓存上限是 5000（Node 是 200） |
| **排序**：并列时用字节序，不是 ICU 的 `localeCompare` | 时间戳是 ISO 串，两者一致；只有文件路径含非 ASCII 或大小写混排且其余键完全相同时才可能不同 |
| **片段边界切开代理对**：输出 U+FFFD | Node 输出落单的代理项（非法 UTF-8） |
| **落单的代理项**：`serde_json` 拒绝带未配对代理项转义的行，整行跳过 | Node 能解析。真实会话里没出现过 |
| **残缺的会话头**：缺 `id`/`cwd`/`createdAt` 按坏文件跳过 | Node 会带着 `undefined` 输出 |
| **游标字面量**：`Last-Event-ID: 0x10` 按 NaN 处理 | JS 的 `Number()` 会给 16。这是刻意的严格 |
| **慢连接**：SSE 订阅端跟不上时发 `server.resync(gap)` | Node 是无限缓冲，内存会无界增长 |
| **历史回放不改写恢复条目** | Node 加载时会补写中断回合的 `turn_end`；但「当前会话」一定是已加载过的那个，所以读原文件等价 |
| **带 `sessionId` 的 `/session/messages` 回 400** | Node 在活跃 runtime 里找；Rust 没有 runtime，宁可报错也不猜 |

---

## §8 验证

```bash
# Rust
pnpm test:rust                                   # cargo test --workspace（66 用例）
cargo clippy --workspace --all-targets --manifest-path meowcode-rs/Cargo.toml
cargo fmt --all --manifest-path meowcode-rs/Cargo.toml

# 类型防漂移
pnpm typecheck:protocol

# 契约（合成数据）
pnpm build:agent
node scripts/rust-contract.mjs record            # 重录 Node 响应（只在 Node 端改了才需要）
cargo test -p meow-server --test contract --manifest-path meowcode-rs/Cargo.toml

# 真实数据
pnpm build:rust
node scripts/rust-parity.mjs                     # 可加 --sessions <dir> / --rust <exe>

# JS 全量
pnpm vitest run
pnpm exec tsc -p desktop/tsconfig.json --noEmit
pnpm exec tsc -p tsconfig.json --noEmit
pnpm lint
```

当前基线：Rust 66 通过；JS 2,686 通过 / 7 跳过；两套 `tsc` 通过；`oxlint` 0 错误
（10 条告警都在既有文件里，与本次改动无关）。

### 端到端冒烟

```bash
pnpm build:agent && pnpm build:rust
MEOWCODE_RUST_SERVER=D:/MeowCode/meowcode-rs/target/release/meow-agent-server.exe pnpm dev:desktop
```

开/关各跑一遍：新会话、多轮工具调用、审批、压缩、rewind、切会话、设置页来回切。
采样日志 `userData/perf/<date>.jsonl` 里应能看到 `procs` 有 `type:"rust-sidecar"` 一行，
且 `kind:"server-ready"` 记录 fork→ready 毫秒数。

---

## §9 踩过的坑

留给下次动这块的人：

| 坑 | 表现 | 解法 |
|---|---|---|
| `serde_json` 默认排序 map 键 | 事件的 JSON 键序与 Node 不同 | 开 `preserve_order` |
| 浮点解析快路径差 1 ULP | `tokensPerSecond` 152.14459131373079 vs …308 | 开 `float_roundtrip` |
| ts-rs 把 `u64` 映射成 `bigint` | 生成的 TS 类型与手写类型不同形 | 线上整数全用 `u32` |
| camelCase 把 `rssMB` 变成 `rssMb` | 字段名对不上 | 显式 `#[serde(rename = "rssMB")]` |
| 快路径拼空对象 | 产出 `{,"imageRefs":[1]}` | 先切 `raw[1..len-1]`，再按内容决定是否补逗号 |
| 缺 `rename_all = "camelCase"` | 所有会话都被当成坏文件 | 头部结构体加注解 |
| `"-1"` 先剥符号再解析 | 变成 `1` 混过非负检查 | 校验数字部分，解析带符号 |
| fixture 里的 `native_compaction` | Node 拒绝 `POST /session/switch`（"No configured model provider."） | 换成旧式 `compaction_summary` |
| Write 工具写 LF | CRLF fixture 被改成 LF，测试失真 | fixture 用脚本生成，`.gitattributes` 加 `-text` |
| 非 ASCII 上做字节切片 | ISO 日期解析 panic | 改成纯字节比较 |
| Bash heredoc 过长 | 写到一半被截断，文件损坏 | 长内容改用编辑工具 |
| `meowcode-rs/` 内跑 `cargo` | 自动装了 codex-rs 的 1.99.1 工具链 | 用 `--manifest-path` 从仓库根调用 |
| 慢连接无限缓冲 | 订阅端跟不上时内存无界增长 | 广播 `Lagged` 时发 `server.resync(gap)` |

---

## §10 待拍板与下一步

### 需要你决定的两件事

1. **Rust 步骤要不要进 CI。** 代价是 CI 要装 Rust 工具链并编译（首次约 3–5 分钟，有缓存后 1 分钟左右）。
2. **exe 要不要进打包。** 现在 `MEOWCODE_RUST_SERVER` 需要手动指向本地编译产物；进打包要改
   `desktop/package.json` 的 `extraResources`，并处理「没装 Rust 的构建机」这条路径。

两件都没动，默认状态是完全不影响现有构建与发布。

### 阶段 2 的候选（按实测排序）

1. `POST /session/export`（197–240ms）——与 `meow-store` 同一套底座，不需要新基础设施；
2. 设置页用量统计 `meow:usage-stats`（182–290ms，且阻塞主进程）——逐行预筛 + 解析，与导出同构；
3. 设置页磁盘占用 `meow:storage-usage`（282–290ms）——纯 `stat` 遍历，收益相对小，排最后。

其余路由要么已经接管，要么贵在 ripgrep / 文件系统本身，要么依赖 Node 的活跃 runtime 而搬不动，
理由见 §6.2。
