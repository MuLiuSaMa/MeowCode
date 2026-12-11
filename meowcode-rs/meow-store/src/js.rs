//! 与 JavaScript 语义对齐的小工具。
//!
//! 这些函数存在的唯一理由是「结果要和 Node 端逐字节一样」。Rust 标准库的对应物在边界上
//! 语义不同——UTF-8 与 UTF-16、White_Space 与 `\s`、大小写映射的上下文规则、文件时间的
//! 换算——差一个码元偏移或少一处命中，契约测试就会红。
//!
//! 已知不对齐、且刻意不处理的地方：
//! - 十六进制数字字面量（`Number("0x10")`）按 NaN 处理；
//! - 排序用字节序而不是 ICU 的 localeCompare。时间戳是 ISO 串，两者一致；只有并列时
//!   文件路径里含非 ASCII 或大小写混排才可能不同。

/// 字符串的 UTF-16 码元长度：JS 的 `String.prototype.length`。
pub fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

/// JS `\s` 的字符集：比 Rust 的 `char::is_whitespace` 多 U+FEFF、少 U+0085。
pub fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200A}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202F}'
                | '\u{205F}'
                | '\u{3000}'
                | '\u{FEFF}'
    )
}

/// `String.prototype.trim`。
pub fn trim_js(text: &str) -> &str {
    text.trim_matches(is_js_space)
}

/// `text.trim().length === 0`
pub fn is_blank_js(text: &str) -> bool {
    text.trim_matches(is_js_space).is_empty()
}

fn is_cased(c: char) -> bool {
    c.is_lowercase() || c.is_uppercase()
}

/// Case_Ignorable 的近似：既不带大小写也不是字母数字的字符（标点、空白、组合符）。
fn is_case_ignorable(c: char) -> bool {
    !c.is_alphanumeric() && !is_cased(c)
}

/// `String.prototype.toLowerCase`：逐字符的 Unicode 默认大小写映射，外加希腊词尾 sigma
/// 规则。Rust 标准库同样会把 İ 展开成两个码元，但不做 sigma 的上下文判断——
/// `ΟΔΟΣ` 在 JS 里折成 `οδος`，标准库会给 `οδοσ`，大小写不敏感匹配就会漏。
pub fn to_lower_js(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    for (index, &c) in chars.iter().enumerate() {
        if c == 'Σ' {
            let before_cased = chars[..index]
                .iter()
                .rev()
                .find(|c| !is_case_ignorable(**c))
                .is_some_and(|&c| is_cased(c));
            let after_cased = chars[index + 1..]
                .iter()
                .find(|c| !is_case_ignorable(**c))
                .is_some_and(|&c| is_cased(c));
            out.push(if before_cased && !after_cased {
                'ς'
            } else {
                'σ'
            });
            continue;
        }
        for lower in c.to_lowercase() {
            out.push(lower);
        }
    }
    out
}

/// `fs.stat().mtimeMs`。libuv 给的是 (秒, 纳秒)，Node 按 `秒 * 1e3 + 纳秒 / 1e6` 拼成
/// 双精度——必须用同一个算式，浮点舍入才能和 index.json / 影子索引里落盘的值逐位相等，
/// 否则 (size, mtimeMs) 缓存永远不命中。
pub fn mtime_ms(metadata: &std::fs::Metadata) -> Option<f64> {
    let elapsed = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?;
    Some(elapsed.as_secs() as f64 * 1e3 + f64::from(elapsed.subsec_nanos()) / 1e6)
}

/// Node `stats.mtime`（Date）的毫秒值：`new Date(mtimeMs)` 会把小数毫秒**四舍五入**
/// 到整毫秒（libuv 的 `Stats.mtime` 就是这样造的），格式化 `toISOString()` 时用的正是
/// 这个整数。要 `mtimeMs` 原值（浮点）的地方继续用 [`mtime_ms`]。
pub fn mtime_date_ms(metadata: &std::fs::Metadata) -> Option<f64> {
    mtime_ms(metadata).map(f64::round)
}

/// `path.resolve(p)` 的常用子集：相对路径接当前目录，`/` 归一成 `\`（Windows），
/// 消解 `.` 与 `..`。盘符相对路径（`D:foo`）与设备命名空间不处理，按普通相对路径算。
pub fn resolve_path(input: &str) -> Option<String> {
    #[cfg(windows)]
    let native = input.replace('/', "\\");
    #[cfg(not(windows))]
    let native = input.to_owned();

    #[cfg(windows)]
    let is_absolute = native.starts_with('\\') || native.as_bytes().get(1) == Some(&b':');
    #[cfg(not(windows))]
    let is_absolute = native.starts_with('/');
    let full = if is_absolute {
        native
    } else {
        let cwd = std::env::current_dir().ok()?.to_string_lossy().into_owned();
        let separator = std::path::MAIN_SEPARATOR;
        format!("{cwd}{separator}{native}")
    };

    #[cfg(windows)]
    let (prefix, rest) = match full.as_bytes() {
        [b'\\', b'\\', ..] => {
            // UNC：\\server\share\...
            let mut parts = full.splitn(4, '\\');
            parts.next();
            let server = parts.next()?;
            let share = parts.next()?;
            (
                format!("\\\\{server}\\{share}\\"),
                parts.next().unwrap_or("").to_owned(),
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
    // 根路径保留末尾分隔符（"D:\"），其余不带（"D:\a\b"）
    Some(prefix + &parts.join(std::path::MAIN_SEPARATOR_STR))
}

/// `samePath(a, b)`：各自 resolve 后比较；Windows 不区分大小写。
pub fn same_path(a: &str, b: &str) -> bool {
    let Some(left) = resolve_path(a) else {
        return false;
    };
    let Some(right) = resolve_path(b) else {
        return false;
    };
    if cfg!(windows) {
        left.to_lowercase() == right.to_lowercase()
    } else {
        left == right
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_length_counts_surrogate_pairs_as_two() {
        assert_eq!(utf16_len("ab"), 2);
        assert_eq!(utf16_len("a\u{1F600}"), 3);
        assert_eq!(utf16_len("中文"), 2);
    }

    #[test]
    fn js_space_matches_the_js_character_class() {
        for c in [
            '\t', '\n', '\r', ' ', '\u{00A0}', '\u{3000}', '\u{FEFF}', '\u{2028}',
        ] {
            assert!(is_js_space(c), "U+{:04X} should be JS whitespace", c as u32);
        }
        // Rust 的 is_whitespace 认为 U+0085 是空白，JS 的 \s 不认为
        assert!(!is_js_space('\u{85}'));
        assert_eq!(trim_js("\u{FEFF} hi \u{3000}"), "hi");
    }

    #[test]
    fn lower_case_handles_final_sigma_like_javascript() {
        assert_eq!(to_lower_js("ΟΔΟΣ"), "οδος");
        assert_eq!(to_lower_js("ΣΑΣ"), "σας");
        // 前面是标点时不算词尾
        assert_eq!(to_lower_js("(Σ)"), "(σ)");
        // İ 会展开成两个码元：长度变化由调用方回退
        assert_eq!(utf16_len(&to_lower_js("İ")), 2);
        assert_eq!(to_lower_js("Mixed CASE 123 ÄÖÜ"), "mixed case 123 äöü");
    }

    #[test]
    fn mtime_matches_what_node_reports_for_the_same_file() {
        let dir = std::env::temp_dir().join(format!("meow-js-mtime-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("probe.txt");
        std::fs::write(&file, b"x").unwrap();
        let metadata = std::fs::metadata(&file).unwrap();
        let ours = mtime_ms(&metadata).unwrap();

        let script = "console.log(require('fs').statSync(process.argv[1]).mtimeMs)";
        let output = std::process::Command::new("node")
            .arg("-e")
            .arg(script)
            .arg(&file)
            .output()
            .expect("node is part of this repository's toolchain");
        let theirs: f64 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            ours.to_bits(),
            theirs.to_bits(),
            "mtimeMs must be bit-identical to Node's"
        );
    }

    #[test]
    fn resolve_path_normalizes_like_path_resolve() {
        if cfg!(windows) {
            assert_eq!(resolve_path("D:/a/./b/../c").as_deref(), Some("D:\\a\\c"));
            assert_eq!(resolve_path("D:\\a\\b\\").as_deref(), Some("D:\\a\\b"));
            assert!(same_path("d:/a/c", "D:\\A\\C"));
            assert!(!same_path("D:/a/c", "D:/a/d"));
        } else {
            assert_eq!(resolve_path("/a/./b/../c").as_deref(), Some("/a/c"));
        }
        let cwd = std::env::current_dir().unwrap();
        assert!(
            resolve_path("relative/x")
                .unwrap()
                .starts_with(cwd.to_string_lossy().as_ref())
        );
    }
}
