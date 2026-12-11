//! 写操作：暂存/取消/丢弃/提交/分支/远端/冲突（↔ `git.ts` 的写操作段）。
//!
//! 全部串行：并发 stage/commit 会抢 `.git/index.lock`，Node 用一条 Promise 链排队，
//! 这里用进程级互斥量。读操作**不进锁**——否则一个慢 `git status` 会堵住提交。
//!
//! 锁只包住真正跑 git 的段落：参数校验与路径归一在锁外（与 Node 的顺序一致）。

use std::collections::HashSet;
use std::sync::Mutex;

use serde_json::{Map, Value};

use meow_store::js::{trim_js, utf16_len};

use crate::error::{GitError, GitErrorCode};
use crate::exec::{RunOptions, argv, run_git};
use crate::paths::{
    assert_inside_workspace, invalid_path, is_valid_revision, normalize_repo_path, resolve_abs,
};
use crate::read::{has_head, lossy, resolve_root};
use crate::status::status_report;

/// 单次请求最多带多少条路径：几万个路径会顶爆 Windows 命令行长度上限。
const MAX_PATHS_PER_REQUEST: usize = 2_000;
/// commit 消息长度上限（JS 的 `String.length`，即 UTF-16 码元）。
const MAX_COMMIT_MESSAGE: usize = 8_000;
/// remote 输出的摘要上限。
const MAX_REMOTE_SUMMARY: usize = 2_000;

static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// 写操作串行（`withLock`）。锁被毒化不影响后续写：之前那次写要么落盘要么报错，
/// 都不会留下半截的索引。
pub(crate) fn with_lock<T>(work: impl FnOnce() -> Result<T, GitError>) -> Result<T, GitError> {
    let _guard = WRITE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    work()
}

fn paths_error() -> GitError {
    invalid_path("paths must be a non-empty array.")
}

/// `assertPathList`：非数组 / 空数组 → invalid_path；超限 → too_many_paths；
/// 非字符串元素按空串处理（随后会在 `normalizeRepoPath` 里报空路径）。
pub(crate) fn assert_path_list(raw: &Value) -> Result<Vec<String>, GitError> {
    let Some(items) = raw.as_array() else {
        return Err(paths_error());
    };
    if items.is_empty() {
        return Err(paths_error());
    }
    if items.len() > MAX_PATHS_PER_REQUEST {
        return Err(GitError::new(
            GitErrorCode::TooManyPaths,
            format!("At most {MAX_PATHS_PER_REQUEST} paths per request."),
        ));
    }
    Ok(items
        .iter()
        .map(|item| item.as_str().unwrap_or("").to_owned())
        .collect())
}

fn normalize_paths(root: &str, list: &[String]) -> Result<Vec<String>, GitError> {
    list.iter()
        .map(|item| normalize_repo_path(root, item, "path"))
        .collect()
}

pub(crate) fn stage(workspace: &str, paths: &Value) -> Result<(), GitError> {
    let list = assert_path_list(paths)?;
    let root = resolve_root(workspace)?;
    let normalized = normalize_paths(&root, &list)?;
    with_lock(|| {
        let mut args = argv(&["add", "--"]);
        args.extend(normalized);
        run_git(&root, &args, &RunOptions::write()).map(|_| ())
    })
}

/// 全部暂存。列表可能被 `MAX_STATUS_ENTRIES` 截断，不能拿前端手里的路径拼参数
/// （几万个路径会顶爆 Windows 命令行长度上限），直接让 git 自己走一遍仓库。
pub(crate) fn stage_all(workspace: &str) -> Result<(), GitError> {
    let root = resolve_root(workspace)?;
    with_lock(|| {
        run_git(
            &root,
            &argv(&["add", "-A", "--", "."]),
            &RunOptions::write(),
        )
        .map(|_| ())
    })
}

pub(crate) fn unstage(workspace: &str, paths: &Value) -> Result<(), GitError> {
    let list = assert_path_list(paths)?;
    let root = resolve_root(workspace)?;
    let normalized = normalize_paths(&root, &list)?;
    with_lock(|| {
        // 空仓库没有 HEAD：restore --staged 不可用，只能把索引里的条目移出
        if has_head(&root) {
            let mut args = argv(&["restore", "--staged", "--"]);
            args.extend(normalized);
            run_git(&root, &args, &RunOptions::write()).map(|_| ())
        } else {
            let mut args = argv(&["rm", "--cached", "-r", "--"]);
            args.extend(normalized);
            run_git(&root, &args, &RunOptions::write()).map(|_| ())
        }
    })
}

/// 全部取消暂存：把索引重置回 HEAD；空仓库没有 HEAD 时退回 `rm --cached`。
pub(crate) fn unstage_all(workspace: &str) -> Result<(), GitError> {
    let root = resolve_root(workspace)?;
    with_lock(|| {
        if has_head(&root) {
            return run_git(
                &root,
                &argv(&["reset", "--quiet", "HEAD", "--", "."]),
                &RunOptions::write(),
            )
            .map(|_| ());
        }
        match run_git(
            &root,
            &argv(&["rm", "--cached", "-r", "--quiet", "--", "."]),
            &RunOptions::write(),
        ) {
            Ok(_) => Ok(()),
            // 索引本来就是空的：git 会报 pathspec 不匹配，这里当成功处理
            Err(error)
                if error
                    .message
                    .to_lowercase()
                    .contains("did not match any files") =>
            {
                Ok(())
            }
            Err(error) => Err(error),
        }
    })
}

/// 丢弃改动：未跟踪文件直接删，已跟踪文件 `git restore`。返回丢弃的条数。
pub(crate) fn discard(workspace: &str, paths: &Value) -> Result<u64, GitError> {
    let list = assert_path_list(paths)?;
    let root = resolve_root(workspace)?;
    let mut normalized: Vec<String> = Vec::new();
    for item in &list {
        let relative = normalize_repo_path(&root, item, "path")?;
        // 破坏性操作只允许工作区内路径：工作区是子目录时不能悄悄丢掉看不见的改动
        assert_inside_workspace(&root, workspace, &relative)?;
        normalized.push(relative);
    }

    with_lock(|| {
        let report = status_report(workspace);
        let untracked: HashSet<String> = report.untracked.into_iter().collect();
        let mut discarded: u64 = 0;
        let mut tracked: Vec<String> = Vec::new();
        for relative in &normalized {
            if untracked.contains(relative) {
                // 目录 / 权限问题按 Node 的 `catch(() => undefined)` 处理：照样计数
                let _ = std::fs::remove_file(resolve_abs(&root, relative));
                discarded += 1;
            } else {
                tracked.push(relative.clone());
            }
        }
        if !tracked.is_empty() {
            let mut args = argv(&["restore", "--"]);
            args.extend(tracked.iter().cloned());
            run_git(&root, &args, &RunOptions::write())?;
            discarded += tracked.len() as u64;
        }
        Ok(discarded)
    })
}

/// 提交。消息走 stdin：避开 argv 长度与引号问题。
pub(crate) fn commit(workspace: &str, message: &str) -> Result<Value, GitError> {
    let root = resolve_root(workspace)?;
    let text = trim_js(message);
    if text.is_empty() {
        return Err(GitError::new(
            GitErrorCode::GitFailed,
            "Commit message must not be empty.",
        ));
    }
    if utf16_len(text) > MAX_COMMIT_MESSAGE {
        return Err(GitError::new(
            GitErrorCode::GitFailed,
            "Commit message is too long.",
        ));
    }
    let text = text.to_owned();

    with_lock(|| {
        let options = RunOptions {
            input: Some(text.clone()),
            ..RunOptions::commit()
        };
        if let Err(error) = run_git(&root, &argv(&["commit", "-F", "-"]), &options) {
            let combined = format!(
                "{} {}",
                error.message,
                error.detail.clone().unwrap_or_default()
            )
            .to_lowercase();
            if combined.contains("nothing to commit")
                || combined.contains("no changes added to commit")
                || combined.contains("empty commit")
            {
                return Err(GitError::new(
                    GitErrorCode::GitFailed,
                    "Nothing staged to commit.",
                ));
            }
            return Err(error);
        }
        let result = run_git(
            &root,
            &argv(&["log", "-1", "--format=%H%x00%h%x00%s"]),
            &RunOptions::read(),
        )?;
        let stdout = lossy(&result.stdout);
        let line = trim_js(&stdout);
        let mut parts = line.split('\0');
        let sha = parts.next().unwrap_or("").to_owned();
        let short = parts.next().unwrap_or("").to_owned();
        let subject = parts
            .next()
            .map(str::to_owned)
            .unwrap_or_else(|| text.split('\n').next().unwrap_or("").to_owned());

        let mut map = Map::new();
        map.insert("sha".to_owned(), Value::String(sha));
        map.insert("short".to_owned(), Value::String(short));
        map.insert("subject".to_owned(), Value::String(subject));
        Ok(Value::Object(map))
    })
}

pub(crate) fn create_branch(
    workspace: &str,
    name: &str,
    start_point: Option<&str>,
) -> Result<String, GitError> {
    let root = resolve_root(workspace)?;
    let branch = trim_js(name);
    if branch.is_empty() {
        return Err(GitError::new(
            GitErrorCode::GitFailed,
            "Branch name must not be empty.",
        ));
    }
    if run_git(
        &root,
        &argv(&["check-ref-format", "--branch", branch]),
        &RunOptions::read(),
    )
    .is_err()
    {
        return Err(GitError::new(
            GitErrorCode::GitFailed,
            format!("Invalid branch name: {branch}"),
        ));
    }
    let branch = branch.to_owned();
    let start = start_point
        .map(trim_js)
        .filter(|start| !start.is_empty())
        .map(str::to_owned);
    if let Some(start) = &start
        && !is_valid_revision(start)
    {
        return Err(invalid_path("startPoint is not a valid revision."));
    }

    with_lock(|| {
        let mut args = argv(&["switch", "-c", &branch]);
        if let Some(start) = &start {
            args.push(start.clone());
        }
        match run_git(&root, &args, &RunOptions::write()) {
            Ok(_) => Ok(branch.clone()),
            Err(error) => {
                // 老 git 没有 switch：回退 checkout（`args.slice(3)` 就是 startPoint）
                let message = error.message.to_lowercase();
                if message.contains("not a git command") || message.contains("unknown option") {
                    let mut fallback = argv(&["checkout", "-b", &branch]);
                    if let Some(start) = &start {
                        fallback.push(start.clone());
                    }
                    run_git(&root, &fallback, &RunOptions::write())?;
                    return Ok(branch.clone());
                }
                Err(error)
            }
        }
    })
}

pub(crate) fn switch_branch(
    workspace: &str,
    name: &str,
    force: bool,
    stash: bool,
) -> Result<String, GitError> {
    let root = resolve_root(workspace)?;
    let branch = trim_js(name);
    if branch.is_empty() {
        return Err(GitError::new(
            GitErrorCode::GitFailed,
            "Branch name must not be empty.",
        ));
    }
    let branch = branch.to_owned();

    with_lock(|| {
        if stash {
            let message = format!("meowcode: switch to {branch}");
            // 暂存失败（例如干净工作区没有东西可 stash）不阻断切换
            let _ = run_git(
                &root,
                &argv(&["stash", "push", "-u", "-m", &message]),
                &RunOptions::write(),
            );
        }
        let mut args = argv(&["switch"]);
        if force {
            args.push("--discard-changes".to_owned());
        }
        args.push(branch.clone());
        match run_git(&root, &args, &RunOptions::write()) {
            Ok(_) => Ok(branch.clone()),
            Err(error) => {
                let message = error.message.to_lowercase();
                if message.contains("not a git command") || message.contains("unknown option") {
                    let mut fallback = argv(&["checkout"]);
                    if force {
                        fallback.push("-f".to_owned());
                    }
                    fallback.push(branch.clone());
                    run_git(&root, &fallback, &RunOptions::write())?;
                    return Ok(branch.clone());
                }
                Err(error)
            }
        }
    })
}

/// JS 的 `str.slice(0, max)`：按 UTF-16 码元截断（不会切出半个星平面字符）。
fn truncate_utf16(text: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    for character in text.chars() {
        let width = character.len_utf16();
        if units + width > max_units {
            break;
        }
        out.push(character);
        units += width;
    }
    out
}

fn remote_summary(stdout: &[u8], stderr: &str, fallback: &str) -> String {
    let text = format!("{}{}", lossy(stdout), stderr);
    let trimmed = trim_js(&text);
    let sliced = truncate_utf16(trimmed, MAX_REMOTE_SUMMARY);
    if sliced.is_empty() {
        fallback.to_owned()
    } else {
        sliced
    }
}

/// `pull`：固定 `--ff-only`，分叉时直接报错，让用户自己决定 merge/rebase。
pub(crate) fn pull(workspace: &str) -> Result<String, GitError> {
    let root = resolve_root(workspace)?;
    with_lock(|| {
        let report = status_report(workspace);
        if report.upstream.is_none() {
            return Err(GitError::new(
                GitErrorCode::NoUpstream,
                "The current branch has no upstream branch.",
            ));
        }
        let result = run_git(&root, &argv(&["pull", "--ff-only"]), &RunOptions::remote())?;
        Ok(remote_summary(
            &result.stdout,
            &result.stderr,
            "Already up to date.",
        ))
    })
}

/// `push`：`force` 只允许带 lease 的强制推送，绝不裸 `--force`。
///
/// Node 的 `push()` 收了 `setUpstream` 却**从不使用**：没有上游时一律 `-u origin <branch>`。
/// 这里照实忽略，别自作聪明把它接上。
pub(crate) fn push(workspace: &str, force: bool) -> Result<String, GitError> {
    let root = resolve_root(workspace)?;
    with_lock(|| {
        let report = status_report(workspace);
        let mut args = argv(&["push"]);
        if force {
            args.push("--force-with-lease".to_owned());
        }
        if report.upstream.is_none() {
            let Some(branch) = report.branch else {
                return Err(GitError::new(
                    GitErrorCode::NoUpstream,
                    "Cannot push from a detached HEAD.",
                ));
            };
            // 没有 origin 时提前给明确错误，而不是让 git 报一段含糊的
            // "does not appear to be a git repository"
            let remote = run_git(
                &root,
                &argv(&["remote", "get-url", "origin"]),
                &RunOptions::read(),
            )
            .map(|result| trim_js(&lossy(&result.stdout)).to_owned())
            .unwrap_or_default();
            if remote.is_empty() {
                return Err(GitError::new(
                    GitErrorCode::NoUpstream,
                    "No 'origin' remote is configured for this repository.",
                ));
            }
            args.push("-u".to_owned());
            args.push("origin".to_owned());
            args.push(branch);
        }
        let result = run_git(&root, &args, &RunOptions::remote())?;
        Ok(remote_summary(&result.stdout, &result.stderr, "Pushed."))
    })
}

/// 冲突处理侧：`ours` / `theirs` 走 `checkout --ours/--theirs`，`mark` 只 `add`。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolveSide {
    Ours,
    Theirs,
    Mark,
    /// 请求体里的取值不是三种合法值（null/缺省由调用方折成 `Mark`）。
    Invalid,
}

impl ResolveSide {
    pub fn parse(value: &str) -> Self {
        match value {
            "ours" => Self::Ours,
            "theirs" => Self::Theirs,
            "mark" => Self::Mark,
            _ => Self::Invalid,
        }
    }
}

pub(crate) fn resolve_conflict(
    workspace: &str,
    path: &str,
    side: ResolveSide,
) -> Result<(), GitError> {
    let root = resolve_root(workspace)?;
    let relative = normalize_repo_path(&root, path, "path")?;
    assert_inside_workspace(&root, workspace, &relative)?;
    if side == ResolveSide::Invalid {
        return Err(invalid_path("side must be ours / theirs / mark."));
    }

    with_lock(|| {
        if side == ResolveSide::Mark {
            return run_git(
                &root,
                &argv(&["add", "--", &relative]),
                &RunOptions::write(),
            )
            .map(|_| ());
        }
        let flag = if side == ResolveSide::Ours {
            "--ours"
        } else {
            "--theirs"
        };
        run_git(
            &root,
            &argv(&["checkout", flag, "--", &relative]),
            &RunOptions::write(),
        )?;
        run_git(
            &root,
            &argv(&["add", "--", &relative]),
            &RunOptions::write(),
        )
        .map(|_| ())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_lists_follow_the_node_guards() {
        assert_eq!(
            assert_path_list(&Value::Null).unwrap_err().message,
            "paths must be a non-empty array."
        );
        assert_eq!(
            assert_path_list(&Value::Array(Vec::new()))
                .unwrap_err()
                .message,
            "paths must be a non-empty array."
        );
        assert_eq!(
            assert_path_list(&serde_json::json!(["a", 5])).unwrap(),
            vec!["a".to_owned(), String::new()]
        );
        let too_many = Value::Array(vec![Value::String("x".to_owned()); 2_001]);
        assert_eq!(
            assert_path_list(&too_many).unwrap_err().code,
            GitErrorCode::TooManyPaths
        );
    }

    #[test]
    fn remote_summaries_fall_back_when_git_is_silent() {
        assert_eq!(remote_summary(b"", "", "Pushed."), "Pushed.");
        assert_eq!(remote_summary(b" ok \n", "", "Pushed."), "ok");
    }

    #[test]
    fn resolve_sides_parse_strictly() {
        assert_eq!(ResolveSide::parse("ours"), ResolveSide::Ours);
        assert_eq!(ResolveSide::parse("theirs"), ResolveSide::Theirs);
        assert_eq!(ResolveSide::parse("mark"), ResolveSide::Mark);
        assert_eq!(ResolveSide::parse("both"), ResolveSide::Invalid);
    }
}
