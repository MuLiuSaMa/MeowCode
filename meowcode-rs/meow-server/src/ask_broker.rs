//! `ask_user` 的挂起表：`POST /session/answer` 与回合线程之间的桥。
//!
//! 与 [`crate::approvals`] 同构（Node 的 `pendingAsks: Map<callId, resolver>`）：回合线程
//! `register` 后阻塞等答案，路由按 `callId` `resolve`。回合被中止时调用方必须
//! `forget` 掉登记，否则下一次同 id 的提问会收到上一次的答案。
//!
//! 与 Node 的差异：Node 的 resolver 在 `respondToAsk` 里直接删除登记；这里也一样，`resolve`
//! 成功即从表里摘掉，重复提交同一个 `callId` 会得到 `handled: false`。

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// 回合线程轮询中止旗标的间隔（与审批表一致）。
const POLL: Duration = Duration::from_millis(10);

#[derive(Debug)]
struct PendingAsk {
    sender: Sender<Vec<String>>,
    session_id: Option<String>,
    questions: Vec<meow_events::AskUserQuestion>,
}

#[derive(Debug, Default)]
pub struct AskBroker {
    pending: Mutex<HashMap<String, PendingAsk>>,
}

impl AskBroker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 登记一次提问，返回接收答案的句柄。
    pub fn register(&self, call_id: &str) -> Receiver<Vec<String>> {
        self.register_for(None, call_id)
    }

    /// 登记一次带会话归属的提问：`/session/checkpoints/restore` 等路由据此判断会话是否仍在等回答。
    pub fn register_for(&self, session_id: Option<&str>, call_id: &str) -> Receiver<Vec<String>> {
        self.register_ask(session_id, call_id, Vec::new())
    }

    /// 带题目详情登记：`/session` 快照的 `pendingAsk` 需要题目卡片数据。
    pub fn register_ask(
        &self,
        session_id: Option<&str>,
        call_id: &str,
        questions: Vec<meow_events::AskUserQuestion>,
    ) -> Receiver<Vec<String>> {
        let (sender, receiver) = channel();
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pending.insert(
            call_id.to_owned(),
            PendingAsk {
                sender,
                session_id: session_id.map(str::to_owned),
                questions,
            },
        );
        receiver
    }

    /// 该会话当前挂起的提问（`callId` + 题目）；没有返回 `None`。
    pub fn pending_ask_for_session(
        &self,
        session_id: &str,
    ) -> Option<(String, Vec<meow_events::AskUserQuestion>)> {
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut matches: Vec<(&String, &PendingAsk)> = pending
            .iter()
            .filter(|(_, entry)| entry.session_id.as_deref() == Some(session_id))
            .collect();
        matches.sort_by(|left, right| left.0.cmp(right.0));
        matches
            .first()
            .map(|(call_id, entry)| ((*call_id).clone(), entry.questions.clone()))
    }

    /// `respondToAsk(callId, answers)`：找到登记就送达并返回 `true`。
    pub fn resolve(&self, call_id: &str, answers: Vec<String>) -> bool {
        let pending = {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            pending.remove(call_id)
        };
        match pending {
            Some(pending) => pending.sender.send(answers).is_ok(),
            None => false,
        }
    }

    /// 该会话是否有挂起的 `ask_user` 提问。
    pub fn pending_for_session(&self, session_id: &str) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .any(|entry| entry.session_id.as_deref() == Some(session_id))
    }

    /// 回合中止时摘掉登记（答案不会有人收）。
    pub fn forget(&self, call_id: &str) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pending.remove(call_id);
    }

    pub fn pending(&self) -> usize {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

/// 进程级单例：回合线程与路由各拿一份 `Arc`，指向同一张表。
pub fn shared() -> Arc<AskBroker> {
    static BROKER: OnceLock<Arc<AskBroker>> = OnceLock::new();
    BROKER.get_or_init(AskBroker::new).clone()
}

/// 轮询等待答案；中止或发送端消失时返回 `None`（调用方按空答案处理）。
pub fn wait(receiver: &Receiver<Vec<String>>, aborted: impl Fn() -> bool) -> Option<Vec<String>> {
    loop {
        if aborted() {
            return None;
        }
        match receiver.recv_timeout(POLL) {
            Ok(answers) => return Some(answers),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

/// `answerText`（`server.ts:454`）：字符串原样、数字/布尔用 JS 的 `String()`、
/// 对象按 `label → text → value → answer → option` 取第一个非空（保留原值，不 trim）。
pub fn answer_text(raw: &serde_json::Value) -> String {
    match raw {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Bool(value) => value.to_string(),
        serde_json::Value::Number(number) => {
            meow_context::js::number_to_string(number.as_f64().unwrap_or_default())
        }
        serde_json::Value::Object(record) => {
            for key in ["label", "text", "value", "answer", "option"] {
                if let Some(serde_json::Value::String(value)) = record.get(key)
                    && !meow_store::js::trim_js(value).is_empty()
                {
                    return value.clone();
                }
            }
            String::new()
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;

    #[test]
    fn a_registered_ask_is_resolved_by_call_id() {
        let broker = AskBroker::new();
        let receiver = broker.register("call-1");
        assert!(broker.resolve("call-1", vec!["42".to_owned()]));
        assert_eq!(wait(&receiver, || false).unwrap(), vec!["42".to_owned()]);
        assert_eq!(broker.pending(), 0);
        // 同一个 callId 只能结算一次（Node 的 respondToAsk 也是先删再 resolve）
        assert!(!broker.resolve("call-1", vec![]));
    }

    #[test]
    fn aborting_the_turn_releases_the_wait() {
        let broker = AskBroker::new();
        let receiver = broker.register("call-2");
        let aborted = Arc::new(AtomicBool::new(false));
        let flag = aborted.clone();
        let waiter = thread::spawn(move || wait(&receiver, || flag.load(Ordering::SeqCst)));
        thread::sleep(Duration::from_millis(30));
        aborted.store(true, Ordering::SeqCst);
        assert!(waiter.join().expect("waiter").is_none());
        broker.forget("call-2");
        assert_eq!(broker.pending(), 0);
    }

    #[test]
    fn unknown_call_is_not_handled() {
        assert!(!AskBroker::new().resolve("nope", vec![]));
    }

    #[test]
    fn answer_text_matches_the_node_coercions() {
        use serde_json::json;
        assert_eq!(answer_text(&json!("hi")), "hi");
        assert_eq!(answer_text(&json!(3)), "3");
        assert_eq!(answer_text(&json!(1.5)), "1.5");
        assert_eq!(answer_text(&json!(true)), "true");
        assert_eq!(answer_text(&json!(null)), "");
        assert_eq!(answer_text(&json!(["a"])), "");
        // 对象：取第一个非空的键；值为空白时继续找下一个
        assert_eq!(answer_text(&json!({ "label": "  ", "text": "B" })), "B");
        assert_eq!(answer_text(&json!({ "value": "V" })), "V");
        assert_eq!(answer_text(&json!({ "answer": 7, "option": "O" })), "O");
    }
}
