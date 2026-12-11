//! AI 生成提交信息要的素材（↔ `src/git/git.ts:1260 collectCommitContext`）。
//!
//! 三份数据并行取，任何一份失败都当空串（Node 的 `.catch(() => …)`）：提交信息只是加速器，
//! 取不到素材也不该报错。
//!
//! - `git log -n 10 --format=%s`：让模型学到仓库的提交语气；
//! - `git diff --cached --stat`：文件清单与改动规模（截到 20,000 字符）；
//! - `git diff --cached -U1 --no-ext-diff --no-textconv`：真正的改动内容
//!   （按 256 KB 截断读取，再截到 200,000 字符——不把几十 MB 补丁读进内存）。

use crate::error::GitError;
use crate::exec::{RunOptions, run_git};
use crate::read::resolve_root;

/// 生成提交信息用的素材。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitContext {
    /// 最近提交的 subject（新→旧）。
    pub recent_subjects: Vec<String>,
    /// `git diff --cached --stat` 的原文（≤ 20,000 字符）。
    pub stat_text: String,
    /// `git diff --cached -U1` 的原文（≤ 200,000 字符）。
    pub patch_text: String,
}

const MAX_STAT_CHARS: usize = 20_000;
const MAX_PATCH_CHARS: usize = 200_000;
const MAX_PATCH_BYTES: usize = 256 * 1024;
const RECENT_SUBJECTS: usize = 10;

/// 按 JS 的 `String.prototype.slice(0, n)` 截断（UTF-16 码元）。
fn clip_units(text: &str, limit: usize) -> String {
    let mut used = 0usize;
    let mut out = String::new();
    for ch in text.chars() {
        let width = ch.len_utf16();
        if used + width > limit {
            break;
        }
        used += width;
        out.push(ch);
    }
    out
}

fn run_or_empty(root: &str, args: &[&str], options: &RunOptions) -> String {
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    match run_git(root, &args, options) {
        Ok(result) => String::from_utf8_lossy(&result.stdout).into_owned(),
        Err(_) => String::new(),
    }
}

/// 收集提交信息素材。工作区不是 git 仓库时三份全空（不是错误）。
pub fn collect_commit_context(workspace: &str) -> Result<CommitContext, GitError> {
    let root = resolve_root(workspace)?;
    let read = RunOptions::read();

    let subjects = run_or_empty(&root, &["log", "-n", "10", "--format=%s"], &read);
    let stat = run_or_empty(&root, &["diff", "--cached", "--stat"], &read);
    let patch = run_or_empty(
        &root,
        &["diff", "--cached", "-U1", "--no-ext-diff", "--no-textconv"],
        &RunOptions::truncatable(MAX_PATCH_BYTES),
    );

    Ok(CommitContext {
        recent_subjects: subjects
            .split('\n')
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .take(RECENT_SUBJECTS)
            .map(str::to_owned)
            .collect(),
        stat_text: clip_units(&stat, MAX_STAT_CHARS),
        patch_text: clip_units(&patch, MAX_PATCH_CHARS),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clip_units_counts_utf16_units_not_chars() {
        // 每个 emoji 是 2 个 UTF-16 码元：限 5 时只能放下两个，剩一个放不下。
        assert_eq!(clip_units("😀😀😀", 5), "😀😀");
        assert_eq!(clip_units("abc", 10), "abc");
        assert_eq!(clip_units("abc", 2), "ab");
    }

    #[test]
    fn a_non_repository_yields_an_empty_context() {
        let dir = std::env::temp_dir().join(format!(
            "meow-git-commit-context-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let context = collect_commit_context(&dir.to_string_lossy());
        // 不是仓库：`resolve_root` 会失败，或者 git 命令失败退化成空素材。
        if let Ok(context) = context {
            assert!(context.recent_subjects.is_empty());
            assert!(context.stat_text.is_empty());
            assert!(context.patch_text.is_empty());
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
