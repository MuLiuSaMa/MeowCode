//! provider 的契约测试：同一段 SSE 分块，Rust 与 Node 必须产出同一个结果；
//! 出站用例还要产出同一个请求体。
//!
//! - 用例表：`meowcode-rs/fixtures/providers/cases.json`；
//! - 录制：`node scripts/rust-provider-contract.mjs record` 写到 `node/`。
//!
//! 比的是**序列化后的字符串**，不是 JSON 值相等：键序是契约的一部分（Node 的对象字面量
//! 顺序决定 `JSON.stringify` 的输出，而它会进模型请求、影响缓存前缀）。出站请求体尤其如此——
//! `cache_control` / `prompt_cache_key` 的位置变一个字节，缓存前缀就变了。

use std::path::{Path, PathBuf};

use base64::Engine;
use meow_providers::ReplayError;
use serde::Deserialize;
use serde_json::{Value, json};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/providers");

#[derive(Deserialize)]
struct CaseTable {
    /// 出站用例的 provider 基线；用例里的 `provider` 覆盖它（同 Node 的对象展开）。
    provider: Value,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    name: String,
    /// 缺省是 `openai-chat-completions`（用例表顶层的默认值）。
    #[serde(default)]
    protocol: Option<String>,
    /// 只有 `openai-responses` 用：给了才算增量链，才会回传 `responseId`。
    #[serde(default)]
    incremental: Option<Value>,
    /// 缓存计划用例：只比 `resolveCachePlan`，不发请求。
    #[serde(default)]
    plan: Option<bool>,
    /// 工具目录用例：按计划打 `cache_control`，不发请求。
    #[serde(default)]
    tools_outbound: Option<bool>,
    #[serde(default)]
    plan_provider: Option<Value>,
    #[serde(default)]
    anchor: Option<usize>,
    /// 该 provider 是否已降级到 2 断点档（Node 侧的模块级降级记忆）。
    #[serde(default)]
    gateway_minimal: Option<bool>,
    /// 出站用例：额外比对 Node 实际发出的请求体。
    #[serde(default)]
    outbound: Option<bool>,
    /// 首次请求用这个状态码拒掉：Node 会把增量链降级成全量重发一次（记两具请求体）。
    #[serde(default)]
    fail_first_with: Option<u16>,
    /// Anthropic 工具目录断点锚点（`options.toolCacheAnchor`）。
    #[serde(default)]
    tool_cache_anchor: Option<usize>,
    /// `cacheMode`：`prefix-reuse` 时尾断点前移一条。
    #[serde(default)]
    cache_mode: Option<String>,
    /// 服务端 context editing（`options.contextEditing`）。
    #[serde(default)]
    context_editing: Option<Value>,
    #[serde(default)]
    provider: Option<Value>,
    #[serde(default)]
    messages: Option<Vec<Value>>,
    #[serde(default)]
    tools: Option<Vec<Value>>,
    #[serde(default)]
    tool_choice: Option<String>,
    chunks: Vec<String>,
}

#[derive(Deserialize)]
struct Recording {
    #[serde(default)]
    outcome: Option<Value>,
    #[serde(default)]
    request: Option<Value>,
    /// 增量链被拒时 Node 发出的**第一具**请求体（带 `previous_response_id`）。
    #[serde(default, rename = "firstRequest")]
    first_request: Option<Value>,
    /// 降级阶梯的每一级请求体（full → minimal → off）。
    #[serde(default)]
    requests: Option<Vec<Value>>,
    /// 每一具尝试的 URL 与请求头（`x-request-id` 已归一化）。
    #[serde(default)]
    urls: Option<Vec<String>>,
    #[serde(default, rename = "headersList")]
    headers_list: Option<Vec<Value>>,
    #[serde(default)]
    plan: Option<Value>,
    #[serde(default)]
    tools: Option<Value>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

fn fixtures_dir() -> PathBuf {
    Path::new(FIXTURES).to_path_buf()
}

fn load_table() -> CaseTable {
    let text = std::fs::read_to_string(fixtures_dir().join("cases.json")).expect(
        "meowcode-rs/fixtures/providers/cases.json is missing: run `node scripts/rust-provider-contract.mjs write`",
    );
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn load_recording(name: &str) -> Recording {
    let path = fixtures_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-provider-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("recording must parse")
}

/// `{ ...base, ...override }`：同名键覆盖值、保留原位置，新键追加。
fn merge_objects(base: &Value, overlay: Option<&Value>) -> Value {
    let mut out = base.as_object().cloned().unwrap_or_default();
    if let Some(overlay) = overlay.and_then(Value::as_object) {
        for (key, value) in overlay {
            out.insert(key.clone(), value.clone());
        }
    }
    Value::Object(out)
}

/// 用例的 provider：顶层 `protocol` 先落进 provider（Node 的 `streamChatCompletion` 读的是
/// `provider.protocol`），再用用例自己的 `provider` 覆盖。
fn case_provider(table: &CaseTable, case: &Case) -> Value {
    let mut overlay = serde_json::Map::new();
    if let Some(protocol) = &case.protocol {
        overlay.insert("protocol".to_owned(), Value::String(protocol.clone()));
    }
    if let Some(object) = case.provider.as_ref().and_then(Value::as_object) {
        for (key, value) in object {
            overlay.insert(key.clone(), value.clone());
        }
    }
    merge_objects(&table.provider, Some(&Value::Object(overlay)))
}

/// 按协议分派到对应的 replay。
fn replay_for(
    protocol: &str,
    chunks: &[Vec<u8>],
    incremental: bool,
) -> Result<meow_protocol::StreamOutcome, ReplayError> {
    match protocol {
        "anthropic-messages" => meow_providers::anthropic_messages::replay(chunks),
        "openai-responses" => meow_providers::responses::replay(chunks, incremental),
        _ => meow_providers::chat_completions::replay(chunks),
    }
}

/// 把 Rust 的结果归一成录制文件那种形状，序列化后按字符串比（键序敏感）。
fn normalize(result: Result<meow_protocol::StreamOutcome, ReplayError>) -> Value {
    match result {
        Ok(outcome) => json!({ "outcome": outcome }),
        Err(ReplayError::Provider(message)) => json!({ "error": "provider", "message": message }),
        Err(ReplayError::Incomplete) => json!({ "error": "incomplete" }),
    }
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap()
}

#[test]
fn replay_matches_the_node_streamer() {
    let table = load_table();
    assert!(table.cases.len() >= 15, "the case table looks truncated");
    let mut failures = Vec::new();
    for case in &table.cases {
        let expected = load_recording(&case.name);

        // 工具目录用例：锚点位置同样影响缓存前缀
        if case.tools_outbound == Some(true) {
            let Some(expected_tools) = &expected.tools else {
                failures.push(format!("{}: recording has no `tools`", case.name));
                continue;
            };
            let plan_provider = case.plan_provider.clone().unwrap_or(Value::Null);
            let plan = meow_providers::cache_plan::resolve_cache_plan(
                &plan_provider,
                case.gateway_minimal == Some(true),
            );
            let tool_defs = case.tools.clone().unwrap_or_default();
            let built =
                meow_providers::anthropic_tools::anthropic_tools(&tool_defs, &plan, case.anchor);
            let actual_tools = pretty(&Value::Array(built));
            let expected_tools = pretty(expected_tools);
            if actual_tools.trim_end() != expected_tools.trim_end() {
                failures.push(format!(
                    "{} tools differ:\n  Node: {}\n  Rust: {}",
                    case.name,
                    expected_tools.trim_end(),
                    actual_tools.trim_end()
                ));
            }
            continue;
        }

        // 缓存计划用例：断点位置直接决定缓存前缀，单独比
        if case.plan == Some(true) {
            let Some(expected_plan) = &expected.plan else {
                failures.push(format!("{}: recording has no `plan`", case.name));
                continue;
            };
            let provider = case_provider(&table, case);
            let plan = meow_providers::cache_plan::resolve_cache_plan(
                &provider,
                case.gateway_minimal == Some(true),
            );
            let actual_plan = pretty(&plan.to_json());
            let expected_plan = pretty(expected_plan);
            if actual_plan.trim_end() != expected_plan.trim_end() {
                failures.push(format!(
                    "{} plan differs:\n  Node: {}\n  Rust: {}",
                    case.name,
                    expected_plan.trim_end(),
                    actual_plan.trim_end()
                ));
            }
            continue;
        }

        let chunks: Vec<Vec<u8>> = case
            .chunks
            .iter()
            .map(|base64| {
                base64::engine::general_purpose::STANDARD
                    .decode(base64)
                    .unwrap_or_else(|error| panic!("{}: bad base64 chunk: {error}", case.name))
            })
            .collect();
        let protocol = case
            .protocol
            .as_deref()
            .unwrap_or("openai-chat-completions");
        // `incrementalActive`：顶层 `incremental`（入站用例）或 `provider.incremental`（出站
        // 用例走真实调用路径）任一给了对象就算开
        let incremental = case.incremental.is_some()
            || case
                .provider
                .as_ref()
                .and_then(|provider| provider.get("incremental"))
                .is_some_and(Value::is_object);
        let actual = pretty(&normalize(replay_for(protocol, &chunks, incremental)));

        // 入站：结果（或错误）必须与 Node 一致
        let expected_outcome = match (&expected.outcome, &expected.error) {
            (Some(outcome), _) => pretty(&json!({ "outcome": outcome })),
            (None, Some(kind)) if kind == "incomplete" => pretty(&json!({ "error": "incomplete" })),
            (None, Some(kind)) => pretty(&json!({
                "error": kind,
                "message": expected.message.clone().unwrap_or_default(),
            })),
            (None, None) => String::from("<empty recording>"),
        };
        if actual.trim_end() != expected_outcome.trim_end() {
            failures.push(format!(
                "{} inbound differs:\n  Node: {}\n  Rust: {}",
                case.name,
                expected_outcome.trim_end(),
                actual.trim_end()
            ));
            continue;
        }

        // 出站：Node 实际发出的请求体必须与 Rust 构建的逐字节一致
        if case.outbound == Some(true) {
            let Some(expected_request) = &expected.request else {
                failures.push(format!("{}: recording has no `request`", case.name));
                continue;
            };
            let provider = case_provider(&table, case);
            let messages = case.messages.clone().unwrap_or_default();
            let tools = case.tools.clone().unwrap_or_default();
            let protocol = case
                .protocol
                .as_deref()
                .unwrap_or("openai-chat-completions");

            // URL 与请求头：所有尝试共用（x-request-id 每次不同，录制时已归一化）
            let net_protocol = meow_providers::net::Protocol::parse(Some(protocol));
            let base_url = provider
                .get("baseUrl")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let url = meow_providers::model_request::completion_url(base_url, net_protocol);
            let headers = meow_providers::net::with_attempt_headers(
                &meow_providers::model_request::protocol_headers(
                    &provider,
                    net_protocol,
                    meow_providers::model_request::prompt_cache_key_of(&provider),
                    case.context_editing.is_some(),
                ),
                "<request-id>",
            );
            let mut actual_headers = serde_json::Map::new();
            for (key, value) in &headers {
                actual_headers.insert(key.clone(), Value::String(value.clone()));
            }
            let actual_headers = pretty(&Value::Object(actual_headers));
            let expected_url = expected
                .urls
                .as_ref()
                .and_then(|urls| urls.first())
                .cloned()
                .unwrap_or_default();
            let expected_headers = expected
                .headers_list
                .as_ref()
                .and_then(|list| list.first())
                .map(pretty)
                .unwrap_or_else(|| "<no headers recorded>".to_owned());
            if url != expected_url {
                failures.push(format!(
                    "{} url differs:\n  Node: {expected_url}\n  Rust: {url}",
                    case.name
                ));
            }
            if actual_headers.trim_end() != expected_headers.trim_end() {
                failures.push(format!(
                    "{} headers differ:\n  Node: {}\n  Rust: {}",
                    case.name,
                    expected_headers.trim_end(),
                    actual_headers.trim_end()
                ));
            }

            // 一次性请求（标题 / 记忆 / 工具纪要）永远读不回：provider.ts 直接关掉全部写入
            let one_shot = case.cache_mode.as_deref() != Some("prefix-reuse")
                && meow_providers::cache_plan::is_one_shot_request(&messages, &tools);
            let plan_for = |gateway_minimal: bool| {
                let plan =
                    meow_providers::cache_plan::resolve_cache_plan(&provider, gateway_minimal);
                if one_shot {
                    meow_providers::cache_plan::without_cache_writes(&plan)
                } else {
                    plan
                }
            };

            if protocol == "anthropic-messages" {
                let plan = plan_for(case.gateway_minimal == Some(true));
                let initial = meow_providers::anthropic_outbound::DegradeState::initial(
                    &provider,
                    &url,
                    case.context_editing.is_some(),
                );
                // 网关被拒过：起步就是降级档（Node 侧是模块级的降级记忆）
                let initial = if case.gateway_minimal == Some(true) {
                    meow_providers::anthropic_outbound::DegradeState {
                        cache_level: meow_providers::anthropic_outbound::CacheLevel::Minimal,
                        ..initial
                    }
                } else {
                    initial
                };
                let build = |state: meow_providers::anthropic_outbound::DegradeState| {
                    pretty(&meow_providers::anthropic_outbound::build_request(
                        &meow_providers::anthropic_outbound::Request {
                            provider: &provider,
                            url: &url,
                            messages: &messages,
                            tools: &tools,
                            tool_choice: case.tool_choice.as_deref(),
                            tool_cache_anchor: case.tool_cache_anchor,
                            prefix_reuse: case.cache_mode.as_deref() == Some("prefix-reuse"),
                            context_editing: case.context_editing.as_ref(),
                            plan: &plan,
                            state,
                        },
                    ))
                };

                // 降级阶梯：full → minimal → off，每级一具请求体。
                // 「哪段失败文本触发哪一级」属于发送循环，等网络层落地时再单独验。
                let levels: Vec<meow_providers::anthropic_outbound::DegradeState> = vec![
                    initial,
                    meow_providers::anthropic_outbound::DegradeState {
                        cache_level: meow_providers::anthropic_outbound::CacheLevel::Minimal,
                        ..initial
                    },
                    meow_providers::anthropic_outbound::DegradeState {
                        cache_level: meow_providers::anthropic_outbound::CacheLevel::Off,
                        ..initial
                    },
                ];
                let recorded = expected
                    .requests
                    .clone()
                    .unwrap_or_else(|| vec![expected_request.clone()]);
                for (index, expected_body) in recorded.iter().enumerate() {
                    let Some(state) = levels.get(index) else {
                        failures.push(format!(
                            "{}: Node sent {} bodies, the ladder only covers {}",
                            case.name,
                            recorded.len(),
                            levels.len()
                        ));
                        break;
                    };
                    let actual_body = build(*state);
                    let expected_body = pretty(expected_body);
                    if actual_body.trim_end() != expected_body.trim_end() {
                        failures.push(format!(
                            "{} outbound differs at level {index}:\n  Node: {}\n  Rust: {}",
                            case.name,
                            expected_body.trim_end(),
                            actual_body.trim_end()
                        ));
                    }
                }
                continue;
            }

            let actual_request = if protocol == "openai-responses" {
                // retention 来自缓存计划（Node 侧是 `cachePlan.retention`）
                let plan = plan_for(case.gateway_minimal == Some(true));
                let build = |force_full: bool| {
                    pretty(&meow_providers::responses::build_body_with(
                        &provider,
                        &messages,
                        &tools,
                        case.tool_choice.as_deref(),
                        plan.retention,
                        force_full,
                    ))
                };
                // 链被拒：Node 发两具请求体，先增量后全量
                if case.fail_first_with.is_some() {
                    let Some(expected_first) = &expected.first_request else {
                        failures.push(format!("{}: recording has no `firstRequest`", case.name));
                        continue;
                    };
                    let actual_first = build(false);
                    let expected_first = pretty(expected_first);
                    if actual_first.trim_end() != expected_first.trim_end() {
                        failures.push(format!(
                            "{} first outbound differs:\n  Node: {}\n  Rust: {}",
                            case.name,
                            expected_first.trim_end(),
                            actual_first.trim_end()
                        ));
                    }
                    build(true)
                } else {
                    build(false)
                }
            } else {
                // Node 的降级集合初始为空 → 三个开关全开
                pretty(&meow_providers::chat_completions::build_body(
                    &provider,
                    &messages,
                    &tools,
                    case.tool_choice.as_deref(),
                    true,
                    true,
                    true,
                ))
            };
            let expected_request = pretty(expected_request);
            if actual_request.trim_end() != expected_request.trim_end() {
                failures.push(format!(
                    "{} outbound differs:\n  Node: {}\n  Rust: {}",
                    case.name,
                    expected_request.trim_end(),
                    actual_request.trim_end()
                ));
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases differ:\n{}",
        failures.len(),
        table.cases.len(),
        failures.join("\n\n")
    );
}
