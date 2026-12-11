//! 唯一的 spawn + 采集实现（对齐 `src/agent/exec/capture.ts`）。
//!
//! 只负责「退出码、超时、abort、上限、截断标志」—— 解码 / 截断 / 落盘属于工具适配层，
//! 执行面不认识 `ToolResult`。
//!
//! ANSI 清理放在采集之前：ESC 序列全是 ASCII，先清再攒不会破坏多字节字符，
//! 也让 1MB 上限算的是真正有意义的字节。

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use meow_sandbox::exec::{ExecResult, ExecSpec};

use crate::encoding::CleanSink;

/// 等 taskkill 收工的上限：杀进程树要真等到位（否则孙进程成孤儿），
/// 但也不能让 settle 无限期挂住。
const KILL_GRACE_MS: u64 = 300;
/// 进程退出后给读线程把管道读完的宽限（等价 Node 的 `close` 事件）。
const DRAIN_GRACE_MS: u64 = 2_000;

/// 超时移交时已经采集到的输出（已清过 ANSI）。
#[derive(Debug, Clone, Default)]
pub struct CaptureHandoff {
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub capped: bool,
}

/// 交给后台任务接着读的前台进程。
///
/// Node 交出去的是 `ChildProcess`（还能 `child.kill()`、继续监听 data / close）；
/// Rust 侧没有可转移的流对象，所以交出去的是「pid + 原始字节通道 + 退出码通道」，
/// 语义一一对应：读到的字节、退出码、以及按 pid 杀整棵树。
pub struct PromotedProcess {
    pub pid: u32,
    /// 原始字节块；`None` 表示 EOF
    pub stdout: Receiver<Option<Vec<u8>>>,
    pub stderr: Receiver<Option<Vec<u8>>>,
    /// 进程退出码；`None` = 被信号杀死 / 无退出码
    pub exit: Receiver<Option<i32>>,
}

/// 超时移交钩子：返回 `false` 等价 Node 的 `onTimeout` 抛错 —— 接管失败就当普通超时处理，
/// 杀掉，避免留下没人管的进程。
pub type OnTimeout = Box<dyn FnOnce(PromotedProcess, CaptureHandoff) -> bool + Send>;

/// `runCapture` 的结果：`ExecResult` + 是否已移交给后台任务。
#[derive(Debug, Clone, Default)]
pub struct CaptureOutcome {
    pub exec: ExecResult,
    /// 超时后子进程已交给 `onTimeout` 继续跑：输出和退出码要从那个后台任务里取
    pub promoted: bool,
}

/// 读线程与「移交给后台任务」之间的开关：激活前写采集 sink，激活后转发**原始字节**。
#[derive(Default)]
struct HandoffSwitch {
    active: AtomicBool,
    slot: Mutex<Option<Sender<Option<Vec<u8>>>>>,
}

impl HandoffSwitch {
    fn activate(&self, sender: Sender<Option<Vec<u8>>>) {
        *self.slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(sender);
        self.active.store(true, Ordering::SeqCst);
    }

    fn deactivate(&self) {
        self.active.store(false, Ordering::SeqCst);
        *self.slot.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    fn sender(&self) -> Option<Sender<Option<Vec<u8>>>> {
        self.slot
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .cloned()
    }
}

struct ReaderHandle {
    done: Receiver<()>,
    join: Option<std::thread::JoinHandle<()>>,
}

fn spawn_reader<R: Read + Send + 'static>(
    mut stream: R,
    sink: Arc<Mutex<CleanSink>>,
    switch: Arc<HandoffSwitch>,
) -> ReaderHandle {
    let (done_tx, done_rx) = mpsc::channel();
    let join = std::thread::spawn(move || {
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    let chunk = &buffer[..count];
                    if switch.active.load(Ordering::SeqCst) {
                        if let Some(tx) = switch.sender() {
                            if tx.send(Some(chunk.to_vec())).is_err() {
                                return;
                            }
                        }
                    } else if let Ok(mut guard) = sink.lock() {
                        guard.push(chunk);
                    }
                }
                Err(_) => break,
            }
        }
        if switch.active.load(Ordering::SeqCst) {
            if let Some(tx) = switch.sender() {
                let _ = tx.send(None);
            }
        }
        let _ = done_tx.send(());
    });
    ReaderHandle {
        done: done_rx,
        join: Some(join),
    }
}

/// `runCapture(spec, signal, onTimeout)`
pub fn run_capture(
    spec: &ExecSpec,
    aborted: Option<Arc<AtomicBool>>,
    on_timeout: Option<OnTimeout>,
) -> CaptureOutcome {
    let started_at = Instant::now();
    let stdout_sink = Arc::new(Mutex::new(CleanSink::new(spec.max_capture_bytes)));
    let stderr_sink = Arc::new(Mutex::new(CleanSink::new(spec.max_capture_bytes)));
    let stdout_switch = Arc::new(HandoffSwitch::default());
    let stderr_switch = Arc::new(HandoffSwitch::default());

    let mut command = Command::new(&spec.file);
    command
        .args(&spec.args)
        .current_dir(&spec.cwd)
        .env_clear()
        .envs(
            spec.env
                .iter()
                .map(|(key, value)| (key.clone(), value.as_str().unwrap_or_default().to_string())),
        )
        .stdin(if spec.close_stdin {
            // closeStdin 时 stdin 直接 EOF，避免命令读 stdin 一直挂到超时
            Stdio::null()
        } else {
            Stdio::piped()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    apply_spawn_flags(&mut command, spec.windows_hide.unwrap_or(true));

    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return CaptureOutcome {
                exec: ExecResult {
                    code: None,
                    spawn_error: Some(error.to_string()),
                    duration_ms: started_at.elapsed().as_millis() as i64,
                    timeout_ms: Some(spec.timeout_ms),
                    ..ExecResult::default()
                },
                promoted: false,
            };
        }
    };
    let pid = child.id();
    let stdout_reader = child
        .stdout
        .take()
        .map(|stream| spawn_reader(stream, Arc::clone(&stdout_sink), Arc::clone(&stdout_switch)));
    let stderr_reader = child
        .stderr
        .take()
        .map(|stream| spawn_reader(stream, Arc::clone(&stderr_sink), Arc::clone(&stderr_switch)));

    let (exit_tx, exit_rx) = mpsc::channel::<Option<i32>>();
    let waiter = std::thread::spawn(move || {
        let code = child.wait().ok().and_then(|status| status.code());
        let _ = exit_tx.send(code);
    });

    // 已经中止：Node 也是先 spawn 再判（`if (spec.signal?.aborted) onAbort()`）
    let already_aborted = aborted
        .as_ref()
        .map(|flag| flag.load(Ordering::SeqCst))
        .unwrap_or(false);

    let deadline = started_at + Duration::from_millis(spec.timeout_ms.max(0) as u64);
    let mut timed_out = false;
    let mut was_aborted = already_aborted;
    let mut code: Option<i64> = None;
    let mut exit_rx = Some(exit_rx);

    if !was_aborted {
        while let Some(rx) = exit_rx.as_ref() {
            match rx.recv_timeout(Duration::from_millis(10)) {
                Ok(value) => {
                    code = value.map(i64::from);
                    exit_rx = None;
                    break;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    exit_rx = None;
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if aborted
                .as_ref()
                .map(|flag| flag.load(Ordering::SeqCst))
                .unwrap_or(false)
            {
                was_aborted = true;
                break;
            }
            if Instant::now() >= deadline {
                timed_out = true;
                break;
            }
        }
    }

    // 超时且有移交钩子：先把已采集的字节收干净，再把还活着的进程交出去
    if timed_out {
        if let Some(hook) = on_timeout {
            flush_sinks(&stdout_sink, &stderr_sink);
            let captured = CaptureHandoff {
                stdout: concat_head_tail(&stdout_sink),
                stderr: concat_head_tail(&stderr_sink),
                capped: sink_capped(&stdout_sink) || sink_capped(&stderr_sink),
            };
            let (stdout_tx, stdout_rx) = mpsc::channel();
            let (stderr_tx, stderr_rx) = mpsc::channel();
            stdout_switch.activate(stdout_tx);
            stderr_switch.activate(stderr_tx);
            let promoted = PromotedProcess {
                pid,
                stdout: stdout_rx,
                stderr: stderr_rx,
                exit: exit_rx.take().unwrap_or_else(|| {
                    let (_tx, rx) = mpsc::channel();
                    rx
                }),
            };
            if hook(promoted, captured) {
                // handoff：不能再拆它的管道，读线程与等待线程都归后台任务
                return CaptureOutcome {
                    exec: snapshot(
                        &stdout_sink,
                        &stderr_sink,
                        started_at,
                        spec,
                        None,
                        false,
                        false,
                    ),
                    promoted: true,
                };
            }
            // 接管失败：杀掉，避免留下没人管的进程
            stdout_switch.deactivate();
            stderr_switch.deactivate();
        }
    }

    if timed_out || was_aborted {
        crate::process_tree::kill_process_tree(pid);
        // 等 taskkill 真的把整棵树带走再回执（有上限，不会一直等）
        if let Some(rx) = exit_rx.take() {
            let _ = rx.recv_timeout(Duration::from_millis(KILL_GRACE_MS));
        }
    }
    let _ = waiter.join();
    join_reader(stdout_reader);
    join_reader(stderr_reader);

    CaptureOutcome {
        exec: snapshot(
            &stdout_sink,
            &stderr_sink,
            started_at,
            spec,
            code,
            timed_out && !was_aborted,
            was_aborted,
        ),
        promoted: false,
    }
}

#[allow(clippy::too_many_arguments)]
fn snapshot(
    stdout_sink: &Arc<Mutex<CleanSink>>,
    stderr_sink: &Arc<Mutex<CleanSink>>,
    started_at: Instant,
    spec: &ExecSpec,
    code: Option<i64>,
    timed_out: bool,
    aborted: bool,
) -> ExecResult {
    ExecResult {
        stdout: sink_buffer(stdout_sink),
        stderr: sink_buffer(stderr_sink),
        stdout_tail: sink_tail(stdout_sink),
        stderr_tail: sink_tail(stderr_sink),
        stdout_omitted_bytes: sink_omitted(stdout_sink),
        stderr_omitted_bytes: sink_omitted(stderr_sink),
        code,
        timed_out,
        aborted,
        capped: sink_capped(stdout_sink) || sink_capped(stderr_sink),
        spawn_error: None,
        duration_ms: started_at.elapsed().as_millis() as i64,
        timeout_ms: Some(spec.timeout_ms),
        sandbox_unavailable: None,
    }
}

#[cfg(windows)]
fn apply_spawn_flags(command: &mut Command, windows_hide: bool) {
    use std::os::windows::process::CommandExt;
    // CREATE_NO_WINDOW：模型起的命令不能弹控制台窗口
    if windows_hide {
        command.creation_flags(0x0800_0000);
    }
}

#[cfg(unix)]
fn apply_spawn_flags(command: &mut Command, _windows_hide: bool) {
    use std::os::unix::process::CommandExt;
    // POSIX 上 killProcessTree 依赖进程组；Windows 下 detached 反而会多一个控制台
    command.process_group(0);
}

#[cfg(not(any(windows, unix)))]
fn apply_spawn_flags(_command: &mut Command, _windows_hide: bool) {}

fn join_reader(handle: Option<ReaderHandle>) {
    let Some(mut handle) = handle else { return };
    // Node 在 settle 后 destroy 管道；这里给读线程一个有上限的收尾窗口，
    // 超时就放弃（进程树已被杀，剩余字节不会再有意义）。
    let _ = handle
        .done
        .recv_timeout(Duration::from_millis(DRAIN_GRACE_MS));
    if let Some(join) = handle.join.take() {
        let _ = join.join();
    }
}

fn flush_sinks(stdout: &Arc<Mutex<CleanSink>>, stderr: &Arc<Mutex<CleanSink>>) {
    if let Ok(mut guard) = stdout.lock() {
        guard.flush();
    }
    if let Ok(mut guard) = stderr.lock() {
        guard.flush();
    }
}

fn concat_head_tail(sink: &Arc<Mutex<CleanSink>>) -> Vec<u8> {
    let Ok(guard) = sink.lock() else {
        return Vec::new();
    };
    let mut out = guard.buffer();
    out.extend_from_slice(&guard.tail());
    out
}

fn sink_buffer(sink: &Arc<Mutex<CleanSink>>) -> Vec<u8> {
    sink.lock().map(|guard| guard.buffer()).unwrap_or_default()
}

fn sink_tail(sink: &Arc<Mutex<CleanSink>>) -> Vec<u8> {
    sink.lock().map(|guard| guard.tail()).unwrap_or_default()
}

fn sink_omitted(sink: &Arc<Mutex<CleanSink>>) -> usize {
    sink.lock()
        .map(|guard| guard.omitted_bytes())
        .unwrap_or_default()
}

fn sink_capped(sink: &Arc<Mutex<CleanSink>>) -> bool {
    sink.lock().map(|guard| guard.capped()).unwrap_or_default()
}
