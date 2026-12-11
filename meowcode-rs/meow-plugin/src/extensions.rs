//! AI 自建技能 / 插件的宿主（↔ `src/server/extensions.ts` 的 `createExtensionHost`）。
//!
//! `create_skill` / `create_plugin` 两个内置工具只做入参转换；校验、落盘、标记、
//! 热重载与回滚都在这里：
//!
//! - 技能写 `~/.meowcode/skills/<id>/SKILL.md`；
//! - 插件写 `~/.meowcode/plugins/<id>/`（`index.ts` + `plugin.json` + 可选 `ui/client.js`、
//!   `ui/index.html`），并把旧的单文件布局 `<id>.ts` 迁移掉；
//! - 两者都写 `.marketplace/manual-<type>-<id>.json`（「我的」的数据源与卸载凭据），
//!   插件再写 `ai-plugin-<id>.json`（渲染层据此跳过二次授权）。
//!
//! # 与 Node 的差异
//!
//! - **client 语法预检交给宿主**：Node 用 `new Function` 让 V8 报错，Rust 没有 JS 引擎。
//!   [`ExtensionHooks::validate_client`] 默认放行；接入 JS 运行时后才能复刻
//!   `界面代码语法错误：…` 这条分支。
//! - 内置插件 id 表是静态快照（`builtin-meta.ts` 目前只有三项）。新增内置插件时必须同步，
//!   否则 AI 自建插件会占用同名 id。
//! - 写盘失败时的 `error` 是 OS 错误串，与 Node 的 `ENOENT: …` 不逐字节一致（只在磁盘
//!   异常时出现）。
//!
//! 其余字节——校验顺序、错误文案、结果键序、文件内容——与 Node 一致，由
//! `meowcode-rs/fixtures/extensions/` 的录制用例钉住。

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use meow_store::js::{is_js_space, trim_js, utf16_len};
use serde_json::{Map, Value};

use crate::manifest::{PLUGIN_PERMISSIONS, PluginPermission};
use crate::paths;
use crate::text::slice_utf16;

pub const MAX_NAME: usize = 80;
pub const MAX_DESCRIPTION: usize = 200;
pub const MAX_SKILL_BODY: usize = 20_000;
pub const MAX_PLUGIN_CODE: usize = 200_000;
pub const MAX_CLIENT_CODE: usize = 200_000;
pub const MAX_PANEL_HTML: usize = 500_000;

/// `builtinMeta(id)` 的真值来源。`builtin-meta.ts` 的 `BUILTIN_PLUGIN_META` 目前只有这三项。
pub const BUILTIN_PLUGIN_IDS: [&str; 3] = [
    "claude-code-hooks",
    "computer-control",
    "extension-authoring",
];

const ID_ERROR: &str = "id 只能用小写字母、数字和连字符，长度 1-64，且不能以连字符开头";

/// `onPluginsChanged` 的返回值（↔ `{ toolNames?, error? }`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginRefresh {
    /// 非空时进结果的 `toolNames`；空数组等同缺省。
    pub tool_names: Vec<String>,
    /// 真值（非空串）时按加载失败处理：回滚文件并再重载一次。
    pub error: Option<String>,
}

impl PluginRefresh {
    pub fn ok() -> Self {
        Self::default()
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            tool_names: Vec::new(),
            error: Some(message.into()),
        }
    }
}

/// 宿主需要的副作用。默认实现足以跑通：技能创建后什么也不做、插件重载视为成功、
/// 时间取系统时钟、client 不做语法检查。
pub trait ExtensionHooks {
    /// 技能落盘后刷新所有存活 runtime 的 instructions。
    fn on_skill_created(&mut self) {}

    /// 插件落盘后重载插件系统；`Err` 与 [`PluginRefresh::error`] 同义。
    fn on_plugins_changed(&mut self, _id: &str) -> Result<PluginRefresh, String> {
        Ok(PluginRefresh::ok())
    }

    /// `new Date().toISOString()`。
    fn now_iso(&mut self) -> String {
        iso_now()
    }

    /// `new Function(…)` 语法预检；默认不检查。
    fn validate_client(&mut self, _client: &str) -> Result<(), String> {
        Ok(())
    }
}

/// 走真实文件系统的宿主。
pub struct ExtensionHost<'a> {
    home_dir: &'a Path,
    hooks: &'a mut dyn ExtensionHooks,
}

impl<'a> ExtensionHost<'a> {
    pub fn new(home_dir: &'a Path, hooks: &'a mut dyn ExtensionHooks) -> Self {
        Self { home_dir, hooks }
    }

    /// `createSkill`：写 `<home>/.meowcode/skills/<id>/SKILL.md` + manual 标记。
    pub fn create_skill(&mut self, input: &Value) -> Value {
        let id = match input.get("id") {
            Some(Value::String(raw)) => trim_js(raw).to_owned(),
            _ => String::new(),
        };
        if !is_valid_id(&id) {
            return failure("validate", ID_ERROR);
        }
        let name = {
            let normalized = one_line(&text(input.get("name")));
            let sliced = slice_utf16(&normalized, MAX_NAME);
            if sliced.is_empty() {
                id.clone()
            } else {
                sliced
            }
        };
        let description = one_line(&text(input.get("description")));
        if description.is_empty() {
            return failure("validate", "description 必填：用一句话说明何时该用这个技能");
        }
        if utf16_len(&description) > MAX_DESCRIPTION {
            return failure(
                "validate",
                format!("description 过长（最多 {MAX_DESCRIPTION} 字符）"),
            );
        }
        let body = trim_js(&text(input.get("body"))).to_owned();
        if body.is_empty() {
            return failure("validate", "body 必填：技能正文（Markdown）");
        }
        if utf16_len(&body) > MAX_SKILL_BODY {
            return failure(
                "validate",
                format!("技能正文过长（最多 {MAX_SKILL_BODY} 字符）"),
            );
        }

        let skills_dir = self.home_dir.join(".meowcode").join("skills");
        let dir = skills_dir.join(&id);
        if !paths::is_inside(&skills_dir, &dir) {
            return failure("validate", "非法技能 id");
        }
        let file = dir.join("SKILL.md");
        let existed = dir.exists();
        if existed && !can_overwrite(self.home_dir, "skill", &id) {
            return failure(
                "validate",
                format!("技能 {id} 已存在且不是 AI 创建的，拒绝覆盖"),
            );
        }
        let backup = if existed {
            std::fs::read_to_string(&file).ok()
        } else {
            None
        };

        let mut content = String::from("---\n");
        content.push_str(&format!("name: {name}\ndescription: {description}\n"));
        if is_truthy(input.get("always")) {
            content.push_str("always: \"true\"\n");
        }
        content.push_str("---\n\n");
        content.push_str(&body);
        content.push('\n');

        let parsed = frontmatter_meta(&content);
        if parsed.name.as_deref() != Some(name.as_str())
            || parsed.description.as_deref() != Some(description.as_str())
        {
            return failure(
                "validate",
                "名称/介绍含有无法写入 frontmatter 的字符（引号或换行）",
            );
        }

        let added_at = self.hooks.now_iso();
        let home_dir = self.home_dir;
        let target = format!("skills/{id}");
        let outcome = std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(&file, content.as_bytes()))
            .and_then(|()| write_manual_marker(home_dir, "skill", &id, &target, &added_at));
        if let Err(error) = outcome {
            match &backup {
                Some(previous) => {
                    let _ = std::fs::write(&file, previous);
                }
                None => {
                    let _ = std::fs::remove_dir_all(&dir);
                }
            }
            return failure("write", format!("写入技能失败：{error}"));
        }

        self.hooks.on_skill_created();

        let mut result = Map::new();
        result.insert("ok".to_owned(), true.into());
        result.insert("id".to_owned(), id.into());
        result.insert(
            "path".to_owned(),
            file.to_string_lossy().into_owned().into(),
        );
        Value::Object(result)
    }

    /// `createPlugin`：写插件目录包 + 两条标记，并让宿主重载插件系统。
    pub fn create_plugin(&mut self, input: &Value) -> Value {
        let id = match input.get("id") {
            Some(Value::String(raw)) => trim_js(raw).to_owned(),
            _ => String::new(),
        };
        if !is_valid_id(&id) {
            return failure("validate", ID_ERROR);
        }
        let name = slice_utf16(&one_line(&text(input.get("name"))), MAX_NAME);
        let description = slice_utf16(&one_line(&text(input.get("description"))), MAX_DESCRIPTION);
        let code = trim_js(&text(input.get("code"))).to_owned();
        let client = trim_js(&text(input.get("client"))).to_owned();
        let panel = trim_js(&text(input.get("panel"))).to_owned();
        let has_ui = !client.is_empty() || !panel.is_empty();
        let version = {
            let raw = slice_utf16(&one_line(&text(input.get("version"))), 32);
            if raw.is_empty() {
                "0.0.1".to_owned()
            } else {
                raw
            }
        };

        if name.is_empty() {
            return failure("validate", "name 必填：插件的中文显示名");
        }
        if description.is_empty() {
            return failure("validate", "description 必填：一句话介绍");
        }
        if code.is_empty() {
            return failure("validate", "code 必填：插件源码");
        }
        if utf16_len(&code) > MAX_PLUGIN_CODE {
            return failure(
                "validate",
                format!("插件代码过长（最多 {MAX_PLUGIN_CODE} 字符）"),
            );
        }
        if utf16_len(&client) > MAX_CLIENT_CODE {
            return failure(
                "validate",
                format!("界面代码过长（最多 {MAX_CLIENT_CODE} 字符）"),
            );
        }
        if utf16_len(&panel) > MAX_PANEL_HTML {
            return failure(
                "validate",
                format!("面板 HTML 过长（最多 {MAX_PANEL_HTML} 字符）"),
            );
        }
        if !is_valid_version(&version) {
            return failure("validate", "version 只能是字母/数字/.+-，最长 32 字符");
        }
        if !has_export_default(&code) {
            return failure(
                "validate",
                "插件必须用 `export default (api) => { ... }` 导出工厂函数",
            );
        }

        let mut permissions = match input.get("permissions") {
            Some(value) => {
                let Some(items) = value.as_array() else {
                    return failure("validate", "permissions 必须是权限名数组");
                };
                let mut parsed: Vec<PluginPermission> = Vec::new();
                for item in items {
                    let Some(permission) = item.as_str().and_then(PluginPermission::parse) else {
                        return failure("validate", format!("未知权限：{}", js_string(item)));
                    };
                    if !parsed.contains(&permission) {
                        parsed.push(permission);
                    }
                }
                parsed
            }
            None if has_ui => PLUGIN_PERMISSIONS.to_vec(),
            None => vec![
                PluginPermission::Tools,
                PluginPermission::Hooks,
                PluginPermission::Commands,
                PluginPermission::Storage,
            ],
        };

        let mut inferred: Vec<PluginPermission> = Vec::new();
        if uses_register_rpc(&code) {
            inferred.push(PluginPermission::Rpc);
        }
        if !panel.is_empty() {
            inferred.push(PluginPermission::Ui);
        }
        if !client.is_empty() {
            inferred.extend([
                PluginPermission::Ui,
                PluginPermission::Rpc,
                PluginPermission::Storage,
                PluginPermission::Prompt,
            ]);
        }
        for permission in inferred {
            if !permissions.contains(&permission) {
                permissions.push(permission);
            }
        }

        if !client.is_empty() {
            if let Err(message) = self.hooks.validate_client(&client) {
                return failure(
                    "validate",
                    format!("界面代码语法错误：{message}（只能写纯 JS，不能有 import/export/JSX）"),
                );
            }
        }

        if BUILTIN_PLUGIN_IDS.contains(&id.as_str()) {
            return failure("validate", format!("插件 id {id} 是内置插件，不能覆盖"));
        }

        let plugins_dir = self.home_dir.join(".meowcode").join("plugins");
        let layout = PluginPaths::new(&plugins_dir, &id);
        if !paths::is_inside(&plugins_dir, &layout.dir) {
            return failure("validate", "非法插件 id");
        }
        let existed_dir = layout.dir.exists();
        let existed_legacy = layout.legacy.exists();
        if (existed_dir || existed_legacy) && !can_overwrite(self.home_dir, "plugin", &id) {
            return failure(
                "validate",
                format!("插件 {id} 已存在且不是 AI 创建的，拒绝覆盖"),
            );
        }
        let backup = PluginBackup {
            index: read_if(existed_dir, &layout.index),
            manifest: read_if(existed_dir, &layout.manifest),
            client: read_if(existed_dir, &layout.client),
            panel: read_if(existed_dir, &layout.panel),
            legacy: read_if(existed_legacy, &layout.legacy),
        };

        let manifest = {
            let mut object = Map::new();
            object.insert("id".to_owned(), id.clone().into());
            object.insert("name".to_owned(), name.clone().into());
            object.insert("version".to_owned(), version.into());
            object.insert("apiVersion".to_owned(), 2.into());
            object.insert("main".to_owned(), "index.ts".into());
            if !client.is_empty() {
                object.insert("client".to_owned(), "ui/client.js".into());
            }
            object.insert(
                "permissions".to_owned(),
                Value::Array(
                    permissions
                        .iter()
                        .map(|permission| permission.as_str().into())
                        .collect(),
                ),
            );
            let mut rendered = serde_json::to_string_pretty(&Value::Object(object))
                .expect("manifest 只含可序列化字段");
            rendered.push('\n');
            rendered
        };
        let index_content =
            format!("// @meowcode name: {name}\n// @meowcode description: {description}\n{code}\n");

        let outcome = (|| -> std::io::Result<()> {
            std::fs::create_dir_all(layout.dir.join("ui"))?;
            std::fs::write(&layout.index, index_content.as_bytes())?;
            std::fs::write(&layout.manifest, manifest.as_bytes())?;
            if client.is_empty() {
                let _ = std::fs::remove_file(&layout.client);
            } else {
                std::fs::write(&layout.client, format!("{client}\n").as_bytes())?;
            }
            if panel.is_empty() {
                let _ = std::fs::remove_file(&layout.panel);
            } else {
                std::fs::write(&layout.panel, format!("{panel}\n").as_bytes())?;
            }
            remove_file_force(&layout.legacy)
        })();
        if let Err(error) = outcome {
            layout.restore(&backup, existed_dir, existed_legacy);
            return failure("write", format!("写入插件失败：{error}"));
        }

        let refresh = match self.hooks.on_plugins_changed(&id) {
            Ok(refresh) => refresh,
            Err(message) => PluginRefresh::failed(message),
        };
        if let Some(message) = refresh.error.as_deref().filter(|text| !text.is_empty()) {
            layout.restore(&backup, existed_dir, existed_legacy);
            let _ = self.hooks.on_plugins_changed(&id);
            return failure("reload", format!("插件加载失败：{message}"));
        }

        let added_at = self.hooks.now_iso();
        let home_dir = self.home_dir;
        let target = format!("plugins/{id}");
        let mut marker = write_manual_marker(home_dir, "plugin", &id, &target, &added_at);
        if marker.is_ok() {
            let created_at = self.hooks.now_iso();
            marker = write_ai_marker(home_dir, &id, &created_at);
        }
        let marker_error = marker
            .err()
            .map(|error| format!("已创建，但写入标记失败：{error}"));

        let mut result = Map::new();
        result.insert("ok".to_owned(), true.into());
        result.insert("id".to_owned(), id.into());
        result.insert(
            "path".to_owned(),
            layout.dir.to_string_lossy().into_owned().into(),
        );
        if !refresh.tool_names.is_empty() {
            result.insert(
                "toolNames".to_owned(),
                Value::Array(refresh.tool_names.into_iter().map(Value::String).collect()),
            );
        }
        if !client.is_empty() {
            result.insert("client".to_owned(), true.into());
        }
        if !panel.is_empty() {
            result.insert("panel".to_owned(), true.into());
        }
        if let Some(error) = marker_error {
            result.insert("error".to_owned(), error.into());
        }
        Value::Object(result)
    }
}

/// 插件目录包的五个落点。
struct PluginPaths {
    dir: PathBuf,
    index: PathBuf,
    manifest: PathBuf,
    client: PathBuf,
    panel: PathBuf,
    legacy: PathBuf,
}

impl PluginPaths {
    fn new(plugins_dir: &Path, id: &str) -> Self {
        let dir = plugins_dir.join(id);
        Self {
            index: dir.join("index.ts"),
            manifest: dir.join("plugin.json"),
            client: dir.join("ui").join("client.js"),
            panel: dir.join("ui").join("index.html"),
            legacy: plugins_dir.join(format!("{id}.ts")),
            dir,
        }
    }

    /// 覆盖失败时的完整还原：目录三文件 + 旧单文件布局都留过快照。
    fn restore(&self, backup: &PluginBackup, existed_dir: bool, existed_legacy: bool) {
        if existed_dir {
            let _ = std::fs::create_dir_all(self.dir.join("ui"));
            restore_file(&self.index, backup.index.as_deref());
            restore_file(&self.manifest, backup.manifest.as_deref());
            restore_file(&self.client, backup.client.as_deref());
            restore_file(&self.panel, backup.panel.as_deref());
        } else {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
        if existed_legacy {
            restore_file(&self.legacy, backup.legacy.as_deref());
        } else {
            let _ = remove_file_force(&self.legacy);
        }
    }
}

#[derive(Default)]
struct PluginBackup {
    index: Option<String>,
    manifest: Option<String>,
    client: Option<String>,
    panel: Option<String>,
    legacy: Option<String>,
}

#[derive(Default)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
}

fn failure(stage: &str, error: impl Into<String>) -> Value {
    let mut result = Map::new();
    result.insert("ok".to_owned(), false.into());
    result.insert("stage".to_owned(), stage.into());
    result.insert("error".to_owned(), error.into().into());
    Value::Object(result)
}

fn text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(raw)) => {
            let raw = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
            let mut out = String::with_capacity(raw.len());
            let mut chars = raw.chars().peekable();
            while let Some(character) = chars.next() {
                if character == '\r' {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    out.push('\n');
                } else {
                    out.push(character);
                }
            }
            out
        }
        _ => String::new(),
    }
}

/// `value.replace(/\s+/g, " ").trim()`。
fn one_line(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut pending_space = false;
    for character in value.chars() {
        if is_js_space(character) {
            pending_space = true;
            continue;
        }
        if pending_space && !out.is_empty() {
            out.push(' ');
        }
        pending_space = false;
        out.push(character);
    }
    out
}

fn is_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number
            .as_f64()
            .is_none_or(|number| number != 0.0 && !number.is_nan()),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

/// `String(value)`：只用于 `未知权限：${String(permission)}`。
fn js_string(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                integer.to_string()
            } else if let Some(integer) = number.as_u64() {
                integer.to_string()
            } else {
                let float = number.as_f64().unwrap_or(f64::NAN);
                if float == 0.0 {
                    "0".to_owned()
                } else if float.fract() == 0.0 && float.abs() < 1e21 {
                    format!("{float:.0}")
                } else {
                    format!("{float}")
                }
            }
        }
        Value::String(text) => text.clone(),
        Value::Array(items) => items.iter().map(js_string).collect::<Vec<_>>().join(","),
        Value::Object(_) => "[object Object]".to_owned(),
    }
}

fn is_valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && bytes[0] != b'-'
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'-')
}

fn is_valid_version(version: &str) -> bool {
    let bytes = version.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(*byte, b'.' | b'+' | b'-'))
}

fn is_word(character: char) -> bool {
    character.is_ascii_alphanumeric() || character == '_'
}

fn find_word(text: &str, word: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(offset) = text[from..].find(word) {
        let start = from + offset;
        let end = start + word.len();
        let before_ok = start == 0 || !text[..start].chars().next_back().is_some_and(is_word);
        let after_ok = end == text.len() || !text[end..].chars().next().is_some_and(is_word);
        if before_ok && after_ok {
            return Some(start);
        }
        from = end;
    }
    None
}

/// `/\bexport\s+default\b/`。
fn has_export_default(code: &str) -> bool {
    let mut from = 0;
    while let Some(offset) = find_word(&code[from..], "export") {
        let start = from + offset;
        let rest = &code[start + "export".len()..];
        let trimmed = rest.trim_start_matches(is_js_space);
        if trimmed.len() < rest.len() && find_word(trimmed, "default") == Some(0) {
            return true;
        }
        from = start + "export".len();
    }
    false
}

/// `/\bregisterRpc\s*\(/`。
fn uses_register_rpc(code: &str) -> bool {
    let mut from = 0;
    while let Some(offset) = find_word(&code[from..], "registerRpc") {
        let start = from + offset;
        let rest = &code[start + "registerRpc".len()..];
        if rest.trim_start_matches(is_js_space).starts_with('(') {
            return true;
        }
        from = start + "registerRpc".len();
    }
    false
}

/// 已存在时是否允许覆盖：必须是本机制建的（有 manual 标记且没有市场安装标记）。
fn can_overwrite(home_dir: &Path, kind: &str, id: &str) -> bool {
    let marker_dir = home_dir.join(".meowcode").join(".marketplace");
    marker_dir.join(format!("manual-{kind}-{id}.json")).exists()
        && !marker_dir.join(format!("{kind}-{id}.json")).exists()
}

fn read_if(existed: bool, path: &Path) -> Option<String> {
    if existed {
        std::fs::read_to_string(path).ok()
    } else {
        None
    }
}

fn restore_file(target: &Path, content: Option<&str>) {
    match content {
        Some(content) => {
            let _ = std::fs::write(target, content);
        }
        None => {
            let _ = std::fs::remove_file(target);
        }
    }
}

fn remove_file_force(target: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(target) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn write_manual_marker(
    home_dir: &Path,
    kind: &str,
    id: &str,
    target: &str,
    added_at: &str,
) -> std::io::Result<()> {
    let dir = home_dir.join(".meowcode").join(".marketplace");
    std::fs::create_dir_all(&dir)?;
    let mut marker = Map::new();
    marker.insert("id".to_owned(), id.into());
    marker.insert("type".to_owned(), kind.into());
    marker.insert("target".to_owned(), target.into());
    marker.insert("addedAt".to_owned(), added_at.into());
    let rendered = serde_json::to_string(&Value::Object(marker)).expect("标记只含字符串");
    std::fs::write(dir.join(format!("manual-{kind}-{id}.json")), rendered)
}

fn write_ai_marker(home_dir: &Path, id: &str, created_at: &str) -> std::io::Result<()> {
    let dir = home_dir.join(".meowcode").join(".marketplace");
    std::fs::create_dir_all(&dir)?;
    let mut marker = Map::new();
    marker.insert("id".to_owned(), id.into());
    marker.insert("createdAt".to_owned(), created_at.into());
    let mut rendered = serde_json::to_string(&Value::Object(marker)).expect("标记只含字符串");
    rendered.push('\n');
    std::fs::write(dir.join(format!("ai-plugin-{id}.json")), rendered)
}

/// `parseMarkdownFrontmatter` 的 `meta.name` / `meta.description`（只关心这两个键）。
fn frontmatter_meta(raw: &str) -> Frontmatter {
    let mut meta = Frontmatter::default();
    if !raw.starts_with("---\n") {
        return meta;
    }
    let Some(end) = raw[4..].find("\n---").map(|offset| offset + 4) else {
        return meta;
    };
    for line in raw[4..end].split('\n') {
        let line = trim_js(line);
        let Some((key, value)) = split_frontmatter_line(line) else {
            continue;
        };
        let value = strip_edge_quotes(trim_js(value)).to_owned();
        match key.to_ascii_lowercase().as_str() {
            "name" => meta.name = Some(value),
            "description" => meta.description = Some(value),
            _ => {}
        }
    }
    meta
}

/// `^([A-Za-z_][A-Za-z0-9_-]*)\s*:\s*(.*)$` 的键值切分。
fn split_frontmatter_line(line: &str) -> Option<(&str, &str)> {
    let first = line.chars().next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let mut end = first.len_utf8();
    for character in line[end..].chars() {
        if character.is_ascii_alphanumeric() || character == '_' || character == '-' {
            end += character.len_utf8();
        } else {
            break;
        }
    }
    let rest = line[end..].trim_start_matches(is_js_space);
    let value = rest.strip_prefix(':')?;
    Some((&line[..end], value.trim_start_matches(is_js_space)))
}

/// `/^["']|["']$/g`。
fn strip_edge_quotes(value: &str) -> &str {
    let value = value
        .strip_prefix('"')
        .or_else(|| value.strip_prefix('\''))
        .unwrap_or(value);
    value
        .strip_suffix('"')
        .or_else(|| value.strip_suffix('\''))
        .unwrap_or(value)
}

/// `new Date().toISOString()`。
pub fn iso_now() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0);
    format_iso_millis(millis)
}

fn format_iso_millis(millis: i64) -> String {
    let days = millis.div_euclid(86_400_000);
    let rest = millis.rem_euclid(86_400_000);
    let (year, month, day) = civil_from_days(days);
    let hour = rest / 3_600_000;
    let minute = (rest / 60_000) % 60;
    let second = (rest / 1_000) % 60;
    let millisecond = rest % 1_000;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millisecond:03}Z")
}

/// 纪元日起的民用日期（Howard Hinnant 的 `civil_from_days`）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    (year + i64::from(month <= 2), month as u32, day as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_and_versions_match_the_node_patterns() {
        assert!(is_valid_id("word-count"));
        assert!(is_valid_id("a"));
        assert!(is_valid_id(&"a".repeat(64)));
        assert!(!is_valid_id(""));
        assert!(!is_valid_id("-lead"));
        assert!(!is_valid_id("Upper"));
        assert!(!is_valid_id("a/b"));
        assert!(!is_valid_id(&"a".repeat(65)));

        assert!(is_valid_version("0.0.1"));
        assert!(is_valid_version("1.2.3-beta+build"));
        assert!(!is_valid_version("-1"));
        assert!(!is_valid_version("1 2"));
        assert!(!is_valid_version(&"a".repeat(33)));
    }

    #[test]
    fn code_patterns_follow_js_word_boundaries() {
        assert!(has_export_default("export default (api) => {}"));
        assert!(has_export_default("export\n\tdefault function"));
        assert!(!has_export_default("myexport default"));
        assert!(!has_export_default("exports default"));
        assert!(!has_export_default("export defaulted"));

        assert!(uses_register_rpc("api.registerRpc(\"x\", fn)"));
        assert!(uses_register_rpc("api.registerRpc\n(\"x\")"));
        assert!(!uses_register_rpc("api.registerRpcX("));
        assert!(!uses_register_rpc("api.myregisterRpc("));
    }

    #[test]
    fn one_line_collapses_js_whitespace() {
        assert_eq!(one_line("  a \n\t b  "), "a b");
        assert_eq!(one_line("名字\u{3000}\u{FEFF}统计"), "名字 统计");
    }

    #[test]
    fn text_normalizes_bom_and_newlines() {
        assert_eq!(text(Some(&Value::from("\u{FEFF}a\r\nb\rc"))), "a\nb\nc");
        assert_eq!(text(Some(&Value::from(5))), "");
        assert_eq!(text(None), "");
    }

    #[test]
    fn frontmatter_round_trips_unquoted_values() {
        let meta = frontmatter_meta("---\nname: hi\ndescription: a: b\n---\n\nbody\n");
        assert_eq!(meta.name.as_deref(), Some("hi"));
        assert_eq!(meta.description.as_deref(), Some("a: b"));

        let quoted = frontmatter_meta("---\nname: \"hi\"\n---\n");
        assert_eq!(quoted.name.as_deref(), Some("hi"));
    }

    #[test]
    fn iso_formatting_has_millisecond_precision() {
        assert_eq!(format_iso_millis(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_iso_millis(1_766_000_000_123),
            "2025-12-17T19:33:20.123Z"
        );
    }

    #[test]
    fn truthiness_matches_javascript() {
        assert!(is_truthy(Some(&Value::from("x"))));
        assert!(is_truthy(Some(&Value::from(1))));
        assert!(is_truthy(Some(&Value::Array(Vec::new()))));
        assert!(!is_truthy(Some(&Value::from(""))));
        assert!(!is_truthy(Some(&Value::from(0))));
        assert!(!is_truthy(Some(&Value::Null)));
        assert!(!is_truthy(None));
    }
}
