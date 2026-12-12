//! `POST /session/compact`：手动压缩上下文。
//!
//! 事实来源：`server.ts:2017-2027`（入口）与 `runtime.ts:3130-3138`（`compactSession` 的前置
//! 检查）、`runtime.ts:7637-7650`（`performCompaction(..., allowEmergency=false, reason="manual")`）。
//! 摘要生成、落盘、事件广播全部复用 `meow_core::compaction_hook::perform`。
//!
//! 已接线到「生成摘要 → 写 compaction_started/summary/end → 广播事件」；与 Node 的差异：
//! - Node 发 `this.activeTools`（按档位白名单过滤后的工具集），这里发全量定义——只影响摘要
//!   请求的 token 估算与主前缀复用判断，不影响落盘条目；
//! - `this.turnAbort`（有回合在跑）无法观测；`compactingSession` 用进程级 `COMPACTING`
//!   复刻 Node「整个 runtime 一个压缩闸门」的语义；
//! - 原生压缩（`tryNativeCompaction`）未接，直接走本地摘要。

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use meow_session::SessionStore;
use meow_session::json::{JsObject, JsString, JsValue};
use serde_json::Value;

use crate::AppState;
use crate::routes_session_extra::{
    current_session, error, header_cwd, last_setting, normalize_approval_mode, respond, type_of,
};

/// `runtime.isCompacting`：进程级压缩闸门。
static COMPACTING: AtomicBool = AtomicBool::new(false);

/// `/session` 快照要报的「正在压缩」状态（手动压缩是进程级单飞）。
pub(crate) fn is_compacting() -> bool {
    COMPACTING.load(Ordering::SeqCst)
}

// ---------------------------------------------------------------------------
// POST /session/compact（server.ts:2017-2027）
// ---------------------------------------------------------------------------

pub async fn compact_session(State(state): State<AppState>) -> Response {
    // `if (runtime.isCompacting)` → 409（先于一切会话检查）
    if COMPACTING.swap(true, Ordering::SeqCst) {
        return error(
            StatusCode::CONFLICT,
            "compaction_running",
            "正在压缩对话历史，请稍候。",
        );
    }
    // `compact_inner` 持有 `SessionStore`（非 Send）跨过模型调用，axum 的 handler 又要求
    // future 是 Send：放到专用线程上用单线程运行时跑，结果经 oneshot 回传（与回合线程同构）。
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(_) => {
                let _ = sender.send(error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "Failed to compact the session.",
                ));
                return;
            }
        };
        let _ = sender.send(runtime.block_on(compact_inner(state)));
    });
    let outcome = receiver.await.unwrap_or_else(|_| {
        error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal",
            "Failed to compact the session.",
        )
    });
    COMPACTING.store(false, Ordering::SeqCst);
    outcome
}

async fn compact_inner(state: AppState) -> Response {
    // `compactSession()` 的前置检查（`runtime.ts:3130-3138`）：全部经顶层 catch 变成 400。
    let Some((file_path, mut store)) = current_session(&state) else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "No active session. Create a session first.",
        );
    };
    // 回合线程还在写同一条会话文件：另开 SessionStore 压缩会撕裂 parentId 链。
    if crate::routes_prompt::session_queue(&file_path).is_some_and(|queue| queue.in_flight() > 0) {
        return error(
            StatusCode::CONFLICT,
            "session_busy",
            "该会话正在生成回复，等回合结束后再压缩。",
        );
    }
    if !has_uncompacted_messages(store.entries()) {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Nothing to compact yet.",
        );
    }
    let Some(provider) = crate::provider_registry::active_provider() else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "No configured model provider.",
        );
    };
    let Some(cwd) = header_cwd(&store) else {
        return error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Failed to compact the session.",
        );
    };
    let approval_mode = normalize_approval_mode(
        last_setting(store.entries(), "approvalMode")
            .and_then(|value| value.as_string().map(JsString::to_string_lossy)),
    );
    let system = system_messages(
        &store,
        Path::new(&cwd),
        &crate::tool_misc::default_home_dir(),
        &approval_mode,
    );
    let mut messages = system.clone();
    messages.extend(meow_core::compaction_hook::effective_messages(
        store.entries(),
    ));
    // Node 发的是 `this.activeTools`：与回合同一个目录（含 web 能力 / 记忆开关过滤与
    // 插件创作三件套），否则请求体会与 Node 录制对不上。
    let task_runtime = crate::task_runtime::production(
        &store,
        state.inner.catalog.sessions_dir(),
        provider.clone(),
    );
    let mut tools = crate::task_runtime::tool_catalog_with_task(&task_runtime);
    // Node 的 compact 请求带 `admit`（`computeTools()` 的目录），与会话模式无关。
    tools.push(meow_core::governance::admit_tool_definition());
    let session_id = store.id().unwrap_or_default();
    let mut host = match state.turn_host() {
        Ok(host) => host.with_workspace(&cwd),
        Err(_) => {
            return error(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Failed to compact the session.",
            );
        }
    };
    let mut log = meow_core::SessionLog::new(&mut store);
    let request = meow_core::compaction_hook::CompactionRequest {
        session_id: &session_id,
        turn_id: None,
        provider: &provider,
        tools: &tools,
        system_messages: &system,
        messages: &messages,
        // 手动压缩：`performCompaction(..., allowEmergency=false, reason="manual")`
        reason: "manual",
        allow_emergency: false,
    };
    let outcome = meow_core::compaction_hook::perform(&mut host, &mut log, request).await;
    let _ = log.flush();
    match outcome {
        Ok(_) => {
            let mut out = JsObject::new();
            out.set("success", JsValue::Bool(true));
            respond(JsValue::Object(out))
        }
        Err(message) => error(StatusCode::BAD_REQUEST, "invalid_request", message),
    }
}

/// `hasUncompactedMessages`（`session-store.ts:1691-1696`）。
fn has_uncompacted_messages(entries: &[JsValue]) -> bool {
    let mut cut = 0usize;
    for (index, entry) in entries.iter().enumerate() {
        if matches!(
            type_of(entry).as_deref(),
            Some("compaction_summary") | Some("native_compaction")
        ) {
            cut = index + 1;
        }
    }
    entries[cut..]
        .iter()
        .any(|entry| type_of(entry).as_deref() == Some("message"))
}

/// 与 `routes_prompt::system_messages` 同一装配（Node `runtime.ts:9969`）：
/// 基线 → instructions → 增量段。两边都从同一份 `meow_prompt` 取，输出一致。
fn system_messages(
    store: &SessionStore,
    workspace: &Path,
    home: &Path,
    approval_mode: &str,
) -> Vec<Value> {
    let profile_id = last_setting(store.entries(), "agentProfile")
        .and_then(|value| value.as_string().map(JsString::to_string_lossy))
        .unwrap_or_else(|| "standard".to_owned());
    let prompt = meow_agents::agent_profile_for(&profile_id)
        .profile()
        .map(|profile| profile.prompt.to_string())
        .unwrap_or_else(meow_agents::base_system_prompt);
    let mut messages = vec![serde_json::json!({ "role": "system", "content": prompt })];
    let builtin = meow_store::skills::builtin_skills_dir();
    // 三个开关跟 `PUT /config/instructions` 走（`runtime.instructionSettings`）
    let instructions = crate::settings_bridge::load_instructions(
        &crate::runtime_settings::RuntimeSettings::shared(),
        workspace,
        home,
        builtin.as_deref(),
    );
    if let Some(text) = instructions.text.as_deref().filter(|text| !text.is_empty()) {
        messages.push(serde_json::json!({ "role": "system", "content": text }));
    }
    let platform = if cfg!(windows) { "win32" } else { "linux" };
    let facts = meow_prompt::EnvironmentFacts {
        workspace: workspace.to_string_lossy().to_string(),
        platform: Some(platform.to_owned()),
        approval_mode: Some(approval_mode.to_owned()),
        today: None,
        shell: None,
    };
    let env = meow_prompt::ShellEnv {
        meowcode_shell: std::env::var("MEOWCODE_SHELL").ok(),
        shell: std::env::var("SHELL").ok(),
    };
    for segment in meow_prompt::build_agent_segments(&facts, platform, &env, &|path: &str| {
        Path::new(path).is_file()
    }) {
        messages.push(serde_json::json!({ "role": "system", "content": segment }));
    }
    messages
}
