//! 交互审批：`POST /approval/response` 把用户决定送到正在等的回合。
//!
//! Node 侧是 `runtime.registerApproval` / `settleApproval`（`src/agent/runtime.ts:1694-1740`）：
//! 回合把 `callId` 登记进 `pendingApprovals` 并 emit `approval_required`，随后 await 一个
//! Promise；`POST /approval/response`（`src/server/server.ts:3384`）按 `callId` 结算，
//! 回 `{ success, handled }`，结算后 emit `approval_resolved`。
//!
//! Rust 的回合循环在 `turn.rs` 里同步调用 [`TurnHost::approve`](meow_core::turn::TurnHost::approve)，
//! 所以这里用「登记 + 阻塞等待」实现同样的语义：
//!
//! - [`InteractiveApproval`] 在 `approve` 里把 `callId` 登记进 [`ApprovalBroker`]，然后每 50ms
//!   醒一次看回合是否中止；用户决定由路由从另一条线程投递进来。
//! - 中止时按 Node 的行为直接结算为「拒绝」（Node 的 `onAbort` 也是 `{ approved: false }`）。
//!
//! 与 Node 的差异：Node 的 `approval_resolved` 会区分 `by: "user" | "abort"`，Rust 的
//! `turn.rs` 目前固定 `by: User`（见 `meow-core` 侧记录的偏差）。

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use meow_core::approval::{ApprovalDecision, ApprovalRequest};

use crate::turn_host::{AbortFlag, ApprovalPolicy};

/// 一次等待里轮询中止旗标的间隔。
const POLL: Duration = Duration::from_millis(50);

/// 挂起中的审批登记表：`callId` → 等待方。
///
/// 进程级单例（放进 [`AppState`](crate::AppState)），回合线程与 HTTP 线程通过它对接。
pub struct PendingApprovalEntry {
    pub request: ApprovalRequest,
    pub requested_at_ms: u64,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

struct PendingApproval {
    sender: Sender<ApprovalDecision>,
    session_id: Option<String>,
    requested_at_ms: u64,
    /// 审批详情（`/session` 快照的 `pendingApproval` / `pendingApprovals` 需要它）。
    request: Option<ApprovalRequest>,
}

#[derive(Default)]
pub struct ApprovalBroker {
    pending: Mutex<HashMap<String, PendingApproval>>,
}

impl ApprovalBroker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 登记一条审批并返回接收端。同一 `callId` 重复登记会覆盖上一条（Node 的 `Map.set` 同）。
    pub fn register(&self, call_id: &str) -> Receiver<ApprovalDecision> {
        self.register_for(None, call_id)
    }

    /// 登记一条带会话归属的审批：会话忙态判定据此区分哪条会话在等审批。
    pub fn register_for(
        &self,
        session_id: Option<&str>,
        call_id: &str,
    ) -> Receiver<ApprovalDecision> {
        let (sender, receiver) = std::sync::mpsc::channel();
        self.pending.lock().expect("approval mutex").insert(
            call_id.to_owned(),
            PendingApproval {
                sender,
                session_id: session_id.map(str::to_owned),
                requested_at_ms: now_ms(),
                request: None,
            },
        );
        receiver
    }

    /// 登记一条完整审批（交互审批走这里，快照能据此重建待审批弹窗）。
    pub fn register_request(&self, request: &ApprovalRequest) -> Receiver<ApprovalDecision> {
        let (sender, receiver) = std::sync::mpsc::channel();
        let session_id = (!request.session_id.is_empty()).then(|| request.session_id.clone());
        self.pending.lock().expect("approval mutex").insert(
            request.call_id.clone(),
            PendingApproval {
                sender,
                session_id,
                requested_at_ms: now_ms(),
                request: Some(request.clone()),
            },
        );
        receiver
    }

    /// 当前挂起的所有审批详情（按登记顺序：std 哈希表无序，这里按 callId 稳定排序）。
    pub fn pending_requests(&self) -> Vec<ApprovalRequest> {
        self.pending_entries()
            .into_iter()
            .map(|entry| entry.request)
            .collect()
    }

    /// 带登记时间戳的挂起审批快照（前端任务卡据此算「已等待时长」）。
    pub fn pending_entries(&self) -> Vec<PendingApprovalEntry> {
        let mut entries: Vec<PendingApprovalEntry> = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .filter_map(|entry| {
                entry.request.clone().map(|request| PendingApprovalEntry {
                    request,
                    requested_at_ms: entry.requested_at_ms,
                })
            })
            .collect();
        entries.sort_by(|left, right| left.request.call_id.cmp(&right.request.call_id));
        entries
    }

    /// 结算一条审批。返回 `false` 表示这个 `callId` 不在挂起表里（↔ Node 的 `handled`）。
    pub fn resolve(&self, call_id: &str, decision: ApprovalDecision) -> bool {
        let pending = self.pending.lock().expect("approval mutex").remove(call_id);
        match pending {
            Some(pending) => {
                // 接收端已经走了（回合被中止）：`handled` 仍按 Node 的口径算「找到过」。
                let _ = pending.sender.send(decision);
                true
            }
            None => false,
        }
    }

    /// 该会话是否有挂起的审批弹窗。
    pub fn pending_for_session(&self, session_id: &str) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .any(|entry| entry.session_id.as_deref() == Some(session_id))
    }

    /// 挂起条数（诊断用）。
    pub fn pending(&self) -> usize {
        self.pending.lock().expect("approval mutex").len()
    }

    fn forget(&self, call_id: &str) {
        self.pending.lock().expect("approval mutex").remove(call_id);
    }
}

/// 进程级挂起表：全进程一条（Node 是每个 runtime 一张表，Rust 只有一个服务端进程，
/// `callId` 本身全局唯一，所以一张表等价）。
static BROKER: std::sync::OnceLock<Arc<ApprovalBroker>> = std::sync::OnceLock::new();

/// 取进程级挂起表。
pub fn shared() -> Arc<ApprovalBroker> {
    BROKER.get_or_init(ApprovalBroker::new).clone()
}

/// 交互审批策略：登记 → 等 `/approval/response`（或回合中止）。
pub struct InteractiveApproval {
    broker: Arc<ApprovalBroker>,
    abort: AbortFlag,
    cancel: Option<meow_providers::net::CancelToken>,
}

impl InteractiveApproval {
    pub fn new(broker: Arc<ApprovalBroker>, abort: AbortFlag) -> Self {
        Self {
            broker,
            abort,
            cancel: None,
        }
    }

    pub fn with_cancel(mut self, cancel: Option<meow_providers::net::CancelToken>) -> Self {
        self.cancel = cancel;
        self
    }
}

impl ApprovalPolicy for InteractiveApproval {
    fn decide(&mut self, request: &ApprovalRequest) -> ApprovalDecision {
        let receiver = self.broker.register_request(request);
        loop {
            if self.abort.is_aborted()
                || self
                    .cancel
                    .as_ref()
                    .is_some_and(meow_providers::net::CancelToken::is_cancelled)
            {
                self.broker.forget(&request.call_id);
                return ApprovalDecision::Denied { feedback: None };
            }
            match receiver.recv_timeout(POLL) {
                Ok(decision) => return decision,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    self.broker.forget(&request.call_id);
                    return ApprovalDecision::Denied { feedback: None };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::mpsc;
    use std::thread;

    fn request(call_id: &str) -> ApprovalRequest {
        ApprovalRequest {
            call_id: call_id.to_owned(),
            session_id: "session".to_owned(),
            workspace: None,
            tool: "write_file".to_owned(),
            input: json!({ "path": "a.txt" }),
            diff: None,
            risk: None,
            stale: false,
            hook_reason: None,
            sandbox_escape: None,
            parent_session_id: None,
            agent_id: None,
            agent_description: None,
        }
    }

    #[test]
    fn pending_entries_keep_child_origin_and_timestamp() {
        let broker = ApprovalBroker::default();
        let mut req = request("child-call");
        req.session_id = "agent-1".to_owned();
        req.parent_session_id = Some("parent-1".to_owned());
        req.agent_id = Some("agent-1".to_owned());
        req.agent_description = Some("Worker".to_owned());
        let _rx = broker.register_request(&req);
        let entries = broker.pending_entries();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].request.parent_session_id.as_deref(),
            Some("parent-1")
        );
        assert_eq!(entries[0].request.agent_id.as_deref(), Some("agent-1"));
        assert!(entries[0].requested_at_ms > 0);
        assert!(broker.resolve("child-call", ApprovalDecision::Approved));
        assert!(broker.pending_entries().is_empty());
    }

    #[test]
    fn child_cancel_token_interrupts_interactive_approval() {
        let broker = ApprovalBroker::new();
        let token = meow_providers::net::CancelToken::new();
        let (tx, rx) = mpsc::channel();
        let b2 = broker.clone();
        let t2 = token.clone();
        let handle = thread::spawn(move || {
            let mut policy = InteractiveApproval::new(b2, AbortFlag::new()).with_cancel(Some(t2));
            let decision = policy.decide(&request("cancel-call"));
            let _ = tx.send(decision);
        });
        thread::sleep(Duration::from_millis(80));
        token.cancel();
        let decision = rx
            .recv_timeout(Duration::from_secs(3))
            .expect("cancel settles approval");
        assert!(!decision.is_approved());
        handle.join().expect("join approval thread");
        assert_eq!(broker.pending(), 0);
    }

    #[test]
    fn a_pending_approval_is_resolved_by_call_id() {
        let broker = ApprovalBroker::new();
        let mut policy = InteractiveApproval::new(broker.clone(), AbortFlag::new());
        let request = request("call-1");
        let waiter = thread::spawn(move || policy.decide(&request));
        // 等到登记可见再结算，避免竞态（最多 1s）。
        for _ in 0..100 {
            if broker.pending() == 1 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(broker.resolve("call-1", ApprovalDecision::Approved));
        assert_eq!(waiter.join().expect("waiter"), ApprovalDecision::Approved);
        assert_eq!(broker.pending(), 0);
    }

    #[test]
    fn resolving_an_unknown_call_reports_not_handled() {
        let broker = ApprovalBroker::new();
        assert!(!broker.resolve("nope", ApprovalDecision::Approved));
    }

    #[test]
    fn aborting_the_turn_settles_the_approval_as_denied() {
        let broker = ApprovalBroker::new();
        let abort = AbortFlag::new();
        let mut policy = InteractiveApproval::new(broker.clone(), abort.clone());
        let (started_tx, started_rx) = mpsc::channel();
        let request = request("call-2");
        let waiter = thread::spawn(move || {
            started_tx.send(()).expect("signal");
            policy.decide(&request)
        });
        started_rx.recv().expect("started");
        abort.abort();
        assert_eq!(
            waiter.join().expect("waiter"),
            ApprovalDecision::Denied { feedback: None }
        );
        assert_eq!(broker.pending(), 0);
    }
}
