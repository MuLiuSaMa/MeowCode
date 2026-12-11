//! 会话摘要：`listSessions()` 的 Rust 版（对应 `src/agent/session-store.ts`）。
//!
//! 只读。Node 端解析完会把结果写回 `index.json`；这里不写，缓存只在进程内——
//! 桌面端里 Node 与 Rust 两个进程并存，同一个缓存文件不该有两个写入方。
//! Node 写下来的 `index.json` 命中时直接复用，口径一致：(size, mtimeMs) 都相同才信。

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use meow_protocol::{INDEX_VERSION, SessionSummary, SessionWorktree};
use serde::Deserialize;

use crate::js;

/// 增量解析时从上次索引到的位置向前多读的字节：覆盖「上次索引时最后一行还没写完」。
const BACK_WINDOW_BYTES: u64 = 64 * 1024;
/// 会话头一行远用不到这么多；读不全就当异常文件，走全量解析。
const HEADER_PROBE_BYTES: u64 = 8192;

/// `index.json` 里的一个条目：摘要字段 + `size` + `mtimeMs`。
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IndexEntry {
    id: String,
    cwd: String,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    message_count: Option<f64>,
    #[serde(default)]
    worktree: Option<SessionWorktree>,
    size: f64,
    mtime_ms: f64,
}

impl IndexEntry {
    fn to_core(&self) -> Option<SummaryCore> {
        let created_at = self.created_at.clone()?;
        Some(SummaryCore {
            id: self.id.clone(),
            cwd: self.cwd.clone(),
            created_at: created_at.clone(),
            // 旧索引条目可能没有 updatedAt
            updated_at: self.updated_at.clone().unwrap_or(created_at),
            title: self.title.clone(),
            message_count: u32::try_from(self.message_count? as i64).ok()?,
            worktree: self.worktree.clone(),
        })
    }
}

#[derive(Debug, Default, Deserialize)]
struct IndexFile {
    version: u32,
    #[serde(default)]
    files: HashMap<String, IndexEntry>,
}

#[derive(Debug, Clone)]
struct CachedSummary {
    size: u64,
    mtime_ms: f64,
    summary: SummaryCore,
}

/// 进程内缓存：按文件路径记住最后一次算出的摘要与其 (size, mtimeMs)，
/// 外加整目录的列表快照（文件名 + 大小 + mtime 全一致时直接复用已排序结果）。
#[derive(Debug, Default, Clone)]
pub(crate) struct IndexCache {
    entries: HashMap<PathBuf, CachedSummary>,
    fingerprint: Vec<(String, u64, f64)>,
    listing: Vec<SessionSummary>,
}

/// 会话列表里一行去掉 `filePath` 的部分。
#[derive(Debug, Clone)]
pub(crate) struct SummaryCore {
    pub id: String,
    pub cwd: String,
    pub created_at: String,
    pub updated_at: String,
    pub title: Option<String>,
    pub message_count: u32,
    pub worktree: Option<SessionWorktree>,
}

impl SummaryCore {
    fn with_file_path(self, file_path: String) -> SessionSummary {
        SessionSummary {
            id: self.id,
            cwd: self.cwd,
            created_at: self.created_at,
            updated_at: self.updated_at,
            title: self.title,
            message_count: self.message_count,
            worktree: self.worktree,
            file_path,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionHeaderLite {
    #[serde(rename = "type")]
    kind: String,
    id: String,
    cwd: String,
    created_at: String,
    #[serde(default)]
    worktree: Option<SessionWorktree>,
}

/// 只取摘要关心的字段。`title` 在 Node 端是原样赋值，非字符串在这里按缺省处理。
#[derive(Deserialize)]
struct SummaryEntryLite {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    timestamp: Option<String>,
}

/// 只看 title / message：usage、tool_call_started 等观测条目占行数的大头，
/// 不含这两个标记的行不必解析。条目由 JSON.stringify 直接落盘（无空格），标记一定原样出现；
/// 字符串内容里的引号已转义成 \"，不会误中。
fn is_summary_line(line: &str) -> bool {
    line.contains("\"type\":\"title\"") || line.contains("\"type\":\"message\"")
}

fn apply_summary_lines<'a>(summary: &mut SummaryCore, lines: impl Iterator<Item = &'a str>) {
    // 最后一条消息的时间：会话列表按它排序（继续旧对话后回到最前），而不是按创建时间。
    // 只认 message：恢复会话时补写的 turn_end / session_settings 不算继续对话，
    // 否则仅仅打开一个旧会话就会把它顶到列表最前。
    for line in lines {
        if !is_summary_line(line) {
            continue;
        }
        // 撕裂/坏行静默跳过，Node 端在下次 append 时修复
        let Ok(entry) = serde_json::from_str::<SummaryEntryLite>(line) else {
            continue;
        };
        match entry.kind.as_str() {
            "title" => summary.title = entry.title,
            "message" => {
                summary.message_count += 1;
                if let Some(timestamp) = entry.timestamp {
                    summary.updated_at = timestamp;
                }
            }
            _ => {}
        }
    }
}

/// 与 Node 的 `content.split(/\r?\n/)` 对齐：按 `\n` 切，再去掉行尾的 `\r`。
fn lines_of<'a>(content: &'a str) -> impl Iterator<Item = &'a str> + 'a {
    content
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

fn parse_header(line: &str) -> Option<SessionHeaderLite> {
    let header = serde_json::from_str::<SessionHeaderLite>(line).ok()?;
    (header.kind == "session").then_some(header)
}

/// 会话文件头部记的工作区目录。给「当前会话的 cwd」用——Node 端的
/// `runtime.current?.cwd` 就是它（`server.ts` 每次激活会话都会把文件路径写进 `state.json`）。
pub(crate) fn session_cwd(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let content = String::from_utf8_lossy(&bytes);
    Some(parse_header(lines_of(&content).next()?)?.cwd)
}

fn read_range(path: &Path, start: u64, end: u64) -> std::io::Result<Vec<u8>> {
    let length = usize::try_from(end.saturating_sub(start)).unwrap_or(usize::MAX);
    let mut buffer = vec![0u8; length];
    let mut file = fs::File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut buffer)?;
    Ok(buffer)
}

fn parse_full(path: &Path) -> Option<SummaryCore> {
    let bytes = fs::read(path).ok()?;
    let content = String::from_utf8_lossy(&bytes);
    let mut lines = lines_of(&content);
    let header = parse_header(lines.next()?)?;
    let mut summary = SummaryCore {
        id: header.id,
        cwd: header.cwd,
        created_at: header.created_at,
        updated_at: String::new(),
        title: None,
        message_count: 0,
        worktree: header.worktree,
    };
    summary.updated_at = summary.created_at.clone();
    apply_summary_lines(&mut summary, lines);
    Some(summary)
}

/// 会话文件只追加（rewind / 分支也是 append），所以不必整文件重读：从上次索引到的位置
/// 继续解析新增部分即可。
///
/// 回退到全量解析：文件变小、头部 id 对不上（文件被换成了别的会话）、回读窗口里找不到换行。
///
/// 窗口里「上次已索引」与「新增」的分界：上次索引的范围是 [0, size)，一行算已索引当且仅当
/// 它的换行符也在这个范围内——所以分界取偏移严格小于 size 的最后一个换行；上次索引时
/// 写了一半的残行没有被计数，修复写完后会落在新的一侧，恰好补上。
fn parse_since(path: &Path, size: u64, cached: &IndexEntry) -> Option<SummaryCore> {
    let cached_size = if cached.size.is_finite() && cached.size >= 1.0 {
        cached.size as u64
    } else {
        return parse_full(path);
    };
    if size < cached_size {
        return parse_full(path);
    }
    let base = cached.to_core()?;

    let head = read_range(path, 0, size.min(HEADER_PROBE_BYTES)).ok()?;
    let head = String::from_utf8_lossy(&head);
    let (header_line, _) = head.split_once('\n')?;
    let header = parse_header(header_line)?;
    if header.id != base.id {
        return parse_full(path);
    }

    let from = cached_size.saturating_sub(BACK_WINDOW_BYTES);
    let tail = read_range(path, from, size).ok()?;
    // 分界：偏移严格小于 cached_size 的最后一个 \n（换行符是单字节，不会落在多字节序列中间）
    let last_indexed = usize::try_from(cached_size - from).ok()?.checked_sub(1)?;
    let boundary = tail[..=last_indexed.min(tail.len() - 1)]
        .iter()
        .rposition(|&byte| byte == b'\n')?;
    let fresh = String::from_utf8_lossy(&tail[boundary + 1..]);
    let mut summary = base;
    apply_summary_lines(&mut summary, lines_of(&fresh));
    Some(summary)
}

fn read_index(path: &Path) -> IndexFile {
    let Ok(bytes) = fs::read(path) else {
        return IndexFile::default();
    };
    match serde_json::from_slice::<IndexFile>(&bytes) {
        Ok(index) if index.version == INDEX_VERSION => index,
        // 坏索引直接当没有：逐文件重解析
        _ => IndexFile::default(),
    }
}

/// 对应 `listSessions(sessionsDir)`：按 updatedAt 倒序，其次 createdAt 倒序。
/// 目录不存在或读不了时返回空列表，与 Node 端一致。
/// 返回 `(新缓存, 列表)`；`None` = 目录指纹与上次一致，缓存原样可用。
pub(crate) fn list(dir: &Path, cached: &IndexCache) -> (Option<IndexCache>, Vec<SessionSummary>) {
    let Ok(read) = fs::read_dir(dir) else {
        return (None, Vec::new());
    };
    // readdir 的顺序由文件系统决定：先按文件名排好，指纹才稳定
    let mut scanned: Vec<(String, PathBuf, u64, f64)> = Vec::new();
    for entry in read.filter_map(|entry| entry.ok()) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".jsonl") {
            continue;
        }
        let path = dir.join(&name);
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        let size = metadata.len();
        let Some(mtime_ms) = js::mtime_ms(&metadata) else {
            continue;
        };
        scanned.push((name, path, size, mtime_ms));
    }
    scanned.sort_by(|left, right| left.0.cmp(&right.0));

    let fingerprint: Vec<(String, u64, f64)> = scanned
        .iter()
        .map(|(name, _, size, mtime_ms)| (name.clone(), *size, *mtime_ms))
        .collect();
    // 快路径：目录里每个文件的大小 / mtime 都没变，已排序结果直接复用
    if fingerprint == cached.fingerprint {
        return (None, cached.listing.clone());
    }

    let index = read_index(&dir.join("index.json"));

    let mut entries = HashMap::with_capacity(scanned.len());
    let mut sessions = Vec::with_capacity(scanned.len());
    for (name, path, size, mtime_ms) in scanned {
        let cached_index = index.files.get(&name);
        let fresh =
            cached_index.filter(|entry| entry.size == size as f64 && entry.mtime_ms == mtime_ms);
        // 与 Node 端同一顺序：进程内缓存 → 磁盘索引命中 → 从过期条目增量解析 → 全量解析
        let cached_memory = cached
            .entries
            .get(&path)
            .filter(|memory| memory.size == size && memory.mtime_ms == mtime_ms)
            .map(|memory| memory.summary.clone());
        let summary = match cached_memory {
            Some(summary) => Some(summary),
            None => match (fresh, cached_index) {
                (Some(entry), _) => entry.to_core().or_else(|| parse_full(&path)),
                (None, Some(stale)) => parse_since(&path, size, stale),
                (None, None) => parse_full(&path),
            },
        };
        let Some(summary) = summary else {
            continue;
        };
        entries.insert(
            path.clone(),
            CachedSummary {
                size,
                mtime_ms,
                summary: summary.clone(),
            },
        );
        sessions.push(summary.with_file_path(path.to_string_lossy().into_owned()));
    }

    sessions.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.created_at.cmp(&a.created_at))
    });
    let next = IndexCache {
        entries,
        fingerprint,
        listing: sessions.clone(),
    };
    (Some(next), sessions)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(id: &str, cwd: &str, created_at: &str) -> String {
        format!(
            r#"{{"type":"session","version":1,"id":"{id}","cwd":"{cwd}","createdAt":"{created_at}"}}"#
        )
    }

    fn message(timestamp: &str) -> String {
        format!(
            r#"{{"type":"message","id":"m","parentId":null,"timestamp":"{timestamp}","message":{{"role":"user","content":"x"}}}}"#
        )
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meow-summary-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn lists_sessions_newest_first_and_skips_unparseable_files() {
        let dir = temp_dir("order");
        fs::write(
            dir.join("a.jsonl"),
            format!(
                "{}\n{}\n",
                header("a", "D:/a", "2026-01-01T00:00:00.000Z"),
                message("2026-03-01T00:00:00.000Z")
            ),
        )
        .unwrap();
        fs::write(
            dir.join("b.jsonl"),
            format!(
                "{}\n{}\n{}\n",
                header("b", "D:/b", "2026-01-02T00:00:00.000Z"),
                message("2026-02-01T00:00:00.000Z"),
                message("2026-02-02T00:00:00.000Z")
            ),
        )
        .unwrap();
        // 没有消息的会话：updatedAt 回落到 createdAt
        fs::write(
            dir.join("c.jsonl"),
            format!("{}\n", header("c", "D:/c", "2026-01-03T00:00:00.000Z")),
        )
        .unwrap();
        // 坏文件与无关文件都不进列表
        fs::write(dir.join("broken.jsonl"), "not json\n").unwrap();
        fs::write(dir.join("index.json"), "{}").unwrap();
        fs::write(dir.join("notes.txt"), "ignored").unwrap();

        let (cache, sessions) = list(&dir, &IndexCache::default());
        let cache = cache.expect("first call rebuilds the cache");
        let ids: Vec<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert_eq!(sessions[1].message_count, 2);
        assert_eq!(sessions[2].updated_at, "2026-01-03T00:00:00.000Z");
        assert!(sessions.iter().all(|s| s.title.is_none()));
        // 目录指纹没变：第二次直接复用已排序结果，不再解析
        let (unchanged, again) = list(&dir, &cache);
        assert!(unchanged.is_none());
        let again_ids: Vec<&str> = again.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(again_ids, ["a", "b", "c"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn counts_title_and_tolerates_crlf_and_a_torn_last_line() {
        let dir = temp_dir("crlf");
        let content = format!(
            "{}\r\n{}\r\n{}\r\n{{\"type\":\"message\",\"id\":\"torn\"",
            header("a", "D:/a", "2026-01-01T00:00:00.000Z"),
            r#"{"type":"title","id":"t1","parentId":null,"timestamp":"2026-01-01T00:00:01.000Z","title":"Renamed"}"#,
            message("2026-01-05T00:00:00.000Z"),
        );
        fs::write(dir.join("a.jsonl"), content).unwrap();
        let (_, sessions) = list(&dir, &IndexCache::default());
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title.as_deref(), Some("Renamed"));
        assert_eq!(sessions[0].message_count, 1);
        assert_eq!(sessions[0].file_path, dir.join("a.jsonl").to_string_lossy());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn picks_up_appended_lines_from_a_stale_index_entry() {
        let dir = temp_dir("delta");
        let file = dir.join("a.jsonl");
        fs::write(
            &file,
            format!(
                "{}\n{}\n",
                header("a", "D:/a", "2026-01-01T00:00:00.000Z"),
                message("2026-01-01T00:00:01.000Z")
            ),
        )
        .unwrap();
        let stale = IndexEntry {
            id: "a".to_owned(),
            cwd: "D:/a".to_owned(),
            created_at: Some("2026-01-01T00:00:00.000Z".to_owned()),
            updated_at: None,
            title: Some("Old".to_owned()),
            message_count: Some(1.0),
            worktree: None,
            size: fs::metadata(&file).unwrap().len() as f64,
            mtime_ms: 1.0,
        };
        let before = stale.size as u64;

        // 续写：标题更新 + 两条消息，其中一条前面塞了超过回读窗口的观测条目
        let bulky = format!(
            r#"{{"type":"usage","id":"u","detail":"{}"}}"#,
            "x".repeat(200_000)
        );
        let mut appended = format!("{bulky}\n");
        appended.push_str(r#"{"type":"title","id":"t2","title":"New"}"#);
        appended.push('\n');
        appended.push_str(&message("2026-01-02T00:00:00.000Z"));
        appended.push('\n');
        appended.push_str(&message("2026-01-03T00:00:00.000Z"));
        appended.push('\n');
        use std::io::Write;
        fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap()
            .write_all(appended.as_bytes())
            .unwrap();

        let summary = parse_since(&file, fs::metadata(&file).unwrap().len(), &stale).unwrap();
        assert_eq!(summary.title.as_deref(), Some("New"));
        assert_eq!(summary.message_count, 3);
        assert_eq!(summary.updated_at, "2026-01-03T00:00:00.000Z");
        assert!(before > 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_entry_for_another_session_falls_back_to_full_parse() {
        let dir = temp_dir("replaced");
        let file = dir.join("a.jsonl");
        fs::write(
            &file,
            format!(
                "{}\n{}\n{}\n",
                header("new", "D:/a", "2026-01-01T00:00:00.000Z"),
                message("2026-01-01T00:00:01.000Z"),
                message("2026-01-01T00:00:02.000Z")
            ),
        )
        .unwrap();
        let stale = IndexEntry {
            id: "old".to_owned(),
            cwd: "D:/a".to_owned(),
            created_at: Some("2026-01-01T00:00:00.000Z".to_owned()),
            updated_at: None,
            title: None,
            message_count: Some(9.0),
            worktree: None,
            size: 10.0,
            mtime_ms: 1.0,
        };
        let summary = parse_since(&file, fs::metadata(&file).unwrap().len(), &stale).unwrap();
        assert_eq!(summary.id, "new");
        assert_eq!(summary.message_count, 2);
        let _ = fs::remove_dir_all(&dir);
    }
}
