//! 最后活动会话指针 `state.json` 的读 / 原子写（↔ `src/server/server.ts`）。
//!
//! 对齐四个闭包：
//! - `readSessionState()`（约 1108 行）：只保留 `lastSessionFile` / `sideLastSessionFile`
//!   两个字符串字段，`version` 永远是 1，其余字段与 `updatedAt` 读时丢弃；文件缺失、JSON
//!   坏掉、顶层不是对象都回落到 `{ version: 1 }`。
//! - `updateSessionState(patch)`（约 1126 行）：读改写 + 进程内串行化，每次重写 `version`
//!   与 `updatedAt`，用 `writeJsonAtomic` 落盘（同目录 tmp → datasync → rename）。
//! - `rememberActiveSession()` / `rememberSideSession()`（约 1143 行）：路由常用的薄包装。
//!
//! # 键序
//!
//! JS 对象的键序是插入序：`{ ...current, ...patch, version: 1, updatedAt }` 里已有键留在
//! 原位，补丁新增的键追加在 `updatedAt` 之前，`version` / `updatedAt` 覆盖但不挪位置。
//! 所以「先写 side、后写 last」的文件是 `version, sideLastSessionFile, updatedAt,
//! lastSessionFile`，而不是固定的四个键顺序。本模块用有序条目复刻这个行为，包括
//! `sideLastSessionFile: undefined` 仍占一个键位（之后重新赋值时不会排到末尾）。
//!
//! # 偏差
//!
//! - Node 的写失败会被 `stateWriteChain.catch(() => undefined)` 吞掉（内存态已经前进），
//!   这里把 [`std::io::Error`] 交给调用方；内存态同样先前进，后续写不以失败为界。
//! - Node 用 `fs.readFile(..., "utf8")` 解码，非法 UTF-8 变成 U+FFFD 后仍能解析；这里同样
//!   走 `from_utf8_lossy`。但 `JSON.parse` 接受孤立代理项，serde_json 拒绝：state.json 里
//!   真出现 `\ud800` 这种路径时会被当作损坏文件（其余损坏回落与 Node 一致）。

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value};

/// `sessionStateFile`：`path.join(sessionsDir, "state.json")`。
const STATE_FILE: &str = "state.json";
const VERSION: &str = "version";
const LAST_SESSION_FILE: &str = "lastSessionFile";
const SIDE_LAST_SESSION_FILE: &str = "sideLastSessionFile";
const UPDATED_AT: &str = "updatedAt";

/// `state.json` 的只读视图（↔ `readSessionState()` 的返回）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionState {
    /// 永远是 1：Node 无论读到什么都强制写 `version: 1`。
    pub version: u32,
    /// 最后活动的主会话文件（绝对路径）。
    pub last_session_file: Option<String>,
    /// 最后活动的侧边会话文件（绝对路径）。
    pub side_last_session_file: Option<String>,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            version: 1,
            last_session_file: None,
            side_last_session_file: None,
        }
    }
}

/// 一次写补丁（↔ `updateSessionState(patch)`）。
///
/// 字段语义是 JS 的「有没有这个键」：`None` 表示补丁里没有这个键（不碰），`Some(None)`
/// 表示写成 `undefined`（序列化后键消失，但键位保留）。
#[derive(Clone, Debug, Default)]
pub struct SessionStatePatch {
    last_session_file: Option<Option<String>>,
    side_last_session_file: Option<Option<String>>,
}

impl SessionStatePatch {
    /// `updateSessionState({ lastSessionFile: path })`
    pub fn last_session_file(path: impl Into<String>) -> Self {
        Self {
            last_session_file: Some(Some(path.into())),
            side_last_session_file: None,
        }
    }

    /// `updateSessionState({ sideLastSessionFile: path })`
    pub fn side_last_session_file(path: impl Into<String>) -> Self {
        Self {
            last_session_file: None,
            side_last_session_file: Some(Some(path.into())),
        }
    }

    /// `updateSessionState({ sideLastSessionFile: undefined })`
    pub fn clear_side_last_session_file() -> Self {
        Self {
            last_session_file: None,
            side_last_session_file: Some(None),
        }
    }
}

/// `sessionsDir/state.json` 的读写口。缓存与串行化都是进程内的，与 Node 的
/// `sessionState` + `stateWriteChain` 一一对应。
///
/// 多个请求线程共用同一个实例（放进 axum 的 `State`）：[`Self::update`] 持锁完成
/// 「读内存态 → 合并 → 落盘」，两次并发写不会互相覆盖。
pub struct SessionStateStore {
    file: PathBuf,
    clock: Box<dyn Fn() -> String + Send + Sync>,
    cached: Mutex<Option<Doc>>,
}

impl SessionStateStore {
    /// 用系统时钟写 `updatedAt`。
    pub fn new(sessions_dir: &Path) -> Self {
        Self::with_clock(sessions_dir, iso_now)
    }

    /// 注入时钟：契约测试把 `updatedAt` 钉成 Node 录制时的值。
    pub fn with_clock(
        sessions_dir: &Path,
        clock: impl Fn() -> String + Send + Sync + 'static,
    ) -> Self {
        Self {
            file: sessions_dir.join(STATE_FILE),
            clock: Box::new(clock),
            cached: Mutex::new(None),
        }
    }

    /// `sessionsDir/state.json` 的完整路径。
    pub fn state_file(&self) -> &Path {
        &self.file
    }

    /// 读 `state.json` 并把它记成进程内缓存（↔ 启动时的 `sessionState = await readSessionState()`）。
    ///
    /// 永远不失败：读不到、解析不了都回 `{ version: 1 }`，也绝不创建/改写文件。
    pub fn read(&self) -> SessionState {
        let doc = read_doc(&self.file);
        let state = doc.state();
        *self.lock() = Some(doc);
        state
    }

    /// 合并补丁、重写 `version` 与 `updatedAt`、原子落盘（↔ `updateSessionState`）。
    pub fn update(&self, patch: SessionStatePatch) -> io::Result<SessionState> {
        let mut cached = self.lock();
        let mut doc = cached.clone().unwrap_or_else(|| read_doc(&self.file));
        doc.apply(&patch, (self.clock)());
        // Node 先 `sessionState = next` 再写盘：写失败时内存态也已经前进
        *cached = Some(doc.clone());
        meow_fs::write_text_atomic(&self.file, &doc.to_json())?;
        Ok(doc.state())
    }

    /// 切换/新建/分支/回退/恢复会话后记一笔（↔ `rememberActiveSession`）。
    pub fn remember_active_session(&self, file: impl AsRef<Path>) -> io::Result<()> {
        self.update(SessionStatePatch::last_session_file(
            file.as_ref().to_string_lossy(),
        ))
        .map(|_| ())
    }

    /// 侧边会话切换后记一笔（↔ `rememberSideSession`）。
    pub fn remember_side_session(&self, file: impl AsRef<Path>) -> io::Result<()> {
        self.update(SessionStatePatch::side_last_session_file(
            file.as_ref().to_string_lossy(),
        ))
        .map(|_| ())
    }

    /// 侧边会话文件失效时清掉指针（↔ `updateSessionState({ sideLastSessionFile: undefined })`）。
    pub fn forget_side_session(&self) -> io::Result<()> {
        self.update(SessionStatePatch::clear_side_last_session_file())
            .map(|_| ())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Option<Doc>> {
        self.cached
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// 一次 `state.json` 的内存形态：按 JS 插入序保存的 `键 → 值`。
///
/// `Some(Value)` 是正常值；`None` 对应 JS 的 `undefined` —— 键位还在，`JSON.stringify`
/// 时不输出，之后再赋值仍回到原来的位置。
#[derive(Clone, Debug)]
struct Doc {
    entries: Vec<(&'static str, Option<Value>)>,
}

impl Doc {
    /// `{ version: 1 }`
    fn empty() -> Self {
        Self {
            entries: vec![(VERSION, Some(Value::from(1)))],
        }
    }

    /// `readSessionState()`：顶层是对象时只挑两个字符串字段，其余一律丢弃。
    fn from_value(value: &Value) -> Self {
        let mut doc = Self::empty();
        if !value.is_object() {
            return doc;
        }
        if let Some(path) = value.get(LAST_SESSION_FILE).and_then(Value::as_str) {
            doc.entries
                .push((LAST_SESSION_FILE, Some(Value::String(path.to_owned()))));
        }
        if let Some(path) = value.get(SIDE_LAST_SESSION_FILE).and_then(Value::as_str) {
            doc.entries
                .push((SIDE_LAST_SESSION_FILE, Some(Value::String(path.to_owned()))));
        }
        doc
    }

    fn state(&self) -> SessionState {
        let string = |key: &str| {
            self.entries
                .iter()
                .find(|(name, _)| *name == key)
                .and_then(|(_, value)| value.as_ref())
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        SessionState {
            version: 1,
            last_session_file: string(LAST_SESSION_FILE),
            side_last_session_file: string(SIDE_LAST_SESSION_FILE),
        }
    }

    /// ES 的对象赋值：已有键留在原位，缺的键追加到末尾。
    fn set(&mut self, key: &'static str, value: Option<Value>) {
        if let Some((_, slot)) = self.entries.iter_mut().find(|(name, _)| *name == key) {
            *slot = value;
        } else {
            self.entries.push((key, value));
        }
    }

    /// `{ ...current, ...patch, version: 1, updatedAt }`
    fn apply(&mut self, patch: &SessionStatePatch, updated_at: String) {
        if let Some(path) = &patch.last_session_file {
            self.set(LAST_SESSION_FILE, path.clone().map(Value::String));
        }
        if let Some(path) = &patch.side_last_session_file {
            self.set(SIDE_LAST_SESSION_FILE, path.clone().map(Value::String));
        }
        self.set(VERSION, Some(Value::from(1)));
        self.set(UPDATED_AT, Some(Value::String(updated_at)));
    }

    /// `JSON.stringify(doc)`：压缩、无空格、按插入序，`undefined` 的键不输出。
    ///
    /// `serde_json` 在本工作区开了 `preserve_order`，`Map::insert` 对已有键不改变位置，
    /// 与 JS 的插入序一致。
    fn to_json(&self) -> String {
        let mut object = Map::new();
        for (key, value) in &self.entries {
            if let Some(value) = value {
                object.insert((*key).to_owned(), value.clone());
            }
        }
        Value::Object(object).to_string()
    }
}

/// `readSessionState()` 的读盘部分：任何错误都回 `{ version: 1 }`。
fn read_doc(file: &Path) -> Doc {
    let Ok(bytes) = fs::read(file) else {
        return Doc::empty();
    };
    // Node 是 `fs.readFile(..., "utf8")`：非法字节先变成 U+FFFD 再交给 JSON.parse
    let text = String::from_utf8_lossy(&bytes);
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Doc::empty();
    };
    Doc::from_value(&value)
}

/// `new Date().toISOString()`。
fn iso_now() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0);
    iso_from_millis(millis)
}

/// Unix 毫秒 → `YYYY-MM-DDTHH:mm:ss.sssZ`（UTC）。
fn iso_from_millis(millis: i64) -> String {
    let seconds = millis.div_euclid(1000);
    let ms = millis.rem_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let (hour, minute, second) = (of_day / 3600, (of_day % 3600) / 60, of_day % 60);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{ms:03}Z")
}

/// 1970-01-01 起的天数 → (年, 月, 日)，Howard Hinnant 的 `civil_from_days`。
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_matches_javascript_to_iso_string() {
        assert_eq!(iso_from_millis(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso_from_millis(1), "1970-01-01T00:00:00.001Z");
        assert_eq!(
            iso_from_millis(1_704_067_200_123),
            "2024-01-01T00:00:00.123Z"
        );
        assert_eq!(iso_from_millis(951_782_400_000), "2000-02-29T00:00:00.000Z");
        assert_eq!(iso_from_millis(-1), "1969-12-31T23:59:59.999Z");
        assert_eq!(
            iso_from_millis(4_102_444_800_000),
            "2100-01-01T00:00:00.000Z"
        );
    }

    #[test]
    fn read_filters_fields_and_forces_version() {
        let doc = Doc::from_value(&serde_json::json!({
            "version": 9,
            "lastSessionFile": "a.jsonl",
            "sideLastSessionFile": 5,
            "updatedAt": "1999-01-01T00:00:00.000Z",
            "junk": true,
        }));
        assert_eq!(
            doc.to_json(),
            r#"{"version":1,"lastSessionFile":"a.jsonl"}"#
        );
        assert_eq!(
            doc.state(),
            SessionState {
                version: 1,
                last_session_file: Some("a.jsonl".into()),
                side_last_session_file: None,
            }
        );
    }

    #[test]
    fn undefined_keeps_its_key_position() {
        let mut doc = Doc::from_value(&serde_json::json!({
            "version": 1,
            "lastSessionFile": "a.jsonl",
            "sideLastSessionFile": "old.jsonl",
        }));
        doc.apply(
            &SessionStatePatch::clear_side_last_session_file(),
            "t".into(),
        );
        assert_eq!(
            doc.to_json(),
            r#"{"version":1,"lastSessionFile":"a.jsonl","updatedAt":"t"}"#
        );
        doc.apply(
            &SessionStatePatch::side_last_session_file("new.jsonl"),
            "t".into(),
        );
        assert_eq!(
            doc.to_json(),
            r#"{"version":1,"lastSessionFile":"a.jsonl","sideLastSessionFile":"new.jsonl","updatedAt":"t"}"#
        );
    }
}
