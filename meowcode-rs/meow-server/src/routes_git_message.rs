//! `POST /git/commit-message`：用当前服务商生成一条提交信息（↔ `src/server/server.ts:1950`）。
//!
//! ```text
//! POST /git/commit-message { hint?: string }
//!   400 invalid_request  hint must be a string.     （hint 传了非字符串）
//!   502 commit_message_failed  <模型/网络错误文案>  （生成失败、空正文重试后仍空）
//!   200 { message }
//! ```
//!
//! 素材来自已暂存的改动（[`meow_git::collect_commit_context`]），提示词与输出清洗在
//! [`crate::commit_message`]（纯函数，对着 Node 录制逐字节验过）。请求本身：
//! 不给工具、不回流 delta、只取最终文本；空正文时按 Node 的做法换更大预算重试一次。
//!
//! 模型选择与 Node 同口径：`runtime.auxProvider() ?? runtime.activeProvider()`，
//! provider 表读进程内注册表（支持 `PUT /config/providers` 与 `PUT /config/aux-model` 热更新）。

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use meow_providers::model_request::{BuildOptions, build_stream_request};
use meow_providers::net::{
    Client, Protocol, ReqwestTransport, RetryOptions, SendOptions, SseOptions,
};

use meow_protocol::ErrorBody;

use crate::commit_message::{
    COMMIT_MAX_TOKENS, RETRY_MAX_TOKENS, clean_commit_message, failure_message, first_messages,
    retry_messages,
};
use crate::{AppState, json_response};

const TIMEOUT_MS: u64 = 90_000;

fn invalid_request(message: &str) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_request", message),
    )
}

fn failed(message: impl Into<String>) -> Response {
    json_response(
        StatusCode::BAD_GATEWAY,
        &ErrorBody::new("commit_message_failed", message.into()),
    )
}

/// `runtime.auxProvider() ?? runtime.activeProvider()`（与辅助任务同口径）。
///
/// 目标 runtime 是当前会话：会话里记住的模型优先（`/session/model` 切过模型后，
/// commit message 要跟会话走），没有才回落进程级激活项。
fn utility_provider(active: Option<serde_json::Value>) -> Option<serde_json::Value> {
    let providers = crate::provider_registry::providers();
    let active_id = active
        .as_ref()
        .and_then(|provider| {
            provider
                .get("id")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .or_else(|| {
            crate::provider_registry::active_provider().and_then(|provider| {
                provider
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
        })
        .unwrap_or_default();
    crate::settings_bridge::utility_provider(
        &crate::runtime_settings::RuntimeSettings::shared(),
        &providers,
        &active_id,
    )
}

/// `POST /git/commit-message`。
pub async fn git_commit_message(State(state): State<AppState>, body: Bytes) -> Response {
    // body 解析失败等同于 `{}`（Node 的 `.catch(() => ({ hint: undefined }))`）。
    let value: serde_json::Value = if body.is_empty() {
        serde_json::Value::Object(Default::default())
    } else {
        serde_json::from_slice(&body)
            .unwrap_or_else(|_| serde_json::Value::Object(Default::default()))
    };
    if let Some(hint) = value.get("hint") {
        if !hint.is_string() {
            return invalid_request("hint must be a string.");
        }
    }

    let Some(workspace) =
        meow_store::active_cwd(state.inner.catalog.sessions_dir(), &state.inner.workspace)
    else {
        // Node 的 git 服务在没有会话时直接抛，被 `sendGitError` 归成 404 no_session。
        return json_response(
            StatusCode::NOT_FOUND,
            &ErrorBody::new("no_session", "No active session."),
        );
    };

    let context =
        match tokio::task::spawn_blocking(move || meow_git::collect_commit_context(&workspace))
            .await
        {
            Ok(Ok(context)) => context,
            Ok(Err(error)) => return failed(error.to_string()),
            Err(error) => return failed(format!("git worker failed: {error}")),
        };

    let session_provider =
        meow_store::history::current_session_file(state.inner.catalog.sessions_dir())
            .and_then(|path| meow_session::SessionStore::load(&path).ok())
            .and_then(|store| crate::routes_prompt::provider_for_entries(store.entries()));
    let Some(provider) = utility_provider(session_provider) else {
        return failed("No configured model provider.");
    };
    let model = provider
        .get("model")
        .and_then(|model| model.as_str())
        .unwrap_or_default()
        .to_owned();

    // `Client::stream_model` 的 on_frame 是 `&mut dyn FnMut`，它的 future 不是 `Send`，
    // 不能直接挂在 axum 的 handler 上；丢进阻塞线程池、用运行时的 handle 驱动。
    let handle = tokio::runtime::Handle::current();
    let model_for_worker = model.clone();
    let generated = tokio::task::spawn_blocking(move || {
        handle.block_on(generate(&provider, &context, &model_for_worker))
    })
    .await
    .unwrap_or_else(|error| Err(format!("worker failed: {error}")));

    match generated {
        Ok(message) => json_response(StatusCode::OK, &serde_json::json!({ "message": message })),
        Err(message) => failed(message),
    }
}

/// 两次尝试：先 1,200 预算，空正文（或被思考吃光）再 8,000 重试一次。
async fn generate(
    provider: &serde_json::Value,
    context: &meow_git::CommitContext,
    model: &str,
) -> Result<String, String> {
    let target = meow_providers::model_request::completion_url(
        provider
            .get("baseUrl")
            .and_then(|value| value.as_str())
            .unwrap_or_default(),
        Protocol::parse(provider.get("protocol").and_then(|value| value.as_str())),
    );
    let proxy = crate::settings_bridge::proxy_url(
        &crate::runtime_settings::RuntimeSettings::shared(),
        Some(&target),
        &|name| std::env::var(name).ok(),
    );
    let client = ReqwestTransport::new(proxy.as_deref())
        .map(|transport| Client::new(Arc::new(transport)))
        .map_err(|error| error.to_string())?;

    let mut reason_length = false;
    let mut thinking_chars = 0usize;
    for attempt in 0..2 {
        let messages = if attempt == 0 {
            first_messages(context)
        } else {
            retry_messages(context)
        };
        let max_tokens = if attempt == 0 {
            COMMIT_MAX_TOKENS
        } else {
            RETRY_MAX_TOKENS
        };
        let capped = with_cap(provider, max_tokens);
        let request = build_stream_request(&capped, &messages, &[], &BuildOptions::default());
        let protocol = Protocol::parse(capped.get("protocol").and_then(|value| value.as_str()));
        let send = SendOptions {
            retry: RetryOptions {
                attempts: 1,
                timeout_ms: TIMEOUT_MS,
                ..Default::default()
            },
            cancel: None,
            sse: SseOptions::default(),
        };
        let mut thinking = 0usize;
        let outcome = client
            .stream_model(&request, protocol, false, &send, &mut |frame| {
                if let Some(delta) = thinking_delta(frame) {
                    thinking += delta;
                }
                true
            })
            .await
            .map_err(|error| error.to_string())?;
        thinking_chars += thinking;
        let text = outcome.message.content.clone().unwrap_or_default();
        if let Some(message) = clean_commit_message(&text) {
            return Ok(message);
        }
        reason_length = outcome.finish_reason.as_deref() == Some("length");
    }
    Err(failure_message(model, reason_length, thinking_chars))
}

/// 把 provider 的 `maxTokens` 换成这次尝试的预算（Node 的 `utilityProvider(provider, maxTokens)`）。
fn with_cap(provider: &serde_json::Value, max_tokens: f64) -> serde_json::Value {
    let mut capped = provider.clone();
    if let Some(object) = capped.as_object_mut() {
        object.insert(
            "maxTokens".to_owned(),
            serde_json::Value::from(max_tokens as u64),
        );
        object.insert(
            "thinking".to_owned(),
            serde_json::Value::String("off".to_owned()),
        );
    }
    capped
}

/// 从一帧 SSE 里数思考字符数（只为「空正文」时报出思考量，不参与生成）。
fn thinking_delta(frame: &str) -> Option<usize> {
    let payload = frame.strip_prefix("data: ")?;
    let value: serde_json::Value = serde_json::from_str(payload).ok()?;
    let delta = value.get("delta")?;
    let text = delta
        .get("reasoning_content")
        .or_else(|| delta.get("reasoning"))
        .or_else(|| delta.get("thinking"))?;
    text.as_str().map(|text| text.encode_utf16().count())
}
