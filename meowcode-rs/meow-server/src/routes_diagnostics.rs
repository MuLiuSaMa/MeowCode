//! 诊断路由：`GET /diagnostics/summary`、`/diagnostics/traces`、`/diagnostics/prompt`
//! （↔ `src/server/server.ts:1410-1452`，数据来自 `src/agent/trace.ts` 与
//! `src/agent/prompt-trajectory.ts`，见 [`meow_core::diagnostics`]）。
//!
//! 三条的形状：
//! - summary：`{ logDir, logFile, traceId, summary, spans }`，`spans` 固定最近 50 条；
//! - traces：`{ traceId, spans }`；
//! - prompt：`{ traceId, promptVersion, entries }`。
//!
//! `limit` 的夹取在 [`meow_core::diagnostics::clamp_trace_limit`] /
//! [`meow_core::diagnostics::clamp_prompt_limit`]，这里只负责把查询串按 `URLSearchParams`
//! 的口径解出来再 `Number()`。**缺省参数与「0」等价**：Node 的 `Number(null)` 是 0，
//! 再被夹到 1，所以 `/diagnostics/traces` 不带 `limit` 只回 1 条；默认值 100 / 20 只对
//! `NaN` 与 `±Infinity` 生效（例如 `?limit=abc`）。
//!
//! `session` 参数在 Node 里是 `resolveRuntime(id) ?? runtime`：未知 id 回落到前台 runtime，
//! 只有活的**后台** runtime 才会换目标。Rust 侧只有一份进程级诊断缓冲（没有后台 runtime），
//! 所以三条都忽略 `session`——与「未知 id 回落前台」一致；活后台会话的那条分支未做。
//!
//! 日志目录 / 文件名：`MEOWCODE_LOG_DIR ?? dirname(sessionsDir)/logs`，文件名
//! `agent-<本地日期>.jsonl`（`src/agent/logging.ts` 的 `filePath()`）。Node 在启动时
//! `path.resolve` 一次，日期则随每次写盘刷新；这里每个请求现算，唯一的差别是「本地零点
//! 之后、第一批日志写盘之前」这段窗口里 Node 还报昨天的文件名。
//!
//! 接线见 `handoff-S4.md`：`AppState` 需要 `inner.diagnostics: Arc<TraceRing>`，
//! 本模块通过 [`axum::extract::FromRef`] 取它；路由用 `router::<AppState>()` 挂到 lib.rs。

use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::extract::{FromRef, RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::routing::get;
use meow_core::diagnostics::{
    SUMMARY_SPAN_LIMIT, TraceRing, TraceSpan, clamp_prompt_limit, clamp_trace_limit,
};
use meow_protocol::ErrorBody;
use meow_session::json::{JsObject, JsValue};

use crate::{AppState, json_response, json_text};

/// handler 需要的诊断状态：环形缓冲（进程级单例）+ 当次请求的日志目录 / 文件名。
#[derive(Clone)]
pub struct Diagnostics {
    pub ring: Arc<TraceRing>,
    pub log_dir: String,
    pub log_file: String,
    /// 当前会话的链路 id（`session.traceId ?? session.id`，`runtime.ts:2358`）。
    ///
    /// Node 的 traceId 挂在**会话**上，没有回合时也有值；Rust 的环形缓冲只在回合里
    /// `begin_session`，所以没有回合时要回落到会话头的值，否则 `/diagnostics/*` 回 null。
    pub session_trace_id: Option<String>,
}

impl Diagnostics {
    pub fn new(
        ring: Arc<TraceRing>,
        log_dir: impl Into<String>,
        log_file: impl Into<String>,
    ) -> Self {
        Self {
            ring,
            log_dir: log_dir.into(),
            log_file: log_file.into(),
            session_trace_id: None,
        }
    }

    /// 从 `AppState` 组装：`inner.diagnostics` 是共享缓冲，日志路径按 Node 的口径现算。
    pub fn from_app(state: &AppState) -> Self {
        let configured = std::env::var("MEOWCODE_LOG_DIR").ok();
        let log_dir = log_dir_for(state.inner.catalog.sessions_dir(), configured.as_deref());
        let log_file = log_file_for(&log_dir);
        let session_trace_id =
            meow_store::history::current_session_file(state.inner.catalog.sessions_dir())
                .and_then(|path| meow_session::SessionStore::load(&path).ok())
                .and_then(|store| {
                    let header = store.entries().first()?.clone();
                    header
                        .get("traceId")
                        .and_then(meow_session::json::JsValue::as_string)
                        .map(meow_session::json::JsString::to_string_lossy)
                        .or_else(|| {
                            header
                                .get("id")
                                .and_then(meow_session::json::JsValue::as_string)
                                .map(meow_session::json::JsString::to_string_lossy)
                        })
                });
        let mut diagnostics = Self::new(state.inner.diagnostics.clone(), log_dir, log_file);
        diagnostics.session_trace_id = session_trace_id;
        diagnostics
    }
}

impl FromRef<AppState> for Diagnostics {
    fn from_ref(state: &AppState) -> Self {
        Self::from_app(state)
    }
}

/// 三条诊断路由。泛型状态让测试可以不搭整个 `AppState`：
/// 生产用 `router::<AppState>()`，测试用 `router::<Diagnostics>().with_state(diag)`。
pub fn router<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    Diagnostics: FromRef<S>,
{
    Router::new()
        .route("/diagnostics/summary", get(diagnostics_summary::<S>))
        .route("/diagnostics/traces", get(diagnostics_traces::<S>))
        .route("/diagnostics/prompt", get(diagnostics_prompt::<S>))
}

// ---------------------------------------------------------------------------
// handlers
// ---------------------------------------------------------------------------

/// `GET /diagnostics/summary`：日志位置 + 当前链路 id + span 汇总 + 最近 50 条 span。
async fn diagnostics_summary<S>(State(diagnostics): State<Diagnostics>) -> Response
where
    S: Clone + Send + Sync + 'static,
    Diagnostics: FromRef<S>,
{
    let ring = diagnostics.ring.as_ref();
    let mut body = JsObject::new();
    body.set("logDir", JsValue::from(diagnostics.log_dir.clone()));
    body.set("logFile", JsValue::from(diagnostics.log_file.clone()));
    body.set(
        "traceId",
        optional_text(
            ring.trace_id()
                .or_else(|| diagnostics.session_trace_id.clone()),
        ),
    );
    body.set("summary", ring.summary().to_json());
    body.set("spans", spans_json(&ring.list_spans(SUMMARY_SPAN_LIMIT)));
    respond(body)
}

/// `GET /diagnostics/traces`：`limit` 夹在 1..500，非有限数落 100。
async fn diagnostics_traces<S>(
    State(diagnostics): State<Diagnostics>,
    RawQuery(query): RawQuery,
) -> Response
where
    S: Clone + Send + Sync + 'static,
    Diagnostics: FromRef<S>,
{
    let pairs = query_pairs(query);
    let limit = clamp_trace_limit(js_number(query_get(&pairs, "limit").unwrap_or_default()));
    let ring = diagnostics.ring.as_ref();
    let mut body = JsObject::new();
    body.set(
        "traceId",
        optional_text(
            ring.trace_id()
                .or_else(|| diagnostics.session_trace_id.clone()),
        ),
    );
    body.set(
        "spans",
        spans_json(&ring.list_spans(i64::try_from(limit).unwrap_or(i64::MAX))),
    );
    respond(body)
}

/// `GET /diagnostics/prompt`：提示词轨迹，`limit` 夹在 1..50，非有限数落 20。
async fn diagnostics_prompt<S>(
    State(diagnostics): State<Diagnostics>,
    RawQuery(query): RawQuery,
) -> Response
where
    S: Clone + Send + Sync + 'static,
    Diagnostics: FromRef<S>,
{
    let pairs = query_pairs(query);
    let limit = clamp_prompt_limit(js_number(query_get(&pairs, "limit").unwrap_or_default()));
    let ring = diagnostics.ring.as_ref();
    let mut body = JsObject::new();
    body.set(
        "traceId",
        optional_text(
            ring.trace_id()
                .or_else(|| diagnostics.session_trace_id.clone()),
        ),
    );
    body.set("promptVersion", ring.prompt_version().to_json());
    let entries: Vec<JsValue> = ring
        .list_prompt(i64::try_from(limit).unwrap_or(i64::MAX))
        .iter()
        .map(|entry| entry.to_json())
        .collect();
    body.set("entries", JsValue::Array(entries));
    respond(body)
}

fn spans_json(spans: &[TraceSpan]) -> JsValue {
    JsValue::Array(spans.iter().map(TraceSpan::to_json).collect())
}

fn optional_text(value: Option<String>) -> JsValue {
    match value {
        Some(text) => JsValue::from(text),
        None => JsValue::Null,
    }
}

/// 与 `sendJson()` 同形（`json_text` 带 content-type / cache-control）；序列化失败这条路
/// Node 走不到，兜底成 500 只为不 panic。
fn respond(body: JsObject) -> Response {
    match JsValue::Object(body).stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => json_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            &ErrorBody::new("internal", "failed to serialize the diagnostics payload"),
        ),
    }
}

// ---------------------------------------------------------------------------
// 查询串与日志路径（与 routes.rs / routes_git.rs 同一套 URLSearchParams 口径）
// ---------------------------------------------------------------------------

/// `URLSearchParams`：`+` 当空格，`%XX` 按字节还原，非法序列原样保留。
fn query_pairs(raw: Option<String>) -> Vec<(String, String)> {
    let Some(raw) = raw else {
        return Vec::new();
    };
    raw.split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (percent_decode(key), percent_decode(value)),
            None => (percent_decode(pair), String::new()),
        })
        .collect()
}

/// `URLSearchParams.get`：同名参数取第一个。
fn query_get<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    pairs
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let (Some(high), Some(low)) =
                    (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
                else {
                    out.push(b'%');
                    index += 1;
                    continue;
                };
                out.push(high * 16 + low);
                index += 3;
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

/// JS 的 `Number(string)`：空串是 0，非法是 NaN。
///
/// 诊断路由只关心「有限整数」，但 `Infinity` / `0x10` 这类字面量也要按 Node 的判定走：
/// `Number("Infinity")` 是无穷（不是 NaN），所以单独认。
fn js_number(text: &str) -> f64 {
    let trimmed = meow_store::js::trim_js(text);
    if trimmed.is_empty() {
        return 0.0;
    }
    let (sign, body) = match trimmed.strip_prefix('-') {
        Some(rest) => (-1.0, rest),
        None => (1.0, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    if body.eq_ignore_ascii_case("infinity") {
        return sign * f64::INFINITY;
    }
    let bytes = body.as_bytes();
    for (prefix, radix) in [("0x", 16_u32), ("0b", 2), ("0o", 8)] {
        if bytes.len() > 2 && bytes[..2].eq_ignore_ascii_case(prefix.as_bytes()) {
            return match u64::from_str_radix(&body[2..], radix) {
                Ok(value) => sign * value as f64,
                Err(_) => f64::NAN,
            };
        }
    }
    if !body
        .bytes()
        .all(|byte| byte.is_ascii_digit() || matches!(byte, b'.' | b'e' | b'E' | b'+' | b'-'))
    {
        return f64::NAN;
    }
    match body.parse::<f64>() {
        Ok(value) => sign * value,
        Err(_) => f64::NAN,
    }
}

/// `MEOWCODE_LOG_DIR ?? dirname(sessionsDir)/logs`，再 `path.resolve`。
///
/// `configured` 由调用方传（`from_app` 读环境变量），这样单测不必改进程级 env。
fn log_dir_for(sessions_dir: &Path, configured: Option<&str>) -> String {
    let raw = match configured {
        Some(value) => value.to_owned(),
        None => {
            // Node：`path.dirname(sessionsDir)`；`C:\` 没有父目录时 dirname 仍是 `C:\`。
            let base = sessions_dir.parent().unwrap_or(sessions_dir);
            base.join("logs").to_string_lossy().into_owned()
        }
    };
    // Node 的 `path.resolve("")` 就是 cwd；`meow_store::js::resolve_path` 对空串会退到
    // 盘符根（"D:\\"），单独兜一下。
    if raw.is_empty() {
        return std::env::current_dir()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_default();
    }
    meow_store::js::resolve_path(&raw).unwrap_or(raw)
}

/// `path.join(logDir, agent-<本地日期>.jsonl)`（`logging.ts` 的 `fileFor(dayStamp())`）。
fn log_file_for(log_dir: &str) -> String {
    Path::new(log_dir)
        .join(format!("agent-{}.jsonl", meow_prompt::today_local()))
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_pairs_decode_plus_and_percent_like_url_search_params() {
        let pairs = query_pairs(Some(
            "limit=5&x=hello+world&y=%E4%B8%AD&flag&empty=&limit=9".to_owned(),
        ));
        assert_eq!(query_get(&pairs, "limit"), Some("5"));
        assert_eq!(query_get(&pairs, "x"), Some("hello world"));
        assert_eq!(query_get(&pairs, "y"), Some("中"));
        assert_eq!(query_get(&pairs, "flag"), Some(""));
        assert_eq!(query_get(&pairs, "empty"), Some(""));
        assert_eq!(query_get(&pairs, "missing"), None);
        assert_eq!(query_get(&query_pairs(None), "limit"), None);
        // 非法转义原样保留
        assert_eq!(
            query_get(&query_pairs(Some("q=100%zz".to_owned())), "q"),
            Some("100%zz")
        );
    }

    #[test]
    fn js_number_matches_the_node_coercions_the_routes_rely_on() {
        assert_eq!(js_number(""), 0.0);
        assert_eq!(js_number(" 12 "), 12.0);
        assert_eq!(js_number("2.9"), 2.9);
        assert_eq!(js_number("-3"), -3.0);
        assert_eq!(js_number("0x10"), 16.0);
        assert_eq!(js_number("1e3"), 1000.0);
        assert!(js_number("abc").is_nan());
        assert!(js_number("Infinity").is_infinite());
        assert!(js_number("-Infinity").is_infinite() && js_number("-Infinity").is_sign_negative());
        assert!(js_number("1_0").is_nan());
    }

    #[test]
    fn log_dir_prefers_the_env_override_and_resolves_like_path_resolve() {
        let sessions = Path::new("D:/data/sessions");
        assert_eq!(
            log_dir_for(sessions, Some("D:/elsewhere/logs")),
            meow_store::js::resolve_path("D:/elsewhere/logs").unwrap()
        );
        // 缺省：dirname(sessionsDir)/logs
        let default = log_dir_for(sessions, None);
        let expected =
            meow_store::js::resolve_path("D:/data/logs").expect("default log dir resolves");
        assert_eq!(default, expected);
        // 相对 sessionsDir：dirname 是 ""，join 出 "logs" 再 resolve 到 cwd
        assert_eq!(
            log_dir_for(Path::new("sessions"), None),
            meow_store::js::resolve_path("logs").unwrap()
        );
    }

    #[test]
    fn log_file_uses_the_local_day_stamp() {
        let file = log_file_for("D:\\logs");
        assert!(file.starts_with("D:\\logs"));
        assert!(file.ends_with(&format!("agent-{}.jsonl", meow_prompt::today_local())));
        // 空目录（cwd）不该拼出前导分隔符
        assert!(log_file_for("").starts_with("agent-"));
    }
}
