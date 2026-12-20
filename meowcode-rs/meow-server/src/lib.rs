//! meow-server：agent server 的 Rust 旁路。
//!
//! 阶段 1 只覆盖只读路由（`/global/health`、`/sessions`、`/sessions/search`、`/session/messages`）与 `/event`
//! 的 SSE 语义；其余请求由桌面端转给 Node 服务端（见 `desktop/rust-sidecar.cjs` 的路由表）。
//!
//! 与 Node 端（`src/server/server.ts`）相同的部分：鉴权、JSON 响应头、SSE 的
//! seq / 重放 / 整流 / 心跳、404 的形状。`tests/contract.rs` 用 Node 录制的真实响应做比对。

use std::sync::Arc;

use axum::middleware;
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;

pub mod approvals;
pub mod ask_broker;
pub mod auth;
pub mod builtin_meta;
pub mod commit_message;
pub mod config;
pub mod control;
pub mod diagnostics_writer;
pub mod events;
pub mod file_mentions;
pub mod hooks;
pub mod jobs_remote;
pub mod mcp_tools;
pub mod memory_extraction;
pub mod node_peer;
pub mod pdf_engine;
pub mod plugin_storage;
pub mod provider_models;
pub mod provider_registry;
pub mod routes;
pub mod routes_agents;
pub mod routes_approval;
pub mod routes_assets;
pub mod routes_config;
pub mod routes_config_providers;
pub mod routes_diagnostics;
pub mod routes_git;
pub mod routes_git_message;
pub mod routes_harness;
pub mod routes_import;
pub mod routes_import_write;
pub mod routes_learning;
pub mod routes_marketplace;
pub mod routes_marketplace_write;
pub mod routes_model_ops;
pub mod routes_plugin_registry;
pub mod routes_plugin_runtime;
pub mod routes_plugins;
pub mod routes_prompt;
pub mod routes_review;
pub mod routes_rewind;
pub mod routes_rules;
pub mod routes_session_compact;
pub mod routes_session_extra;
pub mod routes_session_manage;
pub mod routes_session_read;
pub mod routes_session_restore;
pub mod routes_session_runtime;
pub mod routes_session_settings;
pub mod routes_session_write;
pub mod routes_side;
pub mod routes_side_write;
pub mod routes_skills;
pub mod routes_subagents;
pub mod routes_thirdparty;
pub mod routes_workspace;
pub mod routes_workspace_files;
pub mod runtime_settings;
pub mod session_actor;
pub mod settings_bridge;
pub mod slash_commands;
pub mod task_runtime;
pub mod title_generator;
pub mod tool_authoring;
pub mod tool_exec;
pub mod tool_media;
pub mod tool_misc;
pub mod turn_host;
pub mod web_tools;

use meow_store::SessionCatalog;

/// 请求处理器共享的状态。
#[derive(Clone)]
pub struct AppState {
    pub inner: Arc<AppInner>,
}

pub struct AppInner {
    pub token: String,
    pub version: String,
    pub catalog: Arc<SessionCatalog>,
    pub events: Arc<events::EventHub>,
    /// 项目层 `.meowcode/` 的父目录（Node 的 `pluginsWorkspace`）。
    pub workspace: std::path::PathBuf,
    /// user 层 `.meowcode/memory/` 的父目录（Node 的 `homeDir`）。
    pub home_dir: std::path::PathBuf,
    /// 诊断环形缓冲：span 500 条、提示词轨迹每会话 20 条（对应 Node 的
    /// `runtime.traceRecorder` + `runtime.promptTrajectory`）。`/diagnostics/*` 读，
    /// 回合宿主写。
    pub diagnostics: std::sync::Arc<meow_core::diagnostics::TraceRing>,
}

impl AppState {
    /// 为一个回合装配宿主：事件直接进本进程的 `/event` 广播中心，模型传输走真实 HTTP。
    ///
    /// 会话文件与工具执行器按会话准备（见 [`turn_host::HostSession`] /
    /// [`turn_host::HostToolRunner`]）；回合的启动路由不在本批次。
    pub fn turn_host(&self) -> Result<turn_host::ServerTurnHost, turn_host::HostError> {
        let abort = turn_host::AbortFlag::new();
        let policy = approvals::InteractiveApproval::new(approvals::shared(), abort.clone());
        Ok(turn_host::ServerTurnHost::new(self.inner.events.clone())?
            .with_abort(abort)
            .with_approval(Box::new(policy))
            .with_diagnostics(self.inner.diagnostics.clone()))
    }

    /// `/event` 的广播中心（控制通道的 `emit` 与各路由共用同一份）。
    pub fn events(&self) -> &Arc<events::EventHub> {
        &self.inner.events
    }

    /// 挂起中的审批登记表（路由与回合线程共用的进程级单例）。
    pub fn approvals(&self) -> std::sync::Arc<approvals::ApprovalBroker> {
        approvals::shared()
    }
}

pub struct App {
    pub state: AppState,
    pub router: Router,
}

pub fn build(config: &config::Config) -> App {
    let state = AppState {
        inner: Arc::new(AppInner {
            token: config.token.clone(),
            version: config.version.clone(),
            catalog: Arc::new(SessionCatalog::new(&config.sessions_dir)),
            events: Arc::new(events::EventHub::new()),
            workspace: config.workspace.clone(),
            home_dir: config.home_dir.clone(),
            diagnostics: std::sync::Arc::new(meow_core::diagnostics::TraceRing::new()),
        }),
    };
    // 机器人贡献者的子进程注入点跟着进程内的 RuntimeSettings 走（进程 env 只作初值）
    settings_bridge::apply_bot_hooks(&runtime_settings::RuntimeSettings::shared());
    let router = Router::new()
        .route("/global/health", get(routes::health))
        .route("/event", get(routes::event_stream))
        .route("/sessions", get(routes::sessions))
        .route("/sessions/search", get(routes::search))
        .route("/session/messages", get(routes::session_messages))
        // 侧栏会话：只接管按独立指针重放会话文件的三条；需要 sideRuntime 的仍留在 Node
        .route("/side/session", get(routes_side::side_session))
        .route(
            "/side/session/messages",
            get(routes_side::side_session_messages),
        )
        .route(
            "/side/session/recovered/discard",
            axum::routing::post(routes_side::side_recovered_discard),
        )
        // 起一个回合：202 立刻回，事件走 /event（与 Node 的 /session/prompt 同形）
        .route(
            "/session/prompt",
            axum::routing::post(routes_prompt::session_prompt),
        )
        .route(
            "/memory",
            get(routes::memory_list).delete(routes::memory_clear),
        )
        .route(
            "/memory/file",
            get(routes::memory_file_read)
                .put(routes::memory_file_write)
                .delete(routes::memory_file_delete),
        )
        // 规则：读写都接管。写完由 hooks 协议通知 Node 失效指令缓存
        .route("/rules", get(routes::rules_list))
        .route(
            "/rules/file",
            get(routes::rules_file_read)
                .put(routes_rules::rules_file_write)
                .delete(routes_rules::rules_file_delete),
        )
        // 技能发现：只读，排序用 ICU4X 复刻 localeCompare（内置根来自 MEOWCODE_MARKETPLACE_DIR）
        .route("/skills", get(routes_skills::skills))
        // 内置角色 / 主 Agent 档位注册表：纯静态载荷，无 runtime 状态
        .route("/agent-definitions", get(routes_agents::agent_definitions))
        // 学习产物：只读写两层学习根（磁盘），不碰会话 runtime
        .route("/learning/items", get(routes_learning::learning_items))
        .route(
            "/learning/skill",
            axum::routing::post(routes_learning::learning_skill),
        )
        .route(
            "/learning/clear",
            axum::routing::post(routes_learning::learning_clear),
        )
        // 当前会话的只读投影：重新解析 state.json 指向的会话文件
        .route("/session/plan", get(routes_session_read::session_plan))
        .route(
            "/session/checkpoints",
            get(routes_session_read::session_checkpoints),
        )
        .route(
            "/session/changes",
            get(routes_session_read::session_changes),
        )
        // 会话/代码双回滚：计划 / 撤销查询 / 撤销。引擎来自 meow-snapshot，会话视图从
        // state.json 指向的会话文件重建（Node 读 runtime.current）。
        .route(
            "/session/rewind",
            axum::routing::post(routes_rewind::session_rewind),
        )
        .route(
            "/session/rewind/undoable",
            get(routes_rewind::session_rewind_undoable),
        )
        .route(
            "/session/rewind/undo",
            axum::routing::post(routes_rewind::session_rewind_undo),
        )
        // 项目级审批规则：纯本地读 / 删
        // 中止当前回合：回合线程轮询同一份中止旗标
        .route(
            "/session/title",
            axum::routing::put(routes_session_write::session_title),
        )
        .route(
            "/session/abort",
            axum::routing::post(routes_session_write::session_abort),
        )
        // 会话写第二批：新建 / 切换 / 任意会话改名 / 导出 / ask 回答 / 队列编辑
        .route(
            "/session/new",
            axum::routing::post(routes_session_write::session_new),
        )
        .route(
            "/session/switch",
            axum::routing::post(routes_session_write::session_switch),
        )
        .route(
            "/sessions/title",
            axum::routing::put(routes_session_write::sessions_title),
        )
        .route(
            "/session/export",
            axum::routing::post(routes_session_write::session_export),
        )
        .route(
            "/session/answer",
            axum::routing::post(routes_session_write::session_answer),
        )
        .route(
            "/session/queue/remove",
            axum::routing::post(routes_session_write::queue_remove),
        )
        .route(
            "/session/queue/reorder",
            axum::routing::post(routes_session_write::queue_reorder),
        )
        .route(
            "/session/queue/edit",
            axum::routing::post(routes_session_write::queue_edit),
        )
        // 会话内强制插话 / 丢弃重启后恢复的排队消息
        .route(
            "/session/steer",
            axum::routing::post(routes_session_write::session_steer),
        )
        .route(
            "/session/recovered/discard",
            axum::routing::post(routes_session_write::session_recovered_discard),
        )
        // 子 Agent：转录只读；abort / prompt / steer 依赖 Node 的活跃子 Agent runtime，
        // Rust 只复刻校验与错误分支（见 routes_subagents 模块文档）
        .route(
            "/session/subagents/{agent_id}/messages",
            get(routes_subagents::subagent_messages),
        )
        .route(
            "/session/subagents/{agent_id}/abort",
            axum::routing::post(routes_subagents::subagent_abort),
        )
        .route(
            "/session/subagents/{agent_id}/prompt",
            axum::routing::post(routes_subagents::subagent_prompt),
        )
        .route(
            "/session/subagents/{agent_id}/steer",
            axum::routing::post(routes_subagents::subagent_steer),
        )
        // 交互审批的结算：把用户决定送到正在等的回合（Node 的 /approval/response）
        .route(
            "/approval/response",
            axum::routing::post(routes_approval::approval_response),
        )
        .route(
            "/approval-rules",
            get(routes_approval::approval_rules_get).delete(routes_approval::approval_rules_delete),
        )
        // 第三方来源（clawhub / skillhub）：只接管读；install 要动插件系统
        .route(
            "/marketplace/thirdparty",
            get(routes_thirdparty::thirdparty_list),
        )
        .route(
            "/marketplace/thirdparty/detail",
            get(routes_thirdparty::thirdparty_detail),
        )
        // 官方市场与社区来源：只接管读；install / uninstall / mine 要动插件系统
        // AI 生成提交信息：素材取自已暂存改动，纯函数层对着 Node 录制逐字节验过
        .route(
            "/git/commit-message",
            axum::routing::post(routes_git_message::git_commit_message),
        )
        .route("/marketplace", get(routes_marketplace::marketplace_list))
        .route(
            "/marketplace/detail",
            get(routes_marketplace::marketplace_detail),
        )
        .route(
            "/marketplace/community",
            get(routes_marketplace::marketplace_community),
        )
        .route(
            "/marketplace/community/detail",
            get(routes_marketplace::marketplace_community_detail),
        )
        // 市场的写路由：写完盘发 plugins_changed（只在 Node 真会重载时发）
        .route(
            "/marketplace/install",
            axum::routing::post(routes_marketplace_write::marketplace_install),
        )
        .route(
            "/marketplace/uninstall",
            axum::routing::post(routes_marketplace_write::marketplace_uninstall),
        )
        .route(
            "/marketplace/community/install",
            axum::routing::post(routes_marketplace_write::marketplace_community_install),
        )
        .route(
            "/marketplace/thirdparty/install",
            axum::routing::post(routes_marketplace_write::marketplace_thirdparty_install),
        )
        .route(
            "/marketplace/manual/import",
            axum::routing::post(routes_marketplace_write::marketplace_manual_import),
        )
        .route(
            "/marketplace/manual/mcp",
            axum::routing::post(routes_marketplace_write::marketplace_manual_mcp),
        )
        .route(
            "/marketplace/manual/mcp-toggle",
            axum::routing::post(routes_marketplace_write::marketplace_manual_mcp_toggle),
        )
        .route(
            "/marketplace/mcp/remove",
            axum::routing::post(routes_marketplace_write::marketplace_mcp_remove),
        )
        // Claude Code hooks 配置摘要：只读三层 settings.json + env，不碰插件系统内存态。
        // `/plugins/*` 的其余路由（disabled / reload / mcp-*）与本路由的写侧仍留在 Node。
        .route("/hooks/config", get(routes_plugins::hooks_config))
        // 导入的只读部分：探测来源与生成计划；apply 要动插件系统与记忆
        .route("/import/sources", get(routes_import::import_sources))
        .route(
            "/import/plan",
            axum::routing::post(routes_import::import_plan),
        )
        // 导入的写路由：写完发 plugins_changed / instructions_changed
        .route(
            "/import/apply-one",
            axum::routing::post(routes_import_write::import_apply_one),
        )
        .route(
            "/import/apply",
            axum::routing::post(routes_import_write::import_apply),
        )
        // 架构图：读写全接管。create / rename 要整个文档校验模块（已迁）；写完按 Node 的口径
        // 决定要不要通知（只有保存当前档位的图才 refreshHarness）
        .route(
            "/harness",
            get(routes_harness::harness_get).put(routes_harness::harness_put),
        )
        .route(
            "/harness/create",
            axum::routing::post(routes_harness::harness_create),
        )
        .route(
            "/harness/rename",
            axum::routing::post(routes_harness::harness_rename),
        )
        .route("/harness/list", get(routes::harness_list))
        .route(
            "/harness/architecture",
            axum::routing::delete(routes::harness_architecture_delete),
        )
        // 资源路由（会话图片资产 / 视频流）与 git 路由由各自的模块挂载；
        // 实现补齐前模块是空的，路由表也不会把请求交给旁路。
        .merge(routes_assets::router())
        // 诊断：summary / traces / prompt（只读内存环形缓冲，见 routes_diagnostics）
        .merge(routes_diagnostics::router::<AppState>())
        // 插件面板静态资源：任意方法都回文件（Node 的 /plugin-ui 分支不判方法）。
        // 插件注册表：GET /plugins 与 GET /marketplace/mine。描述符 / 命令 / manual 标记都从
        // 磁盘重扫；MCP 连接状态是 Node 内存态，只回 unconfigured（见模块文档）。
        .route("/plugins", get(routes_plugin_registry::plugins_overview))
        .route(
            "/marketplace/mine",
            get(routes_plugin_registry::marketplace_mine),
        )
        .merge(routes_plugins::plugin_ui_router())
        // 插件运行态：storage / ui-error / disabled / reload / mcp-credentials / mcp 授权与撤销 /
        // marketplace/mcp/installed / config/hooks（副作用只作用于本进程，见模块文档）
        .merge(routes_plugin_runtime::router(state.clone()))
        // 一键审查：校验 + prompt 组装；reviewer 子 Agent 运行时未接（见 routes_review 模块文档）
        .merge(routes_review::router())
        // 服务商表：设置页的模型表（GET / PUT），PUT 直接热替换进程内注册表
        .merge(routes_config_providers::router())
        // 会话管理写路由：删除会话（含「删当前会话即开新会话」）与从会话分支出新会话
        .merge(routes_session_manage::router())
        // 侧栏会话写侧：new / prompt / queue / steer / abort / approval / model / permissions /
        // mode / context / compact（侧栏有自己的一套会话文件与队列）
        .merge(routes_side_write::router(state.clone()))
        .merge(routes_session_runtime::router())
        .merge(routes_session_settings::router())
        // 会话补漏：GET /session、POST /session/compact、checkpoints/restore、workspace/files、provider/models
        .merge(routes_session_extra::router(state.clone()))
        // 设置页控制面：/config/* 开关族（进程内 RuntimeSettings，PUT 立刻对所有读取方生效）
        .merge(routes_config::router(state.clone()))
        // 一次性模型调用族：建议 / 润色 / 学习归纳
        .route(
            "/session/suggestion",
            axum::routing::post(routes_model_ops::session_suggestion),
        )
        .route(
            "/prompt/polish",
            axum::routing::post(routes_model_ops::prompt_polish),
        )
        .route(
            "/learning/consolidate",
            axum::routing::post(routes_model_ops::learning_consolidate),
        )
        .merge(routes_git::router())
        .merge(routes_workspace::router())
        .fallback(routes::not_found)
        // Node 端对方法不匹配的路径同样回 404，而不是 axum 默认的空 405
        .method_not_allowed_fallback(routes::not_found)
        // Node 的 body 上限是 10MB（`server.ts:597`），axum 默认只有 2MB
        .layer(axum::extract::DefaultBodyLimit::max(10 * 1024 * 1024))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_token,
        ))
        .with_state(state.clone());
    App { state, router }
}

/// 与 Node 端 `sendJson()` 同形：`application/json; charset=utf-8` + `cache-control: no-store`。
/// axum 自带的 `Json` 不带 charset、也不带 cache-control，所以自己写响应。
pub fn json_response<T: Serialize>(
    status: axum::http::StatusCode,
    body: &T,
) -> axum::response::Response {
    // 这些类型都是普通的结构体与字符串，序列化不会失败；真失败了也只能回一个空对象
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| Vec::from("{}"));
    json_bytes(status, bytes)
}

/// 已经是 JSON 文本的响应（会话历史回放：消息体是零拷贝拼出来的）。
pub fn json_text(status: axum::http::StatusCode, body: String) -> axum::response::Response {
    json_bytes(status, body.into_bytes())
}

fn json_bytes(status: axum::http::StatusCode, bytes: Vec<u8>) -> axum::response::Response {
    axum::response::Response::builder()
        .status(status)
        .header(axum::http::header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(axum::http::header::CACHE_CONTROL, "no-store")
        .body(axum::body::Body::from(bytes))
        .unwrap_or_else(|error| {
            use axum::response::IntoResponse;
            (
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "error": { "code": "internal", "message": error.to_string() } })),
            )
                .into_response()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    fn app() -> Router {
        build(&config::Config {
            token: "secret".to_owned(),
            port: 0,
            sessions_dir: std::env::temp_dir().join("meow-server-lib-tests-do-not-exist"),
            version: "1.7.0".to_owned(),
            workspace: std::env::temp_dir().join("meow-server-lib-tests-workspace"),
            home_dir: std::env::temp_dir().join("meow-server-lib-tests-home"),
        })
        .router
    }

    async fn call(
        request: Request<Body>,
    ) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
        let response = app().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let json = if bytes.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, headers, json)
    }

    #[tokio::test]
    async fn every_route_requires_the_bearer_token_including_health() {
        for path in [
            "/global/health",
            "/sessions",
            "/sessions/search?q=x",
            "/nowhere",
        ] {
            let (status, _, json) =
                call(Request::builder().uri(path).body(Body::empty()).unwrap()).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
            assert_eq!(
                json,
                serde_json::json!({ "error": { "code": "unauthorized", "message": "Missing or invalid server token." } })
            );
        }
    }

    #[tokio::test]
    async fn health_and_response_headers_match_the_node_shape() {
        let request = Request::builder()
            .uri("/global/health")
            .header(header::AUTHORIZATION, "Bearer secret")
            .body(Body::empty())
            .unwrap();
        let (status, headers, json) = call(request).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            json,
            serde_json::json!({ "healthy": true, "version": "1.7.0" })
        );
        assert_eq!(
            headers[header::CONTENT_TYPE],
            "application/json; charset=utf-8"
        );
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
    }

    #[tokio::test]
    async fn unknown_paths_and_wrong_methods_answer_404_like_node() {
        let (status, _, json) = call(
            Request::builder()
                .uri("/nope")
                .header(header::AUTHORIZATION, "Bearer secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json["error"]["code"], "not_found");
        assert_eq!(json["error"]["message"], "No route for GET /nope");

        let (status, _, _) = call(
            Request::builder()
                .method("POST")
                .uri("/sessions")
                .header(header::AUTHORIZATION, "Bearer secret")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
