//! 默认工厂 `createStdioOrHttpClient`：按配置建 stdio 或 Streamable HTTP 客户端。
//!
//! 对齐 `src/plugins/mcp.ts` 末尾的同名导出：
//!
//! - `url` 是非空字符串 → Streamable HTTP；`command` 是非空字符串 → stdio；都没有就报
//!   `MCP server config needs either "command" (stdio) or "url" (http)`；
//! - headers / args / env 的 `${VAR}` 全部按进程环境展开；
//! - **config 里写死的 Authorization 优先**，且此时 401 一律当失败（token 由桌面端刷新）；
//! - 没有显式 Authorization 时，把本机已授权的 token 当 Bearer 带上——刻意**不**给 SDK 传
//!   `authProvider`：SDK 拿到它遇 401 会自己弹浏览器等回环回调，连接就卡死了；
//! - HTTP 侧 401 → `McpAuthRequiredError`（状态标 `needs_auth`）；stdio 侧不做这个转换；
//! - clientInfo：HTTP 用 `meowcode/1.6.0`，stdio 用 `meowcode/1.2.0`（Node 现状，两个分支不同）。

use std::sync::Arc;

use futures_util::future::BoxFuture;
use meow_providers::net::{Headers, Transport as HttpSender};
use serde_json::Value;

use crate::client::{JsonRpcClient, McpClient};
use crate::config::{EnvFn, EnvLookup, McpServerConfig, expand_env_templates};
use crate::errors::{McpFailure, is_unauthorized_error};
use crate::manager::ClientFactory;
use crate::oauth::OAuthProviderFactory;
use crate::transport::http::StreamableHttpTransport;
use crate::transport::stdio::StdioTransport;
use crate::url::parse_url;

/// HTTP 分支的 clientInfo.version
pub const HTTP_CLIENT_VERSION: &str = "1.6.0";
/// stdio 分支的 clientInfo.version（Node 侧没跟上版本号，刻意保持一致）
pub const STDIO_CLIENT_VERSION: &str = "1.2.0";
/// clientInfo.name
pub const CLIENT_NAME: &str = "meowcode";

/// 默认工厂。
pub struct DefaultClientFactory {
    pub env: EnvFn,
    pub http: Arc<dyn HttpSender>,
    pub oauth: Arc<dyn OAuthProviderFactory>,
    pub home_dir: String,
}

impl ClientFactory for DefaultClientFactory {
    fn create<'a>(
        &'a self,
        config: McpServerConfig,
        server_name: Option<String>,
    ) -> BoxFuture<'a, Result<Arc<dyn McpClient>, McpFailure>> {
        Box::pin(async move {
            create_stdio_or_http_client(
                &config,
                server_name.as_deref(),
                &self.env,
                self.http.clone(),
                self.oauth.as_ref(),
                &self.home_dir,
            )
            .await
        })
    }
}

/// `createStdioOrHttpClient(config, serverName)`
pub async fn create_stdio_or_http_client(
    config: &McpServerConfig,
    server_name: Option<&str>,
    env: &EnvFn,
    http: Arc<dyn HttpSender>,
    oauth: &dyn OAuthProviderFactory,
    home_dir: &str,
) -> Result<Arc<dyn McpClient>, McpFailure> {
    let env_lookup: EnvLookup<'_> = env.as_ref();

    if let Some(url) = config.url().filter(|url| !url.is_empty()) {
        let mut headers: Headers = Vec::new();
        if let Some(configured) = config.object_field("headers") {
            for (key, value) in configured {
                let expanded = match value {
                    Value::String(text) => expand_env_templates(text, env_lookup),
                    other => crate::js::js_to_string(other),
                };
                headers.push((key.clone(), expanded));
            }
        }
        let expanded_url = expand_env_templates(url, env_lookup);
        let parsed = parse_url(&expanded_url).ok_or_else(|| McpFailure::plain("Invalid URL"))?;
        // config 里写死的 Authorization 优先，且 401 一律当失败
        let has_auth_header = headers
            .iter()
            .any(|(key, _)| key.to_lowercase() == "authorization");
        let fallback_name = server_name
            .map(str::to_owned)
            .unwrap_or_else(|| parsed.host());
        if !has_auth_header {
            // 已授权的 token 直接当 Bearer 带上；读失败一律当作没有 token
            if let Ok(provider) = oauth.create(config, &fallback_name, home_dir) {
                if let Ok(Some(state)) = provider.tokens().await {
                    if let Some(token) = state.access_token().filter(|token| !token.is_empty()) {
                        headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
                    }
                }
            }
        }

        let href = parsed.href();
        let connect = JsonRpcClient::connect(
            |events| {
                Arc::new(StreamableHttpTransport::new(
                    href.clone(),
                    headers.clone(),
                    http.clone(),
                    events,
                ))
            },
            CLIENT_NAME,
            HTTP_CLIENT_VERSION,
        )
        .await;
        return match connect {
            Ok(client) => Ok(client as Arc<dyn McpClient>),
            Err(error) => {
                if has_auth_header || !is_unauthorized_error(&error.to_probe()) {
                    Err(error)
                } else {
                    Err(McpFailure::AuthRequired {
                        server_name: fallback_name,
                    })
                }
            }
        };
    }

    let Some(command) = config.command().filter(|command| !command.is_empty()) else {
        return Err(McpFailure::plain(
            "MCP server config needs either \"command\" (stdio) or \"url\" (http)",
        ));
    };

    // 子进程环境 = 完整进程环境 + 配置里的 env（展开后覆盖）
    let mut child_env: Vec<(String, String)> = std::env::vars().collect();
    if let Some(configured) = config.object_field("env") {
        for (key, value) in configured {
            let expanded = match value {
                Value::String(text) => expand_env_templates(text, env_lookup),
                other => crate::js::js_to_string(other),
            };
            match child_env.iter_mut().find(|(existing, _)| existing == key) {
                Some(slot) => slot.1 = expanded,
                None => child_env.push((key.clone(), expanded)),
            }
        }
    }
    let args: Vec<String> = config
        .args()
        .map(|items| {
            items
                .iter()
                .map(|arg| match arg {
                    Value::String(text) => expand_env_templates(text, env_lookup),
                    other => crate::js::js_to_string(other),
                })
                .collect()
        })
        .unwrap_or_default();

    let command = command.to_owned();
    let client = JsonRpcClient::connect(
        |events| {
            Arc::new(StdioTransport::new(
                command.clone(),
                args.clone(),
                child_env.clone(),
                events,
            ))
        },
        CLIENT_NAME,
        STDIO_CLIENT_VERSION,
    )
    .await?;
    Ok(client as Arc<dyn McpClient>)
}
