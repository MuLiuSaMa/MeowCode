//! `SessionStore` 的写路径：建会话、逐条追加、partial checkpoint、read coverage、落盘。
//!
//! 与 `src/agent/session-store.ts` 的对应关系：
//! - [`SessionStore::create`] ↔ `SessionStore.create`（头部行 + `wx` 建文件）；
//! - [`SessionStore::load`] ↔ `SessionStore.load`（解析既有文件、补出 `currentId`）；
//! - `append_*` 家族 ↔ `append*`（键序：`type, id, parentId, timestamp, ...input`）；
//! - `write_partial` / `read_partial` / `clear_partial` ↔ 中断回合的半截检查点；
//! - `save_read_coverage` / `load_read_coverage` ↔ 已读区间快照；
//! - `flush` / `close` ↔ `datasync` 与幂等关闭。
//!
//! **刻意不搬的三件事**（都写进 crate 文档，这里再点一次名）：
//! 1. `flushSessionIndex` / `scheduleIndexUpdate`：`index.json` 与 `.search/` 影子索引只有一个
//!    写者，归 `meow-store`。本 crate 追加条目时**不**触发任何索引更新，关闭时也**不**刷新索引。
//! 2. `snapshot-store.ts`：文件快照 blob、GC、rewind journal 留待后续批次。
//! 3. 读侧投影 getter（`messages` / `effectiveMessages` / `recentKeptMessages` / …）：读路径已在
//!    `meow-store`，这里只保留写路径真正读到的两处——`appendCompactionStarted` 的
//!    `messageIndex` 与 `appendCompactionSummary` 的 `thinkingKeepFromRetained`。
//!
//! Node 的写链是 promise 串行化（`writeChain`）；Rust 这边是 `&mut self`——编译期就串行，顺序
//! 与 Node 一致：id 在方法入口生成（Node 也是），`timestamp` 在真正写盘前生成。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::atomic::{ReadJsonError, read_json_file, write_json_atomic, write_text_atomic};
use crate::base64;
use crate::env::{Clock, IdSource, RandomIds, SystemClock};
use crate::error::SessionError;
use crate::json::{JsObject, JsString, JsValue};
use crate::projection::{read_property, retained_thinking_boundary};

/// `PARTIAL_MAX_CHARS`：partial checkpoint 的 content / reasoning 截断长度（UTF-16 码元）。
const PARTIAL_MAX_CHARS: usize = 64_000;
/// `TAIL_SCAN_CHUNK`：修复半行时向前扫描的块大小。
const TAIL_SCAN_CHUNK: u64 = 1_048_576;
/// 尾段超过 8MB 时只检查最后一段：合法的单行记录不会这么大。
const TAIL_VALIDATE_WINDOW: u64 = 8 * 1024 * 1024;

/// 旁路文件（partial checkpoint）写 / 删的观察者。
///
/// 只给契约测试用：生产路径不设置。设置后不改变落盘行为（仍是同目录 tmp + fsync + rename），
/// 只是把重命名后的最终路径与原文交给观察者——`scripts/rust-partial-contract.mjs` 录下的原文
/// 序列要靠它逐字节比对。
pub trait PartialObserver: Send + Sync {
    /// 一次成功的原子写：`path` 是目标文件，`bytes` 是落盘的原文（无结尾换行）。
    fn wrote(&self, path: &Path, bytes: &[u8]);
    /// 一次成功的删除（文件本来就不存在不算）。
    fn removed(&self, path: &Path);
}

/// 其它线程要往会话文件追加的条目（「代写槽」里的一项）。
///
/// 会话文件只有一个写者——持有 [`SessionStore`] 的线程。HTTP 线程要在回合运行中途追加
/// 排队条目时（Node 在事件循环上直接 `session.appendQueuedPrompt`），把条目放进
/// [`SessionWriteSpool`]，写者在自己的下一个安全点（下一次写会话文件 / 写 partial 之前）
/// 取出来落盘。条目的 `id` / `parentId` / `timestamp` 仍由写者的 [`StoreEnv`] 分配。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SpooledWrite {
    /// `appendQueuedPrompt(queueId, text)`。
    QueuedPrompt { queue_id: String, text: String },
    /// `appendQueuedPromptRemoved(queueId, reason)`。
    QueuedPromptRemoved { queue_id: String, reason: String },
    /// `appendContextNote(content, source)`：后台 job 退出等异步注记由其它线程投递。
    ContextNote { content: String, source: String },
}

/// 代写槽：其它线程投递、写者线程取走的条目队列（先进先出）。
#[derive(Clone, Default)]
pub struct SessionWriteSpool(std::sync::Arc<std::sync::Mutex<Vec<SpooledWrite>>>);

impl SessionWriteSpool {
    pub fn push(&self, write: SpooledWrite) {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(write);
    }

    /// 当前积压、还没落盘的条目（诊断与测试用）。
    pub fn pending(&self) -> Vec<SpooledWrite> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 取走当前积压的全部条目（保持投递顺序）。
    fn take_all(&self) -> Vec<SpooledWrite> {
        std::mem::take(
            &mut self
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }
}

/// `appendCheckpoint` 的快照回调：拿到 checkpointId，返回快照引用（`null` 视同没有）。
pub type SnapshotBuilder<'a> = &'a mut dyn FnMut(&str) -> Option<JsValue>;

/// 可注入的 id / 时钟。契约测试用脚本化的实现回放 Node 录下来的序列。
pub struct StoreEnv {
    pub ids: Box<dyn IdSource>,
    pub clock: Box<dyn Clock>,
}

impl Default for StoreEnv {
    fn default() -> Self {
        Self {
            ids: Box::new(RandomIds::default()),
            clock: Box::new(SystemClock),
        }
    }
}

impl StoreEnv {
    pub fn new(ids: Box<dyn IdSource>, clock: Box<dyn Clock>) -> Self {
        Self { ids, clock }
    }
}

/// `SessionStore.create` 的可选参数。字符串字段按**真值**决定写不写进头部（空串等于不写），
/// 只有 `id` 与 `createdAt` 是 `??` 语义（空串会照写）。
#[derive(Clone, Debug, Default)]
pub struct CreateOptions {
    pub id: Option<String>,
    pub created_at: Option<String>,
    pub parent_session_id: Option<String>,
    pub root_session_id: Option<String>,
    pub agent_kind: Option<String>,
    pub agent_type: Option<String>,
    pub forked_from: Option<String>,
    pub parent_call_id: Option<String>,
    pub description: Option<String>,
    pub worktree: Option<JsValue>,
    pub trace_id: Option<String>,
}

impl CreateOptions {
    /// 从一个 JS 对象构造（契约回放用）：字段缺失 / 非字符串一律当作没有。
    pub fn from_js(value: &JsValue) -> Self {
        let text = |key: &str| -> Option<String> {
            value
                .get(key)
                .and_then(JsValue::as_string)
                .and_then(JsString::to_utf8)
        };
        Self {
            id: text("id"),
            created_at: text("createdAt"),
            parent_session_id: text("parentSessionId"),
            root_session_id: text("rootSessionId"),
            agent_kind: text("agentKind"),
            agent_type: text("agentType"),
            forked_from: text("forkedFrom"),
            parent_call_id: text("parentCallId"),
            description: text("description"),
            worktree: value.get("worktree").cloned(),
            trace_id: text("traceId"),
        }
    }
}

/// 资产种类：只影响文件名前缀（`img-0` / `doc-0`），同一条消息的图片与文档不会互相覆盖。
#[derive(Clone, Copy)]
enum AssetKind {
    Image,
    Document,
}

/// `SessionStore`：一个会话文件的追加写句柄。
/// `session.subagents` 的一条（`SubagentSummary`）：只取 list 模式真正读到的字段。
#[derive(Debug, Clone, PartialEq)]
pub struct SubagentSummary {
    pub agent_id: String,
    pub call_id: String,
    pub description: String,
    pub status: String,
    pub started_at: String,
    pub agent_type: Option<String>,
    pub background: bool,
    pub ended_at: Option<String>,
    pub duration_ms: Option<f64>,
    pub error: Option<String>,
    pub stopped_at: Option<String>,
}

impl SubagentSummary {
    fn from_entry(entry: &JsValue) -> Option<Self> {
        let text = |key: &str| {
            entry
                .get(key)
                .and_then(|value| value.as_string())
                .map(|value| value.to_string_lossy())
        };
        Some(Self {
            agent_id: text("agentId")?,
            call_id: text("callId").unwrap_or_default(),
            description: text("description").unwrap_or_default(),
            status: text("status").unwrap_or_else(|| "running".to_owned()),
            started_at: text("startedAt").unwrap_or_default(),
            agent_type: text("agentType"),
            background: entry
                .get("background")
                .map(|value| value.is_truthy())
                .unwrap_or(false),
            ended_at: text("endedAt"),
            duration_ms: entry.get("durationMs").and_then(|value| match value {
                JsValue::Number(number) if number.is_finite() => Some(*number),
                _ => None,
            }),
            error: text("error"),
            stopped_at: text("stoppedAt"),
        })
    }
}

pub struct SessionStore {
    file_path: PathBuf,
    /// 内存条目。带内联资产的消息与落盘副本不同（图片只留内存），所以与文件不是同一份。
    entries: Vec<JsValue>,
    /// `currentId`：下一条记录的 `parentId`。`Null` 表示还没有任何非头部条目。
    current_id: JsValue,
    writer: Option<File>,
    closed: bool,
    env: StoreEnv,
    /// 只给契约测试用的旁路文件观察者（见 [`PartialObserver`]）。
    partial_observer: Option<std::sync::Arc<dyn PartialObserver>>,
    /// 其它线程代写的条目（见 [`SpooledWrite`]）；没设置时写入入口不多做任何事。
    write_spool: Option<SessionWriteSpool>,
    /// 代写槽排空中的标记：排空时追加的条目会再进写入入口，靠它防止递归与乱序。
    draining_write_spool: bool,
}

impl std::fmt::Debug for SessionStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionStore")
            .field("filePath", &self.file_path)
            .field("entries", &self.entries.len())
            .field("closed", &self.closed)
            .finish()
    }
}

impl SessionStore {
    /// `SessionStore.create`：写头部行（`wx`，绝不覆盖已有会话）。
    pub fn create(
        file_path: impl AsRef<Path>,
        cwd: &str,
        options: &CreateOptions,
    ) -> Result<Self, SessionError> {
        Self::create_with(file_path, cwd, options, StoreEnv::default())
    }

    pub fn create_with(
        file_path: impl AsRef<Path>,
        cwd: &str,
        options: &CreateOptions,
        mut env: StoreEnv,
    ) -> Result<Self, SessionError> {
        let file_path = file_path.as_ref().to_path_buf();
        let id = match &options.id {
            Some(id) => id.clone(),
            None => env.ids.next_uuid(),
        };
        let created_at = match &options.created_at {
            Some(value) => value.clone(),
            None => env.clock.now_iso(),
        };
        // path.resolve(cwd)：头部记的是绝对路径
        let resolved_cwd = meow_store::js::resolve_path(cwd).unwrap_or_else(|| cwd.to_owned());

        let mut header = JsObject::new();
        header.set("type", JsValue::from("session"));
        header.set("version", JsValue::number(2.0));
        header.set("id", JsValue::from(id));
        header.set("cwd", JsValue::from(resolved_cwd));
        header.set("createdAt", JsValue::from(created_at));
        if let Some(value) = truthy(&options.parent_session_id) {
            header.set("parentSessionId", JsValue::from(value));
        }
        // rootSessionId 缺省时退回 parentSessionId（普通会话与 spawn 子会话都没有）
        if let Some(value) = truthy(&options.root_session_id) {
            header.set("rootSessionId", JsValue::from(value));
        } else if let Some(value) = truthy(&options.parent_session_id) {
            header.set("rootSessionId", JsValue::from(value));
        }
        if let Some(value) = truthy(&options.agent_kind) {
            header.set("agentKind", JsValue::from(value));
        }
        if let Some(value) = truthy(&options.agent_type) {
            header.set("agentType", JsValue::from(value));
        }
        if let Some(value) = truthy(&options.forked_from) {
            header.set("forkedFrom", JsValue::from(value));
        }
        if let Some(value) = truthy(&options.parent_call_id) {
            header.set("parentCallId", JsValue::from(value));
        }
        if let Some(value) = truthy(&options.description) {
            header.set("description", JsValue::from(value));
        }
        if let Some(worktree) = options.worktree.as_ref().filter(|value| value.is_truthy()) {
            header.set("worktree", worktree.clone());
        }
        if let Some(value) = truthy(&options.trace_id) {
            header.set("traceId", JsValue::from(value));
        }

        let header = JsValue::Object(header);
        let store = Self {
            file_path,
            entries: vec![header.clone()],
            current_id: JsValue::Null,
            writer: None,
            closed: false,
            env,
            partial_observer: None,
            write_spool: None,
            draining_write_spool: false,
        };

        if let Some(directory) = store.file_path.parent() {
            fs::create_dir_all(directory).map_err(SessionError::io)?;
        }
        // wx：两个窗口 / 双击同时新建时绝不覆盖已有会话
        let mut handle = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&store.file_path)
            .map_err(SessionError::io)?;
        let line = format!("{}\n", stringify_entry(&header));
        handle
            .write_all(line.as_bytes())
            .map_err(SessionError::io)?;
        Ok(store)
    }

    /// `SessionStore.load`：逐行解析，坏行 / 空行跳过；首行不是会话头则报错。
    ///
    /// `hydrateImages` 没有搬：它只把落盘资产读回**内存**条目供读侧投影用，写路径不读消息体
    /// （除了 `appendCompactionSummary` 的 role / content），所以对落盘字节没有影响。
    pub fn load(file_path: impl AsRef<Path>) -> Result<Self, SessionError> {
        Self::load_with(file_path, StoreEnv::default())
    }

    pub fn load_with(file_path: impl AsRef<Path>, env: StoreEnv) -> Result<Self, SessionError> {
        let file_path = file_path.as_ref().to_path_buf();
        let bytes = fs::read(&file_path).map_err(SessionError::io)?;
        let content = String::from_utf8_lossy(&bytes);
        let mut entries = Vec::new();
        for line in split_lines(&content) {
            // 撕裂的最后一行由 writer 在首次 append 时修复；加载阶段只忽略
            if meow_store::js::is_blank_js(line) {
                continue;
            }
            if let Ok(entry) = JsValue::parse(line) {
                entries.push(entry);
            }
        }
        if !entries.first().is_some_and(is_session_entry) {
            return Err(SessionError::InvalidSessionFile(
                file_path.to_string_lossy().into_owned(),
            ));
        }

        let mut store = Self {
            file_path,
            entries,
            current_id: JsValue::Null,
            writer: None,
            closed: false,
            env,
            partial_observer: None,
            write_spool: None,
            draining_write_spool: false,
        };
        // currentId = 最后一条非头部条目的 id
        for entry in &store.entries {
            if !is_session_entry(entry) {
                store.current_id = entry.get("id").cloned().unwrap_or(JsValue::Undefined);
            }
        }
        Ok(store)
    }

    /// 挂上旁路文件观察者（契约测试用；生产路径不设置）。
    pub fn set_partial_observer(&mut self, observer: std::sync::Arc<dyn PartialObserver>) {
        self.partial_observer = Some(observer);
    }

    /// 挂上代写槽（见 [`SpooledWrite`]）。之后每次写会话文件 / 写 partial 之前，先把槽里
    /// 积压的条目按投递顺序落盘；会话线程在回合之外也可以主动调 [`Self::drain_write_spool`]。
    pub fn set_write_spool(&mut self, spool: SessionWriteSpool) {
        self.write_spool = Some(spool);
    }

    /// 当前挂着的代写槽（回合线程给工具执行器 / 后台 watcher 用）。
    pub fn write_spool(&self) -> Option<SessionWriteSpool> {
        self.write_spool.clone()
    }

    /// 把代写槽里积压的条目落盘。写失败的条目被丢弃并记日志——它们来自别的线程，
    /// 不该让正在跑的回合跟着失败（Node 的 `removeQueuedPrompt` / `editQueuedPrompt` 同样吞错）。
    pub fn drain_write_spool(&mut self) {
        if self.draining_write_spool {
            return;
        }
        let Some(spool) = self.write_spool.clone() else {
            return;
        };
        self.draining_write_spool = true;
        loop {
            let batch = spool.take_all();
            if batch.is_empty() {
                break;
            }
            for write in batch {
                let result = match write {
                    SpooledWrite::QueuedPrompt { queue_id, text } => {
                        self.append_queued_prompt(queue_id, text)
                    }
                    SpooledWrite::QueuedPromptRemoved { queue_id, reason } => {
                        self.append_queued_prompt_removed(queue_id, reason)
                    }
                    SpooledWrite::ContextNote { content, source } => {
                        self.append_context_note(content, source)
                    }
                };
                if let Err(error) = result {
                    eprintln!("[meowcode] dropped a spooled session write: {error}");
                }
            }
        }
        self.draining_write_spool = false;
    }

    pub fn file_path(&self) -> &Path {
        &self.file_path
    }

    /// 把磁盘上其他写者（设置路由等只开临时 [`SessionStore`] 的路由）追加的新条目并入内存，
    /// 保留内存里已带的富条目（图片 / 文档原文）。
    ///
    /// 返回补入的条数。会话 actor 跨回合持有同一个 store，若不合并会把外部写入的
    /// `session_settings`（模型 / 模式 / 权限）看不到。
    pub fn sync_from_disk(&mut self) -> Result<usize, SessionError> {
        if self.closed {
            return Ok(0);
        }
        let bytes = match fs::read(&self.file_path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(SessionError::io(error)),
        };
        let content = String::from_utf8_lossy(&bytes);
        let mut known: std::collections::HashSet<String> = self
            .entries
            .iter()
            .map(|entry| {
                entry
                    .get("id")
                    .and_then(JsValue::as_string)
                    .map(JsString::to_string_lossy)
                    .unwrap_or_else(|| stringify_entry(entry))
            })
            .collect();
        let mut merged = 0usize;
        let mut last_id: Option<JsValue> = None;
        for line in split_lines(&content) {
            if meow_store::js::is_blank_js(line) {
                continue;
            }
            let Ok(entry) = JsValue::parse(line) else {
                continue;
            };
            if is_session_entry(&entry) {
                continue;
            }
            // Node 加载时对每条非头部条目都无条件赋 `currentId = entry.id`：缺 id 的条目
            // （如 fixture 里手写的 `session_settings`）会把 currentId 变成 undefined，
            // 下一条新条目因此不带 `parentId`。这里必须覆盖，不能沿用上一条的 id。
            last_id = Some(entry.get("id").cloned().unwrap_or(JsValue::Undefined));
            let key = entry
                .get("id")
                .and_then(JsValue::as_string)
                .map(JsString::to_string_lossy)
                .unwrap_or_else(|| stringify_entry(&entry));
            if known.insert(key) {
                self.entries.push(entry);
                merged += 1;
            }
        }
        if let Some(id) = last_id {
            self.current_id = id;
        }
        Ok(merged)
    }

    /// 内存条目（追加顺序）。带内联资产的消息在这里保留了图片 / 文档，落盘副本里没有。
    /// `session.subagents`（`session-store.ts:1231`）：按 `agentId` 合并最后一条 `subagent` 条目。
    ///
    /// "running" 条目后面可能跟着同 id 的 finished 条目（后台子 Agent 起止各写一条），
    /// 后写的覆盖先写的；没有活跃注册表可查，「running 但已不在跑」由调用方判。
    pub fn subagents(&self) -> Vec<SubagentSummary> {
        let mut by_agent: Vec<SubagentSummary> = Vec::new();
        for entry in &self.entries {
            if entry
                .get("type")
                .and_then(|value| value.as_string())
                .map(|value| value.to_string_lossy())
                .as_deref()
                != Some("subagent")
            {
                continue;
            }
            let Some(summary) = SubagentSummary::from_entry(entry) else {
                continue;
            };
            match by_agent
                .iter_mut()
                .find(|item| item.agent_id == summary.agent_id)
            {
                Some(slot) => *slot = summary,
                None => by_agent.push(summary),
            }
        }
        by_agent
    }

    pub fn entries(&self) -> &[JsValue] {
        &self.entries
    }

    /// 下一条记录的 `parentId`。
    pub fn current_id(&self) -> &JsValue {
        &self.current_id
    }

    /// 会话头里的 id；头部缺失时是 `Session header is missing.`
    pub fn id(&self) -> Result<String, SessionError> {
        let header = self.header()?;
        Ok(header
            .get("id")
            .and_then(JsValue::as_string)
            .map(JsString::to_string_lossy)
            .unwrap_or_default())
    }

    fn header(&self) -> Result<&JsObject, SessionError> {
        self.entries
            .first()
            .filter(|entry| is_session_entry(entry))
            .and_then(JsValue::as_object)
            .ok_or(SessionError::HeaderMissing)
    }

    /// `message` 条目数：`appendCompactionStarted` / `appendCheckpoint` 的时间线位置。
    fn message_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| is_message_entry(entry))
            .count()
    }

    // ---- 追加 ----

    /// 追加一条记录：`build` 在真正写盘前调用（Node 是在写链里调用），`toMemory` 让内存副本与
    /// 落盘副本不一致（例如图片只留内存）。
    fn append_entry(
        &mut self,
        build: impl FnOnce(&mut Self) -> JsValue,
    ) -> Result<JsValue, SessionError> {
        self.append_entry_try(|store| Ok(build(store)))
    }

    /// 同 [`Self::append_entry`]，但 `build` 可以抛错——Node 的 `build` 也是在写链里跑的：
    /// 抛错时已经消耗掉的时间戳 / id 不退，entry 也不会落盘。
    fn append_entry_try(
        &mut self,
        build: impl FnOnce(&mut Self) -> Result<JsValue, SessionError>,
    ) -> Result<JsValue, SessionError> {
        if self.closed {
            return Err(SessionError::Closed);
        }
        self.drain_write_spool();
        let entry = build(self)?;
        let line = format!("{}\n", stringify_entry(&entry));
        self.ensure_writer()?
            .write_all(line.as_bytes())
            .map_err(SessionError::io)?;
        self.entries.push(entry.clone());
        if !is_session_entry(&entry) {
            self.current_id = entry.get("id").cloned().unwrap_or(JsValue::Undefined);
        }
        Ok(entry)
    }

    /// 同 [`Self::append_entry`]，但内存里放映射后的版本。
    fn append_entry_with_memory(
        &mut self,
        build: impl FnOnce(&mut Self) -> JsValue,
        to_memory: impl FnOnce(&JsValue) -> JsValue,
    ) -> Result<JsValue, SessionError> {
        if self.closed {
            return Err(SessionError::Closed);
        }
        self.drain_write_spool();
        let entry = build(self);
        let line = format!("{}\n", stringify_entry(&entry));
        self.ensure_writer()?
            .write_all(line.as_bytes())
            .map_err(SessionError::io)?;
        self.entries.push(to_memory(&entry));
        if !is_session_entry(&entry) {
            self.current_id = entry.get("id").cloned().unwrap_or(JsValue::Undefined);
        }
        Ok(entry)
    }

    /// 条目头部四个键：`type` / `id` / `parentId` / `timestamp`，顺序即落盘顺序。
    fn head(&mut self, kind: &str, id: &str) -> JsObject {
        let mut object = JsObject::new();
        object.set("type", JsValue::from(kind));
        object.set("id", JsValue::from(id));
        object.set("parentId", self.current_id.clone());
        object.set("timestamp", JsValue::from(self.env.clock.now_iso()));
        object
    }

    /// 追加一条对话消息；内联的图片 / 文档剥出去落到 `assets/`，JSONL 只留引用。
    pub fn append_message(&mut self, message: &JsValue) -> Result<String, SessionError> {
        let id = self.env.ids.next_entry_id();
        let (persisted, images, documents) = strip_message_assets(message);
        let has_assets = images.js_length() > 0 || documents.js_length() > 0;
        let image_refs = if images.js_length() > 0 {
            self.persist_assets(&id, &images, AssetKind::Image)
        } else {
            None
        };
        let document_refs = if documents.js_length() > 0 {
            self.persist_assets(&id, &documents, AssetKind::Document)
        } else {
            None
        };

        let entry_id = id.clone();
        let build = move |store: &mut Self| {
            let mut object = store.head("message", &entry_id);
            object.set("message", persisted.clone());
            if let Some(refs) = image_refs.clone() {
                object.set("imageRefs", JsValue::Array(refs));
            }
            if let Some(refs) = document_refs.clone() {
                object.set("documentRefs", JsValue::Array(refs));
            }
            JsValue::Object(object)
        };
        if has_assets {
            // 内存条目把图片 / 文档装回去：模型本轮与后续回合照常引用
            let memory_images = images.clone();
            let memory_documents = documents.clone();
            self.append_entry_with_memory(build, move |entry| {
                let mut object = entry.as_object().cloned().unwrap_or_default();
                let mut message = object
                    .get("message")
                    .and_then(JsValue::as_object)
                    .cloned()
                    .unwrap_or_default();
                if memory_images.js_length() > 0 {
                    message.set("images", memory_images.clone());
                }
                if memory_documents.js_length() > 0 {
                    message.set("documents", memory_documents.clone());
                }
                object.set("message", JsValue::Object(message));
                JsValue::Object(object)
            })?;
        } else {
            self.append_entry(build)?;
        }
        Ok(id)
    }

    /// 把内联资产写到 `sessions/assets/<sessionId>/`，返回相对 assets 根的引用。
    /// 任何失败都返回 `None`：消息照常落盘（无引用），资产仅本轮内存可用。
    fn persist_assets(
        &mut self,
        entry_id: &str,
        assets: &JsValue,
        kind: AssetKind,
    ) -> Option<Vec<JsValue>> {
        let session_id = self.id().ok()?;
        let directory = self
            .file_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("assets")
            .join(&session_id);
        fs::create_dir_all(&directory).ok()?;
        let JsValue::Array(items) = assets else {
            // 字符串之类的「有 length」的值：Node 在 Buffer.from(undefined) 上抛错，被吞成无引用
            return None;
        };

        let mut refs = Vec::with_capacity(items.len());
        for (index, asset) in items.iter().enumerate() {
            let mime = read_property(asset, "mimeType").ok()?;
            let extension = mime
                .as_string()
                .and_then(JsString::to_utf8)
                .and_then(|mime| asset_extension(&mime).map(str::to_owned))
                .unwrap_or_else(|| ".bin".to_owned());
            let data = read_property(asset, "data").ok()?;
            let data = data.as_string()?.to_utf8()?;
            let bytes = base64::decode(&data);
            // entryId 全局唯一 ⇒ 文件名不会撞；全小写规避 Windows 大小写歧义。
            // 图片沿用历史命名（-0 / -1），文档加 doc 前缀避免与同条消息的图片重名。
            let prefix = match kind {
                AssetKind::Image => "-",
                AssetKind::Document => "-doc",
            };
            let file_name = format!(
                "{}{prefix}{index}{extension}",
                meow_store::js::to_lower_js(entry_id)
            );
            fs::write(directory.join(&file_name), bytes).ok()?;

            let mut reference = JsObject::new();
            reference.set("file", JsValue::from(format!("{session_id}/{file_name}")));
            reference.set("mimeType", mime.clone());
            let name = read_property(asset, "name").ok()?;
            if name.is_truthy() {
                reference.set("name", name);
            }
            refs.push(JsValue::Object(reference));
        }
        Some(refs)
    }

    pub fn append_turn_start(&mut self, input: &JsValue) -> Result<String, SessionError> {
        self.append_spread("turn_start", input)
    }

    pub fn append_turn_end(&mut self, input: &JsValue) -> Result<String, SessionError> {
        self.append_spread("turn_end", input)
    }

    pub fn append_tool_call_started(&mut self, input: &JsValue) -> Result<String, SessionError> {
        self.append_spread("tool_call_started", input)
    }

    pub fn append_approval_requested(&mut self, input: &JsValue) -> Result<String, SessionError> {
        self.append_spread("approval_requested", input)
    }

    pub fn append_approval(
        &mut self,
        call_id: impl Into<JsString>,
        tool: impl Into<JsString>,
        input: &JsValue,
        approved: bool,
        options: &JsValue,
    ) -> Result<String, SessionError> {
        let id = self.env.ids.next_entry_id();
        let entry_id = id.clone();
        let input = input.clone();
        let options = options.clone();
        let call_id = call_id.into();
        let tool = tool.into();
        self.append_entry(move |store| {
            let mut object = store.head("approval", &entry_id);
            object.set("callId", JsValue::String(call_id.clone()));
            object.set("tool", JsValue::String(tool.clone()));
            object.set("input", input.clone());
            object.set("approved", JsValue::Bool(approved));
            // turnId / reason 按真值决定写不写
            if let Some(turn_id) = options.get("turnId").filter(|value| value.is_truthy()) {
                object.set("turnId", turn_id.clone());
            }
            if let Some(reason) = options.get("reason").filter(|value| value.is_truthy()) {
                object.set("reason", reason.clone());
            }
            JsValue::Object(object)
        })?;
        Ok(id)
    }

    pub fn append_queued_prompt(
        &mut self,
        queue_id: impl Into<JsString>,
        text: impl Into<JsString>,
    ) -> Result<String, SessionError> {
        self.append_fields(
            "queued_prompt",
            vec![("queueId", queue_id.into()), ("text", text.into())],
        )
    }

    pub fn append_queued_prompt_removed(
        &mut self,
        queue_id: impl Into<JsString>,
        reason: impl Into<JsString>,
    ) -> Result<String, SessionError> {
        self.append_fields(
            "queued_prompt_removed",
            vec![("queueId", queue_id.into()), ("reason", reason.into())],
        )
    }

    pub fn append_session_settings(&mut self, settings: &JsValue) -> Result<String, SessionError> {
        self.append_spread("session_settings", settings)
    }

    /// `appendCompactionStarted`：`messageIndex` 是**此刻**（写链排到这一条时）的 message 条目数。
    pub fn append_compaction_started(&mut self, input: &JsValue) -> Result<String, SessionError> {
        let id = self.env.ids.next_entry_id();
        let entry_id = id.clone();
        let input = input.clone();
        self.append_entry(move |store| {
            let mut object = store.head("compaction_started", &entry_id);
            spread_into(&mut object, &input);
            object.set(
                "messageIndex",
                JsValue::number(store.message_count() as f64),
            );
            JsValue::Object(object)
        })?;
        Ok(id)
    }

    pub fn append_compaction_end(&mut self, input: &JsValue) -> Result<String, SessionError> {
        self.append_spread("compaction_end", input)
    }

    pub fn append_compaction_quality(&mut self, input: &JsValue) -> Result<String, SessionError> {
        self.append_spread("compaction_quality", input)
    }

    pub fn append_recovery(&mut self, actions: &JsValue) -> Result<String, SessionError> {
        let id = self.env.ids.next_entry_id();
        let entry_id = id.clone();
        let actions = actions.clone();
        self.append_entry(move |store| {
            let mut object = store.head("recovery", &entry_id);
            object.set("actions", actions.clone());
            JsValue::Object(object)
        })?;
        Ok(id)
    }

    pub fn append_title(&mut self, title: impl Into<JsString>) -> Result<String, SessionError> {
        self.append_fields("title", vec![("title", title.into())])
    }

    /// `appendFileChange`：path 为工作区相对路径，diff 为统一 diff 文本。
    pub fn append_file_change(
        &mut self,
        file_path: impl Into<JsString>,
        operation: impl Into<JsString>,
        diff: impl Into<JsString>,
    ) -> Result<String, SessionError> {
        self.append_fields(
            "file_change",
            vec![
                ("path", file_path.into()),
                ("operation", operation.into()),
                ("diff", diff.into()),
            ],
        )
    }

    /// `appendCheckpoint`：先拿 id 与时间戳，再让 `build_snapshot` 落快照索引，最后才写 entry——
    /// 顺序反了会留下指向不存在文件的引用。返回的检查点对象键序与 Node 一致。
    pub fn append_checkpoint(
        &mut self,
        input: &JsValue,
        build_snapshot: Option<SnapshotBuilder<'_>>,
    ) -> Result<JsValue, SessionError> {
        let id = self.env.ids.next_entry_id();
        let timestamp = self.env.clock.now_iso();
        let snapshot = build_snapshot.and_then(|build| build(&id));

        let entry_id = id.clone();
        let timestamp_for_entry = timestamp.clone();
        let input_for_entry = input.clone();
        let snapshot_for_entry = snapshot.clone();
        self.append_entry(move |store| {
            let mut object = JsObject::new();
            object.set("type", JsValue::from("checkpoint"));
            object.set("id", JsValue::from(entry_id.clone()));
            object.set("parentId", store.current_id.clone());
            object.set("timestamp", JsValue::from(timestamp_for_entry.clone()));
            spread_into(&mut object, &input_for_entry);
            if let Some(snapshot) = snapshot_for_entry.clone() {
                object.set("snapshot", snapshot);
            }
            JsValue::Object(object)
        })?;

        // 检查点条目在末尾：此前全部 message 条目就是它的时间线位置
        let message_index = self.message_count();
        let mut result = JsObject::new();
        result.set("id", JsValue::from(id));
        result.set("timestamp", JsValue::from(timestamp));
        if let Some(label) = input.get("label").filter(|value| value.is_truthy()) {
            result.set("label", label.clone());
        }
        result.set(
            "auto",
            input.get("auto").cloned().unwrap_or(JsValue::Undefined),
        );
        if let Some(turn_id) = input.get("turnId").filter(|value| value.is_truthy()) {
            result.set("turnId", turn_id.clone());
        }
        result.set(
            "fileChanges",
            input
                .get("fileChanges")
                .cloned()
                .unwrap_or(JsValue::Undefined),
        );
        result.set("messageIndex", JsValue::number(message_index as f64));
        if let Some(snapshot) = snapshot.clone() {
            result.set("snapshot", snapshot);
        }
        result.set("hasSnapshot", JsValue::Bool(snapshot.is_some()));
        // snapshot?.count ?? 0
        let file_count = snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.get("count"))
            .map(|count| count.nullish_or(&JsValue::number(0.0)).clone())
            .unwrap_or_else(|| JsValue::number(0.0));
        result.set("fileCount", file_count);
        Ok(JsValue::Object(result))
    }

    pub fn append_rewind(&mut self, input: &JsValue) -> Result<String, SessionError> {
        self.append_spread("rewind", input)
    }

    pub fn append_plan(
        &mut self,
        steps: &JsValue,
        explanation: Option<JsString>,
    ) -> Result<String, SessionError> {
        let id = self.env.ids.next_entry_id();
        let entry_id = id.clone();
        let steps = steps.clone();
        self.append_entry(move |store| {
            let mut object = store.head("plan", &entry_id);
            object.set("steps", steps.clone());
            // 空串是假值：键不出现
            if let Some(explanation) = explanation.clone().filter(|text| !text.is_empty()) {
                object.set("explanation", JsValue::String(explanation));
            }
            JsValue::Object(object)
        })?;
        Ok(id)
    }

    pub fn append_usage(&mut self, usage: &JsValue) -> Result<String, SessionError> {
        self.append_spread("usage", usage)
    }

    pub fn append_metrics(&mut self, metrics: &JsValue) -> Result<String, SessionError> {
        self.append_spread("metrics", metrics)
    }

    /// `appendCompactionSummary`：压缩边界是唯一可以安全改写历史的时刻，切点在此刻冻结。
    pub fn append_compaction_summary(
        &mut self,
        summary: impl Into<JsString>,
        keep_recent_messages: f64,
    ) -> Result<String, SessionError> {
        let id = self.env.ids.next_entry_id();
        let mut retained: Vec<JsValue> = Vec::new();
        if keep_recent_messages > 0.0 {
            for entry in &self.entries {
                if is_message_entry(entry) {
                    retained.push(entry.get("message").cloned().unwrap_or(JsValue::Undefined));
                }
            }
            // splice(0, max(0, length - keep))：deleteCount 走 ToIntegerOrInfinity（向零取整）
            let delete = (retained.len() as f64 - keep_recent_messages).max(0.0) as usize;
            retained.drain(..delete.min(retained.len()));
        }
        let thinking_keep_from_retained = retained_thinking_boundary(&retained)?;

        let entry_id = id.clone();
        let summary = summary.into();
        self.append_entry(move |store| {
            let mut object = store.head("compaction_summary", &entry_id);
            object.set("summary", JsValue::String(summary.clone()));
            if keep_recent_messages > 0.0 {
                object.set("keepRecentMessages", JsValue::number(keep_recent_messages));
            }
            if thinking_keep_from_retained > 0 {
                object.set(
                    "thinkingKeepFromRetained",
                    JsValue::number(thinking_keep_from_retained as f64),
                );
            }
            JsValue::Object(object)
        })?;
        Ok(id)
    }

    pub fn append_native_compaction(
        &mut self,
        summary: impl Into<JsString>,
        native: &JsValue,
    ) -> Result<String, SessionError> {
        let id = self.env.ids.next_entry_id();
        let entry_id = id.clone();
        let native = native.clone();
        let summary = summary.into();
        self.append_entry(move |store| {
            let mut object = store.head("native_compaction", &entry_id);
            object.set("summary", JsValue::String(summary.clone()));
            object.set("native", native.clone());
            JsValue::Object(object)
        })?;
        Ok(id)
    }

    /// `appendToolDigests`：只收 `callId` 与 `digest` 都为真值的条目；读到 `null` 抛 TypeError。
    ///
    /// id 先于过滤生成：Node 也是先 `newEntryId()`，过滤在写链里才跑——抛错的那一次调用照样
    /// 消耗掉一个 id，后续条目的编号因此对得上。
    pub fn append_tool_digests(&mut self, digests: &JsValue) -> Result<String, SessionError> {
        let id = self.env.ids.next_entry_id();
        let entry_id = id.clone();
        let digests = digests.clone();
        // 过滤在 entry 字面量里跑：Node 先求 timestamp 再求 digests.filter——抛错的那一步照样
        // 消耗一个时间戳，entry 不落盘。
        self.append_entry_try(move |store| {
            let mut object = store.head("tool_digest", &entry_id);
            let filtered = match &digests {
                JsValue::Array(items) => {
                    let mut kept = Vec::new();
                    for item in items {
                        let call_id = read_property(item, "callId")?;
                        let digest = read_property(item, "digest")?;
                        if call_id.is_truthy() && digest.is_truthy() {
                            kept.push(item.clone());
                        }
                    }
                    JsValue::Array(kept)
                }
                _ => {
                    return Err(SessionError::TypeError(
                        "digests.filter is not a function".to_owned(),
                    ));
                }
            };
            object.set("digests", filtered);
            Ok(JsValue::Object(object))
        })?;
        Ok(id)
    }

    pub fn append_subagent(&mut self, input: &JsValue) -> Result<String, SessionError> {
        self.append_spread("subagent", input)
    }

    /// `appendContextNote`：注意键序是 `source` 在前、`content` 在后。
    pub fn append_context_note(
        &mut self,
        content: impl Into<JsString>,
        source: impl Into<JsString>,
    ) -> Result<String, SessionError> {
        self.append_fields(
            "context_note",
            vec![("source", source.into()), ("content", content.into())],
        )
    }

    pub fn append_admission(&mut self, input: &JsValue) -> Result<String, SessionError> {
        self.append_spread("admission", input)
    }

    pub fn append_gate_report(&mut self, input: &JsValue) -> Result<String, SessionError> {
        self.append_spread("gate_report", input)
    }

    pub fn append_child_result(&mut self, input: &JsValue) -> Result<String, SessionError> {
        self.append_spread("child_result", input)
    }

    /// 头部 + `...input` 展开（键序 = 入参对象的键序）。
    fn append_spread(&mut self, kind: &str, input: &JsValue) -> Result<String, SessionError> {
        let id = self.env.ids.next_entry_id();
        let entry_id = id.clone();
        let input = input.clone();
        self.append_entry(move |store| {
            let mut object = store.head(kind, &entry_id);
            spread_into(&mut object, &input);
            JsValue::Object(object)
        })?;
        Ok(id)
    }

    /// 头部 + 固定的字符串字段（键序即传入顺序）。
    fn append_fields(
        &mut self,
        kind: &str,
        fields: Vec<(&str, JsString)>,
    ) -> Result<String, SessionError> {
        let id = self.env.ids.next_entry_id();
        let entry_id = id.clone();
        let fields: Vec<(String, JsString)> = fields
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect();
        self.append_entry(move |store| {
            let mut object = store.head(kind, &entry_id);
            for (key, value) in &fields {
                object.set(key.clone(), JsValue::String(value.clone()));
            }
            JsValue::Object(object)
        })?;
        Ok(id)
    }

    // ---- partial checkpoint（中断回合的半截文本）----

    fn partial_file(&self) -> Result<PathBuf, SessionError> {
        Ok(self
            .file_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(".partial")
            .join(format!("{}.json", self.id()?)))
    }

    fn read_state_file(&self) -> Result<PathBuf, SessionError> {
        Ok(self
            .file_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(".readstate")
            .join(format!("{}.json", self.id()?)))
    }

    /// `writePartial`：content / reasoning 按 UTF-16 码元截到 64000；写失败不打断回合。
    ///
    /// 流式输出期间这是会话线程最频繁的落盘点（1s / 2KB 节流），所以也在这里排空代写槽：
    /// 回合运行中入队的排队条目最多等一个节流周期就进会话文件。
    pub fn write_partial(&mut self, input: &JsValue) -> Result<(), SessionError> {
        self.drain_write_spool();
        let turn_id = read_property(input, "turnId")?;
        let round = read_property(input, "round")?;
        let content = slice_partial(&read_property(input, "content")?, "input.content")?;

        let mut payload = JsObject::new();
        payload.set("turnId", turn_id);
        payload.set("round", round);
        payload.set("content", JsValue::String(content));
        let reasoning = read_property(input, "reasoning")?;
        if reasoning.is_truthy() {
            let sliced = slice_partial(&reasoning, "input.reasoning")?;
            payload.set("reasoning", JsValue::String(sliced));
        }
        payload.set("updatedAt", JsValue::from(self.env.clock.now_iso()));

        // 半截文本是尽力而为的检查点：路径算不出来 / 写失败都吞掉
        if let Ok(path) = self.partial_file() {
            let text = JsValue::Object(payload)
                .stringify()
                .unwrap_or_else(|| "undefined".to_owned());
            if write_text_atomic(&path, &text, &mut *self.env.ids).is_ok() {
                if let Some(observer) = self.partial_observer.clone() {
                    observer.wrote(&path, text.as_bytes());
                }
            }
        }
        Ok(())
    }

    /// `readPartial`：没有 / 损坏 / 形状不对都返回 `None`。
    pub fn read_partial(&self) -> Option<JsValue> {
        let path = self.partial_file().ok()?;
        let parsed = match read_json_file(&path) {
            Ok(Some(parsed)) => parsed,
            _ => return None,
        };
        let has_string = |key: &str| matches!(parsed.get(key), Some(JsValue::String(_)));
        if !has_string("turnId") || !has_string("content") {
            return None;
        }
        Some(parsed)
    }

    /// `clearPartial`：删掉 partial 文件；不存在不算错。
    pub fn clear_partial(&self) -> Result<(), SessionError> {
        let path = self.partial_file()?;
        match fs::remove_file(&path) {
            Ok(()) => {
                if let Some(observer) = self.partial_observer.clone() {
                    observer.removed(&path);
                }
                Ok(())
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(SessionError::io(error)),
        }
    }

    // ---- read coverage（已读区间快照）----

    /// `saveReadCoverage`：不是数组或空数组直接返回（不落盘）；写失败不影响对话。
    pub fn save_read_coverage(&mut self, snapshot: &JsValue) {
        let JsValue::Array(items) = snapshot else {
            return;
        };
        if items.is_empty() {
            return;
        }
        if let Ok(path) = self.read_state_file() {
            let _ = write_json_atomic(&path, snapshot, &mut *self.env.ids);
        }
    }

    /// `loadReadCoverage`：没有 / 损坏都返回 `None`（按「没读过」处理）。
    pub fn load_read_coverage(&self) -> Option<JsValue> {
        let path = self.read_state_file().ok()?;
        read_json_file(&path).unwrap_or_default()
    }

    // ---- 落盘 ----

    /// `flush`：把会话文件 datasync 到盘。
    pub fn flush(&mut self) -> Result<(), SessionError> {
        if let Some(writer) = self.writer.as_mut() {
            writer.sync_data().map_err(SessionError::io)?;
        }
        Ok(())
    }

    /// `close`：幂等，datasync 后释放句柄。**不刷新会话索引**——索引只有一个写者（`meow-store`）。
    pub fn close(&mut self) -> Result<(), SessionError> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        if let Some(writer) = self.writer.take() {
            writer.sync_data().map_err(SessionError::io)?;
            // drop 即 close；Node 那边的 `close().catch(() => undefined)` 同样不抛
        }
        Ok(())
    }

    fn ensure_writer(&mut self) -> Result<&mut File, SessionError> {
        if self.writer.is_none() {
            self.repair_tail()?;
            let handle = OpenOptions::new()
                .append(true)
                .create(true)
                .open(&self.file_path)
                .map_err(SessionError::io)?;
            self.writer = Some(handle);
        }
        Ok(self.writer.as_mut().expect("writer was just opened"))
    }

    /// 首次写入前修复崩溃留下的半行，避免新记录接在半行后面变成坏行。
    fn repair_tail(&mut self) -> Result<(), SessionError> {
        let size = match fs::metadata(&self.file_path) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(SessionError::io(error)),
        };
        if size == 0 {
            return Ok(());
        }

        let mut tail_start = 0u64;
        let mut scan_end = size;
        while scan_end > 0 {
            let start = scan_end.saturating_sub(TAIL_SCAN_CHUNK);
            let chunk = read_range(&self.file_path, start, scan_end)?;
            if let Some(newline) = chunk.iter().rposition(|byte| *byte == b'\n') {
                tail_start = start + newline as u64 + 1;
                break;
            }
            scan_end = start;
        }
        if tail_start >= size {
            // 文件以换行结束
            return Ok(());
        }

        let read_start = tail_start.max(size.saturating_sub(TAIL_VALIDATE_WINDOW));
        let tail_bytes = read_range(&self.file_path, read_start, size)?;
        let tail = String::from_utf8_lossy(&tail_bytes).into_owned();
        let trimmed = meow_store::js::trim_js(&tail);
        let valid = !trimmed.is_empty() && JsValue::parse(trimmed).is_ok();

        if valid {
            // 尾段是合法 JSON，只是缺换行：补一个换行就能接着追加
            let mut handle = OpenOptions::new()
                .append(true)
                .open(&self.file_path)
                .map_err(SessionError::io)?;
            handle.write_all(b"\n").map_err(SessionError::io)?;
            return Ok(());
        }

        if !trimmed.is_empty() {
            self.backup_broken_tail(&tail);
        }
        fs::File::options()
            .write(true)
            .open(&self.file_path)
            .and_then(|file| file.set_len(tail_start))
            .map_err(SessionError::io)
    }

    /// 备份失败不阻止修复。
    fn backup_broken_tail(&mut self, tail: &str) {
        let Some(directory) = self.file_path.parent() else {
            return;
        };
        let recovery = directory.join(".recovery");
        if fs::create_dir_all(&recovery).is_err() {
            return;
        }
        let stamp = self.env.clock.now_iso().replace([':', '.'], "-");
        let name = format!(
            "{}.{stamp}.partial",
            self.file_path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default()
        );
        let _ = fs::write(recovery.join(name), tail);
    }
}

/// `newEntryId()` 的独立版本（默认随机源）。
pub fn new_entry_id() -> String {
    let mut ids = RandomIds::default();
    ids.next_entry_id()
}

fn read_range(path: &Path, start: u64, end: u64) -> Result<Vec<u8>, SessionError> {
    let mut handle = File::open(path).map_err(SessionError::io)?;
    handle
        .seek(SeekFrom::Start(start))
        .map_err(SessionError::io)?;
    let length = end.saturating_sub(start) as usize;
    let mut buffer = vec![0u8; length];
    let mut filled = 0;
    while filled < length {
        match handle.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(SessionError::io(error)),
        }
    }
    buffer.truncate(filled);
    Ok(buffer)
}

/// `content.split(/\r?\n/)`：只按 `\n` 切，行尾的 `\r` 归给分隔符。
fn split_lines(content: &str) -> impl Iterator<Item = &str> {
    content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

fn stringify_entry(entry: &JsValue) -> String {
    // 模板字面量：`JSON.stringify` 给出 undefined 时落盘的是字面量 "undefined"
    entry.stringify().unwrap_or_else(|| "undefined".to_owned())
}

fn is_session_entry(entry: &JsValue) -> bool {
    matches!(
        entry.get("type"),
        Some(JsValue::String(kind)) if kind.to_utf8().as_deref() == Some("session")
    )
}

fn is_message_entry(entry: &JsValue) -> bool {
    matches!(
        entry.get("type"),
        Some(JsValue::String(kind)) if kind.to_utf8().as_deref() == Some("message")
    )
}

/// `ASSET_EXT_BY_MIME`：未知类型兜底 `.bin`（调用方处理）。
fn asset_extension(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some(".png"),
        "image/jpeg" => Some(".jpg"),
        "image/webp" => Some(".webp"),
        "image/gif" => Some(".gif"),
        "application/pdf" => Some(".pdf"),
        _ => None,
    }
}

/// `stripMessageAssets`：没有资产时原样返回同一份；否则把 `images` / `documents` 整键置
/// `undefined`（落盘时被丢弃）。
fn strip_message_assets(message: &JsValue) -> (JsValue, JsValue, JsValue) {
    let empty = JsValue::Array(Vec::new());
    let images = message
        .get("images")
        .map(|value| value.nullish_or(&empty).clone())
        .unwrap_or_else(|| empty.clone());
    let documents = message
        .get("documents")
        .map(|value| value.nullish_or(&empty).clone())
        .unwrap_or_else(|| empty.clone());
    if images.js_length() == 0 && documents.js_length() == 0 {
        return (message.clone(), empty.clone(), empty);
    }
    let mut stripped = message.as_object().cloned().unwrap_or_default();
    stripped.set("images", JsValue::Undefined);
    stripped.set("documents", JsValue::Undefined);
    (JsValue::Object(stripped), images, documents)
}

/// `input.content.slice(0, PARTIAL_MAX_CHARS)`：非字符串在 Node 里抛 TypeError。
fn slice_partial(value: &JsValue, path: &str) -> Result<JsString, SessionError> {
    match value {
        JsValue::String(text) => Ok(text.slice_to(PARTIAL_MAX_CHARS)),
        _ => Err(SessionError::TypeError(format!(
            "{path}.slice is not a function"
        ))),
    }
}

/// `{ ...target, ...source }`：对象按插入序展开，数组 / 字符串按下标展开，其余什么都不加。
fn spread_into(target: &mut JsObject, source: &JsValue) {
    match source {
        JsValue::Object(object) => {
            for (key, value) in object.iter() {
                target.set(key, value.clone());
            }
        }
        JsValue::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                target.set(index.to_string(), item.clone());
            }
        }
        JsValue::String(text) => {
            for (index, unit) in text.units().iter().enumerate() {
                target.set(
                    index.to_string(),
                    JsValue::String(JsString::new(vec![*unit])),
                );
            }
        }
        _ => {}
    }
}

/// `options.x ? { x } : {}`：空串是假值。
fn truthy(value: &Option<String>) -> Option<String> {
    value.clone().filter(|text| !text.is_empty())
}

/// `ReadJsonError` 到 `SessionError` 的桥（读 partial / readstate 的调用方自己吞掉错误）。
impl From<ReadJsonError> for SessionError {
    fn from(error: ReadJsonError) -> Self {
        match error {
            ReadJsonError::Io(source) => SessionError::io(source),
            ReadJsonError::Parse(error) => SessionError::TypeError(format!("SyntaxError: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scripted {
        uuids: Vec<String>,
        dates: Vec<String>,
    }

    impl IdSource for Scripted {
        fn next_uuid(&mut self) -> String {
            assert!(!self.uuids.is_empty(), "脚本化的 uuid 用完了");
            self.uuids.remove(0)
        }
    }

    impl Clock for Scripted {
        fn now_iso(&mut self) -> String {
            assert!(!self.dates.is_empty(), "脚本化的时间戳用完了");
            self.dates.remove(0)
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meow-session-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn env(uuids: &[&str], dates: &[&str]) -> StoreEnv {
        StoreEnv::new(
            Box::new(Scripted {
                uuids: uuids.iter().map(|value| (*value).to_owned()).collect(),
                dates: Vec::new(),
            }),
            Box::new(Scripted {
                uuids: Vec::new(),
                dates: dates.iter().map(|value| (*value).to_owned()).collect(),
            }),
        )
    }

    const UUID: &str = "00000001-0000-4000-8000-000000000000";
    const DATE: &str = "2026-01-01T00:00:00.000Z";

    #[test]
    fn create_writes_the_header_line_only() {
        let dir = temp_dir("create");
        let file = dir.join("sessions").join("s.jsonl");
        let options = CreateOptions {
            id: Some("contract-session".to_owned()),
            ..CreateOptions::default()
        };
        let store =
            SessionStore::create_with(&file, "D:/work", &options, env(&[], &[DATE])).unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            format!(
                "{{\"type\":\"session\",\"version\":2,\"id\":\"contract-session\",\"cwd\":\"D:\\\\work\",\"createdAt\":\"{DATE}\"}}\n"
            )
        );
        assert_eq!(store.current_id(), &JsValue::Null);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_entry_has_a_null_parent_and_later_ones_chain() {
        let dir = temp_dir("chain");
        let file = dir.join("s.jsonl");
        let options = CreateOptions {
            id: Some("s".to_owned()),
            ..CreateOptions::default()
        };
        let mut store = SessionStore::create_with(
            &file,
            "D:/work",
            &options,
            env(&[UUID, UUID], &[DATE, DATE, DATE]),
        )
        .unwrap();
        let first = store
            .append_title("一")
            .unwrap_or_else(|error| panic!("append_title: {error}"));
        assert_eq!(first, "0000000100004000");
        let _ = store.append_title("二").unwrap();
        let content = fs::read_to_string(&file).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert!(lines[1].contains("\"parentId\":null"), "{}", lines[1]);
        assert!(lines[2].contains("\"parentId\":\"0000000100004000\""));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_from_disk_merges_entries_written_by_other_stores() {
        let dir = temp_dir("sync");
        let file = dir.join("s.jsonl");
        let options = CreateOptions {
            id: Some("s".to_owned()),
            ..CreateOptions::default()
        };
        let mut first = SessionStore::create_with(
            &file,
            "D:/work",
            &options,
            env(&[UUID, UUID, UUID, UUID], &[DATE, DATE, DATE, DATE]),
        )
        .unwrap();
        first.append_title("一").unwrap();
        first.flush().unwrap();

        let mut second = SessionStore::load_with(
            &file,
            env(
                &["00000002-0000-4000-8000-000000000000"],
                &[DATE, DATE, DATE],
            ),
        )
        .unwrap();
        second.append_title("二").unwrap();
        second.close().unwrap();

        assert_eq!(first.sync_from_disk().unwrap(), 1);
        let entries = first.entries();
        assert_eq!(entries.len(), 3);
        assert!(
            entries
                .last()
                .unwrap()
                .stringify()
                .unwrap()
                .contains("\"title\":\"二\"")
        );
        // 再同步不会重复并入
        assert_eq!(first.sync_from_disk().unwrap(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn appending_after_close_is_rejected() {
        let dir = temp_dir("closed");
        let file = dir.join("s.jsonl");
        let options = CreateOptions {
            id: Some("s".to_owned()),
            ..CreateOptions::default()
        };
        // Node 也是先 newEntryId() 再进 appendEntry：关闭后的调用照样消耗一个 id
        let mut store =
            SessionStore::create_with(&file, "D:/work", &options, env(&[UUID], &[DATE])).unwrap();
        store.close().unwrap();
        store.close().unwrap();
        assert!(matches!(store.append_title("x"), Err(SessionError::Closed)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_torn_tail_is_backed_up_and_truncated() {
        let dir = temp_dir("torn");
        let file = dir.join("s.jsonl");
        fs::write(
            &file,
            "{\"type\":\"session\",\"version\":2,\"id\":\"s\",\"cwd\":\"D:\\\\w\",\"createdAt\":\"2026-01-01T00:00:00.000Z\"}\n{\"type\":\"title\",\"id\":\"a\"",
        )
        .unwrap();
        // 追加消耗 1 个 id + 1 个时间戳；修复半行时备份文件名再消耗 1 个时间戳
        let mut store = SessionStore::load_with(&file, env(&[UUID], &[DATE, DATE])).unwrap();
        store.append_title("新标题").unwrap();
        let content = fs::read_to_string(&file).unwrap();
        assert_eq!(content.lines().count(), 2);
        assert!(content.ends_with("\"title\":\"新标题\"}\n"));
        let recovery: Vec<String> = fs::read_dir(dir.join(".recovery"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(recovery.len(), 1);
        assert!(recovery[0].ends_with(".partial"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_valid_tail_without_a_newline_just_gets_one() {
        let dir = temp_dir("nonewline");
        let file = dir.join("s.jsonl");
        fs::write(
            &file,
            "{\"type\":\"session\",\"version\":2,\"id\":\"s\",\"cwd\":\"D:\\\\w\",\"createdAt\":\"2026-01-01T00:00:00.000Z\"}\n{\"type\":\"title\",\"id\":\"a\",\"title\":\"旧\"}",
        )
        .unwrap();
        let mut store = SessionStore::load_with(&file, env(&[UUID], &[DATE])).unwrap();
        store.append_title("新").unwrap();
        let content = fs::read_to_string(&file).unwrap();
        assert_eq!(content.lines().count(), 3);
        assert!(!dir.join(".recovery").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loading_rejects_a_file_whose_first_line_is_not_a_header() {
        let dir = temp_dir("badheader");
        let file = dir.join("s.jsonl");
        fs::write(&file, "{\"type\":\"title\",\"id\":\"a\"}\n").unwrap();
        let error = SessionStore::load(&file).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Invalid session file: {}", file.to_string_lossy())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_round_trip_truncates_by_utf16_units() {
        let dir = temp_dir("partial");
        let file = dir.join("s.jsonl");
        let options = CreateOptions {
            id: Some("s".to_owned()),
            ..CreateOptions::default()
        };
        let mut store =
            SessionStore::create_with(&file, "D:/work", &options, env(&[UUID], &[DATE, DATE]))
                .unwrap();
        let long: String = "a".repeat(64_001);
        let input = JsValue::parse(&format!(
            "{{\"turnId\":\"t1\",\"round\":2,\"content\":{}}}",
            JsValue::from(long).stringify().unwrap()
        ))
        .unwrap();
        store.write_partial(&input).unwrap();
        let parsed = store.read_partial().unwrap();
        assert_eq!(parsed.get("content").unwrap().js_length(), 64_000);
        assert_eq!(parsed.get("reasoning"), None, "没有 reasoning 时不写这个键");
        store.clear_partial().unwrap();
        // 删过再删：ENOENT 不算错
        store.clear_partial().unwrap();
        assert_eq!(store.read_partial(), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_coverage_ignores_empty_and_non_array_snapshots() {
        let dir = temp_dir("readstate");
        let file = dir.join("s.jsonl");
        let options = CreateOptions {
            id: Some("s".to_owned()),
            ..CreateOptions::default()
        };
        let mut store =
            SessionStore::create_with(&file, "D:/work", &options, env(&[UUID], &[DATE])).unwrap();
        store.save_read_coverage(&JsValue::Array(Vec::new()));
        store.save_read_coverage(&JsValue::from("不是数组"));
        assert!(!dir.join(".readstate").exists());
        assert_eq!(store.load_read_coverage(), None);

        let snapshot = JsValue::parse("[{\"path\":\"a.ts\",\"ranges\":[[1,2]]}]").unwrap();
        store.save_read_coverage(&snapshot);
        assert_eq!(
            store.load_read_coverage().unwrap().stringify().as_deref(),
            snapshot.stringify().as_deref()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn subagent_entries_collapse_to_the_last_state_per_agent() {
        let dir = temp_dir("subagents-getter");
        let file = dir.join("sessions").join("s.jsonl");
        let options = CreateOptions {
            id: Some("s".to_owned()),
            ..CreateOptions::default()
        };
        let mut store = SessionStore::create_with(
            &file,
            "D:/work",
            &options,
            env(&["u1", "u2", "u3"], &["d1", "d2", "d3"]),
        )
        .unwrap();
        let mut running = JsObject::new();
        running.set("agentId", JsValue::from("a-1"));
        running.set("callId", JsValue::from("call_1"));
        running.set("description", JsValue::from("scan"));
        running.set("status", JsValue::from("running"));
        running.set("startedAt", JsValue::from("2026-01-01T00:00:00.000Z"));
        store.append_subagent(&JsValue::Object(running)).unwrap();
        let mut finished = JsObject::new();
        finished.set("agentId", JsValue::from("a-1"));
        finished.set("callId", JsValue::from("call_1"));
        finished.set("description", JsValue::from("scan"));
        finished.set("status", JsValue::from("completed"));
        finished.set("startedAt", JsValue::from("2026-01-01T00:00:00.000Z"));
        finished.set("endedAt", JsValue::from("2026-01-01T00:00:05.000Z"));
        finished.set("durationMs", JsValue::number(5_000.0));
        store.append_subagent(&JsValue::Object(finished)).unwrap();

        let summaries = store.subagents();
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].agent_id, "a-1");
        assert_eq!(summaries[0].status, "completed");
        assert_eq!(summaries[0].duration_ms, Some(5_000.0));
        assert!(!summaries[0].background);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn messages_with_assets_write_files_and_keep_only_references() {
        let dir = temp_dir("assets");
        let file = dir.join("sessions").join("s.jsonl");
        let options = CreateOptions {
            id: Some("s".to_owned()),
            ..CreateOptions::default()
        };
        let mut store =
            SessionStore::create_with(&file, "D:/work", &options, env(&[UUID], &[DATE, DATE]))
                .unwrap();
        let message = JsValue::parse(
            "{\"role\":\"user\",\"content\":\"看图\",\"images\":[{\"data\":\"YWJj\",\"mimeType\":\"image/png\",\"name\":\"a.png\"}],\"documents\":[{\"data\":\"QUJD\",\"mimeType\":\"application/x-unknown\"}]}",
        )
        .unwrap();
        store.append_message(&message).unwrap();
        let content = fs::read_to_string(&file).unwrap();
        assert!(content.contains("\"imageRefs\":[{\"file\":\"s/0000000100004000-0.png\",\"mimeType\":\"image/png\",\"name\":\"a.png\"}]"));
        assert!(content.contains("\"documentRefs\":[{\"file\":\"s/0000000100004000-doc0.bin\",\"mimeType\":\"application/x-unknown\"}]"));
        assert!(!content.contains("\"images\""));
        // 内存条目把图片装回去了
        assert!(
            store.entries()[1]
                .get("message")
                .unwrap()
                .get("images")
                .is_some()
        );
        assert_eq!(
            fs::read(dir.join("sessions/assets/s/0000000100004000-0.png")).unwrap(),
            b"abc"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool_digests_filter_falsy_pairs_and_reject_null_items() {
        let dir = temp_dir("digests");
        let file = dir.join("s.jsonl");
        let options = CreateOptions {
            id: Some("s".to_owned()),
            ..CreateOptions::default()
        };
        let mut store = SessionStore::create_with(
            &file,
            "D:/work",
            &options,
            // 第三次调用抛错，但 timestamp 已经求过了：照样消耗一个时间戳
            env(&[UUID, UUID], &[DATE, DATE, DATE]),
        )
        .unwrap();
        let digests = JsValue::parse(
            "[{\"callId\":\"a\",\"digest\":\"d\"},{\"callId\":\"\",\"digest\":\"d\"},{\"callId\":\"b\",\"digest\":\"\"}]",
        )
        .unwrap();
        store.append_tool_digests(&digests).unwrap();
        let content = fs::read_to_string(&file).unwrap();
        assert!(content.contains("\"digests\":[{\"callId\":\"a\",\"digest\":\"d\"}]"));

        let error = store
            .append_tool_digests(&JsValue::Array(vec![JsValue::Null]))
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "TypeError: Cannot read properties of null (reading 'callId')"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
