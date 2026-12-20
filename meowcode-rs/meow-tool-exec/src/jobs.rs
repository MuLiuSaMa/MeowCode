//! 后台任务（job）管理器（对齐 `src/agent/jobs.ts`）。
//!
//! 桌面端由主进程的 job-host 持有 PTY（用户可在终端页签接管），无桌面环境（CLI / 测试）
//! 回落到本地子进程管理器，接口一致。输出只保留尾部 256KB；模型用 offset 增量读，
//! 不重复回灌。
//!
//! 缓冲一律按 **UTF-16 码元** 记账：Node 的 `job.buffer` 是 JS 字符串，`length` /
//! `slice` 都是码元口径，`job-tools` 的 `max_chars` 截断也建立在这个长度上。

use std::collections::HashMap;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::capture::PromotedProcess;
use crate::run_command::ToolResult;

pub const JOB_BUFFER_MAX_CHARS: usize = 256 * 1024;
/// 本地 job 并发上限：每个 job 都是一个真进程，无上限等于允许模型 fork 炸弹。
pub const MAX_LOCAL_JOBS: usize = 8;
/// 已退出 job 的保留时长：给模型留出读尾部输出的时间，之后回收。
pub const JOB_RETENTION_MS: u64 = 10 * 60 * 1000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobInfo {
    pub id: String,
    pub command: String,
    pub cwd: Option<String>,
    pub started_at: Option<String>,
    pub exited: bool,
    pub code: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobChunk {
    pub data: String,
    pub offset: usize,
    pub buffer_start: usize,
    pub truncated: bool,
    pub exited: bool,
    pub code: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitUntil {
    /// 攒到进程退出或到点
    Exit,
    /// 一有新输出就返回
    Output,
}

#[derive(Debug, Clone, Copy)]
pub struct JobWaitOptions {
    /// 从哪个 offset 之后开始看；省略 = 只看这次调用之后的新输出
    pub offset: Option<usize>,
    pub timeout_ms: i64,
    pub until: WaitUntil,
}

pub struct StartJobInput {
    pub command: String,
    pub cwd: Option<String>,
}

pub struct StartedJob {
    pub id: String,
    pub shell: Option<String>,
}

/// 把超时的前台进程接管成本地 job 的入参。
pub struct AdoptJobInput {
    pub command: String,
    pub cwd: String,
    pub process: PromotedProcess,
    /// 超时前已经采集到的输出（已清 ANSI）
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// `JobManager`
pub trait JobManager: Send + Sync {
    fn start(&self, input: StartJobInput) -> Result<StartedJob, String>;
    fn read(&self, id: &str, offset: Option<usize>) -> Option<JobChunk>;
    /// 阻塞等待：有新输出（until=output）、退出或到点返回；job 不存在返回 `None`
    fn wait(&self, id: &str, options: JobWaitOptions) -> Option<JobChunk>;
    fn write(&self, id: &str, data: &str) -> Result<(), String>;
    /// 调整终端尺寸；只有真 PTY（桌面 job-host）支持，本地管道返回 false
    fn resize(&self, _id: &str, _cols: i64, _rows: i64) -> Result<bool, String> {
        Ok(false)
    }
    /// 是否实现了 `resize`（Node 的 `manager.resize?` 可缺省）
    fn has_resize(&self) -> bool {
        true
    }
    fn kill(&self, id: &str) -> Result<(), String>;
    fn list(&self) -> Vec<JobInfo>;
    /// 是否实现了 `adopt`（Node 的 `manager.adopt?` 可缺省）
    fn has_adopt(&self) -> bool {
        false
    }
    fn adopt(&self, _input: AdoptJobInput) -> Result<String, String> {
        Err("No job manager can adopt a promoted command.".to_string())
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

static UNIQUE: AtomicU64 = AtomicU64::new(0);

/// `job-${Date.now().toString(36)}-${randomUUID().slice(0, 6)}`
fn new_job_id() -> String {
    format!("job-{}-{}", to_base36(now_ms()), random_hex6())
}

fn to_base36(mut value: u64) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_string();
    }
    let mut out = Vec::new();
    while value > 0 {
        out.push(DIGITS[(value % 36) as usize]);
        value /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

fn random_hex6() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos
        ^ ((std::process::id() as u64) << 32)
        ^ UNIQUE
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    format!("{:06x}", (mixed >> 16) & 0xff_ffff)
}

struct LocalJob {
    command: String,
    cwd: String,
    started_at: String,
    /// 保留的尾部缓冲（UTF-16 码元）
    buffer: Vec<u16>,
    buffer_start: usize,
    exited: bool,
    code: Option<i64>,
    exited_at: Option<u64>,
    /// 写 stdin 用；进程退出后置空
    stdin: Option<std::process::ChildStdin>,
    pid: u32,
}

struct LocalState {
    jobs: HashMap<String, LocalJob>,
    /// 有新输出 / 退出时唤醒所有等待者
    generation: u64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct SharedLocal {
    state: Mutex<LocalState>,
    signal: Condvar,
}

impl SharedLocal {
    fn append(&self, id: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut state = lock(&self.state);
        let Some(job) = state.jobs.get_mut(id) else {
            return;
        };
        job.buffer.extend(text.encode_utf16());
        if job.buffer.len() > JOB_BUFFER_MAX_CHARS {
            let drop = job.buffer.len() - JOB_BUFFER_MAX_CHARS;
            job.buffer.drain(..drop);
            job.buffer_start += drop;
        }
        state.generation = state.generation.wrapping_add(1);
        self.signal.notify_all();
    }

    fn finish(&self, id: &str, code: Option<i32>) {
        let mut state = lock(&self.state);
        if let Some(job) = state.jobs.get_mut(id) {
            job.exited = true;
            job.code = code.map(i64::from);
            job.exited_at = Some(now_ms());
            job.stdin = None;
        }
        state.generation = state.generation.wrapping_add(1);
        self.signal.notify_all();
    }

    fn spawn_error(&self, id: &str, message: &str) {
        self.append(id, &format!("\n[spawn error] {message}\n"));
        let mut state = lock(&self.state);
        if let Some(job) = state.jobs.get_mut(id) {
            job.exited = true;
            job.exited_at = Some(now_ms());
            job.stdin = None;
        }
        state.generation = state.generation.wrapping_add(1);
        self.signal.notify_all();
    }

    /// 回收已退出且超过保留期的 job，并统计还活着的数量。
    fn reap(state: &mut LocalState) -> usize {
        let now = now_ms();
        let mut live = 0usize;
        let mut expired: Vec<String> = Vec::new();
        for (id, job) in state.jobs.iter() {
            if !job.exited {
                live += 1;
                continue;
            }
            if let Some(exited_at) = job.exited_at {
                if now.saturating_sub(exited_at) >= JOB_RETENTION_MS {
                    expired.push(id.clone());
                }
            }
        }
        for id in expired {
            state.jobs.remove(&id);
        }
        live
    }

    fn snapshot(job: &LocalJob, offset: Option<usize>) -> JobChunk {
        let requested = offset.unwrap_or(job.buffer_start);
        let from = requested.max(job.buffer_start);
        let start = (from - job.buffer_start).min(job.buffer.len());
        JobChunk {
            data: String::from_utf16_lossy(&job.buffer[start..]),
            offset: job.buffer_start + job.buffer.len(),
            buffer_start: job.buffer_start,
            truncated: requested < job.buffer_start,
            exited: job.exited,
            code: job.code,
        }
    }
}

/// `createLocalJobManager()`
pub struct LocalJobManager {
    inner: Arc<SharedLocal>,
}

impl Default for LocalJobManager {
    fn default() -> Self {
        Self::new()
    }
}

/// `createLocalJobManager()`
pub fn create_local_job_manager() -> LocalJobManager {
    LocalJobManager::new()
}

/// 进程内按工作区共享的本地 job 管理器：后台任务跨回合仍在同一张表里，
/// 下一回合的 `job output/wait/kill` 与退出 watcher 才能找到它。
pub fn shared_local_job_manager(workspace: &std::path::Path) -> Arc<dyn JobManager> {
    static SHARED: std::sync::OnceLock<Mutex<HashMap<std::path::PathBuf, Arc<dyn JobManager>>>> =
        std::sync::OnceLock::new();
    let key = workspace.to_path_buf();
    let mut table = lock(SHARED.get_or_init(|| Mutex::new(HashMap::new())));
    Arc::clone(
        table
            .entry(key)
            .or_insert_with(|| Arc::new(LocalJobManager::new()) as Arc<dyn JobManager>),
    )
}

impl LocalJobManager {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(SharedLocal {
                state: Mutex::new(LocalState {
                    jobs: HashMap::new(),
                    generation: 0,
                }),
                signal: Condvar::new(),
            }),
        }
    }
}

impl JobManager for LocalJobManager {
    fn start(&self, input: StartJobInput) -> Result<StartedJob, String> {
        let mut state = lock(&self.inner.state);
        let live = SharedLocal::reap(&mut state);
        if live >= MAX_LOCAL_JOBS {
            return Err(format!(
                "Background job limit reached: {MAX_LOCAL_JOBS} jobs may run at once. Kill one with the job tool before starting another."
            ));
        }
        let id = new_job_id();
        let cwd = match input.cwd.as_deref().map(str::trim) {
            Some(value) if !value.is_empty() => value.to_string(),
            _ => std::env::current_dir()
                .map(|path| path.to_string_lossy().to_string())
                .unwrap_or_default(),
        };
        let process = crate::env::process_env();
        let mut env = crate::env::command_env(&process);
        crate::env::with_bot_identity_env(&mut env, &process);

        let mut child = match spawn_shell_command(&input.command, &cwd, &env) {
            Ok(child) => child,
            Err(message) => {
                // Node 的 `child.on("error")`：登记成已退出的 job，并留下 spawn error 行
                state.jobs.insert(
                    id.clone(),
                    LocalJob {
                        command: input.command.clone(),
                        cwd,
                        started_at: iso_now(),
                        buffer: Vec::new(),
                        buffer_start: 0,
                        exited: true,
                        code: None,
                        exited_at: Some(now_ms()),
                        stdin: None,
                        pid: 0,
                    },
                );
                drop(state);
                self.inner.spawn_error(&id, &message);
                return Ok(StartedJob { id, shell: None });
            }
        };
        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        state.jobs.insert(
            id.clone(),
            LocalJob {
                command: input.command.clone(),
                cwd,
                started_at: iso_now(),
                buffer: Vec::new(),
                buffer_start: 0,
                exited: false,
                code: None,
                exited_at: None,
                stdin,
                pid,
            },
        );
        drop(state);

        // 读线程：把原始字节解成字符串追加进缓冲（等价 `chunk.toString()`）
        if let Some(stream) = stdout {
            spawn_text_pump(stream, id.clone(), Arc::clone(&self.inner));
        }
        if let Some(stream) = stderr {
            spawn_text_pump(stream, id.clone(), Arc::clone(&self.inner));
        }
        spawn_exit_watcher(child, id.clone(), Arc::clone(&self.inner));

        Ok(StartedJob { id, shell: None })
    }

    fn read(&self, id: &str, offset: Option<usize>) -> Option<JobChunk> {
        let state = lock(&self.inner.state);
        state
            .jobs
            .get(id)
            .map(|job| SharedLocal::snapshot(job, offset))
    }

    fn wait(&self, id: &str, options: JobWaitOptions) -> Option<JobChunk> {
        let mut state = lock(&self.inner.state);
        let job = state.jobs.get(id)?;
        let from = options
            .offset
            .unwrap_or(job.buffer_start + job.buffer.len());
        let deadline = Instant::now() + Duration::from_millis(options.timeout_ms.max(0) as u64);
        loop {
            let generation = state.generation;
            let job = state.jobs.get(id)?;
            let chunk = SharedLocal::snapshot(job, Some(from));
            if chunk.exited || (options.until == WaitUntil::Output && !chunk.data.is_empty()) {
                return Some(chunk);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Some(chunk);
            }
            state = self
                .inner
                .signal
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
            if state.generation == generation && Instant::now() >= deadline {
                let job = state.jobs.get(id)?;
                return Some(SharedLocal::snapshot(job, Some(from)));
            }
        }
    }

    fn write(&self, id: &str, data: &str) -> Result<(), String> {
        let mut state = lock(&self.inner.state);
        let Some(job) = state.jobs.get_mut(id) else {
            return Ok(());
        };
        if job.exited {
            return Ok(());
        }
        if let Some(stdin) = job.stdin.as_mut() {
            use std::io::Write;
            let _ = stdin.write_all(data.as_bytes());
            let _ = stdin.flush();
        }
        Ok(())
    }

    fn resize(&self, _id: &str, _cols: i64, _rows: i64) -> Result<bool, String> {
        // 本地 job 是管道进程，不是 PTY；尺寸概念不存在
        Ok(false)
    }

    fn kill(&self, id: &str) -> Result<(), String> {
        let mut state = lock(&self.inner.state);
        let Some(job) = state.jobs.remove(id) else {
            return Ok(());
        };
        if !job.exited {
            crate::process_tree::kill_process_tree(job.pid);
        }
        Ok(())
    }

    fn list(&self) -> Vec<JobInfo> {
        let mut state = lock(&self.inner.state);
        SharedLocal::reap(&mut state);
        let mut jobs: Vec<JobInfo> = state
            .jobs
            .iter()
            .map(|(id, job)| JobInfo {
                id: id.clone(),
                command: job.command.clone(),
                cwd: Some(job.cwd.clone()),
                started_at: Some(job.started_at.clone()),
                exited: job.exited,
                code: job.code,
            })
            .collect();
        // Map 的迭代顺序不稳定；模型看到的列表顺序必须稳定（按启动时间 + id）
        jobs.sort_by(|left, right| {
            left.started_at
                .cmp(&right.started_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        jobs
    }
}

/// `spawn(command, { shell: true, cwd, windowsHide: true, env, stdio: ["pipe","pipe","pipe"] })`
fn spawn_shell_command(
    command: &str,
    cwd: &str,
    env: &serde_json::Map<String, serde_json::Value>,
) -> Result<Child, String> {
    let mut builder = Command::new(shell_executable(env));
    builder
        .current_dir(cwd)
        .env_clear()
        .envs(
            env.iter()
                .map(|(key, value)| (key.clone(), value.as_str().unwrap_or_default().to_string())),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        builder.creation_flags(0x0800_0000);
        // Node 的 `shell: true` 在 Windows 上是 `cmd /d /s /c "<command>"` + verbatim 参数：
        // Rust 默认会转义引号，必须走 raw_arg 才和 Node 逐字节一致。
        builder.arg("/d").arg("/s").arg("/c");
        builder.raw_arg(format!("\"{command}\""));
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        builder.process_group(0);
        builder.arg("-c").arg(command);
    }
    builder.spawn().map_err(|error| error.to_string())
}

fn shell_executable(env: &serde_json::Map<String, serde_json::Value>) -> String {
    if cfg!(windows) {
        env.get("ComSpec")
            .and_then(|value| value.as_str())
            .unwrap_or("cmd.exe")
            .to_string()
    } else {
        "/bin/sh".to_string()
    }
}

fn spawn_text_pump<R: std::io::Read + Send + 'static>(
    mut stream: R,
    id: String,
    shared: Arc<SharedLocal>,
) {
    std::thread::spawn(move || {
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            match std::io::Read::read(&mut stream, &mut buffer) {
                Ok(0) => break,
                Ok(count) => shared.append(&id, &String::from_utf8_lossy(&buffer[..count])),
                Err(_) => break,
            }
        }
    });
}

fn spawn_exit_watcher(mut child: Child, id: String, shared: Arc<SharedLocal>) {
    std::thread::spawn(move || {
        let code = child.wait().ok().and_then(|status| status.code());
        shared.finish(&id, code);
    });
}

/// `combineJobManagers(...managers)`
///
/// 多个 job 来源合成一个：桌面端 PTY 任务在前，超时提升出来的本地任务在后。
/// id 由 start / adopt 现场登记归属，读不到再按顺序回退探测，避免不同来源的 id 撞车。
pub struct CombinedJobManager {
    live: Vec<Arc<dyn JobManager>>,
    owners: Mutex<HashMap<String, usize>>,
}

impl CombinedJobManager {
    pub fn new(managers: Vec<Arc<dyn JobManager>>) -> Self {
        Self {
            live: managers,
            owners: Mutex::new(HashMap::new()),
        }
    }

    fn candidates(&self, id: &str) -> Vec<usize> {
        let owners = lock(&self.owners);
        match owners.get(id) {
            Some(owner) => {
                let mut order = vec![*owner];
                order.extend((0..self.live.len()).filter(|index| index != owner));
                order
            }
            None => (0..self.live.len()).collect(),
        }
    }

    fn remember(&self, id: &str, index: usize) {
        lock(&self.owners).insert(id.to_string(), index);
    }
}

impl JobManager for CombinedJobManager {
    fn start(&self, input: StartJobInput) -> Result<StartedJob, String> {
        // 保留第一个失败原因：后面的 manager 可能根本不支持启动
        let mut first_error: Option<String> = None;
        for (index, manager) in self.live.iter().enumerate() {
            let attempt = StartJobInput {
                command: input.command.clone(),
                cwd: input.cwd.clone(),
            };
            match manager.start(attempt) {
                Ok(started) => {
                    self.remember(&started.id, index);
                    return Ok(started);
                }
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        Err(first_error.unwrap_or_else(|| "No job manager available.".to_string()))
    }

    fn read(&self, id: &str, offset: Option<usize>) -> Option<JobChunk> {
        for index in self.candidates(id) {
            if let Some(chunk) = self.live[index].read(id, offset) {
                self.remember(id, index);
                return Some(chunk);
            }
        }
        None
    }

    fn wait(&self, id: &str, options: JobWaitOptions) -> Option<JobChunk> {
        for index in self.candidates(id) {
            if let Some(chunk) = self.live[index].wait(id, options) {
                self.remember(id, index);
                return Some(chunk);
            }
        }
        None
    }

    fn write(&self, id: &str, data: &str) -> Result<(), String> {
        for index in self.candidates(id) {
            if self.live[index].read(id, None).is_some() {
                return self.live[index].write(id, data);
            }
        }
        Ok(())
    }

    fn has_resize(&self) -> bool {
        true
    }

    fn resize(&self, id: &str, cols: i64, rows: i64) -> Result<bool, String> {
        for index in self.candidates(id) {
            if self.live[index].read(id, None).is_some() {
                self.remember(id, index);
                return self.live[index].resize(id, cols, rows);
            }
        }
        Ok(false)
    }

    fn kill(&self, id: &str) -> Result<(), String> {
        for index in self.candidates(id) {
            if self.live[index].read(id, None).is_some() {
                self.live[index].kill(id)?;
                lock(&self.owners).remove(id);
                return Ok(());
            }
        }
        Ok(())
    }

    fn list(&self) -> Vec<JobInfo> {
        let mut seen = std::collections::HashSet::new();
        let mut all = Vec::new();
        for manager in &self.live {
            for job in manager.list() {
                if seen.insert(job.id.clone()) {
                    all.push(job);
                }
            }
        }
        all
    }

    fn has_adopt(&self) -> bool {
        self.live.iter().any(|manager| manager.has_adopt())
    }

    fn adopt(&self, input: AdoptJobInput) -> Result<String, String> {
        for (index, manager) in self.live.iter().enumerate() {
            if manager.has_adopt() {
                let id = manager.adopt(input)?;
                self.remember(&id, index);
                return Ok(id);
            }
        }
        Err("No job manager can adopt a promoted command.".to_string())
    }
}

/// `combineJobManagers(...managers)`
pub fn combine_job_managers(managers: Vec<Arc<dyn JobManager>>) -> Arc<dyn JobManager> {
    if managers.len() == 1 {
        return Arc::clone(&managers[0]);
    }
    Arc::new(CombinedJobManager::new(managers))
}

// ---------------------------------------------------------------------------
// 纯逻辑 jobs 表
// ---------------------------------------------------------------------------

/// 宿主写输出 / 收尾的唯一入口。
///
/// 读线程每读到一块就 `append`，退出监听拿到码后 `finish`；表据此更新状态并唤醒
/// `wait` 的调用者。宿主没有别的途径改动 job 状态。
#[derive(Clone)]
pub struct JobSink {
    slot: Arc<JobSlot>,
}

impl JobSink {
    pub fn append(&self, text: &str) {
        self.slot.append(text);
    }

    /// 进程退出；`code` 为 `None` 表示被信号杀死或拿不到退出码（Node 的 `code === null`）。
    pub fn finish(&self, code: Option<i64>) {
        self.slot.finish(code);
    }
}

/// 单个 job 的宿主句柄：只保留非真进程不可为的动作（写 stdin、杀、PTY 尺寸）。
pub trait JobProcess: Send + Sync {
    fn write(&self, _data: &str) -> Result<(), String> {
        Ok(())
    }
    fn kill(&self);
    fn resize(&self, _cols: i64, _rows: i64) -> Result<bool, String> {
        Ok(false)
    }
}

/// 启动注入点：表从不 spawn，进程从哪里来由宿主决定（本地子进程 / PTY / 测试假进程）。
pub trait JobProcesses: Send + Sync {
    fn start(&self, command: &str, cwd: &str, sink: JobSink)
    -> Result<Arc<dyn JobProcess>, String>;
    /// 是否支持 PTY 尺寸（Node 的 `manager.resize?`）。
    fn has_resize(&self) -> bool {
        false
    }
}

struct SlotState {
    /// 保留的尾部缓冲（UTF-16 码元，Node 的 `String` 口径）
    buffer: Vec<u16>,
    buffer_start: usize,
    exited: bool,
    code: Option<i64>,
    exited_at: Option<u64>,
}

/// 表里的一个 job：登记信息 + 输出缓冲 + 唤醒。状态与缓冲都在这里，宿主只能写 [`JobSink`]。
struct JobSlot {
    id: String,
    command: String,
    cwd: String,
    started_at: String,
    state: Mutex<SlotState>,
    signal: Condvar,
}

impl JobSlot {
    fn append(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut state = lock(&self.state);
        state.buffer.extend(text.encode_utf16());
        if state.buffer.len() > JOB_BUFFER_MAX_CHARS {
            let drop = state.buffer.len() - JOB_BUFFER_MAX_CHARS;
            state.buffer.drain(..drop);
            state.buffer_start += drop;
        }
        self.signal.notify_all();
    }

    fn finish(&self, code: Option<i64>) {
        let mut state = lock(&self.state);
        state.exited = true;
        state.code = code;
        state.exited_at = Some(now_ms());
        self.signal.notify_all();
    }

    /// `snapshot(job, offset)`：`offset` 缺省 = 从头读，落后于 `buffer_start` 时从保留区之首读并标记丢弃。
    fn snapshot(state: &SlotState, offset: Option<usize>) -> JobChunk {
        let requested = offset.unwrap_or(state.buffer_start);
        let from = requested.max(state.buffer_start);
        let start = (from - state.buffer_start).min(state.buffer.len());
        JobChunk {
            data: String::from_utf16_lossy(&state.buffer[start..]),
            offset: state.buffer_start + state.buffer.len(),
            buffer_start: state.buffer_start,
            truncated: requested < state.buffer_start,
            exited: state.exited,
            code: state.code,
        }
    }

    fn read(&self, offset: Option<usize>) -> JobChunk {
        Self::snapshot(&lock(&self.state), offset)
    }

    /// 与 Node 的 `waitFor` 同义：有新输出（`until=Output`）、退出或到点返回。
    fn wait(&self, options: JobWaitOptions) -> JobChunk {
        let mut state = lock(&self.state);
        let from = options
            .offset
            .unwrap_or(state.buffer_start + state.buffer.len());
        let deadline = Instant::now() + Duration::from_millis(options.timeout_ms.max(0) as u64);
        loop {
            let chunk = Self::snapshot(&state, Some(from));
            if chunk.exited || (options.until == WaitUntil::Output && !chunk.data.is_empty()) {
                return chunk;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return chunk;
            }
            state = self
                .signal
                .wait_timeout(state, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .0;
        }
    }
}

struct TableEntry {
    slot: Arc<JobSlot>,
    process: Arc<dyn JobProcess>,
}

/// `jobs` 表的纯逻辑实现：登记、读、等、杀都不碰进程细节，进程操作从 [`JobProcesses`] 注入。
///
/// 一个 job 的全部可观察状态（命令、开始时间、退出码、尾部缓冲）都在表里，宿主只能通过
/// [`JobSink`] 追加输出与收尾；`job` 工具的 action 分发走 [`JobTable::execute`]，文案复用
/// [`crate::job_tools`]，与 Node 只有一份。
pub struct JobTable {
    processes: Arc<dyn JobProcesses>,
    /// 启动顺序即 `list` 顺序（Node 的 `Map` 保持插入序）
    entries: Mutex<Vec<TableEntry>>,
}

impl JobTable {
    pub fn new(processes: Arc<dyn JobProcesses>) -> Self {
        Self {
            processes,
            entries: Mutex::new(Vec::new()),
        }
    }

    /// `job` 工具入口：action 分发与回执文案全在 [`crate::job_tools::execute_job_tool`]。
    pub fn execute(&self, input: &serde_json::Map<String, serde_json::Value>) -> ToolResult {
        crate::job_tools::execute_job_tool(self, input)
    }

    /// 回收已退出且超过保留期的 job（Node 的 `reap`）。
    fn reap(entries: &mut Vec<TableEntry>) {
        let now = now_ms();
        entries.retain(|entry| {
            let state = lock(&entry.slot.state);
            if !state.exited {
                return true;
            }
            match state.exited_at {
                Some(exited_at) => now.saturating_sub(exited_at) < JOB_RETENTION_MS,
                None => true,
            }
        });
    }
}

impl JobManager for JobTable {
    fn start(&self, input: StartJobInput) -> Result<StartedJob, String> {
        let mut entries = lock(&self.entries);
        Self::reap(&mut entries);
        let live = entries
            .iter()
            .filter(|entry| !lock(&entry.slot.state).exited)
            .count();
        if live >= MAX_LOCAL_JOBS {
            return Err(format!(
                "Background job limit reached: {MAX_LOCAL_JOBS} jobs may run at once. Kill one with the job tool before starting another."
            ));
        }
        let cwd = match input.cwd.as_deref().map(str::trim) {
            Some(value) if !value.is_empty() => value.to_string(),
            _ => std::env::current_dir()
                .map(|path| path.to_string_lossy().to_string())
                .unwrap_or_default(),
        };
        let slot = Arc::new(JobSlot {
            id: new_job_id(),
            command: input.command.clone(),
            cwd: cwd.clone(),
            started_at: iso_now(),
            state: Mutex::new(SlotState {
                buffer: Vec::new(),
                buffer_start: 0,
                exited: false,
                code: None,
                exited_at: None,
            }),
            signal: Condvar::new(),
        });
        let sink = JobSink {
            slot: Arc::clone(&slot),
        };
        let process = self.processes.start(&input.command, &cwd, sink)?;
        let id = slot.id.clone();
        entries.push(TableEntry { slot, process });
        Ok(StartedJob { id, shell: None })
    }

    fn read(&self, id: &str, offset: Option<usize>) -> Option<JobChunk> {
        let entries = lock(&self.entries);
        entries
            .iter()
            .find(|entry| entry.slot.id == id)
            .map(|entry| entry.slot.read(offset))
    }

    fn wait(&self, id: &str, options: JobWaitOptions) -> Option<JobChunk> {
        let slot = {
            let entries = lock(&self.entries);
            let entry = entries.iter().find(|entry| entry.slot.id == id)?;
            Arc::clone(&entry.slot)
        };
        Some(slot.wait(options))
    }

    fn write(&self, id: &str, data: &str) -> Result<(), String> {
        let (process, exited) = {
            let entries = lock(&self.entries);
            let Some(entry) = entries.iter().find(|entry| entry.slot.id == id) else {
                return Ok(());
            };
            let exited = lock(&entry.slot.state).exited;
            (Arc::clone(&entry.process), exited)
        };
        if exited {
            return Ok(());
        }
        process.write(data)
    }

    fn has_resize(&self) -> bool {
        self.processes.has_resize()
    }

    fn resize(&self, id: &str, cols: i64, rows: i64) -> Result<bool, String> {
        let process = {
            let entries = lock(&self.entries);
            match entries.iter().find(|entry| entry.slot.id == id) {
                Some(entry) => Arc::clone(&entry.process),
                None => return Ok(false),
            }
        };
        process.resize(cols, rows)
    }

    fn kill(&self, id: &str) -> Result<(), String> {
        let entry = {
            let mut entries = lock(&self.entries);
            match entries.iter().position(|entry| entry.slot.id == id) {
                Some(index) => entries.remove(index),
                None => return Ok(()),
            }
        };
        if !lock(&entry.slot.state).exited {
            entry.process.kill();
        }
        Ok(())
    }

    fn list(&self) -> Vec<JobInfo> {
        let mut entries = lock(&self.entries);
        Self::reap(&mut entries);
        entries
            .iter()
            .map(|entry| {
                let state = lock(&entry.slot.state);
                JobInfo {
                    id: entry.slot.id.clone(),
                    command: entry.slot.command.clone(),
                    cwd: Some(entry.slot.cwd.clone()),
                    started_at: Some(entry.slot.started_at.clone()),
                    exited: state.exited,
                    code: state.code,
                }
            })
            .collect()
    }
}

fn iso_now() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let millis = now.subsec_millis();
    let (year, month, day, hour, minute, second) = civil_from_secs(now.as_secs() as i64);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn civil_from_secs(seconds: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = seconds.div_euclid(86_400);
    let rem = seconds.rem_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_year = z - era * 146_097;
    let year_of_era =
        (day_of_year - day_of_year / 1460 + day_of_year / 36_524 - day_of_year / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_year - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (
        year,
        month,
        day,
        (rem / 3_600) as u32,
        ((rem % 3_600) / 60) as u32,
        (rem % 60) as u32,
    )
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use serde_json::{Map, Value, json};

    use crate::job_tools::{execute_job_tool, start_background_command};
    use crate::run_command::ToolResult;

    use super::*;

    /// 进程注入的假实现：不 spawn，输出与退出都由测试通过 `JobSink` 驱动。
    #[derive(Default)]
    struct FakeProcesses {
        sinks: Mutex<Vec<JobSink>>,
        fail: Mutex<Option<String>>,
        killed: Arc<AtomicUsize>,
    }

    struct FakeProcess {
        sink: JobSink,
        killed: Arc<AtomicUsize>,
    }

    impl JobProcess for FakeProcess {
        fn kill(&self) {
            self.killed.fetch_add(1, Ordering::SeqCst);
            self.sink.finish(None);
        }
    }

    impl JobProcesses for FakeProcesses {
        fn start(
            &self,
            _command: &str,
            _cwd: &str,
            sink: JobSink,
        ) -> Result<Arc<dyn JobProcess>, String> {
            if let Some(message) = self.fail.lock().unwrap().clone() {
                return Err(message);
            }
            self.sinks.lock().unwrap().push(sink.clone());
            Ok(Arc::new(FakeProcess {
                sink,
                killed: Arc::clone(&self.killed),
            }))
        }
    }

    fn table() -> (Arc<JobTable>, Arc<FakeProcesses>) {
        let processes = Arc::new(FakeProcesses::default());
        let table = JobTable::new(processes.clone());
        (Arc::new(table), processes)
    }

    fn run(table: &Arc<JobTable>, value: Value) -> ToolResult {
        let input: Map<String, Value> = value.as_object().cloned().unwrap_or_default();
        execute_job_tool(table.as_ref(), &input)
    }

    fn start(table: &Arc<JobTable>, command: &str) -> String {
        table
            .start(StartJobInput {
                command: command.to_string(),
                cwd: None,
            })
            .expect("start")
            .id
    }

    fn sink(processes: &FakeProcesses, index: usize) -> JobSink {
        processes.sinks.lock().unwrap()[index].clone()
    }

    #[test]
    fn list_reports_running_then_exited_in_start_order() {
        let (table, processes) = table();
        assert_eq!(
            run(&table, json!({"action": "list"})).output,
            "No background jobs."
        );

        let first = start(&table, "sleep 1");
        let second = start(&table, "sleep 2");
        assert_eq!(
            run(&table, json!({"action": "list"})).output,
            format!("- {first} [running] sleep 1\n- {second} [running] sleep 2")
        );

        let sink = sink(&processes, 1);
        sink.append("done\n");
        sink.finish(Some(3));
        assert_eq!(
            run(&table, json!({"action": "list"})).output,
            format!("- {first} [running] sleep 1\n- {second} [exited 3] sleep 2")
        );
    }

    #[test]
    fn output_reports_the_next_offset_and_no_new_output() {
        let (table, processes) = table();
        let id = start(&table, "printf hi");
        sink(&processes, 0).append("hi");

        assert_eq!(
            run(&table, json!({"action": "output", "job_id": id.as_str()})).output,
            format!("hi\n[job {id} · running · next offset 2]")
        );
        assert_eq!(
            run(
                &table,
                json!({"action": "output", "job_id": id.as_str(), "offset": 2})
            )
            .output,
            format!("[job {id} · running · next offset 2]\n(no new output)")
        );
    }

    #[test]
    fn unknown_job_id_is_reported_by_output_and_wait() {
        let (table, _) = table();
        let output = run(&table, json!({"action": "output", "job_id": "job-missing"}));
        assert!(!output.ok);
        assert_eq!(output.output, "Job job-missing was not found.");

        let wait = run(&table, json!({"action": "wait", "job_id": "job-missing"}));
        assert!(!wait.ok);
        assert_eq!(wait.output, "Job job-missing was not found.");
    }

    #[test]
    fn actions_that_need_a_job_id_say_so() {
        let (table, _) = table();
        let result = run(&table, json!({"action": "output"}));
        assert!(!result.ok);
        assert_eq!(result.output, "job action \"output\" requires job_id.");
    }

    #[test]
    fn wait_on_an_exited_job_returns_its_tail_without_a_note() {
        let (table, processes) = table();
        let id = start(&table, "true");
        let sink = sink(&processes, 0);
        sink.append("done");
        sink.finish(Some(0));

        assert_eq!(
            run(
                &table,
                json!({"action": "wait", "job_id": id.as_str(), "offset": 0})
            )
            .output,
            format!("done\n[job {id} · exited (code 0) · next offset 4]")
        );
        // offset 缺省 = 只看这次调用之后的新输出
        assert_eq!(
            run(&table, json!({"action": "wait", "job_id": id.as_str()})).output,
            format!("[job {id} · exited (code 0) · next offset 4]\n(no new output)")
        );
    }

    #[test]
    fn wait_with_until_output_returns_as_soon_as_text_exists() {
        let (table, processes) = table();
        let id = start(&table, "yes");
        sink(&processes, 0).append("hello");

        assert_eq!(
            run(
                &table,
                json!({"action": "wait", "job_id": id.as_str(), "offset": 0, "until": "output"})
            )
            .output,
            format!("hello\n[job {id} · running · next offset 5 · still running after 0s]")
        );
    }

    #[test]
    fn wait_times_out_while_the_job_is_still_running() {
        let (table, _) = table();
        let id = start(&table, "sleep 30");
        let result = run(
            &table,
            json!({"action": "wait", "job_id": id.as_str(), "timeout_ms": 1000}),
        );
        assert!(result.ok);
        assert_eq!(
            result.output,
            format!(
                "[job {id} · running · next offset 0 · still running after 1s]\n(no new output)"
            )
        );
    }

    #[test]
    fn kill_stops_the_process_and_forgets_the_job() {
        let (table, processes) = table();
        let id = start(&table, "sleep 30");
        let result = run(&table, json!({"action": "kill", "job_id": id.as_str()}));
        assert!(result.ok);
        assert_eq!(result.output, format!("Stopped job {id}."));
        assert_eq!(processes.killed.load(Ordering::SeqCst), 1);
        assert_eq!(
            run(&table, json!({"action": "list"})).output,
            "No background jobs."
        );

        // Node 对不存在的 id 也不报错，回执照样是「Stopped job」
        let missing = run(&table, json!({"action": "kill", "job_id": "job-missing"}));
        assert!(missing.ok);
        assert_eq!(missing.output, "Stopped job job-missing.");
        assert_eq!(processes.killed.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn killing_an_exited_job_does_not_touch_the_process() {
        let (table, processes) = table();
        let id = start(&table, "true");
        sink(&processes, 0).finish(Some(0));

        assert_eq!(
            run(&table, json!({"action": "kill", "job_id": id.as_str()})).output,
            format!("Stopped job {id}.")
        );
        assert_eq!(processes.killed.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn retained_buffer_drops_the_oldest_units() {
        let (table, processes) = table();
        let id = start(&table, "yes");
        sink(&processes, 0).append(&"a".repeat(JOB_BUFFER_MAX_CHARS + 10));

        let chunk = table.read(&id, Some(0)).expect("job exists");
        assert_eq!(chunk.buffer_start, 10);
        assert_eq!(chunk.offset, JOB_BUFFER_MAX_CHARS + 10);
        assert!(chunk.truncated);
        assert_eq!(chunk.data.encode_utf16().count(), JOB_BUFFER_MAX_CHARS);

        let receipt = run(
            &table,
            json!({"action": "output", "job_id": id.as_str(), "offset": 0}),
        );
        assert!(receipt.output.starts_with("[earlier output truncated]\n"));
        assert!(receipt.output.contains("· older output dropped]"));
    }

    #[test]
    fn the_table_caps_concurrent_jobs_like_the_local_manager() {
        let (table, _) = table();
        for _ in 0..MAX_LOCAL_JOBS {
            start(&table, "sleep 30");
        }
        let error = table
            .start(StartJobInput {
                command: "sleep 30".to_string(),
                cwd: None,
            })
            .err()
            .expect("ninth job is rejected");
        assert_eq!(
            error,
            format!(
                "Background job limit reached: {MAX_LOCAL_JOBS} jobs may run at once. Kill one with the job tool before starting another."
            )
        );
    }

    #[test]
    fn a_failed_spawn_matches_the_node_receipt() {
        let (table, processes) = table();
        *processes.fail.lock().unwrap() = Some("boom".to_string());
        let result = start_background_command(table.as_ref(), "sleep 1", ".");
        assert!(!result.ok);
        assert_eq!(result.output, "Failed to start background job: boom");
    }
}
