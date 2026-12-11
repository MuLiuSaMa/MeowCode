//! 错误类型：存储层沿用 Node 的「读不到就是没有、其余往上抛」，回滚层用
//! `RewindError` 的机器可读 code 对应 server 的 HTTP 状态。

use std::fmt;
use std::io;

/// 快照存储的错误（`snapshot-store.ts` 里会往上抛的那几类）。
#[derive(Debug)]
pub enum SnapshotError {
    Io(io::Error),
    Json(serde_json::Error),
    /// `journalFile` 的白名单校验失败：Node 抛 `new Error("Invalid journal id.")`。
    InvalidJournalId,
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SnapshotError::Io(error) => write!(formatter, "{error}"),
            SnapshotError::Json(error) => write!(formatter, "{error}"),
            SnapshotError::InvalidJournalId => write!(formatter, "Invalid journal id."),
        }
    }
}

impl std::error::Error for SnapshotError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SnapshotError::Io(error) => Some(error),
            SnapshotError::Json(error) => Some(error),
            SnapshotError::InvalidJournalId => None,
        }
    }
}

impl From<io::Error> for SnapshotError {
    fn from(error: io::Error) -> Self {
        SnapshotError::Io(error)
    }
}

impl From<serde_json::Error> for SnapshotError {
    fn from(error: serde_json::Error) -> Self {
        SnapshotError::Json(error)
    }
}

/// `RewindError.code`：server 按它映射 HTTP 状态与前端文案。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RewindErrorCode {
    CheckpointNotFound,
    NoSnapshot,
    CwdChanged,
    SnapshotExpired,
    NeedsForce,
    BlobMissing,
    ApplyFailed,
    DeriveFailed,
    NothingToUndo,
    UndoExpired,
}

impl RewindErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            RewindErrorCode::CheckpointNotFound => "checkpoint_not_found",
            RewindErrorCode::NoSnapshot => "no_snapshot",
            RewindErrorCode::CwdChanged => "cwd_changed",
            RewindErrorCode::SnapshotExpired => "snapshot_expired",
            RewindErrorCode::NeedsForce => "needs_force",
            RewindErrorCode::BlobMissing => "blob_missing",
            RewindErrorCode::ApplyFailed => "apply_failed",
            RewindErrorCode::DeriveFailed => "derive_failed",
            RewindErrorCode::NothingToUndo => "nothing_to_undo",
            RewindErrorCode::UndoExpired => "undo_expired",
        }
    }
}

/// `RewindError`：`code` 是契约；`Snapshot` 变体对应 Node 里非 `RewindError` 的异常
/// （server 统一映射成 500 `rewind_failed` / `undo_failed`）。
#[derive(Debug)]
pub enum RewindError {
    Code(RewindErrorCode, String),
    Snapshot(SnapshotError),
}

impl RewindError {
    pub fn code(code: RewindErrorCode, message: impl Into<String>) -> Self {
        RewindError::Code(code, message.into())
    }

    pub fn checkpoint_not_found() -> Self {
        RewindError::code(
            RewindErrorCode::CheckpointNotFound,
            "Checkpoint not found in this session.",
        )
    }

    pub fn no_snapshot() -> Self {
        RewindError::code(
            RewindErrorCode::NoSnapshot,
            "该检查点没有文件快照，无法回滚代码（可仅回滚对话）。",
        )
    }

    pub fn cwd_changed() -> Self {
        RewindError::code(
            RewindErrorCode::CwdChanged,
            "会话工作目录已变化，无法回滚代码（worktree 可能已切换）。",
        )
    }

    pub fn snapshot_expired() -> Self {
        RewindError::code(
            RewindErrorCode::SnapshotExpired,
            "该检查点的文件快照已过期，无法回滚代码。",
        )
    }

    pub fn needs_force_rewind() -> Self {
        RewindError::code(
            RewindErrorCode::NeedsForce,
            "存在被外部修改过的文件，需要确认覆盖后才能回滚。",
        )
    }

    pub fn needs_force_undo() -> Self {
        RewindError::code(
            RewindErrorCode::NeedsForce,
            "回滚后文件又被修改过，需要确认覆盖后才能撤销。",
        )
    }

    pub fn blob_missing(path: &str) -> Self {
        RewindError::code(
            RewindErrorCode::BlobMissing,
            format!("快照内容缺失：{path}"),
        )
    }

    pub fn apply_failed(message: impl Into<String>) -> Self {
        RewindError::code(RewindErrorCode::ApplyFailed, message)
    }

    pub fn derive_failed(message: impl Into<String>) -> Self {
        RewindError::code(RewindErrorCode::DeriveFailed, message)
    }

    pub fn nothing_to_undo() -> Self {
        RewindError::code(RewindErrorCode::NothingToUndo, "没有可撤销的回滚。")
    }

    pub fn undo_expired() -> Self {
        RewindError::code(
            RewindErrorCode::UndoExpired,
            "撤销窗口已过期（回滚前状态已清理）。",
        )
    }

    pub fn code_str(&self) -> Option<&'static str> {
        match self {
            RewindError::Code(code, _) => Some(code.as_str()),
            RewindError::Snapshot(_) => None,
        }
    }

    pub fn message(&self) -> String {
        match self {
            RewindError::Code(_, message) => message.clone(),
            RewindError::Snapshot(error) => error.to_string(),
        }
    }

    /// 把任意错误包成 Node 的 `apply_failed` / `derive_failed` 语义：
    /// 已经是 `RewindError` 的原样返回。
    pub fn wrap(code: RewindErrorCode, error: impl fmt::Display) -> Self {
        RewindError::code(code, error.to_string())
    }
}

impl fmt::Display for RewindError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RewindError::Code(_, message) => write!(formatter, "{message}"),
            RewindError::Snapshot(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for RewindError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            RewindError::Code(_, _) => None,
            RewindError::Snapshot(error) => Some(error),
        }
    }
}

impl From<SnapshotError> for RewindError {
    fn from(error: SnapshotError) -> Self {
        RewindError::Snapshot(error)
    }
}

impl From<io::Error> for RewindError {
    fn from(error: io::Error) -> Self {
        RewindError::Snapshot(SnapshotError::Io(error))
    }
}

impl From<serde_json::Error> for RewindError {
    fn from(error: serde_json::Error) -> Self {
        RewindError::Snapshot(SnapshotError::Json(error))
    }
}
