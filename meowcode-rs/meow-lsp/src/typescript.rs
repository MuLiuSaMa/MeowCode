//! tsserver 适配（对齐 `src/lsp/typescript.ts`）。
//!
//! 一个 workspace 一个 tsserver；请求串行由 manager 保证。Node 用 `process.execPath` 拉起
//! `tsserver.js`，Rust 进程不是 node，所以这里显式要求一个 node 可执行路径
//! （`MEOWCODE_NODE` 环境变量优先，缺省 `node`）。

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};

use crate::abort::AbortSignal;
use crate::client::{LspError, RequestOptions, RpcConnection, RpcOptions, RpcProtocol};
use crate::js::{js_string_of, trim_js, utf16_len};
use crate::path;
use crate::types::{LspDiagnostic, Severity};

const MAX_FILE_UNITS: usize = 2_000_000;

pub struct TypeScriptServerOptions {
    pub workspace: String,
    pub server_path: String,
    pub timeout_ms: u64,
    /// 拉起 tsserver.js 的 node 可执行文件（Node 侧是 `process.execPath`）。
    pub node_path: String,
}

#[derive(Default)]
struct State {
    connection: Option<RpcConnection>,
    opened: HashSet<String>,
    project_roots: HashMap<String, String>,
}

pub struct TypeScriptServer {
    options: TypeScriptServerOptions,
    state: Arc<Mutex<State>>,
}

impl TypeScriptServer {
    pub fn new(options: TypeScriptServerOptions) -> Self {
        Self {
            options,
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    pub fn server_name(&self) -> &'static str {
        "typescript"
    }

    pub async fn diagnose(
        &self,
        files: &[String],
        signal: Option<&AbortSignal>,
    ) -> Result<Vec<LspDiagnostic>, LspError> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let connection = self.ensure_connection()?;

        let mut diagnostics = Vec::new();
        let mut succeeded = false;
        let mut first_error: Option<LspError> = None;

        for file in files {
            if signal.is_some_and(AbortSignal::is_aborted) {
                break;
            }
            let Ok(content) = std::fs::read_to_string(file) else {
                continue;
            };
            if utf16_len(&content) > MAX_FILE_UNITS {
                continue;
            }
            let project_root = self.project_root_for(file);

            let outcome = self
                .diagnose_one(&connection, file, &content, &project_root, signal)
                .await;
            match outcome {
                Ok(mut items) => {
                    diagnostics.append(&mut items);
                    succeeded = true;
                }
                Err(error) => {
                    if signal.is_some_and(AbortSignal::is_aborted) {
                        break;
                    }
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }

        if !succeeded {
            if let Some(error) = first_error {
                return Err(error);
            }
        }
        Ok(diagnostics)
    }

    async fn diagnose_one(
        &self,
        connection: &RpcConnection,
        file: &str,
        content: &str,
        project_root: &str,
        signal: Option<&AbortSignal>,
    ) -> Result<Vec<LspDiagnostic>, LspError> {
        let options = RequestOptions {
            timeout_ms: Some(self.options.timeout_ms),
            signal: signal.cloned(),
        };

        let already_open = self.lock().opened.contains(file);
        if !already_open {
            let mut arguments = Map::new();
            arguments.insert("file".to_owned(), Value::String(file.to_owned()));
            arguments.insert("fileContent".to_owned(), Value::String(content.to_owned()));
            arguments.insert(
                "projectRootPath".to_owned(),
                Value::String(project_root.to_owned()),
            );
            connection
                .request("open", Some(Value::Object(arguments)), options.clone())
                .await?;
            self.lock().opened.insert(file.to_owned());
        } else {
            let mut arguments = Map::new();
            arguments.insert("file".to_owned(), Value::String(file.to_owned()));
            connection
                .request("reload", Some(Value::Object(arguments)), options.clone())
                .await?;
        }

        let mut arguments = Map::new();
        arguments.insert("file".to_owned(), Value::String(file.to_owned()));
        let arguments = Value::Object(arguments);

        let semantic = connection
            .request(
                "semanticDiagnosticsSync",
                Some(arguments.clone()),
                options.clone(),
            )
            .await?;
        let syntactic = connection
            .request("syntacticDiagnosticsSync", Some(arguments), options)
            .await?;

        let mut result = map_ts_diagnostics(&semantic, file);
        result.extend(map_ts_diagnostics(&syntactic, file));
        Ok(result)
    }

    pub fn dispose(&self) {
        let mut state = self.lock();
        if let Some(connection) = state.connection.take() {
            connection.dispose();
        }
        state.opened.clear();
        state.project_roots.clear();
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("TypeScriptServer 状态锁")
    }

    fn ensure_connection(&self) -> Result<RpcConnection, LspError> {
        if let Some(connection) = self.lock().connection.clone() {
            return Ok(connection);
        }
        let connection = RpcConnection::spawn(RpcOptions {
            command: self.options.node_path.clone(),
            args: vec![
                self.options.server_path.clone(),
                "--logVerbosity".to_owned(),
                "off".to_owned(),
                "--disableAutomaticTypingAcquisition".to_owned(),
                "--useInferredProjectPerProjectRoot".to_owned(),
            ],
            cwd: self.options.workspace.clone(),
            protocol: RpcProtocol::TsServer,
            env: Some(vec![("ELECTRON_RUN_AS_NODE".to_owned(), "1".to_owned())]),
            on_request: None,
            on_notification: None,
            on_exit: None,
        })?;
        self.lock().connection = Some(connection.clone());
        Ok(connection)
    }

    fn project_root_for(&self, file: &str) -> String {
        if let Some(cached) = self.lock().project_roots.get(file) {
            return cached.clone();
        }
        let workspace = path::resolve(&[&self.options.workspace]);
        let mut current = path::dirname(&path::resolve(&[file]));
        let found = loop {
            let mut hit = None;
            for name in ["tsconfig.json", "jsconfig.json"] {
                if std::path::Path::new(&path::join(&[&current, name])).exists() {
                    hit = Some(current.clone());
                    break;
                }
            }
            if let Some(hit) = hit {
                break hit;
            }
            if current == workspace {
                break workspace.clone();
            }
            let relative = path::relative(&workspace, &current);
            if relative.starts_with("..") || path::is_absolute(&relative) {
                break workspace.clone();
            }
            let parent = path::dirname(&current);
            if parent == current {
                break workspace.clone();
            }
            current = parent;
        };
        self.lock()
            .project_roots
            .insert(file.to_owned(), found.clone());
        found
    }
}

/// `severityOf`：同步接口返回数字（1/0），部分版本/字段返回 "error"/"warning"。
fn severity_of(category: Option<&Value>) -> Option<Severity> {
    match category {
        Some(Value::Number(number)) => match number.as_f64() {
            Some(1.0) => Some(Severity::Error),
            Some(0.0) => Some(Severity::Warning),
            _ => None,
        },
        Some(Value::String(text)) => match text.as_str() {
            "error" => Some(Severity::Error),
            "warning" => Some(Severity::Warning),
            _ => None,
        },
        _ => None,
    }
}

/// `mapTsDiagnostics`：`{ response: [...] }` 与裸数组两种形状都吃。
pub fn map_ts_diagnostics(raw: &Value, fallback_file: &str) -> Vec<LspDiagnostic> {
    let body: &[Value] = match raw {
        Value::Object(map) => match map.get("response") {
            Some(Value::Array(items)) => items,
            _ => &[],
        },
        Value::Array(items) => items,
        _ => &[],
    };

    let mut result = Vec::new();
    for item in body {
        if !item.is_object() {
            continue;
        }
        let start = item.get("start");
        let (Some(line), Some(column)) = (
            start
                .and_then(|start| start.get("line"))
                .and_then(Value::as_f64),
            start
                .and_then(|start| start.get("offset"))
                .and_then(Value::as_f64),
        ) else {
            continue;
        };
        let Some(severity) = severity_of(item.get("category")) else {
            continue;
        };
        let file = match item.get("fileName") {
            Some(Value::String(name)) if !name.is_empty() => name.clone(),
            _ => fallback_file.to_owned(),
        };
        result.push(LspDiagnostic {
            file,
            line,
            column,
            severity,
            code: item
                .get("code")
                .map(|code| format!("TS{}", js_string_of(code))),
            message: trim_js(&match item.get("text") {
                None | Some(Value::Null) => String::new(),
                Some(text) => js_string_of(text),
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn maps_ts_diagnostics_with_ts_prefixed_codes() {
        let raw = json!({
            "response": [
                {
                    "start": { "line": 2, "offset": 3 },
                    "text": " Type 'string' is not assignable to type 'number'. ",
                    "code": 2322,
                    "category": "error",
                    "source": "typescript",
                    "fileName": "D:\\a.ts"
                },
                { "start": { "line": 1 }, "category": "error" },
                { "start": { "line": 1, "offset": 1 }, "category": "suggestion" }
            ]
        });
        let result = map_ts_diagnostics(&raw, "fallback.ts");
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].line, 2.0);
        assert_eq!(result[0].column, 3.0);
        assert_eq!(result[0].code.as_deref(), Some("TS2322"));
        assert_eq!(result[0].file, "D:\\a.ts");
        assert_eq!(
            result[0].message,
            "Type 'string' is not assignable to type 'number'."
        );
    }

    #[test]
    fn accepts_numeric_categories_and_bare_arrays() {
        let raw = json!([
            { "start": { "line": 1, "offset": 1 }, "category": 0, "text": "warn" },
            { "start": { "line": 1, "offset": 1 }, "category": 1, "text": "err" }
        ]);
        let result = map_ts_diagnostics(&raw, "fallback.ts");
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].severity, Severity::Warning);
        assert_eq!(result[1].severity, Severity::Error);
        assert_eq!(result[0].file, "fallback.ts");
    }
}
