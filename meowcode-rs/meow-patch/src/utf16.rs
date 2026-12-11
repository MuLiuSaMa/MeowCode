//! UTF-16 码元视角的切片工具。
//!
//! Node 的 `String` 是 UTF-16 序列：`indexOf` / `slice` / 正则的 `match.index` /
//! `charCodeAt` 全部按码元计数，而 Rust 的 `&str` 是 UTF-8 字节。补丁解析的
//! `trimmed.slice(0, 80)`、`locateAll` 的 `start` / `end`、`applyTextEdit` 的替换边界
//! 都是码元偏移——差一个码元，替换就会落在错的位置上。
//!
//! 已知偏差（与 `meow-edit` 的 UTF-16 切片同款）：切点落在代理对中间时，Node 会留下一个
//! 落单代理项，Rust 没法表示，只能回落到该字符的起点。Node 侧的输入本身含落单代理项时
//! （JSON 里写成 `\ud83d`）`serde_json` 直接拒绝解析，所以这条路径在契约里不可达。

use meow_store::js::utf16_len;

/// UTF-16 码元偏移 → 字节偏移。落在代理对中间时回落到该字符的起点。
pub(crate) fn byte_at(text: &str, offset: usize) -> usize {
    let mut units = 0usize;
    for (byte, ch) in text.char_indices() {
        if units >= offset {
            return byte;
        }
        units += ch.len_utf16();
        if units > offset {
            return byte;
        }
    }
    text.len()
}

/// 字节偏移 → UTF-16 码元偏移（调用方保证是字符边界）。
pub(crate) fn units_at(text: &str, byte: usize) -> usize {
    utf16_len(&text[..byte])
}

/// `text.slice(start, end)`：含 Node 的钳制（越界收到边界）与 start > end 时的交换。
pub(crate) fn slice(text: &str, start: usize, end: usize) -> String {
    let len = utf16_len(text);
    let mut start = start.min(len);
    let mut end = end.min(len);
    if start > end {
        std::mem::swap(&mut start, &mut end);
    }
    text[byte_at(text, start)..byte_at(text, end)].to_owned()
}

/// 不小于 `offset` 的第一个字符边界。
pub(crate) fn next_boundary(text: &str, offset: usize) -> usize {
    if offset >= text.len() {
        return text.len();
    }
    let mut byte = offset;
    while !text.is_char_boundary(byte) {
        byte += 1;
    }
    byte
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_convert_both_ways() {
        // a=1 码元，😀=2 码元 4 字节
        let text = "a😀b";
        assert_eq!(byte_at(text, 0), 0);
        assert_eq!(byte_at(text, 1), 1);
        assert_eq!(byte_at(text, 3), 5);
        assert_eq!(byte_at(text, 4), 6);
        assert_eq!(byte_at(text, 99), 6);
        // 代理对中间：回落到该字符起点
        assert_eq!(byte_at(text, 2), 1);
        assert_eq!(units_at(text, 1), 1);
        assert_eq!(units_at(text, 5), 3);
        assert_eq!(units_at(text, 6), 4);
    }

    #[test]
    fn slice_clamps_and_swaps_like_javascript() {
        assert_eq!(slice("abcdef", 1, 3), "bc");
        assert_eq!(slice("abcdef", 0, 99), "abcdef");
        assert_eq!(slice("abcdef", 99, 100), "");
        assert_eq!(slice("abcdef", 4, 2), "cd");
        assert_eq!(slice("中文abc", 0, 2), "中文");
    }

    #[test]
    fn next_boundary_skips_into_a_surrogate_pair() {
        let text = "a😀";
        assert_eq!(next_boundary(text, 0), 0);
        // 字节 2 / 3 落在代理对内部，下一个边界是 5
        assert_eq!(next_boundary(text, 2), 5);
        assert_eq!(next_boundary(text, 3), 5);
        assert_eq!(next_boundary(text, 5), 5);
        assert_eq!(next_boundary(text, 99), 5);
    }
}
