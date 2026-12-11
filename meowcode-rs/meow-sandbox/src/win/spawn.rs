//! 受限令牌起进程：挂起创建 → 挂进 Job → 恢复运行。
//!
//! 对齐 `src/agent/sandbox/windows/spawn.ts`。三个不能动的点：
//! - **不能加 `CREATE_NO_WINDOW`**：受限令牌下会破坏 DLL 初始化；
//! - **先挂起再入 Job**：否则子进程可能在挂进 Job 前就 fork 出孙进程逃逸；
//! - `STARTF_USESTDHANDLES` 直接把父进程的管道交给子进程，字节不经过第二层缓冲。

// 本模块的公开函数会接收 `HANDLE` / `PSID` 原始指针：所有权始终由本 crate 的守卫类型
// （`Handle` / `LocalSid` / `OwnedSid` / `LocalMemory`）持有，生命周期覆盖整个调用，
// 逐个标 `unsafe` 只会把噪音铺满调用点；真正的解引用全部收敛在 `unsafe` 块里。
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::ptr;

use windows_sys::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows_sys::Win32::System::Console::GetStdHandle;
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, PROCESS_INFORMATION, ResumeThread,
    STARTUPINFOW,
};

use crate::abi;
use crate::errors::Win32Error;
use crate::runner_args::build_windows_command_line;
use crate::win::ffi::{Handle, check_bool, is_invalid_handle, last_error, wide};
use crate::win::job::create_kill_on_close_job;

pub struct SpawnedJobProcess {
    pub pid: u32,
    /// 调用方用 waitForProcessExit 关闭
    pub process: Handle,
    /// 调用方在子进程退出后关闭（kill-on-close）
    pub job: Handle,
}

pub struct SpawnOptions<'a> {
    pub token: HANDLE,
    pub command: &'a str,
    pub args: &'a [String],
    pub cwd: &'a str,
    pub stdin: HANDLE,
    pub stdout: HANDLE,
    pub stderr: HANDLE,
    /// UTF-16 环境块（`NAME=VALUE\0...\0\0`）；`None` = 继承调用方环境。
    pub environment: Option<Vec<u16>>,
}

/// `spawnInheritedJobProcess` 的入参：stdio 用 runner 自己的标准句柄。
pub struct InheritedSpawnOptions<'a> {
    pub token: HANDLE,
    pub command: &'a str,
    pub args: &'a [String],
    pub cwd: &'a str,
}

fn inheritable_security_attributes() -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: ptr::null_mut(),
        bInheritHandle: 1,
    }
}

/// 打开 `NUL` 作为子进程 stdin：等价 Node `stdio: ["ignore", ...]`（读到立即 EOF）。
pub fn open_null_stdin() -> Result<Handle, Win32Error> {
    let path = wide("NUL");
    let attributes = inheritable_security_attributes();
    // SAFETY: 以 NUL 结尾的 UTF-16 路径；句柄可继承以便子进程拿到。
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            abi::GENERIC_READ,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            &attributes,
            OPEN_EXISTING,
            0,
            ptr::null_mut(),
        )
    };
    if is_invalid_handle(handle) {
        return Err(last_error("CreateFileW", Some("NUL")));
    }
    Ok(Handle(handle))
}

/// 造一对匿名管道：写端可继承（交给子进程），读端不继承（留在父进程）。
pub fn create_capture_pipe() -> Result<(Handle, Handle), Win32Error> {
    let attributes = inheritable_security_attributes();
    let mut read: HANDLE = INVALID_HANDLE_VALUE;
    let mut write: HANDLE = INVALID_HANDLE_VALUE;
    // SAFETY: 输出指针指向栈上的 HANDLE。
    let ok = unsafe { CreatePipe(&mut read, &mut write, &attributes, 0) };
    check_bool(ok, "CreatePipe", None)?;
    let read = Handle(read);
    let write = Handle(write);
    // 读端绝不能被继承，否则父进程的读线程会被子进程续命。
    crate::win::ffi::set_handle_information(read.raw(), abi::HANDLE_FLAG_INHERIT, 0)?;
    Ok((read, write))
}

/// 以受限令牌创建挂起进程，挂进 Job 后恢复运行。
pub fn spawn_in_job(options: SpawnOptions<'_>) -> Result<SpawnedJobProcess, Win32Error> {
    let mut startup_info: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup_info.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    startup_info.dwFlags = abi::STARTF_USESTDHANDLES | abi::STARTF_USESHOWWINDOW;
    startup_info.wShowWindow = abi::SW_HIDE;
    startup_info.hStdInput = options.stdin;
    startup_info.hStdOutput = options.stdout;
    startup_info.hStdError = options.stderr;

    let environment = options.environment;
    create_suspended_in_job(
        options.token,
        options.command,
        options.args,
        options.cwd,
        &startup_info,
        environment.as_deref(),
    )
}

/// `spawnInheritedJobProcess`：stdio 直接继承 runner 自己的标准句柄。
///
/// 与 `spawn_in_job` 的差别只在「字节怎么走」：**不建第二层管道**，子进程直接写
/// server 建的那对管道，所以
/// - 输出是流式的（长命令不会等到结束才吐字节）；
/// - stdout / stderr 的交错顺序原样保留；
/// - runner 自己一个字节都不写（Node 的「成功时不写任何字节」契约）。
///
/// 隔离强度完全不变：仍然是受限令牌 + 挂起创建 + 入 Job + 恢复运行。
pub fn spawn_in_job_inherited(
    options: InheritedSpawnOptions<'_>,
) -> Result<SpawnedJobProcess, Win32Error> {
    let stdin = standard_handle(abi::STD_INPUT_HANDLE, "stdin")?;
    let stdout = standard_handle(abi::STD_OUTPUT_HANDLE, "stdout")?;
    let stderr = standard_handle(abi::STD_ERROR_HANDLE, "stderr")?;

    // 运行时可能把 std 句柄的继承位清掉了；这里临时恢复，创建完立刻还原，
    // 否则 runner 后续自己 spawn 的任何东西都会意外继承这三个句柄。
    let mut enabled: Vec<HANDLE> = Vec::with_capacity(3);
    for (handle, label) in [(stdin, "stdin"), (stdout, "stdout"), (stderr, "stderr")] {
        if let Err(error) = crate::win::ffi::set_handle_information(
            handle,
            abi::HANDLE_FLAG_INHERIT,
            abi::HANDLE_FLAG_INHERIT,
        ) {
            restore_inherit(&enabled);
            return Err(Win32Error::new(
                "SetHandleInformation",
                error.win32_code,
                Some(format!("{label} (enable inherit)")),
            ));
        }
        enabled.push(handle);
    }

    let mut startup_info: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup_info.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    // 不能加 CREATE_NO_WINDOW：受限令牌下会破坏 DLL 初始化。
    startup_info.dwFlags = abi::STARTF_USESTDHANDLES | abi::STARTF_USESHOWWINDOW;
    startup_info.wShowWindow = abi::SW_HIDE;
    startup_info.hStdInput = stdin;
    startup_info.hStdOutput = stdout;
    startup_info.hStdError = stderr;

    // lpEnvironment = NULL：子进程继承 runner 自己的环境块（私有 temp 靠
    // SetEnvironmentVariableW 改 runner 环境，与 Node 完全一致）。
    let created = create_suspended_in_job(
        options.token,
        options.command,
        options.args,
        options.cwd,
        &startup_info,
        None,
    );
    restore_inherit(&enabled);
    created
}

fn restore_inherit(handles: &[HANDLE]) {
    for handle in handles {
        // 还原失败不影响子进程：句柄已经在子进程里，父进程的继承位只影响后续 spawn。
        let _ = crate::win::ffi::set_handle_information(*handle, abi::HANDLE_FLAG_INHERIT, 0);
    }
}

fn standard_handle(selector: u32, label: &str) -> Result<HANDLE, Win32Error> {
    // SAFETY: GetStdHandle 无副作用，selector 取 STD_* 常量。
    let handle = unsafe { GetStdHandle(selector) };
    if is_invalid_handle(handle) {
        return Err(last_error(
            "GetStdHandle",
            Some(&format!("null {label} handle")),
        ));
    }
    Ok(handle)
}

/// 两条 spawn 路径的公共骨架：挂起创建 → 入 Job → 恢复。
///
/// 「先挂起再入 Job」是隔离硬约束：否则子进程可能在挂进 Job 前就 fork 出孙进程逃逸。
fn create_suspended_in_job(
    token: HANDLE,
    command: &str,
    args: &[String],
    cwd: &str,
    startup_info: &STARTUPINFOW,
    environment: Option<&[u16]>,
) -> Result<SpawnedJobProcess, Win32Error> {
    let job = create_kill_on_close_job()?;
    let mut command_line = wide(&build_windows_command_line(command, args));
    let wide_cwd = wide(cwd);
    let creation_flags = abi::CREATE_SUSPENDED
        | if environment.is_some() {
            CREATE_UNICODE_ENVIRONMENT
        } else {
            0
        };

    let mut process_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: command_line 是可写的 NUL 结尾缓冲（CreateProcessAsUserW 会就地改写），
    // startup_info / process_info 大小与 Win32 约定一致。
    let created = unsafe {
        CreateProcessAsUserW(
            token,
            ptr::null(),
            command_line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            1,
            creation_flags,
            environment
                .map(|block| block.as_ptr() as *const c_void)
                .unwrap_or(ptr::null()),
            wide_cwd.as_ptr(),
            startup_info,
            &mut process_info,
        )
    };
    if created == 0 {
        let error = last_error(
            "CreateProcessAsUserW",
            Some(&format!("command: {command}, cwd: {cwd}")),
        );
        drop(job);
        return Err(error);
    }

    let process = Handle(process_info.hProcess);
    let thread = Handle(process_info.hThread);
    if process_info.hProcess.is_null() || process_info.hThread.is_null() {
        crate::win::token::terminate_process(process_info.hProcess, 1);
        return Err(Win32Error::new(
            "CreateProcessAsUserW",
            0,
            Some(format!(
                "CreateProcessAsUserW succeeded but returned null process/thread handles (pid {})",
                process_info.dwProcessId
            )),
        ));
    }

    if let Err(error) = crate::win::job::assign_process_to_job(&job, process.raw()) {
        let code = error.win32_code;
        crate::win::token::terminate_process(process.raw(), 1);
        drop(thread);
        drop(process);
        drop(job);
        return Err(Win32Error::new(
            "AssignProcessToJobObject",
            code,
            Some(format!("pid {}", process_info.dwProcessId)),
        ));
    }

    // SAFETY: 线程句柄有效。
    let resumed = unsafe { ResumeThread(thread.raw()) };
    if resumed == u32::MAX {
        let code = crate::win::ffi::last_error_code();
        crate::win::token::terminate_process(process.raw(), 1);
        drop(thread);
        drop(process);
        drop(job);
        return Err(Win32Error::new("ResumeThread", code, None));
    }
    drop(thread);

    Ok(SpawnedJobProcess {
        pid: process_info.dwProcessId,
        process,
        job,
    })
}
