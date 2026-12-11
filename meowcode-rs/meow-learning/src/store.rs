//! 学习产物的存储层（↔ `src/agent/learning/store.ts`）。
//!
//! 函数与 Node 导出一一对应；返回形状、键序与数字写法都按 `JSON.stringify` 的口径。
//! 索引 / 账本都是派生缓存，单文件才是真相源；任何一次读失败都退化成默认值——
//! 与 Node 一样，学习层出问题绝不阻断对话。
//!
//! 随机量只有两处：审计条目的 id（`randomUUID().slice(0, 8)`）与所有 `new Date()`
//! （`toISOString` / `today()`）。两者都通过 [`Clock`] / [`IdSource`] 注入，生产用系统实现、
//! 契约用脚本化回放。

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use icu_collator::options::CollatorOptions;
use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering};
use icu_collator::{Collator, CollatorPreferences};
use icu_locale_core::locale;
use meow_session::env::{Clock, IdSource};
use meow_session::json::{JsObject, JsString, JsValue};
use meow_store::js::{is_js_space, trim_js};
use meow_store::skills::parse_markdown_frontmatter;

use crate::guard::{
    check_learning_content, clip_text, is_valid_learning_name, looks_like_lossy_update,
    normalize_key,
};
use crate::json::{number_from_text, number_text, stringify_pretty};
use crate::types::{
    LearningActor, LearningKind, LearningScope, MAX_GUIDELINE_CHARS, MAX_OUTCOME_RECORDS,
    MAX_TRAIT_CHARS, PROMOTE_HELPED, RETIRE_HURT, adaptation_id, is_retired_status,
};

const PROFILE_FILE: &str = "profile.json";
const GUIDELINES_FILE: &str = "guidelines.json";
const LEDGER_FILE: &str = "ledger.json";
const JOURNAL_FILE: &str = "journal.jsonl";
const OUTCOMES_FILE: &str = "outcomes.jsonl";
const STATE_FILE: &str = "state.json";
const SKILLS_DIR: &str = "skills";
const PROPOSALS_DIR: &str = "proposals";
const HISTORY_DIR: &str = "history";

// ---------------------------------------------------------------------------
// 路径
// ---------------------------------------------------------------------------

/// 学习根目录。scope 决定跨项目还是本工作区。
pub fn learning_root_for(scope: LearningScope, workspace: &Path, home_dir: &Path) -> PathBuf {
    match scope {
        LearningScope::User => home_dir.join(".meowcode").join("learning"),
        LearningScope::Project => workspace.join(".meowcode").join("learning"),
    }
}

/// 同时拿到两层根目录。
#[derive(Clone, Debug)]
pub struct LearningRoots {
    pub user: PathBuf,
    pub project: PathBuf,
}

impl LearningRoots {
    pub fn for_scope(&self, scope: LearningScope) -> &Path {
        match scope {
            LearningScope::User => &self.user,
            LearningScope::Project => &self.project,
        }
    }
}

pub fn learning_roots(workspace: &Path, home_dir: &Path) -> LearningRoots {
    LearningRoots {
        user: learning_root_for(LearningScope::User, workspace, home_dir),
        project: learning_root_for(LearningScope::Project, workspace, home_dir),
    }
}

fn skill_path(root: &Path, name: &str) -> PathBuf {
    root.join(SKILLS_DIR).join(name).join("SKILL.md")
}

fn proposal_path(root: &Path, name: &str) -> PathBuf {
    root.join(PROPOSALS_DIR).join(format!("{name}.md"))
}

fn today(clock: &mut dyn Clock) -> String {
    let iso = clock.now_iso();
    iso.chars().take(10).collect()
}

// ---------------------------------------------------------------------------
// 小工具：JS 语义
// ---------------------------------------------------------------------------

/// Node 的 `fs.readFile(path, "utf8")`：非法字节变成 U+FFFD；读失败返回 `None`。
fn read_text_lossy(path: &Path) -> Option<String> {
    fs::read(path)
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// `readJsonFile` + `store.ts` 外层的 `.catch(() => undefined)`：读不到或解析不了都当没有。
fn read_json_value(path: &Path) -> Option<JsValue> {
    let text = read_text_lossy(path)?;
    JsValue::parse(&text).ok()
}

fn write_json_pretty(path: &Path, value: &JsValue) -> io::Result<()> {
    let text = stringify_pretty(value)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "顶层 undefined 不能写盘"))?;
    meow_fs::write_text_atomic(path, &text)
}

fn empty_object() -> JsObject {
    JsObject::new()
}

fn string_value(text: impl Into<JsString>) -> JsValue {
    JsValue::String(text.into())
}

fn number_value(value: f64) -> JsValue {
    JsValue::Number(value)
}

fn nullish_string(value: Option<&JsValue>) -> JsValue {
    match value {
        None | Some(JsValue::Undefined) | Some(JsValue::Null) => string_value(""),
        Some(other) => other.clone(),
    }
}

fn nullish_number(value: Option<&JsValue>, fallback: f64) -> JsValue {
    match value {
        None | Some(JsValue::Undefined) | Some(JsValue::Null) => number_value(fallback),
        Some(other) => other.clone(),
    }
}

/// JS 的 `+`：只建模数字 / null / 布尔 / 数字字符串；字符串拼接在账本里不会出现。
fn js_number_plus(value: Option<&JsValue>, rhs: f64) -> f64 {
    match value {
        Some(JsValue::Number(number)) => *number + rhs,
        Some(JsValue::Bool(flag)) => f64::from(u8::from(*flag)) + rhs,
        Some(JsValue::Null) => rhs,
        Some(JsValue::String(text)) => number_from_text(&text.to_string_lossy()) + rhs,
        _ => f64::NAN,
    }
}

/// 关系比较（`>=`）里的 ToNumber：`undefined` → NaN，`null` → 0。
fn js_number_coerce(value: Option<&JsValue>) -> f64 {
    match value {
        Some(JsValue::Number(number)) => *number,
        Some(JsValue::Bool(flag)) => f64::from(u8::from(*flag)),
        Some(JsValue::Null) => 0.0,
        Some(JsValue::String(text)) => number_from_text(&text.to_string_lossy()),
        _ => f64::NAN,
    }
}

/// 严格相等 `value === 0`。
fn js_strict_zero(value: Option<&JsValue>) -> bool {
    matches!(value, Some(JsValue::Number(number)) if *number == 0.0)
}

/// `Math.min(cap, value)`：NaN 会传染（Rust 的 `f64::min` 不会）。
fn js_min(cap: f64, value: f64) -> f64 {
    if value.is_nan() {
        f64::NAN
    } else {
        value.min(cap)
    }
}

/// `str.replace(/\s+/g, " ").trim()`。
fn single_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_space = false;
    for character in text.chars() {
        if is_js_space(character) {
            if !in_space {
                out.push(' ');
                in_space = true;
            }
        } else {
            out.push(character);
            in_space = false;
        }
    }
    trim_js(&out).to_owned()
}

/// `name.localeCompare(other, "en")` 的默认选项。
///
/// `Collator` 不是 `Sync`，不能放静态；技能数有上限（默认 20），每次列表重新构造足够便宜。
fn en_collator() -> icu_collator::CollatorBorrowed<'static> {
    let mut preferences = CollatorPreferences::from(&locale!("en"));
    preferences.case_first = Some(CollationCaseFirst::False);
    preferences.numeric_ordering = Some(CollationNumericOrdering::False);
    Collator::try_new(preferences, CollatorOptions::default())
        .expect("baked en collator 一定能构造")
}

// ---------------------------------------------------------------------------
// profile.json
// ---------------------------------------------------------------------------

fn empty_profile() -> JsValue {
    let mut object = empty_object();
    object.set("version", number_value(1.0));
    object.set("traits", JsValue::Array(Vec::new()));
    object.set("updatedAt", string_value(""));
    JsValue::Object(object)
}

pub fn read_profile(root: &Path) -> JsValue {
    let parsed = read_json_value(&root.join(PROFILE_FILE));
    let Some(parsed) = parsed else {
        return empty_profile();
    };
    let traits = match parsed.get("traits") {
        Some(value @ JsValue::Array(_)) => value.clone(),
        _ => return empty_profile(),
    };
    let mut object = empty_object();
    object.set("version", number_value(1.0));
    object.set("traits", traits);
    object.set("updatedAt", nullish_string(parsed.get("updatedAt")));
    JsValue::Object(object)
}

pub fn write_profile(root: &Path, profile: &JsObject, clock: &mut dyn Clock) -> io::Result<()> {
    let mut object = profile.clone();
    object.set("version", number_value(1.0));
    object.set("updatedAt", string_value(clock.now_iso()));
    write_json_pretty(&root.join(PROFILE_FILE), &JsValue::Object(object))
}

/// 一条待合并的用户特征。
#[derive(Clone, Debug)]
pub struct TraitInput {
    pub dimension: String,
    pub statement: String,
    pub user_stated: bool,
    pub evidence: Option<String>,
}

/// `{ added, updated }`：两侧都是被接受 / 更新的**陈述**，不是 id。
#[derive(Clone, Debug, Default)]
pub struct MergeResult {
    pub added: Vec<JsString>,
    pub updated: Vec<JsString>,
}

impl MergeResult {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.updated.is_empty()
    }

    pub fn to_json(&self) -> JsValue {
        let mut object = empty_object();
        object.set(
            "added",
            JsValue::Array(self.added.iter().cloned().map(JsValue::String).collect()),
        );
        object.set(
            "updated",
            JsValue::Array(self.updated.iter().cloned().map(JsValue::String).collect()),
        );
        JsValue::Object(object)
    }
}

pub fn merge_traits(
    root: &Path,
    incoming: &[TraitInput],
    clock: &mut dyn Clock,
) -> io::Result<MergeResult> {
    let profile = read_profile(root);
    let mut traits: Vec<JsValue> = profile
        .get("traits")
        .and_then(JsValue::as_array)
        .map(<[JsValue]>::to_vec)
        .unwrap_or_default();
    let mut added = Vec::new();
    let mut updated = Vec::new();

    for item in incoming {
        let statement = clip_text(&item.statement, MAX_TRAIT_CHARS);
        if statement.is_empty() {
            continue;
        }
        let key = normalize_key(&statement.to_string_lossy());
        let found = traits.iter().position(|trait_value| {
            let Some(object) = trait_value.as_object() else {
                return false;
            };
            let dimension_matches = matches!(
                object.get("dimension"),
                Some(JsValue::String(text)) if text.to_string_lossy() == item.dimension
            );
            dimension_matches
                && object
                    .get("statement")
                    .and_then(JsValue::as_string)
                    .is_some_and(|text| normalize_key(&text.to_string_lossy()) == key)
        });

        if let Some(index) = found {
            let mut object = traits[index].as_object().cloned().unwrap_or_default();
            let mut confidence = js_min(0.95, js_number_plus(object.get("confidence"), 0.1));
            object.set("confidence", number_value(confidence));
            object.set("lastConfirmed", string_value(today(clock)));
            if item.user_stated {
                object.set("userStated", JsValue::Bool(true));
                confidence = 0.95;
                object.set("confidence", number_value(confidence));
            }
            if let Some(evidence) = item.evidence.as_deref().filter(|text| !text.is_empty()) {
                let mut list = object
                    .get("evidence")
                    .and_then(JsValue::as_array)
                    .map(<[JsValue]>::to_vec)
                    .unwrap_or_default();
                let present = list.iter().any(
                    |value| matches!(value, JsValue::String(text) if text.to_string_lossy() == evidence),
                );
                if !present {
                    list.push(string_value(evidence));
                    if list.len() > 6 {
                        list.remove(0);
                    }
                }
                object.set("evidence", JsValue::Array(list));
            }
            let tentative = matches!(
                object.get("status"),
                Some(JsValue::String(text)) if text.to_string_lossy() == "tentative"
            );
            if tentative && confidence >= 0.7 {
                object.set("status", string_value("active"));
            }
            traits[index] = JsValue::Object(object);
            updated.push(statement);
            continue;
        }

        let mut object = empty_object();
        object.set("dimension", string_value(item.dimension.clone()));
        object.set("statement", JsValue::String(statement.clone()));
        object.set(
            "confidence",
            number_value(if item.user_stated { 0.95 } else { 0.4 }),
        );
        object.set(
            "evidence",
            JsValue::Array(
                item.evidence
                    .as_deref()
                    .filter(|text| !text.is_empty())
                    .map(|text| vec![string_value(text)])
                    .unwrap_or_default(),
            ),
        );
        object.set("lastConfirmed", string_value(today(clock)));
        object.set(
            "status",
            string_value(if item.user_stated {
                "active"
            } else {
                "tentative"
            }),
        );
        if item.user_stated {
            object.set("userStated", JsValue::Bool(true));
        }
        traits.push(JsValue::Object(object));
        added.push(statement);
    }

    if !added.is_empty() || !updated.is_empty() {
        let mut object = profile.as_object().cloned().unwrap_or_default();
        object.set("traits", JsValue::Array(traits));
        write_profile(root, &object, clock)?;
    }
    Ok(MergeResult { added, updated })
}

// ---------------------------------------------------------------------------
// guidelines.json
// ---------------------------------------------------------------------------

fn empty_guidelines() -> JsValue {
    let mut object = empty_object();
    object.set("version", number_value(1.0));
    object.set("items", JsValue::Array(Vec::new()));
    object.set("updatedAt", string_value(""));
    JsValue::Object(object)
}

pub fn read_guidelines(root: &Path) -> JsValue {
    let parsed = read_json_value(&root.join(GUIDELINES_FILE));
    let Some(parsed) = parsed else {
        return empty_guidelines();
    };
    let items = match parsed.get("items") {
        Some(value @ JsValue::Array(_)) => value.clone(),
        _ => return empty_guidelines(),
    };
    let mut object = empty_object();
    object.set("version", number_value(1.0));
    object.set("items", items);
    object.set("updatedAt", nullish_string(parsed.get("updatedAt")));
    JsValue::Object(object)
}

pub fn write_guidelines(root: &Path, file: &JsObject, clock: &mut dyn Clock) -> io::Result<()> {
    let mut object = file.clone();
    object.set("version", number_value(1.0));
    object.set("updatedAt", string_value(clock.now_iso()));
    write_json_pretty(&root.join(GUIDELINES_FILE), &JsValue::Object(object))
}

/// 内容哈希做 id：同一条经验重写后 id 不变，账本才能续上。
pub fn guideline_id(text: &str) -> String {
    crate::guard::hash_id(&normalize_key(text))
}

/// `guidelineId` 的 UTF-16 版本：文本可能带着截断劈开的孤立代理。
pub fn guideline_id_js(text: &JsString) -> String {
    crate::guard::hash_id_units(&crate::guard::normalize_key_units(text))
}

/// 一条待合并的项目经验。
#[derive(Clone, Debug)]
pub struct GuidelineInput {
    pub id: Option<String>,
    pub text: String,
    pub trigger: Option<JsValue>,
}

pub fn merge_guidelines(
    root: &Path,
    incoming: &[GuidelineInput],
    clock: &mut dyn Clock,
) -> io::Result<MergeResult> {
    let file = read_guidelines(root);
    let mut items: Vec<JsValue> = file
        .get("items")
        .and_then(JsValue::as_array)
        .map(<[JsValue]>::to_vec)
        .unwrap_or_default();
    let mut added = Vec::new();
    let mut updated = Vec::new();

    for item in incoming {
        let text = clip_text(&item.text, MAX_GUIDELINE_CHARS);
        if text.is_empty() {
            continue;
        }
        let key = normalize_key(&text.to_string_lossy());
        let explicit = item.id.as_deref().filter(|id| !id.is_empty());
        let found = items.iter().position(|entry| {
            let Some(object) = entry.as_object() else {
                return false;
            };
            let id_matches = explicit.is_some_and(|id| {
                matches!(object.get("id"), Some(JsValue::String(text)) if text.to_string_lossy() == id)
            });
            id_matches
                || object
                    .get("text")
                    .and_then(JsValue::as_string)
                    .is_some_and(|text| normalize_key(&text.to_string_lossy()) == key)
        });

        if let Some(index) = found {
            let mut object = items[index].as_object().cloned().unwrap_or_default();
            object.set("text", JsValue::String(text.clone()));
            object.set(
                "trigger",
                item.trigger.clone().unwrap_or(JsValue::Undefined),
            );
            object.set(
                "confidence",
                number_value(js_min(0.95, js_number_plus(object.get("confidence"), 0.1))),
            );
            if matches!(object.get("status"), Some(JsValue::String(status)) if status.to_string_lossy() == "retired")
            {
                object.set("status", string_value("tentative"));
            }
            items[index] = JsValue::Object(object);
            updated.push(text);
            continue;
        }

        let mut object = empty_object();
        object.set(
            "id",
            match explicit {
                Some(id) => string_value(id.to_owned()),
                None => string_value(guideline_id_js(&text)),
            },
        );
        object.set("text", JsValue::String(text.clone()));
        object.set(
            "trigger",
            item.trigger.clone().unwrap_or(JsValue::Undefined),
        );
        object.set("status", string_value("tentative"));
        object.set("confidence", number_value(0.4));
        object.set("created", string_value(today(clock)));
        items.push(JsValue::Object(object));
        added.push(text);
    }

    if !added.is_empty() || !updated.is_empty() {
        let mut object = file.as_object().cloned().unwrap_or_default();
        object.set("items", JsValue::Array(items));
        write_guidelines(root, &object, clock)?;
    }
    Ok(MergeResult { added, updated })
}

// ---------------------------------------------------------------------------
// 技能
// ---------------------------------------------------------------------------

/// 一个学习技能（↔ `LearnedSkill`）。
#[derive(Clone, Debug)]
pub struct LearnedSkill {
    pub name: JsString,
    pub description: JsString,
    pub status: JsString,
    pub created: JsString,
    pub revision: f64,
    pub evidence: f64,
    /// 正文（不含 frontmatter）。
    pub body: JsString,
    pub path: String,
}

impl LearnedSkill {
    pub fn to_json(&self) -> JsValue {
        let mut object = empty_object();
        object.set("name", JsValue::String(self.name.clone()));
        object.set("description", JsValue::String(self.description.clone()));
        object.set("status", JsValue::String(self.status.clone()));
        object.set("created", JsValue::String(self.created.clone()));
        object.set("revision", number_value(self.revision));
        object.set("evidence", number_value(self.evidence));
        object.set("body", JsValue::String(self.body.clone()));
        object.set("path", string_value(self.path.clone()));
        JsValue::Object(object)
    }

    pub fn is_retired(&self) -> bool {
        self.status.to_string_lossy() == "retired"
    }
}

/// `Number(meta.revision ?? "1") || 1`。
fn meta_number(value: Option<&String>) -> f64 {
    let raw = value.map(String::as_str).unwrap_or("1");
    let number = number_from_text(raw);
    if number == 0.0 || number.is_nan() {
        1.0
    } else {
        number
    }
}

fn learned_skill_from(
    dir_name: &str,
    meta: &HashMap<String, String>,
    body: String,
    path: String,
) -> LearnedSkill {
    let name = match meta.get("name") {
        Some(name) if !name.is_empty() => name.clone(),
        _ => dir_name.to_owned(),
    };
    let description = meta.get("description").cloned().unwrap_or_default();
    let status = match meta.get("status") {
        Some(status) if !status.is_empty() => status.clone(),
        _ => "tentative".to_owned(),
    };
    let created = meta.get("created").cloned().unwrap_or_default();
    LearnedSkill {
        name: JsString::from(name),
        description: JsString::from(description),
        status: JsString::from(status),
        created: JsString::from(created),
        revision: meta_number(meta.get("revision")),
        evidence: meta_number(meta.get("evidence")),
        body: JsString::from(body),
        path,
    }
}

/// 列出学习根下的全部技能；坏文件跳过（学习层不该因一条烂数据整体失效）。
pub fn list_learned_skills(root: &Path) -> Vec<LearnedSkill> {
    let directory = root.join(SKILLS_DIR);
    let Ok(entries) = fs::read_dir(&directory) else {
        return Vec::new();
    };
    let mut skills = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        if !is_valid_learning_name(&dir_name) {
            continue;
        }
        let file = directory.join(&dir_name).join("SKILL.md");
        let Some(raw) = read_text_lossy(&file) else {
            continue;
        };
        let parsed = parse_markdown_frontmatter(&raw);
        if parsed
            .meta
            .get("description")
            .is_none_or(|description| description.is_empty())
        {
            continue; // 无描述的技能没有索引价值
        }
        skills.push(learned_skill_from(
            &dir_name,
            &parsed.meta,
            parsed.body,
            file.to_string_lossy().into_owned(),
        ));
    }
    let collator = en_collator();
    skills.sort_by(|left, right| {
        collator.compare(&left.name.to_string_lossy(), &right.name.to_string_lossy())
    });
    skills
}

pub fn read_learned_skill(root: &Path, name: &str) -> Option<LearnedSkill> {
    if !is_valid_learning_name(name) {
        return None;
    }
    let file = skill_path(root, name);
    let raw = read_text_lossy(&file)?;
    let parsed = parse_markdown_frontmatter(&raw);
    Some(learned_skill_from(
        name,
        &parsed.meta,
        parsed.body,
        file.to_string_lossy().into_owned(),
    ))
}

/// 覆盖前把原文存进 history/，回滚就靠它。
fn snapshot(
    root: &Path,
    kind: LearningKind,
    name: &str,
    revision: f64,
    text: &str,
) -> io::Result<String> {
    let dir = root.join(HISTORY_DIR).join(kind.as_str()).join(name);
    fs::create_dir_all(&dir)?;
    let id = number_text(revision);
    meow_fs::write_text_atomic(&dir.join(format!("{id}.md")), text)?;
    Ok(id)
}

struct RenderSkill<'a> {
    name: &'a JsString,
    description: &'a JsString,
    status: &'a JsString,
    created: &'a JsString,
    revision: f64,
    evidence: f64,
    body: &'a str,
}

fn render_skill_file(input: &RenderSkill<'_>) -> String {
    let description = single_line(&input.description.to_string_lossy());
    let body = input.body.trim_end_matches(is_js_space);
    let lines = [
        "---".to_owned(),
        format!("name: {}", input.name.to_string_lossy()),
        format!("description: {description}"),
        "origin: learned".to_owned(),
        format!("status: {}", input.status.to_string_lossy()),
        format!("created: {}", input.created.to_string_lossy()),
        format!("revision: {}", number_text(input.revision)),
        format!("evidence: {}", number_text(input.evidence)),
        "---".to_owned(),
        String::new(),
        body.to_owned(),
    ];
    format!("{}\n", lines.join("\n"))
}

/// `writeLearnedSkill` 的入参。
#[derive(Clone, Debug)]
pub struct SkillWriteInput<'a> {
    pub name: &'a str,
    pub description: &'a str,
    pub content: &'a str,
    pub scope: LearningScope,
    pub actor: LearningActor,
}

/// `writeLearnedSkill` 的结果。字段顺序与 Node 的对象字面量一致。
#[derive(Clone, Debug)]
pub enum WriteSkillResult {
    Written {
        snapshot_id: Option<String>,
        revision: f64,
    },
    Rejected {
        reason: String,
    },
}

impl WriteSkillResult {
    pub fn to_json(&self) -> JsValue {
        let mut object = empty_object();
        match self {
            WriteSkillResult::Written {
                snapshot_id,
                revision,
            } => {
                object.set("written", JsValue::Bool(true));
                object.set("revision", number_value(*revision));
                if let Some(id) = snapshot_id {
                    object.set("snapshotId", string_value(id.clone()));
                }
            }
            WriteSkillResult::Rejected { reason } => {
                object.set("written", JsValue::Bool(false));
                object.set("reason", string_value(reason.clone()));
            }
        }
        JsValue::Object(object)
    }
}

/// 写入 / 更新一个学习技能。
pub fn write_learned_skill(
    root: &Path,
    input: &SkillWriteInput<'_>,
    clock: &mut dyn Clock,
    ids: &mut dyn IdSource,
) -> io::Result<WriteSkillResult> {
    if !is_valid_learning_name(input.name) {
        return Ok(WriteSkillResult::Rejected {
            reason: "invalid name".to_owned(),
        });
    }
    let description = clip_text(input.description, MAX_TRAIT_CHARS);
    if description.is_empty() {
        return Ok(WriteSkillResult::Rejected {
            reason: "missing description".to_owned(),
        });
    }
    if let Some(reason) = check_learning_content(input.content, LearningKind::Skill) {
        return Ok(WriteSkillResult::Rejected { reason });
    }

    let file = skill_path(root, input.name);
    let existing = read_learned_skill(root, input.name);
    if let Some(skill) = &existing {
        if skill.is_retired() {
            // 退役是评估器的判决：学习器不能自己翻案，只能由用户在设置页重新激活
            return Ok(WriteSkillResult::Rejected {
                reason: "skill is retired; ask the user to reactivate it".to_owned(),
            });
        }
    }
    if let Some(skill) = &existing {
        if looks_like_lossy_update(&skill.body.to_string_lossy(), input.content) {
            let mut entry = empty_object();
            entry.set("action", string_value("reject"));
            entry.set("scope", string_value(input.scope.as_str()));
            entry.set("kind", string_value("skill"));
            entry.set("name", string_value(input.name));
            entry.set("revision", number_value(skill.revision));
            entry.set("actor", string_value(input.actor.as_str()));
            entry.set(
                "reason",
                string_value("lossy update: shorter content dropped command flags"),
            );
            let _ = append_journal(root, &entry, clock, ids);
            return Ok(WriteSkillResult::Rejected {
                reason: "lossy update dropped command flags".to_owned(),
            });
        }
    }

    let revision = existing.as_ref().map_or(0.0, |skill| skill.revision) + 1.0;
    let mut snapshot_id = None;
    if let Some(skill) = &existing {
        if let Some(raw) = read_text_lossy(&file) {
            snapshot_id = Some(snapshot(
                root,
                LearningKind::Skill,
                input.name,
                skill.revision,
                &raw,
            )?);
        }
    }
    let status = existing
        .as_ref()
        .map(|skill| skill.status.clone())
        .unwrap_or_else(|| JsString::from("tentative"));
    let created = match existing.as_ref() {
        Some(skill) if !skill.created.is_empty() => skill.created.clone(),
        _ => JsString::from(today(clock)),
    };
    let evidence = existing.as_ref().map_or(0.0, |skill| skill.evidence) + 1.0;
    let text = render_skill_file(&RenderSkill {
        name: &JsString::from(input.name),
        description: &description,
        status: &status,
        created: &created,
        revision,
        evidence,
        body: input.content,
    });
    meow_fs::write_text_atomic(&file, &text)?;
    Ok(WriteSkillResult::Written {
        snapshot_id,
        revision,
    })
}

/// 退役：改 frontmatter 状态，文件保留（支持人工审查与重新激活）。
pub fn set_skill_status(root: &Path, name: &str, status: &str) -> io::Result<bool> {
    let Some(skill) = read_learned_skill(root, name) else {
        return Ok(false);
    };
    let text = render_skill_file(&RenderSkill {
        name: &skill.name,
        description: &skill.description,
        status: &JsString::from(status),
        created: &skill.created,
        revision: skill.revision,
        evidence: skill.evidence,
        body: &skill.body.to_string_lossy(),
    });
    meow_fs::write_text_atomic(&skill_path(root, name), &text)?;
    Ok(true)
}

/// 回滚到上一版：从 history/ 取 revision-1 的原文写回。
pub fn rollback_skill(root: &Path, name: &str) -> io::Result<bool> {
    let Some(skill) = read_learned_skill(root, name) else {
        return Ok(false);
    };
    if skill.revision <= 1.0 {
        return Ok(false);
    }
    let previous = root
        .join(HISTORY_DIR)
        .join("skill")
        .join(name)
        .join(format!("{}.md", number_text(skill.revision - 1.0)));
    let Some(raw) = read_text_lossy(&previous) else {
        return Ok(false);
    };
    meow_fs::write_text_atomic(&skill_path(root, name), &raw)?;
    Ok(true)
}

/// 删除技能（用户显式操作）。
pub fn delete_learned_skill(root: &Path, name: &str) -> bool {
    if !is_valid_learning_name(name) {
        return false;
    }
    let dir = root.join(SKILLS_DIR).join(name);
    let _ = fs::remove_dir_all(&dir);
    true
}

/// 清空一个学习根下的全部产物。
///
/// 刻意逐个列举而不是 `rm -rf root`：只删我们自己写的东西，未来往这个目录里放别的文件时
/// 不会被误伤。
pub fn clear_learning_root(root: &Path) {
    const ENTRIES: [&str; 9] = [
        PROFILE_FILE,
        GUIDELINES_FILE,
        LEDGER_FILE,
        JOURNAL_FILE,
        OUTCOMES_FILE,
        STATE_FILE,
        SKILLS_DIR,
        PROPOSALS_DIR,
        HISTORY_DIR,
    ];
    for entry in ENTRIES {
        let target = root.join(entry);
        if target.is_dir() {
            let _ = fs::remove_dir_all(&target);
        } else {
            let _ = fs::remove_file(&target);
        }
    }
}

// ---------------------------------------------------------------------------
// proposals
// ---------------------------------------------------------------------------

pub fn write_proposal(root: &Path, name: &str, content: &str) -> io::Result<bool> {
    if !is_valid_learning_name(name) {
        return Ok(false);
    }
    let text = clip_text(content, 4_000);
    if text.is_empty() {
        return Ok(false);
    }
    let file = proposal_path(root, name);
    meow_fs::write_text_atomic(&file, &format!("{}\n", text.to_string_lossy()))?;
    Ok(true)
}

// ---------------------------------------------------------------------------
// ledger.json
// ---------------------------------------------------------------------------

fn empty_daily_calls() -> JsValue {
    let mut object = empty_object();
    object.set("date", string_value(""));
    object.set("count", number_value(0.0));
    JsValue::Object(object)
}

fn empty_ledger() -> JsValue {
    let mut object = empty_object();
    object.set("version", number_value(1.0));
    object.set("updatedAt", string_value(""));
    object.set("perAdaptation", JsValue::Object(empty_object()));
    object.set("dailyCalls", empty_daily_calls());
    JsValue::Object(object)
}

fn empty_entry() -> JsObject {
    let mut object = empty_object();
    object.set("helped", number_value(0.0));
    object.set("hurt", number_value(0.0));
    object.set("applied", number_value(0.0));
    object.set("status", string_value("tentative"));
    object.set("revision", number_value(1.0));
    object.set("lastOutcomeAt", string_value(""));
    object
}

pub fn read_ledger(root: &Path) -> JsValue {
    let parsed = read_json_value(&root.join(LEDGER_FILE));
    let Some(parsed) = parsed else {
        return empty_ledger();
    };
    let per_adaptation = match parsed.get("perAdaptation") {
        Some(value @ (JsValue::Object(_) | JsValue::Array(_) | JsValue::Null)) => value.clone(),
        _ => return empty_ledger(),
    };
    let per_adaptation = if matches!(per_adaptation, JsValue::Null) {
        JsValue::Object(empty_object())
    } else {
        per_adaptation
    };
    let mut object = empty_object();
    object.set("version", number_value(1.0));
    object.set("updatedAt", nullish_string(parsed.get("updatedAt")));
    object.set("perAdaptation", per_adaptation);
    object.set(
        "dailyCalls",
        match parsed.get("dailyCalls") {
            None | Some(JsValue::Undefined) | Some(JsValue::Null) => empty_daily_calls(),
            Some(other) => other.clone(),
        },
    );
    JsValue::Object(object)
}

pub fn write_ledger(root: &Path, ledger: &JsObject, clock: &mut dyn Clock) -> io::Result<()> {
    let mut object = ledger.clone();
    object.set("version", number_value(1.0));
    object.set("updatedAt", string_value(clock.now_iso()));
    write_json_pretty(&root.join(LEDGER_FILE), &JsValue::Object(object))
}

/// 归因一次召回效果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    Helped,
    Hurt,
}

/// `{ promoted, retired }`：让调用方写 journal 与刷新技能状态。
#[derive(Clone, Debug, Default)]
pub struct EffectOutcome {
    pub promoted: Vec<String>,
    pub retired: Vec<String>,
}

impl EffectOutcome {
    pub fn to_json(&self) -> JsValue {
        let mut object = empty_object();
        object.set(
            "promoted",
            JsValue::Array(self.promoted.iter().cloned().map(string_value).collect()),
        );
        object.set(
            "retired",
            JsValue::Array(self.retired.iter().cloned().map(string_value).collect()),
        );
        JsValue::Object(object)
    }
}

pub fn record_effect(
    root: &Path,
    ids: &[String],
    effect: Effect,
    clock: &mut dyn Clock,
) -> io::Result<EffectOutcome> {
    let mut promoted = Vec::new();
    let mut retired = Vec::new();
    if ids.is_empty() {
        return Ok(EffectOutcome { promoted, retired });
    }
    let ledger = read_ledger(root);
    let per_value = ledger
        .get("perAdaptation")
        .cloned()
        .unwrap_or_else(|| JsValue::Object(empty_object()));
    // `typeof [] === "object"`：Node 会接受数组形态的 perAdaptation，往上面挂的字符串键
    // 在 JSON.stringify 时会被数组忽略。这里保留原数组，别把它改成对象。
    let per_is_array = matches!(per_value, JsValue::Array(_));
    let mut per_adaptation = per_value.as_object().cloned().unwrap_or_default();
    let now = clock.now_iso();
    for id in ids {
        let mut entry = per_adaptation
            .get(id)
            .and_then(JsValue::as_object)
            .cloned()
            .unwrap_or_else(empty_entry);
        entry.set(
            "applied",
            number_value(js_number_plus(entry.get("applied"), 1.0)),
        );
        entry.set("lastOutcomeAt", string_value(now.clone()));
        let status_retired = matches!(
            entry.get("status"),
            Some(JsValue::String(status)) if status.to_string_lossy() == "retired"
        );
        if effect == Effect::Helped {
            let helped = js_number_plus(entry.get("helped"), 1.0);
            entry.set("helped", number_value(helped));
            if !status_retired && helped >= PROMOTE_HELPED && js_strict_zero(entry.get("hurt")) {
                entry.set("status", string_value("active"));
                promoted.push(id.clone());
            }
        } else {
            let hurt = js_number_plus(entry.get("hurt"), 1.0);
            entry.set("hurt", number_value(hurt));
            if !status_retired && hurt >= RETIRE_HURT {
                entry.set("status", string_value("retired"));
                retired.push(id.clone());
            }
        }
        per_adaptation.set(id, JsValue::Object(entry));
    }
    let mut object = ledger.as_object().cloned().unwrap_or_default();
    if !per_is_array {
        object.set("perAdaptation", JsValue::Object(per_adaptation));
    }
    write_ledger(root, &object, clock)?;
    for id in &promoted {
        sync_skill_status(root, id, "active");
    }
    for id in &retired {
        sync_skill_status(root, id, "retired");
    }
    Ok(EffectOutcome { promoted, retired })
}

/// 账本 id -> 技能文件状态投影；非技能 id 直接跳过。
fn sync_skill_status(root: &Path, id: &str, status: &str) {
    let parts: Vec<&str> = id.split(':').collect();
    if parts.len() < 3 || parts[1] != "skill" {
        return;
    }
    let name = parts[2..].join(":");
    let _ = set_skill_status(root, &name, status);
}

/// 记一次「被召回但未归因」的应用次数。
pub fn record_applied(root: &Path, ids: &[String], clock: &mut dyn Clock) -> io::Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let ledger = read_ledger(root);
    let per_value = ledger
        .get("perAdaptation")
        .cloned()
        .unwrap_or_else(|| JsValue::Object(empty_object()));
    let per_is_array = matches!(per_value, JsValue::Array(_));
    let mut per_adaptation = per_value.as_object().cloned().unwrap_or_default();
    for id in ids {
        let mut entry = per_adaptation
            .get(id)
            .and_then(JsValue::as_object)
            .cloned()
            .unwrap_or_else(empty_entry);
        entry.set(
            "applied",
            number_value(js_number_plus(entry.get("applied"), 1.0)),
        );
        per_adaptation.set(id, JsValue::Object(entry));
    }
    let mut object = ledger.as_object().cloned().unwrap_or_default();
    if !per_is_array {
        object.set("perAdaptation", JsValue::Object(per_adaptation));
    }
    write_ledger(root, &object, clock)
}

/// 每日调用配额：跨进程重启守住预算，超限返回 false。
pub fn consume_daily_budget(root: &Path, budget: f64, clock: &mut dyn Clock) -> io::Result<bool> {
    if !budget.is_finite() || budget <= 0.0 {
        return Ok(true); // 0/负数视为不限
    }
    let ledger = read_ledger(root);
    let day = today(clock);
    let daily = ledger
        .get("dailyCalls")
        .cloned()
        .unwrap_or(JsValue::Undefined);
    let date_matches =
        matches!(daily.get("date"), Some(JsValue::String(text)) if text.to_string_lossy() == day);
    let count = if date_matches {
        js_number_coerce(daily.get("count"))
    } else {
        0.0
    };
    let mut daily_object = if date_matches {
        daily.as_object().cloned().unwrap_or_default()
    } else {
        let mut object = empty_object();
        object.set("date", string_value(day.clone()));
        object.set("count", number_value(0.0));
        object
    };
    if count >= budget {
        return Ok(false);
    }
    daily_object.set("count", number_value(count + 1.0));
    let mut object = ledger.as_object().cloned().unwrap_or_default();
    object.set("dailyCalls", JsValue::Object(daily_object));
    write_ledger(root, &object, clock)?;
    Ok(true)
}

/// 读两层账本，汇总出「该被召回跳过」的技能名。
pub fn list_retired_skill_names(workspace: &Path, home_dir: &Path) -> Vec<String> {
    let roots = learning_roots(workspace, home_dir);
    let mut retired: Vec<String> = Vec::new();
    for scope in [LearningScope::User, LearningScope::Project] {
        let root = roots.for_scope(scope);
        for skill in list_learned_skills(root) {
            if skill.is_retired() {
                let name = skill.name.to_string_lossy();
                if !retired.iter().any(|existing| existing == &name) {
                    retired.push(name);
                }
            }
        }
        let ledger = read_ledger(root);
        let Some(per_adaptation) = ledger.get("perAdaptation").and_then(JsValue::as_object) else {
            continue;
        };
        for (id, entry) in per_adaptation.iter() {
            if !is_retired_status(entry.get("status")) {
                continue;
            }
            let parts: Vec<&str> = id.split(':').collect();
            if parts.len() >= 3 && parts[1] == "skill" && !parts[2].is_empty() {
                let name = parts[2..].join(":");
                if !retired.iter().any(|existing| existing == &name) {
                    retired.push(name);
                }
            }
        }
    }
    retired
}

// ---------------------------------------------------------------------------
// journal.jsonl
// ---------------------------------------------------------------------------

pub fn append_journal(
    root: &Path,
    entry: &JsObject,
    clock: &mut dyn Clock,
    ids: &mut dyn IdSource,
) -> io::Result<()> {
    let file = root.join(JOURNAL_FILE);
    let mut record = empty_object();
    let uuid = JsString::from(ids.next_uuid());
    record.set("id", JsValue::String(uuid.slice_to(8)));
    record.set("ts", string_value(clock.now_iso()));
    for (key, value) in entry.iter() {
        record.set(key, value.clone());
    }
    let line = format!(
        "{}\n",
        JsValue::Object(record.clone())
            .stringify()
            .unwrap_or_else(|| "null".to_owned())
    );
    fs::create_dir_all(root)?;
    let mut handle = OpenOptions::new().create(true).append(true).open(&file)?;
    handle.write_all(line.as_bytes())?;
    Ok(())
}

/// `arr.slice(-limit)`：正数取末尾 N 条，0 取全部，负数去掉开头 |limit| 条。
fn js_slice_from_end<T>(items: &[T], limit: i64) -> &[T] {
    let length = items.len() as i64;
    let start = if limit > 0 {
        (length - limit).max(0)
    } else {
        (-limit).min(length)
    };
    &items[start as usize..]
}

pub fn read_journal(root: &Path, limit: i64) -> Vec<JsValue> {
    let Some(text) = read_text_lossy(&root.join(JOURNAL_FILE)) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text
        .split('\n')
        .filter(|line| !trim_js(line).is_empty())
        .collect();
    let mut records: Vec<JsValue> = js_slice_from_end(&lines, limit)
        .iter()
        .filter_map(|line| JsValue::parse(line).ok())
        .collect();
    records.reverse();
    records
}

// ---------------------------------------------------------------------------
// outcomes.jsonl
// ---------------------------------------------------------------------------

pub fn append_outcome(root: &Path, record: &JsValue) -> io::Result<()> {
    let mut existing = read_outcomes(root, MAX_OUTCOME_RECORDS * 2);
    existing.push(record.clone());
    if existing.len() as i64 > MAX_OUTCOME_RECORDS {
        let drop = existing.len() - MAX_OUTCOME_RECORDS as usize;
        existing.drain(..drop);
    }
    let text = format!(
        "{}\n",
        existing
            .iter()
            .map(|item| item.stringify().unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n")
    );
    fs::create_dir_all(root)?;
    meow_fs::write_text_atomic(&root.join(OUTCOMES_FILE), &text)
}

pub fn read_outcomes(root: &Path, limit: i64) -> Vec<JsValue> {
    let Some(text) = read_text_lossy(&root.join(OUTCOMES_FILE)) else {
        return Vec::new();
    };
    let lines: Vec<&str> = text
        .split('\n')
        .filter(|line| !trim_js(line).is_empty())
        .collect();
    js_slice_from_end(&lines, limit)
        .iter()
        .filter_map(|line| JsValue::parse(line).ok())
        .collect()
}

// ---------------------------------------------------------------------------
// state.json
// ---------------------------------------------------------------------------

fn empty_state() -> JsValue {
    let mut object = empty_object();
    object.set("version", number_value(1.0));
    object.set("lastIdleAt", number_value(0.0));
    object.set("watermarks", JsValue::Object(empty_object()));
    JsValue::Object(object)
}

pub fn read_state(root: &Path) -> JsValue {
    let parsed = read_json_value(&root.join(STATE_FILE));
    let Some(parsed) = parsed else {
        return empty_state();
    };
    let watermarks = match parsed.get("watermarks") {
        Some(value @ (JsValue::Object(_) | JsValue::Array(_) | JsValue::Null)) => value.clone(),
        _ => return empty_state(),
    };
    let watermarks = if matches!(watermarks, JsValue::Null) {
        JsValue::Object(empty_object())
    } else {
        watermarks
    };
    let mut object = empty_object();
    object.set("version", number_value(1.0));
    object.set("lastIdleAt", nullish_number(parsed.get("lastIdleAt"), 0.0));
    object.set("watermarks", watermarks);
    JsValue::Object(object)
}

pub fn write_state(root: &Path, state: &JsObject) -> io::Result<()> {
    let mut object = state.clone();
    object.set("version", number_value(1.0));
    write_json_pretty(&root.join(STATE_FILE), &JsValue::Object(object))
}

// ---------------------------------------------------------------------------
// 批量应用
// ---------------------------------------------------------------------------

/// 学习器产出的一条操作（↔ `LearningOp`）。
#[derive(Clone, Debug)]
pub enum LearningOp {
    Profile {
        scope: LearningScope,
        dimension: String,
        statement: String,
        user_stated: bool,
    },
    Guideline {
        scope: LearningScope,
        id: Option<String>,
        text: String,
        trigger: Option<JsValue>,
    },
    Skill {
        scope: LearningScope,
        name: String,
        description: String,
        content: String,
        replaces: Option<String>,
        reason: Option<String>,
    },
    Proposal {
        scope: LearningScope,
        name: String,
        content: String,
        reason: Option<String>,
    },
    Unknown,
}

impl LearningOp {
    fn scope(&self) -> LearningScope {
        match self {
            LearningOp::Profile { scope, .. }
            | LearningOp::Guideline { scope, .. }
            | LearningOp::Skill { scope, .. }
            | LearningOp::Proposal { scope, .. } => *scope,
            LearningOp::Unknown => LearningScope::Project,
        }
    }

    fn kind_name(&self) -> &'static str {
        match self {
            LearningOp::Profile { .. } => "profile",
            LearningOp::Guideline { .. } => "guideline",
            LearningOp::Skill { .. } => "skill",
            LearningOp::Proposal { .. } => "proposal",
            LearningOp::Unknown => "unknown",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ApplyContext {
    pub workspace: PathBuf,
    pub home_dir: PathBuf,
    pub max_skills: f64,
    pub actor: LearningActor,
    /// 手写技能名集合：同名时学习产物必须让路。
    pub handwritten_skills: Vec<String>,
    /// 本轮回合摘要，写进 profile 的 evidence。
    pub evidence: Option<String>,
}

/// 一条被拒绝的学习产出。
#[derive(Clone, Debug)]
pub struct Rejection {
    pub id: JsString,
    pub reason: JsString,
}

#[derive(Clone, Debug, Default)]
pub struct ApplyResult {
    pub applied: Vec<JsString>,
    pub rejected: Vec<Rejection>,
}

impl ApplyResult {
    pub fn to_json(&self) -> JsValue {
        let mut object = empty_object();
        object.set(
            "applied",
            JsValue::Array(self.applied.iter().cloned().map(JsValue::String).collect()),
        );
        object.set(
            "rejected",
            JsValue::Array(
                self.rejected
                    .iter()
                    .map(|rejection| {
                        let mut entry = empty_object();
                        entry.set("id", JsValue::String(rejection.id.clone()));
                        entry.set("reason", JsValue::String(rejection.reason.clone()));
                        JsValue::Object(entry)
                    })
                    .collect(),
            ),
        );
        JsValue::Object(object)
    }
}

/// 逐条应用学习产出。单条失败只记 rejected，不中断其余。
pub fn apply_learning_ops(
    ops: &[LearningOp],
    context: &ApplyContext,
    clock: &mut dyn Clock,
    ids: &mut dyn IdSource,
) -> ApplyResult {
    let roots = learning_roots(&context.workspace, &context.home_dir);
    let mut result = ApplyResult::default();

    for op in ops {
        let scope = op.scope();
        let root = roots.for_scope(scope);
        match apply_one(op, root, context, clock, ids, scope) {
            Ok(Some(applied)) => result.applied.push(applied),
            Ok(None) => {}
            Err(failure) => result.rejected.push(Rejection {
                id: failure.id.unwrap_or_else(|| {
                    JsString::from(format!("{}:{}", scope.as_str(), op.kind_name()))
                }),
                reason: JsString::from(failure.reason),
            }),
        }
    }
    result
}

/// 单条操作的失败：`id` 有值表示 Node 在分支内直接 rejected（带技能 / 建议名）；
/// 为 `None` 表示异常冒到 `applyLearningOps` 的 catch（id 是 `scope:op`）。
struct ApplyFailure {
    id: Option<JsString>,
    reason: String,
}

impl ApplyFailure {
    fn named(
        scope: LearningScope,
        kind: LearningKind,
        name: &str,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            id: Some(JsString::from(adaptation_id(scope, kind, Some(name)))),
            reason: reason.into(),
        }
    }

    fn thrown(reason: impl Into<String>) -> Self {
        Self {
            id: None,
            reason: reason.into(),
        }
    }
}

fn apply_one(
    op: &LearningOp,
    root: &Path,
    context: &ApplyContext,
    clock: &mut dyn Clock,
    ids: &mut dyn IdSource,
    scope: LearningScope,
) -> Result<Option<JsString>, ApplyFailure> {
    match op {
        LearningOp::Profile {
            dimension,
            statement,
            user_stated,
            ..
        } => {
            let evidence = context.evidence.clone().filter(|text| !text.is_empty());
            let incoming = [TraitInput {
                dimension: dimension.clone(),
                statement: statement.clone(),
                user_stated: *user_stated,
                evidence,
            }];
            let merged = merge_traits(root, &incoming, clock)
                .map_err(|error| ApplyFailure::thrown(error.to_string()))?;
            if merged.is_empty() {
                return Ok(None);
            }
            let text = merged
                .added
                .first()
                .or_else(|| merged.updated.first())
                .expect("非空结果一定有陈述");
            let mut units: Vec<u16> = format!("{}:profile:", scope.as_str())
                .encode_utf16()
                .collect();
            units.extend_from_slice(text.units());
            Ok(Some(JsString::new(units)))
        }
        LearningOp::Guideline {
            id, text, trigger, ..
        } => {
            let incoming = [GuidelineInput {
                id: id.clone(),
                text: text.clone(),
                trigger: trigger.clone(),
            }];
            let merged = merge_guidelines(root, &incoming, clock)
                .map_err(|error| ApplyFailure::thrown(error.to_string()))?;
            if merged.is_empty() {
                return Ok(None);
            }
            let text = merged
                .added
                .first()
                .or_else(|| merged.updated.first())
                .expect("非空结果一定有陈述");
            Ok(Some(JsString::from(adaptation_id(
                scope,
                LearningKind::Guideline,
                Some(&guideline_id_js(text)),
            ))))
        }
        LearningOp::Skill {
            name,
            description,
            content,
            replaces,
            reason,
            ..
        } => {
            if context
                .handwritten_skills
                .iter()
                .any(|handwritten| handwritten == name)
            {
                return Err(ApplyFailure::named(
                    scope,
                    LearningKind::Skill,
                    name,
                    "name collides with a handwritten skill",
                ));
            }
            let skills = list_learned_skills(root);
            let is_new = !skills
                .iter()
                .any(|skill| skill.name.to_string_lossy() == *name);
            if is_new && skills.len() as f64 >= context.max_skills {
                let Some(target) = replaces.as_deref().filter(|target| !target.is_empty()) else {
                    return Err(ApplyFailure::named(
                        scope,
                        LearningKind::Skill,
                        name,
                        format!(
                            "at capacity ({}/{}); set \"replaces\" to retire an old skill",
                            skills.len(),
                            number_text(context.max_skills)
                        ),
                    ));
                };
                let Some(victim) = skills
                    .iter()
                    .find(|skill| skill.name.to_string_lossy() == target)
                else {
                    return Err(ApplyFailure::named(
                        scope,
                        LearningKind::Skill,
                        name,
                        format!("replaces target \"{target}\" not found"),
                    ));
                };
                let ledger = read_ledger(root);
                let stats = ledger
                    .get("perAdaptation")
                    .and_then(JsValue::as_object)
                    .and_then(|per| {
                        per.get(&adaptation_id(scope, LearningKind::Skill, Some(target)))
                    })
                    .cloned();
                let helped_zero = stats
                    .as_ref()
                    .is_none_or(|entry| js_strict_zero(entry.get("helped")));
                let expendable = victim.status.to_string_lossy() != "active" && helped_zero;
                if !expendable {
                    return Err(ApplyFailure::named(
                        scope,
                        LearningKind::Skill,
                        name,
                        format!(
                            "replaces target \"{target}\" has proven value; cannot retire it automatically"
                        ),
                    ));
                }
                set_skill_status(root, target, "retired")
                    .map_err(|error| ApplyFailure::thrown(error.to_string()))?;
                let mut entry = empty_object();
                entry.set("action", string_value("retire"));
                entry.set("scope", string_value(scope.as_str()));
                entry.set("kind", string_value("skill"));
                entry.set("name", string_value(target.to_owned()));
                entry.set("revision", number_value(victim.revision));
                entry.set("actor", string_value(context.actor.as_str()));
                entry.set(
                    "reason",
                    string_value(format!("replaced by {name} at capacity")),
                );
                append_journal(root, &entry, clock, ids)
                    .map_err(|error| ApplyFailure::thrown(error.to_string()))?;
            }
            let written = write_learned_skill(
                root,
                &SkillWriteInput {
                    name,
                    description,
                    content,
                    scope,
                    actor: context.actor,
                },
                clock,
                ids,
            )
            .map_err(|error| ApplyFailure::thrown(error.to_string()))?;
            let (revision, snapshot_id) = match written {
                WriteSkillResult::Written {
                    revision,
                    snapshot_id,
                } => (revision, snapshot_id),
                WriteSkillResult::Rejected { reason } => {
                    return Err(ApplyFailure::named(
                        scope,
                        LearningKind::Skill,
                        name,
                        reason,
                    ));
                }
            };
            let mut entry = empty_object();
            entry.set("action", string_value("apply"));
            entry.set("scope", string_value(scope.as_str()));
            entry.set("kind", string_value("skill"));
            entry.set("name", string_value(name.clone()));
            entry.set("revision", number_value(revision));
            if let Some(snapshot_id) = snapshot_id {
                entry.set("snapshotId", string_value(snapshot_id));
            }
            entry.set("actor", string_value(context.actor.as_str()));
            if let Some(reason) = reason.as_deref().filter(|text| !text.is_empty()) {
                entry.set("reason", string_value(reason.to_owned()));
            }
            append_journal(root, &entry, clock, ids)
                .map_err(|error| ApplyFailure::thrown(error.to_string()))?;
            Ok(Some(JsString::from(adaptation_id(
                scope,
                LearningKind::Skill,
                Some(name),
            ))))
        }
        LearningOp::Proposal {
            name,
            content,
            reason,
            ..
        } => {
            let written = write_proposal(root, name, content)
                .map_err(|error| ApplyFailure::thrown(error.to_string()))?;
            if !written {
                return Err(ApplyFailure::named(
                    scope,
                    LearningKind::Proposal,
                    name,
                    "invalid name or empty content",
                ));
            }
            let mut entry = empty_object();
            entry.set("action", string_value("apply"));
            entry.set("scope", string_value(scope.as_str()));
            entry.set("kind", string_value("proposal"));
            entry.set("name", string_value(name.clone()));
            entry.set("revision", number_value(1.0));
            entry.set("actor", string_value(context.actor.as_str()));
            if let Some(reason) = reason.as_deref().filter(|text| !text.is_empty()) {
                entry.set("reason", string_value(reason.to_owned()));
            }
            append_journal(root, &entry, clock, ids)
                .map_err(|error| ApplyFailure::thrown(error.to_string()))?;
            Ok(Some(JsString::from(adaptation_id(
                scope,
                LearningKind::Proposal,
                Some(name),
            ))))
        }
        LearningOp::Unknown => Ok(None),
    }
}
