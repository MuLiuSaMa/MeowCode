//! 会话写路径的契约测试：把 `scripts/rust-session-contract.mjs` 用 Node 真实 `SessionStore` 录下来
//! 的那一串操作逐条回放，**逐字节**比文件树、逐字符串比每一步的返回值与错误形状。
//!
//! - 用例表：`meowcode-rs/fixtures/session/cases.json`（`node scripts/rust-session-contract.mjs write`）
//! - 录制：`meowcode-rs/fixtures/session/node/<name>.json`（`… record`）
//!
//! # 为什么能做到逐字节
//!
//! 录制脚本把 Node 的 `crypto.randomUUID` 与 `globalThis.Date` 换成了确定性序列，并把**每一步消耗
//! 掉的 uuid / 时间戳**记进了录制。这里用同一串值驱动 [`ScriptedIds`] / [`ScriptedClock`]，于是
//! 随机量也成了契约的一部分——不需要「按出现顺序替换占位符」那种会漏掉键序与数字写法的归一化。
//!
//! 唯一的归一化是临时目录：`<root>` 占位符在入参里替换成真实路径、在输出里换回来。
//!
//! # 比什么
//!
//! - 每一步的返回值：`JSON.stringify` 的结果（`undefined` 记成 `null`）；
//! - 每一步的错误：`{"name":…,"message":…}` 或 `{"code":…}`；
//! - 最终文件树：每个文件的原始字节 + 文件名集合（多一个 `index.json` 也算失败——索引不归本 crate）。
//!
//! 失败时报**第一个**差异：文件给字节偏移与两侧上下文，步骤给序号与两侧原值。

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use meow_session::env::{Clock, IdSource};
use meow_session::json::{JsObject, JsString, JsValue};
use meow_session::{CreateOptions, SessionError, SessionStore, StoreEnv};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/session");
const ROOT_PLACEHOLDER: &str = "<root>";

// ---- 脚本化的 id / 时钟 ----

#[derive(Default)]
struct Script {
    uuids: VecDeque<String>,
    dates: VecDeque<String>,
    /// 消费计数：报「谁多要了一个」时用得上
    used_uuids: usize,
    used_dates: usize,
}

struct ScriptedIds(Arc<Mutex<Script>>);

impl IdSource for ScriptedIds {
    fn next_uuid(&mut self) -> String {
        let mut script = self.0.lock().unwrap();
        script.used_uuids += 1;
        script
            .uuids
            .pop_front()
            .expect("Rust 比 Node 多要了一个 uuid：两边消耗随机量的顺序不一致")
    }
}

struct ScriptedClock(Arc<Mutex<Script>>);

impl Clock for ScriptedClock {
    fn now_iso(&mut self) -> String {
        let mut script = self.0.lock().unwrap();
        script.used_dates += 1;
        script
            .dates
            .pop_front()
            .expect("Rust 比 Node 多要了一个时间戳：两边消耗随机量的顺序不一致")
    }
}

// ---- 回放上下文 ----

struct Context {
    root: PathBuf,
    store: Option<SessionStore>,
    script: Arc<Mutex<Script>>,
}

impl Context {
    fn env(&self) -> StoreEnv {
        StoreEnv::new(
            Box::new(ScriptedIds(Arc::clone(&self.script))),
            Box::new(ScriptedClock(Arc::clone(&self.script))),
        )
    }
}

fn run_all() {
    let table = load_table();
    let cases = table
        .get("cases")
        .and_then(JsValue::as_array)
        .expect("cases.json 里要有 cases 数组");
    assert!(cases.len() >= 25, "用例表看起来被截断了：{}", cases.len());

    let mut failures = Vec::new();
    for case in cases {
        let name = str_field(case, "name");
        if let Err(failure) = run_case(case, &name) {
            failures.push(failure);
        }
    }
    assert!(
        failures.is_empty(),
        "{} / {} 条用例与 Node 录制不一致：\n\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n\n")
    );
}

fn load_table() -> JsValue {
    let path = Path::new(FIXTURES).join("cases.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} 读不到（{error}）：先跑 `node scripts/rust-session-contract.mjs write`",
            path.display()
        )
    });
    JsValue::parse(&text).expect("cases.json 必须能解析")
}

fn load_recording(name: &str) -> JsValue {
    let path = Path::new(FIXTURES)
        .join("node")
        .join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} 读不到（{error}）：先跑 `node scripts/rust-session-contract.mjs record`",
            path.display()
        )
    });
    JsValue::parse(&text).expect("录制必须能解析")
}

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-session-contract-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

// ---- 取值小工具 ----

fn str_field(value: &JsValue, key: &str) -> String {
    value
        .get(key)
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
        .unwrap_or_default()
}

fn value_field(value: &JsValue, key: &str) -> JsValue {
    value.get(key).cloned().unwrap_or(JsValue::Undefined)
}

fn number_field(value: &JsValue, key: &str) -> Option<f64> {
    match value.get(key) {
        Some(JsValue::Number(number)) => Some(*number),
        _ => None,
    }
}

/// `{"$repeat": [unit, count]}` / `{"$concat": [...]}`：录制脚本用它把 64KB 的截断输入压成一行。
fn expand(value: &JsValue) -> JsValue {
    match value {
        JsValue::Array(items) => JsValue::Array(items.iter().map(expand).collect()),
        JsValue::Object(object) => {
            if let Some(spec) = object.get("$repeat") {
                let items = spec.as_array().unwrap_or(&[]);
                let unit = items.first().map(expand).unwrap_or(JsValue::Undefined);
                let count = items
                    .get(1)
                    .and_then(|count| match count {
                        JsValue::Number(number) => Some(*number),
                        _ => None,
                    })
                    .unwrap_or(0.0);
                let unit = unit.as_string().cloned().unwrap_or_default();
                let mut units = Vec::with_capacity(unit.len() * count as usize);
                for _ in 0..count as usize {
                    units.extend_from_slice(unit.units());
                }
                return JsValue::String(JsString::new(units));
            }
            if let Some(parts) = object.get("$concat") {
                let mut units = Vec::new();
                for part in parts.as_array().unwrap_or(&[]) {
                    let part = expand(part);
                    if let JsValue::String(text) = part {
                        units.extend_from_slice(text.units());
                    }
                }
                return JsValue::String(JsString::new(units));
            }
            let mut out = JsObject::new();
            for (key, item) in object.iter() {
                out.set(key, expand(item));
            }
            JsValue::Object(out)
        }
        other => other.clone(),
    }
}

/// 用例表里的路径是 `/` 分隔的；`Path::join` 不会把分隔符归一化，Node 的 `path.join` 会——
/// 错误消息里带着路径，混用分隔符就对不上了。
fn join_relative(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .filter(|part| !part.is_empty())
        .fold(root.to_path_buf(), |acc, part| acc.join(part))
}

fn substitute_root(text: &str, root: &Path) -> String {
    text.replace(ROOT_PLACEHOLDER, &root.to_string_lossy())
}

/// 输出里的临时目录换回占位符：落盘内容里是 JSON 转义过的形式，错误消息里是原始形式。
fn normalize_root(text: &str, root: &Path) -> String {
    let root = root.to_string_lossy().into_owned();
    let escaped = root.replace('\\', "\\\\");
    let forward = root.replace('\\', "/");
    text.replace(&escaped, ROOT_PLACEHOLDER)
        .replace(&root, ROOT_PLACEHOLDER)
        .replace(&forward, ROOT_PLACEHOLDER)
}

/// append* 家族返回的是条目 id。
fn some(id: String) -> Option<JsValue> {
    Some(JsValue::from(id))
}

// ---- 单步执行 ----

fn apply(context: &mut Context, raw_op: &JsValue) -> Result<Option<JsValue>, SessionError> {
    let op = expand(raw_op);
    let name = str_field(&op, "op");
    let store_missing =
        || SessionError::TypeError(format!("Cannot read properties of null (reading '{name}')"));

    match name.as_str() {
        "newEntryId" => {
            let mut ids = ScriptedIds(Arc::clone(&context.script));
            Ok(Some(JsValue::from(ids.next_entry_id())))
        }
        "create" => {
            let file = join_relative(&context.root, &str_field(&op, "file"));
            let cwd = substitute_root(&str_field(&op, "cwd"), &context.root);
            let options = CreateOptions::from_js(&value_field(&op, "options"));
            let store = SessionStore::create_with(&file, &cwd, &options, context.env())?;
            let id = store.id()?;
            context.store = Some(store);
            Ok(Some(JsValue::from(id)))
        }
        "load" => {
            let file = join_relative(&context.root, &str_field(&op, "file"));
            let store = SessionStore::load_with(&file, context.env())?;
            let id = store.id()?;
            context.store = Some(store);
            Ok(Some(JsValue::from(id)))
        }
        _ => {
            let store = context.store.as_mut().ok_or_else(store_missing)?;
            // 取字符串入参要保留 UTF-16 码元：孤立代理在 Rust 的 String 里放不下，
            // 而 Node 那边的标题 / 文本里确实可能出现（契约里就有）
            let js = |key: &str| {
                op.get(key)
                    .and_then(JsValue::as_string)
                    .cloned()
                    .unwrap_or_default()
            };
            let value = |key: &str| value_field(&op, key);
            match name.as_str() {
                "appendMessage" => store.append_message(&value("message")).map(some),
                "appendTurnStart" => store.append_turn_start(&value("input")).map(some),
                "appendTurnEnd" => store.append_turn_end(&value("input")).map(some),
                "appendToolCallStarted" => {
                    store.append_tool_call_started(&value("input")).map(some)
                }
                "appendApprovalRequested" => {
                    store.append_approval_requested(&value("input")).map(some)
                }
                "appendApproval" => store
                    .append_approval(
                        js("callId"),
                        js("tool"),
                        &value("input"),
                        matches!(op.get("approved"), Some(JsValue::Bool(true))),
                        &value("options"),
                    )
                    .map(some),
                "appendQueuedPrompt" => store
                    .append_queued_prompt(js("queueId"), js("text"))
                    .map(some),
                "appendQueuedPromptRemoved" => store
                    .append_queued_prompt_removed(js("queueId"), js("reason"))
                    .map(some),
                "appendSessionSettings" => {
                    store.append_session_settings(&value("settings")).map(some)
                }
                "appendCompactionStarted" => {
                    store.append_compaction_started(&value("input")).map(some)
                }
                "appendCompactionEnd" => store.append_compaction_end(&value("input")).map(some),
                "appendCompactionQuality" => {
                    store.append_compaction_quality(&value("input")).map(some)
                }
                "appendCompactionSummary" => store
                    .append_compaction_summary(
                        js("summary"),
                        number_field(&op, "keepRecentMessages").unwrap_or(0.0),
                    )
                    .map(some),
                "appendNativeCompaction" => store
                    .append_native_compaction(js("summary"), &value("native"))
                    .map(some),
                "appendRecovery" => store.append_recovery(&value("actions")).map(some),
                "appendTitle" => store.append_title(js("title")).map(some),
                "appendFileChange" => store
                    .append_file_change(js("path"), js("operation"), js("diff"))
                    .map(some),
                "appendCheckpoint" => {
                    // Node 的 buildSnapshot 返回 null 时 `?? undefined` → entry 里没有 snapshot 键
                    let snapshot = op
                        .get("snapshot")
                        .cloned()
                        .filter(|value| !matches!(value, JsValue::Null | JsValue::Undefined));
                    let mut build = |_id: &str| snapshot.clone();
                    let has_builder = op.get("snapshot").is_some();
                    store
                        .append_checkpoint(
                            &value("input"),
                            if has_builder {
                                Some(&mut build as &mut dyn FnMut(&str) -> Option<JsValue>)
                            } else {
                                None
                            },
                        )
                        .map(Some)
                }
                "appendRewind" => store.append_rewind(&value("input")).map(some),
                "appendPlan" => {
                    let explanation = op.get("explanation").and_then(JsValue::as_string).cloned();
                    store.append_plan(&value("steps"), explanation).map(some)
                }
                "appendUsage" => store.append_usage(&value("usage")).map(some),
                "appendMetrics" => store.append_metrics(&value("metrics")).map(some),
                "appendToolDigests" => store.append_tool_digests(&value("digests")).map(some),
                "appendSubagent" => store.append_subagent(&value("input")).map(some),
                "appendContextNote" => {
                    // 不传 source 时用 Node 的默认值
                    let source = match op.get("source") {
                        Some(JsValue::String(text)) => text.clone(),
                        _ => JsString::from("plan"),
                    };
                    store.append_context_note(js("content"), source).map(some)
                }
                "appendAdmission" => store.append_admission(&value("input")).map(some),
                "appendGateReport" => store.append_gate_report(&value("input")).map(some),
                "appendChildResult" => store.append_child_result(&value("input")).map(some),
                "writePartial" => store.write_partial(&value("input")).map(|()| None),
                "readPartial" => Ok(Some(store.read_partial().unwrap_or(JsValue::Null))),
                "clearPartial" => store.clear_partial().map(|()| None),
                "saveReadCoverage" => {
                    store.save_read_coverage(&value("snapshot"));
                    Ok(None)
                }
                "loadReadCoverage" => Ok(Some(store.load_read_coverage().unwrap_or(JsValue::Null))),
                "flush" => store.flush().map(|()| None),
                "close" => store.close().map(|()| None),
                other => Err(SessionError::TypeError(format!(
                    "契约里出现了未实现的操作：{other}"
                ))),
            }
        }
    }
}

// ---- 用例回放 ----

fn run_case(case: &JsValue, name: &str) -> Result<(), String> {
    let recording = load_recording(name);
    let root = temp_root(name);
    materialize(&root, case);

    let mut context = Context {
        root: root.clone(),
        store: None,
        script: Arc::new(Mutex::new(Script::default())),
    };

    let mut mismatches = Vec::new();
    let ops = case.get("ops").and_then(JsValue::as_array).unwrap_or(&[]);
    let steps = recording
        .get("steps")
        .and_then(JsValue::as_array)
        .unwrap_or(&[]);
    assert_eq!(
        ops.len(),
        steps.len(),
        "{name}: 录制里的步骤数与用例表不一致，重新跑一次 record"
    );

    for (index, (op, step)) in ops.iter().zip(steps).enumerate() {
        // 每一步都用 Node 录下来的那一串 uuid / 时间戳
        {
            let mut script = context.script.lock().unwrap();
            script.uuids = string_list(step.get("uuids"));
            script.dates = string_list(step.get("dates"));
            script.used_uuids = 0;
            script.used_dates = 0;
        }

        if str_field(op, "op") == "batch" {
            let inner_ops = op.get("ops").and_then(JsValue::as_array).unwrap_or(&[]);
            let expected = step
                .get("results")
                .and_then(JsValue::as_array)
                .unwrap_or(&[]);
            for (inner_index, (inner_op, inner_expected)) in
                inner_ops.iter().zip(expected).enumerate()
            {
                let actual = apply(&mut context, inner_op);
                let label = format!(
                    "步骤 {index}.{inner_index}（{}）",
                    str_field(inner_op, "op")
                );
                compare_outcome(&label, &actual, inner_expected, &root, &mut mismatches);
            }
            continue;
        }

        let actual = apply(&mut context, op);
        let label = format!("步骤 {index}（{}）", str_field(op, "op"));
        compare_outcome(&label, &actual, step, &root, &mut mismatches);
    }

    // ---- 文件树 ----
    let tree = read_tree(&root);
    let expected_files = recording.get("files").and_then(JsValue::as_object);
    let mut expected_paths = Vec::new();
    if let Some(files) = expected_files {
        for (path, entry) in files.iter() {
            expected_paths.push(path.to_owned());
            let expected_bytes = expected_file_bytes(entry);
            match tree.get(path) {
                None => mismatches.push(format!("文件 `{path}`：Node 有，Rust 没有")),
                Some(actual) => {
                    let actual_bytes = normalize_bytes(actual, &root);
                    if expected_bytes != actual_bytes {
                        mismatches.push(format!(
                            "文件 `{path}`：{}\n{}",
                            first_difference(&expected_bytes, &actual_bytes),
                            describe_bytes(&expected_bytes, &actual_bytes)
                        ));
                    }
                }
            }
        }
    }
    for path in tree.keys() {
        if !expected_paths.contains(path) {
            mismatches.push(format!(
                "文件 `{path}`：Rust 多写了一个（Node 没有）\n    内容：{:?}",
                String::from_utf8_lossy(&tree[path])
            ));
        }
    }

    let _ = std::fs::remove_dir_all(&root);
    if mismatches.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{name} 与 Node 录制不一致：\n  {}",
            mismatches.join("\n  ")
        ))
    }
}

/// 比一步的返回值与错误形状。两边都先序列化成文本再比：录制里存的就是 `JSON.stringify` 的结果，
/// 错误消息里的临时目录换回 `<root>`（两边各自替换自己的 root）。
fn compare_outcome(
    label: &str,
    actual: &Result<Option<JsValue>, SessionError>,
    expected: &JsValue,
    root: &Path,
    mismatches: &mut Vec<String>,
) {
    let expected_ret = match expected.get("ret") {
        Some(JsValue::String(text)) => Some(normalize_root(&text.to_string_lossy(), root)),
        _ => None,
    };
    let expected_error = match expected.get("error") {
        Some(JsValue::Null) | None => None,
        Some(other) => Some(normalize_root(
            &other.stringify().unwrap_or_else(|| "undefined".to_owned()),
            root,
        )),
    };

    let (actual_ret, actual_error) = match actual {
        Ok(Some(value)) => (
            Some(normalize_root(
                &value.stringify().unwrap_or_else(|| "undefined".to_owned()),
                root,
            )),
            None,
        ),
        Ok(None) => (None, None),
        Err(error) => (
            None,
            Some(normalize_root(
                &error.contract().stringify().unwrap_or_default(),
                root,
            )),
        ),
    };

    if actual_ret != expected_ret {
        mismatches.push(format!(
            "{label} 返回值：\n    Node: {}\n    Rust: {}",
            show_text(expected_ret.as_deref()),
            show_text(actual_ret.as_deref())
        ));
    }
    if actual_error != expected_error {
        mismatches.push(format!(
            "{label} 错误：\n    Node: {}\n    Rust: {}",
            show_text(expected_error.as_deref()),
            show_text(actual_error.as_deref())
        ));
    }
}

fn show_text(value: Option<&str>) -> String {
    match value {
        Some(text) => text.to_owned(),
        None => "<undefined>".to_owned(),
    }
}

fn string_list(value: Option<&JsValue>) -> VecDeque<String> {
    value
        .and_then(JsValue::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| match item {
                    JsValue::String(text) => text.to_string_lossy(),
                    other => other.stringify().unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn materialize(root: &Path, case: &JsValue) {
    let Some(seed) = case.get("seed").and_then(JsValue::as_object) else {
        return;
    };
    for (relative, content) in seed.iter() {
        let file = join_relative(root, relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let text = match content {
            JsValue::String(text) => text.to_string_lossy(),
            other => other.stringify().unwrap_or_default(),
        };
        std::fs::write(&file, text).unwrap();
    }
}

// ---- 文件树 ----

fn read_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    walk(root, "", &mut out);
    out
}

fn walk(directory: &Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let relative = if prefix.is_empty() {
            entry.file_name().to_string_lossy().into_owned()
        } else {
            format!("{prefix}/{}", entry.file_name().to_string_lossy())
        };
        let path = entry.path();
        if path.is_dir() {
            walk(&path, &relative, out);
        } else {
            out.insert(relative, std::fs::read(&path).unwrap_or_default());
        }
    }
}

fn expected_file_bytes(entry: &JsValue) -> Vec<u8> {
    if let Some(JsValue::String(text)) = entry.get("utf8") {
        return text.to_string_lossy().into_bytes();
    }
    if let Some(JsValue::String(base64)) = entry.get("base64") {
        return decode_base64(&base64.to_string_lossy());
    }
    Vec::new()
}

fn normalize_bytes(bytes: &[u8], root: &Path) -> Vec<u8> {
    match std::str::from_utf8(bytes) {
        Ok(text) => normalize_root(text, root).into_bytes(),
        Err(_) => bytes.to_vec(),
    }
}

/// 首个差异：偏移、两侧字节、两侧上下文（各 40 字节，转义后打印）。
fn first_difference(expected: &[u8], actual: &[u8]) -> String {
    let offset = expected
        .iter()
        .zip(actual)
        .position(|(left, right)| left != right)
        .unwrap_or_else(|| expected.len().min(actual.len()));
    format!(
        "第一个差异在字节偏移 {offset}（Node {} 字节 / Rust {} 字节）",
        expected.len(),
        actual.len()
    )
}

fn describe_bytes(expected: &[u8], actual: &[u8]) -> String {
    let offset = expected
        .iter()
        .zip(actual)
        .position(|(left, right)| left != right)
        .unwrap_or_else(|| expected.len().min(actual.len()));
    let window = |bytes: &[u8]| {
        let start = offset.saturating_sub(40);
        let end = (offset + 40).min(bytes.len());
        String::from_utf8_lossy(&bytes[start..end])
            .escape_debug()
            .to_string()
    };
    format!(
        "    Node: …{}\n    Rust: …{}",
        window(expected),
        window(actual)
    )
}

fn decode_base64(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut accumulator = 0u32;
    let mut bits = 0u32;
    for byte in text.bytes() {
        let Some(value) = (match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }) else {
            continue;
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((accumulator >> bits) & 0xFF) as u8);
            accumulator &= (1 << bits) - 1;
        }
    }
    out
}

// ---- 入口 ----

#[test]
fn session_write_path_matches_the_node_recording_byte_for_byte() {
    run_all();
}
