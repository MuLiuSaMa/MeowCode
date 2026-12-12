//! 两种原子写盘口径（对齐 `src/agent/tools.ts` 的 `writeFileAtomic` 与
//! `src/agent/atomic-json.ts` 的 `writeTextAtomic`）。
//!
//! 写类工具**同时**用到两套，语义并不相同，不能互相顶替：
//!
//! - `writeFileAtomic`（write_file / edit_file / multi_edit）：tmp → rename；rename 被占用时
//!   **退回直接写**（"宁可非原子，也不能让编辑丢掉"）。因此最终抛出去的一定是那次兜底
//!   `fs.writeFile(file, data)` 的错误，文案里带的是**目标文件**而不是 tmp。
//! - `writeTextAtomic`（apply_patch）：tmp → datasync → rename；rename 失败按 `EPERM` /
//!   `EACCES` / `EBUSY` 退避重试 5 次，仍失败就删 tmp 并**原样抛出**——文案里带的是
//!   `rename '<tmp>' -> '<file>'`。
//!
//! 两者都自己实现而不是复用 `meow_fs::write_text_atomic`：后者的失败文案是 Rust 的
//! `io::Error` Display，而这里的文案要原样回给模型。

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::io_error;
use crate::mkdir::mkdir_recursive;

/// rename 最多重试 5 次（Node 的 `attempt < 5`）。
const RENAME_ATTEMPTS: u32 = 5;

/// 进程内唯一后缀：tmp 名要唯一，避免两个线程同时写同一个文件时互相覆盖。
static UNIQUE: AtomicU64 = AtomicU64::new(0);

fn unique_u64() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ UNIQUE.fetch_add(1, Ordering::Relaxed)
}

/// 一个形状像 UUID v4 的串（Node 用 `randomUUID()`）。只用来给 tmp 起名，值不进契约。
fn uuid_like() -> String {
    let a = unique_u64();
    let b = unique_u64();
    format!(
        "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
        (a >> 32) as u32,
        (a >> 16) as u16,
        (a & 0xfff) as u16,
        0x8000u16 | ((b >> 48) as u16 & 0x3fff),
        b & 0xffff_ffff_ffff
    )
}

fn with_suffix(file: &Path, suffix: &str) -> PathBuf {
    let mut name = file
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    name.push(suffix);
    file.with_file_name(name)
}

/// `writeFileAtomic`（`src/agent/tools.ts`）。
///
/// 失败时返回的是兜底 `fs.writeFile(file, data, "utf8")` 的 Node 风格文案。
pub fn write_file_atomic(file: &Path, data: &str) -> Result<(), String> {
    write_file_bytes_atomic(file, data.as_bytes())
}

/// 字节版：GBK/GB18030 文件按原编码写回时用（UTF-8 路径行为不变）。
pub fn write_file_bytes_atomic(file: &Path, data: &[u8]) -> Result<(), String> {
    let temp = with_suffix(file, &format!(".meowcode-{}.tmp", uuid_like()));
    let attempt = (|| -> io::Result<()> {
        fs::write(&temp, data)?;
        fs::rename(&temp, file)
    })();
    if attempt.is_err() {
        let _ = fs::remove_file(&temp);
        // rename 失败（目标被别的进程占用 / 只读）时退回直接写：宁可非原子，也不能让编辑丢掉
        return fs::write(file, data).map_err(|error| io_error::message(&error, "open", file));
    }
    Ok(())
}

/// `writeTextAtomic`（`src/agent/atomic-json.ts`）。
///
/// 失败时按阶段给出 Node 风格文案：`mkdir '<dir>'` / `open '<tmp>'` / `rename '<tmp>' -> '<file>'`。
pub fn write_text_atomic(file: &Path, text: &str) -> Result<(), String> {
    write_text_bytes_atomic(file, text.as_bytes())
}

/// 字节版 `writeTextAtomic`。
pub fn write_text_bytes_atomic(file: &Path, data: &[u8]) -> Result<(), String> {
    let directory = file.parent().unwrap_or_else(|| Path::new("."));
    mkdir_recursive(directory)?;

    let temp = with_suffix(
        file,
        &format!(".{}.{:08x}.tmp", std::process::id(), unique_u64() as u32),
    );
    {
        let mut handle =
            fs::File::create(&temp).map_err(|error| io_error::message(&error, "open", &temp))?;
        handle
            .write_all(data)
            .map_err(|error| io_error::message(&error, "write", &temp))?;
        handle
            .sync_data()
            .map_err(|error| io_error::message(&error, "datasync", &temp))?;
    }

    for attempt in 0..=RENAME_ATTEMPTS {
        match fs::rename(&temp, file) {
            Ok(()) => return Ok(()),
            Err(error) => {
                if cfg!(windows) && is_retryable_rename(&error) && attempt < RENAME_ATTEMPTS {
                    std::thread::sleep(Duration::from_millis(20 * (attempt + 1) as u64));
                    continue;
                }
                let _ = fs::remove_file(&temp);
                return Err(io_error::message_pair(&error, "rename", &temp, file));
            }
        }
    }
    unreachable!("循环在最后一次失败时已返回")
}

/// Node 只在 win32 上对 `EPERM` / `EACCES` / `EBUSY` 退避重试。
fn is_retryable_rename(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    matches!(
        error.raw_os_error(),
        Some(5) | Some(13) | Some(16) | Some(32) | Some(33)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 清理前把只读位放回去：Windows 上 `remove_dir_all` 会被只读文件挡住。
    fn make_writable(path: &Path) {
        let mut permissions = fs::metadata(path).unwrap().permissions();
        // clippy 的 `permissions_set_readonly_false` 是给 Unix 用的告警；这里被 cfg 锁在
        // Windows 上，语义上就是「清掉只读属性」，不是「放开成全局可写」。
        #[cfg(windows)]
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            permissions.set_mode(0o644);
        }
        fs::set_permissions(path, permissions).unwrap();
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("meow-write-atomic-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn atomic_write_creates_and_overwrites_without_leaving_temp_files() {
        let dir = temp_dir("basic");
        let file = dir.join("a.txt");
        write_file_atomic(&file, "one").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "one");
        write_file_atomic(&file, "two").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "two");
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_read_only_target_falls_back_to_a_direct_write_error() {
        let dir = temp_dir("readonly");
        let file = dir.join("ro.txt");
        fs::write(&file, "one").unwrap();
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&file, permissions).unwrap();

        let error = write_file_atomic(&file, "two").unwrap_err();
        assert!(error.contains("open '"), "{error}");
        assert!(error.ends_with("ro.txt'"), "{error}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "one");

        make_writable(&file);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_text_atomic_creates_missing_directories() {
        let dir = temp_dir("mkdir");
        let file = dir.join("deep").join("deeper").join("a.txt");
        write_text_atomic(&file, "hi").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "hi");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn uuid_like_has_the_uuid_shape() {
        let value = uuid_like();
        assert_eq!(value.len(), 36, "{value}");
        assert_eq!(value.as_bytes()[14], b'4', "{value}");
    }
}
