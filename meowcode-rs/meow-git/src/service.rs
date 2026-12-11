//! `GitService`：把工作区绑定到一组方法上（↔ `git.ts` 的 `createGitService`）。
//!
//! 每次请求按当前会话 cwd 新建一个（很轻，只有一个字符串）。保留独立的模块级函数便于
//! 单测直接传 workspace；这里只做转发，不加任何额外语义。

use serde_json::Value;

use crate::diff::DiffScope;
use crate::error::GitError;
use crate::write::ResolveSide;

pub struct GitService {
    workspace: String,
}

impl GitService {
    pub fn new(workspace: impl Into<String>) -> Self {
        Self {
            workspace: workspace.into(),
        }
    }

    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    /// 不是仓库时也返回 200 的空态（`isRepo:false`），从不抛错。
    pub fn status(&self) -> Value {
        crate::status::status_value(&self.workspace)
    }

    pub fn diff(
        &self,
        path: Option<&str>,
        scope: DiffScope,
        sha: Option<&str>,
    ) -> Result<Value, GitError> {
        crate::diff::get_diff(&self.workspace, path, scope, sha)
    }

    pub fn branches(&self) -> Result<Value, GitError> {
        crate::read::list_branches(&self.workspace)
    }

    pub fn log(&self, limit: f64, skip: f64) -> Result<Value, GitError> {
        crate::read::list_log(&self.workspace, limit, skip)
    }

    pub fn show_commit(&self, sha: &str) -> Result<Value, GitError> {
        crate::read::show_commit(&self.workspace, sha)
    }

    pub fn stage(&self, paths: &Value) -> Result<(), GitError> {
        crate::write::stage(&self.workspace, paths)
    }

    pub fn stage_all(&self) -> Result<(), GitError> {
        crate::write::stage_all(&self.workspace)
    }

    pub fn unstage(&self, paths: &Value) -> Result<(), GitError> {
        crate::write::unstage(&self.workspace, paths)
    }

    pub fn unstage_all(&self) -> Result<(), GitError> {
        crate::write::unstage_all(&self.workspace)
    }

    pub fn discard(&self, paths: &Value) -> Result<u64, GitError> {
        crate::write::discard(&self.workspace, paths)
    }

    pub fn commit(&self, message: &str) -> Result<Value, GitError> {
        crate::write::commit(&self.workspace, message)
    }

    pub fn create_branch(&self, name: &str, start_point: Option<&str>) -> Result<String, GitError> {
        crate::write::create_branch(&self.workspace, name, start_point)
    }

    pub fn switch_branch(&self, name: &str, force: bool, stash: bool) -> Result<String, GitError> {
        crate::write::switch_branch(&self.workspace, name, force, stash)
    }

    pub fn pull(&self) -> Result<String, GitError> {
        crate::write::pull(&self.workspace)
    }

    /// `set_upstream` 参数有意不接：Node 的 `push()` 收了它但从不使用（见 `write::push`）。
    pub fn push(&self, force: bool) -> Result<String, GitError> {
        crate::write::push(&self.workspace, force)
    }

    pub fn resolve(&self, path: &str, side: ResolveSide) -> Result<(), GitError> {
        crate::write::resolve_conflict(&self.workspace, path, side)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 工作区是一个不存在的目录：status 不抛错，读路由抛 not_a_repo。
    #[test]
    fn a_missing_workspace_is_not_a_repo_and_status_does_not_throw() {
        let service = GitService::new(
            std::env::temp_dir()
                .join("meow-git-missing-ws")
                .to_string_lossy(),
        );
        let status = service.status();
        assert_eq!(status["isRepo"], Value::Bool(false));
        assert_eq!(status["reason"], Value::String("not_a_repo".to_owned()));
        assert_eq!(
            service.branches().unwrap_err().code,
            crate::error::GitErrorCode::NotARepo
        );
    }
}
