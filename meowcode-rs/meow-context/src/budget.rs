//! 逐请求输出预算预检（↔ `src/agent/output-budget.ts` 的 `resolveOutputBudget`）。
//!
//! 上下文窗口是输入与输出共享的：输入已经占了 195k 还按 8k/32k 去请求输出，
//! 服务商只会直接 400 或者悄悄截断输入。这里按「窗口 − 输入 − 安全余量」算出本轮
//! 真正可用的输出上限；输入优先用服务商上报的真实用量（锚点）。

use serde_json::Value;

use crate::js;

/// 未配置输出上限时的保守默认。
pub const DEFAULT_MAX_OUTPUT_TOKENS: f64 = 8_192.0;
/// 再紧也要给模型留出能说一句话的输出预算。
pub const MIN_OUTPUT_TOKENS: f64 = 256.0;
/// 输入/输出之外的安全余量，吸收字符估算误差与协议包装开销。
pub const CONTEXT_SAFETY_TOKENS: f64 = 1_024.0;

/// 预算来源：真实用量 / 字符估算 / 窗口未知直接用配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetSource {
    Measured,
    Estimate,
    Configured,
}

impl BudgetSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::Estimate => "estimate",
            Self::Configured => "configured",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct OutputBudget {
    /// 本轮请求应使用的 max_tokens。
    pub tokens: f64,
    /// 是否被窗口余量压到配置值以下。
    pub clamped: bool,
    /// 窗口减输入与余量后的可用值；窗口未知时为 Infinity。
    pub available: f64,
    /// 实际参与计算的输入 token。
    pub input_tokens: f64,
    pub source: BudgetSource,
    /// 窗口余量已经容不下最小输出预算：请求必被服务商拒绝，调用方应直接报错。
    pub overflow: bool,
}

impl OutputBudget {
    /// 序列化形状：键序与 Node 的返回值字面量一致。
    pub fn to_value(&self) -> Value {
        js::object(vec![
            ("tokens", js::number_value(self.tokens)),
            ("clamped", Value::Bool(self.clamped)),
            ("available", js::number_value(self.available)),
            ("inputTokens", js::number_value(self.input_tokens)),
            ("source", Value::String(self.source.as_str().to_owned())),
            ("overflow", Value::Bool(self.overflow)),
        ])
    }
}

/// `resolveOutputBudget`：`configuredMaxTokens` / `contextWindow` / `measuredInputTokens`
/// 的 `None` 对应 Node 的 `undefined` 或 `null`（`??` 的 nullish 语义）。
pub fn resolve_output_budget(
    configured_max_tokens: Option<f64>,
    context_window: Option<f64>,
    input_tokens: f64,
    measured_input_tokens: Option<f64>,
) -> OutputBudget {
    let configured = js::max(
        MIN_OUTPUT_TOKENS,
        configured_max_tokens
            .unwrap_or(DEFAULT_MAX_OUTPUT_TOKENS)
            .floor(),
    );
    // `contextWindow && contextWindow > 0`：0 / NaN / 负数一律视同未知。
    let window = context_window.filter(|window| !window.is_nan() && *window > 0.0);
    // 锚点必须是「有限的正数」：中转商在流中断时会回 0，网关偶尔回 Infinity。
    let measured = measured_input_tokens
        .filter(|measured| measured.is_finite() && *measured > 0.0)
        .map(f64::floor);
    // `input.inputTokens || 0`：NaN / 0 都当 0，再夹到非负。
    let estimate = if input_tokens == 0.0 || input_tokens.is_nan() {
        0.0
    } else {
        input_tokens.floor()
    };
    let input_tokens = measured.unwrap_or(js::max(0.0, estimate));

    let Some(window) = window else {
        // 窗口未知：无法预检，保持配置值。
        return OutputBudget {
            tokens: configured,
            clamped: false,
            available: f64::INFINITY,
            input_tokens,
            source: BudgetSource::Configured,
            overflow: false,
        };
    };

    let available = window - input_tokens - CONTEXT_SAFETY_TOKENS;
    let source = if measured.is_some() {
        BudgetSource::Measured
    } else {
        BudgetSource::Estimate
    };
    if available < MIN_OUTPUT_TOKENS {
        // 余量装不下最小输出：按 256 硬发只会换回一个 400，不如明确报出来。
        return OutputBudget {
            tokens: MIN_OUTPUT_TOKENS,
            clamped: true,
            available,
            input_tokens,
            source,
            overflow: true,
        };
    }
    let tokens = js::max(MIN_OUTPUT_TOKENS, js::min(configured, available));
    OutputBudget {
        tokens,
        clamped: tokens < configured,
        available,
        input_tokens,
        source,
        overflow: false,
    }
}

/// 按剩余窗口收紧单次输出预算（↔ `clampOutputTokens`）。
///
/// 只取 `.tokens`：调用方要的是「这一轮发多少 max_tokens」。
pub fn clamp_output_tokens(
    provider: &Value,
    input_tokens: f64,
    measured_input_tokens: Option<f64>,
) -> f64 {
    // `provider.maxTokens ?? 8192`：缺省与 null 走默认值，0 不是 nullish。
    let configured = match provider.get("maxTokens") {
        None | Some(Value::Null) => None,
        Some(value) => Some(js::to_number(value)),
    };
    let context_window = provider.get("contextWindow").map(js::to_number);
    resolve_output_budget(
        configured,
        context_window,
        input_tokens,
        measured_input_tokens,
    )
    .tokens
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unknown_window_keeps_the_configured_value() {
        let budget = resolve_output_budget(Some(8192.0), None, 1000.0, None);
        assert_eq!(budget.tokens, 8192.0);
        assert!(!budget.clamped);
        assert!(budget.available.is_infinite());
        assert_eq!(budget.source, BudgetSource::Configured);
    }

    #[test]
    fn window_clamps_and_reports_overflow() {
        let budget = resolve_output_budget(Some(8192.0), Some(20_000.0), 15_000.0, None);
        assert_eq!(budget.available, 20_000.0 - 15_000.0 - 1024.0);
        assert_eq!(budget.tokens, 3976.0);
        assert!(budget.clamped);
        assert!(!budget.overflow);

        let overflow = resolve_output_budget(Some(8192.0), Some(20_000.0), 19_500.0, None);
        assert_eq!(overflow.tokens, 256.0);
        assert!(overflow.overflow);
        assert!(overflow.clamped);
    }

    #[test]
    fn measured_anchor_wins_only_when_usable() {
        let measured = resolve_output_budget(Some(8192.0), Some(20_000.0), 1000.0, Some(15_000.0));
        assert_eq!(measured.input_tokens, 15_000.0);
        assert_eq!(measured.source, BudgetSource::Measured);

        let zero = resolve_output_budget(Some(8192.0), Some(20_000.0), 1000.0, Some(0.0));
        assert_eq!(zero.input_tokens, 1000.0);
        assert_eq!(zero.source, BudgetSource::Estimate);
    }

    #[test]
    fn configured_below_minimum_is_lifted() {
        let budget = resolve_output_budget(Some(100.0), Some(200_000.0), 0.0, None);
        assert_eq!(budget.tokens, 256.0);
    }

    #[test]
    fn clamp_reads_the_provider_fields() {
        let provider = json!({"id":"p","maxTokens":8192,"contextWindow":20000});
        assert_eq!(clamp_output_tokens(&provider, 15_000.0, None), 3976.0);
        // 缺 maxTokens 时回落 8192；缺 contextWindow 时不做预检。
        assert_eq!(clamp_output_tokens(&json!({}), 15_000.0, None), 8192.0);
        // null 是 nullish，与缺省同义。
        assert_eq!(
            clamp_output_tokens(
                &json!({"maxTokens":null,"contextWindow":20000}),
                15_000.0,
                None
            ),
            3976.0
        );
    }
}
