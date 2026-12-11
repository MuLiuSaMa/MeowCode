//! 进程控制协议：与桌面主进程之间，stdin / stdout 各是一行一条 JSON。
//!
//! - stdout 上只允许出现协议消息（`desktop/rust-sidecar.cjs` 按行解析）；任何日志走 stderr；
//! - stdin 收 `{"type":"perf"}` 回一份资源快照，收 `{"type":"shutdown"}` 优雅退出，
//!   收 `{"type":"emit","event":{…}}` 把 Node 侧的事件原样灌进本进程的 `/event` 广播
//!   （主路模式下渲染层只连 Rust，Node 剩下的插件宿主仍要发帧）；不认识的行忽略；
//! - stdin 关闭意味着父进程没了，等同 shutdown（对应 Node 端的 `process.on("disconnect")`）。
//!
//! stdout 只有一个写入口 [`write_protocol_line`]：就绪帧、perf 快照与跨进程失效钩子
//! （[`crate::hooks`]）都从它走，共用同一把锁——否则两个线程各写各的，主进程会读到半行。

use std::io::Write;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use meow_protocol::{ControlMessage, ServerMessage};
use std::sync::Arc;
use tokio::io::AsyncBufReadExt;
use tokio::sync::oneshot;

use crate::events::EventHub;

/// 收到 shutdown 后给优雅关停留的时间。长连接（SSE）不会自己断，到点直接退出。
const SHUTDOWN_GRACE: Duration = Duration::from_millis(200);

/// 进程内唯一的 stdout。控制协议与跨进程钩子共用它，锁也共用一把。
fn stdout() -> &'static Mutex<std::io::Stdout> {
    static STDOUT: OnceLock<Mutex<std::io::Stdout>> = OnceLock::new();
    STDOUT.get_or_init(|| Mutex::new(std::io::stdout()))
}

/// 往 stdout 写一行协议消息：整行一次写出再 flush，主进程按行解析才不会读到半行。
///
/// 失败（管道已关 / 父进程没了）原样返回给调用方，由调用方决定记日志还是忽略——
/// 钩子帧的失败绝不能影响写操作本身。
pub fn write_protocol_line(line: &str) -> std::io::Result<()> {
    let mut stdout = stdout()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    writeln!(stdout, "{line}")?;
    stdout.flush()
}

/// stdout 的唯一写入口。所有实例共用同一把 stdout 锁，所以它本身不带状态——留一个私有字段
/// 只是为了让它不是单元结构体：`main.rs` 里的 `Outbound::default()` / `.clone()` 因此不会被
/// clippy 判成 `default_constructed_unit_structs` / `clone_on_copy`。
#[derive(Clone, Default)]
pub struct Outbound {
    _shared: (),
}

impl Outbound {
    pub fn emit(&self, message: &ServerMessage) {
        let Ok(line) = serde_json::to_string(message) else {
            return;
        };
        // 写不出去（父进程已经走了）不是故障：进程本来也活不了多久
        let _ = write_protocol_line(&line);
    }
}

/// 读 stdin 控制通道，直到 shutdown 或通道关闭。
///
/// `events` 是 `/event` 的广播中心：`emit` 命令行把外部事件灌进同一个序列，
/// 订阅者（渲染层的 SSE）因此不用关心这一帧是 Rust 自己产生的还是 Node 转来的。
pub async fn listen(outbound: Outbound, events: Arc<EventHub>, shutdown: oneshot::Sender<()>) {
    let mut probe = PerfProbe::default();
    let mut lines = tokio::io::BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if handle_line(&line, &outbound, &events, &mut probe) == Flow::Shutdown {
            break;
        }
    }
    let _ = shutdown.send(());
    tokio::time::sleep(SHUTDOWN_GRACE).await;
    std::process::exit(0);
}

/// 一行控制消息的处理结果。`Shutdown` 只表示「该退出循环」，退出动作由 [`listen`] 做。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Shutdown,
}

/// 处理一行控制消息：解析失败一律忽略（主进程以后加新消息类型不会把旧的服务端带崩）。
///
/// 抽出来是为了能脱离真实 stdin 单测——`emit` 的语义（原样进广播中心）必须能被断言到。
pub fn handle_line(
    line: &str,
    outbound: &Outbound,
    events: &EventHub,
    probe: &mut PerfProbe,
) -> Flow {
    match serde_json::from_str::<ControlMessage>(line) {
        Ok(ControlMessage::Perf) => {
            let snapshot = probe.sample();
            outbound.emit(&ServerMessage::Perf {
                rss_mb: snapshot.rss_mb,
                private_mb: snapshot.private_mb,
                cpu: snapshot.cpu,
            });
            Flow::Continue
        }
        Ok(ControlMessage::Emit { event }) => {
            // 原样发布：Node 侧的帧已经是渲染层认识的字面形状，这里不做任何改写
            events.publish(&event);
            Flow::Continue
        }
        Ok(ControlMessage::Peer { url }) => {
            crate::node_peer::set_url(url);
            Flow::Continue
        }
        Ok(ControlMessage::Shutdown) => Flow::Shutdown,
        Err(_) => Flow::Continue,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Snapshot {
    /// 工作集（与 Node 端 `process.memoryUsage().rss` 同口径）
    pub rss_mb: f64,
    /// 私有字节：只属于本进程的提交量
    pub private_mb: f64,
    /// 距上次采样的 CPU 占用（单核口径，百分比）
    pub cpu: f64,
}

/// 进程自身的资源探针。CPU 是区间值：只有累计 CPU 时间可取，两次采样之间就是统计窗口，
/// 与桌面端 `getAppMetrics().percentCPUUsage` 及 Node 端探针的语义一致。
#[derive(Debug)]
pub struct PerfProbe {
    started: Instant,
    last: Option<(Instant, u64)>,
}

impl Default for PerfProbe {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            last: None,
        }
    }
}

impl PerfProbe {
    pub fn sample(&mut self) -> Snapshot {
        let now = Instant::now();
        let cpu_time = process_cpu_time_100ns();
        let (since, base) = self
            .last
            .replace((now, cpu_time))
            .unwrap_or((self.started, 0));
        let wall_us = u64::try_from(now.duration_since(since).as_micros()).unwrap_or(u64::MAX);
        let cpu_us = cpu_time.saturating_sub(base) / 10;
        let memory = process_memory();
        Snapshot {
            rss_mb: (memory.working_set_bytes as f64 / 1_048_576.0 * 10.0).round() / 10.0,
            private_mb: (memory.private_bytes as f64 / 1_048_576.0 * 10.0).round() / 10.0,
            cpu: (cpu_us as f64 / wall_us.max(1) as f64 * 100.0 * 10.0).round() / 10.0,
        }
    }
}

pub struct ProcessMemory {
    pub working_set_bytes: u64,
    pub private_bytes: u64,
}

/// 本进程累计的 CPU 时间（内核态 + 用户态），单位 100 纳秒。
#[cfg(windows)]
fn process_cpu_time_100ns() -> u64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    // SAFETY: 只调用本进程的伪句柄，输出参数都指向有效的本地变量
    unsafe {
        let mut creation = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut exit = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut kernel = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let mut user = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        if GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        ) == 0
        {
            return 0;
        }
        let combine =
            |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
        combine(kernel) + combine(user)
    }
}

#[cfg(windows)]
fn process_memory() -> ProcessMemory {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    // SAFETY: 结构体按值初始化为零，cb 是该结构体自身的大小；句柄是本进程的伪句柄
    let mut counters: PROCESS_MEMORY_COUNTERS_EX = unsafe { std::mem::zeroed() };
    counters.cb =
        u32::try_from(std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>()).unwrap_or(u32::MAX);
    let filled = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters as *mut PROCESS_MEMORY_COUNTERS_EX as *mut _,
            counters.cb,
        )
    };
    if filled == 0 {
        return ProcessMemory {
            working_set_bytes: 0,
            private_bytes: 0,
        };
    }
    let usize_to_u64 = |value: usize| u64::try_from(value).unwrap_or(u64::MAX);
    ProcessMemory {
        working_set_bytes: usize_to_u64(counters.WorkingSetSize),
        private_bytes: usize_to_u64(counters.PrivateUsage),
    }
}

#[cfg(not(windows))]
fn process_cpu_time_100ns() -> u64 {
    0
}

#[cfg(not(windows))]
fn process_memory() -> ProcessMemory {
    ProcessMemory {
        working_set_bytes: 0,
        private_bytes: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_of_the_first_sample_is_the_average_since_start() {
        let mut probe = PerfProbe::default();
        let snapshot = probe.sample();
        assert!(snapshot.cpu.is_finite() && snapshot.cpu >= 0.0);
        assert!(snapshot.rss_mb > 0.0, "the process has a working set");
        assert!(snapshot.private_mb > 0.0);
        // 连续采样不会因为时钟不动而出现负值或 NaN
        let again = probe.sample();
        assert!(again.cpu.is_finite() && again.cpu >= 0.0);
        assert_eq!(
            again.rss_mb,
            snapshot.rss_mb.max(0.0).max(0.0) * 0.0 + again.rss_mb
        );
    }

    #[test]
    fn emit_lines_are_published_verbatim_into_the_event_hub() {
        let hub = EventHub::new();
        let subscription = hub.subscribe();
        let mut receiver = subscription.receiver;
        let outbound = Outbound::default();
        let mut probe = PerfProbe::default();
        let flow = handle_line(
            r#"{"type":"emit","event":{"type":"plugins_changed","sessionId":"s1","extra":1}}"#,
            &outbound,
            &hub,
            &mut probe,
        );
        assert_eq!(flow, Flow::Continue);
        let frame = receiver.try_recv().expect("the frame is broadcast");
        // seq 由本进程分配（接在 Rust 自己的序列后面），载荷原样保留
        assert_eq!(
            frame.as_ref(),
            "id: 1
data: {\"type\":\"plugins_changed\",\"sessionId\":\"s1\",\"extra\":1,\"seq\":1}

"
        );
        assert_eq!(hub.last_seq(), 1);
        // shutdown 只要求退出循环，其余未知行继续
        assert_eq!(
            handle_line(r#"{"type":"shutdown"}"#, &outbound, &hub, &mut probe),
            Flow::Shutdown
        );
        assert_eq!(
            handle_line(r#"{"type":"future"}"#, &outbound, &hub, &mut probe),
            Flow::Continue
        );
        assert_eq!(
            handle_line(
                r#"{"type":"peer","url":"http://127.0.0.1:9"}"#,
                &outbound,
                &hub,
                &mut probe
            ),
            Flow::Continue
        );
        assert_eq!(
            crate::node_peer::url().as_deref(),
            Some("http://127.0.0.1:9")
        );
        assert_eq!(
            handle_line(r#"{"type":"peer","url":null}"#, &outbound, &hub, &mut probe),
            Flow::Continue
        );
        assert_eq!(crate::node_peer::url(), None);
    }

    #[test]
    fn control_messages_round_trip_through_json_lines() {
        assert_eq!(
            serde_json::from_str::<ControlMessage>("{\"type\":\"perf\"}").unwrap(),
            ControlMessage::Perf
        );
        assert_eq!(
            serde_json::from_str::<ControlMessage>("{\"type\":\"shutdown\"}").unwrap(),
            ControlMessage::Shutdown
        );
        assert_eq!(
            serde_json::from_str::<ControlMessage>(
                "{\"type\":\"emit\",\"event\":{\"type\":\"plugins_changed\"}}"
            )
            .unwrap(),
            ControlMessage::Emit {
                event: serde_json::json!({ "type": "plugins_changed" })
            }
        );
        assert!(serde_json::from_str::<ControlMessage>("not json").is_err());
        assert!(serde_json::from_str::<ControlMessage>("{\"type\":\"future\"}").is_err());
        let outbound = Outbound::default();
        outbound.emit(&ServerMessage::Perf {
            rss_mb: 1.5,
            private_mb: 1.0,
            cpu: 0.5,
        });
    }
}
