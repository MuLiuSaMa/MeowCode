//! `GET /agent-definitions` 的处理器（↔ `src/server/server.ts:3478-3510`）。
//!
//! 架构图右侧面板的只读数据源（每个角色的工具、系统提示词、门禁绑定），以及架构页菜单 /
//! 聊天框切换器的主 Agent 档位列表。载荷全部来自 `meow-agents` 的静态注册表与
//! `meow-tools` 的工具定义名，没有 runtime 状态，所以处理器只做序列化。
//!
//! 响应体由 `meow_agents::agent_definitions_payload()` 构造（键序即 Node 对象字面量序，
//! 与 `meowcode-rs/fixtures/agents/agents-contract.json` 的 `agentDefinitionsRoute`
//! 逐字节一致）；路由级契约（状态码、头部、响应体原文）在 `tests/agent_definitions.rs`。

use axum::http::StatusCode;
use axum::response::Response;

use crate::json_response;

/// GET /agent-definitions → `{ definitions, profiles, tools }`
pub async fn agent_definitions() -> Response {
    json_response(StatusCode::OK, &meow_agents::agent_definitions_payload())
}
