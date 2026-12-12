//! SSE 事件中心：序号分配、重放缓冲、断线补发。
//!
//! 语义逐条对齐 Node 端 `server.ts` 的 `broadcast()` 与 `/event` 处理：
//! - 每条事件占一个递增序号，帧格式 `id: <seq>\ndata: <payload>\n\n`，`seq` 同时写进载荷；
//! - 重放缓冲最多 5000 条 / 4,000,000 字符，任一超限从最旧的开始丢；
//! - 新连接先收一帧不带 id 的 `server.connected`，再按客户端游标补发；
//! - 游标落后到缓冲之外（gap）或领先于服务端（restart）时，发一帧 `server.resync` 让客户端整流。
//!
//! 阶段 1 的 Rust 旁路没有任何 agent 事件可发：`publish` 目前只有测试在用。
//! 连接、补发、心跳的语义现在就是完整的，后续阶段往 `publish` 接事件即可。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use meow_protocol::{SSE_REPLAY_MAX_CHARS, SSE_REPLAY_MAX_EVENTS, ServerConnected, ServerResync};
use serde_json::Value;
use tokio::sync::broadcast;

/// 广播通道的容量：一个连接一个采样周期内积压这么多帧还没被读走，就算它跟不上了。
const CHANNEL_CAPACITY: usize = 1024;

struct ReplayEvent {
    seq: u64,
    frame: Arc<str>,
}

#[derive(Default)]
struct HubState {
    last_seq: u64,
    replay: VecDeque<ReplayEvent>,
    replay_chars: usize,
}

/// 新连接的起点。三者在同一把锁里取得，所以「补发的最后一帧」与「订阅到的第一帧」之间不漏不重。
pub struct Subscription {
    pub last_seq: u64,
    pub replay: Vec<ReplayFrame>,
    pub receiver: broadcast::Receiver<Arc<str>>,
}

#[derive(Debug, Clone)]
pub struct ReplayFrame {
    pub seq: u64,
    pub frame: Arc<str>,
}

pub struct EventHub {
    state: Mutex<HubState>,
    sender: broadcast::Sender<Arc<str>>,
}

impl Default for EventHub {
    fn default() -> Self {
        Self {
            state: Mutex::new(HubState::default()),
            sender: broadcast::channel(CHANNEL_CAPACITY).0,
        }
    }
}

/// `JSON.stringify({ ...event, seq })`：seq 追加在末尾（事件自带 seq 时原地覆盖）。
fn frame_of(seq: u64, event: &Value) -> Result<Arc<str>, serde_json::Error> {
    let mut payload = event.clone();
    if let Some(object) = payload.as_object_mut() {
        object.insert("seq".to_owned(), Value::from(seq));
    }
    Ok(Arc::from(
        format!("id: {seq}\ndata: {payload}\n\n").as_str(),
    ))
}

impl EventHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// 广播一条事件，返回分配到的序号。事件不是 JSON 对象时照样发出（载荷里不会带 seq），
    /// 与 Node 端对原始值的展开行为一致。
    pub fn publish(&self, event: &Value) -> u64 {
        let mut state = self.lock();
        state.last_seq += 1;
        let seq = state.last_seq;
        let Ok(frame) = frame_of(seq, event) else {
            return seq;
        };
        state.replay_chars += frame.chars().count();
        state.replay.push_back(ReplayEvent {
            seq,
            frame: frame.clone(),
        });
        while state.replay.len() > SSE_REPLAY_MAX_EVENTS
            || state.replay_chars > SSE_REPLAY_MAX_CHARS
        {
            let Some(removed) = state.replay.pop_front() else {
                break;
            };
            state.replay_chars = state
                .replay_chars
                .saturating_sub(removed.frame.chars().count());
        }
        // 没有在线连接时 send 会报错，这不是故障
        let _ = self.sender.send(frame);
        seq
    }

    /// 供新连接决定补发范围：返回 (lastSeq, 需要重放的帧, 订阅端)。
    pub fn subscribe(&self) -> Subscription {
        let state = self.lock();
        Subscription {
            last_seq: state.last_seq,
            replay: state
                .replay
                .iter()
                .map(|event| ReplayFrame {
                    seq: event.seq,
                    frame: event.frame.clone(),
                })
                .collect(),
            receiver: self.sender.subscribe(),
        }
    }

    /// 当前最大序号（连接跟不上广播时用它发整流帧）。
    pub fn last_seq(&self) -> u64 {
        self.lock().last_seq
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HubState> {
        // 锁被毒化时序号与缓冲仍是最新的有效状态：缓存类数据，恢复使用即可
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 按客户端游标算出新连接在 `server.connected` 之后要先写的帧。
///
/// `requested` 为 None 表示客户端没有给出合法游标（Node 端此时把游标当 0）。
pub fn frames_after_connect(
    subscription: &Subscription,
    version: &str,
    requested: Option<u64>,
) -> Vec<Arc<str>> {
    let connected = serde_json::to_string(&ServerConnected::new(version, subscription.last_seq))
        .unwrap_or_else(|_| "{\"type\":\"server.connected\"}".to_owned());
    let mut frames = vec![Arc::from(format!("data: {connected}\n\n").as_str())];
    let Some(requested) = requested else {
        return frames;
    };
    let resync = |reason: &'static str| {
        let payload = serde_json::to_string(&ServerResync::new(reason, subscription.last_seq))
            .unwrap_or_else(|_| "{\"type\":\"server.resync\"}".to_owned());
        Arc::from(format!("id: {}\ndata: {payload}\n\n", subscription.last_seq).as_str())
    };
    if requested < subscription.last_seq {
        let first_available = subscription
            .replay
            .first()
            .map(|frame| frame.seq)
            .unwrap_or(subscription.last_seq + 1);
        if requested + 1 < first_available {
            // 缺口已被缓冲区淘汰：要求客户端整体重同步
            frames.push(resync("gap"));
        } else {
            frames.extend(
                subscription
                    .replay
                    .iter()
                    .filter(|frame| frame.seq > requested)
                    .map(|frame| frame.frame.clone()),
            );
        }
    } else if requested > subscription.last_seq {
        // 客户端记录的序号比服务端还大：服务端已重启
        frames.push(resync("restart"));
    }
    frames
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(text: &str) -> Value {
        serde_json::json!({ "type": "assistant_delta", "sessionId": "s", "delta": text })
    }

    fn publish_many(hub: &EventHub, count: u64) {
        for index in 0..count {
            hub.publish(&event(&index.to_string()));
        }
    }

    #[test]
    fn frames_carry_the_sequence_id_and_append_seq_to_the_payload() {
        let hub = EventHub::new();
        let seq = hub.publish(&event("hi"));
        assert_eq!(seq, 1);
        let frame = hub.subscribe().replay[0].frame.clone();
        assert_eq!(
            frame.as_ref(),
            "id: 1\ndata: {\"type\":\"assistant_delta\",\"sessionId\":\"s\",\"delta\":\"hi\",\"seq\":1}\n\n",
        );
        // 事件自带 seq 时被分配到的序号覆盖，而不是出现两个 seq
        let seq = hub.publish(&serde_json::json!({ "type": "x", "seq": 999 }));
        assert_eq!(seq, 2);
        assert_eq!(
            hub.subscribe().replay[1].frame.as_ref(),
            "id: 2\ndata: {\"type\":\"x\",\"seq\":2}\n\n",
        );
    }

    #[test]
    fn a_fresh_client_only_gets_server_connected() {
        let hub = EventHub::new();
        publish_many(&hub, 3);
        let subscription = hub.subscribe();
        let frames = frames_after_connect(&subscription, "1.7.0", None);
        assert_eq!(frames.len(), 1);
        assert_eq!(
            frames[0].as_ref(),
            "data: {\"type\":\"server.connected\",\"version\":\"1.7.0\",\"lastSeq\":3}\n\n",
        );
    }

    #[test]
    fn a_client_with_a_cursor_gets_exactly_the_missed_frames() {
        let hub = EventHub::new();
        publish_many(&hub, 5);
        let subscription = hub.subscribe();
        let frames = frames_after_connect(&subscription, "1.7.0", Some(2));
        assert_eq!(frames.len(), 4);
        assert!(
            frames[0]
                .as_ref()
                .starts_with("data: {\"type\":\"server.connected\"")
        );
        assert!(frames[1].as_ref().starts_with("id: 3\n"));
        assert!(frames[3].as_ref().starts_with("id: 5\n"));
        // 游标正好是最新序号：没有需要补发的
        assert_eq!(
            frames_after_connect(&subscription, "1.7.0", Some(5)).len(),
            1
        );
    }

    #[test]
    fn a_cursor_beyond_the_server_means_a_restart_resync() {
        let hub = EventHub::new();
        publish_many(&hub, 2);
        let subscription = hub.subscribe();
        let frames = frames_after_connect(&subscription, "1.7.0", Some(9));
        assert_eq!(frames.len(), 2);
        assert_eq!(
            frames[1].as_ref(),
            "id: 2\ndata: {\"type\":\"server.resync\",\"reason\":\"restart\",\"lastSeq\":2,\"seq\":2}\n\n",
        );
    }

    #[test]
    fn a_cursor_older_than_the_replay_window_means_a_gap_resync() {
        let hub = EventHub::new();
        publish_many(&hub, (SSE_REPLAY_MAX_EVENTS as u64) + 10);
        let subscription = hub.subscribe();
        assert_eq!(subscription.replay.len(), SSE_REPLAY_MAX_EVENTS);
        assert_eq!(subscription.replay[0].seq, 11);
        // 游标 3：它之后的 4..=10 已被淘汰
        let frames = frames_after_connect(&subscription, "1.7.0", Some(3));
        assert_eq!(frames.len(), 2);
        assert!(frames[1].as_ref().contains("\"reason\":\"gap\""));
        // 游标 10：恰好是缓冲区里最早一帧的前一个，可以完整补发
        let frames = frames_after_connect(&subscription, "1.7.0", Some(10));
        assert_eq!(frames.len(), 1 + SSE_REPLAY_MAX_EVENTS);
    }

    #[test]
    fn replay_is_also_bounded_by_total_characters() {
        let hub = EventHub::new();
        let big = "x".repeat(100_000);
        for _ in 0..60 {
            hub.publish(&event(&big));
        }
        let subscription = hub.subscribe();
        let chars: usize = subscription
            .replay
            .iter()
            .map(|frame| frame.frame.chars().count())
            .sum();
        assert!(chars <= SSE_REPLAY_MAX_CHARS);
        assert!(subscription.replay.len() < 60);
        // 保留的是最新的那些
        assert_eq!(subscription.replay.last().unwrap().seq, 60);
    }

    #[test]
    fn live_subscribers_receive_frames_in_order() {
        let hub = Arc::new(EventHub::new());
        let subscription = hub.subscribe();
        let mut receiver = subscription.receiver;
        publish_many(&hub, 3);
        let mut received = Vec::new();
        while let Ok(frame) = receiver.try_recv() {
            received.push(frame.as_ref().starts_with("id: "));
        }
        assert_eq!(received, [true, true, true]);
    }
}
