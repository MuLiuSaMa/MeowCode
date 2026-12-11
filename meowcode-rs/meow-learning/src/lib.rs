//! MeowCode 的学习产物存储层（↔ `src/agent/learning/store.ts` + `types.ts`）。
//!
//! # 目录布局
//!
//! `project` 层是 `<workspace>/.meowcode/learning/`，`user` 层是 `<home>/.meowcode/learning/`：
//!
//! ```text
//! profile.json        结构化用户模型（traits + 置信度 + 状态）
//! guidelines.json     带 trigger 的项目经验
//! ledger.json         效果账本（helped/hurt + 每日调用配额）
//! journal.jsonl       审计（apply / rollback / retire / reject）
//! outcomes.jsonl      回合经验，滚动 500 条
//! state.json          水位（哪些会话已整理过）
//! skills/<name>/SKILL.md          学到的技能
//! proposals/<name>.md             工作流建议（纯文本，永不执行）
//! history/<kind>/<name>/<rev>.md  覆盖前的原文快照，回滚用
//! ```
//!
//! # 范围
//!
//! 只做**磁盘存储**：读写、合并、清理、技能回滚。`learner.ts` / `recall.ts` / `signals.ts`
//! 的模型调用、召回匹配与信号打分不在本 crate；`/learning/*` 路由以后直接调这里的函数。
//!
//! # 与 Node 逐字节一致
//!
//! - 写盘一律走 [`meow_fs::write_text_atomic`]（同目录 tmp + fsync + rename）。
//! - JSON 用 `JSON.stringify` 的语义：键序 = 插入序、数字按 `Number::toString`
//!   （`0.7999999999999999` 不掉精度）、字符串按 UTF-16 码元（孤立代理写 `\udxxx`）。
//!   pretty 写盘由 [`json::stringify_pretty`] 负责。
//! - 随机量与时钟可注入：[`meow_session::env::Clock`] / [`meow_session::env::IdSource`]；
//!   生产用 `SystemClock` / `RandomIds`，契约用脚本化实现回放 Node 录下的同一串值。
//!
//! 契约：`meowcode-rs/fixtures/learning/` + `scripts/rust-learning-contract.mjs` +
//! `tests/contract.rs`。

/// 学习器 / 整理器的计划生成与产出清洗。
pub mod consolidate;
/// 安全守卫：名字、体积、内容检查与「坏摘要」判定。
pub mod guard;
/// `JSON.stringify(value, null, 2)` 与 JS 数字 / 字符串边界。
pub mod json;
/// 召回：trigger 匹配、置信度排序与 3 条 / 600 码元剪裁。
pub mod recall;
/// JS `RegExp` 到 `regex` 的子集翻译。
mod regexp;
/// 观察层：零 token 信号、隐式反馈分与 outcome 记录。
pub mod signals;
/// 存储层本体。
pub mod store;
/// 类型契约（作用域 / 类型 / 状态 / actor / 常量）。
pub mod types;

pub use consolidate::{
    ConsolidateDecision, ConsolidationPlan, ExistingKnowledge, ExistingSkill, LearningMode,
    LearningPromptInput, PlannedOp, build_consolidation_plan, build_learning_user_prompt,
    clean_learning_ops, consolidate_gate, normalize_op, normalize_trigger, system_prompt_for,
    to_fixed,
};
pub use guard::{
    Redaction, check_learning_content, clip_text, is_valid_learning_name, is_valid_trigger_regex,
    looks_like_lossy_update, normalize_key, redact_secrets,
};
pub use json::{js_to_number, js_to_string, number_text, stringify_pretty};
pub use recall::{
    MAX_PROFILE_SECTION_CHARS, MAX_RECALL_CHARS, MAX_RECALL_ITEMS, RecallContext,
    build_learned_preferences_section, build_recall_note, format_learning_notice, glob_to_regexp,
    match_guidelines, recall_key, summarize_traits,
};
pub use signals::{
    CommandFingerprint, LearningSignal, OutcomeInput, OutcomeStatus, RecoveryPair, RepeatedFailure,
    TurnTrace, build_outcome_record, compute_implicit_score, derive_recovery_pairs, detect_signals,
    extract_error_signature, hash_session_turn, is_control_group_holdout, is_user_correction,
    looks_like_learned_skill_path, record_tool_call, repeated_failures, short_path,
    skill_name_from_path,
};
pub use store::{
    ApplyContext, ApplyResult, Effect, EffectOutcome, GuidelineInput, LearnedSkill, LearningOp,
    LearningRoots, MergeResult, Rejection, SkillWriteInput, TraitInput, WriteSkillResult,
    append_journal, append_outcome, apply_learning_ops, clear_learning_root, consume_daily_budget,
    delete_learned_skill, guideline_id, learning_root_for, learning_roots, list_learned_skills,
    list_retired_skill_names, merge_guidelines, merge_traits, read_guidelines, read_journal,
    read_learned_skill, read_ledger, read_outcomes, read_profile, read_state, record_applied,
    record_effect, rollback_skill, set_skill_status, write_guidelines, write_learned_skill,
    write_ledger, write_profile, write_proposal, write_state,
};
pub use types::{
    DEFAULT_DAILY_CALL_BUDGET, DEFAULT_MAX_LEARNED_SKILLS, LearningActor, LearningKind,
    LearningScope, LearningStatus, MAX_GUIDELINE_CHARS, MAX_OPS_PER_BATCH, MAX_OUTCOME_RECORDS,
    MAX_SKILL_CONTENT_CHARS, MAX_TRAIT_CHARS, PROMOTE_HELPED, RETIRE_HURT, TRAIT_DIMENSIONS,
    adaptation_id, is_retired_status,
};
