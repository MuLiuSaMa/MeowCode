//! OAuth 相关的 token 存取（`src/plugins/mcp-oauth.ts` 的**文件层**）。
//!
//! 迁移范围（第三档）：
//!
//! - **已迁**：token 文件的定位（`sanitizeServerName` + `<home>/.meowcode/mcp-oauth/<name>.json`）、
//!   `load()` 的 issuer 校验、`tokens()`、`clearTokens()`（只清 `tokens` 与 `codeVerifier`，
//!   保留 DCR 的 `clientInformation`）、`dropStaleCimdClient()`、原子写盘（tmp + rename，0600）。
//! - **未迁**：`prepare()`（回环回调监听 + CIMD 探测）、`ensureAuthorized()`（发现 / DCR /
//!   PKCE / 拉浏览器 / 等回环回调 / 换 token）、`refresh` 链路。
//!   这条交互式流程依赖浏览器与回环 HTTP 服务，本批次没有迁；`authorize()` 因此会以
//!   「OAuth 流程未迁」的明确错误失败，而不是假装成功。
//!
//! `isUnauthorizedError` / `McpAuthRequiredError` 的形状在 [`crate::errors`] 里已经对齐，
//! 连接期 401 → `needs_auth` 的状态机也在 [`crate::manager`] 里完整落地。

use std::path::{Path, PathBuf};

use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use crate::config::{EnvFn, EnvLookup, McpServerConfig, expand_env_templates};
use crate::errors::McpFailure;
use crate::url::parse_url;

/// OAuth provider 的日志器（`(level, message)`）。
pub type OAuthLogFn = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// `OAUTH_DIR = ".meowcode/mcp-oauth"`
pub const OAUTH_DIR: [&str; 2] = [".meowcode", "mcp-oauth"];
/// 默认回环回调端口（CIMD 文档里要能写死）。
pub const DEFAULT_MCP_CALLBACK_PORT: u16 = 53683;
/// 默认 CIMD 文档地址（`MEOWCODE_MIMD_URL` / `MEOWCODE_MCP_CIMD_URL` 可覆盖）。
pub const DEFAULT_MCP_CLIENT_METADATA_URL: &str = "https://meowcode.cn/.well-known/oauth-client";

/// `name.replace(/[^a-zA-Z0-9_-]/g, "_").slice(0, 64) || "server"`
pub fn sanitize_server_name(name: &str) -> String {
    let sanitized: String = name
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    // `slice(0, 64)` 按 UTF-16 码元切；这里字符都已被替换成 ASCII，安全
    let truncated: String = sanitized.chars().take(64).collect();
    if truncated.is_empty() {
        "server".to_owned()
    } else {
        truncated
    }
}

/// token 文件路径。
pub fn token_file_path(home_dir: &str, server_name: &str) -> PathBuf {
    Path::new(home_dir)
        .join(OAUTH_DIR[0])
        .join(OAUTH_DIR[1])
        .join(format!("{}.json", sanitize_server_name(server_name)))
}

/// `createMcpOAuthProvider` 里算出来的 `serverUrl`（token 文件的 issuer）。
pub fn server_url_of(config: &McpServerConfig, env: EnvLookup<'_>) -> Result<String, McpFailure> {
    let raw = config.url().unwrap_or_default();
    let expanded = expand_env_templates(raw, env);
    parse_url(&expanded)
        .map(|url| url.href())
        .ok_or_else(|| McpFailure::plain("Invalid URL"))
}

/// 落盘状态（键序保留读入时的顺序，未知键原样保留）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StoredOAuthState {
    pub raw: Map<String, Value>,
}

impl StoredOAuthState {
    pub fn issuer(&self) -> Option<&str> {
        self.raw.get("issuer").and_then(Value::as_str)
    }

    pub fn tokens(&self) -> Option<&Value> {
        self.raw.get("tokens")
    }

    pub fn access_token(&self) -> Option<&str> {
        self.tokens()
            .and_then(|tokens| tokens.get("access_token"))
            .and_then(Value::as_str)
    }
}

/// `readJsonFile`：ENOENT → `None`；内容损坏 → 调用方按 `catch(() => undefined)` 处理成 `None`。
fn read_state(file: &Path) -> Option<StoredOAuthState> {
    let bytes = std::fs::read(file).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let value: Value = serde_json::from_str(&text).ok()?;
    value
        .as_object()
        .map(|raw| StoredOAuthState { raw: raw.clone() })
}

/// `writeJsonAtomic`：同目录 tmp + datasync + rename；Windows 上 rename 被锁时重试几次。
fn write_json_atomic(file: &Path, state: &StoredOAuthState) -> std::io::Result<()> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let text = serde_json::to_string(&Value::Object(state.raw.clone()))
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tmp = file.with_extension(format!("{}.{}.tmp", std::process::id(), &suffix[..8]));
    {
        use std::io::Write;
        let mut handle = std::fs::File::create(&tmp)?;
        handle.write_all(text.as_bytes())?;
        handle.sync_data()?;
    }
    for attempt in 0..=5 {
        match std::fs::rename(&tmp, file) {
            Ok(()) => break,
            Err(error) => {
                let retryable = matches!(
                    error.kind(),
                    std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::Other
                );
                if attempt == 5 || !retryable {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(error);
                }
                std::thread::sleep(std::time::Duration::from_millis(20 * (attempt + 1)));
            }
        }
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

/// OAuth provider 的抽象（`McpOAuthProvider` 的可迁部分 + 未迁部分的显式失败）。
pub trait OAuthProvider: Send + Sync {
    /// `prepare()`：起回环监听 + 解析 CIMD 候选。
    fn prepare<'a>(&'a self) -> BoxFuture<'a, Result<(), McpFailure>>;
    /// `tokens()`
    fn tokens<'a>(&'a self) -> BoxFuture<'a, Result<Option<StoredOAuthState>, McpFailure>>;
    /// `clearTokens()`：只清 `tokens` 与 `codeVerifier`。
    fn clear_tokens<'a>(&'a self) -> BoxFuture<'a, Result<(), McpFailure>>;
    /// `ensureAuthorized()`：交互式授权全流程。
    fn ensure_authorized<'a>(&'a self) -> BoxFuture<'a, Result<(), McpFailure>>;
    /// `close()`
    fn close<'a>(&'a self) -> BoxFuture<'a, ()>;
}

/// `createMcpOAuthProvider`
pub trait OAuthProviderFactory: Send + Sync {
    fn create(
        &self,
        config: &McpServerConfig,
        server_name: &str,
        home_dir: &str,
    ) -> Result<Arc<dyn OAuthProvider>, McpFailure>;
}

use std::sync::Arc;

/// 默认实现：token 文件读写已迁，交互式授权流程显式报「未迁」。
pub struct TokenFileOAuthProvider {
    file: PathBuf,
    server_url: String,
    /// `config.auth.clientMetadataUrl === ""` 时要作废本地缓存的 CIMD client_id
    drop_stale_cimd: bool,
    log: Option<OAuthLogFn>,
}

impl TokenFileOAuthProvider {
    pub fn new(
        home_dir: &str,
        server_name: &str,
        server_url: String,
        drop_stale_cimd: bool,
        log: Option<OAuthLogFn>,
    ) -> Self {
        Self {
            file: token_file_path(home_dir, server_name),
            server_url,
            drop_stale_cimd,
            log,
        }
    }

    fn log(&self, level: &str, message: &str) {
        if let Some(log) = &self.log {
            log(level, message);
        }
    }

    /// `load()`：读文件、校验 issuer、必要时作废过期的 CIMD client_id。
    fn load(&self) -> StoredOAuthState {
        let stored = read_state(&self.file).unwrap_or_default();
        let mut state = if stored.issuer() == Some(self.server_url.as_str()) {
            stored
        } else {
            StoredOAuthState::default()
        };
        if self.drop_stale_cimd {
            let stale = state
                .raw
                .get("clientInformation")
                .and_then(|info| info.get("client_id"))
                .and_then(Value::as_str)
                .is_some_and(|client_id| client_id.to_lowercase().starts_with("https://"));
            if stale {
                state.raw.shift_remove("clientInformation");
                let _ = write_json_atomic(&self.file, &state);
                self.log(
                    "warn",
                    "dropped stale CIMD client_id from local state; re-registering via DCR",
                );
            }
        }
        state
    }

    fn persist(&self, state: &StoredOAuthState) -> Result<(), McpFailure> {
        write_json_atomic(&self.file, state).map_err(|error| McpFailure::plain(error.to_string()))
    }
}

impl OAuthProvider for TokenFileOAuthProvider {
    fn prepare<'a>(&'a self) -> BoxFuture<'a, Result<(), McpFailure>> {
        Box::pin(async move {
            Err(McpFailure::plain(
                "MCP OAuth interactive flow is not migrated yet (mcp-oauth.ts): prepare() needs the loopback callback server and CIMD probing",
            ))
        })
    }

    fn tokens<'a>(&'a self) -> BoxFuture<'a, Result<Option<StoredOAuthState>, McpFailure>> {
        Box::pin(async move {
            let state = self.load();
            if state.tokens().is_some() {
                Ok(Some(state))
            } else {
                Ok(None)
            }
        })
    }

    fn clear_tokens<'a>(&'a self) -> BoxFuture<'a, Result<(), McpFailure>> {
        Box::pin(async move {
            let mut state = self.load();
            state.raw.shift_remove("tokens");
            state.raw.shift_remove("codeVerifier");
            self.persist(&state)
        })
    }

    fn ensure_authorized<'a>(&'a self) -> BoxFuture<'a, Result<(), McpFailure>> {
        Box::pin(async move {
            Err(McpFailure::plain(
                "MCP OAuth interactive flow is not migrated yet (mcp-oauth.ts): ensureAuthorized() needs browser + loopback callback + token exchange",
            ))
        })
    }

    fn close<'a>(&'a self) -> BoxFuture<'a, ()> {
        Box::pin(async move {})
    }
}

/// 默认工厂：按 `createMcpOAuthProvider` 的参数规则组装 provider。
#[derive(Clone)]
pub struct DefaultOAuthProviderFactory {
    pub env: EnvFn,
    pub log: Option<OAuthLogFn>,
}

impl DefaultOAuthProviderFactory {
    pub fn new(env: EnvFn) -> Self {
        Self { env, log: None }
    }
}

impl OAuthProviderFactory for DefaultOAuthProviderFactory {
    fn create(
        &self,
        config: &McpServerConfig,
        server_name: &str,
        home_dir: &str,
    ) -> Result<Arc<dyn OAuthProvider>, McpFailure> {
        let env = self.env.as_ref();
        let server_url = server_url_of(config, &env)?;
        // `clientMetadataUrl: ""` 才需要作废本地 CIMD client_id（显式关闭 CIMD）
        let drop_stale_cimd = config
            .auth_field("clientMetadataUrl")
            .and_then(Value::as_str)
            .is_some_and(str::is_empty);
        Ok(Arc::new(TokenFileOAuthProvider::new(
            home_dir,
            server_name,
            server_url,
            drop_stale_cimd,
            self.log.clone(),
        )))
    }
}

/// `process.env.MEOWCODE_HOME_DIR || os.homedir()`
pub fn default_home_dir(env: &dyn Fn(&str) -> Option<String>) -> String {
    if let Some(home) = env("MEOWCODE_HOME_DIR").filter(|value| !value.is_empty()) {
        return home;
    }
    for key in ["USERPROFILE", "HOME"] {
        if let Some(home) = env(key).filter(|value| !value.is_empty()) {
            return home;
        }
    }
    ".".to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn server_names_are_sanitized_like_the_regex() {
        assert_eq!(sanitize_server_name("a b/c"), "a_b_c");
        assert_eq!(sanitize_server_name(""), "server");
        assert_eq!(sanitize_server_name(&"x".repeat(100)).len(), 64);
        assert_eq!(sanitize_server_name("中文"), "__");
    }

    #[test]
    fn token_file_path_is_under_the_home_dir() {
        let path = token_file_path("/home/u", "my server");
        assert!(path.ends_with(std::path::Path::new(".meowcode/mcp-oauth/my_server.json")));
    }

    #[test]
    fn clear_tokens_keeps_client_information_and_writes_compact_json() {
        let dir = std::env::temp_dir().join(format!("meow-mcp-oauth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let home = dir.to_str().expect("路径可转字符串");
        let file = token_file_path(home, "demo");
        std::fs::create_dir_all(file.parent().expect("有父目录")).expect("建目录");
        std::fs::write(
            &file,
            serde_json::to_string(&json!({
                "issuer": "https://mcp.example.com/mcp",
                "tokens": { "access_token": "tok", "token_type": "Bearer" },
                "clientInformation": { "client_id": "dcr-client" },
                "codeVerifier": "v"
            }))
            .expect("可序列化"),
        )
        .expect("写 token 文件");

        let provider = TokenFileOAuthProvider::new(
            home,
            "demo",
            "https://mcp.example.com/mcp".to_owned(),
            false,
            None,
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("建 runtime");
        runtime
            .block_on(provider.clear_tokens())
            .expect("清 token 成功");
        let text = std::fs::read_to_string(&file).expect("读回 token 文件");
        assert_eq!(
            text,
            r#"{"issuer":"https://mcp.example.com/mcp","clientInformation":{"client_id":"dcr-client"}}"#
        );

        // issuer 不匹配 → 整个状态作废后重写
        let other = TokenFileOAuthProvider::new(
            home,
            "demo",
            "https://other.example.com/mcp".to_owned(),
            false,
            None,
        );
        runtime
            .block_on(other.clear_tokens())
            .expect("清 token 成功");
        assert_eq!(std::fs::read_to_string(&file).expect("读回"), "{}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn tokens_need_a_matching_issuer() {
        let dir = std::env::temp_dir().join(format!("meow-mcp-oauth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        let home = dir.to_str().expect("路径可转字符串");
        let file = token_file_path(home, "demo");
        std::fs::create_dir_all(file.parent().expect("有父目录")).expect("建目录");
        std::fs::write(
            &file,
            r#"{"issuer":"https://a/mcp","tokens":{"access_token":"tok"}}"#,
        )
        .expect("写 token 文件");
        let provider =
            TokenFileOAuthProvider::new(home, "demo", "https://a/mcp".to_owned(), false, None);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("建 runtime");
        let state = runtime
            .block_on(provider.tokens())
            .expect("读 token 成功")
            .expect("有 token");
        assert_eq!(state.access_token(), Some("tok"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
