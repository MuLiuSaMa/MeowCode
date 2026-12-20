//! `POST /session/abort` 的契约（↔ `src/server/server.ts:3347-3362`）。
//!
//! Node 的三条分支：空 `sessionId` → 400、找不到 runtime → 404、命中 → 200 `{ success: true }`。
//! 中止本身由回合线程轮询同一份旗标生效，所以这里断言「旗标被置位」就够，不需要起真回合。

use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use meow_server::routes_prompt;
use meow_server::turn_host::AbortFlag;
use meow_server::{App, build};
use tower::ServiceExt;

const TOKEN: &str = "session-write-test";

fn app() -> (App, PathBuf) {
    // 并行用例可能在同一纳秒取到同一个时间戳（Windows 时钟粒度 ~100ns），再叠一个进程内自增
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let root = std::env::temp_dir().join(format!(
        "meow-session-write-{}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
    ));
    std::fs::create_dir_all(root.join("sessions")).expect("sessions dir");
    std::fs::create_dir_all(root.join("workspace")).expect("workspace dir");
    let app = build(&Config {
        token: TOKEN.to_owned(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: "1.7.0".to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.clone(),
    });
    (app, root)
}

async fn post(app: &App, body: Option<&str>) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/session/abort")
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"));
    let bytes = match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            body.as_bytes().to_vec()
        }
        None => Vec::new(),
    };
    let response = app
        .router
        .clone()
        .oneshot(builder.body(Body::from(bytes)).unwrap())
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn aborting_a_known_session_sets_its_flag() {
    let (app, root) = app();
    let flag = AbortFlag::new();
    routes_prompt::register_abort("session-1", flag.clone());
    assert!(!flag.is_aborted());

    let (status, body) = post(&app, Some(r#"{"sessionId":"session-1"}"#)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"success":true}"#);
    assert!(flag.is_aborted());

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn an_empty_session_id_is_a_bad_request() {
    let (app, root) = app();
    let (status, body) = post(&app, Some(r#"{"sessionId":"  "}"#)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"invalid_request","message":"sessionId must be a non-empty string"}}"#
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn an_unknown_session_is_not_found() {
    let (app, root) = app();
    let (status, body) = post(&app, Some(r#"{"sessionId":"missing"}"#)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body,
        r#"{"error":{"code":"session_not_found","message":"That session is not running."}}"#
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn without_a_session_id_and_without_state_json_there_is_nothing_to_abort() {
    let (app, root) = app();
    let (status, body) = post(&app, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body,
        r#"{"error":{"code":"session_not_found","message":"That session is not running."}}"#
    );
    let _ = std::fs::remove_dir_all(root);
}

// ---------------------------------------------------------------------------
// PUT /session/title
// ---------------------------------------------------------------------------

async fn put_title(app: &App, body: &str) -> (StatusCode, String) {
    let response = app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri("/session/title")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// 造一条会话 + 指向它的 `state.json`（`lastSessionFile`），返回会话文件路径。
fn seed_current_session(app: &App, root: &std::path::Path, title: &str) -> PathBuf {
    let sessions_dir = root.join("sessions");
    let file = sessions_dir.join("current.jsonl");
    let mut store = meow_session::SessionStore::create(
        &file,
        &root.join("workspace").to_string_lossy(),
        &meow_session::CreateOptions::default(),
    )
    .expect("create session");
    store.append_title(title).expect("seed title");
    store.flush().expect("flush");
    store.close().expect("close");
    let state = meow_store::session_state::SessionStateStore::new(&sessions_dir);
    state
        .remember_active_session(&file)
        .expect("write state.json");
    let _ = app;
    file
}

#[tokio::test]
async fn renaming_the_current_session_appends_a_title_and_broadcasts_it() {
    let (app, root) = app();
    let file = seed_current_session(&app, &root, "Old title");

    let (status, body) = put_title(&app, r#"{"title":"  New title  "}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"title":"New title"}"#);

    let mut store = meow_session::SessionStore::load(&file).expect("load session");
    let last_title = store
        .entries()
        .iter()
        .rev()
        .find(|entry| {
            entry
                .get("type")
                .and_then(|kind| kind.as_string())
                .is_some()
        })
        .and_then(|entry| entry.get("title").and_then(|title| title.as_string()))
        .map(|title| title.to_string_lossy())
        .expect("a title entry");
    assert_eq!(last_title, "New title");
    let _ = store.close();

    let subscription = app.state.inner.events.subscribe();
    let saw_event = subscription
        .replay
        .iter()
        .any(|frame| frame.frame.as_ref().contains("\"type\":\"session_title\""));
    assert!(saw_event, "session_title must be broadcast");

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn an_empty_title_is_rejected_with_the_node_message() {
    let (app, root) = app();
    seed_current_session(&app, &root, "Old title");
    let (status, body) = put_title(&app, r#"{"title":"   "}"#).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        r#"{"error":{"code":"internal","message":"Title must not be empty."}}"#
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn titles_are_clipped_at_one_hundred_utf16_units() {
    let (app, root) = app();
    seed_current_session(&app, &root, "Old title");
    let long = "字".repeat(150);
    let (status, body) = put_title(&app, &format!(r#"{{"title":"{long}"}}"#)).await;
    assert_eq!(status, StatusCode::OK);
    let expected = format!(r#"{{"title":"{}"}}"#, "字".repeat(100));
    assert_eq!(body, expected);
    let _ = std::fs::remove_dir_all(root);
}

// ---------------------------------------------------------------------------
// 第二批：用例表 + Node 录制的逐字节比对
// ---------------------------------------------------------------------------

mod contract {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use http_body_util::BodyExt;
    use meow_server::build;
    use meow_server::config::Config;
    use serde::Deserialize;
    use serde_json::{Map, Value};
    use tower::ServiceExt;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/session-write");

    #[derive(Deserialize)]
    struct CaseTable {
        token: String,
        #[serde(rename = "rootPlaceholder")]
        root_placeholder: String,
        cases: Vec<Case>,
    }

    #[derive(Deserialize)]
    struct Case {
        name: String,
        method: String,
        path: String,
        #[serde(default)]
        body: Option<Value>,
        #[serde(default)]
        tree: Map<String, Value>,
        expect: Expect,
    }

    #[derive(Deserialize)]
    struct Expect {
        status: u16,
        #[serde(rename = "contentType")]
        content_type: Option<String>,
        #[serde(rename = "cacheControl")]
        cache_control: Option<String>,
        #[serde(rename = "bodyText")]
        body_text: String,
        tree: BTreeMap<String, String>,
    }

    fn table() -> CaseTable {
        let path = Path::new(FIXTURES).join("cases.json");
        let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!(
                "{} is missing ({error}): run `node scripts/rust-session-write-contract.mjs record`",
                path.display()
            )
        });
        serde_json::from_str(&text).expect("cases.json must parse")
    }

    /// 用例专属的临时根目录（长度不必与录制端一致：两边都把根换回占位符）。
    fn temp_root(name: &str) -> PathBuf {
        const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for byte in name.bytes().chain(std::process::id().to_string().bytes()) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        let suffix: String = (0..6)
            .map(|index| ALPHABET[((hash >> (index * 8)) as usize) % ALPHABET.len()] as char)
            .collect();
        let root = std::env::temp_dir().join(format!("meow-session-write-{suffix}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sessions")).unwrap();
        std::fs::create_dir_all(root.join("workspace")).unwrap();
        root
    }

    /// JSON 字符串里的根目录：Windows 反斜杠要转义后再写进 `.jsonl`。
    fn json_root(root: &Path) -> String {
        root.to_string_lossy().replace('\\', "\\\\")
    }

    fn materialize(root: &Path, tree: &Map<String, Value>, placeholder: &str) {
        let escaped = json_root(root);
        for (relative, content) in tree {
            let Some(text) = content.as_str() else {
                panic!("tree values must be strings");
            };
            let target = root.join(relative);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(&target, text.replace(placeholder, &escaped)).unwrap();
        }
    }

    fn substitute(value: &mut Value, placeholder: &str, root: &str) {
        match value {
            Value::String(text) => {
                if text.contains(placeholder) {
                    *text = text.replace(placeholder, root);
                }
            }
            Value::Array(items) => items
                .iter_mut()
                .for_each(|item| substitute(item, placeholder, root)),
            Value::Object(map) => map
                .iter_mut()
                .for_each(|(_, item)| substitute(item, placeholder, root)),
            _ => {}
        }
    }

    fn app(root: &Path, token: &str) -> meow_server::App {
        build(&Config {
            token: token.to_owned(),
            port: 0,
            sessions_dir: root.join("sessions"),
            version: "1.7.0".to_owned(),
            workspace: root.join("workspace"),
            home_dir: root.to_path_buf(),
        })
    }

    async fn call(
        app: &meow_server::App,
        method: &str,
        path: &str,
        token: &str,
        body: Option<Vec<u8>>,
    ) -> (StatusCode, Option<String>, Option<String>, String) {
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let bytes = match body {
            Some(bytes) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                bytes
            }
            None => Vec::new(),
        };
        let response = app
            .router
            .clone()
            .oneshot(builder.body(Body::from(bytes)).unwrap())
            .await
            .expect("router responds");
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|value| value.to_str().unwrap().to_owned());
        let cache_control = response
            .headers()
            .get(header::CACHE_CONTROL)
            .map(|value| value.to_str().unwrap().to_owned());
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body collects")
            .to_bytes();
        (
            status,
            content_type,
            cache_control,
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    }

    // ---- 归一化（与 `scripts/rust-session-write-contract.mjs` 同一份规格） ----

    fn sanitize_cwd(cwd: &str) -> String {
        let bytes = cwd.as_bytes();
        let stripped = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            let rest = if bytes.len() >= 3 && bytes[2] == b'\\' {
                &cwd[3..]
            } else {
                &cwd[2..]
            };
            format!("{}-{}", &cwd[..1], rest)
        } else {
            cwd.to_owned()
        };
        let mut out = String::new();
        let mut pending_dash = false;
        for character in stripped.chars() {
            let replace = meow_store::js::is_js_space(character)
                || matches!(
                    character,
                    '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
                );
            if replace {
                if !pending_dash {
                    out.push('-');
                    pending_dash = true;
                }
            } else {
                out.push(character);
                pending_dash = false;
            }
        }
        out.trim_matches('-').to_owned()
    }

    fn digits(text: &str, start: usize, count: usize) -> bool {
        text.get(start..start + count)
            .is_some_and(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
    }

    /// `\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z`
    fn iso_len(text: &str, index: usize) -> Option<usize> {
        const LEN: usize = 24;
        let part = text.get(index..index + LEN)?;
        if !digits(part, 0, 4)
            || &part[4..5] != "-"
            || !digits(part, 5, 2)
            || &part[7..8] != "-"
            || !digits(part, 8, 2)
            || &part[10..11] != "T"
            || !digits(part, 11, 2)
            || &part[13..14] != ":"
            || !digits(part, 14, 2)
            || &part[16..17] != ":"
            || !digits(part, 17, 2)
            || &part[19..20] != "."
            || !digits(part, 20, 3)
            || &part[23..24] != "Z"
        {
            return None;
        }
        Some(LEN)
    }

    /// `\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}-\d{3}Z`（会话文件名前缀）
    fn stamp_len(text: &str, index: usize) -> Option<usize> {
        const LEN: usize = 24;
        let part = text.get(index..index + LEN)?;
        if !digits(part, 0, 4)
            || &part[4..5] != "-"
            || !digits(part, 5, 2)
            || &part[7..8] != "-"
            || !digits(part, 8, 2)
            || &part[10..11] != "T"
            || !digits(part, 11, 2)
            || &part[13..14] != "-"
            || !digits(part, 14, 2)
            || &part[16..17] != "-"
            || !digits(part, 17, 2)
            || &part[19..20] != "-"
            || !digits(part, 20, 3)
            || &part[23..24] != "Z"
        {
            return None;
        }
        Some(LEN)
    }

    fn hex_at(text: &str, start: usize, count: usize) -> bool {
        text.get(start..start + count)
            .is_some_and(|part| part.bytes().all(|byte| byte.is_ascii_hexdigit()))
    }

    fn uuid_len(text: &str, index: usize) -> Option<usize> {
        const LEN: usize = 36;
        let part = text.get(index..index + LEN)?;
        let shape = [8usize, 4, 4, 4, 12];
        let mut at = 0usize;
        for (position, width) in shape.iter().enumerate() {
            if !hex_at(part, at, *width) {
                return None;
            }
            at += width;
            if position + 1 < shape.len() {
                if part.as_bytes().get(at) != Some(&b'-') {
                    return None;
                }
                at += 1;
            }
        }
        Some(LEN)
    }

    fn replace_pattern(
        text: &str,
        find: impl Fn(&str, usize) -> Option<usize>,
        replacement: &str,
    ) -> String {
        let mut out = String::with_capacity(text.len());
        let mut index = 0usize;
        while index < text.len() {
            if let Some(length) = find(text, index) {
                out.push_str(replacement);
                index += length;
                continue;
            }
            let character = text[index..].chars().next().unwrap();
            out.push(character);
            index += character.len_utf8();
        }
        out
    }

    fn replace_entry_id(text: &str, key: &str) -> String {
        let needle = format!("\"{key}\":\"");
        let mut out = String::with_capacity(text.len());
        let mut index = 0usize;
        while index < text.len() {
            if text[index..].starts_with(&needle) && hex_at(text, index + needle.len(), 16) {
                let after = index + needle.len() + 16;
                if text[after..].starts_with('"') {
                    out.push_str(&format!("\"{key}\":\"<entry-id>\""));
                    index = after + 1;
                    continue;
                }
            }
            let character = text[index..].chars().next().unwrap();
            out.push(character);
            index += character.len_utf8();
        }
        out
    }

    fn normalize(text: &str, root: &Path, placeholder: &str) -> String {
        let root = root.to_string_lossy();
        let json_root = root.replace('\\', "\\\\");
        let mut out = text
            .replace(&json_root, placeholder)
            .replace(&*root, placeholder);
        out = out.replace(&sanitize_cwd(&root), placeholder);
        out = replace_pattern(&out, stamp_len, "<stamp>");
        out = replace_pattern(&out, iso_len, "<timestamp>");
        out = replace_pattern(&out, uuid_len, "<uuid>");
        out = replace_entry_id(&out, "id");
        out = replace_entry_id(&out, "parentId");
        out
    }

    fn read_tree(root: &Path) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        walk(&root.join("sessions"), "sessions", &mut out);
        out.remove("sessions/index.json");
        out
    }

    fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, String>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.filter_map(Result::ok) {
            let relative = format!("{prefix}/{}", entry.file_name().to_string_lossy());
            let path = entry.path();
            if path.is_dir() {
                walk(&path, &relative, out);
            } else {
                let text = std::fs::read(&path)
                    .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                    .unwrap_or_else(|_| "<binary>".to_owned());
                out.insert(relative, text);
            }
        }
    }

    fn first_difference(expected: &str, actual: &str) -> String {
        let expected_bytes = expected.as_bytes();
        let actual_bytes = actual.as_bytes();
        let shared = expected_bytes.len().min(actual_bytes.len());
        let mut offset = 0usize;
        while offset < shared && expected_bytes[offset] == actual_bytes[offset] {
            offset += 1;
        }
        if offset == expected_bytes.len() && offset == actual_bytes.len() {
            return String::new();
        }
        let from = offset.saturating_sub(120);
        format!(
            "first difference at byte {offset} (expected {} bytes, got {} bytes)\n  expected …{}…\n  actual   …{}…",
            expected_bytes.len(),
            actual_bytes.len(),
            String::from_utf8_lossy(
                &expected_bytes[from..(offset + 120).min(expected_bytes.len())]
            ),
            String::from_utf8_lossy(&actual_bytes[from..(offset + 120).min(actual_bytes.len())])
        )
    }

    #[tokio::test]
    async fn every_recorded_session_write_case_matches_byte_for_byte() {
        let table = table();
        let mut failures = Vec::new();
        for case in &table.cases {
            let root = temp_root(&case.name);
            materialize(&root, &case.tree, &table.root_placeholder);
            let app = app(&root, &table.token);
            let body = case.body.as_ref().map(|value| {
                let mut value = value.clone();
                substitute(&mut value, &table.root_placeholder, &root.to_string_lossy());
                serde_json::to_vec(&value).unwrap()
            });
            let (status, content_type, cache_control, text) =
                call(&app, &case.method, &case.path, &table.token, body).await;
            let actual = normalize(&text, &root, &table.root_placeholder);
            let mut problems = Vec::new();
            if status.as_u16() != case.expect.status {
                problems.push(format!(
                    "status: expected {}, got {}",
                    case.expect.status,
                    status.as_u16()
                ));
            }
            if content_type != case.expect.content_type {
                problems.push(format!(
                    "content-type: expected {:?}, got {content_type:?}",
                    case.expect.content_type
                ));
            }
            if cache_control != case.expect.cache_control {
                problems.push(format!(
                    "cache-control: expected {:?}, got {cache_control:?}",
                    case.expect.cache_control
                ));
            }
            let difference = first_difference(&case.expect.body_text, &actual);
            if !difference.is_empty() {
                problems.push(format!("body: {difference}"));
            }
            let tree: BTreeMap<String, String> = read_tree(&root)
                .into_iter()
                .map(|(key, value)| {
                    (
                        normalize(&key, &root, &table.root_placeholder),
                        normalize(&value, &root, &table.root_placeholder),
                    )
                })
                .collect();
            if tree != case.expect.tree {
                let keys: Vec<String> = tree
                    .keys()
                    .chain(case.expect.tree.keys())
                    .cloned()
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect();
                for key in keys {
                    let want = case.expect.tree.get(&key);
                    let got = tree.get(&key);
                    if want != got {
                        problems.push(format!(
                            "tree {key}:\n  expected {want:?}\n  actual   {got:?}"
                        ));
                    }
                }
            }
            let _ = std::fs::remove_dir_all(&root);
            if !problems.is_empty() {
                failures.push(format!("{}:\n  {}", case.name, problems.join("\n  ")));
            }
        }
        assert!(
            failures.is_empty(),
            "{} of {} session-write cases drifted:\n\n{}",
            failures.len(),
            table.cases.len(),
            failures.join("\n\n")
        );
    }
}

/// `POST /session/steer` 与 `POST /session/recovered/discard` 的契约。
///
/// 用例来自 `fixtures/subagents/cases.json`（`scripts/rust-subagents-contract.mjs record`
/// 的真实 Node 录制），只跑 `steer.*` / `discard.*`；子 Agent 路由的用例在
/// `tests/subagents.rs`。两条都只依赖 `state.json` 指向的会话文件，响应体与请求后的
/// `sessions/state.json` + `sessions/parent.jsonl` 逐字节比对。
mod steer_and_discard {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use axum::body::Body;
    use axum::http::{HeaderMap, Request, StatusCode, header};
    use http_body_util::BodyExt;
    use meow_server::config::Config;
    use meow_server::{App, build};
    use serde::Deserialize;
    use serde_json::Value;
    use tower::ServiceExt;

    const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/subagents");

    static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct CaseTable {
        token: String,
        root_placeholder: String,
        cases: Vec<Case>,
    }

    #[derive(Deserialize)]
    struct Case {
        name: String,
        request: RequestFixture,
        #[serde(default)]
        seed: BTreeMap<String, String>,
        expect: Expectation,
    }

    #[derive(Deserialize)]
    struct RequestFixture {
        method: String,
        path: String,
        #[serde(default)]
        body: Option<Value>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Expectation {
        status: u16,
        content_type: Option<String>,
        cache_control: Option<String>,
        body_text: String,
        #[serde(default)]
        tree: BTreeMap<String, String>,
    }

    fn load_table() -> CaseTable {
        let path = Path::new(FIXTURES).join("cases.json");
        let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!(
                "{} is missing ({error}): run `node scripts/rust-subagents-contract.mjs record`",
                path.display()
            )
        });
        serde_json::from_str(&text).expect("cases.json must parse")
    }

    fn temp_root(name: &str) -> PathBuf {
        let suffix = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "meow-steer-discard-{name}-{}-{suffix}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn materialize(text: &str, root: &Path) -> String {
        text.replace("<root>", &root.to_string_lossy().replace('\\', "/"))
    }

    fn normalize_text(text: &str, root: &Path) -> String {
        let root_text = root.to_string_lossy();
        let quoted = serde_json::to_string(root_text.as_ref()).unwrap_or_default();
        let json_root = quoted.trim_matches('"');
        let forward = root_text.replace('\\', "/");
        let mut out = text.replace(json_root, "<root>");
        out = out.replace(&forward, "<root>");
        out = out.replace(root_text.as_ref(), "<root>");
        out.replace("\\\\", "/")
    }

    fn replace_field(line: &str, key: &str, placeholder: &str) -> String {
        let needle = format!("\"{key}\":\"");
        let Some(start) = line.find(&needle) else {
            return line.to_owned();
        };
        let value_start = start + needle.len();
        let Some(end) = line[value_start..].find('"') else {
            return line.to_owned();
        };
        format!(
            "{}{}{}",
            &line[..value_start],
            placeholder,
            &line[value_start + end..]
        )
    }

    fn normalize_removal_line(line: &str) -> String {
        if !line.contains("\"type\":\"queued_prompt_removed\"") {
            return line.to_owned();
        }
        let line = replace_field(line, "id", "<id>");
        replace_field(&line, "timestamp", "<timestamp>")
    }

    fn normalize_tree_text(text: &str, root: &Path) -> String {
        normalize_text(text, root)
            .split('\n')
            .map(normalize_removal_line)
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn read_tree(root: &Path) -> BTreeMap<String, String> {
        ["sessions/state.json", "sessions/parent.jsonl"]
            .into_iter()
            .filter_map(|relative| {
                std::fs::read_to_string(root.join(relative))
                    .ok()
                    .map(|content| (relative.to_owned(), normalize_tree_text(&content, root)))
            })
            .collect()
    }

    fn assert_header(
        name: &str,
        headers: &HeaderMap,
        key: header::HeaderName,
        expected: Option<&str>,
    ) {
        let actual = headers.get(&key).and_then(|value| value.to_str().ok());
        assert_eq!(actual, expected, "{name}: {key} header");
    }

    fn covered(name: &str) -> bool {
        name.starts_with("steer.") || name.starts_with("discard.")
    }

    async fn run_case(
        table: &CaseTable,
        case: &Case,
        root: &Path,
    ) -> (StatusCode, HeaderMap, String) {
        for (relative, content) in &case.seed {
            let target = root.join(relative);
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(&target, materialize(content, root)).unwrap();
        }
        let app: App = build(&Config {
            token: table.token.clone(),
            port: 0,
            sessions_dir: root.join("sessions"),
            version: "1.7.0".to_owned(),
            workspace: root.join("workspace"),
            home_dir: root.to_path_buf(),
        });
        let body = match &case.request.body {
            Some(value) => serde_json::to_vec(value).expect("body serializes"),
            None => Vec::new(),
        };
        let mut builder = Request::builder()
            .method(case.request.method.as_str())
            .uri(&case.request.path)
            .header(header::AUTHORIZATION, format!("Bearer {}", table.token));
        if case.request.body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let response = app
            .router
            .clone()
            .oneshot(builder.body(Body::from(body)).unwrap())
            .await
            .expect("router responds");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body collects")
            .to_bytes();
        (
            status,
            headers,
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    }

    #[tokio::test]
    async fn steer_and_discard_match_the_node_recording_byte_for_byte() {
        let table = load_table();
        assert_eq!(table.root_placeholder, "<root>");
        let mut saw_ok = false;
        let mut saw_conflict = false;
        let mut covered_cases = 0usize;

        for case in table.cases.iter().filter(|case| covered(&case.name)) {
            covered_cases += 1;
            let root = temp_root(&case.name.replace('.', "-"));
            let (status, headers, body) = run_case(&table, case, &root).await;
            assert_eq!(status.as_u16(), case.expect.status, "{}: status", case.name);
            saw_ok |= status == StatusCode::OK;
            saw_conflict |= status == StatusCode::CONFLICT;
            assert_header(
                &case.name,
                &headers,
                header::CONTENT_TYPE,
                case.expect.content_type.as_deref(),
            );
            assert_header(
                &case.name,
                &headers,
                header::CACHE_CONTROL,
                case.expect.cache_control.as_deref(),
            );
            assert_eq!(
                normalize_text(&body, &root),
                case.expect.body_text,
                "{}: response body drifted",
                case.name
            );
            let actual_tree = read_tree(&root);
            let _ = std::fs::remove_dir_all(&root);
            assert_eq!(actual_tree, case.expect.tree, "{}: tree drifted", case.name);
        }

        assert!(
            covered_cases >= 9,
            "cases.json covers too few steer/discard routes"
        );
        assert!(saw_ok, "cases.json has no 200 case");
        assert!(saw_conflict, "cases.json has no 409 case");
    }
}

// ---------------------------------------------------------------------------
// POST /session/new + worktree
// ---------------------------------------------------------------------------

async fn post_path(app: &App, path: &str, body: &str) -> (StatusCode, String) {
    let response = app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn git(repo: &std::path::Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .env("GIT_AUTHOR_NAME", "MeowCode")
        .env("GIT_AUTHOR_EMAIL", "contract@meowcode.invalid")
        .env("GIT_COMMITTER_NAME", "MeowCode")
        .env("GIT_COMMITTER_EMAIL", "contract@meowcode.invalid")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .expect("git starts");
    assert!(status.success(), "git {args:?} failed");
}

#[tokio::test]
async fn session_new_with_worktree_creates_branch_checkout_and_session_header() {
    let (app, root) = app();
    let workspace = root.join("workspace");
    git(&workspace, &["init", "-q", "-b", "main"]);
    std::fs::write(workspace.join("a.txt"), "hello\n").unwrap();
    git(&workspace, &["add", "-A"]);
    git(&workspace, &["commit", "-q", "-m", "init"]);
    // 主工作区脏：worktree 仍基于 HEAD，但响应要带 worktreeDirty
    std::fs::write(workspace.join("dirty.txt"), "dirty\n").unwrap();

    let body = serde_json::json!({
        "cwd": workspace.to_string_lossy(),
        "worktree": true,
    })
    .to_string();
    let (status, response) = post_path(&app, "/session/new", &body).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let payload: serde_json::Value = serde_json::from_str(&response).unwrap();
    let worktree = &payload["worktree"];
    let worktree_path = worktree["path"].as_str().expect("worktree path");
    assert_eq!(payload["cwd"], worktree_path, "{response}");
    assert_eq!(payload["messages"], serde_json::json!([]));
    assert_eq!(payload["worktreeDirty"], serde_json::json!(true));
    assert!(
        worktree["branch"]
            .as_str()
            .unwrap_or_default()
            .starts_with("meowcode/"),
        "{response}"
    );
    assert_eq!(
        payload.as_object().unwrap().keys().collect::<Vec<_>>(),
        vec![
            "id",
            "cwd",
            "filePath",
            "messages",
            "worktree",
            "worktreeDirty"
        ]
    );
    assert!(std::path::Path::new(worktree_path).join("a.txt").is_file());
    // 会话头里落着 worktree 元数据
    let session_path = std::path::PathBuf::from(payload["filePath"].as_str().unwrap());
    let content = std::fs::read_to_string(&session_path).unwrap();
    let header: serde_json::Value = serde_json::from_str(content.lines().next().unwrap()).unwrap();
    assert_eq!(header["cwd"], worktree_path);
    assert_eq!(&header["worktree"], worktree);

    // 非仓库：400 worktree_failed，不落新会话
    let other = root.join("not-a-repo");
    std::fs::create_dir_all(&other).unwrap();
    let before = std::fs::read_dir(root.join("sessions")).unwrap().count();
    let body = serde_json::json!({ "cwd": other.to_string_lossy(), "worktree": true }).to_string();
    let (status, response) = post_path(&app, "/session/new", &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
    let error: serde_json::Value = serde_json::from_str(&response).unwrap();
    assert_eq!(error["error"]["code"], "worktree_failed", "{response}");
    let after = std::fs::read_dir(root.join("sessions")).unwrap().count();
    assert_eq!(before, after, "worktree failure must not create a session");

    let _ = std::fs::remove_dir_all(root);
}
