import io

# ---- 1) events.rs: reconnect helper -------------------------------------------------
p = 'meow-core/src/events.rs'
s = io.open(p, encoding='utf-8').read()
anchor = """/// `tool_output`（`runtime.ts:5768`）。"""
helper = """/// `reconnect`（`agent-loop.ts:203-210` 的 `onReconnect`）：断流重连的三态。
pub fn reconnect(
    session_id: &str,
    phase: meow_events::ReconnectPhase,
    attempt: f64,
    max_attempts: f64,
    delay_ms: Option<f64>,
    reason: Option<&str>,
) -> MeowEvent {
    event(meow_events::EventPayload::Reconnect(meow_events::Reconnect {
        session_id: session_id.to_owned(),
        phase,
        attempt: meow_events::JsNumber::from(attempt),
        max_attempts: meow_events::JsNumber::from(max_attempts),
        delay_ms: delay_ms.map(meow_events::JsNumber::from),
        reason: reason.map(str::to_owned),
    }))
}

/// `tool_output`（`runtime.ts:5768`）。"""
assert s.count(anchor) == 1
s = s.replace(anchor, helper)
io.open(p, 'w', encoding='utf-8', newline='\n').write(s)

# ---- 2) turn.rs: host hook + constants + retry loop ---------------------------------
p = 'meow-core/src/turn.rs'
s = io.open(p, encoding='utf-8').read()

anchor = """    /// 回合级 token 上限（`agent-loop.ts:247` 的 `turnBudget()`）：`None` = 不设限。"""
hook = """    /// 重连等待（`agent-loop.ts:211` 的 `waitForReconnect`）：缺省立即返回，
    /// 宿主可注入真实退避（生产路径用 `tokio::time::sleep`）。
    fn wait_for_reconnect<'a>(
        &'a mut self,
        _delay_ms: f64,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'a>> {
        Box::pin(async {})
    }

    /// 回合级 token 上限（`agent-loop.ts:247` 的 `turnBudget()`）：`None` = 不设限。"""
assert s.count(anchor) == 1
s = s.replace(anchor, hook)

# label the round loop
old = """    // ---- 轮次循环 ----
    loop {"""
new = """    // ---- 轮次循环 ----
    'round: loop {"""
assert s.count(old) == 1
s = s.replace(old, new)

# move round id into the attempt loop: drop the top-of-round uuid
old = """    loop {
        // 回合级预算：只有宿主显式下发的 token 上限会硬停（`agent-loop.ts:317-322`）。
        if let Some(note) = budget.begin_round() {
            return fail(host, log, plan, &mut state, note.to_owned());
        }
        let round_id = host.next_uuid();"""
new = """    'round: loop {
        // 回合级预算：只有宿主显式下发的 token 上限会硬停（`agent-loop.ts:317-322`）。
        if let Some(note) = budget.begin_round() {
            return fail(host, log, plan, &mut state, note.to_owned());
        }"""
assert s.count(old) == 1
s = s.replace(old, new)

# replace the streaming section with a retry loop
old = """        let mut collector =
            FrameCollector::new(&plan.session_id, protocol, &round_id, &plan.turn_id);
        let mut buffered: Vec<MeowEvent> = Vec::new();
        // 流中提前闭合的只读调用：参数一闭合就落 `tool_call_started`（Node 的 midstreamToolExec）
        let mut early: Vec<ToolCallInput> = Vec::new();
        let mut write_error: Option<String> = None;
        // `stream()` 一进来先撤回上一轮没等到 `recordUsage` 的样本（溢出失败那一轮没有
        // usage，重发前必须把它标掉），再登记本轮的 roundId 供下一次撤回。
        if let Some(previous) = state.pending_round.take() {
            host.emit(compaction_hook::retracted_usage_event(
                &plan.session_id,
                &previous,
            ));
        }
        state.pending_round = Some(round_id.clone());
        let client = host.client();
        let clock: &dyn TurnHost = &*host;
        let turn_state: &mut TurnState = &mut state;
        let result = client
            .stream_model(
                &request,
                protocol,
                false,
                &SendOptions::default(),
                &mut |data| {
                    collector.on_frame(
                        data,
                        &mut buffered,
                        log,
                        &mut early,
                        &mut write_error,
                        clock,
                        turn_state,
                    )
                },
            )
            .await;

        // 流中产生的事件（正文增量、工具进度、实时用量）按到达顺序先发出去
        for event in buffered {
            host.emit(event);
        }
        if let Some(message) = write_error {
            return fail(host, log, plan, &mut state, message);
        }

        let outcome = match result {
            Ok(outcome) => outcome,
            Err(error) => {"""
new = """        // 断流重连（`agent-loop.ts:368-446`）：每次尝试都重新判定安全边界 —— 出过字或
        // 工具已经开始执行就不自动重连（重发会重复输出 / 重复副作用）。每次尝试是一个新的
        // `stream()`：新 roundId、新采集器、新事件缓冲，上一轮没等到 `recordUsage` 的样本
        // 先撤回（溢出失败那一轮没有 usage，重发前必须把它标掉）。
        let mut reconnect_attempts = 0usize;
        let (round_id, outcome, collector, early) = 'attempt: loop {
            let attempt_id = host.next_uuid();
            let mut collector =
                FrameCollector::new(&plan.session_id, protocol, &attempt_id, &plan.turn_id);
            let mut buffered: Vec<MeowEvent> = Vec::new();
            // 流中提前闭合的只读调用：参数一闭合就落 `tool_call_started`（Node 的 midstreamToolExec）
            let mut early: Vec<ToolCallInput> = Vec::new();
            let mut write_error: Option<String> = None;
            if let Some(previous) = state.pending_round.take() {
                host.emit(compaction_hook::retracted_usage_event(
                    &plan.session_id,
                    &previous,
                ));
            }
            state.pending_round = Some(attempt_id.clone());
            let result = {
                let client = host.client();
                let clock: &dyn TurnHost = &*host;
                let turn_state: &mut TurnState = &mut state;
                client
                    .stream_model(
                        &request,
                        protocol,
                        false,
                        &SendOptions::default(),
                        &mut |data| {
                            collector.on_frame(
                                data,
                                &mut buffered,
                                log,
                                &mut early,
                                &mut write_error,
                                clock,
                                turn_state,
                            )
                        },
                    )
                    .await
            };

            // 流中产生的事件（正文增量、工具进度、实时用量）按到达顺序先发出去
            for event in buffered {
                host.emit(event);
            }
            if let Some(message) = write_error {
                return fail(host, log, plan, &mut state, message);
            }

            match result {
                Ok(outcome) => {
                    if reconnect_attempts > 0 {
                        host.emit(events::reconnect(
                            &plan.session_id,
                            meow_events::ReconnectPhase::Recovered,
                            (reconnect_attempts + 1) as f64,
                            MAX_RECONNECT_ATTEMPTS as f64,
                            None,
                            None,
                        ));
                    }
                    break 'attempt (attempt_id, outcome, collector, early);
                }
                Err(error) => {
                    let can_retry = reconnect_attempts < RECONNECT_DELAYS_MS.len()
                        && !collector.saw_output
                        && early.is_empty()
                        && !host.aborted()
                        && !compaction_hook::is_context_overflow(&error)
                        && is_reconnectable_stream_error(&error);
                    if can_retry {
                        let delay_ms = RECONNECT_DELAYS_MS[reconnect_attempts];
                        reconnect_attempts += 1;
                        host.emit(events::reconnect(
                            &plan.session_id,
                            meow_events::ReconnectPhase::Started,
                            (reconnect_attempts + 1) as f64,
                            MAX_RECONNECT_ATTEMPTS as f64,
                            Some(delay_ms),
                            Some(&error.to_string()),
                        ));
                        host.wait_for_reconnect(delay_ms).await;
                        continue 'attempt;
                    }
                    if reconnect_attempts > 0 {
                        host.emit(events::reconnect(
                            &plan.session_id,
                            meow_events::ReconnectPhase::Stopped,
                            (reconnect_attempts + 1) as f64,
                            MAX_RECONNECT_ATTEMPTS as f64,
                            None,
                            None,
                        ));
                    }"""
assert s.count(old) == 1
s = s.replace(old, new)

# close the new match/loop: the old error arm ends with the compaction match; add closers
old = """                    Err(message) => return fail(host, log, plan, &mut state, message),
                }
            }
        };

        let all_calls: Vec<ToolCallInput> = outcome"""
new = """                    Err(message) => return fail(host, log, plan, &mut state, message),
                    }
                }
            }
        };

        let all_calls: Vec<ToolCallInput> = outcome"""
assert s.count(old) == 1
s = s.replace(old, new)

# constants + classifier next to the truncation helpers
anchor = """/// 输出被 max_tokens 截断后的自动续写次数（对齐 Claude Code 的 3 次）。"""
consts = """/// 断流重连：每次重连前的等待（`agent-loop.ts:128`），共 4 次机会。
const RECONNECT_DELAYS_MS: [f64; 4] = [2_000.0, 4_000.0, 8_000.0, 16_000.0];
const MAX_RECONNECT_ATTEMPTS: usize = 5;

/// 断流是否值得同服务商重连（`agent-loop.ts:36-43`）。
///
/// 429/5xx 交给降级链，不在这里连撞同一个端点；这里只接超时和传输层中断
/// （缺终止帧、error 帧、fetch 失败、套接字断开）。
fn is_reconnectable_stream_error(error: &meow_providers::net::NetError) -> bool {
    use meow_providers::net::NetError;
    match error {
        NetError::Aborted => return false,
        NetError::ResponseTimeout { .. }
        | NetError::StreamStalled { .. }
        | NetError::NoProgress { .. } => return true,
        _ => {}
    }
    let message = error.to_string().to_lowercase();
    [
        "model stream ended before completion",
        "model response failed",
        "fetch failed",
        "network",
        "socket",
        "econn",
        "etimedout",
        "terminated",
        "other side closed",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

/// 输出被 max_tokens 截断后的自动续写次数（对齐 Claude Code 的 3 次）。"""
assert s.count(anchor) == 1
s = s.replace(anchor, consts)

io.open(p, 'w', encoding='utf-8', newline='\n').write(s)
print('patched')
