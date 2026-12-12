//! 纯逻辑档的逐字节契约：`numbers` / `framing` / `path` / `file-url` / `config` / `format`。
//!
//! fixtures 由 `node scripts/rust-lsp-contract.mjs record` 从 `src/lsp/*.ts` 录制，
//! 这里只做「重放 + 比对」，不比对的字段一律不留。

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

use meow_lsp::config::{
    find_executable_in, is_typescript_file, load_lsp_config, resolve_typescript_server,
    server_for_file, supported_extensions,
};
use meow_lsp::format::{
    FormatOptions, format_diagnostic_lines, format_lsp_feedback, format_tool_diagnostics,
};
use meow_lsp::framing::{FrameError, FrameErrorKind, FrameParser, encode_frame};
use meow_lsp::js::{js_number_to_string, normalize_numbers, to_node_json_string};
use meow_lsp::path;
use meow_lsp::types::{LspDiagnostic, LspDiagnosticsResult, Severity};
use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crate 目录有父目录")
        .join("fixtures")
        .join("lsp")
}

fn read_fixture(name: &str) -> Value {
    let file = fixtures_dir().join(name);
    let text = std::fs::read_to_string(&file)
        .unwrap_or_else(|error| panic!("读取 {} 失败：{error}", file.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|error| panic!("解析 {} 失败：{error}", file.display()))
}

/// 测试用临时目录：进程内唯一，Drop 时整棵删掉。
struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let unique = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "meow-lsp-rust-{tag}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        Self(dir)
    }

    fn path(&self) -> &str {
        self.0.to_str().expect("临时目录是 UTF-8")
    }

    fn write(&self, relative: &str, content: &str) {
        let target = self.0.join(relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).expect("建父目录");
        }
        std::fs::write(target, content).expect("写文件");
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// 与录制端 `normalizeRoot` 同口径：原始形态与 JSON 转义形态都要替换。
fn normalize_root(text: &str, root: &str) -> String {
    let root_uri = path::to_file_url(root);
    let root_forward = root.replace('\\', "/");
    let variants = [
        (root_uri, "<ROOT_URI>"),
        (root_forward, "<ROOT_FWD>"),
        (root.to_owned(), "<ROOT>"),
    ];
    let mut out = text.to_owned();
    for (needle, replacement) in variants {
        out = out.replace(&needle, replacement);
        let escaped = to_node_json_string(&Value::String(needle.clone()));
        let escaped = escaped
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .unwrap_or(&escaped)
            .to_owned();
        out = out.replace(&escaped, replacement);
    }
    replace_process_id(&out)
}

fn replace_process_id(text: &str) -> String {
    // `"processId":-?\d+` → `"processId":"<PID>"`（与假服务器的归一化一致）。
    let mut out = String::with_capacity(text.len());
    let bytes: Vec<char> = text.chars().collect();
    let needle = "\"processId\":";
    let chars: Vec<char> = needle.chars().collect();
    let mut index = 0usize;
    while index < bytes.len() {
        if index + chars.len() <= bytes.len() && bytes[index..index + chars.len()] == chars[..] {
            let mut end = index + chars.len();
            if end < bytes.len() && bytes[end] == '-' {
                end += 1;
            }
            let digits_start = end;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > digits_start {
                out.push_str("\"processId\":\"<PID>\"");
                index = end;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    out
}

fn decode_hex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).expect("十六进制"))
        .collect()
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn kind_name(kind: FrameErrorKind) -> &'static str {
    match kind {
        FrameErrorKind::HeaderTooLarge => "header-too-large",
        FrameErrorKind::MissingContentLength => "missing-content-length",
        FrameErrorKind::InvalidContentLength => "invalid-content-length",
        FrameErrorKind::InvalidJson => "invalid-json",
    }
}

// ---------------------------------------------------------------------------

#[test]
fn numbers_are_written_like_javascript() {
    let fixture = read_fixture("numbers.json");
    let mut checked = 0;
    for item in fixture["inputs"].as_array().expect("inputs 是数组") {
        let input = item["input"].as_str().expect("input 是字符串");
        let mut value: Value = serde_json::from_str(input).expect("input 是合法 JSON");
        normalize_numbers(&mut value);
        let expected_string = item["string"].as_str().expect("string");
        let expected_json = item["json"].as_str().expect("json");

        let actual_string = match &value {
            Value::Number(number) => number
                .as_f64()
                .map(js_number_to_string)
                .unwrap_or_else(|| to_node_json_string(&value)),
            other => to_node_json_string(other),
        };
        assert_eq!(actual_string, expected_string, "String({input})");
        assert_eq!(to_node_json_string(&value), expected_json, "JSON({input})");
        checked += 1;
    }
    assert_eq!(checked, 22, "numbers.json 的用例数变了");
}

#[test]
fn encode_frame_is_byte_identical() {
    let fixture = read_fixture("framing.json");
    let mut checked = 0;
    for item in fixture["encode"].as_array().expect("encode 是数组") {
        let input = item["inputJson"].as_str().expect("inputJson");
        let mut value: Value = serde_json::from_str(input).expect("inputJson 是合法 JSON");
        normalize_numbers(&mut value);
        let expected = item["frameHex"].as_str().expect("frameHex");
        assert_eq!(
            to_hex(&encode_frame(&value)),
            expected,
            "encodeFrame({input})"
        );
        checked += 1;
    }
    assert!(checked >= 10, "encode 用例数变少了：{checked}");
}

#[test]
fn frame_parser_matches_node_on_every_boundary_case() {
    let fixture = read_fixture("framing.json");
    let cases = fixture["parse"].as_array().expect("parse 是数组");
    assert!(cases.len() >= 25, "分帧用例数变少了：{}", cases.len());

    for case in cases {
        let name = case["name"].as_str().expect("name");
        let messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let errors = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(String, String)>::new()));

        let message_sink = std::sync::Arc::clone(&messages);
        let error_sink = std::sync::Arc::clone(&errors);
        let mut parser = FrameParser::new(
            move |message| {
                message_sink
                    .lock()
                    .unwrap()
                    .push(to_node_json_string(&message))
            },
            move |error: FrameError| {
                error_sink
                    .lock()
                    .unwrap()
                    .push((kind_name(error.kind).to_owned(), error.message));
            },
        );

        for chunk in case["chunks"].as_array().expect("chunks") {
            let hex = chunk.as_str().expect("chunk 是十六进制串");
            parser.feed(&decode_hex(hex));
        }

        let actual_messages = messages.lock().unwrap().clone();
        let actual_errors = errors.lock().unwrap().clone();

        let expected_messages: Vec<String> = case["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .map(|item| item.as_str().expect("message 是字符串").to_owned())
            .collect();
        assert_eq!(actual_messages, expected_messages, "用例 {name} 的消息");

        let expected_errors: Vec<(String, String)> = case["errors"]
            .as_array()
            .expect("errors")
            .iter()
            .map(|item| {
                (
                    item["kind"].as_str().expect("kind").to_owned(),
                    item["message"].as_str().expect("message").to_owned(),
                )
            })
            .collect();

        assert_eq!(
            actual_errors.len(),
            expected_errors.len(),
            "用例 {name} 的错误条数"
        );
        for (index, (actual, expected)) in
            actual_errors.iter().zip(expected_errors.iter()).enumerate()
        {
            assert_eq!(actual.0, expected.0, "用例 {name} 第 {index} 条错误的分类");
            // V8 的 SyntaxError 文案 Rust 复刻不了：invalid-json 只比分类，message 必须非空。
            if expected.0 == "invalid-json" {
                assert!(!actual.1.is_empty(), "用例 {name} 的 JSON 错误文案为空");
            } else {
                assert_eq!(actual.1, expected.1, "用例 {name} 第 {index} 条错误的文案");
            }
        }
    }
}

#[test]
fn path_ops_match_node() {
    let fixture = read_fixture("path.json");
    let cases = fixture["cases"].as_array().expect("cases");
    assert!(cases.len() >= 300, "path 用例数变少了：{}", cases.len());

    for case in cases {
        let platform = case["platform"].as_str().expect("platform");
        let op = case["op"].as_str().expect("op");
        let args: Vec<&str> = case["args"]
            .as_array()
            .expect("args")
            .iter()
            .map(|arg| arg.as_str().expect("参数是字符串"))
            .collect();
        let expected = &case["result"];

        let actual: Value = match (platform, op) {
            ("win32", "normalize") => Value::String(path::win32::normalize(args[0])),
            ("win32", "isAbsolute") => Value::Bool(path::win32::is_absolute(args[0])),
            ("win32", "dirname") => Value::String(path::win32::dirname(args[0])),
            ("win32", "basename") => Value::String(path::win32::basename(args[0])),
            ("win32", "extname") => Value::String(path::win32::extname(args[0]).to_owned()),
            ("win32", "join") => Value::String(path::win32::join(&args)),
            ("win32", "resolve") => Value::String(path::win32::resolve(&args)),
            ("win32", "relative") => Value::String(path::win32::relative(args[0], args[1])),
            ("posix", "normalize") => Value::String(path::posix::normalize(args[0])),
            ("posix", "isAbsolute") => Value::Bool(path::posix::is_absolute(args[0])),
            ("posix", "dirname") => Value::String(path::posix::dirname(args[0])),
            ("posix", "basename") => Value::String(path::posix::basename(args[0])),
            ("posix", "extname") => Value::String(path::posix::extname(args[0]).to_owned()),
            ("posix", "join") => Value::String(path::posix::join(&args)),
            ("posix", "resolve") => Value::String(path::posix::resolve(&args)),
            ("posix", "relative") => Value::String(path::posix::relative(args[0], args[1])),
            other => panic!("未知的 path 用例：{other:?}"),
        };

        assert_eq!(&actual, expected, "path.{platform}.{op}({args:?})");
    }
}

#[test]
fn file_urls_match_node() {
    let fixture = read_fixture("file-url.json");
    for case in fixture["cases"].as_array().expect("cases") {
        let input = case["input"].as_str().expect("input");
        let expected = case["href"].as_str().expect("href");
        assert_eq!(
            path::to_file_url_with(input, true),
            expected,
            "pathToFileURL({input})"
        );
    }
}

#[test]
fn config_cases_match_node() {
    let fixture = read_fixture("config.json");
    let cases = fixture["cases"].as_array().expect("cases");
    assert!(cases.len() >= 15, "config 用例数变少了：{}", cases.len());

    for case in cases {
        let name = case["name"].as_str().expect("name");
        let workspace = TempDir::new("config");
        if let Some(files) = case.get("files").and_then(Value::as_object) {
            for (relative, content) in files {
                if let Some(content) = content.as_str() {
                    workspace.write(relative, content);
                }
            }
        }

        let loaded = load_lsp_config(workspace.path());

        assert_eq!(
            to_node_json_string(&loaded.config.to_value()),
            case["config"].as_str().expect("config"),
            "用例 {name} 的配置形状"
        );

        let expected_warnings: Vec<String> = case["warnings"]
            .as_array()
            .expect("warnings")
            .iter()
            .map(|item| item.as_str().expect("warning").to_owned())
            .collect();
        let expected_keys: Vec<String> = case["warningKeys"]
            .as_array()
            .expect("warningKeys")
            .iter()
            .map(|item| item.as_str().expect("warningKey").to_owned())
            .collect();
        let actual_keys: Vec<String> = loaded
            .warnings
            .iter()
            .map(|warning| {
                if warning.starts_with("[lsp] ignored invalid server config: ") {
                    warning.clone()
                } else {
                    "[lsp] ignored .meowcode/lsp.json".to_owned()
                }
            })
            .collect();
        assert_eq!(actual_keys, expected_keys, "用例 {name} 的告警形状");

        // JSON.parse 的报错文案是 V8 的，Rust 复刻不了：只有 exactWarnings 的用例逐字比。
        if case["exactWarnings"].as_bool().unwrap_or(true) {
            assert_eq!(loaded.warnings, expected_warnings, "用例 {name} 的告警文案");
        }

        for item in case["serverForFile"].as_array().expect("serverForFile") {
            let file = item["file"].as_str().expect("file");
            let expected = item["result"].as_str().expect("result");
            let actual = match server_for_file(&loaded.config, file) {
                None => "null".to_owned(),
                Some(reference) => to_node_json_string(&server_ref_to_value(&reference)),
            };
            assert_eq!(actual, expected, "用例 {name} 的 serverForFile({file})");
        }

        let expected_extensions: Vec<String> = case["supportedExtensions"]
            .as_array()
            .expect("supportedExtensions")
            .iter()
            .map(|item| item.as_str().expect("扩展名").to_owned())
            .collect();
        assert_eq!(
            supported_extensions(&loaded.config),
            expected_extensions,
            "用例 {name} 的 supportedExtensions"
        );

        for item in case["isTypeScriptFile"]
            .as_array()
            .expect("isTypeScriptFile")
        {
            let file = item["file"].as_str().expect("file");
            assert_eq!(
                is_typescript_file(file),
                item["result"].as_bool().expect("result"),
                "用例 {name} 的 isTypeScriptFile({file})"
            );
        }
    }
}

fn server_ref_to_value(reference: &meow_lsp::LspServerRef) -> Value {
    let mut map = serde_json::Map::new();
    match reference {
        meow_lsp::LspServerRef::TypeScript => {
            map.insert("kind".to_owned(), Value::String("typescript".to_owned()));
        }
        meow_lsp::LspServerRef::Server { name, config } => {
            map.insert("kind".to_owned(), Value::String("server".to_owned()));
            map.insert("name".to_owned(), Value::String(name.clone()));
            map.insert("config".to_owned(), config.to_value());
        }
    }
    Value::Object(map)
}

#[test]
fn find_executable_matches_node() {
    let fixture = read_fixture("config.json");
    let executable = &fixture["executable"];
    let path_env = executable["pathEnv"].as_str().expect("pathEnv");
    let pathext = executable["pathext"].as_str();

    // 录制机的 D:\nodejs 在别的机器上不存在：换成本机临时目录里的同名文件，
    // 语义不变（带分隔符的直接判存在 / PATH 命中补 PATHEXT / 找不到给 null）。
    let workspace = TempDir::new("find-executable");
    workspace.write("nodejs/node.EXE", "");
    let node_dir = format!("{}\\nodejs", workspace.path());
    let swap = |text: &str| text.replace("D:\\nodejs", &node_dir);
    let path_env = swap(path_env);

    for case in executable["cases"].as_array().expect("cases") {
        let command = swap(case["command"].as_str().expect("command"));
        let expected = case["expected"].as_str().map(swap);
        assert_eq!(
            find_executable_in(&command, &path_env, pathext, true).as_deref(),
            expected.as_deref(),
            "findExecutable({command})"
        );
    }
}

#[test]
fn resolve_typescript_server_matches_node() {
    let fixture = read_fixture("config.json");
    let expected = &fixture["typescriptServer"];

    let workspace = TempDir::new("tsserver");
    workspace.write("node_modules/typescript/lib/tsserver.js", "// fake\n");
    workspace.write("tsconfig.json", "{}\n");

    let found = resolve_typescript_server(workspace.path(), None).expect("应当找到 tsserver.js");
    let relative = path::relative(workspace.path(), &found).replace('\\', "/");
    assert_eq!(
        relative,
        expected["foundRelative"].as_str().expect("foundRelative"),
        "resolveTypeScriptServer 的相对位置"
    );

    let configured = path::join(&[workspace.path(), "tsconfig.json"]);
    assert_eq!(
        resolve_typescript_server(workspace.path(), Some(&configured)).as_deref(),
        Some(configured.as_str()),
        "配置路径存在时直接用它"
    );

    let empty = TempDir::new("tsserver-missing");
    empty.write("placeholder.txt", "x");
    assert_eq!(
        resolve_typescript_server(empty.path(), None),
        None,
        "没有 typescript 时应当返回 None"
    );
}

#[test]
fn format_cases_match_node() {
    let fixture = read_fixture("format.json");
    let cases = fixture["cases"].as_array().expect("cases");
    assert!(cases.len() >= 12, "format 用例数变少了：{}", cases.len());

    for case in cases {
        let name = case["name"].as_str().expect("name");
        let workspace = TempDir::new("format");
        let root = workspace.path();

        let diagnostics: Vec<LspDiagnostic> = case["diagnostics"]
            .as_array()
            .expect("diagnostics")
            .iter()
            .map(|item| diagnostic_from_value(item, root))
            .collect();

        let options = &case["options"];
        let formatted = format_diagnostic_lines(
            &diagnostics,
            root,
            FormatOptions {
                max_total: options["maxTotal"].as_u64().expect("maxTotal") as usize,
                max_per_file: options["maxPerFile"].as_u64().expect("maxPerFile") as usize,
                max_message_chars: None,
            },
        );

        let expected_lines: Vec<String> = case["formatted"]["lines"]
            .as_array()
            .expect("lines")
            .iter()
            .map(|line| line.as_str().expect("line").to_owned())
            .collect();
        let actual_lines: Vec<String> = formatted
            .lines
            .iter()
            .map(|line| normalize_root(line, root))
            .collect();
        assert_eq!(actual_lines, expected_lines, "用例 {name} 的行");

        let expected_kept: Vec<Value> =
            case["formatted"]["kept"].as_array().expect("kept").to_vec();
        let actual_kept: Vec<Value> = formatted
            .kept
            .iter()
            .map(|item| diagnostic_to_expected(&item.to_value(), root))
            .collect();
        assert_eq!(actual_kept, expected_kept, "用例 {name} 的 kept");

        assert_eq!(
            formatted.total as u64,
            case["formatted"]["total"].as_u64().expect("total"),
            "用例 {name} 的 total"
        );
        assert_eq!(
            formatted.errors as u64,
            case["formatted"]["errors"].as_u64().expect("errors"),
            "用例 {name} 的 errors"
        );
        assert_eq!(
            formatted.warnings as u64,
            case["formatted"]["warnings"].as_u64().expect("warnings"),
            "用例 {name} 的 warnings"
        );
        assert_eq!(
            formatted.files as u64,
            case["formatted"]["files"].as_u64().expect("files"),
            "用例 {name} 的 files"
        );
        assert_eq!(
            formatted.omitted as u64,
            case["formatted"]["omitted"].as_u64().expect("omitted"),
            "用例 {name} 的 omitted"
        );

        let server_names: Vec<String> = if name == "empty" {
            Vec::new()
        } else {
            vec!["fake".to_owned()]
        };
        let unavailable = if name == "outsideWorkspace" {
            Some("typescript: tsserver not found.".to_owned())
        } else {
            None
        };
        let result = LspDiagnosticsResult {
            server_names,
            diagnostics: diagnostics.clone(),
            unavailable,
        };

        let tool = format_tool_diagnostics(
            &result,
            root,
            case["toolMaxResults"].as_u64().expect("toolMaxResults") as usize,
        );
        assert_eq!(
            normalize_root(&tool, root),
            case["tool"].as_str().expect("tool"),
            "用例 {name} 的 formatToolDiagnostics"
        );

        let tool_small = format_tool_diagnostics(
            &result,
            root,
            case["toolMaxResultsSmall"]
                .as_u64()
                .expect("toolMaxResultsSmall") as usize,
        );
        assert_eq!(
            normalize_root(&tool_small, root),
            case["toolSmall"].as_str().expect("toolSmall"),
            "用例 {name} 的 formatToolDiagnostics（小上限）"
        );

        let feedback = format_lsp_feedback(&result, root, None);
        let expected_feedback = case["feedback"].as_str();
        assert_eq!(
            feedback
                .as_deref()
                .map(|text| normalize_root(text, root))
                .as_deref(),
            expected_feedback,
            "用例 {name} 的 formatLspFeedback"
        );

        let errors_only = format_lsp_feedback(
            &result,
            root,
            Some(&|item: &LspDiagnostic| item.severity == Severity::Error),
        );
        let expected_errors_only = case["feedbackErrorsOnly"].as_str();
        assert_eq!(
            errors_only
                .as_deref()
                .map(|text| normalize_root(text, root))
                .as_deref(),
            expected_errors_only,
            "用例 {name} 的 formatLspFeedback（只留 error）"
        );
    }

    // maxMessageChars 的单独一组。
    let workspace = TempDir::new("format-clip");
    let root = workspace.path();
    let long_message = LspDiagnostic {
        file: path::join(&[root, "a.ts"]),
        line: 1.0,
        column: 1.0,
        severity: Severity::Error,
        code: None,
        message: "x".repeat(400),
        source: None,
    };
    let clipped = format_diagnostic_lines(
        std::slice::from_ref(&long_message),
        root,
        FormatOptions {
            max_total: 5,
            max_per_file: 5,
            max_message_chars: Some(10),
        },
    );
    let expected: Vec<String> = fixture["clipped"]["lines"]
        .as_array()
        .expect("clipped.lines")
        .iter()
        .map(|line| line.as_str().expect("line").to_owned())
        .collect();
    let actual: Vec<String> = clipped
        .lines
        .iter()
        .map(|line| normalize_root(line, root))
        .collect();
    assert_eq!(actual, expected, "maxMessageChars 截断");
}

/// fixture 里的诊断用 `<ROOT>` 占位，换成本次测试自己的临时目录。
fn diagnostic_from_value(value: &Value, root: &str) -> LspDiagnostic {
    let file = value["file"]
        .as_str()
        .expect("file")
        .replace("<ROOT>", root);
    LspDiagnostic {
        file,
        line: value["line"].as_f64().expect("line"),
        column: value["column"].as_f64().expect("column"),
        severity: match value["severity"].as_str().expect("severity") {
            "error" => Severity::Error,
            "warning" => Severity::Warning,
            other => panic!("未知的 severity：{other}"),
        },
        code: value.get("code").and_then(Value::as_str).map(str::to_owned),
        message: value["message"].as_str().expect("message").to_owned(),
        source: value
            .get("source")
            .and_then(Value::as_str)
            .map(str::to_owned),
    }
}

/// `kept` 的期望值同样带 `<ROOT>` 占位；`to_value()` 已经把真实路径写进去了，
/// 所以这里把真实路径换回占位符再比。
fn diagnostic_to_expected(actual: &Value, root: &str) -> Value {
    let mut expected = actual.clone();
    if let Some(file) = expected.get("file").and_then(Value::as_str) {
        let normalized = normalize_root(file, root);
        expected["file"] = Value::String(normalized);
    }
    expected
}
