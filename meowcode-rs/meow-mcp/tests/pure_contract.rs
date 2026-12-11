//! 纯函数档的逐字节契约。
//!
//! 录制：`node scripts/rust-mcp-contract.mjs record`
//! → `meowcode-rs/fixtures/mcp/pure/<name>.json`（`JSON.stringify` 原样，无结尾换行）。
//!
//! 比对口径：把每个用例按**录制时的键序**重建后整段序列化，与 fixture 文件逐字节比。
//! 唯一的例外是 `config-read`：`readMcpConfig` 的告警尾部带 V8 的 `JSON.parse` 文案，
//! 那边只比 `servers` + 归一化后的 `errorsPortable`，并单独断言原始告警的前缀。

use meow_mcp::{
    McpServerConfig, ProbeSpec, clip_mcp_text, expand_env_templates, is_unauthorized_probe,
    mcp_content_to_result, read_mcp_config, sanitize_mcp_schema, to_tool_definition,
    unresolved_env_vars,
};
use serde_json::{Map, Value};

fn fixture(name: &str) -> String {
    match name {
        "env-expand" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/pure/env-expand.json"
        )),
        "env-unresolved" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/pure/env-unresolved.json"
        )),
        "config-read" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/pure/config-read.json"
        )),
        "text-clip" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/pure/text-clip.json"
        )),
        "schema-sanitize" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/pure/schema-sanitize.json"
        )),
        "tool-definition" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/pure/tool-definition.json"
        )),
        "content-result" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/pure/content-result.json"
        )),
        "unauthorized" => include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../fixtures/mcp/pure/unauthorized.json"
        )),
        other => panic!("unknown pure fixture: {other}"),
    }
    .to_owned()
}

fn cases(name: &str) -> Vec<Value> {
    serde_json::from_str(&fixture(name)).expect("fixture 是 JSON 数组")
}

/// 原地替换一个字段（保留原来的键序）。
fn with_field(case: &Value, key: &str, value: Value) -> Value {
    let mut map = case.as_object().expect("用例是对象").clone();
    map.insert(key.to_owned(), value);
    Value::Object(map)
}

type TestEnv = Box<dyn Fn(&str) -> Option<String>>;

fn env_of(case: &Value) -> TestEnv {
    let map: Map<String, Value> = case
        .get("env")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    Box::new(move |name: &str| map.get(name).and_then(Value::as_str).map(str::to_owned))
}

fn assert_bytes(name: &str, actual: &Value) {
    let expected = fixture(name);
    let actual = serde_json::to_string(actual).expect("可序列化");
    if actual != expected {
        panic!(
            "pure/{name}.json drifted from the Node recording; port the change and re-record with \
             `node scripts/rust-mcp-contract.mjs record`\n{}",
            describe_first_difference(&expected, &actual)
        );
    }
}

fn describe_first_difference(expected: &str, actual: &str) -> String {
    let expected_bytes = expected.as_bytes();
    let actual_bytes = actual.as_bytes();
    let common = expected_bytes
        .iter()
        .zip(actual_bytes)
        .take_while(|(left, right)| left == right)
        .count();
    let window = |text: &str, offset: usize| {
        let bytes = text.as_bytes();
        let mut start = offset.saturating_sub(80);
        while start > 0 && (bytes[start] & 0xc0) == 0x80 {
            start -= 1;
        }
        let mut end = (offset + 80).min(bytes.len());
        while end < bytes.len() && (bytes[end] & 0xc0) == 0x80 {
            end += 1;
        }
        text[start..end].to_owned()
    };
    format!(
        "first difference at byte {common}\n  expected: …{}…\n  actual:   …{}…",
        window(expected, common),
        window(actual, common)
    )
}

#[test]
fn env_template_expansion_matches_node() {
    let rebuilt: Vec<Value> = cases("env-expand")
        .iter()
        .map(|case| {
            let env = env_of(case);
            let input = case["input"].as_str().expect("input 是字符串");
            with_field(
                case,
                "output",
                Value::String(expand_env_templates(input, &env)),
            )
        })
        .collect();
    assert_bytes("env-expand", &Value::Array(rebuilt));
}

#[test]
fn unresolved_env_vars_match_node() {
    let rebuilt: Vec<Value> = cases("env-unresolved")
        .iter()
        .map(|case| {
            let env = env_of(case);
            let config = McpServerConfig::from_value(case["config"].clone());
            let missing = unresolved_env_vars(&config, &env);
            with_field(
                case,
                "output",
                Value::Array(missing.into_iter().map(Value::String).collect()),
            )
        })
        .collect();
    assert_bytes("env-unresolved", &Value::Array(rebuilt));
}

#[test]
fn text_clipping_matches_node() {
    let rebuilt: Vec<Value> = cases("text-clip")
        .iter()
        .map(|case| {
            let text = case["text"].as_str().expect("text 是字符串");
            let max = case["max"].as_u64().expect("max 是数字") as usize;
            with_field(case, "output", Value::String(clip_mcp_text(text, max)))
        })
        .collect();
    assert_bytes("text-clip", &Value::Array(rebuilt));
}

#[test]
fn schema_sanitizing_matches_node() {
    let rebuilt: Vec<Value> = cases("schema-sanitize")
        .iter()
        .map(|case| {
            let depth = case["depth"].as_u64().expect("depth 是数字") as usize;
            with_field(case, "output", sanitize_mcp_schema(&case["node"], depth))
        })
        .collect();
    assert_bytes("schema-sanitize", &Value::Array(rebuilt));
}

#[test]
fn tool_definitions_match_node() {
    let rebuilt: Vec<Value> = cases("tool-definition")
        .iter()
        .map(|case| {
            let name = case["name"].as_str().expect("name 是字符串");
            let description = case["description"].as_str().expect("description 是字符串");
            let schema = case.get("schema").filter(|value| !value.is_null());
            with_field(
                case,
                "output",
                to_tool_definition(name, description, schema),
            )
        })
        .collect();
    assert_bytes("tool-definition", &Value::Array(rebuilt));
}

#[test]
fn content_blocks_match_node() {
    let rebuilt: Vec<Value> = cases("content-result")
        .iter()
        .map(|case| {
            with_field(
                case,
                "output",
                mcp_content_to_result(&case["result"]).to_value(),
            )
        })
        .collect();
    assert_bytes("content-result", &Value::Array(rebuilt));
}

#[test]
fn unauthorized_detection_matches_node() {
    let rebuilt: Vec<Value> = cases("unauthorized")
        .iter()
        .map(|case| {
            let probe = ProbeSpec::from_json(&case["probe"]);
            with_field(case, "result", Value::Bool(is_unauthorized_probe(&probe)))
        })
        .collect();
    assert_bytes("unauthorized", &Value::Array(rebuilt));
}

#[test]
fn config_reading_matches_node() {
    for case in cases("config-read") {
        let name = case["name"].as_str().expect("name 是字符串");
        let root =
            std::env::temp_dir().join(format!("meow-mcp-cfg-{name}-{}", uuid::Uuid::new_v4()));
        let home = root.join("home");
        let workspace = root.join("workspace");
        for (base, files) in [
            (&home, case["home"].as_object().expect("home 是对象")),
            (
                &workspace,
                case["workspace"].as_object().expect("workspace 是对象"),
            ),
        ] {
            for (relative, content) in files {
                let file = base.join(relative);
                std::fs::create_dir_all(file.parent().expect("有父目录")).expect("建目录");
                std::fs::write(&file, content.as_str().unwrap_or_default()).expect("写文件");
            }
        }

        let read = read_mcp_config(
            workspace.to_str().expect("路径可转字符串"),
            home.to_str().expect("路径可转字符串"),
        );
        let actual = read.to_value();
        let root_text = root.to_str().expect("路径可转字符串");

        // servers：逐字节（键序 + 覆盖后保留原位置）
        let servers = serde_json::to_string(&actual["servers"]).expect("可序列化");
        let expected_servers = serde_json::to_string(&case["servers"]).expect("可序列化");
        assert_eq!(servers, expected_servers, "case {name}: servers 漂移");

        // 告警条数一致；原始文案只保证前缀（V8 文案未复刻）
        let errors = actual["errors"].as_array().expect("errors 是数组");
        let recorded = case["errors"].as_array().expect("errors 是数组");
        assert_eq!(errors.len(), recorded.len(), "case {name}: 告警条数不一致");
        for (actual_error, recorded_error) in errors.iter().zip(recorded) {
            let actual_text = actual_error.as_str().expect("告警是字符串");
            let recorded_text = recorded_error.as_str().expect("告警是字符串");
            let prefix = recorded_text
                .split_once(": invalid JSON (")
                .map(|(head, _)| format!("{head}: invalid JSON ("))
                .expect("录制告警含固定前缀");
            let actual_normalized = actual_text.replace(root_text, "<root>");
            assert!(
                actual_normalized.starts_with(&prefix),
                "case {name}: 告警前缀不一致\n  expected: {prefix}\n  actual:   {actual_normalized}"
            );
        }

        // 归一化后的告警：逐字节
        let portable: Vec<Value> = errors
            .iter()
            .map(|error| {
                let text = error
                    .as_str()
                    .expect("告警是字符串")
                    .replace(root_text, "<root>");
                let head = text
                    .split_once(": invalid JSON (")
                    .map(|(head, _)| head.to_owned())
                    .expect("含固定前缀");
                Value::String(format!("{head}: invalid JSON (<json-error>)"))
            })
            .collect();
        assert_eq!(
            serde_json::to_string(&Value::Array(portable)).expect("可序列化"),
            serde_json::to_string(&case["errorsPortable"]).expect("可序列化"),
            "case {name}: 归一化告警漂移"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
