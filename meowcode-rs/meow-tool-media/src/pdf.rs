//! PDF 文本抽取（对齐 `src/agent/pdf.ts`）。
//!
//! 为什么不用服务商原生 document：Anthropic 按页计 1.5–3k token，本地抽文本层便宜两个
//! 数量级；只有**扫描件**（几乎没有文本层）才回退到原文件上传。
//!
//! ## 移植边界（重要）
//!
//! Node 的 `defaultLoader` 依赖 **pdfjs-dist**（`pdfjs-dist/legacy/build/pdf.mjs`）。
//! Rust 侧没有等价实现 —— 文本层的抽取顺序、`hasEOL` 语义、字体与求值相关的初始化口径
//! 都没有可逐字节复刻的对应物，因此这里**刻意不提供默认 loader**：`read_pdf_text` 必须由
//! 调用方注入 [`PdfLoader`]。契约测试用「Node 侧 pdfjs 抽出来的页文本」做 loader
//! （`expected.json` 的 `pdf.assets`），录制器还会自检这份页文本喂回去必须得到与默认 loader
//! 完全相同的结果，所以除了 pdfjs 本身，其余口径都是逐字节契约。

use std::path::Path;

use base64::Engine;
use serde_json::{Map, Value, json};

use crate::js::{
    js_number, math_max, math_min, number_to_string, string_to_number, to_fixed, trim_js, utf16_len,
};
use crate::sha256::sha256_hex;

/// 单次最多抽多少页。
pub const MAX_PDF_PAGES: usize = 20;
/// 单次输出 token 预算（与工具输出口径一致）。
pub const PDF_TOKENS_PER_CALL: f64 = 4_000.0;
/// 单页 token 上限：超长页按页截断，保其余页。
pub const PDF_TOKENS_PER_PAGE: f64 = 1_200.0;
/// 扫描件判据：抽到的页平均字符数低于这个值，就认为没有可用文本层。
pub const SCANNED_CHARS_PER_PAGE: f64 = 50.0;
/// 单页少于这个字符数视为空页（页眉 / 页码噪声），直接跳过。
const EMPTY_PAGE_CHARS: usize = 20;
/// 文件体积上限：再大就不适合整份读进内存解析了。
pub const MAX_PDF_BYTES: f64 = 64.0 * 1024.0 * 1024.0;
/// `Number.MAX_SAFE_INTEGER`：预解析页范围时用它当「总页数未知」。
const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

#[derive(Debug, Clone, PartialEq)]
pub struct PdfPage {
    pub page: f64,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PdfStats {
    /// 文档总页数。
    pub pages: f64,
    /// 本次抽取到的字符总数。
    pub chars: f64,
    /// 抽到的页里有多少页几乎没内容。
    pub empty_pages: f64,
    /// 参与统计的页数（空页也算）。
    pub counted_pages: f64,
}

impl PdfStats {
    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("pages".to_owned(), js_number(self.pages));
        map.insert("chars".to_owned(), js_number(self.chars));
        map.insert("emptyPages".to_owned(), js_number(self.empty_pages));
        map.insert("countedPages".to_owned(), js_number(self.counted_pages));
        Value::Object(map)
    }
}

/// `PdfTextResult`：失败时只有 `ok / output / scanned`。
#[derive(Debug, Clone, PartialEq)]
pub struct PdfTextResult {
    pub ok: bool,
    pub output: String,
    pub scanned: bool,
    pub stats: Option<PdfStats>,
    pub cached: Option<bool>,
}

impl PdfTextResult {
    fn failure(output: String) -> Self {
        Self {
            ok: false,
            output,
            scanned: false,
            stats: None,
            cached: None,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("ok".to_owned(), json!(self.ok));
        map.insert("output".to_owned(), json!(self.output));
        map.insert("scanned".to_owned(), json!(self.scanned));
        if let Some(stats) = &self.stats {
            map.insert("stats".to_owned(), stats.to_value());
        }
        if let Some(cached) = self.cached {
            map.insert("cached".to_owned(), json!(cached));
        }
        Value::Object(map)
    }
}

/// 最小文档抽象：隔离 loader 的类型（对应 Node 的 `PdfDocumentLike`）。
pub trait PdfDocumentLike {
    fn page_count(&self) -> usize;
    /// 1-based 页号；返回该页的纯文本。`Err` 表示单页解析失败。
    fn page_text(&self, page: usize) -> Result<String, String>;
}

/// loader：把整份字节变成可按页取文本的文档（对应 Node 的 `PdfLoader`）。
pub trait PdfLoader {
    fn load(&self, data: &[u8]) -> Result<Box<dyn PdfDocumentLike>, String>;
}

/// 扫描件判据：平均每页字符数低于阈值。
pub fn is_scanned(stats: &PdfStats) -> bool {
    if stats.counted_pages <= 0.0 {
        return true;
    }
    stats.chars / stats.counted_pages < SCANNED_CHARS_PER_PAGE
}

/// 解析页范围表达式：`"1-5"` / `"3"` / `"1-3,7"`。
///
/// 未给时取前 `MAX_PDF_PAGES` 页；超出文档末尾的页号静默丢弃（用户不可能知道总页数）。
/// `cap` 是本条表达式允许的页数上限 —— 缓存键的预解析要先放宽容纳 `"1-30"`，
/// 真正抽取时再按 `MAX_PDF_PAGES` 卡一次。注意报错文案里的上限永远是 `MAX_PDF_PAGES`。
pub fn parse_page_range(
    spec: Option<&str>,
    total_pages: f64,
    cap: Option<f64>,
) -> Result<Vec<f64>, String> {
    let limit = math_max(1.0, total_pages);
    let cap = cap.unwrap_or(MAX_PDF_PAGES as f64);
    let raw = trim_js(spec.unwrap_or(""));
    if raw.is_empty() {
        let end = math_min(limit, math_min(cap, MAX_PDF_PAGES as f64));
        let mut pages = Vec::new();
        let mut page = 1.0f64;
        while page <= end {
            pages.push(page);
            page += 1.0;
        }
        return Ok(pages);
    }

    let mut pages: Vec<f64> = Vec::new();
    let mut seen: std::collections::HashSet<u64> = std::collections::HashSet::new();
    for token in raw.split(',') {
        let part = trim_js(token);
        if part.is_empty() {
            continue;
        }
        let Some((start, end)) = match_page_range(part) else {
            return Err(format!(
                "invalid page range \"{part}\" (use \"1-5\", \"3\" or \"1-3,7\")"
            ));
        };
        let end = end.unwrap_or(start);
        if start < 1.0 || end < start {
            return Err(format!("invalid page range \"{part}\""));
        }
        let mut page = start;
        let stop = math_min(end, limit);
        while page <= stop {
            if seen.insert(page.to_bits()) {
                pages.push(page);
            }
            if seen.len() > cap as usize {
                return Err(format!("at most {MAX_PDF_PAGES} pages per read"));
            }
            page += 1.0;
        }
    }
    if pages.is_empty() {
        return Err(format!(
            "no page in \"{raw}\" exists (document has {})",
            number_to_string(limit)
        ));
    }
    pages.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
    Ok(pages)
}

/// `/^(\d+)(?:\s*-\s*(\d+))?$/`（JS 的 `\d` 只认 ASCII，`\s` 用 JS 空白集）。
fn match_page_range(part: &str) -> Option<(f64, Option<f64>)> {
    let chars: Vec<char> = part.chars().collect();
    let mut index = 0usize;
    let mut start_digits = String::new();
    while index < chars.len() && chars[index].is_ascii_digit() {
        start_digits.push(chars[index]);
        index += 1;
    }
    if start_digits.is_empty() {
        return None;
    }
    let after_digits = index;
    let mut cursor = index;
    while cursor < chars.len() && meow_store::js::is_js_space(chars[cursor]) {
        cursor += 1;
    }
    if cursor < chars.len() && chars[cursor] == '-' {
        cursor += 1;
        while cursor < chars.len() && meow_store::js::is_js_space(chars[cursor]) {
            cursor += 1;
        }
        let mut end_digits = String::new();
        while cursor < chars.len() && chars[cursor].is_ascii_digit() {
            end_digits.push(chars[cursor]);
            cursor += 1;
        }
        if end_digits.is_empty() || cursor != chars.len() {
            return None;
        }
        return Some((
            string_to_number(&start_digits),
            Some(string_to_number(&end_digits)),
        ));
    }
    if after_digits != chars.len() {
        return None;
    }
    Some((string_to_number(&start_digits), None))
}

/// `renderPdfText` 的入参。
pub struct RenderInput<'a> {
    pub name: &'a str,
    pub stats: &'a PdfStats,
    pub requested: &'a [f64],
    pub pages: &'a [PdfPage],
    pub budget: Option<f64>,
    pub page_budget: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RenderOutput {
    pub text: String,
    pub truncated_pages: usize,
    pub omitted_pages: usize,
}

/// 渲染成给模型的文本：`[page N]` 分段 + 头部总览行 + 尾部续读提示。
///
/// 页序按请求顺序输出（`1-3,7` 就是 1,2,3,7），不重排成全文顺序 —— 用户要的就是这个子集。
pub fn render_pdf_text(input: &RenderInput<'_>) -> RenderOutput {
    let budget = input.budget.unwrap_or(PDF_TOKENS_PER_CALL);
    let page_budget = input.page_budget.unwrap_or(PDF_TOKENS_PER_PAGE);
    let mut shown: Vec<String> = Vec::new();
    let mut used = 0.0f64;
    let mut truncated_pages = 0usize;
    let mut omitted_pages = 0usize;

    for page in input.pages {
        let text = trim_js(&page.text);
        if text.is_empty() {
            // 空页只留一行标记：让模型知道这一页确实没有文本，而不是被吞掉
            let line = format!(
                "[page {}] (no extractable text)",
                number_to_string(page.page)
            );
            let cost = meow_context::estimate::estimate_tokens(&line, None);
            if used + cost > budget {
                omitted_pages += 1;
                continue;
            }
            shown.push(line);
            used += cost;
            continue;
        }
        let head = format!("[page {}]", number_to_string(page.page));
        let head_tokens = meow_context::estimate::estimate_tokens(&head, None);
        let text_tokens = meow_context::estimate::estimate_tokens(text, None);
        if used + head_tokens + text_tokens > budget {
            let room = budget - used - head_tokens - 20.0;
            if room <= 80.0 {
                omitted_pages += 1;
                continue;
            }
            let kept =
                meow_context::tool_budget::slice_head_to_tokens(text, math_min(room, page_budget));
            shown.push(format!(
                "{head}\n{kept}\n... [page truncated by output budget]"
            ));
            used = budget;
            truncated_pages += 1;
            continue;
        }
        if text_tokens > page_budget {
            let kept = meow_context::tool_budget::slice_head_to_tokens(text, page_budget);
            shown.push(format!(
                "{head}\n{kept}\n... [page truncated at {} tokens]",
                number_to_string(page_budget)
            ));
            used += head_tokens + page_budget;
            truncated_pages += 1;
            continue;
        }
        shown.push(format!("{head}\n{text}"));
        used += head_tokens + text_tokens;
    }

    let requested: Vec<f64> = if input.requested.is_empty() {
        input.pages.iter().map(|page| page.page).collect()
    } else {
        input.requested.to_vec()
    };
    let first = requested.first().copied().unwrap_or(1.0);
    let last = requested.last().copied().unwrap_or(first);
    let head_line = if input.stats.pages != 0.0 && !input.stats.pages.is_nan() {
        format!(
            "PDF: {} ({} pages, {} chars extracted from here, showing {}-{})",
            input.name,
            number_to_string(input.stats.pages),
            number_to_string(input.stats.chars),
            number_to_string(first),
            number_to_string(last)
        )
    } else {
        format!("PDF: {}", input.name)
    };

    let mut notes: Vec<String> = Vec::new();
    if last < input.stats.pages {
        notes.push(format!(
            "... [{} more pages; call read_file again with pages=\"{}-{}\" to continue]",
            number_to_string(input.stats.pages - last),
            number_to_string(last + 1.0),
            number_to_string(math_min(input.stats.pages, last + MAX_PDF_PAGES as f64))
        ));
    }
    if omitted_pages > 0 {
        notes.push(format!(
            "... [{omitted_pages} page(s) omitted: output budget exhausted]"
        ));
    }

    let mut parts = vec![head_line];
    parts.extend(shown);
    parts.extend(notes);
    RenderOutput {
        text: parts.join("\n"),
        truncated_pages,
        omitted_pages,
    }
}

/// `readPdfText` 的入参。
pub struct ReadPdfOptions<'a> {
    pub file: &'a str,
    pub name: &'a str,
    pub pages: Option<&'a str>,
    /// 缓存根（通常是工作区）；缺省不落缓存。
    pub workspace: Option<&'a str>,
    /// 跳过真实文件读取（测试注入 / 调用方已有字节）。
    pub data: Option<&'a [u8]>,
}

/// Node 的 `fs` 报错文案：`ENOENT: no such file or directory, stat '<path>'`。
fn node_fs_error_message(syscall: &str, path: &str, error: &std::io::Error) -> String {
    let (code, text) = match error.kind() {
        std::io::ErrorKind::NotFound => ("ENOENT", "no such file or directory"),
        std::io::ErrorKind::PermissionDenied => ("EACCES", "permission denied"),
        _ => return format!("{error}"),
    };
    format!("{code}: {text}, {syscall} '{path}'")
}

/// 读一个 PDF 的文本层。`pages` 是用户 / 模型给的页范围表达式；
/// 缓存键 = sha256 + 首末页，同一个文件的同一段页第二次读会直接命中。
pub fn read_pdf_text(options: &ReadPdfOptions<'_>, loader: &dyn PdfLoader) -> PdfTextResult {
    let style = crate::nodepath::PathStyle::native();
    let sha;
    let data: Vec<u8>;
    match options.data {
        Some(bytes) => {
            sha = sha256_hex(bytes);
            data = bytes.to_vec();
        }
        None => {
            let metadata = match std::fs::metadata(options.file) {
                Ok(metadata) => metadata,
                Err(error) => {
                    return PdfTextResult::failure(format!(
                        "Could not read {}: {}",
                        options.name,
                        node_fs_error_message("stat", options.file, &error)
                    ));
                }
            };
            if !metadata.is_file() {
                return PdfTextResult::failure(format!("File not found: {}", options.name));
            }
            let size = metadata.len() as f64;
            if size > MAX_PDF_BYTES {
                return PdfTextResult::failure(format!(
                    "PDF {} is {}MB, above the {}MB limit for text extraction. Read a page range with a PDF tool instead.",
                    options.name,
                    to_fixed(size / (1024.0 * 1024.0), 1),
                    number_to_string(MAX_PDF_BYTES / (1024.0 * 1024.0))
                ));
            }
            let bytes = match std::fs::read(options.file) {
                Ok(bytes) => bytes,
                Err(error) => {
                    return PdfTextResult::failure(format!(
                        "Could not read {}: {}",
                        options.name,
                        node_fs_error_message("open", options.file, &error)
                    ));
                }
            };
            sha = sha256_hex(&bytes);
            data = bytes;
        }
    }

    // 先用「请求范围」算缓存键；未给范围时按默认前 N 页（pageCount 未知也能算）。
    // 预解析放宽页数上限：此时还不知道总页数，pages="1-30" 可能只是 5 页的文档。
    let preliminary = match parse_page_range(options.pages, MAX_SAFE_INTEGER, Some(10_000.0)) {
        Ok(pages) => pages,
        Err(error) => return PdfTextResult::failure(error),
    };

    let directory = options.workspace.map(pdf_cache_dir);
    let cache_path = directory.as_ref().map(|directory| {
        let first = preliminary.first().copied().unwrap_or(1.0);
        let last = preliminary.last().copied().unwrap_or(1.0);
        crate::nodepath::join(
            style,
            &[
                directory,
                &format!(
                    "{sha}-{}-{}.json",
                    number_to_string(first),
                    number_to_string(last)
                ),
            ],
        )
    });

    let mut entry: Option<CacheEntry> = match &cache_path {
        // readJsonFile：ENOENT 回 undefined，内容畸形抛错 —— 两者都被 `.catch(() => undefined)` 吞掉
        Some(path) => read_cache_entry(path),
        None => None,
    };
    if entry
        .as_ref()
        .is_some_and(|entry| entry.version != json!(1))
    {
        entry = None;
    }

    let mut page_count = entry.as_ref().map(|entry| entry.page_count).unwrap_or(0.0);
    let mut pages = entry
        .as_ref()
        .map(|entry| entry.pages.clone())
        .unwrap_or_default();
    let cached = entry.is_some();

    if entry.is_none() {
        let document = match loader.load(&data) {
            Ok(document) => document,
            Err(message) => {
                return PdfTextResult::failure(format!(
                    "Could not parse {} as PDF: {message}",
                    options.name
                ));
            }
        };
        page_count = document.page_count() as f64;
        let resolved = match parse_page_range(options.pages, page_count, None) {
            Ok(pages) => pages,
            Err(error) => return PdfTextResult::failure(error),
        };
        let wanted: Vec<f64> = resolved.into_iter().take(MAX_PDF_PAGES).collect();
        let mut collected: Vec<PdfPage> = Vec::with_capacity(wanted.len());
        for page in wanted {
            // 单页解析失败不影响其余页：标记空页，模型能看到这里有缺口
            let text = document.page_text(page as usize).unwrap_or_default();
            collected.push(PdfPage { page, text });
        }
        pages = collected;
        let new_entry = CacheEntry {
            version: json!(1),
            page_count,
            pages: pages.clone(),
        };
        if let Some(path) = &cache_path {
            // 缓存写失败不影响本次读取（缓存只是加速）
            let _ = meow_fs::write_json_atomic(Path::new(path), &new_entry.to_value(), false);
        }
    }

    let chars: f64 = pages
        .iter()
        .map(|page| utf16_len(trim_js(&page.text)) as f64)
        .sum();
    let empty_pages = pages
        .iter()
        .filter(|page| utf16_len(trim_js(&page.text)) < EMPTY_PAGE_CHARS)
        .count();
    let stats = PdfStats {
        pages: page_count,
        chars,
        empty_pages: empty_pages as f64,
        counted_pages: pages.len() as f64,
    };
    let requested: Vec<f64> = pages.iter().map(|page| page.page).collect();
    let rendered = render_pdf_text(&RenderInput {
        name: options.name,
        stats: &stats,
        requested: &requested,
        pages: &pages,
        budget: None,
        page_budget: None,
    });
    let scanned = is_scanned(&stats);
    let scanned_note = if scanned {
        "\n[Note: this PDF has almost no text layer — it looks like a scan. If the model supports PDF input, the original file can be attached instead of text.]"
    } else {
        ""
    };
    PdfTextResult {
        ok: true,
        output: format!("{}{scanned_note}", rendered.text),
        scanned,
        stats: Some(stats),
        cached: Some(cached),
    }
}

struct CacheEntry {
    version: Value,
    page_count: f64,
    pages: Vec<PdfPage>,
}

impl CacheEntry {
    fn to_value(&self) -> Value {
        let mut map = Map::new();
        map.insert("version".to_owned(), self.version.clone());
        map.insert("pageCount".to_owned(), js_number(self.page_count));
        map.insert(
            "pages".to_owned(),
            Value::Array(
                self.pages
                    .iter()
                    .map(|page| {
                        let mut item = Map::new();
                        item.insert("page".to_owned(), js_number(page.page));
                        item.insert("text".to_owned(), json!(page.text));
                        Value::Object(item)
                    })
                    .collect(),
            ),
        );
        Value::Object(map)
    }
}

fn read_cache_entry(path: &str) -> Option<CacheEntry> {
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    let pages = match value.get("pages") {
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| PdfPage {
                page: item
                    .get("page")
                    .map(crate::js::json_to_number)
                    .unwrap_or(0.0),
                text: item
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            })
            .collect(),
        _ => Vec::new(),
    };
    Some(CacheEntry {
        version: value.get("version").cloned().unwrap_or(Value::Null),
        page_count: value
            .get("pageCount")
            .map(crate::js::json_to_number)
            .unwrap_or(0.0),
        pages,
    })
}

/// 读整个文件成 base64（扫描件回退成原生 document 时用）。
pub fn read_pdf_base64(file: &str) -> Option<String> {
    let bytes = std::fs::read(file).ok()?;
    Some(base64::engine::general_purpose::STANDARD.encode(bytes))
}

/// 只读页数，不抽正文：给 prompt 附件的 token 估算用；解析失败返回 `None`。
pub fn read_pdf_page_count(data: &[u8], loader: &dyn PdfLoader) -> Option<f64> {
    if data.len() as f64 > MAX_PDF_BYTES {
        return None;
    }
    let document = loader.load(data).ok()?;
    let count = document.page_count();
    if count > 0 { Some(count as f64) } else { None }
}

/// 缓存目录路径（`pdfCacheDir`）。
pub fn pdf_cache_dir(workspace: &str) -> String {
    crate::nodepath::join(
        crate::nodepath::PathStyle::native(),
        &[workspace, ".meowcode", "cache", "pdf"],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_page_range_matches_node() {
        assert_eq!(
            parse_page_range(None, 10.0, None).unwrap(),
            (1..=10).map(f64::from).collect::<Vec<_>>()
        );
        assert_eq!(parse_page_range(None, 25.0, None).unwrap().len(), 20);
        assert_eq!(parse_page_range(None, 0.0, None).unwrap(), vec![1.0]);
        assert_eq!(
            parse_page_range(Some("1-5"), 10.0, None).unwrap(),
            vec![1.0, 2.0, 3.0, 4.0, 5.0]
        );
        assert_eq!(
            parse_page_range(Some("1-3,7"), 10.0, None).unwrap(),
            vec![1.0, 2.0, 3.0, 7.0]
        );
        assert_eq!(
            parse_page_range(Some("1-3,7"), 5.0, None).unwrap(),
            vec![1.0, 2.0, 3.0]
        );
        assert_eq!(
            parse_page_range(Some("3,1"), 10.0, None).unwrap(),
            vec![1.0, 3.0]
        );
        assert_eq!(
            parse_page_range(Some("1,1,1"), 10.0, None).unwrap(),
            vec![1.0]
        );
        assert_eq!(
            parse_page_range(Some("abc"), 10.0, None).unwrap_err(),
            "invalid page range \"abc\" (use \"1-5\", \"3\" or \"1-3,7\")"
        );
        assert_eq!(
            parse_page_range(Some("5-1"), 10.0, None).unwrap_err(),
            "invalid page range \"5-1\""
        );
        assert_eq!(
            parse_page_range(Some("0"), 10.0, None).unwrap_err(),
            "invalid page range \"0\""
        );
        assert_eq!(
            parse_page_range(Some("100"), 10.0, None).unwrap_err(),
            "no page in \"100\" exists (document has 10)"
        );
        assert_eq!(
            parse_page_range(Some("1-21"), 100.0, None).unwrap_err(),
            "at most 20 pages per read"
        );
        // 预解析放宽容纳 1-30
        assert_eq!(
            parse_page_range(Some("1-30"), MAX_SAFE_INTEGER, Some(10_000.0))
                .unwrap()
                .len(),
            30
        );
    }

    #[test]
    fn is_scanned_matches_node() {
        let stats = |pages: f64, chars: f64, counted: f64| PdfStats {
            pages,
            chars,
            empty_pages: 0.0,
            counted_pages: counted,
        };
        assert!(is_scanned(&stats(3.0, 0.0, 0.0)));
        assert!(is_scanned(&stats(3.0, 900.0, 0.0)));
        assert!(is_scanned(&stats(3.0, 60.0, 3.0)));
        assert!(!is_scanned(&stats(2.0, 100.0, 2.0)));
        assert!(is_scanned(&stats(2.0, 99.0, 2.0)));
    }
}
