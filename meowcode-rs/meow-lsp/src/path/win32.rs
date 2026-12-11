//! Node `path.win32` 的移植。
//!
//! 逐条对照 Node 的算法（`normalizeString` 的 `lastSegmentLength`/`dots` 状态机、UNC 根的
//! 两段扫描、`relative` 的大小写不敏感比较），因为这些边界 Rust 标准库一律不同。

use super::posix::normalize_string;

fn is_sep(c: char) -> bool {
    c == '/' || c == '\\'
}

fn is_device_root(c: char) -> bool {
    c.is_ascii_alphabetic()
}

/// `path.win32.isAbsolute`。
pub fn is_absolute(path: &str) -> bool {
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    if len == 0 {
        return false;
    }
    if is_sep(chars[0]) {
        return true;
    }
    // 盘符根：`C:\` / `C:/`（第二个字符必须是冒号，`a1/b` 这种不算）。
    is_device_root(chars[0]) && len > 2 && chars[1] == ':' && is_sep(chars[2])
}

/// UNC 根扫描：返回 `(\\server\share, rootEnd)`；不是 UNC 根时返回 `None`。
fn parse_unc(chars: &[char]) -> Option<(String, usize)> {
    let len = chars.len();
    let mut j = 2usize;
    let mut last = j;
    while j < len && !is_sep(chars[j]) {
        j += 1;
    }
    if !(j < len && j != last) {
        return None;
    }
    let first: String = chars[last..j].iter().collect();
    // 跳过分隔符后再取第二段：Node 允许 share 段之后直接结束（`//a/b` 也算 UNC 根）。
    while j < len && is_sep(chars[j]) {
        j += 1;
    }
    last = j;
    while j < len && !is_sep(chars[j]) {
        j += 1;
    }
    if j == last {
        return None;
    }
    let second: String = chars[last..j].iter().collect();
    Some((format!("\\\\{first}\\{second}"), j))
}

/// `path.win32.normalize`。
pub fn normalize(path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    if len == 0 {
        return ".".to_owned();
    }

    let mut root_end = 0usize;
    let mut device: Option<String> = None;
    let mut absolute = false;

    if len == 1 {
        // 单字符：只有分隔符需要归一。
        return if chars[0] == '/' {
            "\\".to_owned()
        } else {
            path.to_owned()
        };
    }

    if is_sep(chars[0]) {
        absolute = true;
        if is_sep(chars[1]) {
            if let Some((unc, end)) = parse_unc(&chars) {
                device = Some(unc);
                root_end = end;
            }
        }
        if device.is_none() {
            root_end = 1;
        }
    } else if is_device_root(chars[0]) && chars.get(1) == Some(&':') {
        // 只有 `X:` 才算盘符：`a1/b` 的第二段不是冒号，`a//b` 的第二段是分隔符，都不是根。
        if len > 2 && is_sep(chars[2]) {
            device = Some(chars[0..2].iter().collect());
            root_end = 3;
            absolute = true;
        } else if len == 2 {
            device = Some(chars[0..2].iter().collect());
            root_end = 2;
        }
    }

    let mut tail: Vec<char> = if root_end < len {
        normalize_string(&chars[root_end..], !absolute, '\\', is_sep)
    } else {
        Vec::new()
    };

    if tail.is_empty() && !absolute {
        tail = vec!['.'];
    }
    if !tail.is_empty() && is_sep(chars[len - 1]) {
        tail.push('\\');
    }

    let tail: String = tail.into_iter().collect();
    match device {
        None => {
            if absolute {
                format!("\\{tail}")
            } else {
                tail
            }
        }
        Some(device) => {
            if absolute {
                format!("{device}\\{tail}")
            } else {
                format!("{device}{tail}")
            }
        }
    }
}

/// `path.win32.join`。
pub fn join(args: &[&str]) -> String {
    if args.is_empty() {
        return ".".to_owned();
    }
    let mut joined = String::new();
    let mut first_part = "";
    for arg in args {
        if arg.is_empty() {
            continue;
        }
        if joined.is_empty() {
            joined = (*arg).to_owned();
            first_part = arg;
        } else {
            joined.push('\\');
            joined.push_str(arg);
        }
    }
    if joined.is_empty() {
        return ".".to_owned();
    }

    // 前导双斜杠只有「确实像 UNC 根」时才保留，否则 normalize 会把它当成 UNC。
    let first: Vec<char> = first_part.chars().collect();
    let mut needs_replace = true;
    let mut slash_count = 0usize;
    if !first.is_empty() && is_sep(first[0]) {
        slash_count += 1;
        if first.len() > 1 && is_sep(first[1]) {
            slash_count += 1;
            if first.len() > 2 {
                if is_sep(first[2]) {
                    slash_count += 1;
                } else {
                    needs_replace = false;
                }
            }
        }
    }
    if needs_replace {
        let joined_chars: Vec<char> = joined.chars().collect();
        while slash_count < joined_chars.len() && is_sep(joined_chars[slash_count]) {
            slash_count += 1;
        }
        if slash_count >= 2 {
            let rest: String = joined_chars[slash_count..].iter().collect();
            joined = format!("\\{rest}");
        }
    }
    normalize(&joined)
}

/// `path.win32.resolve` 的根解析：`(device, rootEnd, isAbsolute)`。
fn parse_root(chars: &[char]) -> (String, usize, bool) {
    let len = chars.len();
    if len == 0 {
        return (String::new(), 0, false);
    }
    if len == 1 {
        if is_sep(chars[0]) {
            return (String::new(), 1, true);
        }
        return (String::new(), 0, false);
    }
    if is_sep(chars[0]) {
        if is_sep(chars[1]) {
            if let Some((unc, end)) = parse_unc(chars) {
                return (unc, end, true);
            }
        }
        return (String::new(), 1, true);
    }
    if is_device_root(chars[0]) && chars[1] == ':' {
        let device: String = chars[0..2].iter().collect();
        if len > 2 && is_sep(chars[2]) {
            return (device, 3, true);
        }
        return (device, 2, false);
    }
    (String::new(), 0, false)
}

/// `path.win32.resolve`。
///
/// 右起累加 tail，直到遇到第一个绝对根；之后左边的参数只贡献盘符（`resolve("D:\\a", "/x")`
/// 得到 `D:\x` 而不是 `\x`）。找不到任何根时才回落到 cwd。
pub fn resolve(args: &[&str]) -> String {
    let mut resolved_path = String::new();
    let mut resolved_device = String::new();
    let mut absolute = false;
    let mut root_found = false;

    let mut index = args.len() as isize - 1;
    while index >= -1 {
        let path: String = if index >= 0 {
            let arg = args[index as usize];
            if arg.is_empty() {
                index -= 1;
                continue;
            }
            arg.to_owned()
        } else {
            let cwd = super::cwd();
            if !resolved_device.is_empty() && !root_found {
                // Windows 有盘符专属的当前目录；这里没有 `=X:` 环境变量，退化成 cwd。
                let prefix: String = format!("{resolved_device}\\").to_lowercase();
                let head: String = cwd.chars().take(3).collect::<String>().to_lowercase();
                if head != prefix {
                    format!("{resolved_device}\\")
                } else {
                    cwd
                }
            } else {
                // 已经找到根时，cwd 只贡献盘符（`resolve("/x","y")` → `<盘符>:\x\y`）。
                cwd
            }
        };

        let chars: Vec<char> = path.chars().collect();
        let (device, root_end, is_abs) = parse_root(&chars);
        if !device.is_empty() {
            if resolved_device.is_empty() {
                resolved_device = device;
            } else if resolved_device.to_lowercase() != device.to_lowercase() {
                break;
            }
        }

        if !root_found {
            let tail: String = chars[root_end..].iter().collect();
            resolved_path = if resolved_path.is_empty() {
                tail
            } else {
                format!("{tail}\\{resolved_path}")
            };
            if is_abs {
                root_found = true;
                absolute = true;
            }
        }
        index -= 1;
    }

    let tail = normalize_string(
        &resolved_path.chars().collect::<Vec<char>>(),
        !absolute,
        '\\',
        is_sep,
    );
    let tail: String = tail.into_iter().collect();
    if absolute {
        format!("{resolved_device}\\{tail}")
    } else {
        format!("{resolved_device}{tail}")
    }
}

/// `path.win32.dirname`。
pub fn dirname(path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    if len == 0 {
        return ".".to_owned();
    }

    let mut root_end: isize = -1;
    let mut offset = 0usize;

    if is_sep(chars[0]) {
        root_end = 1;
        offset = 1;
        if len > 1 && is_sep(chars[1]) {
            if let Some((_, end)) = parse_unc(&chars) {
                // UNC 根的 dirname 会带上 share 之后紧跟的分隔符（Node 的实测结果）：
                // `\\srv\share\x` → `\\srv\share\`，`\\srv\share\` → 整串。
                let mut after = end;
                while after < len && is_sep(chars[after]) {
                    after += 1;
                }
                root_end = after as isize;
                offset = after;
            }
        }
    } else if is_device_root(chars[0]) && chars.get(1) == Some(&':') {
        // 盘符本身就是一个根：`C:` / `C:foo` 的 dirname 都是 `C:`。
        root_end = 2;
        offset = 2;
        if len > 2 && is_sep(chars[2]) {
            root_end = 3;
            offset = 3;
        }
    }

    let mut end: isize = -1;
    let mut matched_slash = true;
    let mut i = len as isize - 1;
    while i >= offset as isize {
        if is_sep(chars[i as usize]) {
            if !matched_slash {
                end = i;
                break;
            }
        } else {
            matched_slash = false;
        }
        i -= 1;
    }

    if end == -1 {
        if root_end == -1 {
            return ".".to_owned();
        }
        return chars[..root_end as usize].iter().collect();
    }
    if end <= root_end {
        return chars[..root_end as usize].iter().collect();
    }
    chars[..end as usize].iter().collect()
}

/// `path.win32.basename`（不带 `ext` 参数的形态）。
///
/// 规则：盘符前缀（`X:`）之后，去掉尾部分隔符，取最后一个分隔符之后的那一段；
/// 没有分隔符就取前缀之后的全部。Node 的 `matchedSlash` 循环与此等价，但 `start = 2` 的
/// 盘符跳过会让 `C:/a` 得到 `/`——实测 Node 给的是 `a`，所以按「前缀之后的最后一段」实现。
pub fn basename(path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    let start = if len >= 2 && is_device_root(chars[0]) && chars[1] == ':' {
        2
    } else {
        0
    };
    let mut end = len;
    while end > start && is_sep(chars[end - 1]) {
        end -= 1;
    }
    let mut index = end;
    while index > start {
        index -= 1;
        if is_sep(chars[index]) {
            return chars[index + 1..end].iter().collect();
        }
    }
    chars[start..end].iter().collect()
}

/// `path.win32.extname`。
pub fn extname(path: &str) -> &str {
    let bytes = path.as_bytes();
    let mut start_dot: isize = -1;
    let mut start_part = 0usize;
    let mut end: isize = -1;
    let mut matched_slash = true;
    let mut pre_dot_state = 0i32;

    let mut i = bytes.len() as isize - 1;
    while i >= 0 {
        let index = i as usize;
        let code = bytes[index];
        if is_sep(code as char) {
            if !matched_slash {
                start_part = index + 1;
                break;
            }
            i -= 1;
            continue;
        }
        if end == -1 {
            matched_slash = false;
            end = index as isize + 1;
        }
        if code == b'.' {
            if start_dot == -1 {
                start_dot = i;
            } else if pre_dot_state != 1 {
                pre_dot_state = 1;
            }
        } else if start_dot != -1 {
            pre_dot_state = -1;
        }
        i -= 1;
    }

    if start_dot == -1
        || end == -1
        || pre_dot_state == 0
        || (start_dot == end - 1 && pre_dot_state == 1 && start_part as isize + 1 == start_dot)
    {
        return "";
    }
    // 上面只会在 ASCII 边界上切分（点与分隔符都是 ASCII），字节偏移即字符偏移。
    &path[start_dot as usize..end as usize]
}

/// `path.win32.relative`。
///
/// Node 的实现是「去首尾分隔符 → 找最长公共段前缀 → 剩余 from 段每段一个 `..` → 拼上 to 的
/// 剩余段」。按段算而不是按字符算，`D:\abc` → `D:\abd` 才是 `..\abd`（字符级算法会多给
/// 一层 `..`）。盘符/UNC 根不同（公共前缀为 0）时直接回绝对路径。
pub fn relative(from: &str, to: &str) -> String {
    if from == to {
        return String::new();
    }
    let from_orig = resolve(&[from]);
    let to_orig = resolve(&[to]);
    if from_orig == to_orig {
        return String::new();
    }
    if from_orig.to_lowercase() == to_orig.to_lowercase() {
        return String::new();
    }

    let from_trimmed = trim_separators(&from_orig);
    let to_trimmed = trim_separators(&to_orig);
    let from_segments: Vec<&str> = split_segments(from_trimmed);
    let to_segments: Vec<&str> = split_segments(to_trimmed);

    let common = from_segments
        .iter()
        .zip(to_segments.iter())
        .take_while(|(left, right)| left.to_lowercase() == right.to_lowercase())
        .count();

    if common == 0 && !from_segments.is_empty() && !to_segments.is_empty() {
        // 不同盘符 / 不同 UNC 根：没有可走的相对路径。
        return to_orig;
    }

    let mut parts: Vec<&str> = vec![".."; from_segments.len() - common];
    parts.extend(to_segments[common..].iter());
    parts.join("\\")
}

/// Node 的首尾分隔符裁剪：前导全去，尾部至少留一个字符。
fn trim_separators(value: &str) -> &str {
    let bytes = value.as_bytes();
    let mut start = 0usize;
    let mut end = bytes.len();
    while start < end && is_sep(bytes[start] as char) {
        start += 1;
    }
    while end > start + 1 && is_sep(bytes[end - 1] as char) {
        end -= 1;
    }
    &value[start..end]
}

/// 空串算「没有段」：否则 `/` 与 `/a` 会因为空段不同而误判成不同根。
fn split_segments(value: &str) -> Vec<&str> {
    if value.is_empty() {
        Vec::new()
    } else {
        value.split('\\').collect()
    }
}
