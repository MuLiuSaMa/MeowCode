//! 快照 / 回滚的数据模型：键序、可选键与稀疏字段都按 Node 的对象字面量顺序落 JSON。
//!
//! `SnapshotFiles` 用 [`serde_json::Map`]（工作区启用了 `preserve_order`）：键序 = 首次
//! 观测顺序，回写 `base.json` / `state.json` / `index/<id>.json` 时逐字节一致。

use std::collections::BTreeSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// 超过单文件大小上限时不存 blob，索引里写这个哨兵值。
pub const SNAPSHOT_SKIPPED: &str = "__skipped";

/// 展示路径 → 内容 sha256；`null` 表示「该时刻文件不存在」。
///
/// 用 `Value` 存值是为了原样保留 `null` 与字符串；快照只会写这两种。
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(transparent)]
pub struct SnapshotFiles(Map<String, Value>);

impl SnapshotFiles {
    pub fn new() -> Self {
        Self(Map::new())
    }

    pub fn from_map(map: Map<String, Value>) -> Self {
        Self(map)
    }

    pub fn as_map(&self) -> &Map<String, Value> {
        &self.0
    }

    pub fn get(&self, path: &str) -> Option<&Value> {
        self.0.get(path)
    }

    pub fn contains_key(&self, path: &str) -> bool {
        self.0.contains_key(path)
    }

    /// `undefined` / `null` 的三态：外层 `None` = 路径不在索引里，
    /// `Some(None)` = 该时刻文件不存在，`Some(Some(sha))` = 内容哈希。
    pub fn sha(&self, path: &str) -> Option<Option<&str>> {
        self.0.get(path).map(|value| match value {
            Value::String(sha) => Some(sha.as_str()),
            _ => None,
        })
    }

    pub fn set_sha(&mut self, path: impl Into<String>, sha: Option<&str>) {
        let value = match sha {
            Some(sha) => Value::String(sha.to_owned()),
            None => Value::Null,
        };
        self.0.insert(path.into(), value);
    }

    pub fn remove(&mut self, path: &str) -> Option<Value> {
        self.0.remove(path)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn keys(&self) -> impl Iterator<Item = &String> {
        self.0.keys()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.0.iter()
    }

    pub fn to_value(&self) -> Value {
        Value::Object(self.0.clone())
    }
}

/// `buildTarget(index, base)`：索引优先，base 兜底（打点之后才第一次被碰过的路径回到碰之前）。
pub fn build_target(index: &SnapshotFiles, base: &SnapshotFiles) -> SnapshotFiles {
    let mut target = index.clone();
    for (path, value) in base.iter() {
        if !target.contains_key(path) {
            target.as_map_mut().insert(path.clone(), value.clone());
        }
    }
    target
}

impl SnapshotFiles {
    fn as_map_mut(&mut self) -> &mut Map<String, Value> {
        &mut self.0
    }

    /// 索引 / base 里所有可回收的 sha（`null` 与哨兵不算）。
    pub fn referenced_shas(&self) -> BTreeSet<String> {
        self.iter()
            .filter_map(|(_, value)| match value {
                Value::String(sha) if sha != SNAPSHOT_SKIPPED && is_sha256(sha) => {
                    Some(sha.clone())
                }
                _ => None,
            })
            .collect()
    }
}

/// `/^[0-9a-f]{64}$/`
pub fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// runtime 写前/写后捕获的目标：`path` 为展示路径（key），`file` 为绝对路径（读盘用）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotTarget {
    pub path: String,
    pub file: PathBuf,
}

/// 检查点指向的文件快照引用（键序即 Node 对象字面量顺序）。
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointSnapshotRef {
    /// 快照目录归属：派生会话沿用源会话的 ownerId，避免复制 blob。
    pub owner_id: String,
    /// 相对 `<sessionsDir>/snapshots/<ownerId>/`，形如 `index/<checkpointId>.json`。
    pub file: String,
    pub count: u64,
    pub bytes: u64,
    /// 打点时的绝对工作区根；回滚前校验 cwd 未变。
    pub cwd: String,
}

impl CheckpointSnapshotRef {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("快照引用只含可序列化字段")
    }
}

/// `journal/<rewindId>.json`：回滚前磁盘态清单（撤销回滚的数据源）。
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RewindJournal {
    pub version: u64,
    pub rewind_id: String,
    pub created_at: String,
    /// `both` / `conversation` / `code`。保持字符串，读到未知模式也不炸。
    pub mode: String,
    pub checkpoint_id: String,
    pub source_session_id: String,
    pub source_file_path: String,
    /// 逐文件：before = 回滚前内容（blob sha|null），after = 回滚目标（blob sha|null）。
    pub files: Vec<JournalFile>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct JournalFile {
    pub path: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

impl RewindJournal {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).expect("journal 只含可序列化字段")
    }
}

/// GC 只需要 journal 里被引用的两个 sha；字段缺失按 `null` 处理。
#[derive(Debug, Default, Deserialize)]
pub(crate) struct JournalProbe {
    #[serde(default)]
    pub files: Vec<JournalFileProbe>,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct JournalFileProbe {
    #[serde(default)]
    pub before: Option<String>,
    #[serde(default)]
    pub after: Option<String>,
}

/// 回滚模式。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RewindMode {
    Both,
    Conversation,
    Code,
}

impl RewindMode {
    pub fn as_str(self) -> &'static str {
        match self {
            RewindMode::Both => "both",
            RewindMode::Conversation => "conversation",
            RewindMode::Code => "code",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "both" => Some(RewindMode::Both),
            "conversation" => Some(RewindMode::Conversation),
            "code" => Some(RewindMode::Code),
            _ => None,
        }
    }
}

/// 会话条目里回滚引擎真正读到的字段。
#[derive(Clone, Debug, Deserialize, Default)]
pub struct SessionEntry {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub timestamp: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub snapshot: Option<CheckpointSnapshotRef>,
}

impl SessionEntry {
    pub fn header(id: &str) -> Self {
        Self {
            kind: "session".to_owned(),
            id: Some(id.to_owned()),
            ..Self::default()
        }
    }

    pub fn message() -> Self {
        Self {
            kind: "message".to_owned(),
            ..Self::default()
        }
    }

    pub fn checkpoint(
        id: &str,
        timestamp: &str,
        label: Option<&str>,
        snapshot: Option<CheckpointSnapshotRef>,
    ) -> Self {
        Self {
            kind: "checkpoint".to_owned(),
            id: Some(id.to_owned()),
            timestamp: Some(timestamp.to_owned()),
            label: label.filter(|value| !value.is_empty()).map(str::to_owned),
            snapshot,
        }
    }

    pub fn is_message(&self) -> bool {
        self.kind == "message"
    }
}

/// 会话 `lastRewind` 的视图（`appendRewind` 写入的那条 entry 的投影）。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RewindTrace {
    pub journal: String,
    pub checkpoint_id: String,
    pub mode: RewindMode,
    pub timestamp: String,
    pub file_count: u64,
    #[serde(default)]
    pub source_session_id: Option<String>,
}

/// 回滚引擎所需的最小会话视图；不依赖 `meow-session`。
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionView {
    pub id: String,
    pub file_path: String,
    pub cwd: String,
    #[serde(default)]
    pub entries: Vec<SessionEntry>,
    #[serde(default)]
    pub message_count: u64,
    #[serde(default)]
    pub last_rewind: Option<RewindTrace>,
}

impl SessionView {
    pub fn new(id: &str, file_path: &str, cwd: &str) -> Self {
        Self {
            id: id.to_owned(),
            file_path: file_path.to_owned(),
            cwd: cwd.to_owned(),
            entries: vec![SessionEntry::header(id)],
            message_count: 0,
            last_rewind: None,
        }
    }

    pub fn append_message(&mut self) {
        self.entries.push(SessionEntry::message());
        self.message_count += 1;
    }

    pub fn append_entry(&mut self, kind: &str) {
        self.entries.push(SessionEntry {
            kind: kind.to_owned(),
            ..SessionEntry::default()
        });
    }

    /// 检查点之前有多少条 message（与 Node 的 `cutEntryMessageCount` 同口径：
    /// 从下标 1 开始数——0 号是会话头）。
    pub(crate) fn message_index_before(&self, cut_index: usize) -> u64 {
        let mut count = 0;
        for entry in self.entries.iter().take(cut_index).skip(1) {
            if entry.is_message() {
                count += 1;
            }
        }
        count
    }
}

/// 单个文件的回滚动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileAction {
    Restore,
    Delete,
    Unchanged,
}

impl FileAction {
    pub fn as_str(self) -> &'static str {
        match self {
            FileAction::Restore => "restore",
            FileAction::Delete => "delete",
            FileAction::Unchanged => "unchanged",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Conflict {
    ModifiedOnDisk,
}

impl Conflict {
    pub fn as_str(self) -> &'static str {
        match self {
            Conflict::ModifiedOnDisk => "modified_on_disk",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipReason {
    TooLarge,
    OutsideWorkspace,
    Unreadable,
}

impl SkipReason {
    pub fn as_str(self) -> &'static str {
        match self {
            SkipReason::TooLarge => "too_large",
            SkipReason::OutsideWorkspace => "outside_workspace",
            SkipReason::Unreadable => "unreadable",
        }
    }
}

/// `RewindFileAction`。稀疏键的**顺序按分支**，和 Node 的对象字面量一致：
/// - restore: path, action, target, bytes, [added, removed, conflict]
/// - delete: path, action, bytes, target, [conflict]
/// - unchanged(keepNewFiles): path, action, bytes
/// - unchanged(too_large): path, action, skipped
/// - unchanged(conflict): path, action, conflict
#[derive(Clone, Debug, PartialEq)]
pub struct RewindFileAction {
    pub path: String,
    pub action: FileAction,
    pub added: Option<u64>,
    pub removed: Option<u64>,
    pub bytes: Option<u64>,
    /// 外层 `None` = 键不出现（unchanged）；`Some(None)` = `target: null`。
    pub target: Option<Option<String>>,
    pub conflict: Option<Conflict>,
    pub skipped: Option<SkipReason>,
    /// 仅 delete 分支用：`planUndo` 的对象字面量是 `target` 在 `bytes` 前，
    /// `planRewind` 是 `bytes` 在 `target` 前。键序本身是契约。
    pub target_before_bytes: bool,
}

impl RewindFileAction {
    pub fn unchanged(path: &str) -> Self {
        Self {
            path: path.to_owned(),
            action: FileAction::Unchanged,
            added: None,
            removed: None,
            bytes: None,
            target: None,
            conflict: None,
            skipped: None,
            target_before_bytes: false,
        }
    }

    pub fn unchanged_bytes(path: &str, bytes: u64) -> Self {
        Self {
            bytes: Some(bytes),
            ..Self::unchanged(path)
        }
    }

    pub fn unchanged_skipped(path: &str, reason: SkipReason) -> Self {
        Self {
            skipped: Some(reason),
            ..Self::unchanged(path)
        }
    }

    pub fn unchanged_conflict(path: &str, conflict: Conflict) -> Self {
        Self {
            conflict: Some(conflict),
            ..Self::unchanged(path)
        }
    }

    pub fn delete(path: &str, bytes: u64, conflict: Option<Conflict>) -> Self {
        Self {
            path: path.to_owned(),
            action: FileAction::Delete,
            added: None,
            removed: None,
            bytes: Some(bytes),
            target: Some(None),
            conflict,
            skipped: None,
            target_before_bytes: false,
        }
    }

    /// `planUndo` 的删除分支：Node 写的是 `{ path, action, target, bytes }`。
    pub fn delete_undo(path: &str, bytes: u64) -> Self {
        Self {
            target_before_bytes: true,
            ..Self::delete(path, bytes, None)
        }
    }

    pub fn restore(
        path: &str,
        target: &str,
        bytes: u64,
        added: Option<u64>,
        removed: Option<u64>,
        conflict: Option<Conflict>,
    ) -> Self {
        Self {
            path: path.to_owned(),
            action: FileAction::Restore,
            added,
            removed,
            bytes: Some(bytes),
            target: Some(Some(target.to_owned())),
            conflict,
            skipped: None,
            target_before_bytes: false,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("path".to_owned(), Value::String(self.path.clone()));
        object.insert(
            "action".to_owned(),
            Value::String(self.action.as_str().to_owned()),
        );
        match self.action {
            FileAction::Restore => {
                if let Some(target) = &self.target {
                    object.insert(
                        "target".to_owned(),
                        match target {
                            Some(sha) => Value::String(sha.clone()),
                            None => Value::Null,
                        },
                    );
                }
                if let Some(bytes) = self.bytes {
                    object.insert("bytes".to_owned(), Value::from(bytes));
                }
                if let Some(added) = self.added {
                    object.insert("added".to_owned(), Value::from(added));
                }
                if let Some(removed) = self.removed {
                    object.insert("removed".to_owned(), Value::from(removed));
                }
                if let Some(conflict) = self.conflict {
                    object.insert(
                        "conflict".to_owned(),
                        Value::String(conflict.as_str().to_owned()),
                    );
                }
            }
            FileAction::Delete => {
                if self.target_before_bytes {
                    object.insert("target".to_owned(), Value::Null);
                    if let Some(bytes) = self.bytes {
                        object.insert("bytes".to_owned(), Value::from(bytes));
                    }
                } else {
                    if let Some(bytes) = self.bytes {
                        object.insert("bytes".to_owned(), Value::from(bytes));
                    }
                    object.insert("target".to_owned(), Value::Null);
                }
                if let Some(conflict) = self.conflict {
                    object.insert(
                        "conflict".to_owned(),
                        Value::String(conflict.as_str().to_owned()),
                    );
                }
            }
            FileAction::Unchanged => {
                if let Some(skipped) = self.skipped {
                    object.insert(
                        "skipped".to_owned(),
                        Value::String(skipped.as_str().to_owned()),
                    );
                } else if let Some(bytes) = self.bytes {
                    object.insert("bytes".to_owned(), Value::from(bytes));
                } else if let Some(conflict) = self.conflict {
                    object.insert(
                        "conflict".to_owned(),
                        Value::String(conflict.as_str().to_owned()),
                    );
                }
            }
        }
        Value::Object(object)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SkipEntry {
    pub path: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanCheckpoint {
    pub id: String,
    pub label: Option<String>,
    pub timestamp: String,
    pub message_index: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConversationCounts {
    pub drop_messages: u64,
    pub total_messages: u64,
}

/// 回滚计划（`planRewind` 的返回值）。
#[derive(Clone, Debug, PartialEq)]
pub struct RewindPlan {
    pub plan_id: String,
    pub mode: RewindMode,
    pub checkpoint: PlanCheckpoint,
    pub cwd: String,
    pub files: Vec<RewindFileAction>,
    pub skipped: Vec<SkipEntry>,
    pub conversation: ConversationCounts,
    pub warnings: Vec<String>,
    pub requires_force: bool,
}

impl RewindPlan {
    pub fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("planId".to_owned(), Value::String(self.plan_id.clone()));
        object.insert(
            "mode".to_owned(),
            Value::String(self.mode.as_str().to_owned()),
        );
        let mut checkpoint = Map::new();
        checkpoint.insert("id".to_owned(), Value::String(self.checkpoint.id.clone()));
        if let Some(label) = &self.checkpoint.label {
            checkpoint.insert("label".to_owned(), Value::String(label.clone()));
        }
        checkpoint.insert(
            "timestamp".to_owned(),
            Value::String(self.checkpoint.timestamp.clone()),
        );
        checkpoint.insert(
            "messageIndex".to_owned(),
            Value::from(self.checkpoint.message_index),
        );
        object.insert("checkpoint".to_owned(), Value::Object(checkpoint));
        object.insert("cwd".to_owned(), Value::String(self.cwd.clone()));
        object.insert(
            "files".to_owned(),
            Value::Array(self.files.iter().map(RewindFileAction::to_value).collect()),
        );
        object.insert(
            "skipped".to_owned(),
            Value::Array(
                self.skipped
                    .iter()
                    .map(|entry| {
                        let mut item = Map::new();
                        item.insert("path".to_owned(), Value::String(entry.path.clone()));
                        item.insert("reason".to_owned(), Value::String(entry.reason.clone()));
                        Value::Object(item)
                    })
                    .collect(),
            ),
        );
        let mut conversation = Map::new();
        conversation.insert(
            "dropMessages".to_owned(),
            Value::from(self.conversation.drop_messages),
        );
        conversation.insert(
            "totalMessages".to_owned(),
            Value::from(self.conversation.total_messages),
        );
        object.insert("conversation".to_owned(), Value::Object(conversation));
        object.insert(
            "warnings".to_owned(),
            Value::Array(
                self.warnings
                    .iter()
                    .map(|warning| Value::String(warning.clone()))
                    .collect(),
            ),
        );
        object.insert("requiresForce".to_owned(), Value::Bool(self.requires_force));
        Value::Object(object)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(&self.to_value()).expect("计划只含可序列化字段")
    }
}

/// 撤销计划（`planUndo` 的 plan 部分）。
#[derive(Clone, Debug, PartialEq)]
pub struct UndoPlan {
    pub plan_id: String,
    pub files: Vec<RewindFileAction>,
    pub warnings: Vec<String>,
    pub requires_force: bool,
}

impl UndoPlan {
    pub fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("planId".to_owned(), Value::String(self.plan_id.clone()));
        object.insert(
            "files".to_owned(),
            Value::Array(self.files.iter().map(RewindFileAction::to_value).collect()),
        );
        object.insert(
            "warnings".to_owned(),
            Value::Array(
                self.warnings
                    .iter()
                    .map(|warning| Value::String(warning.clone()))
                    .collect(),
            ),
        );
        object.insert("requiresForce".to_owned(), Value::Bool(self.requires_force));
        Value::Object(object)
    }
}

/// `derive` 回调的返回值（both/conversation 派生出的新会话）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DerivedSession {
    pub id: String,
    pub file_path: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ApplyRewindResult {
    pub rewind_id: String,
    pub applied: u64,
    pub deleted: u64,
    pub entry_session_id: String,
    pub derived: Option<DerivedSession>,
}

impl ApplyRewindResult {
    pub fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("rewindId".to_owned(), Value::String(self.rewind_id.clone()));
        object.insert("applied".to_owned(), Value::from(self.applied));
        object.insert("deleted".to_owned(), Value::from(self.deleted));
        object.insert(
            "entrySessionId".to_owned(),
            Value::String(self.entry_session_id.clone()),
        );
        if let Some(derived) = &self.derived {
            let mut item = Map::new();
            item.insert("id".to_owned(), Value::String(derived.id.clone()));
            item.insert(
                "filePath".to_owned(),
                Value::String(derived.file_path.clone()),
            );
            object.insert("derived".to_owned(), Value::Object(item));
        }
        Value::Object(object)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApplyUndoResult {
    pub restored: u64,
    pub deleted: u64,
}

impl ApplyUndoResult {
    pub fn to_value(self) -> Value {
        let mut object = Map::new();
        object.insert("restored".to_owned(), Value::from(self.restored));
        object.insert("deleted".to_owned(), Value::from(self.deleted));
        Value::Object(object)
    }
}

/// `findUndoable` 的返回值。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoableRewind {
    pub rewind_id: String,
    pub checkpoint_id: String,
    pub mode: RewindMode,
    pub created_at: String,
    pub file_count: u64,
    pub source_session_id: String,
    pub source_file_path: String,
}

impl UndoableRewind {
    pub fn to_value(&self) -> Value {
        let mut object = Map::new();
        object.insert("rewindId".to_owned(), Value::String(self.rewind_id.clone()));
        object.insert(
            "checkpointId".to_owned(),
            Value::String(self.checkpoint_id.clone()),
        );
        object.insert(
            "mode".to_owned(),
            Value::String(self.mode.as_str().to_owned()),
        );
        object.insert(
            "createdAt".to_owned(),
            Value::String(self.created_at.clone()),
        );
        object.insert("fileCount".to_owned(), Value::from(self.file_count));
        object.insert(
            "sourceSessionId".to_owned(),
            Value::String(self.source_session_id.clone()),
        );
        object.insert(
            "sourceFilePath".to_owned(),
            Value::String(self.source_file_path.clone()),
        );
        Value::Object(object)
    }
}
