//! 子 Agent 结果契约（对齐 `src/agent/child-result.ts`，Node 是唯一事实来源）。
//!
//! # 契约
//!
//! - 录制：`node scripts/rust-child-result-contract.mjs record`
//!   → `meowcode-rs/fixtures/child-result/child-result-contract.json`
//!   （每个函数的返回值以 `JSON.stringify` **原文**入档）；
//! - Rust 侧：`tests/child_result.rs` 逐字节比对，失败时报首个差异位置与前后文；
//! - `node scripts/rust-child-result-contract.mjs check` 只比 Node 与录制。
//!
//! # fail-closed 的两层含义
//!
//! 1. 缺块 / 解析失败 = 无效，不再默认「completed + valid」——没交契约就是没交证据；
//! 2. 每个门禁角色都有必须存在的证据字段（implementer 文件改动、verifier 命令、
//!    评审类角色 checked 清单、juror verdict），缺一项即 invalid。
//!
//! # 与 Node 对齐的三处口径（改错任何一处都会字节漂移）
//!
//! - **空白集合**：Node 的 `String.prototype.trim` 与正则 `\s` 用的是
//!   WhiteSpace ∪ LineTerminator——含 `U+FEFF`，**不含** `U+0085`；Rust 的
//!   `char::is_whitespace` 恰好相反（White_Space 属性含 `U+0085`、不含 `U+FEFF`），
//!   所以这里自己判空白（[`is_js_whitespace`]）。
//! - **截断按 UTF-16 码元**：`String.prototype.slice(0, n)` 数的是 UTF-16 码元，
//!   不是字节也不是 `char`（[`slice_utf16`]）。
//! - **大小写折叠只做 ASCII**：Node 的 `toLowerCase` / `toUpperCase` 是全 Unicode 映射，
//!   `ſ`（→ s）、`ı`（→ I）、`K`（→ k）、`ß`（→ SS）会折到 ASCII 上；这里不复刻，
//!   status / severity / verdict 只接受 ASCII 的大小写变体。矩阵里也没有这类输入。
//!
//! 另有一处**已知偏差**：截断边界正好切在代理对中间时，Node 留下孤立的高位代理
//! （`JSON.stringify` 输出 `\udXXX`），Rust 的 `String` 无法承载孤立代理，这里整个字符丢弃。
//! 录制矩阵里的长字符串都落在字符边界上，不触发这一分支。

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::node_json::parse_json_like_node;
use crate::roles::AgentRole;

/// `CHILD_RESULT_CONTRACT`：角色系统提示词末尾附加的结果契约文本。
///
/// 逐字节常量已经在 [`crate::prompts`] 里（角色提示词拼的就是它，契约测试也在比），
/// 这里只做再导出，避免同一段文本抄两份后漂移。
pub use crate::prompts::CHILD_RESULT_CONTRACT;

/// `CHILD_RESULT_ROLES`：受契约约束的角色（顺序 = Node `Set` 的插入序）。
pub const CHILD_RESULT_ROLES: [AgentRole; 9] = [
    AgentRole::Implementer,
    AgentRole::Reviewer,
    AgentRole::Verifier,
    AgentRole::Scoper,
    AgentRole::DepthProber,
    AgentRole::FreshVerifier,
    AgentRole::Juror,
    AgentRole::Sweeper,
    AgentRole::GoalChecker,
];

/// `EVIDENCE_ROLES`：必须给出 checked 清单（「我亲手打开过什么」）的评审类角色。
pub const EVIDENCE_ROLES: [AgentRole; 6] = [
    AgentRole::Reviewer,
    AgentRole::Scoper,
    AgentRole::DepthProber,
    AgentRole::Sweeper,
    AgentRole::GoalChecker,
    AgentRole::Juror,
];

/// `CHILD_RESULT_ROLES.has(role)`。
pub fn is_child_result_role(role: AgentRole) -> bool {
    CHILD_RESULT_ROLES.contains(&role)
}

/// `EVIDENCE_ROLES.has(role)`。
pub fn is_evidence_role(role: AgentRole) -> bool {
    EVIDENCE_ROLES.contains(&role)
}

/// `ChildResultStatus`：归一化后只剩三态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChildResultStatus {
    Completed,
    Failed,
    Blocked,
}

impl ChildResultStatus {
    /// 序列化用的字面量。
    pub fn as_str(self) -> &'static str {
        match self {
            ChildResultStatus::Completed => "completed",
            ChildResultStatus::Failed => "failed",
            ChildResultStatus::Blocked => "blocked",
        }
    }
}

/// `ChildVerdict`：juror 的终审结论；缺省一律按 FAIL 处理（default-FAIL）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum ChildVerdict {
    Pass,
    Fail,
}

impl ChildVerdict {
    /// 序列化用的字面量。
    pub fn as_str(self) -> &'static str {
        match self {
            ChildVerdict::Pass => "PASS",
            ChildVerdict::Fail => "FAIL",
        }
    }
}

/// `ChildFinding["severity"]`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChildSeverity {
    Critical,
    Major,
    Minor,
}

impl ChildSeverity {
    /// 序列化用的字面量。
    pub fn as_str(self) -> &'static str {
        match self {
            ChildSeverity::Critical => "critical",
            ChildSeverity::Major => "major",
            ChildSeverity::Minor => "minor",
        }
    }
}

/// `ChildFinding`：字段顺序 = Node 对象字面量序（severity → message → location）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChildFinding {
    pub severity: ChildSeverity,
    pub message: String,
    /// 空字符串 / 非字符串时整键省略（Node 的 `...(location ? { location } : {})`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
}

/// 宿主观测到的一条命令（`{ argv, exitCode }`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildCommand {
    pub argv: String,
    pub exit_code: i64,
}

/// `ChildResult`：字段顺序即序列化键序（Node 的键序是契约的一部分）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChildResult {
    pub status: ChildResultStatus,
    pub summary: String,
    pub findings: Vec<ChildFinding>,
    /// 模型自述「我实际打开过什么」；评审类角色的必填证据。
    pub checked: Vec<String>,
    /// juror 专用：PASS / FAIL；其余角色忽略（整键省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<ChildVerdict>,
    /// 宿主观测 ground truth（`merge_host_observations` 覆盖模型自述）。
    pub files_changed: Vec<String>,
    pub commands: Vec<ChildCommand>,
    /// 报告里没有可解析的契约 JSON 块：契约角色一律判无效。
    pub block_missing: bool,
    /// fail-closed 校验结果；invalid 时 `invalid_reason` 给出机器可读原因。
    pub valid: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub invalid_reason: Option<String>,
}

/// `mergeHostObservations` 的第二个参数：宿主自己观测到的事实。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostObservations {
    pub files_changed: Vec<String>,
    pub commands: Vec<ChildCommand>,
}

/// `buildChildResult` 的入参。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BuildChildResultInput {
    pub role: AgentRole,
    pub report: String,
    pub turn_status: String,
    /// `??` 语义：只有缺省 / null 才回落到 `report`，空字符串不会。
    #[serde(default)]
    pub error_message: Option<String>,
    pub observations: HostObservations,
}

// ---------------------------------------------------------------------------
// 与 JS 对齐的基础件
// ---------------------------------------------------------------------------

/// Node 的 WhiteSpace ∪ LineTerminator（`trim` 与正则 `\s` 共用）。
///
/// 刻意不用 `char::is_whitespace`：后者是 Unicode White_Space 属性，含 `U+0085`、
/// 不含 `U+FEFF`，与 JS 正好各差一个字符。
fn is_js_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\u{0009}'
            | '\u{000A}'
            | '\u{000B}'
            | '\u{000C}'
            | '\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{FEFF}'
            | '\u{1680}'
            | '\u{2000}'
            ..='\u{200A}' | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}' | '\u{3000}'
    )
}

/// `String.prototype.trim`。
fn trim_js(text: &str) -> &str {
    text.trim_matches(is_js_whitespace)
}

/// `text.slice(0, limit)`：按 UTF-16 码元截断。
///
/// 边界落在代理对中间时整个字符丢弃（Node 会留下孤立高位代理，Rust 的 `String`
/// 装不下）——见模块文档的「已知偏差」。
fn slice_utf16(text: &str, limit: usize) -> String {
    let mut units = 0usize;
    let mut end = text.len();
    for (offset, ch) in text.char_indices() {
        let next = units + ch.len_utf16();
        if next > limit {
            end = offset;
            break;
        }
        units = next;
        end = offset + ch.len_utf8();
    }
    text[..end].to_string()
}

/// 从 `from` 起找第一个 ASCII 大小写不敏感的 `needle`（`needle` 必须是小写 ASCII）。
///
/// 正则的 `i` 标志对 ASCII 模式字符只做 ASCII 折叠（规范化的 Canonicalize 对
/// 非 ASCII → ASCII 的折叠直接放弃），所以这里用 `to_ascii_lowercase` 就等价。
fn find_ascii_case_insensitive(haystack: &str, needle: &str, from: usize) -> Option<usize> {
    let bytes = haystack.as_bytes();
    let needle = needle.as_bytes();
    let last = bytes.len().checked_sub(needle.len())?;
    (from..=last).find(|&index| {
        bytes[index..index + needle.len()]
            .iter()
            .zip(needle)
            .all(|(actual, expected)| actual.to_ascii_lowercase() == *expected)
    })
}

/// `extractJsonBlock`：取**最后一个** ```` ```json ```` 围栏块（内容 trim）；找不到回 `None`。
///
/// 手写扫描而不是引正则：语义只有三条，但每条都要和 `matchAll` 对齐——
/// 1. 从左到右、不重叠：一次匹配吃掉开标签到收尾的 ```，中间出现的开标签不再参与匹配；
/// 2. 开标签后贪心吃掉全部空白，捕获组从这里开始，懒匹配到**下一个** ``` 为止；
/// 3. 某个开标签后面已经没有 ``` 时，后面任何开标签都不可能再匹配（收尾围栏只能更靠后），
///    所以直接收工。
fn extract_json_block(text: &str) -> Option<String> {
    const OPEN: &str = "```json";
    const FENCE: &str = "```";

    let mut scan = 0usize;
    let mut last: Option<String> = None;
    while let Some(open) = find_ascii_case_insensitive(text, OPEN, scan) {
        let mut content_start = open + OPEN.len();
        while let Some(ch) = text[content_start..].chars().next() {
            if !is_js_whitespace(ch) {
                break;
            }
            content_start += ch.len_utf8();
        }
        let close = content_start + text[content_start..].find(FENCE)?;
        last = Some(trim_js(&text[content_start..close]).to_string());
        scan = close + FENCE.len();
    }
    last
}

/// `normalizeStatus`：非字符串一律 `failed`。
fn normalize_status(value: Option<&Value>) -> ChildResultStatus {
    let text = value
        .and_then(Value::as_str)
        .map(|raw| trim_js(raw).to_ascii_lowercase())
        .unwrap_or_default();
    match text.as_str() {
        "completed" | "done" | "success" | "succeeded" | "passed" | "ok" => {
            ChildResultStatus::Completed
        }
        "blocked" | "block" | "stuck" | "interrupted" => ChildResultStatus::Blocked,
        _ => ChildResultStatus::Failed,
    }
}

/// `normalizeSeverity`：只认 critical / major，其余一律 minor。
fn normalize_severity(value: Option<&Value>) -> ChildSeverity {
    let text = value
        .and_then(Value::as_str)
        .map(|raw| trim_js(raw).to_ascii_lowercase())
        .unwrap_or_default();
    match text.as_str() {
        "critical" => ChildSeverity::Critical,
        "major" => ChildSeverity::Major,
        _ => ChildSeverity::Minor,
    }
}

/// `normalizeVerdict`：trim + 大写，只认 PASS / FAIL。
fn normalize_verdict(value: Option<&Value>) -> Option<ChildVerdict> {
    let text = value
        .and_then(Value::as_str)
        .map(|raw| trim_js(raw).to_ascii_uppercase())
        .unwrap_or_default();
    match text.as_str() {
        "PASS" => Some(ChildVerdict::Pass),
        "FAIL" => Some(ChildVerdict::Fail),
        _ => None,
    }
}

/// `normalizeFindings`：数组取前 20 条**原始**条目，message 非空才留。
///
/// `raw ?? {}` + `item.message` 的属性读取，对非对象（数字 / 字符串 / 数组 / null）
/// 一律读成 `undefined`，所以只有对象条目可能留下。
fn normalize_findings(value: Option<&Value>) -> Vec<ChildFinding> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    let mut findings = Vec::new();
    for raw in items.iter().take(20) {
        let Some(message) = raw.get("message").and_then(Value::as_str) else {
            continue;
        };
        let message = trim_js(message);
        if message.is_empty() {
            continue;
        }
        let location = raw
            .get("location")
            .and_then(Value::as_str)
            .map(trim_js)
            .filter(|location| !location.is_empty());
        findings.push(ChildFinding {
            severity: normalize_severity(raw.get("severity")),
            message: slice_utf16(message, 400),
            location: location.map(|location| slice_utf16(location, 200)),
        });
    }
    findings
}

/// `normalizeChecked`：只保留非空字符串，去重（保首次顺序），限 20 条 / 每条 200 字符。
///
/// 上限作用于**原始**条目，去重键是**截断后**的内容——先截断再进 `Set`。
fn normalize_checked(value: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(items)) = value else {
        return Vec::new();
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for raw in items.iter().take(20) {
        let Some(text) = raw.as_str() else {
            continue;
        };
        let text = trim_js(text);
        if text.is_empty() {
            continue;
        }
        let item = slice_utf16(text, 200);
        if !seen.insert(item.clone()) {
            continue;
        }
        out.push(item);
    }
    out
}

// ---------------------------------------------------------------------------
// 导出函数
// ---------------------------------------------------------------------------

/// 宽容归一化子代理最终报告：解析末尾 JSON 块。
///
/// 缺块 / 解析失败 / 非对象时保留全文摘要但标记 `block_missing`，
/// 由 [`validate_child_result`] 判无效——归一化不替模型补证据。
pub fn normalize_child_result(report: &str) -> ChildResult {
    let fallback_summary = slice_utf16(trim_js(report), 600);
    let fallback = ChildResult {
        status: ChildResultStatus::Completed,
        summary: fallback_summary.clone(),
        findings: Vec::new(),
        checked: Vec::new(),
        verdict: None,
        files_changed: Vec::new(),
        commands: Vec::new(),
        block_missing: true,
        valid: true,
        invalid_reason: None,
    };

    // `if (!block) return fallback`：块内容 trim 后为空串同样算没交契约。
    let Some(block) = extract_json_block(report) else {
        return fallback;
    };
    if block.is_empty() {
        return fallback;
    }
    // `JSON.parse` 的宽松等价物（`1e400` 这类溢出字面量 Node 不报错）。
    let Some(Value::Object(parsed)) = parse_json_like_node(&block) else {
        return fallback;
    };

    let summary = match parsed.get("summary") {
        Some(Value::String(text)) if !trim_js(text).is_empty() => slice_utf16(trim_js(text), 600),
        _ => fallback_summary,
    };
    let verdict = normalize_verdict(parsed.get("verdict"));
    let status = normalize_status(parsed.get("status"));
    ChildResult {
        // verdict=FAIL 与 status=completed 自相矛盾：终审说 FAIL 就是没通过
        status: if verdict == Some(ChildVerdict::Fail) && status == ChildResultStatus::Completed {
            ChildResultStatus::Failed
        } else {
            status
        },
        summary,
        findings: normalize_findings(parsed.get("findings")),
        checked: normalize_checked(parsed.get("checked")),
        verdict,
        files_changed: Vec::new(),
        commands: Vec::new(),
        block_missing: false,
        valid: true,
        invalid_reason: None,
    }
}

/// 用宿主观测事实覆盖模型自述的 `files_changed` / `commands`。
pub fn merge_host_observations(
    result: &ChildResult,
    observations: &HostObservations,
) -> ChildResult {
    // `[...new Set(...)]`：按内容去重并保留首次出现顺序，所以不用 `sort` / `dedup`。
    let mut seen: HashSet<&str> = HashSet::new();
    let files_changed: Vec<String> = observations
        .files_changed
        .iter()
        .filter(|file| seen.insert(file.as_str()))
        .cloned()
        .collect();
    let commands = observations
        .commands
        .iter()
        .map(|command| ChildCommand {
            argv: slice_utf16(&command.argv, 300),
            exit_code: command.exit_code,
        })
        .collect();
    ChildResult {
        files_changed,
        commands,
        ..result.clone()
    }
}

/// fail-closed 校验：宣称完成但宿主 / 报告里观测不到对应证据即判无效。
///
/// - 契约角色缺 JSON 块 → 无效（没交契约就是没交证据）
/// - 任何 completed 必须有非空 summary
/// - implementer completed 必须观测到文件改动
/// - verifier / fresh-verifier completed 必须观测到执行过命令
/// - 评审类角色 completed 必须给出非空 checked（亲手打开过的证据）
/// - juror 必须给出 verdict；缺省即 FAIL，FAIL 不能算 completed
/// - reviewer failed 必须带 findings
pub fn validate_child_result(role: AgentRole, result: &ChildResult) -> ChildResult {
    let invalid = |reason: &str| ChildResult {
        valid: false,
        invalid_reason: Some(reason.to_string()),
        ..result.clone()
    };

    if result.block_missing {
        return invalid("MISSING_RESULT_BLOCK");
    }
    if result.status != ChildResultStatus::Completed {
        if role == AgentRole::Reviewer
            && result.status == ChildResultStatus::Failed
            && result.findings.is_empty()
        {
            return invalid("REVIEW_FAILED_WITHOUT_FINDINGS");
        }
        return result.clone();
    }
    if trim_js(&result.summary).is_empty() {
        return invalid("EMPTY_SUMMARY");
    }
    if role == AgentRole::Implementer && result.files_changed.is_empty() {
        return invalid("IMPLEMENTER_COMPLETED_WITHOUT_FILE_CHANGES");
    }
    if matches!(role, AgentRole::Verifier | AgentRole::FreshVerifier) && result.commands.is_empty()
    {
        return invalid("VERIFIER_COMPLETED_WITHOUT_COMMANDS");
    }
    if role == AgentRole::Juror {
        match result.verdict {
            None => return invalid("JUROR_MISSING_VERDICT"),
            Some(ChildVerdict::Fail) => return invalid("JUROR_FAILED_CANNOT_COMPLETE"),
            Some(ChildVerdict::Pass) => {}
        }
    }
    if is_evidence_role(role) && result.checked.is_empty() {
        return invalid("COMPLETED_WITHOUT_CHECKED_EVIDENCE");
    }
    result.clone()
}

/// 完整流水线（宿主在子代理结算时调用）：
/// 回合状态映射 → 报告归一化 → 宿主观测合并 → fail-closed 校验。
///
/// 非契约角色的输出原样丢弃（返回 `None`），父级只看自由文本报告。
pub fn build_child_result(input: &BuildChildResultInput) -> Option<ChildResult> {
    if !is_child_result_role(input.role) {
        return None;
    }

    let result = if input.turn_status == "completed" {
        normalize_child_result(&input.report)
    } else if input.turn_status == "aborted" || input.turn_status == "interrupted" {
        // `x || "aborted before finishing"`：截断后为空串才回落固定文案。
        let summary = slice_utf16(trim_js(&input.report), 600);
        ChildResult {
            status: ChildResultStatus::Blocked,
            summary: if summary.is_empty() {
                "aborted before finishing".to_string()
            } else {
                summary
            },
            findings: Vec::new(),
            checked: Vec::new(),
            verdict: None,
            files_changed: Vec::new(),
            commands: Vec::new(),
            block_missing: false,
            valid: true,
            invalid_reason: None,
        }
    } else {
        // `errorMessage ?? report`：只有缺省 / null 才回落，空字符串不会。
        let source = input.error_message.as_deref().unwrap_or(&input.report);
        let summary = slice_utf16(trim_js(source), 600);
        ChildResult {
            status: ChildResultStatus::Failed,
            summary: if summary.is_empty() {
                "failed".to_string()
            } else {
                summary
            },
            findings: Vec::new(),
            checked: Vec::new(),
            verdict: None,
            files_changed: Vec::new(),
            commands: Vec::new(),
            block_missing: false,
            valid: true,
            invalid_reason: None,
        }
    };

    let merged = merge_host_observations(&result, &input.observations);
    Some(validate_child_result(input.role, &merged))
}

/// 给父级模型的工具结果文本：紧凑 JSON 块，宿主已校验。
///
/// payload 的键序与 Node 的对象字面量一致：status、valid、[invalidReason]、[verdict]、
/// summary、[checked]、[filesChanged]、[commands]、[findings]——空数组 / 空串整键省略。
pub fn render_child_result(result: &ChildResult) -> String {
    let mut payload = Map::new();
    payload.insert("status".to_string(), json!(result.status.as_str()));
    payload.insert("valid".to_string(), json!(result.valid));
    if let Some(reason) = result
        .invalid_reason
        .as_deref()
        .filter(|reason| !reason.is_empty())
    {
        payload.insert("invalidReason".to_string(), json!(reason));
    }
    if let Some(verdict) = result.verdict {
        payload.insert("verdict".to_string(), json!(verdict.as_str()));
    }
    payload.insert("summary".to_string(), json!(result.summary));
    if !result.checked.is_empty() {
        payload.insert("checked".to_string(), json!(result.checked));
    }
    if !result.files_changed.is_empty() {
        payload.insert("filesChanged".to_string(), json!(result.files_changed));
    }
    if !result.commands.is_empty() {
        // 重新映射成 `{ argv, exitCode }`：Node 在这里重建对象，丢掉命令上的其它键。
        let commands: Vec<Value> = result
            .commands
            .iter()
            .map(|command| {
                let mut entry = Map::new();
                entry.insert("argv".to_string(), json!(command.argv));
                entry.insert("exitCode".to_string(), json!(command.exit_code));
                Value::Object(entry)
            })
            .collect();
        payload.insert("commands".to_string(), Value::Array(commands));
    }
    if !result.findings.is_empty() {
        payload.insert(
            "findings".to_string(),
            serde_json::to_value(&result.findings).expect("findings serialize"),
        );
    }
    let body = serde_json::to_string(&Value::Object(payload)).expect("payload serializes");
    format!("Child result (host-verified):\n```json\n{body}\n```")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trim_matches_js_whitespace_set() {
        // JS 会 trim U+FEFF，但不会 trim U+0085；Rust 的 is_whitespace 恰好相反。
        assert_eq!(trim_js("\u{FEFF} x \u{FEFF}"), "x");
        assert_eq!(trim_js("\u{0085}x\u{0085}"), "\u{0085}x\u{0085}");
        assert_eq!(trim_js("\u{00A0}\u{3000}x"), "x");
    }

    #[test]
    fn slice_counts_utf16_code_units() {
        assert_eq!(slice_utf16("abcdef", 3), "abc");
        assert_eq!(slice_utf16("abcdef", 99), "abcdef");
        // 300 个 emoji = 600 码元，正好落在字符边界。
        assert_eq!(
            slice_utf16(&"\u{1F600}".repeat(400), 600)
                .encode_utf16()
                .count(),
            600
        );
        // 切在代理对中间：丢弃整个字符（Node 会留下孤立高位代理）。
        assert_eq!(slice_utf16("\u{1F600}", 1), "");
    }

    #[test]
    fn extract_takes_the_last_fence() {
        assert_eq!(extract_json_block("no fence here"), None);
        assert_eq!(
            extract_json_block("```json\n{\"a\":1}\n```\n```JSON\n{\"b\":2}\n```").as_deref(),
            Some("{\"b\":2}")
        );
        // 开标签落在上一段捕获里：matchAll 不重叠，只有一段（且解析必然失败）。
        assert_eq!(
            extract_json_block("```json {a} ```json {b} ```").as_deref(),
            Some("{a}")
        );
        // 没有收尾围栏 = 没有匹配。
        assert_eq!(extract_json_block("```json\n{}"), None);
    }

    #[test]
    fn normalize_keeps_fallback_when_block_is_missing() {
        let result = normalize_child_result("plain prose");
        assert!(result.block_missing);
        assert_eq!(result.status, ChildResultStatus::Completed);
        assert_eq!(result.summary, "plain prose");
    }
}
