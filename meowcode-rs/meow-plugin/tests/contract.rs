//! 插件只读层的契约：`meowcode-rs/fixtures/plugin/` 的 20 条用例由 Node 真实实现录制
//! （`node scripts/rust-plugin-contract.mjs record`），这里逐条重放并**逐字节**比较
//! `serde_json` 的紧凑输出（`preserve_order` 保留键序，所以键序也是断言的一部分）。
//!
//! 唯一的归一化是临时目录：录制里是 `<root>` 占位符 + 正斜杠，重放时把真实根目录的
//! 原生/正斜杠两种写法换回占位符，只在「确实包含根目录」的字符串上转换分隔符，
//! 其余字符（错误文案、正文、命令名）原样比对。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Map, Value};

use meow_hooks::HookName;
use meow_plugin::{
    CommandRoot, CommandSource, ContributionRegistry, LoadOptions, PluginManifest, PluginSource,
    command_roots, discover_available_skills, discover_markdown_commands, discover_plugins,
    expand_command_template, load_plugins_readonly, merge_commands, read_plugin_manifest,
    skill_roots, skill_to_json,
};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/plugin");
const ROOT_PLACEHOLDER: &str = "<root>";

#[derive(Deserialize)]
struct Table {
    cases: Vec<Case>,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct Case {
    name: String,
    kind: String,
    #[serde(default)]
    tree: BTreeMap<String, String>,
    #[serde(default)]
    dirs: Vec<String>,
    #[serde(default)]
    roots: Vec<RootSpec>,
    #[serde(default)]
    entries: Vec<EntrySpec>,
    #[serde(default)]
    workspace: Option<String>,
    #[serde(default)]
    home: Option<String>,
    #[serde(default)]
    builtin: Option<String>,
    #[serde(default)]
    disabled: Vec<String>,
    #[serde(default)]
    ops: Vec<Value>,
    #[serde(default)]
    expand: Vec<ExpandSpec>,
}

#[derive(Deserialize, Clone)]
struct RootSpec {
    dir: String,
    source: String,
}

#[derive(Deserialize, Clone)]
struct EntrySpec {
    entry: String,
    id: String,
}

#[derive(Deserialize, Clone)]
struct ExpandSpec {
    name: String,
    args: String,
}

#[test]
fn plugin_read_layer_matches_the_node_recording_byte_for_byte() {
    let table = load_table();
    assert!(
        table.cases.len() >= 20,
        "用例表看起来被截断了：{}",
        table.cases.len()
    );

    let mut failures = Vec::new();
    for case in &table.cases {
        let root = temp_root(&case.name);
        materialize(&root, case);
        let actual = run_case(&root, case);
        let expected = load_recording(&case.name);
        let actual_text =
            serde_json::to_string(&normalize_value(actual, &root)).expect("实际结果必须可序列化");
        let expected_text = serde_json::to_string(&expected).expect("录制必须可序列化");
        if actual_text != expected_text {
            failures.push(format!(
                "--- {} ---\n期望：{expected_text}\n实际：{actual_text}",
                case.name
            ));
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    assert!(
        failures.is_empty(),
        "{} / {} 条用例与 Node 录制不一致：\n\n{}",
        failures.len(),
        table.cases.len(),
        failures.join("\n\n")
    );
}

fn load_table() -> Table {
    let text = std::fs::read_to_string(Path::new(FIXTURES).join("cases.json"))
        .expect("先跑 `node scripts/rust-plugin-contract.mjs write`");
    serde_json::from_str(&text).expect("cases.json 必须能解析")
}

fn load_recording(name: &str) -> Value {
    let path = Path::new(FIXTURES)
        .join("node")
        .join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} 读不到（{error}）：先跑 `node scripts/rust-plugin-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("录制必须能解析")
}

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-plugin-contract-{}-{name}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("临时目录必须可创建");
    root
}

/// 用例表里的路径是 `/` 分隔的；`Path::join` 不会归一化分隔符。
fn join_relative(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .filter(|part| !part.is_empty())
        .fold(root.to_path_buf(), |accumulator, part| {
            accumulator.join(part)
        })
}

fn substitute(text: &str, root: &Path) -> String {
    text.replace(ROOT_PLACEHOLDER, &root.to_string_lossy())
}

fn materialize(root: &Path, case: &Case) {
    for relative in &case.dirs {
        std::fs::create_dir_all(join_relative(root, relative)).expect("目录必须可创建");
    }
    for (relative, content) in &case.tree {
        let file = join_relative(root, relative);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).expect("父目录必须可创建");
        }
        std::fs::write(&file, content).expect("fixture 文件必须可写");
    }
}

/// 把真实根目录换回 `<root>`；只有包含根目录的字符串才把 `\` 归一成 `/`。
fn normalize_value(value: Value, root: &Path) -> Value {
    match value {
        Value::String(text) => Value::String(normalize_string(&text, root)),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| normalize_value(item, root))
                .collect(),
        ),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, item)| (key, normalize_value(item, root)))
                .collect(),
        ),
        other => other,
    }
}

fn normalize_string(text: &str, root: &Path) -> String {
    let native = root.to_string_lossy();
    let forward = native.replace('\\', "/");
    let mut out = text.to_owned();
    let mut touched = false;
    if !native.is_empty() && out.contains(native.as_ref()) {
        out = out.replace(native.as_ref(), ROOT_PLACEHOLDER);
        touched = true;
    }
    if !forward.is_empty() && out.contains(forward.as_str()) {
        out = out.replace(forward.as_str(), ROOT_PLACEHOLDER);
        touched = true;
    }
    if touched {
        out = out.replace('\\', "/");
    }
    out
}

// ---------------------------------------------------------------------------
// 重放
// ---------------------------------------------------------------------------

fn run_case(root: &Path, case: &Case) -> Value {
    match case.kind.as_str() {
        "discover" => run_discover(root, case),
        "manifest" => run_manifest(root, case),
        "load" => run_load(root, case),
        "registry" => run_registry(root, case),
        "commands" => run_commands(root, case),
        "command-index" => run_command_index(root, case),
        "skills" => run_skills(root, case),
        other => panic!("fixture bug: unknown kind {other}"),
    }
}

fn source_of(name: &str) -> PluginSource {
    match name {
        "project" => PluginSource::Project,
        "user" => PluginSource::User,
        "builtin" => PluginSource::Builtin,
        other => panic!("fixture bug: unknown source {other}"),
    }
}

fn run_discover(root: &Path, case: &Case) -> Value {
    let roots: Vec<meow_plugin::DiscoveryRoot> = case
        .roots
        .iter()
        .map(|spec| {
            meow_plugin::DiscoveryRoot::new(
                PathBuf::from(substitute(&spec.dir, root)),
                source_of(&spec.source),
            )
        })
        .collect();
    discover_plugins(&roots).to_json()
}

fn run_manifest(root: &Path, case: &Case) -> Value {
    let mut results = Vec::new();
    for spec in &case.entries {
        let entry_path = substitute(&spec.entry, root);
        let result = match read_plugin_manifest(Path::new(&entry_path), &spec.id) {
            Ok(None) => Value::Null,
            Ok(Some(manifest)) => serde_json::to_value(manifest).expect("manifest 必须可序列化"),
            Err(failure) => {
                let mut error = Map::new();
                error.insert("error".to_owned(), failure.message.into());
                Value::Object(error)
            }
        };
        let mut entry = Map::new();
        entry.insert("entry".to_owned(), spec.entry.clone().into());
        entry.insert("id".to_owned(), spec.id.clone().into());
        entry.insert("result".to_owned(), result);
        results.push(Value::Object(entry));
    }
    let mut output = Map::new();
    output.insert("results".to_owned(), Value::Array(results));
    Value::Object(output)
}

fn run_load(root: &Path, case: &Case) -> Value {
    let workspace = PathBuf::from(substitute(
        case.workspace.as_deref().expect("load 需要 workspace"),
        root,
    ));
    let home = PathBuf::from(substitute(
        case.home.as_deref().expect("load 需要 home"),
        root,
    ));
    let builtin = PathBuf::from(substitute(
        case.builtin.as_deref().expect("load 需要 builtin"),
        root,
    ));
    let loaded = load_plugins_readonly(&LoadOptions {
        workspace: &workspace,
        home_dir: &home,
        builtin_dir: &builtin,
        disabled: &case.disabled,
    });
    loaded.to_json()
}

fn manifest_from_op(value: &Value) -> Option<PluginManifest> {
    if value.is_null() {
        return None;
    }
    Some(serde_json::from_value(value.clone()).expect("用例里的 manifest 必须合法"))
}

fn find_event(name: &str) -> HookName {
    HookName::parse(name).unwrap_or_else(|| panic!("fixture bug: unknown hook {name}"))
}

struct RegistryReplay {
    registry: ContributionRegistry,
    steps: Vec<Value>,
}

impl RegistryReplay {
    fn new() -> Self {
        Self {
            registry: ContributionRegistry::new(),
            steps: Vec::new(),
        }
    }

    fn step(&mut self, op: &str, result: Result<Value, String>) {
        let mut step = Map::new();
        step.insert("op".to_owned(), op.into());
        match result {
            Ok(value) => {
                step.insert("ok".to_owned(), true.into());
                step.insert("value".to_owned(), value);
            }
            Err(error) => {
                step.insert("ok".to_owned(), false.into());
                step.insert("error".to_owned(), error.into());
            }
        }
        self.steps.push(Value::Object(step));
    }

    fn run(&mut self, root: &Path, op: &Value) {
        let name = op.get("op").and_then(Value::as_str).expect("op.op");
        match name {
            "addPlugin" => {
                let id = op.get("id").and_then(Value::as_str).expect("op.id");
                let source =
                    source_of(op.get("source").and_then(Value::as_str).expect("op.source"));
                let path = substitute(
                    op.get("path").and_then(Value::as_str).expect("op.path"),
                    root,
                );
                let manifest = manifest_from_op(op.get("manifest").unwrap_or(&Value::Null));
                self.registry
                    .add_plugin(id, source, Path::new(&path), manifest);
                self.step(name, Ok(Value::Null));
            }
            "addTool" => {
                let plugin_id = op
                    .get("pluginId")
                    .and_then(Value::as_str)
                    .expect("op.pluginId");
                let tool = op.get("name").and_then(Value::as_str).expect("op.name");
                let result = self.registry.add_tool(plugin_id, tool);
                self.step(name, Ok(result.to_json()));
            }
            "addHook" => {
                let plugin_id = op
                    .get("pluginId")
                    .and_then(Value::as_str)
                    .expect("op.pluginId");
                let event = find_event(op.get("event").and_then(Value::as_str).expect("op.event"));
                let result = self
                    .registry
                    .add_hook(plugin_id, event)
                    .map(|()| Value::Null)
                    .map_err(|failure| failure.to_string());
                self.step(name, result);
            }
            "addCommand" => {
                let plugin_id = op
                    .get("pluginId")
                    .and_then(Value::as_str)
                    .expect("op.pluginId");
                let command = op.get("name").and_then(Value::as_str).expect("op.name");
                let description = op.get("description").and_then(Value::as_str);
                let result = self
                    .registry
                    .add_command(plugin_id, command, description)
                    .map(Value::from)
                    .map_err(|failure| failure.to_string());
                self.step(name, result);
            }
            "addRpc" => {
                let plugin_id = op
                    .get("pluginId")
                    .and_then(Value::as_str)
                    .expect("op.pluginId");
                let method = op.get("method").and_then(Value::as_str).expect("op.method");
                let result = self
                    .registry
                    .add_rpc(plugin_id, method)
                    .map(|()| Value::Null)
                    .map_err(|failure| failure.to_string());
                self.step(name, result);
            }
            "permits" => {
                let plugin_id = op
                    .get("pluginId")
                    .and_then(Value::as_str)
                    .expect("op.pluginId");
                let permission = op
                    .get("permission")
                    .and_then(Value::as_str)
                    .and_then(meow_plugin::PluginPermission::parse)
                    .expect("op.permission");
                let value = self.registry.permits(plugin_id, permission);
                self.step(name, Ok(Value::Bool(value)));
            }
            "toolNamesOf" => {
                let plugin_id = op
                    .get("pluginId")
                    .and_then(Value::as_str)
                    .expect("op.pluginId");
                self.step(
                    name,
                    Ok(Value::Array(
                        self.registry
                            .tool_names_of(plugin_id)
                            .into_iter()
                            .map(Value::from)
                            .collect(),
                    )),
                );
            }
            "hookEventsOf" => {
                let plugin_id = op
                    .get("pluginId")
                    .and_then(Value::as_str)
                    .expect("op.pluginId");
                self.step(
                    name,
                    Ok(Value::Array(
                        self.registry
                            .hook_events_of(plugin_id)
                            .into_iter()
                            .map(Value::from)
                            .collect(),
                    )),
                );
            }
            "hookHandlers" => {
                let event = find_event(op.get("event").and_then(Value::as_str).expect("op.event"));
                self.step(
                    name,
                    Ok(Value::Array(
                        self.registry
                            .hook_handlers(event)
                            .into_iter()
                            .map(Value::from)
                            .collect(),
                    )),
                );
            }
            "rpcMethodsOf" => {
                let plugin_id = op
                    .get("pluginId")
                    .and_then(Value::as_str)
                    .expect("op.pluginId");
                self.step(
                    name,
                    Ok(Value::Array(
                        self.registry
                            .rpc_methods_of(plugin_id)
                            .into_iter()
                            .map(Value::from)
                            .collect(),
                    )),
                );
            }
            "listCommands" => {
                let commands = self
                    .registry
                    .list_commands()
                    .iter()
                    .map(meow_plugin::PluginCommandInfo::to_json)
                    .collect();
                self.step(name, Ok(Value::Array(commands)));
            }
            "listDescriptors" => {
                self.step(name, Ok(Value::Array(self.registry.list_descriptors())));
            }
            "rollback" => {
                let plugin_id = op
                    .get("pluginId")
                    .and_then(Value::as_str)
                    .expect("op.pluginId");
                self.registry.rollback_plugin(plugin_id);
                self.step(name, Ok(Value::Null));
            }
            "unregisterAll" => {
                self.registry.unregister_all();
                self.step(name, Ok(Value::Null));
            }
            other => panic!("fixture bug: unknown registry op {other}"),
        }
    }

    fn snapshot(&self) -> Value {
        let mut snapshot = Map::new();
        snapshot.insert(
            "descriptors".to_owned(),
            Value::Array(self.registry.list_descriptors()),
        );
        snapshot.insert(
            "commands".to_owned(),
            Value::Array(
                self.registry
                    .list_commands()
                    .iter()
                    .map(meow_plugin::PluginCommandInfo::to_json)
                    .collect(),
            ),
        );
        Value::Object(snapshot)
    }
}

fn run_registry(root: &Path, case: &Case) -> Value {
    let mut replay = RegistryReplay::new();
    for op in &case.ops {
        replay.run(root, op);
    }
    let mut output = Map::new();
    output.insert("steps".to_owned(), Value::Array(replay.steps.clone()));
    output.insert("snapshot".to_owned(), replay.snapshot());
    Value::Object(output)
}

fn run_commands(root: &Path, case: &Case) -> Value {
    let roots: Vec<CommandRoot> = case
        .roots
        .iter()
        .map(|spec| {
            CommandRoot::new(
                PathBuf::from(substitute(&spec.dir, root)),
                match spec.source.as_str() {
                    "project" => CommandSource::Project,
                    "user" => CommandSource::User,
                    other => panic!("fixture bug: unknown command source {other}"),
                },
            )
        })
        .collect();
    let markdown = discover_markdown_commands(&roots);
    let expanded = case
        .expand
        .iter()
        .map(|spec| {
            let command = markdown
                .iter()
                .find(|entry| entry.name == spec.name)
                .unwrap_or_else(|| panic!("fixture bug: no markdown command {}", spec.name));
            let mut item = Map::new();
            item.insert("name".to_owned(), spec.name.clone().into());
            item.insert("args".to_owned(), spec.args.clone().into());
            item.insert(
                "output".to_owned(),
                expand_command_template(&command.body, &spec.args).into(),
            );
            Value::Object(item)
        })
        .collect();

    let mut output = Map::new();
    output.insert(
        "markdown".to_owned(),
        Value::Array(markdown.iter().map(|command| command.to_json()).collect()),
    );
    output.insert("expanded".to_owned(), Value::Array(expanded));
    Value::Object(output)
}

fn run_command_index(root: &Path, case: &Case) -> Value {
    let mut replay = RegistryReplay::new();
    for op in &case.ops {
        replay.run(root, op);
    }
    let workspace = PathBuf::from(substitute(
        case.workspace.as_deref().expect("workspace"),
        root,
    ));
    let home = PathBuf::from(substitute(case.home.as_deref().expect("home"), root));
    let markdown = discover_markdown_commands(&command_roots(&workspace, &home));
    let mut output = Map::new();
    output.insert(
        "commands".to_owned(),
        Value::Array(merge_commands(&markdown, &replay.registry)),
    );
    Value::Object(output)
}

fn run_skills(root: &Path, case: &Case) -> Value {
    let workspace = PathBuf::from(substitute(
        case.workspace.as_deref().expect("workspace"),
        root,
    ));
    let home = case
        .home
        .as_deref()
        .map(|value| PathBuf::from(substitute(value, root)));
    let builtin = case
        .builtin
        .as_deref()
        .map(|value| PathBuf::from(substitute(value, root)));
    let skills = discover_available_skills(&workspace, home.as_deref(), builtin.as_deref());
    let mut output = Map::new();
    output.insert(
        "skills".to_owned(),
        Value::Array(skills.iter().map(skill_to_json).collect()),
    );
    Value::Object(output)
}

#[test]
fn skill_roots_keep_the_documented_precedence() {
    let workspace = Path::new("/w");
    let home = Path::new("/h");
    let builtin = Path::new("/b");
    let roots = skill_roots(workspace, Some(home), Some(builtin));
    let dirs: Vec<String> = roots
        .iter()
        .map(|root| root.dir.to_string_lossy().into_owned())
        .collect();
    assert_eq!(roots.len(), 5);
    assert!(dirs[0].ends_with(".meowcode/skills") || dirs[0].ends_with(".meowcode\\skills"));
    assert!(roots[0].source == meow_store::skills::SkillSource::Project);
    assert!(!roots[0].learned);
    assert!(roots[1].learned);
    assert!(roots[2].source == meow_store::skills::SkillSource::User);
    assert!(!roots[2].learned);
    assert!(roots[3].learned);
    assert!(roots[4].source == meow_store::skills::SkillSource::Builtin);
}
