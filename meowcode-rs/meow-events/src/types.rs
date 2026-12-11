//! `MeowEvent` 引用的载荷类型与字符串联合（对齐 `src/agent/types.ts`）。
//!
//! 键序一律照抄 TS 的声明顺序；可选字段用 `Option` + `skip_serializing_if`，
//! 缺省时**不出现**（不是 null）。

use serde::de::Error as _;
use serde::ser::SerializeMap as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;

use crate::number::JsNumber;

/// 前缀缓存诊断状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CacheState {
    #[serde(rename = "warm")]
    Warm,
    #[serde(rename = "cold")]
    Cold,
    #[serde(rename = "evicted")]
    Evicted,
    #[serde(rename = "unsupported")]
    Unsupported,
    #[serde(rename = "unknown")]
    Unknown,
}

/// 一个用户回合的最终状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TurnStatus {
    #[serde(rename = "completed")]
    Completed,
    #[serde(rename = "aborted")]
    Aborted,
    #[serde(rename = "error")]
    Error,
    #[serde(rename = "interrupted")]
    Interrupted,
}

/// 模型调用的来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UsageSource {
    #[serde(rename = "chat")]
    Chat,
    #[serde(rename = "title")]
    Title,
    #[serde(rename = "compaction")]
    Compaction,
    #[serde(rename = "memory")]
    Memory,
    #[serde(rename = "learning")]
    Learning,
    #[serde(rename = "web_search")]
    WebSearch,
    #[serde(rename = "suggestion")]
    Suggestion,
}

/// 子 Agent 角色（`SubagentType` 是它的历史别名）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentRole {
    #[serde(rename = "general")]
    General,
    #[serde(rename = "explore")]
    Explore,
    #[serde(rename = "planner")]
    Planner,
    #[serde(rename = "scoper")]
    Scoper,
    #[serde(rename = "depth-prober")]
    DepthProber,
    #[serde(rename = "implementer")]
    Implementer,
    #[serde(rename = "reviewer")]
    Reviewer,
    #[serde(rename = "verifier")]
    Verifier,
    #[serde(rename = "fresh-verifier")]
    FreshVerifier,
    #[serde(rename = "juror")]
    Juror,
    #[serde(rename = "sweeper")]
    Sweeper,
    #[serde(rename = "goal-checker")]
    GoalChecker,
    #[serde(rename = "custom")]
    Custom,
}

/// 子 Agent 运行状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SubagentStatus {
    #[serde(rename = "running")]
    Running,
    #[serde(rename = "completed")]
    Completed,
    #[serde(rename = "failed")]
    Failed,
    #[serde(rename = "aborted")]
    Aborted,
    #[serde(rename = "interrupted")]
    Interrupted,
}

/// 会话模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionMode {
    #[serde(rename = "default")]
    Default,
    #[serde(rename = "plan")]
    Plan,
    #[serde(rename = "goal")]
    Goal,
}

/// 主 Agent 档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentProfileId {
    #[serde(rename = "standard")]
    Standard,
    #[serde(rename = "minimal")]
    Minimal,
    #[serde(rename = "complex")]
    Complex,
}

/// 计划步骤状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanStepStatus {
    #[serde(rename = "pending")]
    Pending,
    #[serde(rename = "in_progress")]
    InProgress,
    #[serde(rename = "completed")]
    Completed,
    #[serde(rename = "cancelled")]
    Cancelled,
}

/// 审批类别：tool = 工具审批；hook = 每次询问模式下 hook 命令运行审批。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalKind {
    #[serde(rename = "tool")]
    Tool,
    #[serde(rename = "hook")]
    Hook,
}

/// 审批结算人：user = 用户点选；hook = PermissionRequest 自动应答；abort = 回合中止。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ApprovalBy {
    #[serde(rename = "user")]
    User,
    #[serde(rename = "hook")]
    Hook,
    #[serde(rename = "abort")]
    Abort,
}

/// 流式断线重连阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReconnectPhase {
    #[serde(rename = "started")]
    Started,
    #[serde(rename = "recovered")]
    Recovered,
    #[serde(rename = "stopped")]
    Stopped,
}

/// 自我学习触发时机。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LearningTrigger {
    #[serde(rename = "turn")]
    Turn,
    #[serde(rename = "idle")]
    Idle,
}

/// 自我学习阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LearningPhase {
    #[serde(rename = "observe")]
    Observe,
    #[serde(rename = "review")]
    Review,
    #[serde(rename = "guard")]
    Guard,
    #[serde(rename = "write")]
    Write,
    #[serde(rename = "evaluate")]
    Evaluate,
}

/// 自我学习阶段状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LearningStatus {
    #[serde(rename = "running")]
    Running,
    #[serde(rename = "completed")]
    Completed,
    #[serde(rename = "skipped")]
    Skipped,
    #[serde(rename = "failed")]
    Failed,
}

/// 文件改动操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileOperation {
    #[serde(rename = "write_file")]
    WriteFile,
    #[serde(rename = "edit_file")]
    EditFile,
    #[serde(rename = "delete_file")]
    DeleteFile,
    #[serde(rename = "move_file")]
    MoveFile,
}

/// 插话被丢弃的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SteerDropReason {
    #[serde(rename = "aborted")]
    Aborted,
    #[serde(rename = "completed")]
    Completed,
}

/// 后台预热压缩阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompactionWarmupPhase {
    #[serde(rename = "started")]
    Started,
    #[serde(rename = "completed")]
    Completed,
    #[serde(rename = "failed")]
    Failed,
}

/// 治理档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkflowTier {
    #[serde(rename = "T0")]
    T0,
    #[serde(rename = "T1")]
    T1,
    #[serde(rename = "T2")]
    T2,
}

/// 门禁判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GateVerdict {
    #[serde(rename = "pass")]
    Pass,
    #[serde(rename = "fail")]
    Fail,
}

/// 命令风险的独立授权类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandRiskCategory {
    #[serde(rename = "disk_system")]
    DiskSystem,
    #[serde(rename = "recursive_delete")]
    RecursiveDelete,
    #[serde(rename = "credential_access")]
    CredentialAccess,
    #[serde(rename = "env_dump")]
    EnvDump,
    #[serde(rename = "remote_exec")]
    RemoteExec,
    #[serde(rename = "inline_exec")]
    InlineExec,
    #[serde(rename = "system_config")]
    SystemConfig,
    #[serde(rename = "privilege_escalation")]
    PrivilegeEscalation,
    #[serde(rename = "process_kill")]
    ProcessKill,
    #[serde(rename = "destructive_git")]
    DestructiveGit,
    #[serde(rename = "publish_deploy")]
    PublishDeploy,
}

/// 工具结果附带的图片（base64，不含 `data:` 前缀）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolImage {
    pub data: String,
    pub mime_type: String,
}

/// 工具结果附带的视频引用：只有路径，不带字节。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolVideoRef {
    /// 相对会话 cwd 的 posix 路径（反斜杠已归一）
    pub path: String,
    pub mime_type: String,
    /// 展示名（文件名）
    pub name: String,
    pub size_bytes: JsNumber,
}

/// 明显危险的命令特征；仅作提示。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandRisk {
    /// 命中的最高档：high = 不可逆/凭据/任意代码执行，medium = 可逆但敏感
    pub level: CommandRiskLevel,
    pub categories: Vec<CommandRiskCategory>,
    pub reasons: Vec<String>,
}

/// 命令风险档位。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommandRiskLevel {
    #[serde(rename = "medium")]
    Medium,
    #[serde(rename = "high")]
    High,
}

/// ask_user 的一题：options 只放纯文本，descriptions 与 options 同下标。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AskUserQuestion {
    pub question: String,
    pub options: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub descriptions: Option<Vec<String>>,
}

/// 一次模型调用的用量摘要（子 Agent 汇报用）。
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSummary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<JsNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<JsNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<JsNumber>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<JsNumber>,
}

/// 计划步骤。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanStep {
    pub title: String,
    pub status: PlanStepStatus,
}

/// 回合级文件改动统计（路径已聚合）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnFileChangeStat {
    /// 工作区相对路径
    pub path: String,
    pub added: JsNumber,
    pub removed: JsNumber,
}

/// 一个回合的 Token 汇总。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnUsageTotals {
    pub input_tokens: JsNumber,
    pub output_tokens: JsNumber,
    pub cache_read_tokens: JsNumber,
    pub cache_write_tokens: JsNumber,
    /// input + output：前端「使用 Token」的展示口径
    pub total_tokens: JsNumber,
}

/// 沙箱拒绝后的「沙箱外重试」审批：命令与拦截证据。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SandboxEscape {
    pub command: String,
    pub detail: String,
}

/// `workflow_admitted` 的一条 lane。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowAdmittedLane {
    pub id: String,
    pub objective: String,
    pub status: String,
    pub depends_on: Vec<String>,
}

/// `Record<string, string>` 的保序实现。
///
/// `serde_json::Map` 只对 `Map<String, Value>` 实现了 serde 特性，而 `BTreeMap` 会把键
/// 按字典序重排 —— 线上是插入序（`JSON.stringify` 照对象字面量顺序输出），所以自己包一层。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct StringRecord(Vec<(String, String)>);

impl StringRecord {
    pub fn new(entries: Vec<(String, String)>) -> Self {
        Self(entries)
    }

    pub fn entries(&self) -> &[(String, String)] {
        &self.0
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(candidate, _)| candidate == key)
            .map(|(_, value)| value.as_str())
    }
}

impl Serialize for StringRecord {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in &self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for StringRecord {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // 借 serde_json::Value 中转：它的 Map 在 preserve_order 下保持输入顺序
        let value = Value::deserialize(deserializer)?;
        let object = value
            .as_object()
            .ok_or_else(|| D::Error::custom("Record<string, string> 必须是对象"))?;
        let mut entries = Vec::with_capacity(object.len());
        for (key, raw) in object {
            let text = raw
                .as_str()
                .ok_or_else(|| D::Error::custom(format!("{key} 的值必须是字符串")))?;
            entries.push((key.clone(), text.to_owned()));
        }
        Ok(Self(entries))
    }
}

/// `workflow_roadmap` 的一条 lane。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowRoadmapLane {
    pub id: String,
    pub objective: String,
    pub status: String,
    /// 门禁 id → 判定；保序（见 [`StringRecord`]）。
    pub gates: StringRecord,
    pub repair_count: JsNumber,
}

/// `child_result` 的宿主校验结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildResultPayload {
    pub status: String,
    pub valid: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invalid_reason: Option<String>,
    pub summary: String,
    pub files_changed_count: JsNumber,
    pub commands_count: JsNumber,
    pub critical_findings: JsNumber,
}
