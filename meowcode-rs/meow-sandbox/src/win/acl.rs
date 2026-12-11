//! ACL 授权：能力 SID 写/删 ACE、Everyone deny FILE_DELETE_CHILD、Low no-write-up 标签。
//!
//! 对齐 `src/agent/sandbox/windows/acl.ts`。每次授权在**一次** `SetNamedSecurityInfoW` 里做三件事；
//! 撤销分两种：temp 用 `revokeWrite`（目录马上删除），工作区用 `revokeGrant`
//! （精确删除我们加的两条 ACE + Low 标签，不留残留）。
//!
//! 「精确 ACE 已存在时跳过 apply」是幂等性的来源——重复 probe 不会让整棵树重复传播。

// 本模块的公开函数会接收 `HANDLE` / `PSID` 原始指针：所有权始终由本 crate 的守卫类型
// （`Handle` / `LocalSid` / `OwnedSid` / `LocalMemory`）持有，生命周期覆盖整个调用，
// 逐个标 `unsafe` 只会把噪音铺满调用点；真正的解引用全部收敛在 `unsafe` 块里。
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::ptr;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Security::Authorization::{
    EXPLICIT_ACCESS_W, GetNamedSecurityInfoW, SetEntriesInAclW, SetNamedSecurityInfoW, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    ACL, AddMandatoryAce, DeleteAce, InitializeAcl, PSECURITY_DESCRIPTOR, PSID,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, LockFileEx, OPEN_ALWAYS, UnlockFileEx,
};
use windows_sys::Win32::System::IO::OVERLAPPED;

use crate::abi;
use crate::errors::Win32Error;
use crate::sha256::digest;
use crate::win::ffi::{
    Handle, LocalMemory, check_bool, get_temp_path, is_invalid_handle, last_error, read_u8_at,
    read_u16_at, read_u32_at, same_sid_at, wide,
};
use crate::winpath;

/// 打包一条 x64 `EXPLICIT_ACCESS_W`（48B；ptstrName 绝对偏移 40）。
pub fn build_explicit_access(
    sid: PSID,
    mode: i32,
    permissions: u32,
    inheritance: u32,
) -> EXPLICIT_ACCESS_W {
    EXPLICIT_ACCESS_W {
        grfAccessPermissions: permissions,
        grfAccessMode: mode,
        grfInheritance: inheritance,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: ptr::null_mut(),
            MultipleTrusteeOperation: abi::NO_MULTIPLE_TRUSTEE,
            TrusteeForm: abi::TRUSTEE_IS_SID,
            TrusteeType: abi::TRUSTEE_IS_UNKNOWN,
            ptstrName: sid as *mut u16,
        },
    }
}

/// 一个受保护目录一把锁；锁根必须来自稳定的 `GetTempPathW`，不能是私有 temp。
pub fn lock_file_path(path: &str) -> Result<String, Win32Error> {
    let digest = digest(path.to_lowercase().as_bytes());
    let mut hex = String::new();
    for byte in &digest[..8] {
        hex.push_str(&format!("{byte:02x}"));
    }
    Ok(winpath::join(&[
        get_temp_path()?,
        "meowcode-acl-locks".to_string(),
        format!("{hex}.lock"),
    ]))
}

/// 用 `LockFileEx` 单字节排他锁串行化 get-merge-set，避免并发授权互相覆盖。
pub fn with_path_lock<T>(
    path: &str,
    action: impl FnOnce() -> Result<T, Win32Error>,
) -> Result<T, Win32Error> {
    let lock_path = lock_file_path(path)?;
    if let Some(parent) = std::path::Path::new(&lock_path).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let wide_path = wide(&lock_path);
    // SAFETY: 以 NUL 结尾的 UTF-16 路径；不继承句柄。
    let handle = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            abi::GENERIC_READ | abi::GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_ALWAYS,
            0,
            ptr::null_mut(),
        )
    };
    if is_invalid_handle(handle) {
        return Err(last_error("CreateFileW", Some(&lock_path)));
    }
    let handle = Handle(handle);

    // Koffi 3.1.1 对 LockFileEx/UnlockFileEx 传 NULL 会崩；零值 OVERLAPPED 等价。
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    // SAFETY: overlapped 指向栈上合法的零值结构。
    let locked = unsafe {
        LockFileEx(
            handle.raw(),
            abi::LOCKFILE_EXCLUSIVE_LOCK,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if locked == 0 {
        return Err(last_error("LockFileEx", Some(&lock_path)));
    }

    let result = action();

    // SAFETY: 与上面的 LockFileEx 配对。
    let unlocked = unsafe { UnlockFileEx(handle.raw(), 0, 1, 0, &mut overlapped) };
    if unlocked == 0 {
        let error = last_error("UnlockFileEx", Some(&lock_path));
        return match result {
            Err(inner) => Err(inner),
            Ok(_) => Err(error),
        };
    }
    drop(handle);
    result
}

struct CurrentSecurity {
    old_acl: *mut ACL,
    label_acl: *mut ACL,
    descriptor: *mut c_void,
}

impl CurrentSecurity {
    fn free_descriptor(&mut self) -> Result<(), Win32Error> {
        if self.descriptor.is_null() {
            return Ok(());
        }
        // SAFETY: descriptor 由 GetNamedSecurityInfoW 分配，只释放一次。
        let freed = unsafe { windows_sys::Win32::Foundation::LocalFree(self.descriptor as HANDLE) };
        if !freed.is_null() {
            return Err(last_error("LocalFree", None));
        }
        self.descriptor = ptr::null_mut();
        Ok(())
    }
}

impl Drop for CurrentSecurity {
    fn drop(&mut self) {
        if !self.descriptor.is_null() {
            // SAFETY: 兜底释放，失败已在 free_descriptor 里报过。
            unsafe {
                windows_sys::Win32::Foundation::LocalFree(self.descriptor as HANDLE);
            }
            self.descriptor = ptr::null_mut();
        }
    }
}

/// 读当前 DACL + 标签 ACL；descriptor 是唯一可 LocalFree 的分配，ACL 在它里面。
fn read_current_security(path: &str) -> Result<CurrentSecurity, Win32Error> {
    let wide_path = wide(path);
    let mut owner: PSID = ptr::null_mut();
    let mut group: PSID = ptr::null_mut();
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut sacl: *mut ACL = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: 输出指针都指向栈上的指针变量。
    let result = unsafe {
        GetNamedSecurityInfoW(
            wide_path.as_ptr(),
            abi::SE_FILE_OBJECT,
            abi::DACL_SECURITY_INFORMATION | abi::LABEL_SECURITY_INFORMATION,
            &mut owner,
            &mut group,
            &mut dacl,
            &mut sacl,
            &mut descriptor,
        )
    };
    if result != abi::ERROR_SUCCESS {
        return Err(crate::win::ffi::win32_error(
            "GetNamedSecurityInfoW",
            result,
            Some(path),
        ));
    }
    Ok(CurrentSecurity {
        old_acl: dacl,
        label_acl: sacl,
        descriptor,
    })
}

/// 构造 Low no-write-up 标签 ACL；调用方用 LocalFree 释放。
fn build_low_label_acl(low_label_sid: PSID) -> Result<LocalMemory, Win32Error> {
    // SAFETY: low_label_sid 是有效的 well-known SID。
    let sid_length = unsafe { windows_sys::Win32::Security::GetLengthSid(low_label_sid) };
    if sid_length == 0 {
        return Err(last_error("GetLengthSid", Some("Low mandatory label SID")));
    }
    let acl_length = abi::ACL_HEADER_SIZE + abi::MANDATORY_ACE_OVERHEAD + sid_length;
    let acl = LocalMemory::alloc(acl_length as usize)
        .map_err(|error| Win32Error::new(&error.api, error.win32_code, error.detail.clone()))?;
    // SAFETY: 缓冲大小与 InitializeAcl 传入的 naclLength 一致。
    let initialized =
        unsafe { InitializeAcl(acl.as_ptr() as *mut ACL, acl_length, abi::ACL_REVISION) };
    if initialized == 0 {
        return Err(last_error("InitializeAcl", Some("Low mandatory label ACL")));
    }
    // SAFETY: ACL 已初始化，容量足够容纳一条 mandatory ACE。
    let added = unsafe {
        AddMandatoryAce(
            acl.as_ptr() as *mut ACL,
            abi::ACL_REVISION,
            abi::SUB_CONTAINERS_AND_OBJECTS_INHERIT,
            abi::SYSTEM_MANDATORY_LABEL_NO_WRITE_UP,
            low_label_sid,
        )
    };
    if added == 0 {
        return Err(last_error(
            "AddMandatoryAce",
            Some("Low mandatory label ACL"),
        ));
    }
    Ok(acl)
}

enum LabelEdit {
    Apply(LocalMemory),
    Clear,
    Keep,
}

fn merge_and_apply(
    path: &str,
    entries: &[EXPLICIT_ACCESS_W],
    old_acl: *mut ACL,
    label_edit: LabelEdit,
    security: &mut CurrentSecurity,
    label: &str,
) -> Result<(), Win32Error> {
    let wide_path = wide(path);
    let mut new_acl: *mut ACL = ptr::null_mut();
    // SAFETY: entries 长度与 count 一致；old_acl 来自 read_current_security。
    let merge_result = unsafe {
        SetEntriesInAclW(
            entries.len() as u32,
            entries.as_ptr(),
            old_acl as *const ACL,
            &mut new_acl,
        )
    };
    if merge_result != abi::ERROR_SUCCESS {
        return Err(crate::win::ffi::win32_error(
            "SetEntriesInAclW",
            merge_result,
            Some(&format!("{label}({path})")),
        ));
    }
    if new_acl.is_null() {
        return Err(last_error(
            "SetEntriesInAclW",
            Some(&format!("{label}({path}): null new ACL")),
        ));
    }
    let new_acl_guard = LocalMemory(new_acl as *mut c_void);

    let (information, sacl) = match &label_edit {
        LabelEdit::Keep => (abi::DACL_SECURITY_INFORMATION, ptr::null()),
        LabelEdit::Clear => (
            abi::DACL_SECURITY_INFORMATION | abi::LABEL_SECURITY_INFORMATION,
            ptr::null(),
        ),
        LabelEdit::Apply(acl) => (
            abi::DACL_SECURITY_INFORMATION | abi::LABEL_SECURITY_INFORMATION,
            acl.as_ptr() as *const ACL,
        ),
    };

    // SAFETY: 路径以 NUL 结尾；DACL/SACL 指针来自 SetEntriesInAclW / build_low_label_acl。
    let apply_result = unsafe {
        SetNamedSecurityInfoW(
            wide_path.as_ptr(),
            abi::SE_FILE_OBJECT,
            information,
            ptr::null_mut(),
            ptr::null_mut(),
            new_acl_guard.as_ptr() as *const ACL,
            sacl,
        )
    };
    let freed_descriptor = security.free_descriptor();
    if apply_result != abi::ERROR_SUCCESS {
        return Err(crate::win::ffi::win32_error(
            "SetNamedSecurityInfoW",
            apply_result,
            Some(&format!("{label}({path})")),
        ));
    }
    freed_descriptor
}

unsafe fn find_exact_entry_index(
    acl: *const u8,
    ace_type: u8,
    inheritance: u8,
    mask: u32,
    sid: PSID,
) -> i64 {
    // SAFETY: 调用方保证 acl 指向一个完整的 ACL 头部 + ACE 序列。
    unsafe {
        let acl_size = read_u16_at(acl, 2) as usize;
        let ace_count = read_u16_at(acl, 4) as usize;
        if !(8..=1_048_576).contains(&acl_size) {
            return -1;
        }
        let mut offset = 8usize;
        for index in 0..ace_count {
            let ace_size = read_u16_at(acl, offset + 2) as usize;
            if ace_size < 8 || offset + ace_size > acl_size {
                return -1;
            }
            let exact = read_u8_at(acl, offset) == ace_type
                && read_u8_at(acl, offset + 1) == inheritance
                && read_u32_at(acl, offset + 4) == mask;
            if exact && same_sid_at(acl, offset + 8, sid as *const u8, 0) {
                return index as i64;
            }
            offset += ace_size;
        }
        -1
    }
}

unsafe fn has_exact_entry(
    acl: *const u8,
    ace_type: u8,
    inheritance: u8,
    mask: u32,
    sid: PSID,
) -> bool {
    // SAFETY: 透传给 find_exact_entry_index，约束相同。
    unsafe { find_exact_entry_index(acl, ace_type, inheritance, mask, sid) >= 0 }
}

unsafe fn has_exact_label(label_acl: *const u8, low_label_sid: PSID) -> bool {
    // SAFETY: 透传给 has_exact_entry，约束相同。
    unsafe {
        has_exact_entry(
            label_acl,
            abi::SYSTEM_MANDATORY_LABEL_ACE_TYPE as u8,
            abi::SUB_CONTAINERS_AND_OBJECTS_INHERIT as u8,
            abi::SYSTEM_MANDATORY_LABEL_NO_WRITE_UP,
            low_label_sid,
        )
    }
}

unsafe fn has_exact_grant(old_acl: *const u8, sid: PSID) -> bool {
    // SAFETY: 透传给 has_exact_entry，约束相同。
    unsafe {
        has_exact_entry(
            old_acl,
            abi::ACCESS_ALLOWED_ACE_TYPE,
            abi::SUB_CONTAINERS_AND_OBJECTS_INHERIT as u8,
            abi::GRANT_MASK,
            sid,
        )
    }
}

unsafe fn has_exact_deny(old_acl: *const u8, world_sid: PSID) -> bool {
    // SAFETY: 透传给 has_exact_entry，约束相同。
    unsafe {
        has_exact_entry(
            old_acl,
            abi::ACCESS_DENIED_ACE_TYPE,
            abi::CONTAINER_INHERIT_ACE as u8,
            abi::FILE_DELETE_CHILD,
            world_sid,
        )
    }
}

unsafe fn has_foreign_grant(old_acl: *const u8, sid: PSID) -> bool {
    // SAFETY: 调用方保证 old_acl 指向一个完整的 ACL。
    unsafe {
        let acl_size = read_u16_at(old_acl, 2) as usize;
        let ace_count = read_u16_at(old_acl, 4) as usize;
        if !(8..=1_048_576).contains(&acl_size) {
            return false;
        }
        let mut offset = 8usize;
        for _ in 0..ace_count {
            let ace_size = read_u16_at(old_acl, offset + 2) as usize;
            if ace_size < 8 || offset + ace_size > acl_size {
                return false;
            }
            let is_grant = read_u8_at(old_acl, offset) == abi::ACCESS_ALLOWED_ACE_TYPE
                && read_u32_at(old_acl, offset + 4) == abi::GRANT_MASK;
            if is_grant && !same_sid_at(old_acl, offset + 8, sid as *const u8, 0) {
                return true;
            }
            offset += ace_size;
        }
        false
    }
}

/// 给能力 SID 授予 GRANT_MASK、给 Everyone 拒绝 FILE_DELETE_CHILD（只继承子目录）、
/// 打 Low 标签，一次 merge + apply。精确 ACE 已存在时跳过 apply（避免整树重复传播）。
pub fn grant_write(
    path: &str,
    sid: PSID,
    low_label_sid: PSID,
    world_sid: PSID,
) -> Result<(), Win32Error> {
    with_path_lock(path, || {
        let mut security = read_current_security(path)?;
        // SAFETY: old_acl / label_acl 都指向 GetNamedSecurityInfoW 返回的 descriptor 内部。
        let already = unsafe {
            !security.old_acl.is_null()
                && !security.label_acl.is_null()
                && has_exact_grant(security.old_acl as *const u8, sid)
                && has_exact_deny(security.old_acl as *const u8, world_sid)
                && has_exact_label(security.label_acl as *const u8, low_label_sid)
        };
        if already {
            return security.free_descriptor();
        }
        let label = build_low_label_acl(low_label_sid)?;
        let entries = [
            build_explicit_access(
                world_sid,
                abi::DENY_ACCESS,
                abi::FILE_DELETE_CHILD,
                abi::CONTAINER_INHERIT_ACE,
            ),
            build_explicit_access(
                sid,
                abi::GRANT_ACCESS,
                abi::GRANT_MASK,
                abi::SUB_CONTAINERS_AND_OBJECTS_INHERIT,
            ),
        ];
        merge_and_apply(
            path,
            &entries,
            security.old_acl,
            LabelEdit::Apply(label),
            &mut security,
            "grantWrite",
        )
    })
}

/// 撤销一个临时目录的能力 ACE；目录随后会被删除，残留的 world deny 无影响。
pub fn revoke_write(path: &str, sid: PSID) -> Result<bool, Win32Error> {
    with_path_lock(path, || {
        let mut security = read_current_security(path)?;
        if security.old_acl.is_null() {
            security.free_descriptor()?;
            return Ok(false);
        }
        // SAFETY: old_acl 指向 descriptor 内部。
        let foreign = unsafe { has_foreign_grant(security.old_acl as *const u8, sid) };
        let entries = [build_explicit_access(
            sid,
            abi::REVOKE_ACCESS,
            0,
            abi::SUB_CONTAINERS_AND_OBJECTS_INHERIT,
        )];
        merge_and_apply(
            path,
            &entries,
            security.old_acl,
            if foreign {
                LabelEdit::Keep
            } else {
                LabelEdit::Clear
            },
            &mut security,
            "revokeWrite",
        )?;
        Ok(true)
    })
}

/// 完整撤销工作区/额外根：精确删除我们加的能力 ACE 与 Everyone deny，
/// 无其他能力授权时清掉 Low 标签。
pub fn revoke_grant(
    path: &str,
    cap_sid: PSID,
    world_sid: PSID,
    low_label_sid: PSID,
) -> Result<bool, Win32Error> {
    with_path_lock(path, || {
        let mut security = read_current_security(path)?;
        if security.old_acl.is_null() {
            security.free_descriptor()?;
            return Ok(false);
        }

        let mut indices: Vec<u32> = Vec::new();
        // SAFETY: old_acl / label_acl 指向 descriptor 内部。
        unsafe {
            let grant_index = find_exact_entry_index(
                security.old_acl as *const u8,
                abi::ACCESS_ALLOWED_ACE_TYPE,
                abi::SUB_CONTAINERS_AND_OBJECTS_INHERIT as u8,
                abi::GRANT_MASK,
                cap_sid,
            );
            if grant_index >= 0 {
                indices.push(grant_index as u32);
            }
            let deny_index = find_exact_entry_index(
                security.old_acl as *const u8,
                abi::ACCESS_DENIED_ACE_TYPE,
                abi::CONTAINER_INHERIT_ACE as u8,
                abi::FILE_DELETE_CHILD,
                world_sid,
            );
            if deny_index >= 0 {
                indices.push(deny_index as u32);
            }
        }

        let clear_label = unsafe {
            !has_foreign_grant(security.old_acl as *const u8, cap_sid)
                && !security.label_acl.is_null()
                && has_exact_label(security.label_acl as *const u8, low_label_sid)
        };
        if indices.is_empty() && !clear_label {
            security.free_descriptor()?;
            return Ok(false);
        }

        // 从大到小删，避免前面的删除让后面的下标错位。
        indices.sort_unstable_by(|left, right| right.cmp(left));
        let removed_count = indices.len();
        for index in &indices {
            // SAFETY: index 来自 find_exact_entry_index，仍在当前 ACL 范围内。
            let deleted = unsafe { DeleteAce(security.old_acl, *index) };
            if deleted == 0 {
                let error = last_error("DeleteAce", Some(path));
                security.free_descriptor()?;
                return Err(error);
            }
        }

        let wide_path = wide(path);
        let information = if clear_label {
            abi::DACL_SECURITY_INFORMATION | abi::LABEL_SECURITY_INFORMATION
        } else {
            abi::DACL_SECURITY_INFORMATION
        };
        // SAFETY: DACL 指针仍在 descriptor 内部且已按索引删过 ACE。
        let apply_result = unsafe {
            SetNamedSecurityInfoW(
                wide_path.as_ptr(),
                abi::SE_FILE_OBJECT,
                information,
                ptr::null_mut(),
                ptr::null_mut(),
                security.old_acl as *const ACL,
                ptr::null(),
            )
        };
        let freed = security.free_descriptor();
        if apply_result != abi::ERROR_SUCCESS {
            return Err(crate::win::ffi::win32_error(
                "SetNamedSecurityInfoW",
                apply_result,
                Some(&format!("revokeGrant({path})")),
            ));
        }
        freed?;
        Ok(removed_count > 0 || clear_label)
    })
}

/// 断言一条 check_bool 成功（导出给 session 复用）。
pub fn check(ok: i32, api: &str, detail: Option<&str>) -> Result<(), Win32Error> {
    check_bool(ok, api, detail)
}
