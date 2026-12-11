//! 主 Agent 架构图：`<workspace>/.meowcode/harness/<id>.json`。
//!
//! 只覆盖 `listHarnessArchitectures` 与 `deleteHarnessArchitecture`（`src/agent/harness-document.ts`）。
//! `create` / `rename` 要 `validateHarnessDocument` + `completeHarnessRoles` + 三档内置种子图
//! （那个模块 783 行），不在这一刀里；`GET`/`PUT /harness` 还要 `runtime.refreshHarness(true)`。
//!
//! 与规则/记忆不同：Node 这里**没有** `resolveWithinWorkspace`，就是裸 `path.join`。
//! `.meowcode/harness` 被链接到工作区外时 Node 照读照删——这里刻意对齐，不擅自加边界
//! （加了就是行为漂移）。要改得先在 Node 侧改。

use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};

use crate::js::trim_js;
use meow_protocol::HarnessArchitectureSummary;

/// 内置三档，固定排在最前。
const BUILTIN_IDS: [&str; 3] = ["standard", "minimal", "complex"];

fn harness_dir(cwd: &Path) -> PathBuf {
    cwd.join(".meowcode").join("harness")
}

fn harness_file(cwd: &Path, id: &str) -> PathBuf {
    harness_dir(cwd).join(format!("{id}.json"))
}

/// `/^[a-z0-9][a-z0-9-]{0,63}$/`：1–64 字符，首字符必须是字母数字。
///
/// 与规则/记忆名的区别：**末字符允许是连字符**。
pub fn is_architecture_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    alnum(bytes[0]) && bytes.iter().all(|&b| alnum(b) || b == b'-')
}

/// 内置三档（运行时档位）；其余 id 都是用户自建的架构副本。
pub fn is_builtin_id(id: &str) -> bool {
    BUILTIN_IDS.contains(&id)
}

/// 列出工作区里所有架构图：内置三档固定在最前，其余按文件名排序。
pub fn list_architectures(cwd: &Path) -> Vec<HarnessArchitectureSummary> {
    let mut summaries: Vec<HarnessArchitectureSummary> = BUILTIN_IDS
        .iter()
        .map(|id| HarnessArchitectureSummary {
            id: (*id).to_owned(),
            name: None,
            builtin: true,
        })
        .collect();
    let Ok(entries) = fs::read_dir(harness_dir(cwd)) else {
        return summaries;
    };
    let mut custom: Vec<HarnessArchitectureSummary> = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let file_name = entry.file_name().to_string_lossy().into_owned();
        // 大小写敏感：Node 用的是 `entry.endsWith(".json")`
        if !file_name.ends_with(".json") {
            continue;
        }
        let id = &file_name[..file_name.len() - ".json".len()];
        if !is_architecture_id(id) || is_builtin_id(id) {
            continue;
        }
        // 文件损坏也列出来，名字回退成 null，用户可以在编辑器里修
        let name = read_architecture_name(&entry.path());
        custom.push(HarnessArchitectureSummary {
            id: id.to_owned(),
            name,
            builtin: false,
        });
    }
    custom.sort_by(|a, b| compare_numeric(&a.id, &b.id));
    summaries.extend(custom);
    summaries
}

/// `metadata.name`：非空字符串才取，trim 之后为空按「没有」处理。
fn read_architecture_name(file: &Path) -> Option<String> {
    let raw = fs::read_to_string(file).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let name = parsed.get("metadata")?.get("name")?.as_str()?;
    let trimmed = trim_js(name);
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// 删除自定义架构（内置三档不允许删）。
pub fn delete_architecture(cwd: &Path, id: &str) -> bool {
    if !is_architecture_id(id) || is_builtin_id(id) {
        return false;
    }
    fs::remove_file(harness_file(cwd, id)).is_ok()
}

/// `runtime.currentAgentProfile`：当前会话的档位，没有会话 / 读不到时是 `standard`。
///
/// Node 侧取自会话文件里最后一条带 `agentProfile` 的 `session_settings` 条目
/// （`session-store.ts::sessionSettings` + `session-recovery.ts::recoverSession`），
/// 未知值经 `normalizeAgentProfile` 归一化成 `standard`。
///
/// `GET` / `PUT /harness` 缺省 `profile` 时要用它，`GET` 的 `agentPrompt` 基准档位、
/// `PUT` 的「保存的是不是当前档位的图」也都靠它。
pub fn current_agent_profile(sessions_dir: &Path) -> String {
    let Some(file) = crate::history::current_session_file(sessions_dir) else {
        return "standard".to_owned();
    };
    let Ok(bytes) = fs::read(&file) else {
        return "standard".to_owned();
    };
    let content = String::from_utf8_lossy(&bytes);
    let mut profile = "standard".to_owned();
    for line in content.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        // 便宜的预筛：绝大多数行是消息，不值得为它们各解析一次 JSON
        if !line.contains("\"session_settings\"") {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if entry.get("type").and_then(serde_json::Value::as_str) != Some("session_settings") {
            continue;
        }
        // 键存在才算「已定义」（`entry.agentProfile !== undefined`），null 也算
        if let Some(value) = entry.get("agentProfile") {
            profile = match value.as_str() {
                Some(id) if is_builtin_id(id) => id.to_owned(),
                _ => "standard".to_owned(),
            };
        }
    }
    profile
}

/// `a.id.localeCompare(b.id, "en", { numeric: true })`。
///
/// 架构 id 只含 `[a-z0-9-]`，所以只需要处理两件事：
/// - 数字段按数值比（`custom-2` 排在 `custom-10` 前面，字节序会反过来）；
/// - 其余字符按权重比：`-`（标点）< 数字 < 字母——在这个字母表上与字节序一致。
///
/// 数值相等时（`01` vs `1`）回退到原始数字串的字典序，与 ICU 的做法一致。
fn compare_numeric(left: &str, right: &str) -> Ordering {
    let mut l = left.as_bytes();
    let mut r = right.as_bytes();
    loop {
        match (l.first(), r.first()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(&lb), Some(&rb)) => {
                let l_digit = lb.is_ascii_digit();
                let r_digit = rb.is_ascii_digit();
                if l_digit && r_digit {
                    let (l_digits, l_rest) = take_digits(l);
                    let (r_digits, r_rest) = take_digits(r);
                    let l_value = strip_leading_zeros(l_digits);
                    let r_value = strip_leading_zeros(r_digits);
                    let ordering = l_value
                        .len()
                        .cmp(&r_value.len())
                        .then_with(|| l_value.cmp(r_value))
                        .then_with(|| l_digits.cmp(r_digits));
                    if ordering != Ordering::Equal {
                        return ordering;
                    }
                    l = l_rest;
                    r = r_rest;
                } else if l_digit != r_digit {
                    return weight(lb).cmp(&weight(rb));
                } else {
                    if lb != rb {
                        return lb.cmp(&rb);
                    }
                    l = &l[1..];
                    r = &r[1..];
                }
            }
        }
    }
}

fn take_digits(bytes: &[u8]) -> (&[u8], &[u8]) {
    let end = bytes.iter().take_while(|b| b.is_ascii_digit()).count();
    (&bytes[..end], &bytes[end..])
}

fn strip_leading_zeros(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().take_while(|b| **b == b'0').count();
    &bytes[start..]
}

/// ICU 根排序里三类字符的主权重：标点 < 数字 < 字母。
fn weight(byte: u8) -> u8 {
    match byte {
        b'-' => 0,
        b'0'..=b'9' => 1,
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meow-harness-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".meowcode").join("harness")).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    fn write(dir: &Path, name: &str, content: &str) {
        fs::write(dir.join(".meowcode").join("harness").join(name), content).unwrap();
    }

    #[test]
    fn architecture_ids_allow_a_trailing_hyphen_unlike_rule_names() {
        assert!(is_architecture_id("a"));
        assert!(is_architecture_id("custom-1"));
        assert!(is_architecture_id("trailing-"));
        assert!(is_architecture_id(&"a".repeat(64)));
        assert!(!is_architecture_id(&"a".repeat(65)));
        assert!(!is_architecture_id(""));
        assert!(!is_architecture_id("-lead"));
        assert!(!is_architecture_id("Upper"));
        assert!(!is_architecture_id("with_underscore"));
        assert!(!is_architecture_id("with.dot"));
    }

    #[test]
    fn builtin_ids_are_the_three_runtime_tiers() {
        for id in ["standard", "minimal", "complex"] {
            assert!(is_builtin_id(id));
        }
        assert!(!is_builtin_id("custom-1"));
        assert!(!is_builtin_id("Standard"));
    }

    #[test]
    fn listing_puts_the_builtins_first_then_custom_sorted_numerically() {
        let dir = temp_dir("list");
        write(&dir, "custom-10.json", r#"{"metadata":{"name":"十"}}"#);
        write(&dir, "custom-2.json", r#"{"metadata":{"name":"二"}}"#);
        write(&dir, "custom-1.json", r#"{"metadata":{"name":"一"}}"#);

        let list = list_architectures(&dir);
        let ids: Vec<&str> = list.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "standard",
                "minimal",
                "complex",
                "custom-1",
                "custom-2",
                "custom-10"
            ]
        );
        assert!(
            list[..3]
                .iter()
                .all(|item| item.builtin && item.name.is_none())
        );
        assert_eq!(list[3].name.as_deref(), Some("一"));
        assert!(!list[3].builtin);
    }

    #[test]
    fn listing_skips_builtins_invalid_ids_and_non_json() {
        let dir = temp_dir("skip");
        // 内置三档在目录里也出现：不能再列一遍
        write(&dir, "standard.json", r#"{"metadata":{"name":"不该出现"}}"#);
        write(&dir, "Bad Name.json", "{}");
        write(&dir, "notes.txt", "{}");
        write(&dir, "ok.json", r#"{"metadata":{"name":"  有效  "}}"#);

        let list = list_architectures(&dir);
        // 内置三档各一次 + ok
        assert_eq!(list.len(), 4);
        assert_eq!(list[3].id, "ok");
        // 名字 trim 过
        assert_eq!(list[3].name.as_deref(), Some("有效"));
    }

    #[test]
    fn a_corrupt_file_is_listed_with_a_null_name() {
        let dir = temp_dir("corrupt");
        write(&dir, "broken.json", "not json");
        write(&dir, "no-meta.json", "{}");
        write(&dir, "blank-name.json", r#"{"metadata":{"name":"   "}}"#);

        let list = list_architectures(&dir);
        let custom: Vec<_> = list.iter().filter(|item| !item.builtin).collect();
        assert_eq!(custom.len(), 3);
        assert!(custom.iter().all(|item| item.name.is_none()));
    }

    #[test]
    fn a_missing_directory_lists_only_the_builtins() {
        let dir = temp_dir("missing");
        fs::remove_dir_all(dir.join(".meowcode").join("harness")).unwrap();
        let list = list_architectures(&dir);
        assert_eq!(list.len(), 3);
        assert!(list.iter().all(|item| item.builtin));
    }

    #[test]
    fn deleting_refuses_builtins_and_invalid_ids_and_reports_missing_files() {
        let dir = temp_dir("delete");
        write(&dir, "custom-1.json", "{}");

        assert!(delete_architecture(&dir, "custom-1"));
        assert!(
            !dir.join(".meowcode")
                .join("harness")
                .join("custom-1.json")
                .exists()
        );
        // 文件已经没了
        assert!(!delete_architecture(&dir, "custom-1"));
        // 内置三档与非法 id 一律 false
        assert!(!delete_architecture(&dir, "standard"));
        assert!(!delete_architecture(&dir, "Bad Name"));
    }

    #[test]
    fn numeric_collation_orders_digit_runs_by_value() {
        let mut ids = vec!["custom-10", "custom-2", "custom-1", "a", "a-1", "a1"];
        ids.sort_by(|a, b| compare_numeric(a, b));
        // 数字段按数值；`-` 的权重低于数字，所以 a-1 排在 a1 前面
        assert_eq!(ids, ["a", "a-1", "a1", "custom-1", "custom-2", "custom-10"]);
    }

    #[test]
    fn numeric_collation_treats_leading_zeros_as_the_same_value() {
        // 数值相等时回退到原始数字串的字典序："01" < "1"
        assert_eq!(compare_numeric("x01", "x1"), Ordering::Less);
        assert_eq!(compare_numeric("x1", "x01"), Ordering::Greater);
        assert_eq!(compare_numeric("x1", "x1"), Ordering::Equal);
    }

    #[test]
    fn numeric_collation_handles_different_lengths() {
        assert_eq!(compare_numeric("", "a"), Ordering::Less);
        assert_eq!(compare_numeric("a", ""), Ordering::Greater);
        assert_eq!(compare_numeric("", ""), Ordering::Equal);
        assert_eq!(compare_numeric("abc", "abcd"), Ordering::Less);
    }

    #[test]
    fn the_current_tier_comes_from_the_last_session_settings_entry() {
        let dir = temp_dir("profile");
        let sessions = dir.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let file = sessions.join("s1.jsonl");
        let header = r#"{"type":"session","version":1,"id":"s1","cwd":"D:/w","createdAt":"2026-01-01T00:00:00.000Z"}"#;
        fs::write(
            &file,
            format!(
                "{header}\n{}\n{}\n",
                r#"{"type":"session_settings","agentProfile":"complex"}"#,
                r#"{"type":"message","message":{"role":"user","content":"hi"}}"#
            ),
        )
        .unwrap();
        fs::write(
            sessions.join("state.json"),
            serde_json::json!({ "version": 1, "lastSessionFile": file.to_string_lossy() })
                .to_string(),
        )
        .unwrap();
        assert_eq!(current_agent_profile(&sessions), "complex");

        // 最后一条说了算
        fs::write(
            &file,
            format!(
                "{header}\n{}\n{}\n",
                r#"{"type":"session_settings","agentProfile":"complex"}"#,
                r#"{"type":"session_settings","agentProfile":"minimal"}"#
            ),
        )
        .unwrap();
        assert_eq!(current_agent_profile(&sessions), "minimal");

        // 未知值归一化成 standard
        fs::write(
            &file,
            format!(
                "{header}\n{}\n",
                r#"{"type":"session_settings","agentProfile":"nonsense"}"#
            ),
        )
        .unwrap();
        assert_eq!(current_agent_profile(&sessions), "standard");

        // 没有会话 / 没有 state.json：standard
        assert_eq!(current_agent_profile(&dir.join("nowhere")), "standard");
        let _ = fs::remove_dir_all(&dir);
    }
}
