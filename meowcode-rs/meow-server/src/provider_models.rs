//! `POST /provider/models` 的参数归一与远端模型列表拉取。
//!
//! 逐行对照 `src/agent/models-list.ts`：
//! - [`candidates`] ↔ `modelsCandidates`（`models-list.ts:5-31`）：同一组候选路径、同样的去重顺序。
//! - [`extract_model_ids`] ↔ `extractModelIds`（`models-list.ts:34-59`）。
//! - [`resolve`] ↔ `resolveProviderModelsOptions`（`models-list.ts:66-104`）：请求体显式值优先，
//!   缺省回退到已保存服务商；`apiKey` 用「trim 后非空」判定，但输出保留原文。
//! - [`list_models`] ↔ `listProviderModels`（`models-list.ts:106-166`）。
//!
//! 与 Node 的已知偏差（都无契约向量可比）：
//! - Node 用 `applyProxy` 决定是否走代理；这里走 [`ReqwestTransport::new`] 直连（`None`）。
//! - `AbortSignal.timeout(15_000)` 的拒绝文案是 undici 的
//!   `The operation was aborted due to timeout`；这里返回自家超时文案。
//! - `response.json()` 的语法错误文案来自 V8，这里是 serde_json 的文案。
//! - `new URL(base).origin` 由手写的 `origin_of` 近似：scheme/authority 小写、默认端口保留，
//!   非法 base 与 Node 一样跳过根路径候选，但不抛错。

use meow_providers::net::{
    AuthFallback, AuthStyle, Headers, HttpRequest, ReqwestTransport, Transport, build_auth_headers,
    merge_extra_headers,
};
use serde_json::{Map, Value};
use tokio_stream::StreamExt;

/// 归一后的 `/models` 请求参数（↔ `resolveProviderModelsOptions` 的 `options`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub base_url: String,
    pub protocol: Option<String>,
    pub api_key: Option<String>,
    pub auth_style: Option<String>,
    pub extra_headers: Option<Headers>,
}

fn text(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

/// JS 的 `x?.trim() || ""`：空白串当没有。
fn trimmed(value: Option<&Value>) -> Option<String> {
    text(value)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// JS 的对象取值：`null` / 缺失都算 `undefined`，会回退到已保存值。
fn defined(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| !value.is_null())
}

fn js_trim(text: &str) -> &str {
    text.trim_matches(meow_store::js::is_js_space)
}

/// `/provider/models` 请求体的顶层键（其余键忽略）。
pub fn resolve(request: &Value, stored: Option<&Value>) -> Result<Options, String> {
    let empty = Value::Null;
    let stored = stored.unwrap_or(&empty);
    // `request.baseUrl?.trim() || stored?.baseUrl?.trim() || ""`
    let base_url = trimmed(request.get("baseUrl"))
        .or_else(|| trimmed(stored.get("baseUrl")))
        .unwrap_or_default();
    if base_url.is_empty() {
        return Err("baseUrl is required.".to_owned());
    }
    let pick = |key: &str| -> Option<Value> {
        defined(request.get(key))
            .or_else(|| defined(stored.get(key)))
            .cloned()
    };
    let protocol = pick("protocol").and_then(|value| match value {
        Value::String(text) => Some(text),
        _ => None,
    });
    // `request.apiKey?.trim() ? request.apiKey : stored?.apiKey`
    let api_key = text(request.get("apiKey"))
        .filter(|value| !js_trim(value).is_empty())
        .map(str::to_owned)
        .or_else(|| text(stored.get("apiKey")).map(str::to_owned));
    let auth_style = pick("authStyle").and_then(|value| match value {
        Value::String(text) => Some(text),
        _ => None,
    });
    let extra_headers = pick("extraHeaders")
        .and_then(|value| match value {
            Value::Object(object) => Some(headers_from_object(&object)),
            _ => None,
        })
        .filter(|headers| !headers.is_empty());

    Ok(Options {
        base_url,
        // `...(protocol ? { protocol } : {})`
        protocol: protocol.filter(|value| !value.is_empty()),
        // `...(apiKey ? { apiKey } : {})`
        api_key: api_key.filter(|value| !value.is_empty()),
        auth_style: auth_style.filter(|value| !value.is_empty()),
        extra_headers,
    })
}

/// `extraHeaders` 是 `Record<string, string>`：值的 `String()` 语义，缺失即空串。
fn headers_from_object(object: &Map<String, Value>) -> Headers {
    object
        .iter()
        .map(|(key, value)| {
            let text = match value {
                Value::String(text) => text.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            (key.clone(), text)
        })
        .collect()
}

fn parse_auth_style(value: &str) -> Option<AuthStyle> {
    match value {
        "bearer" => Some(AuthStyle::Bearer),
        "api-key" => Some(AuthStyle::ApiKey),
        "bedrock-api-key" => Some(AuthStyle::BedrockApiKey),
        "none" => Some(AuthStyle::None),
        _ => None,
    }
}

fn ends_with_ignore_case(text: &str, suffix: &str) -> bool {
    text.len() >= suffix.len() && text[text.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

/// `baseUrl.trim().replace(/\/+$/, "").replace(/\/(chat\/completions|messages|responses)$/i, "")`
fn normalize_base(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    for suffix in ["/chat/completions", "/messages", "/responses"] {
        if ends_with_ignore_case(trimmed, suffix) {
            return trimmed[..trimmed.len() - suffix.len()].to_owned();
        }
    }
    trimmed.to_owned()
}

/// `/\/v\d+[a-z]*$/i` 或者 `/\/openai$/i`。
fn is_versioned(base: &str) -> bool {
    if ends_with_ignore_case(base, "/openai") {
        return true;
    }
    let Some(segment) = base.rsplit('/').next() else {
        return false;
    };
    if !segment.to_ascii_lowercase().starts_with('v') {
        return false;
    }
    let rest = &segment[1..];
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    digits > 0 && rest[digits..].chars().all(|c| c.is_ascii_alphabetic())
}

/// `new URL(base).origin`（scheme://authority），解析失败返回 `None`。
fn origin_of(base: &str) -> Option<String> {
    let (scheme, rest) = base.split_once("://")?;
    if scheme.is_empty() {
        return None;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() {
        return None;
    }
    Some(format!(
        "{}://{}",
        scheme.to_ascii_lowercase(),
        authority.to_ascii_lowercase()
    ))
}

/// `modelsCandidates`：顺序即优先级，重复候选只留第一次出现。
pub fn candidates(base_url: &str) -> Vec<String> {
    let base = normalize_base(base_url);
    let mut out: Vec<String> = Vec::new();
    let mut push = |url: String| {
        if !out.contains(&url) {
            out.push(url);
        }
    };
    if ends_with_ignore_case(&base, "/models") {
        push(base);
        return out;
    }
    let versioned = is_versioned(&base);
    push(if versioned {
        format!("{base}/models")
    } else {
        format!("{base}/v1/models")
    });
    if !versioned {
        push(format!("{base}/models"));
    }
    if let Some(origin) = origin_of(&base) {
        push(format!("{origin}/v1/models"));
        push(format!("{origin}/models"));
    }
    out
}

/// `extractModelIds`：`data[].id` / `models[]` / 裸数组，`id ?? name ?? model`。
pub fn extract_model_ids(payload: &Value) -> Vec<String> {
    let items: &[Value] = match payload {
        Value::Array(items) => items,
        Value::Object(object) => match object.get("data").or_else(|| object.get("models")) {
            Some(Value::Array(items)) => items,
            _ => return Vec::new(),
        },
        _ => return Vec::new(),
    };
    let mut out: Vec<String> = Vec::new();
    for item in items {
        let id = match item {
            Value::String(text) => text.as_str(),
            Value::Object(record) => match record
                .get("id")
                .filter(|value| !value.is_null())
                .or_else(|| record.get("name").filter(|value| !value.is_null()))
                .or_else(|| record.get("model").filter(|value| !value.is_null()))
            {
                Some(Value::String(text)) => text.as_str(),
                _ => "",
            },
            _ => "",
        };
        if id.trim().is_empty() {
            continue;
        }
        if !out.iter().any(|existing| existing == id) {
            out.push(id.to_owned());
        }
    }
    out
}

/// `text.slice(0, limit)`：按 UTF-16 码元截断（JS 的 `slice` 口径）。
fn slice_utf16(text: &str, limit: usize) -> String {
    let mut units = 0usize;
    let mut out = String::new();
    for character in text.chars() {
        let width = character.len_utf16();
        if units + width > limit {
            break;
        }
        units += width;
        out.push(character);
    }
    out
}

fn decode_body(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `listProviderModels`：按候选顺序拉取；404 与空列表换下一个候选，其余错误立即返回。
pub async fn list_models(options: &Options) -> Result<Vec<String>, String> {
    let protocol = options
        .protocol
        .as_deref()
        .unwrap_or("openai-chat-completions");
    let anthropic = protocol == "anthropic-messages";
    let mut base: Headers = Vec::new();
    if anthropic {
        base.push(("anthropic-version".to_owned(), "2023-06-01".to_owned()));
    }
    let style = options.auth_style.as_deref().and_then(parse_auth_style);
    base.extend(build_auth_headers(
        options.api_key.as_deref(),
        style,
        if anthropic {
            AuthFallback::XApiKey
        } else {
            AuthFallback::Bearer
        },
    ));
    let headers = merge_extra_headers(&base, options.extra_headers.as_ref());

    let transport = ReqwestTransport::new(None).map_err(|error| error.to_string())?;
    let mut last_error = String::new();
    for url in candidates(&options.base_url) {
        let request = HttpRequest {
            method: "GET".to_owned(),
            url: url.clone(),
            headers: headers.clone(),
            body: Vec::new(),
        };
        let sent = tokio::time::timeout(
            std::time::Duration::from_millis(15_000),
            transport.send(request),
        )
        .await;
        let response = match sent {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => return Err(error.to_string()),
            Err(_) => return Err("The operation was aborted due to timeout".to_owned()),
        };
        if response.status == 404 {
            last_error = format!("HTTP 404 at {url}");
            continue;
        }
        let mut body = Vec::new();
        let mut stream = response.body;
        let mut read_failed: Option<String> = None;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(chunk) => body.extend(chunk),
                Err(error) => {
                    read_failed = Some(error.to_string());
                    break;
                }
            }
        }
        if let Some(error) = read_failed {
            return Err(error);
        }
        let text = decode_body(&body);
        if !(200..300).contains(&response.status) {
            let detail = js_trim(&slice_utf16(&text, 200)).to_owned();
            return Err(if detail.is_empty() {
                format!("HTTP {} at {url}", response.status)
            } else {
                format!("HTTP {}: {} at {url}", response.status, detail)
            });
        }
        let payload: Value = serde_json::from_str(&text).map_err(|error| error.to_string())?;
        let models = extract_model_ids(&payload);
        if models.is_empty() {
            last_error = format!("empty model list at {url}");
            continue;
        }
        return Ok(models);
    }
    Err(if last_error.is_empty() {
        "No model list endpoint responded.".to_owned()
    } else {
        last_error
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn candidates_strip_the_chat_action_and_dedupe_the_origin() {
        assert_eq!(
            candidates("https://api.deepseek.com/"),
            vec![
                "https://api.deepseek.com/v1/models",
                "https://api.deepseek.com/models"
            ]
        );
        assert_eq!(
            candidates("https://api.example.test/v1/chat/completions"),
            vec![
                "https://api.example.test/v1/models",
                "https://api.example.test/models"
            ]
        );
    }

    #[test]
    fn candidates_keep_a_versioned_base_and_an_existing_models_suffix() {
        assert_eq!(
            candidates("https://gw.example.test/anthropic/v2"),
            vec![
                "https://gw.example.test/anthropic/v2/models",
                "https://gw.example.test/v1/models",
                "https://gw.example.test/models"
            ]
        );
        assert_eq!(
            candidates("https://api.example.test/models"),
            vec!["https://api.example.test/models"]
        );
        assert_eq!(
            candidates("https://api.example.test/openai"),
            vec![
                "https://api.example.test/openai/models",
                "https://api.example.test/v1/models",
                "https://api.example.test/models"
            ]
        );
    }

    #[test]
    fn extract_model_ids_follows_the_id_name_model_fallback() {
        let payload = json!({
            "data": [
                { "id": "alpha" },
                { "name": "beta" },
                { "model": "gamma" },
                { "id": "alpha" },
                { "id": null, "name": "delta" },
                "epsilon",
                { "id": "  " }
            ]
        });
        assert_eq!(
            extract_model_ids(&payload),
            vec!["alpha", "beta", "gamma", "delta", "epsilon"]
        );
        assert_eq!(extract_model_ids(&json!(["a", "b", "a"])), vec!["a", "b"]);
        assert!(extract_model_ids(&json!({ "data": "nope" })).is_empty());
    }

    #[test]
    fn resolve_prefers_the_request_then_falls_back_to_the_stored_provider() {
        let stored = json!({
            "baseUrl": " https://stored.test/v1 ",
            "protocol": "anthropic-messages",
            "apiKey": "sk-stored",
            "authStyle": "bearer",
            "extraHeaders": { "x-tenant": "t1" }
        });
        let resolved = resolve(&json!({ "providerId": "openai" }), Some(&stored)).unwrap();
        assert_eq!(resolved.base_url, "https://stored.test/v1");
        assert_eq!(resolved.protocol.as_deref(), Some("anthropic-messages"));
        assert_eq!(resolved.api_key.as_deref(), Some("sk-stored"));
        assert_eq!(
            resolved.extra_headers.as_deref(),
            Some(&[("x-tenant".to_owned(), "t1".to_owned())][..])
        );

        let resolved = resolve(
            &json!({ "baseUrl": "https://new.test", "apiKey": "  ", "authStyle": "none" }),
            Some(&stored),
        )
        .unwrap();
        assert_eq!(resolved.base_url, "https://new.test");
        // 空白 apiKey 回退到存档
        assert_eq!(resolved.api_key.as_deref(), Some("sk-stored"));
        assert_eq!(resolved.auth_style.as_deref(), Some("none"));
        // 请求体没传 protocol 才回退
        assert_eq!(resolved.protocol.as_deref(), Some("anthropic-messages"));

        assert_eq!(
            resolve(&json!({}), None).unwrap_err(),
            "baseUrl is required."
        );
    }
}
