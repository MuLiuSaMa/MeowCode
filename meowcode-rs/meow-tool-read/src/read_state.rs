//! 读状态跟踪（对齐 `src/agent/read-state.ts`）。
//!
//! 只做**提示**，不做硬拦截：本地单会话单写者，硬拒只会把一次编辑变成两次往返。
//! 版本键 = `inode:size:mtimeNs`——只比 mtime 会被「改完又改回来」骗过，
//! 加上 inode（原子替换会换 inode）与纳秒级 mtime，才能识别「同大小、同秒级时间」的替换。
//!
//! 表**只有一张**：只读工具与写工具共用 [`shared()`]（Node 的模块级 `states` Map）。
//! 拆成两张表会让 `read_file` 登记过的版本对 `edit_file` 不可见，stale 提示永远不触发。

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};

/// `FileState`。
#[derive(Debug, Clone, PartialEq)]
pub struct FileState {
    pub key: String,
    pub mtime_ms: f64,
    pub size: f64,
}

/// Node 用 `fs.stat(file, { bigint: true })`；失败一律当作 missing。
fn stat_of(file: &Path) -> Option<FileState> {
    let info = std::fs::metadata(file).ok()?;
    let size = info.len();
    let (ino, mtime_ns) = inode_and_mtime_ns(&info);
    Some(FileState {
        key: format!("{ino}:{size}:{mtime_ns}"),
        // `Number(info.mtimeNs / 1_000_000n)`：BigInt 除法向零截断
        mtime_ms: (mtime_ns / 1_000_000) as f64,
        size: size as f64,
    })
}

#[cfg(windows)]
fn inode_and_mtime_ns(info: &std::fs::Metadata) -> (u64, i128) {
    use std::os::windows::fs::MetadataExt;
    // 与 Node 的唯一偏差：`MetadataExt::file_index()` 仍是 unstable（`windows_by_handle`），
    // 这里用 creation_time 当 inode 的等价信号——原地改写会保留 creation time，
    // 删除重建 / 写临时文件再 rename 覆盖都会换掉它，正好覆盖「原子替换」这一档。
    let ino = info.creation_time();
    let mtime = i128::from(info.last_write_time()) - 116_444_736_000_000_000i128;
    (ino, mtime * 100)
}

#[cfg(unix)]
fn inode_and_mtime_ns(info: &std::fs::Metadata) -> (u64, i128) {
    use std::os::unix::fs::MetadataExt;
    (
        info.ino(),
        i128::from(info.mtime_nsec()) + i128::from(info.mtime()) * 1_000_000_000,
    )
}

/// 读状态表。Node 用模块级 `Map`；这里既保留显式实例（契约回放要隔离），
/// 也提供进程级共享实例 [`shared()`]——真实会话里两个 crate 用的就是那一张。
#[derive(Debug, Default)]
pub struct ReadState {
    states: HashMap<String, FileState>,
}

impl ReadState {
    pub fn new() -> Self {
        Self::default()
    }

    fn key_of(file: &Path) -> String {
        // 只读侧的解析器剥掉了 Windows 的 `\\?\`（见 `paths::strip_verbatim`），写侧
        // （`meow-patch::resolve_tool_path`）保留——表键必须按「同一个文件同一个键」归一，
        // 否则 `read_file` 登记的和 `edit_file` 查的各算一套，stale 永远不触发。
        crate::paths::strip_verbatim(file.to_path_buf())
            .to_string_lossy()
            .into_owned()
    }

    /// 文件当前版本的稳定标识；不存在时返回 `"absent"`。
    pub fn capture_version(&self, file: &Path) -> String {
        stat_of(file).map_or_else(|| "absent".to_owned(), |state| state.key)
    }

    /// `read_file` 成功后登记，作为「模型看过这一版」的基准。
    pub fn record_read(&mut self, file: &Path) {
        if let Some(state) = stat_of(file) {
            self.states.insert(Self::key_of(file), state);
        }
    }

    /// 编辑 / 写入成功后刷新，模型无需再读一次就能继续编辑。
    pub fn record_write(&mut self, file: &Path) {
        match stat_of(file) {
            Some(state) => {
                self.states.insert(Self::key_of(file), state);
            }
            None => {
                self.states.remove(&Self::key_of(file));
            }
        }
    }

    /// 自上次读取后文件是否被外部改动（没读过则视为未改动，不打扰模型）。
    pub fn changed_since_read(&self, file: &Path) -> bool {
        let Some(previous) = self.states.get(&Self::key_of(file)) else {
            return false;
        };
        match stat_of(file) {
            None => true,
            Some(current) => current.key != previous.key,
        }
    }

    pub fn forget(&mut self, file: &Path) {
        self.states.remove(&Self::key_of(file));
    }

    pub fn len(&self) -> usize {
        self.states.len()
    }

    pub fn is_empty(&self) -> bool {
        self.states.is_empty()
    }

    /// 清空整张表（Node 没有这个方法；只给契约回放用——每条用例都要从「没读过任何文件」开始）。
    pub fn clear(&mut self) {
        self.states.clear();
    }
}

/// 进程级共享表：只读工具与写工具用的是**同一张表**。
///
/// 这正是 Node 的模块级 `states` Map 语义：`read_file` 登记进这里，`edit_file` 才判得出
/// 「文件被外部改过」；两边各持一张表时，读登记的那一条写工具永远看不见。
pub fn shared() -> &'static Mutex<ReadState> {
    static SHARED: OnceLock<Mutex<ReadState>> = OnceLock::new();
    SHARED.get_or_init(|| Mutex::new(ReadState::new()))
}

/// 锁中毒照样可用：表里的旧值最多多给一句提示，不会造成硬拦截。
fn lock_shared() -> MutexGuard<'static, ReadState> {
    shared().lock().unwrap_or_else(PoisonError::into_inner)
}

/// 文件当前版本的稳定标识；不存在时返回 `"absent"`。
pub fn capture_version(file: &Path) -> String {
    lock_shared().capture_version(file)
}

/// 不取共享表锁的版本键（调用方已持有 `ReadState` 锁时用它，避免自锁）。
pub fn file_version(file: &Path) -> String {
    stat_of(file).map_or_else(|| "absent".to_owned(), |state| state.key)
}

/// `read_file` 成功后登记，作为「模型看过这一版」的基准。
pub fn record_read(file: &Path) {
    lock_shared().record_read(file);
}

/// 编辑 / 写入成功后刷新，模型无需再读一次就能继续编辑。
pub fn record_write(file: &Path) {
    lock_shared().record_write(file);
}

/// 自上次读取后文件是否被外部改动（没读过则视为未改动，不打扰模型）。
pub fn changed_since_read(file: &Path) -> bool {
    lock_shared().changed_since_read(file)
}

/// 丢弃登记项（Node 的 `forget`）。
pub fn forget(file: &Path) {
    lock_shared().forget(file);
}

/// 清空共享表（Node 没有这个方法；只给契约回放用）。
pub fn reset() {
    lock_shared().clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("meow-read-state-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn a_never_read_file_is_reported_as_unchanged() {
        let dir = temp_dir("unread");
        let file = dir.join("a.txt");
        std::fs::write(&file, "a").unwrap();
        let state = ReadState::new();
        assert!(!state.changed_since_read(&file));
        assert_ne!(state.capture_version(&file), "absent");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_missing_file_captures_as_absent() {
        let dir = temp_dir("absent");
        let state = ReadState::new();
        assert_eq!(state.capture_version(&dir.join("nope.txt")), "absent");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_external_rewrite_is_detected_and_record_write_clears_it() {
        let dir = temp_dir("rewrite");
        let file = dir.join("a.txt");
        std::fs::write(&file, "a").unwrap();
        let mut state = ReadState::new();
        state.record_read(&file);
        assert!(!state.changed_since_read(&file));

        std::fs::write(&file, "bb").unwrap();
        assert!(state.changed_since_read(&file));

        state.record_write(&file);
        assert!(!state.changed_since_read(&file));

        std::fs::remove_file(&file).unwrap();
        assert!(state.changed_since_read(&file));
        // recordWrite 对已消失的文件是「删表项」，之后不再打扰模型
        state.record_write(&file);
        assert!(!state.changed_since_read(&file));
        assert!(state.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_version_key_has_the_inode_size_mtime_shape() {
        let dir = temp_dir("shape");
        let file = dir.join("a.txt");
        std::fs::write(&file, "abc").unwrap();
        let state = ReadState::new();
        let key = state.capture_version(&file);
        let parts: Vec<&str> = key.split(':').collect();
        assert_eq!(parts.len(), 3, "键形状应为 ino:size:mtimeNs：{key}");
        assert_eq!(parts[1], "3");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // ---- 进程级共享表（两个 crate 共用的那一张）----------------------------

    #[test]
    fn the_shared_table_registers_reads_and_sees_external_rewrites() {
        let dir = temp_dir("shared");
        let file = dir.join("a.txt");
        std::fs::write(&file, "one").unwrap();
        // 没读过：不打扰模型
        assert!(!changed_since_read(&file));
        record_read(&file);
        assert!(!changed_since_read(&file));
        assert_ne!(capture_version(&file), "absent");

        std::fs::write(&file, "one-changed").unwrap();
        assert!(changed_since_read(&file));

        record_write(&file);
        assert!(!changed_since_read(&file));

        forget(&file);
        assert!(!changed_since_read(&file));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_removed_file_is_stale_on_the_shared_table_and_write_drops_the_entry() {
        let dir = temp_dir("shared-gone");
        let file = dir.join("a.txt");
        std::fs::write(&file, "one").unwrap();
        record_read(&file);
        std::fs::remove_file(&file).unwrap();
        assert!(changed_since_read(&file));
        assert_eq!(capture_version(&file), "absent");

        std::fs::write(&file, "two").unwrap();
        record_write(&file);
        assert!(!changed_since_read(&file));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn shared_returns_one_process_wide_instance() {
        let dir = temp_dir("shared-identity");
        let file = dir.join("a.txt");
        std::fs::write(&file, "only").unwrap();
        record_read(&file);
        // 换一把锁拿到的是同一个 `ReadState`：这正是写工具能看见读登记的原因。
        assert!(!shared().lock().unwrap().changed_since_read(&file));
        std::fs::write(&file, "only-changed").unwrap();
        assert!(shared().lock().unwrap().changed_since_read(&file));
        forget(&file);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
