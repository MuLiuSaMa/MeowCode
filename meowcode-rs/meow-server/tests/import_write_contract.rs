//! 导入**写**路由的契约测试：`POST /import/apply-one` 与 `POST /import/apply` 的响应、
//! **请求之后的文件树**与**跨进程失效钩子帧**必须与 Node 录制的逐字段相等。
//!
//! - 用例表：`meowcode-rs/fixtures/import-write/cases.json`；
//! - 二进制 fixture（SQLite / zstd）：`meowcode-rs/fixtures/import-write/bin/`，两边物化同一份字节；
//! - 录制：`node scripts/rust-import-write-contract.mjs record` 写到 `fixtures/import-write/node/`。
//!
//! 与 `tests/import_contract.rs`（只读的两条）分工：那一份的响应体就是全部契约，这一份还要比
//! **文件树**——记忆文件复制 + `MEMORY.md` 追加、技能目录复制（`node_modules` / `.git` 过滤）
//! + manual 标记、`mcp.json` 的键序、会话 `.jsonl` 与 `index.json`，全都只体现在树上。
//!
//! # 时序差异（照实钉住，不发明协议）
//!
//! Node 侧 `await reloadAfterMcpChange()` / `invalidateInstructions()` 是同步等完才回响应；
//! Rust 只能 fire-and-forget（写完盘 → 发帧 → 回响应）。所以这里断言的是**发了哪些帧、按什么
//! 顺序**，不去断言 Node 侧的完成时机。
//!
//! 路由由这里自己装（`lib.rs::build` 的 `.route(...)` 由主会话统一加）。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use axum::routing::post;
use http_body_util::BodyExt;
use meow_server::{AppInner, AppState, hooks, routes, routes_import_write};
use serde::Deserialize;
use serde_json::{Map, Value};
use tower::ServiceExt;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/import-write");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaseTable {
    token: String,
    root_placeholder: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    name: String,
    method: String,
    path: String,
    /// 字符串按原样发（`null` / `[]` 这类非对象 body），对象才做占位符替换后序列化。
    #[serde(default)]
    body: Option<Value>,
    /// 相对路径 → 文本或 `{ file }`（指向 `bin/`）。用 `Map` 是为了保住物化顺序。
    #[serde(default)]
    tree: Map<String, Value>,
    /// 这一条用例应当发出的失效钩子帧的 `kind`（顺序即发出顺序）。
    #[serde(default)]
    expect_hooks: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Recording {
    status: u16,
    content_type: Option<String>,
    cache_control: Option<String>,
    body: Value,
    tree: BTreeMap<String, String>,
}

fn fixtures_dir() -> PathBuf {
    Path::new(FIXTURES).to_path_buf()
}

fn load_table() -> CaseTable {
    let text = std::fs::read_to_string(fixtures_dir().join("cases.json")).expect(
        "meowcode-rs/fixtures/import-write/cases.json is missing: run `node scripts/rust-import-write-contract.mjs write`",
    );
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn load_recording(name: &str) -> Recording {
    let path = fixtures_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-import-write-contract.mjs record`",
            path.display()
        )
    });
    let mut recording: Recording = serde_json::from_str(&text).expect("recording must parse");
    // 录制值取决于录制机的临时目录长度，与 Rust 侧同一口径换成占位符
    for content in recording.tree.values_mut() {
        *content = replace_number_field(content, "size", "<size>");
    }
    adapt_missing_source_cwd(&mut recording);
    recording
}

/// zcode fixture 里写死的来源 cwd 是录制机上的真实目录（`D:\NexBox`）。别的机器上它不存在，
/// 实现按产品语义回落到当前工作区；录制的期望树也要按同一分支改写，否则这条用例只在
/// 有该目录的机器上成立。回落形态与其它用例的录制一致（`_<root>-workspace.jsonl`）。
const ZCODE_SOURCE_CWD: &str = r"D:\NexBox";

fn adapt_missing_source_cwd(recording: &mut Recording) {
    // 本地没有「D:\NexBox 不存在」的机器：留一个开关手动走该分支验证改写（CI 不设）。
    let forced = std::env::var_os("MEOW_IMPORT_WRITE_FORCE_MISSING_SOURCE_CWD").is_some();
    if !forced && std::path::Path::new(ZCODE_SOURCE_CWD).exists() {
        return;
    }
    let from_segment = format!("_{}.jsonl", sanitize_cwd(ZCODE_SOURCE_CWD));
    let to_segment = "_<root>-workspace.jsonl";
    for content in recording.tree.values_mut() {
        *content = content
            .replace(r"D:\\NexBox", r"<root>\\workspace")
            .replace(ZCODE_SOURCE_CWD, r"<root>\workspace")
            .replace(&from_segment, to_segment);
    }
    let tree = std::mem::take(&mut recording.tree);
    recording.tree = tree
        .into_iter()
        .map(|(key, content)| (key.replace(&from_segment, to_segment), content))
        .collect();
}

/// 用例专属的临时根目录。
///
/// 长度必须和 Node 录制端的 `mkdtemp(os.tmpdir()/meow-import-write-)` 完全一样（固定 6 位
/// 后缀）：会话头里的 `cwd` 是根目录的绝对路径，它的长度会落到 `index.json` 的 `size` 上，
/// 根目录名字长短不一就没法逐字节比。
fn temp_root(name: &str) -> PathBuf {
    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.bytes().chain(std::process::id().to_string().bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let suffix: String = (0..6)
        .map(|index| ALPHABET[((hash >> (index * 8)) as usize) % ALPHABET.len()] as char)
        .collect();
    let root = std::env::temp_dir().join(format!("meow-import-write-{suffix}"));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sessions")).unwrap();
    root
}

fn materialize(root: &Path, tree: &Map<String, Value>) {
    for (relative, content) in tree {
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        match content {
            Value::String(text) => std::fs::write(&file, text).unwrap(),
            Value::Object(map) => {
                let name = map
                    .get("file")
                    .and_then(Value::as_str)
                    .expect("binary fixture must be { file }");
                let bytes = std::fs::read(fixtures_dir().join("bin").join(name))
                    .unwrap_or_else(|error| panic!("bin/{name} is missing: {error}"));
                std::fs::write(&file, bytes).unwrap();
            }
            other => panic!("unsupported tree value: {other}"),
        }
    }
}

fn router(state: AppState) -> Router {
    Router::new()
        .route(
            "/import/apply-one",
            post(routes_import_write::import_apply_one),
        )
        .route("/import/apply", post(routes_import_write::import_apply))
        .fallback(routes::not_found)
        .method_not_allowed_fallback(routes::not_found)
        .layer(axum::extract::DefaultBodyLimit::max(10 * 1024 * 1024))
        .with_state(state)
}

fn substitute(value: &mut Value, placeholder: &str, root: &str) {
    match value {
        Value::String(text) => {
            if text.contains(placeholder) {
                *text = text.replace(placeholder, root);
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| substitute(item, placeholder, root)),
        Value::Object(map) => map
            .iter_mut()
            .for_each(|(_, item)| substitute(item, placeholder, root)),
        _ => {}
    }
}

fn normalize_body(value: &mut Value, root: &str, placeholder: &str) {
    match value {
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| normalize_body(item, root, placeholder)),
        Value::Object(map) => map
            .iter_mut()
            .for_each(|(_, item)| normalize_body(item, root, placeholder)),
        Value::String(text) => {
            if let Some(rest) = text.strip_prefix(root) {
                *text = format!("{placeholder}{rest}");
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// 文件树读取与归一化（与 `scripts/rust-import-write-contract.mjs` 同一份规格）
// ---------------------------------------------------------------------------

/// 只看 `<home>/.meowcode/**` 与会话目录里的 `*.jsonl` / `index.json`。
fn read_tree(root: &Path) -> BTreeMap<String, String> {
    let mut out: BTreeMap<String, String> = BTreeMap::new();
    walk(&root.join(".meowcode"), ".meowcode", &mut out);
    let sessions_dir = root.join("sessions");
    if let Ok(entries) = std::fs::read_dir(&sessions_dir) {
        for entry in entries.filter_map(Result::ok) {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.ends_with(".jsonl") && name != "index.json" {
                continue;
            }
            let text = read_text(&entry.path());
            let text = if name == "index.json" {
                sort_index_files(&text)
            } else {
                text
            };
            out.insert(format!("sessions/{name}"), text);
        }
    }

    let root_text = root.to_string_lossy().into_owned();
    let sanitized = sanitize_cwd(&root_text);
    let mut id_map: Vec<String> = Vec::new();
    let mut normalized = BTreeMap::new();
    for (relative, text) in out {
        let key = relative.replace(&sanitized, "<root>");
        let is_session_file = relative.starts_with("sessions/");
        normalized.insert(
            key,
            normalize_tree_text(&text, &root_text, &sanitized, &mut id_map, is_session_file),
        );
    }
    normalized
}

fn read_text(path: &Path) -> String {
    std::fs::read(path)
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

/// `index.json` 里每个条目的 `size` 必须等于它索引的会话文件字节数。
/// 录制值取决于录制机的临时目录长度，所以这里对盘上文件自洽，而不是比录制数值。
fn index_size_mismatches(root: &Path) -> Vec<String> {
    let sessions = root.join("sessions");
    let Ok(text) = std::fs::read_to_string(sessions.join("index.json")) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let Some(files) = value.get("files").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (name, entry) in files {
        let Some(size) = entry.get("size").and_then(Value::as_u64) else {
            continue;
        };
        match std::fs::metadata(sessions.join(name)) {
            Ok(meta) if meta.len() == size => {}
            Ok(meta) => out.push(format!(
                "index.json 的 {name}：size={size}，盘上 {} 字节",
                meta.len()
            )),
            Err(error) => out.push(format!("index.json 的 {name} 读不到：{error}")),
        }
    }
    out
}

fn walk(dir: &Path, prefix: &str, out: &mut BTreeMap<String, String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let relative = format!("{prefix}/{}", entry.file_name().to_string_lossy());
        let path = entry.path();
        if path.is_dir() {
            walk(&path, &relative, out);
        } else {
            out.insert(relative, read_text(&path));
        }
    }
}

/// `index.json` 的 `files` 键序取决于 Node 里 `Promise.all` 的完成顺序：按文件名重排后再比。
fn sort_index_files(text: &str) -> String {
    let Ok(mut value) = serde_json::from_str::<Value>(text) else {
        return text.to_owned();
    };
    let Some(map) = value.as_object_mut() else {
        return text.to_owned();
    };
    let Some(Value::Object(files)) = map.get("files").cloned() else {
        return text.to_owned();
    };
    let mut keys: Vec<String> = files.keys().cloned().collect();
    keys.sort();
    let mut sorted = Map::new();
    for key in keys {
        if let Some(item) = files.get(&key) {
            sorted.insert(key, item.clone());
        }
    }
    map.insert("files".to_owned(), Value::Object(sorted));
    meow_store::harness_document::node_json(&value, None)
}

/// `sessionFileName` 里 cwd 的净化规则：会话文件名带着临时目录名，两次运行必然不同。
fn sanitize_cwd(cwd: &str) -> String {
    let bytes = cwd.as_bytes();
    let stripped = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let rest = if bytes.len() >= 3 && bytes[2] == b'\\' {
            &cwd[3..]
        } else {
            &cwd[2..]
        };
        format!("{}-{}", &cwd[..1], rest)
    } else {
        cwd.to_owned()
    };
    let mut collapsed = String::with_capacity(stripped.len());
    let mut in_run = false;
    for c in stripped.chars() {
        let unsafe_char = matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            || meow_store::js::is_js_space(c);
        if unsafe_char {
            if !in_run {
                collapsed.push('-');
                in_run = true;
            }
        } else {
            collapsed.push(c);
            in_run = false;
        }
    }
    collapsed
        .trim_start_matches('-')
        .trim_end_matches('-')
        .to_owned()
}

fn normalize_tree_text(
    text: &str,
    root: &str,
    sanitized_root: &str,
    id_map: &mut Vec<String>,
    is_session_file: bool,
) -> String {
    let mut out = text.replace(sanitized_root, "<root>");
    out = out.replace(&root.replace('\\', "\\\\"), "<root>");
    out = out.replace(root, "<root>");
    if is_session_file {
        out = normalize_id_fields(&out, id_map);
    }
    out = replace_quoted_value(&out, "timestamp", "<timestamp>");
    out = replace_quoted_value(&out, "addedAt", "<addedAt>");
    out = replace_quoted_value(&out, "updatedAt", "<updatedAt>");
    out = replace_number_field(&out, "mtimeMs", "<mtimeMs>");
    // 会话头里的 `cwd` 是绝对路径，根目录长短会落到 `size` 上：录制值只对录制机成立，
    // 逐字节比会随临时目录长度漂移。数值本身改由 `index_size_mismatches` 对盘上文件自洽。
    replace_number_field(&out, "size", "<size>")
}

/// `"id"` / `"parentId"` 的值按首次出现顺序编号（跨文件共用一张表）。
fn normalize_id_fields(text: &str, id_map: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let mut hit: Option<(usize, &str)> = None;
        for key in ["\"id\":\"", "\"parentId\":\""] {
            if let Some(at) = rest.find(key)
                && hit.is_none_or(|(best, _)| at < best)
            {
                hit = Some((at, key));
            }
        }
        let Some((at, key)) = hit else {
            out.push_str(rest);
            return out;
        };
        let value_start = at + key.len();
        let Some(end) = find_string_end(rest, value_start) else {
            out.push_str(rest);
            return out;
        };
        let value = &rest[value_start..end];
        let slot = match id_map.iter().position(|known| known == value) {
            Some(index) => index,
            None => {
                id_map.push(value.to_owned());
                id_map.len() - 1
            }
        };
        out.push_str(&rest[..value_start]);
        out.push_str(&format!("<id-{slot}>"));
        rest = &rest[end..];
    }
}

/// 把 `"<key>":"<任意>"` 的值换成占位符。
fn replace_quoted_value(text: &str, key: &str, placeholder: &str) -> String {
    let needle = format!("\"{key}\":\"");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(at) = rest.find(&needle) else {
            out.push_str(rest);
            return out;
        };
        let value_start = at + needle.len();
        let Some(end) = find_string_end(rest, value_start) else {
            out.push_str(rest);
            return out;
        };
        out.push_str(&rest[..value_start]);
        out.push_str(placeholder);
        rest = &rest[end..];
    }
}

/// 把 `"<key>":<数字>` 的值换成占位符。
fn replace_number_field(text: &str, key: &str, placeholder: &str) -> String {
    let needle = format!("\"{key}\":");
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let Some(at) = rest.find(&needle) else {
            out.push_str(rest);
            return out;
        };
        let value_start = at + needle.len();
        let tail = &rest[value_start..];
        let end = tail
            .find(|c: char| !(c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | 'e' | 'E')))
            .unwrap_or(tail.len());
        out.push_str(&rest[..value_start]);
        out.push_str(placeholder);
        rest = &rest[value_start + end..];
    }
}

/// 从 `start`（值的第一个字符）找到收尾的未转义引号，返回它的下标。
fn find_string_end(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return Some(index),
            _ => index += 1,
        }
    }
    None
}

fn first_difference(expected: &str, actual: &str) -> String {
    let offset = expected
        .char_indices()
        .zip(actual.char_indices())
        .find(|((_, left), (_, right))| left != right)
        .map(|((index, _), _)| index)
        .unwrap_or_else(|| expected.len().min(actual.len()));
    let window = |text: &str| {
        let start = text[..offset]
            .char_indices()
            .rev()
            .nth(40)
            .map_or(0, |(index, _)| index);
        let end = text[offset..]
            .char_indices()
            .nth(40)
            .map_or(text.len(), |(index, _)| offset + index);
        text[start..end].to_owned()
    };
    format!(
        "first difference at byte {offset}\n    Node: …{}…\n    Rust: …{}…",
        window(expected),
        window(actual)
    )
}

async fn run_case(
    table: &CaseTable,
    case: &Case,
    frames: &Arc<Mutex<Vec<String>>>,
) -> Result<(), String> {
    let root = temp_root(&case.name);
    materialize(&root, &case.tree);
    let root_text = root.to_string_lossy().into_owned();

    let state = AppState {
        inner: Arc::new(AppInner {
            token: table.token.clone(),
            version: meow_protocol::APP_VERSION.to_owned(),
            catalog: Arc::new(meow_store::SessionCatalog::new(root.join("sessions"))),
            events: Arc::new(meow_server::events::EventHub::new()),
            workspace: root.join("workspace"),
            home_dir: root.clone(),
            diagnostics: std::sync::Arc::new(meow_core::diagnostics::TraceRing::new()),
        }),
    };

    let mut request = Request::builder()
        .method(case.method.as_str())
        .uri(&case.path)
        .header(header::AUTHORIZATION, format!("Bearer {}", table.token));
    let body = match &case.body {
        Some(value) => {
            let mut value = value.clone();
            substitute(&mut value, &table.root_placeholder, &root_text);
            request = request.header(header::CONTENT_TYPE, "application/json");
            let bytes = match value {
                Value::String(text) => text.into_bytes(),
                other => serde_json::to_vec(&other).unwrap(),
            };
            Body::from(bytes)
        }
        None => Body::empty(),
    };

    // 这一条用例之前攒下的帧（别的用例的）不算数
    frames.lock().unwrap().clear();
    let response = router(state)
        .oneshot(request.body(body).unwrap())
        .await
        .unwrap();
    let recording = load_recording(&case.name);

    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let cache_control = response
        .headers()
        .get(header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let mut body: Value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    normalize_body(&mut body, &root_text, &table.root_placeholder);
    let tree = read_tree(&root);
    let size_mismatches = index_size_mismatches(&root);
    let emitted = frames.lock().unwrap().clone();
    let _ = std::fs::remove_dir_all(&root);

    let mut mismatches = Vec::new();
    mismatches.extend(size_mismatches);
    if status != recording.status {
        mismatches.push(format!(
            "status: Node {}, Rust {status}\n  body: {body}",
            recording.status
        ));
    }
    if let Some(expected) = &recording.content_type
        && content_type != *expected
    {
        mismatches.push(format!(
            "content-type: Node {expected:?}, Rust {content_type:?}"
        ));
    }
    if let Some(expected) = &recording.cache_control
        && cache_control != *expected
    {
        mismatches.push(format!(
            "cache-control: Node {expected:?}, Rust {cache_control:?}"
        ));
    }
    // 键序是契约：两边都重新序列化成字符串再比
    let expected_text = serde_json::to_string(&recording.body).unwrap_or_default();
    let actual_text = serde_json::to_string(&body).unwrap_or_default();
    if expected_text != actual_text {
        mismatches.push(format!(
            "body (serialized):\n    Node: {expected_text}\n    Rust: {actual_text}\n  {}",
            first_difference(&expected_text, &actual_text)
        ));
    }
    if recording.tree != tree {
        let differing = recording
            .tree
            .iter()
            .find(|(path, content)| tree.get(*path) != Some(*content))
            .map(|(path, content)| (path.clone(), Some(content.clone()), tree.get(path).cloned()))
            .or_else(|| {
                tree.iter()
                    .find(|(path, _)| !recording.tree.contains_key(*path))
                    .map(|(path, content)| (path.clone(), None, Some(content.clone())))
            });
        match differing {
            Some((path, expected, actual)) => {
                let expected_text = expected.clone().unwrap_or_default();
                let actual_text = actual.clone().unwrap_or_default();
                mismatches.push(format!(
                    "tree at `{path}`:\n    Node: {expected:?}\n    Rust: {actual:?}\n  {}",
                    first_difference(&expected_text, &actual_text)
                ));
            }
            None => mismatches.push("tree differs".to_owned()),
        }
    }

    // 钩子帧按整行文本比：键序（type 在前）也是协议的一部分
    let expected_frames: Vec<String> = case
        .expect_hooks
        .iter()
        .map(|kind| format!(r#"{{"type":"hook","kind":"{kind}"}}"#))
        .collect();
    if emitted != expected_frames {
        mismatches.push(format!(
            "hook frames:\n    expected: {expected_frames:?}\n    emitted:  {emitted:?}"
        ));
    }

    if mismatches.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} differs from the Node recording:\n  {}",
            case.name,
            mismatches.join("\n  ")
        ))
    }
}

/// 单个用例函数串行跑：钩子出口是进程级的，并行会互相读到对方的帧。
#[tokio::test]
async fn import_write_routes_match_the_node_server_field_by_field() {
    let table = load_table();
    assert!(
        table.cases.len() >= 40,
        "the case table looks truncated: {}",
        table.cases.len()
    );

    let frames = Arc::new(Mutex::new(Vec::<String>::new()));
    let collector = Arc::clone(&frames);
    hooks::set_sink(move |line| collector.lock().unwrap().push(line.to_owned()));

    let mut failures = Vec::new();
    for case in &table.cases {
        if let Err(failure) = run_case(&table, case, &frames).await {
            failures.push(failure);
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases differ:\n{}",
        failures.len(),
        table.cases.len(),
        failures.join("\n\n")
    );
}

/// 写路由的处理器是 `State<AppState>` 形态的 `pub async fn`：主会话往 `lib.rs::build` 里
/// 加一行 `.route(...)` 就能挂上，不需要再包一层。
#[test]
fn the_handlers_are_plain_state_handlers() {
    let _ = routes_import_write::import_apply_one;
    let _ = routes_import_write::import_apply;
}

/// 四条 400 的文案必须逐字一致。
#[test]
fn the_four_hundred_messages_are_verbatim() {
    assert_eq!(
        routes_import_write::GROUP_MESSAGE,
        "group must be mcp / memory / skills / tasks"
    );
    assert_eq!(routes_import_write::NAME_MESSAGE, "name is required");
    assert_eq!(
        routes_import_write::APPLY_MESSAGE,
        "invalid appId or groups"
    );
    assert_eq!(
        meow_server::routes_import::APP_ID_MESSAGE,
        "appId must be qoder / qoderintl / workbuddy / workbuddyai / zcode / opencode / dsh / codex"
    );
}

/// 文件树归一化本身的口径：会话文件名里的临时目录名、随机 id、时间戳都要被抹平。
#[test]
fn tree_normalization_masks_every_volatile_value() {
    let root = r"C:\Users\dev\AppData\Local\Temp\meow-import-write-XYZ";
    let sanitized = sanitize_cwd(root);
    assert_eq!(
        sanitized,
        "C-Users-dev-AppData-Local-Temp-meow-import-write-XYZ"
    );
    let mut id_map = Vec::new();
    let line = format!(
        r#"{{"type":"session","id":"aaa","cwd":"{root}\\workspace","createdAt":"2026-01-01T00:00:00.000Z"}}"#
    );
    let normalized = normalize_tree_text(&line, root, &sanitized, &mut id_map, true);
    assert_eq!(
        normalized,
        r#"{"type":"session","id":"<id-0>","cwd":"<root>\\workspace","createdAt":"2026-01-01T00:00:00.000Z"}"#
    );

    let entry = r#"{"type":"message","id":"bbb","parentId":"aaa","timestamp":"2026-01-01T00:00:01.000Z","message":{"role":"user","content":"x"}}"#;
    let normalized = normalize_tree_text(entry, root, &sanitized, &mut id_map, true);
    assert_eq!(
        normalized,
        r#"{"type":"message","id":"<id-1>","parentId":"<id-0>","timestamp":"<timestamp>","message":{"role":"user","content":"x"}}"#
    );

    let index = r#"{"version":1,"files":{"a.jsonl":{"id":"aaa","updatedAt":"2026-01-01T00:00:01.000Z","size":12,"mtimeMs":1792245106521.234}}}"#;
    let normalized = normalize_tree_text(index, root, &sanitized, &mut id_map, true);
    assert_eq!(
        normalized,
        r#"{"version":1,"files":{"a.jsonl":{"id":"<id-0>","updatedAt":"<updatedAt>","size":<size>,"mtimeMs":<mtimeMs>}}}"#
    );
}
