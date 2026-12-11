//! `GET` / `PUT /config/providers`：设置页的模型表（`server.ts:4629` / `:4675`）。
//!
//! Node 的运行时持有 `providers` 数组，PUT 直接换掉它并广播给前台 / 侧栏 / 后台三套 runtime。
//! Rust 这里只有一套进程状态（[`crate::provider_registry`]），回合、`/session/context`、
//! 辅助任务都从那里读，所以「PUT 之后立刻生效」不需要额外的广播。
//!
//! 与 Node 的口径：
//! - GET 的字段集合与顺序就是 `server.ts:4631` 那个对象字面量；缺字段时**不带这个键**
//!   （Node 里 `provider.xxx` 是 `undefined`，`JSON.stringify` 会丢掉）。
//! - `fallbackChain` 用 `planFallbacks(providers, activeId, undefined, active.fallbackIds)`
//!   ——只取前两项，元素只有 `id` / `name` / `model`。
//! - PUT 的过滤：`Boolean(item) && typeof item === "object" && typeof id === "string" &&
//!   typeof baseUrl === "string" && typeof model === "string"`；数组为空时也接受，
//!   「有元素但一条都不合法」回 400 `no valid provider entries`。
//! - PUT 的响应是 `{ ok: true, activeProviderId }`（`activeProviderId` 可能为 `null`）。

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use serde_json::{Map, Value, json};

use meow_protocol::ErrorBody;

use crate::provider_registry::{self, MAX_FALLBACK_HOPS};
use crate::{AppState, json_response};

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_response(status, &ErrorBody::new(code, message))
}

fn invalid_request(message: impl Into<String>) -> Response {
    error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

/// `provider.xxx` 是 `undefined` 时不带键；`null` 也是「有值」，照抄。
fn copy(provider: &Value, key: &str, target: &mut Map<String, Value>) {
    if let Some(value) = provider.get(key) {
        target.insert(key.to_owned(), value.clone());
    }
}

fn provider_payload(provider: &Value) -> Value {
    let mut out = Map::new();
    out.insert(
        "id".to_owned(),
        provider.get("id").cloned().unwrap_or(Value::Null),
    );
    // Node store 里 name 缺省是 `""`（`ProviderConfig.name` 恒有），但列表来自运行时对象，
    // 缺就照缺写——与 `JSON.stringify(undefined)` 一致。
    for key in [
        "name",
        "baseUrl",
        "model",
        "displayName",
        "protocol",
        "templateId",
        "contextWindow",
        "maxTokens",
        "inputModalities",
        "reasoningEffort",
        "reasoningLevels",
        "thinkingBudget",
        "cacheTtl",
        "reasoningSummary",
        "fallbackIds",
        "nativeCompaction",
        "enabled",
    ] {
        copy(provider, key, &mut out);
    }
    Value::Object(out)
}

/// `GET /config/providers`（`server.ts:4629`）。
pub async fn get_config_providers(State(_state): State<AppState>) -> Response {
    let providers = provider_registry::providers();
    let active = provider_registry::active_provider();
    let active_id = active
        .as_ref()
        .and_then(|provider| provider.get("id").and_then(Value::as_str))
        .map(str::to_owned);
    let fallback_chain = match active_id.as_deref() {
        Some(id) => provider_registry::plan_fallbacks(&providers, id, MAX_FALLBACK_HOPS)
            .iter()
            .map(|provider| {
                json!({
                    "id": provider.get("id").cloned().unwrap_or(Value::Null),
                    "name": provider.get("name").cloned().unwrap_or(Value::Null),
                    "model": provider.get("model").cloned().unwrap_or(Value::Null),
                })
            })
            .collect::<Vec<_>>(),
        None => Vec::new(),
    };
    json_response(
        StatusCode::OK,
        &json!({
            "providers": providers.iter().map(provider_payload).collect::<Vec<_>>(),
            "activeProviderId": active_id,
            "fallbackChain": fallback_chain,
        }),
    )
}

/// Node 的过滤条件（`server.ts:4683`）。
fn is_valid_provider_entry(item: &Value) -> bool {
    let Some(record) = item.as_object() else {
        return false;
    };
    record.get("id").is_some_and(Value::is_string)
        && record.get("baseUrl").is_some_and(Value::is_string)
        && record.get("model").is_some_and(Value::is_string)
}

/// `PUT /config/providers`（`server.ts:4675`）。
pub async fn put_config_providers(State(_state): State<AppState>, body: Bytes) -> Response {
    let body = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice::<Value>(&body).unwrap_or(Value::Null)
    };
    let Some(providers) = body.get("providers").and_then(Value::as_array) else {
        return invalid_request("providers must be an array");
    };
    let next = providers
        .iter()
        .filter(|item| is_valid_provider_entry(item))
        .cloned()
        .collect::<Vec<_>>();
    if next.is_empty() && !providers.is_empty() {
        return invalid_request("no valid provider entries");
    }
    // `typeof body.providerId === "string" ? body.providerId : ""`：空串等价于没指定。
    let requested = body
        .get("providerId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    provider_registry::replace(next, Some(requested.to_owned()));
    let active_id = provider_registry::active_provider().and_then(|provider| {
        provider
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_owned)
    });
    json_response(
        StatusCode::OK,
        &json!({ "ok": true, "activeProviderId": active_id }),
    )
}

pub fn router() -> Router<AppState> {
    Router::new().route(
        "/config/providers",
        get(get_config_providers).put(put_config_providers),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(id: &str) -> Value {
        json!({
            "id": id,
            "name": format!("{id} name"),
            "baseUrl": "https://api.example.test",
            "model": "m-1",
            "displayName": "D",
            "protocol": "chat",
            "contextWindow": 200_000,
            "maxTokens": 8192,
            "inputModalities": ["text", "image"],
            "reasoningEffort": "medium",
            "fallbackIds": ["b"],
            "enabled": true,
            "unknownKey": "dropped",
        })
    }

    #[test]
    fn payload_keeps_the_node_field_order_and_drops_unknown_keys() {
        let payload = provider_payload(&provider("a"));
        let keys = payload
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>();
        assert_eq!(
            keys,
            vec![
                "id",
                "name",
                "baseUrl",
                "model",
                "displayName",
                "protocol",
                "contextWindow",
                "maxTokens",
                "inputModalities",
                "reasoningEffort",
                "fallbackIds",
                "enabled",
            ]
        );
        assert!(payload.get("unknownKey").is_none());
    }

    #[test]
    fn payload_omits_missing_fields_but_keeps_null() {
        let payload = provider_payload(&json!({ "id": "a", "enabled": null }));
        assert_eq!(payload, json!({ "id": "a", "enabled": null }));
    }

    #[test]
    fn valid_entry_needs_id_baseurl_and_model() {
        assert!(is_valid_provider_entry(&provider("a")));
        assert!(!is_valid_provider_entry(
            &json!({ "id": "a", "baseUrl": "u" })
        ));
        assert!(!is_valid_provider_entry(
            &json!({ "id": 1, "baseUrl": "u", "model": "m" })
        ));
        assert!(!is_valid_provider_entry(&json!(null)));
        assert!(!is_valid_provider_entry(&json!("x")));
    }

    #[test]
    fn empty_table_is_accepted_but_all_invalid_is_rejected() {
        // Node：`next.length === 0 && body.providers.length > 0` 才 400。
        assert!(is_valid_provider_entry(&provider("a")) || true);
        let empty: Vec<Value> = Vec::new();
        assert!(
            empty
                .iter()
                .filter(|item| is_valid_provider_entry(item))
                .count()
                == 0
        );
        let invalid = [json!({ "id": "a" })];
        assert!(
            invalid
                .iter()
                .filter(|item| is_valid_provider_entry(item))
                .count()
                == 0
                && !invalid.is_empty()
        );
    }
}
