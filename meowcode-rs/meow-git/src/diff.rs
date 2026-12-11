//! `getDiff`（↔ `git.ts` 的 `getDiff` 与三个补丁工具函数）。
//!
//! 三种 scope：`worktree`（默认）、`index`（`--cached`）、`commit`（`git show <sha>`，
//! merge commit 没有自带 patch 时退回对比第一父）。
//!
//! untracked 文件 `git diff` 看不到，按需合成 new-file patch。合成前必须确认它**确实**
//! 没被跟踪——干净文件同样没有 diff，直接合成会凭空造出一个「新文件」补丁。

use std::io::Read;

use serde_json::{Map, Value};

use meow_store::js::trim_js;

use crate::error::GitError;
use crate::exec::{RunOptions, argv, run_git};
use crate::paths::{invalid_path, is_valid_revision, normalize_repo_path, resolve_abs};
use crate::read::{lossy, resolve_root};

/// diff 补丁上限：超出截断，UI 上标记 truncated。
pub(crate) const MAX_PATCH_BYTES: usize = 512 * 1024;
/// 合成 untracked patch 时单文件上限。
const MAX_UNTRACKED_BYTES: u64 = 512 * 1024;
/// 合成 untracked patch 的行数上限。
const MAX_UNTRACKED_LINES: usize = 3_000;
/// 可截断读取的执行器上限：比 `MAX_PATCH_BYTES` 多一点，让截断能切在预算内。
const MAX_TRUNCATABLE_STDOUT_BYTES: usize = MAX_PATCH_BYTES + 128 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffScope {
    Worktree,
    Index,
    Commit,
}

pub(crate) fn get_diff(
    workspace: &str,
    path: Option<&str>,
    scope: DiffScope,
    sha: Option<&str>,
) -> Result<Value, GitError> {
    let root = resolve_root(workspace)?;
    let relative = path
        .map(|raw| normalize_repo_path(&root, raw, "path"))
        .transpose()?;
    let path_args: Vec<String> = relative
        .as_ref()
        .map(|relative| vec!["--".to_owned(), relative.clone()])
        .unwrap_or_default();

    let raw;
    let cut_by_git;
    if scope == DiffScope::Commit {
        let revision = trim_js(sha.unwrap_or(""));
        if !is_valid_revision(revision) {
            return Err(invalid_path("sha is not a valid revision."));
        }
        let options = RunOptions::truncatable(MAX_TRUNCATABLE_STDOUT_BYTES);
        let mut show_args = argv(&[
            "show",
            "--format=",
            "--no-ext-diff",
            "--no-textconv",
            "-U3",
            revision,
        ]);
        show_args.extend(path_args.iter().cloned());
        match run_git(&root, &show_args, &options) {
            Ok(result) => {
                raw = lossy(&result.stdout);
                cut_by_git = result.truncated;
            }
            Err(error) => {
                // merge commit 没有自带 patch（combined diff 被 --format= 吃掉）：退回对比第一父
                let mut fallback_args = argv(&[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "-U3",
                    &format!("{revision}^1"),
                    revision,
                ]);
                fallback_args.extend(path_args.iter().cloned());
                match run_git(&root, &fallback_args, &options) {
                    Ok(result) => {
                        raw = lossy(&result.stdout);
                        cut_by_git = result.truncated;
                    }
                    // 回退也失败时抛**原始**错误（`git show` 那条更有信息量）
                    Err(_) => return Err(error),
                }
            }
        }
    } else {
        let mut args = argv(&["diff", "--no-ext-diff", "--no-textconv", "-U3"]);
        if scope == DiffScope::Index {
            args.push("--cached".to_owned());
        }
        args.extend(path_args.iter().cloned());
        let result = run_git(
            &root,
            &args,
            &RunOptions::truncatable(MAX_TRUNCATABLE_STDOUT_BYTES),
        )?;
        raw = lossy(&result.stdout);
        cut_by_git = result.truncated;

        if let Some(relative) = &relative
            && scope == DiffScope::Worktree
            && trim_js(&raw).is_empty()
            && !is_tracked(&root, relative)
            && let Some(value) = untracked_patch(&root, relative)
        {
            return Ok(value);
        }
    }

    let binary = raw.contains("Binary files ") || raw.contains("GIT binary patch");
    let (added, removed) = count_patch_lines(&raw);
    let (patch, truncated) = truncate_patch(&raw);
    Ok(diff_value(
        &patch,
        binary,
        truncated || cut_by_git,
        added,
        removed,
    ))
}

fn diff_value(patch: &str, binary: bool, truncated: bool, added: u64, removed: u64) -> Value {
    let mut map = Map::new();
    map.insert("patch".to_owned(), Value::String(patch.to_owned()));
    map.insert("binary".to_owned(), Value::Bool(binary));
    map.insert("truncated".to_owned(), Value::Bool(truncated));
    map.insert("added".to_owned(), Value::from(added));
    map.insert("removed".to_owned(), Value::from(removed));
    Value::Object(map)
}

/// `git ls-files --error-unmatch` 成功 = 已被跟踪。
fn is_tracked(root: &str, relative: &str) -> bool {
    run_git(
        root,
        &argv(&["ls-files", "--error-unmatch", "--", relative]),
        &RunOptions::read(),
    )
    .is_ok()
}

fn is_binary_content(bytes: &[u8]) -> bool {
    bytes.iter().take(8_192).any(|byte| *byte == 0)
}

/// 只读文件开头：二进制判定最多看 8KB，没必要把几百 MB 读进内存。
fn read_head(absolute: &str, limit: usize) -> Vec<u8> {
    let mut buffer = vec![0u8; limit];
    let Ok(mut file) = std::fs::File::open(absolute) else {
        return Vec::new();
    };
    let mut filled = 0;
    while filled < buffer.len() {
        match file.read(&mut buffer[filled..]) {
            Ok(0) | Err(_) => break,
            Ok(read) => filled += read,
        }
    }
    buffer.truncate(filled);
    buffer
}

/// untracked 文件合成 patch；不是普通文件时返回 `None`（交给上层原样返回空补丁）。
fn untracked_patch(root: &str, relative: &str) -> Option<Value> {
    let absolute = resolve_abs(root, relative);
    let metadata = std::fs::metadata(&absolute).ok()?;
    if !metadata.is_file() {
        return None;
    }
    if metadata.len() > MAX_UNTRACKED_BYTES {
        if is_binary_content(&read_head(&absolute, 8_192)) {
            return Some(diff_value("", true, false, 0, 0));
        }
        return Some(diff_value(
            &format!(
                "diff --git a/{relative} b/{relative}\nnew file mode 100644\n... [file is {} bytes; too large to preview]",
                metadata.len()
            ),
            false,
            true,
            0,
            0,
        ));
    }
    let buffer = std::fs::read(&absolute).unwrap_or_default();
    if is_binary_content(&buffer) {
        return Some(diff_value(
            &format!("diff --git a/{relative} b/{relative}\nBinary file (not shown)"),
            true,
            false,
            0,
            0,
        ));
    }
    // 合成出来的文本补丁要照常数增删行：Node 走的是同一条 `countPatchLines` 路径，
    // 只有「二进制 / 超大文件」才提前返回 0/0
    let patch = synthesize_new_file_patch(relative, &lossy(&buffer));
    let binary = patch.contains("Binary files ") || patch.contains("GIT binary patch");
    let (added, removed) = count_patch_lines(&patch);
    let (patch, truncated) = truncate_patch(&patch);
    Some(diff_value(&patch, binary, truncated, added, removed))
}

fn synthesize_new_file_patch(relative: &str, content: &str) -> String {
    let mut lines: Vec<&str> = content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    // 末尾换行不算多一行
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let total = lines.len();
    let shown = &lines[..total.min(MAX_UNTRACKED_LINES)];
    let body = shown
        .iter()
        .map(|line| format!("+{line}"))
        .collect::<Vec<_>>()
        .join("\n");
    let note = if total > MAX_UNTRACKED_LINES {
        format!(
            "\n... [{} more lines not shown]",
            total - MAX_UNTRACKED_LINES
        )
    } else {
        String::new()
    };
    format!(
        "diff --git a/{relative} b/{relative}\nnew file mode 100644\n--- /dev/null\n+++ b/{relative}\n@@ -0,0 +1,{} @@\n{body}{note}",
        shown.len()
    )
}

fn count_patch_lines(patch: &str) -> (u64, u64) {
    let mut added = 0;
    let mut removed = 0;
    for line in patch.split('\n') {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    (added, removed)
}

fn truncate_patch(patch: &str) -> (String, bool) {
    if patch.len() <= MAX_PATCH_BYTES {
        return (patch.to_owned(), false);
    }
    // 按字节切可能落在多字节字符中间：把尾部的替换字符去掉，别把半个汉字喂给 UI
    let cut = String::from_utf8_lossy(&patch.as_bytes()[..MAX_PATCH_BYTES]);
    let cut = cut.trim_end_matches('\u{FFFD}');
    (
        format!(
            "{cut}\n... [patch truncated at {}KB]",
            MAX_PATCH_BYTES / 1024
        ),
        true,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_file_patches_look_like_git_output() {
        let patch = synthesize_new_file_patch("a.txt", "one\ntwo\n");
        assert_eq!(
            patch,
            "diff --git a/a.txt b/a.txt\nnew file mode 100644\n--- /dev/null\n+++ b/a.txt\n@@ -0,0 +1,2 @@\n+one\n+two"
        );
    }

    #[test]
    fn patch_line_counts_skip_the_file_headers() {
        let patch = "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n+more\n";
        assert_eq!(count_patch_lines(patch), (2, 1));
    }

    #[test]
    fn truncation_appends_the_marker_and_flags_the_result() {
        let patch = "x".repeat(MAX_PATCH_BYTES + 10);
        let (cut, truncated) = truncate_patch(&patch);
        assert!(truncated);
        assert!(cut.ends_with("... [patch truncated at 512KB]"));
    }
}
