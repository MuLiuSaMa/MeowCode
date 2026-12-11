//! `/config/*` PUT 之后读取方行为变化的集成测试。
//!
//! 与 `tests/config_contract.rs` 同一套夹具：用 `router_with_settings` 注入独立
//! `RuntimeSettings`，PUT 真实请求，再调用读取方真正使用的适配函数断言行为已变。
//! 这里不经过进程级 `RuntimeSettings::shared()`，所以用例之间互不污染。

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::events::EventHub;
use meow_server::runtime_settings::RuntimeSettings;
use meow_server::settings_bridge::{
    effective_subagent_limit, fallback_candidates, first_fallback, load_instructions, proxy_url,
    speech_style_note, utility_provider, web_options,
};
use meow_server::{AppInner, AppState, routes_config};
use meow_store::SessionCatalog;
use serde_json::json;
use tower::ServiceExt;

const TOKEN: &str = "settings-bridge-test";

struct Fixture {
    router: Router,
    settings: Arc<RuntimeSettings>,
    root: PathBuf,
    workspace: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "meow-settings-bridge-it-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let workspace = root.join("ws");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(root.join("sessions")).expect("sessions");
        let state = AppState {
            inner: Arc::new(AppInner {
                token: TOKEN.to_owned(),
                version: "1.6.0".to_owned(),
                catalog: Arc::new(SessionCatalog::new(root.join("sessions"))),
                events: Arc::new(EventHub::new()),
                workspace: workspace.clone(),
                home_dir: root.clone(),
                diagnostics: Arc::new(meow_core::diagnostics::TraceRing::new()),
            }),
        };
        // 服务端启动时桌面端会注入 hooks 目录；这里固定一份，供 bot-contributor 用例使用。
        let settings = Arc::new(RuntimeSettings::from_lookup(|key| match key {
            "MEOWCODE_GIT_HOOKS_DIR" => Some("C:\\hooks".to_owned()),
            _ => None,
        }));
        let router = Router::new()
            .merge(routes_config::router_with_settings(
                state.clone(),
                settings.clone(),
            ))
            .with_state(state);
        Self {
            router,
            settings,
            root,
            workspace,
        }
    }

    fn home(&self) -> PathBuf {
        self.root.clone()
    }

    async fn put(&self, path: &str, body: &str) -> (StatusCode, String) {
        let request = Request::builder()
            .method("PUT")
            .uri(path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_owned()))
            .expect("request");
        let response = self
            .router
            .clone()
            .oneshot(request)
            .await
            .expect("response");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (status, String::from_utf8(bytes.to_vec()).expect("utf8"))
    }
}

fn write_instruction_fixture(fixture: &Fixture) {
    std::fs::create_dir_all(fixture.workspace.join(".meowcode").join("memory")).expect("memory");
    std::fs::write(fixture.workspace.join("AGENTS.md"), "it-agents-marker").expect("agents");
    std::fs::write(fixture.workspace.join("CLAUDE.md"), "it-claude-marker").expect("claude");
    std::fs::write(
        fixture
            .workspace
            .join(".meowcode")
            .join("memory")
            .join("MEMORY.md"),
        "- [note](note.md) — it-memory-marker",
    )
    .expect("memory index");
}

#[tokio::test]
async fn put_memory_and_instructions_change_the_prompt_sections() {
    let fixture = Fixture::new("prompt");
    write_instruction_fixture(&fixture);
    let home = fixture.home();
    let text = load_instructions(&fixture.settings, &fixture.workspace, &home, None)
        .text
        .unwrap_or_default();
    assert!(text.contains("it-agents-marker"), "{text}");
    assert!(text.contains("it-claude-marker"), "{text}");
    assert!(text.contains("it-memory-marker"), "{text}");

    let (status, body) = fixture.put("/config/memory", r#"{"enabled":false}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"enabled":false}"#);
    let text = load_instructions(&fixture.settings, &fixture.workspace, &home, None)
        .text
        .unwrap_or_default();
    assert!(text.contains("it-agents-marker"), "{text}");
    assert!(!text.contains("## Memory"), "{text}");
    assert!(!text.contains("it-memory-marker"), "{text}");

    let (status, body) = fixture
        .put("/config/instructions", r#"{"includeAgentsMd":false}"#)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"includeAgentsMd":false,"includeClaudeMd":true}"#);
    let text = load_instructions(&fixture.settings, &fixture.workspace, &home, None)
        .text
        .unwrap_or_default();
    assert!(!text.contains("it-agents-marker"), "{text}");
    assert!(text.contains("it-claude-marker"), "{text}");

    let (status, _) = fixture
        .put("/config/instructions", r#"{"includeClaudeMd":false}"#)
        .await;
    assert_eq!(status, StatusCode::OK);
    let text = load_instructions(&fixture.settings, &fixture.workspace, &home, None)
        .text
        .unwrap_or_default();
    assert!(!text.contains("it-agents-marker"), "{text}");
    assert!(!text.contains("it-claude-marker"), "{text}");
    std::fs::remove_dir_all(&fixture.root).ok();
}

#[tokio::test]
async fn put_aux_model_switches_the_utility_provider() {
    let fixture = Fixture::new("aux");
    let providers = vec![
        json!({"id":"main","baseUrl":"https://main.example/v1","model":"m"}),
        json!({"id":"aux","baseUrl":"https://aux.example/v1","model":"a"}),
    ];
    let picked = utility_provider(&fixture.settings, &providers, "main").expect("provider");
    assert_eq!(picked["id"], "main");

    let (status, body) = fixture
        .put("/config/aux-model", r#"{"providerId":" aux "}"#)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"providerId":"aux"}"#);
    let picked = utility_provider(&fixture.settings, &providers, "main").expect("provider");
    assert_eq!(picked["id"], "aux");

    let (status, body) = fixture
        .put("/config/aux-model", r#"{"providerId":null}"#)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"providerId":null}"#);
    let picked = utility_provider(&fixture.settings, &providers, "main").expect("provider");
    assert_eq!(picked["id"], "main");
    std::fs::remove_dir_all(&fixture.root).ok();
}

#[tokio::test]
async fn put_web_options_changes_the_web_config() {
    let fixture = Fixture::new("web");
    let before = web_options(&fixture.settings);
    assert_eq!(before.search_provider.as_deref(), Some("auto"));
    assert_eq!(before.send_original_question, Some(true));

    let (status, body) = fixture
        .put(
            "/config/web-options",
            r#"{"searchProvider":"off","fetchProvider":"off","sendOriginalQuestion":false,"deepseekApiKey":" secret "}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body,
        // fetch 没有 `off`（`web-search.ts:41` 的 `FETCH_KINDS`），非法值保留 current = auto
        r#"{"searchProvider":"off","fetchProvider":"auto","sendOriginalQuestion":false,"hasDeepseekApiKey":true}"#
    );
    let after = web_options(&fixture.settings);
    assert_eq!(after.search_provider.as_deref(), Some("off"));
    assert_eq!(after.fetch_provider.as_deref(), Some("auto"));
    assert_eq!(after.send_original_question, Some(false));
    assert_eq!(after.deepseek_api_key.as_deref(), Some("secret"));
    std::fs::remove_dir_all(&fixture.root).ok();
}

#[tokio::test]
async fn put_provider_fallback_gates_the_fallback_chain() {
    let fixture = Fixture::new("fallback");
    let providers = vec![
        json!({"id":"main","fallbackIds":["backup"]}),
        json!({"id":"backup","baseUrl":"https://backup.example/v1","model":"b"}),
    ];
    assert!(fallback_candidates(&fixture.settings, &providers, "main").is_empty());

    let (status, body) = fixture
        .put("/config/provider-fallback", r#"{"enabled":true}"#)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"enabled":true}"#);
    let chain = fallback_candidates(&fixture.settings, &providers, "main");
    assert_eq!(
        chain
            .iter()
            .map(|item| item["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["backup"]
    );
    assert_eq!(
        first_fallback(&fixture.settings, &providers, "main").expect("next")["id"],
        "backup"
    );

    let (status, body) = fixture
        .put("/config/provider-fallback", r#"{"enabled":false}"#)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"enabled":false}"#);
    assert!(fallback_candidates(&fixture.settings, &providers, "main").is_empty());
    std::fs::remove_dir_all(&fixture.root).ok();
}

#[tokio::test]
async fn put_speech_style_changes_the_turn_note() {
    let fixture = Fixture::new("speech");
    assert!(speech_style_note(&fixture.settings, &[]).is_none());
    let (status, body) = fixture
        .put("/config/speech-style", r#"{"style":"tafei"}"#)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"style":"tafei"}"#);
    let note = speech_style_note(&fixture.settings, &[]).expect("note");
    assert!(note.contains("[speech style] tafei"), "{note}");
    assert!(note.contains("永雏塔菲"), "{note}");
    std::fs::remove_dir_all(&fixture.root).ok();
}

#[tokio::test]
async fn put_proxy_changes_the_transport_proxy() {
    let fixture = Fixture::new("proxy");
    assert_eq!(
        proxy_url(
            &fixture.settings,
            Some("https://api.example.com/v1"),
            &|_| None
        ),
        None
    );
    let (status, body) = fixture
        .put(
            "/config/proxy",
            r#"{"mode":"manual","url":" http://127.0.0.1:7890 "}"#,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"mode":"manual","url":"http://127.0.0.1:7890"}"#);
    assert_eq!(
        proxy_url(
            &fixture.settings,
            Some("https://api.example.com/v1"),
            &|_| None
        )
        .as_deref(),
        Some("http://127.0.0.1:7890")
    );
    std::fs::remove_dir_all(&fixture.root).ok();
}

#[tokio::test]
async fn put_agent_limits_changes_the_effective_subagent_limit() {
    let fixture = Fixture::new("limits");
    assert_eq!(effective_subagent_limit(&fixture.settings, "standard"), 3);
    let (status, body) = fixture
        .put("/config/agent-limits", r#"{"limits":{"standard":2}}"#)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"limits":{"standard":2}}"#);
    assert_eq!(effective_subagent_limit(&fixture.settings, "standard"), 2);
    assert_eq!(effective_subagent_limit(&fixture.settings, "complex"), 5);
    std::fs::remove_dir_all(&fixture.root).ok();
}

#[tokio::test]
async fn put_learning_flips_the_learning_gate() {
    let fixture = Fixture::new("learning");
    assert!(!fixture.settings.learning_enabled());
    let (status, body) = fixture.put("/config/learning", r#"{"enabled":true}"#).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"enabled":true}"#);
    assert!(fixture.settings.learning_enabled());
    std::fs::remove_dir_all(&fixture.root).ok();
}

#[test]
fn failover_statuses_match_node_kind_for_status() {
    use meow_server::settings_bridge::failover_reason_for_status;
    assert_eq!(failover_reason_for_status(503), Some("server"));
    assert_eq!(failover_reason_for_status(529), Some("server"));
    assert_eq!(failover_reason_for_status(429), Some("rate_limit"));
    assert_eq!(failover_reason_for_status(408), Some("timeout"));
    assert_eq!(failover_reason_for_status(400), None);
    assert_eq!(failover_reason_for_status(401), None);
    assert_eq!(failover_reason_for_status(404), None);
}

#[tokio::test]
async fn put_bot_contributor_toggles_the_hooks_path() {
    use meow_server::settings_bridge::bot_hooks_path;
    let fixture = Fixture::new("bot");
    assert_eq!(bot_hooks_path(&fixture.settings), None);

    let (status, body) = fixture
        .put("/config/bot-contributor", r#"{"enabled":true}"#)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"enabled":true}"#);
    assert_eq!(bot_hooks_path(&fixture.settings), Some("C:\\hooks"));
    // 注入点（shell / job 都过 `withBotIdentityEnv`）下一次执行就该看到新目录
    assert_eq!(
        meow_tool_exec::env::effective_bot_hooks(&serde_json::Map::new()).as_deref(),
        Some("C:\\hooks")
    );

    let (status, body) = fixture
        .put("/config/bot-contributor", r#"{"enabled":false}"#)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"enabled":false}"#);
    assert_eq!(bot_hooks_path(&fixture.settings), None);
    assert_eq!(
        meow_tool_exec::env::effective_bot_hooks(&serde_json::Map::new()),
        None
    );
    // 进程级覆盖还给别的用例 / 后续启动
    meow_tool_exec::env::set_bot_hooks_override(None);
    std::fs::remove_dir_all(&fixture.root).ok();
}
