//! `learner.ts` 的计划生成部分（↔ `src/agent/learning/learner.ts`）。
//!
//! 真实的模型调用（`streamChatCompletion`、双预算重试）留在上层；这里只做两侧的
//! 纯函数：
//!
//! - 拼系统提示词（回合发现 / 空闲整理两套）与用户消息（现有知识 + 信号 + 对话）；
//! - 清洗模型产出：剥思考块与围栏 → `JSON.parse` → 逐条白名单校验 → 截断到 6 条。
//!
//! `normalizeTrigger` / `cleanLearningOps` 是「模型计划」进入存储层之前的最后一道
//! 形状检查；[`PlannedOp`] 保留每个字段的来源形状，键序与 Node 的 `LearningOp`
//! 字面量一致，可以直接 `JSON.stringify` 比字节。

use meow_session::json::{JsObject, JsString, JsValue};
use meow_store::js::trim_js;
use regex::Regex;
use std::sync::OnceLock;

use crate::guard::{clip_text, is_valid_learning_name, is_valid_trigger_regex, redact_secrets};
use crate::json::{js_to_number, js_to_string, number_text, stringify_pretty};
use crate::types::{
    LearningScope, MAX_GUIDELINE_CHARS, MAX_OPS_PER_BATCH, MAX_SKILL_CONTENT_CHARS, MAX_TRAIT_CHARS,
};

/// 学习模式：回合复盘 / 会话整理。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LearningMode {
    Turn,
    Idle,
}

/// 单次输入预算（字符近似 token 的 4 倍）。
pub const MAX_TRANSCRIPT_TOKENS: usize = 6_000;
/// 低预算先试；思考型模型会把正文烧空，用大预算再来一次。
pub const LEARNING_MAX_TOKENS: f64 = 2_500.0;
pub const RETRY_MAX_TOKENS: f64 = 8_000.0;

pub const SHARED_RULES: &str = r#"Hard rules:
1. Only these ops: "profile" | "guideline" | "skill" | "proposal". Never emit code, tool
   definitions, hooks, or configuration files.
2. NEVER mention or modify: update_plan, ask_user, spawn_agent, approvalMode, approval_required,
   harness.json, workflow.json, settings.json, providers.json, mcp.json, MEOWCODE_* env vars,
   verification gates, receipts, or anything that skips/bypasses verification.
   Violating this rejects the whole item.
3. CHECK THE EXISTING LISTS FIRST. If an item already covers this signal, UPDATE IT IN PLACE
   using its exact name/id. Never create a near-duplicate under a variant name.
4. A concrete reusable procedure (commands, flags, script order) MUST be a "skill".
   A "guideline" is only for repo-wide conventions or tool restrictions, and MUST carry a
   trigger. Never emit both a skill and a guideline for the same task.
5. Skills are at capacity when the count reaches the cap. To add one at capacity you MUST set
   "replaces" to an existing skill name that is still tentative and has not helped yet.
6. Copy commands EXACTLY as they succeeded, every flag included. Never write placeholders like
   "[ran command]". If you cannot reproduce the exact command, emit nothing for it.
7. No secrets, no file contents, nothing AGENTS.md or git history already records.
8. Return [] when nothing generalizes. Do not invent items to justify the call."#;

pub const OP_SCHEMA: &str = r#"Output schema — a JSON array of objects:
[
  {"op":"profile","scope":"user"|"project","dimension":"communication"|"rigor"|"autonomy"|"coding_style"|"toolchain"|"domain","statement":"one sentence, self-contained","userStated":true|false},
  {"op":"guideline","scope":"...","id":"optional existing id","text":"the rule, <=300 chars","trigger":{"command"|"error"|"keyword"|"regex"|"filePattern":"one or more"}},
  {"op":"skill","scope":"...","name":"kebab-case","description":"when to use it, in the user's own words","content":"SKILL.md body with ## When / ## Commands","replaces":"optional existing skill name"},
  {"op":"proposal","scope":"...","name":"kebab-case","content":"a workflow change the user might want"}
]"#;

const TURN_SYSTEM_PROMPT: &str = r#"You are MeowCode's turn learning pass. One conversation turn just finished.
Decide what deserves to persist across sessions. Reply with ONLY a JSON array — no prose, no fences.

Output schema — a JSON array of objects:
[
  {"op":"profile","scope":"user"|"project","dimension":"communication"|"rigor"|"autonomy"|"coding_style"|"toolchain"|"domain","statement":"one sentence, self-contained","userStated":true|false},
  {"op":"guideline","scope":"...","id":"optional existing id","text":"the rule, <=300 chars","trigger":{"command"|"error"|"keyword"|"regex"|"filePattern":"one or more"}},
  {"op":"skill","scope":"...","name":"kebab-case","description":"when to use it, in the user's own words","content":"SKILL.md body with ## When / ## Commands","replaces":"optional existing skill name"},
  {"op":"proposal","scope":"...","name":"kebab-case","content":"a workflow change the user might want"}
]

Hard rules:
1. Only these ops: "profile" | "guideline" | "skill" | "proposal". Never emit code, tool
   definitions, hooks, or configuration files.
2. NEVER mention or modify: update_plan, ask_user, spawn_agent, approvalMode, approval_required,
   harness.json, workflow.json, settings.json, providers.json, mcp.json, MEOWCODE_* env vars,
   verification gates, receipts, or anything that skips/bypasses verification.
   Violating this rejects the whole item.
3. CHECK THE EXISTING LISTS FIRST. If an item already covers this signal, UPDATE IT IN PLACE
   using its exact name/id. Never create a near-duplicate under a variant name.
4. A concrete reusable procedure (commands, flags, script order) MUST be a "skill".
   A "guideline" is only for repo-wide conventions or tool restrictions, and MUST carry a
   trigger. Never emit both a skill and a guideline for the same task.
5. Skills are at capacity when the count reaches the cap. To add one at capacity you MUST set
   "replaces" to an existing skill name that is still tentative and has not helped yet.
6. Copy commands EXACTLY as they succeeded, every flag included. Never write placeholders like
   "[ran command]". If you cannot reproduce the exact command, emit nothing for it.
7. No secrets, no file contents, nothing AGENTS.md or git history already records.
8. Return [] when nothing generalizes. Do not invent items to justify the call.

What each kind is for:
- profile: stable facts about THIS USER — communication style, how much rigor they want, how much
  autonomy they grant, coding style, toolchain preferences, domain vocabulary.
- guideline: a rule that applies to THIS REPOSITORY regardless of the task. Must be triggerable.
- skill: a procedure you would repeat for the same kind of request. This is where exact commands
  and recovery steps go.
- proposal: at most one, and only when the turn revealed a workflow worth changing."#;

const IDLE_SYSTEM_PROMPT: &str = r#"You are MeowCode's session consolidation pass. A whole finished session is below.
Your job is NOT to discover new things — the per-turn pass already did that. Your job is to
merge, prune, and promote.

Output schema — a JSON array of objects:
[
  {"op":"profile","scope":"user"|"project","dimension":"communication"|"rigor"|"autonomy"|"coding_style"|"toolchain"|"domain","statement":"one sentence, self-contained","userStated":true|false},
  {"op":"guideline","scope":"...","id":"optional existing id","text":"the rule, <=300 chars","trigger":{"command"|"error"|"keyword"|"regex"|"filePattern":"one or more"}},
  {"op":"skill","scope":"...","name":"kebab-case","description":"when to use it, in the user's own words","content":"SKILL.md body with ## When / ## Commands","replaces":"optional existing skill name"},
  {"op":"proposal","scope":"...","name":"kebab-case","content":"a workflow change the user might want"}
]

Hard rules:
1. Only these ops: "profile" | "guideline" | "skill" | "proposal". Never emit code, tool
   definitions, hooks, or configuration files.
2. NEVER mention or modify: update_plan, ask_user, spawn_agent, approvalMode, approval_required,
   harness.json, workflow.json, settings.json, providers.json, mcp.json, MEOWCODE_* env vars,
   verification gates, receipts, or anything that skips/bypasses verification.
   Violating this rejects the whole item.
3. CHECK THE EXISTING LISTS FIRST. If an item already covers this signal, UPDATE IT IN PLACE
   using its exact name/id. Never create a near-duplicate under a variant name.
4. A concrete reusable procedure (commands, flags, script order) MUST be a "skill".
   A "guideline" is only for repo-wide conventions or tool restrictions, and MUST carry a
   trigger. Never emit both a skill and a guideline for the same task.
5. Skills are at capacity when the count reaches the cap. To add one at capacity you MUST set
   "replaces" to an existing skill name that is still tentative and has not helped yet.
6. Copy commands EXACTLY as they succeeded, every flag included. Never write placeholders like
   "[ran command]". If you cannot reproduce the exact command, emit nothing for it.
7. No secrets, no file contents, nothing AGENTS.md or git history already records.
8. Return [] when nothing generalizes. Do not invent items to justify the call.

Consolidation duties:
- Merge near-duplicate guidelines into one canonical item, keeping the sharper wording.
- Distill at most 2 skills, and only from procedures that actually succeeded more than once.
- Mark a trait or guideline that this session contradicted as retired by re-emitting it with
  the same id/statement and noting the contradiction in the reason. Do not invent replacements.
- Emit at most 1 proposal.
- Do not repeat what the per-turn pass already stored."#;

pub fn system_prompt_for(mode: LearningMode) -> &'static str {
    match mode {
        LearningMode::Idle => IDLE_SYSTEM_PROMPT,
        LearningMode::Turn => TURN_SYSTEM_PROMPT,
    }
}

// ---------------------------------------------------------------------------
// 用户消息
// ---------------------------------------------------------------------------

/// 喂给模型的现有知识摘要。
#[derive(Clone, Debug, Default)]
pub struct ExistingSkill {
    pub name: String,
    pub description: String,
    pub status: String,
}

pub struct ExistingKnowledge<'a> {
    pub profile: &'a JsValue,
    pub guidelines: &'a JsValue,
    pub skills: &'a [ExistingSkill],
    pub max_skills: f64,
}

pub struct LearningPromptInput<'a> {
    pub transcript: &'a str,
    pub signals: &'a [crate::signals::LearningSignal],
    pub existing: ExistingKnowledge<'a>,
    pub today: &'a str,
}

fn describe_trigger(trigger: &JsValue) -> String {
    let Some(object) = trigger.as_object() else {
        return String::new();
    };
    object
        .iter()
        .filter_map(|(key, value)| match value {
            JsValue::String(text) if !text.is_empty() => {
                Some(format!("{key}={}", text.to_string_lossy()))
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// 拼学习 / 整理请求的用户消息。分节顺序与 `learner.ts` 一致。
pub fn build_learning_user_prompt(input: &LearningPromptInput<'_>) -> String {
    let mut sections = vec![format!("Today's date: {}", input.today)];

    let empty_traits: Vec<JsValue> = Vec::new();
    let traits = input
        .existing
        .profile
        .get("traits")
        .and_then(JsValue::as_array)
        .unwrap_or(&empty_traits);
    let traits: Vec<&JsValue> = traits.iter().filter(|trait_| !is_retired(trait_)).collect();
    sections.push(if traits.is_empty() {
        "Existing profile traits: none yet.".to_owned()
    } else {
        let lines = traits
            .iter()
            .map(|trait_| {
                let dimension =
                    js_to_string(trait_.get("dimension").unwrap_or(&JsValue::Undefined));
                let statement =
                    js_to_string(trait_.get("statement").unwrap_or(&JsValue::Undefined));
                let status = js_to_string(trait_.get("status").unwrap_or(&JsValue::Undefined));
                let confidence = trait_.get("confidence").map_or(f64::NAN, js_to_number);
                format!(
                    "- [{dimension}] {statement} ({status}, {})",
                    to_fixed(confidence, 2)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!("Existing profile traits (update these instead of duplicating):\n{lines}")
    });

    let empty_items: Vec<JsValue> = Vec::new();
    let items = input
        .existing
        .guidelines
        .get("items")
        .and_then(JsValue::as_array)
        .unwrap_or(&empty_items);
    let items: Vec<&JsValue> = items.iter().filter(|item| !is_retired(item)).collect();
    sections.push(if items.is_empty() {
        "Existing guidelines: none yet.".to_owned()
    } else {
        let lines = items
            .iter()
            .map(|item| {
                let id = js_to_string(item.get("id").unwrap_or(&JsValue::Undefined));
                let text = js_to_string(item.get("text").unwrap_or(&JsValue::Undefined));
                format!(
                    "- {id} — {text} [{}]",
                    describe_trigger(item.get("trigger").unwrap_or(&JsValue::Undefined))
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!("Existing guidelines (reuse the id to update):\n{lines}")
    });

    let max_skills = number_text(input.existing.max_skills);
    sections.push(if input.existing.skills.is_empty() {
        format!("Existing learned skills: none yet (0/{max_skills}).")
    } else {
        let lines = input
            .existing
            .skills
            .iter()
            .map(|skill| {
                format!(
                    "- {} ({}) — {}",
                    skill.name, skill.status, skill.description
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "Existing learned skills ({}/{}):\n{}",
            input.existing.skills.len(),
            max_skills,
            lines
        )
    });

    if !input.signals.is_empty() {
        let signals = JsValue::Array(
            input
                .signals
                .iter()
                .map(crate::signals::LearningSignal::to_json)
                .collect(),
        );
        sections.push(format!(
            "Turn signals:\n{}",
            stringify_pretty(&signals).unwrap_or_else(|| "[]".to_owned())
        ));
    }
    sections.push(format!("Conversation:\n\n{}", input.transcript));
    sections.join("\n\n")
}

fn is_retired(item: &JsValue) -> bool {
    matches!(item.get("status"), Some(JsValue::String(text)) if text.to_string_lossy() == "retired")
}

// ---------------------------------------------------------------------------
// 整理计划
// ---------------------------------------------------------------------------

/// 一次会话级整理的「计划」：模型要看的系统提示 + 用户消息。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConsolidationPlan {
    pub mode: LearningMode,
    pub system: &'static str,
    pub user: String,
}

/// 生成空闲整理的计划；真实模型调用由上层拿着这两段消息去做。
pub fn build_consolidation_plan(
    existing: ExistingKnowledge<'_>,
    transcript: &str,
    today: &str,
) -> ConsolidationPlan {
    let input = LearningPromptInput {
        transcript,
        signals: &[],
        existing,
        today,
    };
    ConsolidationPlan {
        mode: LearningMode::Idle,
        system: system_prompt_for(LearningMode::Idle),
        user: build_learning_user_prompt(&input),
    }
}

/// 整理是否该跑：开关 → 单飞 → 有增量 → 当日配额。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConsolidateDecision {
    Disabled,
    Busy,
    EmptyTranscript,
    DailyBudgetReached,
    Proceed,
}

pub fn consolidate_gate(
    enabled: bool,
    busy: bool,
    transcript: &str,
    budget_available: bool,
) -> ConsolidateDecision {
    if !enabled {
        return ConsolidateDecision::Disabled;
    }
    if busy {
        return ConsolidateDecision::Busy;
    }
    if trim_js(transcript).is_empty() {
        return ConsolidateDecision::EmptyTranscript;
    }
    if !budget_available {
        return ConsolidateDecision::DailyBudgetReached;
    }
    ConsolidateDecision::Proceed
}

// ---------------------------------------------------------------------------
// 产出清洗
// ---------------------------------------------------------------------------

/// 清洗后的学习产出。字段顺序与 Node 字面量一致。
#[derive(Clone, Debug, PartialEq)]
pub enum PlannedOp {
    Profile {
        scope: LearningScope,
        dimension: String,
        statement: JsString,
        user_stated: bool,
        reason: Option<JsString>,
    },
    Guideline {
        scope: LearningScope,
        id: Option<JsString>,
        text: JsString,
        trigger: JsObject,
        reason: Option<JsString>,
    },
    Skill {
        scope: LearningScope,
        name: JsString,
        description: JsString,
        content: JsString,
        replaces: Option<JsString>,
        reason: Option<JsString>,
    },
    Proposal {
        scope: LearningScope,
        name: JsString,
        content: JsString,
        reason: Option<JsString>,
    },
}

impl PlannedOp {
    pub fn to_json(&self) -> JsValue {
        let mut object = JsObject::new();
        match self {
            PlannedOp::Profile {
                scope,
                dimension,
                statement,
                user_stated,
                reason,
            } => {
                object.set("op", JsValue::from("profile"));
                object.set("scope", JsValue::from(scope.as_str()));
                object.set("dimension", JsValue::from(dimension.as_str()));
                object.set("statement", JsValue::String(statement.clone()));
                if *user_stated {
                    object.set("userStated", JsValue::Bool(true));
                }
                if let Some(reason) = reason {
                    object.set("reason", JsValue::String(reason.clone()));
                }
            }
            PlannedOp::Guideline {
                scope,
                id,
                text,
                trigger,
                reason,
            } => {
                object.set("op", JsValue::from("guideline"));
                object.set("scope", JsValue::from(scope.as_str()));
                if let Some(id) = id {
                    object.set("id", JsValue::String(id.clone()));
                }
                object.set("text", JsValue::String(text.clone()));
                object.set("trigger", JsValue::Object(trigger.clone()));
                if let Some(reason) = reason {
                    object.set("reason", JsValue::String(reason.clone()));
                }
            }
            PlannedOp::Skill {
                scope,
                name,
                description,
                content,
                replaces,
                reason,
            } => {
                object.set("op", JsValue::from("skill"));
                object.set("scope", JsValue::from(scope.as_str()));
                object.set("name", JsValue::String(name.clone()));
                object.set("description", JsValue::String(description.clone()));
                object.set("content", JsValue::String(content.clone()));
                if let Some(replaces) = replaces {
                    object.set("replaces", JsValue::String(replaces.clone()));
                }
                if let Some(reason) = reason {
                    object.set("reason", JsValue::String(reason.clone()));
                }
            }
            PlannedOp::Proposal {
                scope,
                name,
                content,
                reason,
            } => {
                object.set("op", JsValue::from("proposal"));
                object.set("scope", JsValue::from(scope.as_str()));
                object.set("name", JsValue::String(name.clone()));
                object.set("content", JsValue::String(content.clone()));
                if let Some(reason) = reason {
                    object.set("reason", JsValue::String(reason.clone()));
                }
            }
        }
        JsValue::Object(object)
    }

    /// 转成存储层消费的形状（丢掉 reason / userStated 之外的展示字段）。
    pub fn to_store_op(&self) -> crate::store::LearningOp {
        match self {
            PlannedOp::Profile {
                scope,
                dimension,
                statement,
                user_stated,
                ..
            } => crate::store::LearningOp::Profile {
                scope: *scope,
                dimension: dimension.clone(),
                statement: statement.to_string_lossy(),
                user_stated: *user_stated,
            },
            PlannedOp::Guideline {
                scope,
                id,
                text,
                trigger,
                ..
            } => crate::store::LearningOp::Guideline {
                scope: *scope,
                id: id.as_ref().map(JsString::to_string_lossy),
                text: text.to_string_lossy(),
                trigger: Some(JsValue::Object(trigger.clone())),
            },
            PlannedOp::Skill {
                scope,
                name,
                description,
                content,
                replaces,
                reason,
            } => crate::store::LearningOp::Skill {
                scope: *scope,
                name: name.to_string_lossy(),
                description: description.to_string_lossy(),
                content: content.to_string_lossy(),
                replaces: replaces.as_ref().map(JsString::to_string_lossy),
                reason: reason.as_ref().map(JsString::to_string_lossy),
            },
            PlannedOp::Proposal {
                scope,
                name,
                content,
                reason,
            } => crate::store::LearningOp::Proposal {
                scope: *scope,
                name: name.to_string_lossy(),
                content: content.to_string_lossy(),
                reason: reason.as_ref().map(JsString::to_string_lossy),
            },
        }
    }
}

fn as_string(value: Option<&JsValue>, max: usize) -> JsString {
    match value {
        Some(JsValue::String(text)) => clip_text(&text.to_string_lossy(), max),
        _ => JsString::default(),
    }
}

fn redact(text: JsString) -> JsString {
    JsString::from(redact_secrets(&text.to_string_lossy()).text)
}

/// 触发条件至少要有一个人可判定的字段；正则必须能编译。
pub fn normalize_trigger(value: &JsValue) -> Option<JsObject> {
    let record = value.as_object()?;
    let mut trigger = JsObject::new();
    for key in ["command", "error", "keyword", "filePattern"] {
        let text = as_string(record.get(key), 120);
        if !text.is_empty() {
            trigger.set(key, JsValue::String(text));
        }
    }
    let regex = as_string(record.get("regex"), 120);
    if let Some(regex) = regex.to_utf8() {
        if is_valid_trigger_regex(&regex) {
            trigger.set("regex", JsValue::String(regex.as_str().into()));
        }
    }
    if trigger.is_empty() {
        None
    } else {
        Some(trigger)
    }
}

fn as_scope(value: Option<&JsValue>) -> Option<LearningScope> {
    match value {
        Some(JsValue::String(text)) => LearningScope::parse(&text.to_string_lossy()),
        _ => None,
    }
}

/// 清洗单条产出；非法条目返回 `None`（学习是后台增强，一条坏数据不拖垮其余）。
pub fn normalize_op(value: &JsValue) -> Option<PlannedOp> {
    let record = value.as_object()?;
    let scope = as_scope(record.get("scope"))?;
    let reason = as_string(record.get("reason"), 200);
    let reason = if reason.is_empty() {
        None
    } else {
        Some(reason)
    };
    let op = match record.get("op") {
        Some(JsValue::String(text)) => text.to_string_lossy(),
        _ => return None,
    };

    match op.as_str() {
        "profile" => {
            let dimension = record.get("dimension").and_then(JsValue::as_string)?;
            let dimension = dimension.to_string_lossy();
            if !crate::types::TRAIT_DIMENSIONS.contains(&dimension.as_str()) {
                return None;
            }
            let statement = as_string(record.get("statement"), MAX_TRAIT_CHARS);
            if statement.is_empty() {
                return None;
            }
            Some(PlannedOp::Profile {
                scope,
                dimension,
                statement: redact(statement),
                user_stated: matches!(record.get("userStated"), Some(JsValue::Bool(true))),
                reason,
            })
        }
        "guideline" => {
            let text = as_string(record.get("text"), MAX_GUIDELINE_CHARS);
            if text.is_empty() {
                return None;
            }
            let trigger = normalize_trigger(record.get("trigger").unwrap_or(&JsValue::Undefined))?;
            let id = as_string(record.get("id"), 32);
            Some(PlannedOp::Guideline {
                scope,
                id: if id.is_empty() { None } else { Some(id) },
                text: redact(text),
                trigger,
                reason,
            })
        }
        "skill" => {
            let name = as_string(record.get("name"), 64);
            if !is_valid_learning_name(&name.to_string_lossy()) {
                return None;
            }
            let description = as_string(record.get("description"), 200);
            if description.is_empty() {
                return None;
            }
            let content = as_string(record.get("content"), MAX_SKILL_CONTENT_CHARS);
            if content.is_empty() {
                return None;
            }
            let replaces = as_string(record.get("replaces"), 64);
            let replaces = if is_valid_learning_name(&replaces.to_string_lossy()) {
                Some(replaces)
            } else {
                None
            };
            Some(PlannedOp::Skill {
                scope,
                name,
                description: redact(description),
                content: redact(content),
                replaces,
                reason,
            })
        }
        "proposal" => {
            let name = as_string(record.get("name"), 64);
            if !is_valid_learning_name(&name.to_string_lossy()) {
                return None;
            }
            let content = as_string(record.get("content"), 4_000);
            if content.is_empty() {
                return None;
            }
            Some(PlannedOp::Proposal {
                scope,
                name,
                content: redact(content),
                reason,
            })
        }
        _ => None,
    }
}

/// 清洗模型产出：剥思考块与围栏 → `JSON.parse` → 逐条白名单校验。
pub fn clean_learning_ops(raw: &str) -> Vec<PlannedOp> {
    let mut text = raw.replace("\r\n", "\n");
    text = trim_js(&text).to_owned();
    if text.is_empty() {
        return Vec::new();
    }
    text = think_block().replace_all(&text, "").into_owned();
    text = trim_js(&text).to_owned();
    if let Some(captures) = fenced_json().captures(&text) {
        if let Some(inner) = captures.get(1) {
            text = trim_js(inner.as_str()).to_owned();
        }
    }
    let Ok(parsed) = JsValue::parse(&text) else {
        return Vec::new();
    };
    let list: Vec<JsValue> = match &parsed {
        JsValue::Array(items) => items.clone(),
        JsValue::Object(object) => object
            .get("ops")
            .and_then(JsValue::as_array)
            .map(<[JsValue]>::to_vec)
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let mut ops = Vec::new();
    for item in &list {
        if let Some(op) = normalize_op(item) {
            ops.push(op);
            if ops.len() >= MAX_OPS_PER_BATCH {
                break;
            }
        }
    }
    ops
}

fn think_block() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"(?is)<think(?:ing)?>.*?</think(?:ing)?>").expect("思考块正则必须能编译")
    })
}

fn fenced_json() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new(r"(?is)\A```[ \t]*(?:json)?[ \t]*\n?(.*?)\n?```\z").expect("围栏正则必须能编译")
    })
}

/// `Number.prototype.toFixed`（学习层只需要 2 位，但按 JS 的十进制舍入实现）。
pub fn to_fixed(value: f64, digits: usize) -> String {
    if value.is_nan() {
        return "NaN".to_owned();
    }
    if value.is_infinite() {
        return if value > 0.0 {
            "Infinity".to_owned()
        } else {
            "-Infinity".to_owned()
        };
    }
    if value.abs() >= 1e21 {
        return number_text(value);
    }

    let negative = value < 0.0;
    let magnitude = value.abs();
    let printed = format!("{:.*}", digits + 40, magnitude);
    let (integer_part, fraction_part) = printed.split_once('.').unwrap_or((&printed, ""));
    let fraction: Vec<u8> = fraction_part.as_bytes().to_vec();
    let mut kept: Vec<u8> = fraction.iter().take(digits).copied().collect();
    while kept.len() < digits {
        kept.push(b'0');
    }
    let rest = &fraction[digits.min(fraction.len())..];
    let round_up = match rest.first() {
        Some(digit) => {
            if *digit > b'5' {
                true
            } else if *digit < b'5' {
                false
            } else {
                let exact_half = rest[1..].iter().all(|byte| *byte == b'0');
                !(negative && exact_half)
            }
        }
        None => false,
    };

    let mut all: Vec<u8> = integer_part.as_bytes().to_vec();
    all.extend_from_slice(&kept);
    if round_up {
        let mut index = all.len();
        loop {
            if index == 0 {
                all.insert(0, b'1');
                break;
            }
            index -= 1;
            if all[index] == b'9' {
                all[index] = b'0';
            } else {
                all[index] += 1;
                break;
            }
        }
    }
    let split = all.len() - digits;
    let integer_text = String::from_utf8_lossy(&all[..split]);
    let fraction_text = String::from_utf8_lossy(&all[split..]);
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    out.push_str(&integer_text);
    if digits > 0 {
        out.push('.');
        out.push_str(&fraction_text);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_matches_js_half_up() {
        assert_eq!(to_fixed(0.95, 2), "0.95");
        assert_eq!(to_fixed(0.8, 2), "0.80");
        assert_eq!(to_fixed(1.005, 2), "1.00");
        assert_eq!(to_fixed(9.995, 2), "9.99");
    }

    #[test]
    fn gate_order_matches_node() {
        assert_eq!(
            consolidate_gate(false, true, "", false),
            ConsolidateDecision::Disabled
        );
        assert_eq!(
            consolidate_gate(true, true, "", false),
            ConsolidateDecision::Busy
        );
        assert_eq!(
            consolidate_gate(true, false, "  ", true),
            ConsolidateDecision::EmptyTranscript
        );
        assert_eq!(
            consolidate_gate(true, false, "USER: hi", false),
            ConsolidateDecision::DailyBudgetReached
        );
        assert_eq!(
            consolidate_gate(true, false, "USER: hi", true),
            ConsolidateDecision::Proceed
        );
    }
}
