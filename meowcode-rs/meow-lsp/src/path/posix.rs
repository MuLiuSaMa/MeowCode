//! Node `path.posix` 的移植（`win32` 共用同一个 `normalize_string`）。

fn is_sep(c: char) -> bool {
    c == '/'
}

/// Node 的 `normalizeString`：消解 `.` / `..` 与重复分隔符。
///
/// `allow_above_root` 决定绝对路径之外是否允许保留前导 `..`（相对路径需要，绝对路径不能）。
pub fn normalize_string(
    path: &[char],
    allow_above_root: bool,
    separator: char,
    is_path_separator: fn(char) -> bool,
) -> Vec<char> {
    let mut res: Vec<char> = Vec::new();
    let mut last_segment_length = 0usize;
    let mut last_slash: isize = -1;
    let mut dots: isize = 0;
    let mut code: char = '\0';

    let mut i = 0usize;
    while i <= path.len() {
        if i < path.len() {
            code = path[i];
        } else if is_path_separator(code) {
            break;
        } else {
            code = '/';
        }

        if is_path_separator(code) {
            if last_slash == i as isize - 1 || dots == 1 {
                // 连续分隔符 / `./`：什么都不做。
            } else if dots == 2 {
                let ends_with_dot_dot =
                    res.len() >= 2 && res[res.len() - 1] == '.' && res[res.len() - 2] == '.';
                if res.len() < 2 || last_segment_length != 2 || !ends_with_dot_dot {
                    if res.len() > 2 {
                        match res.iter().rposition(|c| *c == separator) {
                            None => {
                                res.clear();
                                last_segment_length = 0;
                            }
                            Some(index) => {
                                res.truncate(index);
                                let last_sep = res
                                    .iter()
                                    .rposition(|c| *c == separator)
                                    .map_or(-1isize, |p| p as isize);
                                last_segment_length = (res.len() as isize - 1 - last_sep) as usize;
                            }
                        }
                        last_slash = i as isize;
                        dots = 0;
                        i += 1;
                        continue;
                    } else if !res.is_empty() {
                        res.clear();
                        last_segment_length = 0;
                        last_slash = i as isize;
                        dots = 0;
                        i += 1;
                        continue;
                    }
                }
                if allow_above_root {
                    if !res.is_empty() {
                        res.push(separator);
                    }
                    res.push('.');
                    res.push('.');
                    last_segment_length = 2;
                }
            } else {
                let segment: Vec<char> = path[(last_slash + 1) as usize..i].to_vec();
                if !res.is_empty() {
                    res.push(separator);
                }
                res.extend(segment.iter());
                last_segment_length = (i as isize - last_slash - 1) as usize;
            }
            last_slash = i as isize;
            dots = 0;
        } else if code == '.' && dots != -1 {
            dots += 1;
        } else {
            dots = -1;
        }
        i += 1;
    }

    res
}

pub fn is_absolute(path: &str) -> bool {
    path.starts_with('/')
}

pub fn normalize(path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    if chars.is_empty() {
        return ".".to_owned();
    }
    let absolute = chars[0] == '/';
    let trailing = chars[chars.len() - 1] == '/';

    let mut out = normalize_string(&chars, !absolute, '/', is_sep);
    if out.is_empty() {
        return if absolute {
            "/".to_owned()
        } else if trailing {
            "./".to_owned()
        } else {
            ".".to_owned()
        };
    }
    if trailing {
        out.push('/');
    }
    let body: String = out.into_iter().collect();
    if absolute { format!("/{body}") } else { body }
}

pub fn join(args: &[&str]) -> String {
    let mut joined: Option<String> = None;
    for arg in args {
        if arg.is_empty() {
            continue;
        }
        joined = Some(match joined {
            None => (*arg).to_owned(),
            Some(previous) => format!("{previous}/{arg}"),
        });
    }
    match joined {
        None => ".".to_owned(),
        Some(joined) => normalize(&joined),
    }
}

pub fn resolve(args: &[&str]) -> String {
    let mut resolved_path = String::new();
    let mut resolved_absolute = false;

    let mut index = args.len() as isize - 1;
    while index >= -1 && !resolved_absolute {
        let path = if index >= 0 {
            let arg = args[index as usize];
            if arg.is_empty() {
                index -= 1;
                continue;
            }
            arg.to_owned()
        } else {
            super::cwd()
        };
        resolved_path = format!("{path}/{resolved_path}");
        resolved_absolute = path.starts_with('/');
        index -= 1;
    }

    let out = normalize_string(
        &resolved_path.chars().collect::<Vec<char>>(),
        !resolved_absolute,
        '/',
        is_sep,
    );
    let body: String = out.into_iter().collect();
    if resolved_absolute {
        format!("/{body}")
    } else if body.is_empty() {
        ".".to_owned()
    } else {
        body
    }
}

pub fn dirname(path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    if len == 0 {
        return ".".to_owned();
    }
    let has_root = chars[0] == '/';
    let mut end: isize = -1;
    let mut matched_slash = true;
    let mut i = len as isize - 1;
    while i >= 1 {
        if chars[i as usize] == '/' {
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
        return if has_root {
            "/".to_owned()
        } else {
            ".".to_owned()
        };
    }
    if has_root && end == 1 {
        return "//".to_owned();
    }
    chars[..end as usize].iter().collect()
}

pub fn basename(path: &str) -> String {
    let chars: Vec<char> = path.chars().collect();
    let len = chars.len();
    let mut end = len;
    while end > 0 && is_sep(chars[end - 1]) {
        end -= 1;
    }
    let mut index = end;
    while index > 0 {
        index -= 1;
        if is_sep(chars[index]) {
            return chars[index + 1..end].iter().collect();
        }
    }
    chars[..end].iter().collect()
}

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
        if code == b'/' {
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
    &path[start_dot as usize..end as usize]
}

/// `path.posix.relative`：按段算（Node 的 `fromStart = 1` 就是「跳过根」）。
pub fn relative(from: &str, to: &str) -> String {
    if from == to {
        return String::new();
    }
    let from_orig = resolve(&[from]);
    let to_orig = resolve(&[to]);
    if from_orig == to_orig {
        return String::new();
    }

    let from_segments = split_segments(from_orig.strip_prefix('/').unwrap_or(&from_orig));
    let to_segments = split_segments(to_orig.strip_prefix('/').unwrap_or(&to_orig));

    let common = from_segments
        .iter()
        .zip(to_segments.iter())
        .take_while(|(left, right)| left == right)
        .count();

    let mut parts: Vec<&str> = vec![".."; from_segments.len() - common];
    parts.extend(to_segments[common..].iter());
    parts.join("/")
}

fn split_segments(value: &str) -> Vec<&str> {
    if value.is_empty() {
        Vec::new()
    } else {
        value.split('/').collect()
    }
}
