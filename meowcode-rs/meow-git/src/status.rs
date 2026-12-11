//! `getStatus`（↔ `git.ts` 的 `getStatus` / `mergeStats`）。
//!
//! 一次 `status --porcelain=v2 -z --branch --untracked-files=all` 拿齐分支/上游/ahead-behind/
//! 文件状态；两份 numstat（工作区、暂存区）补增删行数。分组上限 1000 条：几万个未跟踪文件
//! 整包回传会拖死渲染进程，总数单独给 `*Count`。
//!
//! 不是仓库时**不抛错**：返回 `{isRepo:false, reason}` 让前端渲染空态。`pull` / `push` /
//! `discard` 内部也走这里，但只看 upstream / branch / untracked，所以错误必须被吞掉。

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::{Map, Value};

use crate::exec::{RunOptions, argv, run_git};
use crate::parse::{FileStatus, Numstat, ParsedEntry, parse_numstat_z, parse_porcelain_v2};
use crate::read::resolve_root;

/// 单组最多回传多少条。
pub(crate) const MAX_STATUS_ENTRIES: usize = 1_000;

pub(crate) fn file_entry_value(
    path: &str,
    orig_path: Option<&str>,
    index: Option<FileStatus>,
    worktree: Option<FileStatus>,
) -> Value {
    let mut map = Map::new();
    map.insert("path".to_owned(), Value::String(path.to_owned()));
    if let Some(orig_path) = orig_path {
        map.insert("origPath".to_owned(), Value::String(orig_path.to_owned()));
    }
    map.insert(
        "index".to_owned(),
        index.map_or(Value::Null, |status| {
            Value::String(status.as_str().to_owned())
        }),
    );
    map.insert(
        "worktree".to_owned(),
        worktree.map_or(Value::Null, |status| {
            Value::String(status.as_str().to_owned())
        }),
    );
    Value::Object(map)
}

/// 写路径（pull / push / discard）只需要这几个字段，错误一律吞掉——与 Node 里
/// `getStatus` 吞异常的语义一致。
#[derive(Default)]
pub(crate) struct StatusReport {
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub untracked: Vec<String>,
}

pub(crate) fn status_report(workspace: &str) -> StatusReport {
    match status_details(workspace) {
        Ok((report, _)) => report,
        Err(_) => StatusReport::default(),
    }
}

/// `GET /git/status` 的响应体：错误也变成 200 的空态。
pub fn status_value(workspace: &str) -> Value {
    match status_details(workspace) {
        Ok((_, value)) => value,
        Err(error) => {
            let mut map = Map::new();
            map.insert("isRepo".to_owned(), Value::Bool(false));
            map.insert("staged".to_owned(), Value::Array(Vec::new()));
            map.insert("unstaged".to_owned(), Value::Array(Vec::new()));
            map.insert("conflicted".to_owned(), Value::Array(Vec::new()));
            map.insert(
                "reason".to_owned(),
                Value::String(error.code.as_str().to_owned()),
            );
            Value::Object(map)
        }
    }
}

struct MergedEntry {
    entry: ParsedEntry,
    stat: Option<Numstat>,
}

/// `mergeStats`：工作区统计优先，其次暂存区；rename 还要看源路径有没有统计。
fn merge_stats(
    entry: ParsedEntry,
    staged: &HashMap<String, Numstat>,
    worktree: &HashMap<String, Numstat>,
) -> MergedEntry {
    let orig = entry.orig_path.clone().unwrap_or_default();
    let work = worktree.get(&entry.path).or_else(|| worktree.get(&orig));
    let index = staged.get(&entry.path).or_else(|| staged.get(&orig));
    MergedEntry {
        stat: work.or(index).copied(),
        entry,
    }
}

fn merged_value(merged: &MergedEntry) -> Value {
    let mut map = Map::new();
    map.insert("path".to_owned(), Value::String(merged.entry.path.clone()));
    if let Some(orig_path) = &merged.entry.orig_path {
        map.insert("origPath".to_owned(), Value::String(orig_path.clone()));
    }
    map.insert(
        "index".to_owned(),
        merged.entry.index.map_or(Value::Null, |status| {
            Value::String(status.as_str().to_owned())
        }),
    );
    map.insert(
        "worktree".to_owned(),
        merged.entry.worktree.map_or(Value::Null, |status| {
            Value::String(status.as_str().to_owned())
        }),
    );
    if let Some(conflict) = merged.entry.conflict {
        map.insert(
            "conflict".to_owned(),
            Value::String(conflict.as_str().to_owned()),
        );
    }
    // 合并时 `{...entry, ...(stat ? {added, removed, binary} : {})}` 把统计放在末尾
    if let Some(stat) = merged.stat {
        map.insert("added".to_owned(), Value::from(stat.added));
        map.insert("removed".to_owned(), Value::from(stat.removed));
        map.insert("binary".to_owned(), Value::Bool(stat.binary));
    }
    Value::Object(map)
}

fn status_details(workspace: &str) -> Result<(StatusReport, Value), crate::error::GitError> {
    let root = resolve_root(workspace)?;
    let status_output = run_git(
        &root,
        &argv(&[
            "status",
            "--porcelain=v2",
            "-z",
            "--branch",
            "--untracked-files=all",
        ]),
        &RunOptions::read(),
    )?;
    // 两份 numstat 失败只是没有增删行数，不影响状态本身
    let staged_stats = run_git(
        &root,
        &argv(&["diff", "--cached", "--numstat", "-z"]),
        &RunOptions::read(),
    )
    .map(|result| parse_numstat_z(&result.stdout))
    .unwrap_or_default();
    let worktree_stats = run_git(
        &root,
        &argv(&["diff", "--numstat", "-z"]),
        &RunOptions::read(),
    )
    .map(|result| parse_numstat_z(&result.stdout))
    .unwrap_or_default();

    let parsed = parse_porcelain_v2(&status_output.stdout);
    let mut staged: Vec<MergedEntry> = Vec::new();
    let mut unstaged: Vec<MergedEntry> = Vec::new();
    let mut conflicted: Vec<MergedEntry> = Vec::new();
    for entry in parsed.entries {
        let merged = merge_stats(entry, &staged_stats, &worktree_stats);
        if merged.entry.index == Some(FileStatus::Conflicted) || merged.entry.conflict.is_some() {
            conflicted.push(merged);
            continue;
        }
        // XY 两位都非 "." 时同时出现在两组（VS Code 行为）
        if merged.entry.index.is_some() {
            staged.push(MergedEntry {
                entry: merged.entry.clone(),
                stat: merged.stat,
            });
        }
        if merged.entry.worktree.is_some() {
            unstaged.push(merged);
        }
    }

    // 同路径可能同时出现在 staged/unstaged（同一对象引用），按 path 去重后再累加
    let mut seen: HashSet<&str> = HashSet::new();
    let mut added_total: u64 = 0;
    let mut removed_total: u64 = 0;
    for entry in conflicted
        .iter()
        .chain(unstaged.iter())
        .chain(staged.iter())
    {
        if !seen.insert(entry.entry.path.as_str()) {
            continue;
        }
        added_total += entry.stat.map_or(0, |stat| stat.added);
        removed_total += entry.stat.map_or(0, |stat| stat.removed);
    }

    let untracked: Vec<String> = unstaged
        .iter()
        .take(MAX_STATUS_ENTRIES)
        .filter(|entry| entry.entry.worktree == Some(FileStatus::Untracked))
        .map(|entry| entry.entry.path.clone())
        .collect();

    let mut map = Map::new();
    map.insert("isRepo".to_owned(), Value::Bool(true));
    map.insert("root".to_owned(), Value::String(root.clone()));
    let name = Path::new(&root)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    map.insert("name".to_owned(), Value::String(name));
    if let Some(branch) = &parsed.branch {
        map.insert("branch".to_owned(), Value::String(branch.clone()));
    }
    map.insert("detached".to_owned(), Value::Bool(parsed.detached));
    if let Some(upstream) = &parsed.upstream {
        map.insert("upstream".to_owned(), Value::String(upstream.clone()));
    }
    map.insert("ahead".to_owned(), Value::from(parsed.ahead));
    map.insert("behind".to_owned(), Value::from(parsed.behind));
    map.insert(
        "staged".to_owned(),
        Value::Array(
            staged
                .iter()
                .take(MAX_STATUS_ENTRIES)
                .map(merged_value)
                .collect(),
        ),
    );
    map.insert(
        "unstaged".to_owned(),
        Value::Array(
            unstaged
                .iter()
                .take(MAX_STATUS_ENTRIES)
                .map(merged_value)
                .collect(),
        ),
    );
    map.insert(
        "conflicted".to_owned(),
        Value::Array(
            conflicted
                .iter()
                .take(MAX_STATUS_ENTRIES)
                .map(merged_value)
                .collect(),
        ),
    );
    map.insert("stagedCount".to_owned(), Value::from(staged.len()));
    map.insert("unstagedCount".to_owned(), Value::from(unstaged.len()));
    map.insert("conflictedCount".to_owned(), Value::from(conflicted.len()));
    map.insert("addedTotal".to_owned(), Value::from(added_total));
    map.insert("removedTotal".to_owned(), Value::from(removed_total));

    let report = StatusReport {
        branch: parsed.branch,
        upstream: parsed.upstream,
        untracked,
    };
    Ok((report, Value::Object(map)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merged_entries_put_stats_after_the_status_fields() {
        let merged = MergedEntry {
            entry: ParsedEntry {
                path: "a.txt".to_owned(),
                orig_path: None,
                index: Some(FileStatus::Modified),
                worktree: None,
                conflict: None,
            },
            stat: Some(Numstat {
                added: 3,
                removed: 1,
                binary: false,
            }),
        };
        let text = serde_json::to_string(&merged_value(&merged)).unwrap();
        assert_eq!(
            text,
            r#"{"path":"a.txt","index":"modified","worktree":null,"added":3,"removed":1,"binary":false}"#
        );
    }
}
