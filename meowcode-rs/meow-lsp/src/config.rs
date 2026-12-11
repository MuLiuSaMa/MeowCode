//! `.meowcode/lsp.json` 的解析与默认值（对齐 `src/lsp/config.ts`）。
//!
//! 逐字节契约：坏配置/缺文件一律回退内置探测且不抛错；`servers` 对象的键序、内置服务器的
//! 覆盖位置（同名覆盖保留原位、新名字追加）、`normalizeServer` 的字段顺序与可选字段缺省都
//! 与 Node 的对象字面量一致。

use serde_json::{Map, Value};

use crate::js::{js_number_value, trim_js};
use crate::path;

pub const DEFAULT_TIMEOUT_MS: f64 = 4_000.0;
pub const TYPESCRIPT_EXTENSIONS: [&str; 8] = ["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"];

/// `.meowcode/lsp.json` 相对工作区的路径（Windows 上是 `.meowcode\lsp.json`）。
pub fn config_relative() -> String {
    path::join(&[".meowcode", "lsp.json"])
}

#[derive(Debug, Clone, PartialEq)]
pub struct LspServerConfig {
    pub command: String,
    pub args: Vec<String>,
    pub extensions: Vec<String>,
    pub language_id: Option<String>,
    pub root_markers: Option<Vec<String>>,
    pub env: Option<Vec<(String, String)>>,
    /// `undefined` 与 `null` 在 Node 里是两回事：前者不写进报文，后者会写 `null`。
    pub initialization_options: Option<Value>,
}

impl LspServerConfig {
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("command".to_owned(), Value::String(self.command.clone()));
        map.insert(
            "args".to_owned(),
            Value::Array(
                self.args
                    .iter()
                    .map(|arg| Value::String(arg.clone()))
                    .collect(),
            ),
        );
        map.insert(
            "extensions".to_owned(),
            Value::Array(
                self.extensions
                    .iter()
                    .map(|ext| Value::String(ext.clone()))
                    .collect(),
            ),
        );
        if let Some(language_id) = &self.language_id {
            map.insert("languageId".to_owned(), Value::String(language_id.clone()));
        }
        if let Some(root_markers) = &self.root_markers {
            map.insert(
                "rootMarkers".to_owned(),
                Value::Array(
                    root_markers
                        .iter()
                        .map(|marker| Value::String(marker.clone()))
                        .collect(),
                ),
            );
        }
        if let Some(env) = &self.env {
            let mut env_map = Map::new();
            for (key, value) in env {
                env_map.insert(key.clone(), Value::String(value.clone()));
            }
            map.insert("env".to_owned(), Value::Object(env_map));
        }
        if let Some(options) = &self.initialization_options {
            map.insert("initializationOptions".to_owned(), options.clone());
        }
        Value::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct TypeScriptConfig {
    pub disabled: bool,
    pub server_path: Option<String>,
}

impl TypeScriptConfig {
    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("disabled".to_owned(), Value::Bool(self.disabled));
        if let Some(server_path) = &self.server_path {
            map.insert("serverPath".to_owned(), Value::String(server_path.clone()));
        }
        Value::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct LspConfig {
    pub disabled: bool,
    pub timeout_ms: f64,
    pub typescript: TypeScriptConfig,
    /// 用 `Vec<(name, config)>` 而不是 map：Node 的对象键序（内置顺序 + 覆盖保留原位 +
    /// 新名字追加）是线上形状的一部分。
    pub servers: Vec<(String, LspServerConfig)>,
}

impl LspConfig {
    pub fn builtin() -> Self {
        Self {
            disabled: false,
            timeout_ms: DEFAULT_TIMEOUT_MS,
            typescript: TypeScriptConfig::default(),
            servers: vec![
                (
                    "pyright".to_owned(),
                    LspServerConfig {
                        command: "pyright-langserver".to_owned(),
                        args: vec!["--stdio".to_owned()],
                        extensions: vec!["py".to_owned(), "pyi".to_owned()],
                        language_id: Some("python".to_owned()),
                        root_markers: Some(vec![
                            "pyproject.toml".to_owned(),
                            "setup.py".to_owned(),
                            "setup.cfg".to_owned(),
                            "requirements.txt".to_owned(),
                        ]),
                        env: None,
                        initialization_options: None,
                    },
                ),
                (
                    "gopls".to_owned(),
                    LspServerConfig {
                        command: "gopls".to_owned(),
                        args: vec![],
                        extensions: vec!["go".to_owned()],
                        language_id: Some("go".to_owned()),
                        root_markers: Some(vec!["go.mod".to_owned(), "go.work".to_owned()]),
                        env: None,
                        initialization_options: None,
                    },
                ),
                (
                    "rust".to_owned(),
                    LspServerConfig {
                        command: "rust-analyzer".to_owned(),
                        args: vec![],
                        extensions: vec!["rs".to_owned()],
                        language_id: Some("rust".to_owned()),
                        root_markers: Some(vec!["Cargo.toml".to_owned()]),
                        env: None,
                        initialization_options: None,
                    },
                ),
                (
                    "clangd".to_owned(),
                    LspServerConfig {
                        command: "clangd".to_owned(),
                        args: vec![],
                        extensions: vec![
                            "c".to_owned(),
                            "h".to_owned(),
                            "cc".to_owned(),
                            "cpp".to_owned(),
                            "cxx".to_owned(),
                            "hpp".to_owned(),
                            "hh".to_owned(),
                        ],
                        language_id: Some("cpp".to_owned()),
                        root_markers: Some(vec![
                            "compile_commands.json".to_owned(),
                            "CMakeLists.txt".to_owned(),
                        ]),
                        env: None,
                        initialization_options: None,
                    },
                ),
            ],
        }
    }

    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("disabled".to_owned(), Value::Bool(self.disabled));
        map.insert("timeoutMs".to_owned(), js_number_value(self.timeout_ms));
        map.insert("typescript".to_owned(), self.typescript.to_value());
        let mut servers = Map::new();
        for (name, server) in &self.servers {
            servers.insert(name.clone(), server.to_value());
        }
        map.insert("servers".to_owned(), Value::Object(servers));
        Value::Object(map)
    }

    pub fn server(&self, name: &str) -> Option<&LspServerConfig> {
        self.servers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, server)| server)
    }

    fn remove_server(&mut self, name: &str) {
        self.servers.retain(|(key, _)| key != name);
    }

    fn set_server(&mut self, name: &str, server: LspServerConfig) {
        if let Some(slot) = self.servers.iter_mut().find(|(key, _)| key == name) {
            slot.1 = server;
        } else {
            self.servers.push((name.to_owned(), server));
        }
    }
}

/// `loadLspConfig` 的返回值 + 期间 `console.warn` 的文案。
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedLspConfig {
    pub config: LspConfig,
    pub warnings: Vec<String>,
}

/// `normalizeExtensions`：只留字符串、去首尾空白、去掉一个前导点、转小写、丢空串。
fn normalize_extensions(raw: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(items)) = raw else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(Value::as_str)
        .map(|item| {
            let trimmed = trim_js(item);
            // `replace(/^\./, "")` 只去一个前导点：`..foo` → `.foo`。
            let without_dot = trimmed.strip_prefix('.').unwrap_or(trimmed);
            without_dot.to_lowercase()
        })
        .filter(|item| !item.is_empty())
        .collect()
}

/// `normalizeServer`：command / extensions 缺一不可，否则整条丢弃。
fn normalize_server(raw: &Value) -> Option<LspServerConfig> {
    let Value::Object(value) = raw else {
        return None;
    };
    let command = value
        .get("command")
        .and_then(Value::as_str)
        .map(trim_js)
        .unwrap_or("");
    if command.is_empty() {
        return None;
    }
    let args = match value.get("args") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    let extensions = normalize_extensions(value.get("extensions"));
    if extensions.is_empty() {
        return None;
    }

    let mut env: Vec<(String, String)> = Vec::new();
    if let Some(Value::Object(entries)) = value.get("env") {
        for (key, entry) in entries {
            if let Some(text) = entry.as_str() {
                env.push((key.clone(), text.to_owned()));
            }
        }
    }

    let language_id = value
        .get("languageId")
        .and_then(Value::as_str)
        .map(trim_js)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);

    let root_markers = match value.get("rootMarkers") {
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
        ),
        _ => None,
    };

    Some(LspServerConfig {
        command: command.to_owned(),
        args,
        extensions,
        language_id,
        root_markers,
        env: if env.is_empty() { None } else { Some(env) },
        initialization_options: value.get("initializationOptions").cloned(),
    })
}

/// `loadLspConfig`：坏配置/缺文件都回退到内置探测，绝不 throw。
pub fn load_lsp_config(workspace: &str) -> LoadedLspConfig {
    let mut config = LspConfig::builtin();
    let mut warnings = Vec::new();

    let raw = match read_config_file(workspace) {
        Ok(Some(raw)) => raw,
        Ok(None) => return LoadedLspConfig { config, warnings },
        Err(message) => {
            warnings.push(format!("[lsp] ignored {}: {message}", config_relative()));
            return LoadedLspConfig { config, warnings };
        }
    };

    // 不是对象（数组/字符串/null）时 Node 直接回退默认值，不告警。
    let Value::Object(raw) = raw else {
        return LoadedLspConfig { config, warnings };
    };

    config.disabled = matches!(raw.get("disabled"), Some(Value::Bool(true)));
    if let Some(timeout) = raw.get("timeoutMs").and_then(Value::as_f64) {
        // JSON 里可以写出 1e400 → Infinity，Node 的 Number.isFinite 会把它挡掉。
        if timeout.is_finite() {
            let rounded = timeout.round();
            config.timeout_ms = rounded.clamp(1_000.0, 30_000.0);
        }
    }

    if let Some(Value::Object(ts)) = raw.get("typescript") {
        config.typescript.disabled = matches!(ts.get("disabled"), Some(Value::Bool(true)));
        if let Some(server_path) = ts.get("serverPath").and_then(Value::as_str) {
            let trimmed = trim_js(server_path);
            if !trimmed.is_empty() {
                config.typescript.server_path = Some(trimmed.to_owned());
            }
        }
    }

    if let Some(Value::Object(servers)) = raw.get("servers") {
        for (name, value) in servers {
            if matches!(value, Value::Bool(false)) {
                config.remove_server(name);
                continue;
            }
            match normalize_server(value) {
                Some(server) => config.set_server(name, server),
                None => warnings.push(format!("[lsp] ignored invalid server config: {name}")),
            }
        }
    }

    LoadedLspConfig { config, warnings }
}

/// 读 `.meowcode/lsp.json`：`Ok(None)` = 文件不存在（Node 静默跳过）。
fn read_config_file(workspace: &str) -> Result<Option<Value>, String> {
    let relative = config_relative();
    let file = resolve_within_workspace(workspace, &relative)?;
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    // V8 的 JSON.parse 报错文案 Rust 复刻不了，契约只比对「告警形状」。
    match serde_json::from_str::<Value>(&text) {
        Ok(mut value) => {
            crate::js::normalize_numbers(&mut value);
            Ok(Some(value))
        }
        Err(error) => Err(error.to_string()),
    }
}

/// `isTypeScriptFile`。
pub fn is_typescript_file(file: &str) -> bool {
    let ext = extension_of(file);
    TYPESCRIPT_EXTENSIONS.contains(&ext.as_str())
}

fn extension_of(file: &str) -> String {
    let ext = path::extname(file);
    let ext = ext.strip_prefix('.').unwrap_or(ext);
    ext.to_lowercase()
}

/// `serverForFile`。
#[derive(Debug, Clone, PartialEq)]
pub enum LspServerRef {
    TypeScript,
    // Box：LspServerConfig 有 240 字节，直接内联会让整个枚举都这么大。
    Server {
        name: String,
        config: Box<LspServerConfig>,
    },
}

pub fn server_for_file(config: &LspConfig, file: &str) -> Option<LspServerRef> {
    if is_typescript_file(file) {
        return if config.typescript.disabled {
            None
        } else {
            Some(LspServerRef::TypeScript)
        };
    }
    let ext = extension_of(file);
    for (name, server) in &config.servers {
        if server.extensions.contains(&ext) {
            return Some(LspServerRef::Server {
                name: name.clone(),
                config: Box::new(server.clone()),
            });
        }
    }
    None
}

/// `supportedExtensions`：TS/JS + 已配置语言的扩展名（去重后保持首次出现顺序）。
pub fn supported_extensions(config: &LspConfig) -> Vec<String> {
    let mut result: Vec<String> = Vec::new();
    let mut push = |ext: &str| {
        if !result.iter().any(|item| item == ext) {
            result.push(ext.to_owned());
        }
    };
    if !config.typescript.disabled {
        for ext in TYPESCRIPT_EXTENSIONS {
            push(ext);
        }
    }
    for (_, server) in &config.servers {
        for ext in &server.extensions {
            push(ext);
        }
    }
    result
}

/// `findExecutable`：在 PATH/PATHEXT 中找可执行文件。
///
/// 参数显式化（而不是读进程环境）：契约录制端与 Rust 端要喂同一份 PATH/PATHEXT。
pub fn find_executable_in(
    command: &str,
    path_env: &str,
    pathext: Option<&str>,
    windows: bool,
) -> Option<String> {
    let trimmed = trim_js(command);
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return if std::path::Path::new(trimmed).exists() {
            Some(trimmed.to_owned())
        } else {
            None
        };
    }

    let extensions: Vec<String> = if windows {
        pathext
            .unwrap_or(".EXE;.CMD;.BAT")
            .split(';')
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect()
    } else {
        vec![String::new()]
    };
    let has_extension = !path::extname(trimmed).is_empty();
    let delimiter = if windows { ';' } else { ':' };

    for dir in path_env.split(delimiter) {
        if dir.is_empty() {
            continue;
        }
        let mut candidates = vec![trimmed.to_owned()];
        if !has_extension {
            candidates.extend(extensions.iter().map(|ext| format!("{trimmed}{ext}")));
        }
        for candidate in candidates {
            let full = path::join(&[dir, &candidate]);
            if std::path::Path::new(&full).exists() {
                return Some(full);
            }
        }
    }
    None
}

/// 读当前进程环境的便捷封装。
pub fn find_executable(command: &str) -> Option<String> {
    find_executable_in(
        command,
        &std::env::var("PATH").unwrap_or_default(),
        std::env::var("PATHEXT").ok().as_deref(),
        path::is_windows(),
    )
}

/// `resolveTypeScriptServer`：从 workspace 向上找 `<node_modules>/typescript/lib/tsserver.js`；
/// linked worktree（`.git` 是文件）回主仓库找。
pub fn resolve_typescript_server(workspace: &str, configured_path: Option<&str>) -> Option<String> {
    if let Some(configured) = configured_path {
        if is_file(configured) {
            return Some(configured.to_owned());
        }
        // 配置失效，继续自动探测。
    }

    let check = |root: &str| -> Option<String> {
        let candidate = path::join(&[root, "node_modules", "typescript", "lib", "tsserver.js"]);
        if is_file(&candidate) {
            Some(candidate)
        } else {
            None
        }
    };

    let start = path::resolve(&[workspace]);
    let mut current = start.clone();
    for _ in 0..8 {
        if let Some(found) = check(&current) {
            return Some(found);
        }
        let parent = path::dirname(&current);
        if parent == current {
            break;
        }
        current = parent;
    }

    // worktree 的 .git 是文件：gitdir 指向主仓库 .git/worktrees/<name>
    let mut probe = start;
    for _ in 0..8 {
        let dot_git = path::join(&[&probe, ".git"]);
        match std::fs::metadata(&dot_git) {
            Ok(info) if info.is_file() => {
                if let Ok(text) = std::fs::read_to_string(&dot_git) {
                    if let Some(git_dir) = parse_gitdir(trim_js(&text)) {
                        let git_dir = path::resolve(&[&probe, &git_dir]);
                        let common_dir = path::resolve(&[&git_dir, "..", ".."]);
                        let repo_root = path::dirname(&common_dir);
                        if let Some(found) = check(&repo_root) {
                            return Some(found);
                        }
                    }
                }
                break;
            }
            Ok(info) if info.is_dir() => break,
            _ => {}
        }
        let parent = path::dirname(&probe);
        if parent == probe {
            break;
        }
        probe = parent;
    }
    None
}

/// `/^gitdir:\s*(.+)$/i`：没有 `m` 标志，所以整段文本必须只有一行。
fn parse_gitdir(text: &str) -> Option<String> {
    if text.contains('\n') {
        return None;
    }
    let rest = text.strip_prefix("gitdir:").or_else(|| {
        // 大小写不敏感
        let head = text.get(..7)?;
        head.eq_ignore_ascii_case("gitdir:").then(|| &text[7..])
    })?;
    let rest = trim_js(rest);
    if rest.is_empty() {
        return None;
    }
    Some(rest.to_owned())
}

fn is_file(path: &str) -> bool {
    std::fs::metadata(path)
        .map(|info| info.is_file())
        .unwrap_or(false)
}

/// `resolveWithinWorkspace`：realpath 后必须在工作区内，否则抛
/// `Path is outside the workspace: <target>`。
pub fn resolve_within_workspace(workspace: &str, target: &str) -> Result<String, String> {
    let real_workspace = canonical_workspace(workspace);
    let real_target = realpath_with_missing_segments(&path::resolve(&[workspace, target]))?;
    if !is_within_workspace(&real_workspace, &real_target) {
        return Err(format!("Path is outside the workspace: {target}"));
    }
    Ok(real_target)
}

fn canonical_workspace(workspace: &str) -> String {
    let resolved = path::resolve(&[workspace]);
    match std::fs::canonicalize(&resolved) {
        Ok(real) => strip_verbatim(&real.to_string_lossy()),
        Err(_) => resolved,
    }
}

fn realpath_with_missing_segments(target: &str) -> Result<String, String> {
    let resolved = path::resolve(&[target]);
    let mut missing: Vec<String> = Vec::new();
    let mut current = resolved.clone();
    loop {
        match std::fs::canonicalize(&current) {
            Ok(real) => {
                let real = strip_verbatim(&real.to_string_lossy());
                if missing.is_empty() {
                    return Ok(real);
                }
                missing.reverse();
                let mut out = real;
                for segment in missing {
                    out = path::join(&[&out, &segment]);
                }
                return Ok(out);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let parent = path::dirname(&current);
                if parent == current {
                    return Ok(resolved);
                }
                missing.push(path::basename(&current));
                current = parent;
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// Rust 的 `canonicalize` 返回 `\\?\D:\...`；libuv 的 realpath（Node 用的是它）会去掉这个前缀。
fn strip_verbatim(value: &str) -> String {
    if let Some(rest) = value.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    value.strip_prefix(r"\\?\").unwrap_or(value).to_owned()
}

fn contains_lexically(base: &str, target: &str) -> bool {
    let relative = path::relative(base, target);
    relative.is_empty() || (!relative.starts_with("..") && !path::is_absolute(&relative))
}

pub fn is_within_workspace(workspace: &str, target: &str) -> bool {
    let resolved_workspace = path::resolve(&[workspace]);
    let resolved_target = path::resolve(&[target]);
    if contains_lexically(&resolved_workspace, &resolved_target) {
        return true;
    }
    contains_lexically(
        &canonical_path_sync(&resolved_workspace),
        &canonical_path_sync(&resolved_target),
    )
}

/// `canonicalPathSync`：展开 8.3 短名与 junction，尾部缺失段拼回去。
pub fn canonical_path_sync(value: &str) -> String {
    realpath_with_missing_segments(value).unwrap_or_else(|_| path::resolve(&[value]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builtin_servers_keep_node_order_and_shape() {
        let config = LspConfig::builtin();
        let names: Vec<&str> = config
            .servers
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        assert_eq!(names, vec!["pyright", "gopls", "rust", "clangd"]);
        assert_eq!(
            crate::js::to_node_json_string(&config.to_value()),
            r#"{"disabled":false,"timeoutMs":4000,"typescript":{"disabled":false},"servers":{"pyright":{"command":"pyright-langserver","args":["--stdio"],"extensions":["py","pyi"],"languageId":"python","rootMarkers":["pyproject.toml","setup.py","setup.cfg","requirements.txt"]},"gopls":{"command":"gopls","args":[],"extensions":["go"],"languageId":"go","rootMarkers":["go.mod","go.work"]},"rust":{"command":"rust-analyzer","args":[],"extensions":["rs"],"languageId":"rust","rootMarkers":["Cargo.toml"]},"clangd":{"command":"clangd","args":[],"extensions":["c","h","cc","cpp","cxx","hpp","hh"],"languageId":"cpp","rootMarkers":["compile_commands.json","CMakeLists.txt"]}}}"#
        );
    }

    #[test]
    fn extensions_are_normalized_like_node() {
        let value = json!([" .FAKE ", "..foo", "", 1, "Py"]);
        assert_eq!(
            normalize_extensions(Some(&value)),
            vec!["fake", ".foo", "py"]
        );
    }

    #[test]
    fn invalid_server_configs_are_dropped() {
        assert!(normalize_server(&json!({ "command": "  " })).is_none());
        assert!(normalize_server(&json!({ "command": "x" })).is_none());
        assert!(normalize_server(&json!({ "command": "x", "extensions": [] })).is_none());
        assert!(normalize_server(&json!("nope")).is_none());
    }

    #[test]
    fn typescript_files_map_to_the_ts_adapter() {
        let config = LspConfig::builtin();
        assert!(is_typescript_file("a.tsx"));
        assert!(!is_typescript_file("a.py"));
        assert_eq!(
            server_for_file(&config, "src/a.ts"),
            Some(LspServerRef::TypeScript)
        );
        assert!(matches!(
            server_for_file(&config, "a.go"),
            Some(LspServerRef::Server { ref name, .. }) if name == "gopls"
        ));
    }
}
