//! `POST /session/checkpoints/restore`：从检查点派生新会话（截断语义）。
//!
//! 事实来源：`server.ts:2385-2411` 的入口与 `src/server/session-derive.ts:42-165` 的
//! `deriveSessionAtCheckpoint`。派生文件逐行由本模块写盘：header → 检查点之前的条目 →
//! 标题条目，键序与 Node 的 `JSON.stringify` 一致（`meow_session::json` 保证）。
//!
//! 与 Node 的已知偏差：
//! - 409 `session_busy` 已接线队列 / 活跃子 Agent / 后台命令，压缩 / 待审批暂未细分到会话；
//! - 文件系统错误文案来自 std::io，不是 Node 的 `code: message` 形态。

use std::io::Write;
use std::path::{Path, PathBuf};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use meow_session::json::{JsObject, JsString, JsValue};
use meow_session::{Clock, IdSource, SessionStore};
use serde_json::Value;

use crate::AppState;
use crate::routes_session_extra::{
    current_session, error, last_title, parse_body, respond, text_of, type_of,
};

pub async fn restore_checkpoint(State(state): State<AppState>, body: Bytes) -> Response {
    let body = match parse_body(&body) {
        Ok(body) => body,
        Err(message) => return error(StatusCode::BAD_REQUEST, "invalid_request", message),
    };
    let checkpoint_id = body
        .get("checkpointId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if checkpoint_id.is_empty() {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "checkpointId is required.",
        );
    }
    let sessions_dir = state.inner.catalog.sessions_dir().to_path_buf();
    // `body.filePath ? resolveSessionFile(body.filePath) : runtime.current?.filePath ?? null`
    // falsy（undefined/null/0/false/空串）走当前会话；其余一律过 resolveSessionFile 的字符串校验
    let file_path = match body.get("filePath") {
        None | Some(Value::Null) | Some(Value::Bool(false)) => {
            current_session(&state).map(|(path, _)| path)
        }
        Some(Value::String(requested)) if !requested.is_empty() => {
            resolve_session_file(&sessions_dir, requested)
        }
        Some(Value::Number(number)) if number.as_f64() == Some(0.0) => {
            current_session(&state).map(|(path, _)| path)
        }
        Some(Value::String(_)) => current_session(&state).map(|(path, _)| path),
        Some(_) => None,
    };
    let Some(file_path) = file_path else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "No session to restore from.",
        );
    };
    if crate::routes_session_manage::session_has_pending_work(&file_path) {
        return error(
            StatusCode::CONFLICT,
            "session_busy",
            "该会话还在生成、排队或等待审批，停止后再恢复检查点。",
        );
    }
    let source = match SessionStore::load(&file_path) {
        Ok(store) => store,
        Err(failure) => {
            return error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "restore_failed",
                failure.to_string(),
            );
        }
    };
    let exists = source.entries().iter().any(|entry| {
        type_of(entry).as_deref() == Some("checkpoint")
            && text_of(entry, "id").as_deref() == Some(checkpoint_id.as_str())
    });
    if !exists {
        return error(
            StatusCode::NOT_FOUND,
            "checkpoint_not_found",
            "Checkpoint not found in this session.",
        );
    }
    let preserve = body
        .get("preserveCheckpoints")
        .is_some_and(|value| matches!(value, Value::Bool(true)));
    match derive_session(&sessions_dir, &source, &checkpoint_id, preserve) {
        Ok(derived) => {
            // `await rememberActiveSession(session)`：Node 写在 try 里，失败会落到
            // `restore_failed` 500，不能像 branch 那样吞掉（否则新会话没被激活）。
            if let Err(failure) = meow_store::session_state::SessionStateStore::new(&sessions_dir)
                .update(
                    meow_store::session_state::SessionStatePatch::last_session_file(
                        derived.file_path.to_string_lossy().into_owned(),
                    ),
                )
            {
                return error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "restore_failed",
                    failure.to_string(),
                );
            }
            let mut out = JsObject::new();
            out.set("id", JsValue::from(derived.id));
            out.set("cwd", JsValue::from(derived.cwd));
            out.set(
                "filePath",
                JsValue::from(derived.file_path.to_string_lossy().into_owned()),
            );
            out.set("createdAt", JsValue::from(derived.created_at));
            out.set(
                "title",
                derived.title.map(JsValue::from).unwrap_or(JsValue::Null),
            );
            respond(JsValue::Object(out))
        }
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, "restore_failed", message),
    }
}

struct Derived {
    id: String,
    cwd: String,
    file_path: PathBuf,
    created_at: String,
    title: Option<String>,
}

/// `resolveSessionFile`（`server.ts:1059-1070`）：只接受 sessions 目录顶层的 `.jsonl`。
fn resolve_session_file(sessions_dir: &Path, input: &str) -> Option<PathBuf> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let resolved = meow_store::js::resolve_path(trimmed)?;
    let base = meow_store::js::resolve_path(&sessions_dir.to_string_lossy())?;
    let relative = Path::new(&resolved).strip_prefix(Path::new(&base)).ok()?;
    // `!relative || relative.startsWith("..") || path.isAbsolute(relative)`
    if relative.as_os_str().is_empty() {
        return None;
    }
    if relative.components().count() != 1 {
        return None;
    }
    if !resolved.ends_with(".jsonl") {
        return None;
    }
    Some(PathBuf::from(resolved))
}

/// `deriveSessionAtCheckpoint`（`session-derive.ts:42-165`）。
fn derive_session(
    sessions_dir: &Path,
    source: &SessionStore,
    checkpoint_id: &str,
    preserve_checkpoints: bool,
) -> Result<Derived, String> {
    let entries = source.entries();
    let cut_index = entries
        .iter()
        .position(|entry| {
            type_of(entry).as_deref() == Some("checkpoint")
                && text_of(entry, "id").as_deref() == Some(checkpoint_id)
        })
        .ok_or_else(|| "Checkpoint not found in this session.".to_owned())?;
    let checkpoint_label = text_of(&entries[cut_index], "label");
    let header = entries
        .first()
        .ok_or_else(|| "Session header is missing.".to_owned())?;
    let source_id = source.id().map_err(|error| error.to_string())?;
    let cwd = text_of(header, "cwd").unwrap_or_default();
    let root_session_id = text_of(header, "rootSessionId").unwrap_or_else(|| source_id.clone());
    let snapshot_owner = text_of(header, "snapshotOwnerId").unwrap_or_else(|| source_id.clone());
    let worktree = header
        .get("worktree")
        .filter(|value| value.is_truthy())
        .cloned();

    let mut ids = meow_session::RandomIds::default();
    let derived_id = ids.next_uuid();
    let mut clock = meow_session::SystemClock;
    let created_at = clock.now_iso();

    let mut header_object = JsObject::new();
    header_object.set("type", JsValue::from("session"));
    header_object.set("version", JsValue::number(2.0));
    header_object.set("id", JsValue::from(derived_id.clone()));
    header_object.set("cwd", JsValue::from(cwd.clone()));
    header_object.set("createdAt", JsValue::from(created_at.clone()));
    header_object.set("parentSessionId", JsValue::from(source_id.clone()));
    header_object.set("rootSessionId", JsValue::from(root_session_id));
    header_object.set("snapshotOwnerId", JsValue::from(snapshot_owner));
    if let Some(worktree) = worktree {
        header_object.set("worktree", worktree);
    }
    let header = JsValue::Object(header_object);

    // assets 整目录拷贝；源会话没有资产（ENOENT）属常态，失败降级为「引用照抄」
    let assets_source = sessions_dir.join("assets").join(&source_id);
    let assets_target = sessions_dir.join("assets").join(&derived_id);
    let refs_rewritten = copy_dir(&assets_source, &assets_target).is_ok();

    let mut kept: Vec<&JsValue> = entries
        .get(1..cut_index)
        .unwrap_or(&[] as &[JsValue])
        .iter()
        .filter(|entry| match type_of(entry).as_deref() {
            Some("subagent") | Some("rewind") => false,
            Some("checkpoint") => preserve_checkpoints,
            _ => true,
        })
        .collect();
    // 尾部未配对的 turn_start 一律剔除（`session-derive.ts:112-127`）
    let mut seen_turn_ends: Vec<String> = Vec::new();
    let mut filtered: Vec<&JsValue> = Vec::new();
    for entry in kept.drain(..).rev() {
        match type_of(entry).as_deref() {
            Some("turn_end") => {
                if let Some(turn_id) = text_of(entry, "turnId") {
                    seen_turn_ends.push(turn_id);
                }
            }
            Some("turn_start") => {
                let paired = text_of(entry, "turnId")
                    .is_some_and(|turn_id| seen_turn_ends.contains(&turn_id));
                if !paired {
                    continue;
                }
            }
            _ => {}
        }
        filtered.push(entry);
    }
    filtered.reverse();

    let mut lines: Vec<String> = Vec::with_capacity(filtered.len() + 2);
    lines.push(
        header
            .stringify()
            .ok_or_else(|| "Failed to serialize the session header.".to_owned())?,
    );
    for entry in filtered {
        let value = if refs_rewritten
            && type_of(entry).as_deref() == Some("message")
            && entry
                .get("imageRefs")
                .and_then(JsValue::as_array)
                .is_some_and(|refs| !refs.is_empty())
        {
            rewrite_image_refs(entry, &derived_id)
        } else {
            entry.clone()
        };
        lines.push(
            value
                .stringify()
                .ok_or_else(|| "Failed to serialize a session entry.".to_owned())?,
        );
    }
    let source_title = last_title(entries).and_then(|value| match value {
        JsValue::String(text) => Some(text.to_string_lossy()),
        _ => None,
    });
    let suffix = match checkpoint_label.as_deref() {
        Some(label) => format!("（检查点：{label}）"),
        None => "（检查点）".to_owned(),
    };
    let title = source_title.map(|title| truncate_utf16(&format!("{title}{suffix}"), 100));
    if let Some(title) = title.as_deref() {
        let mut title_entry = JsObject::new();
        title_entry.set("type", JsValue::from("title"));
        title_entry.set(
            "id",
            JsValue::from(meow_session::entry_id_from_uuid(&ids.next_uuid())),
        );
        title_entry.set("parentId", JsValue::Null);
        title_entry.set("timestamp", JsValue::from(clock.now_iso()));
        title_entry.set("title", JsValue::from(title));
        lines.push(
            JsValue::Object(title_entry)
                .stringify()
                .ok_or_else(|| "Failed to serialize the title entry.".to_owned())?,
        );
    }
    let content = format!("{}\n", lines.join("\n"));

    let mut derived_path = sessions_dir.join(session_file_name(&cwd, &created_at));
    let mut written = false;
    for attempt in 0..4 {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&derived_path)
        {
            Ok(mut file) => {
                file.write_all(content.as_bytes())
                    .map_err(|error| error.to_string())?;
                written = true;
                break;
            }
            Err(error) => {
                let exists = error.kind() == std::io::ErrorKind::AlreadyExists;
                if !exists || attempt == 3 {
                    return Err(error.to_string());
                }
                let short_uuid = ids.next_uuid().replace('-', "");
                let short = &short_uuid[..short_uuid.len().min(8)];
                derived_path = derived_path.with_file_name(format!(
                    "{}_{short}.jsonl",
                    derived_path
                        .file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                        .unwrap_or_default()
                ));
            }
        }
    }
    if !written {
        return Err("Failed to create the derived session file.".to_owned());
    }
    Ok(Derived {
        id: derived_id,
        cwd,
        file_path: derived_path,
        created_at,
        title,
    })
}

/// `entry.imageRefs.map(ref => ({...ref, file: `${derivedId}/${ref.file.split("/")[1] ?? ""}`}))`
fn rewrite_image_refs(entry: &JsValue, derived_id: &str) -> JsValue {
    let mut out = entry.clone();
    let refs = match &out {
        JsValue::Object(object) => object
            .get("imageRefs")
            .and_then(JsValue::as_array)
            .map(<[JsValue]>::to_vec),
        _ => None,
    };
    let Some(refs) = refs else {
        return out;
    };
    let rewritten: Vec<JsValue> = refs
        .into_iter()
        .map(|reference| {
            let mut reference = reference;
            if let JsValue::Object(item) = &mut reference {
                let file = item
                    .get("file")
                    .and_then(JsValue::as_string)
                    .map(JsString::to_string_lossy)
                    .unwrap_or_default();
                let second = file.split('/').nth(1).unwrap_or("");
                item.set("file", JsValue::from(format!("{derived_id}/{second}")));
            }
            reference
        })
        .collect();
    if let JsValue::Object(object) = &mut out {
        object.set("imageRefs", JsValue::array(rewritten));
    }
    out
}

/// `sessionFileName`（`session-store.ts:2180-2187`）。
fn session_file_name(cwd: &str, iso: &str) -> String {
    let mut safe = String::new();
    let bytes = cwd.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        // `replace(/^([a-zA-Z]):\\?/, "$1-")`
        safe.push(bytes[0] as char);
        safe.push('-');
        let rest = &cwd[2..];
        safe.push_str(rest.strip_prefix('\\').unwrap_or(rest));
    } else {
        safe.push_str(cwd);
    }
    let mut collapsed = String::new();
    let mut in_run = false;
    for character in safe.chars() {
        let replace = matches!(
            character,
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | ' '
        ) || character.is_whitespace();
        if replace {
            if !in_run {
                collapsed.push('-');
                in_run = true;
            }
        } else {
            collapsed.push(character);
            in_run = false;
        }
    }
    let safe_cwd = collapsed.trim_matches('-');
    let stamp: String = iso
        .chars()
        .map(|character| match character {
            ':' | '.' => '-',
            other => other,
        })
        .collect();
    let safe_cwd = if safe_cwd.is_empty() {
        "workspace"
    } else {
        safe_cwd
    };
    format!("{stamp}_{safe_cwd}.jsonl")
}

/// `String.prototype.slice(0, limit)`（UTF-16 码元）。
fn truncate_utf16(text: &str, limit: usize) -> String {
    let mut units = 0usize;
    let mut out = String::new();
    for character in text.chars() {
        let width = character.len_utf16();
        if units + width > limit {
            break;
        }
        units += width;
        out.push(character);
    }
    out
}

/// `fs.cp(src, dst, { recursive: true, errorOnExist: true, force: false })`。
fn copy_dir(source: &Path, target: &Path) -> std::io::Result<()> {
    if !source.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "source assets are missing",
        ));
    }
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let path = entry.path();
        let destination = target.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir(&path, &destination)?;
        } else {
            std::fs::copy(&path, &destination)?;
        }
    }
    Ok(())
}
