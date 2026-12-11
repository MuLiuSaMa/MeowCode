//! 读状态登记（对齐 `src/agent/read-state.ts` 的 `recordRead`）。
//!
//! 只做**提示**，不做硬拦截：`run_code` 的 `meow.read` 与 `read_file` 同口径登记，
//! 后续 edit 的过期检查才有基准。版本键 = inode:size:mtimeNs —— 只比 mtime 会被
//! 「改完又改回来」骗过。

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

use serde_json::{Map, Value};

type States = HashMap<String, String>;

fn states() -> &'static Mutex<States> {
    static STATES: OnceLock<Mutex<States>> = OnceLock::new();
    STATES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn version_key(file: &Path) -> Option<String> {
    let info = std::fs::metadata(file).ok()?;
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt;
        info.ino()
    };
    #[cfg(not(unix))]
    let inode = 0u64;
    let mtime_nanos = info
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    Some(format!("{inode}:{}:{mtime_nanos}", info.len()))
}

/// `recordRead(file)`：登记「模型看过这一版」。
pub fn record_read(file: &Path) {
    let Some(key) = version_key(file) else {
        return;
    };
    let mut guard = states()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.insert(file.to_string_lossy().to_string(), key);
}

/// `changedSinceRead(file)`：没读过则视为未改动，不打扰模型。
pub fn changed_since_read(file: &Path) -> bool {
    let guard = states()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Some(previous) = guard.get(&file.to_string_lossy().to_string()) else {
        return false;
    };
    match version_key(file) {
        Some(current) => &current != previous,
        None => true,
    }
}

/// 测试用：清空登记表。
pub fn reset_for_tests() {
    states()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
}

/// 便于在契约里断言的快照（不属于 Node 的导出）。
pub fn snapshot() -> Map<String, Value> {
    let guard = states()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .iter()
        .map(|(key, value)| (key.clone(), Value::from(value.clone())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unread_files_are_never_reported_as_changed() {
        reset_for_tests();
        let file = std::env::temp_dir().join("meow-read-state-nonexistent.txt");
        assert!(!changed_since_read(&file));
    }

    #[test]
    fn reading_then_not_touching_reports_unchanged() {
        reset_for_tests();
        let file = std::env::temp_dir().join(format!("meow-read-state-{}.txt", std::process::id()));
        std::fs::write(&file, "x").unwrap();
        record_read(&file);
        assert!(!changed_since_read(&file));
        std::fs::write(&file, "yy").unwrap();
        assert!(changed_since_read(&file));
        let _ = std::fs::remove_file(&file);
    }
}
