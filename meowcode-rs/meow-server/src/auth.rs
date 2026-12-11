//! 鉴权：与 Node 端 `isAuthorized()` 同义。
//!
//! 请求必须带 `Authorization: Bearer <token>`，整串逐字节相等。Node 端在
//! `/session/asset`、`/workspace/stream`、`/plugin-ui/*` 三处额外接受 query token——
//! 那些资源路由由 `<img>` / `<video>` / 插件 iframe 直接引用，带不了 Authorization 头。
//! 三条都已迁到旁路：前两条按精确路径白名单接受 `?token=`，`/plugin-ui/*` 按前缀
//! （插件 iframe 里的相对资源走同一套 query token）。其它路径即便带了正确 token 也不认。

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;

use crate::{AppState, json_response};
use meow_protocol::ErrorBody;

/// 允许 query token 的精确路径（`server.ts:1261-1269`）；`/plugin-ui/*` 按前缀另行判定。
const QUERY_TOKEN_PATHS: [&str; 2] = ["/session/asset", "/workspace/stream"];

pub fn is_authorized(headers: &HeaderMap, token: &str) -> bool {
    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    constant_time_eq(value.as_bytes(), format!("Bearer {token}").as_bytes())
}

/// 路径白名单上的 query token（等价于 Node 的 `url.searchParams.get("token")`）。
pub fn query_token(uri: &axum::http::Uri, token: &str) -> bool {
    let path = uri.path();
    // 插件面板是 iframe：带不了 Authorization，Node 对 /plugin-ui/ 前缀也认 query token。
    if !QUERY_TOKEN_PATHS.contains(&path) && !path.starts_with("/plugin-ui/") {
        return false;
    }
    let Some(query) = uri.query() else {
        return false;
    };
    match form_value(query, "token") {
        Some(value) => constant_time_eq(value.as_bytes(), token.as_bytes()),
        None => false,
    }
}

/// `application/x-www-form-urlencoded` 里的同名键取值：首个出现者胜（与 URLSearchParams 一致）。
fn form_value(query: &str, key: &str) -> Option<String> {
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .find_map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (decode_component(name) == key).then(|| decode_component(value))
        })
}

/// `+` → 空格，`%XX` 解成字节，最后按 UTF-8 宽容解码；非法百分号序列原样保留
/// （WHATWG 的 `percent-decode` 对无效 `%zz` 就是不消费）。
fn decode_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                match (hex_value(bytes[index + 1]), hex_value(bytes[index + 2])) {
                    (Some(high), Some(low)) => {
                        out.push(high << 4 | low);
                        index += 3;
                    }
                    _ => {
                        out.push(b'%');
                        index += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// 长度不同直接判否（Node 端也是如此）；长度相同时不因首个不同字节的位置而提前返回。
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |difference, (a, b)| difference | (a ^ b))
        == 0
}

pub async fn require_token(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    if !is_authorized(request.headers(), &state.inner.token)
        && !query_token(request.uri(), &state.inner.token)
    {
        return json_response(
            StatusCode::UNAUTHORIZED,
            &ErrorBody::new("unauthorized", "Missing or invalid server token."),
        );
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(value: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(value) = value {
            headers.insert(header::AUTHORIZATION, value.parse().unwrap());
        }
        headers
    }

    fn uri(value: &str) -> axum::http::Uri {
        value.parse().unwrap()
    }

    #[test]
    fn only_the_exact_bearer_token_is_accepted() {
        assert!(is_authorized(&headers(Some("Bearer secret")), "secret"));
        assert!(!is_authorized(&headers(Some("bearer secret")), "secret"));
        assert!(!is_authorized(&headers(Some("Bearer Secret")), "secret"));
        assert!(!is_authorized(&headers(Some("Bearer secret ")), "secret"));
        assert!(!is_authorized(&headers(Some("Bearer")), "secret"));
        assert!(!is_authorized(&headers(Some("Basic secret")), "secret"));
        assert!(!is_authorized(&headers(None), "secret"));
    }

    #[test]
    fn query_tokens_are_honoured_on_asset_paths_and_plugin_ui() {
        assert!(query_token(
            &uri("/session/asset?file=a/b.png&token=secret"),
            "secret"
        ));
        assert!(query_token(
            &uri("/workspace/stream?path=x.mp4&token=secret"),
            "secret"
        ));
        // 其它路径不认 query token
        assert!(!query_token(&uri("/sessions?token=secret"), "secret"));
        // 插件面板按前缀接受 query token（Node 同款）
        assert!(query_token(
            &uri("/plugin-ui/x/a.js?token=secret"),
            "secret"
        ));
        assert!(!query_token(&uri("/plugin-ui?token=secret"), "secret"));
        // 路径必须精确（Node 用的是 ===）
        assert!(!query_token(&uri("/session/asset/?token=secret"), "secret"));
        // 值不对 / 缺参数 / 空参数
        assert!(!query_token(&uri("/session/asset?token=Secret"), "secret"));
        assert!(!query_token(&uri("/session/asset?file=x"), "secret"));
        assert!(!query_token(&uri("/session/asset?token="), "secret"));
    }

    #[test]
    fn form_decoding_matches_url_search_params() {
        // 首个出现者胜
        assert_eq!(
            form_value("token=first&token=second", "token").as_deref(),
            Some("first")
        );
        // '+' 是空格、%XX 解码、非法序列原样保留
        assert_eq!(form_value("token=a+b", "token").as_deref(), Some("a b"));
        assert_eq!(form_value("token=a%2Bb", "token").as_deref(), Some("a+b"));
        assert_eq!(form_value("token=%zz", "token").as_deref(), Some("%zz"));
        assert_eq!(form_value("token=%", "token").as_deref(), Some("%"));
        // 键也要解码后比较；没有 '=' 的键视为空值
        assert_eq!(form_value("to%6Ben=x", "token").as_deref(), Some("x"));
        assert_eq!(form_value("token", "token").as_deref(), Some(""));
    }
}
