//! Node `path.win32` 的逐算法移植。
//!
//! 沙箱的三处判定都建立在「Windows 路径语义」上，且这些语义不能换成 `std::path`：
//! - `policy.normalizeRoots` 用 `path.isAbsolute` 过滤可写根；
//! - `runner-args.resolveExecutableOnPath` 用 `path.join` / `path.extname` 拼候选；
//! - `windows/path-boundary` 用 `path.resolve` + `path.relative` 判「temp 是否落在工作区里」。
//!
//! Node 的 `path.win32` 有一堆 `std::path::Path` 没有的细节（UNC 根、`C:` 相对路径、
//! 保留设备名、尾部分隔符保留、CVE-2024-36139 的 `.\` 前缀），所以这里照抄
//! `lib/path.js` 的算法而不是「差不多等价」的实现——差一点点就是可写面判定上的偏差。

const BACKSLASH: u8 = b'\\';
const FORWARD_SLASH: u8 = b'/';
const COLON: u8 = b':';
const DOT: u8 = b'.';

fn is_path_separator(code: u8) -> bool {
    code == FORWARD_SLASH || code == BACKSLASH
}

fn is_posix_path_separator(code: u8) -> bool {
    code == FORWARD_SLASH
}

fn is_windows_device_root(code: u8) -> bool {
    code.is_ascii_alphabetic()
}

fn is_windows_reserved_name(path: &str, colon_index: i64) -> bool {
    if colon_index < 0 {
        return false;
    }
    let index = colon_index as usize;
    // Node 取 `path.slice(0, colonIndex)` 后 `toUpperCase()`；用字节切片即可（保留名全是 ASCII）。
    let device_part = path.get(..index).unwrap_or("").to_uppercase();
    const RESERVED: [&str; 30] = [
        "CON",
        "PRN",
        "AUX",
        "NUL",
        "COM1",
        "COM2",
        "COM3",
        "COM4",
        "COM5",
        "COM6",
        "COM7",
        "COM8",
        "COM9",
        "LPT1",
        "LPT2",
        "LPT3",
        "LPT4",
        "LPT5",
        "LPT6",
        "LPT7",
        "LPT8",
        "LPT9",
        "COM\u{b9}",
        "COM\u{b2}",
        "COM\u{b3}",
        "LPT\u{b9}",
        "LPT\u{b2}",
        "LPT\u{b3}",
        // 下面两个是 Node 列表里的补位，让数组长度固定（内容不会被命中）。
        "COM\u{0}",
        "LPT\u{0}",
    ];
    RESERVED.iter().any(|name| *name == device_part)
}

/// `normalizeString(path, allowAboveRoot, '\\', isPathSeparator)` 的逐行移植。
fn normalize_string(path: &str, allow_above_root: bool) -> String {
    let bytes = path.as_bytes();
    let len = bytes.len();
    let mut res: Vec<u8> = Vec::new();
    let mut last_segment_length: usize = 0;
    let mut last_slash: i64 = -1;
    let mut dots: i64 = 0;
    let mut code: u8 = 0;

    for i in 0..=len {
        if i < len {
            code = bytes[i];
        } else if is_path_separator(code) {
            break;
        } else {
            code = FORWARD_SLASH;
        }

        if is_path_separator(code) {
            if last_slash == i as i64 - 1 || dots == 1 {
                // NOOP
            } else if dots == 2 {
                let res_len = res.len();
                let tail_is_dotdot = res_len >= 2
                    && last_segment_length == 2
                    && res[res_len - 1] == DOT
                    && res[res_len - 2] == DOT;
                if res_len < 2 || !tail_is_dotdot {
                    if res_len > 2 {
                        let last_slash_index = res_len as i64 - last_segment_length as i64 - 1;
                        if last_slash_index == -1 {
                            res.clear();
                            last_segment_length = 0;
                        } else {
                            res.truncate(last_slash_index as usize);
                            last_segment_length = res.len() - 1 - last_index_of(&res, BACKSLASH);
                        }
                        last_slash = i as i64;
                        dots = 0;
                        continue;
                    } else if res_len != 0 {
                        res.clear();
                        last_segment_length = 0;
                        last_slash = i as i64;
                        dots = 0;
                        continue;
                    }
                }
                if allow_above_root {
                    if !res.is_empty() {
                        res.push(BACKSLASH);
                    }
                    res.extend_from_slice(b"..");
                    last_segment_length = 2;
                }
            } else {
                let start = (last_slash + 1) as usize;
                let segment = &bytes[start..i];
                if !res.is_empty() {
                    res.push(BACKSLASH);
                }
                res.extend_from_slice(segment);
                last_segment_length = i - start;
            }
            last_slash = i as i64;
            dots = 0;
        } else if code == DOT && dots != -1 {
            dots += 1;
        } else {
            dots = -1;
        }
    }

    // `res` 全程由原串的字节拼成（含 UTF-8 多字节片段），因此必然是合法 UTF-8。
    String::from_utf8(res).expect("normalizeString 只拼接原串切片，输出必为合法 UTF-8")
}

fn last_index_of(haystack: &[u8], needle: u8) -> usize {
    haystack
        .iter()
        .rposition(|byte| *byte == needle)
        .unwrap_or(0)
}

fn index_of(haystack: &[u8], needle: u8) -> i64 {
    haystack
        .iter()
        .position(|byte| *byte == needle)
        .map(|index| index as i64)
        .unwrap_or(-1)
}

fn index_of_from(haystack: &[u8], needle: u8, from: usize) -> i64 {
    if from > haystack.len() {
        return -1;
    }
    haystack[from..]
        .iter()
        .position(|byte| *byte == needle)
        .map(|index| (from + index) as i64)
        .unwrap_or(-1)
}

/// `path.win32.normalize`
pub fn normalize(path: &str) -> String {
    let bytes = path.as_bytes();
    let len = bytes.len();
    if len == 0 {
        return ".".to_string();
    }
    let mut root_end: usize = 0;
    let mut device: Option<String> = None;
    let mut is_absolute = false;
    let code = bytes[0];

    if len == 1 {
        // 单字符提前返回：只有 POSIX 分隔符会被换成反斜杠。
        return if is_posix_path_separator(code) {
            "\\".to_string()
        } else {
            path.to_string()
        };
    }

    if is_path_separator(code) {
        is_absolute = true;
        if is_path_separator(bytes[1]) {
            let mut j = 2usize;
            let mut last = j;
            while j < len && !is_path_separator(bytes[j]) {
                j += 1;
            }
            if j < len && j != last {
                let first_part = &path[last..j];
                last = j;
                while j < len && is_path_separator(bytes[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    last = j;
                    while j < len && !is_path_separator(bytes[j]) {
                        j += 1;
                    }
                    if j == len || j != last {
                        if first_part == "." || first_part == "?" {
                            // 设备根（\\.\PHYSICALDRIVE0）
                            device = Some(format!("\\\\{first_part}"));
                            root_end = 4;
                            let colon_index = index_of(bytes, COLON);
                            if colon_index >= 0 {
                                let end = (colon_index + 1) as usize;
                                if end >= 4 {
                                    let possible_device = &path[4..end];
                                    if is_windows_reserved_name(possible_device, end as i64 - 5) {
                                        device = Some(format!("\\\\?\\{possible_device}"));
                                        root_end = 4 + possible_device.len();
                                    }
                                }
                            }
                        } else if j == len {
                            // 只匹配到 UNC 根：直接返回规范化后的 UNC 根。
                            return format!("\\\\{first_part}\\{}\\", &path[last..]);
                        } else {
                            device = Some(format!("\\\\{first_part}\\{}", &path[last..j]));
                            root_end = j;
                        }
                    }
                }
            }
        } else {
            root_end = 1;
        }
    } else {
        let colon_index = index_of(bytes, COLON);
        if colon_index > 0 {
            if is_windows_device_root(code) && colon_index == 1 {
                device = Some(path[0..2].to_string());
                root_end = 2;
                if len > 2 && is_path_separator(bytes[2]) {
                    is_absolute = true;
                    root_end = 3;
                }
            } else if is_windows_reserved_name(path, colon_index) {
                device = Some(path[0..(colon_index as usize + 1)].to_string());
                root_end = colon_index as usize + 1;
            }
        }
    }

    let mut tail = if root_end < len {
        normalize_string(&path[root_end..], !is_absolute)
    } else {
        String::new()
    };
    if tail.is_empty() && !is_absolute {
        tail = ".".to_string();
    }
    // 尾部分隔符保留（Node 24 的行为；多次分隔符折叠成一个）。
    if !tail.is_empty() && is_path_separator(bytes[len - 1]) {
        tail.push('\\');
    }

    if !is_absolute && device.is_none() && bytes.contains(&COLON) {
        // CVE-2024-36139：非绝对路径的 tail 不能被 Windows 当成绝对路径。
        let tail_bytes = tail.as_bytes();
        if tail_bytes.len() >= 2 && is_windows_device_root(tail_bytes[0]) && tail_bytes[1] == COLON
        {
            return format!(".\\{tail}");
        }
        let mut index = index_of(bytes, COLON);
        while index != -1 {
            let idx = index as usize;
            if idx == len - 1 || (idx + 1 < len && is_path_separator(bytes[idx + 1])) {
                return format!(".\\{tail}");
            }
            index = index_of_from(bytes, COLON, idx + 1);
        }
    }

    let colon_index = index_of(bytes, COLON);
    if is_windows_reserved_name(path, colon_index) {
        return format!(".\\{}{tail}", device.clone().unwrap_or_default());
    }
    match device {
        None => {
            if is_absolute {
                format!("\\{tail}")
            } else {
                tail
            }
        }
        Some(device) => {
            if is_absolute {
                format!("{device}\\{tail}")
            } else {
                format!("{device}{tail}")
            }
        }
    }
}

/// `path.win32.isAbsolute`
pub fn is_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    let len = bytes.len();
    if len == 0 {
        return false;
    }
    let code = bytes[0];
    is_path_separator(code)
        || (len > 2
            && is_windows_device_root(code)
            && bytes[1] == COLON
            && is_path_separator(bytes[2]))
}

/// `path.win32.join`
pub fn join(parts: &[String]) -> String {
    if parts.is_empty() {
        return ".".to_string();
    }
    let kept: Vec<&String> = parts.iter().filter(|part| !part.is_empty()).collect();
    if kept.is_empty() {
        return ".".to_string();
    }

    let first_part = kept[0].as_str();
    let mut joined = kept
        .iter()
        .map(|part| part.as_str())
        .collect::<Vec<_>>()
        .join("\\");

    // join 不能凭空造出 UNC：除非第一个非空参数本身就是 `\\x`，否则把开头的连续分隔符压成一个。
    let mut needs_replace = true;
    let mut slash_count = 0usize;
    let first_bytes = first_part.as_bytes();
    if !first_bytes.is_empty() && is_path_separator(first_bytes[0]) {
        slash_count += 1;
        let first_len = first_bytes.len();
        if first_len > 1 && is_path_separator(first_bytes[1]) {
            slash_count += 1;
            if first_len > 2 {
                if is_path_separator(first_bytes[2]) {
                    slash_count += 1;
                } else {
                    needs_replace = false;
                }
            }
        }
    }
    if needs_replace {
        let joined_bytes = joined.as_bytes();
        while slash_count < joined_bytes.len() && is_path_separator(joined_bytes[slash_count]) {
            slash_count += 1;
        }
        if slash_count >= 2 {
            joined = format!("\\{}", &joined[slash_count..]);
        }
    }

    // 保留设备名出现时跳过 normalize（只把正斜杠换成反斜杠）。
    let mut parts_out: Vec<String> = Vec::new();
    let mut part = String::new();
    let joined_bytes = joined.as_bytes();
    let mut i = 0usize;
    while i < joined_bytes.len() {
        let ch = joined_bytes[i];
        if ch == BACKSLASH {
            if !part.is_empty() {
                parts_out.push(std::mem::take(&mut part));
            }
            while i + 1 < joined_bytes.len() && joined_bytes[i + 1] == BACKSLASH {
                i += 1;
            }
        } else {
            part.push(ch as char);
            // 非 ASCII 字节要按 UTF-8 还原，不能逐字节当 char。
            if ch >= 0x80 {
                let start = i;
                let mut end = i + 1;
                while end < joined_bytes.len() && (joined_bytes[end] & 0xc0) == 0x80 {
                    end += 1;
                }
                part.pop();
                part.push_str(&joined[start..end]);
                i = end - 1;
            }
        }
        i += 1;
    }
    if !part.is_empty() {
        parts_out.push(part);
    }

    let has_reserved = parts_out.iter().any(|item| {
        let colon = index_of(item.as_bytes(), COLON);
        colon != -1 && is_windows_reserved_name(item, colon)
    });
    if has_reserved {
        return joined.replace('/', "\\");
    }

    normalize(&joined)
}

/// `path.win32.extname`
pub fn extname(path: &str) -> String {
    let bytes = path.as_bytes();
    let len = bytes.len();
    let mut start = 0usize;
    let mut start_part = 0usize;
    let mut start_dot: i64 = -1;
    let mut end: i64 = -1;
    let mut matched_slash = true;
    let mut pre_dot_state: i32 = 0;

    if len >= 2 && bytes[1] == COLON && is_windows_device_root(bytes[0]) {
        start = 2;
        start_part = 2;
    }

    let mut i = len as i64 - 1;
    while i >= start as i64 {
        let code = bytes[i as usize];
        if is_path_separator(code) {
            if !matched_slash {
                start_part = i as usize + 1;
                break;
            }
            i -= 1;
            continue;
        }
        if end == -1 {
            matched_slash = false;
            end = i + 1;
        }
        if code == DOT {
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
        || (pre_dot_state == 1 && start_dot == end - 1 && start_dot == start_part as i64 + 1)
    {
        return String::new();
    }
    path[start_dot as usize..end as usize].to_string()
}

/// `path.win32.parse(path).root`
pub fn parse_root(path: &str) -> String {
    let bytes = path.as_bytes();
    let len = bytes.len();
    if len == 0 {
        return String::new();
    }
    let code = bytes[0];
    if len == 1 {
        if is_path_separator(code) {
            return path.to_string();
        }
        return String::new();
    }

    let mut root_end = 0usize;
    if is_path_separator(code) {
        root_end = 1;
        if is_path_separator(bytes[1]) {
            let mut j = 2usize;
            let mut last = j;
            while j < len && !is_path_separator(bytes[j]) {
                j += 1;
            }
            if j < len && j != last {
                last = j;
                while j < len && is_path_separator(bytes[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    last = j;
                    while j < len && !is_path_separator(bytes[j]) {
                        j += 1;
                    }
                    if j == len {
                        root_end = j;
                    } else if j != last {
                        root_end = j + 1;
                    }
                }
            }
        }
    } else if is_windows_device_root(code) && bytes[1] == COLON {
        if len <= 2 {
            return path.to_string();
        }
        root_end = 2;
        if is_path_separator(bytes[2]) {
            if len == 3 {
                return path.to_string();
            }
            root_end = 3;
        }
    }

    if root_end > 0 {
        path[0..root_end].to_string()
    } else {
        String::new()
    }
}

/// `path.win32.resolve`，`cwd` 是 `process.cwd()` 的等价入参，
/// `drive_cwd` 是 `process.env['=<device>']` 的等价入参。
pub fn resolve(path: &str, cwd: &str, drive_cwd: &dyn Fn(&str) -> Option<String>) -> String {
    let mut resolved_device = String::new();
    let mut resolved_tail = String::new();
    let mut resolved_absolute = false;

    // Node 从最后一个参数往回走，`i === -1` 时取 cwd / 盘符 cwd。
    let args: Vec<&str> = vec![path];
    let mut i: i64 = args.len() as i64 - 1;
    while i >= -1 {
        let current: String;
        if i >= 0 {
            let candidate = args[i as usize];
            if candidate.is_empty() {
                i -= 1;
                continue;
            }
            current = candidate.to_string();
        } else if resolved_device.is_empty() {
            current = cwd.to_string();
            if args.len() == 1 && (args[0].is_empty() || args[0] == ".") {
                let first = current.as_bytes().first().copied().unwrap_or(0);
                if is_path_separator(first) {
                    return current;
                }
            }
        } else {
            let from_env = drive_cwd(&resolved_device);
            let candidate = from_env.unwrap_or_else(|| cwd.to_string());
            let candidate_bytes = candidate.as_bytes();
            let device_matches = candidate.len() >= 2
                && candidate[0..2].to_lowercase() == resolved_device.to_lowercase();
            let third_is_backslash = candidate_bytes.len() > 2 && candidate_bytes[2] == BACKSLASH;
            current = if !device_matches && third_is_backslash {
                format!("{resolved_device}\\")
            } else {
                candidate
            };
        }

        let bytes = current.as_bytes();
        let len = bytes.len();
        let mut root_end = 0usize;
        let mut device = String::new();
        let mut is_absolute = false;
        let code = bytes.first().copied().unwrap_or(0);

        if len == 1 {
            if is_path_separator(code) {
                root_end = 1;
                is_absolute = true;
            }
        } else if is_path_separator(code) {
            is_absolute = true;
            if is_path_separator(bytes[1]) {
                let mut j = 2usize;
                let mut last = j;
                while j < len && !is_path_separator(bytes[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    let first_part = &current[last..j];
                    last = j;
                    while j < len && is_path_separator(bytes[j]) {
                        j += 1;
                    }
                    if j < len && j != last {
                        last = j;
                        while j < len && !is_path_separator(bytes[j]) {
                            j += 1;
                        }
                        if j == len || j != last {
                            if first_part != "." && first_part != "?" {
                                device = format!("\\\\{first_part}\\{}", &current[last..j]);
                                root_end = j;
                            } else {
                                device = format!("\\\\{first_part}");
                                root_end = 4;
                            }
                        }
                    }
                }
            } else {
                root_end = 1;
            }
        } else if is_windows_device_root(code) && len > 1 && bytes[1] == COLON {
            device = current[0..2].to_string();
            root_end = 2;
            if len > 2 && is_path_separator(bytes[2]) {
                is_absolute = true;
                root_end = 3;
            }
        }

        if !device.is_empty() {
            if !resolved_device.is_empty() {
                if device.to_lowercase() != resolved_device.to_lowercase() {
                    i -= 1;
                    continue;
                }
            } else {
                resolved_device = device;
            }
        }

        if resolved_absolute {
            if !resolved_device.is_empty() {
                break;
            }
        } else {
            resolved_tail = format!("{}\\{resolved_tail}", &current[root_end.min(len)..]);
            resolved_absolute = is_absolute;
            if is_absolute && !resolved_device.is_empty() {
                break;
            }
        }
        i -= 1;
    }

    let normalized_tail = normalize_string(&resolved_tail, !resolved_absolute);
    if resolved_absolute {
        format!("{resolved_device}\\{normalized_tail}")
    } else {
        let joined = format!("{resolved_device}{normalized_tail}");
        if joined.is_empty() {
            ".".to_string()
        } else {
            joined
        }
    }
}

/// `path.win32.relative`
pub fn relative(
    from: &str,
    to: &str,
    cwd: &str,
    drive_cwd: &dyn Fn(&str) -> Option<String>,
) -> String {
    if from == to {
        return String::new();
    }
    let from_orig = resolve(from, cwd, drive_cwd);
    let to_orig = resolve(to, cwd, drive_cwd);
    if from_orig == to_orig {
        return String::new();
    }

    let from_lower = from_orig.to_lowercase();
    let to_lower = to_orig.to_lowercase();
    if from_lower == to_lower {
        return String::new();
    }

    if from_orig.len() != from_lower.len() || to_orig.len() != to_lower.len() {
        // 大小写折叠改变了长度（某些非 ASCII 字符）：按分隔符切段再逐段比。
        let mut from_split: Vec<&str> = from_orig.split('\\').collect();
        let mut to_split: Vec<&str> = to_orig.split('\\').collect();
        if from_split.last() == Some(&"") {
            from_split.pop();
        }
        if to_split.last() == Some(&"") {
            to_split.pop();
        }
        let from_len = from_split.len();
        let to_len = to_split.len();
        let length = from_len.min(to_len);
        let mut index = 0usize;
        while index < length {
            if from_split[index].to_lowercase() != to_split[index].to_lowercase() {
                break;
            }
            index += 1;
        }
        if index == 0 {
            return to_orig;
        } else if index == length {
            if to_len > length {
                return to_split[index..].join("\\");
            }
            if from_len > length {
                let mut out = "..\\".repeat(from_len - 1 - index);
                out.push_str("..");
                return out;
            }
            return String::new();
        }
        let mut out = "..\\".repeat(from_len - index);
        out.push_str(&to_split[index..].join("\\"));
        return out;
    }

    let from_bytes = from_lower.as_bytes();
    let to_bytes = to_lower.as_bytes();

    let mut from_start = 0usize;
    while from_start < from_bytes.len() && from_bytes[from_start] == BACKSLASH {
        from_start += 1;
    }
    let mut from_end = from_bytes.len();
    while from_end - 1 > from_start && from_bytes[from_end - 1] == BACKSLASH {
        from_end -= 1;
    }
    let from_len = from_end - from_start;

    let mut to_start = 0usize;
    while to_start < to_bytes.len() && to_bytes[to_start] == BACKSLASH {
        to_start += 1;
    }
    let mut to_end = to_bytes.len();
    while to_end - 1 > to_start && to_bytes[to_end - 1] == BACKSLASH {
        to_end -= 1;
    }
    let to_len = to_end - to_start;

    let length = from_len.min(to_len);
    let mut last_common_sep: i64 = -1;
    let mut i = 0usize;
    while i < length {
        let from_code = from_bytes[from_start + i];
        if from_code != to_bytes[to_start + i] {
            break;
        } else if from_code == BACKSLASH {
            last_common_sep = i as i64;
        }
        i += 1;
    }

    if i != length {
        if last_common_sep == -1 {
            return to_orig;
        }
    } else {
        if to_len > length {
            if to_bytes[to_start + i] == BACKSLASH {
                return to_orig[to_start + i + 1..].to_string();
            }
            if i == 2 {
                return to_orig[to_start + i..].to_string();
            }
        }
        if from_len > length {
            if from_bytes[from_start + i] == BACKSLASH {
                last_common_sep = i as i64;
            } else if i == 2 {
                last_common_sep = 3;
            }
        }
        if last_common_sep == -1 {
            last_common_sep = 0;
        }
    }

    let mut out = String::new();
    let mut j = from_start as i64 + last_common_sep + 1;
    while j <= from_end as i64 {
        if j == from_end as i64 || from_bytes[j as usize] == BACKSLASH {
            if out.is_empty() {
                out.push_str("..");
            } else {
                out.push_str("\\..");
            }
        }
        j += 1;
    }

    let mut to_start = to_start as i64 + last_common_sep;
    if !out.is_empty() {
        let start = (to_start.max(0) as usize).min(to_orig.len());
        let end = to_end.min(to_orig.len());
        return format!("{out}{}", &to_orig[start..end]);
    }

    let start = (to_start.max(0) as usize).min(to_orig.len());
    if to_orig.as_bytes().get(start) == Some(&BACKSLASH) {
        to_start += 1;
    }
    let start = (to_start.max(0) as usize).min(to_orig.len());
    let end = to_end.min(to_orig.len());
    to_orig[start..end].to_string()
}

/// `path.win32.delimiter`
pub const DELIMITER: &str = ";";
