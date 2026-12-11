//! `Buffer.from(data, "base64")` 的等价解码器。
//!
//! 消息里的图片 / 文档是 base64 字符串，落盘时 Node 用 `Buffer.from(data, "base64")` 解成原始
//! 字节写进 `sessions/assets/<sessionId>/`。Node 的解码器很宽松：
//! - 非法字符直接跳过（`"!!YWJj!!"` → `abc`）；
//! - 遇到 `=` 立刻停止，后面的内容全部丢弃（`"YQ==YQ=="` → `a`）；
//! - 不要求补齐（`"YQ"` → `a`，`"Y"` → 空）；
//! - 同时接受标准字母表与 base64url（`-` / `_`）。
//!
//! 严格的解码器会在这些输入上报错，行为就分叉了。

/// 解码 base64；`data` 不是字符串时返回 `None`（Node 那里 `Buffer.from(undefined)` 抛错，
/// 调用方 `persistAssets` 把它吞成「不写引用」）。
pub fn decode(data: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 4 * 3);
    let mut accumulator: u32 = 0;
    let mut bits = 0u32;
    for byte in data.bytes() {
        if byte == b'=' {
            break;
        }
        let Some(value) = decode_byte(byte) else {
            continue;
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((accumulator >> bits) & 0xFF) as u8);
            accumulator &= (1 << bits) - 1;
        }
    }
    out
}

fn decode_byte(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        // 标准字母表与 base64url 都认
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 期望值取自 Node：`Buffer.from(input, "base64").toString("latin1")`。
    #[test]
    fn decoding_matches_node_on_the_awkward_inputs() {
        for (input, expected) in [
            ("YWJj", "abc"),
            ("YWJjZA==", "abcd"),
            ("YWJjZA", "abcd"),
            ("Y", ""),
            ("YQ", "a"),
            ("Y Q==", "a"),
            ("YWJj\n", "abc"),
            ("!!YWJj!!", "abc"),
            ("YWJjZA=", "abcd"),
            ("YW-Jj", "ao\u{89}"),
            ("YW_Jj", "ao\u{c9}"),
            ("QQ==", "A"),
            ("QR==", "A"),
            ("YQ==YQ==", "a"),
            ("YQ=", "a"),
            ("YQ=YQ", "a"),
            ("=YWJj", ""),
            ("YWJj==", "abc"),
        ] {
            assert_eq!(
                decode(input)
                    .iter()
                    .map(|byte| *byte as char)
                    .collect::<String>(),
                expected,
                "{input:?}"
            );
        }
    }
}
