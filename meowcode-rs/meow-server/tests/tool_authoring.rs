//! 工具目录补齐的五个执行器：`diagnostics` / `tool_search` /
//! `plugin_authoring_guide` / `create_skill` / `create_plugin`。
//!
//! 期望文案来自 Node 实跑（`createExtensionHost` + 插件 `execute`），不是手抄：
//! 临时 home 下落盘后比对结果文本、文件树与文件内容。工具定义与 Node
//! `listDynamicToolDefinitions()` 的注册后形态逐字节比对（含 `fitDynamicDefinition`
//! 的 400-token 描述裁剪）。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use meow_core::tools::ToolCallInput;
use meow_server::mcp_tools::McpTools;
use meow_server::tool_authoring::{AuthoringTools, definitions, guide_text, requires_approval};
use meow_server::tool_misc::{DiagnosticsBackend, MiscTools};
use meow_tool_misc::ToolResult;
use meow_tool_misc::misc::DiagnosticsRequest;
use serde_json::{Value, json};

fn call(name: &str, arguments: &str) -> ToolCallInput {
    ToolCallInput {
        id: "call-1".to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("meow-tool-authoring-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录");
    dir
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("读 {} 失败：{error}", path.display()))
}

#[test]
fn plugin_authoring_guide_serves_the_node_sections() {
    let home = temp_dir("guide-home");
    let workspace = temp_dir("guide-ws");
    let tools = AuthoringTools::new(&workspace, &home);

    // `all` 约 4366 token，Node 的动态工具收口会截断并落盘；完整正文只比 section。
    let all = tools
        .execute(&call("plugin_authoring_guide", "{}"))
        .expect("plugin_authoring_guide 属于本批");
    assert!(all.ok, "{}", all.output);
    assert!(all.output.len() < guide_text("all").len());
    assert!(
        all.output.starts_with("## 后端插件（code）"),
        "{}",
        all.output
    );
    assert!(
        all.output.ends_with("缺信息就调用本工具对应 section。"),
        "{}",
        all.output
    );
    assert!(
        all.output.contains("tokens omitted; full output saved to "),
        "{}",
        all.output
    );
    let full = guide_text("all");
    let saved_at = all
        .output
        .split("full output saved to ")
        .nth(1)
        .and_then(|rest| rest.split(" — read that path").next())
        .expect("截断提示里应有落盘路径");
    let spill = workspace.join(saved_at);
    assert!(spill.is_file(), "落盘文件不存在：{}", spill.display());
    assert_eq!(read(&spill), full);

    let backend = tools
        .execute(&call("plugin_authoring_guide", r#"{"section":"backend"}"#))
        .expect("section=backend");
    assert_eq!(backend.output, guide_text("backend"));
    assert!(backend.output.starts_with("## 后端插件（code）"));
    assert!(!backend.output.contains("tokens omitted"));

    let slots = tools
        .execute(&call("plugin_authoring_guide", r#"{"section":"slots"}"#))
        .expect("section=slots");
    assert_eq!(slots.output, guide_text("slots"));
    assert!(slots.output.contains("## 全站 UI 槽位"));
    assert!(
        slots
            .output
            .contains("| `titlebar.actions` | list | 标题栏右侧、窗口控件左侧 | `{}` | 追加 |")
    );

    // 未知 section（含非字符串）回落 all，与 `includes` 检查一致；落盘路径不同，
    // 其余字节一致。
    for raw in [r#"{"section":"nope"}"#, r#"{"section":42}"#] {
        let unknown = tools
            .execute(&call("plugin_authoring_guide", raw))
            .expect("未知 section");
        assert!(unknown.output.starts_with("## 后端插件（code）"));
        assert!(unknown.output.ends_with("缺信息就调用本工具对应 section。"));
        assert!(
            unknown
                .output
                .contains("tokens omitted; full output saved to ")
        );
    }

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn create_skill_writes_the_skill_file_and_marker() {
    let home = temp_dir("skill-home");
    let workspace = temp_dir("skill-ws");
    let tools = AuthoringTools::new(&workspace, &home);

    let outcome = tools
        .execute(&call(
            "create_skill",
            r##"{"id":" weekly-report ","name":"周报","description":"写周报时使用","body":"# 步骤\n1. 收集","always":true}"##,
        ))
        .expect("create_skill 属于本批");
    assert!(outcome.ok, "{}", outcome.output);

    let skill_file = home
        .join(".meowcode")
        .join("skills")
        .join("weekly-report")
        .join("SKILL.md");
    assert_eq!(
        outcome.output,
        format!(
            "技能已创建：weekly-report\n路径：{}\n状态：已安装（「我的」与输入框 / 面板可见），下一轮对话起可被技能索引加载。",
            skill_file.display()
        )
    );
    assert_eq!(
        read(&skill_file),
        "---\nname: 周报\ndescription: 写周报时使用\nalways: \"true\"\n---\n\n# 步骤\n1. 收集\n"
    );
    assert!(
        home.join(".meowcode")
            .join(".marketplace")
            .join("manual-skill-weekly-report.json")
            .is_file()
    );

    // 覆盖：manual 标记存在，允许第二次写。
    let again = tools
        .execute(&call(
            "create_skill",
            r##"{"id":"weekly-report","description":"写周报时使用","body":"# 步骤\n2. 整理"}"##,
        ))
        .expect("create_skill 覆盖");
    assert!(again.ok, "{}", again.output);
    assert!(read(&skill_file).contains("# 步骤\n2. 整理\n"));
    assert!(!read(&skill_file).contains("always:"));

    let invalid = tools
        .execute(&call(
            "create_skill",
            r#"{"id":"Bad_ID","description":"x","body":"y"}"#,
        ))
        .expect("create_skill 校验失败");
    assert!(!invalid.ok);
    assert_eq!(
        invalid.output,
        "创建技能失败（validate）：id 只能用小写字母、数字和连字符，长度 1-64，且不能以连字符开头"
    );

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn create_plugin_writes_the_plugin_package_and_returns_the_node_text() {
    let home = temp_dir("plugin-home");
    let workspace = temp_dir("plugin-ws");
    let tools = AuthoringTools::new(&workspace, &home);

    let outcome = tools
        .execute(&call(
            "create_plugin",
            r#"{"id":"word-count","name":"字数","description":"统计字数","code":"export default (api) => {};"}"#,
        ))
        .expect("create_plugin 属于本批");
    assert!(outcome.ok, "{}", outcome.output);

    let dir = home.join(".meowcode").join("plugins").join("word-count");
    assert_eq!(
        outcome.output,
        format!(
            "插件已创建并加载：word-count\n路径：{}\n状态：已安装（「已加载插件」与「我的」可见），下一轮即可调用新工具；可在插件页停用。",
            dir.display()
        )
    );
    assert_eq!(
        read(&dir.join("index.ts")),
        "// @meowcode name: 字数\n// @meowcode description: 统计字数\nexport default (api) => {};\n"
    );
    assert_eq!(
        read(&dir.join("plugin.json")),
        "{\n  \"id\": \"word-count\",\n  \"name\": \"字数\",\n  \"version\": \"0.0.1\",\n  \"apiVersion\": 2,\n  \"main\": \"index.ts\",\n  \"permissions\": [\n    \"tools\",\n    \"hooks\",\n    \"commands\",\n    \"storage\"\n  ]\n}\n"
    );
    assert!(
        home.join(".meowcode")
            .join(".marketplace")
            .join("manual-plugin-word-count.json")
            .is_file()
    );
    assert!(
        home.join(".meowcode")
            .join(".marketplace")
            .join("ai-plugin-word-count.json")
            .is_file()
    );

    // client / panel 会补 ui/rpc/storage/prompt 权限，并在结果里给两行提示。
    let with_ui = tools
        .execute(&call(
            "create_plugin",
            r#"{"id":"with-ui","name":"界面","description":"带界面","code":"export default (api) => {};","client":"return { apply(ctx) {} };","panel":"<html></html>"}"#,
        ))
        .expect("create_plugin 带界面");
    assert!(with_ui.ok, "{}", with_ui.output);
    assert!(
        with_ui
            .output
            .contains("\n界面：已写入 ui/client.js，槽位随热重载立即生效（AI 创建免二次授权）。")
    );
    assert!(
        with_ui
            .output
            .contains("\n面板：已写入 ui/index.html，可在插件页/「我的」打开面板。")
    );
    let ui_dir = home.join(".meowcode").join("plugins").join("with-ui");
    assert_eq!(
        read(&ui_dir.join("ui").join("client.js")),
        "return { apply(ctx) {} };\n"
    );
    assert_eq!(
        read(&ui_dir.join("ui").join("index.html")),
        "<html></html>\n"
    );
    assert!(read(&ui_dir.join("plugin.json")).contains("\"client\": \"ui/client.js\""));

    let invalid = tools
        .execute(&call(
            "create_plugin",
            r#"{"id":"x","name":"n","description":"d","code":"no export"}"#,
        ))
        .expect("create_plugin 校验失败");
    assert!(!invalid.ok);
    assert_eq!(
        invalid.output,
        "创建插件失败（validate）：插件必须用 `export default (api) => { ... }` 导出工厂函数"
    );

    let _ = std::fs::remove_dir_all(&home);
    let _ = std::fs::remove_dir_all(&workspace);
}

#[test]
fn diagnostics_forwards_the_node_request_to_the_lsp_runner() {
    let root = temp_dir("diagnostics");
    let seen: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
    let recorder = seen.clone();
    let backend: DiagnosticsBackend = Arc::new(move |request: &DiagnosticsRequest| {
        recorder
            .lock()
            .expect("记录锁未被毒化")
            .push(request.to_value());
        ToolResult::output_first("[diagnostics] No errors or warnings.", true)
    });
    let tools = MiscTools::new(&root, &root, false).with_diagnostics(backend);

    let outcome = tools
        .execute(&call("diagnostics", r#"{"path":"src","maxResults":3}"#))
        .expect("注入 LSP 后端后 diagnostics 属于本批");
    assert!(outcome.ok);
    assert_eq!(outcome.output, "[diagnostics] No errors or warnings.");
    {
        let seen = seen.lock().expect("记录锁未被毒化");
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["target"], json!("src"));
        assert_eq!(seen[0]["maxResults"], json!(3));
        assert_eq!(seen[0]["allowOutsideWorkspace"], json!(false));
    }

    // 缺省 path 是 "."（`typeof args.path === "string" ? args.path : "."`）。
    let _ = tools.execute(&call("diagnostics", "{}")).expect("缺省入参");
    assert_eq!(
        seen.lock().expect("记录锁未被毒化")[1]["target"],
        json!(".")
    );

    // 没注入后端时不接：交给兜底分支（Unknown tool）。
    let unwired = MiscTools::new(&root, &root, false);
    assert!(unwired.execute(&call("diagnostics", "{}")).is_none());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn tool_search_without_a_dynamic_table_answers_with_the_node_text() {
    let root = temp_dir("tool-search");
    let tools = MiscTools::new(&root, &root, false).with_tool_search(None);

    let outcome = tools
        .execute(&call("tool_search", r#"{"query":"browser"}"#))
        .expect("接上 tool_search 后属于本批");
    assert!(outcome.ok, "{}", outcome.output);
    assert_eq!(
        outcome.output,
        "No registered tool matches \"browser\". Registered tools: (none). Deferred tools are also listed above — try tool_search again with a keyword from their names."
    );

    let empty = tools
        .execute(&call("tool_search", r#"{"query":"   "}"#))
        .expect("空 query");
    assert!(!empty.ok);
    assert_eq!(empty.output, "tool_search requires a non-empty `query`.");

    // 没接 tool_search 时不接（MCP 层自己分派）。
    let unwired = MiscTools::new(&root, &root, false);
    assert!(
        unwired
            .execute(&call("tool_search", r#"{"query":"x"}"#))
            .is_none()
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn tool_search_delegates_to_the_mcp_registry() {
    let root = temp_dir("tool-search-mcp");
    let home = root.join("home");
    std::fs::create_dir_all(&home).expect("建 home");
    let mcp = Arc::new(McpTools::start(Vec::new(), &home).expect("空 MCP 宿主应能启动"));
    let tools = MiscTools::new(&root, &root, false).with_tool_search(Some(mcp));

    let outcome = tools
        .execute(&call("tool_search", r#"{"query":"browser"}"#))
        .expect("MCP 路由");
    assert!(outcome.ok, "{}", outcome.output);
    assert_eq!(
        outcome.output,
        "No registered tool matches \"browser\". Registered tools: (none). Deferred tools are also listed above — try tool_search again with a keyword from their names."
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn authoring_definitions_match_the_registered_node_bytes() {
    let defs = definitions();
    let names: Vec<&str> = defs
        .iter()
        .map(|definition| definition["function"]["name"].as_str().expect("工具名"))
        .collect();
    // Node 的 `listDynamicToolDefinitions()` 按名升序。
    assert_eq!(
        names,
        vec!["create_plugin", "create_skill", "plugin_authoring_guide"]
    );

    let skill = defs
        .iter()
        .find(|definition| definition["function"]["name"] == json!("create_skill"))
        .expect("create_skill 定义");
    assert_eq!(
        serde_json::to_string(skill).expect("序列化"),
        r#"{"type":"function","function":{"name":"create_skill","description":"创建或覆盖一个 MeowCode 技能：把流程/知识写成 SKILL.md，安装到全局 ~/.meowcode/skills/<id>，创建后立即出现在「我的」与输入框 / 面板，下一轮即可被索引使用。用户要求把某套做法沉淀成可复用技能时调用。","parameters":{"type":"object","properties":{"id":{"type":"string","description":"kebab-case 英文 id（技能目录名），如 weekly-report"},"name":{"type":"string","description":"技能中文显示名（缺省用 id）"},"description":{"type":"string","description":"一句话触发描述：说明什么时候该用这个技能（必填）"},"body":{"type":"string","description":"技能正文 Markdown（不含 frontmatter）"},"always":{"type":"boolean","description":"true = 每轮全文内联进上下文；默认 false，只进索引，按需 read_file 更省 token"}},"required":["id","description","body"],"additionalProperties":false}}}"#
    );

    let plugin = defs
        .iter()
        .find(|definition| definition["function"]["name"] == json!("create_plugin"))
        .expect("create_plugin 定义");
    assert!(
        plugin["function"]["description"]
            .as_str()
            .expect("描述")
            .starts_with("创建或覆盖一个 MeowCode 插件包")
    );
    assert!(
        plugin["function"]["description"]
            .as_str()
            .expect("描述")
            .ends_with(" …"),
        "Node 的 400-token 裁剪会留下省略号：{}",
        plugin["function"]["description"]
    );
    assert_eq!(
        plugin["function"]["parameters"]["required"],
        json!(["id", "name", "description", "code"])
    );

    assert!(requires_approval("create_plugin"));
    assert!(!requires_approval("create_skill"));
    assert!(!requires_approval("plugin_authoring_guide"));
    assert!(!AuthoringTools::handles("tool_search"));
    assert!(AuthoringTools::handles("create_plugin"));
}
