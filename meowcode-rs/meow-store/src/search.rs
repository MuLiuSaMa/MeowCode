//! 全文检索：`searchSessions()` 的 Rust 版（对应 `src/agent/session-search.ts`）。
//!
//! 纯本地子串匹配，零模型调用。只读：Node 端会把重建的影子索引写回
//! `sessions/.search/<file>.json`，这里不写，缓存只在进程内（理由见 summary 模块）；
//! Node 写下来的影子索引命中时直接复用。
//!
//! 偏移一律是 UTF-16 码元：前端的 `slice` / `indexOf` 与 Node 端都按码元计，
//! Rust 字符串是 UTF-8，所以匹配在码元空间里做，只在输出片段时还原成字符串。
//!
//! 已知与 Node 不逐字节相同、且刻意不处理的地方：片段窗口正好把一个代理对切成两半时，
//! Node 输出落单的代理项，这里输出 U+FFFD。

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use meow_protocol::{
    DEFAULT_LIMIT, INDEX_VERSION, MAX_LIMIT, MAX_QUERY_CHARS, OffsetRange, SearchContextMessage,
    SearchResult, SearchRole, SearchSnippet, SessionSearchHit,
};
use serde::Deserialize;

use crate::js;

const SEARCH_DIR: &str = ".search";
const MEMORY_MAX_CHARS: usize = 12_000_000;
/// 进程内缓存的条目上限。Node 端是 200——超出的可以回落到磁盘影子；这里不写影子、
/// 没有磁盘兜底，上限必须容得下全部会话，否则被淘汰的那部分每次检索都要重新解析。
/// 容量真正的闸门是下面的字符数上限。
const MEMORY_MAX_ENTRIES: usize = 5_000;
const DEFAULT_DOC_CHARS: usize = 8_000;
const DEFAULT_SESSION_CHARS: usize = 512_000;
const SNIPPET_RADIUS: usize = 40;
const SNIPPET_MAX_CHARS: usize = 140;
const SNIPPET_MERGE_GAP: usize = 24;
const MAX_WINDOWS_PER_DOC: usize = 2;
const MAX_SNIPPETS_PER_SESSION: usize = 3;
const MAX_POSITIONS_PER_DOC: usize = 200;
const CONTEXT_RADIUS: usize = 2;
const CONTEXT_MAX_MESSAGES: usize = 5;
const CONTEXT_MESSAGE_CHARS: usize = 480;

/// `searchSessions` 的可选项；与 Node 端同名同义。
#[derive(Debug, Clone, Default)]
pub struct SearchOptions {
    /// `None` 或 `Some(0)` 都取默认值 20；超过 50 截到 50。
    pub limit: Option<u32>,
    /// 只在 cwd 与它相同的会话里找。
    pub workspace: Option<String>,
    pub exclude_session_id: Option<String>,
    /// 为前 N 条命中附上前后各 2 条消息的上下文窗口。
    pub hydrate: Option<u32>,
}

/// 一条可检索的消息：JSONL 里 type:"message" 的条目，已扁平化的字符串正文。
/// 影子索引里的 entryId / timestamp 检索用不到，不进内存。
#[derive(Debug, Clone)]
struct SearchDoc {
    /// 与 /session/messages 的 messages 下标严格一致，跳转锚点依赖这一点
    message_index: u32,
    role: SearchRole,
    text: String,
}

#[derive(Debug)]
struct CachedIndex {
    size: u64,
    mtime_ms: f64,
    /// 坏会话文件（解析不出 header）为 None：缓存空文档避免反复读盘，但绝不产生命中
    session_id: Option<String>,
    cwd: String,
    created_at: String,
    title: Option<String>,
    docs: Vec<SearchDoc>,
    truncated_docs: u32,
    /// docs 正文的 UTF-16 码元总数：LRU 的容量口径
    chars: usize,
}

/// 进程内 LRU：命中的挪到队尾，超限淘汰队首。
#[derive(Debug, Default)]
pub(crate) struct SearchCache {
    entries: HashMap<PathBuf, Arc<CachedIndex>>,
    order: VecDeque<PathBuf>,
    chars: usize,
}

impl SearchCache {
    fn get(&mut self, key: &Path) -> Option<Arc<CachedIndex>> {
        let entry = self.entries.get(key)?.clone();
        if let Some(position) = self.order.iter().position(|k| k == key) {
            self.order.remove(position);
        }
        self.order.push_back(key.to_path_buf());
        Some(entry)
    }

    fn forget(&mut self, key: &Path) {
        if let Some(old) = self.entries.remove(key) {
            self.chars -= old.chars;
        }
        if let Some(position) = self.order.iter().position(|k| k == key) {
            self.order.remove(position);
        }
    }

    fn remember(&mut self, key: PathBuf, entry: Arc<CachedIndex>) {
        self.forget(&key);
        self.chars += entry.chars;
        self.order.push_back(key.clone());
        self.entries.insert(key, entry);
        while !self.order.is_empty()
            && (self.order.len() > MEMORY_MAX_ENTRIES || self.chars > MEMORY_MAX_CHARS)
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest) {
                self.chars -= evicted.chars;
            }
        }
    }
}

// ---- 影子索引文件（sessions/.search/<file>.json），只读 ----

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShadowDoc {
    message_index: f64,
    role: SearchRole,
    text: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShadowFile {
    version: u32,
    size: f64,
    mtime_ms: f64,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    title: Option<String>,
    docs: Option<Vec<ShadowDoc>>,
    #[serde(default)]
    truncated_docs: Option<f64>,
}

fn as_count(value: Option<f64>) -> u32 {
    value
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| v as u32)
        .unwrap_or(0)
}

impl CachedIndex {
    #[allow(clippy::too_many_arguments)]
    fn from_shadow(
        size: u64,
        mtime_ms: f64,
        session_id: Option<String>,
        cwd: Option<String>,
        created_at: Option<String>,
        title: Option<String>,
        docs: Vec<ShadowDoc>,
        truncated_docs: u32,
    ) -> Self {
        let docs = docs
            .into_iter()
            .map(|doc| SearchDoc {
                message_index: as_count(Some(doc.message_index)),
                role: doc.role,
                text: doc.text,
            })
            .collect();
        Self::finish(
            size,
            mtime_ms,
            SessionMeta {
                session_id,
                cwd: cwd.unwrap_or_default(),
                created_at: created_at.unwrap_or_default(),
                title,
            },
            docs,
            truncated_docs,
        )
    }

    fn finish(
        size: u64,
        mtime_ms: f64,
        meta: SessionMeta,
        docs: Vec<SearchDoc>,
        truncated_docs: u32,
    ) -> Self {
        let SessionMeta {
            session_id,
            cwd,
            created_at,
            title,
        } = meta;
        let chars = docs.iter().map(|doc| js::utf16_len(&doc.text)).sum();
        Self {
            size,
            mtime_ms,
            session_id,
            cwd,
            created_at,
            title,
            docs,
            truncated_docs,
            chars,
        }
    }
}

/// 会话的身份信息：来自 JSONL 的 header 与最后一条 title 条目。
struct SessionMeta {
    session_id: Option<String>,
    cwd: String,
    created_at: String,
    title: Option<String>,
}

// ---- 从 JSONL 提取文档 ----

/// 文本扁平化：换行、控制字符与连续空白折叠成单空格，首尾不留空白。
/// 折叠在「写入索引时」一次性完成，检索端不再改写文本，保证偏移稳定。
fn flatten_for_search(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for c in text.chars() {
        // 控制字符（含 \r \n \t 与 C0 区）与 JS 空白一律折叠：连续的一段只留一个空格；
        // 首尾不留（对应折叠之后的 trim）
        if (c as u32) < 0x20 || js::is_js_space(c) {
            pending_space = true;
            continue;
        }
        if pending_space {
            if !out.is_empty() {
                out.push(' ');
            }
            pending_space = false;
        }
        out.push(c);
    }
    out
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchHeaderLite {
    #[serde(rename = "type")]
    kind: String,
    id: String,
    cwd: String,
    created_at: String,
}

#[derive(Deserialize)]
struct SearchMessageLite {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    content: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct SearchEntryLite {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    message: Option<SearchMessageLite>,
}

struct Extracted {
    header: Option<SearchHeaderLite>,
    title: Option<String>,
    docs: Vec<SearchDoc>,
    truncated_docs: u32,
}

/// 从 JSONL 行提取可检索文档。
/// 关键约定：`message_index` 按 type:"message" 条目连续自增（tool / system / content 为空的
/// 也占号），与 /session/messages 返回的 messagesForClient 下标严格对齐。
fn extract_docs<'a>(lines: impl Iterator<Item = &'a str>) -> Extracted {
    let mut extracted = Extracted {
        header: None,
        title: None,
        docs: Vec::new(),
        truncated_docs: 0,
    };
    let mut lines = lines;
    // 第 0 行是 header；解析不出 type:"session" 就整份放弃
    let first = lines.next().unwrap_or_default();
    let Ok(header) = serde_json::from_str::<SearchHeaderLite>(first) else {
        return extracted;
    };
    if header.kind != "session" {
        return extracted;
    }
    extracted.header = Some(header);

    let mut message_index: i64 = -1;
    let mut used_chars = 0usize;
    for line in lines {
        if js::is_blank_js(line) {
            continue;
        }
        // 撕裂/坏行静默跳过，与 Node 端 parseSessionSummary 同策略
        let Ok(entry) = serde_json::from_str::<SearchEntryLite>(line) else {
            continue;
        };
        if entry.kind == "title" {
            if let Some(title) = entry.title.filter(|title| !title.is_empty()) {
                extracted.title = Some(title);
            }
            continue;
        }
        if entry.kind != "message" {
            continue;
        }

        // 先自增再过滤：tool / system / content 为空的 message 条目也占号
        message_index += 1;
        let Some(message) = entry.message else {
            continue;
        };
        let role = match message.role.as_deref() {
            Some("user") => SearchRole::User,
            Some("assistant") => SearchRole::Assistant,
            _ => continue,
        };
        let Some(content) = message.content.as_ref().and_then(|value| value.as_str()) else {
            continue;
        };
        if js::is_blank_js(content) {
            continue;
        }
        if used_chars >= DEFAULT_SESSION_CHARS {
            extracted.truncated_docs += 1;
            continue;
        }

        let flat = flatten_for_search(content);
        if flat.is_empty() {
            continue;
        }
        let flat_units = js::utf16_len(&flat);
        let text = truncate_utf16(&flat, DEFAULT_DOC_CHARS);
        if flat_units > DEFAULT_DOC_CHARS {
            extracted.truncated_docs += 1;
        }
        used_chars += js::utf16_len(&text);
        extracted.docs.push(SearchDoc {
            message_index: message_index.max(0) as u32,
            role,
            text,
        });
    }
    extracted
}

// ---- 匹配与片段 ----

/// 一次检索里查询词是不变的，折叠结果先算好。
struct FoldedQuery {
    raw: Vec<u16>,
    folded: Vec<u16>,
    /// `query.toLowerCase()` 没有改变码元长度
    folds_cleanly: bool,
}

impl FoldedQuery {
    fn new(query: &str) -> Self {
        let folded_text = js::to_lower_js(query);
        Self {
            raw: units(query),
            folds_cleanly: js::utf16_len(&folded_text) == js::utf16_len(query),
            folded: units(&folded_text),
        }
    }
}

/// `foldPair`：两边都按小写找；任一侧折叠后长度变了（如土耳其 İ）就整体退回原文，
/// 保证命中偏移相对原文仍然可靠。
fn fold_pair(text: &str, query: &FoldedQuery) -> (Vec<u16>, Vec<u16>) {
    let folded_text = js::to_lower_js(text);
    if js::utf16_len(&folded_text) == js::utf16_len(text) && query.folds_cleanly {
        (units(&folded_text), query.folded.clone())
    } else {
        (units(text), query.raw.clone())
    }
}

fn find_from(haystack: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (from..=haystack.len() - needle.len())
        .find(|&start| &haystack[start..start + needle.len()] == needle)
}

fn units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

fn build_doc_snippets(doc: &SearchDoc, query: &FoldedQuery) -> (Vec<SearchSnippet>, u32) {
    let text_units = units(&doc.text);
    let (haystack, needle) = fold_pair(&doc.text, query);
    let needle = needle.as_slice();
    if needle.is_empty() {
        return (Vec::new(), 0);
    }

    let mut positions: Vec<usize> = Vec::new();
    let mut from = 0usize;
    while positions.len() < MAX_POSITIONS_PER_DOC {
        let Some(found) = find_from(haystack.as_slice(), needle, from) else {
            break;
        };
        positions.push(found);
        from = found + needle.len();
    }
    if positions.is_empty() {
        return (Vec::new(), 0);
    }

    // 相邻命中合并成窗口，重叠或间隔极近的命中共享一个片段
    let text_len = text_units.len();
    let mut windows: Vec<(usize, usize)> = Vec::new();
    for &position in &positions {
        let start = position.saturating_sub(SNIPPET_RADIUS);
        let end = (position + needle.len() + SNIPPET_RADIUS).min(text_len);
        if let Some(last) = windows.last_mut() {
            if position.saturating_sub(last.1) <= SNIPPET_MERGE_GAP {
                last.1 = last.1.max(end);
                continue;
            }
        }
        windows.push((start, end));
    }

    let budget = SNIPPET_MAX_CHARS.max(needle.len() + SNIPPET_RADIUS);
    let mut snippets = Vec::new();
    for &(window_start, window_end) in windows.iter().take(MAX_WINDOWS_PER_DOC) {
        let mut start = window_start;
        let mut end = window_end;
        if end - start > budget {
            let first_match = positions
                .iter()
                .copied()
                .find(|&p| p >= start && p < end)
                .unwrap_or(start);
            start = (first_match as i64 - SNIPPET_RADIUS as i64).max(window_start as i64) as usize;
            end = (start + budget).min(window_end);
            start = (end as i64 - budget as i64).max(window_start as i64) as usize;
        }
        let ranges: Vec<OffsetRange> = positions
            .iter()
            .filter(|&&p| p >= start && p < end)
            .map(|&p| OffsetRange {
                start: u32::try_from(p - start).unwrap_or(u32::MAX),
                end: u32::try_from(p - start + needle.len()).unwrap_or(u32::MAX),
            })
            .collect();
        if ranges.is_empty() {
            continue;
        }
        snippets.push(SearchSnippet {
            text: String::from_utf16_lossy(&text_units[start..end]),
            ranges,
            prefix: start > 0,
            suffix: end < text_len,
            message_index: doc.message_index,
            role: doc.role,
        });
    }
    let matches = u32::try_from(positions.len()).unwrap_or(u32::MAX);
    (snippets, matches)
}

fn match_title(title: Option<&str>, query: &FoldedQuery) -> bool {
    let Some(title) = title else {
        return false;
    };
    let (haystack, needle) = fold_pair(title, query);
    find_from(&haystack, &needle, 0).is_some()
}

fn build_hit_context(
    docs: &[SearchDoc],
    hit: &SessionSearchHit,
) -> Option<Vec<SearchContextMessage>> {
    let anchor = hit.snippets.first()?.message_index;
    let position = docs.iter().position(|doc| doc.message_index == anchor)?;
    let start = position.saturating_sub(CONTEXT_RADIUS);
    let end = (position + CONTEXT_RADIUS + 1).min(docs.len());
    Some(
        docs[start..end]
            .iter()
            .take(CONTEXT_MAX_MESSAGES)
            .map(|doc| {
                let mut text = String::new();
                let mut used = 0usize;
                for c in doc.text.chars() {
                    let next = used + c.len_utf16();
                    if next > CONTEXT_MESSAGE_CHARS {
                        break;
                    }
                    text.push(c);
                    used = next;
                }
                SearchContextMessage {
                    role: doc.role,
                    text,
                    message_index: doc.message_index,
                    matched: (doc.message_index == anchor).then_some(true),
                    truncated: (js::utf16_len(&doc.text) > CONTEXT_MESSAGE_CHARS).then_some(true),
                }
            })
            .collect(),
    )
}

// ---- 主流程 ----

/// 对应 `loadIndexEntry`：进程内缓存 → 磁盘影子 → 重建。返回 (条目, 本次是否重建)。
fn load_index_entry(
    cache: &mut SearchCache,
    dir: &Path,
    name: &str,
    size: u64,
    mtime_ms: f64,
) -> (Option<Arc<CachedIndex>>, bool) {
    let index_path = dir.join(SEARCH_DIR).join(format!("{name}.json"));
    if let Some(cached) = cache
        .get(&index_path)
        .filter(|c| c.size == size && c.mtime_ms == mtime_ms)
    {
        return (Some(cached), false);
    }

    // 磁盘影子命中：version / size / mtimeMs 全部匹配才可信
    if let Ok(bytes) = fs::read(&index_path) {
        if let Ok(shadow) = serde_json::from_slice::<ShadowFile>(&bytes) {
            let ShadowFile {
                version,
                size: shadow_size,
                mtime_ms: shadow_mtime,
                session_id,
                cwd,
                created_at,
                title,
                docs,
                truncated_docs,
            } = shadow;
            if version == INDEX_VERSION && shadow_size == size as f64 && shadow_mtime == mtime_ms {
                if let Some(docs) = docs {
                    let entry = Arc::new(CachedIndex::from_shadow(
                        size,
                        mtime_ms,
                        session_id,
                        cwd,
                        created_at,
                        title,
                        docs,
                        as_count(truncated_docs),
                    ));
                    cache.remember(index_path, entry.clone());
                    return (Some(entry), false);
                }
            }
        }
    }

    // 重建：整文件解析（坏行由 extract_docs 静默跳过）
    let Ok(bytes) = fs::read(dir.join(name)) else {
        return (None, true);
    };
    let content = String::from_utf8_lossy(&bytes);
    let extracted = extract_docs(
        content
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line)),
    );
    let entry = Arc::new(match extracted.header {
        // 坏会话文件：缓存空文档避免反复读盘，但绝不产生命中
        None => CachedIndex::finish(
            size,
            mtime_ms,
            SessionMeta {
                session_id: None,
                cwd: String::new(),
                created_at: String::new(),
                title: None,
            },
            Vec::new(),
            0,
        ),
        Some(header) => CachedIndex::finish(
            size,
            mtime_ms,
            SessionMeta {
                session_id: Some(header.id),
                cwd: header.cwd,
                created_at: header.created_at,
                title: extracted.title,
            },
            extracted.docs,
            extracted.truncated_docs,
        ),
    });
    cache.remember(index_path, entry.clone());
    (Some(entry), true)
}

/// 对应 `searchSessions(sessionsDir, query, options)`。
pub(crate) fn search(
    cache: &mut SearchCache,
    dir: &Path,
    query: &str,
    options: &SearchOptions,
) -> SearchResult {
    let trimmed = truncate_utf16(js::trim_js(query), MAX_QUERY_CHARS);
    let mut result = SearchResult {
        query: trimmed.clone(),
        hits: Vec::new(),
        scanned: 0,
        skipped: 0,
        reindexed: 0,
        truncated: false,
    };
    if trimmed.is_empty() {
        return result;
    }
    let Ok(read) = fs::read_dir(dir) else {
        return result;
    };

    let mut reindexed = 0u32;
    let mut loaded: Vec<(String, Option<Arc<CachedIndex>>)> = Vec::new();
    for entry in read.filter_map(|entry| entry.ok()) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.ends_with(".jsonl") {
            continue;
        }
        let Ok(metadata) = fs::metadata(dir.join(&name)) else {
            continue;
        };
        let Some(mtime_ms) = js::mtime_ms(&metadata) else {
            continue;
        };
        let (index, rebuilt) = load_index_entry(cache, dir, &name, metadata.len(), mtime_ms);
        if rebuilt {
            reindexed += 1;
        }
        loaded.push((name, index));
    }
    result.scanned = u32::try_from(loaded.len()).unwrap_or(u32::MAX);
    result.reindexed = reindexed;

    let limit = match options.limit {
        Some(value) if value > 0 => (value as usize).min(MAX_LIMIT),
        _ => DEFAULT_LIMIT,
    };
    let workspace = options
        .workspace
        .as_deref()
        .map(js::trim_js)
        .filter(|w| !w.is_empty());
    let exclude_session_id = options
        .exclude_session_id
        .as_deref()
        .map(js::trim_js)
        .filter(|id| !id.is_empty());
    let hydrate = options.hydrate.unwrap_or(0);

    let query = FoldedQuery::new(&trimmed);

    let mut hits: Vec<SessionSearchHit> = Vec::new();
    let mut docs_by_session: HashMap<String, Arc<CachedIndex>> = HashMap::new();
    for (name, index) in loaded {
        // 坏会话文件与读失败的都算跳过
        let Some(index) = index.filter(|index| index.session_id.is_some()) else {
            result.skipped += 1;
            continue;
        };
        let Some(session_id) = index.session_id.as_deref() else {
            unreachable!("checked above")
        };
        if exclude_session_id == Some(session_id) {
            continue;
        }
        if let Some(workspace) = workspace {
            if !js::same_path(&index.cwd, workspace) {
                continue;
            }
        }
        if index.truncated_docs > 0 {
            result.truncated = true;
        }

        let title_match = match_title(index.title.as_deref(), &query);
        let mut total_matches = 0u32;
        let mut snippets: Vec<SearchSnippet> = Vec::new();
        for doc in &index.docs {
            let (built, matches) = build_doc_snippets(doc, &query);
            total_matches = total_matches.saturating_add(matches);
            for snippet in built {
                if snippets.len() >= MAX_SNIPPETS_PER_SESSION {
                    break;
                }
                snippets.push(snippet);
            }
            if snippets.len() >= MAX_SNIPPETS_PER_SESSION {
                break;
            }
        }
        if !title_match && snippets.is_empty() {
            continue;
        }

        hits.push(SessionSearchHit {
            session_id: session_id.to_owned(),
            file_path: dir.join(&name).to_string_lossy().into_owned(),
            title: index.title.clone(),
            cwd: index.cwd.clone(),
            created_at: index.created_at.clone(),
            title_match,
            total_matches,
            snippets,
            context: None,
        });
        docs_by_session.insert(session_id.to_owned(), index.clone());
    }

    // 稳定排序：标题命中优先，其次命中数多的，再次创建时间新的，最后路径
    hits.sort_by(|a, b| {
        b.title_match
            .cmp(&a.title_match)
            .then_with(|| b.total_matches.cmp(&a.total_matches))
            .then_with(|| b.created_at.cmp(&a.created_at))
            .then_with(|| a.file_path.cmp(&b.file_path))
    });

    hits.truncate(limit);
    if hydrate > 0 {
        for hit in hits.iter_mut().take(hydrate as usize) {
            if let Some(index) = docs_by_session.get(&hit.session_id) {
                hit.context = build_hit_context(&index.docs, hit);
            }
        }
    }
    result.hits = hits;
    result
}

/// `String.prototype.slice(0, max)` 的码元版：不把代理对切成两半。
fn truncate_utf16(text: &str, max: usize) -> String {
    if js::utf16_len(text) <= max {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut used = 0usize;
    for c in text.chars() {
        let next = used + c.len_utf16();
        if next > max {
            break;
        }
        out.push(c);
        used = next;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(id: &str, cwd: &str, created_at: &str) -> String {
        format!(
            "{{\"type\":\"session\",\"version\":1,\"id\":\"{id}\",\"cwd\":\"{cwd}\",\"createdAt\":\"{created_at}\"}}"
        )
    }

    fn message(role: &str, content: &serde_json::Value) -> String {
        serde_json::json!({
            "type": "message",
            "id": "m",
            "timestamp": "2026-01-01T00:00:00.000Z",
            "message": { "role": role, "content": content },
        })
        .to_string()
    }

    fn text(value: &str) -> serde_json::Value {
        serde_json::Value::String(value.to_owned())
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meow-search-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_session(dir: &Path, name: &str, lines: &[String]) {
        let mut content = lines.join("\n");
        content.push('\n');
        fs::write(dir.join(name), content).unwrap();
    }

    fn run(dir: &Path, query: &str, options: &SearchOptions) -> SearchResult {
        search(&mut SearchCache::default(), dir, query, options)
    }

    #[test]
    fn flatten_collapses_control_characters_and_unicode_whitespace() {
        assert_eq!(flatten_for_search("  a\r\nb\t\t c\u{3000}d "), "a b c d");
        assert_eq!(flatten_for_search("\u{0}\u{1F}x"), "x");
        assert_eq!(flatten_for_search("   "), "");
    }

    #[test]
    fn every_message_occupies_an_index_but_only_user_and_assistant_text_is_indexed() {
        let lines = [
            header("s", "D:/w", "2026-01-01T00:00:00.000Z"),
            message("tool", &text("tool output")),
            message("user", &text("Hello world")),
            // content 是数组（分块）：不是字符串，不进索引，但占号
            message(
                "assistant",
                &serde_json::json!([{ "type": "text", "text": "chunk" }]),
            ),
            message("system", &text("system note")),
            message("user", &text("   ")),
            r#"{"type":"title","id":"t1","title":"First"}"#.to_owned(),
            r#"{"type":"title","id":"t2","title":"Second"}"#.to_owned(),
            message("assistant", &text("Again")),
        ];
        let extracted = extract_docs(lines.iter().map(String::as_str));
        assert_eq!(extracted.title.as_deref(), Some("Second"));
        let indexed: Vec<(u32, SearchRole)> = extracted
            .docs
            .iter()
            .map(|doc| (doc.message_index, doc.role))
            .collect();
        assert_eq!(indexed, [(1, SearchRole::User), (5, SearchRole::Assistant)]);
        assert_eq!(extracted.truncated_docs, 0);
    }

    #[test]
    fn a_broken_header_is_not_indexed_at_all() {
        let lines = [
            "garbage".to_owned(),
            message("user", &text("Hello")).to_owned(),
        ];
        let extracted = extract_docs(lines.iter().map(String::as_str));
        assert!(extracted.header.is_none());
        assert!(extracted.docs.is_empty());
    }

    #[test]
    fn snippets_use_utf16_offsets_and_merge_nearby_hits() {
        // 😀 占两个码元：第一个 NEEDLE 在码元 3，第二个在 16；间隔 7 不超过合并阈值，共用一个片段
        let doc = SearchDoc {
            message_index: 4,
            role: SearchRole::User,
            text: "x😀NEEDLE short NEEDLE tail".to_owned(),
        };
        let (snippets, matches) = build_doc_snippets(&doc, &FoldedQuery::new("needle"));
        assert_eq!(matches, 2);
        assert_eq!(snippets.len(), 1);
        let snippet = &snippets[0];
        assert_eq!(snippet.text, doc.text);
        assert_eq!(snippet.ranges.len(), 2);
        assert_eq!((snippet.ranges[0].start, snippet.ranges[0].end), (3, 9));
        assert_eq!((snippet.ranges[1].start, snippet.ranges[1].end), (16, 22));
        assert!(!snippet.prefix && !snippet.suffix);
    }

    #[test]
    fn far_apart_hits_get_separate_windows_and_at_most_two_per_doc() {
        let mut content = String::new();
        // 四处命中彼此相隔约 100 个字符：超过合并阈值，但每个文档最多两个片段
        for _ in 0..3 {
            content.push_str("needle ");
            content.push_str(&"z".repeat(94));
        }
        content.push_str("needle");
        let doc = SearchDoc {
            message_index: 0,
            role: SearchRole::Assistant,
            text: content,
        };
        let (snippets, matches) = build_doc_snippets(&doc, &FoldedQuery::new("NEEDLE"));
        assert_eq!(matches, 4);
        assert_eq!(snippets.len(), MAX_WINDOWS_PER_DOC);
        let budget = SNIPPET_MAX_CHARS.max(6 + SNIPPET_RADIUS);
        for snippet in &snippets {
            assert!(js::utf16_len(&snippet.text) <= budget);
            assert!(!snippet.ranges.is_empty());
        }
        // 第一个窗口从原文开头起，第二个窗口包着码元 100 处的命中
        assert!(!snippets[0].prefix && snippets[0].suffix);
        assert_eq!(
            (snippets[1].ranges[0].start, snippets[1].ranges[0].end),
            (40, 46)
        );
    }

    #[test]
    fn folding_that_changes_length_falls_back_to_the_raw_text() {
        // İ 折叠后多一个码元：查询整体退回原文匹配，大小写不再不敏感
        let doc = SearchDoc {
            message_index: 0,
            role: SearchRole::User,
            text: "İstanbul and istanbul".to_owned(),
        };
        let (snippets, matches) = build_doc_snippets(&doc, &FoldedQuery::new("istanbul"));
        assert_eq!(matches, 1);
        assert_eq!(snippets[0].ranges[0].start, 13);
        // 希腊词尾 sigma：JS 的 toLowerCase 会折成 ς，两边一致所以仍能命中
        let doc = SearchDoc {
            message_index: 0,
            role: SearchRole::User,
            text: "ΟΔΟΣ".to_owned(),
        };
        let (_, matches) = build_doc_snippets(&doc, &FoldedQuery::new("οδος"));
        assert_eq!(matches, 1);
    }

    #[test]
    fn ranks_title_matches_first_then_more_matches_then_newest() {
        let dir = temp_dir("rank");
        write_session(
            &dir,
            "plain.jsonl",
            &[
                header("plain", "D:/w", "2026-01-01T00:00:00.000Z"),
                message("user", &text("needle once")),
            ],
        );
        write_session(
            &dir,
            "titled.jsonl",
            &[
                header("titled", "D:/w", "2026-01-02T00:00:00.000Z"),
                r#"{"type":"title","id":"t","title":"Needle notes"}"#.to_owned(),
            ],
        );
        write_session(
            &dir,
            "many.jsonl",
            &[
                header("many", "D:/w", "2026-01-03T00:00:00.000Z"),
                message("user", &text("needle needle")),
                message("assistant", &text("needle")),
            ],
        );
        write_session(
            &dir,
            "unrelated.jsonl",
            &[
                header("unrelated", "D:/w", "2026-01-04T00:00:00.000Z"),
                message("user", &text("nothing to see")),
            ],
        );

        let found = run(&dir, "needle", &SearchOptions::default());
        let ids: Vec<&str> = found
            .hits
            .iter()
            .map(|hit| hit.session_id.as_str())
            .collect();
        assert_eq!(ids, ["titled", "many", "plain"]);
        assert!(found.hits[0].title_match);
        assert_eq!(found.hits[1].total_matches, 3);
        assert_eq!(found.hits[1].snippets.len(), 2);
        assert_eq!(
            (
                found.scanned,
                found.skipped,
                found.reindexed,
                found.truncated
            ),
            (4, 0, 4, false)
        );
        assert_eq!(found.query, "needle");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn counts_unparseable_sessions_as_skipped_and_caches_rebuilds_in_memory() {
        let dir = temp_dir("skipped");
        fs::write(dir.join("broken.jsonl"), "{\"type\":\"nope\"}\n").unwrap();
        write_session(
            &dir,
            "fine.jsonl",
            &[
                header("fine", "D:/w", "2026-01-01T00:00:00.000Z"),
                message("user", &text("needle")),
            ],
        );
        // 第一次：两份都重建；第二次同一个缓存：命中内存，不再重建
        let mut cache = SearchCache::default();
        let found = search(&mut cache, &dir, "needle", &SearchOptions::default());
        assert_eq!((found.scanned, found.skipped, found.reindexed), (2, 1, 2));
        assert_eq!(found.hits.len(), 1);
        let again = search(&mut cache, &dir, "needle", &SearchOptions::default());
        assert_eq!((again.skipped, again.reindexed), (1, 0));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_truncated_document_flags_the_session_even_without_hits() {
        let dir = temp_dir("truncated");
        // 9000 个字符：needle 落在 8000 的截断线之后，进不了索引
        let long = format!("{}needle{}", "a".repeat(8_100), "b".repeat(900));
        write_session(
            &dir,
            "long.jsonl",
            &[
                header("long", "D:/w", "2026-01-01T00:00:00.000Z"),
                message("user", &text(&long)),
            ],
        );
        let found = run(&dir, "needle", &SearchOptions::default());
        assert!(found.hits.is_empty());
        assert!(found.truncated);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_filter_limit_and_blank_query_follow_the_node_rules() {
        let dir = temp_dir("options");
        write_session(
            &dir,
            "a.jsonl",
            &[
                header("a", "D:/Alpha", "2026-01-01T00:00:00.000Z"),
                message("user", &text("needle")),
            ],
        );
        write_session(
            &dir,
            "b.jsonl",
            &[
                header("b", "D:/beta", "2026-01-02T00:00:00.000Z"),
                message("user", &text("needle")),
            ],
        );
        let scoped = run(
            &dir,
            "needle",
            &SearchOptions {
                workspace: Some("d:/ALPHA".to_owned()),
                ..SearchOptions::default()
            },
        );
        assert_eq!(scoped.hits.len(), 1);
        assert_eq!(scoped.hits[0].session_id, "a");

        let one = run(
            &dir,
            "needle",
            &SearchOptions {
                limit: Some(1),
                ..SearchOptions::default()
            },
        );
        assert_eq!(one.hits.len(), 1);
        // limit = 0 与缺省一样取默认值
        let zero = run(
            &dir,
            "needle",
            &SearchOptions {
                limit: Some(0),
                ..SearchOptions::default()
            },
        );
        assert_eq!(zero.hits.len(), 2);

        let blank = run(&dir, "   ", &SearchOptions::default());
        assert_eq!(
            (blank.query.as_str(), blank.scanned, blank.hits.len()),
            ("", 0, 0)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_shadow_index_written_by_node_is_reused_without_reindexing() {
        let dir = temp_dir("shadow");
        write_session(
            &dir,
            "a.jsonl",
            &[
                header("a", "D:/w", "2026-01-01T00:00:00.000Z"),
                message("user", &text("needle in a")),
            ],
        );
        let first = run(&dir, "needle", &SearchOptions::default());
        assert_eq!(first.reindexed, 1);

        // 模拟 Node 写下的影子索引：version / size / mtimeMs 与磁盘一致
        let metadata = fs::metadata(dir.join("a.jsonl")).unwrap();
        fs::create_dir_all(dir.join(SEARCH_DIR)).unwrap();
        let shadow = serde_json::json!({
            "version": INDEX_VERSION,
            "size": metadata.len(),
            "mtimeMs": js::mtime_ms(&metadata).unwrap(),
            "sessionId": "a",
            "cwd": "D:/w",
            "createdAt": "2026-01-01T00:00:00.000Z",
            "title": null,
            "docs": [{ "messageIndex": 0, "role": "user", "text": "needle in a" }],
            "truncatedDocs": 0,
        });
        fs::write(
            dir.join(SEARCH_DIR).join("a.jsonl.json"),
            shadow.to_string(),
        )
        .unwrap();

        let reused = run(&dir, "needle", &SearchOptions::default());
        assert_eq!(reused.reindexed, 0);
        assert_eq!(reused.hits, first.hits);

        // 影子过期（size 对不上）就重建
        let stale_shadow =
            serde_json::json!({ "version": INDEX_VERSION, "size": 1, "mtimeMs": 0.0, "docs": [] });
        fs::write(
            dir.join(SEARCH_DIR).join("a.jsonl.json"),
            stale_shadow.to_string(),
        )
        .unwrap();
        let stale = run(&dir, "needle", &SearchOptions::default());
        assert_eq!(stale.reindexed, 1);
        assert_eq!(stale.hits.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_session_stays_cached_even_when_there_are_more_than_node_would_keep() {
        let dir = temp_dir("many");
        for index in 0..260 {
            write_session(
                &dir,
                &format!("s{index:04}.jsonl"),
                &[
                    header(&format!("s{index}"), "D:/w", "2026-01-01T00:00:00.000Z"),
                    message("user", &text("needle")),
                ],
            );
        }
        let mut cache = SearchCache::default();
        let first = search(&mut cache, &dir, "needle", &SearchOptions::default());
        assert_eq!(first.reindexed, 260);
        // 没有磁盘影子可回落：第二次必须全部命中内存
        let second = search(&mut cache, &dir, "needle", &SearchOptions::default());
        assert_eq!(second.reindexed, 0);
        assert_eq!(second.hits.len(), DEFAULT_LIMIT);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hydrate_attaches_the_context_window_to_the_first_hits() {
        let dir = temp_dir("hydrate");
        write_session(
            &dir,
            "a.jsonl",
            &[
                header("a", "D:/w", "2026-01-01T00:00:00.000Z"),
                message("user", &text("before")),
                message("assistant", &text("the needle")),
                message("user", &text("after")),
            ],
        );
        let found = run(
            &dir,
            "needle",
            &SearchOptions {
                hydrate: Some(1),
                ..SearchOptions::default()
            },
        );
        let context = found.hits[0].context.as_ref().unwrap();
        assert_eq!(context.len(), 3);
        assert_eq!(context[1].message_index, 1);
        assert_eq!(context[1].matched, Some(true));
        assert_eq!(context[0].matched, None);
        let _ = fs::remove_dir_all(&dir);
    }
}
