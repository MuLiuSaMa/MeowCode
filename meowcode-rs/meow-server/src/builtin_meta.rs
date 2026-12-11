//! 内置插件元数据（↔ `src/plugins/builtin-meta.ts` 的 `BUILTIN_PLUGIN_META` /
//! `iconSvgToDataUrl`）。
//!
//! 内置插件不在市场索引里：Node 的 loader 在描述符上补 `displayName` / `description` /
//! `iconUrl`（`src/plugins/loader.ts:394-401`），否则 UI 会退化成字母兜底图标 +
//! 「暂无介绍」。这里逐字迁移三项（显示名、一行介绍、图标 SVG），`icon_url` 与 Node
//! `Buffer.from(svg, "utf8").toString("base64")` 逐字节一致：标准字母表、无换行、
//! 末尾按 `=` 补齐。

/// 一项内置插件元数据。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinPluginMeta {
    /// 列表显示名（缺省显示插件 id）。
    pub display_name: &'static str,
    /// 一行介绍。
    pub description: &'static str,
    /// SVG 源码（`<img>` 消费，转 dataUrl 下发）。
    pub icon_svg: &'static str,
    /// 插件注册的能力（Node 在 load 时由 `api.registerTool` / `registerCommand` /
    /// `api.on` 登记，`registry.listDescriptors()` 再追加到描述符上）。
    pub capabilities: BuiltinCapabilities,
}

/// 内置插件的静态能力声明。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinCapabilities {
    /// `toolNames`（注册顺序）。
    pub tool_names: &'static [&'static str],
    /// `commandNames`（注册顺序）。
    pub command_names: &'static [&'static str],
    /// `hookEvents`（注册顺序）。
    pub hook_events: &'static [&'static str],
    /// `registerCommand` 的 `{ name, description }`，顺序同插件源码。
    pub commands: &'static [(&'static str, &'static str)],
}

/// 什么都不注册（电脑控制插件在非桌面环境的形态）。
const NO_CAPABILITIES: BuiltinCapabilities = BuiltinCapabilities {
    tool_names: &[],
    command_names: &[],
    hook_events: &[],
    commands: &[],
};

/// 电脑控制：屏幕 + 光标（屏内十字准星），品牌青蓝。
const COMPUTER_CONTROL_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 48 48"><rect width="48" height="48" rx="12" fill="#181818"/><rect x="10" y="12" width="28" height="19" rx="2.5" fill="none" stroke="#4CC2FF" stroke-width="2.4"/><path d="M24 31v6M17 37h14" fill="none" stroke="#4CC2FF" stroke-width="2.4" stroke-linecap="round"/><circle cx="24" cy="21.5" r="6.5" fill="none" stroke="#4CC2FF" stroke-width="2.2"/><path d="M24 13v17M15.5 21.5h17" stroke="#4CC2FF" stroke-width="2.2" stroke-linecap="round"/></svg>"##;

/// Claude 官方星标（与模型映射 model-provider-claude 同款 glyph，品牌橙 #ff7043）。
const CLAUDE_MARK_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 48 48"><rect width="48" height="48" rx="12" fill="#181818"/><g transform="translate(11.4,11.4) scale(1.575)"><g fill="#ff7043"><path d="m14.375 6.48.49.28v.209l-.14.489-5.937 1.397-.558-1.387zm0 0"/><path d="m12.155 2.373.683.143.182.224.173.535-.072.342-3.983 5.447L7.81 7.737l3.673-4.82z"/><path d="m8.719 1.522.419-.28.349.14.349.49-.957 5.748-.65-.441-.279-.769.49-4.33z"/><path d="m4.239 1.614.43-.55L4.95 1l.558.081.275.216 2.004 4.442.724 2.11-.848.471-3.231-5.864z"/><path d="m2.154 4.665-.14-.56.42-.488.488.07h.14l2.933 2.165.908.698 1.257.978-.698 1.187-.629-.489-.419-.419-4.05-2.863z"/><path d="M1.316 8.296 1 7.946v-.31l.316-.108 3.562.21 3.491.279-.113.695-6.66-.346z"/><path d="M3.411 11.931h-.698l-.278-.32v-.382l1.186-.838 4.82-3.068.487.833z"/><path d="m4.738 13.883-.28.07-.418-.21.07-.35 4.12-5.446.558.768-3.072 4.05z"/><path d="m8.23 14.581-.21.28-.419.14-.349-.28-.21-.42L8.09 8.646l.629.07z"/><path d="M11.791 13.045v.558l-.07.21-.279.14-.489-.066-3.356-4.996 1.331-1.014 1.117 2.025.105.733z"/><path d="m13.398 12.207.07.349-.21.279-.21-.07-1.187-.838-1.815-1.606-1.397-.978.419-1.326.698.419.42.768z"/><path d="m12.49 8.645 1.746.14.419.28.279.418v.302l-.768.327-3.911-.978-1.606-.07.419-1.466 1.117.838z"/></g></g></svg>"##;

/// 技能与插件创作：火花（lucide sparkles 风格），品牌琥珀。
const EXTENSION_AUTHORING_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 48 48"><rect width="48" height="48" rx="12" fill="#181818"/><g transform="translate(11.4,11.4) scale(1.05)" fill="none" stroke="#F5C451" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M9.937 15.5A2 2 0 0 0 8.5 14.063l-6.135-1.582a.5.5 0 0 1 0-.962L8.5 9.936A2 2 0 0 0 9.937 8.5l1.582-6.135a.5.5 0 0 1 .963 0L14.063 8.5A2 2 0 0 0 15.5 9.937l6.135 1.581a.5.5 0 0 1 0 .964L15.5 14.063a2 2 0 0 0-1.437 1.437l-1.582 6.135a.5.5 0 0 1-.963 0z"/><path d="M20 3v4"/><path d="M22 5h-4"/><path d="M4 17v2"/><path d="M5 18H3"/></g></svg>"##;

/// `BUILTIN_PLUGIN_META`（`src/plugins/builtin-meta.ts`）的插件 id → 元数据。
static BUILTIN_PLUGIN_META: &[(&str, BuiltinPluginMeta)] = &[
    (
        "claude-code-hooks",
        BuiltinPluginMeta {
            display_name: "Claude Code hooks 桥接",
            description: "读取 ~/.claude 与工作区 .claude 下的 settings.json，把 Claude Code 生态的 hook 脚本桥接进 MeowCode：PreToolUse / PostToolUse / UserPromptSubmit / Stop / SessionStart 五个事件，退出码与 JSON stdout 语义与 Claude Code 一致。脚本即配即用，不需要时在插件页停用。",
            icon_svg: CLAUDE_MARK_SVG,
            capabilities: BuiltinCapabilities {
                tool_names: &[],
                command_names: &["cc-hooks"],
                hook_events: &[
                    "tool_call",
                    "tool_result",
                    "permission_request",
                    "prompt_submit",
                    "turn_stop",
                    "session_start",
                    "session_end",
                    "subagent_start",
                    "compaction_start",
                    "compaction_end",
                ],
                commands: &[(
                    "cc-hooks",
                    "查看当前生效的 Claude Code hooks 配置（~/.claude 与工作区 .claude；工作区默认不执行）",
                )],
            },
        },
    ),
    (
        "computer-control",
        BuiltinPluginMeta {
            display_name: "电脑控制",
            description: "让 agent 看到并操作这台电脑：截屏、鼠标点击、键盘输入、滚动、拖拽、窗口切换、剪贴板读写（10 个 computer_* 工具）。坐标以最近一次截图的像素空间为准并自动换算 DPI。启用插件即授权 agent 控机，时间线里每个动作可见可中止。",
            icon_svg: COMPUTER_CONTROL_SVG,
            capabilities: BuiltinCapabilities {
                tool_names: &[
                    "computer_screenshot",
                    "computer_click",
                    "computer_type",
                    "computer_key",
                    "computer_scroll",
                    "computer_drag",
                    "computer_window_list",
                    "computer_window_activate",
                    "computer_clipboard",
                    "computer_wait",
                ],
                command_names: &["computer"],
                hook_events: &[],
                commands: &[(
                    "computer",
                    "电脑控制：让 agent 截屏查看屏幕并操作鼠标键盘（先在插件页启用）",
                )],
            },
        },
    ),
    (
        "extension-authoring",
        BuiltinPluginMeta {
            display_name: "技能与插件创作",
            description: "让 AI 直接帮你新建技能或插件：技能写入 ~/.meowcode/skills 并即刻可用，插件写入 ~/.meowcode/plugins 后热重载加载。插件是任意代码，创建前会弹审批。",
            icon_svg: EXTENSION_AUTHORING_SVG,
            capabilities: BuiltinCapabilities {
                tool_names: &["plugin_authoring_guide", "create_skill", "create_plugin"],
                command_names: &[],
                hook_events: &["context_inject"],
                commands: &[],
            },
        },
    ),
];

/// `BUILTIN_PLUGIN_META[id].capabilities`，另按 Node 的运行时条件收窄：
/// 电脑控制插件在 `MEOWCODE_COMPUTER_HOST` 缺失时**整个插件不注册任何工具/命令**
/// （`computer-control/index.ts` 的 `if (!baseUrl) return undefined`），所以描述符上也不该有。
pub fn builtin_capabilities(plugin_id: &str) -> Option<&'static BuiltinCapabilities> {
    let meta = builtin_meta(plugin_id)?;
    if plugin_id == "computer-control" {
        let host = std::env::var("MEOWCODE_COMPUTER_HOST")
            .map(|value| value.trim().to_owned())
            .unwrap_or_default();
        if host.is_empty() {
            return Some(&NO_CAPABILITIES);
        }
    }
    Some(&meta.capabilities)
}

const DATA_URL_PREFIX: &str = "data:image/svg+xml;base64,";

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// 取内置插件元数据；非内置 id 返回 `None`（↔ `builtinMeta`）。
pub fn builtin_meta(plugin_id: &str) -> Option<&'static BuiltinPluginMeta> {
    BUILTIN_PLUGIN_META
        .iter()
        .find(|(id, _)| *id == plugin_id)
        .map(|(_, meta)| meta)
}

/// SVG 源码 → dataUrl（↔ `iconSvgToDataUrl`）。
pub fn icon_svg_to_data_url(svg: &str) -> String {
    let mut url = String::with_capacity(DATA_URL_PREFIX.len() + svg.len().div_ceil(3) * 4);
    url.push_str(DATA_URL_PREFIX);
    url.push_str(&base64_encode(svg.as_bytes()));
    url
}

/// 标准 base64（RFC 4648 §4）：无换行，余 1 字节补 `==`、余 2 字节补 `=`。
fn base64_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map(u32::from).unwrap_or(0);
        let b2 = chunk.get(2).copied().map(u32::from).unwrap_or(0);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(BASE64_ALPHABET[((triple >> 18) & 63) as usize] as char);
        out.push(BASE64_ALPHABET[((triple >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(BASE64_ALPHABET[((triple >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(BASE64_ALPHABET[(triple & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_node_without_line_breaks_and_with_padding() {
        // `Buffer.from(x, "utf8").toString("base64")`
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert!(!base64_encode(b"foobarbazqux").contains('\n'));
    }

    #[test]
    fn builtin_data_urls_have_node_prefix_and_length() {
        // 长度取自 `node -e` 跑 `dist/plugins/builtin-meta.js` 的
        // `iconSvgToDataUrl(meta.iconSvg).length`。
        for (id, url_len) in [
            ("claude-code-hooks", 1762usize),
            ("computer-control", 690),
            ("extension-authoring", 834),
        ] {
            let meta = builtin_meta(id).unwrap_or_else(|| panic!("{id} 必须在内置元数据里"));
            let url = icon_svg_to_data_url(meta.icon_svg);
            assert!(
                url.starts_with("data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cD"),
                "{id}: {url}"
            );
            assert_eq!(url.len(), url_len, "{id}");
            assert!(!url.contains('\n') && !url.contains('\r'), "{id}");
        }
    }

    #[test]
    fn unknown_builtin_id_is_none() {
        assert!(builtin_meta("").is_none());
        assert!(builtin_meta("not-a-builtin").is_none());
        assert!(builtin_meta("Claude-Code-Hooks").is_none());
    }
}
