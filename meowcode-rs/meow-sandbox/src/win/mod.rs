//! 执行器档：受限令牌 + 作业对象 + ACL 授权 + 管道采集。
//!
//! 对齐 `src/agent/sandbox/windows/{index,runner,spawn,job,token,acl}.ts` 与
//! `src/agent/sandbox/runner-client.ts` 的等价入口。
//!
//! 隔离手段清单（一条都不能弱化）：
//! 1. 能力 SID（`S-1-4-x-y`）写/删 ACE + Everyone deny `FILE_DELETE_CHILD` + Low no-write-up 标签，
//!    在**一次** `SetNamedSecurityInfoW` 里 merge-apply；
//! 2. `CreateRestrictedToken(DISABLE_MAX_PRIVILEGE | WRITE_RESTRICTED)`，限制 SID 只含
//!    logon + Everyone + 能力 SID（**不含** Authenticated Users / INTERACTIVE / LOCAL）；
//! 3. 令牌完整性降到 Low，与目录上的 Low 标签匹配；
//! 4. 能力 SID 全权 ACE 并入令牌默认 DACL（否则受限进程建匿名管道会 EPERM）；
//! 5. `CreateProcessAsUserW` 挂起创建 → `AssignProcessToJobObject`（KILL_ON_JOB_CLOSE）→ `ResumeThread`；
//! 6. 私有 temp 目录（`mb-*`）授权后每次执行结束撤销并删除；
//! 7. 超时走 `TerminateJobObject` + 关闭 Job 句柄，整棵进程树不留残留。

// 本模块的公开函数会接收 `HANDLE` / `PSID` 原始指针：所有权始终由本 crate 的守卫类型
// （`Handle` / `LocalSid` / `OwnedSid` / `LocalMemory`）持有，生命周期覆盖整个调用，
// 逐个标 `unsafe` 只会把噪音铺满调用点；真正的解引用全部收敛在 `unsafe` 块里。
#![allow(clippy::not_unsafe_ptr_arg_deref)]

pub mod acl;
pub mod ffi;
pub mod job;
pub mod probe;
pub mod spawn;
pub mod token;

use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Security::PSID;
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::System::Environment::SetEnvironmentVariableW;

use crate::abi;
use crate::boundary;
use crate::capture::{AnsiStripper, OutputSink};
use crate::errors::Win32Error;
use crate::exec::ExecResult;
use crate::sid::{canonicalize_existing_path, temp_write_sid, workspace_write_sid};
use crate::types::SandboxMode;
use crate::win::ffi::{Handle, LocalSid, OwnedSid};
use crate::win::job::{terminate_job, wait_for_process_exit, wait_for_process_exit_timeout};
use crate::win::spawn::{
    InheritedSpawnOptions, SpawnOptions, create_capture_pipe, open_null_stdin, spawn_in_job,
    spawn_in_job_inherited,
};
use crate::win::token::{
    create_restricted_token, find_logon_sid, make_well_known_sid, open_current_process_token,
    parse_sid, restrict_token_integrity, set_token_default_dacl_grant,
};
use crate::winpath;

/// runner 的失败契约前缀。
pub const RUNNER_SIGNATURE: &str = "meowcode-sandbox-run";
pub const RUNNER_FAILURE_EXIT: u32 = 127;

/// 读完管道之后最多再等多久（子进程已退出、但孙进程还攥着写端时用）。
const DRAIN_GRACE_MS: u64 = 5_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunnerFailure(pub String);

impl std::fmt::Display for RunnerFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

impl std::error::Error for RunnerFailure {}

impl From<Win32Error> for RunnerFailure {
    fn from(error: Win32Error) -> Self {
        Self(error.message())
    }
}

fn require_directory(label: &str, path: &str) -> Result<(), RunnerFailure> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        _ => Err(RunnerFailure(format!(
            "{label} is not an existing directory: {path}"
        ))),
    }
}

pub struct SandboxSessionOptions {
    pub workspace: String,
    /// 工作区之外的额外可写根
    pub writable_roots: Vec<String>,
    /// None = 不授予私有 temp
    pub temp_dir: Option<String>,
    pub mode: SandboxMode,
}

/// 一次沙箱会话：常驻工作区 ACE（dispose 不撤），私有 temp ACE 每次执行后撤销。
pub struct SandboxSession {
    pub workspace: String,
    pub writable_dirs: Vec<String>,
    pub temp_dir: Option<String>,
    pub mode: SandboxMode,
    token: Option<Handle>,
    low_label_sid: Option<OwnedSid>,
    world_sid: Option<OwnedSid>,
    logon_sid: Option<OwnedSid>,
    /// `ConvertStringSidToSidW` 分配的能力 SID → LocalFree
    local_sids: Vec<LocalSid>,
    temp_grant: Option<(String, PSID)>,
}

impl SandboxSession {
    pub fn new(options: SandboxSessionOptions) -> Result<Self, RunnerFailure> {
        let workspace = canonicalize_existing_path(&options.workspace)
            .map_err(|error| RunnerFailure(format!("workspace: {error}")))?;
        let mut roots = vec![workspace.clone()];
        for root in &options.writable_roots {
            roots.push(
                canonicalize_existing_path(root)
                    .map_err(|error| RunnerFailure(format!("writable root: {error}")))?,
            );
        }
        // `[...new Set(roots)]`：去重但保序。
        let mut writable_dirs: Vec<String> = Vec::new();
        for root in roots {
            if !writable_dirs.contains(&root) {
                writable_dirs.push(root);
            }
        }
        for dir in &writable_dirs {
            require_directory("writable root", dir)?;
        }
        let temp_dir = match &options.temp_dir {
            None => None,
            Some(temp) => Some(
                canonicalize_existing_path(temp)
                    .map_err(|error| RunnerFailure(format!("temp dir: {error}")))?,
            ),
        };
        if let Some(temp) = &temp_dir {
            require_directory("temp dir", temp)?;
            let cwd = current_dir_string();
            if let Some(dir) = boundary::private_temp_overlap(&writable_dirs, temp, &cwd, &|_| None)
            {
                return Err(RunnerFailure(boundary::private_temp_error_message(
                    temp, &dir,
                )));
            }
        }

        Ok(Self {
            workspace,
            writable_dirs,
            temp_dir,
            mode: options.mode,
            token: None,
            low_label_sid: None,
            world_sid: None,
            logon_sid: None,
            local_sids: Vec::new(),
            temp_grant: None,
        })
    }

    pub fn token_handle(&self) -> Result<HANDLE, RunnerFailure> {
        self.token
            .as_ref()
            .map(|handle| handle.raw())
            .ok_or_else(|| RunnerFailure("SandboxSession is not initialized".to_string()))
    }

    pub fn init(&mut self) -> Result<(), RunnerFailure> {
        if self.token.is_some() {
            return Err(RunnerFailure(
                "SandboxSession is already initialized".to_string(),
            ));
        }
        let current_token = open_current_process_token()?;

        let low_label_sid = make_well_known_sid(abi::WIN_LOW_LABEL_SID)?;
        let world_sid = make_well_known_sid(abi::WIN_WORLD_SID)?;
        let write_sid = parse_sid(&workspace_write_sid(&self.workspace))?;
        let write_sid_ptr = write_sid.as_ptr();
        let mut temp_sid_ptr: Option<PSID> = None;
        let mut temp_sid_guard: Option<LocalSid> = None;
        if let Some(temp) = &self.temp_dir {
            let temp_sid = parse_sid(&temp_write_sid(temp))?;
            temp_sid_ptr = Some(temp_sid.as_ptr());
            temp_sid_guard = Some(temp_sid);
        }

        let init_result = (|| -> Result<(), RunnerFailure> {
            for dir in &self.writable_dirs {
                acl::grant_write(
                    dir,
                    write_sid_ptr,
                    low_label_sid.as_ptr(),
                    world_sid.as_ptr(),
                )?;
            }
            if let (Some(temp), Some(temp_sid)) = (&self.temp_dir, temp_sid_ptr) {
                // 先记账再授权：grantWrite 可能在 SetNamedSecurityInfoW 成功后抛 LocalFree 错误。
                self.temp_grant = Some((temp.clone(), temp_sid));
                acl::grant_write(temp, temp_sid, low_label_sid.as_ptr(), world_sid.as_ptr())?;
            }

            let logon_sid = find_logon_sid(&current_token)?;
            let write_sids: Vec<PSID> = match temp_sid_ptr {
                None => vec![write_sid_ptr],
                Some(temp_sid) => vec![write_sid_ptr, temp_sid],
            };
            let restricted = create_restricted_token(
                &current_token,
                &logon_sid,
                &write_sids,
                &world_sid,
                self.mode,
            )?;
            restrict_token_integrity(&restricted, low_label_sid.as_ptr())?;
            set_token_default_dacl_grant(&restricted, temp_sid_ptr.unwrap_or(write_sid_ptr))?;

            self.logon_sid = Some(logon_sid);
            self.token = Some(restricted);
            Ok(())
        })();

        self.local_sids.push(write_sid);
        if let Some(temp_sid) = temp_sid_guard {
            self.local_sids.push(temp_sid);
        }
        self.low_label_sid = Some(low_label_sid);
        self.world_sid = Some(world_sid);

        if let Err(error) = init_result {
            // 失败要收干净：撤 temp 授权、关令牌、释放 SID。
            let _ = self.dispose();
            return Err(error);
        }
        drop(current_token);
        Ok(())
    }

    /// 撤销 temp ACE、关闭受限令牌、释放 SID。工作区 ACE 是常驻缓存，不在这里撤。
    pub fn dispose(&mut self) -> Result<(), RunnerFailure> {
        let mut failures: Vec<String> = Vec::new();
        if let (Some((path, sid)), Some(_)) = (&self.temp_grant, &self.token) {
            if let Err(error) = acl::revoke_write(path, *sid) {
                failures.push(error.message());
            }
        }
        self.temp_grant = None;
        self.token = None;
        self.low_label_sid = None;
        self.world_sid = None;
        self.logon_sid = None;
        self.local_sids.clear();
        if failures.is_empty() {
            Ok(())
        } else {
            Err(RunnerFailure(format!(
                "SandboxSession dispose completed with {} cleanup failure(s): {}",
                failures.len(),
                failures.join("; ")
            )))
        }
    }
}

impl Drop for SandboxSession {
    fn drop(&mut self) {
        let _ = self.dispose();
    }
}

/// 完整撤销工作区 + 额外可写根的授权：删能力 ACE、Everyone deny、Low 标签。
/// 不存在的根跳过（目录被删后 ACE 随之消失）。
pub fn revoke_sandbox_grants(
    workspace: &str,
    writable_roots: &[String],
) -> Result<bool, RunnerFailure> {
    let low_label_sid = make_well_known_sid(abi::WIN_LOW_LABEL_SID)?;
    let world_sid = make_well_known_sid(abi::WIN_WORLD_SID)?;
    let canonical_workspace = canonicalize_existing_path(workspace)
        .map_err(|error| RunnerFailure(format!("workspace: {error}")))?;
    let write_sid = parse_sid(&workspace_write_sid(&canonical_workspace))?;

    let mut revoked = false;
    let mut dirs = vec![workspace.to_string()];
    dirs.extend(writable_roots.iter().cloned());
    for dir in dirs {
        match std::fs::metadata(&dir) {
            Ok(metadata) if metadata.is_dir() => {}
            _ => continue,
        }
        let Ok(canonical) = canonicalize_existing_path(&dir) else {
            continue;
        };
        revoked = acl::revoke_grant(
            &canonical,
            write_sid.as_ptr(),
            world_sid.as_ptr(),
            low_label_sid.as_ptr(),
        )? || revoked;
    }
    Ok(revoked)
}

fn current_dir_string() -> String {
    std::env::current_dir()
        .map(|path| path.to_string_lossy().to_string())
        .unwrap_or_else(|_| ".".to_string())
}

/// 一次沙箱执行的请求：等价 `wrapExecSpec` + `runCapture` 的全部入参。
#[derive(Debug, Clone)]
pub struct SandboxRunRequest {
    pub workspace: String,
    pub writable_roots: Vec<String>,
    /// None = `--no-temp`
    pub temp_root: Option<String>,
    pub mode: SandboxMode,
    pub executable: String,
    pub args: Vec<String>,
    /// 子进程环境（调用方已经过 `runnerEnv` 白名单拼装）。
    pub env: Map<String, Value>,
    pub timeout_ms: u32,
    pub max_capture_bytes: usize,
}

/// 执行结果 + 便于测试断言的附加信息。
#[derive(Debug, Clone)]
pub struct SandboxRunOutcome {
    pub result: ExecResult,
    pub pid: u32,
    /// 私有 temp 目录（已删除）；用于断言「授权撤销 + 目录清理」。
    pub private_temp: Option<String>,
}

fn spawn_reader(
    read: Handle,
    sink: Arc<Mutex<OutputSink>>,
    done: mpsc::Sender<()>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        use std::os::windows::io::FromRawHandle;
        // SAFETY: read 是我们从 CreatePipe 拿到的独占句柄，交给 File 后由它负责关闭。
        let mut file = unsafe { std::fs::File::from_raw_handle(read.into_raw() as _) };
        let mut stripper = AnsiStripper::new();
        let mut buffer = vec![0u8; 64 * 1024];
        loop {
            match std::io::Read::read(&mut file, &mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    let cleaned = stripper.push(&buffer[..count]);
                    if let Ok(mut guard) = sink.lock() {
                        guard.push(&cleaned);
                    }
                }
                Err(_) => break,
            }
        }
        let tail = stripper.flush();
        if !tail.is_empty() {
            if let Ok(mut guard) = sink.lock() {
                guard.push(&tail);
            }
        }
        let _ = done.send(());
    })
}

fn build_environment_block(env: &Map<String, Value>) -> Vec<u16> {
    let mut pairs: Vec<(String, String)> = env
        .iter()
        .map(|(key, value)| (key.clone(), value.as_str().unwrap_or_default().to_string()))
        .collect();
    // Windows 环境块约定按名字排序（大小写不敏感），避免同名不同大小写重复。
    pairs.sort_by_key(|pair| pair.0.to_lowercase());
    let mut block: Vec<u16> = Vec::new();
    for (key, value) in pairs {
        block.extend(key.encode_utf16());
        block.push(b'=' as u16);
        block.extend(value.encode_utf16());
        block.push(0);
    }
    block.push(0);
    block
}

/// 在沙箱里跑一条命令：ACL 授权 → 受限令牌 → 挂起起进程 → 管道采集 → 清理。
///
/// 任何一步失败都走 runner 的失败契约：stderr `meowcode-sandbox-run: <detail>` + 退出码 127。
pub fn run_sandboxed(request: &SandboxRunRequest) -> SandboxRunOutcome {
    let started_at = Instant::now();
    match run_sandboxed_inner(request, started_at) {
        Ok(outcome) => outcome,
        Err(failure) => {
            let stderr = format!("{RUNNER_SIGNATURE}: {failure}\n").into_bytes();
            SandboxRunOutcome {
                result: ExecResult {
                    stdout: Vec::new(),
                    stderr,
                    stdout_tail: Vec::new(),
                    stderr_tail: Vec::new(),
                    stdout_omitted_bytes: 0,
                    stderr_omitted_bytes: 0,
                    code: Some(RUNNER_FAILURE_EXIT as i64),
                    timed_out: false,
                    aborted: false,
                    capped: false,
                    spawn_error: None,
                    duration_ms: started_at.elapsed().as_millis() as i64,
                    timeout_ms: Some(request.timeout_ms as i64),
                    sandbox_unavailable: None,
                },
                pid: 0,
                private_temp: None,
            }
        }
    }
}

fn run_sandboxed_inner(
    request: &SandboxRunRequest,
    started_at: Instant,
) -> Result<SandboxRunOutcome, RunnerFailure> {
    let cwd = current_dir_string();

    if request.mode == SandboxMode::ReadOnly {
        return Err(RunnerFailure(
            "read-only sandbox mode is not implemented yet".to_string(),
        ));
    }
    require_directory("--workspace", &request.workspace)?;
    for root in &request.writable_roots {
        require_directory("--writable", root)?;
    }
    probe::assert_local_ntfs("--workspace", &request.workspace, &cwd)?;
    for root in &request.writable_roots {
        probe::assert_local_ntfs("--writable", root, &cwd)?;
    }
    if let Some(temp_root) = &request.temp_root {
        if boundary::temp_root_is_inside_workspace(&request.workspace, temp_root, &cwd, &|_| None) {
            return Err(RunnerFailure(boundary::temp_root_error_message(temp_root)));
        }
        probe::assert_local_ntfs("--temp", temp_root, &cwd)?;
    }

    let mut private_temp: Option<String> = None;
    if let Some(temp_root) = &request.temp_root {
        std::fs::create_dir_all(temp_root)
            .map_err(|error| RunnerFailure(format!("mkdir {temp_root}: {error}")))?;
        require_directory("--temp", temp_root)?;
        let dir = create_private_temp(temp_root)?;
        private_temp = Some(dir);
    }

    // runner 自己不能被 CTRL+C 打断：它还要撤 temp 授权并回传退出码。
    // SAFETY: 传 NULL 句柄 + TRUE = 忽略 Ctrl+C，与 runner.ts 一致。
    let handler_ok = unsafe { SetConsoleCtrlHandler(None, 1) };
    if handler_ok == 0 {
        return Err(RunnerFailure(format!(
            "SetConsoleCtrlHandler failed (Win32 {})",
            crate::win::ffi::last_error_code()
        )));
    }

    let mut session = SandboxSession::new(SandboxSessionOptions {
        workspace: request.workspace.clone(),
        writable_roots: request.writable_roots.clone(),
        temp_dir: private_temp.clone(),
        mode: request.mode,
    })?;
    session.init()?;

    let outcome = spawn_and_capture(request, &session, private_temp.as_deref(), started_at);

    // 清理必须发生：撤 temp ACE、关令牌、删私有 temp。
    let dispose = session.dispose();
    let mut private_temp_removed = true;
    if let Some(temp) = &private_temp {
        if std::fs::remove_dir_all(temp).is_err() {
            private_temp_removed = false;
        }
    }

    let mut outcome = outcome?;
    if !private_temp_removed {
        outcome
            .result
            .stderr
            .extend_from_slice(format!("{RUNNER_SIGNATURE}: temp cleanup failed\n").as_bytes());
    }
    if let Err(error) = dispose {
        outcome
            .result
            .stderr
            .extend_from_slice(format!("{RUNNER_SIGNATURE}: cleanup: {error}\n").as_bytes());
    }
    Ok(outcome)
}

/// 继承 runner 自己 stdio 的执行结果：只有退出码，字节已经直接流到调用方的管道里。
#[derive(Debug, Clone)]
pub struct InheritedRunOutcome {
    pub pid: u32,
    /// 子进程的完整 32 位退出码
    pub exit_code: u32,
    /// 私有 temp 目录（已删除）
    pub private_temp: Option<String>,
}

/// `windows/runner.ts` 的等价入口：stdio 直接继承，**不建第二层缓冲**。
///
/// 与 `run_sandboxed` 的差别只在「字节怎么走」：
/// - `run_sandboxed` 是「runner + 外层采集」的合体（库内建管道、做 ANSI 清理与截断），
///   对齐 `wrapExecSpec` + `runCapture`；
/// - 本函数是**纯 runner**，对齐 `runner.ts` + `spawn.ts`：子进程直接写调用方的管道，
///   输出是流式的、stdout/stderr 交错顺序原样保留，runner 自己一个字节都不写。
///
/// 隔离手段一条不少：能力 SID ACE + Everyone deny + Low 标签、WRITE_RESTRICTED 受限令牌、
/// Low 完整性、默认 DACL 授权、挂起创建 → KILL_ON_JOB_CLOSE Job → 恢复运行。
/// 「runner 被外层硬杀」时，Job 句柄随进程关闭，整棵进程树由 kill-on-close 兜底杀掉。
pub fn run_sandboxed_inherited(
    request: &SandboxRunRequest,
) -> Result<InheritedRunOutcome, RunnerFailure> {
    let cwd = current_dir_string();

    if request.mode == SandboxMode::ReadOnly {
        return Err(RunnerFailure(
            "read-only sandbox mode is not implemented yet".to_string(),
        ));
    }
    require_directory("--workspace", &request.workspace)?;
    for root in &request.writable_roots {
        require_directory("--writable", root)?;
    }
    probe::assert_local_ntfs("--workspace", &request.workspace, &cwd)?;
    for root in &request.writable_roots {
        probe::assert_local_ntfs("--writable", root, &cwd)?;
    }
    if let Some(temp_root) = &request.temp_root {
        if boundary::temp_root_is_inside_workspace(&request.workspace, temp_root, &cwd, &|_| None) {
            return Err(RunnerFailure(boundary::temp_root_error_message(temp_root)));
        }
        probe::assert_local_ntfs("--temp", temp_root, &cwd)?;
    }

    let mut private_temp: Option<String> = None;
    if let Some(temp_root) = &request.temp_root {
        std::fs::create_dir_all(temp_root)
            .map_err(|error| RunnerFailure(format!("mkdir {temp_root}: {error}")))?;
        require_directory("--temp", temp_root)?;
        private_temp = Some(create_private_temp(temp_root)?);
    }

    // runner 自己不能被 CTRL+C 打断：它还要撤 temp 授权并回传退出码。
    // SAFETY: 传 NULL 句柄 + TRUE = 忽略 Ctrl+C，与 runner.ts 一致。
    let handler_ok = unsafe { SetConsoleCtrlHandler(None, 1) };
    if handler_ok == 0 {
        return Err(RunnerFailure(format!(
            "SetConsoleCtrlHandler failed (Win32 {})",
            crate::win::ffi::last_error_code()
        )));
    }

    let mut session = SandboxSession::new(SandboxSessionOptions {
        workspace: request.workspace.clone(),
        writable_roots: request.writable_roots.clone(),
        temp_dir: private_temp.clone(),
        mode: request.mode,
    })?;
    session.init()?;

    // CreateProcessAsUserW 用 lpEnvironment=NULL 继承 runner 环境，所以私有 temp
    // 只能改 runner 自己的环境变量（与 runner.ts 的 SetEnvironmentVariableW 一致）。
    if let Some(temp) = &private_temp {
        for name in ["TMP", "TEMP"] {
            let wide_name = crate::win::ffi::wide(name);
            let wide_value = crate::win::ffi::wide(temp);
            // SAFETY: 两个缓冲都以 NUL 结尾。
            let ok = unsafe { SetEnvironmentVariableW(wide_name.as_ptr(), wide_value.as_ptr()) };
            if ok == 0 {
                return Err(RunnerFailure(format!(
                    "SetEnvironmentVariableW {name} failed (Win32 {})",
                    crate::win::ffi::last_error_code()
                )));
            }
        }
    }

    let spawned = spawn_in_job_inherited(InheritedSpawnOptions {
        token: session.token_handle()?,
        command: &request.executable,
        args: &request.args,
        cwd: &session.workspace,
    });

    // 清理必须发生，即使 spawn 失败：撤 temp ACE、关令牌、删私有 temp。
    let result = spawned.and_then(|spawned| {
        let pid = spawned.pid;
        let process = spawned.process;
        let job = spawned.job;
        let exit_code = wait_for_process_exit(process.raw())?;
        // 先关 Job 句柄（kill-on-close 兜底），再关进程句柄。
        drop(job);
        drop(process);
        Ok(InheritedRunOutcome {
            pid,
            exit_code,
            private_temp: private_temp.clone(),
        })
    });

    let dispose = session.dispose();
    if let Some(temp) = &private_temp {
        let _ = std::fs::remove_dir_all(temp);
    }
    // dispose 的失败与主结果无关时不能吞：Node 的 runner 只 debugLog，这里同样
    // 不写 stderr（成功路径「不写任何字节」是契约），只在有主错误时保留主错误。
    let _ = dispose;

    result.map_err(RunnerFailure::from)
}

fn create_private_temp(temp_root: &str) -> Result<String, RunnerFailure> {
    // `mkdtempSync(join(tempRoot, "mb-"))` 的等价实现：6 位随机后缀，冲突重试。
    for attempt in 0..64u32 {
        let suffix: String = (0..6)
            .map(|index| {
                const ALPHABET: &[u8] =
                    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
                let seed = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.subsec_nanos())
                    .unwrap_or(0)
                    .wrapping_add(attempt * 7919)
                    .wrapping_add((index as u32) * 104_729)
                    .wrapping_add(std::process::id());
                ALPHABET[(seed as usize) % ALPHABET.len()] as char
            })
            .collect();
        let candidate = winpath::join(&[temp_root.to_string(), format!("mb-{suffix}")]);
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(RunnerFailure(format!("mkdtemp {candidate}: {error}")));
            }
        }
    }
    Err(RunnerFailure(format!(
        "mkdtemp: could not allocate a private temp dir under {temp_root}"
    )))
}

fn spawn_and_capture(
    request: &SandboxRunRequest,
    session: &SandboxSession,
    private_temp: Option<&str>,
    started_at: Instant,
) -> Result<SandboxRunOutcome, RunnerFailure> {
    let token = session.token_handle()?;

    // CreateProcessAsUserW 的环境块：runner 用 lpEnvironment=NULL 继承自己的环境，
    // 私有 temp 只能在这里改 TMP/TEMP。
    let mut env = request.env.clone();
    if let Some(temp) = private_temp {
        env.insert("TMP".to_string(), Value::from(temp));
        env.insert("TEMP".to_string(), Value::from(temp));
    }
    let environment = build_environment_block(&env);

    let stdin = open_null_stdin()?;
    let (stdout_read, stdout_write) = create_capture_pipe()?;
    let (stderr_read, stderr_write) = create_capture_pipe()?;

    let stdout_sink = Arc::new(Mutex::new(OutputSink::new(request.max_capture_bytes)));
    let stderr_sink = Arc::new(Mutex::new(OutputSink::new(request.max_capture_bytes)));
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let stdout_reader = spawn_reader(stdout_read, Arc::clone(&stdout_sink), done_tx.clone());
    let stderr_reader = spawn_reader(stderr_read, Arc::clone(&stderr_sink), done_tx);

    let spawned = spawn_in_job(SpawnOptions {
        token,
        command: &request.executable,
        args: &request.args,
        cwd: &session.workspace,
        stdin: stdin.raw(),
        stdout: stdout_write.raw(),
        stderr: stderr_write.raw(),
        environment: Some(environment),
    });

    // 写端必须立刻在父进程里关掉，否则读线程永远等不到 EOF。
    drop(stdout_write);
    drop(stderr_write);
    drop(stdin);

    let spawned = match spawned {
        Ok(spawned) => spawned,
        Err(error) => {
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err(RunnerFailure(error.message()));
        }
    };
    let pid = spawned.pid;
    let process = spawned.process;
    let job = spawned.job;

    let waited = wait_for_process_exit_timeout(process.raw(), request.timeout_ms)?;
    let (code, timed_out) = match waited {
        Some(code) => (Some(code as i64), false),
        None => {
            // 超时：先杀整棵 Job 树，再等进程真的走完，最后关 Job 句柄（kill-on-close 兜底）。
            let _ = terminate_job(&job, 1);
            let _ = wait_for_process_exit_timeout(process.raw(), 5_000);
            (None, true)
        }
    };

    // 进程退出后再给读线程一点时间把管道读完（等价 Node 的 `close` 事件）。
    let deadline = Instant::now() + Duration::from_millis(DRAIN_GRACE_MS);
    for _ in 0..2 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        if done_rx.recv_timeout(remaining).is_err() {
            break;
        }
    }

    let (stdout, stdout_tail, stdout_omitted) = snapshot(&stdout_sink);
    let (stderr, stderr_tail, stderr_omitted) = snapshot(&stderr_sink);
    let capped = stdout_omitted > 0 || stderr_omitted > 0;

    // 先关 Job 句柄（kill-on-close），再回收线程。
    drop(job);
    drop(process);
    let _ = stdout_reader.join();
    let _ = stderr_reader.join();

    Ok(SandboxRunOutcome {
        result: ExecResult {
            stdout,
            stderr,
            stdout_tail,
            stderr_tail,
            stdout_omitted_bytes: stdout_omitted,
            stderr_omitted_bytes: stderr_omitted,
            code,
            timed_out,
            aborted: false,
            capped,
            spawn_error: None,
            duration_ms: started_at.elapsed().as_millis() as i64,
            timeout_ms: Some(request.timeout_ms as i64),
            sandbox_unavailable: None,
        },
        pid,
        private_temp: private_temp.map(str::to_string),
    })
}

fn snapshot(sink: &Arc<Mutex<OutputSink>>) -> (Vec<u8>, Vec<u8>, usize) {
    match sink.lock() {
        Ok(guard) => (guard.buffer(), guard.tail(), guard.omitted_bytes()),
        Err(poisoned) => {
            let guard = poisoned.into_inner();
            (guard.buffer(), guard.tail(), guard.omitted_bytes())
        }
    }
}
