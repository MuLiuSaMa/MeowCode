//! 注入 system 上下文的「可用技能」段（↔ `src/plugins/skills.ts` 的
//! `loadSkillIndexDetail` / `buildSkillIndexText`）。
//!
//! 发现与排序完全复用 [`meow_store::skills::discover_skills`]——它已经把
//! `discoverSkills` 的四个根、同名先到先得、`name.localeCompare(name, "en")` 的
//! ICU 三级排序逐条对齐过；这里只补 Node 里属于「索引文本」的那半段：
//!
//! - 普通技能只留一行 `- name: description (read <path> for details)`，全文由模型
//!   按需 `read_file`；
//! - `always: true` 的技能正文内联（超 4000 个 UTF-16 码元截断）；
//! - 总预算 3000 个 UTF-16 码元：超了先丢普通技能的索引行并计数，always 技能
//!   的索引行永远保留（正文不参与这份预算）；
//! - 没有技能时 `text` 为 `None`、`count` 为 0。
//!
//! 退役名单来自学习层账本（[`meow_learning::list_retired_skill_names`]），
//! 与 Node 的 `listRetiredSkillNames` 同源。

use std::collections::HashSet;
use std::path::Path;

use meow_store::js::utf16_len;
use meow_store::skills::{DiscoverOptions, SkillEntry, SkillRoot, SkillSource, discover_skills};

use crate::memory_section::truncate_utf16;

/// 索引段字符上限：学到的技能会让列表持续增长，没有上限的话迟早把 AGENTS.md
/// 与记忆挤出 16k 预算。超出按名字顺序截断并留标记。
pub const MAX_SKILL_INDEX_CHARS: usize = 3_000;

/// `always: true` 技能的正文上限。
const MAX_ALWAYS_BODY_CHARS: usize = 4_000;

const SKILL_INDEX_HEADER: &str =
    "Available skills (use read_file on the SKILL.md path for details):";

/// `loadSkillIndexDetail` 的返回值。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillIndex {
    /// 注入 system 的索引文本；没有技能时为 `None`。
    pub text: Option<String>,
    /// 发现的技能数量（含 always 内联的）。
    pub count: usize,
}

/// 一次发现 + 生成索引文本与数量。
///
/// 四个根按「手写优先」排序：项目手写 → 项目学习 → 用户手写 → 用户学习；
/// 内置技能优先级最低，同名时用户/项目先到先得。学习产物永远顶不掉人写的技能。
pub fn load_skill_index(
    workspace: &Path,
    home: &Path,
    builtin_dir: Option<&Path>,
    exclude: &HashSet<String>,
) -> SkillIndex {
    let mut roots = vec![
        SkillRoot::new(
            workspace.join(".meowcode").join("skills"),
            SkillSource::Project,
        ),
        SkillRoot::learned(
            workspace.join(".meowcode").join("learning").join("skills"),
            SkillSource::Project,
        ),
        SkillRoot::new(home.join(".meowcode").join("skills"), SkillSource::User),
        SkillRoot::learned(
            home.join(".meowcode").join("learning").join("skills"),
            SkillSource::User,
        ),
    ];
    if let Some(dir) = builtin_dir {
        roots.push(SkillRoot::new(dir, SkillSource::Builtin));
    }
    // Node 只在 exclude 非空时才把 options 传下去；空集与不传等价。
    let options = DiscoverOptions {
        allow_missing_description: false,
        exclude: (!exclude.is_empty()).then(|| exclude.clone()),
    };
    let skills = discover_skills(&roots, &options);
    let count = skills.len();
    SkillIndex {
        text: build_skill_index_text(&skills),
        count,
    }
}

/// 生成「可用技能」段（↔ `buildSkillIndexText`）。
///
/// 预算按 UTF-16 码元算（JS 的 `String.length`），行与行之间的换行也计 1：
/// `used += line.length + 1`。`dropped` 只统计被跳过的普通技能。
pub fn build_skill_index_text(skills: &[SkillEntry]) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let mut lines: Vec<String> = vec![SKILL_INDEX_HEADER.to_owned()];
    let mut used = utf16_len(SKILL_INDEX_HEADER);
    let mut dropped = 0usize;
    for skill in skills {
        let line = format!(
            "- {}: {} (read {} for details)",
            skill.name,
            skill.description,
            skill.path.display()
        );
        let width = utf16_len(&line);
        // always 技能必须内联，正文不参与索引行预算，所以永远保留它的索引行。
        if used + width > MAX_SKILL_INDEX_CHARS && !skill.always {
            dropped += 1;
            continue;
        }
        lines.push(line);
        used += width + 1;
    }
    if dropped > 0 {
        lines.push(format!(
            "- ... [{dropped} more skills omitted to fit the context budget]"
        ));
    }
    let inlined: Vec<&SkillEntry> = skills
        .iter()
        .filter(|skill| skill.always && !skill.body.is_empty())
        .collect();
    if !inlined.is_empty() {
        lines.push(String::new());
        lines.push("Skill details (always-on):".to_owned());
        for skill in inlined {
            let mut body = skill.body.clone();
            if utf16_len(&body) > MAX_ALWAYS_BODY_CHARS {
                body = format!(
                    "{}\n... [skill \"{}\" truncated]",
                    truncate_utf16(&body, MAX_ALWAYS_BODY_CHARS),
                    skill.name
                );
            }
            lines.push(String::new());
            lines.push(format!("## Skill: {}", skill.name));
            lines.push(body);
        }
    }
    Some(lines.join("\n"))
}

/// 退役技能名（↔ `listRetiredSkillNames`）：两层账本 + 技能文件的 `status: retired`
/// 投影，任一读取失败都退化成空集，学习层出问题不能阻断对话。
pub fn retired_skill_names(workspace: &Path, home: &Path) -> HashSet<String> {
    meow_learning::list_retired_skill_names(workspace, home)
        .into_iter()
        .collect()
}
