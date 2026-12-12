//! Node `path` 模块的移植（`win32` 与 `posix` 两套实现 + 按平台分发）。
//!
//! `src/lsp/` 里到处是 `path.extname` / `path.relative` / `path.resolve` / `path.join`，
//! 它们决定配置解析（扩展名归一）、格式化文案（`displayPath`）与诊断归属（工程根探测）。
//! Rust 标准库的 `Path` 在细节上并不等价（`relative` 的大小写处理、`join` 的 UNC 特判、
//! `extname` 对 `.foo` / `foo.` 的边界），所以这里照 Node 的算法逐条移植。
//!
//! 已知偏差：UNC 根（`\\server\share`）上的 `dirname` 尾部分隔符与 Node 差一个字符——
//! 本 crate 只在本地盘路径上跑，契约用例不覆盖 UNC 的 `dirname`。

use std::sync::OnceLock;

pub mod posix;
pub mod win32;

/// 当前平台是否是 Windows（对齐 `process.platform === "win32"`）。
pub const fn is_windows() -> bool {
    cfg!(windows)
}

/// `path.sep`。
pub fn sep() -> &'static str {
    if is_windows() { "\\" } else { "/" }
}

/// `path.delimiter`。
pub fn delimiter() -> char {
    if is_windows() { ';' } else { ':' }
}

pub fn is_absolute(path: &str) -> bool {
    if is_windows() {
        win32::is_absolute(path)
    } else {
        posix::is_absolute(path)
    }
}

pub fn normalize(path: &str) -> String {
    if is_windows() {
        win32::normalize(path)
    } else {
        posix::normalize(path)
    }
}

pub fn join(parts: &[&str]) -> String {
    if is_windows() {
        win32::join(parts)
    } else {
        posix::join(parts)
    }
}

pub fn resolve(parts: &[&str]) -> String {
    if is_windows() {
        win32::resolve(parts)
    } else {
        posix::resolve(parts)
    }
}

pub fn dirname(path: &str) -> String {
    if is_windows() {
        win32::dirname(path)
    } else {
        posix::dirname(path)
    }
}

pub fn basename(path: &str) -> String {
    if is_windows() {
        win32::basename(path)
    } else {
        posix::basename(path)
    }
}

pub fn extname(path: &str) -> &str {
    if is_windows() {
        win32::extname(path)
    } else {
        posix::extname(path)
    }
}

pub fn relative(from: &str, to: &str) -> String {
    if is_windows() {
        win32::relative(from, to)
    } else {
        posix::relative(from, to)
    }
}

/// `process.cwd()`；拿不到时回落到 `.`（Node 端同样有兜底）。
pub fn cwd() -> String {
    static CWD: OnceLock<String> = OnceLock::new();
    CWD.get_or_init(|| {
        std::env::current_dir()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".to_owned())
    })
    .clone()
}

/// `pathToFileURL(p).href`。
///
/// WHATWG 的 file URL 路径段只做「path percent-encode set」编码：C0 控制符、`"`、`#`、`<`、
/// `>`、`?`、`` ` ``、`{`、`}`、空格与非 ASCII（UTF-8 后逐字节大写十六进制）。`%` 也会被编码
/// （Node 的 `pathToFileURL("D:\\a%20b.ts")` 得到 `a%2520b.ts`——它不保留已有的转义序列）。
pub fn to_file_url(path: &str) -> String {
    to_file_url_with(path, is_windows())
}

/// 同上，但显式指定按哪套平台规则解析（契约用例按录制平台比对）。
pub fn to_file_url_with(path: &str, windows: bool) -> String {
    let mut resolved = if windows {
        win32::resolve(&[path])
    } else {
        posix::resolve(&[path])
    };
    // path.resolve 会去掉尾部分隔符，Node 会补回来。
    if !resolved.is_empty() {
        let last = resolved.chars().next_back().unwrap_or('/');
        if last == '/' || (windows && last == '\\') {
            resolved.push('/');
        }
    }

    let mut hostname = String::new();
    let url_path = if windows {
        let mut slashed = resolved.replace('\\', "/");
        // 盘符要补一个前导斜杠。
        let bytes: Vec<char> = slashed.chars().collect();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == ':' {
            slashed = format!("/{slashed}");
        }
        if let Some(rest) = slashed.strip_prefix("//") {
            let mut parts: Vec<&str> = rest.split('/').collect();
            hostname = parts.remove(0).to_owned();
            slashed = format!("/{}", parts.join("/"));
        }
        slashed
    } else {
        resolved
    };

    let host = if hostname.is_empty() {
        String::new()
    } else {
        format!("//{hostname}")
    };
    let mut out = String::from("file://");
    out.push_str(&host);
    for byte in url_path.as_bytes() {
        if is_url_path_encoded(*byte) {
            out.push_str(&format!("%{byte:02X}"));
        } else {
            out.push(*byte as char);
        }
    }
    out
}

fn is_url_path_encoded(byte: u8) -> bool {
    byte <= 0x1F
        || byte > 0x7E
        || matches!(
            byte,
            b' ' | b'"'
                | b'#'
                | b'%'
                | b'<'
                | b'>'
                | b'?'
                | b'['
                | b']'
                | b'^'
                | b'`'
                | b'{'
                | b'|'
                | b'}'
                | b'~'
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_matches_node_probe() {
        assert_eq!(win32::normalize("C:"), "C:.");
        assert_eq!(win32::normalize("C:\\"), "C:\\");
        assert_eq!(win32::normalize("C:/a"), "C:\\a");
        assert_eq!(win32::normalize("a1/b"), "a1\\b");
        assert_eq!(win32::normalize("C:foo"), "C:foo");
        assert_eq!(win32::normalize("/a/b"), "\\a\\b");
        assert_eq!(win32::normalize("a//b"), "a\\b");
        assert_eq!(win32::normalize("D:\\a\\b\\..\\c"), "D:\\a\\c");
        assert_eq!(win32::normalize(""), ".");
        assert_eq!(win32::normalize("a/"), "a\\");
        assert_eq!(win32::normalize("\\\\srv\\share\\x"), "\\\\srv\\share\\x");
        assert_eq!(win32::normalize("//a/b"), "\\\\a\\b\\");
        assert_eq!(win32::normalize("//a"), "\\a");
        assert_eq!(win32::normalize("//a/"), "\\a\\");
        assert_eq!(win32::normalize("//a//b"), "\\\\a\\b\\");
        assert_eq!(win32::normalize("//"), "\\");
        assert_eq!(win32::normalize("\\\\srv\\share"), "\\\\srv\\share\\");

        assert!(win32::is_absolute("C:/a"));
        assert!(!win32::is_absolute("C:"));
        assert!(!win32::is_absolute("C:foo"));
        assert!(!win32::is_absolute("a1/b"));
        assert!(win32::is_absolute("/a/b"));

        assert_eq!(win32::dirname("C:/a"), "C:/");
        assert_eq!(win32::dirname("a//b"), "a/");
        assert_eq!(win32::dirname("D:\\a\\b\\..\\c"), "D:\\a\\b\\..");
        assert_eq!(win32::dirname(""), ".");
        assert_eq!(win32::dirname(".."), ".");
        assert_eq!(win32::dirname("a/"), ".");

        assert_eq!(win32::basename("C:"), "");
        assert_eq!(win32::basename("a/"), "a");
        assert_eq!(win32::basename("C:foo"), "foo");
        assert_eq!(win32::basename("/"), "");

        assert_eq!(win32::extname(".foo"), "");
        assert_eq!(win32::extname("foo."), ".");
        assert_eq!(win32::extname("a.b.c"), ".c");
        assert_eq!(win32::extname(".."), "");
        assert_eq!(win32::extname("a..b"), ".b");
        assert_eq!(win32::extname(".a.b"), ".b");
        assert_eq!(win32::extname("foo.."), ".");
        assert_eq!(win32::extname("..."), ".");

        assert_eq!(
            win32::join(&[".meowcode", "lsp.json"]),
            ".meowcode\\lsp.json"
        );
        assert_eq!(win32::join(&["a", "", "b"]), "a\\b");
        assert_eq!(win32::join(&["//srv/share", "x"]), "\\\\srv\\share\\x");
        assert_eq!(win32::join(&["//a", "b"]), "\\\\a\\b\\");
        assert_eq!(win32::join(&[]), ".");

        assert_eq!(win32::relative("D:\\a\\b", "D:\\a\\c"), "..\\c");
        assert_eq!(win32::relative("D:\\a", "D:\\b"), "..\\b");
        assert_eq!(win32::relative("D:\\a", "C:\\a"), "C:\\a");
        assert_eq!(win32::relative("D:\\a\\b", "D:\\a"), "..");
        assert_eq!(win32::relative("D:\\a", "D:\\a"), "");

        assert_eq!(win32::resolve(&["D:\\a", "b", "c"]), "D:\\a\\b\\c");
        assert_eq!(win32::resolve(&["D:\\a\\b", "..", "c"]), "D:\\a\\c");
        assert_eq!(win32::resolve(&["D:\\a", "/x"]), "D:\\x");
        assert_eq!(win32::resolve(&["D:\\a", "D:b"]), "D:\\a\\b");
        // 没有盘符的绝对路径会继承 cwd 的盘符。
        let drive = cwd().chars().take(2).collect::<String>();
        assert_eq!(win32::resolve(&["/x", "y"]), format!("{drive}\\x\\y"));
    }

    #[test]
    fn posix_matches_node_probe() {
        assert_eq!(posix::normalize("/a/b"), "/a/b");
        assert_eq!(posix::normalize("a//b"), "a/b");
        assert_eq!(posix::normalize("/a/b/../c"), "/a/c");
        assert_eq!(posix::normalize(""), ".");
        assert_eq!(posix::normalize("a/"), "a/");
        assert_eq!(posix::normalize("//a"), "/a");
        assert_eq!(posix::dirname("//a"), "//");
        assert_eq!(posix::join(&["a", "b"]), "a/b");
        assert_eq!(posix::join(&[]), ".");
        assert_eq!(posix::relative("/a/b", "/a/c"), "../c");
        assert_eq!(posix::relative("/a", "/b"), "../b");
        assert_eq!(posix::relative("/a/b", "/a"), "..");
        assert_eq!(posix::relative("/a", "/a"), "");
    }

    #[test]
    fn file_urls_encode_like_whatwg() {
        assert_eq!(to_file_url("D:\\a b.ts"), "file:///D:/a%20b.ts");
        assert_eq!(
            to_file_url("D:\\中文.ts"),
            "file:///D:/%E4%B8%AD%E6%96%87.ts"
        );
        assert_eq!(to_file_url("D:\\a{b}`c.ts"), "file:///D:/a%7Bb%7D%60c.ts");
        assert_eq!(to_file_url("D:\\a\"b<c>.ts"), "file:///D:/a%22b%3Cc%3E.ts");
    }
}
