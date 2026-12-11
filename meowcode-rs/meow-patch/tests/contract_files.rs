//! 文件档契约：`meowcode-rs/fixtures/patch/files.json`
//! （`node scripts/rust-patch-contract.mjs record`，104 条）。
//!
//! 每个用例在**独立临时目录**里按 spec 造出同一棵树，跑完 `readTextFile` / `planPatch` /
//! `applyPatch`，然后逐条比对：
//! - 返回值（或抛错的 message + 是否 PatchError）；
//! - **请求之后的整棵文件树**——路径、类型、size、sha256，小文件再逐字节比 base64。
//!
//! 临时目录两边不同，所以绝对路径统一换成 `{ws}` / `{out}` 记号再比。

use std::path::{Path, PathBuf};

use meow_patch::{apply_patch, plan_patch, read_text_file};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/patch");

/// 录制脚本对超过 8 KiB 的字符串做摘要（4MB 边界用例的 `content` 不能整块进 JSON）。
const SHRINK_LIMIT: usize = 8192;
/// 文件树里超过 64 KiB 的文件只留 size + sha256。
const INLINE_FILE_LIMIT: usize = 65536;

#[derive(Deserialize)]
struct Table {
    cases: Vec<FileCase>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileCase {
    name: String,
    op: String,
    tree: Vec<TreeEntry>,
    args: Args,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<ErrorRecord>,
    after: Vec<SnapshotEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Args {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    head_only: bool,
    #[serde(default)]
    patch_text: Option<String>,
    #[serde(default)]
    allow_outside_workspace: bool,
}

#[derive(Deserialize)]
struct TreeEntry {
    path: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    bytes: Option<BytesSpec>,
}

#[derive(Deserialize)]
struct BytesSpec {
    kind: String,
    #[serde(default)]
    data: Option<String>,
    #[serde(default)]
    byte: Option<u8>,
    #[serde(default)]
    count: Option<usize>,
    #[serde(default)]
    tail: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ErrorRecord {
    message: String,
    patch_error: bool,
}

#[derive(Deserialize, Serialize, PartialEq, Debug)]
struct SnapshotEntry {
    path: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    b64: Option<String>,
}

// ---------------------------------------------------------------------------
// base64 / sha256（不引入新依赖：加了就会改 Cargo.lock）
// ---------------------------------------------------------------------------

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

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).map_or(0, |byte| u32::from(*byte));
        let b2 = chunk.get(2).map_or(0, |byte| u32::from(*byte));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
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

// ---------------------------------------------------------------------------
// 与录制脚本同口径的三个变换
// ---------------------------------------------------------------------------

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

fn replace_all(text: &str, from: &str, to: &str) -> String {
    if from.is_empty() {
        return text.to_owned();
    }
    text.replace(from, to)
}

fn map_strings(value: Value, transform: &dyn Fn(String) -> String) -> Value {
    match value {
        Value::String(text) => Value::String(transform(text)),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| map_strings(item, transform))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, item)| (key, map_strings(item, transform)))
                .collect(),
        ),
        other => other,
    }
}

fn tokenize(value: Value, roots: &[(String, String)]) -> Value {
    map_strings(value, &|text: String| {
        let mut out = text;
        for (token, root) in roots {
            out = replace_all(&out, root, token);
        }
        out
    })
}

fn substitute(text: &str, roots: &[(String, String)]) -> String {
    let mut out = text.to_owned();
    for (token, root) in roots {
        out = replace_all(&out, token, root);
    }
    out
}

fn error_value(message: &str, patch_error: bool) -> Value {
    json!({ "message": message, "patchError": patch_error })
}

// ---------------------------------------------------------------------------
// 临时目录
// ---------------------------------------------------------------------------

fn join(root: &Path, relative: &str) -> PathBuf {
    let mut out = root.to_path_buf();
    for segment in relative.split('/') {
        out.push(segment);
    }
    out
}

fn materialize(root: &Path, tree: &[TreeEntry]) {
    for entry in tree {
        let target = join(root, &entry.path);
        if entry.kind == "dir" {
            std::fs::create_dir_all(&target).expect("建目录");
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("建父目录");
        }
        let bytes = entry.bytes.as_ref().expect("文件必须带 bytes");
        let data = match bytes.kind.as_str() {
            "b64" => base64_decode(bytes.data.as_deref().expect("b64 缺 data")),
            "fill" => {
                vec![bytes.byte.expect("fill 缺 byte"); bytes.count.expect("fill 缺 count")]
            }
            "fillTail" => {
                let mut out = vec![
                    bytes.byte.expect("fillTail 缺 byte");
                    bytes.count.expect("fillTail 缺 count")
                ];
                out.extend(base64_decode(
                    bytes.tail.as_deref().expect("fillTail 缺 tail"),
                ));
                out
            }
            other => panic!("未知的 bytes kind：{other}"),
        };
        std::fs::write(&target, &data).expect("写文件");
    }
}

/// JS 的字符串比较是按 UTF-16 码元；排序口径不一致会让含中文的路径顺序对不上。
fn utf16_key(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

fn walk(directory: &Path, prefix: &str, out: &mut Vec<SnapshotEntry>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        let full = directory.join(&name);
        let relative = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let Ok(info) = std::fs::metadata(&full) else {
            continue;
        };
        if info.is_dir() {
            out.push(SnapshotEntry {
                path: relative.clone(),
                kind: "dir".to_owned(),
                size: None,
                sha256: None,
                b64: None,
            });
            walk(&full, &relative, out);
            continue;
        }
        let bytes = std::fs::read(&full).expect("读文件");
        out.push(SnapshotEntry {
            path: relative,
            kind: "file".to_owned(),
            size: Some(bytes.len() as u64),
            sha256: Some(sha256_hex(&bytes)),
            b64: (bytes.len() <= INLINE_FILE_LIMIT).then(|| base64_encode(&bytes)),
        });
    }
}

fn snapshot(root: &Path) -> Vec<SnapshotEntry> {
    let mut entries = Vec::new();
    walk(root, "", &mut entries);
    entries.sort_by_key(|entry| utf16_key(&entry.path));
    entries
}

fn resolve_root(root: &Path, name: &str) -> PathBuf {
    let target = root.join(name);
    // 与录制脚本一致：存在就 realpath（展开 junction / 8.3 短名），不存在就用词法路径
    std::fs::canonicalize(&target).unwrap_or(target)
}

#[test]
fn file_operations_match_node() {
    let path = PathBuf::from(Path::new(FIXTURES)).join("files.json");
    let table: Table = serde_json::from_str(
        &std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{} 缺失（{error}）：先跑 record", path.display())),
    )
    .expect("files.json 必须能解析");

    let mut mismatches: Vec<String> = Vec::new();
    for (index, case) in table.cases.iter().enumerate() {
        let root = std::env::temp_dir().join(format!(
            "meow-patch-contract-rs-{}-{index}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("建临时根");

        materialize(&root, &case.tree);
        let ws_root = resolve_root(&root, "ws");
        let out_root = resolve_root(&root, "out");
        let roots = vec![
            ("{out}".to_owned(), out_root.to_string_lossy().into_owned()),
            ("{ws}".to_owned(), ws_root.to_string_lossy().into_owned()),
        ];

        let (actual_result, actual_error): (Option<Value>, Option<Value>) = match case.op.as_str() {
            "readTextFile" => {
                let target = join(
                    &root,
                    case.args.path.as_deref().expect("readTextFile 缺 path"),
                );
                match read_text_file(&target, case.args.head_only) {
                    Ok(outcome) => (Some(serde_json::to_value(&outcome).unwrap()), None),
                    Err(error) => (None, Some(error_value(&error.to_string(), false))),
                }
            }
            "planPatch" | "applyPatch" => {
                let patch_text = substitute(
                    case.args
                        .patch_text
                        .as_deref()
                        .expect("补丁用例缺 patchText"),
                    &roots,
                );
                let outcome = if case.op == "planPatch" {
                    plan_patch(&ws_root, &patch_text, case.args.allow_outside_workspace)
                        .map(|planned| serde_json::to_value(&planned).unwrap())
                } else {
                    apply_patch(&ws_root, &patch_text, case.args.allow_outside_workspace)
                        .map(|result| serde_json::to_value(&result).unwrap())
                };
                match outcome {
                    Ok(value) => (Some(value), None),
                    Err(error) => (
                        None,
                        Some(error_value(error.message(), error.is_patch_error())),
                    ),
                }
            }
            other => panic!("未知的 op：{other}"),
        };

        let actual_result = actual_result.map(|value| tokenize(shrink(value), &roots));
        let actual_error = actual_error.map(|value| tokenize(value, &roots));
        let actual_tree = snapshot(&root);

        let expected_error = case
            .error
            .as_ref()
            .map(|error| error_value(&error.message, error.patch_error));
        let expected_result = case.result.clone().unwrap_or(Value::Null);

        let result_matches = match &actual_result {
            Some(actual) => {
                serde_json::to_string(actual).unwrap()
                    == serde_json::to_string(&expected_result).unwrap()
            }
            None => expected_result.is_null(),
        };
        let error_matches = match (&actual_error, &expected_error) {
            (Some(actual), Some(expected)) => {
                serde_json::to_string(actual).unwrap() == serde_json::to_string(expected).unwrap()
            }
            (None, None) => true,
            _ => false,
        };
        let tree_matches = serde_json::to_string(&actual_tree).unwrap()
            == serde_json::to_string(&case.after).unwrap();

        if !(result_matches && error_matches && tree_matches) {
            mismatches.push(format!(
                "#{} {}\n  期望结果: {}\n  实际结果: {}\n  期望错误: {}\n  实际错误: {}\n  期望文件树: {}\n  实际文件树: {}",
                index,
                case.name,
                serde_json::to_string(&expected_result).unwrap(),
                serde_json::to_string(&actual_result).unwrap(),
                serde_json::to_string(&expected_error).unwrap(),
                serde_json::to_string(&actual_error).unwrap(),
                serde_json::to_string(&case.after).unwrap(),
                serde_json::to_string(&actual_tree).unwrap(),
            ));
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    assert!(
        mismatches.is_empty(),
        "{} / {} 条文件档用例不一致：\n{}",
        mismatches.len(),
        table.cases.len(),
        mismatches
            .iter()
            .take(10)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
