//! 受限令牌：打开当前进程令牌、找登录会话 SID、造 WRITE_RESTRICTED 令牌、
//! 降到 Low 完整性、把能力 SID 并进默认 DACL。
//!
//! 对齐 `src/agent/sandbox/windows/token.ts`。三条硬约束不能动：
//! - `DISABLE_MAX_PRIVILEGE | WRITE_RESTRICTED`（不加 `LUA_TOKEN`）；
//! - 限制 SID 列表只放 logon + Everyone + 能力 SID，**不放** Authenticated Users / INTERACTIVE / LOCAL
//!   （WMI 与 Public 目录写逃逸）；
//! - 完整性必须降到 Low，才能与 `grantWrite` 写入的 Low 标签匹配。

// 本模块的公开函数会接收 `HANDLE` / `PSID` 原始指针：所有权始终由本 crate 的守卫类型
// （`Handle` / `LocalSid` / `OwnedSid` / `LocalMemory`）持有，生命周期覆盖整个调用，
// 逐个标 `unsafe` 只会把噪音铺满调用点；真正的解引用全部收敛在 `unsafe` 块里。
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::ptr;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Security::Authorization::{EXPLICIT_ACCESS_W, SetEntriesInAclW, TRUSTEE_W};
use windows_sys::Win32::Security::{
    CREATE_RESTRICTED_TOKEN_FLAGS, CopySid, CreateRestrictedToken, CreateWellKnownSid,
    DISABLE_MAX_PRIVILEGE, GetLengthSid, GetTokenInformation, IsValidSid, PSID, SID_AND_ATTRIBUTES,
    SetTokenInformation, TOKEN_MANDATORY_LABEL, TokenDefaultDacl, TokenGroups, TokenIntegrityLevel,
    WRITE_RESTRICTED,
};
use windows_sys::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, OpenProcessToken, TerminateProcess,
};

use crate::abi;
use crate::errors::Win32Error;
use crate::types::SandboxMode;
use crate::win::acl::build_explicit_access;
use crate::win::ffi::{
    Handle, LocalMemory, LocalSid, OwnedSid, alloc_sid_buffer, alloc_sid_buffer_len, check_bool,
    check_win32, last_error, wide,
};

/// 打开当前进程令牌（经 OpenProcess 句柄，不直接寻址伪句柄）。
pub fn open_current_process_token() -> Result<Handle, Win32Error> {
    let pid = unsafe { GetCurrentProcessId() };
    // SAFETY: 用当前进程 pid 打开自己的句柄，只请求查询权限。
    let process = unsafe { OpenProcess(abi::PROCESS_QUERY_INFORMATION, 0, pid) };
    if process.is_null() {
        return Err(last_error("OpenProcess", Some(&format!("pid {pid}"))));
    }
    let process = Handle(process);

    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: 输出指针指向栈上的 HANDLE。
    let opened = unsafe {
        OpenProcessToken(
            process.raw(),
            abi::TOKEN_QUERY
                | abi::TOKEN_DUPLICATE
                | abi::TOKEN_ADJUST_DEFAULT
                | abi::TOKEN_ASSIGN_PRIMARY,
            &mut token,
        )
    };
    if opened == 0 {
        return Err(last_error("OpenProcessToken", Some(&format!("pid {pid}"))));
    }
    drop(process);
    if token.is_null() {
        return Err(last_error("OpenProcessToken", Some("null token handle")));
    }
    Ok(Handle(token))
}

/// 找到并复制登录会话 SID；受限令牌没有它时 WinSta0/桌面对象初始化失败。
pub fn find_logon_sid(token: &Handle) -> Result<OwnedSid, Win32Error> {
    let mut needed: u32 = 0;
    // SAFETY: 第一次只问大小（缓冲区为 NULL、长度为 0）。
    unsafe {
        GetTokenInformation(token.raw(), TokenGroups, ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        return Err(last_error(
            "GetTokenInformation",
            Some("TokenGroups size query"),
        ));
    }
    if (needed as usize) < abi::TOKEN_GROUPS_OFFSET {
        return Err(last_error(
            "GetTokenInformation",
            Some(&format!("implausible TokenGroups size {needed}")),
        ));
    }

    let mut buffer = vec![0u8; needed as usize];
    // SAFETY: 缓冲区长度与第一次查询返回的所需长度一致。
    let ok = unsafe {
        GetTokenInformation(
            token.raw(),
            TokenGroups,
            buffer.as_mut_ptr() as *mut c_void,
            buffer.len() as u32,
            &mut needed,
        )
    };
    check_bool(ok, "GetTokenInformation", Some("TokenGroups"))?;

    let base = buffer.as_ptr();
    // SAFETY: TOKEN_GROUPS 的首字段是 DWORD GroupCount，之后是 SID_AND_ATTRIBUTES 数组。
    let group_count = unsafe { crate::win::ffi::read_u32_at(base, 0) } as usize;
    for index in 0..group_count {
        let entry = abi::TOKEN_GROUPS_OFFSET + index * abi::SID_AND_ATTRIBUTES_SIZE;
        // SAFETY: 缓冲区按 TOKEN_GROUPS 布局填充，偏移在 group_count 之内。
        let sid_ptr = unsafe { *(base.add(entry) as *const *mut c_void) };
        let attributes = unsafe { crate::win::ffi::read_u32_at(base, entry + 8) };
        let is_logon_id = attributes & abi::SE_GROUP_LOGON_ID == abi::SE_GROUP_LOGON_ID;
        if sid_ptr.is_null() || !is_logon_id {
            continue;
        }
        // SAFETY: sid_ptr 指向 TOKEN_GROUPS 缓冲区内的合法 SID。
        let sid_length = unsafe { GetLengthSid(sid_ptr as PSID) };
        if sid_length == 0 {
            return Err(last_error(
                "GetLengthSid",
                Some(&format!("logon SID group {index}")),
            ));
        }
        let copy = alloc_sid_buffer_len(sid_length as usize);
        // SAFETY: 目标缓冲长度来自 GetLengthSid，源 SID 在令牌缓冲区内。
        let copied = unsafe { CopySid(sid_length, copy.as_ptr(), sid_ptr as PSID) };
        check_bool(copied, "CopySid", Some(&format!("logon SID group {index}")))?;
        return Ok(copy);
    }
    Err(Win32Error::new(
        "CreateRestrictedToken",
        0,
        Some(format!(
            "CreateRestrictedToken prerequisite failed: no logon SID found among {group_count} token groups"
        )),
    ))
}

/// 创建 one well-known SID（68 字节缓冲）并断言有效。
pub fn make_well_known_sid(sid_type: i32) -> Result<OwnedSid, Win32Error> {
    let sid = alloc_sid_buffer();
    let mut size = abi::SECURITY_MAX_SID_SIZE;
    // SAFETY: 缓冲区固定 SECURITY_MAX_SID_SIZE 字节，size 同步传入。
    let ok = unsafe { CreateWellKnownSid(sid_type, ptr::null_mut(), sid.as_ptr(), &mut size) };
    check_bool(ok, "CreateWellKnownSid", Some(&format!("type {sid_type}")))?;
    // SAFETY: 缓冲区刚由 CreateWellKnownSid 填充。
    let valid = unsafe { IsValidSid(sid.as_ptr()) };
    check_bool(
        valid,
        "IsValidSid",
        Some(&format!("CreateWellKnownSid type {sid_type}")),
    )?;
    Ok(sid)
}

/// `ConvertStringSidToSidW` 的封装；调用方持有 `LocalSid`（Drop 时 LocalFree）。
pub fn parse_sid(sddl: &str) -> Result<LocalSid, Win32Error> {
    let wide_sddl = wide(sddl);
    let mut sid: PSID = ptr::null_mut();
    // SAFETY: 传入以 NUL 结尾的 UTF-16 串，输出指针指向栈上的 PSID。
    let ok = unsafe {
        windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW(
            wide_sddl.as_ptr(),
            &mut sid,
        )
    };
    if ok == 0 {
        return Err(last_error("ConvertStringSidToSidW", Some(sddl)));
    }
    if sid.is_null() {
        return Err(Win32Error::new(
            "ConvertStringSidToSidW",
            0,
            Some(format!("ConvertStringSidToSidW returned null for {sddl}")),
        ));
    }
    Ok(LocalSid(sid))
}

fn build_restricting_sids(sids: &[PSID]) -> Vec<SID_AND_ATTRIBUTES> {
    sids.iter()
        .map(|sid| SID_AND_ATTRIBUTES {
            Sid: *sid,
            Attributes: 0,
        })
        .collect()
}

/// 创建 WRITE_RESTRICTED 令牌：
/// - read-only: [logon, Everyone]
/// - workspace-write: [logon, Everyone, workspaceSid, tempSid?]
///
/// Everyone / logon 是保活组，缺了 pwsh 会 0xC0000142。
pub fn create_restricted_token(
    current_token: &Handle,
    logon_sid: &OwnedSid,
    write_sids: &[PSID],
    world_sid: &OwnedSid,
    mode: SandboxMode,
) -> Result<Handle, Win32Error> {
    let list: Vec<PSID> = match mode {
        SandboxMode::ReadOnly | SandboxMode::Off => {
            vec![logon_sid.as_ptr(), world_sid.as_ptr()]
        }
        SandboxMode::WorkspaceWrite => {
            if write_sids.is_empty() {
                return Err(Win32Error::new(
                    "CreateRestrictedToken",
                    0,
                    Some(
                        "createRestrictedToken: workspace-write restricting list requires at least one write SID"
                            .to_string(),
                    ),
                ));
            }
            let mut list = vec![logon_sid.as_ptr(), world_sid.as_ptr()];
            list.extend_from_slice(write_sids);
            list
        }
    };

    let restricting = build_restricting_sids(&list);
    let flags: CREATE_RESTRICTED_TOKEN_FLAGS = DISABLE_MAX_PRIVILEGE | WRITE_RESTRICTED;
    let mut new_token: HANDLE = ptr::null_mut();
    // SAFETY: restricting 数组长度与 count 一致，输出指针指向栈上的 HANDLE。
    let created = unsafe {
        CreateRestrictedToken(
            current_token.raw(),
            flags,
            0,
            ptr::null(),
            0,
            ptr::null(),
            restricting.len() as u32,
            restricting.as_ptr(),
            &mut new_token,
        )
    };
    check_bool(
        created,
        "CreateRestrictedToken",
        Some(&format!("restricting SIDs: {}", list.len())),
    )?;
    if new_token.is_null() {
        return Err(last_error(
            "CreateRestrictedToken",
            Some("null token handle"),
        ));
    }
    Ok(Handle(new_token))
}

/// 把受限令牌降到 Low 完整性，才能与 grantWrite 写入的 Low 标签匹配。
pub fn restrict_token_integrity(token: &Handle, low_label_sid: PSID) -> Result<(), Win32Error> {
    // SAFETY: low_label_sid 是有效的 well-known SID。
    let sid_length = unsafe { GetLengthSid(low_label_sid) };
    if sid_length == 0 {
        return Err(last_error("GetLengthSid", Some("Low integrity label SID")));
    }
    let info = TOKEN_MANDATORY_LABEL {
        Label: SID_AND_ATTRIBUTES {
            Sid: low_label_sid,
            Attributes: abi::SE_GROUP_INTEGRITY,
        },
    };
    // SAFETY: TOKEN_MANDATORY_LABEL 的大小与 Node 的 TOKEN_MANDATORY_LABEL_SIZE + sidLength 对应。
    let ok = unsafe {
        SetTokenInformation(
            token.raw(),
            TokenIntegrityLevel,
            &info as *const TOKEN_MANDATORY_LABEL as *const c_void,
            std::mem::size_of::<TOKEN_MANDATORY_LABEL>() as u32,
        )
    };
    check_bool(ok, "SetTokenInformation", Some("TokenIntegrityLevel (Low)"))
}

/// 把一条能力 SID 全权 ACE 并入令牌默认 DACL：
/// 受限进程新建匿名管道/同步对象时取默认 DACL，缺这条会 EPERM。
pub fn set_token_default_dacl_grant(token: &Handle, sid: PSID) -> Result<(), Win32Error> {
    let mut needed: u32 = 0;
    // SAFETY: 第一次只问大小。
    unsafe {
        GetTokenInformation(
            token.raw(),
            TokenDefaultDacl,
            ptr::null_mut(),
            0,
            &mut needed,
        );
    }
    if needed == 0 {
        return Err(last_error(
            "GetTokenInformation",
            Some("TokenDefaultDacl size query"),
        ));
    }
    let mut buffer = vec![0u8; needed as usize];
    // SAFETY: 缓冲区长度来自上一步的 size query。
    let ok = unsafe {
        GetTokenInformation(
            token.raw(),
            TokenDefaultDacl,
            buffer.as_mut_ptr() as *mut c_void,
            buffer.len() as u32,
            &mut needed,
        )
    };
    check_bool(ok, "GetTokenInformation", Some("TokenDefaultDacl"))?;

    // SAFETY: TOKEN_DEFAULT_DACL 的首字段就是 PACL DefaultDacl。
    let current_dacl = unsafe { *(buffer.as_ptr() as *const *mut c_void) };
    if current_dacl.is_null() {
        return Err(Win32Error::new(
            "SetTokenInformation",
            0,
            Some(
                "setTokenDefaultDaclGrant: the token carries no default DACL to extend".to_string(),
            ),
        ));
    }

    let entry = build_explicit_access(
        sid,
        abi::GRANT_ACCESS,
        abi::FILE_ALL_ACCESS,
        abi::SUB_CONTAINERS_AND_OBJECTS_INHERIT,
    );
    let mut new_dacl: *mut windows_sys::Win32::Security::ACL = ptr::null_mut();
    // SAFETY: entries 指向 1 条 EXPLICIT_ACCESS_W，old/new ACL 指针合法。
    let result = unsafe {
        SetEntriesInAclW(
            1,
            &entry as *const EXPLICIT_ACCESS_W,
            current_dacl as *const windows_sys::Win32::Security::ACL,
            &mut new_dacl,
        )
    };
    check_win32(result, "SetEntriesInAclW", Some("default DACL merge"))?;
    if new_dacl.is_null() {
        return Err(last_error(
            "SetEntriesInAclW",
            Some("null merged default DACL"),
        ));
    }
    let new_dacl_guard = LocalMemory(new_dacl as *mut c_void);

    // SAFETY: TokenDefaultDacl 期望的就是一个指向 ACL 的指针（8 字节）。
    let info = new_dacl_guard.as_ptr();
    let applied = unsafe {
        SetTokenInformation(
            token.raw(),
            TokenDefaultDacl,
            &info as *const *mut c_void as *const c_void,
            std::mem::size_of::<*mut c_void>() as u32,
        )
    };
    if applied == 0 {
        return Err(last_error("SetTokenInformation", Some("TokenDefaultDacl")));
    }
    Ok(())
}

/// 初始化失败时把已创建的令牌/进程收干净。
pub fn terminate_process(handle: HANDLE, exit_code: u32) {
    // SAFETY: 句柄来自 CreateProcessAsUserW 的 PROCESS_INFORMATION。
    unsafe {
        TerminateProcess(handle, exit_code);
    }
}

/// `TRUSTEE_W` 的只读视图（保留名字，方便调试）。
pub type TrusteeName = TRUSTEE_W;
