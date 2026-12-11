//! `node:path` 的判定子集：`path.resolve(dir, value)`、`path.relative` 的「是否在目录内」。
//!
//! 只做词法归一（`.` / `..` / 分隔符），不碰文件系统，也不解析符号链接——与 Node 的
//! `path.resolve` 一致。Windows 上比较不区分大小写（Node 的 `path.win32.relative` 也是）。
//!
//! 已知偏差：Node 的 `path.relative` 会把**相对**的父目录按 `process.cwd()` 解析；
//! 这里要求调用方传绝对路径（server 的 workspace / home 都是绝对路径）。

use std::path::{Component, Path, PathBuf};

/// `path.resolve(path)`：消解 `.` / `..`，保留根与盘符。
pub fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut rooted = false;
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => {
                out.push(std::path::MAIN_SEPARATOR_STR);
                rooted = true;
            }
            Component::CurDir => {}
            Component::ParentDir => {
                // 根之上的 `..` 被丢弃（Node 的 path.resolve 同语义）
                if !out.pop() && !rooted {
                    out.push("..");
                }
            }
            Component::Normal(name) => out.push(name),
        }
    }
    out
}

/// `path.resolve(dir, value)`：`value` 是绝对路径时直接用它，否则接在 `dir` 后面。
pub fn resolve_from(dir: &Path, value: &str) -> PathBuf {
    let candidate = Path::new(value);
    if is_absolute(candidate) {
        normalize_path(candidate)
    } else {
        normalize_path(&dir.join(candidate))
    }
}

fn is_absolute(path: &Path) -> bool {
    #[cfg(windows)]
    {
        path.is_absolute() || path.has_root()
    }
    #[cfg(not(windows))]
    {
        path.is_absolute()
    }
}

fn comparable(path: &Path) -> Vec<String> {
    path.components()
        .map(|component| {
            let text = component.as_os_str().to_string_lossy().into_owned();
            #[cfg(windows)]
            {
                text.to_lowercase()
            }
            #[cfg(not(windows))]
            {
                text
            }
        })
        .collect()
}

/// `isInside(parent, child)`：`path.relative(parent, child)` 非空、不以 `..` 开头、不是绝对路径。
pub fn is_inside(parent: &Path, child: &Path) -> bool {
    let parent = comparable(&normalize_path(parent));
    let child = comparable(&normalize_path(child));
    child.len() > parent.len()
        && parent
            .iter()
            .zip(child.iter())
            .all(|(left, right)| left == right)
}

/// `fs.stat(path).isFile()`：跟随符号链接；任何错误都当作不存在。
pub fn is_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|meta| meta.is_file())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_segments_are_resolved_lexically() {
        let dir = Path::new("/a/b");
        assert_eq!(
            resolve_from(dir, "../c/x.ts"),
            normalize_path(Path::new("/a/c/x.ts"))
        );
        assert_eq!(
            resolve_from(dir, "./x.ts"),
            normalize_path(Path::new("/a/b/x.ts"))
        );
    }

    #[test]
    fn equal_and_sibling_paths_are_not_inside() {
        assert!(!is_inside(Path::new("/a/b"), Path::new("/a/b")));
        assert!(!is_inside(Path::new("/a/b"), Path::new("/a/bb/x.ts")));
        assert!(!is_inside(Path::new("/a/b"), Path::new("/a")));
        assert!(is_inside(Path::new("/a/b"), Path::new("/a/b/x.ts")));
        assert!(is_inside(Path::new("/a/b"), Path::new("/a/b/c/../x.ts")));
    }
}
