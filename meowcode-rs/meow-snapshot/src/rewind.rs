//! 回滚引擎（对齐 `src/server/rewind.ts`）：plan / apply / undo 三段式。
//!
//! - `planRewind`：纯只读，构建逐文件动作；目标态 = `buildTarget(indexN, base)`。
//! - `applyRewind`：先落 journal（撤销的数据源），再逐文件应用；任一失败按 journal 逆序还原。
//! - `planUndo` / `applyUndo`：把 journal.before 当目标态改回去。
//!
//! 进程级互斥与 Node 一致：两个窗口不能同时对同一工作区回滚。锁是模块级 `Mutex`。

use std::fs;
use std::path::Path;
use std::sync::Mutex;

use meow_edit::{count_diff_stats, render_diff};
use serde_json::Value;

use crate::atomic::write_bytes_atomic;
use crate::clock::{Clock, RewindIds, format_iso_millis};
use crate::error::{RewindError, SnapshotError};
use crate::model::{
    ApplyRewindResult, ApplyUndoResult, Conflict, ConversationCounts, DerivedSession, FileAction,
    JournalFile, PlanCheckpoint, RewindFileAction, RewindJournal, RewindMode, RewindPlan,
    SNAPSHOT_SKIPPED, SessionView, SkipEntry, SkipReason, SnapshotFiles, UndoPlan, UndoableRewind,
    build_target,
};
use crate::paths::{is_absolute, resolve, resolve_target};
use crate::store::{SnapshotStore, hash_file_bytes};

/// 回滚函数的不确定量：计划 id / 回滚 id 的生成与 journal 的 `createdAt`。
pub struct RewindEnv<'a> {
    pub clock: &'a dyn Clock,
    pub ids: &'a mut dyn RewindIds,
}

impl RewindEnv<'_> {
    pub fn now_ms(&self) -> i64 {
        self.clock.now_ms()
    }
}

/// `applyRewind` 的会话派生回调；both / conversation 模式在文件落定后调用。
pub type DeriveFn<'a> = &'a mut dyn FnMut(&RewindPlan) -> Result<DerivedSession, RewindError>;

/// 进程级互斥：防止两个窗口同时对同一工作区回滚。
static REWIND_LOCK: Mutex<()> = Mutex::new(());

fn lock_rewind() -> std::sync::MutexGuard<'static, ()> {
    REWIND_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// `sha256Bytes(bytes)`。
pub use crate::sha256::sha256_hex as sha256_bytes;

/// 构建回滚计划（纯只读）。
pub fn plan_rewind(
    session: &SessionView,
    checkpoint_id: &str,
    mode: RewindMode,
    store: &mut SnapshotStore,
    keep_new_files: bool,
    env: &mut RewindEnv<'_>,
) -> Result<RewindPlan, RewindError> {
    let cut_index = session
        .entries
        .iter()
        .position(|entry| entry.kind == "checkpoint" && entry.id.as_deref() == Some(checkpoint_id))
        .ok_or_else(RewindError::checkpoint_not_found)?;
    let cut_entry = &session.entries[cut_index];
    if mode != RewindMode::Conversation && cut_entry.snapshot.is_none() {
        return Err(RewindError::no_snapshot());
    }

    let mut target = SnapshotFiles::new();
    if let Some(reference) = cut_entry.snapshot.as_ref() {
        if resolve(&reference.cwd) != resolve(&session.cwd) {
            return Err(RewindError::cwd_changed());
        }
        let Some(index) = store.read_index_file(&reference.file)? else {
            return Err(RewindError::snapshot_expired());
        };
        let base = read_base_files(store.dir())?;
        target = build_target(&index, &base);
    }

    store.ensure_state();
    let known = store.state_snapshot();

    let mut paths: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for path in target.keys() {
        if seen.insert(path.clone()) {
            paths.push(path.clone());
        }
    }
    if mode != RewindMode::Conversation {
        for path in known.keys() {
            if seen.insert(path.clone()) {
                paths.push(path.clone());
            }
        }
    }

    let mut files: Vec<RewindFileAction> = Vec::new();
    let mut skipped: Vec<SkipEntry> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut requires_force = false;

    for path in paths {
        let want = target.get(&path);
        let want_present = want.is_some();
        let was = known.get(&path);
        let abs = resolve_target(&session.cwd, &path);
        let disk = match hash_file_bytes(Path::new(&abs))? {
            Some(disk) => disk,
            None => {
                if want_present {
                    skipped.push(SkipEntry {
                        path,
                        reason: SkipReason::Unreadable.as_str().to_owned(),
                    });
                }
                continue;
            }
        };

        let Some(want) = want else {
            // N 时刻索引里没有、base 也没有 → N 之后才首次被 Agent 碰过 → 该点不存在 → 删除
            if disk.sha.is_none() {
                continue;
            }
            let bytes = disk
                .bytes
                .as_ref()
                .map(|bytes| bytes.len() as u64)
                .unwrap_or(0);
            if keep_new_files {
                files.push(RewindFileAction::unchanged_bytes(&path, bytes));
            } else {
                files.push(RewindFileAction::delete(&path, bytes, None));
            }
            continue;
        };

        if matches!(want, Value::String(sha) if sha == SNAPSHOT_SKIPPED) {
            files.push(RewindFileAction::unchanged_skipped(
                &path,
                SkipReason::TooLarge,
            ));
            skipped.push(SkipEntry {
                path,
                reason: SkipReason::TooLarge.as_str().to_owned(),
            });
            continue;
        }

        let want_sha = match want {
            Value::String(sha) => Some(sha.as_str()),
            _ => None,
        };
        if want_sha == disk.sha.as_deref() {
            files.push(RewindFileAction::unchanged(&path));
            continue;
        }

        // 冲突判定：磁盘内容 ≠ 上次已知态 → 被外部修改过（不丢内容的重建不算）
        let mut conflict = None;
        match was {
            Some(was_value) => {
                if let Some(disk_sha) = disk.sha.as_deref() {
                    let same = matches!(was_value, Value::String(sha) if sha == disk_sha);
                    if !same {
                        conflict = Some(Conflict::ModifiedOnDisk);
                    }
                }
            }
            None => warnings.push(format!(
                "无法确认 {path} 是否被外部修改过（快照基线缺失）。"
            )),
        }
        if conflict.is_some() || is_absolute(&path) {
            requires_force = true;
        }

        if matches!(want, Value::Null) {
            // N 时刻该文件不存在 → 删除（Agent 在 N 之前创建/修改过它）；keepNewFiles 可保留
            if disk.sha.is_some() && !keep_new_files {
                let bytes = disk
                    .bytes
                    .as_ref()
                    .map(|bytes| bytes.len() as u64)
                    .unwrap_or(0);
                files.push(RewindFileAction::delete(&path, bytes, conflict));
            } else if conflict.is_some() {
                files.push(RewindFileAction::unchanged_conflict(
                    &path,
                    conflict.expect("刚判定有冲突"),
                ));
            } else {
                files.push(RewindFileAction::unchanged(&path));
            }
            continue;
        }

        let want_sha = want_sha.expect("非 null / 非哨兵的 want 一定是 sha 字符串");
        let Some(want_bytes) = store.read_blob(want_sha)? else {
            skipped.push(SkipEntry {
                path,
                reason: SkipReason::Unreadable.as_str().to_owned(),
            });
            continue;
        };
        let (added, removed) = match &disk.bytes {
            Some(disk_bytes) if !is_binary_buffer(disk_bytes) && !is_binary_buffer(&want_bytes) => {
                let (added, removed) = diff_counts(&path, disk_bytes, &want_bytes);
                (Some(added), Some(removed))
            }
            _ => (None, None),
        };
        files.push(RewindFileAction::restore(
            &path,
            want_sha,
            want_bytes.len() as u64,
            added,
            removed,
            conflict,
        ));
    }

    let total_messages = session.message_count;
    let cut_message_count = session.message_index_before(cut_index);
    let plan_id = env.ids.next_plan_id(env.clock.now_ms());
    Ok(RewindPlan {
        plan_id,
        mode,
        checkpoint: PlanCheckpoint {
            id: cut_entry
                .id
                .clone()
                .unwrap_or_else(|| checkpoint_id.to_owned()),
            label: cut_entry.label.clone().filter(|label| !label.is_empty()),
            timestamp: cut_entry.timestamp.clone().unwrap_or_default(),
            message_index: cut_message_count,
        },
        cwd: session.cwd.clone(),
        files,
        skipped,
        conversation: ConversationCounts {
            drop_messages: total_messages.saturating_sub(cut_message_count),
            total_messages,
        },
        warnings,
        requires_force,
    })
}

/// 执行回滚：journal → 逐文件应用（失败逆序还原）→ 会话派生 → state 对齐。
pub fn apply_rewind(
    session: &SessionView,
    plan: &RewindPlan,
    store: &mut SnapshotStore,
    force: bool,
    derive: Option<DeriveFn<'_>>,
    env: &mut RewindEnv<'_>,
) -> Result<ApplyRewindResult, RewindError> {
    if plan.requires_force && !force {
        return Err(RewindError::needs_force_rewind());
    }
    let changes: Vec<&RewindFileAction> = plan
        .files
        .iter()
        .filter(|file| file.action != FileAction::Unchanged)
        .collect();

    let _guard = lock_rewind();
    let now_ms = env.clock.now_ms();
    let rewind_id = env.ids.next_rewind_id(now_ms);

    // 1) journal：回滚前磁盘态
    let mut journal_files: Vec<JournalFile> = Vec::new();
    for file in &changes {
        let abs = resolve_target(&session.cwd, &file.path);
        let disk = hash_file_bytes(Path::new(&abs))?;
        let mut before = None;
        if let Some(disk) = disk {
            if let Some(bytes) = disk.bytes {
                before = Some(store.ensure_blob(&bytes)?);
            }
        }
        journal_files.push(JournalFile {
            path: file.path.clone(),
            before,
            after: file.target.clone().flatten(),
        });
    }
    let journal = RewindJournal {
        version: 1,
        rewind_id: rewind_id.clone(),
        created_at: format_iso_millis(now_ms),
        mode: plan.mode.as_str().to_owned(),
        checkpoint_id: plan.checkpoint.id.clone(),
        source_session_id: session.id.clone(),
        source_file_path: session.file_path.clone(),
        files: journal_files.clone(),
    };
    let journal_path = store.journal_file(&rewind_id)?;
    meow_fs::write_json_atomic(&journal_path, &journal.to_value(), false)
        .map_err(SnapshotError::Io)?;

    // 2) 应用；失败按 journal 逆序还原已应用项
    let mut done: Vec<String> = Vec::new();
    let applied = (|| -> Result<(), RewindError> {
        for file in &changes {
            let abs = resolve_target(&session.cwd, &file.path);
            match file.action {
                FileAction::Delete => {
                    remove_force(Path::new(&abs))?;
                }
                FileAction::Restore => {
                    let Some(target) = file.target.as_ref().and_then(|target| target.as_deref())
                    else {
                        continue;
                    };
                    let Some(bytes) = store.read_blob(target)? else {
                        return Err(RewindError::blob_missing(&file.path));
                    };
                    if let Some(parent) = Path::new(&abs).parent() {
                        fs::create_dir_all(parent)?;
                    }
                    write_bytes_atomic(Path::new(&abs), &bytes)?;
                }
                FileAction::Unchanged => continue,
            }
            done.push(file.path.clone());
        }
        Ok(())
    })();
    if let Err(error) = applied {
        revert_applied(session, store, &journal_files, &done);
        return Err(wrap_apply_error(error));
    }

    // 3) 会话派生（文件已落定）；失败 → 文件还原
    let mut derived = None;
    if plan.mode != RewindMode::Code {
        let Some(callback) = derive else {
            revert_applied(session, store, &journal_files, &done);
            return Err(RewindError::derive_failed(
                "derive callback is required for both/conversation mode",
            ));
        };
        match callback(plan) {
            Ok(session) => derived = Some(session),
            Err(error) => {
                revert_applied(session, store, &journal_files, &done);
                return Err(match error {
                    RewindError::Code(..) => error,
                    other => RewindError::derive_failed(other.message()),
                });
            }
        }
    }

    // 4) state 对齐：磁盘现在就是 target；被删除的路径从已知态里移除
    let mut next_target = SnapshotFiles::new();
    for file in &changes {
        next_target.set_sha(&file.path, file.target.clone().flatten().as_deref());
    }
    store.assign_state(&next_target);
    for file in &changes {
        if file.action == FileAction::Delete {
            store.forget(&file.path);
        }
    }
    store.persist_state();

    Ok(ApplyRewindResult {
        rewind_id,
        applied: changes
            .iter()
            .filter(|file| file.action == FileAction::Restore)
            .count() as u64,
        deleted: changes
            .iter()
            .filter(|file| file.action == FileAction::Delete)
            .count() as u64,
        entry_session_id: derived
            .as_ref()
            .map(|session| session.id.clone())
            .unwrap_or_else(|| session.id.clone()),
        derived,
    })
}

/// 当前会话最近一次可撤销的回滚（journal 过期/丢失 → 不可撤销）。
pub fn find_undoable(session: &SessionView, store: &SnapshotStore) -> Option<UndoableRewind> {
    let rewind = session.last_rewind.as_ref()?;
    let path = store.journal_file(&rewind.journal).ok()?;
    let journal = read_journal(&path).ok()??;
    if journal.rewind_id != rewind.journal {
        return None;
    }
    Some(UndoableRewind {
        rewind_id: rewind.journal.clone(),
        checkpoint_id: rewind.checkpoint_id.clone(),
        mode: rewind.mode,
        created_at: rewind.timestamp.clone(),
        file_count: rewind.file_count,
        source_session_id: rewind
            .source_session_id
            .clone()
            .unwrap_or_else(|| journal.source_session_id.clone()),
        source_file_path: journal.source_file_path.clone(),
    })
}

/// 撤销计划：把 journal.before 当目标态（撤销 = 把文件从 after 改回 before）。
pub fn plan_undo(
    session: &SessionView,
    store: &SnapshotStore,
    rewind_id: Option<&str>,
    env: &mut RewindEnv<'_>,
) -> Result<(UndoPlan, RewindJournal), RewindError> {
    let rewind = session
        .last_rewind
        .as_ref()
        .ok_or_else(RewindError::nothing_to_undo)?;
    if let Some(requested) = rewind_id {
        if rewind.journal != requested {
            return Err(RewindError::nothing_to_undo());
        }
    }
    let path = store.journal_file(&rewind.journal)?;
    let Some(journal) = read_journal(&path)? else {
        return Err(RewindError::undo_expired());
    };
    let mut files = Vec::new();
    let mut warnings = Vec::new();
    let mut requires_force = false;
    // 逆序：journal 记录的是「回滚把 path 从 before 改成 after」，撤销即改回
    for entry in journal.files.iter().rev() {
        let abs = resolve_target(&session.cwd, &entry.path);
        let disk = match hash_file_bytes(Path::new(&abs))? {
            Some(disk) => disk,
            None => {
                warnings.push(format!("无法读取 {}，已跳过。", entry.path));
                continue;
            }
        };
        if entry.before.is_none() {
            if disk.sha.is_none() {
                continue;
            }
            let bytes = disk
                .bytes
                .as_ref()
                .map(|bytes| bytes.len() as u64)
                .unwrap_or(0);
            files.push(RewindFileAction::delete_undo(&entry.path, bytes));
            continue;
        }
        let before = entry.before.as_deref().expect("刚判过非空");
        if disk.sha.as_deref() == Some(before) {
            continue;
        }
        // 撤销目标 ≠ 磁盘现状；若磁盘也不等于 after（回滚后又被改过）→ 冲突
        let mut conflict = None;
        if let Some(disk_sha) = disk.sha.as_deref() {
            if entry.after.as_deref() != Some(disk_sha) {
                conflict = Some(Conflict::ModifiedOnDisk);
            }
        }
        if conflict.is_some() {
            requires_force = true;
        }
        let Some(bytes) = store.read_blob(before)? else {
            warnings.push(format!("快照内容缺失：{}，已跳过。", entry.path));
            continue;
        };
        let (added, removed) = match &disk.bytes {
            Some(disk_bytes) if !is_binary_buffer(disk_bytes) && !is_binary_buffer(&bytes) => {
                let (added, removed) = diff_counts(&entry.path, disk_bytes, &bytes);
                (Some(added), Some(removed))
            }
            _ => (None, None),
        };
        files.push(RewindFileAction::restore(
            &entry.path,
            before,
            bytes.len() as u64,
            added,
            removed,
            conflict,
        ));
    }
    let plan_id = env.ids.next_plan_id(env.clock.now_ms());
    Ok((
        UndoPlan {
            plan_id,
            files,
            warnings,
            requires_force,
        },
        journal,
    ))
}

/// 执行撤销：把文件改回 journal.before；state 同步回滚。
pub fn apply_undo(
    session: &SessionView,
    plan: &UndoPlan,
    store: &mut SnapshotStore,
    force: bool,
) -> Result<ApplyUndoResult, RewindError> {
    if plan.requires_force && !force {
        return Err(RewindError::needs_force_undo());
    }
    let _guard = lock_rewind();
    let mut restored = 0u64;
    let mut deleted = 0u64;
    let mut done: Vec<(String, Option<String>)> = Vec::new();
    let outcome = (|| -> Result<(), RewindError> {
        for file in &plan.files {
            let abs = resolve_target(&session.cwd, &file.path);
            match file.action {
                FileAction::Delete => {
                    remove_force(Path::new(&abs))?;
                    deleted += 1;
                }
                FileAction::Restore => {
                    let Some(target) = file.target.as_ref().and_then(|target| target.as_deref())
                    else {
                        continue;
                    };
                    let Some(bytes) = store.read_blob(target)? else {
                        return Err(RewindError::blob_missing(&file.path));
                    };
                    if let Some(parent) = Path::new(&abs).parent() {
                        fs::create_dir_all(parent)?;
                    }
                    write_bytes_atomic(Path::new(&abs), &bytes)?;
                    restored += 1;
                }
                FileAction::Unchanged => continue,
            }
            done.push((file.path.clone(), file.target.clone().flatten()));
        }
        Ok(())
    })();
    if let Err(error) = outcome {
        // 失败还原：把已应用项写回撤销前的状态（journal.after）
        for (path, after) in done.iter().rev() {
            let abs = resolve_target(&session.cwd, path);
            if let Some(after) = after {
                if let Ok(Some(bytes)) = store.read_blob(after) {
                    let _ = write_bytes_atomic(Path::new(&abs), &bytes);
                }
            } else {
                let _ = remove_force(Path::new(&abs));
            }
        }
        return Err(error);
    }
    // state 对齐回撤销后的磁盘态
    let mut next_state = SnapshotFiles::new();
    for (path, after) in &done {
        next_state.set_sha(path, after.as_deref());
    }
    store.assign_state(&next_state);
    store.persist_state();
    Ok(ApplyUndoResult { restored, deleted })
}

fn revert_applied(
    session: &SessionView,
    store: &SnapshotStore,
    journal_files: &[JournalFile],
    done: &[String],
) {
    for path in done.iter().rev() {
        let abs = resolve_target(&session.cwd, path);
        let entry = journal_files.iter().find(|entry| &entry.path == path);
        match entry.and_then(|entry| entry.before.as_deref()) {
            Some(before) => {
                if let Ok(Some(bytes)) = store.read_blob(before) {
                    let _ = write_bytes_atomic(Path::new(&abs), &bytes);
                }
            }
            None => {
                let _ = remove_force(Path::new(&abs));
            }
        }
    }
}

fn wrap_apply_error(error: RewindError) -> RewindError {
    match error {
        RewindError::Code(..) => error,
        other => RewindError::apply_failed(other.message()),
    }
}

/// `readJsonFile<SnapshotFiles>(base.json) ?? {}`（回滚时重新读盘，不吃 store 的缓存）。
fn read_base_files(dir: &Path) -> Result<SnapshotFiles, RewindError> {
    match fs::read(dir.join("base.json")) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            Ok(serde_json::from_str::<SnapshotFiles>(&text)?)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(SnapshotFiles::new()),
        Err(error) => Err(SnapshotError::Io(error).into()),
    }
}

fn read_journal(path: &Path) -> Result<Option<RewindJournal>, RewindError> {
    match fs::read(path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes);
            Ok(Some(serde_json::from_str::<RewindJournal>(&text)?))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(SnapshotError::Io(error).into()),
    }
}

fn remove_force(path: &Path) -> Result<(), SnapshotError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// git 同款启发式：前 8000 字节里出现 NUL 视为二进制。
fn is_binary_buffer(bytes: &[u8]) -> bool {
    bytes.iter().take(8000).any(|byte| *byte == 0)
}

fn diff_counts(path: &str, disk: &[u8], want: &[u8]) -> (u64, u64) {
    let before = String::from_utf8_lossy(disk);
    let after = String::from_utf8_lossy(want);
    match render_diff(path, &before, &after) {
        Some(patch) => {
            let stats = count_diff_stats(&patch);
            (stats.added as u64, stats.removed as u64)
        }
        None => (0, 0),
    }
}
