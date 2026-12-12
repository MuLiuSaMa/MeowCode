//! 七批路由的 Node 录制契约：`meowcode-rs/fixtures/batches/cases.json`。

//!

//! 录制脚本是 `scripts/rust-batches-contract.mjs record`（真起 `dist/server/server.js`，

//! 每个用例一个全新进程 + 全新临时根）。覆盖与 `docs/plan/rust-migration-gaps.md` §7 对齐：

//!

//! | 组 | 用例数 | 内容 |

//! |---|---:|---|

//! | 插件运行态 | 7 | `POST /plugins/reload`、`POST /plugins/disabled`、`POST /plugins/{id}/ui-error` |

//! | 会话补漏 | 11 | `GET /session`、`POST /session/compact`、`POST /session/checkpoints/restore` |

//! | 诊断 | 5 | `GET /diagnostics/{summary,traces,prompt}`（空态 + `limit` 夹取 + 方法 404） |

//! | 侧栏写侧 | 17 | `/side/session/*` 与 `/side/approval/response` 可独立复现的分支 |

//! | 辅助模型 | 8 | `/session/suggestion`、`/prompt/polish`、`/learning/consolidate` 请求形状 |

//! | 一键审查 | 4 | `/review/start` 三条判定 + reviewer prompt 组装 |

//! | 插件创作 | 5 | `/session/tools` 三件套最终定义 + `createExtensionHost` 落盘文件树 |

//!

//! # 重放口径

//!

//! - 每个用例一份全新临时树：`tree` 先落盘，`mainSession` / `sideSession` 写会话文件并按

//!   `state.json`（`lastSessionFile` / `sideLastSessionFile`）激活；`gitSetup` 用固定身份与

//!   日期的 git 命令重建仓库（Node 与 Rust 读同一份工作区）。

//! - 响应比状态码、`content-type` / `cache-control` 与响应体原文（`JSON.stringify` 的键序

//!   是契约）。`/session/suggestion` 与 `/learning/consolidate` 的出站请求体由桩 provider

//!   逐字节录下，这里用同一个桩、同一串回包（`stub.replies`）重放并逐字节比对。

//! - 写路由还比**全部请求之后**的文件树（`logs/`、`.git/`、`sessions/index.json` 与

//!   `sessions/assets/` 不参与；`.jsonl` 里的 `usage` 行整行剔除——辅助调用的用量落账

//!   Rust 侧未接，见 `routes_model_ops` 模块文档）。

//! - `expect.events`：Node 侧 SSE 广播的类型序列。插件启停走 Rust 的 stdout hook 帧

//!   （`{"type":"hook","kind":"plugins_changed"}`），侧栏模式切换走 `EventHub` 的

//!   `session_mode`；本文件按 `compareEvents` 标记把这两条通道映射成同一种「事件类型」比较。

//! - `/diagnostics/prompt` 的 `promptVersion` 是已知偏差（Node 在会话恢复时就地算哈希，

//!   Rust 只在回合里写入），用例带 `ignoreBodyFields` 后按占位符比对；`/side/session/context`

//!   的 token 估算依赖指令/技能装配（Rust 未迁），`compareBody: false` 只比状态码与头。

//! - `/review/start` 只比三条判定分支与组装好的 reviewer prompt（`expect.reviewPrompt`）：

//!   reviewer 子 Agent 的系统提示词由 task 运行时装配，不在这条路由的契约里。

//!

//! # 不稳定值的占位符（与录制脚本逐条一致）

//!

//! `<root>`（临时根，含 JSON 转义形态）、`<sessionFile>.jsonl`（派生会话文件名）、

//! `<uuid>`、`<id>`（会话条目 16 位十六进制 id 与学习日志 8 位 id）、`recovered-<id>`、

//! `<iso>`、`<date>`、`<stub>`（桩 provider 回环地址）。

//!

//! 全文件只有一个 `#[tokio::test]`：进程级 env（`MEOWCODE_PROVIDERS` / 学习开关 / 内置

//! 插件根）、插件运行态与 hooks sink 都是全局状态，逐用例切换必须串行。

use std::collections::BTreeMap;

use std::io::{Read, Write};

use std::net::{TcpListener, TcpStream};

use std::path::{Path, PathBuf};

use std::process::Command;

use std::sync::atomic::{AtomicBool, Ordering};

use std::sync::{Arc, Mutex, OnceLock};

use std::time::Duration;

use axum::body::Body;

use axum::http::{HeaderMap, HeaderName, Request, header};

use http_body_util::BodyExt;

use meow_core::tools::ToolCallInput;

use meow_server::config::Config;

use serde::Deserialize;

use serde_json::{Map, Value};

use tower::ServiceExt;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/batches");

// ---------------------------------------------------------------------------

// fixture 反序列化

// ---------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaseTable {
    token: String,

    root_placeholder: String,

    cases: Vec<Case>,

    tool_cases: Vec<ToolCase>,

    tool_definitions: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    name: String,

    #[serde(default)]
    env: BTreeMap<String, String>,

    #[serde(default)]
    tree: BTreeMap<String, String>,

    #[serde(default)]
    main_session: Option<SessionFixture>,

    #[serde(default)]
    side_session: Option<SessionFixture>,

    #[serde(default)]
    git_setup: Option<GitSetup>,

    #[serde(default)]
    stub: Option<StubFixture>,

    #[serde(default)]
    providers: bool,

    #[serde(default)]
    ignore_body_fields: Vec<String>,

    #[serde(default = "yes")]
    compare_body: bool,

    #[serde(default = "yes")]
    compare_tree: bool,

    #[serde(default)]
    compare_events: bool,

    #[serde(default)]
    review_prompt: bool,

    requests: Vec<RequestCase>,

    expect: Expect,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct SessionFixture {
    file: String,

    entries: Vec<Value>,

    #[serde(default)]
    active: bool,
}

#[derive(Deserialize)]
struct GitSetup {
    files: BTreeMap<String, String>,

    steps: Vec<Value>,
}

#[derive(Deserialize)]
struct StubFixture {
    replies: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RequestCase {
    method: String,

    path: String,

    #[serde(default)]
    query: Option<Map<String, Value>>,

    #[serde(default)]
    body: Option<Value>,

    #[serde(default)]
    raw_body: Option<String>,

    #[serde(default)]
    anonymous: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Expect {
    responses: Vec<ExpectedResponse>,

    outbound: Vec<Outbound>,

    #[serde(default)]
    events: Vec<String>,

    tree: BTreeMap<String, String>,

    #[serde(default)]
    review_prompt: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExpectedResponse {
    status: u16,

    content_type: Option<String>,

    cache_control: Option<String>,

    body_text: String,
}

#[derive(Deserialize)]
struct Outbound {
    path: String,

    body: String,
}

#[derive(Deserialize)]
struct ToolCase {
    name: String,

    tool: String,

    arguments: Value,

    expect: ToolExpect,
}

#[derive(Deserialize)]
struct ToolExpect {
    ok: bool,

    output: String,

    tree: BTreeMap<String, String>,
}

fn load_table() -> CaseTable {
    let path = Path::new(FIXTURES).join("cases.json");

    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-batches-contract.mjs record`",
            path.display()
        )
    });

    serde_json::from_str(&text).expect("cases.json must parse")
}

// ---------------------------------------------------------------------------

// 桩 provider：Node 录制时用的同一串 SSE 回包

// ---------------------------------------------------------------------------

struct StubProvider {
    url: String,

    captured: Arc<Mutex<Vec<(String, String)>>>,

    stop: Arc<AtomicBool>,
}

impl Drop for StubProvider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn start_stub(replies: Vec<String>) -> StubProvider {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind the stub provider");

    listener
        .set_nonblocking(true)
        .expect("stub provider nonblocking");

    let port = listener.local_addr().expect("stub address").port();

    let captured = Arc::new(Mutex::new(Vec::new()));

    let stop = Arc::new(AtomicBool::new(false));

    let replies = Arc::new(replies);

    let captured_worker = captured.clone();

    let stop_worker = stop.clone();

    std::thread::spawn(move || {
        while !stop_worker.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => {
                    let replies = replies.clone();

                    let captured = captured_worker.clone();

                    std::thread::spawn(move || serve_stub(stream, replies, captured));
                }

                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }

                Err(_) => return,
            }
        }
    });

    StubProvider {
        url: format!("http://127.0.0.1:{port}/v1"),

        captured,

        stop,
    }
}

fn serve_stub(
    mut stream: TcpStream,

    replies: Arc<Vec<String>>,

    captured: Arc<Mutex<Vec<(String, String)>>>,
) {
    let Some((head, body)) = read_http_request(&mut stream) else {
        return;
    };

    let path = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or_default()
        .to_owned();

    let index = {
        let mut captured = captured
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        captured.push((path, body));

        captured.len() - 1
    };

    let reply = replies
        .get(index.min(replies.len().saturating_sub(1)))
        .cloned()
        .unwrap_or_default();

    let header = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\nconnection: close\r\ncontent-length: {}\r\n\r\n",
        reply.len()
    );

    let _ = stream.write_all(header.as_bytes());

    let _ = stream.write_all(reply.as_bytes());

    let _ = stream.flush();
}

/// 读一个 HTTP/1.1 请求：返回（头，body）。只认 `content-length`（Node 与 reqwest 都发）。
fn read_http_request(stream: &mut TcpStream) -> Option<(String, String)> {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));

    let mut buffer = Vec::new();

    let mut chunk = [0u8; 8192];

    let head_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return None,

            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }

        if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break index;
        }
    };

    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();

    let length: usize = head
        .lines()
        .find_map(|line| {
            let lower = line.to_ascii_lowercase();

            lower
                .strip_prefix("content-length:")
                .and_then(|value| value.trim().parse().ok())
        })
        .unwrap_or(0);

    while buffer.len() < head_end + 4 + length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,

            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }

    let start = head_end + 4;

    let end = (start + length).min(buffer.len());

    Some((
        head,
        String::from_utf8_lossy(&buffer[start..end]).into_owned(),
    ))
}

// ---------------------------------------------------------------------------

// 环境 / 落盘

// ---------------------------------------------------------------------------

fn set_env(name: &str, value: Option<&str>) {
    // SAFETY: 本文件只有一个测试函数；进程级 env 没有并发写者（与 routes_batch2 同口径）。

    unsafe {
        match value {
            Some(value) => std::env::set_var(name, value),

            None => std::env::remove_var(name),
        }
    }
}

fn clear_process_env() {
    for name in [
        "MEOWCODE_LOG_DIR",
        "MEOWCODE_PLUGINS",
        "MEOWCODE_MEMORY",
        "MEOWCODE_AUX_PROVIDER_ID",
        "MEOWCODE_BUILTIN_SKILLS_DIR",
        "MEOWCODE_PROXY_MODE",
        "MEOWCODE_PROXY_URL",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
    ] {
        set_env(name, None);
    }
}

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-batches-{}-{}",
        name.replace(['.', '/'], "-"),
        std::process::id()
    ));

    let _ = std::fs::remove_dir_all(&root);

    std::fs::create_dir_all(&root).unwrap();

    root
}

fn substitute(text: &str, placeholder: &str, root: &Path) -> String {
    text.replace(placeholder, &root.to_string_lossy())
}

fn materialize_tree(root: &Path, tree: &BTreeMap<String, String>, placeholder: &str) {
    for (relative, content) in tree {
        let file = root.join(relative);

        std::fs::create_dir_all(file.parent().unwrap()).unwrap();

        std::fs::write(&file, substitute(content, placeholder, root)).unwrap();
    }
}

fn materialize_session(root: &Path, session: &SessionFixture, placeholder: &str) {
    let sessions_dir = root.join("sessions");

    let file = sessions_dir.join(&session.file);

    std::fs::create_dir_all(file.parent().unwrap()).unwrap();

    let workspace = format!("{placeholder}/workspace");

    let lines: Vec<String> = session
        .entries
        .iter()
        .map(|entry| {
            let mut value = entry.clone();

            if value.get("type").and_then(Value::as_str) == Some("session")
                && value.get("cwd").is_none()
                && let Value::Object(fields) = &mut value
            {
                fields.insert("cwd".to_owned(), Value::String(workspace.clone()));
            }

            if let Some(Value::String(cwd)) = value.get("cwd") {
                let replaced = substitute(cwd, placeholder, root);

                if let Value::Object(fields) = &mut value {
                    fields.insert("cwd".to_owned(), Value::String(replaced));
                }
            }

            serde_json::to_string(&value).unwrap()
        })
        .collect();

    std::fs::write(&file, format!("{}\n", lines.join("\n"))).unwrap();
}

fn write_state(root: &Path, main: Option<&SessionFixture>, side: Option<&SessionFixture>) {
    let mut state = Map::new();

    state.insert("version".to_owned(), Value::from(1));

    // JS 的 `path.join` 会把 `side/xxx.jsonl` 归一成平台分隔符；`PathBuf::join` 不会，
    // 直接拼会留下混合分隔符，状态文件与 Node 的记录就逐字节不同。
    let platform = |file: &str| file.replace('/', std::path::MAIN_SEPARATOR_STR);

    if let Some(main) = main.filter(|session| session.active) {
        state.insert(
            "lastSessionFile".to_owned(),
            Value::String(
                root.join("sessions")
                    .join(platform(&main.file))
                    .to_string_lossy()
                    .into_owned(),
            ),
        );
    }

    if let Some(side) = side.filter(|session| session.active) {
        state.insert(
            "sideLastSessionFile".to_owned(),
            Value::String(
                root.join("sessions")
                    .join(platform(&side.file))
                    .to_string_lossy()
                    .into_owned(),
            ),
        );
    }

    if state.len() == 1 {
        return;
    }

    state.insert(
        "updatedAt".to_owned(),
        Value::String("2026-01-01T00:00:00.000Z".to_owned()),
    );

    let sessions_dir = root.join("sessions");

    std::fs::create_dir_all(&sessions_dir).unwrap();

    std::fs::write(
        sessions_dir.join("state.json"),
        Value::Object(state).to_string(),
    )
    .unwrap();
}

fn run_git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(args)
        .current_dir(repo)
        .env("GIT_AUTHOR_NAME", "MeowCode")
        .env("GIT_AUTHOR_EMAIL", "contract@meowcode.invalid")
        .env("GIT_COMMITTER_NAME", "MeowCode")
        .env("GIT_COMMITTER_EMAIL", "contract@meowcode.invalid")
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .unwrap_or_else(|error| panic!("git {args:?} failed to start: {error}"));

    assert!(status.success(), "git {args:?} exited with {status}");
}

fn materialize_git(root: &Path, setup: &GitSetup, placeholder: &str) {
    materialize_tree(root, &setup.files, placeholder);

    let repo = root.join("workspace");

    for step in &setup.steps {
        match step {
            Value::String(name) if name == "init" => run_git(&repo, &["init", "-q", "-b", "main"]),

            Value::String(name) if name == "add-all" => run_git(&repo, &["add", "-A"]),

            Value::String(name) if name == "commit" => {
                run_git(&repo, &["commit", "-q", "-m", "init"])
            }

            Value::Object(fields) => {
                if let (Some(Value::String(relative)), Some(Value::String(content))) =
                    (fields.get("write"), fields.get("content"))
                {
                    let file = root.join(relative);

                    std::fs::create_dir_all(file.parent().unwrap()).unwrap();

                    std::fs::write(&file, content).unwrap();
                } else if let Some(Value::Array(args)) = fields.get("git") {
                    let args: Vec<String> = args
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect();

                    let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();

                    run_git(&repo, &borrowed);
                }
            }

            other => panic!("unsupported git step: {other}"),
        }
    }
}

// ---------------------------------------------------------------------------

// 归一化（与录制脚本的 `normalizeText` 顺序逐条一致）

// ---------------------------------------------------------------------------

fn normalize_text(text: &str, root: &Path) -> String {
    let root_text = root.to_string_lossy();

    let quoted = serde_json::to_string(root_text.as_ref()).unwrap_or_default();

    let escaped = quoted.trim_matches('"');

    let mut out = text
        .replace(escaped, "<root>")
        .replace(root_text.as_ref(), "<root>");

    out = replace_session_files(&out);

    out = replace_uuids(&out);

    out = replace_entry_ids(&out);

    out = replace_recovered_ids(&out);

    out = replace_iso_datetimes(&out);

    out = replace_dates(&out);

    out = replace_stub_urls(&out);

    collapse_session_files(&out)
}

fn is_digits(bytes: &[u8], start: usize, count: usize) -> bool {
    bytes
        .get(start..start + count)
        .is_some_and(|slice| slice.iter().all(u8::is_ascii_digit))
}

fn is_lower_hex(bytes: &[u8], start: usize, count: usize) -> bool {
    bytes.get(start..start + count).is_some_and(|slice| {
        slice
            .iter()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(byte))
    })
}

fn collapse_session_files(text: &str) -> String {
    let mut out = text.to_owned();
    let mut limit = out.len();
    while let Some(dot) = out[..limit].rfind(".jsonl") {
        let bytes = out.as_bytes();
        let mut start = dot;
        while start > 0 {
            let byte = bytes[start - 1];
            if matches!(byte, 92 | 47 | 34 | 13 | 10) {
                break;
            }
            start -= 1;
        }
        if start == dot {
            break;
        }
        let near_sessions = out[..start]
            .rfind("sessions")
            .is_some_and(|pos| out[..start].len() - pos <= 400);
        if near_sessions {
            out.replace_range(start..dot, "<sessionFile>");
        }
        limit = start;
    }
    out
}

fn replace_session_files(text: &str) -> String {
    let bytes = text.as_bytes();

    let mut out = String::with_capacity(text.len());

    let mut index = 0;

    while index < bytes.len() {
        // `YYYY-MM-DDTHH-MM-SS-mmmZ_` 后跟不含引号/反斜杠/换行的文件名，直到 `.jsonl`

        let stamp = index + 25 <= bytes.len()
            && is_digits(bytes, index, 4)
            && bytes[index + 4] == b'-'
            && is_digits(bytes, index + 5, 2)
            && bytes[index + 7] == b'-'
            && is_digits(bytes, index + 8, 2)
            && bytes[index + 10] == b'T'
            && is_digits(bytes, index + 11, 2)
            && bytes[index + 13] == b'-'
            && is_digits(bytes, index + 14, 2)
            && bytes[index + 16] == b'-'
            && is_digits(bytes, index + 17, 2)
            && bytes[index + 19] == b'-'
            && is_digits(bytes, index + 20, 3)
            && bytes[index + 23] == b'Z'
            && bytes[index + 24] == b'_';

        if stamp {
            let mut end = index + 25;

            while end < bytes.len()
                && !matches!(
                    bytes[end],
                    b'"' | b'\\' | b'\r' | b'\n' | b'*' | b'?' | b'<' | b'>' | b'|'
                )
            {
                end += 1;
            }

            if bytes.get(end..end + 6) == Some(b".jsonl") {
                out.push_str("<sessionFile>.jsonl");

                index = end + 6;

                continue;
            }
        }

        let ch = text[index..].chars().next().unwrap();

        out.push(ch);

        index += ch.len_utf8();
    }

    out
}

fn replace_uuids(text: &str) -> String {
    let bytes = text.as_bytes();

    let mut out = String::with_capacity(text.len());

    let mut index = 0;

    while index < bytes.len() {
        if index + 36 <= bytes.len()
            && is_lower_hex(bytes, index, 8)
            && bytes[index + 8] == b'-'
            && is_lower_hex(bytes, index + 9, 4)
            && bytes[index + 13] == b'-'
            && is_lower_hex(bytes, index + 14, 4)
            && bytes[index + 18] == b'-'
            && is_lower_hex(bytes, index + 19, 4)
            && bytes[index + 23] == b'-'
            && is_lower_hex(bytes, index + 24, 12)
        {
            out.push_str("<uuid>");

            index += 36;

            continue;
        }

        let ch = text[index..].chars().next().unwrap();

        out.push(ch);

        index += ch.len_utf8();
    }

    out
}

/// `"id":"0123456789abcdef"` / `"parentId":"…"` → `"<id>"`；学习日志的 8 位 id 同理。
fn replace_entry_ids(text: &str) -> String {
    let bytes = text.as_bytes();

    let mut out = String::with_capacity(text.len());

    let mut index = 0;

    while index < bytes.len() {
        let mut matched = false;

        for prefix in ["\"parentId\":\"", "\"id\":\""] {
            if !text[index..].starts_with(prefix) {
                continue;
            }

            let value_start = index + prefix.len();

            let mut length = 0;

            while is_lower_hex(bytes, value_start + length, 1) {
                length += 1;
            }

            let width = if prefix == "\"parentId\":\"" {
                16
            } else {
                match length {
                    16 => 16,

                    8 => 8,

                    _ => 0,
                }
            };

            if width != 0 && length == width && bytes.get(value_start + width) == Some(&b'"') {
                out.push_str(prefix.trim_end_matches('"'));

                out.push_str("\"<id>\"");

                // prefix 里已经包含开头引号与键名，补上键值

                index = value_start + width + 1;

                matched = true;

                break;
            }
        }

        if matched {
            continue;
        }

        let ch = text[index..].chars().next().unwrap();

        out.push(ch);

        index += ch.len_utf8();
    }

    out
}

fn replace_recovered_ids(text: &str) -> String {
    let bytes = text.as_bytes();

    let mut out = String::with_capacity(text.len());

    let mut index = 0;

    while index < bytes.len() {
        if text[index..].starts_with("recovered-") && is_lower_hex(bytes, index + 10, 8) {
            out.push_str("recovered-<id>");

            index += 18;

            continue;
        }

        let ch = text[index..].chars().next().unwrap();

        out.push(ch);

        index += ch.len_utf8();
    }

    out
}

fn replace_iso_datetimes(text: &str) -> String {
    let bytes = text.as_bytes();

    let mut out = String::with_capacity(text.len());

    let mut index = 0;

    while index < bytes.len() {
        if index + 24 <= bytes.len()
            && is_digits(bytes, index, 4)
            && bytes[index + 4] == b'-'
            && is_digits(bytes, index + 5, 2)
            && bytes[index + 7] == b'-'
            && is_digits(bytes, index + 8, 2)
            && bytes[index + 10] == b'T'
            && is_digits(bytes, index + 11, 2)
            && bytes[index + 13] == b':'
            && is_digits(bytes, index + 14, 2)
            && bytes[index + 16] == b':'
            && is_digits(bytes, index + 17, 2)
            && bytes[index + 19] == b'.'
            && is_digits(bytes, index + 20, 3)
            && bytes[index + 23] == b'Z'
        {
            out.push_str("<iso>");

            index += 24;

            continue;
        }

        let ch = text[index..].chars().next().unwrap();

        out.push(ch);

        index += ch.len_utf8();
    }

    out
}

fn replace_dates(text: &str) -> String {
    let bytes = text.as_bytes();

    let mut out = String::with_capacity(text.len());

    let mut index = 0;

    while index < bytes.len() {
        if index + 10 <= bytes.len()
            && is_digits(bytes, index, 4)
            && bytes[index + 4] == b'-'
            && is_digits(bytes, index + 5, 2)
            && bytes[index + 7] == b'-'
            && is_digits(bytes, index + 8, 2)
        {
            out.push_str("<date>");

            index += 10;

            continue;
        }

        let ch = text[index..].chars().next().unwrap();

        out.push(ch);

        index += ch.len_utf8();
    }

    out
}

fn replace_stub_urls(text: &str) -> String {
    let needle = "http://127.0.0.1:";

    let mut out = String::with_capacity(text.len());

    let mut rest = text;

    while let Some(position) = rest.find(needle) {
        out.push_str(&rest[..position]);

        let after = &rest[position + needle.len()..];

        let digits = after.chars().take_while(char::is_ascii_digit).count();

        if digits > 0 && after[digits..].starts_with("/v1") {
            out.push_str("<stub>");

            rest = &after[digits + 3..];
        } else {
            out.push_str(needle);

            rest = after;
        }
    }

    out.push_str(rest);

    out
}

// ---------------------------------------------------------------------------

// 读树 / 响应比较

// ---------------------------------------------------------------------------

fn ignored_tree_path(relative: &str) -> bool {
    if relative.starts_with("logs/")
        || relative.starts_with(".git/")
        || relative.contains("/.git/")
        || relative.contains("/tool-output/")
        || relative.starts_with("sessions/assets/")
    {
        return true;
    }

    if let Some(rest) = relative.strip_prefix("sessions/") {
        let name = rest.rsplit('/').next().unwrap_or(rest);

        if name == "index.json" {
            return true;
        }
    }

    false
}

fn read_tree(root: &Path, _placeholder: &str) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();

    walk_tree(root, "", &mut out);

    out.into_iter()
        .map(|(key, content)| {
            let content = if key.ends_with(".jsonl") {
                content
                    .split('\n')
                    .filter(|line| !line.starts_with("{\"type\":\"usage\""))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                content
            };

            (normalize_text(&key, root), normalize_text(&content, root))
        })
        .collect()
}

fn walk_tree(dir: &Path, prefix: &str, out: &mut BTreeMap<String, String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    for entry in entries.filter_map(Result::ok) {
        let relative = if prefix.is_empty() {
            entry.file_name().to_string_lossy().into_owned()
        } else {
            format!("{prefix}/{}", entry.file_name().to_string_lossy())
        };

        if ignored_tree_path(&relative) {
            continue;
        }

        let path = entry.path();

        if path.is_dir() {
            walk_tree(&path, &relative, out);
        } else {
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };

            let content = if bytes.contains(&0) {
                format!("<binary {} bytes>", bytes.len())
            } else {
                String::from_utf8_lossy(&bytes).into_owned()
            };

            out.insert(relative, content);
        }
    }
}

fn ignore_fields(text: &str, fields: &[String]) -> String {
    let mut out = text.to_owned();

    for field in fields {
        out = strip_json_field(&out, field, true);
    }

    out
}

/// 把 `"field":{...}` / `"field":value` 换成 `"field":<ignored>`（与录制脚本的两条正则等价）。
fn strip_json_field(text: &str, field: &str, object_value: bool) -> String {
    let needle = format!("\"{field}\":");

    let mut out = String::with_capacity(text.len());

    let mut rest = text;

    while let Some(position) = rest.find(&needle) {
        out.push_str(&rest[..position]);

        out.push_str(&needle);

        out.push_str("<ignored>");

        let after = &rest[position + needle.len()..];

        let mut depth = 0usize;

        let mut consumed = 0usize;

        if object_value && after.starts_with('{') {
            for (index, ch) in after.char_indices() {
                match ch {
                    '{' => depth += 1,

                    '}' => {
                        depth -= 1;

                        if depth == 0 {
                            consumed = index + 1;

                            break;
                        }
                    }

                    _ => {}
                }
            }
        } else {
            consumed = after.find([',', '}']).unwrap_or(after.len());
        }

        rest = &after[consumed..];
    }

    out.push_str(rest);

    out
}

fn assert_text(name: &str, label: &str, expected: &str, actual: &str) {
    if expected == actual {
        return;
    }

    let expected_bytes = expected.as_bytes();

    let actual_bytes = actual.as_bytes();

    let shared = expected_bytes.len().min(actual_bytes.len());

    let offset = expected_bytes
        .iter()
        .zip(actual_bytes)
        .position(|(left, right)| left != right)
        .unwrap_or(shared);

    let window = |bytes: &[u8]| {
        let start = offset.saturating_sub(80);

        let end = (offset + 80).min(bytes.len());

        String::from_utf8_lossy(&bytes[start..end]).into_owned()
    };

    panic!(
        "{name}: {label} differs at byte {offset} (expected {} bytes, got {})\n  expected …{}…\n  actual   …{}…",
        expected_bytes.len(),
        actual_bytes.len(),
        window(expected_bytes),
        window(actual_bytes),
    );
}

fn assert_headers(name: &str, headers: &HeaderMap, expected: &ExpectedResponse) {
    let check = |label: &str, key: HeaderName, want: Option<&str>| match want {
        Some(want) => {
            let actual = headers
                .get(&key)
                .unwrap_or_else(|| panic!("{name}: missing {label}"))
                .to_str()
                .unwrap();

            assert_eq!(actual, want, "{name}: {label}");
        }

        None => assert!(headers.get(&key).is_none(), "{name}: unexpected {label}"),
    };

    check(
        "content-type",
        header::CONTENT_TYPE,
        expected.content_type.as_deref(),
    );

    check(
        "cache-control",
        header::CACHE_CONTROL,
        expected.cache_control.as_deref(),
    );
}

fn assert_tree(name: &str, expected: &BTreeMap<String, String>, actual: &BTreeMap<String, String>) {
    let keys: Vec<&String> = expected.keys().chain(actual.keys()).collect();

    let mut seen = std::collections::BTreeSet::new();

    for key in keys {
        if !seen.insert(key) {
            continue;
        }

        match (expected.get(key), actual.get(key)) {
            (Some(want), Some(got)) if want == got => {}

            (want, got) => panic!(
                "{name}: tree {key} differs\n  expected {}\n  actual   {}",
                want.map(|text| format!("{text:?}"))
                    .unwrap_or_else(|| "<missing>".to_owned()),
                got.map(|text| format!("{text:?}"))
                    .unwrap_or_else(|| "<missing>".to_owned()),
            ),
        }
    }
}

// ---------------------------------------------------------------------------

// hooks sink / EventHub 事件类型

// ---------------------------------------------------------------------------

fn hook_kinds() -> &'static Mutex<Vec<String>> {
    static KINDS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

    KINDS.get_or_init(|| Mutex::new(Vec::new()))
}

fn install_hook_sink() {
    meow_server::hooks::set_sink(|line| {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return;
        };

        if let Some(kind) = value.get("kind").and_then(Value::as_str) {
            hook_kinds()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(kind.to_owned());
        }
    });
}

fn drain_hook_kinds() -> Vec<String> {
    let mut kinds = hook_kinds()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());

    std::mem::take(&mut *kinds)
}

fn event_types_from_frames(frames: &[String]) -> Vec<String> {
    frames
        .iter()
        .filter_map(|frame| {
            frame.lines().find_map(|line| {
                line.strip_prefix("data:")
                    .and_then(|data| serde_json::from_str::<Value>(data.trim()).ok())
                    .and_then(|value| value.get("type").and_then(Value::as_str).map(str::to_owned))
            })
        })
        .collect()
}

// ---------------------------------------------------------------------------

// 用例执行

// ---------------------------------------------------------------------------

fn case_env(root: &Path, case: &Case, stub_url: Option<&str>) {
    clear_process_env();

    set_env("MEOWCODE_HOME_DIR", Some(&root.to_string_lossy()));

    set_env(
        "MEOWCODE_WORKSPACE",
        Some(&root.join("workspace").to_string_lossy()),
    );

    set_env(
        "MEOWCODE_BUILTIN_PLUGINS_DIR",
        Some(&root.join("builtin-plugins").to_string_lossy()),
    );

    for (key, value) in &case.env {
        set_env(key, Some(value));
    }

    set_env(
        "MEOWCODE_SELF_LEARNING",
        Some(
            case.env
                .get("MEOWCODE_SELF_LEARNING")
                .map(String::as_str)
                .unwrap_or("0"),
        ),
    );

    let base_url = match stub_url {
        Some(url) => url.to_owned(),

        None if case.providers => "http://127.0.0.1:9/v1".to_owned(),

        None => String::new(),
    };

    if base_url.is_empty() {
        set_env("MEOWCODE_PROVIDERS", Some("[]"));

        set_env("MEOWCODE_PROVIDER_ID", Some(""));
    } else {
        set_env(
            "MEOWCODE_PROVIDERS",
            Some(
                &serde_json::json!([{

                    "id": "stub",

                    "name": "Stub",

                    "protocol": "openai-chat-completions",

                    "baseUrl": base_url,

                    "model": "stub-model",

                    "contextWindow": 200000,

                    "maxTokens": 8192,

                    "inputModalities": ["text", "image"],

                    "enabled": true

                }])
                .to_string(),
            ),
        );

        set_env("MEOWCODE_PROVIDER_ID", Some("stub"));
    }

    meow_server::runtime_settings::RuntimeSettings::reseed_from_env();
}

fn form_urlencode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());

    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                out.push(*byte as char);
            }

            b' ' => out.push('+'),

            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }

    out
}

fn request_uri(case: &Case, request: &RequestCase, placeholder: &str, root: &Path) -> String {
    let Some(query) = &request.query else {
        return request.path.clone();
    };

    let mut pairs = Vec::new();

    for (key, value) in query {
        let Value::String(value) = value else {
            panic!("{}: query values must be strings", case.name);
        };

        let value = substitute(value, placeholder, root);

        pairs.push(format!(
            "{}={}",
            form_urlencode_component(key),
            form_urlencode_component(&value)
        ));
    }

    if pairs.is_empty() {
        request.path.clone()
    } else {
        format!("{}?{}", request.path, pairs.join("&"))
    }
}

fn substitute_value(value: &Value, placeholder: &str, root: &Path) -> Value {
    match value {
        Value::String(text) => Value::String(substitute(text, placeholder, root)),

        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| substitute_value(item, placeholder, root))
                .collect(),
        ),

        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, item)| {
                    (
                        substitute(key, placeholder, root),
                        substitute_value(item, placeholder, root),
                    )
                })
                .collect(),
        ),

        other => other.clone(),
    }
}

struct Recorded {
    status: u16,

    headers: HeaderMap,

    body: String,
}

async fn call(
    app: axum::Router,

    request: &RequestCase,

    table: &CaseTable,

    case: &Case,

    root: &Path,
) -> Recorded {
    let uri = request_uri(case, request, &table.root_placeholder, root);

    let mut builder = Request::builder().method(request.method.as_str()).uri(&uri);

    if !request.anonymous {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {}", table.token));
    }

    let body = if let Some(raw) = &request.raw_body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");

        Body::from(substitute(raw, &table.root_placeholder, root))
    } else if let Some(value) = &request.body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");

        Body::from(
            serde_json::to_vec(&substitute_value(value, &table.root_placeholder, root)).unwrap(),
        )
    } else {
        Body::empty()
    };

    let response = app.oneshot(builder.body(body).unwrap()).await.unwrap();

    let status = response.status().as_u16();

    let headers = response.headers().clone();

    let bytes = response.into_body().collect().await.unwrap().to_bytes();

    Recorded {
        status,

        headers,

        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

fn extract_review_prompt(captured: &[(String, String)]) -> Option<String> {
    for (_, body) in captured {
        let Ok(parsed) = serde_json::from_str::<Value>(body) else {
            continue;
        };

        for message in parsed
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if message.get("role").and_then(Value::as_str) == Some("user")
                && let Some(content) = message.get("content").and_then(Value::as_str)
                && content.contains("Review the uncommitted changes below.")
            {
                return Some(content.to_owned());
            }
        }
    }

    None
}

async fn run_case(table: &CaseTable, case: &Case) {
    let root = temp_root(&case.name);

    let placeholder = table.root_placeholder.as_str();

    materialize_tree(&root, &case.tree, placeholder);

    if let Some(session) = &case.main_session {
        materialize_session(&root, session, placeholder);
    }

    if let Some(session) = &case.side_session {
        materialize_session(&root, session, placeholder);
    }

    write_state(
        &root,
        case.main_session.as_ref(),
        case.side_session.as_ref(),
    );

    if let Some(setup) = &case.git_setup {
        materialize_git(&root, setup, placeholder);
    }

    let stub = case
        .stub
        .as_ref()
        .map(|stub| start_stub(stub.replies.clone()));

    case_env(&root, case, stub.as_ref().map(|stub| stub.url.as_str()));

    let app = meow_server::build(&Config {
        token: table.token.clone(),

        port: 0,

        sessions_dir: root.join("sessions"),

        version: "1.7.0".to_owned(),

        workspace: root.join("workspace"),

        home_dir: root.clone(),
    });

    let mut subscription = app.state.inner.events.subscribe();

    let _ = drain_hook_kinds();

    let mut responses = Vec::new();

    for request in &case.requests {
        responses.push(call(app.router.clone(), request, table, case, &root).await);
    }

    for (index, want) in case.expect.responses.iter().enumerate() {
        let Some(recorded) = responses.get(index) else {
            panic!("{}: response[{index}] missing", case.name);
        };

        assert_eq!(
            recorded.status, want.status,
            "{}: response[{index}] status",
            case.name
        );

        assert_headers(&case.name, &recorded.headers, want);

        if case.compare_body {
            let actual = normalize_text(&recorded.body, &root);

            let actual = ignore_fields(&actual, &case.ignore_body_fields);

            assert_text(
                &case.name,
                &format!("response[{index}] body"),
                &want.body_text,
                &actual,
            );
        }
    }

    assert_eq!(
        responses.len(),
        case.expect.responses.len(),
        "{}: response count",
        case.name
    );

    let captured = stub
        .as_ref()
        .map(|stub| {
            stub.captured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        })
        .unwrap_or_default();

    let outbound: Vec<Outbound> = captured
        .iter()
        .map(|(path, body)| Outbound {
            path: path.clone(),

            body: normalize_text(body, &root),
        })
        .collect();

    assert_eq!(
        outbound.len(),
        case.expect.outbound.len(),
        "{}: outbound count",
        case.name
    );

    for (index, (actual, want)) in outbound.iter().zip(case.expect.outbound.iter()).enumerate() {
        assert_eq!(
            actual.path, want.path,
            "{}: outbound[{index}] path",
            case.name
        );

        assert_text(
            &case.name,
            &format!("outbound[{index}] body"),
            &want.body,
            &actual.body,
        );
    }

    if case.review_prompt {
        let actual = extract_review_prompt(&captured)
            .map(|prompt| normalize_text(&prompt, &root))
            .unwrap_or_default();

        assert_text(
            &case.name,
            "review prompt",
            case.expect.review_prompt.as_deref().unwrap_or_default(),
            &actual,
        );
    }

    if case.compare_tree {
        let actual = read_tree(&root, &table.root_placeholder);

        assert_tree(&case.name, &case.expect.tree, &actual);
    }

    if case.compare_events {
        let mut frames = Vec::new();

        while let Ok(frame) = subscription.receiver.try_recv() {
            frames.push(frame.to_string());
        }

        let mut actual = drain_hook_kinds();

        actual.extend(event_types_from_frames(&frames));

        assert_eq!(
            actual, case.expect.events,
            "{}: write-route events",
            case.name
        );
    }

    drop(subscription);

    drop(stub);

    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------

// 插件创作三件套

// ---------------------------------------------------------------------------

fn run_tool_case(table: &CaseTable, tool_case: &ToolCase) {
    let root = temp_root(&format!("tool-{}", tool_case.name));

    std::fs::create_dir_all(root.join("workspace")).unwrap();

    let tools = meow_server::tool_authoring::AuthoringTools::new(root.join("workspace"), &root);

    let call = ToolCallInput {
        id: "call-1".to_owned(),

        name: tool_case.tool.clone(),

        arguments: serde_json::to_string(&tool_case.arguments).unwrap(),
    };

    let outcome = tools
        .execute(&call)
        .unwrap_or_else(|| panic!("{}: {} is not handled", tool_case.name, tool_case.tool));

    assert_eq!(outcome.ok, tool_case.expect.ok, "{}: ok", tool_case.name);

    assert_text(
        &tool_case.name,
        "tool output",
        &tool_case.expect.output,
        &normalize_text(&outcome.output, &root),
    );

    let actual = read_tree(&root, &table.root_placeholder);

    assert_tree(&tool_case.name, &tool_case.expect.tree, &actual);

    let _ = std::fs::remove_dir_all(&root);
}

fn assert_tool_definitions(table: &CaseTable) {
    let definitions = meow_server::tool_authoring::definitions();

    for (name, expected) in &table.tool_definitions {
        let definition = definitions
            .iter()
            .find(|value| {
                value
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .is_some_and(|candidate| candidate == name)
            })
            .unwrap_or_else(|| panic!("tool_authoring::definitions() is missing {name}"));

        // Node 的 GET /session/tools 只回 function 段（server.ts:1451）。
        let actual =
            serde_json::to_string(definition.get("function").unwrap_or(definition)).unwrap();

        assert_text(name, "tool definition", expected, &actual);
    }
}

#[tokio::test]
async fn batches_match_the_node_recording_byte_for_byte() {
    let table = load_table();

    assert!(!table.cases.is_empty(), "cases.json has no cases");

    install_hook_sink();

    clear_process_env();

    meow_server::runtime_settings::RuntimeSettings::reseed_from_env();

    for case in &table.cases {
        run_case(&table, case).await;
    }

    for tool_case in &table.tool_cases {
        run_tool_case(&table, tool_case);
    }

    assert_tool_definitions(&table);
}
