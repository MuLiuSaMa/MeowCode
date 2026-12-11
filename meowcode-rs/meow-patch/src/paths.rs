//! 工具路径解析（对齐 `src/agent/paths.ts` 的 `resolveToolPath`，不含 `extraRoots`）。
//!
//! 补丁的每个目标都要过这一关：越界与指向外部的 junction / 软链接直接拒绝，
//! 目录目标由 `planPatch` 自己再判一次。这里只负责「解析 + 边界」。
//!
//! 三条分支与 Node 一一对应：
//! - `allowOutsideWorkspace`：纯词法 `path.resolve(workspace, target)`，不做 realpath；
//! - 默认：realpath 后判包含（`resolveWithinWorkspace`）；
//! - 落到应用数据目录（`~/.meowcode`）时放行——读写记忆 / 技能不该要求切到完全访问模式。

use std::path::{Component, Path, PathBuf};

use meow_store::paths::{is_within_workspace, resolve_within_workspace};

/// 应用自己的用户数据根（`~/.meowcode`）。Node 用 `os.homedir()`，Rust 侧按平台环境变量取。
fn app_data_root() -> PathBuf {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    Path::new(&home).join(".meowcode")
}

/// `path.resolve(value)` 的子集：相对路径接当前目录，消解 `.` 与 `..`。
fn resolve_lexical(path: &Path) -> PathBuf {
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

/// 尾部尚不存在的路径：向上找到最近存在的祖先做 realpath，再把缺失段拼回去。
/// Node 的 `realpathWithMissingSegments`；`meow-store` 里的同名函数是私有的，这里复刻一份。
fn realpath_with_missing_segments(target: &Path) -> std::io::Result<PathBuf> {
    let resolved = resolve_lexical(target);
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut current = resolved.clone();
    loop {
        match std::fs::canonicalize(&current) {
            Ok(real) => {
                let mut out = real;
                for segment in missing.iter().rev() {
                    out.push(segment);
                }
                return Ok(out);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(parent) = current.parent().map(Path::to_path_buf) else {
                    return Ok(resolved);
                };
                if parent == current {
                    return Ok(resolved);
                }
                let Some(name) = current.file_name() else {
                    return Ok(resolved);
                };
                missing.push(name.to_os_string());
                current = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

/// `resolveToolPath(workspace, target, allowOutsideWorkspace)`。
pub fn resolve_tool_path(
    workspace: &Path,
    target: &str,
    allow_outside_workspace: bool,
) -> Result<PathBuf, String> {
    let joined = workspace.join(target);
    if allow_outside_workspace {
        return Ok(resolve_lexical(&joined));
    }
    match resolve_within_workspace(workspace, Path::new(target)) {
        Ok(resolved) => Ok(resolved),
        Err(error) => {
            // 应用数据目录是可信根；仍然 realpath 后再判一次，目录内指向外部的软链接照旧被拒。
            let absolute = resolve_lexical(&joined);
            let root = app_data_root();
            if is_within_workspace(&root, &absolute) {
                let real =
                    realpath_with_missing_segments(&absolute).unwrap_or_else(|_| absolute.clone());
                if is_within_workspace(&root, &real) {
                    return Ok(real);
                }
            }
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("meow-patch-paths-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn relative_targets_resolve_inside_the_workspace() {
        let workspace = temp_dir("inside");
        fs::create_dir_all(workspace.join("src")).unwrap();
        let resolved = resolve_tool_path(&workspace, "src/a.ts", false).unwrap();
        assert_eq!(resolved, workspace.join("src").join("a.ts"));
        fs::remove_dir_all(&workspace).unwrap();
    }

    #[test]
    fn escaping_the_workspace_is_rejected_unless_allowed() {
        let workspace = temp_dir("escape");
        let error = resolve_tool_path(&workspace, "../outside.txt", false).unwrap_err();
        assert_eq!(error, "Path is outside the workspace: ../outside.txt");
        let allowed = resolve_tool_path(&workspace, "../outside.txt", true).unwrap();
        assert_eq!(allowed, workspace.parent().unwrap().join("outside.txt"));
        fs::remove_dir_all(&workspace).unwrap();
    }

    #[test]
    fn allow_outside_is_purely_lexical() {
        let workspace = temp_dir("lexical");
        // 目标尚不存在：允许模式下不做 realpath，只消解 ..
        let resolved = resolve_tool_path(&workspace, "a/../b.txt", true).unwrap();
        assert_eq!(resolved, workspace.join("b.txt"));
        fs::remove_dir_all(&workspace).unwrap();
    }
}
