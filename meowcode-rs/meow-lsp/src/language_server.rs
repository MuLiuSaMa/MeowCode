//! 通用 stdio LSP：didOpen/didChange 全文同步 + publishDiagnostics 等待
//! （对齐 `src/lsp/language-server.ts`）。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};
use tokio::sync::Notify;

use crate::abort::AbortSignal;
use crate::client::{LspError, RequestOptions, RpcConnection, RpcOptions, RpcProtocol};
use crate::config::{LspServerConfig, find_executable};
use crate::js::{js_string_of, trim_js, utf16_len};
use crate::path;
use crate::types::{LspDiagnostic, LspUnavailableError, Severity};

/// 读入文件内容的上限（JS 的 `text.length > 2_000_000`，按 UTF-16 码元算）。
const MAX_FILE_UNITS: usize = 2_000_000;
/// `waitForPublish` 的总期限。
const PUBLISH_DEADLINE_MS: u64 = 3_000;
/// 单次等待切片。
const PUBLISH_POLL_MS: u64 = 500;

pub struct LanguageServerOptions {
    pub name: String,
    pub config: LspServerConfig,
    pub workspace: String,
    pub timeout_ms: u64,
}

struct CachedDiagnostics {
    version: Option<f64>,
    #[allow(dead_code)]
    published_at: f64,
    items: Vec<Value>,
}

#[derive(Default)]
struct State {
    connection: Option<RpcConnection>,
    initialized: bool,
    root: String,
    root_uri: String,
    opened: HashMap<String, f64>,
    cache: HashMap<String, CachedDiagnostics>,
    waiters: HashMap<String, Arc<Notify>>,
}

pub struct LanguageServer {
    options: LanguageServerOptions,
    state: Arc<Mutex<State>>,
}

impl LanguageServer {
    pub fn new(options: LanguageServerOptions) -> Self {
        Self {
            options,
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    pub fn server_name(&self) -> &str {
        &self.options.name
    }

    pub async fn diagnose(
        &self,
        files: &[String],
        signal: Option<&AbortSignal>,
    ) -> Result<Vec<LspDiagnostic>, LspError> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        self.ensure_started(&files[0]).await?;

        let mut diagnostics = Vec::new();
        for file in files {
            if signal.is_some_and(AbortSignal::is_aborted) {
                break;
            }
            let Ok(text) = std::fs::read_to_string(file) else {
                continue;
            };
            if utf16_len(&text) > MAX_FILE_UNITS {
                continue;
            }

            let uri = path::to_file_url(file);
            let (next_version, first_open) = {
                let mut state = self.lock();
                let next = state.opened.get(&uri).copied().unwrap_or(0.0) + 1.0;
                let first = !state.opened.contains_key(&uri);
                state.opened.insert(uri.clone(), next);
                (next, first)
            };

            let Some(connection) = self.lock().connection.clone() else {
                break;
            };

            let mut document = Map::new();
            document.insert("uri".to_owned(), Value::String(uri.clone()));
            if first_open {
                document.insert(
                    "languageId".to_owned(),
                    Value::String(
                        self.options
                            .config
                            .language_id
                            .clone()
                            .unwrap_or_else(|| "plaintext".to_owned()),
                    ),
                );
            }
            document.insert(
                "version".to_owned(),
                crate::js::js_number_value(next_version),
            );
            if first_open {
                document.insert("text".to_owned(), Value::String(text.clone()));
                let mut params = Map::new();
                params.insert("textDocument".to_owned(), Value::Object(document));
                connection.notify("textDocument/didOpen", Some(Value::Object(params)));
            } else {
                let mut params = Map::new();
                params.insert("textDocument".to_owned(), Value::Object(document));
                let mut change = Map::new();
                change.insert("text".to_owned(), Value::String(text.clone()));
                params.insert(
                    "contentChanges".to_owned(),
                    Value::Array(vec![Value::Object(change)]),
                );
                connection.notify("textDocument/didChange", Some(Value::Object(params)));
            }

            self.wait_for_publish(&uri, next_version, signal).await;

            let state = self.lock();
            if state.connection.is_none() {
                break;
            }
            if let Some(cached) = state.cache.get(&uri) {
                diagnostics.extend(to_diagnostics(&cached.items, file));
            }
        }
        Ok(diagnostics)
    }

    pub fn dispose(&self) {
        {
            let mut state = self.lock();
            if let Some(connection) = state.connection.take() {
                connection.dispose();
            }
            state.initialized = false;
            state.opened.clear();
            state.cache.clear();
        }
        self.resolve_waiters_all();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("LanguageServer 状态锁")
    }

    async fn ensure_started(&self, file: &str) -> Result<(), LspError> {
        {
            let state = self.lock();
            if state.initialized && state.connection.is_some() {
                return Ok(());
            }
        }

        let Some(executable) = find_executable(&self.options.config.command) else {
            return Err(LspError::Unavailable(LspUnavailableError::new(format!(
                "{}: command not found ({}).",
                self.options.name, self.options.config.command
            ))));
        };

        let root = find_project_root(
            file,
            &self.options.workspace,
            self.options.config.root_markers.as_deref(),
        );
        let root_uri = path::to_file_url(&root);
        {
            let mut state = self.lock();
            state.root = root.clone();
            state.root_uri = root_uri.clone();
        }

        let state_for_request = Arc::clone(&self.state);
        let state_for_notification = Arc::clone(&self.state);
        let state_for_exit = Arc::clone(&self.state);
        let connection = RpcConnection::spawn(RpcOptions {
            command: executable,
            args: self.options.config.args.clone(),
            cwd: root.clone(),
            protocol: RpcProtocol::JsonRpc,
            env: self.options.config.env.clone(),
            on_request: Some(Arc::new(move |method, params| {
                Ok(handle_server_request(&state_for_request, method, params))
            })),
            on_notification: Some(Arc::new(move |method, params| {
                handle_notification(&state_for_notification, method, params);
            })),
            on_exit: Some(Arc::new(move |_code, _signal| {
                let mut state = state_for_exit.lock().expect("LanguageServer 状态锁");
                state.initialized = false;
                drop(state);
                resolve_all(&state_for_exit);
            })),
        })?;

        {
            let mut state = self.lock();
            state.connection = Some(connection.clone());
        }

        let params = initialize_params(&root, &root_uri, &self.options.config);
        let timeout_ms = self.options.timeout_ms.max(10_000);
        match connection
            .request(
                "initialize",
                Some(params),
                RequestOptions {
                    timeout_ms: Some(timeout_ms),
                    signal: None,
                },
            )
            .await
        {
            Ok(_) => {
                connection.notify("initialized", Some(Value::Object(Map::new())));
                self.lock().initialized = true;
                Ok(())
            }
            Err(error) => {
                connection.dispose();
                self.lock().connection = None;
                Err(match error {
                    LspError::Unavailable(unavailable) => LspError::Unavailable(unavailable),
                    other => LspError::Unavailable(LspUnavailableError::new(format!(
                        "{}: initialize failed ({}).",
                        self.options.name,
                        other.message()
                    ))),
                })
            }
        }
    }

    async fn wait_for_publish(&self, uri: &str, min_version: f64, signal: Option<&AbortSignal>) {
        let deadline = Instant::now() + Duration::from_millis(PUBLISH_DEADLINE_MS);
        loop {
            let notify = {
                let mut state = self.lock();
                if state.connection.is_none() {
                    return;
                }
                if let Some(cached) = state.cache.get(uri) {
                    if cached.version.is_none_or(|version| version >= min_version) {
                        return;
                    }
                }
                // 必须把 Notify 存进表里，否则 publishDiagnostics 唤醒不到这个等待者。
                state
                    .waiters
                    .entry(uri.to_owned())
                    .or_insert_with(|| Arc::new(Notify::new()))
                    .clone()
            };
            if signal.is_some_and(AbortSignal::is_aborted) {
                return;
            }
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let wait = (deadline - now).min(Duration::from_millis(PUBLISH_POLL_MS));
            let abort = async {
                match signal {
                    Some(signal) => signal.wait().await,
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                _ = notify.notified() => {}
                _ = tokio::time::sleep(wait) => {}
                _ = abort => return,
            }
        }
    }

    fn resolve_waiters_all(&self) {
        resolve_all(&self.state);
    }
}

fn resolve_all(state: &Arc<Mutex<State>>) {
    let waiters: Vec<Arc<Notify>> = {
        let mut guard = state.lock().expect("LanguageServer 状态锁");
        guard.waiters.drain().map(|(_, notify)| notify).collect()
    };
    for notify in waiters {
        notify.notify_waiters();
    }
}

fn notify_uri(state: &Arc<Mutex<State>>, uri: &str) {
    let notify = {
        let mut guard = state.lock().expect("LanguageServer 状态锁");
        guard
            .waiters
            .entry(uri.to_owned())
            .or_insert_with(|| Arc::new(Notify::new()))
            .clone()
    };
    notify.notify_waiters();
}

/// `toDiagnostics`：range/severity 不全的条目直接丢。
fn to_diagnostics(items: &[Value], file: &str) -> Vec<LspDiagnostic> {
    let mut result = Vec::new();
    for item in items {
        let start = item.get("range").and_then(|range| range.get("start"));
        let Some(start) = start else { continue };
        let (Some(line), Some(character)) = (
            start.get("line").and_then(Value::as_f64),
            start.get("character").and_then(Value::as_f64),
        ) else {
            continue;
        };
        let severity = match item.get("severity").and_then(Value::as_f64) {
            Some(1.0) => Severity::Error,
            Some(2.0) => Severity::Warning,
            _ => continue,
        };
        result.push(LspDiagnostic {
            file: file.to_owned(),
            line: line + 1.0,
            column: character + 1.0,
            severity,
            code: item.get("code").map(js_string_of),
            message: trim_js(&match item.get("message") {
                None | Some(Value::Null) => String::new(),
                Some(message) => js_string_of(message),
            })
            .to_owned(),
            source: item
                .get("source")
                .filter(|source| is_truthy(source))
                .map(js_string_of),
        });
    }
    result
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_none_or(|f| f != 0.0 && !f.is_nan()),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// `handleRequest`：Node 对所有方法都回一个值（默认 `null`），从不报错。
fn handle_server_request(state: &Arc<Mutex<State>>, method: &str, params: &Value) -> Value {
    match method {
        "workspace/configuration" => {
            let items = params.get("items");
            let count = match items {
                Some(Value::Array(items)) => items.len(),
                _ => 0,
            };
            Value::Array(vec![Value::Null; count])
        }
        "workspace/workspaceFolders" => {
            let (root, root_uri) = {
                let guard = state.lock().expect("LanguageServer 状态锁");
                (guard.root.clone(), guard.root_uri.clone())
            };
            let mut folder = Map::new();
            folder.insert("uri".to_owned(), Value::String(root_uri));
            folder.insert("name".to_owned(), Value::String(workspace_name(&root)));
            Value::Array(vec![Value::Object(folder)])
        }
        "workspace/applyEdit" => {
            let mut map = Map::new();
            map.insert("applied".to_owned(), Value::Bool(false));
            Value::Object(map)
        }
        // client/registerCapability、window/showMessageRequest 等一律回 null。
        _ => Value::Null,
    }
}

fn handle_notification(state: &Arc<Mutex<State>>, method: &str, params: &Value) {
    if method != "textDocument/publishDiagnostics" {
        return;
    }
    let Some(uri) = params.get("uri").and_then(Value::as_str) else {
        return;
    };
    let items = match params.get("diagnostics") {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    let version = params.get("version").and_then(Value::as_f64);
    {
        let mut guard = state.lock().expect("LanguageServer 状态锁");
        guard.cache.insert(
            uri.to_owned(),
            CachedDiagnostics {
                version,
                published_at: now_ms(),
                items,
            },
        );
    }
    notify_uri(state, uri);
}

fn now_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

fn workspace_name(root: &str) -> String {
    let base = path::basename(root);
    if base.is_empty() {
        "workspace".to_owned()
    } else {
        base
    }
}

fn initialize_params(root: &str, root_uri: &str, config: &LspServerConfig) -> Value {
    let mut workspace_capabilities = Map::new();
    workspace_capabilities.insert("configuration".to_owned(), Value::Bool(true));
    workspace_capabilities.insert("workspaceFolders".to_owned(), Value::Bool(true));

    let mut synchronization = Map::new();
    synchronization.insert("didSave".to_owned(), Value::Bool(false));
    synchronization.insert("dynamicRegistration".to_owned(), Value::Bool(false));
    let mut publish_diagnostics = Map::new();
    publish_diagnostics.insert("relatedInformation".to_owned(), Value::Bool(false));
    let mut text_document = Map::new();
    text_document.insert("synchronization".to_owned(), Value::Object(synchronization));
    text_document.insert(
        "publishDiagnostics".to_owned(),
        Value::Object(publish_diagnostics),
    );

    let mut capabilities = Map::new();
    capabilities.insert(
        "workspace".to_owned(),
        Value::Object(workspace_capabilities),
    );
    capabilities.insert("textDocument".to_owned(), Value::Object(text_document));

    let mut folder = Map::new();
    folder.insert("uri".to_owned(), Value::String(root_uri.to_owned()));
    folder.insert("name".to_owned(), Value::String(workspace_name(root)));

    let mut client_info = Map::new();
    client_info.insert("name".to_owned(), Value::String("MeowCode".to_owned()));

    let mut params = Map::new();
    params.insert(
        "processId".to_owned(),
        crate::js::js_number_value(f64::from(std::process::id())),
    );
    params.insert("clientInfo".to_owned(), Value::Object(client_info));
    params.insert("rootUri".to_owned(), Value::String(root_uri.to_owned()));
    params.insert("rootPath".to_owned(), Value::String(root.to_owned()));
    params.insert("capabilities".to_owned(), Value::Object(capabilities));
    params.insert(
        "workspaceFolders".to_owned(),
        Value::Array(vec![Value::Object(folder)]),
    );
    if let Some(options) = &config.initialization_options {
        params.insert("initializationOptions".to_owned(), options.clone());
    }
    Value::Object(params)
}

/// `findProjectRoot`：从文件所在目录向上找 rootMarkers，出了工作区就回落到工作区。
pub fn find_project_root(file: &str, workspace: &str, markers: Option<&[String]>) -> String {
    let Some(markers) = markers.filter(|markers| !markers.is_empty()) else {
        return workspace.to_owned();
    };
    let mut current = path::dirname(&path::resolve(&[file]));
    let root = path::resolve(&[workspace]);
    loop {
        for marker in markers {
            if std::path::Path::new(&path::join(&[&current, marker])).exists() {
                return current;
            }
        }
        if current == root {
            break;
        }
        let relative = path::relative(&root, &current);
        if relative.starts_with("..") || path::is_absolute(&relative) {
            break;
        }
        let parent = path::dirname(&current);
        if parent == current {
            break;
        }
        current = parent;
    }
    root
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn diagnostics_skip_entries_without_range_or_severity() {
        let items = vec![
            json!({ "range": { "start": { "line": 0, "character": 0 } }, "severity": 1, "code": "FAKE1", "source": "fake", "message": "  boom  " }),
            json!({ "range": { "start": { "line": 1 } }, "severity": 1 }),
            json!({ "range": { "start": { "line": 1, "character": 2 } }, "severity": 3 }),
            json!({ "range": { "start": { "line": 2, "character": 3 } }, "severity": 2, "message": "warn" }),
        ];
        let result = to_diagnostics(&items, "D:\\a.fake");
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].line, 1.0);
        assert_eq!(result[0].column, 1.0);
        assert_eq!(result[0].message, "boom");
        assert_eq!(result[0].code.as_deref(), Some("FAKE1"));
        assert_eq!(result[1].severity, Severity::Warning);
        assert_eq!(result[1].line, 3.0);
    }
}
