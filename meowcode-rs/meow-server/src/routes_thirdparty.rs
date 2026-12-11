//! 第三方来源的读路由：`GET /marketplace/thirdparty`、`GET /marketplace/thirdparty/detail`。
//!
//! 对齐 `src/server/server.ts:4366`（列表）与 `:4405`（详情）两个分支：
//! - `cursors` 是 `nextCursors` 的 **JSON 字符串**，解析失败回 400 `invalid_request`；
//!   解析出 `null` 时 Node 端 `parsed.clawhub` 抛 TypeError，同样落进 400。
//!   只有 `clawhub` / `skillhub` 两个键、且值是字符串才生效。
//! - `source` 只认 `clawhub` / `skillhub`，其它值**忽略**（两个源都取），不是报错。
//! - `refresh` 只认 `"1"`。
//! - 详情缺 `id`（或 trim 后为空）回 400 `invalid_request`。
//!
//! 挂进 `lib.rs::build` 的 `.route(...)` 由主会话统一做，这里只提供 `State<AppState>` 形态的
//! 处理器。契约测试用 [`list_with`] / [`detail_with`] 注入桩传输（同一个进程里的内存缓存
//! 无法跨用例复用，而 Node 每个用例都是全新进程）。

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use meow_marketplace::thirdparty::{ListOptions, Source, ThirdPartyError, ThirdPartySource, net};
use meow_protocol::ErrorBody;
use meow_store::js;
use serde_json::Value;

use crate::{AppState, json_response};

/// 进程级单例：Node 侧 `thirdPartyMarket` 也是模块级只建一次——列表缓存、图标缓存与
/// ClawHub 的 owner 记忆都要跨请求存活。
fn shared_source() -> Result<Arc<ThirdPartySource>, String> {
    static SOURCE: OnceLock<Result<Arc<ThirdPartySource>, String>> = OnceLock::new();
    SOURCE
        .get_or_init(|| {
            // Node 的第三方源用的是**全局 `fetch`**（没有走 `applyProxy`），所以这里必须直连。
            // 仍然过一遍 `resolve_proxy_url`：direct 模式下它返回 `None`，语义与 Node 一致。
            let proxy = net::resolve_proxy_url(&net::ProxyConfig::default(), &|_| None, None);
            let transport =
                net::ReqwestTransport::new(proxy.as_deref()).map_err(|error| error.to_string())?;
            Ok(Arc::new(ThirdPartySource::with_transport(Arc::new(
                transport,
            ))))
        })
        .clone()
}

/// GET /marketplace/thirdparty?query=&source=&refresh=&cursors=
pub async fn thirdparty_list(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    match shared_source() {
        Ok(source) => list_with(&source, &state.inner.home_dir, query.as_deref()).await,
        Err(message) => marketplace_failed(message),
    }
}

/// GET /marketplace/thirdparty/detail?id=
pub async fn thirdparty_detail(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
) -> Response {
    match shared_source() {
        Ok(source) => detail_with(&source, &state.inner.home_dir, query.as_deref()).await,
        Err(message) => marketplace_failed(message),
    }
}

/// 列表分支的全部逻辑（路由与契约测试共用）。
pub async fn list_with(
    source: &ThirdPartySource,
    home_dir: &Path,
    query: Option<&str>,
) -> Response {
    let raw_query = query;
    let mut cursors: HashMap<Source, String> = HashMap::new();
    // `if (query.get("cursors"))`：空串当没传
    if let Some(raw) = query_param(raw_query, "cursors").filter(|value| !value.is_empty()) {
        match parse_cursors(&raw) {
            Ok(parsed) => cursors = parsed,
            Err(()) => {
                return invalid_request("cursors must be a JSON object of source → cursor");
            }
        }
    }

    let options = ListOptions {
        // `...(query.get("query") ? { query } : {})`
        query: query_param(raw_query, "query").filter(|value| !value.is_empty()),
        source: query_param(raw_query, "source").and_then(|value| Source::parse(&value)),
        refresh: query_param(raw_query, "refresh").as_deref() == Some("1"),
        cursors,
    };

    match source.list(home_dir, &options).await {
        Ok(listing) => json_response(StatusCode::OK, &listing.to_response()),
        Err(error) => marketplace_error(error),
    }
}

/// 详情分支的全部逻辑（路由与契约测试共用）。
pub async fn detail_with(
    source: &ThirdPartySource,
    home_dir: &Path,
    query: Option<&str>,
) -> Response {
    let raw_id = query_param(query, "id").unwrap_or_default();
    if js::trim_js(&raw_id).is_empty() {
        return invalid_request("id is required");
    }
    match source.detail(js::trim_js(&raw_id), home_dir).await {
        Ok(detail) => json_response(StatusCode::OK, &detail),
        Err(error) => marketplace_error(error),
    }
}

/// `JSON.parse(cursors)` 之后只挑出两个源的**字符串**游标。
///
/// `parsed.clawhub` 在 `parsed === null` 时抛 TypeError（落进 400）；其它原始值
/// （字符串 / 数字 / 数组 / 布尔）读属性得 `undefined`，等价于空游标表。
fn parse_cursors(raw: &str) -> Result<HashMap<Source, String>, ()> {
    let parsed: Value = serde_json::from_str(raw).map_err(|_| ())?;
    if parsed.is_null() {
        return Err(());
    }
    let mut cursors = HashMap::new();
    for (key, source) in [("clawhub", Source::Clawhub), ("skillhub", Source::Skillhub)] {
        if let Some(text) = parsed.get(key).and_then(Value::as_str) {
            cursors.insert(source, text.to_owned());
        }
    }
    Ok(cursors)
}

/// `sendMarketplaceError`：not_found → 404、not_managed / conflict → 409、其余 400；
/// 非 `MarketplaceError` 一律 500 `marketplace_failed`。
fn marketplace_error(error: ThirdPartyError) -> Response {
    match error.status() {
        Some(status) => json_response(
            StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
            &ErrorBody::new(
                match &error {
                    ThirdPartyError::Marketplace { code, .. } => code.as_str(),
                    ThirdPartyError::Other(_) => "marketplace_failed",
                },
                error.message(),
            ),
        ),
        None => marketplace_failed(error.message()),
    }
}

fn marketplace_failed(message: impl Into<String>) -> Response {
    json_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        &ErrorBody::new("marketplace_failed", message),
    )
}

fn invalid_request(message: &str) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_request", message),
    )
}

/// `URLSearchParams.get(name)` 的等价物：与 `routes.rs` / `routes_skills.rs` 里的同名函数
/// 同口径（`+` 视为空格，百分号解码按 UTF-8，非法转义原样保留，同名多个取第一个）。
fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    let query = query?;
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .find_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(&key.replace('+', " ")) == name)
                .then(|| percent_decode(&value.replace('+', " ")))
        })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&input[index + 1..index + 3], 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_keep_only_string_values_of_the_two_sources() {
        let parsed = parse_cursors(r#"{"clawhub":"c2","skillhub":2,"other":"x"}"#).unwrap();
        assert_eq!(parsed.get(&Source::Clawhub).map(String::as_str), Some("c2"));
        assert_eq!(parsed.get(&Source::Skillhub), None);
        // 非对象：属性读取得 undefined，等价于空表（不是 400）
        assert!(parse_cursors(r#""abc""#).unwrap().is_empty());
        assert!(parse_cursors("5").unwrap().is_empty());
        assert!(parse_cursors("[]").unwrap().is_empty());
        // null：Node 端读属性抛 TypeError → 400
        assert!(parse_cursors("null").is_err());
        assert!(parse_cursors("not json").is_err());
    }

    #[test]
    fn query_params_follow_url_search_params() {
        assert_eq!(
            query_param(Some("query=a+b&source=clawhub"), "query").as_deref(),
            Some("a b")
        );
        assert_eq!(
            query_param(Some("cursors=%7B%22clawhub%22%3A%22c2%22%7D"), "cursors").as_deref(),
            Some(r#"{"clawhub":"c2"}"#)
        );
        assert_eq!(query_param(Some("flag"), "flag").as_deref(), Some(""));
        assert_eq!(
            query_param(Some("id=second&id=first"), "id").as_deref(),
            Some("second")
        );
        assert_eq!(query_param(None, "id"), None);
    }
}
