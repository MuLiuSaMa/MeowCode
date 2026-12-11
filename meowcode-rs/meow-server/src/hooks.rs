//! 跨进程失效钩子：Rust 做完写操作后通知 Node 侧失效缓存 / 重载插件。
//!
//! Node 侧要做的四件事（`src/server/server.ts`）：
//!  - `InstructionsChanged` → `invalidateInstructions()`（`server.ts:1220-1226`）
//!  - `HarnessChanged` → `runtime.refreshHarness(true)`
//!  - `PluginsChanged` → `pluginSystem.reload()` + `runtime.rebuildToolCatalog("plugin_reload")`
//!    + SSE `plugins_changed`
//!  - `GitChanged` → SSE `git_changed`（Node 的 git 写路由原本直接 `broadcast`）
//!
//! **合并语义必须留在 Rust**：`src/plugins/hooks.ts:126-188` 的 transform 链、block 短路、
//! permission 折叠（deny > ask > allow）都是纯函数；Node 侧车只负责执行 handler。
//!
//! # 传输
//!
//! Rust → sidecar → Node，一条链路三段：
//!
//! 1. **Rust → sidecar**：走 stdout，一行一条 JSON——与进程控制协议（[`crate::control`]）
//!    同一条通道、同一个写入口，所以侧车那边不用多开一个管道：
//!    ```text
//!    {"type":"hook","kind":"instructions_changed"}
//!    ```
//!    键序固定（`type` 在前），`kind` 只有四个取值，见 [`HookKind::as_str`]。
//! 2. **sidecar → Node**：`desktop/rust-sidecar.cjs` 在既有的 stdout 行处理器里认出
//!    `type === "hook"`，原样转给 `setHookSink()` 注册的出口；桌面主进程把它
//!    `serverProcess.send(...)` 给 fork 出来的 Node 服务端。
//! 3. **Node**：`src/server/server.ts` 的 `onProcessMessage` 收到 `{ type: "hook", kind }`
//!    后执行对应 handler；不认识的 `kind` 忽略。
//!
//! 为什么不让 Rust 直接找 Node：Node 服务端监听的是系统分配的临时端口，Rust 拿不到；
//! 唯一同时握着两个进程句柄的是侧车，帧从它那里过一趟最省事，也不用给旁路加反向连接。
//!
//! # 失败处理
//!
//! 帧写不出去（管道已关 / 侧车没起来 / 主进程没接出口）**只记 stderr 日志**：
//! [`notify`] 没有返回值，调用方的写操作已经落盘了，绝不能因为通知失败而回滚或报错。
//! Node 侧反过来也一样——收到不认识的帧当没看见，旁路没起来时一切照旧。

use std::sync::{Mutex, OnceLock};

use serde::Serialize;

use crate::control::write_protocol_line;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookKind {
    /// 规则文件被写 / 删：Node 侧的指令缓存要失效
    InstructionsChanged,
    /// 架构图被写 / 删 / 改名：Node 侧要 `refreshHarness(true)`
    HarnessChanged,
    /// 插件被装 / 卸 / 启停：Node 侧要重载插件系统并重建工具目录
    PluginsChanged,
    /// Git 写操作成功：Node 侧要往 SSE 广播 `{type:"git_changed"}`
    GitChanged,
}

impl HookKind {
    /// 线上取值（帧里的 `kind`）。加新钩子时同时补 Node 侧 `applyRustHook` 的分支。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InstructionsChanged => "instructions_changed",
            Self::HarnessChanged => "harness_changed",
            Self::PluginsChanged => "plugins_changed",
            Self::GitChanged => "git_changed",
        }
    }
}

/// 帧的线上形态。字段顺序即输出顺序：`type` 在前，`kind` 在后。
#[derive(Debug, Clone, Copy, Serialize)]
struct HookFrame {
    #[serde(rename = "type")]
    message: &'static str,
    kind: &'static str,
}

/// 一帧的 JSON 文本（不含换行）。[`notify`] 与测试共用，保证两边序列化的是同一个东西。
pub fn frame_line(kind: HookKind) -> String {
    serde_json::to_string(&HookFrame {
        message: "hook",
        kind: kind.as_str(),
    })
    .unwrap_or_else(|_| format!(r#"{{"type":"hook","kind":"{}"}}"#, kind.as_str()))
}

/// 帧的出口：生产环境是 stdout；测试换一个进程内收集器。
type Sink = Box<dyn Fn(&str) + Send + Sync>;

fn sink_cell() -> &'static Mutex<Sink> {
    static CELL: OnceLock<Mutex<Sink>> = OnceLock::new();
    CELL.get_or_init(|| Mutex::new(Box::new(write_to_stdout)))
}

/// 默认出口：stdout 一行。失败只记日志——写操作已经成功了，不能因为通知失败而失败。
fn write_to_stdout(line: &str) {
    if let Err(error) = write_protocol_line(line) {
        eprintln!("[meow-agent-server] hook frame dropped: {error}");
    }
}

/// 换掉帧的出口（测试用）。生产环境不调用，`notify` 照常走 stdout。
///
/// 侧车没接出口时不需要在这里兜底：那属于「通知丢了」，按约定只记日志。
pub fn set_sink(sink: impl Fn(&str) + Send + Sync + 'static) {
    let mut current = sink_cell()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *current = Box::new(sink);
}

/// 通知 Node 侧失效。失败只记日志，绝不让写操作本身失败。
///
/// 同步且不返回值：调用方写完盘就调它，不等 Node 确认（Node 侧的缓存失效是幂等的，
/// 下一轮回合读指令时自然会重新读盘）。
pub fn notify(kind: HookKind) {
    let line = frame_line(kind);
    let sink = sink_cell()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // 出口自己炸了（写 stdout 之外的意外、测试里的假出口）也不能把已经落盘的写操作带崩：
    // 兜住、记一行日志、照常返回。锁被毒化也没关系——下一次 notify 会恢复使用。
    let delivered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(&line)));
    if delivered.is_err() {
        eprintln!(
            "[meow-agent-server] hook sink panicked for {}; the write already succeeded.",
            kind.as_str()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// 出口是进程级的：同一批用例里改它的必须串行，否则互相会读到对方的收集器。
    static SINK_LOCK: Mutex<()> = Mutex::new(());

    fn lock_sink() -> std::sync::MutexGuard<'static, ()> {
        SINK_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn frames_are_one_json_object_per_line_with_type_first() {
        assert_eq!(
            frame_line(HookKind::InstructionsChanged),
            r#"{"type":"hook","kind":"instructions_changed"}"#
        );
        assert_eq!(
            frame_line(HookKind::HarnessChanged),
            r#"{"type":"hook","kind":"harness_changed"}"#
        );
        assert_eq!(
            frame_line(HookKind::PluginsChanged),
            r#"{"type":"hook","kind":"plugins_changed"}"#
        );
        assert_eq!(
            frame_line(HookKind::GitChanged),
            r#"{"type":"hook","kind":"git_changed"}"#
        );
        // 帧里只有这两个键：侧车与 Node 侧按 type 分流，按 kind 选 handler
        let parsed: serde_json::Value =
            serde_json::from_str(&frame_line(HookKind::InstructionsChanged)).unwrap();
        assert_eq!(parsed.as_object().unwrap().len(), 2);
    }

    #[test]
    fn notify_goes_through_the_installed_sink() {
        let _guard = lock_sink();
        let frames = Arc::new(Mutex::new(Vec::<String>::new()));
        let collector = Arc::clone(&frames);
        set_sink(move |line| collector.lock().unwrap().push(line.to_owned()));

        notify(HookKind::InstructionsChanged);
        notify(HookKind::PluginsChanged);

        let frames = frames.lock().unwrap();
        assert_eq!(
            *frames,
            [
                r#"{"type":"hook","kind":"instructions_changed"}"#,
                r#"{"type":"hook","kind":"plugins_changed"}"#,
            ]
        );
    }

    #[test]
    fn a_failing_sink_never_propagates() {
        let _guard = lock_sink();
        // 侧车没了 / 出口自己 panic：notify 照样返回，写操作不受影响。
        // 这条用例会往 stderr 打一行 panic 栈——那是 catch_unwind 之前默认 panic 钩子打的，
        // 测试本身仍然是通过的。
        set_sink(|_| panic!("the sidecar is gone"));
        notify(HookKind::HarnessChanged);

        // panic 毒化了那把锁：下一个出口照常能用
        let frames = Arc::new(Mutex::new(Vec::<String>::new()));
        let collector = Arc::clone(&frames);
        set_sink(move |line| collector.lock().unwrap().push(line.to_owned()));
        notify(HookKind::HarnessChanged);
        assert_eq!(
            *frames.lock().unwrap(),
            [r#"{"type":"hook","kind":"harness_changed"}"#]
        );
    }
}
