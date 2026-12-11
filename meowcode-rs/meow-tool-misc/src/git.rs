//! `git` 工具（对齐 `src/agent/git-tools.ts` 的 `executeGitTool` 与 `src/git/git.ts`）。
//!
//! 所有 git 交互都走 [`meow_git`]：本模块只做「action 分发 + 输出整形 + 错误文案」。
//! 唯一自己跑 git 的地方是 `commit_context` —— `collectCommitContext` 不在 meow-git 的
//! 服务面上（它只服务提交信息生成），这里用同一个 [`run_git`] 执行器补上，语义与 Node 逐条对应。

use std::path::Path;

use meow_git::exec::{RunOptions, run_git};
use meow_git::{DiffScope, GitError, GitErrorCode, GitService, ResolveSide};
use serde_json::Value;

use crate::jsutil::{js_number, js_number_to_string, js_string_or_empty, trim_js};
use crate::result::ToolResult;

/// schema 里声明的 action 全集（`gitToolDefinition` 的 enum）。
pub const GIT_ACTIONS: [&str; 16] = [
    "status",
    "diff",
    "log",
    "branches",
    "stage",
    "unstage",
    "stage_all",
    "unstage_all",
    "discard",
    "commit",
    "branch_create",
    "branch_switch",
    "pull",
    "push",
    "resolve",
    "commit_context",
];

/// 改变仓库状态的 action：plan / read-only 模式拒绝，ask 模式审批。
pub const GIT_MUTATING_ACTIONS: [&str; 11] = [
    "stage",
    "unstage",
    "stage_all",
    "unstage_all",
    "discard",
    "commit",
    "branch_create",
    "branch_switch",
    "pull",
    "push",
    "resolve",
];

/// 不可逆或影响远端：无论审批模式都必须弹一次审批。
pub const GIT_FORCE_APPROVAL_ACTIONS: [&str; 3] = ["discard", "push", "pull"];

/// `gitActionOf`：只有对象上的字符串 `action` 算数；数组在 JS 里也是对象但没有 `action`。
pub fn git_action_of(input: &Value) -> String {
    match input {
        Value::Object(map) => map
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    }
}

pub fn is_mutating_git_action(input: &Value) -> bool {
    GIT_MUTATING_ACTIONS.contains(&git_action_of(input).as_str())
}

pub fn is_force_approval_git_action(input: &Value) -> bool {
    GIT_FORCE_APPROVAL_ACTIONS.contains(&git_action_of(input).as_str())
}

/// `str(input, key)`：`typeof input[key] === "string" ? input[key] : ""`。
fn str_field(input: &Value, key: &str) -> String {
    input
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn ok(output: impl Into<String>) -> ToolResult {
    ToolResult::ok_first(output, true)
}

fn fail(output: impl Into<String>) -> ToolResult {
    ToolResult::ok_first(output, false)
}

/// `git ${action} failed (${code}): ${message}${detail ? "\n" + detail : ""}`。
fn fail_git(action: &str, error: &GitError) -> ToolResult {
    let mut output = format!(
        "git {action} failed ({}): {}",
        error.code.as_str(),
        error.message
    );
    if let Some(detail) = &error.detail
        && !detail.is_empty()
    {
        output.push('\n');
        output.push_str(detail);
    }
    fail(output)
}

fn number_of(value: &Value, key: &str) -> f64 {
    value.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn array_of<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[])
}

/// `stateLabel`：`index ?? worktree ?? "?"`（缺省时 meow-git 写的是 JSON null）。
fn state_label(entry: &Value) -> &str {
    entry
        .get("index")
        .and_then(Value::as_str)
        .or_else(|| entry.get("worktree").and_then(Value::as_str))
        .unwrap_or("?")
}

/// 一个分组（staged / unstaged / conflicted）的行：最多 100 条，超出给一条计数。
fn push_section(lines: &mut Vec<String>, label: &str, entries: &[Value]) {
    if entries.is_empty() {
        return;
    }
    lines.push(format!("{label} ({}):", entries.len()));
    for entry in entries.iter().take(100) {
        let path = entry.get("path").and_then(Value::as_str).unwrap_or("");
        let mut line = format!("  {} {path}", state_label(entry));
        if let Some(orig) = entry.get("origPath").and_then(Value::as_str) {
            line.push_str(&format!(" ← {orig}"));
        }
        if entry.get("added").is_some() {
            let added = js_number_to_string(number_of(entry, "added"));
            let removed = js_number_to_string(number_of(entry, "removed"));
            line.push_str(&format!(" +{added}/-{removed}"));
        }
        lines.push(line);
    }
    if entries.len() > 100 {
        lines.push(format!("  ... {} more", entries.len() - 100));
    }
}

/// `resolveRoot`：不是仓库时抛 `not_a_repo`；git 不存在时保留 `git_unavailable`。
///
/// meow-git 的同名函数是 `pub(crate)`（只服务它自己的读操作），`commit_context` 需要一份
/// 逐条对应的实现：Node 的 `collectCommitContext` 第一步就是它。
fn resolve_root(workspace: &str) -> Result<String, GitError> {
    let args = vec!["rev-parse".to_owned(), "--show-toplevel".to_owned()];
    match run_git(workspace, &args, &RunOptions::read()) {
        Ok(result) => {
            let root = trim_js(&String::from_utf8_lossy(&result.stdout)).to_owned();
            if root.is_empty() {
                return Err(GitError::new(
                    GitErrorCode::NotARepo,
                    "The workspace is not a Git repository.",
                ));
            }
            Ok(meow_store::js::resolve_path(&root).unwrap_or(root))
        }
        Err(error)
            if matches!(
                error.code,
                GitErrorCode::GitUnavailable | GitErrorCode::NotARepo
            ) =>
        {
            Err(error)
        }
        Err(error) => Err(GitError::with_detail(
            GitErrorCode::NotARepo,
            "The workspace is not a Git repository.",
            error.message,
        )),
    }
}

/// `collectCommitContext` 用到的两段：`recentSubjects` 与 `statText`。
///
/// Node 还会取一份 `patchText`（给提交信息生成用，本工具不消费），这里刻意不跑：
/// 省掉一次 `git diff --cached` 的 256KB 读取，且没有任何可观察差异。
fn collect_commit_context(workspace: &str) -> Result<(Vec<String>, String), GitError> {
    let root = resolve_root(workspace)?;
    let subjects = run_git(
        &root,
        &[
            "log".to_owned(),
            "-n".to_owned(),
            "10".to_owned(),
            "--format=%s".to_owned(),
        ],
        &RunOptions::read(),
    )
    .map(|result| String::from_utf8_lossy(&result.stdout).into_owned())
    .unwrap_or_default();
    let stat = run_git(
        &root,
        &[
            "diff".to_owned(),
            "--cached".to_owned(),
            "--stat".to_owned(),
        ],
        &RunOptions::read(),
    )
    .map(|result| String::from_utf8_lossy(&result.stdout).into_owned())
    .unwrap_or_default();

    let recent_subjects: Vec<String> = subjects
        .split('\n')
        .map(|line| trim_js(line).to_owned())
        .filter(|line| !line.is_empty())
        .collect();
    Ok((recent_subjects, crate::jsutil::slice_utf16(&stat, 20_000)))
}

/// `executeGitTool(input, workspace)`。
pub fn execute_git_tool(input: &Value, workspace: &Path) -> ToolResult {
    let action = git_action_of(input);
    let workspace_text = workspace.to_string_lossy().into_owned();
    let service = GitService::new(workspace_text.clone());
    match run_action(&action, input, &service, &workspace_text) {
        Ok(result) => result,
        Err(error) => fail_git(&action, &error),
    }
}

fn run_action(
    action: &str,
    input: &Value,
    service: &GitService,
    workspace: &str,
) -> Result<ToolResult, GitError> {
    match action {
        "status" => {
            let status = service.status();
            let is_repo = status
                .get("isRepo")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !is_repo {
                // `status.reason ?? workspace`：meow-git 的空态一定带 reason
                let reason = status
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| workspace.to_owned());
                return Ok(fail(format!("Not a git repository: {reason}")));
            }
            let name = status.get("name").and_then(Value::as_str).unwrap_or("");
            let detached = status
                .get("detached")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let branch = status.get("branch").and_then(Value::as_str).unwrap_or("?");
            let upstream = status.get("upstream").and_then(Value::as_str);
            let ahead = number_of(&status, "ahead");
            let behind = number_of(&status, "behind");

            let mut head = format!(
                "repo {name} on {}",
                if detached { "(detached)" } else { branch }
            );
            if let Some(upstream) = upstream {
                head.push_str(&format!(" → {upstream}"));
            }
            if ahead != 0.0 {
                head.push_str(&format!(" ahead {}", js_number_to_string(ahead)));
            }
            if behind != 0.0 {
                head.push_str(&format!(" behind {}", js_number_to_string(behind)));
            }

            let mut lines = vec![head];
            push_section(&mut lines, "staged", array_of(&status, "staged"));
            push_section(&mut lines, "unstaged", array_of(&status, "unstaged"));
            push_section(&mut lines, "conflicted", array_of(&status, "conflicted"));
            if lines.len() == 1 {
                lines.push("working tree clean".to_owned());
            }
            Ok(ok(lines.join("\n")))
        }
        "diff" => {
            let scope_text = str_field(input, "scope");
            let scope = match scope_text.as_str() {
                "index" => DiffScope::Index,
                "commit" => DiffScope::Commit,
                "worktree" => DiffScope::Worktree,
                _ => DiffScope::Worktree,
            };
            let path = {
                let value = str_field(input, "path");
                (!value.is_empty()).then_some(value)
            };
            let sha = {
                let value = str_field(input, "sha");
                (!value.is_empty()).then_some(value)
            };
            let result = service.diff(path.as_deref(), scope, sha.as_deref())?;
            let patch = result.get("patch").and_then(Value::as_str).unwrap_or("");
            if trim_js(patch).is_empty() {
                let binary = result
                    .get("binary")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                return Ok(ok(if binary {
                    "[binary diff]"
                } else {
                    "(no changes)"
                }));
            }
            let truncated = result
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let output = format!(
                "{patch}\n[+{} -{}{}]",
                js_number_to_string(number_of(&result, "added")),
                js_number_to_string(number_of(&result, "removed")),
                if truncated { " · truncated" } else { "" }
            );
            Ok(ok(output).with_truncated(truncated))
        }
        "log" => {
            // `Math.min(100, Math.max(1, Math.floor(Number(input.limit) || 20)))`
            let numeric = js_number(input.get("limit"));
            let base = if numeric == 0.0 || numeric.is_nan() {
                20.0
            } else {
                numeric
            };
            let limit = base.floor().clamp(1.0, 100.0);
            let result = service.log(limit, 0.0)?;
            let commits = array_of(&result, "commits");
            if commits.is_empty() {
                return Ok(ok("(no commits yet)"));
            }
            let lines: Vec<String> = commits
                .iter()
                .map(|item| {
                    format!(
                        "{} {} — {}",
                        item.get("short").and_then(Value::as_str).unwrap_or(""),
                        item.get("subject").and_then(Value::as_str).unwrap_or(""),
                        item.get("author").and_then(Value::as_str).unwrap_or("")
                    )
                })
                .collect();
            Ok(ok(lines.join("\n")))
        }
        "branches" => {
            let result = service.branches()?;
            let lines: Vec<String> = array_of(&result, "branches")
                .iter()
                .map(|branch| {
                    let current = branch
                        .get("current")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let name = branch.get("name").and_then(Value::as_str).unwrap_or("");
                    let sha = branch.get("sha").and_then(Value::as_str).unwrap_or("");
                    format!(
                        "{} {name} {}",
                        if current { "*" } else { " " },
                        crate::jsutil::slice_utf16(sha, 8)
                    )
                })
                .collect();
            Ok(ok(lines.join("\n")))
        }
        "stage" => {
            let paths = input.get("paths").cloned().unwrap_or(Value::Null);
            service.stage(&paths)?;
            Ok(ok(format!(
                "Staged {} path(s).",
                paths.as_array().map(Vec::len).unwrap_or(0)
            )))
        }
        "unstage" => {
            let paths = input.get("paths").cloned().unwrap_or(Value::Null);
            service.unstage(&paths)?;
            Ok(ok(format!(
                "Unstaged {} path(s).",
                paths.as_array().map(Vec::len).unwrap_or(0)
            )))
        }
        "stage_all" => {
            service.stage_all()?;
            Ok(ok("Staged all changes."))
        }
        "unstage_all" => {
            service.unstage_all()?;
            Ok(ok("Unstaged all changes."))
        }
        "discard" => {
            let paths = input.get("paths").cloned().unwrap_or(Value::Null);
            let discarded = service.discard(&paths)?;
            Ok(ok(format!("Discarded changes in {discarded} path(s).")))
        }
        "commit" => {
            let message = trim_js(&str_field(input, "message")).to_owned();
            if message.is_empty() {
                return Ok(fail("git commit requires message."));
            }
            let result = service.commit(&message)?;
            Ok(ok(format!(
                "Committed {}: {}",
                result.get("short").and_then(Value::as_str).unwrap_or(""),
                result.get("subject").and_then(Value::as_str).unwrap_or("")
            )))
        }
        "branch_create" => {
            let name = trim_js(&str_field(input, "name")).to_owned();
            if name.is_empty() {
                return Ok(fail("git branch_create requires name."));
            }
            let start_point = {
                let value = str_field(input, "start_point");
                (!value.is_empty()).then_some(value)
            };
            let branch = service.create_branch(&name, start_point.as_deref())?;
            Ok(ok(format!("Created and switched to {branch}.")))
        }
        "branch_switch" => {
            let name = trim_js(&str_field(input, "name")).to_owned();
            if name.is_empty() {
                return Ok(fail("git branch_switch requires name."));
            }
            let force = input.get("force") == Some(&Value::Bool(true));
            let stash = input.get("stash") == Some(&Value::Bool(true));
            let branch = service.switch_branch(&name, force, stash)?;
            let shown = if branch.is_empty() { name } else { branch };
            Ok(ok(format!("Switched to {shown}.")))
        }
        "pull" => {
            let summary = service.pull()?;
            Ok(ok(summary))
        }
        "push" => {
            // Node 收了 `setUpstream` 却从不使用（meow-git 的 push 也不接它）
            let force = input.get("force") == Some(&Value::Bool(true));
            let summary = service.push(force)?;
            Ok(ok(summary))
        }
        "resolve" => {
            let target = str_field(input, "path");
            let side = str_field(input, "side");
            if target.is_empty() {
                return Ok(fail("git resolve requires path."));
            }
            if side != "ours" && side != "theirs" && side != "mark" {
                return Ok(fail(
                    "git resolve requires side \"ours\" | \"theirs\" | \"mark\".",
                ));
            }
            service.resolve(&target, ResolveSide::parse(&side))?;
            Ok(ok(format!("Resolved {target} ({side}).")))
        }
        "commit_context" => {
            let (subjects, stat) = collect_commit_context(workspace)?;
            let mut lines = vec!["recent:".to_owned()];
            for subject in subjects.iter().take(10) {
                lines.push(format!("- {subject}"));
            }
            lines.push("stat:".to_owned());
            lines.push(if stat.is_empty() {
                "(empty)".to_owned()
            } else {
                stat
            });
            Ok(ok(lines.join("\n")))
        }
        other => Ok(fail(format!(
            "Unknown git action: {}",
            if other.is_empty() { "(missing)" } else { other }
        ))),
    }
}

/// `String(args.name ?? "")` 这类转换在 memory 侧也要用，导出给同 crate 的其它模块。
pub(crate) fn string_arg(input: &Value, key: &str) -> String {
    js_string_or_empty(input.get(key))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn action_predicates_match_node() {
        assert_eq!(git_action_of(&json!({ "action": "status" })), "status");
        assert_eq!(git_action_of(&json!({ "action": 3 })), "");
        assert_eq!(git_action_of(&json!(null)), "");
        assert_eq!(git_action_of(&json!("status")), "");
        assert_eq!(git_action_of(&json!([])), "");
        assert!(is_mutating_git_action(&json!({ "action": "push" })));
        assert!(!is_mutating_git_action(&json!({ "action": "status" })));
        assert!(is_force_approval_git_action(
            &json!({ "action": "discard" })
        ));
        assert!(!is_force_approval_git_action(
            &json!({ "action": "commit" })
        ));
    }

    #[test]
    fn unknown_action_names_the_missing_case() {
        let dir = std::env::temp_dir().join("meow-misc-git-unknown");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let result = execute_git_tool(&json!({}), &dir);
        assert!(!result.ok);
        assert_eq!(result.output, "Unknown git action: (missing)");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_workspace_is_reported_as_not_a_repo() {
        let dir = std::env::temp_dir().join("meow-misc-git-missing");
        let _ = std::fs::remove_dir_all(&dir);
        let result = execute_git_tool(&json!({ "action": "status" }), &dir);
        assert!(!result.ok);
        assert_eq!(result.output, "Not a git repository: not_a_repo");
    }
}
