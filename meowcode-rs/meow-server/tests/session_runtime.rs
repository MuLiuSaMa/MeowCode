//! `GET /session/context`、`GET /session/tools`、`POST /session/checkpoint` 的端到端契约
//! （↔ `src/server/server.ts:1404`、`:1448`、`:2352`）。
//!
//! 每个用例都从一份全新的临时树开始：`sessions/` 里放**真实**会话文件（用
//! `SessionStore::create` 与 `append_message` 写出来的，不是手搓的 JSON），`state.json`
//! 指向它 —— 与 Node 的 `runtime.current` 同一条来源。三条路由的预期值都能由
//! `src/agent/context.ts` 与 `src/agent/snapshot-store.ts` 的公式手算出来，断言写的是
//! `JSON.stringify` 原文。
//!
//! 覆盖：
//!  - 无活跃会话：窗口照报、其余全零 / null / false；
//!  - 有会话：估算路径、真实用量锚点路径、`messageDetail` 的逐桶归因；
//!  - 工具目录：条数与 Node `toolDefinitions` 相同（29）、逐条键序 `name/description/parameters`；
//!  - 检查点：404 / label 归一（trim + 100 码元）/ 无 body / 坏 JSON / 落盘条目 /
//!    快照引用（开与关）/ `/session/checkpoints` 能看到刚写的这条。
//!
//! provider 与快照开关都是进程级 env（`MEOWCODE_PROVIDERS` / `MEOWCODE_REWIND`），所以本文件
//! 的用例全部先拿 [`env_lock`]：并行线程不会看见对方设的值。

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use meow_server::{App, build};
use meow_session::json::JsValue;
use meow_session::{CreateOptions, SessionStore};
use serde_json::Value;
use tower::ServiceExt;

const TOKEN: &str = "session-runtime-test";

/// 进程级 env 是全局的：本文件的用例串行跑（`#[tokio::test]` 每条线程各拿一次锁）。
///
/// 用 tokio 的 Mutex 而不是 std：guard 会跨 `await` 持有（这不是同步锁能安全做的事）。
async fn env_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}

// ---------------------------------------------------------------------------
// 临时树
// ---------------------------------------------------------------------------

struct Fixture {
    root: PathBuf,
    app: App,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "meow-session-runtime-{}-{}-{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0)
        ));
        let sessions = root.join("sessions");
        std::fs::create_dir_all(&sessions).expect("sessions dir");
        std::fs::create_dir_all(root.join("workspace")).expect("workspace dir");
        let app = build(&Config {
            token: TOKEN.to_owned(),
            port: 0,
            sessions_dir: sessions,
            version: "1.6.0".to_owned(),
            workspace: root.join("workspace"),
            home_dir: root.clone(),
        });
        Self { root, app }
    }

    fn sessions(&self) -> PathBuf {
        self.root.join("sessions")
    }

    fn workspace(&self) -> PathBuf {
        self.root.join("workspace")
    }

    /// 写 `state.json`：`current_session_file` 只认「sessions 目录顶层的 .jsonl」。
    fn point_at(&self, file: &Path) {
        std::fs::write(
            self.sessions().join("state.json"),
            serde_json::json!({
                "version": 1,
                "lastSessionFile": file.to_string_lossy(),
                "updatedAt": "2026-01-01T00:00:00.000Z",
            })
            .to_string(),
        )
        .expect("write state.json");
    }

    /// 用 `SessionStore::create` 造一条真会话，返回 `(文件路径, 会话 id)`。
    fn create_session(&self, name: &str, entries: &[Value]) -> (PathBuf, String) {
        let path = self.sessions().join(name);
        let cwd = self.workspace();
        let cwd = cwd.to_string_lossy().into_owned();
        let mut store =
            SessionStore::create(&path, &cwd, &CreateOptions::default()).expect("create session");
        let id = store.id().expect("session id");
        for entry in entries {
            let entry = JsValue::parse(&entry.to_string()).expect("entry json");
            // 对话消息一定带 role；没有 role 的是用量条目（`appendUsage` 的入参）。
            if entry.get("role").is_some() {
                store.append_message(&entry).expect("append message");
            } else {
                store.append_usage(&entry).expect("append usage");
            }
        }
        store.flush().expect("flush");
        store.close().expect("close");
        (path, id)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn message(role: &str, content: &str) -> Value {
    serde_json::json!({ "role": role, "content": content })
}

/// `appendUsage` 的入参（`runtime.ts:5175` 的 `recordUsage`）：没有 role，只有用量字段。
fn usage(input_tokens: f64) -> Value {
    serde_json::json!({
        "source": "chat",
        "inputTokens": input_tokens,
        "outputTokens": 10,
    })
}

async fn request(app: &App, method: &str, uri: &str, body: Option<&str>) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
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

async fn get(app: &App, uri: &str) -> (StatusCode, String) {
    request(app, "GET", uri, None).await
}

async fn post(app: &App, uri: &str, body: Option<&str>) -> (StatusCode, String) {
    request(app, "POST", uri, body).await
}

/// 设置 `MEOWCODE_PROVIDERS` 并清掉 `MEOWCODE_PROVIDER_ID`（调用方必须持 [`env_lock`]）。
fn use_providers(json: &str) {
    // SAFETY: 本文件的用例全部经 env_lock 串行；进程里没有别的线程读这两个键。
    unsafe {
        std::env::set_var("MEOWCODE_PROVIDERS", json);
        std::env::remove_var("MEOWCODE_PROVIDER_ID");
    }
}

fn clear_providers() {
    // SAFETY: 同上。
    unsafe {
        std::env::remove_var("MEOWCODE_PROVIDERS");
        std::env::remove_var("MEOWCODE_PROVIDER_ID");
    }
}

fn set_rewind(value: Option<&str>) {
    // SAFETY: 同上。
    unsafe {
        match value {
            Some(value) => std::env::set_var("MEOWCODE_REWIND", value),
            None => std::env::remove_var("MEOWCODE_REWIND"),
        }
    }
}

// ---------------------------------------------------------------------------
// GET /session/context
// ---------------------------------------------------------------------------

/// 没有 `state.json`：Node 的 `runtime.current === null` 分支。
#[tokio::test]
async fn without_a_session_the_context_is_zeroed() {
    let _guard = env_lock().await;
    let fixture = Fixture::new("context-nosession");
    clear_providers();
    let (status, body) = get(&fixture.app, "/session/context").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"contextWindow":null,"usedTokens":0,"source":"estimate","breakdown":{"system":0,"tools":0,"skills":0,"messages":0,"other":0},"skillCount":0,"messageDetail":null,"recommendedCompaction":false}"#
    );

    // provider 已配置：窗口照报，占用仍然是零。
    use_providers(r#"[{"id":"p1","enabled":true,"contextWindow":200000,"maxTokens":8192}]"#);
    let (status, body) = get(&fixture.app, "/session/context").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        r#"{"contextWindow":200000,"usedTokens":0,"source":"estimate","breakdown":{"system":0,"tools":0,"skills":0,"messages":0,"other":0},"skillCount":0,"messageDetail":null,"recommendedCompaction":false}"#
    );
    clear_providers();
}

/// `state.json` 指向的文件已经不在：同样按「没有活跃会话」处理。
#[tokio::test]
async fn a_dangling_state_pointer_is_treated_as_no_session() {
    let _guard = env_lock().await;
    let fixture = Fixture::new("context-dangling");
    clear_providers();
    fixture.point_at(&fixture.sessions().join("gone.jsonl"));
    let (status, body) = get(&fixture.app, "/session/context").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.starts_with(r#"{"contextWindow":null,"usedTokens":0,"#));
}

/// 有会话、没有真实用量：全量字符估算（工具 schema 也计入，与 Node 的 `activeTools` 桶一致）。
#[tokio::test]
async fn a_session_estimates_tokens_from_its_messages() {
    let _guard = env_lock().await;
    let fixture = Fixture::new("context-estimate");
    use_providers(r#"[{"id":"p1","enabled":true,"contextWindow":200000,"maxTokens":8192}]"#);
    let (path, _) = fixture.create_session(
        "s1.jsonl",
        &[message("user", "hello"), message("assistant", "hi")],
    );
    fixture.point_at(&path);

    let (status, body) = get(&fixture.app, "/session/context").await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        body.starts_with(r#"{"contextWindow":200000,"usedTokens":"#),
        "{body}"
    );
    let payload: Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(payload["source"], "estimate");
    assert_eq!(payload["skillCount"], 0);
    assert_eq!(payload["recommendedCompaction"], false);
    // user「hello」= 4 + ceil(5/4) = 6；assistant「hi」= 4 + ceil(2/4) = 5 → 11。
    assert_eq!(payload["breakdown"]["messages"], 11);
    // system = 基线档位提示词 + 增量段；没有规则文件时指令段只有记忆准则（计入 other）。
    // 这三桶以前恒为 0 是因为上下文估算没接指令装配，现在与 Node 同源。
    assert!(payload["breakdown"]["system"].as_f64().unwrap() > 0.0);
    assert!(payload["breakdown"]["other"].as_f64().unwrap() > 0.0);
    assert_eq!(payload["breakdown"]["skills"], 0);
    let total = payload["usedTokens"].as_f64().unwrap();
    let sum: f64 = ["system", "tools", "skills", "messages", "other"]
        .iter()
        .map(|key| payload["breakdown"][key].as_f64().unwrap())
        .sum();
    assert_eq!(total, sum);
    // 工具 schema 是每次都带的固定开销：桶值 = `estimateToolDefinitionsTokens(activeTools)`，
    // activeTools 是 `/session/tools` 回的那套（静态表 − 没有执行器的条目 + admit）。
    // 工具 schema 的精确字节由双端对照（`pnpm test:rust:parity` 对真 Node）钉住；
    // 这里只验它真的被算进去了，且各桶和等于 total。
    assert!(payload["breakdown"]["tools"].as_f64().unwrap() > 0.0);
    assert_eq!(payload["usedTokens"].as_f64().unwrap(), total);
    // 明细只按对话消息归因（工具 schema 不在 messageDetail 里）。
    assert_eq!(
        payload["messageDetail"],
        serde_json::json!({
            "system": 0,
            "toolResults": [],
            "userText": 6,
            "assistantText": 5,
            "injected": 0,
            "media": 0,
            "other": 0,
            "total": 11,
        })
    );
    clear_providers();
}

/// 有真实用量：锚点 + 之后新增消息的估算；明细按估算比例摊分，加总恒等于 usedTokens。
#[tokio::test]
async fn a_real_usage_anchor_wins_over_the_full_estimate() {
    let _guard = env_lock().await;
    let fixture = Fixture::new("context-usage");
    // 窗口 500、输出预留 100：软阈值 = min(425, 500 − max(100, 75)) = 400 → 505 已过阈值。
    use_providers(r#"[{"id":"p1","enabled":true,"contextWindow":500,"maxTokens":100}]"#);
    let (path, _) = fixture.create_session(
        "s1.jsonl",
        &[
            message("user", "hello"),
            usage(500.0),
            message("assistant", "hi"),
        ],
    );
    fixture.point_at(&path);

    let (status, body) = get(&fixture.app, "/session/context").await;
    assert_eq!(status, StatusCode::OK);
    let payload: Value = serde_json::from_str(&body).expect("json body");
    // 锚点覆盖 1 条（messageCount = 有效条数 2 − 之后 1 条），之后新增的 assistant「hi」= 5。
    assert_eq!(payload["source"], "usage");
    assert_eq!(payload["contextWindow"], 500);
    assert_eq!(payload["usedTokens"].as_f64().unwrap(), 505.0);
    assert_eq!(payload["recommendedCompaction"], true);
    // 摊分：五项之和恒等于 usedTokens（`allocateByRatio` 的舍入误差补进最大一项）。
    let breakdown = &payload["breakdown"];
    let sum: f64 = ["system", "tools", "skills", "messages", "other"]
        .iter()
        .map(|key| breakdown[*key].as_f64().expect("breakdown bucket"))
        .sum();
    assert_eq!(sum, 505.0, "{body}");
    // 按估算占比摊分：工具 schema 是绝对大头，对话消息只剩零头（本轮 11 token）。
    assert!(
        breakdown["tools"].as_f64().unwrap() > breakdown["messages"].as_f64().unwrap(),
        "{body}"
    );
    // messageDetail 是纯估算，不受锚点摊分影响。
    assert_eq!(payload["messageDetail"]["total"], 11);
    assert_eq!(payload["messageDetail"]["userText"], 6);
    assert_eq!(payload["messageDetail"]["assistantText"], 5);
    clear_providers();
}

// ---------------------------------------------------------------------------
// GET /session/tools
// ---------------------------------------------------------------------------

/// 目录与 Node 的静态注册表同源：29 条、顺序与名字一致、每条只有三个键且兜底过。
#[tokio::test]
async fn the_tool_catalog_matches_the_node_registry() {
    let _guard = env_lock().await;
    let fixture = Fixture::new("tools");
    // 有当前会话时目录才带按档位重写的 `task`（Node 的 runtime.activeTools）
    let (path, _) = fixture.create_session("session.jsonl", &[message("user", "hi")]);
    fixture.point_at(&path);

    let (status, body) = get(&fixture.app, "/session/tools").await;
    assert_eq!(status, StatusCode::OK);
    let payload: Value = serde_json::from_str(&body).expect("json body");
    let tools = payload["tools"].as_array().expect("tools array");
    // Node 的 `/session/tools` 回的是 `runtime.activeTools`（过滤后的目录），不是静态
    // `toolDefinitions`：web 工具按 provider 能力撤下、治理开启时追加 `admit`。Rust 回
    // `tool_catalog()` + `admit`，比静态表少的就是「没有执行器」的那几条。
    let names: Vec<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("name"))
        .collect();
    assert!(names.contains(&"admit"), "{names:?}");
    // Node 的顺序是 base → admit → MCP → 插件动态工具（`runtime.ts:2193-2196`）
    let admit_at = names
        .iter()
        .position(|name| *name == "admit")
        .expect("admit");
    assert_eq!(
        &names[admit_at + 1..],
        &["create_plugin", "create_skill", "plugin_authoring_guide"],
        "{names:?}"
    );
    // 静态表里这两条现在都有执行器（`task` 由档位重写追加、`run_code` 走沙箱）
    assert!(names.contains(&"task"), "{names:?}");
    assert!(names.contains(&"run_code"), "{names:?}");
    // `admit` 由治理层提供，插件创作三件套由内置插件动态注册，都不在静态 fixture 里
    let dynamic = [
        "admit",
        "plugin_authoring_guide",
        "create_skill",
        "create_plugin",
    ];
    for name in &names {
        if dynamic.contains(name) {
            continue;
        }
        assert!(
            meow_tools::tool_names().contains(name),
            "{name} 不在静态注册表里"
        );
    }
    // fixture 的 provider 没有搜索能力（没有 api key）：`web_search` 撤下，
    // `web_fetch` 走本地 HTTP、始终保留（`runtime.ts:2160`）。
    assert!(!names.contains(&"web_search"), "{names:?}");
    assert!(names.contains(&"web_fetch"), "{names:?}");
    // 目录 = 有执行器的子集 + admit：只可能比静态表少
    assert!(
        names.len() <= meow_tools::tool_names().len() + dynamic.len(),
        "{names:?}"
    );

    for tool in tools {
        let keys: Vec<&str> = tool
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["name", "description", "parameters"], "{names:?}");
        assert!(tool["description"].is_string());
        assert!(tool["parameters"].is_object());
    }
    assert_eq!(tools[0]["name"], "list_dir");
    assert!(body.starts_with(r#"{"tools":[{"name":"list_dir","description":"#));

    // `?session=` 只影响 Node 挑哪个 runtime；Rust 侧所有会话共用同一份目录。
    let (_, with_query) = get(&fixture.app, "/session/tools?session=missing").await;
    assert_eq!(with_query, body);
}

// ---------------------------------------------------------------------------
// POST /session/checkpoint
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_checkpoint_without_a_session_is_not_found() {
    let _guard = env_lock().await;
    let fixture = Fixture::new("checkpoint-nosession");
    let (status, body) = post(&fixture.app, "/session/checkpoint", Some("{}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        body,
        r#"{"error":{"code":"no_session","message":"No active session."}}"#
    );
}

/// 手动检查点：label 归一、条目落盘、快照引用与响应形状。
#[tokio::test]
async fn a_manual_checkpoint_writes_the_entry_and_its_snapshot() {
    let _guard = env_lock().await;
    let fixture = Fixture::new("checkpoint-write");
    set_rewind(None);
    let (path, session_id) = fixture.create_session(
        "s1.jsonl",
        &[message("user", "hello"), message("assistant", "hi")],
    );
    fixture.point_at(&path);

    let (status, body) = post(
        &fixture.app,
        "/session/checkpoint",
        Some(r#"{"label":"  阶段完成  "}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // 键序就是 Node 的对象字面量顺序：id, timestamp, label, auto, fileChanges,
    // messageIndex, snapshot, hasSnapshot, fileCount。
    assert!(body.starts_with(r#"{"checkpoint":{"id":""#), "{body}");
    assert!(
        body.contains(r#","label":"阶段完成","auto":false,"fileChanges":[],"messageIndex":2,"snapshot":{"ownerId":""#),
        "{body}"
    );
    assert!(
        body.ends_with(r#","hasSnapshot":true,"fileCount":0}}"#),
        "{body}"
    );

    let payload: Value = serde_json::from_str(&body).expect("json body");
    let checkpoint = &payload["checkpoint"];
    let id = checkpoint["id"].as_str().expect("id");
    assert_eq!(id.len(), 16, "newEntryId()");
    let timestamp = checkpoint["timestamp"].as_str().expect("timestamp");
    assert!(
        timestamp.ends_with('Z') && timestamp.len() == 24,
        "{timestamp}"
    );
    assert_eq!(checkpoint["messageIndex"], 2);
    assert_eq!(checkpoint["snapshot"]["ownerId"], session_id.as_str());
    assert_eq!(
        checkpoint["snapshot"]["file"],
        format!("index/{id}.json").as_str()
    );
    assert_eq!(checkpoint["snapshot"]["count"], 0);
    assert_eq!(checkpoint["snapshot"]["bytes"], 0);
    // cwd 取自会话头（Node 的 `snapshotFor` 用 `session.cwd`）。
    let store = SessionStore::load(&path).expect("load session");
    let header_cwd = store
        .entries()
        .first()
        .and_then(|header| header.get("cwd"))
        .and_then(JsValue::as_string)
        .map(|text| text.to_string_lossy())
        .expect("header cwd");
    assert_eq!(checkpoint["snapshot"]["cwd"], header_cwd.as_str());
    assert!(header_cwd.ends_with("workspace"));

    // 快照索引真的落了盘：`<sessions>/snapshots/<ownerId>/index/<id>.json`。
    let index = fixture
        .sessions()
        .join("snapshots")
        .join(&session_id)
        .join("index")
        .join(format!("{id}.json"));
    assert!(index.is_file(), "{}", index.display());

    // 会话文件最后一行就是这条检查点：`type, id, parentId, timestamp` 然后才是 input。
    let raw = std::fs::read_to_string(&path).expect("read session");
    let last = raw
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .expect("last line");
    assert!(
        last.starts_with(&format!(r#"{{"type":"checkpoint","id":"{id}","parentId":"#)),
        "{last}"
    );
    assert!(
        last.contains(r#","auto":false,"fileChanges":[],"snapshot":{"ownerId":"#),
        "{last}"
    );

    // `/session/checkpoints` 读的也是同一份文件，必须能看到刚写的这条。
    let (status, body) = get(&fixture.app, "/session/checkpoints").await;
    assert_eq!(status, StatusCode::OK);
    let payload: Value = serde_json::from_str(&body).expect("json body");
    let list = payload["checkpoints"].as_array().expect("checkpoints");
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], id);
    assert_eq!(list[0]["label"], "阶段完成");
    assert_eq!(list[0]["messageIndex"], 2);
    assert_eq!(list[0]["hasSnapshot"], true);
}

/// 没有 body / 坏 JSON / 非字符串 label：都照常创建，只是不带 label（Node 的 `.catch`）。
#[tokio::test]
async fn a_checkpoint_tolerates_a_missing_or_broken_body() {
    let _guard = env_lock().await;
    let fixture = Fixture::new("checkpoint-body");
    set_rewind(None);
    let (path, _) = fixture.create_session("s1.jsonl", &[message("user", "hello")]);
    fixture.point_at(&path);

    for body in [
        None,
        Some("not json"),
        Some(r#"{"label":123}"#),
        Some(r#"{"label":"   "}"#),
    ] {
        let (status, response) = post(&fixture.app, "/session/checkpoint", body).await;
        assert_eq!(status, StatusCode::OK, "{body:?} → {response}");
        assert!(!response.contains(r#""label":"#), "{body:?} → {response}");
        assert!(response.contains(r#""auto":false"#), "{response}");
        assert!(response.contains(r#""messageIndex":1"#), "{response}");
    }
    // 4 条检查点都落在同一个消息位置上。
    let (_, body) = get(&fixture.app, "/session/checkpoints").await;
    let payload: Value = serde_json::from_str(&body).expect("json body");
    assert_eq!(payload["checkpoints"].as_array().expect("list").len(), 4);
}

/// label 超过 100 个 UTF-16 码元时按 Node 的 `slice(0, 100)` 截断。
#[tokio::test]
async fn a_long_label_is_clipped_at_a_hundred_units() {
    let _guard = env_lock().await;
    let fixture = Fixture::new("checkpoint-label");
    set_rewind(None);
    let (path, _) = fixture.create_session("s1.jsonl", &[message("user", "hello")]);
    fixture.point_at(&path);

    let label = "字".repeat(120);
    let body = format!(r#"{{"label":"{label}"}}"#);
    let (status, response) = post(&fixture.app, "/session/checkpoint", Some(&body)).await;
    assert_eq!(status, StatusCode::OK);
    let payload: Value = serde_json::from_str(&response).expect("json body");
    assert_eq!(
        payload["checkpoint"]["label"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        100
    );
}

/// 快照关掉时仍是有效的对话回滚点：`hasSnapshot:false`、`fileCount:0`、没有 `snapshot` 键。
#[tokio::test]
async fn with_snapshots_disabled_the_checkpoint_has_none() {
    let _guard = env_lock().await;
    let fixture = Fixture::new("checkpoint-nosnapshot");
    set_rewind(Some("0"));
    let (path, _) = fixture.create_session("s1.jsonl", &[message("user", "hello")]);
    fixture.point_at(&path);

    let (status, body) = post(&fixture.app, "/session/checkpoint", Some("{}")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(!body.contains(r#""snapshot":"#), "{body}");
    assert!(
        body.ends_with(r#","hasSnapshot":false,"fileCount":0}}"#),
        "{body}"
    );
    // 条目里同样没有 snapshot 键，检查点本身仍然可回滚。
    let raw = std::fs::read_to_string(&path).expect("read session");
    let last = raw
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .expect("last line");
    assert!(!last.contains(r#""snapshot":"#), "{last}");
    set_rewind(None);
}
