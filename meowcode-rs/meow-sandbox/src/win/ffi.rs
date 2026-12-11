//! Win32 调用的安全外壳。
//!
//! 只被执行器加载；纯逻辑模块永不碰这里。所有失败都保留 API 名与精确错误码
//! （`Win32Error`），runner 的失败契约靠它。

// 本模块的公开函数会接收 `HANDLE` / `PSID` 原始指针：所有权始终由本 crate 的守卫类型
// （`Handle` / `LocalSid` / `OwnedSid` / `LocalMemory`）持有，生命周期覆盖整个调用，
// 逐个标 `unsafe` 只会把噪音铺满调用点；真正的解引用全部收敛在 `unsafe` 块里。
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::ptr;

use windows_sys::Win32::Foundation::{
    BOOL, CloseHandle, GetLastError, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LocalFree,
    SetHandleInformation,
};
use windows_sys::Win32::Security::PSID;
use windows_sys::Win32::Storage::FileSystem::GetTempPathW;
use windows_sys::Win32::System::Diagnostics::Debug::{
    FORMAT_MESSAGE_FROM_SYSTEM, FORMAT_MESSAGE_IGNORE_INSERTS, FormatMessageW,
};
use windows_sys::Win32::System::Memory::{LPTR, LocalAlloc};

use crate::abi;
use crate::errors::Win32Error;

/// `HANDLE` 的所有权封装：Drop 时 `CloseHandle`。
pub struct Handle(pub HANDLE);

// SAFETY: HANDLE 是内核对象句柄，不带线程亲和性；跨线程转移所有权是安全的
// （读线程正是这么用的：父进程建管道，读线程独占读端）。
unsafe impl Send for Handle {}

impl Handle {
    pub fn is_null(&self) -> bool {
        self.0.is_null()
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }

    /// 交出所有权（调用方负责关闭）。
    pub fn into_raw(self) -> HANDLE {
        let raw = self.0;
        std::mem::forget(self);
        raw
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: 句柄由本 crate 创建且只在这里关闭一次。
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

pub fn is_null_handle(handle: HANDLE) -> bool {
    handle.is_null()
}

pub fn is_invalid_handle(handle: HANDLE) -> bool {
    handle.is_null() || handle == INVALID_HANDLE_VALUE
}

/// `LocalAlloc` 出来的内存；Drop 时 `LocalFree`。
pub struct LocalMemory(pub HLOCAL);

impl LocalMemory {
    pub fn alloc(bytes: usize) -> Result<Self, Win32Error> {
        // SAFETY: LocalAlloc 只按大小分配，返回值由 LocalMemory 托管。
        let memory = unsafe { LocalAlloc(LPTR, bytes) };
        if memory.is_null() {
            return Err(last_error("LocalAlloc", None));
        }
        Ok(Self(memory))
    }

    pub fn as_ptr(&self) -> *mut c_void {
        self.0
    }
}

impl Drop for LocalMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: 指针来自同一次 LocalAlloc，且只释放一次。
            unsafe {
                LocalFree(self.0);
            }
        }
    }
}

/// `ConvertStringSidToSidW` 分配的能力 SID；Drop 时 `LocalFree`。
pub struct LocalSid(pub PSID);

impl LocalSid {
    pub fn as_ptr(&self) -> PSID {
        self.0
    }
}

impl Drop for LocalSid {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: SID 由 ConvertStringSidToSidW 分配，只释放一次。
            unsafe {
                LocalFree(self.0 as HLOCAL);
            }
        }
    }
}

/// `CreateWellKnownSid` / `CopySid` 分配的 SID；用 Rust 堆内存托管。
pub struct OwnedSid(Vec<u8>);

impl OwnedSid {
    pub fn as_ptr(&self) -> PSID {
        self.0.as_ptr() as PSID
    }
}

pub fn alloc_sid_buffer() -> OwnedSid {
    OwnedSid(vec![0u8; abi::SECURITY_MAX_SID_SIZE as usize])
}

pub fn alloc_sid_buffer_len(len: usize) -> OwnedSid {
    OwnedSid(vec![0u8; len])
}

/// `GetLastError()`
pub fn last_error_code() -> u32 {
    // SAFETY: 无参数、无副作用。
    unsafe { GetLastError() }
}

/// `FormatMessageW`：把 Win32 码翻成系统文案（空串表示查不到）。
pub fn error_text(win32_code: u32) -> String {
    let mut buffer = vec![0u16; 1024];
    // SAFETY: 缓冲区长度按 u16 个数传入，FormatMessageW 不会越界写。
    let length = unsafe {
        FormatMessageW(
            FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS,
            ptr::null(),
            win32_code,
            0,
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            ptr::null(),
        )
    };
    if length == 0 {
        return String::new();
    }
    let text: String = String::from_utf16_lossy(&buffer[..length as usize]);
    text.trim().to_string()
}

/// `throwLastError(api, detail)`：`detail` 缺省时用系统文案。
pub fn last_error(api: &str, detail: Option<&str>) -> Win32Error {
    let code = last_error_code();
    let detail = match detail {
        Some(detail) => Some(detail.to_string()),
        None => {
            let text = error_text(code);
            if text.is_empty() { None } else { Some(text) }
        }
    };
    Win32Error::new(api, code, detail)
}

/// `throwWin32(api, code, detail)`：调用方已经拿到错误码时用。
pub fn win32_error(api: &str, win32_code: u32, detail: Option<&str>) -> Win32Error {
    let detail = match detail {
        Some(detail) => Some(detail.to_string()),
        None => {
            let text = error_text(win32_code);
            if text.is_empty() { None } else { Some(text) }
        }
    };
    Win32Error::new(api, win32_code, detail)
}

/// `CloseHandle` + 错误检查。
pub fn close_handle_checked(handle: HANDLE, label: &str) -> Result<(), Win32Error> {
    // SAFETY: 调用方保证句柄有效且不再使用。
    let ok = unsafe { CloseHandle(handle) };
    if ok == 0 {
        return Err(last_error("CloseHandle", Some(label)));
    }
    Ok(())
}

/// `SetHandleInformation(handle, mask, flags)`
pub fn set_handle_information(handle: HANDLE, mask: u32, flags: u32) -> Result<(), Win32Error> {
    // SAFETY: 句柄由调用方保证有效。
    let ok = unsafe { SetHandleInformation(handle, mask, flags) };
    if ok == 0 {
        return Err(last_error("SetHandleInformation", None));
    }
    Ok(())
}

/// `GetTempPathW`：ACL 锁文件路径的稳定根，绝不能用 runner 私有 temp。
pub fn get_temp_path() -> Result<String, Win32Error> {
    let mut buffer = vec![0u16; (abi::MAX_PATH + 1) as usize];
    // SAFETY: 缓冲区容量按 u16 个数传入。
    let length = unsafe { GetTempPathW(buffer.len() as u32, buffer.as_mut_ptr()) };
    if length == 0 {
        return Err(last_error("GetTempPathW", None));
    }
    if length as usize > buffer.len() {
        return Err(Win32Error::new(
            "GetTempPathW",
            122,
            Some(format!(
                "required {length} chars exceed the {}-char buffer",
                buffer.len()
            )),
        ));
    }
    Ok(String::from_utf16_lossy(&buffer[..length as usize]))
}

/// 逐字段比较内存里的两个 SID，避免转字符串 / EqualSid 导致的指针偏移崩溃。
///
/// # Safety
///
/// 两侧指针都必须指向可读的 SID，且 `left_offset` / `right_offset` 落在各自结构内。
pub unsafe fn same_sid_at(
    left: *const u8,
    left_offset: usize,
    right: *const u8,
    right_offset: usize,
) -> bool {
    // SAFETY: 调用方保证两侧指针都指向可读的 SID 头部，偏移在各自结构内。
    unsafe {
        if *left.add(left_offset) != *right.add(right_offset) {
            return false;
        }
        let left_count = *left.add(left_offset + 1);
        let right_count = *right.add(right_offset + 1);
        if left_count != right_count || left_count > abi::SID_MAX_SUB_AUTHORITIES {
            return false;
        }
        for index in 0..6 {
            if *left.add(left_offset + 2 + index) != *right.add(right_offset + 2 + index) {
                return false;
            }
        }
        for index in 0..left_count as usize {
            if read_u32_at(left, left_offset + 8 + index * 4)
                != read_u32_at(right, right_offset + 8 + index * 4)
            {
                return false;
            }
        }
        true
    }
}

/// 读一个字节。
///
/// # Safety
///
/// `pointer.add(offset)` 必须可读。
pub unsafe fn read_u8_at(pointer: *const u8, offset: usize) -> u8 {
    // SAFETY: 调用方保证 pointer.add(offset) 可读。
    unsafe { *pointer.add(offset) }
}

/// 读一个小端 u16。
///
/// # Safety
///
/// `pointer.add(offset..offset + 2)` 必须可读。
pub unsafe fn read_u16_at(pointer: *const u8, offset: usize) -> u16 {
    // SAFETY: 调用方保证 pointer.add(offset..+2) 可读。
    unsafe { u16::from_le_bytes([*pointer.add(offset), *pointer.add(offset + 1)]) }
}

/// 读一个小端 u32。
///
/// # Safety
///
/// `pointer.add(offset..offset + 4)` 必须可读。
pub unsafe fn read_u32_at(pointer: *const u8, offset: usize) -> u32 {
    // SAFETY: 调用方保证 pointer.add(offset..+4) 可读。
    unsafe {
        u32::from_le_bytes([
            *pointer.add(offset),
            *pointer.add(offset + 1),
            *pointer.add(offset + 2),
            *pointer.add(offset + 3),
        ])
    }
}

/// `BOOL` → `Result`
pub fn check_bool(ok: BOOL, api: &str, detail: Option<&str>) -> Result<(), Win32Error> {
    if ok == 0 {
        Err(last_error(api, detail))
    } else {
        Ok(())
    }
}

/// `WIN32_ERROR` → `Result`
pub fn check_win32(code: u32, api: &str, detail: Option<&str>) -> Result<(), Win32Error> {
    if code != abi::ERROR_SUCCESS {
        Err(win32_error(api, code, detail))
    } else {
        Ok(())
    }
}

/// `&str` → 以 NUL 结尾的 UTF-16。
pub fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}
