//! 回合级预算（↔ `src/agent/turn-budget.ts`）。
//!
//! 可选 token 上限 + 交替循环检测。`loop-guard` 只抓「连续且参数与输出逐字节相同」的调用；
//! 模型在 `grep A` / `read_file B` 之间来回横跳永远不触发。这里的窗口按「签名在最近 N 次
//! 只读调用里出现几次」判定，任何写类工具介入都清空窗口（写之后重读同一文件是合法流程）。
//!
//! 不设轮次上限：轮次本身不产生额外开销，跑多少轮由任务和模型决定；跑飞由交替循环检测兜底。
//!
//! 记账口径要注意两处 JS 的真值写法：`Number(x ?? 0) || 0` 里 `||` 同时挡住 NaN 与 ±0，
//! `Math.max(0, …)` 再挡负数。少一层就会在「中转商回 0 缓存命中」「负数上报」这类
//! 异常数据上把预算算穿。

use serde_json::Value;

use meow_context::js;

use crate::stable::stable_args;

/// 交替循环窗口：只看最近这么多次只读调用。
pub const ALTERNATING_WINDOW: usize = 12;
/// 缓存命中的输入按这个权重计入预算（与计费同口径：命中部分约 1/10 价）。
///
/// 不折的后果很直观：预热过的长会话每轮 95%+ 输入都是缓存命中，按全量计的话预算烧得比
/// 账单快 5~10 倍，一次正常的二十轮任务就能把「三倍窗口」耗尽。
pub const CACHE_READ_WEIGHT: f64 = 0.1;
/// 同一签名在窗口内出现 3 次起提醒，重复再多也只提醒、不拦截。
pub const ALTERNATING_REPEAT_REMIND: usize = 3;

pub const TURN_TOKEN_LIMIT_NOTE: &str = "[meowcode] Turn stopped: this turn exceeded its token budget (roughly three context windows of billed input plus output). Nothing further was executed. Report what is done and what remains, then continue in a new message.";

/// 交替循环提醒文案（`count` 是窗口内的出现次数）。
pub fn alternating_reminder(tool: &str, count: f64) -> String {
    format!(
        "[meowcode] Warning: {tool} has been called with identical arguments {} times this turn, with no file change in between. The output cannot have changed. Use different arguments, or summarize what you have and move on.",
        js::number_to_string(count)
    )
}

/// 工具调用的稳定签名：同工具同参数 = 同签名。
pub fn call_signature(tool: &str, raw_args: &str) -> String {
    format!("{tool}:{}", stable_args(raw_args))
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
    /// `config.maxTokens`：只有有限正数才成为上限，其余（缺省 / null / 0 / 负数）都是「不设限」。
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
    ///
    /// `usage` 为 `null` / 缺省时整段跳过：没有用量的回合（工具调用被拒、请求失败）
    /// 不该凭空扣预算。
    pub fn record_usage(&mut self, usage: Option<&Value>) {
        let Some(usage) = usage else {
            return;
        };
        let object = usage.as_object();
        let input = usage_number(object, "inputTokens");
        let output = usage_number(object, "outputTokens");
        if output.is_finite() {
            self.tokens += js::max(0.0, output);
        }
        if !input.is_finite() || input <= 0.0 {
            return;
        }
        // 各协议对 inputTokens 是否含缓存命中不一致（anthropic 适配器折进去了，
        // chat completions 用 prompt_tokens 也含），统一按「总量 - 命中」拆：
        // clamp 兜住「命中数大于总量」的异常上报，宁可少折不倒扣。
        let raw_cache_read = usage_number(object, "cacheReadTokens");
        let cache_read = js::min(
            js::max(
                0.0,
                if raw_cache_read == 0.0 || raw_cache_read.is_nan() {
                    0.0
                } else {
                    raw_cache_read
                },
            ),
            js::max(0.0, input),
        );
        self.tokens += (input - cache_read) + cache_read * CACHE_READ_WEIGHT;
    }

    /// 上下文被收缩/压缩之后回血：账降到当前上下文的规模。
    ///
    /// 回合内的预算按「每轮重发整段历史」累计，压缩把历史折叠掉之后，那部分已经付过的
    /// token 不该继续压着新的一轮——否则越压越早停，压缩等于白做。只降不升：估算偏小时
    /// 不能凭空发额度。
    pub fn rebase(&mut self, used_tokens: f64) {
        if !used_tokens.is_finite() || used_tokens < 0.0 {
            return;
        }
        if used_tokens < self.tokens {
            self.tokens = used_tokens.floor();
        }
    }

    /// 登记一次工具调用。
    ///
    /// `mutating=true` 表示可能有副作用（写类、命令、子 Agent），立刻清空窗口：
    /// 改动之后的重复读取是合法流程，不该被当成循环。
    pub fn observe_call(&mut self, signature: &str, mutating: bool) -> Option<String> {
        if mutating {
            self.window.clear();
            return None;
        }
        // 连续相同调用交给 loop-guard（它按 3/5/8 分级，还会比对输出指纹）。
        // 这里只管「A/B 来回横跳」：紧邻重复不计数，否则两条检测会互相抢功，
        // 把 loop-guard 的 8 次硬阈值提前到 4 次。
        if self.window.last().map(String::as_str) == Some(signature) {
            return None;
        }
        self.window.push(signature.to_owned());
        if self.window.len() > ALTERNATING_WINDOW {
            let drop = self.window.len() - ALTERNATING_WINDOW;
            self.window.drain(..drop);
        }
        let count = self.window.iter().filter(|item| *item == signature).count();
        // `signature.slice(0, Math.max(0, signature.indexOf(":")))`：没有冒号时是空串。
        let tool = match signature.find(':') {
            Some(index) => &signature[..index],
            None => "",
        };
        if count >= ALTERNATING_REPEAT_REMIND {
            return Some(alternating_reminder(tool, count as f64));
        }
        None
    }
}

/// `Number(usage[key] ?? 0)`：缺键与 `null` 都是 0，其余走 JS 的 ToNumber。
fn usage_number(object: Option<&serde_json::Map<String, Value>>, key: &str) -> f64 {
    match object.and_then(|object| object.get(key)) {
        None | Some(Value::Null) => 0.0,
        Some(value) => js::to_number(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cache_read_input_is_discounted_to_a_tenth() {
        let mut budget = TurnBudget::new(None);
        budget.record_usage(Some(&json!({
            "inputTokens": 10_000, "outputTokens": 0, "cacheReadTokens": 9_000
        })));
        // 1000 全价 + 9000 × 0.1
        assert_eq!(budget.used_tokens(), 1900.0);
    }

    #[test]
    fn a_cache_read_larger_than_the_total_is_clamped() {
        let mut budget = TurnBudget::new(None);
        budget.record_usage(Some(&json!({
            "inputTokens": 1000, "outputTokens": 0, "cacheReadTokens": 5000
        })));
        // 命中数被夹到总量（1000 全按缓存价）→ 1000 × 0.1。
        assert_eq!(budget.used_tokens(), 100.0);
    }

    #[test]
    fn rebase_only_moves_down() {
        let mut budget = TurnBudget::new(Some(1_000.0));
        budget.record_usage(Some(&json!({"inputTokens": 500, "outputTokens": 100})));
        assert_eq!(budget.used_tokens(), 600.0);
        budget.rebase(9_000.0);
        assert_eq!(budget.used_tokens(), 600.0);
        budget.rebase(100.9);
        assert_eq!(budget.used_tokens(), 100.0);
        assert!(budget.begin_round().is_none());
    }

    #[test]
    fn the_window_only_trips_on_alternation() {
        let mut budget = TurnBudget::new(None);
        // 紧邻重复不计数：A/A/A 交给 loop-guard。
        for _ in 0..10 {
            assert!(budget.observe_call("grep:{}", false).is_none());
        }
        let mut reminder = None;
        for _ in 0..3 {
            reminder = budget.observe_call("grep:{\"a\":1}", false);
            budget.observe_call("read_file:{\"b\":2}", false);
        }
        assert!(reminder.expect("第三次交替应提醒").contains("grep"));
    }
}
