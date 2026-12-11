//! 溢出降级梯子（↔ `runtime.ts:7478` 的 `escalateOnOverflow`）。
//!
//! Node 的档位：0 未处理 → 0.5 投影（旧截图/文档滞回裁剪 + 跨轮 thinking 剥离，零模型调用）
//! → 1 抽尾（旧工具输出换成头尾摘录，零模型调用，超长正文先落盘留 locator）
//! → 2 工具纪要（辅助模型逐条摘要，本模块未接）→ 3 全量压缩。
//!
//! 这里只编排前两档：它们不改落盘历史、不花模型调用，最便宜的救场手段；
//! 都没东西可改时返回 `None`，由调用方落到全量压缩。

use std::collections::HashMap;

use serde_json::Value;

use crate::turn::TurnHost;

/// 落盘 locator 表的上限（`runtime.ts` 的 `SHRINK_SPILL_MAP_MAX`）。
pub const SHRINK_SPILL_MAP_MAX: usize = 512;

/// 一档降级的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct Escalation {
    pub messages: Vec<Value>,
    /// 1 = 已确定性收缩（投影与抽尾都算这一档，与 Node 的 `escalateOnOverflow` 同编号）；
    /// 2 = 已用辅助模型做工具纪要（本模块未接）。
    pub stage: u8,
}

/// 第 0.5 档：投影先行（旧截图/文档滞回裁剪 + 跨轮 thinking 剥离）。
///
/// 反正 stage 1 起每档都要改写前缀，投影搭同一班车，可能根本不用走到抽尾。
pub fn project(messages: &[Value], protocol: &str) -> Option<Escalation> {
    let projected = meow_context::project_for_request(
        messages,
        protocol,
        meow_context::ProjectionOptions::default(),
    );
    if projected == messages {
        return None;
    }
    Some(Escalation {
        messages: projected,
        stage: 1,
    })
}

/// 第 1 档：把旧工具输出换成头尾摘录；超长正文先落盘（locator 附在摘录里）。
///
/// `spilled` 是进程级的 callId → 相对路径表（Node 的 `this.shrinkSpills`）：同一份输出
/// 只落一次盘，之后每轮直接复用 locator。
pub fn shrink(
    host: &mut dyn TurnHost,
    messages: &[Value],
    spilled: &mut HashMap<String, String>,
) -> Option<Escalation> {
    if spilled.len() < SHRINK_SPILL_MAP_MAX {
        for reference in meow_context::collect_old_tool_outputs(messages, None, None) {
            if spilled.contains_key(&reference.call_id) {
                continue;
            }
            if let Some(path) = host.spill_tool_output(&reference.tool, &reference.content) {
                spilled.insert(reference.call_id.clone(), path);
            }
            if spilled.len() >= SHRINK_SPILL_MAP_MAX {
                break;
            }
        }
    }
    let result = meow_context::shrink_tool_outputs(
        messages,
        meow_context::ShrinkOptions {
            spilled: (!spilled.is_empty()).then_some(spilled),
            ..meow_context::ShrinkOptions::default()
        },
    );
    if !result.changed {
        return None;
    }
    Some(Escalation {
        messages: result.messages,
        stage: 1,
    })
}

/// `escalateOnOverflow` 的前两档：`stage < 1` 时才尝试（已确定性收缩过就直接升级）。
pub fn lighten(
    host: &mut dyn TurnHost,
    messages: &[Value],
    stage: u8,
    protocol: &str,
    spilled: &mut HashMap<String, String>,
) -> Option<Escalation> {
    if stage >= 1 {
        return None;
    }
    if let Some(projected) = project(messages, protocol) {
        return Some(projected);
    }
    shrink(host, messages, spilled)
}

/// 第 2 档：工具纪要（`escalateOnOverflow` 的 stage 2 分支）。
///
/// 选中口径与 Node 一致：保留最近两个单元、单条正文至少 400 字符；纪要写进会话
/// （`tool_digest`）后把对应工具消息换成 `[summarized] <digest>`。失败不打断回合，
/// 返回 `None` 让调用方落到全量压缩。
pub async fn digest(
    host: &mut dyn TurnHost,
    log: &mut crate::session_log::SessionLog<'_>,
    provider: &Value,
    messages: &[Value],
) -> Option<Escalation> {
    let outputs = meow_context::collect_old_tool_outputs(messages, Some(2), Some(400));
    if outputs.is_empty() {
        return None;
    }
    let outcome = match crate::tool_digest::summarize(host, log, provider, &outputs).await {
        Ok(outcome) => outcome,
        Err(error) => {
            // 纪要请求失败不打断回合：直接进入全量压缩（`runtime.ts:7563`）。
            eprintln!("[meowcode] stage 2 failed, falling back to full compaction: {error}");
            return None;
        }
    };
    if outcome.digests.is_empty() {
        return None;
    }
    if let Err(error) = crate::tool_digest::persist_digests(log, &outcome.digests) {
        eprintln!("[meowcode] stage 2 could not persist tool digests: {error}");
        return None;
    }
    Some(Escalation {
        messages: crate::tool_digest::apply_digests(messages, &outcome.digests),
        stage: 2,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Host {
        spill: Option<&'static str>,
        spilled: Vec<String>,
    }

    impl TurnHost for Host {
        fn emit(&mut self, _event: meow_events::MeowEvent) {}
        fn now_ms(&self) -> f64 {
            0.0
        }
        fn now_iso(&mut self) -> String {
            String::new()
        }
        fn next_uuid(&mut self) -> String {
            String::new()
        }
        fn client(&self) -> meow_providers::net::Client {
            unreachable!("这个用例不发起请求")
        }
        fn spill_tool_output(&mut self, _tool: &str, _content: &str) -> Option<String> {
            self.spilled.push(_tool.to_owned());
            self.spill.map(str::to_owned)
        }
    }

    /// 一对合法配对：assistant(tool_calls) + tool 结果（拆散的 tool 消息会被当成孤儿丢掉）。
    fn tool_pair(call_id: &str, content_len: usize) -> Vec<Value> {
        vec![
            json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": call_id,
                    "type": "function",
                    "function": { "name": "run_command", "arguments": "{}" },
                }],
            }),
            json!({
                "role": "tool",
                "tool_call_id": call_id,
                "name": "run_command",
                "content": "x".repeat(content_len),
            }),
        ]
    }

    #[test]
    fn projection_wins_over_shrinking() {
        let mut messages = Vec::new();
        for index in 0..4 {
            messages.push(json!({
                "role": "user",
                "content": format!("shot {index}"),
                "images": (0..3).map(|_| json!({ "data": "a" })).collect::<Vec<_>>(),
            }));
        }
        let mut host = Host {
            spill: None,
            spilled: Vec::new(),
        };
        let mut spilled = HashMap::new();
        let outcome = lighten(
            &mut host,
            &messages,
            0,
            "openai-chat-completions",
            &mut spilled,
        )
        .expect("投影应该生效");
        assert_eq!(outcome.stage, 1);
        assert!(host.spilled.is_empty(), "投影命中时不该落盘");
    }

    #[test]
    fn shrink_uses_and_reuses_spill_locators() {
        let mut messages = vec![json!({ "role": "user", "content": "start" })];
        messages.extend(tool_pair("call_1", 5_000));
        messages.push(json!({ "role": "user", "content": "next" }));
        messages.extend(tool_pair("call_2", 5_000));
        messages.push(json!({ "role": "user", "content": "again" }));
        messages.extend(tool_pair("call_3", 5_000));
        messages.push(json!({ "role": "user", "content": "finally" }));

        let mut host = Host {
            spill: Some("tool-output/stub.log"),
            spilled: Vec::new(),
        };
        let mut spilled = HashMap::new();
        let outcome = lighten(
            &mut host,
            &messages,
            0,
            "openai-chat-completions",
            &mut spilled,
        )
        .expect("抽尾应该生效");
        assert_eq!(outcome.stage, 1);
        assert_eq!(spilled.len(), 2, "最近两个单元不参与压缩");
        let text = outcome.messages[2]["content"].as_str().unwrap();
        assert!(text.contains("full text saved to tool-output/stub.log; read it with read_file"));
        let again = lighten(
            &mut host,
            &outcome.messages,
            0,
            "openai-chat-completions",
            &mut spilled,
        );
        assert!(again.is_none(), "已摘录的内容不该再被剪一次");
    }

    #[test]
    fn ladder_is_a_no_op_after_the_first_stage() {
        let messages = tool_pair("call_1", 5_000);
        let mut host = Host {
            spill: None,
            spilled: Vec::new(),
        };
        let mut spilled = HashMap::new();
        assert!(
            lighten(
                &mut host,
                &messages,
                1,
                "openai-chat-completions",
                &mut spilled
            )
            .is_none()
        );
        assert!(
            lighten(
                &mut host,
                &messages,
                3,
                "openai-chat-completions",
                &mut spilled
            )
            .is_none()
        );
    }
}
