//! `node:path` 的 win32 / posix 子集（resolve / relative / isAbsolute / sep）。
//!
//! `toRulePath`（approval-rules.ts）里唯一与平台相关的就是这四个函数：规则里存的是「工作区
//! 相对 POSIX 形式」，项目整体搬走后仍然有效，所以 Windows 上要按 win32 语义算、macOS/Linux
//! 上要按 posix 语义算。契约录制时用 `module.registerHooks` 把 `node:path` 换成
//! `path.win32` / `path.posix` 各录一组，这里把两条分支都实现出来。
//!
//! 全程按 UTF-16 码元下标运算——Node 的 `charCodeAt` / `slice` / `lastIndexOf` 都是码元口径，
//! 换成 Rust 的字节下标会在 emoji / CJK 路径上差一个偏移。

use meow_store::js::to_lower_js;

/// `node:path` 的两套实现。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Win32,
    Posix,
}

impl Platform {
    /// `path.sep`：win32 是 `\`，posix 是 `/`。
    pub fn sep(self) -> &'static str {
        match self {
            Self::Win32 => "\\",
            Self::Posix => "/",
        }
    }

    /// 契约用例里的平台名。
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "win32" => Some(Self::Win32),
            "posix" => Some(Self::Posix),
            _ => None,
        }
    }
}

const CHAR_FORWARD_SLASH: u16 = b'/' as u16;
const CHAR_BACKWARD_SLASH: u16 = b'\\' as u16;
const CHAR_DOT: u16 = b'.' as u16;
const CHAR_COLON: u16 = b':' as u16;

const BACKSLASH: [u16; 1] = [CHAR_BACKWARD_SLASH];
const FORWARD_SLASH: [u16; 1] = [CHAR_FORWARD_SLASH];
const DOT: [u16; 1] = [CHAR_DOT];
const QUESTION: [u16; 1] = [b'?' as u16];

fn is_win_sep(code: u16) -> bool {
    code == CHAR_FORWARD_SLASH || code == CHAR_BACKWARD_SLASH
}

fn is_posix_sep(code: u16) -> bool {
    code == CHAR_FORWARD_SLASH
}

/// `isWindowsDeviceRoot`：A-Z 或 a-z。
fn is_windows_device_root(code: u16) -> bool {
    (0x41..=0x5A).contains(&code) || (0x61..=0x7A).contains(&code)
}

fn to_units(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

fn from_units(units: &[u16]) -> String {
    // 输入全部来自合法 UTF-8，理论不会命中替换分支；真命中也只是长度不再严格对齐，
    // 而 Node 侧本来就允许孤立代理项。
    String::from_utf16_lossy(units)
}

/// `String.prototype.toLowerCase`。
fn lower(units: &[u16]) -> Vec<u16> {
    to_units(&to_lower_js(&from_units(units)))
}

fn rindex(units: &[u16], needle: u16) -> isize {
    units
        .iter()
        .rposition(|unit| *unit == needle)
        .map_or(-1, |index| index as isize)
}

fn concat(parts: &[&[u16]]) -> Vec<u16> {
    parts.iter().flat_map(|part| part.iter().copied()).collect()
}

fn split_units(units: &[u16], separator: u16) -> Vec<Vec<u16>> {
    let mut parts = Vec::new();
    let mut current = Vec::new();
    for unit in units {
        if *unit == separator {
            parts.push(std::mem::take(&mut current));
        } else {
            current.push(*unit);
        }
    }
    parts.push(current);
    parts
}

fn join_units(parts: &[Vec<u16>], separator: u16) -> Vec<u16> {
    let mut out = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            out.push(separator);
        }
        out.extend_from_slice(part);
    }
    out
}

fn repeat_units(units: &[u16], times: usize) -> Vec<u16> {
    let mut out = Vec::with_capacity(units.len() * times);
    for _ in 0..times {
        out.extend_from_slice(units);
    }
    out
}

/// `normalizeString`（node:path 内部函数）。
fn normalize_string(
    path: &[u16],
    allow_above_root: bool,
    separator: u16,
    is_sep: fn(u16) -> bool,
) -> Vec<u16> {
    let mut res: Vec<u16> = Vec::new();
    let mut last_segment_length: isize = 0;
    let mut last_slash: isize = -1;
    let mut dots: i32 = 0;
    let mut code: u16 = 0;
    let len = path.len();
    let mut index = 0usize;

    while index <= len {
        if index < len {
            code = path[index];
        } else if is_sep(code) {
            break;
        } else {
            code = CHAR_FORWARD_SLASH;
        }

        if is_sep(code) {
            if last_slash == index as isize - 1 || dots == 1 {
                // NOOP
            } else if dots == 2 {
                if res.len() < 2
                    || last_segment_length != 2
                    || res[res.len() - 1] != CHAR_DOT
                    || res[res.len() - 2] != CHAR_DOT
                {
                    if res.len() > 2 {
                        let last_slash_index = rindex(&res, separator);
                        if last_slash_index == -1 {
                            res.clear();
                            last_segment_length = 0;
                        } else {
                            res.truncate(last_slash_index as usize);
                            last_segment_length = res.len() as isize - 1 - rindex(&res, separator);
                        }
                        last_slash = index as isize;
                        dots = 0;
                        index += 1;
                        continue;
                    } else if !res.is_empty() {
                        res.clear();
                        last_segment_length = 0;
                        last_slash = index as isize;
                        dots = 0;
                        index += 1;
                        continue;
                    }
                }
                if allow_above_root {
                    if !res.is_empty() {
                        res.push(separator);
                    }
                    res.push(CHAR_DOT);
                    res.push(CHAR_DOT);
                    last_segment_length = 2;
                }
            } else {
                let segment = &path[(last_slash + 1) as usize..index];
                if !res.is_empty() {
                    res.push(separator);
                    res.extend_from_slice(segment);
                } else {
                    res = segment.to_vec();
                }
                last_segment_length = index as isize - last_slash - 1;
            }
            last_slash = index as isize;
            dots = 0;
        } else if code == CHAR_DOT && dots != -1 {
            dots += 1;
        } else {
            dots = -1;
        }
        index += 1;
    }

    res
}

fn cwd_units() -> Vec<u16> {
    std::env::current_dir()
        .map(|path| to_units(&path.to_string_lossy()))
        .unwrap_or_default()
}

/// `posixCwd()`：Windows 上把 `\` 换成 `/` 再从第一个 `/` 截取。
fn posix_cwd_units() -> Vec<u16> {
    let cwd = from_units(&cwd_units()).replace('\\', "/");
    match cwd.find('/') {
        Some(index) => to_units(&cwd[index..]),
        None => to_units(&cwd),
    }
}

// ---------------------------------------------------------------------------
// win32
// ---------------------------------------------------------------------------

/// `path.win32.isAbsolute`。
fn win32_is_absolute(path: &[u16]) -> bool {
    let len = path.len();
    if len == 0 {
        return false;
    }
    let code = path[0];
    is_win_sep(code)
        || (len > 2 && is_windows_device_root(code) && path[1] == CHAR_COLON && is_win_sep(path[2]))
}

/// `path.win32.resolve(p)`：只实现单入参（`toRulePath` 与 `relative` 都只传一个）。
fn win32_resolve(arg: &[u16]) -> Vec<u16> {
    let mut resolved_device: Vec<u16> = Vec::new();
    let mut resolved_tail: Vec<u16> = Vec::new();
    let mut resolved_absolute = false;

    for index in [0isize, -1] {
        let path: Vec<u16> = if index >= 0 {
            if arg.is_empty() {
                // 空入参直接跳过，落到 cwd 分支
                continue;
            }
            arg.to_vec()
        } else if resolved_device.is_empty() {
            let cwd = cwd_units();
            // Fast path for current directory
            if (arg.is_empty() || arg == DOT) && !cwd.is_empty() && is_win_sep(cwd[0]) {
                return cwd;
            }
            cwd
        } else {
            // Windows 有「盘符专属 cwd」：`process.env[`=${device}`] || process.cwd()`
            let key = format!("={}", from_units(&resolved_device));
            let candidate = std::env::var(&key)
                .map(|value| to_units(&value))
                .unwrap_or_else(|_| cwd_units());
            let head = &candidate[..candidate.len().min(2)];
            if lower(head) != lower(&resolved_device)
                && candidate.get(2) == Some(&CHAR_BACKWARD_SLASH)
            {
                concat(&[&resolved_device, &BACKSLASH[..]])
            } else {
                candidate
            }
        };

        let len = path.len();
        let mut root_end = 0usize;
        let mut device: Vec<u16> = Vec::new();
        let mut is_absolute = false;
        let code = path.first().copied().unwrap_or(0);

        if len == 1 {
            if is_win_sep(code) {
                root_end = 1;
                is_absolute = true;
            }
        } else if is_win_sep(code) {
            is_absolute = true;
            if is_win_sep(path[1]) {
                let mut j = 2usize;
                let mut last = j;
                while j < len && !is_win_sep(path[j]) {
                    j += 1;
                }
                if j < len && j != last {
                    let first_part = &path[last..j];
                    last = j;
                    while j < len && is_win_sep(path[j]) {
                        j += 1;
                    }
                    if j < len && j != last {
                        last = j;
                        while j < len && !is_win_sep(path[j]) {
                            j += 1;
                        }
                        if j == len || j != last {
                            if first_part != &DOT[..] && first_part != &QUESTION[..] {
                                device = concat(&[
                                    &BACKSLASH[..],
                                    &BACKSLASH[..],
                                    first_part,
                                    &BACKSLASH[..],
                                    &path[last..j],
                                ]);
                                root_end = j;
                            } else {
                                device = concat(&[&BACKSLASH[..], &BACKSLASH[..], first_part]);
                                root_end = 4;
                            }
                        }
                    }
                }
            } else {
                root_end = 1;
            }
        } else if is_windows_device_root(code) && path.get(1) == Some(&CHAR_COLON) {
            device = path[..2].to_vec();
            root_end = 2;
            if len > 2 && is_win_sep(path[2]) {
                is_absolute = true;
                root_end = 3;
            }
        }

        if !device.is_empty() {
            if !resolved_device.is_empty() {
                if lower(&device) != lower(&resolved_device) {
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
            resolved_tail = concat(&[&path[root_end.min(len)..], &BACKSLASH[..], &resolved_tail]);
            resolved_absolute = is_absolute;
            if is_absolute && !resolved_device.is_empty() {
                break;
            }
        }
    }

    let normalized = normalize_string(
        &resolved_tail,
        !resolved_absolute,
        CHAR_BACKWARD_SLASH,
        is_win_sep,
    );
    if resolved_absolute {
        concat(&[&resolved_device, &BACKSLASH[..], &normalized])
    } else {
        let joined = concat(&[&resolved_device, &normalized]);
        if joined.is_empty() {
            DOT.to_vec()
        } else {
            joined
        }
    }
}

/// `path.win32.relative(from, to)`。
fn win32_relative(from: &[u16], to: &[u16]) -> Vec<u16> {
    if from == to {
        return Vec::new();
    }
    let from_orig = win32_resolve(from);
    let to_orig = win32_resolve(to);
    if from_orig == to_orig {
        return Vec::new();
    }
    let from_lower = lower(&from_orig);
    let to_lower = lower(&to_orig);
    if from_lower == to_lower {
        return Vec::new();
    }

    if from_orig.len() != from_lower.len() || to_orig.len() != to_lower.len() {
        // toLowerCase 改变了长度（如 İ → i̇）：退化成按段比较
        let mut from_split = split_units(&from_orig, CHAR_BACKWARD_SLASH);
        let mut to_split = split_units(&to_orig, CHAR_BACKWARD_SLASH);
        if from_split.last().is_some_and(|part| part.is_empty()) {
            from_split.pop();
        }
        if to_split.last().is_some_and(|part| part.is_empty()) {
            to_split.pop();
        }
        let from_len = from_split.len();
        let to_len = to_split.len();
        let length = from_len.min(to_len);
        let mut index = 0usize;
        while index < length {
            if lower(&from_split[index]) != lower(&to_split[index]) {
                break;
            }
            index += 1;
        }
        if index == 0 {
            return to_orig;
        } else if index == length {
            if to_len > length {
                return join_units(&to_split[index..], CHAR_BACKWARD_SLASH);
            }
            if from_len > length {
                return concat(&[
                    &repeat_units(&to_units("..\\"), from_len - 1 - index),
                    &to_units(".."),
                ]);
            }
            return Vec::new();
        }
        return concat(&[
            &repeat_units(&to_units("..\\"), from_len - index),
            &join_units(&to_split[index..], CHAR_BACKWARD_SLASH),
        ]);
    }

    let mut from_start = 0usize;
    while from_start < from_lower.len() && from_lower[from_start] == CHAR_BACKWARD_SLASH {
        from_start += 1;
    }
    let mut from_end = from_lower.len();
    while from_end - 1 > from_start && from_lower[from_end - 1] == CHAR_BACKWARD_SLASH {
        from_end -= 1;
    }
    let from_len = from_end - from_start;

    let mut to_start = 0usize;
    while to_start < to_lower.len() && to_lower[to_start] == CHAR_BACKWARD_SLASH {
        to_start += 1;
    }
    let mut to_end = to_lower.len();
    while to_end - 1 > to_start && to_lower[to_end - 1] == CHAR_BACKWARD_SLASH {
        to_end -= 1;
    }
    let to_len = to_end - to_start;

    let length = from_len.min(to_len);
    let mut last_common_sep: isize = -1;
    let mut index = 0usize;
    while index < length {
        let from_code = from_lower[from_start + index];
        if from_code != to_lower[to_start + index] {
            break;
        } else if from_code == CHAR_BACKWARD_SLASH {
            last_common_sep = index as isize;
        }
        index += 1;
    }

    if index != length {
        if last_common_sep == -1 {
            return to_orig;
        }
    } else {
        if to_len > length {
            if to_lower[to_start + index] == CHAR_BACKWARD_SLASH {
                return to_orig[to_start + index + 1..].to_vec();
            }
            if index == 2 {
                return to_orig[to_start + index..].to_vec();
            }
        }
        if from_len > length {
            if from_lower[from_start + index] == CHAR_BACKWARD_SLASH {
                last_common_sep = index as isize;
            } else if index == 2 {
                last_common_sep = 3;
            }
        }
        if last_common_sep == -1 {
            last_common_sep = 0;
        }
    }

    let mut out: Vec<u16> = Vec::new();
    let mut index = from_start + (last_common_sep + 1) as usize;
    while index <= from_end {
        if index == from_end || from_lower[index] == CHAR_BACKWARD_SLASH {
            if out.is_empty() {
                out.extend_from_slice(&to_units(".."));
            } else {
                out.extend_from_slice(&to_units("\\.."));
            }
        }
        index += 1;
    }

    to_start = (to_start as isize + last_common_sep).max(0) as usize;

    if !out.is_empty() {
        return concat(&[&out, &to_orig[to_start.min(to_end)..to_end]]);
    }
    if to_orig.get(to_start) == Some(&CHAR_BACKWARD_SLASH) {
        to_start += 1;
    }
    to_orig[to_start.min(to_end)..to_end].to_vec()
}

// ---------------------------------------------------------------------------
// posix
// ---------------------------------------------------------------------------

fn posix_is_absolute(path: &[u16]) -> bool {
    path.first() == Some(&CHAR_FORWARD_SLASH)
}

/// `path.posix.resolve(p)`：只实现单入参。
fn posix_resolve(arg: &[u16]) -> Vec<u16> {
    if arg.is_empty() || arg == DOT {
        let cwd = posix_cwd_units();
        if cwd.first() == Some(&CHAR_FORWARD_SLASH) {
            return cwd;
        }
    }
    let mut resolved_path: Vec<u16> = Vec::new();
    let mut resolved_absolute = false;
    if !arg.is_empty() {
        resolved_path = concat(&[arg, &FORWARD_SLASH[..], &resolved_path]);
        resolved_absolute = arg[0] == CHAR_FORWARD_SLASH;
    }
    if !resolved_absolute {
        let cwd = posix_cwd_units();
        resolved_path = concat(&[&cwd, &FORWARD_SLASH[..], &resolved_path]);
        resolved_absolute = cwd.first() == Some(&CHAR_FORWARD_SLASH);
    }
    let normalized = normalize_string(
        &resolved_path,
        !resolved_absolute,
        CHAR_FORWARD_SLASH,
        is_posix_sep,
    );
    if resolved_absolute {
        concat(&[&FORWARD_SLASH[..], &normalized])
    } else if normalized.is_empty() {
        DOT.to_vec()
    } else {
        normalized
    }
}

/// `path.posix.relative(from, to)`。
fn posix_relative(from: &[u16], to: &[u16]) -> Vec<u16> {
    if from == to {
        return Vec::new();
    }
    let from = posix_resolve(from);
    let to = posix_resolve(to);
    if from == to {
        return Vec::new();
    }

    let from_start = 1usize;
    let from_end = from.len();
    let from_len = from_end - from_start;
    let to_start = 1usize;
    let to_len = to.len() - to_start;

    let length = from_len.min(to_len);
    let mut last_common_sep: isize = -1;
    let mut index = 0usize;
    while index < length {
        let from_code = from[from_start + index];
        if from_code != to[to_start + index] {
            break;
        } else if from_code == CHAR_FORWARD_SLASH {
            last_common_sep = index as isize;
        }
        index += 1;
    }
    if index == length {
        if to_len > length {
            if to[to_start + index] == CHAR_FORWARD_SLASH {
                return to[to_start + index + 1..].to_vec();
            }
            if index == 0 {
                return to[to_start + index..].to_vec();
            }
        } else if from_len > length {
            if from[from_start + index] == CHAR_FORWARD_SLASH {
                last_common_sep = index as isize;
            } else if index == 0 {
                last_common_sep = 0;
            }
        }
    }

    let mut out: Vec<u16> = Vec::new();
    let mut index = from_start + (last_common_sep + 1) as usize;
    while index <= from_end {
        if index == from_end || from[index] == CHAR_FORWARD_SLASH {
            if out.is_empty() {
                out.extend_from_slice(&to_units(".."));
            } else {
                out.extend_from_slice(&to_units("/.."));
            }
        }
        index += 1;
    }

    let tail_start = (to_start as isize + last_common_sep).max(0) as usize;
    concat(&[&out, &to[tail_start.min(to.len())..]])
}

// ---------------------------------------------------------------------------
// 公共入口
// ---------------------------------------------------------------------------

/// `path.relative(path.resolve(workspace), path.resolve(absolutePath))`。
pub fn relative(platform: Platform, from: &str, to: &str) -> String {
    let from = to_units(from);
    let to = to_units(to);
    let units = match platform {
        Platform::Win32 => win32_relative(&from, &to),
        Platform::Posix => posix_relative(&from, &to),
    };
    from_units(&units)
}

/// `path.isAbsolute(p)`。
pub fn is_absolute(platform: Platform, path: &str) -> bool {
    let units = to_units(path);
    match platform {
        Platform::Win32 => win32_is_absolute(&units),
        Platform::Posix => posix_is_absolute(&units),
    }
}

/// `path.resolve(p)`。
pub fn resolve(platform: Platform, path: &str) -> String {
    let units = to_units(path);
    let resolved = match platform {
        Platform::Win32 => win32_resolve(&units),
        Platform::Posix => posix_resolve(&units),
    };
    from_units(&resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_relative_is_case_insensitive() {
        assert_eq!(
            relative(Platform::Win32, "D:\\proj", "d:\\PROJ\\src\\a.ts"),
            "src\\a.ts"
        );
        assert_eq!(relative(Platform::Win32, "D:\\proj", "D:\\proj"), "");
        assert_eq!(
            relative(Platform::Win32, "D:\\proj", "E:\\other\\b.ts"),
            "E:\\other\\b.ts"
        );
    }

    #[test]
    fn posix_relative_is_case_sensitive() {
        assert_eq!(
            relative(Platform::Posix, "/proj", "/proj/src/a.ts"),
            "src/a.ts"
        );
        assert_eq!(
            relative(Platform::Posix, "/proj", "/PROJ/src/a.ts"),
            "../PROJ/src/a.ts"
        );
        assert_eq!(relative(Platform::Posix, "/", "/a.ts"), "a.ts");
    }

    #[test]
    fn resolve_normalizes_dot_segments() {
        assert_eq!(
            resolve(Platform::Win32, "D:/proj/./src/../a.ts"),
            "D:\\proj\\a.ts"
        );
        assert_eq!(
            resolve(Platform::Posix, "/proj/./src/../a.ts"),
            "/proj/a.ts"
        );
        assert_eq!(resolve(Platform::Posix, "//proj//src"), "/proj/src");
    }

    #[test]
    fn is_absolute_matches_node() {
        assert!(is_absolute(Platform::Win32, "D:\\a"));
        assert!(is_absolute(Platform::Win32, "\\\\server\\share"));
        assert!(!is_absolute(Platform::Win32, "D:a"));
        assert!(is_absolute(Platform::Posix, "/a"));
        assert!(!is_absolute(Platform::Posix, "a"));
    }

    #[test]
    fn emoji_and_cjk_paths_keep_their_units() {
        assert_eq!(
            relative(Platform::Posix, "/proj", "/proj/😀/a.ts"),
            "😀/a.ts"
        );
        assert_eq!(
            relative(Platform::Win32, "D:\\项目", "D:\\项目\\源码\\文件.ts"),
            "源码\\文件.ts"
        );
    }
}
