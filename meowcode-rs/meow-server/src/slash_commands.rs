//! 斜杠命令展开与 `prompt_submit` 钩子（↔ `src/plugins/commands.ts`、
//! `src/server/server.ts:3149-3168`、`src/agent/runtime.ts:3761-3832`）。
//!
//! # 调用点（Node）
//!
//! `POST /session/prompt` 在长度检查**之前**展开命令：
//!
//! ```text
//! let promptText = body.message ?? "";
//! const pluginCommand = splitPluginCommandPrompt(promptText);
//! const commandLine = pluginCommand?.commandText ?? promptText;
//! if (commandLine.trimStart().startsWith("/")) {
//!   try {
//!     const expanded = await commandIndex.resolve(commandLine);
//!     if (expanded !== null) {
//!       promptText = pluginCommand ? `${pluginCommand.header}\n\n${expanded}` : expanded;
//!     }
//!   } catch (error) { console.error("[plugins] command expansion failed:", error); }
//! }
//! if (promptText.length > MAX_PROMPT_TEXT_CHARS) → 413
//! ```
//!
//! 因此 [`expand_prompt`] 是给路由用的一步封装：命中 → 展开后的文本；未命中 / 插件抛错 →
//! 原样返回。展开在长度检查之前，413 的字符数算的是**展开后**的文本。
//!
//! # `resolve` 的口径（`src/plugins/commands.ts` 的 `loadCommandIndex().resolve`）
//!
//! ```text
//! const trimmed = text.trimStart();
//! if (!trimmed.startsWith("/")) return null;
//! const spaceIndex = trimmed.indexOf(" ");          // 只认 ASCII 空格
//! const name = spaceIndex < 0 ? trimmed.slice(1) : trimmed.slice(1, spaceIndex);
//! if (!name) return null;
//! const args = spaceIndex < 0 ? "" : trimmed.slice(spaceIndex + 1);
//! const mdCommand = byName.get(name);               // 大小写敏感
//! if (mdCommand) return expandCommandTemplate(mdCommand, args);
//! const codeCommand = options.registry.getCommand(name);
//! if (codeCommand) return await codeCommand.cmd.run(args);
//! return null;
//! ```
//!
//! - 名字匹配**大小写敏感**（`Map.get`），且只按第一个 ASCII 空格切分：制表符 / 换行都算名字
//!   的一部分（`"/deploy\tprod"` 未命中）；
//! - markdown 命令优先于插件代码命令（先查 md）；
//! - 参数不 trim，只有模板展开时才 `args.trim()`；`$ARGUMENTS` 全量替换，没有占位符时非空
//!   参数追加为 `\n\nArguments: …`；
//! - 插件 `run(args)` 抛错 → 整个 `resolve` 抛错；调用方 catch 后按原文发送。
//!
//! # 命令来源
//!
//! markdown：`<workspace>/.meowcode/commands/*.md` → `<home>/.meowcode/commands/*.md`，
//! project 先扫、同名先到先得（= project 覆盖 user）。发现与 frontmatter 解析复用
//! `meow-plugin` 的既有端口（`discover_markdown_commands`，↔ `src/plugins/commands.ts`）；
//! 模板展开在本模块内实现，见下一条。
//!
//! 插件代码命令：Rust 侧不执行插件模块（Node 的 jiti），[`PluginCommands`] 是给未来插件运行期
//! 留的注入点；[`NoPluginCommands`] 对应「registry 里没有任何插件命令」——也是当前服务端唯一
//! 可能的装配（`routes_plugin_registry.rs` 用的是空的 `ContributionRegistry`）。
//!
//! # `prompt_submit`
//!
//! 不在路由里：Node 在 `runtime.prompt` → `runPrompt` 里执行（`runtime.ts:3761`），可 `block`
//! 或改写 `text`。合并语义已在 `meow-hooks`；[`apply_prompt_submit`] 只负责构造事件、调
//! `run_hook`，再按 runtime 的口径解释结果（`runtime.ts:3772-3832`）：
//!
//! - `text` 是 string → 替换（空串也替换）；
//! - `block === true` → 本回合直接结束，assistant 文案是
//!   `Prompt blocked by plugin: {reason}`（`reason` 为空 / 缺省时是 `Prompt blocked by plugin.`）；
//! - handler 抛错 / 超时 → 记进 `errors` 并继续下一个（`meow-hooks` 的失败降级）；
//! - 没有 handler（没有插件订阅）时是**严格的 no-op**：文本不变、不 block、无错误。
//!
//! # 模板展开
//!
//! `replaceAll(pattern, replacement)` 的字符串 replacement 会按 ECMAScript 的
//! GetSubstitution 展开 `$` 序列：`$&` = 匹配到的 `$ARGUMENTS`、`` $` `` = 匹配前的原文、
//! `$'` = 匹配后的原文、`$$` = 一个字面 `$`；`$1` / `$<x>` 之类没有捕获组时保持字面。
//! Node 实测（`"Deploy $ARGUMENTS once: $ARGUMENTS".replaceAll("$ARGUMENTS", args)`）：
//!
//! | args | 结果 |
//! |---|---|
//! | `a$&b` | `Deploy a$ARGUMENTSb once: a$ARGUMENTSb` |
//! | `` a$`b `` | `Deploy aDeploy b once: aDeploy $ARGUMENTS once: b` |
//! | `a$'b` | `Deploy a once: $ARGUMENTSb once: ab` |
//! | `a$$b` | `Deploy a$b once: a$b` |
//!
//! `meow_plugin::expand_command_template` 用的是字面量替换（`$&` 会原样留下），
//! 所以这里不复用它；`expand_command` 逐字节复刻上面的语义。
//!
//! # 已知偏差
//!
//! Node 的 `commandIndex` 在启动 / 插件 reload 时**加载一次**；[`resolve`] 每次调用重新扫
//! 目录。同一时刻读同一批文件时结果相同，只是命令文件改动后无需 reload 即可生效。

use std::path::Path;

use serde_json::{Map, Value};

use meow_hooks::{HookHandlerError, HookName, HookRegistration, run_hook};
use meow_plugin::{MarkdownCommand, command_roots, discover_markdown_commands};
use meow_store::js::{is_js_space, trim_js};

/// 插件命令 chip 的展示标记（`src/server/server.ts:215`）：首行是名称/插件/命令，空行后才是
/// 实际 `/command` 文本。
pub const PLUGIN_COMMAND_PREFIX: &str = "【插件命令】";

// ---------------------------------------------------------------------------
// 插件代码命令
// ---------------------------------------------------------------------------

/// `PluginRegistry.getCommand(name)` + `await cmd.run(args)` 的注入点。
///
/// Node 的 `resolve` 依次查 markdown 与插件 registry；Rust 侧插件代码不执行，这条 trait 让
/// 未来接上插件运行期时无需改 [`resolve`] 的形状。
pub trait PluginCommands {
    /// 未注册 `name` → `Ok(None)`；`cmd.run(args)` 抛错 → `Err(error.message)`。
    fn run(&self, name: &str, args: &str) -> Result<Option<String>, String>;
}

impl<F> PluginCommands for F
where
    F: Fn(&str, &str) -> Result<Option<String>, String>,
{
    fn run(&self, name: &str, args: &str) -> Result<Option<String>, String> {
        self(name, args)
    }
}

/// 没有插件命令：`registry.listCommands()` 为空时的行为（永远未命中，永不抛错）。
#[derive(Debug, Clone, Copy, Default)]
pub struct NoPluginCommands;

impl PluginCommands for NoPluginCommands {
    fn run(&self, _name: &str, _args: &str) -> Result<Option<String>, String> {
        Ok(None)
    }
}

/// 插件代码命令转发到薄 Node 宿主（`POST /internal/command-resolve`）。
///
/// 宿主离线（契约测试 / Node 未就绪）按未注册处理，与 [`NoPluginCommands`] 相同。
#[derive(Debug, Clone, Copy, Default)]
pub struct PeerPluginCommands;

impl PluginCommands for PeerPluginCommands {
    fn run(&self, name: &str, args: &str) -> Result<Option<String>, String> {
        let line = if args.is_empty() {
            format!("/{name}")
        } else {
            format!("/{name} {args}")
        };
        match crate::node_peer::resolve_command(&line) {
            Some(Some(expanded)) => Ok(Some(expanded)),
            // 宿主 resolve 抛错 / 调用失败：按「未命中」让路由原文发送
            Some(None) | None => Ok(None),
        }
    }
}

// ---------------------------------------------------------------------------
// resolve
// ---------------------------------------------------------------------------

/// `commandIndex.resolve(command_line)`：命中 → 展开后的 prompt；未命中 → `Ok(None)`；
/// 插件命令抛错 → `Err(message)`（调用方按原文发送）。
///
/// 每次调用都重新扫 `.meowcode/commands`（见模块文档「已知偏差」）。
pub fn resolve(
    command_line: &str,
    workspace: &Path,
    home_dir: &Path,
    plugins: &dyn PluginCommands,
) -> Result<Option<String>, String> {
    let markdown = discover_markdown_commands(&command_roots(workspace, home_dir));
    resolve_with_commands(command_line, &markdown, plugins)
}

/// [`resolve`] 的纯函数版本：命令表由调用方给定（单测 / 已有索引的场景）。
pub fn resolve_with_commands(
    command_line: &str,
    markdown: &[MarkdownCommand],
    plugins: &dyn PluginCommands,
) -> Result<Option<String>, String> {
    let trimmed = command_line.trim_start_matches(is_js_space);
    if !trimmed.starts_with('/') {
        return Ok(None);
    }
    // `/` 是 ASCII（1 字节），按下标切安全；名字与参数的分隔符只有 ASCII 空格。
    let rest = &trimmed[1..];
    let (name, args) = match rest.find(' ') {
        Some(index) => (&rest[..index], &rest[index + 1..]),
        None => (rest, ""),
    };
    if name.is_empty() {
        return Ok(None);
    }

    if let Some(command) = markdown.iter().find(|command| command.name == name) {
        return Ok(Some(expand_command(&command.body, args)));
    }
    plugins.run(name, args)
}

/// `expandCommandTemplate(command, args)`（`src/plugins/commands.ts:48-56`）。
///
/// 与 `meow_plugin::expand_command_template` 的唯一差别：`replaceAll` 的字符串 replacement
/// 会展开 `$` 序列（见模块文档「模板展开」）。`args.trim()` 与 `\n\nArguments: …` 的追加
/// 条件两边一致。
fn expand_command(body: &str, args: &str) -> String {
    let trimmed = trim_js(args);
    if !body.contains(ARGUMENTS_PATTERN) {
        return if trimmed.is_empty() {
            body.to_owned()
        } else {
            format!("{body}\n\nArguments: {trimmed}")
        };
    }
    replace_all_arguments(body, trimmed)
}

/// `"$ARGUMENTS"`：模板里的占位符，也是 `$&` 展开时插入的匹配文本。
const ARGUMENTS_PATTERN: &str = "$ARGUMENTS";

/// `body.replaceAll("$ARGUMENTS", replacement)`：按出现顺序替换全部匹配，
/// `replacement` 里的 `$` 序列按 GetSubstitution 展开。
fn replace_all_arguments(body: &str, replacement: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut rest = body;
    let mut consumed = 0usize;
    while let Some(index) = rest.find(ARGUMENTS_PATTERN) {
        let start = consumed + index;
        let end = start + ARGUMENTS_PATTERN.len();
        out.push_str(&rest[..index]);
        push_replacement(&mut out, replacement, &body[..start], &body[end..]);
        rest = &rest[index + ARGUMENTS_PATTERN.len()..];
        consumed = end;
    }
    out.push_str(rest);
    out
}

/// 一次匹配的 replacement 展开。`prefix` / `suffix` 是匹配在**原始 body** 里的前后文
/// （`$` + 反引号 / `$'` 取的是整个被搜索串的前后部分，不是上一次匹配之后的部分）。
fn push_replacement(out: &mut String, replacement: &str, prefix: &str, suffix: &str) {
    let mut chars = replacement.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('$') => {
                chars.next();
                out.push('$');
            }
            Some('&') => {
                chars.next();
                out.push_str(ARGUMENTS_PATTERN);
            }
            Some('`') => {
                chars.next();
                out.push_str(prefix);
            }
            Some('\'') => {
                chars.next();
                out.push_str(suffix);
            }
            // `$1` / `$<x>` / 行尾 `$`：没有捕获组，保持字面
            _ => out.push('$'),
        }
    }
}

// ---------------------------------------------------------------------------
// 插件命令 chip
// ---------------------------------------------------------------------------

/// `splitPluginCommandPrompt` 的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginCommandPrompt {
    /// 首行标记（`trimEnd` 之后），展开后要原样留在最前面。
    pub header: String,
    /// 空行之后的命令本体：`/command args…`（已 trim）。
    pub command_text: String,
}

/// `splitPluginCommandPrompt(text)`（`src/server/server.ts:217`）。
///
/// 首行必须是 `【插件命令】`（允许前导空白），且至少有一行；命令本体 trim 后必须以 `/`
/// 开头，否则返回 `None`（整条消息按原文处理）。
pub fn split_plugin_command_prompt(text: &str) -> Option<PluginCommandPrompt> {
    if !text
        .trim_start_matches(is_js_space)
        .starts_with(PLUGIN_COMMAND_PREFIX)
    {
        return None;
    }
    let start = text.find(PLUGIN_COMMAND_PREFIX)?;
    let line_end = start + text[start..].find('\n')?;
    let command_text = trim_js(&text[line_end + 1..]);
    if !command_text.starts_with('/') {
        return None;
    }
    Some(PluginCommandPrompt {
        header: text[..line_end].trim_end_matches(is_js_space).to_owned(),
        command_text: command_text.to_owned(),
    })
}

// ---------------------------------------------------------------------------
// 路由入口
// ---------------------------------------------------------------------------

/// `POST /session/prompt` 的命令展开（`server.ts:3149-3168`）：返回实际发给模型的文本。
///
/// 命中 → 展开后的文本（chip 保留首行 + 空行）；未命中 → 原文；插件抛错 → 原文。
/// **必须在 `MAX_PROMPT_TEXT_CHARS` 检查之前调用**（Node 先展开再判长度）。
pub fn expand_prompt(
    prompt_text: &str,
    workspace: &Path,
    home_dir: &Path,
    plugins: &dyn PluginCommands,
) -> String {
    match expand_prompt_checked(prompt_text, workspace, home_dir, plugins) {
        Ok(Some(expanded)) => expanded,
        // 未命中 / 展开失败（插件问题不打断用户输入）：按原文发送
        Ok(None) | Err(_) => prompt_text.to_owned(),
    }
}

/// [`expand_prompt`] 的显式版本：`Ok(None)` = 未命中（原文发送），`Err` = 插件抛错
/// （调用方可以照 Node 的 `console.error("[plugins] command expansion failed:", error)` 记日志）。
pub fn expand_prompt_checked(
    prompt_text: &str,
    workspace: &Path,
    home_dir: &Path,
    plugins: &dyn PluginCommands,
) -> Result<Option<String>, String> {
    let chip = split_plugin_command_prompt(prompt_text);
    let command_line = match &chip {
        Some(chip) => chip.command_text.as_str(),
        None => prompt_text,
    };
    if !command_line
        .trim_start_matches(is_js_space)
        .starts_with('/')
    {
        return Ok(None);
    }
    let expanded = resolve(command_line, workspace, home_dir, plugins)?;
    Ok(expanded.map(|expanded| match &chip {
        Some(chip) => format!("{}\n\n{}", chip.header, expanded),
        None => expanded,
    }))
}

// ---------------------------------------------------------------------------
// prompt_submit hook
// ---------------------------------------------------------------------------

/// `prompt_submit` 事件里除 `hook` / `text` 之外的字段（↔ `runtime.hookScopeFields(session)`）。
#[derive(Debug, Clone, Copy)]
pub struct HookScope<'a> {
    pub root_session_id: &'a str,
    pub agent_id: Option<&'a str>,
    pub agent_type: Option<&'a str>,
    pub parent_session_id: Option<&'a str>,
}

/// 一次提交的输入：`{ hook: "prompt_submit", sessionId, text, ...scope }`。
#[derive(Debug, Clone, Copy)]
pub struct PromptSubmitRequest<'a> {
    pub session_id: &'a str,
    pub text: &'a str,
    pub scope: HookScope<'a>,
}

/// `prompt_submit` 的结果，按 `runtime.ts:3772-3832` 解释：
///
/// - `text`：实际落盘 / 发给模型的文本；
/// - `blocked_reason`：`Some(文案)` → 本回合直接结束，文案作为 assistant 消息；
/// - `errors`：handler 抛错 / 超时的记录（调用方记日志，不影响提交）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptSubmitOutcome {
    pub text: String,
    pub blocked_reason: Option<String>,
    pub errors: Vec<HookHandlerError>,
}

/// 构造 `prompt_submit` 事件。键序 = `{ hook, sessionId, text, rootSessionId, agentId?,
/// agentType?, parentSessionId? }`（Node 的 spread 顺序）。
pub fn prompt_submit_event(request: &PromptSubmitRequest<'_>) -> Value {
    let mut event = Map::new();
    event.insert("hook".to_owned(), Value::String("prompt_submit".to_owned()));
    event.insert(
        "sessionId".to_owned(),
        Value::String(request.session_id.to_owned()),
    );
    event.insert("text".to_owned(), Value::String(request.text.to_owned()));
    event.insert(
        "rootSessionId".to_owned(),
        Value::String(request.scope.root_session_id.to_owned()),
    );
    if let Some(agent_id) = request.scope.agent_id {
        event.insert("agentId".to_owned(), Value::String(agent_id.to_owned()));
    }
    if let Some(agent_type) = request.scope.agent_type {
        event.insert("agentType".to_owned(), Value::String(agent_type.to_owned()));
    }
    if let Some(parent_session_id) = request.scope.parent_session_id {
        event.insert(
            "parentSessionId".to_owned(),
            Value::String(parent_session_id.to_owned()),
        );
    }
    Value::Object(event)
}

/// 执行 `prompt_submit` 钩子并解释结果。
///
/// `handlers` 是 `registry.getHookHandlers("prompt_submit")` 的注册顺序（`meow-hooks` 负责
/// transform 链、block 短路与失败降级）。**没有 handler 时是 no-op**：返回入参文本、
/// 不 block、`errors` 为空——Node 的 `runHook` 在空桶上直接返回 `undefined`。
pub fn apply_prompt_submit(
    request: &PromptSubmitRequest<'_>,
    handlers: &[HookRegistration<'_>],
    context: Option<&Value>,
    timeout_ms: f64,
) -> PromptSubmitOutcome {
    let mut event = prompt_submit_event(request);
    let mut errors: Vec<HookHandlerError> = Vec::new();
    let merged = run_hook(
        HookName::PromptSubmit,
        handlers,
        &mut event,
        context,
        timeout_ms,
        &mut errors,
    );
    // 注意：读的是 `merged` 而不是被 handler 原地改写过的 `event`。Node 也只看 `runHook`
    // 的返回值——handler 改写了 `event.text` 却没有把 `text` 放进结果时，提交文本不变。
    let text = merged
        .as_ref()
        .and_then(|merged| merged.get("text"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| request.text.to_owned());
    let blocked =
        merged.as_ref().and_then(|merged| merged.get("block")) == Some(&Value::Bool(true));
    let blocked_reason = if blocked {
        let reason = merged
            .as_ref()
            .and_then(|merged| merged.get("reason"))
            .and_then(Value::as_str);
        Some(match reason {
            Some(reason) if !reason.is_empty() => format!("Prompt blocked by plugin: {reason}"),
            _ => "Prompt blocked by plugin.".to_owned(),
        })
    } else {
        None
    };
    PromptSubmitOutcome {
        text,
        blocked_reason,
        errors,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use meow_hooks::HandlerOutcome;
    use meow_plugin::CommandSource;

    fn command(name: &str, body: &str) -> MarkdownCommand {
        MarkdownCommand {
            name: name.to_owned(),
            description: None,
            source: CommandSource::Project,
            path: PathBuf::from(format!("{name}.md")),
            body: body.to_owned(),
        }
    }

    fn resolve_md(line: &str, markdown: &[MarkdownCommand]) -> Option<String> {
        resolve_with_commands(line, markdown, &NoPluginCommands).expect("no plugin involved")
    }

    /// `prompt_submit` 的默认请求：根会话 = 本会话，无子 Agent 作用域。
    fn submit_request(text: &str) -> PromptSubmitRequest<'_> {
        PromptSubmitRequest {
            session_id: "s1",
            text,
            scope: HookScope {
                root_session_id: "s1",
                agent_id: None,
                agent_type: None,
                parent_session_id: None,
            },
        }
    }

    /// 保证不存在的目录：读不到 `.meowcode/commands`，只有插件分支可能命中。
    fn empty_workspace(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("meow-slash-commands-{}-{tag}", std::process::id()))
    }

    #[test]
    fn missing_command_is_none() {
        assert_eq!(resolve_md("/nope", &[]), None);
        assert_eq!(resolve_md("/nope arg", &[command("deploy", "body")]), None);
    }

    #[test]
    fn non_slash_text_is_none() {
        let markdown = [command("deploy", "body")];
        assert_eq!(resolve_md("deploy", &markdown), None);
        assert_eq!(resolve_md("please /deploy", &markdown), None);
        assert_eq!(resolve_md("", &markdown), None);
    }

    #[test]
    fn leading_whitespace_is_trimmed_before_the_slash() {
        let markdown = [command("deploy", "Deploy it")];
        assert_eq!(
            resolve_md("\n\t  /deploy", &markdown).as_deref(),
            Some("Deploy it")
        );
    }

    #[test]
    fn name_matching_is_case_sensitive() {
        let markdown = [command("Deploy", "upper"), command("deploy", "lower")];
        assert_eq!(resolve_md("/Deploy", &markdown).as_deref(), Some("upper"));
        assert_eq!(resolve_md("/deploy", &markdown).as_deref(), Some("lower"));
        assert_eq!(resolve_md("/DEPLOY", &markdown), None);
    }

    #[test]
    fn empty_name_is_none() {
        let markdown = [command("deploy", "body")];
        assert_eq!(resolve_md("/", &markdown), None);
        assert_eq!(resolve_md("/ deploy", &markdown), None);
        assert_eq!(resolve_md("/   ", &markdown), None);
    }

    #[test]
    fn only_ascii_space_separates_name_and_arguments() {
        let markdown = [command("deploy", "Deploy $ARGUMENTS")];
        // 制表符 / 换行都算名字的一部分 → 未命中
        assert_eq!(resolve_md("/deploy\tprod", &markdown), None);
        assert_eq!(resolve_md("/deploy\nprod", &markdown), None);
        assert_eq!(
            resolve_md("/deploy prod", &markdown).as_deref(),
            Some("Deploy prod")
        );
    }

    #[test]
    fn placeholder_is_replaced_everywhere() {
        let markdown = [command("run", "a $ARGUMENTS b $ARGUMENTS c")];
        assert_eq!(
            resolve_md("/run  x y  ", &markdown).as_deref(),
            Some("a x y b x y c")
        );
    }

    #[test]
    fn placeholder_with_empty_arguments_becomes_empty() {
        let markdown = [command("run", "a ($ARGUMENTS) b")];
        assert_eq!(resolve_md("/run", &markdown).as_deref(), Some("a () b"));
        assert_eq!(resolve_md("/run   ", &markdown).as_deref(), Some("a () b"));
    }

    #[test]
    fn arguments_are_appended_only_when_present() {
        let markdown = [command("deploy", "Body line")];
        assert_eq!(
            resolve_md("/deploy", &markdown).as_deref(),
            Some("Body line")
        );
        assert_eq!(
            resolve_md("/deploy   ", &markdown).as_deref(),
            Some("Body line")
        );
        assert_eq!(
            resolve_md("/deploy  prod  ", &markdown).as_deref(),
            Some("Body line\n\nArguments: prod")
        );
    }

    #[test]
    fn arguments_keep_inner_whitespace_and_newlines() {
        let markdown = [command("deploy", "-> $ARGUMENTS")];
        assert_eq!(
            resolve_md("/deploy a  b\nc", &markdown).as_deref(),
            Some("-> a  b\nc")
        );
    }

    #[test]
    fn dollar_ampersand_expands_to_the_matched_placeholder() {
        // Node: "Deploy $ARGUMENTS once: $ARGUMENTS".replaceAll("$ARGUMENTS", "a$&b")
        let markdown = [command("deploy", "Deploy $ARGUMENTS once: $ARGUMENTS")];
        assert_eq!(
            resolve_md("/deploy a$&b", &markdown).as_deref(),
            Some("Deploy a$ARGUMENTSb once: a$ARGUMENTSb")
        );
    }

    #[test]
    fn dollar_dollar_is_a_literal_dollar() {
        let markdown = [command("deploy", "Deploy $ARGUMENTS once: $ARGUMENTS")];
        assert_eq!(
            resolve_md("/deploy a$$b", &markdown).as_deref(),
            Some("Deploy a$b once: a$b")
        );
    }

    #[test]
    fn dollar_backtick_and_quote_expand_prefix_and_suffix() {
        let markdown = [command("deploy", "Deploy $ARGUMENTS once: $ARGUMENTS")];
        // $` = 匹配前的整段原文，$' = 匹配后的整段原文
        assert_eq!(
            resolve_md("/deploy a$`b", &markdown).as_deref(),
            Some("Deploy aDeploy b once: aDeploy $ARGUMENTS once: b")
        );
        assert_eq!(
            resolve_md("/deploy a$'b", &markdown).as_deref(),
            Some("Deploy a once: $ARGUMENTSb once: ab")
        );
    }

    #[test]
    fn capture_group_like_sequences_stay_literal() {
        let markdown = [command("deploy", "Deploy $ARGUMENTS once: $ARGUMENTS")];
        assert_eq!(
            resolve_md("/deploy $1 $0 $10 $9x $<x> $-", &markdown).as_deref(),
            Some("Deploy $1 $0 $10 $9x $<x> $- once: $1 $0 $10 $9x $<x> $-")
        );
        assert_eq!(
            resolve_md("/deploy x$", &markdown).as_deref(),
            Some("Deploy x$ once: x$")
        );
    }

    #[test]
    fn dollar_sequences_only_apply_when_the_placeholder_exists() {
        // 没有 $ARGUMENTS：参数走 `\n\nArguments:`，不经过 replaceAll
        let markdown = [command("plain", "Plain body")];
        assert_eq!(
            resolve_md("/plain a$&b", &markdown).as_deref(),
            Some("Plain body\n\nArguments: a$&b")
        );
    }

    #[test]
    fn multiline_body_is_preserved_verbatim() {
        let markdown = [command("review", "First\n\nSecond $ARGUMENTS\nThird")];
        assert_eq!(
            resolve_md("/review now", &markdown).as_deref(),
            Some("First\n\nSecond now\nThird")
        );
    }

    #[test]
    fn markdown_wins_over_a_plugin_command_with_the_same_name() {
        let markdown = [command("deploy", "from markdown")];
        let plugins = |name: &str, _args: &str| -> Result<Option<String>, String> {
            Ok(Some(format!("from plugin {name}")))
        };
        assert_eq!(
            resolve_with_commands("/deploy", &markdown, &plugins)
                .unwrap()
                .as_deref(),
            Some("from markdown")
        );
    }

    #[test]
    fn plugin_command_runs_with_the_raw_arguments() {
        let plugins = |name: &str, args: &str| -> Result<Option<String>, String> {
            Ok(Some(format!("{name}<{args}>")))
        };
        assert_eq!(
            resolve_with_commands("/deploy  prod  ", &[], &plugins)
                .unwrap()
                .as_deref(),
            Some("deploy< prod  >")
        );
        assert_eq!(
            resolve_with_commands("/deploy", &[], &plugins)
                .unwrap()
                .as_deref(),
            Some("deploy<>")
        );
    }

    #[test]
    fn plugin_miss_is_none() {
        let plugins = |_name: &str, _args: &str| -> Result<Option<String>, String> { Ok(None) };
        assert_eq!(
            resolve_with_commands("/deploy", &[], &plugins).unwrap(),
            None
        );
    }

    #[test]
    fn plugin_error_is_propagated() {
        let plugins = |_name: &str, _args: &str| -> Result<Option<String>, String> {
            Err("plugin exploded".to_owned())
        };
        assert_eq!(
            resolve_with_commands("/deploy", &[], &plugins).unwrap_err(),
            "plugin exploded"
        );
    }

    #[test]
    fn chip_header_is_kept_before_the_expanded_command() {
        let markdown = [command("deploy", "Deploy $ARGUMENTS")];
        let text = "【插件命令】部署 · p · deploy\n\n/deploy prod";
        let chip = split_plugin_command_prompt(text).expect("chip");
        assert_eq!(chip.header, "【插件命令】部署 · p · deploy");
        assert_eq!(chip.command_text, "/deploy prod");
        let empty = empty_workspace("chip");
        let expanded = expand_prompt_checked(text, &empty, &empty, &NoPluginCommands);
        assert_eq!(expanded, Ok(None)); // 磁盘上没有命令：未命中
        assert_eq!(expand_prompt(text, &empty, &empty, &NoPluginCommands), text);
        // 命令本体单独展开的结果（与磁盘无关）
        assert_eq!(
            resolve_md(&chip.command_text, &markdown).as_deref(),
            Some("Deploy prod")
        );
    }

    #[test]
    fn chip_without_a_newline_is_not_a_chip() {
        assert_eq!(
            split_plugin_command_prompt("【插件命令】部署 · p · deploy /deploy"),
            None
        );
    }

    #[test]
    fn chip_command_line_must_start_with_a_slash() {
        let text = "【插件命令】部署 · p · deploy\n\n没有斜杠";
        assert_eq!(split_plugin_command_prompt(text), None);
    }

    #[test]
    fn chip_header_keeps_leading_whitespace_and_trims_the_tail() {
        let chip = split_plugin_command_prompt("  【插件命令】部署 · p · deploy   \n\n  /deploy  ")
            .expect("chip");
        assert_eq!(chip.header, "  【插件命令】部署 · p · deploy");
        assert_eq!(chip.command_text, "/deploy");
    }

    #[test]
    fn text_without_the_chip_prefix_is_never_split() {
        assert_eq!(split_plugin_command_prompt("/deploy prod"), None);
        assert_eq!(
            split_plugin_command_prompt("说明\n【插件命令】x\n/deploy"),
            None
        );
    }

    #[test]
    fn expand_prompt_keeps_the_original_text_when_the_plugin_throws() {
        let plugins =
            |_name: &str, _args: &str| -> Result<Option<String>, String> { Err("boom".to_owned()) };
        // 走插件分支需要磁盘上没有同名 markdown 命令
        let dir = empty_workspace("plugin-error");
        assert_eq!(
            expand_prompt_checked("/deploy prod", &dir, &dir, &plugins),
            Err("boom".to_owned())
        );
        assert_eq!(
            expand_prompt("/deploy prod", &dir, &dir, &plugins),
            "/deploy prod"
        );
    }

    #[test]
    fn prompt_submit_without_handlers_is_a_noop() {
        let request = submit_request("/deploy prod");
        let outcome = apply_prompt_submit(&request, &[], None, 5_000.0);
        assert_eq!(outcome.text, "/deploy prod");
        assert_eq!(outcome.blocked_reason, None);
        assert!(outcome.errors.is_empty());
    }

    #[test]
    fn prompt_submit_event_has_the_node_field_order() {
        let request = PromptSubmitRequest {
            session_id: "child",
            text: "hi",
            scope: HookScope {
                root_session_id: "root",
                agent_id: Some("a1"),
                agent_type: Some("general"),
                parent_session_id: Some("parent"),
            },
        };
        let event = prompt_submit_event(&request);
        let keys: Vec<&str> = event
            .as_object()
            .expect("event object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "hook",
                "sessionId",
                "text",
                "rootSessionId",
                "agentId",
                "agentType",
                "parentSessionId",
            ]
        );
    }

    #[test]
    fn prompt_submit_text_transforms_chain() {
        let first = |event: &mut Value, _context: Option<&Value>| {
            let text = event.get("text").and_then(Value::as_str).unwrap_or("");
            HandlerOutcome::Value(serde_json::json!({ "text": format!("{text} [p1]") }))
        };
        let second = |event: &mut Value, _context: Option<&Value>| {
            let text = event.get("text").and_then(Value::as_str).unwrap_or("");
            HandlerOutcome::Value(serde_json::json!({ "text": format!("{text} [p2]") }))
        };
        let handlers: [HookRegistration<'_>; 2] = [
            HookRegistration {
                plugin_id: "p1",
                handler: &first,
            },
            HookRegistration {
                plugin_id: "p2",
                handler: &second,
            },
        ];
        let request = submit_request("hi");
        let outcome = apply_prompt_submit(&request, &handlers, None, 5_000.0);
        assert_eq!(outcome.text, "hi [p1] [p2]");
        assert_eq!(outcome.blocked_reason, None);
        assert!(outcome.errors.is_empty());
    }

    #[test]
    fn prompt_submit_block_short_circuits() {
        let blocker = |_event: &mut Value, _context: Option<&Value>| {
            HandlerOutcome::Value(serde_json::json!({ "block": true, "reason": "banned" }))
        };
        let later = |_event: &mut Value, _context: Option<&Value>| {
            HandlerOutcome::Value(serde_json::json!({ "text": "should not run" }))
        };
        let handlers: [HookRegistration<'_>; 2] = [
            HookRegistration {
                plugin_id: "blocker",
                handler: &blocker,
            },
            HookRegistration {
                plugin_id: "later",
                handler: &later,
            },
        ];
        let request = submit_request("hi");
        let outcome = apply_prompt_submit(&request, &handlers, None, 5_000.0);
        assert_eq!(outcome.text, "hi");
        assert_eq!(
            outcome.blocked_reason.as_deref(),
            Some("Prompt blocked by plugin: banned")
        );
    }

    #[test]
    fn prompt_submit_block_without_a_reason_uses_the_generic_message() {
        let blocker = |_event: &mut Value, _context: Option<&Value>| {
            HandlerOutcome::Value(serde_json::json!({ "block": true }))
        };
        let handlers: [HookRegistration<'_>; 1] = [HookRegistration {
            plugin_id: "blocker",
            handler: &blocker,
        }];
        let request = submit_request("hi");
        let outcome = apply_prompt_submit(&request, &handlers, None, 5_000.0);
        assert_eq!(
            outcome.blocked_reason.as_deref(),
            Some("Prompt blocked by plugin.")
        );
    }

    #[test]
    fn prompt_submit_handler_errors_are_recorded_and_skipped() {
        let failing = |_event: &mut Value, _context: Option<&Value>| {
            HandlerOutcome::Error("kaput".to_owned())
        };
        let ignoring =
            |_event: &mut Value, _context: Option<&Value>| HandlerOutcome::Value(Value::Null);
        let handlers: [HookRegistration<'_>; 2] = [
            HookRegistration {
                plugin_id: "failing",
                handler: &failing,
            },
            HookRegistration {
                plugin_id: "ignoring",
                handler: &ignoring,
            },
        ];
        let request = submit_request("hi");
        let outcome = apply_prompt_submit(&request, &handlers, None, 5_000.0);
        assert_eq!(outcome.text, "hi");
        assert_eq!(outcome.blocked_reason, None);
        assert_eq!(outcome.errors.len(), 1);
        assert_eq!(outcome.errors[0].plugin_id, "failing");
        assert_eq!(outcome.errors[0].hook, "prompt_submit");
        assert_eq!(outcome.errors[0].message, "kaput");
    }

    #[test]
    fn prompt_submit_empty_text_replaces_the_prompt() {
        let blank = |_event: &mut Value, _context: Option<&Value>| {
            HandlerOutcome::Value(serde_json::json!({ "text": "" }))
        };
        let handlers: [HookRegistration<'_>; 1] = [HookRegistration {
            plugin_id: "blank",
            handler: &blank,
        }];
        let request = submit_request("hi");
        assert_eq!(
            apply_prompt_submit(&request, &handlers, None, 5_000.0).text,
            ""
        );
    }

    #[test]
    fn prompt_submit_empty_reason_uses_the_generic_message() {
        // Node: `submitted.reason ? … : "Prompt blocked by plugin."`（空串是 falsy）
        let blocker = |_event: &mut Value, _context: Option<&Value>| {
            HandlerOutcome::Value(serde_json::json!({ "block": true, "reason": "" }))
        };
        let handlers: [HookRegistration<'_>; 1] = [HookRegistration {
            plugin_id: "blocker",
            handler: &blocker,
        }];
        let request = submit_request("hi");
        assert_eq!(
            apply_prompt_submit(&request, &handlers, None, 5_000.0)
                .blocked_reason
                .as_deref(),
            Some("Prompt blocked by plugin.")
        );
    }

    #[test]
    fn prompt_submit_non_string_text_is_ignored() {
        let numeric = |_event: &mut Value, _context: Option<&Value>| {
            HandlerOutcome::Value(serde_json::json!({ "text": 42 }))
        };
        let handlers: [HookRegistration<'_>; 1] = [HookRegistration {
            plugin_id: "numeric",
            handler: &numeric,
        }];
        let request = submit_request("hi");
        let outcome = apply_prompt_submit(&request, &handlers, None, 5_000.0);
        assert_eq!(outcome.text, "hi");
    }
}
