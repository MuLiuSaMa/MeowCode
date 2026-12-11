//! `src/agent/sandbox/windows/abi.ts` 的常量。
//!
//! 这里的值直接喂给 Win32 调用（授权掩码、ACE 类型、令牌信息类……），
//! 一个数字错了就是隔离强度变了，所以契约（`abi.constants`）逐个比对。
//!
//! 同时给出 `constants_map()`：`abi.js` 全部导出的排序表，供契约用例直接对。

use serde_json::{Map, Value};

pub const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
pub const TOKEN_ASSIGN_PRIMARY: u32 = 0x0001;
pub const TOKEN_DUPLICATE: u32 = 0x0002;
pub const TOKEN_QUERY: u32 = 0x0008;
pub const TOKEN_ADJUST_DEFAULT: u32 = 0x0080;
pub const SE_GROUP_LOGON_ID: u32 = 0xc000_0000;
pub const STANDARD_RIGHTS_WRITE: u32 = 0x0002_0000;
pub const FILE_GENERIC_WRITE: u32 = 0x0012_0116;
pub const DELETE: u32 = 0x0001_0000;
pub const FILE_DELETE_CHILD: u32 = 0x0040;
/// Write+delete+child-delete；WRITE_DAC/WRITE_OWNER 必须排除，否则受限进程能改回 DACL。
pub const GRANT_MASK: u32 =
    (FILE_GENERIC_WRITE | DELETE | FILE_DELETE_CHILD) & !STANDARD_RIGHTS_WRITE;
pub const FILE_ALL_ACCESS: u32 = 0x1f01ff;
pub const DISABLE_MAX_PRIVILEGE: u32 = 0x1;
pub const LUA_TOKEN: u32 = 0x4;
pub const WRITE_RESTRICTED: u32 = 0x8;
pub const WIN_WORLD_SID: i32 = 1;
pub const TOKEN_GROUPS: i32 = 2;
pub const TOKEN_DEFAULT_DACL: i32 = 6;
pub const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
pub const LABEL_SECURITY_INFORMATION: u32 = 0x0000_0010;
pub const SYSTEM_MANDATORY_LABEL_ACE_TYPE: u32 = 0x11;
pub const SYSTEM_MANDATORY_LABEL_NO_WRITE_UP: u32 = 0x0000_0001;
pub const TOKEN_INTEGRITY_LEVEL: i32 = 25;
pub const SE_GROUP_INTEGRITY: u32 = 0x0000_0020;
/// Low mandatory level SID: S-1-16-4096
pub const WIN_LOW_LABEL_SID: i32 = 66;
pub const TOKEN_MANDATORY_LABEL_SIZE: usize = 16;
pub const ACL_HEADER_SIZE: u32 = 8;
pub const MANDATORY_ACE_OVERHEAD: u32 = 8;
pub const ACL_REVISION: u32 = 2;
pub const LPTR: u32 = 0x0040;
pub const SE_FILE_OBJECT: i32 = 1;
pub const TRUSTEE_IS_UNKNOWN: i32 = 0;
pub const TRUSTEE_IS_SID: i32 = 0;
pub const NO_MULTIPLE_TRUSTEE: i32 = 0;
pub const GRANT_ACCESS: i32 = 1;
pub const DENY_ACCESS: i32 = 3;
pub const REVOKE_ACCESS: i32 = 4;
pub const SUB_CONTAINERS_AND_OBJECTS_INHERIT: u32 = 0x3;
/// DENY 条目只能继承到子目录；继承到文件会让文件掩码含 0x40，根内 GENERIC_ALL 全挂。
pub const CONTAINER_INHERIT_ACE: u32 = 0x2;
pub const MAX_PATH: u32 = 260;
pub const ERROR_SUCCESS: u32 = 0;
pub const ERROR_LOCK_VIOLATION: u32 = 33;
pub const GENERIC_READ: u32 = 0x8000_0000;
pub const GENERIC_WRITE: u32 = 0x4000_0000;
pub const FILE_SHARE_READ: u32 = 0x0000_0001;
pub const FILE_SHARE_WRITE: u32 = 0x0000_0002;
pub const FILE_SHARE_DELETE: u32 = 0x0000_0004;
pub const OPEN_ALWAYS: u32 = 4;
pub const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x2;
pub const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x1;
pub const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
pub const ACCESS_DENIED_ACE_TYPE: u8 = 1;
pub const SID_MAX_SUB_AUTHORITIES: u8 = 15;
pub const INHERITED_ACE: u8 = 0x10;
pub const SECURITY_MAX_SID_SIZE: u32 = 68;
pub const SID_AND_ATTRIBUTES_SIZE: usize = 16;
pub const TOKEN_GROUPS_OFFSET: usize = 8;
pub const EXPLICIT_ACCESS_W_SIZE: usize = 48;
pub const TRUSTEE_W_OFFSET: usize = 16;
pub const TRUSTEE_W_PTSTRNAME_OFFSET: usize = 24;
pub const CREATE_SUSPENDED: u32 = 0x0000_0004;
pub const STARTF_USESTDHANDLES: u32 = 0x0000_0100;
pub const STARTF_USESHOWWINDOW: u32 = 0x0000_0001;
pub const SW_HIDE: u16 = 0;
pub const WAIT_TIMEOUT: u32 = 0x0000_0102;
pub const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
pub const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
pub const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
pub const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
pub const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
pub const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
pub const ERROR_ACCESS_DENIED: u32 = 5;
pub const ERROR_INVALID_PARAMETER: u32 = 87;
pub const ERROR_PRIVILEGE_NOT_HELD: u32 = 1314;
pub const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
pub const INFINITE: u32 = 0xffff_ffff;
pub const FORMAT_MESSAGE_FROM_SYSTEM: u32 = 0x0000_1000;
pub const FORMAT_MESSAGE_IGNORE_INSERTS: u32 = 0x0000_0200;
pub const STARTUPINFOW_SIZE: usize = 104;
pub const PROCESS_INFORMATION_SIZE: usize = 24;
pub const JOBOBJECT_EXTENDED_LIMIT_SIZE: usize = 144;
pub const JOBOBJECT_EXTENDED_LIMIT_FLAGS_OFFSET: usize = 16;

/// `abi.js` 的全部导出（按 `Object.keys().sort()` 排好），与 Node 录制逐个比。
pub fn constants_map() -> Map<String, Value> {
    let entries: [(&str, i64); 82] = [
        ("ACCESS_ALLOWED_ACE_TYPE", 0),
        ("ACCESS_DENIED_ACE_TYPE", 1),
        ("ACL_HEADER_SIZE", 8),
        ("ACL_REVISION", 2),
        ("CONTAINER_INHERIT_ACE", 2),
        ("CREATE_SUSPENDED", 4),
        ("DACL_SECURITY_INFORMATION", 4),
        ("DELETE", 65536),
        ("DENY_ACCESS", 3),
        ("DISABLE_MAX_PRIVILEGE", 1),
        ("ERROR_ACCESS_DENIED", 5),
        ("ERROR_INSUFFICIENT_BUFFER", 122),
        ("ERROR_INVALID_PARAMETER", 87),
        ("ERROR_LOCK_VIOLATION", 33),
        ("ERROR_PRIVILEGE_NOT_HELD", 1314),
        ("ERROR_SUCCESS", 0),
        ("EXPLICIT_ACCESS_W_SIZE", 48),
        ("FILE_ALL_ACCESS", 2032127),
        ("FILE_DELETE_CHILD", 64),
        ("FILE_GENERIC_WRITE", 1179926),
        ("FILE_SHARE_DELETE", 4),
        ("FILE_SHARE_READ", 1),
        ("FILE_SHARE_WRITE", 2),
        ("FORMAT_MESSAGE_FROM_SYSTEM", 4096),
        ("FORMAT_MESSAGE_IGNORE_INSERTS", 512),
        ("GENERIC_READ", 2147483648),
        ("GENERIC_WRITE", 1073741824),
        ("GRANT_ACCESS", 1),
        ("GRANT_MASK", 1114454),
        ("HANDLE_FLAG_INHERIT", 1),
        ("INFINITE", 4294967295),
        ("INHERITED_ACE", 16),
        ("JOBOBJECT_EXTENDED_LIMIT_FLAGS_OFFSET", 16),
        ("JOBOBJECT_EXTENDED_LIMIT_SIZE", 144),
        ("JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE", 8192),
        ("JobObjectExtendedLimitInformation", 9),
        ("LABEL_SECURITY_INFORMATION", 16),
        ("LOCKFILE_EXCLUSIVE_LOCK", 2),
        ("LOCKFILE_FAIL_IMMEDIATELY", 1),
        ("LPTR", 64),
        ("LUA_TOKEN", 4),
        ("MANDATORY_ACE_OVERHEAD", 8),
        ("MAX_PATH", 260),
        ("NO_MULTIPLE_TRUSTEE", 0),
        ("OPEN_ALWAYS", 4),
        ("PROCESS_INFORMATION_SIZE", 24),
        ("PROCESS_QUERY_INFORMATION", 1024),
        ("REVOKE_ACCESS", 4),
        ("SECURITY_MAX_SID_SIZE", 68),
        ("SE_FILE_OBJECT", 1),
        ("SE_GROUP_INTEGRITY", 32),
        ("SE_GROUP_LOGON_ID", 3221225472),
        ("SID_AND_ATTRIBUTES_SIZE", 16),
        ("SID_MAX_SUB_AUTHORITIES", 15),
        ("STANDARD_RIGHTS_WRITE", 131072),
        ("STARTF_USESHOWWINDOW", 1),
        ("STARTF_USESTDHANDLES", 256),
        ("STARTUPINFOW_SIZE", 104),
        ("STD_ERROR_HANDLE", -12),
        ("STD_INPUT_HANDLE", -10),
        ("STD_OUTPUT_HANDLE", -11),
        ("SUB_CONTAINERS_AND_OBJECTS_INHERIT", 3),
        ("SW_HIDE", 0),
        ("SYSTEM_MANDATORY_LABEL_ACE_TYPE", 17),
        ("SYSTEM_MANDATORY_LABEL_NO_WRITE_UP", 1),
        ("TOKEN_ADJUST_DEFAULT", 128),
        ("TOKEN_ASSIGN_PRIMARY", 1),
        ("TOKEN_DUPLICATE", 2),
        ("TOKEN_GROUPS_OFFSET", 8),
        ("TOKEN_MANDATORY_LABEL_SIZE", 16),
        ("TOKEN_QUERY", 8),
        ("TRUSTEE_IS_SID", 0),
        ("TRUSTEE_IS_UNKNOWN", 0),
        ("TRUSTEE_W_OFFSET", 16),
        ("TRUSTEE_W_PTSTRNAME_OFFSET", 24),
        ("TokenDefaultDacl", 6),
        ("TokenGroups", 2),
        ("TokenIntegrityLevel", 25),
        ("WAIT_TIMEOUT", 258),
        ("WRITE_RESTRICTED", 8),
        ("WinLowLabelSid", 66),
        ("WinWorldSid", 1),
    ];
    let mut map = Map::new();
    for (name, value) in entries {
        map.insert(name.to_string(), Value::from(value));
    }
    map
}
