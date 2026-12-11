//! `node:path` 的 Windows 子集：`path.isAbsolute` / `path.resolve`。
//!
//! 回滚计划里的展示路径可能是相对的（工作区内）或绝对的（full 模式写的文件）；
//! 判断与解析必须和 Node 一致——尤其是 Windows 上 `"/x"` 也算绝对路径，而
//! `Path::is_absolute` 不这么认为。

/// `path.isAbsolute`（win32 语义在 Windows 上生效）。
pub fn is_absolute(value: &str) -> bool {
    let bytes = value.as_bytes();
    #[cfg(windows)]
    {
        if value.starts_with('/') || value.starts_with('\\') {
            return true;
        }
        bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes[2] == b'/' || bytes[2] == b'\\')
    }
    #[cfg(not(windows))]
    {
        value.starts_with('/')
    }
}

/// `path.resolve(value)`：相对路径接当前目录，消解 `.` / `..`，分隔符归一。
pub fn resolve(value: &str) -> String {
    #[cfg(windows)]
    let native = value.replace('/', "\\");
    #[cfg(not(windows))]
    let native = value.to_owned();

    #[cfg(windows)]
    let absolute = native.starts_with('\\') || native.as_bytes().get(1) == Some(&b':');
    #[cfg(not(windows))]
    let absolute = native.starts_with('/');
    let full = if absolute {
        native
    } else {
        let cwd = std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!("{cwd}{}{native}", std::path::MAIN_SEPARATOR)
    };

    #[cfg(windows)]
    let (prefix, rest) = match full.as_bytes() {
        [b'\\', b'\\', ..] => {
            let mut parts = full.splitn(4, '\\');
            parts.next();
            let server = parts.next().unwrap_or_default();
            let share = parts.next().unwrap_or_default();
            (
                format!("\\\\{server}\\{share}\\"),
                parts.next().unwrap_or_default().to_owned(),
            )
        }
        [drive, b':', ..] => (
            format!("{}:\\", *drive as char),
            full[2..].trim_start_matches('\\').to_owned(),
        ),
        _ => (String::from("\\"), full.trim_start_matches('\\').to_owned()),
    };
    #[cfg(not(windows))]
    let (prefix, rest) = (String::from("/"), full.trim_start_matches('/').to_owned());

    let mut parts: Vec<&str> = Vec::new();
    for segment in rest.split(std::path::MAIN_SEPARATOR) {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            name => parts.push(name),
        }
    }
    if parts.is_empty() {
        prefix
    } else {
        prefix + &parts.join(std::path::MAIN_SEPARATOR_STR)
    }
}

/// `path.resolve(base, value)`。
pub fn resolve_join(base: &str, value: &str) -> String {
    let separator = if base.ends_with(std::path::MAIN_SEPARATOR) || base.ends_with('/') {
        ""
    } else {
        std::path::MAIN_SEPARATOR_STR
    };
    resolve(&format!("{base}{separator}{value}"))
}

/// 回滚里展示路径 → 磁盘绝对路径（`path.isAbsolute(p) ? p : path.resolve(cwd, p)`）。
pub fn resolve_target(cwd: &str, path: &str) -> String {
    if is_absolute(path) {
        resolve(path)
    } else {
        resolve_join(cwd, path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absolute_matches_node_win32() {
        assert!(is_absolute("C:\\x"));
        assert!(is_absolute("C:/x"));
        assert!(!is_absolute("C:x"));
        assert!(!is_absolute("x"));
        #[cfg(windows)]
        {
            assert!(is_absolute("/x"));
            assert!(is_absolute("\\\\server\\share\\x"));
        }
    }

    #[cfg(windows)]
    #[test]
    fn resolve_normalizes_and_joins() {
        assert_eq!(resolve("D:/a/./b/../c"), "D:\\a\\c");
        assert_eq!(resolve_join("D:\\ws", "a/b.txt"), "D:\\ws\\a\\b.txt");
        assert_eq!(resolve_join("D:\\ws\\", "a.txt"), "D:\\ws\\a.txt");
        assert_eq!(resolve("D:\\"), "D:\\");
    }
}
