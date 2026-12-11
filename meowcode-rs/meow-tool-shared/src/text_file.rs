//! 文本文件失败文案、记忆 scope 判定、落盘目录判定
//! （对齐 `src/agent/tools.ts` 的 `textFileProblem` / `parseMemoryScope` / `isInsideToolOutput`）。
//!
//! 这三块都不直接接触文件系统（`isInsideToolOutput` 只做路径运算），
//! 判定口径与 Node 逐字一致，五个文案一个字都不能改：模型是靠这几句判断
//! 「该换工具 / 该先转码 / 该用 offset 分页」的。

use std::path::{Path, PathBuf};

use meow_patch::{MAX_TEXT_BYTES, TextFailure};
use serde_json::Value;

use crate::tool_result::ToolResult;

/// `MemoryScope`：memory_* 工具的 scope 参数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryScope {
    User,
    Project,
}

impl MemoryScope {
    pub fn as_str(self) -> &'static str {
        match self {
            MemoryScope::User => "user",
            MemoryScope::Project => "project",
        }
    }
}

/// `parseMemoryScope`：其余值（含缺省）都拒绝，不猜测默认层。
pub fn parse_memory_scope(value: Option<&Value>) -> Option<MemoryScope> {
    match value.and_then(Value::as_str) {
        Some("user") => Some(MemoryScope::User),
        Some("project") => Some(MemoryScope::Project),
        _ => None,
    }
}

/// 文本安全读取失败时的模型可读提示；read / write / edit 共用同一套判定。
pub fn text_file_problem(name: &str, reason: TextFailure, size: u64) -> ToolResult {
    let output = match reason {
        TextFailure::Directory => format!("{name} is a directory, not a file."),
        TextFailure::Binary => format!(
            "{name} looks like a binary file (NUL byte in the first 4096 bytes); these tools only handle UTF-8 text."
        ),
        TextFailure::NotUtf8 => format!(
            "{name} is not valid UTF-8 (possibly GBK/ANSI). Reading it would produce mojibake and writing it back would destroy the original bytes. Convert the file to UTF-8 first."
        ),
        TextFailure::TooLarge => format!(
            "{name} is {size} bytes, above the {MAX_TEXT_BYTES}-byte limit these tools will rewrite in full. Read the part you need with read_file offset/limit."
        ),
        // `missing` 以及任何未来新增的原因都落在这里：宁可只说「找不到」，也不给模型一个它没法行动的诊断。
        TextFailure::Missing => format!("{name} not found."),
    };
    ToolResult::new(&output, false)
}

/// 目标是否已经落在工具输出的落盘目录里：读产物不该再生成新产物（会无限增殖）。
pub fn is_inside_tool_output(workspace: &Path, file: &Path) -> bool {
    let dir = meow_tool_core::TOOL_OUTPUT_DIR;
    let matches = |base: &Path, target: &Path| {
        let relative = relative_posix(base, target);
        if relative.is_empty() || relative.starts_with("..") || is_absolute_text(&relative) {
            return false;
        }
        relative == dir || relative.starts_with(&format!("{dir}/"))
    };
    let resolved_workspace = resolve_lexical(workspace);
    let resolved_file = resolve_lexical(file);
    if matches(&resolved_workspace, &resolved_file) {
        return true;
    }
    // 工作区可能是 8.3 短路径 / junction，而 file 已被 resolveToolPath realpath 展开：
    // 词法 relative 会得到一串 ..，必须再按真实路径比一次（Windows CI 的 TEMP 就是短路径）。
    matches(
        &canonical_path_sync(&resolved_workspace),
        &canonical_path_sync(&resolved_file),
    )
}

/// `path.resolve(p)`：绝对路径原样、相对路径接当前目录，消解 `.` 与 `..`。
fn resolve_lexical(path: &Path) -> PathBuf {
    match meow_store::js::resolve_path(&path.to_string_lossy()) {
        Some(resolved) => PathBuf::from(resolved),
        None => path.to_path_buf(),
    }
}

/// `canonicalPathSync`：展开 8.3 短名与 junction；尾部尚不存在的段向上找到最近存在的祖先再拼回去。
pub fn canonical_path_sync(path: &Path) -> PathBuf {
    let resolved = resolve_lexical(path);
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut current = resolved.clone();
    loop {
        match std::fs::canonicalize(&current) {
            Ok(real) => {
                let mut out = strip_verbatim_prefix(&real);
                for segment in missing.iter().rev() {
                    out.push(segment);
                }
                return out;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(parent) = current.parent().map(Path::to_path_buf) else {
                    return resolved;
                };
                if parent == current {
                    return resolved;
                }
                let Some(name) = current.file_name() else {
                    return resolved;
                };
                missing.push(name.to_os_string());
                current = parent;
            }
            // 非 ENOENT（权限、跨设备……）按 Node 的 `return resolved` 兜底。
            Err(_) => return resolved,
        }
    }
}

/// `std::fs::canonicalize` 在 Windows 上会带 `\\?\` 前缀，而 Node 的 `realpathSync.native`
/// 不带——两边混着比会得到一串 `..`，所以这里统一剥掉。
fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// `path.relative(base, target)`，分隔符统一成 `/`。
fn relative_posix(base: &Path, target: &Path) -> String {
    let parts = |path: &Path| -> Vec<String> {
        path.components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect()
    };
    let base_parts = parts(base);
    let target_parts = parts(target);
    let same = |left: &str, right: &str| {
        if cfg!(windows) {
            left.eq_ignore_ascii_case(right)
        } else {
            left == right
        }
    };
    let mut common = 0;
    while common < base_parts.len()
        && common < target_parts.len()
        && same(&base_parts[common], &target_parts[common])
    {
        common += 1;
    }
    if common == 0 {
        // 根不同（不同盘符 / UNC）：Node 的 path.relative 直接回绝对目标路径，
        // 调用方的 `path.isAbsolute` 分支会把它判成「不在 base 内」。
        return target.to_string_lossy().replace('\\', "/");
    }
    let mut out: Vec<String> = Vec::new();
    for _ in common..base_parts.len() {
        out.push("..".to_owned());
    }
    out.extend(target_parts[common..].iter().cloned());
    out.join("/")
}

/// `path.isAbsolute` 的字符串形式（`path.relative` 的返回值可能是绝对路径）。
fn is_absolute_text(text: &str) -> bool {
    if cfg!(windows) {
        text.starts_with('/') || text.starts_with('\\') || text.as_bytes().get(1) == Some(&b':')
    } else {
        text.starts_with('/')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_scope_only_accepts_the_two_literals() {
        assert_eq!(
            parse_memory_scope(Some(&Value::String("user".into()))),
            Some(MemoryScope::User)
        );
        assert_eq!(
            parse_memory_scope(Some(&Value::String("project".into()))),
            Some(MemoryScope::Project)
        );
        for rejected in [
            Value::Null,
            Value::Bool(true),
            Value::from(1),
            Value::String("USER".into()),
            Value::String("".into()),
            Value::String(" user".into()),
            Value::Array(vec![Value::String("user".into())]),
        ] {
            assert_eq!(parse_memory_scope(Some(&rejected)), None);
        }
        assert_eq!(parse_memory_scope(None), None);
    }

    #[test]
    fn problem_copy_is_verbatim() {
        assert_eq!(
            text_file_problem("a", TextFailure::Directory, 0).output(),
            "a is a directory, not a file."
        );
        assert_eq!(
            text_file_problem("a", TextFailure::TooLarge, 4194305).output(),
            "a is 4194305 bytes, above the 4194304-byte limit these tools will rewrite in full. Read the part you need with read_file offset/limit."
        );
        assert_eq!(
            text_file_problem("a", TextFailure::Missing, 0).output(),
            "a not found."
        );
    }

    #[test]
    fn relative_posix_walks_up_and_down() {
        let base = PathBuf::from("/ws");
        assert_eq!(relative_posix(&base, &base), "");
        assert_eq!(relative_posix(&base, Path::new("/ws/a/b")), "a/b");
        assert_eq!(relative_posix(&base, Path::new("/other")), "../other");
    }

    #[test]
    fn inside_tool_output_needs_the_exact_directory() {
        let workspace =
            std::env::temp_dir().join(format!("meow-tool-shared-inside-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&workspace);
        std::fs::create_dir_all(workspace.join(".meowcode/tool-output/sub")).unwrap();
        assert!(is_inside_tool_output(
            &workspace,
            &workspace.join(".meowcode/tool-output/a.log")
        ));
        assert!(is_inside_tool_output(
            &workspace,
            &workspace.join(".meowcode/tool-output/sub/a.log")
        ));
        assert!(!is_inside_tool_output(
            &workspace,
            &workspace.join(".meowcode/tool-outputX/a.log")
        ));
        assert!(!is_inside_tool_output(&workspace, &workspace.join("a.log")));
        assert!(!is_inside_tool_output(&workspace, &workspace));
        let _ = std::fs::remove_dir_all(&workspace);
    }
}
