//! 循环护栏：回合级 token 预算 + 交替循环检测，以及执行前的同参硬阻断。
//!
//! `loop-guard` 只抓「连续且参数与输出逐字节相同」的调用；模型在
//! `grep A` / `read_file B` 之间来回横跳永远不触发。`TurnBudget` 的窗口按
//! 「签名在最近 N 次只读调用里出现几次」判定，任何写类工具介入都清空窗口
//! （写之后重读同一文件是合法流程）。
//!
//! 不设轮次上限：轮次本身不产生额外开销，跑多少轮由任务和模型决定；
//! 跑飞由交替循环检测兜底。逐字节对齐 `src/agent/turn-budget.ts` 与
//! `src/agent/loop-guard.ts`。

use std::collections::HashMap;

use serde_json::{Map, Value};

/// 交替循环窗口：只看最近这么多次只读调用。
pub const ALTERNATING_WINDOW: usize = 12;

/// 缓存命中的输入按这个权重计入预算（与计费同口径：命中部分约 1/10 价）。
pub const CACHE_READ_WEIGHT: f64 = 0.1;

/// 同一签名在窗口内出现 3 次起提醒，重复再多也只提醒、不拦截。
pub const ALTERNATING_REPEAT_REMIND: usize = 3;

pub const TURN_TOKEN_LIMIT_NOTE: &str = "[meowcode] Turn stopped: this turn exceeded its token budget (roughly three context windows of billed input plus output). Nothing further was executed. Report what is done and what remains, then continue in a new message.";

/// 连续同参同输出的分级提醒阈值（3/5/8），8 次之后开始硬阻断。
pub const LOOP_REMIND_AT: usize = 3;
pub const LOOP_WARN_AT: usize = 5;
pub const LOOP_STRONG_REMIND_AT: usize = 8;

/// 跨回合结果去重的有效期（回合数）与索引上限。
pub const RESULT_DEDUPE_TURNS: i64 = 6;
pub const MAX_RESULT_INDEX: usize = 128;

/// 部分覆盖时，覆盖率达到这个比例才值得只回未覆盖段。
pub const MIN_PARTIAL_COVERAGE: f64 = 0.5;

const LOOP_REMINDER_3: &str = "[meowcode] Note: this exact call (same tool and arguments) has already returned an identical result 3 times in a row. The output is deterministic — repeating it adds nothing. Change the arguments or move on.";
const LOOP_REMINDER_5: &str = "[meowcode] Warning: 5th identical call in a row with identical output. You are in a loop. Use a different tool, different arguments, or summarize what you have and continue the task.";
const LOOP_REMINDER_8: &str = "[meowcode] Warning: this exact call has returned identical output 8+ times in a row. Nothing new can come from repeating it. Change the arguments (different offset/pattern/path), take a different approach, or summarize what you have.";

pub fn alternating_reminder(tool: &str, count: usize) -> String {
    format!(
        "[meowcode] Warning: {tool} has been called with identical arguments {count} times this turn, with no file change in between. The output cannot have changed. Use different arguments, or summarize what you have and move on."
    )
}

/// 硬阻断文案：改参数即自然解除（换键重新计数）。
pub fn loop_block_message(tool: &str) -> String {
    format!(
        "[meowcode] Blocked: {tool} has been called with these exact arguments {LOOP_STRONG_REMIND_AT} times in a row, each returning an identical result. Executing it again adds nothing. Change the arguments, use a different tool, or report the wait in your reply instead of re-calling."
    )
}

/// 稳定 JSON 序列化：键排序后拼接，避免模型换键序导致判重失效。
pub fn stable_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(true) => "true".to_owned(),
        Value::Bool(false) => "false".to_owned(),
        Value::Number(number) => meow_events::js_number_text(number.as_f64().unwrap_or(f64::NAN)),
        Value::String(text) => quote(text),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(stable_json).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(object) => stable_object(object),
    }
}

fn stable_object(object: &Map<String, Value>) -> String {
    let mut keys: Vec<&String> = object.keys().collect();
    keys.sort();
    let parts: Vec<String> = keys
        .into_iter()
        .map(|key| format!("{}:{}", quote(key), stable_json(&object[key])))
        .collect();
    format!("{{{}}}", parts.join(","))
}

/// `JSON.stringify` 的字符串外壳：控制字符转义、其余原样，不做 ASCII 化。
fn quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 稳定序列化工具参数：键排序后拼接，换键序不算新签名。
fn stable_args(raw: &str) -> String {
    let text = if raw.is_empty() { "{}" } else { raw };
    match serde_json::from_str::<Value>(text) {
        Ok(value) => stable_json(&value),
        Err(_) => raw.trim().to_owned(),
    }
}

/// 工具调用的稳定签名：同工具同参数 = 同签名。
pub fn call_signature(tool: &str, raw_args: &str) -> String {
    format!("{tool}:{}", stable_args(raw_args))
}

/// FNV-1a 指纹：循环状态里不存全文，只存 32 位哈希（按 UTF-16 码元）。
pub fn output_fingerprint(text: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for unit in text.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{hash:x}")
}

/// 一轮用量（缺省字段按 0）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct TokenUsage {
    pub input_tokens: f64,
    pub output_tokens: f64,
    pub cache_read_tokens: f64,
}

impl TokenUsage {
    pub fn new(input_tokens: f64, output_tokens: f64, cache_read_tokens: f64) -> Self {
        TokenUsage {
            input_tokens,
            output_tokens,
            cache_read_tokens,
        }
    }
}

/// 回合级预算：可选 token 上限 + 交替循环检测。
#[derive(Debug, Clone)]
pub struct TurnBudget {
    tokens: f64,
    /// 最近若干次「只读」调用签名；写类调用会清空它
    window: Vec<String>,
    max_tokens: Option<f64>,
}

impl Default for TurnBudget {
    fn default() -> Self {
        TurnBudget::new(None)
    }
}

impl TurnBudget {
    pub fn new(max_tokens: Option<f64>) -> Self {
        let max_tokens = match max_tokens {
            Some(value) if value.is_finite() && value > 0.0 => Some(value.floor()),
            _ => None,
        };
        TurnBudget {
            tokens: 0.0,
            window: Vec::new(),
            max_tokens,
        }
    }

    pub fn used_tokens(&self) -> f64 {
        self.tokens
    }

    /// 轮首判定：只有显式配置的 token 上限会硬停，轮次本身不设限。
    pub fn begin_round(&self) -> Option<&'static str> {
        match self.max_tokens {
            Some(max_tokens) if self.tokens >= max_tokens => Some(TURN_TOKEN_LIMIT_NOTE),
            _ => None,
        }
    }

    /// 记账本轮用量（输入 + 输出），缓存命中的输入按计费当量折算。
    pub fn record_usage(&mut self, usage: Option<TokenUsage>) {
        let Some(usage) = usage else { return };
        if usage.output_tokens.is_finite() {
            self.tokens += usage.output_tokens.max(0.0);
        }
        let input = usage.input_tokens;
        if !input.is_finite() || input <= 0.0 {
            return;
        }
        // 各协议对 inputTokens 是否含缓存命中不一致，统一按「总量 - 命中」拆；
        // clamp 兜住「命中数大于总量」的异常上报，宁可少折不倒扣。
        let raw_cache_read = if usage.cache_read_tokens.is_finite() {
            usage.cache_read_tokens
        } else {
            0.0
        };
        let cache_read = raw_cache_read.max(0.0).min(input.max(0.0));
        self.tokens += (input - cache_read) + cache_read * CACHE_READ_WEIGHT;
    }

    /// 上下文被收缩/压缩之后回血：账降到当前上下文的规模，只降不升。
    pub fn rebase(&mut self, used_tokens: f64) {
        if !used_tokens.is_finite() || used_tokens < 0.0 {
            return;
        }
        if used_tokens < self.tokens {
            self.tokens = used_tokens.floor();
        }
    }

    /// 登记一次工具调用；`mutating` 表示可能有副作用（写类、命令、子 Agent）。
    pub fn observe_call(&mut self, signature: &str, mutating: bool) -> Option<String> {
        if mutating {
            self.window.clear();
            return None;
        }
        // 连续相同调用交给 loop-guard（按 3/5/8 分级，还会比对输出指纹）。
        // 这里只管「A/B 来回横跳」：紧邻重复不计数，否则两条检测会互相抢功。
        if self.window.last().map(String::as_str) == Some(signature) {
            return None;
        }
        self.window.push(signature.to_owned());
        if self.window.len() > ALTERNATING_WINDOW {
            let drop = self.window.len() - ALTERNATING_WINDOW;
            self.window.drain(..drop);
        }
        let count = self.window.iter().filter(|item| *item == signature).count();
        let tool = match signature.find(':') {
            Some(index) => &signature[..index],
            None => "",
        };
        if count >= ALTERNATING_REPEAT_REMIND {
            return Some(alternating_reminder(tool, count));
        }
        None
    }
}

#[derive(Debug, Clone)]
struct LoopState {
    key: String,
    output_hash: String,
    count: usize,
}

#[derive(Debug, Clone)]
struct ResultEntry {
    hash: String,
    turn: i64,
    call_id: String,
    length: usize,
}

/// 循环守卫：按会话判重「参数完全相同 且 输出逐字节相同」的连续调用。
#[derive(Debug, Clone, Default)]
pub struct LoopGuard {
    states: HashMap<String, LoopState>,
    results: HashMap<String, ResultEntry>,
    /// 回合序号：由 reset 推进，用于「跨回合」判定的时间基准。
    turn_seq: i64,
}

impl LoopGuard {
    pub fn new() -> Self {
        LoopGuard::default()
    }

    /// 会话切换/进程内状态回收时清空结果索引。
    pub fn clear_read_versions(&mut self) {
        self.results.clear();
    }

    /// 每回合开始时清空循环检测状态：跨回合的相同调用不算循环。
    pub fn reset(&mut self, session_id: &str) {
        self.states.remove(session_id);
        self.turn_seq += 1;
    }

    pub fn turn_seq(&self) -> i64 {
        self.turn_seq
    }

    /// 执行后登记：参数键与输出指纹都相同才累计。返回要附加到工具结果的提醒
    /// （未达阈值返回空串）。占位符/错误结果同样计数 —— 反复同参数失败也是循环。
    pub fn note_result(
        &mut self,
        session_id: &str,
        tool: &str,
        input: &Value,
        output: &str,
    ) -> String {
        let key = format!("{tool}:{}", stable_json(input));
        let fingerprint = output_fingerprint(output);
        if let Some(state) = self.states.get_mut(session_id) {
            if state.key == key && state.output_hash == fingerprint {
                state.count += 1;
                return match state.count {
                    count if count >= LOOP_STRONG_REMIND_AT => LOOP_REMINDER_8.to_owned(),
                    count if count >= LOOP_WARN_AT => LOOP_REMINDER_5.to_owned(),
                    count if count >= LOOP_REMIND_AT => LOOP_REMINDER_3.to_owned(),
                    _ => String::new(),
                };
            }
        }
        self.states.insert(
            session_id.to_owned(),
            LoopState {
                key,
                output_hash: fingerprint,
                count: 1,
            },
        );
        String::new()
    }

    /// 执行前硬阻断检查：同参调用已连续拿到 ≥8 次相同输出后，下一次直接拦下。
    pub fn block_notice(&self, session_id: &str, tool: &str, input: &Value) -> Option<String> {
        let key = format!("{tool}:{}", stable_json(input));
        let state = self.states.get(session_id)?;
        if state.key == key && state.count >= LOOP_STRONG_REMIND_AT {
            return Some(loop_block_message(tool));
        }
        None
    }

    /// 跨回合结果去重：同工具、同参数、同输出指纹，且旧结果仍在上下文里可见时，
    /// 用一行占位替代整段结果。命中后不刷新时间窗口，避免「一直命中一直续命」。
    pub fn dedupe_repeated_result(
        &mut self,
        tool: &str,
        input: &Value,
        output: &str,
        call_id: &str,
        visible: &std::collections::HashSet<String>,
    ) -> Option<String> {
        if !DEDUPE_TOOLS.contains(&tool) {
            return None;
        }
        let key = format!("{tool}:{}", stable_json(input));
        let hash = output_fingerprint(output);
        if let Some(entry) = self.results.get(&key) {
            if entry.hash == hash
                && self.turn_seq - entry.turn <= RESULT_DEDUPE_TURNS
                && visible.contains(&entry.call_id)
            {
                return Some(format!(
                    "Identical to your {tool} result from an earlier turn (same arguments, {} chars, byte-for-byte identical). Nothing changed — reuse that result instead of repeating the call.",
                    entry.length
                ));
            }
        }
        self.results.remove(&key);
        self.results.insert(
            key.clone(),
            ResultEntry {
                hash,
                turn: self.turn_seq,
                call_id: call_id.to_owned(),
                length: output.encode_utf16().count(),
            },
        );
        while self.results.len() > MAX_RESULT_INDEX {
            let Some(oldest) = self.results.keys().next().cloned() else {
                break;
            };
            self.results.remove(&oldest);
        }
        None
    }
}

/// 只有「确定性、纯只读、结果体积可观」的工具参与跨回合去重。
const DEDUPE_TOOLS: [&str; 4] = ["list_dir", "glob", "grep", "read_many"];

/// 上下文里仍然「逐字可见」的工具结果 callId。
///
/// 被淘汰成占位符或被摘要替换的结果不能再作为「你之前读过」的依据。
pub fn visible_tool_call_ids(messages: &[Value]) -> std::collections::HashSet<String> {
    let mut visible = std::collections::HashSet::new();
    for message in messages {
        if message.get("role").and_then(Value::as_str) != Some("tool") {
            continue;
        }
        let Some(content) = message.get("content").and_then(Value::as_str) else {
            continue;
        };
        if content.is_empty() {
            continue;
        }
        if content.contains("output elided:") || content.starts_with("[summarized]") {
            continue;
        }
        if let Some(call_id) = message.get("tool_call_id").and_then(Value::as_str) {
            visible.insert(call_id.to_owned());
        }
    }
    visible
}
