//! `@文件` 提及与显式附件（`【附件】` 行）的内容预注入。
//!
//! 对齐 Node `src/agent/file-mentions.ts` 的 `buildFileMentionContext`：把用户引用的
//! 文本文件 / 文件夹目录树 / PDF 文本层伪装成一次已经发生过的 `read_file` 调用，
//! 作为 `context_note(source="file")` 写进会话并随本轮请求发给模型。
//!
//! 越界路径、目录、二进制和读取失败都静默跳过，绝不阻塞回合。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use meow_context::estimate_tokens;
use meow_edit::{SliceOptions, slice_lines_for_model};
use meow_tool_media::pdf::{ReadPdfOptions, read_pdf_text};
use meow_tool_read::IGNORED_ENTRY_NAMES;
use serde_json::Value;

use crate::pdf_engine::NativePdfLoader;

const MAX_MENTION_FILES: usize = 8;
const MAX_FILE_BYTES: u64 = 2_000_000;
const BINARY_SNIFF_BYTES: usize = 4_096;
const MIN_PER_FILE_TOKENS: f64 = 800.0;
const MAX_PER_FILE_TOKENS: f64 = 5_000.0;
const DEFAULT_TOKEN_BUDGET: f64 = 8_000.0;
const MAX_DIR_TREE_ENTRIES: usize = 300;
const MAX_DIR_TREE_DEPTH: usize = 4;
const MAX_DIR_TREE_TOKENS: f64 = 2_500.0;

/// 首句保持原样（`isInjectedUserMessage` 的 startsWith 依赖）。
const INTRO: &str = "The user referenced these workspace files with @mentions. \
Explicit attachments are pre-loaded as well (their paths may be outside the workspace). \
Their contents are pre-loaded below as read_file results: continue from where a result stops \
instead of reading the whole file again.";

/// 明确不是文本的扩展名（小写、带点）。用黑名单而不是白名单：`.dat` / `.proto` /
/// 无扩展名文件也可能是文本，其余交给 NUL 嗅探兜底。
const BINARY_EXTENSIONS: &[&str] = &[
    ".7z", ".a", ".avi", ".bin", ".bmp", ".bz2", ".class", ".db", ".dll", ".doc", ".docx",
    ".dylib", ".eot", ".exe", ".flac", ".gif", ".gz", ".ico", ".jar", ".jpeg", ".jpg", ".m4a",
    ".mkv", ".mov", ".mp3", ".mp4", ".o", ".odt", ".otf", ".pdf", ".png", ".ppt", ".pptx", ".pyc",
    ".so", ".sqlite", ".sqlite3", ".tar", ".tif", ".tiff", ".ttf", ".wav", ".webm", ".webp",
    ".woff", ".woff2", ".xls", ".xlsx", ".xz", ".zip",
];

/// 注入时已经存在于历史里的路径集合（`collect_injected_paths` 的返回值）。
#[derive(Debug, Default)]
pub struct MentionOptions<'a> {
    /// 单轮 @ 注入的总 token 预算；`None` 用 8k。
    pub token_budget: Option<f64>,
    /// 本会话已注入过的路径（已做过 `normalizePath`）。
    pub seen: &'a [String],
    /// 本会话内被写/改过的文件（`mentionPathKey` 归一）：命中的路径即使出现在
    /// `seen` 里也重新注入 —— 历史里那份内容已经过期；重新注入成功后从集合移除。
    pub mutated: Option<&'a mut HashSet<String>>,
}

fn platform() -> meow_mentions::Platform {
    if cfg!(windows) {
        meow_mentions::Platform::Win32
    } else {
        meow_mentions::Platform::Posix
    }
}

/// 绝对路径比较键：统一分隔符，Windows 上忽略大小写。
pub fn path_key(absolute_path: &str) -> String {
    meow_mentions::mention_path_key(absolute_path, platform())
}

/// 路径重新注入成功后从 `mutated` 集合移除（Node 的 `options.mutated?.delete(key)`）。
fn clear_mutated(options: &mut MentionOptions<'_>, key: &str) {
    if let Some(set) = options.mutated.as_deref_mut() {
        set.remove(key);
    }
}

/// `normalizePath`：统一正斜杠并剥掉一个前导 `./`。
fn normalize_path(value: &str) -> String {
    let slashed = value.replace('\\', "/");
    match slashed.strip_prefix("./") {
        Some(rest) => rest.to_owned(),
        None => slashed,
    }
}

fn json_path(mention: &str) -> String {
    serde_json::json!({ "path": mention }).to_string()
}

/// `buildFileMentionContext(workspace, text, options)`；没有可注入内容时返回 `None`。
pub fn build_file_mention_context(
    workspace: &Path,
    text: &str,
    options: &mut MentionOptions<'_>,
) -> Option<String> {
    let platform = platform();
    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    let mut taken_keys: HashSet<String> = HashSet::new();

    // 附件优先占位：它们是用户显式挑选的，不能因为同一条消息里的 @ 太多被挤掉。
    for attachment in meow_mentions::extract_attachment_paths(text) {
        if entries.len() >= MAX_MENTION_FILES {
            break;
        }
        if !meow_mentions::is_absolute_path(&attachment, platform) {
            continue;
        }
        let target = meow_tool_read::paths::resolve_absolute(Path::new(&attachment));
        let key = path_key(&target.to_string_lossy());
        if !taken_keys.insert(key) {
            continue;
        }
        entries.push((attachment, target));
    }
    for mention in meow_mentions::extract_file_mentions(text) {
        if entries.len() >= MAX_MENTION_FILES {
            break;
        }
        // 先解析绝对路径：占位判定与"编辑后失效"都要用同一个真实路径做键
        let Ok(target) = meow_tool_read::paths::resolve_within_workspace(workspace, &mention)
        else {
            continue;
        };
        let key = path_key(&target.to_string_lossy());
        if !taken_keys.insert(key) {
            continue;
        }
        entries.push((mention, target));
    }
    if entries.is_empty() {
        return None;
    }

    let budget = options.token_budget.unwrap_or(DEFAULT_TOKEN_BUDGET);
    let per_file = (budget / entries.len() as f64)
        .floor()
        .clamp(MIN_PER_FILE_TOKENS, MAX_PER_FILE_TOKENS);

    let seen: HashSet<String> = options
        .seen
        .iter()
        .map(|value| normalize_path(value))
        .collect();
    let workspace_text = workspace.to_string_lossy().into_owned();
    let mut sections: Vec<String> = Vec::new();

    for (mention, target) in entries {
        let key = path_key(&target.to_string_lossy());
        let inside = meow_tool_read::paths::is_within_workspace(workspace, &target);
        // 附件路径会登记为本回合的可读根，工作区外也能直接用只读工具打开
        let outside_note = (!inside).then_some(
            "outside the workspace, but attached by the user, so read_file/list_dir can open it directly",
        );
        let was_mutated = options
            .mutated
            .as_deref()
            .is_some_and(|set| set.contains(&key));
        let Ok(info) = std::fs::metadata(&target) else {
            continue;
        };
        if info.is_dir() {
            // 目录树可能不小：同一会话重复附加时只留占位，模型需要时自己 list_dir
            if seen.contains(&normalize_path(&mention)) {
                sections.push(render_directory_listed(&mention));
            } else {
                sections.push(render_directory_section(
                    &mention,
                    &target,
                    per_file.min(MAX_DIR_TREE_TOKENS),
                    outside_note,
                ));
            }
            clear_mutated(options, &key);
            continue;
        }
        if !info.is_file() {
            continue;
        }
        // 「已读过」占位只对工具能重新打开的文件成立：工作区外的附件模型没法自己再读，
        // 占位等于让它凭空回忆内容 —— 这类附件每轮都重新注入（预算按 perFile 封顶）。
        // 本会话编辑过的文件内容已过期：即使 seen 命中也要重新注入最新内容。
        if inside && !was_mutated && seen.contains(&normalize_path(&mention)) {
            sections.push(render_already_loaded(&mention));
            continue;
        }
        let size = info.len();
        let extension = target
            .extension()
            .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        // PDF 走文本层抽取（与 read_file 同一条链路），扫描件只交付路径
        if extension == ".pdf" {
            let name = target
                .file_name()
                .map(|value| value.to_string_lossy().into_owned())
                .unwrap_or_default();
            let file_text = target.to_string_lossy().into_owned();
            let pdf = read_pdf_text(
                &ReadPdfOptions {
                    file: &file_text,
                    name: &name,
                    pages: None,
                    workspace: Some(&workspace_text),
                    data: None,
                },
                &NativePdfLoader,
            );
            if pdf.ok && !pdf.scanned {
                sections.push(render_file_result(&mention, &pdf.output, per_file));
            } else {
                let note = if pdf.ok {
                    Some(match outside_note {
                        Some(note) => format!("scanned PDF with no usable text layer; {note}"),
                        None => "scanned PDF with no usable text layer".to_owned(),
                    })
                } else {
                    outside_note.map(str::to_owned)
                };
                sections.push(render_path_reference(&mention, size, note.as_deref()));
            }
            clear_mutated(options, &key);
            continue;
        }
        if size > MAX_FILE_BYTES {
            continue;
        }
        // 明确二进制：只交付路径引用，读出来是乱码，纯粹浪费预算
        if BINARY_EXTENSIONS.contains(&extension.as_str()) {
            sections.push(render_path_reference(&mention, size, outside_note));
            clear_mutated(options, &key);
            continue;
        }
        let Some(content) = read_head(&target, size, per_file) else {
            continue;
        };
        // 扩展名看不出来的（.dat / 无后缀）：靠 NUL 嗅探兜底
        if content
            .as_bytes()
            .iter()
            .take(BINARY_SNIFF_BYTES)
            .any(|byte| *byte == 0)
        {
            sections.push(render_path_reference(&mention, size, outside_note));
            clear_mutated(options, &key);
            continue;
        }
        sections.push(render_file_result(&mention, &content, per_file));
        clear_mutated(options, &key);
    }
    if sections.is_empty() {
        return None;
    }
    Some(format!("{INTRO}\n\n{}", sections.join("\n\n")))
}

/// 一次回合的 @ 注入：带上本会话被写/改过的路径（`mutatedPaths`），命中时忽略
/// `seen` 重新注入最新内容，注入成功后从共享集合移除。
pub fn build_turn_mention_context(
    runtime_state: &crate::turn_host::SharedRuntime,
    workspace: &Path,
    text: &str,
    token_budget: Option<f64>,
    seen: &[String],
) -> Option<String> {
    let before = {
        let state = runtime_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.mutated_paths.clone()
    };
    let mut mutated = before.clone();
    let mut options = MentionOptions {
        token_budget,
        seen,
        mutated: Some(&mut mutated),
    };
    let context = build_file_mention_context(workspace, text, &mut options);
    let consumed: Vec<String> = before.difference(&mutated).cloned().collect();
    if !consumed.is_empty() {
        let mut state = runtime_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for key in consumed {
            state.mutated_paths.remove(&key);
        }
    }
    context
}

fn token_cost(text: &str) -> f64 {
    estimate_tokens(text, None)
}

/// 伪装成 read_file 的调用与结果，切片器与工具共用，续读提示同款。
fn render_file_result(mention: &str, content: &str, token_limit: f64) -> String {
    let slice = slice_lines_for_model(
        content,
        &SliceOptions {
            budget: token_limit,
            cost: Some(&token_cost),
            start: None,
            max_lines: None,
            omit_notes: false,
        },
    );
    [
        "<system-reminder>",
        &format!(
            "Called the read_file tool with the following input: {}",
            json_path(mention)
        ),
        "</system-reminder>",
        "<system-reminder>",
        "Result of calling the read_file tool:",
        &slice.text,
        "</system-reminder>",
    ]
    .join("\n")
}

fn render_already_loaded(mention: &str) -> String {
    [
        "<system-reminder>",
        &format!(
            "Already read earlier in this conversation: {}",
            json_path(mention)
        ),
        "Re-read it only if you need its current contents.",
        "</system-reminder>",
    ]
    .join("\n")
}

fn render_path_reference(mention: &str, size: u64, note: Option<&str>) -> String {
    let detail = match note {
        Some(note) => format!("Its contents were not inlined: {note}."),
        None => "Its contents were not inlined because it is not a text file.".to_owned(),
    };
    [
        "<system-reminder>",
        &format!(
            "Attached non-text file: {} ({} bytes)",
            json_path(mention),
            size
        ),
        &detail,
        "Use the read_file / read_video tool if you need to inspect it.",
        "</system-reminder>",
    ]
    .join("\n")
}

fn render_directory_listed(mention: &str) -> String {
    [
        "<system-reminder>",
        &format!(
            "Already listed earlier in this conversation: {}",
            json_path(mention)
        ),
        "Use list_dir / read_file on it if you need its current contents.",
        "</system-reminder>",
    ]
    .join("\n")
}

fn render_directory_section(
    mention: &str,
    target: &Path,
    token_budget: f64,
    outside_note: Option<&str>,
) -> String {
    let listing = build_directory_tree(target, token_budget);
    let intro = match outside_note {
        Some(note) => format!(
            "The user attached this folder: {} — {note}.",
            json_path(mention)
        ),
        None => format!("The user attached this folder: {}.", json_path(mention)),
    };
    [
        "<system-reminder>",
        &intro,
        "</system-reminder>",
        "<system-reminder>",
        &format!(
            "Recursive listing (build/dependency folders skipped; depth ≤ {MAX_DIR_TREE_DEPTH}, up to {MAX_DIR_TREE_ENTRIES} entries):"
        ),
        &listing,
        "</system-reminder>",
    ]
    .join("\n")
}

/// 附加文件夹的目录树：深度 / 条目 / token 三重上限，跳过依赖与构建目录、符号链接。
fn build_directory_tree(target: &Path, token_budget: f64) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut entries = 0usize;
    let mut used = 0.0f64;
    let mut truncated = false;
    walk_directory(
        target,
        0,
        "",
        token_budget,
        &mut entries,
        &mut used,
        &mut truncated,
        &mut lines,
    );
    if lines.is_empty() {
        lines.push("(empty)".to_owned());
    }
    if truncated {
        lines.push("... [truncated; use list_dir on this folder to see the rest]".to_owned());
    }
    lines.join("\n")
}

#[allow(clippy::too_many_arguments)]
fn walk_directory(
    dir: &Path,
    depth: usize,
    indent: &str,
    token_budget: f64,
    entries: &mut usize,
    used: &mut f64,
    truncated: &mut bool,
    lines: &mut Vec<String>,
) {
    if depth > MAX_DIR_TREE_DEPTH {
        *truncated = true;
        return;
    }
    let Ok(read) = std::fs::read_dir(dir) else {
        return;
    };
    let mut visible: Vec<(String, bool)> = Vec::new();
    for item in read.flatten() {
        let name = item.file_name().to_string_lossy().into_owned();
        if IGNORED_ENTRY_NAMES.contains(&name.as_str()) {
            continue;
        }
        // `dirent.isSymbolicLink()`：不跟随符号链接
        let Ok(file_type) = item.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        visible.push((name, file_type.is_dir()));
    }
    visible.sort_by(|left, right| {
        right
            .1
            .cmp(&left.1)
            .then_with(|| left.0.to_lowercase().cmp(&right.0.to_lowercase()))
            .then_with(|| left.0.cmp(&right.0))
    });
    for (name, is_directory) in visible {
        if *entries >= MAX_DIR_TREE_ENTRIES || *used >= token_budget {
            *truncated = true;
            return;
        }
        let line = format!("{indent}{name}{}", if is_directory { "/" } else { "" });
        lines.push(line.clone());
        *entries += 1;
        *used += estimate_tokens(&line, None) + 1.0;
        if is_directory {
            walk_directory(
                &dir.join(&name),
                depth + 1,
                &format!("{indent}  "),
                token_budget,
                entries,
                used,
                truncated,
                lines,
            );
        }
    }
}

/// 只读文件头部：按 token 预算取字节，切点落在多字节序列中间时丢掉没有换行符的残尾。
fn read_head(file: &Path, size: u64, token_limit: f64) -> Option<String> {
    let limit = (token_limit * 8.0).max(0.0) as u64;
    let bytes = size.min(limit);
    if bytes >= size {
        return std::fs::read(file)
            .ok()
            .map(|data| String::from_utf8_lossy(&data).into_owned());
    }
    let data = std::fs::read(file).ok()?;
    let head = &data[..(bytes as usize).min(data.len())];
    let text = String::from_utf8_lossy(head).into_owned();
    let last_newline = text.rfind('\n');
    Some(match last_newline {
        Some(index) if index > 0 => text[..index].to_owned(),
        _ => text,
    })
}

/// 测试/诊断辅助：本会话当前文本里会注入的文件路径列表（按出现顺序去重）。
#[allow(dead_code)]
pub fn mentioned_paths(text: &str) -> Vec<String> {
    let mut paths = meow_mentions::extract_attachment_paths(text);
    for mention in meow_mentions::extract_file_mentions(text) {
        if !paths.contains(&mention) {
            paths.push(mention);
        }
    }
    paths
}

/// 方便调用方从历史消息里收集已注入路径。
pub fn injected_paths_from_messages(messages: &[Value]) -> Vec<String> {
    meow_mentions::collect_injected_paths(messages)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("meow-file-mentions-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn mentions_and_attachments_are_injected_once() {
        let workspace = temp_dir("workspace");
        let outside = temp_dir("outside");
        std::fs::write(workspace.join("a.ts"), "export const x = 1;\n").unwrap();
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        std::fs::write(workspace.join("src").join("b.ts"), "export const y = 2;\n").unwrap();
        let note_path = outside.join("note.txt");
        std::fs::write(&note_path, "external note\n").unwrap();
        let text = format!(
            "【附件】note.txt · {}\n\n看看 @a.ts 和 @src",
            note_path.display()
        );
        let mut options = MentionOptions::default();
        let context = build_file_mention_context(&workspace, text.as_str(), &mut options)
            .expect("should build a context");
        assert!(context.starts_with(INTRO));
        assert!(context.contains("external note"));
        assert!(context.contains("export const x = 1;"));
        assert!(context.contains("The user attached this folder"));
        assert!(context.contains("b.ts"));

        // 已注入过的路径只留占位
        let seen = injected_paths_from_messages(&[serde_json::json!({
            "role": "user",
            "content": context,
        })]);
        let mut second_options = MentionOptions {
            token_budget: None,
            seen: &seen,
            mutated: None,
        };
        let second = build_file_mention_context(&workspace, text.as_str(), &mut second_options)
            .expect("placeholder context");
        assert!(second.contains("Already read earlier in this conversation"));
        std::fs::remove_dir_all(&workspace).ok();
        std::fs::remove_dir_all(&outside).ok();
    }

    #[test]
    fn binary_attachments_render_path_references() {
        let workspace = temp_dir("binary");
        let png = workspace.join("pic.png");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\n\x00\x00").unwrap();
        let text = format!("【附件】pic.png · {}", png.display());
        let mut options = MentionOptions::default();
        let context = build_file_mention_context(&workspace, &text, &mut options).unwrap();
        assert!(context.contains("Attached non-text file"));
        assert!(context.contains("not a text file"));
        std::fs::remove_dir_all(&workspace).ok();
    }

    #[test]
    fn mutated_files_are_reinjected_and_cleared() {
        let workspace = meow_tool_read::paths::canonical_path_sync(&temp_dir("mutated"));
        let file = workspace.join("a.ts");
        std::fs::write(&file, "old content\n").unwrap();
        let text = "看看 @a.ts";
        let mut options = MentionOptions::default();
        let first = build_file_mention_context(&workspace, text, &mut options).unwrap();
        let seen = injected_paths_from_messages(&[serde_json::json!({
            "role": "user",
            "content": first,
        })]);

        // 文件被编辑后：即使 seen 命中也要注入新内容，注入成功后从 mutated 集合移除
        std::fs::write(&file, "new content\n").unwrap();
        let key = path_key(&file.to_string_lossy());
        let mut mutated = HashSet::from([key.clone()]);
        let mut options = MentionOptions {
            token_budget: None,
            seen: &seen,
            mutated: Some(&mut mutated),
        };
        let second = build_file_mention_context(&workspace, text, &mut options).unwrap();
        assert!(second.contains("new content"), "{second}");
        assert!(!second.contains("Already read earlier"));
        assert!(!mutated.contains(&key), "re-injected path must be cleared");

        // 没有新编辑时回到占位
        let mut options = MentionOptions {
            token_budget: None,
            seen: &seen,
            mutated: None,
        };
        let third = build_file_mention_context(&workspace, text, &mut options).unwrap();
        assert!(third.contains("Already read earlier in this conversation"));
        std::fs::remove_dir_all(&workspace).ok();
    }
}
