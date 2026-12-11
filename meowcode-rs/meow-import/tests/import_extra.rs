//! `data-import.ts` 逐函数查重后补的两个缺口，按 Node 的真实函数录契约。
//!
//! 录制脚本：`scripts/rust-import-extra-contract.mjs`（直接 import
//! `dist/server/data-import.js` 的 `planImport` / `applyImportItem`，不经过 HTTP 路由）。
//! 每条用例都从 `<root>` 临时目录起跑，比对三样东西：
//!
//! 1. `plan`：每一项按 `ImportPlanItem` 的声明顺序序列化，逐字节比（含键序）；
//! 2. `applied`：`applyImportItem` 的返回值；
//! 3. `tree`：`~/.meowcode/**` 与 `sessions/*.jsonl` 的落盘字节。
//!
//! 随机的会话 uuid / entry id / 时间戳按首次出现编号成 `<id-N>` / `<timestamp>`，
//! 临时根目录换成 `<root>`（口径与 `rust-import-write-contract.mjs` 相同）。
//! `sessions/index.json` 不参与：它的 `mtimeMs` / `size` 每次运行都不同，由写契约守。
//!
//! **已知无法逐字节对齐的一处**：JS 的 `String.prototype.slice` 可以切出孤立代理
//! （`clipMessage` 正好切在 20000 个码元中间的代理对上时），`JSON.stringify` 会把它写成
//! `\ud83d` 转义；Rust 的 `String` 表示不了孤立代理，`js::slice` 统一补 U+FFFD。
//! 这种输入概率可以忽略，且是 `meow_store::js` 的既定口径，因此 fixture 不收录。

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use meow_import::{AppId, GroupId, ImportPlanItem};

#[derive(Deserialize)]
struct CaseTable {
    #[serde(rename = "rootPlaceholder")]
    root_placeholder: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    #[serde(rename = "appId")]
    app_id: String,
    groups: Vec<String>,
    #[serde(default)]
    apply: Option<ApplyTarget>,
    tree: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct ApplyTarget {
    group: String,
    index: usize,
}

#[derive(Deserialize)]
struct Recording {
    plan: Vec<String>,
    #[serde(default)]
    applied: Option<String>,
    tree: BTreeMap<String, String>,
}

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../fixtures/import-extra")
}

fn load_table() -> CaseTable {
    let raw = std::fs::read_to_string(fixtures_dir().join("cases.json")).expect("cases.json");
    serde_json::from_str(&raw).expect("cases.json is valid")
}

fn load_recording(name: &str) -> Recording {
    let path = fixtures_dir().join("node").join(format!("{name}.json"));
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

fn temp_root(name: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("meow-import-extra-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sessions")).unwrap();
    std::fs::create_dir_all(root.join("workspace")).unwrap();
    root
}

fn materialize(root: &Path, tree: &BTreeMap<String, String>) {
    for (relative, content) in tree {
        let target = root.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(target, content).unwrap();
    }
}

fn node_json(value: &Value) -> String {
    meow_store::harness_document::node_json(value, None)
}

/// `path.replace(/^([a-zA-Z]):\\?/, "$1-").replace(/[<>:"/\\|?*\s]+/g, "-").replace(/^-+|-+$/g, "")`
fn sanitize_cwd(cwd: &str) -> String {
    let bytes = cwd.as_bytes();
    let stripped = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let start = if bytes.get(2) == Some(&b'\\') { 3 } else { 2 };
        format!("{}-{}", &cwd[..1], &cwd[start..])
    } else {
        cwd.to_owned()
    };
    let mut out = String::new();
    let mut in_run = false;
    for c in stripped.chars() {
        let unsafe_char =
            matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || c.is_whitespace();
        if unsafe_char {
            if !in_run {
                out.push('-');
                in_run = true;
            }
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out.trim_start_matches('-').trim_end_matches('-').to_owned()
}

/// JSON 文本里 `"<key>":"<value>"` 的值的结束位置（开引号之后）。
fn string_end(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return index,
            _ => index += 1,
        }
    }
    index
}

/// `"(id|parentId)":"…"` → `<id-N>`，N 按首次出现编号（Node 与 Rust 各跑一遍同一套）。
fn replace_session_ids(text: &str, ids: &mut HashMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    loop {
        let rest = &text[cursor..];
        let found = ["\"id\":\"", "\"parentId\":\""]
            .into_iter()
            .filter_map(|needle| rest.find(needle).map(|at| (at, needle)))
            .min_by_key(|(at, _)| *at);
        let Some((at, needle)) = found else {
            break;
        };
        let start = cursor + at + needle.len();
        out.push_str(&text[cursor..start]);
        let end = string_end(text, start);
        let next = ids.len();
        let placeholder = ids
            .entry(text[start..end].to_owned())
            .or_insert_with(|| format!("<id-{next}>"))
            .clone();
        out.push_str(&placeholder);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// `"<key>":"…"` → `"<key>":"<placeholder>"`（固定占位符）。
fn replace_json_string_value(text: &str, key: &str, placeholder: &str) -> String {
    let needle = format!("\"{key}\":\"");
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some(at) = text[cursor..].find(&needle) {
        let start = cursor + at + needle.len();
        out.push_str(&text[cursor..start]);
        out.push_str(placeholder);
        cursor = string_end(text, start);
    }
    out.push_str(&text[cursor..]);
    out
}

fn normalize_tree_text(
    text: &str,
    root: &str,
    ids: &mut HashMap<String, String>,
    is_session_file: bool,
) -> String {
    let mut out = text.replace(&sanitize_cwd(root), "<root>");
    out = out.replace(&root.replace('\\', "\\\\"), "<root>");
    out = out.replace(root, "<root>");
    if is_session_file {
        out = replace_session_ids(&out, ids);
    }
    replace_json_string_value(&out, "timestamp", "<timestamp>")
}

fn walk_tree(dir: &Path, prefix: &str, out: &mut BTreeMap<String, String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let relative = format!("{prefix}/{}", entry.file_name().to_string_lossy());
        let path = entry.path();
        if path.is_dir() {
            walk_tree(&path, &relative, out);
        } else {
            out.insert(relative, std::fs::read_to_string(&path).unwrap_or_default());
        }
    }
}

fn read_tree(root: &Path, placeholder: &str) -> BTreeMap<String, String> {
    let mut raw = BTreeMap::new();
    walk_tree(&root.join(".meowcode"), ".meowcode", &mut raw);
    let sessions = root.join("sessions");
    for entry in std::fs::read_dir(&sessions)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".jsonl") {
            continue;
        }
        let text = std::fs::read_to_string(entry.path()).unwrap_or_default();
        raw.insert(format!("sessions/{name}"), text);
    }

    let root_text = root.to_string_lossy().into_owned();
    let sanitized = sanitize_cwd(&root_text);
    let mut ids: HashMap<String, String> = HashMap::new();
    raw.into_iter()
        .map(|(relative, text)| {
            let relative = relative.replace(&sanitized, placeholder);
            let text = normalize_tree_text(
                &text,
                &root_text,
                &mut ids,
                relative.starts_with("sessions/"),
            );
            (relative, text)
        })
        .collect()
}

fn plan_group(items: &[ImportPlanItem], group: &str) -> Vec<ImportPlanItem> {
    items
        .iter()
        .filter(|item| item.group == group)
        .cloned()
        .collect()
}

fn run_case(case_name: &str) {
    let table = load_table();
    let case = table
        .cases
        .iter()
        .find(|case| case.name == case_name)
        .unwrap_or_else(|| panic!("{case_name} is not in cases.json"));
    let recording = load_recording(case_name);
    let app_id = AppId::parse(&case.app_id).expect("appId is one of the eight");
    let groups: Vec<GroupId> = case
        .groups
        .iter()
        .map(|group| GroupId::parse(group).expect("group id"))
        .collect();

    let root = temp_root(case_name);
    materialize(&root, &case.tree);
    let sessions = root.join("sessions");

    let items = meow_import::plan_import(&root, &sessions, app_id, &groups).expect("plan");
    let plan: Vec<String> = items
        .iter()
        .map(|item| node_json(&serde_json::to_value(item).expect("plan item serializes")))
        .collect();
    assert_eq!(
        plan, recording.plan,
        "{case_name}: plan items differ from Node (group/name/key/entry bytes and order)"
    );

    if let Some(target) = &case.apply {
        let group_items = plan_group(&items, &target.group);
        let item = group_items
            .get(target.index)
            .unwrap_or_else(|| panic!("{case_name}: no {} item at {}", target.group, target.index));
        let result = meow_import::apply::apply_import_item(
            &root,
            &sessions,
            &root.join("workspace"),
            app_id,
            item,
        );
        let applied = node_json(&serde_json::to_value(result).expect("result serializes"));
        assert_eq!(
            Some(applied),
            recording.applied,
            "{case_name}: applyImportItem result differs from Node"
        );
    }

    let tree = read_tree(&root, &table.root_placeholder);
    assert_eq!(
        tree, recording.tree,
        "{case_name}: on-disk tree differs from Node"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn workbuddy_messages_are_clipped_at_twenty_thousand_code_units() {
    run_case("apply-one.tasks.workbuddy-long-messages");
}

#[test]
fn opencode_environment_arrays_are_kept_in_plan_and_mcp_json() {
    run_case("plan.opencode.mcp-environment-array");
}
