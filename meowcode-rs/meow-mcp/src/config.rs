//! MCP 配置：`McpServerConfig` 的原始形状、`${VAR}` 展开、缺失凭据检测、多根合并读取，
//! 以及 restart 用来判断「配置 / 凭据有没有变」的两个比较器。
//!
//! 对齐 `src/plugins/mcp.ts` 的同名前缀函数。**配置对象刻意保留 JSON 原样**（不反序列化成
//! 结构体）：Node 侧 `readMcpConfig` 存的就是 `JSON.parse` 出来的对象，`jsonEqual` 与
//! `expansionFingerprint` 都直接吃它——一旦 Rust 侧「顺手」补默认值或丢字段，restart 的
//! diff 判定就会和 Node 分叉。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Map, Value};

use crate::js::{cmp_utf16, is_truthy, js_to_string};

/// 一个 server 的配置。内部就是 `JSON.parse` 的原样值（Node 侧同理）。
#[derive(Debug, Clone, PartialEq)]
pub struct McpServerConfig(Value);

impl McpServerConfig {
    pub fn from_value(value: Value) -> Self {
        Self(value)
    }

    pub fn as_value(&self) -> &Value {
        &self.0
    }

    pub fn into_value(self) -> Value {
        self.0
    }

    fn field(&self, name: &str) -> Option<&Value> {
        self.0.get(name)
    }

    /// `typeof config.command === "string" ? config.command : undefined`
    pub fn command(&self) -> Option<&str> {
        self.field("command").and_then(Value::as_str)
    }

    /// `config.url`（字符串形态）。
    pub fn url(&self) -> Option<&str> {
        self.field("url").and_then(Value::as_str)
    }

    /// `config.args`（数组形态），非数组时按缺省处理。
    pub fn args(&self) -> Option<&Vec<Value>> {
        self.field("args").and_then(Value::as_array)
    }

    /// `config.env` / `config.headers` 的键值表；非对象时按缺省处理。
    pub fn object_field(&self, name: &str) -> Option<&Map<String, Value>> {
        self.field(name).and_then(Value::as_object)
    }

    /// `config.trust === false`
    pub fn trust_is_false(&self) -> bool {
        matches!(self.field("trust"), Some(Value::Bool(false)))
    }

    /// `config.timeoutMs`：只有有限数字才认（Node 侧 `??` 只挡 null / undefined）。
    pub fn timeout_ms(&self) -> Option<u64> {
        let number = self.field("timeoutMs")?.as_f64()?;
        if !number.is_finite() || number < 0.0 {
            return None;
        }
        Some(number as u64)
    }

    /// `config.enabled === false`
    pub fn enabled_is_false(&self) -> bool {
        matches!(self.field("enabled"), Some(Value::Bool(false)))
    }

    /// `config.auth?.type === "oauth"` 时才有的子字段。
    pub fn auth_field(&self, name: &str) -> Option<&Value> {
        let auth = self.field("auth")?;
        if auth.get("type").and_then(Value::as_str) != Some("oauth") {
            return None;
        }
        auth.get(name)
    }
}

/// 环境变量读取器。传闭包进来是为了离线单测（Node 侧直接读 `process.env`）。
pub type EnvLookup<'a> = &'a dyn Fn(&str) -> Option<String>;

/// 可跨线程共享的环境读取器（工厂 / manager / OAuth 都用它）。
pub type EnvFn = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// `/\$\{([A-Za-z_][A-Za-z0-9_]*)\}/g`：变量名首字符必须是字母或下划线。
fn scan_placeholders(value: &str) -> Vec<&str> {
    let bytes = value.as_bytes();
    let mut names = Vec::new();
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] != b'$' || bytes[index + 1] != b'{' {
            index += 1;
            continue;
        }
        let start = index + 2;
        let Some(first) = bytes.get(start) else { break };
        if !(first.is_ascii_alphabetic() || *first == b'_') {
            index += 1;
            continue;
        }
        let mut end = start + 1;
        while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
            end += 1;
        }
        if bytes.get(end) == Some(&b'}') {
            names.push(&value[start..end]);
            index = end + 1;
        } else {
            // 不是完整占位：整体不匹配，`$` 之后继续找（正则会在下一个位置重新尝试）
            index += 1;
        }
    }
    names
}

/// `expandEnvTemplates`：url / headers 值 / env 值 / args 里的 `${VAR}` 用进程环境展开。
pub fn expand_env_templates(value: &str, env: EnvLookup<'_>) -> String {
    let mut out = String::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'$' && bytes.get(index + 1) == Some(&b'{') {
            let start = index + 2;
            let first_ok = bytes
                .get(start)
                .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_');
            if first_ok {
                let mut end = start + 1;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                if bytes.get(end) == Some(&b'}') {
                    out.push_str(&env(&value[start..end]).unwrap_or_default());
                    index = end + 1;
                    continue;
                }
            }
        }
        // 按字符推进：多字节序列里不可能出现 `$` / `{`，但要保证切点落在字符边界上
        let ch = value[index..].chars().next().expect("index 落在字符边界");
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

/// `unresolvedEnvVars`：进程环境补不出来的 `${VAR}` 名单（空串也算缺）。
///
/// 扫描顺序即 Node 的顺序：command → args → url → headers → env；`Set` 去重且保留首次出现序。
pub fn unresolved_env_vars(config: &McpServerConfig, env: EnvLookup<'_>) -> Vec<String> {
    let mut missing: Vec<String> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut scan = |value: &str| {
        for name in scan_placeholders(value) {
            let resolved = env(name);
            if resolved.as_deref().is_none_or(str::is_empty) && seen.insert(name.to_owned()) {
                missing.push(name.to_owned());
            }
        }
    };
    if let Some(command) = config.command() {
        scan(command);
    }
    if let Some(args) = config.args() {
        for arg in args {
            if let Some(text) = arg.as_str() {
                scan(text);
            }
        }
    }
    if let Some(url) = config.url() {
        scan(url);
    }
    if let Some(headers) = config.object_field("headers") {
        for value in headers.values() {
            if let Some(text) = value.as_str() {
                scan(text);
            }
        }
    }
    if let Some(entries) = config.object_field("env") {
        for value in entries.values() {
            if let Some(text) = value.as_str() {
                scan(text);
            }
        }
    }
    missing
}

/// `readMcpConfig` 的返回值。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct McpConfigRead {
    /// 合并后的 server 表：user 根在前、project 根在后，同名 project 覆盖 user；
    /// 覆盖保留原插入位置（JS 对象赋已有键不改顺序）。
    pub servers: Vec<(String, McpServerConfig)>,
    /// 损坏文件的告警（一个坏文件不拖垮启动）。
    pub errors: Vec<String>,
}

impl McpConfigRead {
    pub fn get(&self, name: &str) -> Option<&McpServerConfig> {
        self.servers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, config)| config)
    }

    /// `{ servers, errors }`：与 Node 的返回值同形（键序 servers → errors）。
    pub fn to_value(&self) -> Value {
        let mut servers = Map::new();
        for (name, config) in &self.servers {
            servers.insert(name.clone(), config.as_value().clone());
        }
        let mut out = Map::new();
        out.insert("servers".to_owned(), Value::Object(servers));
        out.insert(
            "errors".to_owned(),
            Value::Array(
                self.errors
                    .iter()
                    .map(|error| Value::String(error.clone()))
                    .collect(),
            ),
        );
        Value::Object(out)
    }
}

/// `path.join(root, ".meowcode", "mcp.json")`
pub fn mcp_config_path(root: &str) -> PathBuf {
    Path::new(root).join(".meowcode").join("mcp.json")
}

/// V8 `JSON.parse` 报错文案。
///
/// 只复刻能稳定复现的三类，其余给一个确定性的通用文案；`readMcpConfig` 把它拼进
/// `<file>: invalid JSON (...)`。契约只逐字节比 servers 与告警条数 / 文件路径前缀，
/// V8 文案尾部是已知偏差（见 crate 文档）。
fn json_parse_error_message(raw: &str) -> String {
    let trimmed = raw.trim_matches(|ch: char| ch.is_whitespace());
    if trimmed.is_empty() {
        return "Unexpected end of JSON input".to_owned();
    }
    "Invalid JSON".to_owned()
}

/// `readMcpConfig`：读 user 根与 project 根的 `.meowcode/mcp.json`。
///
/// - 文件不存在（或读不了）→ 跳过；
/// - JSON 损坏 → 记一条告警后跳过，不影响另一个根；
/// - `mcpServers` 不是对象 → 跳过（数组按 `Object.entries` 的下标键处理，与 Node 一致）；
/// - 单个 server 配置不是对象（null / 标量）→ 跳过。
pub fn read_mcp_config(workspace: &str, home_dir: &str) -> McpConfigRead {
    let mut read = McpConfigRead::default();
    for file in [mcp_config_path(home_dir), mcp_config_path(workspace)] {
        let Ok(bytes) = std::fs::read(&file) else {
            continue;
        };
        // `fs.readFile(file, "utf8")` 对非法字节是替换而不是抛错
        let raw = String::from_utf8_lossy(&bytes);
        let parsed: Value = match serde_json::from_str(&raw) {
            Ok(value) => value,
            Err(_) => {
                read.errors.push(format!(
                    "{}: invalid JSON ({})",
                    file.display(),
                    json_parse_error_message(&raw)
                ));
                continue;
            }
        };
        let Some(servers) = parsed.get("mcpServers") else {
            continue;
        };
        if !is_truthy(servers) || !matches!(servers, Value::Object(_) | Value::Array(_)) {
            continue;
        }
        let entries: Vec<(String, &Value)> = match servers {
            Value::Object(map) => map
                .iter()
                .map(|(key, value)| (key.clone(), value))
                .collect(),
            Value::Array(items) => items
                .iter()
                .enumerate()
                .map(|(index, value)| (index.to_string(), value))
                .collect(),
            _ => continue,
        };
        for (name, config) in entries {
            if !is_truthy(config) || !(config.is_object() || config.is_array()) {
                continue;
            }
            let config = McpServerConfig::from_value(config.clone());
            match read.servers.iter_mut().find(|(key, _)| *key == name) {
                Some(slot) => slot.1 = config,
                None => read.servers.push((name, config)),
            }
        }
    }
    read
}

/// `jsonEqual`：键序不敏感的深度相等（restart 判断配置有没有变）。
///
/// 数字按 JS 的 `===` 比（`1` 与 `1.0` 相等、`-0` 与 `0` 相等）；数组按序；对象按键集合。
pub fn json_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(a), Value::Number(b)) => match (a.as_f64(), b.as_f64()) {
            (Some(a), Some(b)) => a == b,
            _ => a == b,
        },
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(item, other)| json_equal(item, other))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, value)| b.get(key).is_some_and(|other| json_equal(value, other)))
        }
        _ => left == right,
    }
}

/// `expansionFingerprint`：env / headers 里 `${VAR}` 展开后的 `key=value` 集合。
///
/// mcp.json 没变但令牌热更新（OAuth 刷新 / 手动换 / 清）时指纹会变 → restart 必须重连。
/// 返回值就是 `JSON.stringify([env, headers])` 的等价串，两边可直接逐字节比。
pub fn expansion_fingerprint(config: &McpServerConfig, env: EnvLookup<'_>) -> String {
    fn pairs(config: &McpServerConfig, field: &str, env: EnvLookup<'_>) -> Vec<Value> {
        let mut entries: Vec<String> = config
            .object_field(field)
            .map(|map| {
                map.iter()
                    .map(|(key, value)| {
                        let expanded = match value {
                            Value::String(text) => expand_env_templates(text, env),
                            other => js_to_string(other),
                        };
                        format!("{key}={expanded}")
                    })
                    .collect()
            })
            .unwrap_or_default();
        entries.sort_by(|left, right| cmp_utf16(left, right));
        entries.into_iter().map(Value::String).collect()
    }
    let fingerprint = Value::Array(vec![
        Value::Array(pairs(config, "env", env)),
        Value::Array(pairs(config, "headers", env)),
    ]);
    serde_json::to_string(&fingerprint).unwrap_or_else(|_| "[]".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    type TestEnv = Box<dyn Fn(&str) -> Option<String>>;

    fn env_of(pairs: &[(&str, &str)]) -> TestEnv {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        Box::new(move |name: &str| {
            owned
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        })
    }

    #[test]
    fn placeholders_expand_and_missing_ones_become_empty() {
        let env = env_of(&[("TOKEN", "t")]);
        assert_eq!(expand_env_templates("a-${TOKEN}-b", &env), "a-t-b");
        assert_eq!(expand_env_templates("x-${MISSING}-y", &env), "x--y");
        // 非法的名字形态整体不替换
        assert_eq!(expand_env_templates("${1A}", &env), "${1A}");
        assert_eq!(expand_env_templates("${A-B}", &env), "${A-B}");
        assert_eq!(expand_env_templates("${}", &env), "${}");
        assert_eq!(expand_env_templates("$TOKEN", &env), "$TOKEN");
        // 嵌套：内层不是合法名字，外层照样展开
        assert_eq!(expand_env_templates("${${TOKEN}}", &env), "${t}");
        // 相邻占位
        assert_eq!(expand_env_templates("${TOKEN}${TOKEN}", &env), "tt");
        // 变量名允许下划线开头
        assert_eq!(expand_env_templates("${_X}", &env), "");
    }

    #[test]
    fn unresolved_vars_dedupe_in_first_seen_order() {
        let env = env_of(&[("A", "1")]);
        let config = McpServerConfig::from_value(json!({
            "command": "${MISSING1}",
            "args": ["-y", "pkg@${MISSING2}", "${A}"],
            "url": "https://x/${MISSING1}/${A}",
            "headers": { "Authorization": "Bearer ${MISSING3}" },
            "env": { "K": "${MISSING2}", "E": "${EMPTY}" }
        }));
        assert_eq!(
            unresolved_env_vars(&config, &env),
            vec!["MISSING1", "MISSING2", "MISSING3", "EMPTY"]
        );
        // 空串环境变量也算缺
        let env = env_of(&[("A", "")]);
        let config = McpServerConfig::from_value(json!({ "headers": { "X": "${A}" } }));
        assert_eq!(unresolved_env_vars(&config, &env), vec!["A"]);
    }

    #[test]
    fn fingerprint_sorts_and_expands() {
        let env = env_of(&[("TOKEN", "t")]);
        let config = McpServerConfig::from_value(json!({
            "env": { "B": "2", "A": "${TOKEN}" },
            "headers": { "Z": "z" }
        }));
        assert_eq!(
            expansion_fingerprint(&config, &env),
            r#"[["A=t","B=2"],["Z=z"]]"#
        );
    }

    #[test]
    fn json_equal_ignores_key_order_but_not_array_order() {
        assert!(json_equal(&json!({"a":1,"b":2}), &json!({"b":2,"a":1})));
        assert!(!json_equal(&json!([1, 2]), &json!([2, 1])));
        assert!(json_equal(&json!(1), &json!(1.0)));
        assert!(!json_equal(&json!({"a":1}), &json!({"a":1,"b":2})));
        assert!(json_equal(&json!(null), &json!(null)));
    }

    #[test]
    fn config_accessors_follow_the_node_guards() {
        let config = McpServerConfig::from_value(json!({
            "command": 5,
            "url": "http://x",
            "trust": false,
            "timeoutMs": 1500,
            "enabled": false
        }));
        assert_eq!(config.command(), None);
        assert_eq!(config.url(), Some("http://x"));
        assert!(config.trust_is_false());
        assert_eq!(config.timeout_ms(), Some(1500));
        assert!(config.enabled_is_false());
    }
}
