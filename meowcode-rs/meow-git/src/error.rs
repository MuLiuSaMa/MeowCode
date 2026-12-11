//! 错误码与 stderr 分类（↔ `git.ts` 的 `GitErrorCode` / `classifyGitError`）。
//!
//! HTTP 状态映射留在 meow-server（Node 的 `GIT_ERROR_STATUS` 也在 server 层）：
//! 服务本身不关心对外状态码，只吐稳定的错误码与消息。

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitErrorCode {
    NotARepo,
    GitUnavailable,
    IdentityMissing,
    DirtyWorktree,
    AuthRequired,
    NetworkError,
    NoUpstream,
    BranchExists,
    Timeout,
    InvalidPath,
    TooManyPaths,
    GitFailed,
}

impl GitErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotARepo => "not_a_repo",
            Self::GitUnavailable => "git_unavailable",
            Self::IdentityMissing => "identity_missing",
            Self::DirtyWorktree => "dirty_worktree",
            Self::AuthRequired => "auth_required",
            Self::NetworkError => "network_error",
            Self::NoUpstream => "no_upstream",
            Self::BranchExists => "branch_exists",
            Self::Timeout => "timeout",
            Self::InvalidPath => "invalid_path",
            Self::TooManyPaths => "too_many_paths",
            Self::GitFailed => "git_failed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct GitError {
    pub code: GitErrorCode,
    pub message: String,
    /// stderr 尾部（Node 的 `GitError.detail`）：`commit` 的「没有东西可提交」判断要拼上它。
    pub detail: Option<String>,
}

impl GitError {
    pub fn new(code: GitErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
        }
    }

    pub fn with_detail(
        code: GitErrorCode,
        message: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            detail: Some(detail.into()),
        }
    }
}

impl fmt::Display for GitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for GitError {}

/// stderr 关键字 → 稳定错误码。顺序有讲究：先认「不是仓库」，再认凭据/网络，
/// 最后才是钩子/索引之类的通用失败（都落 `git_failed` 并带 stderr 尾部）。
pub fn classify(stderr: &str) -> GitErrorCode {
    let text = stderr.to_lowercase();
    if text.contains("not a git repository") {
        return GitErrorCode::NotARepo;
    }
    if text.contains("please tell me who you are") || text.contains("unable to auto-detect email") {
        return GitErrorCode::IdentityMissing;
    }
    if text.contains("authentication failed")
        || text.contains("could not read username")
        || text.contains("permission denied (publickey)")
        || text.contains("terminal prompts disabled")
    {
        return GitErrorCode::AuthRequired;
    }
    if text.contains("could not resolve host")
        || text.contains("could not read from remote repository")
        || text.contains("failed to connect")
        || text.contains("connection timed out")
        || text.contains("network is unreachable")
    {
        return GitErrorCode::NetworkError;
    }
    if text.contains("no upstream branch") || text.contains("has no upstream branch") {
        return GitErrorCode::NoUpstream;
    }
    if text.contains("already exists") && text.contains("branch") {
        return GitErrorCode::BranchExists;
    }
    if text.contains("your local changes")
        || text.contains("would be overwritten")
        || text.contains("please commit your changes or stash them")
    {
        return GitErrorCode::DirtyWorktree;
    }
    GitErrorCode::GitFailed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_order_prefers_not_a_repo_over_everything_else() {
        assert_eq!(
            classify("fatal: not a git repository (or any of the parent directories): .git"),
            GitErrorCode::NotARepo
        );
        assert_eq!(
            classify("fatal: a branch named 'x' already exists"),
            GitErrorCode::BranchExists
        );
        assert_eq!(
            classify("error: Your local changes to the following files would be overwritten"),
            GitErrorCode::DirtyWorktree
        );
        assert_eq!(classify("fatal: something else"), GitErrorCode::GitFailed);
    }
}
