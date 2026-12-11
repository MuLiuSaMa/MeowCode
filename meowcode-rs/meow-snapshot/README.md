# meow-snapshot

文件快照 / GC / rewind journal / 回滚引擎的 Rust 实现（纯存储与计划，不接 server 路由）。

对齐两个 Node 模块（Node 是唯一事实来源）：

| Node | 行号 | Rust |
|---|---|---|
| `src/agent/snapshot-store.ts` 常量 | 8–16 | `DEFAULT_MAX_BLOB_BYTES` / `DEFAULT_GC_INTERVAL` / `DEFAULT_KEEP_CHECKPOINTS` / `KEEP_JOURNALS` / `JOURNAL_MAX_AGE_MS` |
| `sha256Bytes` | 21–23 | `sha256_hex` / `sha256_bytes` |
| `hashFileBytes` | 26–37 | `store::hash_file_bytes` |
| `buildTarget` | 43–49 | `model::build_target` |
| `SnapshotStore.ensureBase` | 96–101 | `SnapshotStore::ensure_base` |
| `blobPath` / `ensureBlob` / `readBlob` / `blobSize` | 103–140 | 同名 snake_case |
| `observe` | 147–168 | `SnapshotStore::observe`（私有） |
| `persistState` | 178–184 | `SnapshotStore::persist_state` |
| `noteBefore` / `noteAfter` | 186–192 | `SnapshotStore::note_before` / `note_after` |
| `checkpoint` | 198–220 | `SnapshotStore::checkpoint` |
| `ensureState` | 228–256 | `SnapshotStore::ensure_state` |
| `stateSnapshot` / `assignState` / `forget` / `isTracked` | 259–276 | 同名 snake_case |
| `readIndexFile` / `journalFile` | 279–287 | 同名 snake_case |
| `gc` | 294–380 | `SnapshotStore::gc` |
| `RewindJournalData` | 384–394 | `model::RewindJournal` |
| `RewindError` | `rewind.ts` 16–25 | `error::RewindError`（`code` 与文案一致） |
| `isBinaryBuffer` / `countDiffLines` | 67–82 | `rewind::is_binary_buffer` / `meow_edit::count_diff_stats` |
| `planRewind` | 90–219 | `rewind::plan_rewind` |
| `cutEntryMessageCount` | 222–228 | `SessionView::message_index_before` |
| `cachePlan` / `takePlan` | 230–254 | `PlanCache::put` / `take` |
| `withRewindLock` | 256–272 | 模块级 `Mutex` |
| `atomicWrite` | 274–284 | `atomic::write_bytes_atomic` |
| `applyRewind` | 311–419 | `rewind::apply_rewind` |
| `findUndoable` | 434–452 | `rewind::find_undoable` |
| `planUndo` | 462–517 | `rewind::plan_undo` |
| `applyUndo` | 528–579 | `rewind::apply_undo` |

## 快照什么时候写

- **检查点索引**：`runtime.writeTurnCheckpoint` 在每个用户回合开始、第一条 user 消息之前
  调 `session.appendCheckpoint(..., (id) => store.checkpoint(id))`；手动检查点同理。索引是
  打点那一刻 `state` 的完整克隆。
- **blob / base / state**：写文件工具执行**前** `noteBefore`、成功后 `noteAfter`
  （`runtime.ts` 里 `snapshotFor(session)?.noteBefore/noteAfter`）。写失败时不调 `noteAfter`，
  已知态停在写前；读不到文件（权限 / 被锁）时整体跳过，不污染已知态。
- 单文件超过 `maxBlobBytes`（默认 4 MiB）不存 blob，索引里写 `__skipped`，回滚时归入 skipped。

## blob 键

内容寻址：`sha256(原始字节)`，小写 64 位十六进制，落在 `blobs/<前两位>/<sha>`。同内容天然去重；
`checkpoint` 的 `bytes` 是逐条目的 `blobSize` 求和（同一 sha 出现两次会算两次，与 Node 一致）。

## 目录布局

```text
blobs/<aa>/<sha256>   内容寻址的原始字节（wx 写入，已存在即跳过）
base.json             路径 → 首次观测时的内容哈希（只种一次，回滚兜底）
index/<id>.json       每个检查点的全量索引 = 那一刻 state 的克隆
journal/<id>.json     回滚前磁盘态（撤销回滚的数据源）
state.json            最后一次观测到的真实磁盘态（重启后的冲突基线）
```

`base.json` / `state.json` / 索引都是紧凑 JSON、无结尾换行、键序 = 插入序。`null` 表示
「该时刻文件不存在」，键缺失表示「从未观测」——`SnapshotFiles::sha` 用
`Option<Option<&str>>` 保留这三态。

## GC

1. 索引按 mtime 倒序保留最新 `keepCheckpoints` 个（默认 120，至少 1）；
2. journal 保留最近 5 个且 mtime ≤ 7 天，过期的先删；
3. blob 只保留 `base` + 保留索引 + 保留 journal 引用到的 sha；目录里的其它文件（含
   `blobs/` 下直接放的杂项）按 Node 的「读目录失败就跳过」语义处理。

`gcInterval > 0` 时每 N 次 `checkpoint` 自动触发一次 GC（默认 20），自动触发失败被吞掉。

## 回滚语义

- **目标态**：`buildTarget(indexN, base)` —— 索引优先，base 兜底（打点之后才第一次被 Agent
  碰过的路径回到碰之前）。两边都不命中的路径不处理。
- **删除集合**：只来自 `known ∖ target`，即 Agent 亲自观测过的路径；用户手建、Agent 没碰过的
  文件永远不会被删。
- **动作**：`restore`（目标 blob）、`delete`（目标 null / 索引里没有）、`unchanged`（相同 /
  `keepNewFiles` / `too_large`）；磁盘与「上次已知态」不一致时标 `conflict: "modified_on_disk"`，
  绝对路径也要求 `force`。
- **apply**：先写 journal（回滚前磁盘态全部落 blob + 清单），再逐文件应用；任一失败按 journal
  逆序还原已应用项。both / conversation 的派生回调失败同样回滚文件。
- **undo**：把 `journal.before` 当目标态；磁盘不等于 `after` 时要求 `force`。
- **进程级互斥**：`apply_rewind` / `apply_undo` 共用一把模块级 `Mutex`。

## 同步 IO

与 `meow-store` 一致：所有 IO 同步阻塞，server 用阻塞线程池包住。Node 的 Promise 底下也是同一组
文件系统调用；做成同步让进程级回滚锁退化成普通 `Mutex`。

## 契约（Node 录制 → Rust 回放）

```bash
node scripts/rust-snapshot-contract.mjs record    # 重新录制全部用例
node scripts/rust-snapshot-contract.mjs record rewind.code   # 只录匹配的
cargo test -p meow-snapshot
```

10 条用例、245 步操作，覆盖：新建/修改/删除后的观测与三态、内容去重、超限哨兵、重启后
`state.json` / 索引播种、索引滑窗、journal 年龄与保留数、blob 引用回收、GC 自动触发与关闭、
rewind 到中间检查点（新增/修改/删除/二进制/超限/基线缺失）、`keepNewFiles`、conversation /
both / derive 成功与失败回滚、绝对路径、坏 blob（计划跳过 + apply 失败回滚）、
checkpoint_not_found / no_snapshot / cwd_changed / snapshot_expired / nothing_to_undo /
undo_expired / needs_force / blob_missing / derive_failed。

- 每一步的返回值按 `JSON.stringify` 的原文逐字符比；失败按 `code` + 文案逐字比。
- 最终文件树逐字节比（104 个文件）；journal（11 个）与 blob（34 个）另有独立副本直接比原始字节。
- 唯一归一化是临时目录 `<root>`；`planId` / `rewindId` 录制时按顺序写进 `cases.json` 的 `env`，
  Rust 用脚本化 id 源回放；mtime 一律用 `setMtime` 显式设置。

## 已知偏差 / 未覆盖

1. **server 接线**：`/session/rewind*` 路由、`deriveSessionAtCheckpoint`、`appendRewind` 留痕、
   undo 后删除 journal 都在 server / runtime 批次，本 crate 只提供库函数。
2. **`PlanCache` 是实例**：Node 是模块级 `Map`；server 应持有一个全局实例。TTL / 上限
   300 秒 / 8 条语义一致，未进契约（id 随机、与路由耦合）。
3. **派生回调**：Rust 用 `&mut dyn FnMut(&RewindPlan) -> Result<DerivedSession, RewindError>`；
   Node 的 `derive` 是 async。错误包装（`derive_failed` / `apply_failed`）一致。
4. **`applyUndo` 的 `journal` 参数**：Node 形参存在但没用（`void journal`），Rust 直接省掉。
5. **diff 统计**：复用 `meow-edit::render_diff` + `count_diff_stats`。rewind.ts 的
   `countDiffLines` 对 `renderDiff` 输出与 `countDiffStats` 等价（marker 后都有空格）；
   超长截断（20k UTF-16 码元）口径由 meow-edit 保证。
6. **JSON 字符串**：`serde_json` 与 `JSON.stringify` 对普通 UTF-8 文本一致；Windows 路径里
   非法的孤立代理（Rust `Path` 也保不住）不在契约内。
7. **路径解析**：`paths::resolve` 覆盖 `path.resolve` 的常用子集（盘符、UNC、`.` / `..`、
   分隔符归一）；盘符相对路径（`D:foo`）按普通相对路径处理。
8. **错误文案**：I/O 与畸形 JSON 的 `message` 与 Node 不同（契约只断言 `RewindError` 的
   文案；`Invalid journal id.` 是唯一逐字比的通用 Error）。
