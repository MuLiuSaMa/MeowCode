//! Node 风格的 io 错误文案。
//!
//! `executeTool` 的最外层 `catch` 把异常原样回给模型，所以**异常文案就是契约**：
//! `ENOENT: no such file or directory, lstat 'C:\ws\a.txt'`。Rust 的
//! `io::Error::to_string()` 是 `The system cannot find the file specified. (os error 2)`，
//! 两者对不上，模型看到的"为什么失败"就完全变了。
//!
//! 这里按 Node / libuv 的映射表把原始系统错误码翻译回 `CODE: 描述, syscall 'path'`
//! （`rename` / `copyfile` 额外带 `-> 'dest'`）。Windows 的原始码是 Win32 错误码，
//! POSIX 上是 errno——两张表分开给，避免把 `ERROR_ACCESS_DENIED(5)` 误当成 `EIO`。

use std::io;
use std::path::Path;

/// `\\?\C:\ws\a.txt` → `C:\ws\a.txt`。
///
/// `std::fs::canonicalize` 在 Windows 上返回扩展长度路径（verbatim），而 Node 的
/// `fs.realpath` 返回普通路径。写进错误文案之前必须剥掉，否则整条消息都对不上。
pub fn display_path(path: &Path) -> String {
    let text = path.to_string_lossy().into_owned();
    strip_verbatim(&text)
}

/// 剥掉 `\\?\` 与 `\\?\UNC\` 前缀。
pub fn strip_verbatim(text: &str) -> String {
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return rest.to_owned();
    }
    text.to_owned()
}

/// (code, 描述)：按原始系统错误码优先，kind 兜底。
fn code_and_description(error: &io::Error) -> (&'static str, &'static str) {
    if let Some(raw) = error.raw_os_error() {
        if let Some(found) = from_raw(raw) {
            return found;
        }
    }
    from_kind(error.kind())
}

#[cfg(windows)]
fn from_raw(raw: i32) -> Option<(&'static str, &'static str)> {
    // Win32 错误码 → libuv 的 uv_errno → Node 的 `error.code` / `error.message`。
    // 实测（Windows 11 + Node 24）：只读文件 `open` / 目录 `unlink` / 覆盖只读文件 `rename`
    // 都是 EPERM 而不是 EACCES——libuv 在 `fs__open` 里对写打开做了特殊映射。
    Some(match raw {
        2 | 3 => ("ENOENT", "no such file or directory"),
        5 | 19 => ("EPERM", "operation not permitted"),
        32 | 33 => ("EBUSY", "resource busy or locked"),
        80 | 183 => ("EEXIST", "file already exists"),
        87 => ("EINVAL", "invalid argument"),
        145 => ("ENOTEMPTY", "directory not empty"),
        206 => ("ENAMETOOLONG", "name too long"),
        267 => ("ENOTDIR", "not a directory"),
        _ => return None,
    })
}

#[cfg(not(windows))]
fn from_raw(raw: i32) -> Option<(&'static str, &'static str)> {
    Some(match raw {
        1 => ("EPERM", "operation not permitted"),
        2 => ("ENOENT", "no such file or directory"),
        13 => ("EACCES", "permission denied"),
        16 => ("EBUSY", "resource busy or locked"),
        17 => ("EEXIST", "file already exists"),
        20 => ("ENOTDIR", "not a directory"),
        21 => ("EISDIR", "illegal operation on a directory"),
        22 => ("EINVAL", "invalid argument"),
        36 => ("ENAMETOOLONG", "name too long"),
        39 => ("ENOTEMPTY", "directory not empty"),
        _ => return None,
    })
}

fn from_kind(kind: io::ErrorKind) -> (&'static str, &'static str) {
    match kind {
        io::ErrorKind::NotFound => ("ENOENT", "no such file or directory"),
        io::ErrorKind::PermissionDenied => ("EPERM", "operation not permitted"),
        io::ErrorKind::AlreadyExists => ("EEXIST", "file already exists"),
        io::ErrorKind::NotADirectory => ("ENOTDIR", "not a directory"),
        io::ErrorKind::IsADirectory => ("EISDIR", "illegal operation on a directory"),
        io::ErrorKind::InvalidInput => ("EINVAL", "invalid argument"),
        _ => ("UNKNOWN", "unknown error"),
    }
}

/// `CODE: 描述, syscall 'path'`。
pub fn message(error: &io::Error, syscall: &str, path: &Path) -> String {
    let (code, description) = code_and_description(error);
    format!("{code}: {description}, {syscall} '{}'", display_path(path))
}

/// `CODE: 描述, syscall 'path' -> 'dest'`（`rename` / `copyfile`）。
pub fn message_pair(error: &io::Error, syscall: &str, path: &Path, dest: &Path) -> String {
    let (code, description) = code_and_description(error);
    format!(
        "{code}: {description}, {syscall} '{}' -> '{}'",
        display_path(path),
        display_path(dest)
    )
}

/// 不带系统错误、只有 code / 描述 / syscall / path 的构造（`mkdir` 自己判定的分支）。
pub fn synthetic(code: &str, description: &str, syscall: &str, path: &Path) -> String {
    format!("{code}: {description}, {syscall} '{}'", display_path(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verbatim_prefixes_are_stripped_for_messages() {
        assert_eq!(strip_verbatim(r"\\?\C:\ws\a.txt"), r"C:\ws\a.txt");
        assert_eq!(
            strip_verbatim(r"\\?\UNC\server\share\a"),
            r"\\server\share\a"
        );
        assert_eq!(strip_verbatim(r"C:\ws\a.txt"), r"C:\ws\a.txt");
    }

    #[test]
    fn missing_files_read_as_enoent() {
        let error = io::Error::from(io::ErrorKind::NotFound);
        assert_eq!(
            message(&error, "lstat", Path::new(r"C:\ws\a.txt")),
            r"ENOENT: no such file or directory, lstat 'C:\ws\a.txt'"
        );
    }

    #[test]
    fn rename_errors_carry_both_ends() {
        let error = io::Error::from(io::ErrorKind::PermissionDenied);
        assert_eq!(
            message_pair(&error, "rename", Path::new("a.tmp"), Path::new("b.txt")),
            "EPERM: operation not permitted, rename 'a.tmp' -> 'b.txt'"
        );
    }
}
