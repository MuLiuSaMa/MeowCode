//! 只读文件工具的契约：`meowcode-rs/fixtures/tool-read/expected.json`
//! （`node scripts/rust-tool-read-contract.mjs record`）。
//!
//! 比对口径：
//! - `ToolResult` 按 `JSON.stringify` 的**原文**比（键序、可选字段缺省、数字形态都是契约）；
//! - 请求之后的文件树按「相对路径集合 + 落盘产物的 (tool, size, sha256)」比；
//! - 落盘文件名里的时间戳与随机后缀、以及工作区绝对路径统一归一化（与录制脚本同一套规则）；
//! - ripgrep 固定成 fixture meta 里记录的那一份二进制（两边的 rg 版本必须一致）。

use base64::Engine as _;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use meow_tool_read::{
    GrepOptions, ReadState, ShrinkOutcome, ShrinkRequest, ToolResult, ToolRunOptions, execute_tool,
    search_glob, search_grep,
};
use serde_json::Value;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/tool-read");
const TOOL_OUTPUT_DIR: &str = ".meowcode/tool-output";

/// 录像里的 rg 绝对路径属于录制机（`D:\MeowCode\node_modules\...`）。
///
/// CI 的 checkout 在别的盘/别的目录，那个路径必然不存在；直接拿来 spawn 会让所有
/// 搜索用例整组失败。这里按仓库里的 pnpm 布局找回同一个包（版本由 lockfile 钉死），
/// 再退回 PATH —— 契约要的是同一个二进制，不是同一个绝对路径。
fn resolve_ripgrep(recorded: &str) -> String {
    if Path::new(recorded).is_file() {
        return recorded.to_string();
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace_root = manifest
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| manifest.to_path_buf());
    let package = Path::new("node_modules")
        .join("@vscode")
        .join("ripgrep-win32-x64")
        .join("bin")
        .join("rg.exe");
    let mut candidates = vec![workspace_root.join(&package)];
    let pnpm = workspace_root.join("node_modules").join(".pnpm");
    if let Ok(entries) = std::fs::read_dir(&pnpm) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("@vscode+ripgrep-win32-x64@") {
                candidates.push(entry.path().join("node_modules").join(&package));
            }
        }
    }
    if let Some(found) = candidates.into_iter().find(|path| path.is_file()) {
        return found.to_string_lossy().into_owned();
    }
    let binary = if cfg!(windows) { "rg.exe" } else { "rg" };
    if let Ok(path) = std::env::var("PATH") {
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join(binary);
            if candidate.is_file() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    recorded.to_string()
}

// ---------------------------------------------------------------------------
// SHA-256（落盘产物的内容指纹；不加新依赖）
// ---------------------------------------------------------------------------
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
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

    for chunk in message.chunks(64) {
        let mut w = [0u32; 64];
        for (index, word) in chunk.chunks(4).enumerate() {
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
            let temp1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[index])
                .wrapping_add(w[index]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(value);
        }
    }
    state.iter().map(|word| format!("{word:08x}")).collect()
}

// ---------------------------------------------------------------------------
// 工作区复刻（与录制脚本的 materialise / buildWorkspace 一一对应）
// ---------------------------------------------------------------------------
fn entry_target(root: &Path, relative: &str) -> PathBuf {
    let mut path = root.to_path_buf();
    for segment in relative.split('/') {
        path.push(segment);
    }
    path
}

fn materialise(entry: &Value, root: &Path) {
    let path = entry["path"].as_str().expect("entry.path");
    let target = entry_target(root, path);
    if entry.get("skip").and_then(Value::as_bool) == Some(true) {
        return;
    }
    if entry.get("dir").and_then(Value::as_bool) == Some(true) {
        std::fs::create_dir_all(&target).unwrap();
        return;
    }
    std::fs::create_dir_all(target.parent().unwrap()).unwrap();
    if let Some(text) = entry.get("text").and_then(Value::as_str) {
        std::fs::write(&target, text.as_bytes()).unwrap();
        return;
    }
    if let Some(encoded) = entry.get("base64").and_then(Value::as_str) {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("base64 必须可解");
        std::fs::write(&target, bytes).unwrap();
        return;
    }
    if let Some(repeat) = entry.get("repeat") {
        let unit = repeat["unit"].as_str().expect("repeat.unit");
        let times = repeat["times"].as_u64().expect("repeat.times") as usize;
        let mut body = String::with_capacity(unit.len() * times);
        for _ in 0..times {
            body.push_str(unit);
        }
        std::fs::write(&target, body.as_bytes()).unwrap();
        return;
    }
    if let Some(lines) = entry.get("lines") {
        let count = lines["count"].as_u64().expect("lines.count") as usize;
        let template = lines["template"].as_str().expect("lines.template");
        let body = (1..=count)
            .map(|index| template.replace("{i}", &index.to_string()))
            .collect::<Vec<_>>()
            .join("\n");
        let trailing = lines
            .get("trailingNewline")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let body = if trailing { format!("{body}\n") } else { body };
        std::fs::write(&target, body.as_bytes()).unwrap();
        return;
    }
    panic!("未知的工作区条目：{entry}");
}

fn build_workspace(spec: &Value, root: &Path) {
    std::fs::create_dir_all(root).unwrap();
    if let Some(files) = spec.get("files").and_then(Value::as_array) {
        for entry in files {
            materialise(entry, root);
        }
    }
    if let Some(groups) = spec.get("generate").and_then(Value::as_array) {
        for group in groups {
            let dir = entry_target(root, group["dir"].as_str().expect("generate.dir"));
            std::fs::create_dir_all(&dir).unwrap();
            let count = group["count"].as_u64().expect("generate.count");
            let name = group["name"].as_str().expect("generate.name");
            let content = group["content"].as_str().expect("generate.content");
            for index in 1..=count {
                let file = dir.join(name.replace("{i}", &index.to_string()));
                std::fs::write(&file, content.as_bytes()).unwrap();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 归一化（与录制脚本同一套规则）
// ---------------------------------------------------------------------------
fn normalize_artifacts(text: &str) -> String {
    // 与录制脚本的 ARTIFACT_RE 同一形状：
    // `.meowcode/tool-output/<tool>-<YYYY-MM-DD>T<HH-MM-SS-mmm>Z-<8 hex>.log`
    let prefix = format!("{TOOL_OUTPUT_DIR}/");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find(&prefix) {
        out.push_str(&rest[..index + prefix.len()]);
        rest = &rest[index + prefix.len()..];
        match parse_artifact_name(rest) {
            Some((tool, consumed)) => {
                out.push_str(&format!("{tool}-<STAMP>-<ID>.log"));
                rest = &rest[consumed..];
            }
            None => continue,
        }
    }
    out.push_str(rest);
    out
}

/// 解析 `<tool>-<stamp>-<id>.log`，返回（tool 名, 消耗的字节数）。
fn parse_artifact_name(text: &str) -> Option<(String, usize)> {
    const STAMP: &str = "-dddd-dd-ddTdd-dd-dd-dddZ";
    let bytes = text.as_bytes();
    let mut tool_end = 0;
    while tool_end < bytes.len()
        && (bytes[tool_end].is_ascii_alphanumeric() || bytes[tool_end] == b'_')
    {
        tool_end += 1;
    }
    if tool_end == 0 || text.len() < tool_end + STAMP.len() + 13 {
        return None;
    }
    let tool = text[..tool_end].to_owned();
    let tail = &bytes[tool_end..];
    // 时间戳：固定 25 字节，逐位校验形状
    let digits_at = [
        1usize, 2, 3, 4, 6, 7, 9, 10, 12, 13, 15, 16, 18, 19, 21, 22, 23,
    ];
    let literals = [
        (0, b'-'),
        (5, b'-'),
        (8, b'-'),
        (11, b'T'),
        (14, b'-'),
        (17, b'-'),
        (20, b'-'),
        (24, b'Z'),
    ];
    if digits_at.iter().any(|index| !tail[*index].is_ascii_digit()) {
        return None;
    }
    if literals
        .iter()
        .any(|(index, expected)| tail[*index] != *expected)
    {
        return None;
    }
    if tail[25] != b'-' {
        return None;
    }
    if !tail[26..34].iter().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    if &tail[34..38] != b".log" {
        return None;
    }
    Some((tool, tool_end + 38))
}

fn normalize_roots(text: &str, roots: &[(String, &str)]) -> String {
    let mut out = text.to_owned();
    for (needle, placeholder) in roots {
        if needle.is_empty() {
            continue;
        }
        // 归一化发生在 JSON 序列化之后：字符串里的反斜杠是双写的，必须先试这个形态
        let variants = [
            needle.replace('\\', "\\\\"),
            needle.clone(),
            needle.replace('\\', "/"),
            needle.replace('/', "\\"),
        ];
        for variant in variants {
            if !variant.is_empty() {
                out = out.replace(variant.as_str(), placeholder);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 文件树
// ---------------------------------------------------------------------------
struct Artifact {
    tool: String,
    size: u64,
    sha256: String,
    content: Option<String>,
}

struct Tree {
    entries: Vec<String>,
    artifacts: Vec<Artifact>,
}

fn walk(root: &Path) -> Tree {
    let mut entries: BTreeSet<String> = BTreeSet::new();
    let mut artifacts: Vec<Artifact> = Vec::new();
    let mut stack = vec![String::new()];
    while let Some(relative) = stack.pop() {
        let absolute = if relative.is_empty() {
            root.to_path_buf()
        } else {
            entry_target(root, &relative)
        };
        let Ok(read) = std::fs::read_dir(&absolute) else {
            continue;
        };
        for entry in read.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let child = if relative.is_empty() {
                name
            } else {
                format!("{relative}/{name}")
            };
            if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                entries.insert(child.clone());
                stack.push(child);
                continue;
            }
            if child.starts_with(&format!("{TOOL_OUTPUT_DIR}/")) {
                let buffer = std::fs::read(entry.path()).unwrap();
                let tail = &child[TOOL_OUTPUT_DIR.len() + 1..];
                let tool = tail.split('-').next().unwrap_or_default().to_owned();
                artifacts.push(Artifact {
                    tool,
                    size: buffer.len() as u64,
                    sha256: sha256_hex(&buffer),
                    content: (buffer.len() <= 4096)
                        .then(|| String::from_utf8_lossy(&buffer).into_owned()),
                });
                continue;
            }
            entries.insert(child);
        }
    }
    artifacts.sort_by(|left, right| {
        left.tool
            .cmp(&right.tool)
            .then_with(|| left.sha256.cmp(&right.sha256))
    });
    Tree {
        entries: entries.into_iter().collect(),
        artifacts,
    }
}

// ---------------------------------------------------------------------------
// 注入的回调桩（与录制脚本的 SHRINK_STUBS / COVERAGE_STUBS 同名同值）
// ---------------------------------------------------------------------------
fn shrink_stub(name: &str) -> Option<Box<dyn meow_tool_read::ShrinkImage>> {
    let outcome = |ok: bool,
                   data: Option<&str>,
                   mime: Option<&str>,
                   width: Option<f64>,
                   height: Option<f64>,
                   bytes: Option<f64>,
                   original_width: Option<f64>,
                   original_height: Option<f64>,
                   error: Option<&str>| ShrinkOutcome {
        ok,
        data: data.map(str::to_owned),
        mime_type: mime.map(str::to_owned),
        width,
        height,
        bytes,
        original_width,
        original_height,
        error: error.map(str::to_owned),
    };
    let stub: Box<dyn meow_tool_read::ShrinkImage> = match name {
        "ok-dims" => Box::new(move |_: &ShrinkRequest<'_>| {
            Ok(outcome(
                true,
                Some("c2hydW5r"),
                Some("image/jpeg"),
                Some(800.0),
                Some(600.0),
                Some(1_048_576.0),
                Some(3200.0),
                Some(2400.0),
                None,
            ))
        }),
        "ok-small" => Box::new(move |_: &ShrinkRequest<'_>| {
            Ok(outcome(
                true,
                Some("c21hbGw="),
                Some("image/png"),
                Some(100.0),
                Some(80.0),
                Some(2048.0),
                Some(100.0),
                Some(80.0),
                None,
            ))
        }),
        "ok-nodims" => Box::new(move |_: &ShrinkRequest<'_>| {
            Ok(outcome(
                true,
                Some("bm9kaW1z"),
                Some("image/webp"),
                None,
                None,
                Some(2_097_152.0),
                None,
                None,
                None,
            ))
        }),
        "ok-zero-dims" => Box::new(move |_: &ShrinkRequest<'_>| {
            Ok(outcome(
                true,
                Some("emVybw=="),
                Some("image/gif"),
                Some(0.0),
                Some(0.0),
                Some(0.0),
                Some(0.0),
                Some(0.0),
                None,
            ))
        }),
        "ok-edge" => Box::new(move |_: &ShrinkRequest<'_>| {
            Ok(outcome(
                true,
                Some("ZWRnZQ=="),
                Some("image/png"),
                Some(1568.0),
                Some(1568.0),
                Some(3_145_728.0),
                Some(4000.0),
                Some(1568.0),
                None,
            ))
        }),
        "fail" => Box::new(move |_: &ShrinkRequest<'_>| {
            Ok(outcome(
                false,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some("decoder unavailable"),
            ))
        }),
        "throw" => Box::new(move |_: &ShrinkRequest<'_>| Err("nativeImage crashed".to_owned())),
        other => panic!("未知的 shrinkImage 桩：{other}"),
    };
    Some(stub)
}

fn coverage_stub(name: &str) -> Box<dyn meow_tool_read::ReadCoverage> {
    match name {
        "always-true" => Box::new(|_: &str| true),
        "always-false" => Box::new(|_: &str| false),
        "only-a" => Box::new(|target: &str| target == "a.txt"),
        // Promise reject → Node 的 `.catch(() => false)`
        "throw" => Box::new(|_: &str| false),
        other => panic!("未知的 readCoverage 桩：{other}"),
    }
}

// ---------------------------------------------------------------------------
// 用例执行
// ---------------------------------------------------------------------------
fn temp_root(index: usize) -> PathBuf {
    let dir = std::env::temp_dir()
        .join(format!("meow-tool-read-rs-{}", std::process::id()))
        .join(format!("case-{index}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn apply_mutation(root: &Path, step: &Value) {
    let path = entry_target(root, step["path"].as_str().expect("step.path"));
    let text = step.get("text").and_then(Value::as_str).unwrap_or("");
    match step["mode"].as_str().expect("step.mode") {
        "append" => {
            use std::io::Write as _;
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(text.as_bytes()).unwrap();
        }
        "rewrite-same-size" => std::fs::write(&path, text).unwrap(),
        "replace-atomic" => {
            let temp = path.with_extension("tmp-atomic");
            std::fs::write(&temp, text).unwrap();
            std::fs::rename(&temp, &path).unwrap();
        }
        "recreate" => {
            let _ = std::fs::remove_file(&path);
            std::fs::write(&path, text).unwrap();
        }
        "delete" => {
            let _ = std::fs::remove_file(&path);
        }
        "touch" => {
            // mtime 拨到 2 秒后：只动时间戳、不动内容与大小
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            let future = std::time::SystemTime::now() + std::time::Duration::from_secs(2);
            file.set_modified(future).unwrap();
        }
        other => panic!("未知的 mutation：{other}"),
    }
}

fn run_read_state(case: &Value, root: &Path) -> Vec<Value> {
    let mut state = ReadState::new();
    let mut results = Vec::new();
    for step in case["steps"].as_array().expect("steps") {
        let file = entry_target(root, step["path"].as_str().expect("step.path"));
        match step["op"].as_str().expect("step.op") {
            "recordRead" => {
                state.record_read(&file);
                results.push(Value::String("ok".to_owned()));
            }
            "recordWrite" => {
                state.record_write(&file);
                results.push(Value::String("ok".to_owned()));
            }
            "forget" => {
                state.forget(&file);
                results.push(Value::String("ok".to_owned()));
            }
            "changedSinceRead" => results.push(Value::Bool(state.changed_since_read(&file))),
            "captureVersion" => {
                let version = state.capture_version(&file);
                let normalized = if version == "absent" {
                    "absent".to_owned()
                } else if version.split(':').count() == 3 {
                    "present".to_owned()
                } else {
                    version
                };
                results.push(Value::String(normalized));
            }
            "mutate" => {
                apply_mutation(root, step);
                results.push(Value::String("ok".to_owned()));
            }
            other => panic!("未知的 read-state 步骤：{other}"),
        }
    }
    results
}

/// `canonicalize` 在 Windows 上带 `\\?\` 前缀；工具回显的路径没有。
fn strip_verbatim(text: &str) -> String {
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    text.strip_prefix(r"\\?\").unwrap_or(text).to_owned()
}

fn roots_of(root: &Path) -> Vec<(String, &'static str)> {
    let lexical = root.to_string_lossy().into_owned();
    let real = std::fs::canonicalize(root)
        .map(|path| strip_verbatim(&path.to_string_lossy()))
        .unwrap_or_else(|_| lexical.clone());
    // 越界用例会回显父目录的绝对路径：父目录也归一化，否则 PID 一变就红
    let base = root
        .parent()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let base_real = (!base.is_empty())
        .then(|| std::fs::canonicalize(&base).ok())
        .flatten()
        .map(|path| strip_verbatim(&path.to_string_lossy()))
        .unwrap_or_else(|| base.clone());
    vec![
        (lexical, "<WS>"),
        (real, "<WS>"),
        (base, "<BASE>"),
        (base_real, "<BASE>"),
    ]
}

fn build_options<'a>(
    case: &Value,
    extra_roots: &'a [String],
    shrink: Option<&'a dyn meow_tool_read::ShrinkImage>,
    coverage: Option<&'a dyn meow_tool_read::ReadCoverage>,
) -> ToolRunOptions<'a> {
    let options = &case["options"];
    ToolRunOptions {
        allow_outside_workspace: options
            .get("allowOutsideWorkspace")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        extra_read_roots: extra_roots,
        vision: options
            .get("vision")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        pdf_documents: options
            .get("pdfDocuments")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        shrink_image: shrink,
        read_coverage: coverage,
        pdf: None,
    }
}

#[test]
fn read_tools_match_node() {
    let raw = std::fs::read_to_string(Path::new(FIXTURES).join("expected.json"))
        .expect("fixtures/tool-read/expected.json 缺失：先跑 record");
    let fixture: Value = serde_json::from_str(&raw).expect("expected.json 必须能解析");

    let ripgrep = fixture["meta"]["ripgrepPath"]
        .as_str()
        .expect("meta.ripgrepPath");
    // 两边必须是同一个 rg 二进制；录像里记的是录制机的绝对路径，换机器要按仓库布局找回
    unsafe {
        std::env::set_var("MEOWCODE_RIPGREP_PATH", resolve_ripgrep(ripgrep));
    }
    // rg 的并行遍历让「多文件命中」的顺序不稳定；录制与比对都在同一份 `--sort=path`
    // 配置下跑（两边环境一致，移植代码本身不传这个参数）。
    let ripgrep_config =
        std::env::temp_dir().join(format!("meow-tool-read-rs-rg-{}.conf", std::process::id()));
    std::fs::write(
        &ripgrep_config,
        "--sort=path
",
    )
    .unwrap();
    unsafe {
        std::env::set_var("RIPGREP_CONFIG_PATH", &ripgrep_config);
    }

    let workspaces = fixture["meta"]["workspaces"]
        .as_object()
        .expect("workspaces");
    let cases = fixture["cases"].as_array().expect("cases");
    assert!(cases.len() >= 200, "矩阵至少 200 条，实际 {}", cases.len());

    let mut failures: Vec<String> = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        let id = case["id"].as_str().unwrap_or("<no id>");
        let workspace_name = case["workspace"].as_str().expect("workspace");
        let root = temp_root(index);
        build_workspace(&workspaces[workspace_name], &root);
        let roots = roots_of(&root);

        let outcome = match case["op"].as_str().expect("op") {
            "tool" => {
                let extra_roots: Vec<String> = case["options"]["extraReadRoots"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(|value| {
                                if Path::new(value).is_absolute() {
                                    value.to_owned()
                                } else {
                                    root.join(value).to_string_lossy().into_owned()
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let shrink = case["options"]["shrinkImage"]
                    .as_str()
                    .and_then(shrink_stub);
                let coverage = case["options"]["readCoverage"].as_str().map(coverage_stub);
                let options =
                    build_options(case, &extra_roots, shrink.as_deref(), coverage.as_deref());
                let mut state = ReadState::new();
                let result = execute_tool(
                    case["tool"].as_str().expect("tool"),
                    &case["input"],
                    &root,
                    &options,
                    &mut state,
                );
                let tree = walk(&root);
                let actual =
                    normalize_artifacts(&normalize_roots(&result.to_json_string(), &roots));
                let expected = case["resultText"].as_str().expect("resultText");
                if actual != expected {
                    failures.push(format!(
                        "{id}\n  expected: {}\n  actual:   {}",
                        truncate(expected),
                        truncate(&actual)
                    ));
                }
                let expected_entries: Vec<String> = case["tree"]["entries"]
                    .as_array()
                    .expect("tree.entries")
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
                let actual_entries: Vec<String> = tree
                    .entries
                    .iter()
                    .map(|value| normalize_roots(value, &roots))
                    .collect();
                if actual_entries != expected_entries {
                    failures.push(format!(
                        "{id} 文件树不一致\n  expected: {:?}\n  actual:   {:?}",
                        truncate_list(&expected_entries),
                        truncate_list(&actual_entries)
                    ));
                }
                let expected_artifacts = case["tree"]["artifacts"].as_array().expect("artifacts");
                if expected_artifacts.len() != tree.artifacts.len() {
                    failures.push(format!(
                        "{id} 落盘产物数量不一致：expected {} actual {}",
                        expected_artifacts.len(),
                        tree.artifacts.len()
                    ));
                } else {
                    for (expected, actual) in expected_artifacts.iter().zip(&tree.artifacts) {
                        let expected_tool = expected["tool"].as_str().unwrap_or_default();
                        if expected_tool != actual.tool
                            || expected["size"].as_u64() != Some(actual.size)
                            || expected["sha256"].as_str() != Some(actual.sha256.as_str())
                        {
                            failures.push(format!(
                                "{id} 落盘产物不一致：expected {expected} actual tool={} size={} sha256={}",
                                actual.tool, actual.size, actual.sha256
                            ));
                        }
                        if let Some(content) = expected.get("content").and_then(Value::as_str) {
                            let actual_content = actual
                                .content
                                .as_deref()
                                .map(|value| normalize_artifacts(&normalize_roots(value, &roots)))
                                .unwrap_or_default();
                            if normalize_artifacts(&normalize_roots(content, &roots))
                                != actual_content
                            {
                                failures.push(format!("{id} 落盘产物内容不一致"));
                            }
                        }
                    }
                }
                Ok::<(), ()>(())
            }
            "searchGlob" => {
                let args = &case["args"];
                let extra: Vec<String> = args["extraRoots"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(|value| root.join(value).to_string_lossy().into_owned())
                            .collect()
                    })
                    .unwrap_or_default();
                let result = search_glob(
                    &root,
                    args["target"].as_str().expect("target"),
                    args["pattern"].as_str().expect("pattern"),
                    args.get("maxResults"),
                    args.get("allowOutsideWorkspace")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    &extra,
                );
                compare_search(id, case, result, &roots, &mut failures);
                Ok(())
            }
            "searchGrep" => {
                let args = &case["args"];
                let extra: Vec<String> = args["extraRoots"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(|value| root.join(value).to_string_lossy().into_owned())
                            .collect()
                    })
                    .unwrap_or_default();
                let options_value = args.get("options");
                let options = GrepOptions {
                    fixed: options_value.and_then(|value| value.get("fixed")),
                    case_sensitive: options_value.and_then(|value| value.get("caseSensitive")),
                    context_lines: options_value.and_then(|value| value.get("contextLines")),
                    max_results: options_value.and_then(|value| value.get("maxResults")),
                };
                let result = search_grep(
                    &root,
                    args["target"].as_str().expect("target"),
                    args["pattern"].as_str().expect("pattern"),
                    &options,
                    args.get("allowOutsideWorkspace")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    &extra,
                );
                compare_search(id, case, result, &roots, &mut failures);
                Ok(())
            }
            "readState" => {
                let actual = run_read_state(case, &root);
                let expected = case["results"].as_array().expect("results");
                if &actual != expected {
                    failures.push(format!(
                        "{id} read-state 不一致\n  expected: {expected:?}\n  actual:   {actual:?}"
                    ));
                }
                Ok(())
            }
            other => panic!("未知的 op：{other}"),
        };
        outcome.unwrap();

        let _ = std::fs::remove_dir_all(&root);
    }

    let base = std::env::temp_dir().join(format!("meow-tool-read-rs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_file(&ripgrep_config);

    assert!(
        failures.is_empty(),
        "{} / {} 条用例与 Node 不一致：\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}

fn compare_search(
    id: &str,
    case: &Value,
    result: Result<ToolResult, String>,
    roots: &[(String, &str)],
    failures: &mut Vec<String>,
) {
    let expected = case["resultText"].as_str().expect("resultText");
    let actual = match result {
        Ok(result) => normalize_artifacts(&normalize_roots(&result.to_json_string(), roots)),
        Err(message) => normalize_roots(&format!("THREW: {message}"), roots),
    };
    if actual != expected {
        failures.push(format!(
            "{id}\n  expected: {}\n  actual:   {}",
            truncate(expected),
            truncate(&actual)
        ));
    }
}

fn truncate(text: &str) -> String {
    if text.len() <= 1200 {
        return text.to_owned();
    }
    let mut end = 1200;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…（共 {} 字节）", &text[..end], text.len())
}

fn truncate_list(items: &[String]) -> Vec<String> {
    items.iter().take(12).cloned().collect()
}

#[test]
fn sha256_matches_the_published_test_vectors() {
    assert_eq!(
        sha256_hex(b""),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}
