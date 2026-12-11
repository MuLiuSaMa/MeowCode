//! MeowCode 的文件快照与回滚存储（Rust 侧）。
//!
//! 逐条对齐两个 Node 模块（Node 是唯一事实来源）：
//!
//! | Node | Rust |
//! |---|---|
//! | `src/agent/snapshot-store.ts` `SnapshotStore` | [`store::SnapshotStore`] |
//! | `sha256Bytes` / `hashFileBytes` / `buildTarget` | [`sha256_hex`] / [`store::hash_file_bytes`] / [`model::build_target`] |
//! | `src/server/rewind.ts` `planRewind` / `applyRewind` | [`rewind::plan_rewind`] / [`rewind::apply_rewind`] |
//! | `planUndo` / `applyUndo` / `findUndoable` | [`rewind::plan_undo`] / [`rewind::apply_undo`] / [`rewind::find_undoable`] |
//! | `RewindError` | [`error::RewindError`]（`code` 与文案一致） |
//! | `cachePlan` / `takePlan` | [`plan_cache::PlanCache`] |
//!
//! # 快照什么时候写
//!
//! - **检查点索引**：`runtime.writeTurnCheckpoint` 在用户回合开始、第一条 user 消息之前调用
//!   `session.appendCheckpoint(..., (id) => store.checkpoint(id))`；手动检查点同理。索引是
//!   「打点那一刻的完整已知态」。
//! - **blob / state / base**：每次写文件工具执行**前** `noteBefore`、成功后 `noteAfter`
//!   （`runtime.ts` 里 `snapshotFor(session)?.noteBefore/After`）。写失败时不调 `noteAfter`，
//!   已知态停在写前。超过 `maxBlobBytes` 的文件不存 blob，索引里写 `__skipped`。
//!
//! # 目录布局
//!
//! ```text
//! blobs/<aa>/<sha256>  内容寻址（wx 写入，同内容天然去重）
//! base.json            路径 → 首次观测时的内容哈希（只种一次，回滚兜底）
//! index/<id>.json      检查点的全量索引
//! journal/<id>.json    回滚前磁盘态（撤销的数据源）
//! state.json           最后一次观测到的真实磁盘态（重启后的冲突基线）
//! ```
//!
//! # 逐字节口径
//!
//! - JSON 一律紧凑、无结尾换行、键序 = 插入序（工作区 `serde_json` 开了 `preserve_order`）。
//!   计划 / 结果对象的稀疏键顺序按 Node 的分支分别构造，见 [`model::RewindFileAction`]。
//! - blob 键是内容 sha256（小写 64 位十六进制），不是路径 + 版本。
//! - `null`（该时刻文件不存在）与键缺失（从未观测）是两种语义，`SnapshotFiles::sha` 用
//!   `Option<Option<&str>>` 保留三态。
//! - GC：索引按 mtime 滑窗保留 `keep` 个；journal 保留最近 5 个且不超过 7 天；blob 只保留
//!   base + 保留索引 + 保留 journal 引用到的 sha。
//! - 回滚：目标态 = 索引优先、base 兜底；删除集合只来自已知态 ∖ 目标态，用户手建且 Agent
//!   没碰过的文件永远不会被删。
//!
//! # 同步 IO
//!
//! 与 `meow-store` 一致：所有 IO 都是同步阻塞的，server 用阻塞线程池包住。Node 的 Promise
//! 底下也是同样的文件系统调用，做成同步能让进程级回滚锁退化成一把普通 `Mutex`。
//!
//! # 不在本 crate
//!
//! - `/session/rewind*` 路由、`deriveSessionAtCheckpoint`（派生会话）、`appendRewind` 留痕
//!   与 journal 用完即删：这些是 server / runtime 的接线，等路由批次接。
//! - 契约：`meowcode-rs/fixtures/snapshot/` + `scripts/rust-snapshot-contract.mjs` +
//!   `tests/contract.rs`。

mod atomic;
pub mod clock;
pub mod error;
pub mod model;
mod paths;
pub mod plan_cache;
pub mod rewind;
mod sha256;
pub mod store;

pub use clock::{
    Clock, RandomIds, RewindIds, SystemClock, base36_i64, base36_u64, format_iso_millis,
};
pub use error::{RewindError, RewindErrorCode, SnapshotError};
pub use model::{
    ApplyRewindResult, ApplyUndoResult, CheckpointSnapshotRef, Conflict, ConversationCounts,
    DerivedSession, FileAction, JournalFile, PlanCheckpoint, RewindFileAction, RewindJournal,
    RewindMode, RewindPlan, RewindTrace, SNAPSHOT_SKIPPED, SessionEntry, SessionView, SkipEntry,
    SkipReason, SnapshotFiles, SnapshotTarget, UndoPlan, UndoableRewind, build_target, is_sha256,
};
pub use plan_cache::{PLAN_CACHE_MAX, PLAN_TTL_MS, PlanCache};
pub use rewind::{
    DeriveFn, RewindEnv, apply_rewind, apply_undo, find_undoable, plan_rewind, plan_undo,
};
pub use sha256::sha256_hex;
pub use sha256::sha256_hex as sha256_bytes;
pub use store::{
    DEFAULT_GC_INTERVAL, DEFAULT_KEEP_CHECKPOINTS, DEFAULT_MAX_BLOB_BYTES, JOURNAL_MAX_AGE_MS,
    KEEP_JOURNALS, ObservedFile, SnapshotStore, SnapshotStoreOptions, hash_file_bytes,
};
