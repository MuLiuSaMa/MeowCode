//! 项目级审批规则（↔ `src/agent/approval-rules.ts`）。
//!
//! 只移植纯判定部分：`toRulePath` / `commandPrefix` / `matchApprovalRule`。
//! 落盘相关的 `readApprovalRules` / `addApprovalRule` / `removeApprovalRule` /
//! `clearApprovalRules` 碰文件系统，留给上层（Rust 侧读 approvals.json 后喂进来）。
//!
//! `kind` 用 `String` 而不是枚举：`readApprovalRules` 只校验 `match.kind` 是字符串，
//! 磁盘上完全可能躺着一个历史遗留的未知 kind，Node 侧的处理是「永远不命中」而不是报错。

use std::sync::LazyLock;

use meow_store::js::trim_js;
use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::js_path::{self, Platform};
use crate::js_regex::js_test;
use crate::shell_text::{
    command_matches_prefix, has_shell_meta, normalize_command, split_whitespace,
};

/// 一条已记住的放行规则。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRule {
    pub id: String,
    pub tool: String,
    #[serde(rename = "match")]
    pub r#match: ApprovalRuleMatch,
    #[serde(rename = "createdAt")]
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRuleMatch {
    pub kind: String,
    pub value: String,
    /// `fileSha` 缺席（`undefined`）表示「不校验版本」；`null` / 数字在 JS 里是
    /// 「永远匹配不上任何版本」——`undefined` 与 `null` 在 `===` 下不等，所以必须能区分。
    #[serde(
        rename = "fileSha",
        default,
        deserialize_with = "present_or_absent",
        skip_serializing_if = "Option::is_none"
    )]
    pub file_sha: Option<Value>,
}

/// 缺席 → `None`；显式出现（哪怕是 `null`）→ `Some(value)`。
fn present_or_absent<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// 绝对路径 + 当前版本（captureVersion）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalTarget {
    pub path: String,
    pub version: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ApprovalRuleMatchInput {
    pub tool: String,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub targets: Option<Vec<ApprovalTarget>>,
}

/// 规则里的路径统一存工作区相对 POSIX 形式，项目整体搬走后仍然有效。
///
/// `platform` 决定 `path.relative` / `path.isAbsolute` / `path.sep` 走哪一套：
/// Windows 与 posix 的结果在盘符、大小写、UNC 上都不一样。
pub fn to_rule_path(workspace: &str, absolute_path: &str, platform: Platform) -> String {
    let relative = js_path::relative(platform, workspace, absolute_path);
    if relative.is_empty()
        || relative.starts_with("..")
        || js_path::is_absolute(platform, &relative)
    {
        return absolute_path
            .split(platform.sep())
            .collect::<Vec<_>>()
            .join("/");
    }
    relative.split(platform.sep()).collect::<Vec<_>>().join("/")
}

/// `/^[A-Za-z0-9._-]+$/`
const SAFE_TOKEN_JS: &str = r"^[A-Za-z0-9._-]+$";
/// `/^[A-Za-z0-9:._-]+$/`
const SAFE_SCRIPT_JS: &str = r"^[A-Za-z0-9:._-]+$";

static SAFE_TOKEN: LazyLock<Regex> = LazyLock::new(|| js_test(SAFE_TOKEN_JS, false));
static SAFE_SCRIPT: LazyLock<Regex> = LazyLock::new(|| js_test(SAFE_SCRIPT_JS, false));

/// 命令前缀建议：含 shell 元字符或无法安全归一的命令不给前缀，只允许精确匹配。
pub fn command_prefix(command: &str) -> Option<String> {
    let trimmed = trim_js(command);
    if trimmed.is_empty() || has_shell_meta(trimmed) {
        return None;
    }
    let tokens = split_whitespace(trimmed);
    if tokens.len() < 2 {
        return None;
    }
    let exe = tokens[0];
    let sub = tokens[1];
    let third = tokens.get(2).copied();
    if !SAFE_TOKEN.is_match(exe) || !SAFE_TOKEN.is_match(sub) {
        return None;
    }
    // 包管理器：pnpm run <script> 收窄到脚本级；exec 一律不生成前缀
    if ["npm", "pnpm", "yarn", "bun"].contains(&exe) {
        if sub == "exec" || sub == "dlx" {
            return None;
        }
        if sub == "run"
            && let Some(script) = third
            && SAFE_SCRIPT.is_match(script)
        {
            return Some(format!("{exe} run {script}"));
        }
        return Some(format!("{exe} {sub}"));
    }
    Some(format!("{exe} {sub}"))
}

/// 命中返回对应规则；文件类工具要求「所有目标都被 path 规则覆盖且版本一致」。
/// 高危命令由调用方先排除，规则层不做风险判断。
pub fn match_approval_rule<'a>(
    rules: &'a [ApprovalRule],
    input: &ApprovalRuleMatchInput,
) -> Option<&'a ApprovalRule> {
    let for_tool: Vec<&'a ApprovalRule> = rules
        .iter()
        .filter(|rule| rule.tool == input.tool)
        .collect();
    if for_tool.is_empty() {
        return None;
    }

    // `input.targets?.length` 是真值判断：空数组等于「没带 targets」，继续往下走。
    if let Some(targets) = input.targets.as_ref().filter(|targets| !targets.is_empty()) {
        let path_rules: Vec<&'a ApprovalRule> = for_tool
            .iter()
            .copied()
            .filter(|rule| rule.r#match.kind == "path")
            .collect();
        let covered = targets.iter().all(|target| {
            path_rules.iter().any(|rule| {
                rule.r#match.value == target.path
                    && match &rule.r#match.file_sha {
                        // `fileSha === undefined`：不校验版本
                        None => true,
                        Some(sha) => sha.as_str() == Some(target.version.as_str()),
                    }
            })
        });
        // 命中的规则不一定是覆盖它的那条：Node 返回的是 pathRules[0]
        if covered {
            return path_rules.first().copied();
        }
        // 文件工具不允许 tool 级「全部放行」规则兜底
        return None;
    }

    if let Some(command) = &input.command {
        let normalized = normalize_command(command);
        let exact = for_tool.iter().copied().find(|rule| {
            rule.r#match.kind == "command-exact"
                && normalize_command(&rule.r#match.value) == normalized
        });
        if exact.is_some() {
            return exact;
        }
        return for_tool.iter().copied().find(|rule| {
            rule.r#match.kind == "command-prefix"
                && command_matches_prefix(command, &rule.r#match.value)
        });
    }

    for_tool
        .iter()
        .copied()
        .find(|rule| rule.r#match.kind == "tool")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(id: &str, tool: &str, kind: &str, value: &str) -> ApprovalRule {
        ApprovalRule {
            id: id.to_owned(),
            tool: tool.to_owned(),
            r#match: ApprovalRuleMatch {
                kind: kind.to_owned(),
                value: value.to_owned(),
                file_sha: None,
            },
            created_at: String::new(),
        }
    }

    #[test]
    fn prefix_suggestions_follow_the_node_examples() {
        assert_eq!(command_prefix("git status").as_deref(), Some("git status"));
        assert_eq!(
            command_prefix("pnpm run test:unit").as_deref(),
            Some("pnpm run test:unit")
        );
        assert_eq!(command_prefix("pnpm exec vitest run"), None);
        assert_eq!(command_prefix("npm test").as_deref(), Some("npm test"));
        assert_eq!(command_prefix("echo hi > out.txt"), None);
        assert_eq!(command_prefix("rm -rf .").as_deref(), Some("rm -rf"));
        assert_eq!(command_prefix("cls"), None);
    }

    #[test]
    fn covered_path_rules_return_the_first_path_rule() {
        let rules = vec![
            rule("p1", "write_file", "path", "src/a.ts"),
            rule("p2", "write_file", "path", "src/b.ts"),
        ];
        let input = ApprovalRuleMatchInput {
            tool: "write_file".to_owned(),
            command: None,
            targets: Some(vec![ApprovalTarget {
                path: "src/b.ts".to_owned(),
                version: "v1".to_owned(),
            }]),
        };
        // 覆盖它的是 p2，但 Node 返回 pathRules[0] = p1
        assert_eq!(
            match_approval_rule(&rules, &input).map(|r| r.id.as_str()),
            Some("p1")
        );
    }

    #[test]
    fn empty_targets_fall_through_to_the_tool_branch() {
        let rules = vec![rule("t1", "browser_click", "tool", "browser_click")];
        let input = ApprovalRuleMatchInput {
            tool: "browser_click".to_owned(),
            command: None,
            targets: Some(Vec::new()),
        };
        assert_eq!(
            match_approval_rule(&rules, &input).map(|r| r.id.as_str()),
            Some("t1")
        );
    }

    #[test]
    fn null_file_sha_never_matches_a_version() {
        let mut stale = rule("p1", "write_file", "path", "src/a.ts");
        stale.r#match.file_sha = Some(Value::Null);
        let input = ApprovalRuleMatchInput {
            tool: "write_file".to_owned(),
            command: None,
            targets: Some(vec![ApprovalTarget {
                path: "src/a.ts".to_owned(),
                version: "v1".to_owned(),
            }]),
        };
        assert!(match_approval_rule(&[stale], &input).is_none());
    }

    #[test]
    fn rule_paths_are_posix_relative() {
        assert_eq!(
            to_rule_path("D:\\proj", "D:\\proj\\src\\a.ts", Platform::Win32),
            "src/a.ts"
        );
        assert_eq!(
            to_rule_path("/proj", "/proj/src/a.ts", Platform::Posix),
            "src/a.ts"
        );
    }
}
