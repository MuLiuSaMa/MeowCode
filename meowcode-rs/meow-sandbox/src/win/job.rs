//! 作业对象与等待：`KILL_ON_JOB_CLOSE` 的匿名 Job + 等子进程退出。
//!
//! 对齐 `src/agent/sandbox/windows/job.ts`。Job 是「进程树不留残留」的兜底：
//! 最后一个句柄关闭时整棵树被杀，runner 被硬杀也不会留下孙进程。

// 本模块的公开函数会接收 `HANDLE` / `PSID` 原始指针：所有权始终由本 crate 的守卫类型
// （`Handle` / `LocalSid` / `OwnedSid` / `LocalMemory`）持有，生命周期覆盖整个调用，
// 逐个标 `unsafe` 只会把噪音铺满调用点；真正的解引用全部收敛在 `unsafe` 块里。
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ptr;

use windows_sys::Win32::Foundation::{GetLastError, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOBOBJECT_BASIC_LIMIT_INFORMATION,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, SetInformationJobObject, TerminateJobObject,
};
use windows_sys::Win32::System::Threading::{GetExitCodeProcess, WaitForSingleObject};

use crate::abi;
use crate::errors::Win32Error;
use crate::win::ffi::{Handle, check_bool, last_error, win32_error};

/// 创建 KILL_ON_JOB_CLOSE 的匿名 Job。
pub fn create_kill_on_close_job() -> Result<Handle, Win32Error> {
    // SAFETY: 匿名 Job（lpName = NULL），不需要 SECURITY_ATTRIBUTES。
    let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
    if job.is_null() {
        return Err(last_error("CreateJobObjectW", None));
    }
    let job = Handle(job);

    let mut information: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    information.BasicLimitInformation = JOBOBJECT_BASIC_LIMIT_INFORMATION {
        LimitFlags: abi::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        ..unsafe { std::mem::zeroed() }
    };
    // SAFETY: 结构体大小与 JobObjectExtendedLimitInformation 匹配。
    let ok = unsafe {
        SetInformationJobObject(
            job.raw(),
            abi::JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
            &information as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const _,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    };
    if ok == 0 {
        let code = unsafe { GetLastError() };
        return Err(win32_error("SetInformationJobObject", code, None));
    }
    Ok(job)
}

/// 把挂起的子进程挂进 Job。
pub fn assign_process_to_job(job: &Handle, process: HANDLE) -> Result<(), Win32Error> {
    // SAFETY: 两个句柄都有效。
    let ok = unsafe { AssignProcessToJobObject(job.raw(), process) };
    check_bool(ok, "AssignProcessToJobObject", None)
}

/// 强杀 Job 里的整棵树（超时路径用；比 taskkill /T 更彻底，因为 Job 覆盖脱离父子关系的进程）。
pub fn terminate_job(job: &Handle, exit_code: u32) -> Result<(), Win32Error> {
    // SAFETY: Job 句柄有效。
    let ok = unsafe { TerminateJobObject(job.raw(), exit_code) };
    check_bool(ok, "TerminateJobObject", None)
}

/// 等子进程退出并返回完整 32 位退出码。
pub fn wait_for_process_exit(process: HANDLE) -> Result<u32, Win32Error> {
    // SAFETY: 句柄有效。
    let waited = unsafe { WaitForSingleObject(process, abi::INFINITE) };
    if waited == u32::MAX {
        return Err(last_error("WaitForSingleObject", None));
    }
    let mut exit_code: u32 = 0;
    // SAFETY: 输出指针指向栈上的 u32。
    let ok = unsafe { GetExitCodeProcess(process, &mut exit_code) };
    check_bool(ok, "GetExitCodeProcess", None)?;
    Ok(exit_code)
}

/// 带超时的等待：`Ok(Some(code))` = 正常退出，`Ok(None)` = 超时。
pub fn wait_for_process_exit_timeout(
    process: HANDLE,
    timeout_ms: u32,
) -> Result<Option<u32>, Win32Error> {
    // SAFETY: 句柄有效。
    let waited = unsafe { WaitForSingleObject(process, timeout_ms) };
    if waited == WAIT_TIMEOUT {
        return Ok(None);
    }
    if waited == u32::MAX {
        return Err(last_error("WaitForSingleObject", None));
    }
    if waited != WAIT_OBJECT_0 {
        return Err(last_error(
            "WaitForSingleObject",
            Some(&format!("wait result {waited}")),
        ));
    }
    let mut exit_code: u32 = 0;
    // SAFETY: 输出指针指向栈上的 u32。
    let ok = unsafe { GetExitCodeProcess(process, &mut exit_code) };
    check_bool(ok, "GetExitCodeProcess", None)?;
    Ok(Some(exit_code))
}
