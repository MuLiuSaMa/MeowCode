//! `src/agent/atomic-json.ts` 的等价物：同目录 tmp + fsync + rename，以及「读不到就是没有」的
//! JSON 读取。
//!
//! partial checkpoint 与 read coverage 都走这条路：它们是尽力而为的旁路文件，写失败不能打断
//! 回合（调用方吞掉错误），但**落盘形态**必须和 Node 一样——没有结尾换行、整个值一行、
//! 临时文件写在同目录（跨卷 rename 会失败）。

use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::thread::sleep;
use std::time::Duration;

use crate::env::IdSource;
use crate::json::{JsValue, ParseError};

/// Windows 上杀毒 / 索引器会短暂锁住目标：rename 最多重试 5 次，间隔 20ms × 尝试次数。
const RENAME_ATTEMPTS: u32 = 5;

/// 读 JSON 失败的两种原因：IO（除 ENOENT 外）与语法。
#[derive(Debug)]
pub enum ReadJsonError {
    Io(io::Error),
    Parse(ParseError),
}

impl std::fmt::Display for ReadJsonError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ReadJsonError::Io(error) => write!(formatter, "{error}"),
            ReadJsonError::Parse(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for ReadJsonError {}

/// `writeTextAtomic`：同目录 tmp + fsync + rename。`ids` 用来生成临时文件名后缀——Node 用的是
/// `randomUUID().slice(0, 8)`，契约回放时两边消耗同一个序列。
pub fn write_text_atomic(path: &Path, text: &str, ids: &mut dyn IdSource) -> io::Result<()> {
    let directory = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(directory)?;
    let suffix: String = ids.next_uuid().chars().take(8).collect();
    let tmp = path.with_file_name(format!(
        "{}.{}.{suffix}.tmp",
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default(),
        std::process::id()
    ));

    let result = (|| {
        let mut handle = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        handle.write_all(text.as_bytes())?;
        handle.sync_data()?;
        drop(handle);
        rename_with_retry(&tmp, path)
    })();

    if result.is_err() {
        // Node 在放弃前把临时文件删掉：不留垃圾
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// `writeJsonAtomic(filePath, value)`：不带 `pretty`，所以整个值是一行、没有结尾换行。
pub fn write_json_atomic(path: &Path, value: &JsValue, ids: &mut dyn IdSource) -> io::Result<()> {
    let text = value.stringify().unwrap_or_else(|| "undefined".to_owned());
    write_text_atomic(path, &text, ids)
}

fn rename_with_retry(from: &Path, to: &Path) -> io::Result<()> {
    let mut attempt = 0;
    loop {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(error) => {
                let retryable = cfg!(windows)
                    && matches!(crate::error::io_code(&error), "EPERM" | "EACCES" | "EBUSY");
                if !retryable || attempt >= RENAME_ATTEMPTS {
                    return Err(error);
                }
                attempt += 1;
                sleep(Duration::from_millis(20 * u64::from(attempt)));
            }
        }
    }
}

/// `readJsonFile`：ENOENT → `None`（Node 的 `undefined`），其余 IO 错误与语法错误都往上抛。
pub fn read_json_file(path: &Path) -> Result<Option<JsValue>, ReadJsonError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(ReadJsonError::Io(error)),
    };
    // Node 的 readFile(path, "utf8") 对非法字节序列是替换而不是报错
    let text = String::from_utf8_lossy(&bytes);
    JsValue::parse(&text)
        .map(Some)
        .map_err(ReadJsonError::Parse)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::RandomIds;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("meow-atomic-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn atomic_write_leaves_only_the_target_and_no_trailing_newline() {
        let dir = temp_dir("write");
        let target = dir.join("nested").join("value.json");
        let mut ids = RandomIds::default();
        let value = JsValue::parse("{\"a\":1,\"b\":\"中文\"}").unwrap();
        write_json_atomic(&target, &value, &mut ids).unwrap();

        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "{\"a\":1,\"b\":\"中文\"}"
        );
        let names: Vec<String> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["value.json"], "临时文件必须被 rename 掉");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reading_reports_missing_as_none_and_keeps_lone_surrogates() {
        let dir = temp_dir("read");
        assert!(read_json_file(&dir.join("missing.json")).unwrap().is_none());

        let target = dir.join("value.json");
        fs::write(&target, "{\"content\":\"a\\ud83d\"}").unwrap();
        let value = read_json_file(&target).unwrap().unwrap();
        assert_eq!(
            value.stringify().as_deref(),
            Some("{\"content\":\"a\\ud83d\"}")
        );

        fs::write(&target, "{ 坏掉的").unwrap();
        assert!(matches!(
            read_json_file(&target),
            Err(ReadJsonError::Parse(_))
        ));
        let _ = fs::remove_dir_all(&dir);
    }
}
