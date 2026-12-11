//! `GET /diagnostics/{summary,traces,prompt}` 的契约（↔ `src/server/server.ts:1410-1452`）。
//!
//! 比的是响应体原文：键序、`null` 的位置、`limit` 夹取都按 Node 的口径。
//! 重点钉住三个容易抄错的点：
//! - `/diagnostics/traces` 不带 `limit` 时回 **1** 条（Node 的 `Number(null) === 0` 再夹到 1），
//!   不是 100；
//! - `?limit=abc` 才是默认值（100 / 20），`?limit=501` 夹到 500、`?limit=-3` 夹到 1；
//! - summary 的 `spans` 固定最近 50 条，但 `summary` 聚合的是全量。

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_core::diagnostics::{
    PromptSegmentRecord, PromptToolRecord, PromptTrajectoryEntry, PromptVersion, TraceRing,
    TraceSpan, TraceSpanKind, TraceSpanStatus,
};
use meow_server::routes_diagnostics::{self, Diagnostics};
use meow_session::json::JsString;
use tower::ServiceExt;

const LOG_DIR: &str = "D:\\logs";
const LOG_FILE: &str = "D:\\logs\\agent-2026-12-11.jsonl";

fn app(ring: &Arc<TraceRing>) -> Router {
    routes_diagnostics::router::<Diagnostics>().with_state(Diagnostics::new(
        ring.clone(),
        LOG_DIR,
        LOG_FILE,
    ))
}

async fn get(app: Router, uri: &str) -> (StatusCode, HeaderMap, String) {
    let response = app
        .oneshot(
            Request::builder()
                .uri(uri)
                .body(Body::empty())
                .expect("valid request"),
        )
        .await
        .expect("router responds");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    (
        status,
        headers,
        String::from_utf8(body.to_vec()).expect("utf-8 body"),
    )
}

fn span(name: &str, duration_ms: f64, status: TraceSpanStatus) -> TraceSpan {
    TraceSpan {
        trace_id: "trace-1".to_owned(),
        span_id: "abcd1234-000".to_owned(),
        parent_span_id: None,
        kind: TraceSpanKind::Tool,
        name: name.to_owned(),
        started_at: 1_700_000_000_000.0,
        ended_at: 1_700_000_000_000.0 + duration_ms,
        duration_ms,
        status,
        attributes: None,
        error: None,
    }
}

fn prompt_entry(id: &str) -> PromptTrajectoryEntry {
    PromptTrajectoryEntry {
        id: id.to_owned(),
        session_id: "s1".to_owned(),
        turn_id: Some("turn-1".to_owned()),
        round_id: "round-1".to_owned(),
        provider_id: "p".to_owned(),
        model: "m".to_owned(),
        protocol: "openai-chat-completions".to_owned(),
        created_at: 1_700_000_000_000.0,
        prompt_version: PromptVersion {
            baseline: "base".to_owned(),
            instructions: None,
            segments: Vec::new(),
        },
        segments: vec![PromptSegmentRecord::from_text(
            0,
            "baseline",
            JsString::from("sys"),
            "sha-a",
        )],
        tools: vec![PromptToolRecord {
            index: 0,
            name: "read_file".to_owned(),
            description_length: 3,
            schema_length: 2,
            sha1: "sha-b".to_owned(),
        }],
        diff: None,
    }
}

fn object_keys(value: &serde_json::Value) -> Vec<&str> {
    value
        .as_object()
        .expect("object")
        .keys()
        .map(String::as_str)
        .collect()
}

#[tokio::test]
async fn summary_matches_the_node_shape() {
    let ring = Arc::new(TraceRing::new());
    let (status, headers, body) = get(app(&ring), "/diagnostics/summary").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "application/json; charset=utf-8"
    );
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    assert_eq!(
        body,
        r#"{"logDir":"D:\\logs","logFile":"D:\\logs\\agent-2026-12-11.jsonl","traceId":null,"summary":{"total":0,"errors":0,"aborted":0,"averageMs":0,"maxMs":0,"byKind":{}},"spans":[]}"#
    );
}

#[tokio::test]
async fn summary_takes_the_last_fifty_spans_but_aggregates_all_of_them() {
    let ring = Arc::new(TraceRing::new());
    ring.begin_session("s1", "trace-1");
    for index in 0..60 {
        ring.record_span(span(&format!("span-{index}"), 2.0, TraceSpanStatus::Ok));
    }
    let (_, _, body) = get(app(&ring), "/diagnostics/summary?session=unknown").await;
    let value: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");

    assert_eq!(
        object_keys(&value),
        ["logDir", "logFile", "traceId", "summary", "spans"]
    );
    assert_eq!(
        object_keys(&value["summary"]),
        ["total", "errors", "aborted", "averageMs", "maxMs", "byKind"]
    );
    assert_eq!(value["traceId"], "trace-1");
    // 聚合覆盖全量 60 条，spans 只带尾部 50 条
    assert_eq!(value["summary"]["total"], 60);
    assert_eq!(value["summary"]["averageMs"], 2);
    assert_eq!(value["summary"]["maxMs"], 2);
    assert_eq!(value["summary"]["byKind"]["tool"], 60);
    let spans = value["spans"].as_array().expect("spans array");
    assert_eq!(spans.len(), 50);
    assert_eq!(spans[0]["name"], "span-10");
    assert_eq!(spans[49]["name"], "span-59");
    // span 的键序与 trace.ts 的对象字面量一致
    assert_eq!(
        object_keys(&spans[0]),
        [
            "traceId",
            "spanId",
            "kind",
            "name",
            "startedAt",
            "endedAt",
            "durationMs",
            "status"
        ]
    );
}

#[tokio::test]
async fn traces_without_limit_returns_one_span_like_number_null() {
    let ring = Arc::new(TraceRing::new());
    ring.begin_session("s1", "trace-1");
    for index in 0..3 {
        ring.record_span(span(&format!("span-{index}"), 1.0, TraceSpanStatus::Ok));
    }
    for uri in [
        "/diagnostics/traces",
        "/diagnostics/traces?limit=0",
        "/diagnostics/traces?limit=-3",
    ] {
        let (_, _, body) = get(app(&ring), uri).await;
        let value: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
        assert_eq!(object_keys(&value), ["traceId", "spans"], "{uri}");
        let spans = value["spans"].as_array().expect("spans array");
        assert_eq!(spans.len(), 1, "{uri}");
        assert_eq!(spans[0]["name"], "span-2", "{uri}");
    }
}

#[tokio::test]
async fn traces_limit_clamps_to_five_hundred_and_defaults_on_non_finite() {
    let ring = Arc::new(TraceRing::new());
    for index in 0..505 {
        ring.record_span(span(&format!("span-{index}"), 1.0, TraceSpanStatus::Ok));
    }
    // 501 → 500
    let (_, _, body) = get(app(&ring), "/diagnostics/traces?limit=501").await;
    let value: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
    let spans = value["spans"].as_array().expect("spans array");
    assert_eq!(spans.len(), 500);
    assert_eq!(spans[0]["name"], "span-5");

    // "1e3" → 1000 → 500
    let (_, _, body) = get(app(&ring), "/diagnostics/traces?limit=1e3").await;
    let value: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
    assert_eq!(value["spans"].as_array().expect("spans array").len(), 500);

    // 非有限数 / 非法：落到默认 100
    for uri in [
        "/diagnostics/traces?limit=abc",
        "/diagnostics/traces?limit=NaN",
        "/diagnostics/traces?limit=Infinity",
    ] {
        let (_, _, body) = get(app(&ring), uri).await;
        let value: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
        assert_eq!(
            value["spans"].as_array().expect("spans array").len(),
            100,
            "{uri}"
        );
    }

    // 小数先 floor：2.9 → 2
    let (_, _, body) = get(app(&ring), "/diagnostics/traces?limit=2.9").await;
    let value: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
    assert_eq!(value["spans"].as_array().expect("spans array").len(), 2);
}

#[tokio::test]
async fn prompt_matches_the_node_shape() {
    let ring = Arc::new(TraceRing::new());
    ring.begin_session("s1", "trace-1");
    ring.set_prompt_version(PromptVersion {
        baseline: "base".to_owned(),
        instructions: Some("inst".to_owned()),
        segments: vec!["seg".to_owned()],
    });
    ring.record_prompt(prompt_entry("e1"));
    let (status, _, body) = get(app(&ring), "/diagnostics/prompt?limit=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        concat!(
            r#"{"traceId":"trace-1","promptVersion":{"baseline":"base","instructions":"inst","segments":["seg"]},"#,
            r#""entries":[{"id":"e1","sessionId":"s1","turnId":"turn-1","roundId":"round-1","#,
            r#""providerId":"p","model":"m","protocol":"openai-chat-completions","createdAt":1700000000000,"#,
            r#""promptVersion":{"baseline":"base","instructions":null,"segments":[]},"#,
            r#""segments":[{"index":0,"label":"baseline","length":3,"sha1":"sha-a","text":"sys"}],"#,
            r#""tools":[{"index":0,"name":"read_file","descriptionLength":3,"schemaLength":2,"sha1":"sha-b"}],"#,
            r#""diff":null}]}"#
        )
    );
}

#[tokio::test]
async fn prompt_limit_and_missing_session_behave_like_node() {
    let ring = Arc::new(TraceRing::new());
    // 没有活动会话：Node 的 `sessionId ? list : []`
    let (_, _, body) = get(app(&ring), "/diagnostics/prompt").await;
    let value: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
    assert_eq!(value["traceId"], serde_json::Value::Null);
    assert_eq!(object_keys(&value), ["traceId", "promptVersion", "entries"]);
    assert_eq!(value["entries"].as_array().expect("entries array").len(), 0);

    ring.begin_session("s1", "trace-1");
    for index in 0..25 {
        ring.record_prompt(prompt_entry(&format!("e{index}")));
    }
    // 环形缓冲每会话 20 条：不带 limit（=1）回最后一条
    let (_, _, body) = get(app(&ring), "/diagnostics/prompt").await;
    let value: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
    let entries = value["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["id"], "e24");

    // ?limit=abc → 20；?limit=100 → 50，但缓冲只有 20 条
    for uri in [
        "/diagnostics/prompt?limit=abc",
        "/diagnostics/prompt?limit=100",
    ] {
        let (_, _, body) = get(app(&ring), uri).await;
        let value: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
        let entries = value["entries"].as_array().expect("entries array");
        assert_eq!(entries.len(), 20, "{uri}");
        assert_eq!(entries[0]["id"], "e5", "{uri}");
        // 第二条起带 diff（与上一条逐段比较）
        assert!(entries[1]["diff"].is_object(), "{uri}");
    }
}

#[tokio::test]
async fn prompt_rejects_zero_as_one_not_as_the_default() {
    let ring = Arc::new(TraceRing::new());
    ring.begin_session("s1", "trace-1");
    ring.record_prompt(prompt_entry("e1"));
    ring.record_prompt(prompt_entry("e2"));
    let (_, _, body) = get(app(&ring), "/diagnostics/prompt?limit=0").await;
    let value: serde_json::Value = serde_json::from_str(&body).expect("valid JSON");
    let entries = value["entries"].as_array().expect("entries array");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0]["id"], "e2");
}
