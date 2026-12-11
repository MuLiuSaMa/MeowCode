//! Node `fs.mkdir(path, { recursive: true })` 的等价实现。
//!
//! 不能直接用 `std::fs::create_dir_all`：两者在失败时给的信息完全不同，而这段文案会原样
//! 回给模型。实测（Windows 11 + Node 24）：
//!
//! | 请求                        | Node                                                    | `create_dir_all` |
//! |-----------------------------|---------------------------------------------------------|------------------|
//! | `f.txt`（本身是文件）        | `EEXIST: file already exists, mkdir '<…>\f.txt'`         | AlreadyExists ✓  |
//! | `f.txt/sub`、`f.txt/a/b`    | `ENOTDIR: not a directory, mkdir '<…>\f.txt'`            | AlreadyExists ✗  |
//! | `d/inner.txt/x`             | `ENOTDIR: not a directory, mkdir '<…>\d\inner.txt'`      | AlreadyExists ✗  |
//!
//! 也就是说 Node 报的是**最深的那个「已存在但不是目录」的祖先**，而不是请求路径本身。
//! 差这一处，模型就不知道该去改哪个路径。

use std::io;
use std::path::{Path, PathBuf};

use crate::io_error;

/// 递归建目录；失败时返回 Node 风格的整条消息。
pub fn mkdir_recursive(path: &Path) -> Result<(), String> {
    // 先向上找到最深的已存在祖先：它决定是「直接成功」「EEXIST」还是「ENOTDIR」。
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut current: PathBuf = path.to_path_buf();
    let anchor: PathBuf = loop {
        match std::fs::metadata(&current) {
            Ok(metadata) => {
                if metadata.is_dir() {
                    break current;
                }
                let message = if missing.is_empty() {
                    io_error::synthetic("EEXIST", "file already exists", "mkdir", &current)
                } else {
                    io_error::synthetic("ENOTDIR", "not a directory", "mkdir", &current)
                };
                return Err(message);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(parent) = current.parent().map(Path::to_path_buf) else {
                    // 已经到根：交给下面的逐级创建去报真实的系统错误
                    break current;
                };
                if parent == current {
                    break current;
                }
                let Some(name) = current.file_name().map(|name| name.to_os_string()) else {
                    break current;
                };
                missing.push(name);
                current = parent;
            }
            Err(error) => return Err(io_error::message(&error, "mkdir", &current)),
        }
    };

    let mut target = anchor;
    for segment in missing.iter().rev() {
        target.push(segment);
        match std::fs::create_dir(&target) {
            Ok(()) => {}
            // 并发下别人先建好了：目录就当成功，文件照旧报错
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if std::fs::metadata(&target).is_ok_and(|meta| meta.is_dir()) {
                    continue;
                }
                return Err(io_error::message(&error, "mkdir", &target));
            }
            Err(error) => return Err(io_error::message(&error, "mkdir", &target)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("meow-write-mkdir-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn nested_missing_directories_are_created() {
        let dir = temp_dir("nested");
        mkdir_recursive(&dir.join("n1").join("n2").join("n3")).unwrap();
        assert!(dir.join("n1").join("n2").join("n3").is_dir());
        // 已存在的目录重复调用不报错
        mkdir_recursive(&dir.join("n1")).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_at_the_requested_path_is_eexist() {
        let dir = temp_dir("eexist");
        std::fs::write(dir.join("f.txt"), "x").unwrap();
        let error = mkdir_recursive(&dir.join("f.txt")).unwrap_err();
        assert!(
            error.starts_with("EEXIST: file already exists, mkdir '"),
            "{error}"
        );
        assert!(error.ends_with("f.txt'"), "{error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_ancestor_is_enotdir_at_that_ancestor() {
        let dir = temp_dir("enotdir");
        std::fs::write(dir.join("f.txt"), "x").unwrap();
        std::fs::create_dir(dir.join("d")).unwrap();
        std::fs::write(dir.join("d").join("inner.txt"), "y").unwrap();

        let error = mkdir_recursive(&dir.join("f.txt").join("a").join("b")).unwrap_err();
        assert!(
            error.starts_with("ENOTDIR: not a directory, mkdir '"),
            "{error}"
        );
        assert!(error.ends_with("f.txt'"), "{error}");

        let error = mkdir_recursive(&dir.join("d").join("inner.txt").join("x")).unwrap_err();
        assert!(error.ends_with("inner.txt'"), "{error}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
