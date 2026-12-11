//! `GET /workspace/files`：ripgrep --files 的 Rust 版。
//!
//! 事实来源：`server.ts:1581-1593` 与 `src/agent/search.ts:230-249`（`listWorkspaceFiles`）、
//! `search.ts:60-83`（`resolveRipgrepPath`）、`paths.ts:158-168`（`displayPath`）。
//! 参数顺序、忽略规则、30s 超时、3000 条上限、`localeCompare(..., {sensitivity:"base"})`
//! 排序全部照抄；错误文案 `File listing timed out.` / `ripgrep failed.` 也照抄。
//!
//! 偏差：Node 走 `@vscode/ripgrep` 的内置二进制；这里只认 `MEOWCODE_RIPGREP_PATH` 与
//! `MEOWCODE_RESOURCES_PATH`（没有 npm 依赖），两者都没配时报 Node 的同一句错误。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use meow_session::json::{JsObject, JsValue};

use crate::AppState;
use crate::routes_session_extra::{current_session, error, header_cwd, no_session, respond};

/// `search.ts:9` 的超时与 `search.ts:227` 的上限。
const SEARCH_TIMEOUT_MS: u64 = 30_000;
const MAX_LISTED_FILES: usize = 3_000;

/// `search.ts:22` 的忽略列表（顺序即 `--glob` 参数顺序，契约会比这个顺序）。
const IGNORED_GLOBS: [&str; 15] = [
    ".git/**",
    ".hg/**",
    ".svn/**",
    ".meowcode/**",
    "node_modules/**",
    "dist/**",
    "build/**",
    "out/**",
    ".venv/**",
    "venv/**",
    "__pycache__/**",
    "target/**",
    ".next/**",
    ".turbo/**",
    ".cache/**",
];

// ---------------------------------------------------------------------------
// GET /workspace/files（server.ts:1581-1593）
// ---------------------------------------------------------------------------

pub async fn workspace_files(State(state): State<AppState>) -> Response {
    let Some((_, store)) = current_session(&state) else {
        return no_session();
    };
    let Some(cwd) = header_cwd(&store) else {
        return no_session();
    };
    // `SessionStore` 不是 Send：await 前必须丢掉，否则 handler 的 future 不满足 Send。
    drop(store);
    // 同步跑：`spawn_blocking` 的 JoinHandle 会让 handler 的 future 不再满足 axum 的 Send
    // 约束（`SessionStore` 的析构在同一个生成器里）。rg --files 通常 < 1s，30s 上限只兜底。
    let listed = list_workspace_files(&cwd);
    match listed {
        Ok(files) => {
            let mut out = JsObject::new();
            out.set(
                "files",
                JsValue::array(files.into_iter().map(JsValue::from).collect()),
            );
            respond(JsValue::Object(out))
        }
        Err(message) => error(StatusCode::INTERNAL_SERVER_ERROR, "list_failed", message),
    }
}

/// `resolveRipgrepPath`（`search.ts:60-83`）。
fn ripgrep_path() -> Result<PathBuf, String> {
    if let Ok(configured) = std::env::var("MEOWCODE_RIPGREP_PATH") {
        let configured = configured.trim();
        if !configured.is_empty() {
            return Ok(PathBuf::from(configured));
        }
    }
    if let Ok(resources) = std::env::var("MEOWCODE_RESOURCES_PATH") {
        let resources = resources.trim();
        if !resources.is_empty() {
            let binary = if cfg!(windows) { "rg.exe" } else { "rg" };
            return Ok(PathBuf::from(resources)
                .join("agent-server")
                .join("ripgrep")
                .join(binary));
        }
    }
    Err(
        "Built-in ripgrep is not available. Set MEOWCODE_RIPGREP_PATH to the rg executable."
            .to_owned(),
    )
}

/// `listWorkspaceFiles`（`search.ts:230-249`）。
fn list_workspace_files(workspace: &str) -> Result<Vec<String>, String> {
    let executable = ripgrep_path()?;
    let mut args: Vec<String> = vec![
        "--files".to_owned(),
        "--no-messages".to_owned(),
        "--color=never".to_owned(),
        "--no-require-git".to_owned(),
    ];
    for glob in IGNORED_GLOBS {
        args.push("--glob".to_owned());
        args.push(format!("!{glob}"));
    }
    args.push("--".to_owned());
    args.push(".".to_owned());

    let mut child = Command::new(&executable)
        .args(&args)
        .current_dir(workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| error.to_string())?;
    // 两个读者线程先把管道抽干：否则大仓库的 --files 输出会写满 64KB 管道导致死锁
    let stdout_reader = child.stdout.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = pipe.read_to_end(&mut buffer);
            buffer
        })
    });
    let stderr_reader = child.stderr.take().map(|mut pipe| {
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            let _ = pipe.read_to_end(&mut buffer);
            buffer
        })
    });
    let started = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(error) => return Err(error.to_string()),
        }
        if started.elapsed() >= Duration::from_millis(SEARCH_TIMEOUT_MS) {
            timed_out = true;
            let _ = child.kill();
            break child.wait().ok();
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = stdout_reader
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();
    let stderr = stderr_reader
        .map(|handle| handle.join().unwrap_or_default())
        .unwrap_or_default();
    if timed_out {
        return Err("File listing timed out.".to_owned());
    }
    let code = status.and_then(|status| status.code()).unwrap_or(-1);
    if code != 0 && code != 1 {
        let message = String::from_utf8_lossy(&stderr).trim().to_owned();
        return Err(if message.is_empty() {
            "ripgrep failed.".to_owned()
        } else {
            message
        });
    }
    let mut files: Vec<String> = String::from_utf8_lossy(&stdout)
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !line.is_empty())
        .map(|line| display_path(workspace, line).replace('\\', "/"))
        .collect();
    let collator = base_sensitivity_collator();
    files.sort_by(|left, right| collator.compare(left, right));
    files.truncate(MAX_LISTED_FILES);
    Ok(files)
}

/// `displayPath`（`paths.ts:158-168`）：工作区内给相对路径，工作区外给绝对路径。
fn display_path(workspace: &str, target: &str) -> String {
    let Some(base) = meow_store::js::resolve_path(workspace) else {
        return target.to_owned();
    };
    let joined = if Path::new(target).is_absolute() {
        target.to_owned()
    } else {
        Path::new(&base).join(target).to_string_lossy().into_owned()
    };
    let Some(resolved) = meow_store::js::resolve_path(&joined) else {
        return target.to_owned();
    };
    match Path::new(&resolved).strip_prefix(Path::new(&base)) {
        Ok(relative) if relative.as_os_str().is_empty() => ".".to_owned(),
        Ok(relative) => relative.to_string_lossy().into_owned(),
        Err(_) => resolved,
    }
}

/// `localeCompare(..., { sensitivity: "base" })`（与 `routes_workspace.rs` 同一口径）。
fn base_sensitivity_collator() -> icu_collator::CollatorBorrowed<'static> {
    use icu_collator::options::{CollatorOptions, Strength};
    use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering};
    use icu_collator::{Collator, CollatorPreferences};
    use icu_locale_core::locale;

    let mut preferences = CollatorPreferences::from(&locale!("en"));
    preferences.case_first = Some(CollationCaseFirst::False);
    preferences.numeric_ordering = Some(CollationNumericOrdering::False);
    let mut options = CollatorOptions::default();
    options.strength = Some(Strength::Primary);
    Collator::try_new(preferences, options).expect("the baked en collator is always constructible")
}
