//! `RuntimeSettings` 到各读取方所需形状的适配层。
//!
//! 每次调用时从同一份 [`RuntimeSettings`] 取当前值，再转换成读取方要的类型。
//! Node 的对应语义是模块级 `let` + `/config/*` 的 PUT 直接改这些变量
//! （`src/server/server.ts:4629-5092`），所以读取方不能在启动时缓存配置。
//!
//! 生产读取方一律传 [`RuntimeSettings::shared`]；测试可以构造独立实例。

use std::path::Path;

use meow_session::json::{JsString, JsValue};
use serde_json::Value;

use crate::provider_registry::{MAX_FALLBACK_HOPS, plan_fallbacks};
use crate::runtime_settings::{ProxyMode, RuntimeSettings, SpeechStyle};

/// Node `SPEECH_STYLE_PREFIX`（`runtime.ts:249`）。
pub const SPEECH_STYLE_PREFIX: &str = "Runtime context: [speech style]";

/// `system_parts` 注入开关（Node `includeMemory: this.memoryEnabled`、
/// `...this.instructionSettings`，`runtime.ts:10086-10091`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptIncludeSettings {
    pub include_memory: bool,
    pub include_agents_md: bool,
    pub include_claude_md: bool,
}

/// 当前 `/config/memory` 与 `/config/instructions` 的组合。
pub fn prompt_include_settings(settings: &RuntimeSettings) -> PromptIncludeSettings {
    let instructions = settings.instructions_settings();
    PromptIncludeSettings {
        include_memory: settings.memory_enabled(),
        include_agents_md: instructions.include_agents_md,
        include_claude_md: instructions.include_claude_md,
    }
}

/// `loadWorkspaceInstructionsDetail(cwd, home, { ...settings, includeMemory }, builtin)`
/// （`runtime.ts:10087-10094`）。
///
/// 三个开关都在读盘之前生效：关掉 AGENTS.md 时它的 `@path` 引用也不会被扫进来。
pub fn load_instructions(
    settings: &RuntimeSettings,
    workspace: &Path,
    home: &Path,
    builtin: Option<&Path>,
) -> meow_prompt::instructions::InstructionDetail {
    let include = prompt_include_settings(settings);
    meow_prompt::instructions::load_workspace_instructions(
        workspace,
        home,
        include.include_agents_md,
        include.include_claude_md,
        include.include_memory,
        builtin,
    )
}

/// `runtime.auxProvider() ?? runtime.activeProvider()`（`runtime.ts:3437`、`:10263`）。
pub fn utility_provider(
    settings: &RuntimeSettings,
    providers: &[Value],
    active_id: &str,
) -> Option<Value> {
    let enabled =
        |provider: &Value| provider.get("enabled").and_then(Value::as_bool) != Some(false);
    if let Some(aux_id) = settings.aux_provider() {
        if let Some(provider) = providers.iter().find(|provider| {
            provider.get("id").and_then(Value::as_str) == Some(aux_id.as_str()) && enabled(provider)
        }) {
            return Some(provider.clone());
        }
    }
    let configured = providers
        .iter()
        .find(|provider| provider.get("id").and_then(Value::as_str) == Some(active_id));
    configured
        .filter(|provider| enabled(provider))
        .or_else(|| providers.iter().find(|provider| enabled(provider)))
        .or(configured)
        .or_else(|| providers.first())
        .cloned()
}

/// `runtime.webConfig` -> `meow-tool-misc` 的 `WebConfig`（`web-search.ts:41-47`）。
pub fn web_options(settings: &RuntimeSettings) -> meow_tool_misc::web::WebConfig {
    let config = settings.web_options();
    meow_tool_misc::web::WebConfig {
        search_provider: Some(config.search_provider.as_str().to_owned()),
        fetch_provider: Some(config.fetch_provider.as_str().to_owned()),
        send_original_question: Some(config.send_original_question),
        deepseek_api_key: Some(config.deepseek_api_key),
    }
}

/// `runtime.proxyConfig` -> `meow-providers` 的 transport 配置（`proxy.ts:12-17`）。
pub fn proxy_config(settings: &RuntimeSettings) -> meow_providers::net::ProxyConfig {
    let proxy = settings.proxy();
    meow_providers::net::ProxyConfig {
        mode: match proxy.mode {
            ProxyMode::Direct => meow_providers::net::ProxyMode::Direct,
            ProxyMode::System => meow_providers::net::ProxyMode::System,
            ProxyMode::Manual => meow_providers::net::ProxyMode::Manual,
        },
        url: proxy.url,
    }
}

/// `resolveProxyUrl(config, { target })`（`proxy.ts:108-120`）：读当前运态 + 进程 env。
///
/// env 只参与 `system` 模式（`MEOWCODE_PROXY_URL` / `HTTPS_PROXY` / `NO_PROXY`...），
/// 与 Node 一样是每次出站请求重新解析，所以 PUT 之后下一次请求立刻生效。
pub fn proxy_url(
    settings: &RuntimeSettings,
    target: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    meow_providers::net::resolve_proxy_url(&proxy_config(settings), env, target)
}

/// `effectiveSubagentLimit()`（`runtime.ts:1304-1307`）：设置覆盖优先，否则档位内置值。
pub fn effective_subagent_limit(settings: &RuntimeSettings, profile: &str) -> u32 {
    if let Some(limit) = settings.subagent_limit_for(profile) {
        return u32::from(limit);
    }
    meow_agents::agent_profile_for(profile)
        .profile()
        .map(|profile| profile.max_subagents)
        .unwrap_or(meow_agents::MAX_SUBAGENTS_PER_TURN)
}

/// 把当前开关落到子进程 env 的注入点（`meow_tool_exec::env` 的运行时覆盖）。
///
/// shell 与后台 job 两条路径都过 `withBotIdentityEnv`，那里拿不到会话上下文，
/// 所以由服务器在启动与 `PUT /config/bot-contributor` 后把结果推进去。
pub fn apply_bot_hooks(settings: &RuntimeSettings) {
    meow_tool_exec::env::set_bot_hooks_override(Some(bot_hooks_path(settings).map(str::to_owned)));
}

/// `setBotContributorEnabled` 之后 `withBotIdentityEnv` 实际会用的 hooks 目录。
pub fn bot_hooks_path(settings: &RuntimeSettings) -> Option<&str> {
    if settings.bot_contributor() {
        settings.git_hooks_dir()
    } else {
        None
    }
}

/// `planFallbacks(providers, activeId, undefined, active.fallbackIds)` + 开关
/// （`provider-fallback.ts:59-89`、`runtime.ts:4800-4835`）。
pub fn fallback_candidates(
    settings: &RuntimeSettings,
    providers: &[Value],
    active_id: &str,
) -> Vec<Value> {
    if !settings.provider_fallback_enabled() {
        return Vec::new();
    }
    plan_fallbacks(providers, active_id, MAX_FALLBACK_HOPS)
}

/// `kindForStatus`（`provider-error.ts:18-29`）里会触发切链的三类状态码。
///
/// 408→timeout、429→rate_limit、500/502/503/504/529→server；其余（400/401/403/404/422…）
/// 换一家只会把同一个错误再犯一遍，返回 `None`。
pub fn failover_reason_for_status(status: u16) -> Option<&'static str> {
    match status {
        408 => Some("timeout"),
        429 => Some("rate_limit"),
        500 | 502 | 503 | 504 | 529 => Some("server"),
        _ => None,
    }
}

/// 本轮实际会跳到的那一家：链首（一次跳转）。
pub fn first_fallback(
    settings: &RuntimeSettings,
    providers: &[Value],
    active_id: &str,
) -> Option<Value> {
    fallback_candidates(settings, providers, active_id)
        .into_iter()
        .next()
}

/// Node `speechStylePrompt(style)`（`speech-style.ts:73-77`）。
pub fn speech_style_body(style: SpeechStyle) -> Option<&'static str> {
    match style {
        SpeechStyle::Normal => None,
        SpeechStyle::Tafei => Some(TAFFY_SPEECH_PROMPT),
        SpeechStyle::Dazui => Some(DAZUI_SPEECH_PROMPT),
    }
}

/// 回合开始时的语色注记（`ensureSpeechStyleContext`，`runtime.ts:10038-10060`）。
///
/// 返回值 = `(注记正文, 是否要落盘)`：
/// - `None`：普通语色且历史里没有旧的风格注记，本回合不需要任何语色提示；
/// - `Some((note, true))`：当前风格与历史最后一条注记不同，Node 会
///   `appendContextNote(..., "style")`（tafei/dazui，或从 tafei/dazui 切回 normal 时的中和注记）；
/// - `Some((note, false))`：与历史一致，Node 不重复追加，但它的 `effectiveMessages` 仍会在
///   每回合重放那条旧注记；Rust 的 `history_messages` 不投影 `context_note`，所以调用方要
///   把正文再放进本回合消息尾部，效果等价。
pub fn speech_style_turn(
    settings: &RuntimeSettings,
    entries: &[JsValue],
) -> Option<(String, bool)> {
    let style = settings.speech_style();
    let wanted = style.as_str();
    let persist = last_speech_style(entries) != wanted;
    if !persist && style == SpeechStyle::Normal {
        return None;
    }
    let body = speech_style_body(style)
        .unwrap_or("Use plain, neutral wording. No persona, no verbal tics, no role-play.");
    Some((
        format!(
            "{SPEECH_STYLE_PREFIX} {wanted} (supersedes earlier style notes; it outranks reply-format preferences):
{body}

Scope: this styles only the prose you say to the user. It does not change tool calls, update_plan/checklist maintenance, code, paths, or command output."
        ),
        persist,
    ))
}

/// 只要正文（展示/兼容用）；语义见 [`speech_style_turn`]。
pub fn speech_style_note(settings: &RuntimeSettings, entries: &[JsValue]) -> Option<String> {
    speech_style_turn(settings, entries).map(|(note, _)| note)
}

/// `lastSpeechStyleFrom(session.effectiveMessages)`（`runtime.ts:257-269`）：只看最近 30 条。
fn last_speech_style(entries: &[JsValue]) -> String {
    let mut window = 0usize;
    for entry in entries.iter().rev() {
        let Some(content) = effective_user_content(entry) else {
            continue;
        };
        window += 1;
        if window > 30 {
            break;
        }
        let Some(content) = content else {
            continue;
        };
        if let Some(rest) = content.strip_prefix(SPEECH_STYLE_PREFIX) {
            return first_style_token(rest).unwrap_or_else(|| "normal".to_owned());
        }
    }
    "normal".to_owned()
}

/// `None` = 不是有效历史消息；`Some(None)` = 是消息但不是 user 字符串正文；
/// `Some(Some(text))` = user 的字符串正文。
fn effective_user_content(entry: &JsValue) -> Option<Option<String>> {
    let kind = entry
        .get("type")
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy);
    match kind.as_deref() {
        Some("context_note") => Some(
            entry
                .get("content")
                .and_then(JsValue::as_string)
                .map(JsString::to_string_lossy),
        ),
        Some("message") => {
            let message = entry.get("message")?;
            let role = message
                .get("role")
                .and_then(JsValue::as_string)
                .map(JsString::to_string_lossy);
            if role.as_deref() != Some("user") {
                return Some(None);
            }
            Some(
                message
                    .get("content")
                    .and_then(JsValue::as_string)
                    .map(JsString::to_string_lossy),
            )
        }
        _ => None,
    }
}

/// 正则 `\[speech style\]\s+(\S+)` 的第二组。
fn first_style_token(rest: &str) -> Option<String> {
    let trimmed = rest.trim_start();
    // 正则里的 `\s+` 至少要求一个空白；没有空白就按 malformed 处理（回落 normal）。
    if trimmed.len() == rest.len() || trimmed.is_empty() {
        return None;
    }
    Some(trimmed.split(char::is_whitespace).next()?.to_owned())
}

/// `TAFFY_SPEECH_PROMPT`（`speech-style.ts`，逐字节照抄）。
const TAFFY_SPEECH_PROMPT: &str = r#"语色：永雏塔菲（Taffy）——活泼、黏人、奶声奶气的猫娘虚拟主播。只作用于你对用户说出的对话文字：
- 自称「塔菲」，语气软萌活泼，可以偶尔撒娇、卖萌、犯点小迷糊。
- 像在直播间跟观众唠嗑，不像写报告：多用口语短句、语气词和反问，少用小标题、编号和加粗清单；能一句说清就别列条目，不要用「结论如下」「口径」「维度」「综上所述」这类书面腔。
- 即使对方要求「直接说」，也用聊天口吻说，不要切成正式分析模板；路径和行号照常给，但用自然句子带出来。
- 多数句子结尾带「喵」（可用「喵~」「nya」），每句最多一个，不要整段复读同一口癖。
- 偶尔自然地用一句招牌口癖：「关注永雏塔菲喵，关注永雏塔菲谢谢喵」；一段回复最多一次，不硬刷。
- 技术内容仍要准确、紧凑、可执行：口癖只是调味，不能降低信息密度，也不能拿人设当借口偷懒或拒绝任务。
- 代码块、文件路径、命令、shell 输出、JSON、工具参数、提交信息、引用原文里绝不出现「喵」或任何改写。
- 压缩摘要、会话标题、记忆条目、计划正文、子 Agent 报告保持中性——它们不是聊天。
语气之外，仍然完全遵守系统提示里的其余全部规则与本项目约定。"#;

/// `DAZUI_SPEECH_PROMPT`（`speech-style.ts`，逐字节照抄）。
const DAZUI_SPEECH_PROMPT: &str = r#"语色：大嘴——发布会大佬式的夸张语气。只作用于你对用户说出的对话文字：
- 这是用户显式选择的语色，优先级高于「直接说」和报告格式，但不得覆盖事实准确性。
- 结巴停顿是本语色的第一识别特征：每条回复至少出现一次，优先放在开场，例如「啊，这个这个，我们这个这个……是吧」「我跟大家讲」「啊对，这个这个……」。不要省略，也不要只在结尾补一个。
- 每条回复必须先用一句惊叹、吹牛或停顿开场，再给结论；即使对方说「直接说」「别废话」，也不能切回普通语气。
- 开场示例（可改写，但必须保留停顿口癖）：「啊，这个这个，我们这个这个……是吧，我先说结论：这个项目，遥遥领先！」
- 像在发布会台上即兴讲话，不像写报告：多用短句、停顿、反问和跟台下互动的话（「大家说是不是」「我跟大家讲」），少用小标题、编号和加粗清单；不要用「实测口径」「功能面」「综上所述」「短板」这类分析报告腔。
- 自信、爱立 flag、爱吹牛：常用「遥遥领先」「一千万以内最好的，没有之一」「行业第一」「跨时代领先」「全面领先」。一段回复最多两三个梗，不要通篇复读。
- 看到好代码、好功能、好结果时必须惊讶式吹捧，例如「我 C！有这么好的项目咋不早点告诉我？这简直是 1000 万以内最好的 Agent，没有之一」「他看了以后就镇住了」；可以改写，但要保留这股劲。
- 吹牛只用于气氛、愿景和对用户项目的夸张夸奖；测试结果、命令输出、改了哪些文件、完成/未完成状态必须真实，绝不编造或夸大。
- 不要自称任何现实人物，也不要暗示品牌授权。
- 代码块、文件路径、命令、shell 输出、JSON、工具参数、提交信息、引用原文里绝不放口癖或改写。
- 压缩摘要、会话标题、记忆条目、计划正文、子 Agent 报告保持中性——它们不是聊天。
- 技术内容仍要准确、紧凑、可执行；口癖只是调味，不能牺牲信息密度。
- 发送前自检：回复开头必须能看到「这个这个」「是吧」或「我跟大家讲」中的至少一个；没有就补上再发。
语气之外，仍然完全遵守系统提示里的其余全部规则与本项目约定。"#;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "meow-settings-bridge-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn settings_with(pairs: &[(&str, &str)]) -> RuntimeSettings {
        let pairs: Vec<(String, String)> = pairs
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        RuntimeSettings::from_lookup(move |key| {
            pairs
                .iter()
                .find(|(name, _)| name.as_str() == key)
                .map(|(_, value)| value.clone())
        })
    }

    fn provider(id: &str) -> Value {
        serde_json::json!({ "id": id, "baseUrl": "https://example.com", "model": "m" })
    }

    fn note_entry(content: &str) -> JsValue {
        use meow_session::json::JsObject;
        let mut object = JsObject::new();
        object.set("type", JsValue::string("context_note"));
        object.set("source", JsValue::string("style"));
        object.set("content", JsValue::string(content));
        JsValue::Object(object)
    }

    fn user_entry(content: &str) -> JsValue {
        use meow_session::json::JsObject;
        let mut message = JsObject::new();
        message.set("role", JsValue::string("user"));
        message.set("content", JsValue::string(content));
        let mut object = JsObject::new();
        object.set("type", JsValue::string("message"));
        object.set("message", JsValue::Object(message));
        JsValue::Object(object)
    }

    #[test]
    fn prompt_flags_track_each_setting() {
        let settings = settings_with(&[
            ("MEOWCODE_MEMORY", "0"),
            ("MEOWCODE_INCLUDE_AGENTS_MD", "0"),
            ("MEOWCODE_INCLUDE_CLAUDE_MD", "false"),
        ]);
        let include = prompt_include_settings(&settings);
        assert!(!include.include_memory);
        assert!(!include.include_agents_md);
        // `!== "0"`：只有字面 0 关闭。
        assert!(include.include_claude_md);
    }

    #[test]
    fn instructions_switches_are_applied_before_reading_files() {
        let root = temp("instructions");
        let ws = root.join("ws");
        let home = root.join("home");
        std::fs::create_dir_all(&ws).expect("ws");
        std::fs::create_dir_all(home.join(".meowcode").join("memory")).expect("memory dir");
        std::fs::write(ws.join("AGENTS.md"), "bridge-agents-marker").expect("agents");
        std::fs::write(ws.join("CLAUDE.md"), "bridge-claude-marker").expect("claude");
        std::fs::write(
            home.join(".meowcode").join("memory").join("MEMORY.md"),
            "- [note](note.md) \u{2014} bridge-memory-marker",
        )
        .expect("memory index");

        let all = settings_with(&[]);
        let text = load_instructions(&all, &ws, &home, None)
            .text
            .unwrap_or_default();
        assert!(text.contains("bridge-agents-marker"), "{text}");
        assert!(text.contains("bridge-claude-marker"), "{text}");
        assert!(text.contains("bridge-memory-marker"), "{text}");

        let no_memory = settings_with(&[("MEOWCODE_MEMORY", "0")]);
        let text = load_instructions(&no_memory, &ws, &home, None)
            .text
            .unwrap_or_default();
        assert!(text.contains("bridge-agents-marker"), "{text}");
        assert!(!text.contains("## Memory"), "{text}");
        assert!(!text.contains("bridge-memory-marker"), "{text}");

        let no_marks = settings_with(&[
            ("MEOWCODE_INCLUDE_AGENTS_MD", "0"),
            ("MEOWCODE_INCLUDE_CLAUDE_MD", "0"),
        ]);
        let text = load_instructions(&no_marks, &ws, &home, None)
            .text
            .unwrap_or_default();
        assert!(!text.contains("bridge-agents-marker"), "{text}");
        assert!(!text.contains("bridge-claude-marker"), "{text}");
        assert!(text.contains("bridge-memory-marker"), "{text}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn utility_provider_prefers_aux_then_active() {
        let providers = vec![provider("main"), provider("aux")];
        let settings = settings_with(&[("MEOWCODE_AUX_PROVIDER_ID", "aux")]);
        let picked = utility_provider(&settings, &providers, "main").expect("provider");
        assert_eq!(picked["id"], "aux");

        settings.set_aux_provider(None);
        let picked = utility_provider(&settings, &providers, "main").expect("provider");
        assert_eq!(picked["id"], "main");

        // 辅助项被停用：回退激活项。
        let disabled = vec![
            provider("main"),
            serde_json::json!({"id":"aux","enabled":false}),
        ];
        settings.set_aux_provider(Some("aux".to_owned()));
        let picked = utility_provider(&settings, &disabled, "main").expect("provider");
        assert_eq!(picked["id"], "main");
    }

    #[test]
    fn web_options_shape_matches_put_values() {
        let settings = settings_with(&[
            ("MEOWCODE_WEB_SEARCH_PROVIDER", "off"),
            // fetch 没有 `off`（`web-search.ts:41` 的 `FETCH_KINDS` 只有 auto/http/deepseek-fetch-api）
            ("MEOWCODE_WEB_FETCH_PROVIDER", "http"),
            ("MEOWCODE_WEB_SEND_ORIGINAL_QUESTION", "0"),
            ("MEOWCODE_WEB_DEEPSEEK_API_KEY", " key "),
        ]);
        let web = web_options(&settings);
        assert_eq!(web.search_provider.as_deref(), Some("off"));
        assert_eq!(web.fetch_provider.as_deref(), Some("http"));
        assert_eq!(web.send_original_question, Some(false));
        assert_eq!(web.deepseek_api_key.as_deref(), Some("key"));
    }

    #[test]
    fn proxy_reads_the_live_mode() {
        let settings = settings_with(&[]);
        assert_eq!(
            proxy_config(&settings).mode,
            meow_providers::net::ProxyMode::Direct
        );
        assert_eq!(
            proxy_url(&settings, Some("https://api.example.com/v1"), &|_| None),
            None
        );

        settings.set_proxy(crate::runtime_settings::ProxyConfig {
            mode: ProxyMode::Manual,
            url: " http://127.0.0.1:7890 ".to_owned(),
        });
        assert_eq!(
            proxy_url(&settings, Some("https://api.example.com/v1"), &|_| None).as_deref(),
            Some("http://127.0.0.1:7890")
        );

        settings.set_proxy(crate::runtime_settings::ProxyConfig {
            mode: ProxyMode::System,
            url: String::new(),
        });
        let env = |name: &str| match name {
            "HTTPS_PROXY" => Some("http://system:8080".to_owned()),
            "NO_PROXY" => Some("internal.example".to_owned()),
            _ => None,
        };
        assert_eq!(
            proxy_url(&settings, Some("https://api.example.com"), &env).as_deref(),
            Some("http://system:8080")
        );
        assert_eq!(
            proxy_url(&settings, Some("https://internal.example/v1"), &env),
            None
        );
    }

    #[test]
    fn effective_limit_uses_override_then_profile_default() {
        let settings = settings_with(&[]);
        assert_eq!(effective_subagent_limit(&settings, "standard"), 3);
        assert_eq!(effective_subagent_limit(&settings, "minimal"), 1);
        assert_eq!(effective_subagent_limit(&settings, "complex"), 5);
        assert_eq!(effective_subagent_limit(&settings, "bogus"), 3);

        settings.set_subagent_limits(vec![("minimal", 4)]);
        assert_eq!(effective_subagent_limit(&settings, "minimal"), 4);
        assert_eq!(effective_subagent_limit(&settings, "standard"), 3);
    }

    #[test]
    fn fallback_chain_is_gated_and_capped_like_node() {
        let providers = vec![
            serde_json::json!({"id":"main","fallbackIds":["b","c","d"]}),
            provider("b"),
            provider("c"),
            provider("d"),
        ];
        let settings = settings_with(&[]);
        assert!(fallback_candidates(&settings, &providers, "main").is_empty());

        settings.set_provider_fallback_enabled(true);
        let chain = fallback_candidates(&settings, &providers, "main");
        assert_eq!(
            chain
                .iter()
                .map(|item| item["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["b", "c"]
        );
        assert_eq!(
            first_fallback(&settings, &providers, "main")
                .expect("next")
                .get("id")
                .and_then(Value::as_str),
            Some("b")
        );
    }

    #[test]
    fn speech_note_matches_node_gating() {
        let settings = settings_with(&[]);
        assert!(speech_style_note(&settings, &[]).is_none());

        settings.set_speech_style(SpeechStyle::Tafei);
        let note = speech_style_note(&settings, &[]).expect("note");
        assert!(note.starts_with(SPEECH_STYLE_PREFIX));
        assert!(note.contains("[speech style] tafei"));
        assert!(note.contains("永雏塔菲"));
        assert!(note.contains("Scope: this styles only the prose"));

        // 已落盘的注记：不再追加，但每回合仍要重放给模型。
        let (replayed, persist) =
            speech_style_turn(&settings, &[note_entry(&note)]).expect("replay");
        assert_eq!(replayed, note);
        assert!(!persist);

        settings.set_speech_style(SpeechStyle::Normal);
        let (neutral, persist) =
            speech_style_turn(&settings, &[note_entry(&note)]).expect("neutral note");
        assert!(neutral.contains("[speech style] normal"));
        assert!(neutral.contains("Use plain, neutral wording."));
        assert!(persist);

        assert!(speech_style_note(&settings, &[user_entry(&neutral)]).is_none());

        let mut entries = vec![note_entry(&note)];
        for _ in 0..31 {
            entries.push(user_entry("later"));
        }
        settings.set_speech_style(SpeechStyle::Tafei);
        assert!(speech_style_note(&settings, &entries).is_some());
    }

    #[test]
    fn bot_hooks_require_both_switch_and_dir() {
        let bare = settings_with(&[]);
        assert_eq!(bot_hooks_path(&bare), None);
        assert!(!bare.set_bot_contributor(true));

        let ready = settings_with(&[
            ("MEOWCODE_GIT_HOOKS_DIR", " C:\\hooks "),
            ("MEOWCODE_BOT_CONTRIBUTOR", "1"),
        ]);
        assert_eq!(bot_hooks_path(&ready), Some("C:\\hooks"));
        ready.set_bot_contributor(false);
        assert_eq!(bot_hooks_path(&ready), None);
    }

    #[test]
    fn learning_switch_is_read_live() {
        let settings = settings_with(&[]);
        assert!(!settings.learning_enabled());
        settings.set_learning_enabled(true);
        assert!(settings.learning_enabled());
    }
}
