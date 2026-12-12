//! 按文本安全读取（对齐 `src/agent/edit-content.ts` 的 `readTextFile`）。
//!
//! `headOnly=true` 用于只展示头部的读工具：超出上限只截断不报错；
//! `false` 用于写 / 编辑路径：超过上限直接拒绝，避免整文件进内存后再截断。
//!
//! 两处必须照搬 Node 的细节，否则「读得到、写不回」：
//! - 读窗口是 `min(size, MAX_TEXT_BYTES + 1)`——多读的那 1 字节让 `oversized` 能区分
//!   "正好等于上限" 与 "超过上限"；
//! - 只做**一次** `read` 系统调用，Node 也是单次 `handle.read`，不做补读循环。

use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::text::{
    MAX_TEXT_BYTES, ReadTextOutcome, TextFailure, TextFile, decode_text, detect_line_ending,
    looks_binary,
};

/// BOM 字符。`decodeUtf8Strict` 用 `ignoreBOM: true`，所以它原样留在解码结果里。
const BOM: char = '\u{FEFF}';

/// `readTextFile`。
pub fn read_text_file(file: &Path, head_only: bool) -> std::io::Result<ReadTextOutcome> {
    // Node 用 `fs.stat`（跟随软链接），失败一律当作 missing
    let Ok(info) = std::fs::metadata(file) else {
        return Ok(ReadTextOutcome::Failed {
            reason: TextFailure::Missing,
            size: 0,
        });
    };
    if info.is_dir() {
        return Ok(ReadTextOutcome::Failed {
            reason: TextFailure::Directory,
            size: info.len(),
        });
    }
    if !head_only && info.len() > MAX_TEXT_BYTES {
        return Ok(ReadTextOutcome::Failed {
            reason: TextFailure::TooLarge,
            size: info.len(),
        });
    }

    let length = info.len().min(MAX_TEXT_BYTES + 1) as usize;
    let mut buffer = vec![0u8; length];
    let mut handle = File::open(file)?;
    let read = handle.read(&mut buffer)?;
    let bytes = &buffer[..read];

    if looks_binary(bytes) {
        return Ok(ReadTextOutcome::Failed {
            reason: TextFailure::Binary,
            size: info.len(),
        });
    }
    // 严格 UTF-8 失败时按 GB18030 再试一次（head-only 允许窗口切在多字节字符中间）
    let Some((decoded, encoding)) = decode_text(bytes, head_only) else {
        return Ok(ReadTextOutcome::Failed {
            reason: TextFailure::NotUtf8,
            size: info.len(),
        });
    };
    let bom = decoded.starts_with(BOM);
    let body = if bom {
        decoded[BOM.len_utf8()..].to_owned()
    } else {
        decoded
    };
    Ok(ReadTextOutcome::Ok {
        file: TextFile {
            bom,
            ending: detect_line_ending(&body),
            content: body,
            oversized: info.len() > read as u64,
            size: info.len(),
            encoding,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("meow-read-text-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_and_directory_are_reported_before_reading() {
        let dir = temp_dir("kinds");
        let missing = dir.join("nope.txt");
        assert_eq!(
            read_text_file(&missing, false).unwrap(),
            ReadTextOutcome::Failed {
                reason: TextFailure::Missing,
                size: 0
            }
        );
        assert!(matches!(
            read_text_file(&dir, false).unwrap(),
            ReadTextOutcome::Failed {
                reason: TextFailure::Directory,
                ..
            }
        ));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bom_and_crlf_survive_the_round_trip() {
        let dir = temp_dir("shape");
        let file = dir.join("win.txt");
        fs::write(&file, "\u{FEFF}a\r\nb\r\n".as_bytes()).unwrap();
        let outcome = read_text_file(&file, false).unwrap();
        let ReadTextOutcome::Ok { file: text } = outcome else {
            panic!("应当读成功");
        };
        assert!(text.bom);
        assert_eq!(text.ending, crate::text::LineEnding::Crlf);
        assert_eq!(text.content, "a\r\nb\r\n");
        assert!(!text.oversized);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_size_boundary_is_inclusive_and_head_only_truncates() {
        let dir = temp_dir("limit");
        let exact = dir.join("exact.bin");
        fs::write(&exact, vec![b'a'; MAX_TEXT_BYTES as usize]).unwrap();
        let ReadTextOutcome::Ok { file: text } = read_text_file(&exact, false).unwrap() else {
            panic!("正好等于上限不该被拒");
        };
        assert!(!text.oversized);
        assert_eq!(text.size, MAX_TEXT_BYTES);

        let over = dir.join("over.bin");
        fs::write(&over, vec![b'a'; MAX_TEXT_BYTES as usize + 1]).unwrap();
        assert!(matches!(
            read_text_file(&over, false).unwrap(),
            ReadTextOutcome::Failed {
                reason: TextFailure::TooLarge,
                ..
            }
        ));
        // headOnly 读 MAX+1 字节，正好等于文件大小 → 不算 oversized
        let ReadTextOutcome::Ok { file: text } = read_text_file(&over, true).unwrap() else {
            panic!("headOnly 不该报错");
        };
        assert!(!text.oversized);

        let more = dir.join("more.bin");
        fs::write(&more, vec![b'a'; MAX_TEXT_BYTES as usize + 2]).unwrap();
        let ReadTextOutcome::Ok { file: text } = read_text_file(&more, true).unwrap() else {
            panic!("headOnly 不该报错");
        };
        assert!(text.oversized);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn gbk_text_is_decoded_and_keeps_its_encoding_marker() {
        let dir = temp_dir("gbk");
        let file = dir.join("gbk.txt");
        let bytes = encoding_rs::GB18030.encode("中文\n第二行\n").0.into_owned();
        fs::write(&file, &bytes).unwrap();
        let ReadTextOutcome::Ok { file: text } = read_text_file(&file, false).unwrap() else {
            panic!("GBK 应该能读");
        };
        assert_eq!(text.content, "中文\n第二行\n");
        assert_eq!(text.encoding, crate::text::TextEncoding::Gb18030);
        assert_eq!(text.ending, crate::text::LineEnding::Lf);
        assert!(!text.bom);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_truncated_multibyte_tail_reads_as_not_utf8() {
        let dir = temp_dir("cut");
        let file = dir.join("cut.txt");
        let mut bytes = vec![b'a'; MAX_TEXT_BYTES as usize];
        bytes.extend_from_slice("中".as_bytes());
        fs::write(&file, &bytes).unwrap();
        // 读窗口在 MAX+1 处把「中」切成两半
        assert!(matches!(
            read_text_file(&file, true).unwrap(),
            ReadTextOutcome::Failed {
                reason: TextFailure::NotUtf8,
                ..
            }
        ));
        fs::remove_dir_all(&dir).unwrap();
    }
}
