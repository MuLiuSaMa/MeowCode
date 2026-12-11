//! 会话级文件快照存储（对齐 `src/agent/snapshot-store.ts`）。
//!
//! ```text
//! blobs/<aa>/<sha256>   内容寻址的原始字节（wx 写入，天然去重）
//! base.json             路径 → 首次观测时的内容哈希（只种一次，回滚兜底）
//! index/<id>.json       每个检查点的全量索引 = 那一刻 state 的克隆
//! journal/<id>.json     回滚前磁盘态（撤销回滚的数据源）
//! state.json            最后一次观测到的真实磁盘态（重启后冲突检测的基线）
//! ```
//!
//! 内存三份数据：base（持久化）、state（最后已知磁盘态）、sizes（blob 字节缓存）。
//! 重启后 state 为空在语义上仍正确：未追踪的路径保持磁盘现状 = 目标状态。
//!
//! 所有 IO 都是同步阻塞的；调用方（server）放在阻塞线程池里跑。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::clock::{Clock, SystemClock};
use crate::error::SnapshotError;
use crate::model::{
    CheckpointSnapshotRef, JournalProbe, SNAPSHOT_SKIPPED, SnapshotFiles, SnapshotTarget, is_sha256,
};
use crate::sha256::sha256_hex;

/// 单个文件快照的字节上限：超过不存 blob，索引里写哨兵（回滚时归入 skipped）。
pub const DEFAULT_MAX_BLOB_BYTES: u64 = 4 * 1024 * 1024;
/// 每次 checkpoint 触发一次 gc 的间隔（次数）；0 = 从不。
pub const DEFAULT_GC_INTERVAL: u64 = 20;
/// gc 保留的索引滑窗。
pub const DEFAULT_KEEP_CHECKPOINTS: usize = 120;
/// gc 保留的 journal 个数。
pub const KEEP_JOURNALS: usize = 5;
/// gc 保留的 journal 最大年龄（7 天）。
pub const JOURNAL_MAX_AGE_MS: f64 = 7.0 * 24.0 * 60.0 * 60.0 * 1000.0;

/// `hashFileBytes` 的返回：`sha` / `bytes` 同为 `None` 表示「文件此刻不存在」。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObservedFile {
    pub sha: Option<String>,
    pub bytes: Option<Vec<u8>>,
}

/// 读文件并算哈希；ENOENT → `{ sha:null, bytes:null }`；其他读错误 → 整体 `None`（不更新已知态）。
pub fn hash_file_bytes(file: &Path) -> io::Result<Option<ObservedFile>> {
    match fs::read(file) {
        Ok(bytes) => Ok(Some(ObservedFile {
            sha: Some(sha256_hex(&bytes)),
            bytes: Some(bytes),
        })),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Some(ObservedFile {
            sha: None,
            bytes: None,
        })),
        Err(_) => Ok(None),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ObserveKind {
    Before,
    After,
}

/// 快照存储的构造参数。
#[derive(Clone, Debug)]
pub struct SnapshotStoreOptions {
    /// `<sessionsDir>/snapshots/<ownerId>`
    pub dir: PathBuf,
    /// 打点时的绝对工作区根（写入 `CheckpointSnapshotRef.cwd`，回滚前校验用）。
    pub cwd: String,
    pub max_blob_bytes: u64,
    pub gc_interval: u64,
    pub keep_checkpoints: usize,
}

impl SnapshotStoreOptions {
    pub fn new(dir: impl Into<PathBuf>, cwd: impl Into<String>) -> Self {
        Self {
            dir: dir.into(),
            cwd: cwd.into(),
            max_blob_bytes: DEFAULT_MAX_BLOB_BYTES,
            gc_interval: DEFAULT_GC_INTERVAL,
            keep_checkpoints: DEFAULT_KEEP_CHECKPOINTS,
        }
    }
}

/// 会话级文件快照存储。
pub struct SnapshotStore {
    options: SnapshotStoreOptions,
    clock: Box<dyn Clock>,
    base: Option<SnapshotFiles>,
    state: SnapshotFiles,
    sizes: HashMap<String, u64>,
    checkpoint_count: u64,
    state_seeded: bool,
}

impl SnapshotStore {
    pub fn new(options: SnapshotStoreOptions) -> Self {
        Self::with_clock(options, Box::new(SystemClock))
    }

    pub fn with_clock(options: SnapshotStoreOptions, clock: Box<dyn Clock>) -> Self {
        Self {
            options,
            clock,
            base: None,
            state: SnapshotFiles::new(),
            sizes: HashMap::new(),
            checkpoint_count: 0,
            state_seeded: false,
        }
    }

    pub fn dir(&self) -> &Path {
        &self.options.dir
    }

    pub fn cwd(&self) -> &str {
        &self.options.cwd
    }

    /// 快照目录的会话归属 id（目录名）。
    pub fn owner_id(&self) -> String {
        let text = self.options.dir.to_string_lossy();
        text.trim_end_matches(['/', '\\'])
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .to_owned()
    }

    fn blob_path(&self, sha: &str) -> PathBuf {
        self.options.dir.join("blobs").join(&sha[..2]).join(sha)
    }

    /// 写入内容寻址 blob；已存在（同内容）即跳过 —— 这就是去重。返回 sha。
    pub fn ensure_blob(&mut self, bytes: &[u8]) -> Result<String, SnapshotError> {
        let sha = sha256_hex(bytes);
        let path = self.blob_path(&sha);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut handle) => handle.write_all(bytes)?,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
        self.sizes.insert(sha.clone(), bytes.len() as u64);
        Ok(sha)
    }

    pub fn read_blob(&self, sha: &str) -> Result<Option<Vec<u8>>, SnapshotError> {
        if !is_sha256(sha) {
            return Ok(None);
        }
        match fs::read(self.blob_path(sha)) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    fn blob_size(&mut self, sha: &str) -> u64 {
        if let Some(size) = self.sizes.get(sha) {
            return *size;
        }
        match fs::metadata(self.blob_path(sha)) {
            Ok(metadata) => {
                let size = metadata.len();
                self.sizes.insert(sha.to_owned(), size);
                size
            }
            Err(_) => 0,
        }
    }

    fn ensure_base(&mut self) -> Result<(), SnapshotError> {
        if self.base.is_none() {
            let files = read_json_file::<SnapshotFiles>(&self.options.dir.join("base.json"))?
                .unwrap_or_default();
            self.base = Some(files);
        }
        Ok(())
    }

    /// 观测一次磁盘内容（写前 / 写后各一次）。
    fn observe(&mut self, target: &SnapshotTarget, kind: ObserveKind) -> Result<(), SnapshotError> {
        self.ensure_state();
        let observed = match hash_file_bytes(&target.file)? {
            Some(observed) => observed,
            None => return Ok(()),
        };
        let mut value = observed.sha;
        if let Some(bytes) = &observed.bytes {
            value = Some(if bytes.len() as u64 <= self.options.max_blob_bytes {
                self.ensure_blob(bytes)?
            } else {
                SNAPSHOT_SKIPPED.to_owned()
            });
        }
        if kind == ObserveKind::Before {
            // base 只种真实哈希或 null（哨兵恢复不了内容，不进 base）
            let seedable = match &value {
                None => true,
                Some(sha) => sha != SNAPSHOT_SKIPPED,
            };
            if seedable {
                self.ensure_base()?;
                let missing = !self
                    .base
                    .as_ref()
                    .is_some_and(|base| base.contains_key(&target.path));
                if missing {
                    let base = self.base.as_mut().expect("ensure_base 已填充");
                    base.set_sha(target.path.clone(), value.as_deref());
                    write_json_atomic(&self.options.dir.join("base.json"), &base.to_value())?;
                }
            }
        }
        self.state.set_sha(target.path.clone(), value.as_deref());
        self.persist_state();
        Ok(())
    }

    /// 把当前已知态落盘（`state.json`）；失败只让下一次回滚退化成「基线缺失」警告。
    pub fn persist_state(&self) {
        let _ = write_json_atomic(&self.options.dir.join("state.json"), &self.state.to_value());
    }

    pub fn note_before(&mut self, targets: &[SnapshotTarget]) -> Result<(), SnapshotError> {
        for target in targets {
            self.observe(target, ObserveKind::Before)?;
        }
        Ok(())
    }

    pub fn note_after(&mut self, targets: &[SnapshotTarget]) -> Result<(), SnapshotError> {
        for target in targets {
            self.observe(target, ObserveKind::After)?;
        }
        Ok(())
    }

    /// 落一个检查点索引（= 当前 state 的克隆），返回给 checkpoint entry 引用。
    pub fn checkpoint(
        &mut self,
        checkpoint_id: &str,
    ) -> Result<CheckpointSnapshotRef, SnapshotError> {
        self.ensure_state();
        let files = self.state_snapshot();
        let mut bytes = 0u64;
        for (_, value) in files.iter() {
            if let Value::String(sha) = value {
                if sha != SNAPSHOT_SKIPPED {
                    bytes += self.blob_size(sha);
                }
            }
        }
        let rel_file = format!("index/{checkpoint_id}.json");
        write_json_atomic(&self.options.dir.join(&rel_file), &files.to_value())?;
        self.checkpoint_count += 1;
        if self.options.gc_interval > 0 && self.checkpoint_count % self.options.gc_interval == 0 {
            let keep = self.options.keep_checkpoints;
            let _ = self.gc(Some(keep));
        }
        Ok(CheckpointSnapshotRef {
            owner_id: self.owner_id(),
            file: rel_file,
            count: files.len() as u64,
            bytes,
            cwd: self.options.cwd.clone(),
        })
    }

    /// 重启后内存 state 为空：从 `state.json`（首选）或最新索引播种，只播种一次。
    pub fn ensure_state(&mut self) {
        if self.state_seeded {
            return;
        }
        self.state_seeded = true;
        if !self.state.is_empty() {
            return;
        }
        let persisted = match read_json_file::<SnapshotFiles>(&self.options.dir.join("state.json"))
        {
            Ok(value) => value,
            Err(_) => return,
        };
        if let Some(files) = persisted {
            self.state = files;
            return;
        }
        let Ok(names) = fs::read_dir(self.options.dir.join("index")) else {
            return;
        };
        let mut latest: Option<(PathBuf, f64)> = None;
        for entry in names.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".json") {
                continue;
            }
            let full = entry.path();
            let mtime = fs::metadata(&full)
                .map(|meta| mtime_ms(&meta))
                .unwrap_or(0.0);
            if latest.as_ref().is_none_or(|(_, best)| mtime > *best) {
                latest = Some((full, mtime));
            }
        }
        let Some((file, _)) = latest else {
            return;
        };
        if let Ok(Some(files)) = read_json_file::<SnapshotFiles>(&file) {
            self.state = files;
        }
    }

    /// 当前已知磁盘态（per path）。
    pub fn state_snapshot(&self) -> SnapshotFiles {
        self.state.clone()
    }

    /// 派生/回滚后重建 state：target 的 sha 就是磁盘此刻的内容，无需重新哈希。
    pub fn assign_state(&mut self, files: &SnapshotFiles) {
        for (path, value) in files.iter() {
            let sha = match value {
                Value::String(sha) => Some(sha.as_str()),
                _ => None,
            };
            self.state.set_sha(path.clone(), sha);
        }
    }

    /// 从已知态里移除一个路径（回滚删除该文件后调用，避免残留过期基线）。
    pub fn forget(&mut self, path: &str) {
        self.state.remove(path);
    }

    /// 该路径是否曾被本会话观测过。
    pub fn is_tracked(&self, path: &str) -> bool {
        self.state.contains_key(path)
    }

    /// 读回某个检查点索引；文件不存在（已过期）返回 `None`。
    pub fn read_index_file(&self, rel_file: &str) -> Result<Option<SnapshotFiles>, SnapshotError> {
        if !valid_index_file(rel_file) {
            return Ok(None);
        }
        read_json_file::<SnapshotFiles>(&self.options.dir.join(rel_file))
    }

    pub fn journal_file(&self, name: &str) -> Result<PathBuf, SnapshotError> {
        if !valid_journal_id(name) {
            return Err(SnapshotError::InvalidJournalId);
        }
        Ok(self
            .options
            .dir
            .join("journal")
            .join(format!("{name}.json")))
    }

    /// 清理：索引滑窗（保留最新 keep 个）→ journal（最近 5 个且 ≤7 天）→ blob 引用回收。
    pub fn gc(&mut self, keep_checkpoints: Option<usize>) -> Result<(), SnapshotError> {
        let keep = keep_checkpoints
            .unwrap_or(self.options.keep_checkpoints)
            .max(1);
        self.ensure_base()?;

        // 1) 索引滑窗（按 mtime 倒序保留）
        let mut stats: Vec<(PathBuf, f64)> = Vec::new();
        if let Ok(entries) = fs::read_dir(self.options.dir.join("index")) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.ends_with(".json") {
                    continue;
                }
                let full = entry.path();
                if let Ok(metadata) = fs::metadata(&full) {
                    stats.push((full, mtime_ms(&metadata)));
                }
            }
        }
        stats.sort_by(|left, right| right.1.total_cmp(&left.1));
        let kept: Vec<PathBuf> = stats.iter().take(keep).map(|item| item.0.clone()).collect();
        for (path, _) in stats.iter().skip(keep) {
            remove_force(path)?;
        }

        // 2) journal：保留最近 KEEP_JOURNALS 个且未过期
        let mut journals: Vec<(PathBuf, f64)> = Vec::new();
        if let Ok(entries) = fs::read_dir(self.options.dir.join("journal")) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.ends_with(".json") {
                    continue;
                }
                let full = entry.path();
                let Ok(metadata) = fs::metadata(&full) else {
                    continue;
                };
                let mtime = mtime_ms(&metadata);
                if self.clock.now_ms() as f64 - mtime > JOURNAL_MAX_AGE_MS {
                    let _ = remove_force(&full);
                    continue;
                }
                journals.push((full, mtime));
            }
        }
        journals.sort_by(|left, right| right.1.total_cmp(&left.1));
        let kept_journals: Vec<PathBuf> = journals
            .iter()
            .take(KEEP_JOURNALS)
            .map(|item| item.0.clone())
            .collect();
        for (path, _) in journals.iter().skip(KEEP_JOURNALS) {
            remove_force(path)?;
        }

        // 3) blob 引用回收：base + 保留的索引 + 保留的 journal 里引用的 sha 都是 live
        let mut live: HashSet<String> = HashSet::new();
        if let Some(base) = &self.base {
            live.extend(base.referenced_shas());
        }
        for path in &kept {
            if let Some(files) = read_json_file::<SnapshotFiles>(path)? {
                live.extend(files.referenced_shas());
            }
        }
        for path in &kept_journals {
            if let Some(data) = read_json_file::<JournalProbe>(path)? {
                for entry in data.files {
                    if let Some(before) = entry.before {
                        if before != SNAPSHOT_SKIPPED {
                            live.insert(before);
                        }
                    }
                    if let Some(after) = entry.after {
                        if after != SNAPSHOT_SKIPPED {
                            live.insert(after);
                        }
                    }
                }
            }
        }
        if let Ok(shards) = fs::read_dir(self.options.dir.join("blobs")) {
            for shard in shards.flatten() {
                let Ok(names) = fs::read_dir(shard.path()) else {
                    continue;
                };
                for name in names.flatten() {
                    let name = name.file_name().to_string_lossy().into_owned();
                    if !live.contains(&name) {
                        // Node 的 blobs 回收整段包在 try/catch 里：删不掉就跳过
                        let _ = remove_force(&shard.path().join(&name));
                    }
                }
            }
        }
        Ok(())
    }
}

/// `readJsonFile`：ENOENT → `None`，畸形内容照 Node 一样抛错。
fn read_json_file<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, SnapshotError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    // Node 的 readFile(path,"utf8") 对非法字节序列是替换而不是报错
    let text = String::from_utf8_lossy(&bytes);
    Ok(Some(serde_json::from_str(&text)?))
}

fn write_json_atomic(path: &Path, value: &Value) -> Result<(), SnapshotError> {
    meow_fs::write_json_atomic(path, value, false).map_err(SnapshotError::Io)
}

fn remove_force(path: &Path) -> Result<(), SnapshotError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// `fs.stat().mtimeMs`（与 Node 同一个算式，便于和索引文件排序口径一致）。
fn mtime_ms(metadata: &fs::Metadata) -> f64 {
    metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_secs() as f64 * 1e3 + f64::from(elapsed.subsec_nanos()) / 1e6)
        .unwrap_or(0.0)
}

/// `^index/[A-Za-z0-9_-]+\.json$`
fn valid_index_file(rel_file: &str) -> bool {
    let Some(rest) = rel_file.strip_prefix("index/") else {
        return false;
    };
    let Some(stem) = rest.strip_suffix(".json") else {
        return false;
    };
    !stem.is_empty() && stem.bytes().all(valid_id_byte)
}

/// `^[A-Za-z0-9_-]+$`
fn valid_journal_id(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(valid_id_byte)
}

fn valid_id_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}
