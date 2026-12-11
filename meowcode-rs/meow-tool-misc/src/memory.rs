//! `memory_read` / `memory_write` / `memory_delete`（对齐 `src/agent/tools.ts` 的三个 case）。
//!
//! 落盘与索引同步全部走 [`meow_store::memory`]：它已经逐条对齐 `src/agent/memory.ts`
//! （frontmatter 解析、`MEMORY.md` 重写、原子写）。这里只补 `saveMemory` 那层
//! 「结构化字段 → 文件原文」的拼装，以及工具层的入参校验与文案。

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use meow_context::tool_budget::truncate_to_tokens;
use meow_store::memory::{
    MemoryScope, delete_memory, is_valid_memory_name, memory_dir_for, parse_memory_file,
    read_memory, write_memory_file,
};

use crate::git::string_arg;
use crate::jsutil::{collapse_js_space, slice_utf16, trim_end_js, trim_js};
use crate::result::ToolResult;

/// `toolResult`：按 3000 token 预算截断（只取文本，`truncated` 标志不进结果）。
const MAX_OUTPUT_TOKENS: f64 = 3_000.0;

fn tool_result(output: &str, ok: bool) -> ToolResult {
    let truncated = truncate_to_tokens(output, MAX_OUTPUT_TOKENS, None, None);
    ToolResult::output_first(truncated.text, ok)
}

fn fail(output: impl Into<String>) -> ToolResult {
    ToolResult::ok_first(output, false)
}

/// `parseMemoryScope`：其余值（含缺省）都拒绝，不猜测默认层。
fn parse_memory_scope(value: Option<&serde_json::Value>) -> Option<MemoryScope> {
    MemoryScope::parse(value.and_then(serde_json::Value::as_str))
}

/// `new Date().toISOString().slice(0, 10)`（UTC）。
fn today_utc() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default();
    let days = seconds.div_euclid(86_400);
    // Howard Hinnant 的 civil_from_days
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02}")
}

/// `singleLineDescription`：`description.replace(/\s+/g, " ").trim().slice(0, 200)`。
fn single_line_description(description: &str) -> String {
    slice_utf16(trim_js(&collapse_js_space(description)), 200)
}

/// `saveMemory(dir, name, { description, content })` → 是否覆盖了已有条目。
///
/// 覆盖时保留原 `created` 日期与手工补的 `type`（未显式给 type 时以旧值为准）。
fn save_memory(dir: &Path, name: &str, description: &str, content: &str) -> std::io::Result<bool> {
    let existing = read_memory(dir, name);
    let existed = existing.is_some();
    let created = existing
        .as_ref()
        .and_then(|record| record.created.clone())
        .unwrap_or_else(today_utc);
    let description = single_line_description(description);
    let previous_kind = existing
        .as_ref()
        .and_then(|record| parse_memory_file(&record.raw).kind);

    let mut header: Vec<String> = vec!["---".to_owned()];
    if !description.is_empty() {
        header.push(format!("description: {description}"));
    }
    if let Some(kind) = previous_kind {
        header.push(format!("type: {kind}"));
    }
    header.push(format!("created: {created}"));
    header.push("---".to_owned());
    header.push(String::new());

    let body = trim_end_js(content);
    let raw = format!("{}{body}\n", header.join("\n"));
    write_memory_file(dir, name, &raw)?;
    Ok(existed)
}

fn invalid_name(name: &str) -> ToolResult {
    fail(format!(
        "Invalid memory name \"{name}\": use lowercase kebab-case (letters, digits, hyphens)."
    ))
}

fn missing_scope(tool: &str) -> ToolResult {
    fail(format!("{tool} requires scope \"user\" or \"project\"."))
}

/// `memory_read`。
pub fn memory_read(input: &serde_json::Value, workspace: &Path, home_dir: &Path) -> ToolResult {
    let Some(scope) = parse_memory_scope(input.get("scope")) else {
        return missing_scope("memory_read");
    };
    let name = trim_js(&string_arg(input, "name")).to_owned();
    if !is_valid_memory_name(&name) {
        return invalid_name(&name);
    }
    let dir = memory_dir_for(scope, workspace, home_dir);
    match read_memory(&dir, &name) {
        Some(record) => tool_result(&record.raw, true),
        None => fail(format!(
            "Memory \"{name}\" not found in {scope} scope. The Memory index in the system instructions lists the saved entries.",
            scope = scope.as_str()
        )),
    }
}

/// `memory_write`。
pub fn memory_write(input: &serde_json::Value, workspace: &Path, home_dir: &Path) -> ToolResult {
    let Some(scope) = parse_memory_scope(input.get("scope")) else {
        return missing_scope("memory_write");
    };
    let name = trim_js(&string_arg(input, "name")).to_owned();
    if !is_valid_memory_name(&name) {
        return invalid_name(&name);
    }
    let description = trim_js(&string_arg(input, "description")).to_owned();
    let content = string_arg(input, "content");
    if description.is_empty() || trim_js(&content).is_empty() {
        return fail("memory_write requires a one-line description and the memory content.");
    }
    let dir = memory_dir_for(scope, workspace, home_dir);
    match save_memory(&dir, &name, &description, &content) {
        Ok(existed) => tool_result(
            &format!(
                "{} {scope} memory \"{name}\" (index updated).",
                if existed { "Updated" } else { "Saved" },
                scope = scope.as_str()
            ),
            true,
        ),
        Err(error) => ToolResult::output_first(error.to_string(), false),
    }
}

/// `memory_delete`。
pub fn memory_delete(input: &serde_json::Value, workspace: &Path, home_dir: &Path) -> ToolResult {
    let Some(scope) = parse_memory_scope(input.get("scope")) else {
        return missing_scope("memory_delete");
    };
    let name = trim_js(&string_arg(input, "name")).to_owned();
    if !is_valid_memory_name(&name) {
        return invalid_name(&name);
    }
    let dir = memory_dir_for(scope, workspace, home_dir);
    match delete_memory(&dir, &name) {
        Ok(true) => tool_result(
            &format!("Deleted {scope} memory \"{name}\".", scope = scope.as_str()),
            true,
        ),
        Ok(false) => fail(format!(
            "Memory \"{name}\" not found in {scope} scope.",
            scope = scope.as_str()
        )),
        Err(error) => ToolResult::output_first(error.to_string(), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scope_is_never_guessed() {
        assert!(parse_memory_scope(Some(&json!("user"))).is_some());
        assert!(parse_memory_scope(Some(&json!("project"))).is_some());
        assert!(parse_memory_scope(Some(&json!("global"))).is_none());
        assert!(parse_memory_scope(Some(&json!(null))).is_none());
        assert!(parse_memory_scope(None).is_none());
    }

    #[test]
    fn descriptions_fold_to_one_line_and_cap_at_200() {
        assert_eq!(single_line_description("  a \n b  "), "a b");
        assert_eq!(single_line_description(&"d".repeat(260)).len(), 200);
    }

    #[test]
    fn a_write_then_read_round_trips() {
        let dir = std::env::temp_dir().join("meow-misc-memory-roundtrip");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let home = dir.join("home");
        let workspace = dir.join("workspace");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();

        let written = memory_write(
            &json!({ "scope": "project", "name": "alpha", "description": "first fact", "content": "body text\n" }),
            &workspace,
            &home,
        );
        assert!(written.ok);
        assert_eq!(
            written.output,
            "Saved project memory \"alpha\" (index updated)."
        );
        let read = memory_read(
            &json!({ "scope": "project", "name": "alpha" }),
            &workspace,
            &home,
        );
        assert!(read.ok);
        assert!(read.output.contains("description: first fact"));
        assert!(read.output.ends_with("body text\n"));

        let deleted = memory_delete(
            &json!({ "scope": "project", "name": "alpha" }),
            &workspace,
            &home,
        );
        assert!(deleted.ok);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
