//! 主 Agent 架构图的文档校验、补全与内置种子（↔ `src/agent/harness-document.ts`）。
//!
//! 覆盖写路由要的三件事：`validateHarnessDocument`、`completeHarnessRoles` 与三档内置种子图，
//! 外加 `loadHarnessDocument` / `saveHarnessDocument` / `createHarnessArchitecture` /
//! `renameHarnessArchitecture`。
//!
//! **种子图、角色中文名与档位提示词不手抄**：`scripts/rust-harness-contract.mjs export` 从
//! `dist/` 导出到 `meowcode-rs/fixtures/harness/builtin/`，这里 `include_str!` 进来
//! （手抄 995 行文档逻辑 + 三份大 JSON 必错）。
//!
//! **键序是契约**：落盘与响应都走 [`node_json`]（`JSON.stringify` 的逐字节复刻：键序按插入序、
//! 数字按 JS 的 `Number::toString`、字符串转义集与 Node 一致），不用 `serde_json` 的序列化器——
//! 后者会把 `40.0` 打成 `40.0`、把 `1e21` 打成 `1e21`，与 Node 差一个字节就是漂移。

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Number, Value};

use crate::harness::{is_architecture_id, is_builtin_id};
use crate::js::trim_js;

const REGISTRY_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/harness/builtin/registry.json"
));
const SEEDS_JSON: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/harness/builtin/seeds.json"
));

/// `HARNESS_DOCUMENT_VERSION`。
const DOCUMENT_VERSION: f64 = 1.0;
/// 新建 / 改名时缺省的名字。
const DEFAULT_ARCHITECTURE_NAME: &str = "自定义 Agent";

// ---------------------------------------------------------------------------
// 内置注册表（从 Node 导出）
// ---------------------------------------------------------------------------

fn registry() -> &'static Value {
    static REGISTRY: OnceLock<Value> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        serde_json::from_str(REGISTRY_JSON)
            .expect("fixtures/harness/builtin/registry.json must parse")
    })
}

fn seeds() -> &'static Value {
    static SEEDS: OnceLock<Value> = OnceLock::new();
    SEEDS.get_or_init(|| {
        serde_json::from_str(SEEDS_JSON).expect("fixtures/harness/builtin/seeds.json must parse")
    })
}

/// `AGENT_ROLE_NAMES`（顺序即报错文案里 `join(", ")` 的顺序）。
fn role_names() -> Vec<String> {
    registry()["roles"]
        .as_array()
        .map(|roles| {
            roles
                .iter()
                .filter_map(|role| role["name"].as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn role_entry(name: &str) -> Option<&'static Value> {
    registry()["roles"]
        .as_array()?
        .iter()
        .find(|role| role["name"].as_str() == Some(name))
}

/// `AGENT_ROLE_LABELS[name]`。
fn role_label(name: &str) -> String {
    role_entry(name)
        .and_then(|role| role["label"].as_str())
        .unwrap_or_default()
        .to_owned()
}

/// `definitionFor(name).description`：未知角色回落 general。
fn role_description(name: &str) -> String {
    role_entry(name)
        .or_else(|| role_entry("general"))
        .and_then(|role| role["description"].as_str())
        .unwrap_or_default()
        .to_owned()
}

/// `agentProfileFor(id)`：未知档位回落 standard。
fn profile_entry(profile: &str) -> &'static Value {
    let profiles = &registry()["profiles"];
    profiles
        .get(profile)
        .filter(|_| is_builtin_id(profile))
        .unwrap_or(&profiles["standard"])
}

/// `agentProfileFor(id).roles`。
pub fn profile_roles(profile: &str) -> Vec<String> {
    profile_entry(profile)["roles"]
        .as_array()
        .map(|roles| {
            roles
                .iter()
                .filter_map(|role| role.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// `AGENT_PROFILES[id].prompt`：主 Agent 节点没写提示词时 `GET /harness` 用它预填。
pub fn profile_prompt(profile: &str) -> String {
    profile_entry(profile)["prompt"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

// ---------------------------------------------------------------------------
// JSON.stringify 的逐字节复刻
// ---------------------------------------------------------------------------

/// `JSON.stringify(value)` / `JSON.stringify(value, null, indent)`。
///
/// 与 `serde_json::to_string` 的差别只有一处，但对契约是致命的：数字。JS 的 number 是双精度，
/// `40.0` 与 `1e21` 落盘分别是 `40` 与 `1e+21`，serde_json 会给 `40.0` 与 `1e21`。
pub fn node_json(value: &Value, indent: Option<usize>) -> String {
    let mut out = String::new();
    write_value(&mut out, value, indent, 0);
    out
}

fn write_newline_indent(out: &mut String, indent: Option<usize>, depth: usize) {
    let Some(width) = indent else { return };
    out.push('\n');
    for _ in 0..width * depth {
        out.push(' ');
    }
}

fn write_value(out: &mut String, value: &Value, indent: Option<usize>, depth: usize) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(number) => out.push_str(&js_number_string(number)),
        Value::String(text) => write_string(out, text),
        Value::Array(items) => {
            if items.is_empty() {
                out.push_str("[]");
                return;
            }
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_newline_indent(out, indent, depth + 1);
                write_value(out, item, indent, depth + 1);
            }
            write_newline_indent(out, indent, depth);
            out.push(']');
        }
        Value::Object(map) => {
            if map.is_empty() {
                out.push_str("{}");
                return;
            }
            out.push('{');
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_newline_indent(out, indent, depth + 1);
                write_string(out, key);
                out.push(':');
                if indent.is_some() {
                    out.push(' ');
                }
                write_value(out, item, indent, depth + 1);
            }
            write_newline_indent(out, indent, depth);
            out.push('}');
        }
    }
}

/// `JSON.stringify` 的字符串转义：只转 `"` `\` 与 C0 控制符，非 ASCII 原样输出。
fn write_string(out: &mut String, text: &str) {
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if (control as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", control as u32));
            }
            other => out.push(other),
        }
    }
    out.push('"');
}

/// 超过 2^53 的整数在 JS 里已经丢了精度：按双精度重新渲染，才和 Node 一致。
const MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

fn js_number_string(number: &Number) -> String {
    if let Some(integer) = number.as_i64() {
        return if integer.abs() <= MAX_SAFE_INTEGER {
            integer.to_string()
        } else {
            js_f64_string(integer as f64)
        };
    }
    if let Some(unsigned) = number.as_u64() {
        return if unsigned <= MAX_SAFE_INTEGER as u64 {
            unsigned.to_string()
        } else {
            js_f64_string(unsigned as f64)
        };
    }
    js_f64_string(number.as_f64().unwrap_or(f64::NAN))
}

/// `String(number)`（ECMA-262 `Number::toString`）。
///
/// Rust 的 `{}` 对 f64 给的是「最短可往返」的十进制写法（从不带指数），把它拆成有效数字
/// `s`（去前导零与尾随零）与十进制指数 `n`（`value = 0.s × 10^n`）之后，四个分支就是规范原文：
/// `k ≤ n ≤ 21` 补零、`0 < n ≤ 21` 插小数点、`-6 < n ≤ 0` 补 `0.`、其余走 `1.5e+21` 形态。
pub fn js_f64_string(value: f64) -> String {
    if value.is_nan() || value.is_infinite() {
        return "null".to_owned();
    }
    if value == 0.0 {
        // JSON.stringify(-0) === "0"
        return "0".to_owned();
    }
    let negative = value.is_sign_negative();
    let text = format!("{}", value.abs());
    let (integer_part, fraction_part) = text.split_once('.').unwrap_or((text.as_str(), ""));
    let full = format!("{integer_part}{fraction_part}");
    let leading_zeros = full.bytes().take_while(|byte| *byte == b'0').count();
    let digits = full[leading_zeros..].trim_end_matches('0');
    // 非零值的最短写法至少留一个非零数字；真出现空串只能是 0，上面已经返回了
    let digits = if digits.is_empty() { "0" } else { digits };
    let k = digits.len() as i64;
    let n = integer_part.len() as i64 - leading_zeros as i64;

    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if k <= n && n <= 21 {
        out.push_str(digits);
        for _ in 0..(n - k) {
            out.push('0');
        }
    } else if n > 0 && n <= 21 {
        let split = n as usize;
        out.push_str(&digits[..split]);
        out.push('.');
        out.push_str(&digits[split..]);
    } else if n > -6 && n <= 0 {
        out.push_str("0.");
        for _ in 0..(-n) {
            out.push('0');
        }
        out.push_str(digits);
    } else {
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push('e');
        let exponent = n - 1;
        if exponent >= 0 {
            out.push('+');
        }
        out.push_str(&exponent.to_string());
    }
    out
}

/// `String(value)`：模板字符串与报错文案里的隐式转换。
pub fn js_string_of(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_owned(),
        Some(Value::Null) => "null".to_owned(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => js_number_string(number),
        Some(Value::String(text)) => text.clone(),
        // `Array.prototype.join`：null / undefined 当空串，嵌套数组递归
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string_of(Some(other)),
            })
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
    }
}

// ---------------------------------------------------------------------------
// 校验
// ---------------------------------------------------------------------------

/// `HarnessValidationResult`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Validation {
    pub valid: bool,
    pub errors: Vec<String>,
}

impl Validation {
    fn invalid(errors: Vec<String>) -> Self {
        Self {
            valid: false,
            errors,
        }
    }
}

/// `typeof value === "string" && !value.trim()` 的反面：非空字符串。
fn non_empty_string(value: Option<&Value>) -> Option<&str> {
    match value {
        Some(Value::String(text)) if !crate::js::is_blank_js(text) => Some(text.as_str()),
        _ => None,
    }
}

fn is_number(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Number(_)))
}

/// `validateHarnessDocument`：只管结构契约（版本 / id 唯一 / 边端点存在 / loop-to 目标存在），
/// 外加 role 节点 id 必须命中内置角色注册表。错误文案与顺序逐条对齐 Node。
pub fn validate_document(doc: &Value) -> Validation {
    let Value::Object(candidate) = doc else {
        return Validation::invalid(vec!["Document must be a JSON object.".to_owned()]);
    };

    let mut errors: Vec<String> = Vec::new();
    // `candidate.version !== 1`：只有数值 1 算数，`"1"` 不算（报错文案里 String() 之后看不出来）
    let version_ok = candidate
        .get("version")
        .and_then(Value::as_f64)
        .is_some_and(|version| version == DOCUMENT_VERSION);
    if !version_ok {
        errors.push(format!(
            "Document version must be 1, got {}.",
            js_string_of(candidate.get("version"))
        ));
    }
    let nodes = candidate.get("nodes").filter(|value| value.is_array());
    let edges = candidate.get("edges").filter(|value| value.is_array());
    if nodes.is_none() {
        errors.push("Document 'nodes' must be an array.".to_owned());
    }
    if edges.is_none() {
        errors.push("Document 'edges' must be an array.".to_owned());
    }
    if !errors.is_empty() {
        return Validation::invalid(errors);
    }
    let nodes = nodes
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let edges = edges
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut node_ids: HashSet<&str> = HashSet::new();
    for (index, node) in nodes.iter().enumerate() {
        let Value::Object(entry) = node else {
            errors.push(format!("Node at index {index} must be an object."));
            continue;
        };
        let Some(id) = non_empty_string(entry.get("id")) else {
            errors.push(format!(
                "Node at index {index} is missing a non-empty string 'id'."
            ));
            continue;
        };
        if node_ids.contains(id) {
            errors.push(format!("Duplicate node id \"{id}\"."));
        }
        node_ids.insert(id);

        let node_type = entry.get("type").and_then(Value::as_str);
        let is_kind = |kind: &str| node_type == Some(kind);
        if !matches!(node_type, Some("agent" | "tier" | "gate" | "role")) {
            errors.push(format!(
                "Node \"{id}\" has invalid type \"{}\". Expected \"agent\", \"tier\", \"gate\", or \"role\".",
                js_string_of(entry.get("type"))
            ));
        }

        let Some(Value::Object(data)) = entry.get("data") else {
            errors.push(format!(
                "Node \"{id}\" is missing an object 'data' payload."
            ));
            continue;
        };
        if non_empty_string(data.get("name")).is_none() {
            errors.push(format!(
                "Node \"{id}\" must have a non-empty string 'name' in data."
            ));
        }

        if is_kind("role") {
            // `d.role !== undefined`：键存在就算「已定义」，null 也算
            if let Some(role) = data.get("role")
                && !role.is_string()
            {
                errors.push(format!(
                    "Role node \"{id}\" 'role' must be a string if defined."
                ));
            }
            let role_type = match data.get("role") {
                Some(Value::String(role)) => role.as_str(),
                _ => id,
            };
            if !role_names().iter().any(|name| name == role_type) {
                errors.push(format!(
                    "Role node \"{id}\" must reference a builtin role ({}).",
                    role_names().join(", ")
                ));
            }
            if let Some(prompt) = data.get("systemPrompt")
                && !prompt.is_string()
            {
                errors.push(format!(
                    "Role node \"{id}\" 'systemPrompt' must be a string if defined."
                ));
            }
            if let Some(tools) = data.get("tools") {
                let ok = match tools {
                    Value::Array(items) => items
                        .iter()
                        .all(|tool| non_empty_string(Some(tool)).is_some()),
                    _ => false,
                };
                if !ok {
                    errors.push(format!(
                        "Role node \"{id}\" 'tools' must be an array of non-empty strings if defined."
                    ));
                }
            }
        }
        if is_kind("tier")
            && let Some(instructions) = data.get("instructions")
            && !instructions.is_string()
        {
            errors.push(format!(
                "Tier node \"{id}\" 'instructions' must be a string if defined."
            ));
        }
        if is_kind("gate")
            && let Some(on_fail) = data.get("onFail")
        {
            match on_fail {
                Value::String(text) => {
                    if text != "block" && !text.starts_with("loop-to:") {
                        errors.push(format!(
                            "Gate node \"{id}\" 'onFail' must be \"block\" or \"loop-to:<nodeId>\"."
                        ));
                    }
                }
                _ => errors.push(format!(
                    "Gate node \"{id}\" 'onFail' must be a string if defined."
                )),
            }
        }
        if let Some(position) = entry.get("position") {
            match position {
                Value::Object(coordinates) => {
                    if !is_number(coordinates.get("x")) || !is_number(coordinates.get("y")) {
                        errors.push(format!(
                            "Node \"{id}\" 'position' coordinates (x, y) must be numbers."
                        ));
                    }
                }
                _ => errors.push(format!(
                    "Node \"{id}\" 'position' must be an object with numeric x and y if defined."
                )),
            }
        }
    }

    // gate 的 loop-to 目标必须存在（遍历全部节点，包括上面已经报过错的那几个）
    for node in nodes {
        let Value::Object(entry) = node else { continue };
        if entry.get("type").and_then(Value::as_str) != Some("gate") {
            continue;
        }
        let Some(Value::Object(data)) = entry.get("data") else {
            continue;
        };
        let Some(Value::String(on_fail)) = data.get("onFail") else {
            continue;
        };
        let Some(raw_target) = on_fail.strip_prefix("loop-to:") else {
            continue;
        };
        let target = trim_js(raw_target);
        if !node_ids.contains(target) {
            errors.push(format!(
                "Gate node \"{}\" loop-to target \"{}\" does not exist in nodes.",
                js_string_of(entry.get("id")),
                target
            ));
        }
    }

    let mut edge_ids: HashSet<&str> = HashSet::new();
    for (index, edge) in edges.iter().enumerate() {
        let Value::Object(entry) = edge else {
            errors.push(format!("Edge at index {index} must be an object."));
            continue;
        };
        let Some(id) = non_empty_string(entry.get("id")) else {
            errors.push(format!(
                "Edge at index {index} is missing a non-empty string 'id'."
            ));
            continue;
        };
        if edge_ids.contains(id) {
            errors.push(format!("Duplicate edge id \"{id}\"."));
        }
        edge_ids.insert(id);
        match entry.get("source") {
            Some(Value::String(source)) if node_ids.contains(source.as_str()) => {}
            other => errors.push(format!(
                "Edge \"{id}\" source \"{}\" does not exist in nodes.",
                js_string_of(other)
            )),
        }
        match entry.get("target") {
            Some(Value::String(target)) if node_ids.contains(target.as_str()) => {}
            other => errors.push(format!(
                "Edge \"{id}\" target \"{}\" does not exist in nodes.",
                js_string_of(other)
            )),
        }
        if let Some(order) = entry.get("order")
            && !order.is_number()
        {
            errors.push(format!(
                "Edge \"{id}\" 'order' must be a number if defined."
            ));
        }
    }

    Validation {
        valid: errors.is_empty(),
        errors,
    }
}

// ---------------------------------------------------------------------------
// 内置种子与角色补齐
// ---------------------------------------------------------------------------

/// `builtinHarnessSeed(profile)`：minimal / complex 各一张，其余（含未知 id）回标准档。
pub fn builtin_seed(profile: &str) -> Value {
    let key = match profile {
        "minimal" | "complex" => profile,
        _ => "standard",
    };
    seeds().get(key).cloned().unwrap_or(Value::Null)
}

/// `roleTypeOfNode`：role 节点上写了 `data.role` 用它，否则用节点 id。
/// 空串在 Node 侧被 `.filter(Boolean)` 丢掉，等价于「不算已存在」。
fn role_type_of(node: &Value) -> Option<&str> {
    if node.get("type").and_then(Value::as_str) != Some("role") {
        return None;
    }
    let role = match node.get("data").and_then(|data| data.get("role")) {
        Some(Value::String(role)) => role.as_str(),
        _ => node.get("id").and_then(Value::as_str)?,
    };
    (!role.is_empty()).then_some(role)
}

fn node_position_axis(node: &Value, axis: &str) -> f64 {
    node.get("position")
        .and_then(|position| position.get(axis))
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
}

/// `completeHarnessRoles`：补齐该档位可派发但图里没画出来的内置角色节点（只加不删）。
/// 校验通过的文档保证 `data` 是对象，所以不会撞上 Node 那边 `node.data.role` 的 TypeError。
pub fn complete_roles(doc: &Value, profile: &str) -> Value {
    let wanted: Vec<String> = profile_roles(profile)
        .into_iter()
        .filter(|role| role != "custom")
        .collect();
    let nodes = doc
        .get("nodes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let edges = doc
        .get("edges")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let present: HashSet<&str> = nodes.iter().filter_map(role_type_of).collect();
    let missing: Vec<&String> = wanted
        .iter()
        .filter(|role| !present.contains(role.as_str()))
        .collect();
    if missing.is_empty() {
        return doc.clone();
    }

    let root_id = nodes
        .iter()
        .find(|node| node.get("type").and_then(Value::as_str) == Some("agent"))
        .and_then(|node| node.get("id"))
        .cloned();

    let role_ys: Vec<f64> = nodes
        .iter()
        .filter(|node| {
            node.get("type").and_then(Value::as_str) == Some("role")
                && node_position_axis(node, "x") <= 520.0
        })
        .map(|node| node_position_axis(node, "y"))
        .collect();
    let mut y = role_ys.iter().copied().reduce(f64::max).unwrap_or(20.0) + 120.0;

    let mut new_nodes = nodes.to_vec();
    let mut new_edges = edges.to_vec();
    let mut node_ids: HashSet<String> = nodes
        .iter()
        .filter_map(|node| node.get("id").and_then(Value::as_str))
        .map(ToOwned::to_owned)
        .collect();
    let mut edge_ids: HashSet<String> = edges
        .iter()
        .filter_map(|edge| edge.get("id").and_then(Value::as_str))
        .map(ToOwned::to_owned)
        .collect();

    for role in missing {
        let mut id: String = role.clone();
        let mut sequence = 2;
        while node_ids.contains(&id) {
            id = format!("{role}-{sequence}");
            sequence += 1;
        }
        node_ids.insert(id.clone());

        let mut data = Map::new();
        data.insert("id".to_owned(), Value::String(id.clone()));
        data.insert("name".to_owned(), Value::String(role_label(role)));
        data.insert(
            "description".to_owned(),
            Value::String(format!(
                "{}（自动补齐：该档位可派发）",
                role_description(role)
            )),
        );
        data.insert("role".to_owned(), Value::String(role.clone()));
        let mut position = Map::new();
        position.insert("x".to_owned(), number_of(400.0));
        position.insert("y".to_owned(), number_of(y));
        let mut node = Map::new();
        node.insert("id".to_owned(), Value::String(id.clone()));
        node.insert("type".to_owned(), Value::String("role".to_owned()));
        node.insert("data".to_owned(), Value::Object(data));
        node.insert("position".to_owned(), Value::Object(position));
        new_nodes.push(Value::Object(node));
        y += 120.0;

        if let Some(root) = &root_id {
            let mut edge_id = format!("{}-{id}", js_string_of(Some(root)));
            let mut edge_sequence = 2;
            while edge_ids.contains(&edge_id) {
                edge_id = format!("{}-{id}-{edge_sequence}", js_string_of(Some(root)));
                edge_sequence += 1;
            }
            edge_ids.insert(edge_id.clone());
            let mut edge = Map::new();
            edge.insert("id".to_owned(), Value::String(edge_id));
            edge.insert("source".to_owned(), root.clone());
            edge.insert("target".to_owned(), Value::String(id));
            edge.insert("type".to_owned(), Value::String("agent-role".to_owned()));
            new_edges.push(Value::Object(edge));
        }
    }

    // `{ ...doc, nodes, edges }`：键序不变，nodes / edges 原地替换
    let mut out = doc.clone();
    if let Some(map) = out.as_object_mut() {
        map.insert("nodes".to_owned(), Value::Array(new_nodes));
        map.insert("edges".to_owned(), Value::Array(new_edges));
    }
    out
}

/// 画布坐标是整数就存整数（JS 的 `400.0` 落盘是 `400`）。
fn number_of(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() <= MAX_SAFE_INTEGER as f64 {
        return Value::Number(Number::from(value as i64));
    }
    Number::from_f64(value).map_or(Value::Null, Value::Number)
}

// ---------------------------------------------------------------------------
// 落盘路径与读写
// ---------------------------------------------------------------------------

fn harness_dir(cwd: &Path) -> PathBuf {
    cwd.join(".meowcode").join("harness")
}

fn harness_file(cwd: &Path, id: &str) -> PathBuf {
    harness_dir(cwd).join(format!("{id}.json"))
}

/// 旧版单图：升级前的 `.meowcode/harness.json`，只作为标准 Agent 的兼容来源。
fn legacy_file(cwd: &Path) -> PathBuf {
    cwd.join(".meowcode").join("harness.json")
}

/// Node 的 `fs.readFile(path, "utf8")`：非法 UTF-8 变 U+FFFD，不是错误。
fn read_text(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn write_text(path: &Path, text: &str) -> Result<(), String> {
    fs::write(path, text).map_err(|error| format!("{error}"))
}

/// `loadHarnessDocument`：文件缺失或结构非法时回退内置种子（非法文件打印告警）。
pub fn load_document(cwd: &Path, id: &str) -> Value {
    let builtin = if is_builtin_id(id) { id } else { "standard" };
    let mut candidates = vec![harness_file(cwd, id)];
    if id == "standard" {
        candidates.push(legacy_file(cwd));
    }
    for path in candidates {
        let Some(raw) = read_text(&path) else {
            continue;
        };
        let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let result = validate_document(&parsed);
        if result.valid {
            return complete_roles(&parsed, builtin);
        }
        eprintln!(
            "[meowcode] ignoring invalid harness document ({}):\n- {}",
            path.display(),
            result.errors.join("\n- ")
        );
    }
    complete_roles(&builtin_seed(builtin), builtin)
}

/// `{ ...source, ...overrides }` 的对象展开；数组与字符串按索引展开，标量没有自有可枚举属性。
fn spread_into(target: &mut Map<String, Value>, source: Option<&Value>) {
    match source {
        None | Some(Value::Null) => {}
        Some(Value::Object(map)) => {
            for (key, value) in map {
                target.insert(key.clone(), value.clone());
            }
        }
        Some(Value::Array(items)) => {
            for (index, value) in items.iter().enumerate() {
                target.insert(index.to_string(), value.clone());
            }
        }
        Some(Value::String(text)) => {
            for (index, character) in text.chars().enumerate() {
                target.insert(index.to_string(), Value::String(character.to_string()));
            }
        }
        Some(Value::Bool(_) | Value::Number(_)) => {}
    }
}

/// `withRootAgentName`：把架构名写进根 agent 节点（优先 id=main，否则取第一个 agent 节点）。
fn with_root_agent_name(doc: &Value, name: &str) -> Value {
    let nodes = doc
        .get("nodes")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let is_agent = |node: &&Value| node.get("type").and_then(Value::as_str) == Some("agent");
    let root_id = nodes
        .iter()
        .find(|node| is_agent(node) && node.get("id").and_then(Value::as_str) == Some("main"))
        .or_else(|| nodes.iter().find(is_agent))
        .and_then(|node| node.get("id"))
        .cloned();
    let Some(root_id) = root_id else {
        return doc.clone();
    };

    let mut out = doc.clone();
    let Some(Value::Array(nodes)) = out.get_mut("nodes") else {
        return out;
    };
    for node in nodes.iter_mut() {
        if node.get("id") != Some(&root_id) {
            continue;
        }
        if let Some(Value::Object(data)) = node.get_mut("data") {
            data.insert("name".to_owned(), Value::String(name.to_owned()));
        }
    }
    out
}

/// `document.metadata?.name?.trim()`：非字符串会抛 TypeError（外层 catch-all 回 400）。
fn declared_name(doc: &Value) -> Result<Option<String>, String> {
    let Some(metadata) = doc.get("metadata").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let Some(name) = metadata.get("name").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    match name {
        Value::String(text) => {
            let trimmed = trim_js(text);
            Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
        }
        _ => Err("document.metadata?.name?.trim is not a function".to_owned()),
    }
}

/// `{ ...doc, metadata: { ...doc.metadata, ...fields } }`。
fn with_metadata(doc: &Value, fields: &[(&str, Value)]) -> Value {
    let mut metadata = Map::new();
    spread_into(&mut metadata, doc.get("metadata"));
    for (key, value) in fields {
        metadata.insert((*key).to_owned(), value.clone());
    }
    let mut out = doc.clone();
    if let Some(map) = out.as_object_mut() {
        map.insert("metadata".to_owned(), Value::Object(metadata));
    }
    out
}

/// `new Date().toISOString()`：`YYYY-MM-DDTHH:mm:ss.sssZ`。
pub fn now_iso() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default();
    let seconds = millis.div_euclid(1000);
    let sub_millis = millis.rem_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let time_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{sub_millis:03}Z",
        time_of_day / 3600,
        (time_of_day % 3600) / 60,
        time_of_day % 60
    )
}

/// Howard Hinnant 的 `civil_from_days`：Unix 纪元天数 → 公历年月日。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_index + 2) / 5 + 1) as u32;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// `saveHarnessDocument`：校验并落盘；invalid 时不写文件。`Err` 是 Node 那边抛出的异常文本。
pub fn save_document(cwd: &Path, doc: &Value, id: &str) -> Result<Validation, String> {
    let result = validate_document(doc);
    if !result.valid {
        return Ok(result);
    }
    let file_path = harness_file(cwd, id);
    if let Some(parent) = file_path.parent() {
        fs::create_dir_all(parent).map_err(|error| format!("{error}"))?;
    }
    let named = match declared_name(doc)? {
        Some(name) => with_root_agent_name(doc, &name),
        None => doc.clone(),
    };
    let with_meta = with_metadata(&named, &[("updatedAt", Value::String(now_iso()))]);
    write_text(&file_path, &format!("{}\n", node_json(&with_meta, Some(2))))?;
    Ok(Validation {
        valid: true,
        errors: Vec::new(),
    })
}

/// `createHarnessArchitecture` 的返回值。
#[derive(Debug, Clone)]
pub struct CreatedArchitecture {
    pub id: String,
    pub name: String,
    pub document: Value,
}

/// `createHarnessArchitecture`：生成 `custom-1` / `custom-2` … 的 id，默认复制标准 Agent 的图。
///
/// `name` / `clone_from` 传原始 JSON 值：`name` 不是字符串时 Node 抛 TypeError（顺序在
/// 读源图之后），所以这里也把类型检查放在同一位置。
pub fn create_architecture(
    cwd: &Path,
    name: Option<&Value>,
    clone_from: Option<&Value>,
) -> Result<CreatedArchitecture, String> {
    let dir = harness_dir(cwd);
    fs::create_dir_all(&dir).map_err(|error| format!("{error}"))?;
    let mut sequence = 1;
    let mut id = format!("custom-{sequence}");
    while harness_file(cwd, &id).exists() {
        sequence += 1;
        id = format!("custom-{sequence}");
    }
    let source_id = match clone_from {
        Some(Value::String(value)) if is_architecture_id(value) => value.as_str(),
        _ => "standard",
    };
    let source = load_document(cwd, source_id);

    let name = match name {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => return Err("(options.name ?? \"\").trim is not a function".to_owned()),
    };
    let trimmed = trim_js(&name);
    let name = if trimmed.is_empty() {
        DEFAULT_ARCHITECTURE_NAME.to_owned()
    } else {
        trimmed.to_owned()
    };

    let document = with_root_agent_name(
        &with_metadata(
            &source,
            &[
                ("name", Value::String(name.clone())),
                ("createdAt", Value::String(now_iso())),
            ],
        ),
        &name,
    );
    write_text(
        &harness_file(cwd, &id),
        &format!("{}\n", node_json(&document, Some(2))),
    )?;
    Ok(CreatedArchitecture { id, name, document })
}

/// `renameHarnessArchitecture`：内置三档不允许改；文档读不回来 / 不合法按「不存在」处理。
/// `Ok(false)` → 路由回 404，`Err` → 路由回 400 `invalid_request`。
pub fn rename_architecture(cwd: &Path, id: &str, name: Option<&Value>) -> Result<bool, String> {
    if !is_architecture_id(id) || is_builtin_id(id) {
        return Ok(false);
    }
    let file_path = harness_file(cwd, id);
    let Some(raw) = read_text(&file_path) else {
        return Ok(false);
    };
    let Ok(document) = serde_json::from_str::<Value>(&raw) else {
        return Ok(false);
    };
    if !validate_document(&document).valid {
        return Ok(false);
    }
    let name = match name {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => return Err("name.trim is not a function".to_owned()),
    };
    let trimmed = trim_js(&name);
    let trimmed = if trimmed.is_empty() {
        DEFAULT_ARCHITECTURE_NAME
    } else {
        trimmed
    };
    let next = with_root_agent_name(
        &with_metadata(
            &document,
            &[
                ("name", Value::String(trimmed.to_owned())),
                ("updatedAt", Value::String(now_iso())),
            ],
        ),
        trimmed,
    );
    write_text(&file_path, &format!("{}\n", node_json(&next, Some(2))))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("meow-harness-doc-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn js_numbers_render_like_javascript() {
        for (value, expected) in [
            (0.0, "0"),
            (-0.0, "0"),
            (40.0, "40"),
            (-0.5, "-0.5"),
            (1.5, "1.5"),
            (100.0, "100"),
            (1e21, "1e+21"),
            (1.5e21, "1.5e+21"),
            (1e-6, "0.000001"),
            (1e-7, "1e-7"),
            (123.456, "123.456"),
            (f64::NAN, "null"),
            (f64::INFINITY, "null"),
        ] {
            assert_eq!(js_f64_string(value), expected, "{value}");
        }
    }

    #[test]
    fn integers_beyond_the_safe_range_go_through_the_double() {
        // JSON.parse("18446744073709551615") 在 JS 里是 18446744073709552000
        let parsed: Value = serde_json::from_str("18446744073709551615").unwrap();
        assert_eq!(node_json(&parsed, None), "18446744073709552000");
        let safe: Value = serde_json::from_str("9007199254740991").unwrap();
        assert_eq!(node_json(&safe, None), "9007199254740991");
    }

    #[test]
    fn stringify_matches_json_stringify() {
        let value = json!({
            "b": [1, {"c": "引号\" 反斜杠\\ 换行\n 控制\u{1} 中文 😀"}],
            "a": [],
            "empty": {},
            "n": null,
            "t": true
        });
        assert_eq!(
            node_json(&value, None),
            "{\"b\":[1,{\"c\":\"引号\\\" 反斜杠\\\\ 换行\\n 控制\\u0001 中文 😀\"}],\"a\":[],\"empty\":{},\"n\":null,\"t\":true}"
        );
        assert_eq!(
            node_json(&json!({"a": [1, 2]}), Some(2)),
            "{\n  \"a\": [\n    1,\n    2\n  ]\n}"
        );
        // 空数组 / 空对象不换行
        assert_eq!(
            node_json(&json!({"a": [], "b": {}}), Some(2)),
            "{\n  \"a\": [],\n  \"b\": {}\n}"
        );
    }

    #[test]
    fn string_conversion_follows_javascript() {
        assert_eq!(js_string_of(None), "undefined");
        assert_eq!(js_string_of(Some(&Value::Null)), "null");
        assert_eq!(js_string_of(Some(&json!(5))), "5");
        assert_eq!(js_string_of(Some(&json!(1.5))), "1.5");
        assert_eq!(js_string_of(Some(&json!([1, 2]))), "1,2");
        assert_eq!(js_string_of(Some(&json!([null, 1]))), ",1");
        assert_eq!(js_string_of(Some(&json!({"a": 1}))), "[object Object]");
        assert_eq!(js_string_of(Some(&json!(true))), "true");
    }

    #[test]
    fn seeds_cover_the_three_builtin_tiers() {
        for profile in ["standard", "minimal", "complex"] {
            let seed = builtin_seed(profile);
            assert!(validate_document(&seed).valid, "{profile}");
            assert_eq!(seed["version"], json!(1));
        }
        // 未知档位回标准档
        assert_eq!(builtin_seed("custom-1"), builtin_seed("standard"));
        // 种子图本身已经补齐：再补一次不改变任何东西
        for profile in ["standard", "minimal", "complex"] {
            assert_eq!(
                complete_roles(&builtin_seed(profile), profile),
                builtin_seed(profile)
            );
        }
    }

    #[test]
    fn validation_reports_the_same_errors_as_node() {
        let doc = json!({
            "version": 2,
            "nodes": [
                { "type": "agent", "data": { "name": "没有 id" } },
                { "id": "n2", "type": "tier" }
            ],
            "edges": [{ "source": "n2", "target": "n3" }]
        });
        let result = validate_document(&doc);
        assert!(!result.valid);
        // 版本 / nodes / edges 三项有错就直接返回，节点级的错误不再往下报
        assert_eq!(result.errors, ["Document version must be 1, got 2."]);

        let shaped = json!({
            "version": 1,
            "nodes": [
                { "type": "agent", "data": { "name": "没有 id" } },
                { "id": "n2", "type": "tier" },
                { "id": "n3", "type": "gate", "data": { "name": "   " } },
                { "id": "n4", "type": "weird", "data": { "name": "类型不对" } },
                "not-an-object",
                { "id": "n5", "type": "role", "data": { "name": "角色", "role": 5 } }
            ],
            "edges": [{ "source": "n2", "target": "n3" }, "not-an-object"]
        });
        assert_eq!(
            validate_document(&shaped).errors,
            vec![
                "Node at index 0 is missing a non-empty string 'id'.".to_owned(),
                "Node \"n2\" is missing an object 'data' payload.".to_owned(),
                "Node \"n3\" must have a non-empty string 'name' in data.".to_owned(),
                "Node \"n4\" has invalid type \"weird\". Expected \"agent\", \"tier\", \"gate\", or \"role\"."
                    .to_owned(),
                "Node at index 4 must be an object.".to_owned(),
                "Role node \"n5\" 'role' must be a string if defined.".to_owned(),
                // role 不是字符串时按节点 id 找注册表：n5 同样不在里面
                format!(
                    "Role node \"n5\" must reference a builtin role ({}).",
                    role_names().join(", ")
                ),
                "Edge at index 0 is missing a non-empty string 'id'.".to_owned(),
                "Edge at index 1 must be an object.".to_owned(),
            ]
        );
    }

    #[test]
    fn a_non_object_document_is_rejected_first() {
        for doc in [json!([1]), json!("x"), json!(null), json!(3)] {
            let result = validate_document(&doc);
            assert_eq!(result.errors, ["Document must be a JSON object."]);
        }
    }

    #[test]
    fn duplicate_ids_and_dangling_references_are_reported() {
        let doc = json!({
            "version": 1,
            "nodes": [
                { "id": "main", "type": "agent", "data": { "name": "主" } },
                { "id": "main", "type": "agent", "data": { "name": "主" } },
                { "id": "G4", "type": "gate", "data": { "name": "门禁", "onFail": "loop-to:nope" } }
            ],
            "edges": [
                { "id": "e", "source": "main", "target": "ghost", "type": "agent-role" },
                { "id": "e", "source": "main", "target": "main", "type": "agent-role" }
            ]
        });
        let result = validate_document(&doc);
        assert!(!result.valid);
        assert_eq!(
            result.errors,
            [
                "Duplicate node id \"main\".",
                "Gate node \"G4\" loop-to target \"nope\" does not exist in nodes.",
                // 边按数组顺序报：第一条边先报端点，第二条边才报重复 id
                "Edge \"e\" target \"ghost\" does not exist in nodes.",
                "Duplicate edge id \"e\".",
            ]
        );
    }

    #[test]
    fn role_nodes_must_reference_the_builtin_registry() {
        let doc = json!({
            "version": 1,
            "nodes": [{ "id": "nope", "type": "role", "data": { "name": "别名" } }],
            "edges": []
        });
        let result = validate_document(&doc);
        assert_eq!(
            result.errors,
            [format!(
                "Role node \"nope\" must reference a builtin role ({}).",
                role_names().join(", ")
            )]
        );
        // 写了 role 就以 role 为准
        let aliased = json!({
            "version": 1,
            "nodes": [{ "id": "nope", "type": "role", "data": { "name": "别名", "role": "general" } }],
            "edges": []
        });
        assert!(validate_document(&aliased).valid);
    }

    #[test]
    fn completion_appends_missing_roles_and_avoids_collisions() {
        let doc = json!({
            "version": 1,
            "nodes": [
                { "id": "main", "type": "agent", "data": { "id": "main", "name": "主" } },
                { "id": "general", "type": "role", "data": { "id": "general", "name": "通用", "role": "general" }, "position": { "x": 400, "y": 20 } },
                { "id": "explore-2", "type": "role", "data": { "id": "explore-2", "name": "探索", "role": "explore" }, "position": { "x": 900, "y": 9999 } }
            ],
            "edges": []
        });
        let completed = complete_roles(&doc, "minimal");
        // minimal 只要 general / explore：两个都在（explore 走的是别名 explore-2），什么都不补
        assert_eq!(completed, doc);

        let standard = complete_roles(&doc, "standard");
        let nodes = standard["nodes"].as_array().unwrap();
        // explore 已经在（data.role 命中），新增的是 planner / implementer / reviewer / verifier
        assert_eq!(nodes.len(), 7);
        assert_eq!(nodes[3]["id"], json!("planner"));
        assert_eq!(nodes[6]["id"], json!("verifier"));
        // x > 520 的不参与最大值：起点是 20 + 120
        assert_eq!(nodes[3]["position"], json!({ "x": 400, "y": 140 }));
        assert_eq!(nodes[6]["position"], json!({ "x": 400, "y": 500 }));
        assert_eq!(
            nodes[3]["data"]["description"],
            json!(format!(
                "{}（自动补齐：该档位可派发）",
                role_description("planner")
            ))
        );
        // 键序：id / type / data{id,name,description,role} / position{x,y}
        assert_eq!(
            node_json(&nodes[3], None),
            format!(
                "{{\"id\":\"planner\",\"type\":\"role\",\"data\":{{\"id\":\"planner\",\"name\":\"{}\",\"description\":\"{}（自动补齐：该档位可派发）\",\"role\":\"planner\"}},\"position\":{{\"x\":400,\"y\":140}}}}",
                role_label("planner"),
                role_description("planner")
            )
        );
        // 每个新角色连一条 agent-role 边
        let edges = standard["edges"].as_array().unwrap();
        assert_eq!(edges.len(), 4);
        assert_eq!(edges[0]["id"], json!("main-planner"));
        assert_eq!(edges[0]["source"], json!("main"));
        assert_eq!(edges[3]["target"], json!("verifier"));
    }

    #[test]
    fn completion_numbers_colliding_ids() {
        let doc = json!({
            "version": 1,
            "nodes": [
                { "id": "main", "type": "agent", "data": { "id": "main", "name": "主" } },
                { "id": "general", "type": "role", "data": { "id": "general", "name": "通用", "role": "general" } },
                { "id": "planner", "type": "role", "data": { "id": "planner", "name": "规划", "role": "planner" } },
                { "id": "planner-2", "type": "role", "data": { "id": "planner-2", "name": "规划", "role": "planner" } }
            ],
            "edges": [
                { "id": "main-general", "source": "main", "target": "general", "type": "agent-role" },
                { "id": "main-planner", "source": "main", "target": "planner", "type": "agent-role" },
                { "id": "main-planner-2", "source": "main", "target": "planner-2", "type": "agent-role" }
            ]
        });
        let completed = complete_roles(&doc, "standard");
        let ids: Vec<&str> = completed["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|node| node["id"].as_str().unwrap())
            .collect();
        // explore / implementer / reviewer / verifier 新增（planner 已在）
        assert_eq!(
            ids,
            [
                "main",
                "general",
                "planner",
                "planner-2",
                "explore",
                "implementer",
                "reviewer",
                "verifier"
            ]
        );
        let edge_ids: Vec<&str> = completed["edges"]
            .as_array()
            .unwrap()
            .iter()
            .map(|edge| edge["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            edge_ids,
            [
                "main-general",
                "main-planner",
                "main-planner-2",
                "main-explore",
                "main-implementer",
                "main-reviewer",
                "main-verifier"
            ]
        );
    }

    #[test]
    fn save_writes_pretty_json_and_syncs_the_root_agent_name() {
        let dir = temp_dir("save");
        let doc = json!({
            "version": 1,
            "nodes": [{ "id": "main", "type": "agent", "data": { "id": "main", "name": "旧" } }],
            "edges": [],
            "metadata": { "name": "  新名字  " }
        });
        let result = save_document(&dir, &doc, "custom-1").unwrap();
        assert!(result.valid);
        let raw = fs::read_to_string(dir.join(".meowcode/harness/custom-1.json")).unwrap();
        assert!(raw.ends_with("}\n"));
        assert!(raw.contains("\"name\": \"新名字\""));
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        // 根 agent 节点名用 trim 之后的值；metadata.name 本身原样保留
        assert_eq!(parsed["nodes"][0]["data"]["name"], json!("新名字"));
        assert_eq!(parsed["metadata"]["name"], json!("  新名字  "));
        assert!(parsed["metadata"]["updatedAt"].is_string());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_refuses_to_write_an_invalid_document() {
        let dir = temp_dir("save-invalid");
        let result = save_document(
            &dir,
            &json!({ "version": 1, "nodes": [], "edges": "x" }),
            "standard",
        )
        .unwrap();
        assert!(!result.valid);
        assert!(!dir.join(".meowcode").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_rejects_a_non_string_metadata_name_like_node_does() {
        let dir = temp_dir("save-name");
        let doc = json!({
            "version": 1,
            "nodes": [{ "id": "main", "type": "agent", "data": { "id": "main", "name": "主" } }],
            "edges": [],
            "metadata": { "name": 5 }
        });
        assert_eq!(
            save_document(&dir, &doc, "standard").unwrap_err(),
            "document.metadata?.name?.trim is not a function"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_picks_the_next_free_id_and_clones_the_source() {
        let dir = temp_dir("create");
        fs::create_dir_all(harness_dir(&dir)).unwrap();
        fs::write(harness_file(&dir, "custom-1"), "{}").unwrap();
        let created = create_architecture(&dir, None, None).unwrap();
        assert_eq!(created.id, "custom-2");
        assert_eq!(created.name, "自定义 Agent");
        assert_eq!(created.document["metadata"]["name"], json!("自定义 Agent"));
        assert!(created.document["metadata"]["createdAt"].is_string());
        // 源图是标准档种子：补齐之后角色齐全
        assert!(validate_document(&created.document).valid);
        let raw = fs::read_to_string(harness_file(&dir, "custom-2")).unwrap();
        assert!(raw.starts_with("{\n  \"version\": 1,"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_rejects_a_non_string_name() {
        let dir = temp_dir("create-name");
        assert_eq!(
            create_architecture(&dir, Some(&json!(5)), None).unwrap_err(),
            "(options.name ?? \"\").trim is not a function"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_requires_a_valid_document_and_refuses_builtins() {
        let dir = temp_dir("rename");
        fs::create_dir_all(harness_dir(&dir)).unwrap();
        fs::write(
            harness_file(&dir, "custom-1"),
            json!({
                "version": 1,
                "nodes": [{ "id": "main", "type": "agent", "data": { "id": "main", "name": "旧" } }],
                "edges": []
            })
            .to_string(),
        )
        .unwrap();
        assert!(rename_architecture(&dir, "custom-1", Some(&json!("新"))).unwrap());
        let parsed: Value =
            serde_json::from_str(&fs::read_to_string(harness_file(&dir, "custom-1")).unwrap())
                .unwrap();
        assert_eq!(parsed["metadata"]["name"], json!("新"));
        assert_eq!(parsed["nodes"][0]["data"]["name"], json!("新"));
        // 内置三档与非法 id 一律 false
        assert!(!rename_architecture(&dir, "standard", None).unwrap());
        assert!(!rename_architecture(&dir, "Bad Name", None).unwrap());
        // 文档不合法按不存在处理
        fs::write(harness_file(&dir, "custom-2"), "not json").unwrap();
        assert!(!rename_architecture(&dir, "custom-2", None).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_rejects_a_non_string_name_only_after_reading_the_document() {
        let dir = temp_dir("rename-name");
        fs::create_dir_all(harness_dir(&dir)).unwrap();
        // 文件不存在：先回 false，不会走到 name.trim()
        assert!(!rename_architecture(&dir, "custom-1", Some(&json!(5))).unwrap());
        fs::write(
            harness_file(&dir, "custom-1"),
            json!({ "version": 1, "nodes": [], "edges": [] }).to_string(),
        )
        .unwrap();
        assert_eq!(
            rename_architecture(&dir, "custom-1", Some(&json!(5))).unwrap_err(),
            "name.trim is not a function"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_falls_back_to_the_seed_and_the_legacy_file() {
        let dir = temp_dir("load");
        // 没有文件：回种子
        assert_eq!(
            load_document(&dir, "standard"),
            complete_roles(&builtin_seed("standard"), "standard")
        );
        // 旧版单图只对标准档生效
        fs::create_dir_all(dir.join(".meowcode")).unwrap();
        let legacy = json!({
            "version": 1,
            "nodes": [{ "id": "main", "type": "agent", "data": { "id": "main", "name": "旧版" } }],
            "edges": []
        });
        fs::write(legacy_file(&dir), legacy.to_string()).unwrap();
        assert_eq!(
            load_document(&dir, "standard")["nodes"][0]["data"]["name"],
            json!("旧版")
        );
        assert_eq!(
            load_document(&dir, "custom-1"),
            complete_roles(&builtin_seed("standard"), "standard")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn iso_timestamps_have_the_node_shape() {
        let stamp = now_iso();
        assert_eq!(stamp.len(), 24);
        assert!(stamp.ends_with('Z'));
        assert_eq!(&stamp[4..5], "-");
        assert_eq!(&stamp[10..11], "T");
        assert_eq!(&stamp[19..20], ".");
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
    }
}
