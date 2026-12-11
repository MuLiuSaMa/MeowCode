//! 路径守卫（↔ `git.ts` 的 `normalizeRepoPath` / `assertInsideWorkspace` 与
//! `src/agent/paths.ts` 的 `canonicalPathSync`）。
//!
//! 两件事必须和 Node 逐字一致：
//! - `path.relative` 的 Windows 语义：大小写不敏感比较、跨盘符返回绝对路径；
//! - `realpathSync.native` 的展开结果：8.3 短名 / junction 要展开，尾部不存在的段要拼回去。

use std::path::{Component, Path};

use meow_store::js::{resolve_path, trim_js};

use crate::error::{GitError, GitErrorCode};

pub(crate) fn invalid_path(message: impl Into<String>) -> GitError {
    GitError::new(GitErrorCode::InvalidPath, message)
}

/// `path.isAbsolute` 加 `git.ts` 里两条平台无关的写法：`C:/`、`\\`。
pub(crate) fn is_absolute_like(value: &str) -> bool {
    let bytes = value.as_bytes();
    let drive_abs = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\');
    let unc = value.starts_with("\\\\");
    let platform = if cfg!(windows) {
        value.starts_with('/') || value.starts_with('\\')
    } else {
        value.starts_with('/')
    };
    platform || drive_abs || unc
}

/// revision 白名单：必须以字母数字开头（否则 `-x` 会被 git 当成选项），
/// 只允许 ref/相对引用里常见的字符。`^` `~` `@{}` 这类写法仍然支持。
pub fn is_valid_revision(text: &str) -> bool {
    if !text.is_ascii() {
        return false;
    }
    if !(4..=120).contains(&text.len()) {
        return false;
    }
    let bytes = text.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return false;
    }
    bytes[1..].iter().all(|byte| {
        byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'^' | b'~' | b'.' | b'-' | b'_' | b'/' | b'@' | b'{' | b'}'
            )
    })
}

/// `path.resolve(root, relative)`：拼上根目录再消解 `.` / `..`。
pub(crate) fn resolve_abs(root: &str, relative: &str) -> String {
    let separator = std::path::MAIN_SEPARATOR;
    let joined = format!("{root}{separator}{relative}");
    resolve_path(&joined).unwrap_or(joined)
}

/// 把路径拆成（前缀, 普通段）；前缀含根分隔符（`D:\`、`/`、`\\server\share\`）。
fn split_components(path: &Path) -> Option<(String, Vec<String>)> {
    let mut prefix = String::new();
    let mut normals: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(value) => {
                prefix = value.as_os_str().to_string_lossy().into_owned();
            }
            Component::RootDir => prefix.push(std::path::MAIN_SEPARATOR),
            Component::CurDir => {}
            Component::ParentDir => {
                normals.pop();
            }
            Component::Normal(name) => normals.push(name.to_string_lossy().into_owned()),
        }
    }
    if prefix.is_empty() {
        None
    } else {
        Some((prefix, normals))
    }
}

fn text_eq(left: &str, right: &str) -> bool {
    if cfg!(windows) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

fn join_components(parts: &[String]) -> String {
    parts.join(std::path::MAIN_SEPARATOR_STR)
}

/// `path.relative(from, to)` 的子集：两侧都是绝对路径（调用方已 resolve）。
pub fn relative_path(from: &str, to: &str) -> String {
    let (Some((from_prefix, from_normals)), Some((to_prefix, to_normals))) = (
        split_components(Path::new(from)),
        split_components(Path::new(to)),
    ) else {
        return to.to_owned();
    };
    // 跨盘符 / 不同 UNC 共享：Node 直接回绝对路径
    if !text_eq(&from_prefix, &to_prefix) {
        return to.to_owned();
    }
    let mut common = 0;
    while common < from_normals.len()
        && common < to_normals.len()
        && text_eq(&from_normals[common], &to_normals[common])
    {
        common += 1;
    }
    let mut segments: Vec<String> = Vec::new();
    segments.extend(std::iter::repeat_n(
        "..".to_owned(),
        from_normals.len() - common,
    ));
    segments.extend(to_normals[common..].iter().cloned());
    join_components(&segments)
}

/// `canonicalPathSync`：展开 8.3 短名与 junction；尾部尚不存在的路径向上找到最近存在的
/// 祖先再拼回去。非 ENOENT 的读取失败回退词法路径（Node 的行为）。
pub fn canonical_path_sync(value: &str) -> String {
    let Some(resolved) = resolve_path(value) else {
        return value.to_owned();
    };
    let mut missing: Vec<String> = Vec::new();
    let mut current = resolved.clone();
    loop {
        match std::fs::canonicalize(&current) {
            Ok(real) => {
                let mut out = strip_verbatim(&real.to_string_lossy());
                for segment in missing.iter().rev() {
                    if !out.ends_with(std::path::MAIN_SEPARATOR) {
                        out.push(std::path::MAIN_SEPARATOR);
                    }
                    out.push_str(segment);
                }
                return out;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let path = Path::new(&current);
                let Some(parent) = path.parent() else {
                    return resolved;
                };
                if parent == path {
                    // 已经到根了还找不到：保持词法路径
                    return resolved;
                }
                let Some(name) = path.file_name() else {
                    return resolved;
                };
                missing.push(name.to_string_lossy().into_owned());
                current = parent.to_string_lossy().into_owned();
            }
            Err(_) => return resolved,
        }
    }
}

/// `fs::canonicalize` 在 Windows 上返回 `\\?\D:\...`；Node 的 `realpathSync.native`
/// 不带这个前缀，两边要能按字符串比较就必须剥掉。
fn strip_verbatim(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        return rest.to_owned();
    }
    path.to_owned()
}

/// 拒绝 NUL/换行/绝对路径/`..`，并确认落在给定根内。返回 posix 相对路径。
pub fn normalize_repo_path(root: &str, raw: &str, label: &str) -> Result<String, GitError> {
    let value = trim_js(raw);
    if value.is_empty() {
        return Err(invalid_path(format!("{label} must not be empty.")));
    }
    if value.contains(['\0', '\n', '\r']) {
        return Err(invalid_path(format!(
            "{label} contains control characters."
        )));
    }
    if is_absolute_like(value) {
        return Err(invalid_path(format!(
            "{label} must be repository-relative."
        )));
    }
    let normalized = value.replace('\\', "/");
    if normalized.split('/').any(|segment| segment == "..") {
        return Err(invalid_path(format!(
            "{label} must not traverse outside the repository."
        )));
    }
    let absolute = resolve_abs(root, &normalized);
    let relative = relative_path(root, &absolute);
    if relative.starts_with("..") || is_absolute_like(&relative) {
        return Err(invalid_path(format!(
            "{label} resolves outside the repository."
        )));
    }
    Ok(relative.replace('\\', "/"))
}

/// 破坏性操作（discard / resolve）只允许工作区内路径：工作区是子目录时不能悄悄丢掉
/// 看不见的改动。两侧都先 `canonicalPathSync`，否则 8.3 短路径 / junction 会误判。
pub fn assert_inside_workspace(
    root: &str,
    workspace: &str,
    relative: &str,
) -> Result<(), GitError> {
    let target = resolve_abs(&canonical_path_sync(root), relative);
    let rel = relative_path(&canonical_path_sync(workspace), &target);
    if rel.starts_with("..") || is_absolute_like(&rel) {
        return Err(invalid_path(
            "Destructive operations are limited to files inside the workspace.",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revisions_need_the_same_character_class_as_node() {
        assert!(is_valid_revision("HEAD"));
        assert!(is_valid_revision("HEAD~1"));
        assert!(is_valid_revision("a1b2c3d"));
        assert!(is_valid_revision("main@{1}"));
        assert!(!is_valid_revision("abc"));
        assert!(!is_valid_revision("-abc"));
        assert!(!is_valid_revision("a b cd"));
        assert!(!is_valid_revision("分支名字"));
    }

    #[test]
    fn repo_paths_reject_absolute_and_traversal() {
        let root = if cfg!(windows) { r"D:\ws" } else { "/ws" };
        assert!(normalize_repo_path(root, "src/a.ts", "path").is_ok());
        assert_eq!(
            normalize_repo_path(root, "  ", "path").unwrap_err().message,
            "path must not be empty."
        );
        assert_eq!(
            normalize_repo_path(root, "../x", "path")
                .unwrap_err()
                .message,
            "path must not traverse outside the repository."
        );
        assert_eq!(
            normalize_repo_path(root, "C:/x", "path")
                .unwrap_err()
                .message,
            "path must be repository-relative."
        );
        assert_eq!(
            normalize_repo_path(root, "/x", "path").unwrap_err().message,
            "path must be repository-relative."
        );
        assert_eq!(
            normalize_repo_path(root, "a\nb", "path")
                .unwrap_err()
                .message,
            "path contains control characters."
        );
    }

    #[test]
    fn repo_paths_use_forward_slashes() {
        let root = if cfg!(windows) { r"D:\ws" } else { "/ws" };
        assert_eq!(
            normalize_repo_path(root, r"src\deep\file.ts", "path").unwrap(),
            "src/deep/file.ts"
        );
        assert_eq!(
            normalize_repo_path(root, "./src/x", "path").unwrap(),
            "src/x"
        );
        // Node 在 resolve 之前就拒绝任何 `..` 段（哪怕消解后还在仓库内）
        assert_eq!(
            normalize_repo_path(root, "src/../src/x", "path")
                .unwrap_err()
                .message,
            "path must not traverse outside the repository."
        );
    }

    #[test]
    fn relative_path_matches_node_shape() {
        if cfg!(windows) {
            assert_eq!(relative_path(r"D:\ws", r"D:\ws\a\b"), r"a\b");
            assert_eq!(relative_path(r"D:\ws\a", r"D:\ws\b"), r"..\b");
            assert_eq!(relative_path(r"D:\ws", r"D:\WS\a"), r"a");
            assert_eq!(relative_path(r"D:\ws", r"C:\x"), r"C:\x");
        } else {
            assert_eq!(relative_path("/ws", "/ws/a/b"), "a/b");
            assert_eq!(relative_path("/ws/a", "/ws/b"), "../b");
        }
    }

    #[test]
    fn canonical_paths_drop_the_verbatim_prefix() {
        let dir = std::env::temp_dir();
        let canonical = canonical_path_sync(&dir.to_string_lossy());
        if cfg!(windows) {
            assert!(
                !canonical.starts_with(r"\\?\"),
                "verbatim prefix must be stripped: {canonical}"
            );
        }
        // 尾部不存在的段会被拼回去
        let missing = canonical_path_sync(&dir.join("meow-git-does-not-exist/x").to_string_lossy());
        assert!(
            missing.ends_with("meow-git-does-not-exist/x")
                || missing.ends_with("meow-git-does-not-exist\\x")
        );
    }
}
