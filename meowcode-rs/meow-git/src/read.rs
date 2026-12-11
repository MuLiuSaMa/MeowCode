//! 只读操作：仓库根、分支列表、提交历史、提交详情（↔ `git.ts` 的
//! `resolveRoot` / `listBranches` / `listLog` / `showCommit` / `hasHead`）。

use serde_json::{Map, Value};

use icu_collator::options::CollatorOptions;
use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering};
use icu_collator::{Collator, CollatorPreferences};
use icu_locale_core::locale;
use meow_store::js::{resolve_path, trim_js};

use crate::diff::{DiffScope, get_diff};
use crate::error::{GitError, GitErrorCode};
use crate::exec::{RunOptions, argv, run_git};
use crate::parse::{FileStatus, ParsedCommit, parse_log};
use crate::paths::{invalid_path, is_valid_revision};
use crate::status::file_entry_value;

/// 提交详情最多列多少个文件；初始提交动辄几千个，全量渲染会让弹层卡死。
const MAX_COMMIT_FILES: usize = 500;

/// `--format=%H%x00%h%x00%an%x00%ae%x00%at%x00%P%x00%s%x00%b`
pub(crate) const LOG_FORMAT: &str = "%H%x00%h%x00%an%x00%ae%x00%at%x00%P%x00%s%x00%b";

pub(crate) fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `resolveRoot`：不是仓库时抛 `not_a_repo`；git 不存在时保留 `git_unavailable`。
pub(crate) fn resolve_root(workspace: &str) -> Result<String, GitError> {
    match run_git(
        workspace,
        &argv(&["rev-parse", "--show-toplevel"]),
        &RunOptions::read(),
    ) {
        Ok(result) => {
            let root = trim_js(&lossy(&result.stdout)).to_owned();
            if root.is_empty() {
                return Err(GitError::new(
                    GitErrorCode::NotARepo,
                    "The workspace is not a Git repository.",
                ));
            }
            Ok(resolve_path(&root).unwrap_or(root))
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

/// 仓库有没有 HEAD。空仓库（还没有第一个提交）要退回 `rm --cached` 之类的写法。
pub(crate) fn has_head(root: &str) -> bool {
    run_git(
        root,
        &argv(&["rev-parse", "--verify", "HEAD"]),
        &RunOptions::read(),
    )
    .map(|result| !trim_js(&lossy(&result.stdout)).is_empty())
    .unwrap_or(false)
}

struct BranchRow {
    name: String,
    sha: String,
    upstream: Option<String>,
}

/// `listBranches`：`for-each-ref` 一次拿全，排序按名字。
pub(crate) fn list_branches(workspace: &str) -> Result<Value, GitError> {
    let root = resolve_root(workspace)?;
    let head = run_git(
        &root,
        &argv(&["symbolic-ref", "--quiet", "--short", "HEAD"]),
        &RunOptions::read(),
    )
    .map(|result| trim_js(&lossy(&result.stdout)).to_owned())
    .unwrap_or_default();
    let current = if head.is_empty() { None } else { Some(head) };

    let refs = run_git(
        &root,
        &argv(&[
            "for-each-ref",
            "--format=%(refname:short)%00%(objectname:short)%00%(upstream:short)",
            "refs/heads",
        ]),
        &RunOptions::read(),
    )?;

    let mut rows: Vec<BranchRow> = Vec::new();
    for line in lossy(&refs.stdout).split('\n') {
        if trim_js(line).is_empty() {
            continue;
        }
        let mut parts = line.split('\0');
        let name = parts.next().unwrap_or("");
        let sha = parts.next().unwrap_or("");
        let upstream = parts.next().unwrap_or("");
        if name.is_empty() || sha.is_empty() {
            continue;
        }
        rows.push(BranchRow {
            name: name.to_owned(),
            sha: sha.to_owned(),
            upstream: (!upstream.is_empty()).then(|| upstream.to_owned()),
        });
    }
    // Node 用 `a.name.localeCompare(b.name)`（缺省 locale）。这里钉死 ICU 的 en 排序：
    // 无 locale 的 localeCompare 取宿主默认 locale，跨机器本就不稳定；en 与它对 ASCII
    // 分支名（含大小写混排）一致，CJK 名称的差异与 skills 排序同款、已在 crate 文档注明。
    let collator = Collator::try_new(en_collator_preferences(), CollatorOptions::default())
        .expect("the baked en collator is always constructible");
    rows.sort_by(|left, right| collator.compare(&left.name, &right.name));

    let branches: Vec<Value> = rows
        .into_iter()
        .map(|row| {
            let mut map = Map::new();
            map.insert("name".to_owned(), Value::String(row.name.clone()));
            map.insert("sha".to_owned(), Value::String(row.sha));
            if let Some(upstream) = row.upstream {
                map.insert("upstream".to_owned(), Value::String(upstream));
            }
            map.insert(
                "current".to_owned(),
                Value::Bool(current.as_deref() == Some(row.name.as_str())),
            );
            Value::Object(map)
        })
        .collect();

    let mut map = Map::new();
    if let Some(current) = &current {
        map.insert("current".to_owned(), Value::String(current.clone()));
    }
    map.insert("detached".to_owned(), Value::Bool(current.is_none()));
    map.insert("branches".to_owned(), Value::Array(branches));
    Ok(Value::Object(map))
}

/// `new Intl.Collator("en")` 的默认选项：`sensitivity: "variant"`（三级）、
/// `ignorePunctuation: false`、`numeric: false`、`caseFirst: "false"`（en 是小写在前）。
fn en_collator_preferences() -> CollatorPreferences {
    let mut preferences = CollatorPreferences::from(&locale!("en"));
    preferences.case_first = Some(CollationCaseFirst::False);
    preferences.numeric_ordering = Some(CollationNumericOrdering::False);
    preferences
}

/// `Math.floor` 之后按 JS 的 `String(number)` 形态拼参数。
fn format_js_integer(value: f64) -> String {
    if value.abs() < 1e21 {
        format!("{value:.0}")
    } else {
        let text = format!("{value:e}");
        match text.split_once('e') {
            Some((mantissa, exponent)) if !exponent.starts_with('-') => {
                format!("{mantissa}e+{exponent}")
            }
            _ => text,
        }
    }
}

fn empty_log() -> Value {
    let mut map = Map::new();
    map.insert("commits".to_owned(), Value::Array(Vec::new()));
    map.insert("hasMore".to_owned(), Value::Bool(false));
    Value::Object(map)
}

pub(crate) fn commit_value(commit: &ParsedCommit) -> Value {
    let mut map = Map::new();
    map.insert("sha".to_owned(), Value::String(commit.sha.clone()));
    map.insert("short".to_owned(), Value::String(commit.short.clone()));
    map.insert("author".to_owned(), Value::String(commit.author.clone()));
    map.insert("email".to_owned(), Value::String(commit.email.clone()));
    map.insert("time".to_owned(), Value::from(commit.time));
    map.insert(
        "parents".to_owned(),
        Value::Array(
            commit
                .parents
                .iter()
                .map(|parent| Value::String(parent.clone()))
                .collect(),
        ),
    );
    map.insert("subject".to_owned(), Value::String(commit.subject.clone()));
    if let Some(body) = &commit.body {
        map.insert("body".to_owned(), Value::String(body.clone()));
    }
    Value::Object(map)
}

/// `listLog`：空仓库返回空列表而不是报错（Node 的两条兜底都要照搬）。
pub(crate) fn list_log(workspace: &str, limit: f64, skip: f64) -> Result<Value, GitError> {
    let root = resolve_root(workspace)?;
    let limit = limit.floor().clamp(1.0, 200.0) as i64;
    let skip = skip.floor().max(0.0);

    let format = format!("--format={LOG_FORMAT}%x1e");
    let count = format!("{}", limit + 1);
    let skip_text = format_js_integer(skip);
    let result = run_git(
        &root,
        &argv(&["log", &format, "-n", &count, "--skip", &skip_text]),
        &RunOptions::read(),
    );
    let stdout = match result {
        Ok(result) => lossy(&result.stdout),
        Err(error) => {
            let message = error.message.to_lowercase();
            if message.contains("does not have any commits yet")
                || message.contains("unknown revision")
            {
                return Ok(empty_log());
            }
            if error.code == GitErrorCode::GitFailed && skip == 0.0 {
                let head = run_git(
                    &root,
                    &argv(&["rev-parse", "--verify", "HEAD"]),
                    &RunOptions::read(),
                );
                if head.is_err() {
                    return Ok(empty_log());
                }
            }
            return Err(error);
        }
    };

    let commits = parse_log(&stdout);
    let has_more = commits.len() as i64 > limit;
    let listed: Vec<Value> = commits
        .iter()
        .take(limit as usize)
        .map(commit_value)
        .collect();
    let mut map = Map::new();
    map.insert("commits".to_owned(), Value::Array(listed));
    map.insert("hasMore".to_owned(), Value::Bool(has_more));
    Ok(Value::Object(map))
}

/// `showCommit`：元信息 + 文件列表 + 补丁，文件列表按 500 截断但总数单独给。
pub(crate) fn show_commit(workspace: &str, sha: &str) -> Result<Value, GitError> {
    let root = resolve_root(workspace)?;
    let revision = trim_js(sha);
    if !is_valid_revision(revision) {
        return Err(invalid_path("sha is not a valid revision."));
    }

    let meta = run_git(
        &root,
        &argv(&["show", "-s", &format!("--format={LOG_FORMAT}"), revision]),
        &RunOptions::read(),
    )?;
    let commit = parse_log(&lossy(&meta.stdout))
        .into_iter()
        .next()
        .ok_or_else(|| GitError::new(GitErrorCode::GitFailed, "Commit not found."))?;

    let files_output = run_git(
        &root,
        &argv(&["show", "--name-status", "-z", "--format=", revision]),
        &RunOptions::read(),
    )
    .map(|result| result.stdout)
    .unwrap_or_default();

    let mut files: Vec<Value> = Vec::new();
    let text = lossy(&files_output);
    let tokens: Vec<&str> = text.split('\0').collect();
    let mut index = 0;
    while index < tokens.len() {
        let code = tokens[index];
        index += 1;
        if code.is_empty() {
            continue;
        }
        let status = code
            .chars()
            .next()
            .and_then(FileStatus::from_code)
            .unwrap_or(FileStatus::Modified);
        if code.starts_with('R') || code.starts_with('C') {
            let from = tokens.get(index).copied().unwrap_or("");
            let to = tokens.get(index + 1).copied().unwrap_or("");
            index += 2;
            if to.is_empty() {
                continue;
            }
            files.push(file_entry_value(
                to,
                (!from.is_empty()).then_some(from),
                Some(status),
                None,
            ));
        } else {
            let path = tokens.get(index).copied().unwrap_or("");
            index += 1;
            if path.is_empty() {
                continue;
            }
            files.push(file_entry_value(path, None, Some(status), None));
        }
    }

    let file_count = files.len();
    let diff = get_diff(workspace, None, DiffScope::Commit, Some(revision))?;
    let patch = diff
        .get("patch")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let truncated = diff
        .get("truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut map = Map::new();
    map.insert("commit".to_owned(), commit_value(&commit));
    map.insert(
        "files".to_owned(),
        Value::Array(files.into_iter().take(MAX_COMMIT_FILES).collect()),
    );
    map.insert("fileCount".to_owned(), Value::from(file_count));
    map.insert("patch".to_owned(), Value::String(patch));
    map.insert("truncated".to_owned(), Value::Bool(truncated));
    Ok(Value::Object(map))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_integer_formatting_keeps_full_digits() {
        assert_eq!(format_js_integer(0.0), "0");
        assert_eq!(format_js_integer(12.0), "12");
        assert_eq!(format_js_integer(1e19), "10000000000000000000");
    }
}
