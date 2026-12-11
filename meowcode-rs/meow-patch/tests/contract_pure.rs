//! 纯函数档契约：`meowcode-rs/fixtures/patch/pure.json`
//! （`node scripts/rust-patch-contract.mjs record`，1693 条）。
//!
//! 比对方式是把两边都序列化成 JSON 文本再逐字比——`serde_json` 的 `Value` 相等不比较键序，
//! 而 `applyTextEdit` / `ReadTextOutcome` 的键序本身就是契约的一部分。

use std::path::{Path, PathBuf};

use meow_patch::{
    EditLevel, LineEnding, LocateOptions, MAX_TEXT_BYTES, MultiEditOutcome, TextFile,
    apply_text_edit, decode_utf8_strict, detect_line_ending, force_line_ending, level_label,
    line_of_offset, locate_all, looks_binary, multi_edit_paths, parse_patch, patch_paths,
    read_multi_edit_groups, shape_for_write, with_bom,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/patch");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Table {
    patch_texts: Vec<String>,
    contents: Vec<String>,
    needles: Vec<String>,
    new_strings: Vec<String>,
    buffers: Vec<String>,
    text_files: Vec<Option<TextFile>>,
    multi_edit_inputs: Vec<Value>,
    cases: Vec<Case>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    op: String,
    #[serde(default)]
    text_index: Option<usize>,
    #[serde(default)]
    content_index: Option<usize>,
    #[serde(default)]
    needle_index: Option<usize>,
    #[serde(default)]
    new_index: Option<usize>,
    #[serde(default)]
    buffer_index: Option<usize>,
    #[serde(default)]
    existing_index: Option<usize>,
    #[serde(default)]
    input_index: Option<usize>,
    #[serde(default)]
    levels: Option<Vec<EditLevel>>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    ending: Option<LineEnding>,
    #[serde(default)]
    bom: Option<bool>,
    #[serde(default)]
    offset: Option<f64>,
    #[serde(default)]
    replace_all: bool,
    #[serde(default)]
    level: Option<EditLevel>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<ErrorRecord>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ErrorRecord {
    message: String,
    patch_error: bool,
}

fn base64_decode(text: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() / 4 * 3);
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => u32::from(byte - b'A'),
            b'a'..=b'z' => u32::from(byte - b'a' + 26),
            b'0'..=b'9' => u32::from(byte - b'0' + 52),
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' => continue,
            other => panic!("非法 base64 字符：{other}"),
        };
        buffer = (buffer << 6) | value;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }
    out
}

fn error_value(message: &str, patch_error: bool) -> Value {
    json!({ "message": message, "patchError": patch_error })
}

/// 录制脚本对超过 8 KiB 的字符串做了摘要；纯函数档里没有触发，但保持同一套口径。
const SHRINK_LIMIT: usize = 8192;

fn shrink(value: Value) -> Value {
    match value {
        Value::String(text) if text.encode_utf16().count() > SHRINK_LIMIT => json!({
            "$text": {
                "length": text.encode_utf16().count(),
                "sha256": sha256_hex(text.as_bytes()),
            }
        }),
        Value::Array(items) => Value::Array(items.into_iter().map(shrink).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| (key, shrink(item)))
                .collect(),
        ),
        other => other,
    }
}

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn sha256_hex(data: &[u8]) -> String {
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut message = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    for block in message.chunks(64) {
        let mut w = [0u32; 64];
        for (index, word) in block.chunks(4).enumerate() {
            w[index] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for index in 16..64 {
            let s0 = w[index - 15].rotate_right(7)
                ^ w[index - 15].rotate_right(18)
                ^ (w[index - 15] >> 3);
            let s1 = w[index - 2].rotate_right(17)
                ^ w[index - 2].rotate_right(19)
                ^ (w[index - 2] >> 10);
            w[index] = w[index - 16]
                .wrapping_add(s0)
                .wrapping_add(w[index - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for index in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }
    state.iter().map(|word| format!("{word:08x}")).collect()
}

#[test]
fn sha256_matches_the_published_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn pure_functions_match_node() {
    let path = PathBuf::from(Path::new(FIXTURES)).join("pure.json");
    let table: Table = serde_json::from_str(
        &std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{} 缺失（{error}）：先跑 record", path.display())),
    )
    .expect("pure.json 必须能解析");

    let mut mismatches: Vec<String> = Vec::new();
    for (index, case) in table.cases.iter().enumerate() {
        let content = case
            .content_index
            .map(|at| table.contents[at].as_str())
            .unwrap_or_default();
        let needle = case
            .needle_index
            .map(|at| table.needles[at].as_str())
            .unwrap_or_default();

        let actual: Value = match case.op.as_str() {
            "parsePatch" => {
                let text = &table.patch_texts[case.text_index.expect("textIndex")];
                match parse_patch(text) {
                    Ok(operations) => serde_json::to_value(&operations).expect("可序列化"),
                    Err(error) => error_value(error.message(), true),
                }
            }
            "patchPaths" => {
                let text = &table.patch_texts[case.text_index.expect("textIndex")];
                serde_json::to_value(patch_paths(text)).expect("可序列化")
            }
            "detectLineEnding" => serde_json::to_value(detect_line_ending(content)).unwrap(),
            "forceLineEnding" => {
                serde_json::to_value(force_line_ending(content, case.ending.expect("ending")))
                    .unwrap()
            }
            "withBom" => serde_json::to_value(with_bom(content, case.bom.expect("bom"))).unwrap(),
            "lineOfOffset" => {
                serde_json::to_value(line_of_offset(content, case.offset.expect("offset"))).unwrap()
            }
            "shapeForWrite" => {
                let existing =
                    table.text_files[case.existing_index.expect("existingIndex")].as_ref();
                serde_json::to_value(shape_for_write(content, existing)).unwrap()
            }
            "locateAll" => {
                let options = LocateOptions {
                    levels: case.levels.clone(),
                    limit: case.limit,
                };
                serde_json::to_value(locate_all(content, needle, &options)).unwrap()
            }
            "applyTextEdit" => {
                let new_string = &table.new_strings[case.new_index.expect("newIndex")];
                serde_json::to_value(apply_text_edit(
                    content,
                    needle,
                    new_string,
                    case.replace_all,
                ))
                .unwrap()
            }
            "looksBinary" => {
                let buffer = base64_decode(&table.buffers[case.buffer_index.expect("bufferIndex")]);
                serde_json::to_value(looks_binary(&buffer)).unwrap()
            }
            "decodeUtf8Strict" => {
                let buffer = base64_decode(&table.buffers[case.buffer_index.expect("bufferIndex")]);
                serde_json::to_value(decode_utf8_strict(&buffer)).unwrap()
            }
            "readMultiEditGroups" => {
                let input = &table.multi_edit_inputs[case.input_index.expect("inputIndex")];
                match read_multi_edit_groups(Some(input)) {
                    MultiEditOutcome::Groups(groups) => {
                        serde_json::to_value(&groups).expect("可序列化")
                    }
                    MultiEditOutcome::Error(message) => Value::String(message),
                }
            }
            "multiEditPaths" => {
                let input = &table.multi_edit_inputs[case.input_index.expect("inputIndex")];
                serde_json::to_value(multi_edit_paths(Some(input))).unwrap()
            }
            "levelLabel" => Value::String(level_label(case.level.expect("level")).to_owned()),
            "maxTextBytes" => serde_json::to_value(MAX_TEXT_BYTES).unwrap(),
            other => panic!("未知的 op：{other}"),
        };

        let actual = shrink(actual);
        let expected = match (&case.error, &case.result) {
            (Some(error), _) => error_value(&error.message, error.patch_error),
            (None, Some(result)) => result.clone(),
            (None, None) => Value::Null,
        };
        if serde_json::to_string(&actual).unwrap() != serde_json::to_string(&expected).unwrap() {
            mismatches.push(format!(
                "#{index} {}\n  期望: {}\n  实际: {}",
                serde_json::to_string(case).unwrap_or_default(),
                serde_json::to_string(&expected).unwrap(),
                serde_json::to_string(&actual).unwrap()
            ));
        }
    }

    assert!(
        mismatches.is_empty(),
        "{} / {} 条纯函数用例不一致：\n{}",
        mismatches.len(),
        table.cases.len(),
        mismatches
            .iter()
            .take(20)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
