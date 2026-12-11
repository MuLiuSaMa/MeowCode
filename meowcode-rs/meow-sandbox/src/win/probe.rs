//! 文件系统边界检查：沙箱的 ACL / Low 标签只对本地 NTFS 成立。
//!
//! 对齐 `src/agent/sandbox/windows/probe.ts`。UNC 在进入 Win32 ACL 调用前就拒绝，
//! FAT/exFAT 给出明确错误而不是让 `SetNamedSecurityInfoW` 报一个含糊的 Win32 码。

// 本模块的公开函数会接收 `HANDLE` / `PSID` 原始指针：所有权始终由本 crate 的守卫类型
// （`Handle` / `LocalSid` / `OwnedSid` / `LocalMemory`）持有，生命周期覆盖整个调用，
// 逐个标 `unsafe` 只会把噪音铺满调用点；真正的解引用全部收敛在 `unsafe` 块里。
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ptr;

use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;

use crate::errors::Win32Error;
use crate::win::ffi::wide;
use crate::winpath;

/// `assertLocalNtfs(label, target)`
pub fn assert_local_ntfs(label: &str, target: &str, cwd: &str) -> Result<(), Win32Error> {
    if target.starts_with(r"\\") {
        return Err(Win32Error::new(
            "assertLocalNtfs",
            0,
            Some(format!(
                "{label} is a UNC/network path; the sandbox requires a local NTFS volume: {target}"
            )),
        ));
    }
    let resolved = winpath::resolve(target, cwd, &|_| None);
    let root = winpath::parse_root(&resolved);
    if root.is_empty() {
        return Err(Win32Error::new(
            "assertLocalNtfs",
            0,
            Some(format!("{label} has no volume root: {target}")),
        ));
    }
    let wide_root = wide(&root);
    let mut name_buffer = vec![0u16; 64];
    // SAFETY: 输出缓冲区长度按 u16 个数传入。
    let ok = unsafe {
        GetVolumeInformationW(
            wide_root.as_ptr(),
            ptr::null_mut(),
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            name_buffer.as_mut_ptr(),
            name_buffer.len() as u32,
        )
    };
    if ok == 0 {
        let code = crate::win::ffi::last_error_code();
        return Err(Win32Error::new(
            "GetVolumeInformationW",
            code,
            Some(format!("{label} volume is unavailable: {target}")),
        ));
    }
    let name = String::from_utf16_lossy(&name_buffer);
    let name = name.split('\u{0}').next().unwrap_or("").trim();
    if name.to_uppercase() != "NTFS" {
        let shown = if name.is_empty() {
            "an unknown file system"
        } else {
            name
        };
        return Err(Win32Error::new(
            "GetVolumeInformationW",
            0,
            Some(format!(
                "{label} is on {shown}; the sandbox requires NTFS: {target}"
            )),
        ));
    }
    Ok(())
}
