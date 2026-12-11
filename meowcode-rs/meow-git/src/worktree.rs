//! 会话级 git worktree（↔ `src/server/worktree.ts`）。
//!
//! 三个入口与 Node 一一对应：
//!
//! - [`create_session_worktree`]：基于 HEAD 新建 `meowcode/<id>` 分支 + 独立检出，
//!   id = `<仓库目录 slug>-<UTC 时间戳>-<4 位随机 hex>`；
//! - [`remove_session_worktree`]：只回滚刚创建、会话落盘失败的那份；
//! - [`prune_session_worktrees`]：按数量上限清理**未被会话引用且没有用户改动**的旧 worktree，
//!   删前把 HEAD 写进 `refs/meowcode-backup/<目录名>`。
//!
//! 与 Node 的逐字对齐点：
//! - 命名、slug 规则、时间戳截断（`toISOString` 去 `-:`、`T`→`-`、取前 15 位）；
//! - `git worktree add` 的失败重试（最多 3 次）与回滚命令顺序；
//! - `dirty` 只看主工作区 porcelain 是否非空，worktree 仍基于 HEAD；
//! - 清理时的数量夹取、按创建时间排序、node_modules/.meowcode 不算改动；
//! - 失败文案与 `GitError` 的 code / message / detail 分工。
//!
//! 契约 fixtures 在 `meowcode-rs/fixtures/worktree/`，录制脚本是
//! `scripts/rust-worktree-contract.mjs`。

use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::time::{SystemTime, UNIX_EPOCH};

use icu_collator::options::CollatorOptions;
use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering};
use icu_collator::{Collator, CollatorPreferences};
use icu_locale_core::locale;
use meow_store::js::{resolve_path, trim_js};
use serde::Serialize;

use crate::error::{GitError, GitErrorCode};
use crate::exec::{RunOptions, argv, run_git};
use crate::paths::{
    canonical_path_sync, invalid_path, is_absolute_like, relative_path, resolve_abs,
};
use crate::write::with_lock;

const MAX_ATTEMPTS: usize = 3;
const ADD_TIMEOUT_MS: u64 = 60_000;
const FETCH_TIMEOUT_MS: u64 = 30_000;
const BACKUP_REF_PREFIX: &str = "refs/meowcode-backup/";
const MAX_KEEP: i64 = 100;

fn read_options() -> RunOptions {
    RunOptions::read()
}

fn timed(timeout_ms: u64) -> RunOptions {
    RunOptions {
        timeout_ms,
        ..RunOptions::read()
    }
}

/// 会话级 worktree 元数据（↔ `SessionWorktree`）。逐字段序列化成 Node 的 camelCase。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionWorktree {
    /// 调用方传进来的工作区（已 `path.resolve`）
    pub source_cwd: String,
    /// 主仓库根
    pub repo_root: String,
    /// worktree 根
    pub path: String,
    /// 新建分支名（`meowcode/<id>`）
    pub branch: String,
    /// worktree 的基点（HEAD 或可快进的上游）
    pub base_sha: String,
    /// ISO 时间戳
    pub created_at: String,
}

/// 创建结果（↔ `CreatedSessionWorktree`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatedSessionWorktree {
    pub worktree: SessionWorktree,
    /// 会话实际 cwd（worktree 根 + 原工作区相对子目录）
    pub cwd: String,
    /// 主工作区有未提交改动；worktree 仍基于 HEAD 创建
    pub dirty: bool,
}

/// 清理结果（↔ `WorktreeCleanupResult`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeCleanupResult {
    pub removed: u32,
    pub skipped_dirty: u32,
    pub skipped_referenced: u32,
    pub failed: u32,
}

/// `createSessionWorktree` 的选项。
#[derive(Debug, Clone, Copy, Default)]
pub struct CreateWorktreeOptions {
    pub fetch_upstream: bool,
}

/// `pruneSessionWorktrees` 的入参。
pub struct PruneWorktreesOptions<'a> {
    pub worktrees_dir: &'a str,
    pub max_keep: i64,
    pub referenced_paths: &'a [String],
}

fn resolve_or(value: &str) -> String {
    resolve_path(value).unwrap_or_else(|| value.to_owned())
}

fn git_text(cwd: &str, args: &[&str], options: &RunOptions) -> Result<String, GitError> {
    let result = run_git(cwd, &argv(args), options)?;
    Ok(trim_js(&String::from_utf8_lossy(&result.stdout)).to_owned())
}

fn path_exists(target: &str) -> bool {
    fs::symlink_metadata(target).is_ok()
}

fn branch_exists(repo_root: &str, branch: &str) -> bool {
    run_git(
        repo_root,
        &argv(&[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}"),
        ]),
        &timed(10_000),
    )
    .is_ok()
}

/// `path.basename`：结尾分隔符要先剥掉，根路径返回空串。
fn basename(value: &str) -> String {
    Path::new(value)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `path.dirname`：Windows 上同时认 `/` 与 `\`。
fn dirname(value: &str) -> String {
    match Path::new(value).parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_string_lossy().into_owned(),
        _ => value.to_owned(),
    }
}

fn join_path(root: &str, relative: &str) -> String {
    if relative.is_empty() {
        return root.to_owned();
    }
    let separator = std::path::MAIN_SEPARATOR;
    if root.ends_with(separator) {
        format!("{root}{relative}")
    } else {
        format!("{root}{separator}{relative}")
    }
}

/// `slugify`：小写、非 `[a-z0-9._-]` 连续段折叠成 `-`、去首尾 `-`、截 32 位。
fn slugify(value: &str) -> String {
    let mut out = String::new();
    let mut in_gap = false;
    for character in value.to_lowercase().chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
            out.push(character);
            in_gap = false;
        } else if !in_gap {
            out.push('-');
            in_gap = true;
        }
    }
    let trimmed = out.trim_matches('-');
    let sliced: String = trimmed.chars().take(32).collect();
    if sliced.is_empty() {
        "repo".to_owned()
    } else {
        sliced
    }
}

/// `civil_from_days`（Howard Hinnant）：Unix 纪元天数 → 公历年月日。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_position = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_position + 2) / 5 + 1) as u32;
    let month = if month_position < 10 {
        month_position + 3
    } else {
        month_position - 9
    } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

/// `Date#toISOString()`：UTC、毫秒三位、`Z` 结尾。
fn iso_string(now: SystemTime) -> String {
    let millis = now
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0);
    let seconds = millis.div_euclid(1_000);
    let remainder = millis.rem_euclid(1_000);
    let days = seconds.div_euclid(86_400);
    let second_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = second_of_day / 3_600;
    let minute = (second_of_day % 3_600) / 60;
    let second = second_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{remainder:03}Z")
}

/// `stamp`：`2026-01-02T03:04:05.000Z` → `20260102-030405`。
fn stamp(now: SystemTime) -> String {
    let iso = iso_string(now);
    let compact: String = iso
        .chars()
        .filter(|character| *character != '-' && *character != ':')
        .collect();
    compact.replacen('T', "-", 1).chars().take(15).collect()
}

/// `randomBytes(2).toString("hex")` 的 4 位 hex 后缀。
///
/// 不引入随机数 crate：时间纳秒、进程号与进程内计数器经 splitmix64 混合，取低 16 位。
/// 同毫秒内的连续调用由计数器区分；真撞了也有 create 的 3 次重试兜底。
fn random_suffix() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let mut value = nanos
        ^ (u64::from(std::process::id()) << 32)
        ^ COUNTER
            .fetch_add(1, AtomicOrdering::Relaxed)
            .wrapping_mul(0x9E37_79B9_7F4A_7C15);
    value = value.wrapping_add(0x9E37_79B9_7F4A_7C15);
    value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    value ^= value >> 31;
    format!("{:04x}", value & 0xffff)
}

/// node_modules 不随 worktree 检出：尽力链接回原目录。失败不影响创建。
fn link_node_modules(source: &str, target: &str) {
    if source == target {
        return;
    }
    if !fs::metadata(source)
        .map(|meta| meta.is_dir())
        .unwrap_or(false)
    {
        return;
    }
    if path_exists(target) {
        return;
    }
    if let Some(parent) = Path::new(target).parent() {
        let _ = fs::create_dir_all(parent);
    }
    #[cfg(windows)]
    {
        if create_junction(source, target).is_ok() {
            return;
        }
        let _ = std::os::windows::fs::symlink_dir(source, target);
    }
    #[cfg(not(windows))]
    {
        let _ = std::os::unix::fs::symlink(source, target);
    }
}

/// `fs.symlink(source, target, "junction")` 的等价物：`cmd /C mklink /J` 不需要
/// 开发者模式或管理员权限（std 的 `symlink_dir` 需要）。
#[cfg(windows)]
fn create_junction(source: &str, target: &str) -> io::Result<()> {
    use std::os::windows::process::CommandExt;
    let status = Command::new("cmd")
        .arg("/C")
        .arg("mklink")
        .arg("/J")
        .arg(target)
        .arg(source)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other("mklink /J failed"))
    }
}

/// 创建 worktree。基于 HEAD 的 SHA，不包含主工作区未提交改动。
/// 失败时清理本次新建的分支/目录；主工作区脏不阻止创建。
pub fn create_session_worktree(
    source_cwd: &str,
    worktrees_dir: &str,
    options: CreateWorktreeOptions,
) -> Result<CreatedSessionWorktree, GitError> {
    let source = resolve_or(source_cwd);
    let real_source = canonical_path_sync(&source);
    let metadata = fs::metadata(&source)
        .map_err(|_| invalid_path(format!("Workspace does not exist: {source}")))?;
    if !metadata.is_dir() {
        return Err(invalid_path(format!(
            "Workspace is not a directory: {source}"
        )));
    }

    let git_root = resolve_or(&git_text(
        &source,
        &["rev-parse", "--show-toplevel"],
        &read_options(),
    )?);
    // git 返回 realpath（短路径/junction 会展开）；映射回 source 的词法写法，
    // 否则 source 子目录会被判成工作区外，返回值也和调用方传入的路径对不上
    let repo_root = resolve_abs(&source, &relative_path(&real_source, &git_root));

    if options.fetch_upstream {
        let upstream = git_text(
            &repo_root,
            &[
                "rev-parse",
                "--abbrev-ref",
                "--symbolic-full-name",
                "@{upstream}",
            ],
            &read_options(),
        )
        .unwrap_or_default();
        let remote = match upstream.find('/') {
            Some(index) if index > 0 => &upstream[..index],
            _ => "",
        };
        let fetch_args = if remote.is_empty() {
            vec!["fetch", "--prune"]
        } else {
            vec!["fetch", "--prune", remote]
        };
        // 尽力而为：没 remote / 离线 / 鉴权失败都不阻止创建
        let _ = run_git(&repo_root, &argv(&fetch_args), &timed(FETCH_TIMEOUT_MS));
    }

    let mut base_sha = git_text(
        &repo_root,
        &["rev-parse", "--verify", "HEAD"],
        &read_options(),
    )
    .map_err(|error| {
        GitError::with_detail(
            GitErrorCode::GitFailed,
            "This repository has no commits yet; create an initial commit before using a worktree.",
            error.message.clone(),
        )
    })?;

    // 只有 HEAD 是上游祖先（可快进）时才用上游 SHA；本地已有未推送提交时保持 HEAD，
    // 避免 worktree 意外丢掉本地已提交的工作。
    if options.fetch_upstream {
        let upstream_sha = git_text(
            &repo_root,
            &["rev-parse", "--verify", "@{upstream}"],
            &read_options(),
        )
        .unwrap_or_default();
        if !upstream_sha.is_empty() && upstream_sha != base_sha {
            let fast_forwardable = run_git(
                &repo_root,
                &argv(&["merge-base", "--is-ancestor", &base_sha, &upstream_sha]),
                &timed(10_000),
            )
            .is_ok();
            if fast_forwardable {
                base_sha = upstream_sha;
            }
        }
    }

    let dirty = !git_text(
        &repo_root,
        &["status", "--porcelain=v1", "--untracked-files=normal"],
        &read_options(),
    )?
    .is_empty();

    fs::create_dir_all(worktrees_dir).map_err(|error| {
        GitError::new(
            GitErrorCode::GitFailed,
            format!("Could not create worktrees directory: {error}"),
        )
    })?;

    with_lock(|| {
        let now = SystemTime::now();
        create_with_naming(
            &source,
            &repo_root,
            worktrees_dir,
            &base_sha,
            dirty,
            &stamp(now),
            &iso_string(now),
            random_suffix,
        )
    })
}

/// 创建的核心：时间戳与随机后缀由调用方注入，便于单测固定命名。
#[allow(clippy::too_many_arguments)]
fn create_with_naming(
    source: &str,
    repo_root: &str,
    worktrees_dir: &str,
    base_sha: &str,
    dirty: bool,
    stamp_text: &str,
    created_at: &str,
    mut next_suffix: impl FnMut() -> String,
) -> Result<CreatedSessionWorktree, GitError> {
    let base_name = slugify(&basename(repo_root));
    let mut last_error: Option<GitError> = None;
    for _attempt in 0..MAX_ATTEMPTS {
        let id = format!("{base_name}-{stamp_text}-{}", next_suffix());
        let branch = format!("meowcode/{id}");
        let worktree_root = join_path(worktrees_dir, &id);
        if path_exists(&worktree_root) || branch_exists(repo_root, &branch) {
            continue;
        }
        if let Err(error) = run_git(
            repo_root,
            &argv(&["worktree", "add", "-b", &branch, &worktree_root, base_sha]),
            &timed(ADD_TIMEOUT_MS),
        ) {
            last_error = Some(error);
            let _ = run_git(
                repo_root,
                &argv(&["worktree", "remove", "--force", &worktree_root]),
                &timed(30_000),
            );
            let _ = run_git(repo_root, &argv(&["branch", "-D", &branch]), &timed(15_000));
            continue;
        }

        let relative = relative_path(repo_root, source);
        let session_cwd = if !relative.is_empty()
            && !relative.starts_with("..")
            && !is_absolute_like(&relative)
        {
            join_path(&worktree_root, &relative)
        } else {
            worktree_root.clone()
        };
        let _ = fs::create_dir_all(&session_cwd);
        link_node_modules(
            &join_path(repo_root, "node_modules"),
            &join_path(&worktree_root, "node_modules"),
        );
        if session_cwd != worktree_root {
            link_node_modules(
                &join_path(source, "node_modules"),
                &join_path(&session_cwd, "node_modules"),
            );
        }

        return Ok(CreatedSessionWorktree {
            worktree: SessionWorktree {
                source_cwd: source.to_owned(),
                repo_root: repo_root.to_owned(),
                path: worktree_root,
                branch,
                base_sha: base_sha.to_owned(),
                created_at: created_at.to_owned(),
            },
            cwd: session_cwd,
            dirty,
        });
    }
    Err(GitError {
        code: GitErrorCode::GitFailed,
        message: "Could not create a git worktree (path or branch kept colliding).".to_owned(),
        detail: last_error.map(|error| error.message),
    })
}

/// 只用于刚创建但会话落盘失败的兜底回滚；不碰已有用户数据。失败一律吞掉。
pub fn remove_session_worktree(worktree: &SessionWorktree) {
    let _ = with_lock(|| {
        let _ = run_git(
            &worktree.repo_root,
            &argv(&["worktree", "remove", "--force", &worktree.path]),
            &timed(30_000),
        );
        let _ = run_git(
            &worktree.repo_root,
            &argv(&["branch", "-D", &worktree.branch]),
            &timed(15_000),
        );
        Ok(())
    });
}

fn normalize_worktree_path(value: &str) -> String {
    let resolved = resolve_or(value);
    if cfg!(windows) {
        resolved.to_lowercase()
    } else {
        resolved
    }
}

fn is_git_worktree(dir: &str) -> bool {
    fs::symlink_metadata(join_path(dir, ".git"))
        .map(|info| info.file_type().is_file() || info.file_type().is_dir())
        .unwrap_or(false)
}

/// node_modules 是创建时链接进来的，.meowcode 是运行时产物：都不算用户的未提交改动。
fn meaningful_status_lines(text: &str) -> usize {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !trim_js(line).is_empty())
        .filter(|line| {
            let target: String = line.chars().skip(3).collect();
            !target
                .split(['\\', '/'])
                .any(|segment| segment == "node_modules" || segment == ".meowcode")
        })
        .count()
}

fn created_ms(metadata: &fs::Metadata) -> f64 {
    let millis = |time: io::Result<SystemTime>| {
        time.ok()
            .and_then(|value| value.duration_since(UNIX_EPOCH).ok())
            .map(|elapsed| elapsed.as_secs_f64() * 1000.0)
            .filter(|value| *value != 0.0)
    };
    millis(metadata.created())
        .or_else(|| millis(metadata.modified()))
        .unwrap_or(0.0)
}

fn worktree_common_dir(worktree_path: &str) -> Option<String> {
    if let Ok(text) = git_text(
        worktree_path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        &read_options(),
    ) {
        return Some(resolve_or(&text));
    }
    git_text(
        worktree_path,
        &["rev-parse", "--git-common-dir"],
        &read_options(),
    )
    .ok()
    .map(|text| resolve_abs(worktree_path, &text))
}

fn en_collator_preferences() -> CollatorPreferences {
    let mut preferences = CollatorPreferences::from(&locale!("en"));
    preferences.case_first = Some(CollationCaseFirst::False);
    preferences.numeric_ordering = Some(CollationNumericOrdering::False);
    preferences
}

/// 清理超过数量限制的旧 worktree。
///
/// 只删「没有被任何会话引用、且没有用户未提交改动」的目录：
///  - 被会话引用的（包括已归档会话）永远保留，避免打开旧会话时目录消失；
///  - 有未提交改动的保留（Git 备份只能保证已提交内容，不能保证工作区文件）；
///  - 删除前把 HEAD 写进 `refs/meowcode-backup/<目录名>`，之后可从备份恢复。
pub fn prune_session_worktrees(options: PruneWorktreesOptions<'_>) -> WorktreeCleanupResult {
    let mut result = WorktreeCleanupResult::default();
    let limit = options.max_keep.clamp(1, MAX_KEEP);
    let Ok(entries) = fs::read_dir(options.worktrees_dir) else {
        return result;
    };

    let mut worktrees: Vec<(String, f64)> = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
            continue;
        }
        let dir = join_path(options.worktrees_dir, &entry.file_name().to_string_lossy());
        if !is_git_worktree(&dir) {
            continue;
        }
        let Ok(metadata) = fs::metadata(&dir) else {
            continue;
        };
        worktrees.push((dir, created_ms(&metadata)));
    }
    if worktrees.len() as i64 <= limit {
        return result;
    }

    let referenced: HashSet<String> = options
        .referenced_paths
        .iter()
        .map(|item| normalize_worktree_path(item))
        .collect();
    let collator = Collator::try_new(en_collator_preferences(), CollatorOptions::default())
        .expect("the baked en collator is always constructible");
    worktrees.sort_by(|left, right| {
        left.1
            .partial_cmp(&right.1)
            .unwrap_or(Ordering::Equal)
            .then_with(|| collator.compare(&left.0, &right.0))
    });

    let mut remaining = worktrees.len() as i64;
    for (candidate, _) in worktrees {
        if remaining <= limit {
            break;
        }
        if referenced.contains(&normalize_worktree_path(&candidate)) {
            result.skipped_referenced += 1;
            continue;
        }
        let status = git_text(
            &candidate,
            &["status", "--porcelain=v1", "--untracked-files=normal"],
            &read_options(),
        );
        let Ok(status) = status else {
            result.failed += 1;
            continue;
        };
        if meaningful_status_lines(&status) > 0 {
            result.skipped_dirty += 1;
            continue;
        }

        let Some(common_dir) = worktree_common_dir(&candidate) else {
            result.failed += 1;
            continue;
        };
        let repo_root = dirname(&common_dir);
        let head =
            git_text(&candidate, &["rev-parse", "HEAD"], &read_options()).unwrap_or_default();
        if head.is_empty() {
            result.failed += 1;
            continue;
        }
        let branch = git_text(
            &candidate,
            &["rev-parse", "--abbrev-ref", "HEAD"],
            &read_options(),
        )
        .unwrap_or_default();
        let backup_ref = format!("{BACKUP_REF_PREFIX}{}", basename(&candidate));
        if run_git(
            &repo_root,
            &argv(&["update-ref", &backup_ref, &head]),
            &timed(15_000),
        )
        .is_err()
        {
            result.failed += 1;
            continue;
        }
        if run_git(
            &repo_root,
            &argv(&["worktree", "remove", "--force", &candidate]),
            &timed(30_000),
        )
        .is_err()
        {
            result.failed += 1;
            continue;
        }
        if branch.starts_with("meowcode/") {
            let _ = run_git(
                &repo_root,
                &argv(&["branch", "-D", &branch]),
                &timed(15_000),
            );
        }
        result.removed += 1;
        remaining -= 1;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed_repo(name: &str) -> String {
        let root =
            std::env::temp_dir().join(format!("meow-worktree-unit-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root_text = root.to_string_lossy().into_owned();
        run_git(
            &root_text,
            &argv(&["init", "-q", "-b", "main"]),
            &read_options(),
        )
        .unwrap();
        run_git(
            &root_text,
            &argv(&["config", "user.name", "Meow Test"]),
            &read_options(),
        )
        .unwrap();
        run_git(
            &root_text,
            &argv(&["config", "user.email", "test@example.com"]),
            &read_options(),
        )
        .unwrap();
        fs::write(root.join("a.txt"), "hello\n").unwrap();
        run_git(&root_text, &argv(&["add", "-A"]), &read_options()).unwrap();
        run_git(
            &root_text,
            &argv(&["commit", "-q", "-m", "init"]),
            &read_options(),
        )
        .unwrap();
        root_text
    }

    #[test]
    fn naming_matches_the_node_shape() {
        let now = UNIX_EPOCH + std::time::Duration::from_millis(1_767_323_045_000);
        assert_eq!(iso_string(now), "2026-01-02T03:04:05.000Z");
        assert_eq!(stamp(now), "20260102-030405");
        assert_eq!(slugify("MuLiu 的 Meow Code!!"), "muliu-meow-code");
        assert_eq!(slugify("---"), "repo");
        assert_eq!(slugify(&"a".repeat(40)), "a".repeat(32));
    }

    #[test]
    fn collision_loop_skips_an_existing_branch_and_retries() {
        let root = seed_repo("branch-collision");
        let worktrees = join_path(&root, "worktrees");
        fs::create_dir_all(&worktrees).unwrap();
        let base_name = slugify(&basename(&root));
        let taken = format!("meowcode/{base_name}-20260102-030405-aaaa");
        run_git(&root, &argv(&["branch", &taken]), &read_options()).unwrap();
        let mut suffixes = ["aaaa", "bbbb"].into_iter();
        let created = create_with_naming(
            &root,
            &root,
            &worktrees,
            "HEAD",
            false,
            "20260102-030405",
            "2026-01-02T03:04:05.000Z",
            || suffixes.next().unwrap().to_owned(),
        )
        .unwrap();
        assert!(created.worktree.branch.ends_with("-bbbb"));
        remove_session_worktree(&created.worktree);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn collision_loop_reports_the_same_message_after_three_attempts() {
        let root = seed_repo("path-collision");
        let worktrees = join_path(&root, "worktrees");
        fs::create_dir_all(&worktrees).unwrap();
        let base_name = slugify(&basename(&root));
        fs::create_dir_all(join_path(
            &worktrees,
            &format!("{base_name}-20260102-030405-cccc"),
        ))
        .unwrap();
        let mut attempts = 0;
        let error = create_with_naming(
            &root,
            &root,
            &worktrees,
            "HEAD",
            false,
            "20260102-030405",
            "2026-01-02T03:04:05.000Z",
            || {
                attempts += 1;
                "cccc".to_owned()
            },
        )
        .unwrap_err();
        assert_eq!(attempts, 3);
        assert_eq!(error.code, GitErrorCode::GitFailed);
        assert_eq!(
            error.message,
            "Could not create a git worktree (path or branch kept colliding)."
        );
        let _ = fs::remove_dir_all(&root);
    }
}
