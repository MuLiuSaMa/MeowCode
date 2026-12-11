//! `GET /agent-definitions` 的路由级契约测试：Rust 的响应必须与 Node 录制的**逐字节**相等。
//!
//! - 用例表与录制：`node scripts/rust-agent-definitions-contract.mjs record`
//!   → `meowcode-rs/fixtures/agent-definitions/cases.json`（每条用例都带 Node 真服务器的
//!   状态码、`content-type` / `cache-control` 原文与 `JSON.stringify(body)` 原文）；
//! - 这里走的是 `meow_server::build()` 的真实路由表：既验证 `/agent-definitions` 已挂上，
//!   也验证鉴权中间件与方法 / 路径不匹配时的 404 与 Node 同形。
//!
//! 比的是 `bodyText`——**序列化后的字符串**，不是 JSON 值相等。键序是契约：
//! `{ definitions, profiles, tools }`，角色条目与档位条目的字段顺序都照 Node 的对象字面量。
//! 头部逐字对齐 `sendJson()`：`application/json; charset=utf-8` + `cache-control: no-store`；
//! 录制里缺哪个键，Rust 这边也不许多写（`None` 分支）。
//!
//! 改了 Node 端的注册表、工具定义或这条路由时：先重新录制，再跑这里。还绿说明两边仍然一致。

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use serde::Deserialize;
use tower::ServiceExt;

const CASES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../fixtures/agent-definitions/cases.json"
);

#[derive(Deserialize)]
struct CaseTable {
    token: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    method: String,
    path: String,
    /// 不带 `Authorization`：录的是鉴权中间件在路由分支之前的 401。
    #[serde(default)]
    anonymous: bool,
    expect: Expectation,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Expectation {
    status: u16,
    content_type: Option<String>,
    cache_control: Option<String>,
    /// Node 的 `JSON.stringify(body)` 原文：比的是这个字符串本身。
    body_text: String,
}

fn load_table() -> CaseTable {
    let text = std::fs::read_to_string(CASES).expect(
        "meowcode-rs/fixtures/agent-definitions/cases.json is missing: \
         run `node scripts/rust-agent-definitions-contract.mjs record`",
    );
    serde_json::from_str(&text).expect("cases.json must parse")
}

/// 与 `lib.rs` 测试里的状态同形：临时目录里的空会话目录，不读写真实磁盘状态。
fn app(token: &str) -> Router {
    let root = std::env::temp_dir().join(format!(
        "meow-agent-definitions-contract-{}",
        std::process::id()
    ));
    meow_server::build(&Config {
        token: token.to_owned(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: "1.6.0".to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.join("home"),
    })
    .router
}

#[tokio::test]
async fn agent_definitions_matches_the_node_recording_byte_for_byte() {
    let table = load_table();
    // 空表不能静默通过
    assert!(!table.cases.is_empty(), "cases.json has no cases");
    let mut saw_ok = false;

    for case in &table.cases {
        let mut request = Request::builder()
            .method(case.method.as_str())
            .uri(&case.path);
        if !case.anonymous {
            request = request.header(header::AUTHORIZATION, format!("Bearer {}", table.token));
        }
        let response = app(&table.token)
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();

        assert_eq!(status.as_u16(), case.expect.status, "{}: status", case.name);
        saw_ok |= status == StatusCode::OK;
        assert_header(
            &case.name,
            "content-type",
            &headers,
            header::CONTENT_TYPE,
            case.expect.content_type.as_deref(),
        );
        assert_header(
            &case.name,
            "cache-control",
            &headers,
            header::CACHE_CONTROL,
            case.expect.cache_control.as_deref(),
        );
        assert_body(&case.name, &case.expect.body_text, bytes.as_ref());
    }

    // 录制里必须至少有一条 200：否则总在比 401 / 404，载荷漂移会被漏掉
    assert!(saw_ok, "cases.json has no 200 case");
}

/// 录制里有就逐字相等，没有就断言不存在（多写一个头部同样是偏差）。
fn assert_header(
    name: &str,
    label: &str,
    headers: &HeaderMap,
    key: HeaderName,
    expected: Option<&str>,
) {
    match expected {
        Some(expected) => {
            let actual = headers
                .get(&key)
                .unwrap_or_else(|| panic!("{name}: missing {label}"))
                .to_str()
                .unwrap();
            assert_eq!(actual, expected, "{name}: {label}");
        }
        None => assert!(headers.get(&key).is_none(), "{name}: unexpected {label}"),
    }
}

/// 逐字节比对；失败时报首个差异位置与两端上下文。
fn assert_body(name: &str, expected: &str, actual: &[u8]) {
    let expected = expected.as_bytes();
    if expected == actual {
        return;
    }
    let shared = expected.len().min(actual.len());
    let offset = expected
        .iter()
        .zip(actual)
        .position(|(left, right)| left != right)
        .unwrap_or(shared);
    let window = |bytes: &[u8]| {
        let start = offset.saturating_sub(60);
        let end = (offset + 60).min(bytes.len());
        String::from_utf8_lossy(&bytes[start..end]).into_owned()
    };
    panic!(
        "{name}: body differs at byte {offset} (expected {} bytes, got {})\n  expected …{}…\n  actual   …{}…",
        expected.len(),
        actual.len(),
        window(expected),
        window(actual),
    );
}
