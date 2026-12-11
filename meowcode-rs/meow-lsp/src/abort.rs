//! `AbortSignal` 的最小实现（Node 的 `signal.aborted` + `abort` 事件）。
//!
//! 用 `watch` 通道而不是 `Notify`：abort 发生在「检查标志」和「开始等待」之间也不会丢唤醒，
//! 这正是 Node 的事件监听语义。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::watch;

#[derive(Clone)]
pub struct AbortSignal {
    inner: Arc<AbortInner>,
}

impl std::fmt::Debug for AbortSignal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AbortSignal")
            .field("aborted", &self.is_aborted())
            .finish()
    }
}

struct AbortInner {
    aborted: AtomicBool,
    state: watch::Sender<bool>,
}

impl Default for AbortSignal {
    fn default() -> Self {
        Self::new()
    }
}

impl AbortSignal {
    pub fn new() -> Self {
        let (state, _) = watch::channel(false);
        Self {
            inner: Arc::new(AbortInner {
                aborted: AtomicBool::new(false),
                state,
            }),
        }
    }

    pub fn abort(&self) {
        self.inner.aborted.store(true, Ordering::SeqCst);
        // send_replace 不会因为没有订阅者而失败。
        self.inner.state.send_replace(true);
    }

    pub fn is_aborted(&self) -> bool {
        self.inner.aborted.load(Ordering::SeqCst)
    }

    /// 已 abort 时立即返回，否则等到 abort。
    pub async fn wait(&self) {
        let mut receiver = self.inner.state.subscribe();
        if *receiver.borrow() {
            return;
        }
        let _ = receiver.changed().await;
    }
}
