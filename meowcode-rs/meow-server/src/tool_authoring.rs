//! 插件创作三件套：`plugin_authoring_guide` / `create_skill` / `create_plugin`。
//!
//! Node 侧这三个是内置插件 `extension-authoring` 注册的动态工具
//! （`src/plugins/builtin/extension-authoring/index.ts`）：插件只做入参整形，
//! 落盘 / 校验 / 标记 / 回滚都在 `src/server/extensions.ts`。Rust 没有插件 JS 运行时，
//! 所以这里把「工具入口」做成宿主内置：定义照 `registry.ts` 的
//! `addTool` → `registerDynamicTool` 逐字节复刻（参数对象只保留 `type` / `properties` /
//! `required` / `additionalProperties`，再套 `fitDynamicDefinition` 的 400-token 裁剪），
//! 执行走 [`meow_plugin::extensions`]（与 Node 的 `createExtensionHost` 同一套语义），
//! 返回文本按 `index.ts` 的三行模板拼。
//!
//! # 与 Node 的差异
//!
//! - **热重载 / 新工具列表**：Node 的 `onPluginsChanged(id)` 会重载插件并把
//!   `toolNames` 带进结果；Rust 还没有用户插件运行时，默认 hooks 返回空，
//!   因此成功文本里没有 `新工具：…` 这一行（插件的 `onPluginsChanged` 也没做）。
//! - **client 语法预检**：Node 用 `new Function` 检查，Rust 默认放行（见
//!   `meow_plugin::extensions` 的模块文档）。
//! - **审批**：Node 的 `create_plugin` 带 `requiresApproval: true`；宿主若要拦，
//!   用 [`requires_approval`] 判断（工具执行器本身不弹审批）。
//!
//! 输出整形与 Node 的 `executeTool` 动态分支一致：结果统一过
//! [`meow_tool_shared::truncate_with_spill`]（3000 token 预算，超出把全文落盘到
//! `<workspace>/.meowcode/tool-output/` 并留续读指针）。`plugin_authoring_guide("all")`
//! 约 4366 token，Node 也会截断并落盘；不套这一层会多出 3k token 且与 Node 不一致。
//!
//! # 工具定义为什么是「最终形态」
//!
//! Node 把插件工具登记进动态注册表时，`fitDynamicDefinition` 按单工具 400 token
//! 预算逐档裁描述（`src/agent/tools.ts:1129`）。模型实际收到的是裁剪后的定义，
//! 这里直接内嵌那一份（录制脚本：对 `registerDynamicTool` 注册后的
//! `listDynamicToolDefinitions()` 取 `JSON.stringify`）。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use meow_core::tools::{ToolCallInput, ToolOutcome};
use meow_plugin::extensions::{ExtensionHooks, ExtensionHost};
use meow_store::js::trim_js;
use serde_json::{Map, Value};

/// 三个工具名。注册顺序与 `index.ts` 一致；工具目录用 [`definitions`]（按名字升序）。
pub const NAMES: [&str; 3] = ["plugin_authoring_guide", "create_skill", "create_plugin"];

/// `plugin_authoring_guide` 的合法 `section`（`index.ts` 的 includes 列表）。
pub const GUIDE_SECTIONS: [&str; 6] = ["all", "backend", "client", "slots", "pages", "examples"];

/// `create_plugin` 在 Node 里是 `requiresApproval: true`。
pub fn requires_approval(name: &str) -> bool {
    name == "create_plugin"
}

/// `plugin_authoring_guide` 的正文；未知 section 回落到 `all`（与 `pluginAuthoringGuide` 一致）。
pub fn guide_text(section: &str) -> String {
    match section {
        "backend" => GUIDE_BACKEND.to_owned(),
        "client" => GUIDE_CLIENT.to_owned(),
        "slots" => GUIDE_SLOTS.to_owned(),
        "pages" => GUIDE_PAGES.to_owned(),
        "examples" => GUIDE_EXAMPLES.to_owned(),
        _ => all_guide(),
    }
}

fn all_guide() -> String {
    format!(
        "{GUIDE_BACKEND}\n\n{GUIDE_CLIENT}\n\n{GUIDE_SLOTS}\n\n{GUIDE_PAGES}\n\n{GUIDE_EXAMPLES}"
    )
}

/// 三个 `ToolDefinition`（`{ type, function: { name, description, parameters } }`）。
///
/// 顺序 = Node `listDynamicToolDefinitions()` 的按名升序（缓存前缀稳定），
/// 与注册顺序无关。
pub fn definitions() -> Vec<Value> {
    DEFINITIONS
        .iter()
        .map(|text| serde_json::from_str(text).expect("工具定义是合法 JSON"))
        .collect()
}

/// 执行器：`create_skill` / `create_plugin` 落盘到 `<home>/.meowcode/`。
#[derive(Clone)]
pub struct AuthoringTools {
    /// 回合工作区：超长输出落盘到 `<workspace>/.meowcode/tool-output/`（Node 的
    /// `truncateWithSpill(workspace, …)`）。
    workspace: PathBuf,
    home_dir: PathBuf,
    hooks: Arc<Mutex<Box<dyn ExtensionHooks + Send>>>,
}

impl std::fmt::Debug for AuthoringTools {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AuthoringTools")
            .field("workspace", &self.workspace)
            .field("home_dir", &self.home_dir)
            .finish()
    }
}

impl AuthoringTools {
    /// 默认 hooks：技能创建后什么也不做、插件重载视为成功、时间取系统时钟。
    pub fn new(workspace: impl Into<PathBuf>, home_dir: impl Into<PathBuf>) -> Self {
        Self {
            workspace: workspace.into(),
            home_dir: home_dir.into(),
            hooks: Arc::new(Mutex::new(Box::new(NoopHooks))),
        }
    }

    /// 宿主注入 hooks（技能索引刷新 / 插件热重载）。`ExtensionHooks` 不要求 `Send`，
    /// 这里加 `Send` 约束以便跨线程共享（`ToolRunner` 是 `&self` 并发调用）。
    pub fn with_hooks(
        workspace: impl Into<PathBuf>,
        home_dir: impl Into<PathBuf>,
        hooks: Box<dyn ExtensionHooks + Send>,
    ) -> Self {
        Self {
            workspace: workspace.into(),
            home_dir: home_dir.into(),
            hooks: Arc::new(Mutex::new(hooks)),
        }
    }

    /// 这条工具名是否归本批。
    pub fn handles(name: &str) -> bool {
        NAMES.contains(&name)
    }

    /// 执行一次调用；`None` = 不在本批范围。
    ///
    /// 三个工具都在 `executeTool` 的动态分支里，结果统一过 `truncateWithSpill`
    /// （插件 / MCP 工具同一条收口）。这里在出口补上同一层。
    pub fn execute(&self, call: &ToolCallInput) -> Option<ToolOutcome> {
        let input = parse_arguments(&call.arguments);
        let outcome = match call.name.as_str() {
            "plugin_authoring_guide" => self.authoring_guide(&input),
            "create_skill" => self.create_skill(&input),
            "create_plugin" => self.create_plugin(&input),
            _ => return None,
        };
        Some(self.shape(&call.name, outcome))
    }

    /// `truncateWithSpill(workspace, name, result.output)`：只改 output，`ok` 原样。
    fn shape(&self, name: &str, outcome: ToolOutcome) -> ToolOutcome {
        let shaped =
            meow_tool_shared::truncate_with_spill(&self.workspace, name, &outcome.output, None);
        ToolOutcome::text(shaped.output, outcome.ok)
    }

    fn authoring_guide(&self, input: &Value) -> ToolOutcome {
        let raw = as_string(input.get("section"));
        let section = trim_js(&raw);
        let section = if GUIDE_SECTIONS.contains(&section) {
            section
        } else {
            "all"
        };
        ToolOutcome::text_ok(guide_text(section))
    }

    fn create_skill(&self, input: &Value) -> ToolOutcome {
        let raw_id = as_string(input.get("id"));
        let id = trim_js(&raw_id).to_owned();
        let raw_name = as_string(input.get("name"));
        let name = trim_js(&raw_name).to_owned();

        let mut payload = Map::new();
        payload.insert("id".to_owned(), Value::String(id));
        // `...(name ? { name } : {})`
        if !name.is_empty() {
            payload.insert("name".to_owned(), Value::String(name));
        }
        payload.insert(
            "description".to_owned(),
            Value::String(as_string(input.get("description"))),
        );
        payload.insert(
            "body".to_owned(),
            Value::String(as_string(input.get("body"))),
        );
        // `...(input.always === true ? { always: true } : {})`
        if matches!(input.get("always"), Some(Value::Bool(true))) {
            payload.insert("always".to_owned(), Value::Bool(true));
        }

        let mut hooks = self
            .hooks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let result =
            ExtensionHost::new(&self.home_dir, &mut **hooks).create_skill(&Value::Object(payload));
        drop(hooks);
        if !is_ok(&result) {
            return failure("创建技能失败", &result);
        }

        let id = as_string(result.get("id"));
        let path = as_string(result.get("path"));
        ToolOutcome::text_ok(format!(
            "技能已创建：{id}\n路径：{path}\n状态：已安装（「我的」与输入框 / 面板可见），下一轮对话起可被技能索引加载。"
        ))
    }

    fn create_plugin(&self, input: &Value) -> ToolOutcome {
        let raw_id = as_string(input.get("id"));
        let id = trim_js(&raw_id).to_owned();
        let client = as_string(input.get("client"));
        let panel = as_string(input.get("panel"));

        let mut payload = Map::new();
        payload.insert("id".to_owned(), Value::String(id));
        payload.insert(
            "name".to_owned(),
            Value::String(as_string(input.get("name"))),
        );
        payload.insert(
            "description".to_owned(),
            Value::String(as_string(input.get("description"))),
        );
        payload.insert(
            "code".to_owned(),
            Value::String(as_string(input.get("code"))),
        );
        // `...(client ? { client } : {})` / `...(panel ? { panel } : {})`
        if !client.is_empty() {
            payload.insert("client".to_owned(), Value::String(client));
        }
        if !panel.is_empty() {
            payload.insert("panel".to_owned(), Value::String(panel));
        }
        // `Array.isArray(...) ? filter(typeof string) : undefined`，空数组等同缺省
        if let Some(Value::Array(items)) = input.get("permissions") {
            let permissions: Vec<Value> = items
                .iter()
                .filter_map(|item| item.as_str())
                .map(|item| Value::String(item.to_owned()))
                .collect();
            if !permissions.is_empty() {
                payload.insert("permissions".to_owned(), Value::Array(permissions));
            }
        }

        let mut hooks = self
            .hooks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let result =
            ExtensionHost::new(&self.home_dir, &mut **hooks).create_plugin(&Value::Object(payload));
        drop(hooks);
        if !is_ok(&result) {
            return failure("创建插件失败", &result);
        }

        let id = as_string(result.get("id"));
        let path = as_string(result.get("path"));
        let mut output = format!("插件已创建并加载：{id}\n路径：{path}");

        // `result.toolNames?.length ? "\n新工具：…" : ""`
        if let Some(Value::Array(names)) = result.get("toolNames") {
            if !names.is_empty() {
                let names: Vec<String> = names.iter().map(js_string).collect();
                output.push_str(&format!("\n新工具：{}", names.join(", ")));
            }
        }
        if is_true(result.get("client")) {
            output.push_str(
                "\n界面：已写入 ui/client.js，槽位随热重载立即生效（AI 创建免二次授权）。",
            );
        }
        if is_true(result.get("panel")) {
            output.push_str("\n面板：已写入 ui/index.html，可在插件页/「我的」打开面板。");
        }
        if let Some(Value::String(error)) = result.get("error") {
            if !error.is_empty() {
                output.push_str(&format!("\n注意：{error}"));
            }
        }
        output.push_str(
            "\n状态：已安装（「已加载插件」与「我的」可见），下一轮即可调用新工具；可在插件页停用。",
        );
        ToolOutcome::text_ok(output)
    }
}

const GUIDE_BACKEND: &str = r##"## 后端插件（code）

文件形态由 create_plugin 自动生成：plugin.json + index.ts；**不要自己写 manifest**。

```ts
export default (api) => {
  api.registerTool({
    name: "word_count",
    description: "统计文本字数",
    parameters: {
      type: "object",
      properties: { text: { type: "string", description: "要统计的文本" } },
      required: ["text"],
      additionalProperties: false,
    },
    execute: async (input) => ({
      ok: true,
      output: `字数：${String(input.text ?? "").length}`,
    }),
  });
};
```

- execute 入参是 Record<string, unknown>；返回 `{ ok: boolean, output: string }`。失败用 `{ ok: false, output: "原因" }`。
- 工具名用 snake_case，禁止占用内置工具名、task、update_plan 和 browser_ 前缀。
- `requiresApproval: true` 可选：每次调用走用户审批。

### 其它后端 API

- `api.registerCommand({ name, description?, run })`：注册斜杠命令，run 返回字符串。
- `api.registerRpc(method, handler)`：给界面脚本调用；handler(args, { sessionId, workspace })，返回值会 JSON 序列化。
- `api.on(event, handler)`：订阅生命周期。可用事件：
  `tool_call`、`tool_result`、`prompt_submit`、`permission_request`、`turn_start`、`turn_stop`、`turn_end`、`session_start`、`session_end`、`session_info_changed`、`model_switch`、`subagent_start`、`subagent_stop`、`compaction_start`、`compaction_end`、`interrupt`、`tool_execution_start`、`tool_execution_end`、`assistant_message_start`、`assistant_message_end`、`context_inject`、`before_provider_request`。
- `api.storage.get/set/delete`：插件命名空间 KV（异步）。
- `api.logger`、`api.workspace`。
- `api.manifest` / `api.permissions`：只读，通常不需要。"##;

const GUIDE_CLIENT: &str = r##"## 界面插件（client）

纯 JS，无 import / export / JSX / TypeScript。代码会被当成 async 函数体执行，必须返回 `{ apply(ctx) { ... } }`。

可用符号只有 `React`、`ctx`、`styles`、`host`、`pluginId`；`window/document/fetch/setTimeout` 等全局被遮蔽，误用会抛引导错误。定时器用 `ctx.timers`。

```js
return {
  apply(ctx) {
    return ctx.slots.register(
      "session.header.actions",
      { id: "hello", order: 10, title: "Hello" },
      () => React.createElement("button", {
        onClick: () => ctx.actions.toast("hi"),
      }, "Hello"),
    );
  },
};
```

### 槽位

完整槽位表见 `plugin_authoring_guide("slots")`。共 4 种挂载语义：

- `list`：全部渲染，按 `order` 升序。
- `keyed`：按 `entry.key` 命中，同 key 只有 `order` 最小者生效（例如 `message.toolCard` 用工具名）。
- `single`：替换内置区域，`order` 最小者生效；插件崩溃会自动回退内置 UI。
- `wrap`：包裹内置内容，组件收到 `children`；不渲染 children 就等于替换整块区域。
  `order` 最小者最外层。

`id` 在插件内唯一；注册函数返回 disposer。

### ctx

- `ctx.slots.register(slot, entry, component)`，返回 disposer。
- `ctx.pages.register({ id, title, icon?, order? }, component)`：整页注册（见下节）。
- `ctx.tabs.register({ id, title, icon?, order? }, component)`：右侧检查器页签，用 `ctx.actions.openTab(id)` 打开。
- `ctx.hooks.useAppState()`：在组件里订阅 `{ sessionId?, workspace?, theme, locale, view, running, mode }`。
- `ctx.actions`：
  `sendPrompt(text)`、`stopTurn()`、`insertComposerText(text)`、`openFile(path)`、
  `openPanel(pluginId)`、`openTab(tabId, pluginId?)`、`toast(message, kind?)`、`openExternal(url)`、
  `openPage(pageId, pluginId?)`、`openView("chat"|"settings"|"plugins"|"git"|"automation"|"architecture")`、`showChat()`。
- `ctx.window`：`minimize()`、`toggleMaximize()`、`close()`、`isMaximized()`、`onStateChange(fn)`。
- `ctx.store.getState()` / `ctx.store.subscribe(fn)`。
- `ctx.rpc.call(method, args?)`：调用后端 `registerRpc` 注册的方法。
- `ctx.storage.get/set/delete`。
- `ctx.timers.setTimeout/setInterval(fn, ms)`，返回 disposer。
- `styles.insert(css)`：注入样式，卸载自动移除。
- `ctx.logger`。

### 主题与布局

- 用主题变量而不是写死颜色：`--bg`、`--bg-panel`、`--bg-elevated`、`--fg`、`--fg-subtle`、`--border`、`--card`、`--accent`、`--danger`、`--radius-sm/md/lg/xl`、`--font-sans`。
- wrap 槽位若只是附加 DOM，根节点用 `display: contents`，避免破坏宿主 flex/高度。
- `shell.overlay` 层是 `pointer-events:none`；浮层根节点自己设 `pointerEvents:"auto"`。
- 替换标题栏/窗口控件时，拖动区用 `WebkitAppRegion:"drag"`，按钮内用 `"no-drag"`。"##;

const GUIDE_SLOTS: &str = r##"## 全站 UI 槽位

**导航 / 标题栏**

| 槽位 | kind | 位置 | props | 风险 |
|---|---|---|---|---|
| `pages` | page | 左侧导航 + 主内容整页 | `{ view: string; sessionId?: string; workspace?: string }` | 追加 |
| `rail.actions` | list | 左侧导航按钮区 | `{ view: string }` | 追加 |
| `rail.footer.actions` | list | 左侧导航栏底部（更新图标上方） | `{}` | 追加 |
| `titlebar.actions` | list | 标题栏右侧、窗口控件左侧 | `{}` | 追加 |
| `titlebar.leading` | list | 标题栏 Logo / 公告之后、右侧动作之前 | `{}` | 追加 |
| `titlebar.controls` | single | 标题栏最右侧窗口控件组 | `{ maximized: boolean }` | 替换内置 |
| `conversations.header.actions` | list | 会话列表「新聊天」行 | `{}` | 追加 |
| `conversations.footer` | list | 会话列表底部 | `{}` | 追加 |

**外壳（可包裹/替换）**

| 槽位 | kind | 位置 | props | 风险 |
|---|---|---|---|---|
| `shell.root` | wrap | 应用最外层（含标题栏、导航、主内容） | `{} & { children }` | 包裹内置 |
| `shell.titlebar` | wrap | 顶部标题栏整体 | `{ announcements: boolean } & { children }` | 包裹内置 |
| `shell.rail` | wrap | 左侧导航栏整体 | `{ view: string } & { children }` | 包裹内置 |
| `shell.conversations` | wrap | 左列会话列表 / 各视图导航 | `{ view: string } & { children }` | 包裹内置 |
| `shell.content` | wrap | 主内容面板（聊天/设置/插件页等所有视图） | `{ view: string } & { children }` | 包裹内置 |
| `shell.inspector` | wrap | 右侧检查器整体 | `{ open: boolean } & { children }` | 包裹内置 |
| `shell.overlay` | list | 全窗口 fixed 浮层 | `{ view: string }` | 追加 |

**右侧检查器**

| 槽位 | kind | 位置 | props | 风险 |
|---|---|---|---|---|
| `home.widgets` | list | 右栏首页统计卡下方 | `{}` | 追加 |
| `rightpanel.tabs` | tab | 右侧检查器页签（组件注册） | `{ sessionId?: string; workspace?: string; tabId: string }` | 追加 |

**聊天与消息**

| 槽位 | kind | 位置 | props | 风险 |
|---|---|---|---|---|
| `session.header.actions` | list | 会话标题栏右侧 | `{ sessionId?: string; running: boolean; mode: string }` | 追加 |
| `session.header.leading` | list | 会话标题左侧 | `{ sessionId?: string; title?: string; workspace?: string }` | 追加 |
| `chat.view` | wrap | 聊天区（消息流 + 输入框） | `{ sessionId?: string; workspace?: string; streaming: boolean; canUse: boolean; items: unknown[] } & { children }` | 包裹内置 |
| `chat.empty` | single | 空会话欢迎区 | `{ canUse: boolean }` | 替换内置 |
| `message.list.before` | list | 消息流顶部 | `{ count: number; loading: boolean }` | 追加 |
| `message.list.after` | list | 消息流底部（建议行之后） | `{ count: number; loading: boolean }` | 追加 |
| `timeline.turn.tail` | list | 每轮末尾耗时条之后 | `{ turnIndex: number; durationMs?: number; endedAt?: string; usage?: unknown; markdown: string }` | 追加 |
| `message.user.before` | list | 用户消息气泡上方 | `{ content: string; images?: unknown[]; messageIndex?: number }` | 追加 |
| `message.user.after` | list | 用户消息气泡下方 | `{ content: string; images?: unknown[]; messageIndex?: number }` | 追加 |
| `message.user.actions` | list | 用户消息 hover 操作区 | `{ content: string; images?: unknown[]; messageIndex?: number }` | 追加 |
| `message.assistant.before` | list | 助手消息上方 | `{ content: string; streaming: boolean; messageIndex?: number }` | 追加 |
| `message.assistant.after` | list | 助手消息下方 | `{ content: string; streaming: boolean; messageIndex?: number }` | 追加 |
| `message.assistant.body` | wrap | 助手 Markdown 正文 | `{ content: string; streaming: boolean; messageIndex?: number } & { children }` | 包裹内置 |
| `message.assistant.actions` | list | 助手消息操作区 | `{ content: string; streaming: boolean; messageIndex?: number }` | 追加 |
| `message.toolCard` | keyed | 工具行展开体（entry.key = 工具名） | `{ tool: unknown; status: string }` | 替换内置 |

**设置页**

| 槽位 | kind | 位置 | props | 风险 |
|---|---|---|---|---|
| `settings.view` | wrap | 设置页正文 | `{ section: string } & { children }` | 包裹内置 |
| `settings.sections` | list | 设置页导航 + 正文分区 | `{}` | 追加 |

**输入框**

| 槽位 | kind | 位置 | props | 风险 |
|---|---|---|---|---|
| `composer.banner` | list | 输入框上方横幅 | `{ text: string }` | 追加 |
| `composer.actions` | list | 输入框左工具区 | `{ text: string; setText: (text: string) => void; submit: () => void; disabled: boolean }` | 追加 |
| `composer.before` | list | 输入框卡片上方 | `{ text: string; disabled: boolean }` | 追加 |
| `composer.right` | list | 输入框右工具区（模型选择器前） | `{ text: string; disabled: boolean }` | 追加 |
| `composer.submit` | single | 发送 / 停止按钮 | `{ text: string; streaming: boolean; disabled: boolean; send: () => void; stop: () => void }` | 替换内置 |
| `composer.wrap` | wrap | 整个输入框卡片 | `{ text: string; setText: (text: string) => void; send: () => void; stop: () => void; streaming: boolean; disabled: boolean } & { children }` | 包裹内置 |

**文件树**

| 槽位 | kind | 位置 | props | 风险 |
|---|---|---|---|---|
| `fileTree.contextMenu` | list | 右侧文件树右键菜单 | `{ target: { kind: 'file' \| 'folder' \| 'root'; path?: string; name?: string }; closeMenu: () => void }` | 追加 |

### 示例：列表追加

```js
return {
  apply(ctx) {
    return ctx.slots.register("titlebar.actions", { id: "hello", order: 10 }, () =>
      React.createElement("button", { onClick: () => ctx.actions.toast("hi") }, "Hello"),
    );
  },
};
```

### 示例：替换工具卡（keyed）

```js
return {
  apply(ctx) {
    return ctx.slots.register(
      "message.toolCard",
      { id: "grep-card", key: "grep", order: 10 },
      (props) => React.createElement("div", null, "我的 grep 卡片"),
    );
  },
};
```

### 示例：替换发送按钮（single）

```js
return {
  apply(ctx) {
    return ctx.slots.register(
      "composer.submit",
      { id: "send", order: 10 },
      (props) => React.createElement("button", {
        className: "mc-sendbtn",
        disabled: props.disabled || props.streaming,
        onClick: () => props.send(),
      }, "↑"),
    );
  },
};
```

### 示例：包裹聊天区（wrap）

```js
return {
  apply(ctx) {
    return ctx.slots.register(
      "chat.view",
      { id: "wrap", order: 10 },
      (props) => React.createElement("div", {
        style: { display: "contents" },
      },
        React.createElement("div", { style: {
          position: "absolute", top: 6, left: 6,
          pointerEvents: "auto",
        } }, "session: " + (props.sessionId || "none")),
        props.children,
      ),
    );
  },
};
```

### 示例：全局浮层

```js
return {
  apply(ctx) {
    return ctx.slots.register("shell.overlay", { id: "dock", order: 10 }, () =>
      React.createElement("div", {
        style: {
          position: "fixed", right: 20, bottom: 20,
          pointerEvents: "auto", padding: 10,
          background: "var(--bg-elevated)", border: "1px solid var(--border)",
          borderRadius: "var(--radius-lg)", color: "var(--fg)",
        },
      }, "浮动面板"),
    );
  },
};
```

### 示例：右侧检查器页签

```js
return {
  apply(ctx) {
    const off = ctx.tabs.register(
      { id: "stats", title: "统计", icon: "📊", order: 10 },
      (props) => React.createElement("div", { style: { padding: 12 } }, "tab: " + props.tabId),
    );
    const button = ctx.slots.register("rail.actions", { id: "open-stats", order: 20 }, () =>
      React.createElement("button", {
        className: "mc-rail__btn",
        onClick: () => ctx.actions.openTab("stats"),
      }, "S"),
    );
    return () => {
      button();
      off();
    };
  },
};
```

### 样式约定

- 左侧导航按钮用 `className: "mc-rail__btn"`；文件树菜单条目用 `className: "mc-wstree__menuitem"`；
  窗口控件用 `className: "mc-winbtn"`；输入框图标按钮用 `className: "mc-composer__icon"`。
- 其余样式自己用 `styles.insert(css)` 注入，并优先使用主题变量。

### 外壳级风险

`shell.root`、`shell.rail`、`shell.content`、`shell.titlebar` 等 wrap 槽位可以替换整个应用外壳。
必须保留 children 或提供等价控件；插件崩溃时宿主会回退原生 UI。
用户可用 `Ctrl+Alt+Shift+P` 进入安全模式（不加载任何界面插件）恢复。"##;

const GUIDE_PAGES: &str = r##"## 插件整页（pages）

```js
return {
  apply(ctx) {
    return ctx.pages.register(
      { id: "dashboard", title: "数据面板", icon: "📊", order: 10 },
      (props) => React.createElement("div", {
        style: { padding: 8 },
      }, "session: " + (props.sessionId || "none")),
    );
  },
};
```

- 页面自动出现在左侧 Rail 与页面导航；打开后占满主内容区，容器已负责滚动与内边距。
- 页面组件 props：`{ view, sessionId?, workspace? }`。
- 用 `ctx.actions.openPage("dashboard")` 打开；跨插件用 `openPage(pageId, pluginId)`；回对话用 `ctx.actions.showChat()`。
- 插件停用/卸载时，停留在该页会自动退回对话。
- 想带完整 HTML 面板就改用 `panel` 参数（iframe），页面里优先用 React 组件。"##;

const GUIDE_EXAMPLES: &str = r##"## 组合示例

### 工具 + 命令

```ts
export default (api) => {
  api.registerTool({
    name: "project_stats",
    description: "统计当前工作区文件数",
    parameters: { type: "object", properties: {}, additionalProperties: false },
    execute: async (_input, ctx) => ({ ok: true, output: "workspace: " + ctx.workspace }),
  });
  api.registerCommand({ name: "stats", description: "显示统计", run: () => "stats" });
};
```

### RPC + 标题栏按钮

后端：

```ts
export default (api) => {
  api.registerRpc("hello", () => ({ text: "hi from plugin" }));
};
```

界面：

```js
return {
  apply(ctx) {
    return ctx.slots.register(
      "session.header.actions",
      { id: "hello", order: 10, title: "Hello" },
      () => React.createElement("button", {
        onClick: async () => {
          const data = await ctx.rpc.call("hello", {});
          ctx.actions.toast(data.text);
        },
      }, "Hello"),
    );
  },
};
```

### 自带面板

`panel` 传完整 HTML 字符串即可，右侧插件面板用 iframe 加载，可内联 CSS/JS。

## 规则

- id：小写字母/数字/连字符，1-64 位。反馈错误时按错误修正后重试。
- 权限按代码自动补齐；不需要手写 permissions。
- 只有本工具创建的产物允许覆盖；内置/市场/手写文件会被拒绝。
- 创建/修改成功后热重载：后端工具下一轮可用，界面立即出现（AI 创建免二次授权）。
- **不要截图或操作电脑验证 UI**：界面会自动热重载，需要视觉确认时请用户看。
- **不要读仓库源码推断 API**；缺信息就调用本工具对应 section。"##;

const DEFINITIONS: [&str; 3] = [
    r##"{"type":"function","function":{"name":"create_plugin","description":"创建或覆盖一个 MeowCode 插件包（写入全局 ~/.meowcode/plugins/<id>/：plugin.json + index.ts，可带 ui/client.js 或 …","parameters":{"type":"object","properties":{"id":{"type":"string","description":"kebab-case 英文 id（插件目录名），如 word-count"},"name":{"type":"string","description":"插件中文显示名（必填）"},"description":{"type":"string","description":"一句话介绍（必填）"},"code":{"type":"string","description":"后端源码，必须 `export default (api) => { ... }`；用 …"},"permissions":{"type":"array","items":{"type":"string","enum":["tools","hooks","commands","storage","rpc","ui","prompt"]},"description":"权限声明；缺省按代码推断（后端基础权限 + registerRpc → rpc）。传 client 会自动补 …"},"client":{"type":"string","description":"可选界面代码（纯 JS，无 import/export/JSX）。会被当成 async 函数体执行，必须 …"},"panel":{"type":"string","description":"可选完整面板 HTML（写入 ui/index.html，右侧插件面板用 iframe …"}},"required":["id","name","description","code"],"additionalProperties":false}}}"##,
    r##"{"type":"function","function":{"name":"create_skill","description":"创建或覆盖一个 MeowCode 技能：把流程/知识写成 SKILL.md，安装到全局 ~/.meowcode/skills/<id>，创建后立即出现在「我的」与输入框 / 面板，下一轮即可被索引使用。用户要求把某套做法沉淀成可复用技能时调用。","parameters":{"type":"object","properties":{"id":{"type":"string","description":"kebab-case 英文 id（技能目录名），如 weekly-report"},"name":{"type":"string","description":"技能中文显示名（缺省用 id）"},"description":{"type":"string","description":"一句话触发描述：说明什么时候该用这个技能（必填）"},"body":{"type":"string","description":"技能正文 Markdown（不含 frontmatter）"},"always":{"type":"boolean","description":"true = 每轮全文内联进上下文；默认 false，只进索引，按需 read_file 更省 token"}},"required":["id","description","body"],"additionalProperties":false}}}"##,
    r##"{"type":"function","function":{"name":"plugin_authoring_guide","description":"写 MeowCode 插件前先调用：返回完整插件 API 速查（后端工具/命令/RPC/hook、整站 UI 槽位、pages、右栏页签、ctx、示例与规则）。不要阅读仓库源码来推断插件 API。创建/修改后不要截图验证，界面会自动热重载。","parameters":{"type":"object","properties":{"section":{"type":"string","enum":["all","backend","client","slots","pages","examples"],"description":"只看某一节；缺省 all"}},"additionalProperties":false}}}"##,
];

struct NoopHooks;

impl ExtensionHooks for NoopHooks {}

fn parse_arguments(raw: &str) -> Value {
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Object(map)) => Value::Object(map),
        _ => Value::Object(Map::new()),
    }
}

/// `typeof value === "string" ? value : ""`（`index.ts` 的 `asString`）。
fn as_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        _ => String::new(),
    }
}

fn is_ok(result: &Value) -> bool {
    matches!(result.get("ok"), Some(Value::Bool(true)))
}

fn is_true(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Bool(true)))
}

/// `String(value)` 的字符串分支（结果里的 `toolNames` 一定是字符串）。
fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// `创建…失败（stage）：error`；字段缺失时按空串走。
fn failure(prefix: &str, result: &Value) -> ToolOutcome {
    let stage = as_string(result.get("stage"));
    let error = as_string(result.get("error"));
    ToolOutcome::text_fail(format!("{prefix}（{stage}）：{error}"))
}
