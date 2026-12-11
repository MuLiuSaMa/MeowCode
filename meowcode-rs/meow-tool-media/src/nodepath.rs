//! `node:path` 的逐字节移植（win32 与 posix 两套风格都实现）。
//!
//! 为什么不用 `std::path`：`show_video` 的扩展名白名单、`ffprobe` 的同目录推导、
//! `displayPath` 的相对路径，全部走 Node 的 `path` 模块，而它的口径与 Rust 标准库有实质差别：
//! - `extname(".mp4")` 是空串，`extname("..mp4")` 是 `".mp4"`，`extname("a.")` 是 `"."`；
//! - `relative` 在 win32 上**比较**不区分大小写，但**结果**保留 `to` 的原始大小写；
//! - `join` 在 win32 上把 `/` 归一成 `\`，UNC 前缀（恰好两个分隔符）原样保留。
//!
//! 契约测试对两种风格各跑一遍（`meowcode-rs/fixtures/tool-media/expected.json` 的
//! `pathSemantics`），所以非 Windows 机器上也不会漏测。

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PathStyle {
    Win32,
    Posix,
}

impl PathStyle {
    /// 本机风格：与 Node 的 `path`（默认导出）等价。
    pub fn native() -> Self {
        if cfg!(windows) {
            PathStyle::Win32
        } else {
            PathStyle::Posix
        }
    }

    pub fn separator(self) -> char {
        match self {
            PathStyle::Win32 => '\\',
            PathStyle::Posix => '/',
        }
    }

    fn is_separator(self, character: char) -> bool {
        match self {
            PathStyle::Win32 => character == '\\' || character == '/',
            PathStyle::Posix => character == '/',
        }
    }
}

fn is_windows_device_root(character: char) -> bool {
    character.is_ascii_alphabetic()
}

/// `normalizeString`（Node 内部）：消解 `.` 与 `..`，`allow_above_root` 决定能不能保留前导 `..`。
fn normalize_string(
    path: &str,
    allow_above_root: bool,
    separator: char,
    style: PathStyle,
) -> String {
    let chars: Vec<char> = path.chars().collect();
    let mut result = String::new();
    let mut last_segment_length = 0usize;
    let mut last_slash: isize = -1;
    let mut dots = 0i32;
    let mut index = 0usize;
    // Node 的循环跑到 i === path.length 为止；末尾用一个「假分隔符」收尾。
    while index <= chars.len() {
        let code = if index < chars.len() {
            chars[index]
        } else if style.is_separator(chars.last().copied().unwrap_or('\0')) {
            break;
        } else {
            '/'
        };

        if style.is_separator(code) {
            if last_slash == index as isize - 1 || dots == 1 {
                // 连续分隔符或单个 `.`：什么都不做
            } else if dots == 2 {
                let result_chars: Vec<char> = result.chars().collect();
                let tail_is_dot_dot = result_chars.len() >= 2
                    && result_chars[result_chars.len() - 1] == '.'
                    && result_chars[result_chars.len() - 2] == '.';
                if result_chars.len() < 2 || last_segment_length != 2 || !tail_is_dot_dot {
                    if result_chars.len() > 2 {
                        let last_slash_index = result_chars.iter().rposition(|c| *c == separator);
                        match last_slash_index {
                            None => {
                                result.clear();
                                last_segment_length = 0;
                            }
                            Some(position) => {
                                result = result_chars[..position].iter().collect();
                                let head: Vec<char> = result.chars().collect();
                                last_segment_length =
                                    match head.iter().rposition(|c| *c == separator) {
                                        Some(inner) => head.len() - 1 - inner,
                                        None => head.len(),
                                    };
                            }
                        }
                        last_slash = index as isize;
                        dots = 0;
                        index += 1;
                        continue;
                    } else if !result.is_empty() {
                        result.clear();
                        last_segment_length = 0;
                        last_slash = index as isize;
                        dots = 0;
                        index += 1;
                        continue;
                    }
                }
                if allow_above_root {
                    if result.is_empty() {
                        result.push_str("..");
                    } else {
                        result.push(separator);
                        result.push_str("..");
                    }
                    last_segment_length = 2;
                }
            } else {
                let segment: String = chars[(last_slash + 1) as usize..index].iter().collect();
                if !result.is_empty() {
                    result.push(separator);
                    result.push_str(&segment);
                } else {
                    result = segment;
                }
                last_segment_length = index - (last_slash + 1) as usize;
            }
            last_slash = index as isize;
            dots = 0;
        } else if code == '.' && dots != -1 {
            dots += 1;
        } else {
            dots = -1;
        }
        index += 1;
    }
    result
}

/// `path.normalize`。
///
/// Node 的 `normalize` 会保留输入的尾分隔符（`"a/b/"` → `"a\b\"`），而 `resolve` 不会 ——
/// `resolve` 直接调内部的 `normalizeString`，所以两者要分开传 `preserve_trailing`。
pub fn normalize(style: PathStyle, path: &str) -> String {
    normalize_with(style, path, true)
}

fn normalize_with(style: PathStyle, path: &str, preserve_trailing: bool) -> String {
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    if len == 0 {
        return ".".to_owned();
    }
    let first = chars[0];
    if len == 1 {
        return if style.is_separator(first) {
            style.separator().to_string()
        } else {
            path.to_owned()
        };
    }

    let mut root_end = 0usize;
    let mut device: Option<String> = None;
    let mut is_absolute = false;

    if style.is_separator(first) {
        is_absolute = true;
        if style.is_separator(chars[1]) {
            // 可能是 UNC 根：\\server\share\...
            let mut j = 2usize;
            let mut last = j;
            while j < len && !style.is_separator(chars[j]) {
                j += 1;
            }
            if j < len && j != last {
                let first_part: String = chars[last..j].iter().collect();
                last = j;
                while j < len && style.is_separator(chars[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    last = j;
                    while j < len && !style.is_separator(chars[j]) {
                        j += 1;
                    }
                    if j == len {
                        let share: String = chars[last..j].iter().collect();
                        return format!(
                            "{sep}{sep}{first_part}{sep}{share}{sep}",
                            sep = style.separator()
                        );
                    }
                    if j != last {
                        let share: String = chars[last..j].iter().collect();
                        // 设备前缀不带尾分隔符：末尾统一由 `{device}\{tail}` 补一个
                        device = Some(format!(
                            "{sep}{sep}{first_part}{sep}{share}",
                            sep = style.separator()
                        ));
                        root_end = j;
                    }
                }
            }
        } else {
            root_end = 1;
        }
    } else if style == PathStyle::Win32 && is_windows_device_root(first) && chars[1] == ':' {
        device = Some(chars[0..2].iter().collect());
        root_end = 2;
        if len > 2 && style.is_separator(chars[2]) {
            is_absolute = true;
            root_end = 3;
        }
    }

    let tail_source: String = chars[root_end.min(len)..].iter().collect();
    let mut tail = if root_end < len {
        normalize_string(&tail_source, !is_absolute, style.separator(), style)
    } else {
        String::new()
    };
    if tail.is_empty() && !is_absolute {
        tail = ".".to_owned();
    }
    if tail.chars().next().is_some_and(|c| style.is_separator(c)) {
        tail.remove(0);
    }

    let mut out = match device {
        None => {
            if is_absolute {
                format!("{}{tail}", style.separator())
            } else {
                tail
            }
        }
        Some(device) => {
            if is_absolute {
                format!("{device}{}{tail}", style.separator())
            } else {
                format!("{device}{tail}")
            }
        }
    };

    // 输入以分隔符结尾时，结果也保留一个（结果已经以分隔符结尾就不再补）
    if preserve_trailing
        && style.is_separator(chars[len - 1])
        && !out
            .chars()
            .next_back()
            .is_some_and(|c| style.is_separator(c))
    {
        out.push(style.separator());
    }
    out
}

/// `path.isAbsolute`。
pub fn is_absolute(style: PathStyle, path: &str) -> bool {
    let chars: Vec<char> = path.chars().collect();
    if chars.is_empty() {
        return false;
    }
    match style {
        PathStyle::Posix => chars[0] == '/',
        PathStyle::Win32 => {
            if style.is_separator(chars[0]) {
                return true;
            }
            chars.len() >= 3
                && is_windows_device_root(chars[0])
                && chars[1] == ':'
                && style.is_separator(chars[2])
        }
    }
}

/// 拆出「设备前缀」与「是否带根」：win32 的 `C:` / `\\server\share\`，posix 恒为空。
fn device_of(style: PathStyle, path: &str) -> Option<String> {
    if style != PathStyle::Win32 {
        return None;
    }
    let chars: Vec<char> = path.chars().collect();
    if chars.len() >= 2 && is_windows_device_root(chars[0]) && chars[1] == ':' {
        return Some(chars[0..2].iter().collect());
    }
    if chars.len() >= 2 && style.is_separator(chars[0]) && style.is_separator(chars[1]) {
        let mut j = 2usize;
        let mut last = j;
        while j < chars.len() && !style.is_separator(chars[j]) {
            j += 1;
        }
        if j < chars.len() && j != last {
            let server: String = chars[last..j].iter().collect();
            last = j;
            while j < chars.len() && style.is_separator(chars[j]) {
                j += 1;
            }
            if j < chars.len() && j != last {
                let share: String = chars[last..j].iter().collect();
                // UNC 设备前缀统一成 `\\server\share`（不含尾分隔符），比较时再按需处理
                return Some(format!("{}{}{server}{}{share}", '\\', '\\', '\\'));
            }
        }
    }
    None
}

/// `path.resolve(base, target)`。
///
/// Node 的实现是从最后一个参数往前找第一个绝对路径；这里只覆盖本 crate 用得到的形状：
/// `base` 是绝对路径（工作区），`target` 是模型给的相对 / 绝对路径。盘符相对路径（`D:foo`）
/// Node 会退到该盘符的 cwd，本 crate 按「相对工作区」处理并在此注明（矩阵里不出现）。
pub fn resolve(style: PathStyle, base: &str, target: &str) -> String {
    if target.is_empty() {
        return normalize_with(style, base, false);
    }
    let target_device = device_of(style, target);
    if is_absolute(style, target) {
        let normalized = normalize_with(style, target, false);
        if target_device.is_some() {
            return normalized;
        }
        // 带根但没有设备前缀（`/` 或 `\x`）：继承 base 的设备前缀。
        if let Some(base_device) = device_of(style, base) {
            return format!("{base_device}{normalized}");
        }
        return normalized;
    }
    let separator = style.separator();
    normalize_with(style, &format!("{base}{separator}{target}"), false)
}

/// `path.resolve(value)`（单参数）：相对路径接当前目录。
pub fn resolve_one(style: PathStyle, value: &str) -> String {
    if value.is_empty() {
        let cwd = std::env::current_dir()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_default();
        return normalize_with(style, &cwd, false);
    }
    if is_absolute(style, value) {
        return normalize_with(style, value, false);
    }
    let cwd = std::env::current_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    resolve(style, &cwd, value)
}

/// `path.join(...parts)`：非空段用分隔符拼起来再 normalize。
pub fn join(style: PathStyle, parts: &[&str]) -> String {
    let non_empty: Vec<&str> = parts
        .iter()
        .copied()
        .filter(|part| !part.is_empty())
        .collect();
    if non_empty.is_empty() {
        return ".".to_owned();
    }
    let separator = style.separator();
    let joined = non_empty.join(&separator.to_string());
    normalize(style, &joined)
}

/// `path.dirname`。
///
/// win32 的 UNC 分支有个不太好直译的细节：只有存在「第三段」时根本身才带上尾分隔符
/// （`\\server\share\a` 的 dirname 是 `\\server\share\`），否则不带（`\\server\share` 的
/// dirname 是它自己）。这里按实测口径实现。
pub fn dirname(style: PathStyle, path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    if len == 0 {
        return ".".to_owned();
    }
    if len == 1 {
        return if style.is_separator(chars[0]) {
            path.to_owned()
        } else {
            ".".to_owned()
        };
    }

    let mut root_end: isize = -1;
    let mut offset = 0usize;
    let code = chars[0];

    if style == PathStyle::Win32 && is_windows_device_root(code) {
        if chars[1] == ':' {
            root_end = 2;
            offset = 2;
            if len > 2 && style.is_separator(chars[2]) {
                offset = 3;
                root_end = 3;
            }
        }
    } else if style.is_separator(code) {
        root_end = 1;
        if style.is_separator(chars[1]) {
            let mut j = 2usize;
            let mut last = j;
            while j < len && !style.is_separator(chars[j]) {
                j += 1;
            }
            if j < len && j != last {
                last = j;
                while j < len && style.is_separator(chars[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    last = j;
                    while j < len && !style.is_separator(chars[j]) {
                        j += 1;
                    }
                    if j < len && j != last {
                        // 第三段存在：根本身带上它前面的那个分隔符
                        root_end = j as isize + 1;
                    } else if j != last {
                        root_end = j as isize;
                    }
                }
            }
        }
    }

    let mut end: isize = -1;
    let mut matched_slash = true;
    let mut index = len;
    while index > offset {
        index -= 1;
        if style.is_separator(chars[index]) {
            if !matched_slash {
                end = index as isize;
                break;
            }
        } else {
            matched_slash = false;
        }
    }

    if end == -1 {
        if root_end == -1 {
            return ".".to_owned();
        }
        return chars[..root_end as usize].iter().collect();
    }
    if root_end == -1 {
        return chars[..end as usize].iter().collect();
    }
    if end <= root_end {
        return chars[..root_end as usize].iter().collect();
    }
    chars[..end as usize].iter().collect()
}

/// `path.basename`：去掉尾部分隔符后取最后一个分隔符之后的片段。
pub fn basename(style: PathStyle, path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    if len == 0 {
        return String::new();
    }
    if len == 1 {
        return if style.is_separator(chars[0]) {
            String::new()
        } else {
            path.to_owned()
        };
    }

    let mut start = 0usize;
    if style == PathStyle::Win32 && len > 2 && is_windows_device_root(chars[0]) && chars[1] == ':' {
        start = if style.is_separator(chars[2]) { 3 } else { 2 };
    }

    // 尾部分隔符不算在片段里（`C:\a\b\` → `b`，`C:\` → ``）
    let mut end = len;
    while end > start && style.is_separator(chars[end - 1]) {
        end -= 1;
    }
    if end <= start {
        return String::new();
    }
    let last_separator = (start..end)
        .rev()
        .find(|index| style.is_separator(chars[*index]));
    match last_separator {
        Some(index) => chars[index + 1..end].iter().collect(),
        None => chars[start..end].iter().collect(),
    }
}

/// `path.extname`。
///
/// 口径（按 Node 实测归纳）：
/// - 只看最后一个分隔符之后的片段，尾部分隔符忽略；
/// - 片段里没有 `.` → 空串；
/// - 片段**全是** `.`（`.` / `..` / `...`）→ 空串；
/// - 最后一个 `.` 就是片段的第一个字符（`.mp4` 这种点文件）→ 空串；
/// - 否则从最后一个 `.` 切到片段末尾（`a.` → `"."`，`a.mp4 ` → `".mp4 "`）。
pub fn extname(style: PathStyle, path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    if len == 0 {
        return String::new();
    }

    // 片段范围：[part_start, end)
    let mut end = len;
    while end > 0 && style.is_separator(chars[end - 1]) {
        end -= 1;
    }
    if end == 0 {
        return String::new();
    }
    let mut part_start = 0usize;
    let mut index = end;
    while index > 0 {
        index -= 1;
        if style.is_separator(chars[index]) {
            part_start = index + 1;
            break;
        }
    }

    let segment = &chars[part_start..end];
    let Some(dot_offset) = segment.iter().rposition(|c| *c == '.') else {
        return String::new();
    };
    if segment.iter().all(|c| *c == '.') {
        return String::new();
    }
    if dot_offset == 0 {
        return String::new();
    }
    segment[dot_offset..].iter().collect()
}

/// `path.relative(from, to)`。
///
/// win32 上逐段比较**不区分大小写**，但结果取自 `to` 的原始字符（`displayPath` 靠这一点
/// 保住 `clip.MP4` 这种大小写）。跨设备（`C:` vs `D:`、UNC 不同）时 Node 直接回完整的 `to`。
pub fn relative(style: PathStyle, from: &str, to: &str) -> String {
    if from == to {
        return String::new();
    }
    let from_resolved = resolve_one(style, from);
    let to_resolved = resolve_one(style, to);
    if from_resolved == to_resolved {
        return String::new();
    }

    let from_device = device_of(style, &from_resolved);
    let to_device = device_of(style, &to_resolved);
    let same_device = match (&from_device, &to_device) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            if style == PathStyle::Win32 {
                left.to_lowercase() == right.to_lowercase()
            } else {
                left == right
            }
        }
        _ => false,
    };
    if !same_device {
        return to_resolved;
    }

    let from_parts = components(style, &from_resolved);
    let to_parts = components(style, &to_resolved);
    let mut common = 0usize;
    while common < from_parts.len() && common < to_parts.len() {
        let left = &from_parts[common];
        let right = &to_parts[common];
        let equal = if style == PathStyle::Win32 {
            left.to_lowercase() == right.to_lowercase()
        } else {
            left == right
        };
        if !equal {
            break;
        }
        common += 1;
    }

    let mut out: Vec<String> = Vec::new();
    for _ in common..from_parts.len() {
        out.push("..".to_owned());
    }
    for part in &to_parts[common..] {
        out.push(part.clone());
    }
    out.join(&style.separator().to_string())
}

/// 去掉设备前缀与根之后剩下的路径段。
fn components(style: PathStyle, path: &str) -> Vec<String> {
    let mut rest = path;
    if let Some(device) = device_of(style, path) {
        rest = &path[device.len()..];
    }
    rest.split(|c| style.is_separator(c))
        .filter(|segment| !segment.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: PathStyle = PathStyle::Win32;
    const P: PathStyle = PathStyle::Posix;

    #[test]
    fn extname_follows_node() {
        assert_eq!(extname(W, "a.mp4"), ".mp4");
        assert_eq!(extname(W, ".mp4"), "");
        assert_eq!(extname(W, "a."), ".");
        assert_eq!(extname(W, "..mp4"), ".mp4");
        assert_eq!(extname(W, "a.."), ".");
        assert_eq!(extname(W, ".a."), ".");
        assert_eq!(extname(W, ""), "");
        assert_eq!(extname(W, "a/b.c/d"), "");
        assert_eq!(extname(P, "a\\b.c\\d"), ".c\\d");
        assert_eq!(extname(W, "a.mp4 "), ".mp4 ");
        assert_eq!(extname(W, ".."), "");
        assert_eq!(extname(W, "."), "");
        assert_eq!(extname(W, "a...b"), ".b");
    }

    #[test]
    fn dirname_and_basename_follow_node() {
        assert_eq!(dirname(W, "/opt/bin/ffmpeg"), "/opt/bin");
        assert_eq!(dirname(W, "ffmpeg"), ".");
        assert_eq!(dirname(W, "C:\\tools\\bin\\ffmpeg.exe"), "C:\\tools\\bin");
        assert_eq!(dirname(W, "C:\\"), "C:\\");
        assert_eq!(dirname(W, "a\\b\\"), "a");
        assert_eq!(dirname(W, ""), ".");
        assert_eq!(
            dirname(W, "\\\\server\\share\\ffmpeg.exe"),
            "\\\\server\\share\\"
        );
        assert_eq!(dirname(W, "\\\\server\\share"), "\\\\server\\share");
        assert_eq!(dirname(W, "\\\\server"), "\\");

        assert_eq!(basename(W, "C:\\a\\b.mp4"), "b.mp4");
        assert_eq!(basename(W, "C:\\a\\b\\"), "b");
        assert_eq!(basename(W, "C:\\"), "");
        assert_eq!(basename(W, "C:foo"), "foo");
        assert_eq!(basename(W, "\\\\server\\share"), "share");
    }

    #[test]
    fn join_and_normalize_follow_node() {
        assert_eq!(
            join(W, &["/opt/bin", "ffprobe.exe"]),
            "\\opt\\bin\\ffprobe.exe"
        );
        assert_eq!(join(W, &[".", "ffprobe.exe"]), "ffprobe.exe");
        assert_eq!(
            join(W, &["C:\\tools\\bin", "ffprobe.exe"]),
            "C:\\tools\\bin\\ffprobe.exe"
        );
        assert_eq!(
            join(W, &["\\\\server\\share", "ffprobe.exe"]),
            "\\\\server\\share\\ffprobe.exe"
        );
        assert_eq!(join(W, &["a", "..", "b"]), "b");
        assert_eq!(join(W, &["", "x"]), "x");
        assert_eq!(join(W, &["a\\", "\\b"]), "a\\b");
        assert_eq!(
            join(P, &["/usr/local/bin", "ffprobe"]),
            "/usr/local/bin/ffprobe"
        );
        assert_eq!(normalize(W, "a/./b/../c"), "a\\c");
        assert_eq!(normalize(W, "a/b/"), "a\\b\\");
        assert_eq!(normalize(W, ""), ".");
    }

    #[test]
    fn resolve_and_relative_follow_node() {
        assert_eq!(resolve(W, "C:\\ws", "sub/../clip.mp4"), "C:\\ws\\clip.mp4");
        assert_eq!(resolve(W, "C:\\ws", "../out/x.mp4"), "C:\\out\\x.mp4");
        assert_eq!(resolve(W, "C:\\ws", "D:\\x\\y.mp4"), "D:\\x\\y.mp4");
        assert_eq!(resolve(W, "C:\\ws", ""), "C:\\ws");
        assert_eq!(resolve(W, "C:\\ws", "/"), "C:\\");
        assert_eq!(
            resolve(W, "C:\\ws", "\\\\server\\share\\x.mp4"),
            "\\\\server\\share\\x.mp4"
        );
        assert_eq!(
            resolve(W, "C:/ws/", "sub/./a/../b.mp4"),
            "C:\\ws\\sub\\b.mp4"
        );

        assert_eq!(relative(W, "C:\\A", "c:\\a\\b"), "b");
        assert_eq!(relative(W, "C:\\a", "C:\\a"), "");
        assert_eq!(relative(W, "C:\\a\\b", "C:\\a"), "..");
        assert_eq!(relative(W, "C:\\a", "C:\\b"), "..\\b");
        assert_eq!(relative(W, "C:\\a", "D:\\b"), "D:\\b");
        assert_eq!(relative(W, "C:\\", "C:\\a"), "a");
        assert_eq!(relative(W, "C:\\ws\\a\\b", "C:\\ws\\c\\d"), "..\\..\\c\\d");
        assert_eq!(
            relative(W, "\\\\server\\share\\a", "\\\\server\\share\\b"),
            "..\\b"
        );
    }
}
