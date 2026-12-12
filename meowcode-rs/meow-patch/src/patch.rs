//! Codex 风格的补丁（对齐 `src/agent/patch.ts`）。
//!
//! `*** Begin Patch` / `*** Update File` / `*** Add File` / `*** Delete File`：
//! 先整体解析并把所有 hunk 应用到内存，全部成功后才写盘；任何一处上下文不匹配都不会产生
//! 半成品文件。行尾（CRLF / LF）按目标文件原样保留。
//!
//! 落盘一律走 `meow_fs::write_text_atomic`——与 Node 的 `writeTextAtomic` 同一个口径
//! （同目录 tmp + datasync + rename，Windows 上 rename 被锁时退避重试）。

use std::path::{Path, PathBuf};

use meow_store::js::{is_js_space, trim_js};
use serde::Serialize;

use crate::paths::resolve_tool_path;
use crate::text::{TextEncoding, decode_text, encode_text};
use crate::utf16;

/// `PatchKind`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PatchKind {
    Update,
    Add,
    Delete,
}

/// 一个 hunk：`oldLines` 是待匹配的上下文 + 删除行，`newLines` 是替换后的内容。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hunk {
    pub old_lines: Vec<String>,
    pub new_lines: Vec<String>,
}

/// `PatchOperation`：键序与 Node 的对象字面量一致（`kind` / `path` / `hunks` / `addedLines`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchOperation {
    pub kind: PatchKind,
    pub path: String,
    pub hunks: Vec<Hunk>,
    pub added_lines: Vec<String>,
}

/// `PatchError`：message 必须与 Node 逐字一致（模型会照着这句话改补丁）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchError {
    message: String,
}

impl PatchError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for PatchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for PatchError {}

/// `finishHunk`：只有 `current` 存在时才把 hunk 收进去（Node 里 `hunk = null` 也只在
/// 同一分支里发生）。
fn finish_hunk(current: &mut Option<PatchOperation>, hunk: &mut Option<Hunk>) {
    if let Some(operation) = current.as_mut() {
        if let Some(pending) = hunk.take() {
            operation.hunks.push(pending);
        }
    }
}

/// `finishFile`：收尾一个文件段；update 段一个 hunk 都没有就是模型漏写正文。
fn finish_file(
    current: &mut Option<PatchOperation>,
    hunk: &mut Option<Hunk>,
    operations: &mut Vec<PatchOperation>,
) -> Result<(), PatchError> {
    finish_hunk(current, hunk);
    if let Some(operation) = current.take() {
        if operation.kind == PatchKind::Update && operation.hunks.is_empty() {
            return Err(PatchError::new(format!(
                "{}: update has no hunks",
                operation.path
            )));
        }
        operations.push(operation);
    }
    Ok(())
}

/// `parsePatch`：吃掉 Node 那套输入（空行、CRLF、路径前缀、尾部省略等）。
pub fn parse_patch(text: &str) -> Result<Vec<PatchOperation>, PatchError> {
    // 补丁文本本身可能是 CRLF：先整体归一，否则每行尾巴都会挂一个 \r
    let normalized = text.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();

    let mut operations: Vec<PatchOperation> = Vec::new();
    let mut started = false;
    let mut current: Option<PatchOperation> = None;
    let mut hunk: Option<Hunk> = None;

    for line in lines {
        let trimmed = line.trim_end_matches(is_js_space);

        if trimmed == "*** Begin Patch" {
            if started {
                return Err(PatchError::new("nested *** Begin Patch"));
            }
            started = true;
            continue;
        }
        if trimmed == "*** End Patch" {
            finish_file(&mut current, &mut hunk, &mut operations)?;
            // 结束标记之后的内容一律忽略
            break;
        }
        if let Some(rest) = trimmed.strip_prefix("*** Update File: ") {
            finish_file(&mut current, &mut hunk, &mut operations)?;
            current = Some(PatchOperation {
                kind: PatchKind::Update,
                path: trim_js(rest).to_owned(),
                hunks: Vec::new(),
                added_lines: Vec::new(),
            });
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("*** Add File: ") {
            finish_file(&mut current, &mut hunk, &mut operations)?;
            current = Some(PatchOperation {
                kind: PatchKind::Add,
                path: trim_js(rest).to_owned(),
                hunks: Vec::new(),
                added_lines: Vec::new(),
            });
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("*** Delete File: ") {
            finish_file(&mut current, &mut hunk, &mut operations)?;
            current = Some(PatchOperation {
                kind: PatchKind::Delete,
                path: trim_js(rest).to_owned(),
                hunks: Vec::new(),
                added_lines: Vec::new(),
            });
            continue;
        }

        let Some(kind) = current.as_ref().map(|operation| operation.kind) else {
            if trimmed.is_empty() {
                continue;
            }
            // `slice(0, 80)` 是码元切片：路径里带 emoji 时不能按字节截
            return Err(PatchError::new(format!(
                "unexpected line outside a file section: {}",
                utf16::slice(trimmed, 0, 80)
            )));
        };

        if kind == PatchKind::Add {
            let operation = current.as_mut().expect("刚确认过 current 存在");
            if let Some(rest) = line.strip_prefix('+') {
                operation.added_lines.push(rest.to_owned());
            } else if trimmed.is_empty() {
                continue;
            } else {
                return Err(PatchError::new(format!(
                    "{}: add lines must start with \"+\"",
                    operation.path
                )));
            }
            continue;
        }

        if kind == PatchKind::Delete {
            let operation = current.as_mut().expect("刚确认过 current 存在");
            if trimmed.is_empty() {
                continue;
            }
            return Err(PatchError::new(format!(
                "{}: delete sections cannot contain hunks",
                operation.path
            )));
        }

        // update 段：`@@` 头开始一个新 hunk（要先把上一个收掉，所以不能持有 current 的借用）
        if trimmed.starts_with("@@") {
            finish_hunk(&mut current, &mut hunk);
            hunk = Some(Hunk {
                old_lines: Vec::new(),
                new_lines: Vec::new(),
            });
            continue;
        }

        let operation = current.as_mut().expect("刚确认过 current 存在");
        let Some(pending) = hunk.as_mut() else {
            if trimmed.is_empty() {
                continue;
            }
            return Err(PatchError::new(format!(
                "{}: hunk lines must follow an \"@@\" header",
                operation.path
            )));
        };

        if let Some(rest) = line.strip_prefix('+') {
            pending.new_lines.push(rest.to_owned());
        } else if let Some(rest) = line.strip_prefix('-') {
            pending.old_lines.push(rest.to_owned());
        } else if let Some(rest) = line.strip_prefix(' ') {
            pending.old_lines.push(rest.to_owned());
            pending.new_lines.push(rest.to_owned());
        } else if trimmed.is_empty() {
            pending.old_lines.push(String::new());
            pending.new_lines.push(String::new());
        } else {
            // 宽松处理：没有前缀的行按上下文行对待
            pending.old_lines.push(line.to_owned());
            pending.new_lines.push(line.to_owned());
        }
    }

    if !started {
        return Err(PatchError::new("missing *** Begin Patch"));
    }
    finish_file(&mut current, &mut hunk, &mut operations)?;
    if operations.is_empty() {
        return Err(PatchError::new("patch contains no file operations"));
    }
    Ok(operations)
}

/// `patchPaths`：writablePaths 用——补丁涉及的所有目标路径（不做解析，越界在执行阶段拒绝）。
pub fn patch_paths(text: &str) -> Vec<String> {
    parse_patch(text)
        .map(|operations| {
            operations
                .into_iter()
                .map(|operation| operation.path)
                .collect()
        })
        .unwrap_or_default()
}

/// `linesOf`：按目标文件原样保留行尾，并记下有没有末尾换行。
fn lines_of(text: &str) -> (Vec<String>, &'static str, bool) {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let normalized = text.replace("\r\n", "\n");
    let trailing_newline = normalized.ends_with('\n');
    let mut lines: Vec<String> = normalized.split('\n').map(str::to_owned).collect();
    if trailing_newline {
        lines.pop();
    }
    (lines, eol, trailing_newline)
}

/// 上下文匹配的三级放宽（对齐 Codex 的 `seek_sequence`）：精确 → 忽略行尾空白 → 忽略首尾空白。
///
/// 模型抄上下文时最容易多带 / 少带缩进与行尾空格，为这种事让整轮补丁失败、再花一整轮重新思考，
/// 代价远大于"宽松一点"的风险；三级都失败才算不匹配——真正的错位置不会因为 trim 就撞上。
fn context_matches(level: usize, actual: &str, expected: &str) -> bool {
    match level {
        0 => actual == expected,
        1 => actual.trim_end_matches(is_js_space) == expected.trim_end_matches(is_js_space),
        _ => trim_js(actual) == trim_js(expected),
    }
}

/// `seekContext`：在 `[from, ∞)` 里找第一个窗口；返回起点，找不到返回 `None`。
fn seek_context(working: &[String], old_lines: &[String], from: usize) -> Option<usize> {
    for level in 0..3 {
        let mut start = from;
        while start + old_lines.len() <= working.len() {
            let hit = old_lines.iter().enumerate().all(|(offset, expected)| {
                context_matches(level, &working[start + offset], expected)
            });
            if hit {
                return Some(start);
            }
            start += 1;
        }
    }
    None
}

/// `nearestContextLine`：失败时的"最近似位置"——首行内容（忽略空白）出现在哪，
/// 帮模型判断是抄错了还是改错了文件。
fn nearest_context_line(working: &[String], old_lines: &[String], from: usize) -> Option<usize> {
    let first = trim_js(old_lines.first()?);
    if first.is_empty() {
        return None;
    }
    (from..working.len())
        .find(|index| trim_js(&working[*index]) == first)
        .map(|index| index + 1)
}

/// `applyHunks`：在内存里把全部 hunk 套到 `before` 上。
fn apply_hunks(path: &str, before: &str, hunks: &[Hunk]) -> Result<String, PatchError> {
    let (lines, eol, trailing_newline) = lines_of(before);
    let mut working = lines;
    let mut cursor = 0usize;

    for (hunk_index, hunk) in hunks.iter().enumerate() {
        if hunk.old_lines.is_empty() {
            return Err(PatchError::new(format!(
                "{path}: hunk {} has no context or removed lines",
                hunk_index + 1
            )));
        }
        let Some(found) = seek_context(&working, &hunk.old_lines, cursor) else {
            let near = nearest_context_line(&working, &hunk.old_lines, cursor);
            return Err(PatchError::new(format!(
                "{path}: hunk {} does not match the current file{}. Re-read the file and regenerate the patch.",
                hunk_index + 1,
                near.map_or_else(String::new, |line| format!(
                    " (closest context at line {line})"
                ))
            )));
        };
        let tail = working.split_off(found + hunk.old_lines.len());
        working.truncate(found);
        working.extend(hunk.new_lines.iter().cloned());
        working.extend(tail);
        cursor = found + hunk.new_lines.len();
    }

    let mut out = working.join(eol);
    if trailing_newline {
        out.push_str(eol);
    }
    Ok(out)
}

/// `PatchResult`。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PatchResult {
    pub changed: Vec<String>,
    pub added: Vec<String>,
    pub deleted: Vec<String>,
}

/// `PlannedPatchFile`。`file` 是解析后的真实路径，`target` 是补丁里写的原始路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedPatchFile {
    pub target: String,
    pub file: PathBuf,
    pub kind: PatchKind,
    pub before: Option<String>,
    pub after: Option<String>,
    /// 原文件编码；写回时沿用（序列化契约里不出现，审批预览与 Node 同形）。
    pub encoding: TextEncoding,
}

impl Serialize for PlannedPatchFile {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(5))?;
        map.serialize_entry("target", &self.target)?;
        map.serialize_entry("file", &self.file.to_string_lossy())?;
        map.serialize_entry("kind", &self.kind)?;
        map.serialize_entry("before", &self.before)?;
        map.serialize_entry("after", &self.after)?;
        map.end()
    }
}

/// `planPatch` / `applyPatch` 的失败。
///
/// 区分两类是因为回给模型的措辞不同：`PatchError` 是补丁本身的问题（重读文件、重写补丁），
/// `Path` 是工作区边界（越界），`Io` 是落盘阶段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanError {
    Patch(PatchError),
    Path(String),
    Io(String),
}

impl PlanError {
    pub fn message(&self) -> &str {
        match self {
            PlanError::Patch(error) => error.message(),
            PlanError::Path(message) | PlanError::Io(message) => message,
        }
    }

    /// 是否 `PatchError`（Node 里 `error instanceof PatchError`）。
    pub fn is_patch_error(&self) -> bool {
        matches!(self, PlanError::Patch(_))
    }
}

impl std::fmt::Display for PlanError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for PlanError {}

/// `planPatch`：解析 + 预校验 + 在内存中应用；供 `applyPatch` 与审批预览共用（不写盘）。
pub fn plan_patch(
    workspace: &Path,
    patch_text: &str,
    allow_outside_workspace: bool,
) -> Result<Vec<PlannedPatchFile>, PlanError> {
    let operations = parse_patch(patch_text).map_err(PlanError::Patch)?;
    let mut planned: Vec<PlannedPatchFile> = Vec::new();

    for operation in operations {
        let file = resolve_tool_path(workspace, &operation.path, allow_outside_workspace)
            .map_err(PlanError::Path)?;
        // lstat：软链接本身算「存在」，readFile 再跟随它
        let stat = std::fs::symlink_metadata(&file).ok();
        if stat.as_ref().is_some_and(|meta| meta.file_type().is_dir()) {
            return Err(PlanError::Patch(PatchError::new(format!(
                "{} is a directory; patches only apply to files.",
                operation.path
            ))));
        }
        let readable = stat
            .as_ref()
            .is_some_and(|meta| meta.file_type().is_file() || meta.file_type().is_symlink());
        let mut encoding = TextEncoding::Utf8;
        let before = if readable {
            std::fs::read(&file).ok().map(|bytes| {
                if let Ok(text) = std::str::from_utf8(&bytes) {
                    text.to_owned()
                } else if let Some((text, detected)) = decode_text(&bytes, false) {
                    encoding = detected;
                    text
                } else {
                    // 非法 UTF-8 且不像 GBK：保持 Node 的有损解码行为
                    String::from_utf8_lossy(&bytes).into_owned()
                }
            })
        } else {
            None
        };

        if operation.kind == PatchKind::Add {
            if stat.is_some() {
                return Err(PlanError::Patch(PatchError::new(format!(
                    "{} already exists.",
                    operation.path
                ))));
            }
            planned.push(PlannedPatchFile {
                target: operation.path,
                file,
                kind: PatchKind::Add,
                before: None,
                encoding: TextEncoding::Utf8,
                after: Some(format!("{}\n", operation.added_lines.join("\n"))),
            });
            continue;
        }

        let Some(before) = before else {
            return Err(PlanError::Patch(PatchError::new(format!(
                "{} does not exist.",
                operation.path
            ))));
        };
        if operation.kind == PatchKind::Delete {
            planned.push(PlannedPatchFile {
                target: operation.path,
                file,
                kind: PatchKind::Delete,
                before: Some(before),
                after: None,
                encoding,
            });
            continue;
        }
        let after =
            apply_hunks(&operation.path, &before, &operation.hunks).map_err(PlanError::Patch)?;
        planned.push(PlannedPatchFile {
            target: operation.path,
            file,
            kind: PatchKind::Update,
            before: Some(before),
            after: Some(after),
            encoding,
        });
    }
    Ok(planned)
}

/// `applyPatch`：解析 + 预校验 + 全部写盘。路径解析走 `resolveToolPath`，越界与目录目标直接拒绝。
pub fn apply_patch(
    workspace: &Path,
    patch_text: &str,
    allow_outside_workspace: bool,
) -> Result<PatchResult, PlanError> {
    let planned = plan_patch(workspace, patch_text, allow_outside_workspace)?;

    // 预校验全部通过后才落盘
    for item in &planned {
        if item.kind == PatchKind::Delete {
            std::fs::remove_file(&item.file)
                .map_err(|error| PlanError::Io(format!("{}: {error}", item.file.display())))?;
        } else {
            let bytes = encode_text(item.after.as_deref().unwrap_or(""), item.encoding)
                .map_err(PlanError::Io)?;
            meow_fs::write_bytes_atomic(&item.file, &bytes)
                .map_err(|error| PlanError::Io(format!("{}: {error}", item.file.display())))?;
        }
    }

    Ok(PatchResult {
        changed: planned
            .iter()
            .filter(|item| item.kind == PatchKind::Update)
            .map(|item| item.target.clone())
            .collect(),
        added: planned
            .iter()
            .filter(|item| item.kind == PatchKind::Add)
            .map(|item| item.target.clone())
            .collect(),
        deleted: planned
            .iter()
            .filter(|item| item.kind == PatchKind::Delete)
            .map(|item| item.target.clone())
            .collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_minimal_update_parses() {
        let text = "*** Begin Patch\n*** Update File: a.ts\n@@\n-old\n+new\n*** End Patch\n";
        let operations = parse_patch(text).unwrap();
        assert_eq!(operations.len(), 1);
        assert_eq!(operations[0].kind, PatchKind::Update);
        assert_eq!(operations[0].path, "a.ts");
        assert_eq!(operations[0].hunks.len(), 1);
        assert_eq!(operations[0].hunks[0].old_lines, vec!["old"]);
        assert_eq!(operations[0].hunks[0].new_lines, vec!["new"]);
    }

    #[test]
    fn crlf_and_trailing_whitespace_in_headers_are_tolerated() {
        let text = "*** Begin Patch  \r\n*** Add File:  b.txt \r\n+hi\r\n*** End Patch\r\n";
        let operations = parse_patch(text).unwrap();
        assert_eq!(operations[0].path, "b.txt");
        assert_eq!(operations[0].added_lines, vec!["hi"]);
    }

    #[test]
    fn missing_begin_and_empty_patches_are_rejected() {
        assert_eq!(
            parse_patch("*** Update File: a\n@@\n-x\n")
                .unwrap_err()
                .message(),
            "missing *** Begin Patch"
        );
        assert_eq!(
            parse_patch("*** Begin Patch\n*** End Patch\n")
                .unwrap_err()
                .message(),
            "patch contains no file operations"
        );
        assert_eq!(
            parse_patch("*** Begin Patch\n*** Begin Patch\n")
                .unwrap_err()
                .message(),
            "nested *** Begin Patch"
        );
    }

    #[test]
    fn unprefixed_lines_are_treated_as_context() {
        // 末尾换行会切出一个空行，它按"空白上下文"进 hunk
        let text = "*** Begin Patch\n*** Update File: a\n@@\nctx\n+x\n";
        let operations = parse_patch(text).unwrap();
        assert_eq!(operations[0].hunks[0].old_lines, vec!["ctx", ""]);
        assert_eq!(operations[0].hunks[0].new_lines, vec!["ctx", "x", ""]);
    }

    #[test]
    fn loose_context_matching_falls_through_three_levels() {
        // newLines 原样替换命中窗口：缩进不会被"补回来"
        let before = "    const a = 1;   \n    const b = 2;\n";
        let hunk = Hunk {
            old_lines: vec!["const a = 1;".to_owned(), "    const b = 2;".to_owned()],
            new_lines: vec!["const a = 3;".to_owned(), "    const b = 2;".to_owned()],
        };
        let after = apply_hunks("a.ts", before, &[hunk]).unwrap();
        assert_eq!(after, "const a = 3;\n    const b = 2;\n");
    }

    #[test]
    fn a_failed_hunk_reports_the_closest_context_line() {
        // 首行在文件里，第二行不在：seek 三级都落空，但 nearestContextLine 能指路
        let before = "alpha\nbeta\ngamma\n";
        let hunk = Hunk {
            old_lines: vec!["beta".to_owned(), "delta".to_owned()],
            new_lines: vec!["BETA".to_owned()],
        };
        let error = apply_hunks("a.ts", before, &[hunk]).unwrap_err();
        assert_eq!(
            error.message(),
            "a.ts: hunk 1 does not match the current file (closest context at line 2). Re-read the file and regenerate the patch."
        );
    }

    #[test]
    fn an_empty_old_side_is_rejected_before_matching() {
        let hunk = Hunk {
            old_lines: Vec::new(),
            new_lines: vec!["x".to_owned()],
        };
        assert_eq!(
            apply_hunks("a.ts", "a\n", &[hunk]).unwrap_err().message(),
            "a.ts: hunk 1 has no context or removed lines"
        );
    }

    #[test]
    fn hunks_advance_a_cursor_so_earlier_matches_are_not_reused() {
        let before = "a\na\n";
        let hunks = [
            Hunk {
                old_lines: vec!["a".to_owned()],
                new_lines: vec!["b".to_owned()],
            },
            Hunk {
                old_lines: vec!["a".to_owned()],
                new_lines: vec!["c".to_owned()],
            },
        ];
        assert_eq!(apply_hunks("a.ts", before, &hunks).unwrap(), "b\nc\n");
    }

    #[test]
    fn patch_paths_swallows_parse_errors() {
        assert_eq!(patch_paths("nonsense"), Vec::<String>::new());
        assert_eq!(
            patch_paths("*** Begin Patch\n*** Delete File: a\n*** End Patch\n"),
            vec!["a".to_owned()]
        );
    }
}
