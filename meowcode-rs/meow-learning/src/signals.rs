//! 观察层：零 token 判断「这一回合值不值得学」（↔ `src/agent/learning/signals.ts`）。
//!
//! 这里只有启发式，没有模型调用：
//!
//! - 用户纠正 / 显式保存：中英各一组正则，宁可漏判不要误判；
//! - 命令失败：同一命令失败 ≥2 次；
//! - 失败→恢复对：同一工具族里，失败命令之后出现的成功命令；
//! - 重回合：工具调用 ≥8；
//! - 技能召回：本回合 `read_file` 读过学习根下的技能。
//!
//! 另外两件事：隐式反馈分（-1…1）与 15% 确定性对照组。

use std::path::Path;
use std::sync::OnceLock;

use meow_session::env::Clock;
use meow_session::json::{JsObject, JsString, JsValue};
use meow_store::js::{is_js_space, trim_js};
use regex::Regex;

use crate::guard::JS_SPACE;
use crate::json::number_text;

/// 用户纠正：上一轮做错了。中英文各一组。
fn chinese_correction() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        Regex::new("不对|不是(?:这样|我要的|这个意思)|我是说|我指的是|错了|搞错|别这样|重来|改回去|你理解错")
            .expect("纠错正则必须能编译")
    })
}

fn english_correction() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        crate::regexp::compile_js(
            r"\b(?:no,|nope|that'?s (?:not|wrong)|i meant|not what i (?:asked|meant)|undo that|revert that|wrong file|you misunderstood)\b",
            true,
        )
        .expect("纠错正则必须能编译")
    })
}

fn explicit_save() -> &'static Regex {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    PATTERN.get_or_init(|| {
        crate::regexp::compile_js(
            r"记住|记一下|记下来|以后都(?:这样|用这个)|下次(?:也|就)|保存(?:这个|下来)|save this|remember this|keep this in mind",
            true,
        )
        .expect("保存意图正则必须能编译")
    })
}

/// 值得复盘的密集回合阈值（metis 用 8）。
const HEAVY_TURN_TOOL_CALLS: usize = 8;
/// 同一命令失败到这个次数，说明有可复用的教训。
const REPEATED_FAILURE: usize = 2;

/// 一条零 token 信号。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LearningSignal {
    Correction { detail: String },
    ExplicitSave { detail: String },
    CommandFailure { detail: String },
    Recovery { detail: String },
    HeavyTurn { detail: String },
    SkillRecall { detail: String },
}

impl LearningSignal {
    pub fn type_name(&self) -> &'static str {
        match self {
            LearningSignal::Correction { .. } => "correction",
            LearningSignal::ExplicitSave { .. } => "explicit_save",
            LearningSignal::CommandFailure { .. } => "command_failure",
            LearningSignal::Recovery { .. } => "recovery",
            LearningSignal::HeavyTurn { .. } => "heavy_turn",
            LearningSignal::SkillRecall { .. } => "skill_recall",
        }
    }

    pub fn detail(&self) -> &str {
        match self {
            LearningSignal::Correction { detail }
            | LearningSignal::ExplicitSave { detail }
            | LearningSignal::CommandFailure { detail }
            | LearningSignal::Recovery { detail }
            | LearningSignal::HeavyTurn { detail }
            | LearningSignal::SkillRecall { detail } => detail,
        }
    }

    pub fn to_json(&self) -> JsValue {
        let mut object = JsObject::new();
        object.set("type", JsValue::from(self.type_name()));
        object.set("detail", JsValue::from(self.detail()));
        JsValue::Object(object)
    }
}

/// 一条命令指纹。
#[derive(Clone, Debug, PartialEq)]
pub struct CommandFingerprint {
    pub command: String,
    pub exit_code: f64,
}

impl CommandFingerprint {
    fn to_json(&self) -> JsValue {
        let mut object = JsObject::new();
        object.set("command", JsValue::from(self.command.as_str()));
        object.set("exitCode", JsValue::Number(self.exit_code));
        JsValue::Object(object)
    }
}

/// 失败→恢复对。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecoveryPair {
    pub failed: String,
    pub recovered: String,
}

/// 同一命令的失败次数。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepeatedFailure {
    pub command: String,
    pub count: usize,
}

impl RepeatedFailure {
    pub fn to_json(&self) -> JsValue {
        let mut object = JsObject::new();
        object.set("command", JsValue::from(self.command.as_str()));
        object.set("count", JsValue::Number(self.count as f64));
        JsValue::Object(object)
    }
}

/// 回合轨迹：由 runtime 的循环钩子逐次填充。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TurnTrace {
    pub tool_calls: usize,
    pub tool_errors: usize,
    pub command_fingerprints: Vec<CommandFingerprint>,
    pub error_signatures: Vec<String>,
    pub skill_reads: Vec<String>,
    pub user_texts: Vec<String>,
}

impl TurnTrace {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn to_json(&self) -> JsValue {
        let mut object = JsObject::new();
        object.set("toolCalls", JsValue::Number(self.tool_calls as f64));
        object.set("toolErrors", JsValue::Number(self.tool_errors as f64));
        object.set(
            "commandFingerprints",
            JsValue::Array(
                self.command_fingerprints
                    .iter()
                    .map(CommandFingerprint::to_json)
                    .collect(),
            ),
        );
        object.set(
            "errorSignatures",
            JsValue::Array(
                self.error_signatures
                    .iter()
                    .map(|text| JsValue::from(text.as_str()))
                    .collect(),
            ),
        );
        object.set(
            "skillReads",
            JsValue::Array(
                self.skill_reads
                    .iter()
                    .map(|text| JsValue::from(text.as_str()))
                    .collect(),
            ),
        );
        object.set(
            "userTexts",
            JsValue::Array(
                self.user_texts
                    .iter()
                    .map(|text| JsValue::from(text.as_str()))
                    .collect(),
            ),
        );
        JsValue::Object(object)
    }
}

/// 学习技能文件路径 → 技能名；不是学习技能返回 `None`。
pub fn skill_name_from_path(file_path: &str) -> Option<String> {
    let normalized = file_path.replace('\\', "/");
    let marker = "/.meowcode/learning/skills/";
    let index = normalized.find(marker)?;
    let rest = &normalized[index + marker.len()..];
    let name = rest.split('/').next().unwrap_or_default();
    if name.is_empty() {
        None
    } else {
        Some(name.to_owned())
    }
}

/// 从工具输出里抽错误签名：只留最像「同一个错误又来了」的那几行。
pub fn extract_error_signature(text: &str) -> Option<String> {
    let source = slice_text(text, 4_000);
    for pattern in error_patterns() {
        if let Some(captures) = pattern.captures(&source) {
            let matched = captures.get(1).map_or("", |found| found.as_str());
            return Some(slice_text(trim_js(matched), 120));
        }
    }
    None
}

fn error_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        vec![
            Regex::new(&format!(
                r"(?:^|\n){JS_SPACE}*((?:error|Error|ERROR)[^\n]{{0,120}})"
            ))
            .expect("错误签名正则必须能编译"),
            Regex::new(
                r"(?-u:\b)(Cannot find module|Module not found|command not found|No such file)[^\n]{0,80}",
            )
            .expect("错误签名正则必须能编译"),
            Regex::new(r"(?-u:\b)(TS[0-9]{4})(?-u:\b)").expect("错误签名正则必须能编译"),
            Regex::new(&format!(r"(?-u:\b)(E[A-Z]{{3,}})(?-u:\b):{JS_SPACE}"))
                .expect("错误签名正则必须能编译"),
            Regex::new(&format!(
                r"(?:^|\n){JS_SPACE}*(FAILED|FAIL){JS_SPACE}+[^\n]{{0,80}}"
            ))
            .expect("错误签名正则必须能编译"),
        ]
    })
}

/// 记录一次工具调用。`run_command` 额外落命令指纹，`read_file` 识别技能召回。
pub fn record_tool_call(
    trace: &mut TurnTrace,
    name: &str,
    args: &JsValue,
    ok: bool,
    output: Option<&str>,
) {
    trace.tool_calls += 1;
    if !ok {
        trace.tool_errors += 1;
    }
    let argument = |key: &str| -> Option<String> {
        args.as_object()
            .and_then(|object| object.get(key))
            .and_then(JsValue::as_string)
            .and_then(JsString::to_utf8)
    };

    if name == "run_command" {
        if let Some(command) = argument("command") {
            trace.command_fingerprints.push(CommandFingerprint {
                command: trim_js(&command).to_owned(),
                exit_code: if ok { 0.0 } else { 1.0 },
            });
            if ok {
                return;
            }
        }
    }

    if !ok {
        if let Some(output) = output {
            if let Some(signature) = extract_error_signature(output) {
                if !trace.error_signatures.contains(&signature) {
                    trace.error_signatures.push(signature);
                }
            }
        }
    }

    if name == "read_file" {
        if let Some(path) = argument("path") {
            if let Some(skill) = skill_name_from_path(&path) {
                if !trace.skill_reads.contains(&skill) {
                    trace.skill_reads.push(skill);
                }
            }
        }
    }
}

/// 失败→恢复对：同一工具前缀下，失败命令之后出现的成功命令。最多保留最后 5 对。
pub fn derive_recovery_pairs(fingerprints: &[CommandFingerprint]) -> Vec<RecoveryPair> {
    let mut pairs = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    for fingerprint in fingerprints {
        if fingerprint.exit_code != 0.0 {
            pending.push(fingerprint.command.clone());
            continue;
        }
        if pending.is_empty() {
            continue;
        }
        let tool = first_word(&fingerprint.command);
        for index in (0..pending.len()).rev() {
            if first_word(&pending[index]) == tool {
                pairs.push(RecoveryPair {
                    failed: pending[index].clone(),
                    recovered: fingerprint.command.clone(),
                });
                pending.remove(index);
                break;
            }
        }
    }
    let keep = pairs.len().saturating_sub(5);
    pairs.split_off(keep)
}

fn first_word(command: &str) -> String {
    split_js_space(command)
        .into_iter()
        .next()
        .unwrap_or_default()
}

/// `String.split(/\s+/)`：按 JS 空白字符的「最大连续段」切，保留首尾空段。
fn split_js_space(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut in_space = false;
    for character in text.chars() {
        if is_js_space(character) {
            if !in_space {
                parts.push(std::mem::take(&mut current));
                in_space = true;
            }
        } else {
            current.push(character);
            in_space = false;
        }
    }
    parts.push(current);
    parts
}

/// 同一命令失败次数统计；按首次出现顺序返回。
pub fn repeated_failures(fingerprints: &[CommandFingerprint]) -> Vec<RepeatedFailure> {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for fingerprint in fingerprints {
        if fingerprint.exit_code == 0.0 {
            continue;
        }
        if let Some(entry) = counts
            .iter_mut()
            .find(|(command, _)| *command == fingerprint.command)
        {
            entry.1 += 1;
        } else {
            counts.push((fingerprint.command.clone(), 1));
        }
    }
    counts
        .into_iter()
        .filter(|(_, count)| *count >= REPEATED_FAILURE)
        .map(|(command, count)| RepeatedFailure { command, count })
        .collect()
}

/// 零 token 门禁：空数组 = 这回合没东西可学，不调用模型。
pub fn detect_signals(trace: &TurnTrace) -> Vec<LearningSignal> {
    let mut signals = Vec::new();
    let first_user = trace
        .user_texts
        .iter()
        .find(|text| !trim_js(text).is_empty())
        .cloned()
        .unwrap_or_default();

    if chinese_correction().is_match(&first_user) || english_correction().is_match(&first_user) {
        signals.push(LearningSignal::Correction {
            detail: slice_text(&first_user, 200),
        });
    }
    if explicit_save().is_match(&first_user) {
        signals.push(LearningSignal::ExplicitSave {
            detail: slice_text(&first_user, 200),
        });
    }
    for failure in repeated_failures(&trace.command_fingerprints) {
        signals.push(LearningSignal::CommandFailure {
            detail: format!("{} (failed {}x)", failure.command, failure.count),
        });
    }
    let pairs = derive_recovery_pairs(&trace.command_fingerprints);
    if !pairs.is_empty() {
        let detail = pairs
            .iter()
            .map(|pair| format!("{} -> {}", pair.failed, pair.recovered))
            .collect::<Vec<_>>()
            .join("; ");
        signals.push(LearningSignal::Recovery {
            detail: slice_text(&detail, 300),
        });
    }
    if trace.tool_calls >= HEAVY_TURN_TOOL_CALLS {
        signals.push(LearningSignal::HeavyTurn {
            detail: format!("{} tool calls", trace.tool_calls),
        });
    }
    if !trace.skill_reads.is_empty() {
        signals.push(LearningSignal::SkillRecall {
            detail: trace.skill_reads.join(", "),
        });
    }
    signals
}

/// 用户这一轮是不是在纠正上一轮。
pub fn is_user_correction(text: &str) -> bool {
    chinese_correction().is_match(text) || english_correction().is_match(text)
}

/// 隐式反馈分。-1..1；纠正与中断是最强负信号。
pub fn compute_implicit_score(
    status: OutcomeStatus,
    tool_errors: usize,
    user_corrected: bool,
) -> f64 {
    if user_corrected {
        return -1.0;
    }
    match status {
        OutcomeStatus::Aborted => -1.0,
        OutcomeStatus::Error => -0.5,
        OutcomeStatus::Completed => {
            if tool_errors == 0 {
                1.0
            } else {
                0.5
            }
        }
    }
}

/// 回合状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutcomeStatus {
    Completed,
    Error,
    Aborted,
}

impl OutcomeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            OutcomeStatus::Completed => "completed",
            OutcomeStatus::Error => "error",
            OutcomeStatus::Aborted => "aborted",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "completed" => Some(OutcomeStatus::Completed),
            "error" => Some(OutcomeStatus::Error),
            "aborted" => Some(OutcomeStatus::Aborted),
            _ => None,
        }
    }
}

/// `hash = (hash << 5) - hash + charCode; hash |= 0`，逐 UTF-16 码元。
pub fn hash_session_turn(session_id: &str, turn_index: f64) -> u32 {
    let source = format!("{session_id}:{}", number_text(turn_index));
    let mut hash: i32 = 0;
    for unit in source.encode_utf16() {
        hash = hash
            .wrapping_shl(5)
            .wrapping_sub(hash)
            .wrapping_add(i32::from(unit));
    }
    hash.unsigned_abs()
}

/// 15% 确定性对照组。
pub fn is_control_group_holdout(session_id: &str, turn_index: f64) -> bool {
    hash_session_turn(session_id, turn_index) % 100 < 15
}

/// 组装 outcome 记录的输入。
pub struct OutcomeInput<'a> {
    pub session_id: &'a str,
    pub turn_index: f64,
    pub status: OutcomeStatus,
    pub trace: &'a TurnTrace,
    pub recalled_ids: &'a [String],
    pub user_corrected: bool,
    pub holdout: bool,
}

/// 组装 outcome 记录；`now_ms` 对应 `Date.now()`，时间戳走注入的时钟。
pub fn build_outcome_record(
    input: &OutcomeInput<'_>,
    now_ms: f64,
    clock: &mut dyn Clock,
) -> JsValue {
    let mut object = JsObject::new();
    object.set(
        "id",
        JsValue::from(format!(
            "{}-{}-{}",
            input.session_id,
            number_text(input.turn_index),
            number_text(now_ms)
        )),
    );
    object.set("sessionId", JsValue::from(input.session_id));
    object.set("turnIndex", JsValue::Number(input.turn_index));
    object.set("timestamp", JsValue::from(clock.now_iso()));
    object.set("scope", JsValue::from("project"));
    object.set("status", JsValue::from(input.status.as_str()));
    object.set("toolCalls", JsValue::Number(input.trace.tool_calls as f64));
    object.set(
        "toolErrors",
        JsValue::Number(input.trace.tool_errors as f64),
    );

    let fingerprints = input.trace.command_fingerprints.as_slice();
    let fingerprints = if fingerprints.len() > 40 {
        &fingerprints[fingerprints.len() - 40..]
    } else {
        fingerprints
    };
    object.set(
        "commandFingerprints",
        JsValue::Array(
            fingerprints
                .iter()
                .map(CommandFingerprint::to_json)
                .collect(),
        ),
    );
    object.set(
        "recoveryPairs",
        JsValue::Array(
            derive_recovery_pairs(&input.trace.command_fingerprints)
                .iter()
                .map(|pair| {
                    let mut entry = JsObject::new();
                    entry.set("failed", JsValue::from(pair.failed.as_str()));
                    entry.set("recovered", JsValue::from(pair.recovered.as_str()));
                    JsValue::Object(entry)
                })
                .collect(),
        ),
    );
    let signatures = input.trace.error_signatures.as_slice();
    let signatures = if signatures.len() > 8 {
        &signatures[signatures.len() - 8..]
    } else {
        signatures
    };
    object.set(
        "errorSignatures",
        JsValue::Array(
            signatures
                .iter()
                .map(|text| JsValue::from(text.as_str()))
                .collect(),
        ),
    );
    object.set(
        "recalledIds",
        JsValue::Array(
            input
                .recalled_ids
                .iter()
                .map(|id| JsValue::from(id.as_str()))
                .collect(),
        ),
    );
    object.set(
        "skillReads",
        JsValue::Array(
            input
                .trace
                .skill_reads
                .iter()
                .map(|text| JsValue::from(text.as_str()))
                .collect(),
        ),
    );
    object.set("userCorrected", JsValue::Bool(input.user_corrected));
    object.set(
        "implicitScore",
        JsValue::Number(compute_implicit_score(
            input.status,
            input.trace.tool_errors,
            input.user_corrected,
        )),
    );
    object.set("holdout", JsValue::Bool(input.holdout));
    JsValue::Object(object)
}

/// 学习根下的技能目录判断（纯字符串，不读盘）。
pub fn looks_like_learned_skill_path(file_path: &str) -> bool {
    file_path
        .replace('\\', "/")
        .contains("/.meowcode/learning/skills/")
}

/// `path.relative(root, target)`，失败时回退到 target。
pub fn short_path(root: &Path, target: &Path) -> String {
    match target.strip_prefix(root) {
        Ok(relative)
            if !relative.as_os_str().is_empty()
                && relative
                    .components()
                    .next()
                    .is_none_or(|component| component != std::path::Component::ParentDir) =>
        {
            let mut relative_path = std::path::PathBuf::new();
            for component in relative.components() {
                relative_path.push(component);
            }
            relative_path.to_string_lossy().into_owned()
        }
        _ => target.to_string_lossy().into_owned(),
    }
}

fn slice_text(text: &str, max: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().take(max).collect();
    String::from_utf16_lossy(&units)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn js_whitespace_split_keeps_empty_edges() {
        assert_eq!(split_js_space(""), vec![""]);
        assert_eq!(split_js_space("a  b"), vec!["a", "b"]);
        assert_eq!(split_js_space(" a "), vec!["", "a", ""]);
        assert_eq!(split_js_space("\u{feff}a"), vec!["", "a"]);
    }

    #[test]
    fn holdout_is_deterministic() {
        assert_eq!(hash_session_turn("s1", 3.0), hash_session_turn("s1", 3.0));
        assert_eq!(
            is_control_group_holdout("s1", 3.0),
            is_control_group_holdout("s1", 3.0)
        );
    }

    #[test]
    fn skill_paths_use_both_separators() {
        assert_eq!(
            skill_name_from_path("D:/p/.meowcode/learning/skills/release/SKILL.md"),
            Some("release".to_owned())
        );
        assert_eq!(
            skill_name_from_path("D:\\p\\.meowcode\\learning\\skills\\release\\SKILL.md"),
            Some("release".to_owned())
        );
    }
}
