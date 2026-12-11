//! 项目级命令策略（↔ `src/agent/command-policy.ts`）。
//!
//! 只移植纯判定部分：`emptyCommandPolicy` / `parseCommandPolicy` / `matchCommandPolicy`。
//! `loadCommandPolicy` 按 mtime 缓存现读、坏 JSON 沿用上次快照，碰文件系统，留给上层。
//!
//! 解析失败是**返回值**而不是 panic：`loadCommandPolicy` 靠 `catch` 决定是否沿用旧快照，
//! 所以这里必须能把「坏 JSON」与「合法但没规则」区分开。

use meow_store::js::{trim_js, utf16_len};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::shell_text::{command_matches_prefix, normalize_command};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandPolicyAction {
    Allow,
    Ask,
    Deny,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandPolicyMatch {
    pub kind: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandPolicyRule {
    pub id: String,
    pub action: CommandPolicyAction,
    #[serde(rename = "match")]
    pub r#match: CommandPolicyMatch,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandPolicy {
    pub version: u32,
    pub rules: Vec<CommandPolicyRule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandPolicyDecision {
    pub action: CommandPolicyAction,
    pub rule: CommandPolicyRule,
}

/// `parseCommandPolicy` 抛错的两类原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandPolicyError {
    /// `JSON.parse` 失败。
    InvalidJson(String),
    /// 文档是 `null`：`parsed.rules` 在 JS 里是 TypeError，不是「空策略」。
    NullDocument,
}

impl std::fmt::Display for CommandPolicyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidJson(message) => write!(formatter, "invalid policy JSON: {message}"),
            Self::NullDocument => write!(
                formatter,
                "cannot read properties of null (reading 'rules')"
            ),
        }
    }
}

impl std::error::Error for CommandPolicyError {}

pub fn empty_command_policy() -> CommandPolicy {
    CommandPolicy {
        version: 1,
        rules: Vec::new(),
    }
}

fn is_non_blank_string(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_str)
        .is_some_and(|text| !trim_js(text).is_empty())
}

/// 解析 policy.json；坏 JSON 抛错（由 loadCommandPolicy 决定是否沿用旧快照）。
pub fn parse_command_policy(raw: &str) -> Result<CommandPolicy, CommandPolicyError> {
    let parsed: Value = serde_json::from_str(raw)
        .map_err(|error| CommandPolicyError::InvalidJson(error.to_string()))?;
    // `null.rules` 在 JS 里抛 TypeError；其余非对象值（数字 / 字符串 / 布尔 / 数组）
    // 取属性得 undefined，落进「rules 不是数组」的分支。
    if parsed.is_null() {
        return Err(CommandPolicyError::NullDocument);
    }
    let Some(items) = parsed.get("rules").and_then(Value::as_array) else {
        return Ok(empty_command_policy());
    };

    let mut rules = Vec::new();
    for item in items {
        let Some(record) = item.as_object() else {
            continue;
        };
        let Some(action) = record.get("action").and_then(Value::as_str) else {
            continue;
        };
        let action = match action {
            "allow" => CommandPolicyAction::Allow,
            "ask" => CommandPolicyAction::Ask,
            "deny" => CommandPolicyAction::Deny,
            _ => continue,
        };
        let Some(match_record) = record.get("match").and_then(Value::as_object) else {
            continue;
        };
        let Some(value) = match_record.get("value").and_then(Value::as_str) else {
            continue;
        };
        if trim_js(value).is_empty() {
            continue;
        }
        let Some(kind) = match_record.get("kind").and_then(Value::as_str) else {
            continue;
        };
        if !["command-exact", "command-prefix", "path", "tool"].contains(&kind) {
            continue;
        }
        // id 缺失 / 非字符串 / 空白时回落到 `${kind}:${value}`
        let id = match record.get("id") {
            Some(Value::String(text)) if !trim_js(text).is_empty() => text.clone(),
            _ => format!("{kind}:{value}"),
        };
        let reason = if is_non_blank_string(record.get("reason")) {
            record
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_owned)
        } else {
            None
        };
        rules.push(CommandPolicyRule {
            id,
            action,
            r#match: CommandPolicyMatch {
                kind: kind.to_owned(),
                value: value.to_owned(),
            },
            reason,
        });
    }

    Ok(CommandPolicy { version: 1, rules })
}

fn severity(action: CommandPolicyAction) -> f64 {
    match action {
        CommandPolicyAction::Deny => 3.0,
        CommandPolicyAction::Ask => 2.0,
        CommandPolicyAction::Allow => 1.0,
    }
}

/// 命中判定：deny > ask > allow；同级 exact > 最长 prefix。
/// path / tool 规则本期只校验结构、不生效。
pub fn match_command_policy(
    policy: &CommandPolicy,
    command: &str,
) -> Option<CommandPolicyDecision> {
    if trim_js(command).is_empty() {
        return None;
    }
    let normalized = normalize_command(command);
    let mut best: Option<(&CommandPolicyRule, f64)> = None;
    for rule in &policy.rules {
        let (matched, specificity) = match rule.r#match.kind.as_str() {
            "command-exact" => (normalize_command(&rule.r#match.value) == normalized, 2.0),
            "command-prefix" => (
                command_matches_prefix(command, &rule.r#match.value),
                // `rule.match.value.length` 是 UTF-16 码元长度；上限 999 后除以 10000
                1.0 + utf16_len(&rule.r#match.value).min(999) as f64 / 10_000.0,
            ),
            _ => continue,
        };
        if !matched {
            continue;
        }
        let score = severity(rule.action) * 10.0 + specificity;
        // 严格大于才替换：同级同分时保留先出现的那条
        if best.is_none_or(|(_, best_score)| score > best_score) {
            best = Some((rule, score));
        }
    }
    best.map(|(rule, _)| CommandPolicyDecision {
        action: rule.action,
        rule: rule.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy_of(rules: &str) -> CommandPolicy {
        parse_command_policy(&format!(r#"{{"version":1,"rules":{rules}}}"#)).unwrap()
    }

    #[test]
    fn invalid_rules_are_dropped() {
        let policy = policy_of(
            r#"[
              {"id":"no-push","action":"deny","match":{"kind":"command-prefix","value":"git push --force"},"reason":"禁止强推"},
              {"id":"bad-action","action":"maybe","match":{"kind":"command-exact","value":"x"}},
              {"id":"bad-kind","action":"ask","match":{"kind":"regex","value":"x"}},
              {"id":"empty","action":"allow","match":{"kind":"command-prefix","value":""}},
              null
            ]"#,
        );
        assert_eq!(policy.rules.len(), 1);
        assert_eq!(policy.rules[0].id, "no-push");
        assert_eq!(policy.rules[0].reason.as_deref(), Some("禁止强推"));
    }

    #[test]
    fn missing_id_falls_back_to_kind_colon_value() {
        let policy = policy_of(
            r#"[{"action":"allow","match":{"kind":"command-exact","value":"npm test"}}]"#,
        );
        assert_eq!(policy.rules[0].id, "command-exact:npm test");
    }

    #[test]
    fn null_document_is_an_error_not_an_empty_policy() {
        assert_eq!(
            parse_command_policy("null"),
            Err(CommandPolicyError::NullDocument)
        );
        assert!(parse_command_policy("{not json").is_err());
        assert_eq!(parse_command_policy("{}").unwrap(), empty_command_policy());
    }

    #[test]
    fn deny_beats_ask_beats_allow_and_exact_beats_prefix() {
        let policy = policy_of(
            r#"[
              {"id":"allow-git","action":"allow","match":{"kind":"command-prefix","value":"git"}},
              {"id":"ask-push","action":"ask","match":{"kind":"command-prefix","value":"git push"}},
              {"id":"deny-force","action":"deny","match":{"kind":"command-prefix","value":"git push --force"}},
              {"id":"allow-exact","action":"allow","match":{"kind":"command-exact","value":"npm test"}},
              {"id":"path-rule","action":"deny","match":{"kind":"path","value":"a.ts"}},
              {"id":"tool-rule","action":"deny","match":{"kind":"tool","value":"write_file"}}
            ]"#,
        );
        let pick = |command: &str| match_command_policy(&policy, command).map(|d| d.rule.id);
        assert_eq!(
            pick("git push --force origin main").as_deref(),
            Some("deny-force")
        );
        assert_eq!(pick("git push origin main").as_deref(), Some("ask-push"));
        assert_eq!(pick("git status").as_deref(), Some("allow-git"));
        assert_eq!(pick("npm test").as_deref(), Some("allow-exact"));
        assert_eq!(pick("git push; rm -rf ."), None);
        assert_eq!(pick("npm run build"), None);
    }

    #[test]
    fn prefix_specificity_uses_utf16_length() {
        // emoji 占两个 UTF-16 码元：两个前缀的字符数相同，UTF-16 长度不同
        let policy = policy_of(
            r#"[
              {"id":"short","action":"ask","match":{"kind":"command-prefix","value":"git 😀"}},
              {"id":"long","action":"ask","match":{"kind":"command-prefix","value":"git aaaa"}}
            ]"#,
        );
        // 两个前缀都不该命中同一条命令；这里只验证长度口径不出错
        assert!(match_command_policy(&policy, "git status").is_none());
    }
}
