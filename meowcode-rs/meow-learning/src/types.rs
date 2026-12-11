//! 学习产物的类型契约（↔ `src/agent/learning/types.ts`）。
//!
//! 只移植**存储层真正用到**的部分：作用域 / 类型 / 生命周期 / actor，以及目录常量与
//! `adaptationId` / `isRetiredStatus` 两个纯函数。`LearningOp` 的判别联合在
//! [`crate::store::LearningOp`]，因为它只被 `applyLearningOps` 消费。
//!
//! `traits` / `items` / `perAffectation` 这些落盘条目刻意保持 [`JsValue`] 的动态形状：
//! Node 读文件时原样带回条目、只改它认识的键，未知键与键序都会保留；用强类型结构体
//! 会悄悄丢掉外部手改的字段，`JSON.stringify` 的字节就对不上了。

use meow_session::json::JsValue;

/// 学习产物作用域：user 跨项目，project 只在本工作区生效。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LearningScope {
    User,
    Project,
}

impl LearningScope {
    pub fn as_str(self) -> &'static str {
        match self {
            LearningScope::User => "user",
            LearningScope::Project => "project",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "user" => Some(LearningScope::User),
            "project" => Some(LearningScope::Project),
            _ => None,
        }
    }
}

/// 学习产物类型。刻意不含 tool / hook / workflow。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LearningKind {
    Profile,
    Guideline,
    Skill,
    Proposal,
}

impl LearningKind {
    pub fn as_str(self) -> &'static str {
        match self {
            LearningKind::Profile => "profile",
            LearningKind::Guideline => "guideline",
            LearningKind::Skill => "skill",
            LearningKind::Proposal => "proposal",
        }
    }
}

/// 生命周期状态。retired 的文件保留在磁盘，召回阶段跳过。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LearningStatus {
    Tentative,
    Active,
    Retired,
}

impl LearningStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            LearningStatus::Tentative => "tentative",
            LearningStatus::Active => "active",
            LearningStatus::Retired => "retired",
        }
    }
}

/// 谁改的：模型主动、学习器、还是评估器自动退役。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LearningActor {
    Model,
    Learner,
    Evaluator,
}

impl LearningActor {
    pub fn as_str(self) -> &'static str {
        match self {
            LearningActor::Model => "model",
            LearningActor::Learner => "learner",
            LearningActor::Evaluator => "evaluator",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "model" => Some(LearningActor::Model),
            "learner" => Some(LearningActor::Learner),
            "evaluator" => Some(LearningActor::Evaluator),
            _ => None,
        }
    }
}

/// 用户模型的六个维度（照抄 metis，够用且不散）。
pub const TRAIT_DIMENSIONS: [&str; 6] = [
    "communication",
    "rigor",
    "autonomy",
    "coding_style",
    "toolchain",
    "domain",
];

/// 单次学习最多落多少条：写满说明素材全是噪音，不如留着下次。
pub const MAX_OPS_PER_BATCH: usize = 6;

/// 学到的技能数量上限；超限必须 replaces 一个旧的。
pub const DEFAULT_MAX_LEARNED_SKILLS: usize = 20;

/// 每日学习模型调用上限（跨会话共享）。
pub const DEFAULT_DAILY_CALL_BUDGET: f64 = 40.0;

/// outcomes.jsonl 滚动窗口。
pub const MAX_OUTCOME_RECORDS: i64 = 500;

/// 学到的技能正文上限（字符）。
pub const MAX_SKILL_CONTENT_CHARS: usize = 6_000;

/// guideline 正文上限：超过说明它在写文档，不是经验。
pub const MAX_GUIDELINE_CHARS: usize = 300;

/// profile 陈述上限。
pub const MAX_TRAIT_CHARS: usize = 200;

/// 晋升阈值：helped 达到这个数且 hurt 为 0。
pub const PROMOTE_HELPED: f64 = 3.0;

/// 退役阈值：hurt 达到这个数（文件保留，召回跳过）。
pub const RETIRE_HURT: f64 = 2.0;

/// 统一的 3 段式标识符，串起召回、账本与自动退役。
pub fn adaptation_id(scope: LearningScope, kind: LearningKind, name: Option<&str>) -> String {
    match name {
        Some(name) => format!("{}:{}:{}", scope.as_str(), kind.as_str(), name),
        None => format!("{}:{}", scope.as_str(), kind.as_str()),
    }
}

/// `status === "retired"`：ledger 与文件 frontmatter 任一为 retired 即算。
pub fn is_retired_status(status: Option<&JsValue>) -> bool {
    matches!(status, Some(JsValue::String(text)) if text.to_string_lossy() == "retired")
}
