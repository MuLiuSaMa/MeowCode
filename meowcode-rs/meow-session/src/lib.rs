//! 会话存储的写路径：会话文件（JSONL）的创建、追加与落盘（对齐 `src/agent/session-store.ts`）。
//!
//! 读路径已在 `meow-store`（`/sessions`、`/sessions/search`、`/session/messages`）。本 crate 负责
//! `SessionStore` 的 `append*` 家族、partial checkpoint、read coverage 与 flush / close。
//!
//! # 覆盖范围
//!
//! | Node | Rust |
//! |---|---|
//! | `SessionStore.create` | [`SessionStore::create`] / [`SessionStore::create_with`] |
//! | `SessionStore.load` | [`SessionStore::load`] / [`SessionStore::load_with`] |
//! | `append*`（28 个） | `SessionStore::append_*` |
//! | `writePartial` / `readPartial` / `clearPartial` | [`SessionStore::write_partial`] 等 |
//! | `saveReadCoverage` / `loadReadCoverage` | [`SessionStore::save_read_coverage`] 等 |
//! | `flush` / `close` | [`SessionStore::flush`] / [`SessionStore::close`] |
//! | `newEntryId` | [`new_entry_id`] |
//! | `repairTail` / `backupBrokenTail`（首次写入前修复半行） | 私有，行为一致 |
//!
//! # 刻意不移植
//!
//! - **`flushSessionIndex` / `scheduleIndexUpdate` 与任何 `index.json`、`.search/` 影子索引写入。**
//!   `meow-store` 的硬规则是索引只能有一个写者：本 crate 追加条目时不触发任何索引更新，
//!   [`SessionStore::close`] 也不刷新索引。Node 那边 `close()` 会同步刷一次 `index.json`——那是
//!   索引写者的事，等索引也搬到 Rust 时由它接手。
//! - **`snapshot-store.ts`**：文件快照 blob、GC 与 rewind journal 留给后续批次。
//!   `appendCheckpoint` 的 `buildSnapshot` 回调仍然保留（快照索引先落、entry 后写），但本 crate
//!   不实现 blob 本身。
//! - **读侧投影 getter**（`messages` / `effectiveMessages` / `recentKeptMessages` / `turnDurations`
//!   等）：读路径归 `meow-store`。只搬了写路径真正读到的两处——
//!   `appendCompactionStarted` 的 `messageIndex` 与 `appendCompactionSummary` 的
//!   `thinkingKeepFromRetained`（后者依赖 `retainedThinkingBoundary`，见 [`projection`]）。
//! - **`hydrateImages`**：`load()` 只解析文件并补出 `currentId`；把落盘资产读回内存条目是读侧
//!   投影的事，对写路径落盘的字节没有影响。
//!
//! # 逐字节对齐靠什么
//!
//! 会话文件是 `JSON.stringify(entry)` 一行行写出来的，差一个字节就是另一份文件：
//!
//! - [`json`]：自写的 `JSON.stringify` / `JSON.parse`——键序即插入序、数字按 `Number::toString`
//!   （`1e+21` / `0.000001`）、字符串按 UTF-16 码元（截断会劈开代理对）、`undefined` 在对象里
//!   整键消失。
//! - [`base64`]：`Buffer.from(data, "base64")` 的宽松解码（跳过非法字符、遇到 `=` 即停）。
//! - [`atomic`]：partial / readstate 的同目录 tmp + fsync + rename。
//! - [`env`]：条目 id 与时钟可注入——契约测试回放 Node 录下的同一串值。
//!
//! 契约：`meowcode-rs/fixtures/session/` + `scripts/rust-session-contract.mjs` +
//! `tests/contract.rs`。

/// `src/agent/atomic-json.ts` 的等价物：同目录 tmp + fsync + rename，以及 JSON 读取。
pub mod atomic;
/// `Buffer.from(data, "base64")` 的等价解码器。
pub mod base64;
/// 条目 id 与时钟（可注入）。
pub mod env;
pub mod error;
/// 与 `JSON.stringify` / `JSON.parse` 逐字节对齐的最小 JSON 层。
pub mod json;
/// `retainedThinkingBoundary`（`appendCompactionSummary` 用）。
pub mod projection;
/// `SessionStore` 本体。
pub mod store;

pub use env::{Clock, IdSource, RandomIds, SystemClock, entry_id_from_uuid};
pub use error::SessionError;
pub use json::{JsObject, JsString, JsValue, ParseError};
pub use store::{
    CreateOptions, PartialObserver, SessionStore, SessionWriteSpool, SpooledWrite, StoreEnv,
    SubagentSummary, new_entry_id,
};
