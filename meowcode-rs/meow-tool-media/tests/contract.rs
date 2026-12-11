//! 视频 / PDF / 图片附件三条通道的契约测试。
//!
//! fixture 由 `node scripts/rust-tool-media-contract.mjs record` 录制
//! （`meowcode-rs/fixtures/tool-media/expected.json` + `assets/`），这里逐条回放并**逐字节**
//! 比对：返回值比 `JSON.stringify` 的原文（键序与可选字段缺省都是契约），argv 比每一次
//! ffmpeg / ffprobe 调用的参数原文。
//!
//! 路径一律先归一化成 `<WS>` / `<OUT>` / `<TMP>` / `meowcode-video-<uuid>` 再比，
//! 这样测试用自己的临时目录也能对上 Node 录下来的形状。

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Mutex, OnceLock};

use base64::Engine;
use meow_tool_media::image::{ShrinkImage, ShrinkRequest, ShrinkResult};
use meow_tool_media::js::js_number;
use meow_tool_media::nodepath::{self, PathStyle};
use meow_tool_media::pdf::{self, PdfDocumentLike, PdfLoader, ReadPdfOptions, RenderInput};
use meow_tool_media::tool::{self, MediaOutcome, ToolOptions};
use meow_tool_media::video::{self, ProcessRunner, RunResult};
use meow_tool_media::{paths, sha256};
use serde_json::{Map, Value, json};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/tool-media");
const ASSETS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/tool-media/assets");

/// 改写进程环境变量的测试要串行：同一二进制里并发 set_var 会偶发红。
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn expected() -> &'static Value {
    static EXPECTED: OnceLock<Value> = OnceLock::new();
    EXPECTED.get_or_init(|| {
        let text = std::fs::read_to_string(format!("{FIXTURES}/expected.json"))
            .expect("契约 fixture 必须存在：先跑 node scripts/rust-tool-media-contract.mjs record");
        serde_json::from_str(&text).expect("契约 fixture 必须是合法 JSON")
    })
}

// ---------------------------------------------------------------------------
// 归一化
// ---------------------------------------------------------------------------

struct Normalizer {
    roots: Vec<(String, String)>,
}

impl Normalizer {
    fn text(&self, value: &str) -> String {
        let mut out = value.to_owned();
        for (raw, token) in &self.roots {
            if raw.is_empty() {
                continue;
            }
            out = out.replace(raw.as_str(), token.as_str());
            let forward = raw.replace('\\', "/");
            if forward != *raw {
                out = out.replace(forward.as_str(), token.as_str());
            }
        }
        replace_video_tmp(&out)
    }

    fn value(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => Value::String(self.text(text)),
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| self.value(item)).collect())
            }
            Value::Object(map) => {
                let mut out = Map::new();
                for (key, item) in map {
                    out.insert(self.text(key), self.value(item));
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }
}

/// `meowcode-video-<uuid>` → `meowcode-video-<uuid>` 占位符（uuid 每次调用都不同）。
fn replace_video_tmp(text: &str) -> String {
    const MARKER: &str = "meowcode-video-";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find(MARKER) {
        out.push_str(&rest[..index]);
        out.push_str("meowcode-video-<uuid>");
        let tail = &rest[index + MARKER.len()..];
        let end = tail.find(['\\', '/']).unwrap_or(tail.len());
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

// ---------------------------------------------------------------------------
// 临时工作区（与录制器同构：base/ws + base/outside，资产拷进 ws）
// ---------------------------------------------------------------------------

const ASSET_NAMES: [&str; 11] = [
    "clip.mp4",
    "empty.mp4",
    "notvideo.txt",
    "text.pdf",
    "scan.pdf",
    "mixed.pdf",
    "pic.png",
    "pic.jpg",
    "pic.jpeg",
    "pic.webp",
    "pic.gif",
];

struct Workspace {
    base: PathBuf,
    ws: String,
    outside: String,
    normalizer: Normalizer,
}

impl Workspace {
    fn new(tag: &str) -> Self {
        let raw_tmp = std::env::temp_dir().to_string_lossy().into_owned();
        // 去掉尾分隔符：Node 的 os.tmpdir() 不带，Rust 的 env::temp_dir() 原样回环境变量
        let temp_dir = raw_tmp.trim_end_matches(['\\', '/']).to_owned();
        // canonicalize 在 Windows 上回 `\\?\C:\...`，Node 的 realpath 是普通形式
        let canonical_tmp = paths::realpath(&temp_dir).unwrap_or_else(|_| temp_dir.clone());
        let base = PathBuf::from(&canonical_tmp)
            .join(format!("meow-tool-media-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let ws = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        for name in ASSET_NAMES {
            std::fs::copy(format!("{ASSETS}/{name}"), ws.join(name)).unwrap();
        }
        std::fs::copy(format!("{ASSETS}/clip.mp4"), outside.join("outside.mp4")).unwrap();
        std::fs::create_dir_all(ws.join("sub")).unwrap();
        std::fs::copy(
            format!("{ASSETS}/clip.mp4"),
            ws.join("sub").join("nested.mp4"),
        )
        .unwrap();
        std::fs::copy(
            format!("{ASSETS}/pic.png"),
            ws.join("sub").join("nested.png"),
        )
        .unwrap();
        std::fs::copy(
            format!("{ASSETS}/text.pdf"),
            ws.join("sub").join("nested.pdf"),
        )
        .unwrap();
        std::fs::create_dir_all(ws.join("adir")).unwrap();

        let ws_text = ws.to_string_lossy().into_owned();
        let outside_text = outside.to_string_lossy().into_owned();
        let normalizer = Normalizer {
            roots: vec![
                (ws_text.clone(), "<WS>".to_owned()),
                (outside_text.clone(), "<OUT>".to_owned()),
                (temp_dir, "<TMP>".to_owned()),
                (canonical_tmp, "<TMP>".to_owned()),
            ],
        };
        Self {
            base,
            ws: ws_text,
            outside: outside_text,
            normalizer,
        }
    }

    fn path(&self, relative: &str) -> String {
        nodepath::join(PathStyle::native(), &[&self.ws, relative])
    }
}

impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

/// 稀疏文件：只为了让 `stat().size` 越界，不真的写盘。
fn make_sparse(file: &str, size: u64) {
    let handle = std::fs::File::create(file).unwrap();
    handle.set_len(size).unwrap();
}

// ---------------------------------------------------------------------------
// 假 runner / loader / shrink
// ---------------------------------------------------------------------------

fn default_render_bytes() -> Vec<u8> {
    (0..64u32)
        .map(|index| ((index * 11 + 3) % 256) as u8)
        .collect()
}

/// 录制器里 `plan.probe` 缺省时用的 ffprobe 输出。
fn default_ffprobe_json() -> String {
    serde_json::to_string(&json!({
        "streams": [
            {
                "codec_type": "video",
                "codec_name": "h264",
                "width": 1920,
                "height": 1080,
                "avg_frame_rate": "30000/1001",
                "r_frame_rate": "30000/1001"
            },
            { "codec_type": "audio", "codec_name": "aac" }
        ],
        "format": { "duration": "12.500000" }
    }))
    .unwrap()
}

struct RenderSpec {
    status: Option<i32>,
    stderr: String,
    write: bool,
    bytes: Option<String>,
}

struct FakeRunner {
    version: Option<(Option<i32>, String, String)>,
    probe: Option<(Option<i32>, String, String)>,
    renders: Vec<RenderSpec>,
    render_index: RefCell<usize>,
    calls: RefCell<Vec<Value>>,
}

impl FakeRunner {
    fn from_plan(plan: &Value) -> Self {
        let version = plan
            .get("version")
            .filter(|value| !value.is_null())
            .map(|value| {
                (
                    value
                        .get("status")
                        .and_then(Value::as_i64)
                        .map(|status| status as i32),
                    value
                        .get("stdout")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    value
                        .get("stderr")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                )
            });
        let probe = plan
            .get("probe")
            .filter(|value| !value.is_null())
            .map(|value| {
                (
                    value
                        .get("status")
                        .and_then(Value::as_i64)
                        .map(|status| status as i32),
                    value
                        .get("stdout")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    value
                        .get("stderr")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                )
            });
        let renders = plan
            .get("renders")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| RenderSpec {
                        status: item
                            .get("status")
                            .and_then(Value::as_i64)
                            .map(|status| status as i32),
                        stderr: item
                            .get("stderr")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned(),
                        write: item.get("write").and_then(Value::as_bool).unwrap_or(false),
                        bytes: item.get("bytes").and_then(Value::as_str).map(str::to_owned),
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            version,
            probe,
            renders,
            render_index: RefCell::new(0),
            calls: RefCell::new(Vec::new()),
        }
    }

    fn calls(&self, normalizer: &Normalizer) -> Value {
        Value::Array(
            self.calls
                .borrow()
                .iter()
                .map(|call| normalizer.value(call))
                .collect(),
        )
    }
}

impl ProcessRunner for FakeRunner {
    fn run(&self, command: &str, args: &[String]) -> RunResult {
        self.calls.borrow_mut().push(json!({
            "command": command,
            "args": args,
        }));
        if args.len() == 1 && args[0] == "-version" {
            let (status, stdout, stderr) =
                self.version
                    .clone()
                    .unwrap_or((Some(0), String::new(), String::new()));
            return RunResult {
                status,
                stdout,
                stderr,
            };
        }
        if args.iter().any(|arg| arg == "-show_format") {
            let (status, stdout, stderr) =
                self.probe
                    .clone()
                    .unwrap_or((Some(0), default_ffprobe_json(), String::new()));
            return RunResult {
                status,
                stdout,
                stderr,
            };
        }
        let mut index = self.render_index.borrow_mut();
        let spec = self.renders.get(*index);
        *index += 1;
        let (status, stderr, write, bytes) = match spec {
            Some(spec) => (
                spec.status,
                spec.stderr.clone(),
                spec.write,
                spec.bytes.clone(),
            ),
            None => (Some(0), String::new(), true, None),
        };
        if status == Some(0) && write {
            let payload = match bytes {
                Some(text) => base64::engine::general_purpose::STANDARD
                    .decode(text)
                    .unwrap(),
                None => default_render_bytes(),
            };
            let output = args.last().expect("渲染调用一定带输出路径");
            std::fs::write(output, payload).unwrap();
        }
        RunResult {
            status,
            stdout: String::new(),
            stderr,
        }
    }
}

struct Seen {
    loads: usize,
    data_lengths: Vec<usize>,
    page_requests: Vec<usize>,
}

impl Seen {
    fn to_value(&self) -> Value {
        json!({
            "loads": self.loads,
            "dataLengths": self.data_lengths,
            "pageRequests": self.page_requests,
        })
    }
}

struct FakeDocument {
    page_count: usize,
    texts: Map<String, Value>,
    throw_pages: Vec<usize>,
    seen: Rc<RefCell<Seen>>,
}

impl PdfDocumentLike for FakeDocument {
    fn page_count(&self) -> usize {
        self.page_count
    }

    fn page_text(&self, page: usize) -> Result<String, String> {
        self.seen.borrow_mut().page_requests.push(page);
        if self.throw_pages.contains(&page) {
            return Err(format!("page {page} exploded"));
        }
        Ok(self
            .texts
            .get(&page.to_string())
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned())
    }
}

struct FakeLoader {
    spec: Value,
    seen: Rc<RefCell<Seen>>,
}

impl FakeLoader {
    fn new(spec: &Value) -> Self {
        Self {
            spec: spec.clone(),
            seen: Rc::new(RefCell::new(Seen {
                loads: 0,
                data_lengths: Vec::new(),
                page_requests: Vec::new(),
            })),
        }
    }

    fn seen(&self) -> Value {
        self.seen.borrow().to_value()
    }
}

impl PdfLoader for FakeLoader {
    fn load(&self, data: &[u8]) -> Result<Box<dyn PdfDocumentLike>, String> {
        self.seen.borrow_mut().loads += 1;
        self.seen.borrow_mut().data_lengths.push(data.len());
        if let Some(message) = self.spec.get("throwLoad").and_then(Value::as_str) {
            return Err(message.to_owned());
        }
        Ok(Box::new(FakeDocument {
            page_count: self
                .spec
                .get("pageCount")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            texts: self
                .spec
                .get("texts")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            throw_pages: self
                .spec
                .get("throwPages")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_u64)
                        .map(|page| page as usize)
                        .collect()
                })
                .unwrap_or_default(),
            seen: Rc::clone(&self.seen),
        }))
    }
}

/// 契约里记录的「pdfjs 抽出来的页文本」loader：page_text 要把页号记进 seen。
struct FixtureDocument {
    page_count: usize,
    pages: Vec<(usize, String)>,
}

impl PdfDocumentLike for FixtureDocument {
    fn page_count(&self) -> usize {
        self.page_count
    }

    fn page_text(&self, page: usize) -> Result<String, String> {
        Ok(self
            .pages
            .iter()
            .find(|(number, _)| *number == page)
            .map(|(_, text)| text.clone())
            .unwrap_or_default())
    }
}

struct FixtureLoader {
    asset: Value,
    seen: RefCell<Seen>,
}

impl FixtureLoader {
    fn for_file(file: &str) -> Self {
        let name = nodepath::basename(PathStyle::native(), file);
        let asset = expected()["pdf"]["assets"][&name].clone();
        Self {
            asset,
            seen: RefCell::new(Seen {
                loads: 0,
                data_lengths: Vec::new(),
                page_requests: Vec::new(),
            }),
        }
    }
}

impl PdfLoader for FixtureLoader {
    fn load(&self, data: &[u8]) -> Result<Box<dyn PdfDocumentLike>, String> {
        let mut seen = self.seen.borrow_mut();
        seen.loads += 1;
        seen.data_lengths.push(data.len());
        let pages = self
            .asset
            .get("pages")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| {
                        (
                            item.get("page").and_then(Value::as_u64).unwrap_or(0) as usize,
                            item.get("text")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        Ok(Box::new(FixtureDocument {
            page_count: self
                .asset
                .get("pageCount")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize,
            pages,
        }))
    }
}

struct FakeShrink {
    spec: Value,
    calls: RefCell<Vec<Value>>,
}

impl FakeShrink {
    fn new(spec: &Value) -> Self {
        Self {
            spec: spec.clone(),
            calls: RefCell::new(Vec::new()),
        }
    }
}

impl ShrinkImage for FakeShrink {
    fn shrink(&self, request: &ShrinkRequest) -> Result<ShrinkResult, String> {
        self.calls
            .borrow_mut()
            .push(json!({ "request": request.to_value(), "hasSignal": false }));
        if let Some(message) = self.spec.get("throws").and_then(Value::as_str) {
            return Err(message.to_owned());
        }
        let result = self.spec.get("result").cloned().unwrap_or(Value::Null);
        Ok(ShrinkResult {
            ok: result.get("ok").and_then(Value::as_bool).unwrap_or(false),
            data: result
                .get("data")
                .and_then(Value::as_str)
                .map(str::to_owned),
            mime_type: result
                .get("mimeType")
                .and_then(Value::as_str)
                .map(str::to_owned),
            width: result.get("width").and_then(Value::as_f64),
            height: result.get("height").and_then(Value::as_f64),
            bytes: result.get("bytes").and_then(Value::as_f64),
            original_width: result.get("originalWidth").and_then(Value::as_f64),
            original_height: result.get("originalHeight").and_then(Value::as_f64),
            error: result
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }
}

// ---------------------------------------------------------------------------
// 断言小工具
// ---------------------------------------------------------------------------

fn assert_text(actual: &str, expected_text: &str, context: &str) {
    assert_eq!(actual, expected_text, "契约不一致：{context}");
}

fn assert_value(actual: &Value, expected_text: &str, context: &str) {
    let actual_text = serde_json::to_string(actual).expect("契约值必须能序列化");
    assert_eq!(actual_text, expected_text, "契约不一致：{context}");
}

fn style_of(name: &str) -> PathStyle {
    match name {
        "win32" => PathStyle::Win32,
        _ => PathStyle::Posix,
    }
}

// ---------------------------------------------------------------------------
// 0. 资产与哈希
// ---------------------------------------------------------------------------

#[test]
fn assets_match_the_recorded_sha256() {
    let assets = expected()["meta"]["assetsSha256"].as_object().unwrap();
    for (name, sha) in assets {
        let bytes = std::fs::read(format!("{ASSETS}/{name}")).unwrap();
        assert_eq!(
            sha256::sha256_hex(&bytes),
            sha.as_str().unwrap(),
            "资产 {name} 的 sha256 与录制时不一致"
        );
    }
    // PDF 缓存键里的 sha 也钉死在这里
    let text_pdf = std::fs::read(format!("{ASSETS}/text.pdf")).unwrap();
    assert_eq!(
        sha256::sha256_hex(&text_pdf),
        expected()["pdf"]["assets"]["text.pdf"]["sha256"]
            .as_str()
            .unwrap()
    );
}

// ---------------------------------------------------------------------------
// 1. node:path 语义
// ---------------------------------------------------------------------------

#[test]
fn path_semantics_match_node() {
    for case in expected()["pathSemantics"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let function = case["fn"].as_str().unwrap();
        let args: Vec<String> = case["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|arg| arg.as_str().unwrap().to_owned())
            .collect();
        for style_name in ["win32", "posix"] {
            let recorded = &case[style_name];
            if recorded.get("skipped").is_some() {
                continue;
            }
            let style = style_of(style_name);
            let context = format!("pathSemantics/{id}/{style_name}");
            let threw = recorded["threw"].as_str();
            let actual = match function {
                "resolve" => nodepath::resolve(style, &args[0], &args[1]),
                "join" => {
                    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                    nodepath::join(style, &refs)
                }
                "dirname" => nodepath::dirname(style, &args[0]),
                "basename" => nodepath::basename(style, &args[0]),
                "extname" => nodepath::extname(style, &args[0]),
                "relative" => nodepath::relative(style, &args[0], &args[1]),
                "normalize" => nodepath::normalize(style, &args[0]),
                "isAbsolute" => json!(nodepath::is_absolute(style, &args[0])).to_string(),
                other => panic!("未知的 path 函数：{other}"),
            };
            match threw {
                Some(message) => panic!("{context}：Node 抛了 {message}，Rust 没有对应分支"),
                None => match &recorded["output"] {
                    Value::String(text) => assert_text(&actual, text, &context),
                    other => assert_text(&actual, &serde_json::to_string(other).unwrap(), &context),
                },
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 2. video.ts 纯函数
// ---------------------------------------------------------------------------

#[test]
fn video_pure_functions_match_node() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    clear_ffmpeg_env();
    let pure = &expected()["video"]["pure"];

    assert_eq!(
        pure["constants"]["storyboardFrames"].as_u64().unwrap() as usize,
        video::STORYBOARD_FRAMES
    );
    assert_eq!(
        pure["constants"]["maxFrames"].as_u64().unwrap() as usize,
        video::MAX_FRAMES
    );

    for case in pure["parseTimestamp"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        let actual = video::parse_timestamp(input);
        let context = format!("parseTimestamp({input:?})");
        if case["isUndefined"].as_bool().unwrap() {
            assert!(
                actual.is_none(),
                "{context} 应为 undefined，实际 {actual:?}"
            );
        } else {
            let actual = actual.unwrap_or_else(|| panic!("{context} 不该是 undefined"));
            assert_eq!(
                serde_json::to_string(&js_number(actual)).unwrap(),
                serde_json::to_string(&case["output"]).unwrap(),
                "{context}"
            );
        }
    }

    for case in pure["formatTimestamp"].as_array().unwrap() {
        let input = case["input"].as_f64().unwrap();
        assert_text(
            &video::format_timestamp(input),
            case["output"].as_str().unwrap(),
            &format!("formatTimestamp({input})"),
        );
    }

    for case in pure["parseFfprobeJson"].as_array().unwrap() {
        let raw = case["raw"].as_str().unwrap();
        let bytes = case["bytes"].as_f64().unwrap();
        let context = format!("parseFfprobeJson/{}", case["id"]);
        let actual = video::parse_ffprobe_json(raw, bytes);
        match case["threw"].as_str() {
            Some(message) => assert_eq!(actual.unwrap_err(), message, "{context}"),
            None => match case["outputJson"].as_str() {
                // Node 的 `undefined` 在 fixture 里记成 "<undefined>"
                Some("<undefined>") => {
                    assert!(actual.unwrap().is_none(), "{context} 应为 undefined")
                }
                Some(text) => assert_value(
                    &actual
                        .unwrap()
                        .as_ref()
                        .map(video::VideoMeta::to_value)
                        .unwrap_or(Value::Null),
                    text,
                    &context,
                ),
                None => assert!(actual.unwrap().is_none(), "{context} 应为 undefined"),
            },
        }
    }

    for case in pure["describeVideoMeta"].as_array().unwrap() {
        let meta_value = &case["meta"];
        let meta = video::VideoMeta {
            duration_seconds: meta_value["durationSeconds"].as_f64().unwrap(),
            width: meta_value["width"].clone(),
            height: meta_value["height"].clone(),
            fps: meta_value.get("fps").and_then(Value::as_f64),
            has_audio: meta_value["hasAudio"].as_bool().unwrap(),
            bytes: meta_value["bytes"].as_f64().unwrap(),
            video_codec: meta_value.get("videoCodec").cloned(),
        };
        assert_text(
            &video::describe_video_meta("clip.mp4", &meta),
            case["output"].as_str().unwrap(),
            &format!("describeVideoMeta/{}", case["id"]),
        );
    }

    for case in pure["hasFfmpeg"].as_array().unwrap() {
        let runner = FakeRunner::from_plan(&json!({ "version": case["version"] }));
        let actual = video::has_ffmpeg(&runner);
        assert_eq!(
            actual,
            case["output"].as_bool().unwrap(),
            "hasFfmpeg/{}",
            case["id"]
        );
        let normalizer = Normalizer { roots: Vec::new() };
        assert_value(
            &runner.calls(&normalizer),
            &serde_json::to_string(&case["calls"]).unwrap(),
            &format!("hasFfmpeg/{}/calls", case["id"]),
        );
    }
}

#[test]
fn ffmpeg_and_ffprobe_paths_match_node() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    for case in expected()["video"]["pure"]["binaries"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        // 录制时只有本机风格的结果；跨平台时按同一规则各自算，不做无意义的跨平台断言
        if expected()["meta"]["platform"].as_str().unwrap() != platform_name() {
            eprintln!("平台与录制时不同，跳过 ffmpeg/ffprobe 路径断言");
            return;
        }
        match case["ffmpegEnv"].as_str() {
            Some(value) => unsafe { std::env::set_var("MEOWCODE_FFMPEG", value) },
            None => unsafe { std::env::remove_var("MEOWCODE_FFMPEG") },
        }
        match case["ffprobeEnv"].as_str() {
            Some(value) => unsafe { std::env::set_var("MEOWCODE_FFPROBE", value) },
            None => unsafe { std::env::remove_var("MEOWCODE_FFPROBE") },
        }
        assert_text(
            &video::ffmpeg_path(),
            case["ffmpegPath"].as_str().unwrap(),
            &format!("ffmpegPath/{id}"),
        );
        assert_text(
            &video::ffprobe_path(),
            case["ffprobePath"].as_str().unwrap(),
            &format!("ffprobePath/{id}"),
        );
    }
    unsafe {
        std::env::remove_var("MEOWCODE_FFMPEG");
        std::env::remove_var("MEOWCODE_FFPROBE");
    }
}

/// `ffmpeg_path()` / `ffprobe_path()` 读环境变量：所有依赖它们的测试都要先清干净。
fn clear_ffmpeg_env() {
    unsafe {
        std::env::remove_var("MEOWCODE_FFMPEG");
        std::env::remove_var("MEOWCODE_FFPROBE");
    }
}

fn platform_name() -> &'static str {
    if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

// ---------------------------------------------------------------------------
// 3. video.ts 三个入口（假 runner）
// ---------------------------------------------------------------------------

#[test]
fn video_runs_match_node() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    clear_ffmpeg_env();
    let workspace = Workspace::new("video-runs");
    for case in expected()["video"]["runs"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let file = workspace.normalizer.text(case["file"].as_str().unwrap());
        let file = file.replace("<WS>", &workspace.ws);
        let name = case["name"].as_str().unwrap();
        let runner = FakeRunner::from_plan(&case["runner"]);
        let context = format!("video.runs/{id}");

        let outcome = match case["fn"].as_str().unwrap() {
            "probeVideo" => video::probe_video(&file, name, &runner),
            "grabStoryboard" => {
                let options = &case["options"];
                video::grab_storyboard(
                    &file,
                    name,
                    options.get("start").and_then(Value::as_str),
                    options.get("end").and_then(Value::as_str),
                    &runner,
                )
            }
            "grabFrames" => {
                let timestamps: Vec<String> = case["timestamps"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| item.as_str().unwrap_or_default().to_owned())
                            .collect()
                    })
                    .unwrap_or_default();
                video::grab_frames(&file, name, &timestamps, &runner)
            }
            other => panic!("未知的 video 入口：{other}"),
        };

        // argv 逐字节：这是 ffmpeg 命令行唯一的契约
        assert_value(
            &runner.calls(&workspace.normalizer),
            &serde_json::to_string(&case["calls"]).unwrap(),
            &format!("{context}/calls"),
        );

        match case["threw"].as_str() {
            Some(message) => assert_eq!(outcome.unwrap_err(), message, "{context}"),
            None => {
                let value = workspace.normalizer.value(&outcome.unwrap().to_value());
                assert_value(&value, case["resultJson"].as_str().unwrap(), &context);
            }
        }
    }
}

#[test]
fn video_size_limit_matches_node() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    clear_ffmpeg_env();
    let workspace = Workspace::new("video-size");
    for case in expected()["video"]["sizeLimit"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let size = case["size"].as_u64().unwrap();
        let file = workspace.path(&format!("{id}.mp4"));
        make_sparse(&file, size);
        let runner =
            FakeRunner::from_plan(&json!({ "version": null, "probe": null, "renders": [] }));
        let outcome = video::probe_video(&file, &format!("{id}.mp4"), &runner);
        let value = workspace.normalizer.value(&outcome.unwrap().to_value());
        assert_value(
            &value,
            case["resultJson"].as_str().unwrap(),
            &format!("video.sizeLimit/{id}"),
        );
    }
}

// ---------------------------------------------------------------------------
// 4. pdf.ts 纯函数
// ---------------------------------------------------------------------------

#[test]
fn pdf_pure_functions_match_node() {
    let pure = &expected()["pdf"]["pure"];

    assert_eq!(
        pure["constants"]["maxPdfPages"].as_u64().unwrap() as usize,
        pdf::MAX_PDF_PAGES
    );
    assert_eq!(
        pure["constants"]["pdfTokensPerCall"].as_f64().unwrap(),
        pdf::PDF_TOKENS_PER_CALL
    );
    assert_eq!(
        pure["constants"]["pdfTokensPerPage"].as_f64().unwrap(),
        pdf::PDF_TOKENS_PER_PAGE
    );
    assert_eq!(
        pure["constants"]["scannedCharsPerPage"].as_f64().unwrap(),
        pdf::SCANNED_CHARS_PER_PAGE
    );
    assert_eq!(
        pure["constants"]["maxPdfBytes"].as_f64().unwrap(),
        pdf::MAX_PDF_BYTES
    );

    for case in pure["parsePageRange"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let spec = case["spec"].as_str();
        let total = case["total"].as_f64().unwrap();
        let cap = case["cap"].as_f64();
        let actual = pdf::parse_page_range(spec, total, cap);
        let context = format!("parsePageRange/{id}");
        match case["outputJson"].as_str().unwrap() {
            text if text.contains("\"ok\":false") => {
                let expected_error = case["output"]["error"].as_str().unwrap();
                assert_eq!(actual.unwrap_err(), expected_error, "{context}");
            }
            text => {
                let pages = actual.unwrap();
                let value = json!({ "ok": true, "pages": pages.iter().map(|page| js_number(*page)).collect::<Vec<_>>() });
                assert_value(&value, text, &context);
            }
        }
    }

    for case in pure["isScanned"].as_array().unwrap() {
        let stats_value = &case["stats"];
        let stats = pdf::PdfStats {
            pages: stats_value["pages"].as_f64().unwrap(),
            chars: stats_value["chars"].as_f64().unwrap(),
            empty_pages: stats_value["emptyPages"].as_f64().unwrap(),
            counted_pages: stats_value["countedPages"].as_f64().unwrap(),
        };
        assert_eq!(
            pdf::is_scanned(&stats),
            case["output"].as_bool().unwrap(),
            "isScanned/{}",
            case["id"]
        );
    }

    for case in pure["renderPdfText"].as_array().unwrap() {
        let input = &case["input"];
        let stats_value = &input["stats"];
        let stats = pdf::PdfStats {
            pages: stats_value["pages"].as_f64().unwrap(),
            chars: stats_value["chars"].as_f64().unwrap(),
            empty_pages: stats_value["emptyPages"].as_f64().unwrap(),
            counted_pages: stats_value["countedPages"].as_f64().unwrap(),
        };
        let requested: Vec<f64> = input["requested"]
            .as_array()
            .unwrap()
            .iter()
            .map(|page| page.as_f64().unwrap())
            .collect();
        let pages: Vec<pdf::PdfPage> = input["pages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|page| pdf::PdfPage {
                page: page["page"].as_f64().unwrap(),
                text: page["text"].as_str().unwrap().to_owned(),
            })
            .collect();
        let rendered = pdf::render_pdf_text(&RenderInput {
            name: input["name"].as_str().unwrap(),
            stats: &stats,
            requested: &requested,
            pages: &pages,
            budget: input.get("budget").and_then(Value::as_f64),
            page_budget: input.get("pageBudget").and_then(Value::as_f64),
        });
        let value = json!({
            "text": rendered.text,
            "truncatedPages": rendered.truncated_pages,
            "omittedPages": rendered.omitted_pages,
        });
        assert_value(
            &value,
            case["outputJson"].as_str().unwrap(),
            &format!("renderPdfText/{}", case["id"]),
        );
    }

    for case in pure["pdfCacheDir"].as_array().unwrap() {
        let actual = pdf::pdf_cache_dir(case["workspace"].as_str().unwrap());
        let normalized = actual.replace('\\', "/");
        assert_text(
            &normalized,
            case["output"].as_str().unwrap(),
            &format!("pdfCacheDir/{}", case["id"]),
        );
    }
}

// ---------------------------------------------------------------------------
// 5. pdf.ts 三个入口（注入 loader）
// ---------------------------------------------------------------------------

#[test]
fn pdf_runs_match_node() {
    let workspace = Workspace::new("pdf-runs");
    for case in expected()["pdf"]["runs"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        if id == "readPdfBase64" {
            for item in case["base64Cases"].as_array().unwrap() {
                let name = item["id"].as_str().unwrap();
                let file = match name {
                    "text" => workspace.path("text.pdf"),
                    "scan" => workspace.path("scan.pdf"),
                    "missing" => workspace.path("nope.pdf"),
                    "directory" => workspace.path("adir"),
                    other => panic!("未知的 base64 用例：{other}"),
                };
                let actual = pdf::read_pdf_base64(&file);
                assert_eq!(
                    actual.is_none(),
                    item["isUndefined"].as_bool().unwrap(),
                    "readPdfBase64/{name}"
                );
                if let Some(actual) = actual {
                    assert_eq!(
                        actual.len(),
                        item["output"].as_str().unwrap().len(),
                        "readPdfBase64/{name}"
                    );
                }
            }
            for item in case["pageCountCases"].as_array().unwrap() {
                let name = item["id"].as_str().unwrap();
                let (data, spec) = match name {
                    "ok" => (vec![1u8, 2, 3], json!({ "pageCount": 7, "texts": {} })),
                    "zero" => (vec![1u8, 2, 3], json!({ "pageCount": 0, "texts": {} })),
                    "throws" => (
                        vec![1u8, 2, 3],
                        json!({ "pageCount": 3, "throwLoad": "boom" }),
                    ),
                    "oversize" => (
                        vec![0u8; 64 * 1024 * 1024 + 1],
                        json!({ "pageCount": 3, "texts": {} }),
                    ),
                    other => panic!("未知的 pageCount 用例：{other}"),
                };
                let loader = FakeLoader::new(&spec);
                let actual = pdf::read_pdf_page_count(&data, &loader);
                assert_eq!(
                    actual.is_none(),
                    item["isUndefined"].as_bool().unwrap(),
                    "readPdfPageCount/{name}"
                );
                if let Some(actual) = actual {
                    assert_eq!(
                        serde_json::to_string(&js_number(actual)).unwrap(),
                        serde_json::to_string(&item["output"]).unwrap(),
                        "readPdfPageCount/{name}"
                    );
                }
            }
            continue;
        }

        if id == "cache-layout" {
            let directory = workspace
                .normalizer
                .text(case["cacheDir"].as_str().unwrap())
                .replace("<WS>", &workspace.ws)
                .replace('/', std::path::MAIN_SEPARATOR_STR);
            let mut names: Vec<String> = std::fs::read_dir(&directory)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            assert_eq!(
                serde_json::to_string(&names).unwrap(),
                serde_json::to_string(&case["files"]).unwrap(),
                "cache-layout/files"
            );
            for name in &names {
                let content = std::fs::read_to_string(Path::new(&directory).join(name)).unwrap();
                assert_text(
                    &content,
                    case["contents"][name].as_str().unwrap(),
                    &format!("cache-layout/{name}"),
                );
            }
            continue;
        }

        let options = &case["options"];
        let file = workspace
            .normalizer
            .text(options["file"].as_str().unwrap())
            .replace("<WS>", &workspace.ws);
        let workspace_option = options
            .get("workspace")
            .and_then(Value::as_str)
            .map(|value| {
                workspace
                    .normalizer
                    .text(value)
                    .replace("<WS>", &workspace.ws)
            });
        // 录制脚本在这三条之前会动手改缓存文件：版本号错 / 内容损坏 / 是数组。
        // Rust 回放必须做同样的动作，否则读到的是上一条留下的好缓存。
        if let Some(directory) = workspace_option.as_deref() {
            match id {
                "cache-version-mismatch" | "cache-corrupt" | "cache-array" => {
                    let cache_dir = pdf::pdf_cache_dir(directory);
                    let mut names: Vec<String> = std::fs::read_dir(&cache_dir)
                        .unwrap()
                        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
                        .collect();
                    names.sort();
                    let target = Path::new(&cache_dir).join(&names[0]);
                    let content = match id {
                        "cache-version-mismatch" => {
                            let mut entry: Value =
                                serde_json::from_str(&std::fs::read_to_string(&target).unwrap())
                                    .unwrap();
                            entry["version"] = json!(2);
                            serde_json::to_string(&entry).unwrap()
                        }
                        "cache-corrupt" => "{not json".to_owned(),
                        _ => "[]".to_owned(),
                    };
                    std::fs::write(&target, content).unwrap();
                }
                _ => {}
            }
        }
        let data: Option<Vec<u8>> = options.get("data").and_then(Value::as_array).map(|items| {
            items
                .iter()
                .map(|item| item.as_u64().unwrap_or(0) as u8)
                .collect()
        });
        let loader = FakeLoader::new(&case["loader"]);
        let result = pdf::read_pdf_text(
            &ReadPdfOptions {
                file: &file,
                name: options["name"].as_str().unwrap(),
                pages: options.get("pages").and_then(Value::as_str),
                workspace: workspace_option.as_deref(),
                data: data.as_deref(),
            },
            &loader,
        );
        assert_value(
            &workspace.normalizer.value(&result.to_value()),
            case["resultJson"].as_str().unwrap(),
            &format!("pdf.runs/{id}"),
        );
        assert_value(
            &loader.seen(),
            &serde_json::to_string(&case["seen"]).unwrap(),
            &format!("pdf.runs/{id}/seen"),
        );
    }
}

#[test]
fn pdf_size_limit_matches_node() {
    let workspace = Workspace::new("pdf-size");
    for case in expected()["pdf"]["sizeLimit"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let size = case["size"].as_u64().unwrap();
        let file = workspace.path(&format!("{id}.pdf"));
        make_sparse(&file, size);
        let loader = FakeLoader::new(&json!({ "pageCount": 1, "texts": { "1": "Alpha" } }));
        let result = pdf::read_pdf_text(
            &ReadPdfOptions {
                file: &file,
                name: &format!("{id}.pdf"),
                pages: None,
                workspace: None,
                data: None,
            },
            &loader,
        );
        assert_value(
            &workspace.normalizer.value(&result.to_value()),
            case["resultJson"].as_str().unwrap(),
            &format!("pdf.sizeLimit/{id}"),
        );
    }
}

// ---------------------------------------------------------------------------
// 6. tools.ts：read_video / show_video / read_file
// ---------------------------------------------------------------------------

fn tool_options<'a>(
    options: &'a Value,
    workspace: &Workspace,
    shrink: Option<&'a dyn ShrinkImage>,
) -> ToolOptions<'a> {
    ToolOptions {
        allow_outside_workspace: options
            .get("allowOutsideWorkspace")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        extra_read_roots: options
            .get("extraReadRoots")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|item| denormalize(item.as_str().unwrap_or_default(), workspace))
                    .collect()
            })
            .unwrap_or_default(),
        vision: options.get("vision").cloned().unwrap_or(Value::Bool(false)),
        pdf_documents: options
            .get("pdfDocuments")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        shrink_image: shrink,
    }
}

/// 把 fixture 里的 `<WS>` / `<OUT>` 换回本测试自己的临时目录。
fn denormalize(text: &str, workspace: &Workspace) -> String {
    text.replace("<WS>", &workspace.ws)
        .replace("<OUT>", &workspace.outside)
}

#[test]
fn read_video_tool_matches_node() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let workspace = Workspace::new("read-video");
    // 录制时把 MEOWCODE_FFMPEG 指到不存在的路径：这条路径走真实的 DefaultRunner（spawn 失败），
    // 断言的是「ffmpeg 缺失」的全部文案，而不是本机是否装了 ffmpeg。
    let bogus = nodepath::join(
        PathStyle::native(),
        &[
            &std::fs::canonicalize(std::env::temp_dir())
                .unwrap()
                .to_string_lossy(),
            "meow-media-no-such-dir",
            "ffmpeg.exe",
        ],
    );
    unsafe { std::env::set_var("MEOWCODE_FFMPEG", &bogus) };

    for case in expected()["tools"]["readVideo"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let input = workspace.normalizer.value(&case["input"]);
        let input = denormalize_value(&input, &workspace);
        let options = tool_options(&case["options"], &workspace, None);
        let actual = tool::read_video(&input, &workspace.ws, &options, &video::DefaultRunner);
        assert_value(
            &workspace.normalizer.value(&actual),
            case["resultJson"].as_str().unwrap(),
            &format!("tools.readVideo/{id}"),
        );
    }
    unsafe { std::env::remove_var("MEOWCODE_FFMPEG") };
}

#[test]
fn show_video_tool_matches_node() {
    let workspace = Workspace::new("show-video");
    for case in expected()["tools"]["showVideo"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let input = denormalize_value(&case["input"], &workspace);
        let options = tool_options(&case["options"], &workspace, None);
        let actual = tool::show_video(&input, &workspace.ws, &options);
        assert_value(
            &workspace.normalizer.value(&actual),
            case["resultJson"].as_str().unwrap(),
            &format!("tools.showVideo/{id}"),
        );
    }
}

#[test]
fn read_file_pdf_branch_matches_node() {
    let workspace = Workspace::new("read-file-pdf");
    for case in expected()["tools"]["readFilePdf"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let input = denormalize_value(&case["input"], &workspace);
        let options = tool_options(&case["options"], &workspace, None);
        // PDF 分支用 fixture 里的页文本 loader（Node 侧是 pdfjs）；非媒体路径本 crate 不接管
        let target = input
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or("undefined")
            .to_owned();
        let resolved =
            paths::resolve_tool_path(PathStyle::native(), &workspace.ws, &target, false, &[]);
        let loader_file = resolved.clone().unwrap_or_else(|_| workspace.path(&target));
        let loader = FixtureLoader::for_file(&loader_file);
        let outcome = tool::read_file_media(&input, &workspace.ws, &options, &loader);
        match outcome {
            MediaOutcome::NotMedia => {
                // 文本路径不归本 crate：fixture 里仍然记着 Node 的真实结果，便于后续接线的批次对照
                eprintln!(
                    "read_file/{id}：文本路径，本 crate 不接管（Node 结果：{}）",
                    case["resultJson"]
                );
            }
            MediaOutcome::Handled(actual) => assert_value(
                &workspace.normalizer.value(&actual),
                case["resultJson"].as_str().unwrap(),
                &format!("tools.readFilePdf/{id}"),
            ),
        }
    }
}

#[test]
fn read_file_image_branch_matches_node() {
    let workspace = Workspace::new("read-file-image");
    let big_png = workspace.path("big.png");
    make_sparse(&big_png, 4 * 1024 * 1024 + 1);
    let big_gif = workspace.path("big.gif");
    make_sparse(&big_gif, 4 * 1024 * 1024 + 1);

    for case in expected()["tools"]["readFileImage"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let input = denormalize_value(&case["input"], &workspace);
        let shrink_spec = case.get("shrinkSpec").cloned().unwrap_or(Value::Null);
        let has_shrink = !shrink_spec.is_null();
        let shrink = FakeShrink::new(&shrink_spec);
        let options = tool_options(
            &case["options"],
            &workspace,
            if has_shrink { Some(&shrink) } else { None },
        );
        let loader = FakeLoader::new(&json!({ "pageCount": 1, "texts": {} }));
        let outcome = tool::read_file_media(&input, &workspace.ws, &options, &loader);
        match outcome {
            MediaOutcome::NotMedia => {
                eprintln!(
                    "read_file/{id}：文本路径，本 crate 不接管（Node 结果：{}）",
                    case["resultJson"]
                );
            }
            MediaOutcome::Handled(actual) => {
                assert_value(
                    &workspace.normalizer.value(&actual),
                    case["resultJson"].as_str().unwrap(),
                    &format!("tools.readFileImage/{id}"),
                );
                // 缩图器收到的请求也是契约（path / maxBytes / maxEdge）
                let calls: Vec<Value> = shrink
                    .calls
                    .borrow()
                    .iter()
                    .map(|call| workspace.normalizer.value(call))
                    .collect();
                assert_value(
                    &Value::Array(calls),
                    &serde_json::to_string(&case["shrinkCalls"]).unwrap(),
                    &format!("tools.readFileImage/{id}/shrinkCalls"),
                );
            }
        }
    }
}

fn denormalize_value(value: &Value, workspace: &Workspace) -> Value {
    match value {
        Value::String(text) => Value::String(denormalize(text, workspace)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| denormalize_value(item, workspace))
                .collect(),
        ),
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, item) in map {
                out.insert(key.clone(), denormalize_value(item, workspace));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

// ---------------------------------------------------------------------------
// 7. 真实 ffmpeg 维度（先探测；版本不一致就标未覆盖）
// ---------------------------------------------------------------------------

#[test]
fn real_ffmpeg_runs_match_node() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    unsafe {
        std::env::remove_var("MEOWCODE_FFMPEG");
        std::env::remove_var("MEOWCODE_FFPROBE");
    }
    let recorded = &expected()["realFfmpeg"];
    if !recorded["available"].as_bool().unwrap_or(false) {
        eprintln!("录制时本机没有 ffmpeg：真实二进制维度未覆盖");
        return;
    }
    let probe = video::DefaultRunner.run(&video::ffmpeg_path(), &["-version".to_owned()]);
    if probe.status != Some(0) {
        eprintln!("测试机没有 ffmpeg：真实二进制维度未覆盖");
        return;
    }
    let version = probe.stdout.lines().next().unwrap_or("").to_owned();
    if version != recorded["version"].as_str().unwrap_or("") {
        eprintln!(
            "ffmpeg 版本与录制时不同（现在 {version}，录制 {}）：真实二进制维度未覆盖",
            recorded["version"]
        );
        return;
    }

    let workspace = Workspace::new("real-ffmpeg");
    let clip = workspace.path("clip.mp4");
    for case in recorded["runs"].as_array().unwrap() {
        let id = case["id"].as_str().unwrap();
        let outcome = match id {
            "real-meta" => video::probe_video(&clip, "clip.mp4", &video::DefaultRunner),
            "real-storyboard" => {
                video::grab_storyboard(&clip, "clip.mp4", None, None, &video::DefaultRunner)
            }
            "real-storyboard-range" => video::grab_storyboard(
                &clip,
                "clip.mp4",
                Some("0.5"),
                Some("1.5"),
                &video::DefaultRunner,
            ),
            "real-frames" => video::grab_frames(
                &clip,
                "clip.mp4",
                &["0".to_owned(), "1".to_owned()],
                &video::DefaultRunner,
            ),
            other => panic!("未知的真实 ffmpeg 用例：{other}"),
        };
        let result = outcome.expect("真实 ffmpeg 调用不该抛异常");
        let mut value = result.to_value();
        // 图片内容换成熟悉的摘要：字节本身由 ffmpeg 决定，不是本 crate 的口径
        if let Some(images) = value.get_mut("images").and_then(Value::as_array_mut) {
            for image in images.iter_mut() {
                let data = image["data"].as_str().unwrap().to_owned();
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(&data)
                    .unwrap();
                let mut digest = Map::new();
                digest.insert("mimeType".to_owned(), image["mimeType"].clone());
                digest.insert("bytes".to_owned(), json!(bytes.len()));
                digest.insert("sha256".to_owned(), json!(sha256::sha256_hex(&bytes)));
                *image = Value::Object(digest);
            }
        }
        assert_value(
            &workspace.normalizer.value(&value),
            case["resultJson"].as_str().unwrap(),
            &format!("realFfmpeg/{id}"),
        );
    }
}

// ---------------------------------------------------------------------------
// 8. 未覆盖维度自报（让「没跑到」在测试输出里看得见）
// ---------------------------------------------------------------------------

#[test]
fn reports_deliberate_gaps() {
    let recorded = &expected()["realFfmpeg"];
    if !recorded["available"].as_bool().unwrap_or(false) {
        eprintln!("未覆盖：真实 ffmpeg 维度（录制机没有 ffmpeg）");
    }
    eprintln!("未覆盖：pdfjs 默认 loader（Rust 无等价实现，read_pdf_text 必须注入 PdfLoader）");
    eprintln!("未接管：read_file 的文本分支（回 MediaOutcome::NotMedia，交给 meow-tool-read）");
}
