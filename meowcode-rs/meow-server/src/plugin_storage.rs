//! `createPluginStorage`（`src/plugins/storage.ts:15-52`）的 Rust 等价物。
//!
//! 落盘契约（Node 与 Rust 必须在同一份 homeDir 下交叉读写）：
//!
//! - 路径：`<homeDir>/.meowcode/plugin-data/<sanitize(id)>.json`；
//! - 文件名净化：`id.replace(/[^a-zA-Z0-9._-]/g, "_")`，空串落成 `_`（按 UTF-16 码元，
//!   `src/plugins/storage.ts:6-9`）；
//! - 内容：`JSON.stringify(data, null, 2)` —— 两空格缩进、**没有结尾换行**
//!   （`storage.ts:39`），整文件覆盖；
//! - 原子替换：先写 `<file>.<pid>.tmp` 再 rename（`storage.ts:38-40`）；
//! - `delete` 对不存在的键**不写盘**（`storage.ts:44`），因此也不会建目录；
//! - 读失败（缺失 / 坏 JSON / 权限）一律当 `{}`（`storage.ts:21-25`）。
//!
//! # 与 Node 的两处已知偏差
//!
//! 1. **非对象 JSON**：Node 的 `JSON.parse` 可能得到数组 / 标量 / `null`，后续
//!    `data[key]` 在 `null` 上会抛 TypeError、在数组上按下标取。这里只接受对象，
//!    其余与坏文件同路当 `{}`——插件数据只由本模块写入，正常路径不会出现。
//! 2. **并发写**：Node 的 `set` 是「读-改-写」且没有锁，两个并发请求会丢更新。这里给
//!    每个文件一把进程内锁，并在锁内重读磁盘，保证同一进程的并发 set 都留下；跨进程
//!    （Node 与 Rust 同时写）仍按 last-writer-wins，与 Node 自身语义一致。
//!
//! # 缓存
//!
//! Node 的缓存是**每个 `createPluginStorage` 实例**一份（`storage.ts:17`）。路由每次
//! 请求新建实例（`src/server/server.ts:3792`），所以请求之间不共享缓存；插件 API 的实例
//! 则长期持有。这里保持同样的「实例内缓存」：`get` 走缓存，`set` / `delete` 在锁内重读。

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use meow_store::harness_document::node_json;
use serde_json::{Map, Value};

/// 插件 id → 数据文件名（↔ `sanitizeId`，`src/plugins/storage.ts:6`）。
pub fn sanitize_plugin_id(plugin_id: &str) -> String {
    let mut out = String::with_capacity(plugin_id.len());
    for unit in plugin_id.encode_utf16() {
        let allowed = matches!(unit, 0x2D | 0x2E | 0x30..=0x39 | 0x41..=0x5A | 0x5F | 0x61..=0x7A);
        if allowed {
            out.push(char::from_u32(u32::from(unit)).unwrap_or('_'));
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        out.push('_');
    }
    out
}

/// `<homeDir>/.meowcode/plugin-data/<sanitize(id)>.json`（`storage.ts:16`）。
pub fn plugin_storage_path(home_dir: &Path, plugin_id: &str) -> PathBuf {
    home_dir
        .join(".meowcode")
        .join("plugin-data")
        .join(format!("{}.json", sanitize_plugin_id(plugin_id)))
}

/// 一个插件的命名空间 KV（↔ [`createPluginStorage`](src/plugins/storage.ts) 的返回值）。
#[derive(Debug, Clone)]
pub struct PluginStorage {
    file: PathBuf,
    cache: Option<Map<String, Value>>,
}

impl PluginStorage {
    pub fn open(home_dir: &Path, plugin_id: &str) -> Self {
        Self {
            file: plugin_storage_path(home_dir, plugin_id),
            cache: None,
        }
    }

    pub fn path(&self) -> &Path {
        &self.file
    }

    /// `GET ?key=`：缺失返回 `None`（HTTP 层落成省略 `value` 键，不是 `null`）。
    pub fn get(&mut self, key: &str) -> Option<Value> {
        self.load().get(key).cloned()
    }

    /// `POST {key,value}`：插入后整文件写盘。
    pub fn set(&mut self, key: &str, value: Value) -> io::Result<()> {
        self.update(|data| {
            data.insert(key.to_owned(), value);
            true
        })
    }

    /// `POST {key}`：Node 是 `data[key] = undefined` —— 键仍在对象里，但 `JSON.stringify`
    /// 会丢掉它；写盘仍然发生（目录照建、文件写成 `{}`），所以这里总是 flush。
    pub fn set_undefined(&mut self, key: &str) -> io::Result<()> {
        self.update(|data| {
            data.remove(key);
            true
        })
    }

    /// `DELETE ?key=`：键不存在时**不写盘**（`storage.ts:44`）。
    pub fn delete(&mut self, key: &str) -> io::Result<()> {
        self.update(|data| data.remove(key).is_some())
    }

    /// 当前快照的 `JSON.stringify(data, null, 2)`（测试 / 调试用）。
    pub fn encoded(&mut self) -> String {
        node_json(&Value::Object(ordered(self.load())), Some(2))
    }

    fn load(&mut self) -> &mut Map<String, Value> {
        if self.cache.is_none() {
            self.cache = Some(read_object(&self.file));
        }
        self.cache.as_mut().expect("缓存已在上面填入")
    }

    /// 锁内重读 → 改 → 写。重读是为了让同一进程里多个实例的并发 set 不丢更新。
    fn update(&mut self, change: impl FnOnce(&mut Map<String, Value>) -> bool) -> io::Result<()> {
        let lock = file_lock(&self.file);
        let _guard = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        self.cache = None;
        if !change(self.load()) {
            return Ok(());
        }
        self.flush()
    }

    fn flush(&mut self) -> io::Result<()> {
        let Some(data) = self.cache.as_ref() else {
            return Ok(());
        };
        if let Some(parent) = self.file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = node_json(&Value::Object(ordered(data)), Some(2));
        let tmp = tmp_path(&self.file);
        std::fs::write(&tmp, text)?;
        std::fs::rename(&tmp, &self.file)
    }
}

/// `<file>.<pid>.tmp`（`storage.ts:38`）。
fn tmp_path(file: &Path) -> PathBuf {
    file.with_file_name(format!(
        "{}.{}.tmp",
        file.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "plugin-data.json".to_owned()),
        std::process::id()
    ))
}

/// 读失败一律 `{}`（`storage.ts:21-25`）；只有 JSON 对象可用（见模块文档偏差 1）。
fn read_object(file: &Path) -> Map<String, Value> {
    std::fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

/// 每个数据文件一把锁（进程内）。键用绝对路径的字符串形态，避免 `PathBuf` 的相等语义差异。
fn file_lock(file: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let key = file.to_string_lossy().into_owned();
    locks
        .entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// `JSON.stringify` 的键序：整数下标键升序在前，其余保持插入顺序（JS 对象的枚举顺序）。
fn ordered(data: &Map<String, Value>) -> Map<String, Value> {
    let mut indices: Vec<(u32, &String, &Value)> = Vec::new();
    let mut rest: Vec<(&String, &Value)> = Vec::new();
    for (key, value) in data {
        match array_index(key) {
            Some(index) => indices.push((index, key, value)),
            None => rest.push((key, value)),
        }
    }
    indices.sort_by_key(|(index, _, _)| *index);
    let mut out = Map::new();
    for (_, key, value) in indices {
        out.insert(key.clone(), value.clone());
    }
    for (key, value) in rest {
        out.insert(key.clone(), value.clone());
    }
    out
}

/// `CanonicalNumericIndexString` 的子集：`"0"` / `"12"`（无前导零、小于 2^32-1）。
fn array_index(key: &str) -> Option<u32> {
    if key.is_empty() || (key.len() > 1 && key.starts_with('0')) {
        return None;
    }
    if !key.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    key.parse::<u32>().ok().filter(|value| *value < u32::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_home() -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let unique = format!(
            "meow-plugin-storage-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        );
        let home = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    fn file_text(storage: &PluginStorage) -> String {
        std::fs::read_to_string(storage.path()).unwrap()
    }

    #[test]
    fn ids_are_sanitized_like_the_node_regex() {
        assert_eq!(sanitize_plugin_id("demo.plugin-1_a"), "demo.plugin-1_a");
        assert_eq!(sanitize_plugin_id("a/b c"), "a_b_c");
        assert_eq!(sanitize_plugin_id(""), "_");
        // 非 BMP 字符在 UTF-16 里是两个码元，各换一个下划线
        assert_eq!(sanitize_plugin_id("插件"), "__");
        assert_eq!(sanitize_plugin_id("\u{1F600}"), "__");
    }

    #[test]
    fn path_is_under_home_meowcode_plugin_data() {
        let home = Path::new("/tmp/home");
        assert_eq!(
            plugin_storage_path(home, "a/b"),
            Path::new("/tmp/home/.meowcode/plugin-data/a_b.json")
        );
        assert_eq!(
            plugin_storage_path(home, ""),
            Path::new("/tmp/home/.meowcode/plugin-data/_.json")
        );
    }

    #[test]
    fn writes_two_space_json_without_trailing_newline() {
        let home = temp_home();
        let mut storage = PluginStorage::open(&home, "demo");
        storage.set("b", Value::from(2)).unwrap();
        storage.set("a", Value::String("x".to_owned())).unwrap();
        assert_eq!(file_text(&storage), "{\n  \"b\": 2,\n  \"a\": \"x\"\n}");
        assert_eq!(storage.get("a"), Some(Value::String("x".to_owned())));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn integer_like_keys_are_written_ascending_first() {
        let home = temp_home();
        let mut storage = PluginStorage::open(&home, "demo");
        storage.set("10", Value::from(1)).unwrap();
        storage.set("2", Value::from(2)).unwrap();
        storage.set("b", Value::from(3)).unwrap();
        assert_eq!(
            file_text(&storage),
            "{\n  \"2\": 2,\n  \"10\": 1,\n  \"b\": 3\n}"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn delete_missing_key_does_not_create_the_file() {
        let home = temp_home();
        let mut storage = PluginStorage::open(&home, "demo");
        storage.delete("nope").unwrap();
        assert!(!storage.path().exists());
        storage.set("k", Value::Bool(true)).unwrap();
        storage.delete("nope").unwrap();
        assert_eq!(file_text(&storage), "{\n  \"k\": true\n}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn corrupt_file_is_treated_as_empty() {
        let home = temp_home();
        let mut storage = PluginStorage::open(&home, "demo");
        std::fs::create_dir_all(storage.path().parent().unwrap()).unwrap();
        std::fs::write(storage.path(), b"{not json").unwrap();
        assert_eq!(storage.get("k"), None);
        storage.set("k", Value::from(1)).unwrap();
        assert_eq!(file_text(&storage), "{\n  \"k\": 1\n}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn absent_value_removes_the_key_like_json_stringify() {
        let home = temp_home();
        let mut storage = PluginStorage::open(&home, "demo");
        storage.set("k", Value::from(1)).unwrap();
        storage.set_undefined("k").unwrap();
        assert_eq!(file_text(&storage), "{}");
        assert!(storage.path().exists());
        assert_eq!(storage.get("k"), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn empty_and_large_values_round_trip() {
        let home = temp_home();
        let mut storage = PluginStorage::open(&home, "demo");
        storage.set("empty", Value::String(String::new())).unwrap();
        let large = "x".repeat(1024 * 1024);
        storage.set("large", Value::String(large.clone())).unwrap();
        let mut reopened = PluginStorage::open(&home, "demo");
        assert_eq!(reopened.get("empty"), Some(Value::String(String::new())));
        assert_eq!(reopened.get("large"), Some(Value::String(large)));
        // 1 MiB 的值也是合法 JSON：写出来的文件能被再次解析
        let parsed: Value = serde_json::from_str(&file_text(&reopened)).unwrap();
        assert!(parsed.get("large").is_some());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn null_values_and_atomic_tmp_cleanup() {
        let home = temp_home();
        let mut storage = PluginStorage::open(&home, "demo");
        storage.set("nil", Value::Null).unwrap();
        assert_eq!(
            file_text(&storage),
            "{
  \"nil\": null
}"
        );
        assert_eq!(storage.get("nil"), Some(Value::Null));
        // rename 之后同目录不能残留 `<file>.<pid>.tmp`
        let names: Vec<String> = std::fs::read_dir(storage.path().parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["demo.json".to_owned()]);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn concurrent_writers_keep_every_key() {
        let home = temp_home();
        let mut handles = Vec::new();
        for index in 0..8 {
            let home = home.clone();
            handles.push(std::thread::spawn(move || {
                let mut storage = PluginStorage::open(&home, "demo");
                storage
                    .set(&format!("k{index}"), Value::from(index as u64))
                    .unwrap();
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let mut storage = PluginStorage::open(&home, "demo");
        for index in 0..8 {
            assert_eq!(
                storage.get(&format!("k{index}")),
                Some(Value::from(index as u64))
            );
        }
        let _ = std::fs::remove_dir_all(&home);
    }
}
