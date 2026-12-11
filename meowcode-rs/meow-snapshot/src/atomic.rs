//! 回滚写文件用的字节级原子写（Node 的 `atomicWrite`）。
//!
//! `meow-fs::write_text_atomic` 只收 `&str`，而 blob 可能是二进制；这里保留同一套
//! 「同目录 tmp → `sync_data` → rename（Windows 退避重试）」语义。

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const RENAME_ATTEMPTS: u32 = 5;
static UNIQUE: AtomicU64 = AtomicU64::new(0);

pub(crate) fn write_bytes_atomic(file_path: &Path, bytes: &[u8]) -> io::Result<()> {
    let directory = file_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(directory)?;
    let tmp = temp_path(file_path);
    let result = (|| {
        let mut handle = fs::File::create(&tmp)?;
        handle.write_all(bytes)?;
        handle.sync_data()?;
        drop(handle);
        rename_with_retry(&tmp, file_path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn temp_path(file_path: &Path) -> PathBuf {
    let mut name = file_path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos() as u64)
        .unwrap_or_default();
    let unique = (nanos ^ UNIQUE.fetch_add(1, Ordering::Relaxed)) & 0xffff_ffff;
    name.push(format!(".rewind-{unique:08x}.tmp"));
    file_path.with_file_name(name)
}

fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    for attempt in 0..=RENAME_ATTEMPTS {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) => {
                if cfg!(windows) && is_retryable(&error) && attempt < RENAME_ATTEMPTS {
                    std::thread::sleep(Duration::from_millis(20 * u64::from(attempt + 1)));
                    continue;
                }
                return Err(error);
            }
        }
    }
    unreachable!("循环在最后一次失败时已返回")
}

fn is_retryable(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    matches!(
        error.raw_os_error(),
        Some(5) | Some(13) | Some(16) | Some(32) | Some(33)
    )
}
