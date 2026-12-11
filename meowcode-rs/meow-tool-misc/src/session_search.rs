//! `session_search`（对齐 `src/agent/tools.ts` 的 `runSessionSearchTool` /
//! `formatSessionSearchHit` 与 `src/agent/session-search.ts` 的 `searchSessions`）。
//!
//! 检索本身走 [`meow_store::SessionCatalog::search`]——它已经逐条对齐 Node 的影子索引、
//! 片段窗口与命中排序。本模块只做工具层的入参校验、预算封顶与命中格式化。
//!
//! 已知偏差：`meow-store` 刻意只读，不把重建的影子索引写回 `sessions/.search/*.json`
//! （桌面端里 Node 与 Rust 两个进程并存，同一份缓存不该有两个写入方）。

use std::path::Path;

use meow_protocol::{SearchRole, SessionSearchHit};
use meow_store::{SearchOptions, SessionCatalog};
use serde_json::Value;

use crate::jsutil::{js_number, slice_utf16, trim_js, utf16_len};
use crate::result::ToolResult;

pub const SESSION_SEARCH_DEFAULT_LIMIT: u32 = 3;
pub const SESSION_SEARCH_MAX_LIMIT: u32 = 10;
/// 输出字符预算（JS 的 `String.length`，即 UTF-16 码元）。
pub const SESSION_SEARCH_MAX_CHARS: usize = 4_000;
/// 为前 N 条命中附上前后各 2 条消息的上下文窗口。
pub const SESSION_SEARCH_HYDRATE: u32 = 3;
/// 查询长度上限（`session-search.ts` 的 `MAX_QUERY_CHARS`）。
pub const MAX_QUERY_CHARS: usize = 200;

/// `sessionSearchLimit`：`typeof value === "number" ? value : Number(value)`，
/// 非有限值回落默认值，其余钳到 [1, 10] 并向下取整。
pub fn session_search_limit(value: Option<&Value>) -> u32 {
    let numeric = match value {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
        other => js_number(other),
    };
    if !numeric.is_finite() {
        return SESSION_SEARCH_DEFAULT_LIMIT;
    }
    numeric
        .floor()
        .max(1.0)
        .min(f64::from(SESSION_SEARCH_MAX_LIMIT)) as u32
}

fn role_label(role: SearchRole) -> &'static str {
    match role {
        SearchRole::User => "user",
        SearchRole::Assistant => "assistant",
    }
}

/// `formatSessionSearchHit(hit, index)`：一行抬头 + 上下文消息 / 片段 / 标题命中占位。
pub fn format_session_search_hit(hit: &SessionSearchHit, index: usize) -> String {
    let date = if hit.created_at.is_empty() {
        "unknown date".to_owned()
    } else {
        slice_utf16(&hit.created_at, 10)
    };
    let title = match hit.title.as_deref().map(trim_js) {
        Some(trimmed) if !trimmed.is_empty() => trimmed.to_owned(),
        _ => "(untitled session)".to_owned(),
    };
    let mut lines = vec![format!(
        "{index}. {date} | {title} | {}",
        slice_utf16(&hit.session_id, 8)
    )];

    if let Some(context) = hit.context.as_ref().filter(|context| !context.is_empty()) {
        for message in context {
            let suffix = if message.matched == Some(true) {
                " (matched)"
            } else {
                ""
            };
            let ellipsis = if message.truncated == Some(true) {
                "…"
            } else {
                ""
            };
            lines.push(format!(
                "   [{}] {}{ellipsis}{suffix}",
                role_label(message.role),
                message.text
            ));
        }
        return lines.join("\n");
    }

    if !hit.snippets.is_empty() {
        for snippet in &hit.snippets {
            lines.push(format!(
                "   [{}] {}",
                role_label(snippet.role),
                snippet.text
            ));
        }
        return lines.join("\n");
    }

    lines.push("   (title match only)".to_owned());
    lines.join("\n")
}

/// 跨会话检索的注入点（`ToolRunOptions["sessionSearch"]`）。
#[derive(Debug, Clone, Default)]
pub struct SessionSearchOptions {
    pub sessions_dir: std::path::PathBuf,
    pub exclude_session_id: Option<String>,
}

/// `runSessionSearchTool(args, workspace, options)`。
pub fn run_session_search_tool(
    args: &Value,
    workspace: &str,
    options: Option<&SessionSearchOptions>,
) -> ToolResult {
    let Some(options) = options else {
        return ToolResult::ok_first("Session search is not available in this runtime.", false);
    };
    if trim_js(workspace).is_empty() {
        return ToolResult::ok_first(
            "Session search needs a workspace folder, but this session has none.",
            false,
        );
    }
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(|text| trim_js(text).to_owned())
        .unwrap_or_default();
    if query.is_empty() {
        return ToolResult::ok_first("session_search requires a non-empty \"query\".", false);
    }
    if utf16_len(&query) > MAX_QUERY_CHARS {
        return ToolResult::ok_first(
            format!("session_search query must be at most {MAX_QUERY_CHARS} characters."),
            false,
        );
    }

    let catalog = SessionCatalog::new(&options.sessions_dir);
    let result = catalog.search(
        &query,
        &SearchOptions {
            limit: Some(session_search_limit(args.get("limit"))),
            workspace: Some(workspace.to_owned()),
            exclude_session_id: options.exclude_session_id.clone(),
            hydrate: Some(SESSION_SEARCH_HYDRATE),
        },
    );

    let skipped_note = if result.skipped > 0 {
        format!(
            " {} unreadable session file(s) were skipped.",
            result.skipped
        )
    } else {
        String::new()
    };
    if result.hits.is_empty() {
        return ToolResult::ok_first(
            format!(
                "No past sessions in this workspace matched \"{query}\" (scanned {}). Try broader keywords; only user and assistant text is indexed.{skipped_note}",
                result.scanned
            ),
            true,
        );
    }

    let header = format!(
        "Found {} session(s) matching \"{query}\" (scanned {}).",
        result.hits.len(),
        result.scanned
    );
    let mut lines = vec![header.clone()];
    let mut used = utf16_len(&header);
    let mut capped = false;
    for (index, hit) in result.hits.iter().enumerate() {
        let block = format_session_search_hit(hit, index + 1);
        let block_len = utf16_len(&block);
        let remaining = SESSION_SEARCH_MAX_CHARS as isize - used as isize - 1;
        if (block_len as isize) > remaining {
            if remaining > 200 {
                let cut = (remaining - 1) as usize;
                lines.push(format!("{}…", slice_utf16(&block, cut)));
            }
            capped = true;
            break;
        }
        lines.push(block);
        used += block_len + 1;
    }
    if capped {
        lines.push("... output capped; narrow the query or lower the limit.".to_owned());
    }
    if result.skipped > 0 {
        lines.push(format!(
            "{} unreadable session file(s) were skipped.",
            result.skipped
        ));
    }

    let mut output = lines.join("\n");
    if utf16_len(&output) > SESSION_SEARCH_MAX_CHARS {
        output = format!(
            "{}\n... [capped]",
            slice_utf16(&output, SESSION_SEARCH_MAX_CHARS - 20)
        );
    }
    ToolResult::ok_first(output, true)
}

/// 跨会话检索的注入点别名：给调用方一个不带 `Option` 的入口。
pub fn session_search_options(sessions_dir: impl Into<std::path::PathBuf>) -> SessionSearchOptions {
    SessionSearchOptions {
        sessions_dir: sessions_dir.into(),
        exclude_session_id: None,
    }
}

/// `SessionCatalog` 只读：工具层不需要它的目录句柄之外的东西。
pub fn sessions_dir_of(options: &SessionSearchOptions) -> &Path {
    &options.sessions_dir
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn limit_clamps_like_node() {
        assert_eq!(session_search_limit(None), 3);
        assert_eq!(session_search_limit(Some(&json!(null))), 1);
        assert_eq!(session_search_limit(Some(&json!(0))), 1);
        assert_eq!(session_search_limit(Some(&json!(-3))), 1);
        assert_eq!(session_search_limit(Some(&json!(1.9))), 1);
        assert_eq!(session_search_limit(Some(&json!(11))), 10);
        assert_eq!(session_search_limit(Some(&json!("2"))), 2);
        assert_eq!(session_search_limit(Some(&json!("abc"))), 3);
        assert_eq!(session_search_limit(Some(&json!(true))), 1);
    }

    #[test]
    fn missing_options_and_workspace_are_reported() {
        let result = run_session_search_tool(&json!({ "query": "x" }), "/tmp", None);
        assert!(!result.ok);
        assert_eq!(
            result.output,
            "Session search is not available in this runtime."
        );

        let options = session_search_options(std::env::temp_dir());
        let blank = run_session_search_tool(&json!({ "query": "x" }), "  ", Some(&options));
        assert!(!blank.ok);
        assert_eq!(
            blank.output,
            "Session search needs a workspace folder, but this session has none."
        );
    }
}
