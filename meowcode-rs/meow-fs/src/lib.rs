//! 原子写盘与 JSON 读写（对齐 `src/agent/atomic-json.ts`）。
//!
//! Node 的策略：同目录 tmp → 写入 → `datasync` → `rename`；Windows 上杀软 / 索引器会短暂锁住
//! 目标文件，所以 rename 遇到 `EPERM` / `EACCES` / `EBUSY` 要退避重试 5 次；失败时删掉 tmp 再抛。
//! 目录 fsync 刻意不做：Windows 上会失败，也不跨平台。
//!
//! 这里的实现逐条照搬，包括「重命名失败不留临时文件」与「只对 Windows 退避重试」——
//! 写盘是所有落盘路由的地基，口径一旦分叉，日志里就只剩「文件偶尔写坏」这种没法查的现象。

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// rename 最多重试 5 次（Node 的 `attempt < 5`）。
const RENAME_ATTEMPTS: u32 = 5;

/// 进程内唯一后缀：tmp 名要唯一，避免两个线程同时写同一个文件时互相覆盖。
static UNIQUE: AtomicU64 = AtomicU64::new(0);

/// 同目录 tmp + `sync_data` + rename，rename 被锁时退避重试。
pub fn write_text_atomic(file_path: &Path, text: &str) -> io::Result<()> {
    write_bytes_atomic(file_path, text.as_bytes())
}

/// 字节版：按原编码（GBK/GB18030）写回时用。
pub fn write_bytes_atomic(file_path: &Path, data: &[u8]) -> io::Result<()> {
    let directory = file_path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(directory)?;
    let tmp_path = temp_path(file_path);
    {
        let mut handle = fs::File::create(&tmp_path)?;
        handle.write_all(data)?;
        handle.sync_data()?;
    }
    for attempt in 0..=RENAME_ATTEMPTS {
        match fs::rename(&tmp_path, file_path) {
            Ok(()) => return Ok(()),
            Err(error) => {
                if cfg!(windows) && is_retryable_rename(&error) && attempt < RENAME_ATTEMPTS {
                    std::thread::sleep(Duration::from_millis(20 * (attempt + 1) as u64));
                    continue;
                }
                let _ = fs::remove_file(&tmp_path);
                return Err(error);
            }
        }
    }
    unreachable!("循环在最后一次失败时已返回")
}

/// `<file>.<pid>.<8 位随机>.tmp`（Node 用 `randomUUID().slice(0, 8)`）。
fn temp_path(file_path: &Path) -> PathBuf {
    let mut name = file_path
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_default();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos() as u64)
        .unwrap_or(0);
    let unique = (nanos ^ UNIQUE.fetch_add(1, Ordering::Relaxed)) & 0xffff_ffff;
    name.push(format!(".{}.{unique:08x}.tmp", std::process::id()));
    file_path.with_file_name(name)
}

/// Node 只在 win32 上对 `EPERM` / `EACCES` / `EBUSY` 退避重试。std 把前两个映射成
/// `PermissionDenied`；`EBUSY` 与 Windows 的共享/锁冲突没有稳定 kind，只能按原始错误码兜一层
/// （5 = ACCESS_DENIED、13 = EACCES、16 = EBUSY、32 = SHARING_VIOLATION、33 = LOCK_VIOLATION）。
fn is_retryable_rename(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    matches!(
        error.raw_os_error(),
        Some(5) | Some(13) | Some(16) | Some(32) | Some(33)
    )
}

/// 原子写 JSON；`pretty` 对应 Node 的 `JSON.stringify(value, null, 2)`。
pub fn write_json_atomic(file_path: &Path, value: &Value, pretty: bool) -> io::Result<()> {
    let text = if pretty {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    }
    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    write_text_atomic(file_path, &text)
}

/// 写任意可序列化值（供调用方少构造一层 `Value`）。
pub fn write_serializable_atomic<T: Serialize>(
    file_path: &Path,
    value: &T,
    pretty: bool,
) -> io::Result<()> {
    let text = if pretty {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    }
    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    write_text_atomic(file_path, &text)
}

/// 读 + 解析：文件不存在回 `None`，内容畸形照 Node 一样抛错。
pub fn read_json_file<T: DeserializeOwned>(file_path: &Path) -> io::Result<Option<T>> {
    let text = match fs::read_to_string(file_path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    serde_json::from_str(&text)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meow-fs-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn writes_text_and_creates_missing_directories() {
        let dir = temp_dir("create");
        let file = dir.join("nested").join("deeper").join("note.md");
        write_text_atomic(&file, "hello").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "hello");
        // 不留临时文件
        let leftovers: Vec<_> = fs::read_dir(file.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn overwrites_existing_file_in_place() {
        let dir = temp_dir("overwrite");
        let file = dir.join("settings.json");
        fs::write(&file, "old").unwrap();
        write_json_atomic(&file, &serde_json::json!({ "a": 1 }), false).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), r#"{"a":1}"#);
        write_json_atomic(&file, &serde_json::json!({ "a": [1, 2] }), true).unwrap();
        assert_eq!(
            fs::read_to_string(&file).unwrap(),
            "{\n  \"a\": [\n    1,\n    2\n  ]\n}"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn read_json_file_distinguishes_missing_from_malformed() {
        let dir = temp_dir("read");
        let missing = dir.join("nope.json");
        assert!(read_json_file::<Value>(&missing).unwrap().is_none());

        let good = dir.join("good.json");
        fs::write(&good, r#"{"a":1}"#).unwrap();
        assert_eq!(
            read_json_file::<Value>(&good).unwrap(),
            Some(serde_json::json!({ "a": 1 }))
        );

        let bad = dir.join("bad.json");
        fs::write(&bad, "{").unwrap();
        let error = read_json_file::<Value>(&bad).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rename_failure_leaves_no_temp_file() {
        let dir = temp_dir("rename");
        // 目标是一个非空目录：rename 必然失败，且不能把 tmp 留在盘上
        let target = dir.join("occupied");
        fs::create_dir_all(target.join("child")).unwrap();
        fs::write(target.join("child").join("file.txt"), "x").unwrap();
        assert!(write_text_atomic(&target, "payload").is_err());
        let leftovers: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "失败后仍留着临时文件：{leftovers:?}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn temp_names_are_unique_per_call() {
        let file = Path::new("settings.json");
        let first = temp_path(file);
        let second = temp_path(file);
        assert_ne!(first, second);
        assert!(first.to_string_lossy().starts_with("settings.json."));
        assert!(first.to_string_lossy().ends_with(".tmp"));
    }
}
