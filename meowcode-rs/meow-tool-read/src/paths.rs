//! 路径解析与展示（对齐 `src/agent/paths.ts` 与 `tools.ts` 的 `isInsideToolOutput`）。
//!
//! `meow-patch::resolve_tool_path` 只覆盖补丁路径（不含 `extraRoots`），而只读工具必须
//! 支持用户显式附加的根；这里按 Node 逐条复刻，错误文案也照抄——它会原样进工具输出。
//!
//! 三条分支与 Node 一一对应：
//! - `allowOutsideWorkspace`：纯词法 `path.resolve(workspace, target)`，不做 realpath；
//! - 默认：realpath 后判包含（`resolveWithinWorkspace`）；
//! - 落到应用数据目录（`~/.meowcode`）或 `extraRoots` 内时放行。

use std::path::{Component, Path, PathBuf};

use meow_tool_core::TOOL_OUTPUT_DIR;

/// 应用自己的用户数据根（`~/.meowcode`）。Node 用 `os.homedir()`，Rust 侧按平台环境变量取。
fn app_data_root() -> PathBuf {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    Path::new(&home).join(".meowcode")
}

fn is_separator(character: char) -> bool {
    character == '/' || (cfg!(windows) && character == '\\')
}

/// Node 的 `fs.realpath` 返回普通形式（`C:\...`），Rust 的 `canonicalize` 在 Windows 上
/// 返回 `\\?\C:\...` 的 verbatim 形式——工具输出（如 `scandir '<路径>'`）会原样出现，
/// 必须剥掉才与 Node 一致。
pub(crate) fn strip_verbatim(path: PathBuf) -> PathBuf {
    if !cfg!(windows) {
        return path;
    }
    let text = path.to_string_lossy().into_owned();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path
}

/// `path.resolve(value)` 的子集：相对路径接当前目录，消解 `.` 与 `..`。
pub fn resolve_absolute(path: &Path) -> PathBuf {
    let base = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for component in base.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Windows 上路径比较不区分大小写（Node 的 `path.relative` 也是）。
fn component_eq(left: Component, right: Component) -> bool {
    if cfg!(windows) {
        left.as_os_str().to_string_lossy().to_lowercase()
            == right.as_os_str().to_string_lossy().to_lowercase()
    } else {
        left == right
    }
}

fn components(path: &Path) -> Vec<Component<'_>> {
    path.components().collect()
}

/// `path.relative(from, to)`：两侧都先 `resolve`。
///
/// 跨盘符（Windows）时 Node 直接回 `to`，这里同样处理——「工作区在 C 盘、目标在 D 盘」
/// 在只读工具里只有 `displayPath` 会碰到，必须与 Node 一样回绝对路径而不是一串 `..`。
pub fn path_relative(from: &Path, to: &Path) -> String {
    let from = resolve_absolute(from);
    let to = resolve_absolute(to);
    if from == to {
        return String::new();
    }
    let from_parts = components(&from);
    let to_parts = components(&to);
    // 根不同（盘符 / UNC）→ Node 直接回 to
    if !component_eq(from_parts[0], to_parts[0]) {
        return to.to_string_lossy().into_owned();
    }
    let mut common = 0;
    while common < from_parts.len()
        && common < to_parts.len()
        && component_eq(from_parts[common], to_parts[common])
    {
        common += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..from_parts.len() {
        parts.push("..".to_owned());
    }
    for component in &to_parts[common..] {
        parts.push(component.as_os_str().to_string_lossy().into_owned());
    }
    parts.join(std::path::MAIN_SEPARATOR_STR)
}

/// `path.isAbsolute(value)`（只用于 `relative` 的结果串）。
fn is_absolute_string(value: &str) -> bool {
    let path = Path::new(value);
    if path.is_absolute() {
        return true;
    }
    // Windows 的 `\foo`（无盘符）Node 也算绝对
    value.chars().next().is_some_and(is_separator)
}

/// Node 的 libuv 错误文案：`${code}: ${message}, ${syscall} '${path}'`。
///
/// 这段文字会原样进工具输出（`executeTool` 的 catch 只取 `error.message`），
/// 所以不能直接用 Rust 的 `io::Error::to_string()`——那是完全不同的英文。
pub fn fs_error_message(syscall: &str, path: &str, error: &std::io::Error) -> String {
    let (code, message) = match error.kind() {
        std::io::ErrorKind::NotFound => ("ENOENT", "no such file or directory"),
        std::io::ErrorKind::PermissionDenied => ("EACCES", "permission denied"),
        std::io::ErrorKind::AlreadyExists => ("EEXIST", "file already exists"),
        std::io::ErrorKind::NotADirectory => ("ENOTDIR", "not a directory"),
        std::io::ErrorKind::IsADirectory => ("EISDIR", "illegal operation on a directory"),
        _ => return format!("{error}"),
    };
    format!("{code}: {message}, {syscall} '{path}'")
}

/// `containsLexically`：两侧都必须是绝对路径。
pub fn contains_lexically(base: &Path, target: &Path) -> bool {
    let relative = path_relative(base, target);
    relative.is_empty() || (!relative.starts_with("..") && !is_absolute_string(&relative))
}

/// 尾部尚不存在的路径：向上找到最近存在的祖先做 realpath，再把缺失段拼回去。
/// 非 ENOENT 的错误回退词法路径（Node 的 `canonicalPathSync` 就是这么退的）。
fn realpath_with_missing_segments(target: &Path) -> PathBuf {
    let resolved = resolve_absolute(target);
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut current = resolved.clone();
    loop {
        match std::fs::canonicalize(&current) {
            Ok(real) => {
                let mut out = strip_verbatim(real);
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
            Err(_) => return resolved,
        }
    }
}

/// `canonicalPathSync`：展开 8.3 短名与 junction。
pub fn canonical_path_sync(value: &Path) -> PathBuf {
    realpath_with_missing_segments(value)
}

/// `isWithinWorkspace`：先按词法判一次，再按真实路径判一次。
pub fn is_within_workspace(workspace: &Path, target: &Path) -> bool {
    meow_store::paths::is_within_workspace(workspace, target)
}

/// 工作区本身可能是 junction / 8.3 短路径；不存在时回退词法路径。
fn canonical_workspace(workspace: &Path) -> PathBuf {
    let resolved = resolve_absolute(workspace);
    std::fs::canonicalize(&resolved)
        .map(strip_verbatim)
        .unwrap_or(resolved)
}

/// `resolveWithinWorkspace`：realpath 后判包含，越界抛 `Path is outside the workspace: ${target}`。
pub fn resolve_within_workspace(workspace: &Path, target: &str) -> Result<PathBuf, String> {
    let real_workspace = canonical_workspace(workspace);
    let joined = resolve_absolute(&workspace.join(target));
    let real_target = realpath_with_missing_segments(&joined);
    if !is_within_workspace(&real_workspace, &real_target) {
        return Err(format!("Path is outside the workspace: {target}"));
    }
    Ok(real_target)
}

fn is_within_app_data_root(target: &Path) -> bool {
    let root = app_data_root();
    !root.as_os_str().is_empty() && is_within_workspace(&root, target)
}

/// `resolveToolPath(workspace, target, allowOutsideWorkspace, extraRoots)`。
pub fn resolve_tool_path(
    workspace: &Path,
    target: &str,
    allow_outside_workspace: bool,
    extra_roots: &[String],
) -> Result<PathBuf, String> {
    let joined = workspace.join(target);
    if allow_outside_workspace {
        return Ok(resolve_absolute(&joined));
    }
    match resolve_within_workspace(workspace, target) {
        Ok(resolved) => Ok(resolved),
        Err(error) => {
            // 应用数据目录是可信根：读写记忆 / 技能 / 插件配置不该要求切到完全访问模式。
            // 仍然 realpath 后再判一次，目录内指向外部的软链接照旧被拒。
            let absolute = resolve_absolute(&joined);
            if is_within_app_data_root(&absolute) {
                let real = realpath_with_missing_segments(&absolute);
                if is_within_app_data_root(&real) {
                    return Ok(real);
                }
            }
            if !extra_roots.is_empty() {
                let real_target = realpath_with_missing_segments(&absolute);
                for root in extra_roots {
                    let real_root =
                        realpath_with_missing_segments(&resolve_absolute(Path::new(root)));
                    if contains_lexically(&real_root, &real_target) {
                        // 注意：Node 这里返回的是**词法** absolute，不是 realpath
                        return Ok(absolute);
                    }
                }
            }
            Err(error)
        }
    }
}

/// `displayPath`：工作区内回相对路径（含 `.`），越界回绝对路径。
pub fn display_path(workspace: &Path, target: &Path) -> String {
    let base = resolve_absolute(workspace);
    let resolved = resolve_absolute(&base.join(target));
    if contains_lexically(&base, &resolved) {
        let relative = path_relative(&base, &resolved);
        return if relative.is_empty() {
            ".".to_owned()
        } else {
            relative
        };
    }
    // 短路径 / junction 工作区：目标已被 realpath 展开，按真实路径重新算相对位置
    let real_base = canonical_path_sync(&base);
    let real_resolved = canonical_path_sync(&resolved);
    if contains_lexically(&real_base, &real_resolved) {
        let relative = path_relative(&real_base, &real_resolved);
        return if relative.is_empty() {
            ".".to_owned()
        } else {
            relative
        };
    }
    resolved.to_string_lossy().into_owned()
}

/// `isInsideToolOutput`：目标是否已经落在工具输出的落盘目录里。
///
/// 读产物不该再生成新产物（会无限增殖），所以 `read_file` 读落盘文件时不再落第二份。
pub fn is_inside_tool_output(workspace: &Path, file: &Path) -> bool {
    let dir = TOOL_OUTPUT_DIR.replace('\\', "/");
    let matches = |base: &Path, target: &Path| {
        let relative = path_relative(base, target);
        if relative.is_empty() || relative.starts_with("..") || is_absolute_string(&relative) {
            return false;
        }
        let normalized = relative.replace('\\', "/");
        normalized == dir || normalized.starts_with(&format!("{dir}/"))
    };
    let resolved_workspace = resolve_absolute(workspace);
    let resolved_file = resolve_absolute(file);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_paths_use_the_platform_separator() {
        let base = Path::new(if cfg!(windows) { r"C:\ws" } else { "/ws" });
        assert_eq!(
            path_relative(base, &base.join("a").join("b")),
            "a\\b".replace('\\', std::path::MAIN_SEPARATOR_STR).as_str()
        );
        assert_eq!(path_relative(base, base), "");
        assert_eq!(path_relative(&base.join("a"), base), "..".to_owned());
    }

    #[test]
    fn contains_lexically_keeps_the_dotdot_prefix_quirk() {
        let base = Path::new(if cfg!(windows) { r"C:\ws" } else { "/ws" });
        // `..foo` 是普通文件名，但 Node 的 `relative.startsWith("..")` 会把它判成越界
        assert!(!contains_lexically(base, &base.join("..foo")));
        assert!(contains_lexically(base, &base.join("a.txt")));
        assert!(contains_lexically(base, base));
    }
}
