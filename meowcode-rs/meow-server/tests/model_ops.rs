//! 一次性模型调用族的路由契约（↔ `src/server/server.ts:3198` / `4588` / `4899`）。
//!
//! 期望值不是手写的：用真实 Node 函数（`prompt-polish.js` 的 `polishPrompt`、
//! `runtime.suggestNextPrompt`、`runtime.consolidateLearning`）配同一个桩 provider
//! 录下出站请求体，再原样贴在这里。Rust 路由必须发出逐字节相同的 body。
//!
//! 唯一的时间量是整理提示词里的「Today's date」：录制日是 2026-12-11，运行时取当天
//! 日期，所以比对前只把日期那 10 个字符换回录制值（其余逐字节比）。
//!
//! 会话消息与 Node 侧逐条相同（含一条工具调用 + 工具结果，覆盖 `serializeMessages`）。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use meow_server::routes_model_ops::{consolidation_messages, outbound_body, polish_messages};
use meow_server::turn_host::HostSession;
use meow_session::json::JsValue;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "model-ops-contract-token";
const RECORDED_TODAY: &str = "2026-12-11";

/// `runtime.consolidateLearning` 首档的完整出站 body（Node 录制）。
const EXPECTED_LEARNING: &str = "{\"model\":\"m\",\"messages\":[{\"role\":\"system\",\"content\":\"You are MeowCode's session consolidation pass. A whole finished session is below.\\nYour job is NOT to discover new things — the per-turn pass already did that. Your job is to\\nmerge, prune, and promote.\\n\\nOutput schema — a JSON array of objects:\\n[\\n  {\\\"op\\\":\\\"profile\\\",\\\"scope\\\":\\\"user\\\"|\\\"project\\\",\\\"dimension\\\":\\\"communication\\\"|\\\"rigor\\\"|\\\"autonomy\\\"|\\\"coding_style\\\"|\\\"toolchain\\\"|\\\"domain\\\",\\\"statement\\\":\\\"one sentence, self-contained\\\",\\\"userStated\\\":true|false},\\n  {\\\"op\\\":\\\"guideline\\\",\\\"scope\\\":\\\"...\\\",\\\"id\\\":\\\"optional existing id\\\",\\\"text\\\":\\\"the rule, <=300 chars\\\",\\\"trigger\\\":{\\\"command\\\"|\\\"error\\\"|\\\"keyword\\\"|\\\"regex\\\"|\\\"filePattern\\\":\\\"one or more\\\"}},\\n  {\\\"op\\\":\\\"skill\\\",\\\"scope\\\":\\\"...\\\",\\\"name\\\":\\\"kebab-case\\\",\\\"description\\\":\\\"when to use it, in the user's own words\\\",\\\"content\\\":\\\"SKILL.md body with ## When / ## Commands\\\",\\\"replaces\\\":\\\"optional existing skill name\\\"},\\n  {\\\"op\\\":\\\"proposal\\\",\\\"scope\\\":\\\"...\\\",\\\"name\\\":\\\"kebab-case\\\",\\\"content\\\":\\\"a workflow change the user might want\\\"}\\n]\\n\\nHard rules:\\n1. Only these ops: \\\"profile\\\" | \\\"guideline\\\" | \\\"skill\\\" | \\\"proposal\\\". Never emit code, tool\\n   definitions, hooks, or configuration files.\\n2. NEVER mention or modify: update_plan, ask_user, spawn_agent, approvalMode, approval_required,\\n   harness.json, workflow.json, settings.json, providers.json, mcp.json, MEOWCODE_* env vars,\\n   verification gates, receipts, or anything that skips/bypasses verification.\\n   Violating this rejects the whole item.\\n3. CHECK THE EXISTING LISTS FIRST. If an item already covers this signal, UPDATE IT IN PLACE\\n   using its exact name/id. Never create a near-duplicate under a variant name.\\n4. A concrete reusable procedure (commands, flags, script order) MUST be a \\\"skill\\\".\\n   A \\\"guideline\\\" is only for repo-wide conventions or tool restrictions, and MUST carry a\\n   trigger. Never emit both a skill and a guideline for the same task.\\n5. Skills are at capacity when the count reaches the cap. To add one at capacity you MUST set\\n   \\\"replaces\\\" to an existing skill name that is still tentative and has not helped yet.\\n6. Copy commands EXACTLY as they succeeded, every flag included. Never write placeholders like\\n   \\\"[ran command]\\\". If you cannot reproduce the exact command, emit nothing for it.\\n7. No secrets, no file contents, nothing AGENTS.md or git history already records.\\n8. Return [] when nothing generalizes. Do not invent items to justify the call.\\n\\nConsolidation duties:\\n- Merge near-duplicate guidelines into one canonical item, keeping the sharper wording.\\n- Distill at most 2 skills, and only from procedures that actually succeeded more than once.\\n- Mark a trait or guideline that this session contradicted as retired by re-emitting it with\\n  the same id/statement and noting the contradiction in the reason. Do not invent replacements.\\n- Emit at most 1 proposal.\\n- Do not repeat what the per-turn pass already stored.\"},{\"role\":\"user\",\"content\":\"Today's date: 2026-12-11\\n\\nExisting profile traits: none yet.\\n\\nExisting guidelines: none yet.\\n\\nExisting learned skills: none yet (0/20).\\n\\nConversation:\\n\\nUSER: fix the parser bug\\n\\nASSISTANT: Let me look.\\n- called read_file({\\\"path\\\":\\\"src/parser.ts\\\"})\\n\\n- result(read_file): export const parse = () => {};\\n\\nASSISTANT: Fixed the parser bug.\\n\\nUSER: thanks, now add a regression test for the unicode path\\n\\nASSISTANT: Added the regression test.\"}],\"tools\":[],\"stream\":true,\"parallel_tool_calls\":true,\"stream_options\":{\"include_usage\":true},\"max_tokens\":2500}";

/// 同一会话的重试档（8,000 预算 + 追加系统提示词）。
const EXPECTED_LEARNING_RETRY: &str = "{\"model\":\"m\",\"messages\":[{\"role\":\"system\",\"content\":\"You are MeowCode's session consolidation pass. A whole finished session is below.\\nYour job is NOT to discover new things — the per-turn pass already did that. Your job is to\\nmerge, prune, and promote.\\n\\nOutput schema — a JSON array of objects:\\n[\\n  {\\\"op\\\":\\\"profile\\\",\\\"scope\\\":\\\"user\\\"|\\\"project\\\",\\\"dimension\\\":\\\"communication\\\"|\\\"rigor\\\"|\\\"autonomy\\\"|\\\"coding_style\\\"|\\\"toolchain\\\"|\\\"domain\\\",\\\"statement\\\":\\\"one sentence, self-contained\\\",\\\"userStated\\\":true|false},\\n  {\\\"op\\\":\\\"guideline\\\",\\\"scope\\\":\\\"...\\\",\\\"id\\\":\\\"optional existing id\\\",\\\"text\\\":\\\"the rule, <=300 chars\\\",\\\"trigger\\\":{\\\"command\\\"|\\\"error\\\"|\\\"keyword\\\"|\\\"regex\\\"|\\\"filePattern\\\":\\\"one or more\\\"}},\\n  {\\\"op\\\":\\\"skill\\\",\\\"scope\\\":\\\"...\\\",\\\"name\\\":\\\"kebab-case\\\",\\\"description\\\":\\\"when to use it, in the user's own words\\\",\\\"content\\\":\\\"SKILL.md body with ## When / ## Commands\\\",\\\"replaces\\\":\\\"optional existing skill name\\\"},\\n  {\\\"op\\\":\\\"proposal\\\",\\\"scope\\\":\\\"...\\\",\\\"name\\\":\\\"kebab-case\\\",\\\"content\\\":\\\"a workflow change the user might want\\\"}\\n]\\n\\nHard rules:\\n1. Only these ops: \\\"profile\\\" | \\\"guideline\\\" | \\\"skill\\\" | \\\"proposal\\\". Never emit code, tool\\n   definitions, hooks, or configuration files.\\n2. NEVER mention or modify: update_plan, ask_user, spawn_agent, approvalMode, approval_required,\\n   harness.json, workflow.json, settings.json, providers.json, mcp.json, MEOWCODE_* env vars,\\n   verification gates, receipts, or anything that skips/bypasses verification.\\n   Violating this rejects the whole item.\\n3. CHECK THE EXISTING LISTS FIRST. If an item already covers this signal, UPDATE IT IN PLACE\\n   using its exact name/id. Never create a near-duplicate under a variant name.\\n4. A concrete reusable procedure (commands, flags, script order) MUST be a \\\"skill\\\".\\n   A \\\"guideline\\\" is only for repo-wide conventions or tool restrictions, and MUST carry a\\n   trigger. Never emit both a skill and a guideline for the same task.\\n5. Skills are at capacity when the count reaches the cap. To add one at capacity you MUST set\\n   \\\"replaces\\\" to an existing skill name that is still tentative and has not helped yet.\\n6. Copy commands EXACTLY as they succeeded, every flag included. Never write placeholders like\\n   \\\"[ran command]\\\". If you cannot reproduce the exact command, emit nothing for it.\\n7. No secrets, no file contents, nothing AGENTS.md or git history already records.\\n8. Return [] when nothing generalizes. Do not invent items to justify the call.\\n\\nConsolidation duties:\\n- Merge near-duplicate guidelines into one canonical item, keeping the sharper wording.\\n- Distill at most 2 skills, and only from procedures that actually succeeded more than once.\\n- Mark a trait or guideline that this session contradicted as retired by re-emitting it with\\n  the same id/statement and noting the contradiction in the reason. Do not invent replacements.\\n- Emit at most 1 proposal.\\n- Do not repeat what the per-turn pass already stored.\"},{\"role\":\"user\",\"content\":\"Today's date: 2026-12-11\\n\\nExisting profile traits: none yet.\\n\\nExisting guidelines: none yet.\\n\\nExisting learned skills: none yet (0/20).\\n\\nConversation:\\n\\nUSER: fix the parser bug\\n\\nASSISTANT: Let me look.\\n- called read_file({\\\"path\\\":\\\"src/parser.ts\\\"})\\n\\n- result(read_file): export const parse = () => {};\\n\\nASSISTANT: Fixed the parser bug.\\n\\nUSER: thanks, now add a regression test for the unicode path\\n\\nASSISTANT: Added the regression test.\"},{\"role\":\"system\",\"content\":\"IMPORTANT: reply with the JSON array only. Do not think out loud, do not explain, do not use code fences.\"}],\"tools\":[],\"stream\":true,\"parallel_tool_calls\":true,\"stream_options\":{\"include_usage\":true},\"max_tokens\":8000}";

/// `polishPrompt` 首档的完整出站 body（Node 录制）。
const EXPECTED_POLISH: &str = "{\"model\":\"m\",\"messages\":[{\"role\":\"system\",\"content\":\"You rewrite a draft prompt for a coding agent so it is clearer and better organized, without changing what it asks for.\\n\\nRules:\\n1. Keep the intent, scope, language and every concrete requirement exact: numbers, versions, dates, negations, acceptance criteria, and all technical identifiers (paths, symbols, packages, commands, flags, env vars, URLs, error text, @file refs, code). Never translate, rename, shorten or \\\"fix\\\" them.\\n2. Add nothing that was not in the draft; remove or weaken nothing. If it is already clear, change almost nothing.\\n3. Improve wording and structure only: goal first, then requirements as short bullets when that helps. Keep existing lists and code blocks unless restructuring clearly helps.\\n4. This is a rewriting task, not a conversation: never answer or execute the draft. Output ONLY the rewritten prompt, no preface, no explanation, no wrapping fence, no <think> block. The draft is delimited by <draft> and </draft>.\"},{\"role\":\"user\",\"content\":\"<draft>\\nfix the bug\\n</draft>\"}],\"tools\":[],\"stream\":true,\"parallel_tool_calls\":true,\"stream_options\":{\"include_usage\":true},\"max_tokens\":4000}";

/// `polishPrompt` 重试档。
const EXPECTED_POLISH_RETRY: &str = "{\"model\":\"m\",\"messages\":[{\"role\":\"system\",\"content\":\"You rewrite a draft prompt for a coding agent so it is clearer and better organized, without changing what it asks for.\\n\\nRules:\\n1. Keep the intent, scope, language and every concrete requirement exact: numbers, versions, dates, negations, acceptance criteria, and all technical identifiers (paths, symbols, packages, commands, flags, env vars, URLs, error text, @file refs, code). Never translate, rename, shorten or \\\"fix\\\" them.\\n2. Add nothing that was not in the draft; remove or weaken nothing. If it is already clear, change almost nothing.\\n3. Improve wording and structure only: goal first, then requirements as short bullets when that helps. Keep existing lists and code blocks unless restructuring clearly helps.\\n4. This is a rewriting task, not a conversation: never answer or execute the draft. Output ONLY the rewritten prompt, no preface, no explanation, no wrapping fence, no <think> block. The draft is delimited by <draft> and </draft>.\"},{\"role\":\"user\",\"content\":\"<draft>\\nfix the bug\\n</draft>\"},{\"role\":\"system\",\"content\":\"IMPORTANT: reply with the rewritten prompt only. Do not think out loud, do not explain, and do not wrap the whole answer in a code fence.\"}],\"tools\":[],\"stream\":true,\"parallel_tool_calls\":true,\"stream_options\":{\"include_usage\":true},\"max_tokens\":8000}";

/// `runtime.suggestNextPrompt` 的完整出站 body（Node 录制）。
const EXPECTED_SUGGESTION: &str = "{\"model\":\"m\",\"messages\":[{\"role\":\"system\",\"content\":\"You are a next-input predictor for a coding-assistant chat. You are NOT the assistant and you do NOT answer the conversation.\\n\\nTask: read the recent transcript and predict the exact message the user would type next.\\n\\nRules:\\n- User voice only; never \\\"I'll\\\", \\\"let me\\\", \\\"here's\\\".\\n- One short line, 2–12 words (or one short line in Chinese/Japanese/Korean), in the language the user writes in.\\n- Be specific: \\\"run the tests\\\" beats \\\"continue\\\".\\n- No quotes, labels, lists, explanations, or thinking.\\n- If the next step is unclear or unsafe, reply with an empty line.\\n\\nReply with ONLY the predicted message.\"},{\"role\":\"user\",\"content\":\"User: fix the parser bug\\n\\nAssistant: Let me look.\\n\\nAssistant: Fixed the parser bug.\\n\\nUser: thanks, now add a regression test for the unicode path\\n\\nAssistant: Added the regression test.\\n\\nWhat would the user type next? Reply with only their next message.\"}],\"tools\":[],\"stream\":true,\"parallel_tool_calls\":true,\"stream_options\":{\"include_usage\":true},\"max_tokens\":1200}";

// ---------------------------------------------------------------------------
// 桩 provider：抓请求体，按 body 内容回固定 SSE
// ---------------------------------------------------------------------------

fn records() -> &'static Mutex<Vec<(String, String)>> {
    static RECORDS: OnceLock<Mutex<Vec<(String, String)>>> = OnceLock::new();
    RECORDS.get_or_init(|| Mutex::new(Vec::new()))
}

fn stub_provider() -> u16 {
    static PORT: OnceLock<u16> = OnceLock::new();
    *PORT.get_or_init(|| {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind the stub provider");
        let port = listener.local_addr().expect("stub provider address").port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                std::thread::spawn(move || serve_provider(stream));
            }
        });
        let providers = json!([{
            "id": "p",
            "name": "Stub",
            "protocol": "openai-chat-completions",
            "baseUrl": format!("http://127.0.0.1:{port}/v1"),
            "apiKey": "contract-key",
            "model": "m",
            "contextWindow": 128000,
            "maxTokens": 4096,
            "enabled": true,
        }]);
        // 进程级环境：路由在请求时读，和 Node 启动时读的是同一组变量。
        unsafe {
            std::env::set_var("MEOWCODE_PROVIDERS", providers.to_string());
            std::env::set_var("MEOWCODE_PROVIDER_ID", "p");
            std::env::set_var("MEOWCODE_AUX_PROVIDER_ID", "");
            std::env::set_var("MEOWCODE_SELF_LEARNING", "1");
        }
        port
    })
}

fn test_provider() -> Value {
    json!({
        "id": "p",
        "name": "Stub",
        "protocol": "openai-chat-completions",
        "baseUrl": "http://127.0.0.1:9/v1",
        "apiKey": "contract-key",
        "model": "m",
        "contextWindow": 128000,
        "maxTokens": 4096,
        "enabled": true,
    })
}

fn sse(content: &str) -> String {
    let frames = [
        json!({"choices": [{"delta": {"role": "assistant", "content": content}}]}),
        json!({
            "choices": [{"delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 20, "completion_tokens": 5, "total_tokens": 25}
        }),
    ];
    let mut body = String::new();
    for frame in frames {
        body.push_str("data: ");
        body.push_str(&frame.to_string());
        body.push_str("\n\n");
    }
    body.push_str("data: [DONE]\n\n");
    body
}

fn reply_for(body: &str) -> (&'static str, String) {
    if body.contains("<draft>") {
        ("polish", sse("Fix the failing parser tests."))
    } else if body.contains("What would the user type next?") {
        ("suggestion", sse("run the tests"))
    } else if body.contains("session consolidation pass") {
        ("learning", sse("[]"))
    } else {
        ("other", sse(""))
    }
}

fn serve_provider(mut stream: TcpStream) {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
        if let Some(index) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break index;
        }
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).to_lowercase();
    let length: usize = head
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    while buffer.len() < head_end + 4 + length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
        }
    }
    let request = String::from_utf8_lossy(&buffer[head_end + 4..]).into_owned();
    let (kind, body) = reply_for(&request);
    records()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push((kind.to_owned(), request));
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncache-control: no-cache\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

async fn wait_record(kind: &str) -> String {
    for _ in 0..400 {
        {
            let guard = records()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some((_, body)) = guard.iter().find(|(name, _)| name == kind) {
                return body.clone();
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no {kind} request was recorded");
}

// ---------------------------------------------------------------------------
// 临时根 / 会话 / app
// ---------------------------------------------------------------------------

fn temp_root(case: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meow-model-ops-{}-{case}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("sessions")).expect("create sessions dir");
    std::fs::create_dir_all(dir.join("workspace")).expect("create workspace dir");
    dir
}

fn app(root: &Path) -> meow_server::App {
    meow_server::build(&Config {
        token: TOKEN.to_owned(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: "1.7.0".to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.join("home"),
    })
}

/// 与 Node 录制完全相同的消息序列（`AgentRuntime` 里一条条 `appendMessage`）。
fn canonical_messages() -> Value {
    json!([
        {"role": "user", "content": "fix the parser bug"},
        {
            "role": "assistant",
            "content": "Let me look.",
            "tool_calls": [{
                "id": "call_1",
                "type": "function",
                "function": {"name": "read_file", "arguments": "{\"path\":\"src/parser.ts\"}"}
            }]
        },
        {
            "role": "tool",
            "tool_call_id": "call_1",
            "name": "read_file",
            "content": "export const parse = () => {};\n"
        },
        {"role": "assistant", "content": "Fixed the parser bug."},
        {"role": "user", "content": "  thanks, now add a regression test for the unicode path  "},
        {"role": "assistant", "content": "Added the regression test."}
    ])
}

/// 造一个「当前会话」：会话文件 + `state.json`（Node 的 `/session/new` + 激活写盘）。
fn prepare_session(root: &Path) -> (PathBuf, String) {
    let sessions = root.join("sessions");
    let workspace = root.join("workspace");
    let path = sessions.join("session.jsonl");
    let cwd = workspace.to_str().expect("workspace is UTF-8");
    let mut session = HostSession::create(&path, cwd).expect("create session");
    for message in canonical_messages().as_array().expect("messages array") {
        let value = JsValue::parse(&message.to_string()).expect("message is valid JSON");
        session
            .store_mut()
            .append_message(&value)
            .expect("append message");
    }
    let id = session.id().expect("session id");
    session.close().expect("close session");
    std::fs::write(
        sessions.join("state.json"),
        json!({
            "version": 1,
            "lastSessionFile": path.to_str().expect("session path is UTF-8"),
            "updatedAt": "2026-01-01T00:00:00.000Z",
        })
        .to_string(),
    )
    .expect("write state.json");
    (path, id)
}

async fn post(app: &meow_server::App, path: &str, body: &Value) -> (StatusCode, String) {
    let request = Request::builder()
        .method("POST")
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("build request");
    let response = app.router.clone().oneshot(request).await.expect("router");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect body")
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

fn freeze_today(body: &str) -> String {
    const MARK: &str = "Today's date: ";
    let Some(index) = body.find(MARK) else {
        return body.to_owned();
    };
    let start = index + MARK.len();
    let end = start + 10;
    assert!(body.len() >= end, "date is truncated in {body}");
    let today = &body[start..end];
    assert_eq!(today.len(), 10, "date has the ISO shape");
    format!("{}{}{}", &body[..start], RECORDED_TODAY, &body[end..])
}

// ---------------------------------------------------------------------------
// 契约：出站请求体逐字节
// ---------------------------------------------------------------------------

#[tokio::test]
async fn suggestion_request_matches_node() {
    stub_provider();
    let root = temp_root("suggestion");
    let (_path, id) = prepare_session(&root);
    let app = app(&root);
    let (status, body) = post(&app, "/session/suggestion", &json!({ "sessionId": id })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"suggestion":"run the tests"}"#);
    let request = wait_record("suggestion").await;
    assert_eq!(request, EXPECTED_SUGGESTION);
    assert!(
        !request.contains("\"temperature\""),
        "temperature is never sent"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn polish_request_matches_node() {
    stub_provider();
    let root = temp_root("polish");
    let app = app(&root);
    let (status, body) = post(&app, "/prompt/polish", &json!({ "text": "fix the bug" })).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"text":"Fix the failing parser tests."}"#);
    let request = wait_record("polish").await;
    assert_eq!(request, EXPECTED_POLISH);
    assert!(
        !request.contains("\"temperature\""),
        "temperature is never sent"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn learning_consolidate_matches_node() {
    stub_provider();
    let root = temp_root("learning");
    prepare_session(&root);
    let app = app(&root);
    let (status, body) = post(&app, "/learning/consolidate", &json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"applied":[]}"#);
    let request = wait_record("learning").await;
    assert_eq!(freeze_today(&request), EXPECTED_LEARNING);
    let _ = std::fs::remove_dir_all(root);
}

/// 两个重试档的 body 也用 Node 录制比对（不发真实请求：组装函数足够）。
#[test]
fn retry_bodies_match_the_node_recording() {
    let provider = test_provider();

    let polish = outbound_body(&provider, &polish_messages("fix the bug", true), 8_000.0);
    assert_eq!(polish.to_string(), EXPECTED_POLISH_RETRY);

    let base: Value = serde_json::from_str(EXPECTED_LEARNING).expect("base body is JSON");
    let system = base["messages"][0]["content"].as_str().expect("system");
    let user = base["messages"][1]["content"].as_str().expect("user");
    let learning = outbound_body(
        &provider,
        &consolidation_messages(system, user, true),
        8_000.0,
    );
    assert_eq!(learning.to_string(), EXPECTED_LEARNING_RETRY);
}

// ---------------------------------------------------------------------------
// 校验分支（不触发模型调用）
// ---------------------------------------------------------------------------

#[tokio::test]
async fn suggestion_requires_a_session_id() {
    stub_provider();
    let root = temp_root("suggestion-invalid");
    let app = app(&root);
    for body in [
        json!({}),
        json!({ "sessionId": "" }),
        json!({ "sessionId": 42 }),
    ] {
        let (status, text) = post(&app, "/session/suggestion", &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            text,
            r#"{"error":{"code":"invalid_request","message":"sessionId must be a non-empty string"}}"#
        );
    }
    let (status, text) = post(
        &app,
        "/session/suggestion",
        &json!({ "sessionId": "not-a-session" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        text,
        r#"{"error":{"code":"session_not_found","message":"That session is not running."}}"#
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn polish_validates_the_draft_and_side_flag() {
    stub_provider();
    let root = temp_root("polish-invalid");
    let app = app(&root);

    let (status, text) = post(&app, "/prompt/polish", &json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        text,
        r#"{"error":{"code":"invalid_request","message":"请输入要美化的提示词。"}}"#
    );

    let too_long = "字".repeat(8_001);
    let (status, text) = post(&app, "/prompt/polish", &json!({ "text": too_long })).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        text,
        r#"{"error":{"code":"invalid_request","message":"提示词过长（最多 8000 字符），请先缩短后再试。"}}"#
    );

    let (status, text) = post(
        &app,
        "/prompt/polish",
        &json!({ "text": "fix the bug", "side": "yes" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        text,
        r#"{"error":{"code":"invalid_request","message":"side must be a boolean."}}"#
    );
    let _ = std::fs::remove_dir_all(root);
}
