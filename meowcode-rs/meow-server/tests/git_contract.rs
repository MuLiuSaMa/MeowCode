//! `/git/*` 路由的契约测试：14 条路由的响应必须与 Node 录制的逐字段相等。
//!
//! - 用例表：`meowcode-rs/fixtures/git/cases.json`；
//! - 录制：`node scripts/rust-git-contract.mjs record` 写到 `fixtures/git/node/`。
//!
//! 比的是**序列化后的字符串**（`bodyText`）：键序是契约，`{...entry, ...stat}` 把
//! `added` / `removed` / `binary` 放在末尾、`{ ok: true, discarded }` 的顺序，全在这个字符串里。
//!
//! # 确定性
//!
//! 每个用例在全新的临时目录里按 `cases.json` 的 setup 命令重建一个仓库，两侧执行的是
//! **同一串 git 命令**；身份与时间钉死（`GIT_AUTHOR_*` / `GIT_COMMITTER_*`），系统与用户
//! git 配置都被关掉（`GIT_CONFIG_NOSYSTEM=1` + 空 HOME）。因此 commit / blob sha 在两侧
//! 逐位相同，响应体不需要再做 `<sha>` 归一；只有临时目录路径换成 `<root>` 占位符。
//!
//! 请求里的 sha 用 `<sha:HEAD>` 这类占位符写，录制与回放各自 `git rev-parse` 后替换。
//!
//! # 用例形态
//!
//! 一条用例 = 一批 setup 步骤 + 一串 HTTP 步骤；每一步都比状态码、`content-type`、
//! `cache-control` 与响应体。写路由的效果由「动作响应 + 紧随其后的 `GET /git/status`」钉住。
//! `expectHooks` 按步骤顺序断言 `git_changed` 帧：写成功恰好一帧，失败零帧。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, header};
use http_body_util::BodyExt;
use meow_server::{build, config::Config, hooks};
use serde::Deserialize;
use serde_json::Value;
use tower::ServiceExt;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/git");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaseTable {
    token: String,
    root_placeholder: String,
    identity: BTreeMap<String, String>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Case {
    name: String,
    #[serde(default)]
    files: BTreeMap<String, String>,
    #[serde(default)]
    setup: Vec<SetupStep>,
    /// `null` = 不建活动会话；缺省 = `"repo"`。
    #[serde(default = "default_session_cwd")]
    session_cwd: Option<String>,
    steps: Vec<Step>,
    #[serde(default)]
    expect_hooks: Vec<String>,
}

fn default_session_cwd() -> Option<String> {
    Some("repo".to_owned())
}

#[derive(Deserialize)]
struct SetupStep {
    #[serde(default)]
    files: BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    args: Option<Vec<String>>,
    #[serde(default, rename = "tolerateFailure")]
    tolerate_failure: bool,
}

#[derive(Deserialize)]
struct Step {
    method: String,
    path: String,
    #[serde(default)]
    body: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RecordedResponse {
    status: u16,
    content_type: Option<String>,
    cache_control: Option<String>,
    body_text: String,
}

#[derive(Deserialize)]
struct Recording {
    responses: Vec<RecordedResponse>,
}

// ---------------------------------------------------------------------------
// 环境与仓库构造
// ---------------------------------------------------------------------------

/// 进程级环境：固定身份/时间，关掉系统与用户的 git 配置。
///
/// 与录制器 `buildEnv` / `setupEnv` 写入 env 的键值一一对应。`set_var` 在 edition 2024
/// 是 unsafe 的；这里在起任何 git 子进程之前一次写完，之后不再改动。
fn install_environment(identity: &BTreeMap<String, String>) -> PathBuf {
    let home = std::env::temp_dir().join("meow-git-contract-home");
    std::fs::create_dir_all(&home).unwrap();
    unsafe {
        for (key, value) in identity {
            std::env::set_var(key, value);
        }
        std::env::set_var("HOME", &home);
        std::env::set_var("USERPROFILE", &home);
        // 机器人贡献者钩子会让提交多出 Co-authored-by；凭据类变量也不该影响子进程
        std::env::remove_var("MEOWCODE_GIT_HOOKS_DIR");
        std::env::remove_var("MEOWCODE_BOT_CONTRIBUTOR");
        std::env::remove_var("GIT_CONFIG_COUNT");
        std::env::remove_var("GIT_CONFIG_KEY_0");
        std::env::remove_var("GIT_CONFIG_VALUE_0");
    }
    home
}

fn load_table() -> CaseTable {
    let text = std::fs::read_to_string(Path::new(FIXTURES).join("cases.json")).expect(
        "meowcode-rs/fixtures/git/cases.json is missing: run `node scripts/rust-git-contract.mjs write`",
    );
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn load_recording(name: &str) -> Recording {
    let path = Path::new(FIXTURES)
        .join("node")
        .join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-git-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("recording must parse")
}

fn temp_root(name: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("meow-git-contract-{name}-{}", std::process::id()));
    remove_tree(&root);
    std::fs::create_dir_all(&root).unwrap();
    // CI 的临时目录可能是 8.3 短路径（RUNNER~1）：git / 服务端会把仓库根规范成长路径，
    // 而响应里的 `root` 要跟这里替换的字符串逐字对上。统一成长路径再往下用。
    let canonical = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    PathBuf::from(strip_verbatim(&canonical.to_string_lossy()))
}

fn strip_verbatim(text: &str) -> String {
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    text.strip_prefix(r"\\?\").unwrap_or(text).to_owned()
}

fn substitute(text: &str, root: &str) -> String {
    text.replace("<root>", root)
}

fn materialize(root: &Path, files: &BTreeMap<String, String>, root_placeholder: &str) {
    let root_text = root.to_string_lossy().into_owned();
    for (relative, content) in files {
        let file = root.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, content.replace(root_placeholder, &root_text)).unwrap();
    }
}

fn run_setup(root: &Path, case: &Case) -> Result<(), String> {
    let root_text = root.to_string_lossy().into_owned();
    for step in &case.setup {
        for (relative, content) in &step.files {
            let file = root.join(relative);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, substitute(content, &root_text)).unwrap();
        }
        let Some(args) = &step.args else {
            continue;
        };
        let cwd = match step.cwd.as_deref() {
            None | Some(".") => root.to_path_buf(),
            Some(other) => root.join(other),
        };
        let args: Vec<String> = args.iter().map(|arg| substitute(arg, &root_text)).collect();
        let output = Command::new("git")
            .args(&args)
            .current_dir(&cwd)
            .output()
            .map_err(|error| format!("{}: cannot run git: {error}", case.name))?;
        if !output.status.success() && !step.tolerate_failure {
            return Err(format!(
                "{}: setup `git {}` failed in {}\nstdout: {}\nstderr: {}",
                case.name,
                args.join(" "),
                cwd.display(),
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            ));
        }
    }
    Ok(())
}

/// 请求里用到的 `<sha:REF>` 全部 `rev-parse` 出来。
fn resolve_refs(root: &Path, case: &Case) -> Result<BTreeMap<String, String>, String> {
    let mut wanted: BTreeSet<String> = BTreeSet::new();
    for step in &case.steps {
        collect_refs(&step.path, &mut wanted);
        if let Some(body) = &step.body {
            collect_refs_in_value(body, &mut wanted);
        }
    }
    let mut refs = BTreeMap::new();
    for name in wanted {
        let output = Command::new("git")
            .args(["rev-parse", &name])
            .current_dir(root.join("repo"))
            .output()
            .map_err(|error| format!("{}: cannot run git: {error}", case.name))?;
        if !output.status.success() {
            return Err(format!(
                "{}: `git rev-parse {name}` failed: {}",
                case.name,
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        refs.insert(
            name,
            String::from_utf8_lossy(&output.stdout).trim().to_owned(),
        );
    }
    Ok(refs)
}

fn collect_refs(text: &str, out: &mut BTreeSet<String>) {
    let mut rest = text;
    while let Some(start) = rest.find("<sha:") {
        let after = &rest[start + 5..];
        let Some(end) = after.find('>') else {
            return;
        };
        out.insert(after[..end].to_owned());
        rest = &after[end + 1..];
    }
}

fn collect_refs_in_value(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::String(text) => collect_refs(text, out),
        Value::Array(items) => items
            .iter()
            .for_each(|item| collect_refs_in_value(item, out)),
        Value::Object(map) => map
            .values()
            .for_each(|item| collect_refs_in_value(item, out)),
        _ => {}
    }
}

fn substitute_refs(text: &str, refs: &BTreeMap<String, String>) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find("<sha:") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 5..];
        let Some(end) = after.find('>') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &after[..end];
        let sha = refs
            .get(name)
            .unwrap_or_else(|| panic!("unknown sha ref <sha:{name}> in {text}"));
        out.push_str(sha);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn substitute_value(value: &Value, root: &str, refs: &BTreeMap<String, String>) -> Value {
    match value {
        Value::String(text) => Value::String(substitute_refs(&substitute(text, root), refs)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| substitute_value(item, root, refs))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, item)| (key.clone(), substitute_value(item, root, refs)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// `<root>/repo` 的会话文件：`state.json` 指向它，头部记 cwd——`current_cwd` 就靠这两处。
fn write_session(root: &Path, case: &Case) {
    let Some(relative) = &case.session_cwd else {
        return;
    };
    let sessions = root.join("sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    let session_file = sessions.join("session.jsonl");
    let cwd = root.join(relative).to_string_lossy().into_owned();
    let header = serde_json::json!({
        "type": "session",
        "version": 1,
        "id": "git-contract",
        "cwd": cwd,
        "createdAt": "2026-01-01T00:00:00.000Z",
    });
    std::fs::write(&session_file, format!("{header}\n")).unwrap();
    let state = serde_json::json!({
        "version": 1,
        "lastSessionFile": session_file.to_string_lossy(),
    });
    std::fs::write(sessions.join("state.json"), state.to_string()).unwrap();
}

/// 响应文本 → `<root>`：JSON 里的反斜杠是双写的，三种写法都要换（与录制器同序）。
fn normalize(text: &str, root: &str) -> String {
    let escaped = root.replace('\\', "\\\\");
    let posix = root.replace('\\', "/");
    text.replace(&escaped, "<root>")
        .replace(&posix, "<root>")
        .replace(root, "<root>")
}

// ---------------------------------------------------------------------------
// 跑批
// ---------------------------------------------------------------------------

async fn run_case(
    table: &CaseTable,
    case: &Case,
    frames: &Arc<Mutex<Vec<String>>>,
) -> Result<(), String> {
    let root = temp_root(&case.name);
    let root_text = root.to_string_lossy().into_owned();
    materialize(&root, &case.files, &table.root_placeholder);
    run_setup(&root, case)?;
    let refs = resolve_refs(&root, case)?;
    write_session(&root, case);

    let app = build(&Config {
        token: table.token.clone(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: meow_protocol::APP_VERSION.to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.clone(),
    })
    .router;

    let recording = load_recording(&case.name);
    if recording.responses.len() != case.steps.len() {
        return Err(format!(
            "{}: {} steps but {} recorded responses",
            case.name,
            case.steps.len(),
            recording.responses.len()
        ));
    }

    frames.lock().unwrap().clear();
    let mut mismatches = Vec::new();
    for (step, expected) in case.steps.iter().zip(&recording.responses) {
        let path = substitute_refs(&substitute(&step.path, &root_text), &refs);
        let mut builder = Request::builder()
            .method(step.method.as_str())
            .uri(&path)
            .header(header::AUTHORIZATION, format!("Bearer {}", table.token));
        let body = match &step.body {
            Some(value) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(
                    serde_json::to_vec(&substitute_value(value, &root_text, &refs))
                        .expect("bodies are JSON-serializable"),
                )
            }
            None => Body::empty(),
        };
        let request = builder.body(body).expect("request builds");
        let response = app.clone().oneshot(request).await.expect("router answers");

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
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let actual = normalize(&text, &root_text);

        if status != expected.status {
            mismatches.push(format!(
                "{} {path}: status Node {} / Rust {status} (body {actual})",
                step.method, expected.status
            ));
        }
        if let Some(wanted) = &expected.content_type
            && content_type != *wanted
        {
            mismatches.push(format!(
                "{} {path}: content-type Node {wanted:?} / Rust {content_type:?}",
                step.method
            ));
        }
        if let Some(wanted) = &expected.cache_control
            && cache_control != *wanted
        {
            mismatches.push(format!(
                "{} {path}: cache-control Node {wanted:?} / Rust {cache_control:?}",
                step.method
            ));
        }
        if actual != expected.body_text {
            mismatches.push(format!(
                "{} {path}: body\n    Node: {}\n    Rust: {actual}",
                step.method, expected.body_text
            ));
        }
    }

    let emitted = frames.lock().unwrap().clone();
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

    remove_tree(&root);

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

/// Windows 上 `.git` 里的 pack 文件是只读的：直接 `remove_dir_all` 会失败。
fn remove_tree(path: &Path) {
    // Clippy 的 `permissions_set_readonly_false` 是针对 Unix 的建议（世界可写）；这里只在
    // Windows 语义下清自己新建的临时目录的只读位，删除前改回来是必需的。
    #[allow(clippy::permissions_set_readonly_false)]
    fn clear_readonly(path: &Path) {
        if let Ok(metadata) = std::fs::symlink_metadata(path) {
            let mut permissions = metadata.permissions();
            if permissions.readonly() {
                permissions.set_readonly(false);
                let _ = std::fs::set_permissions(path, permissions);
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.filter_map(std::result::Result::ok) {
            let child = entry.path();
            let Ok(metadata) = std::fs::symlink_metadata(&child) else {
                continue;
            };
            if metadata.is_dir() {
                remove_tree(&child);
            } else {
                clear_readonly(&child);
                let _ = std::fs::remove_file(&child);
            }
        }
    }
    clear_readonly(path);
    let _ = std::fs::remove_dir(path);
}

/// 单个用例函数串行跑：git 与钩子出口都是进程级的，并行会互相读到对方的帧。
#[tokio::test]
async fn git_routes_match_the_node_server_field_by_field() {
    let table = load_table();
    assert!(
        table.cases.len() >= 60,
        "the case table looks truncated: {}",
        table.cases.len()
    );
    install_environment(&table.identity);

    let frames = Arc::new(Mutex::new(Vec::<String>::new()));
    let collector = Arc::clone(&frames);
    hooks::set_sink(move |line| collector.lock().unwrap().push(line.to_owned()));

    let mut failures = Vec::new();
    for case in &table.cases {
        if let Err(failure) = run_case(&table, case, &frames).await {
            failures.push(failure);
        }
    }
    // 空 HOME 只在跑批期间需要（隔离用户级 git 配置）；用完清掉，别在临时目录里留壳
    remove_tree(&std::env::temp_dir().join("meow-git-contract-home"));
    assert!(
        failures.is_empty(),
        "{} of {} cases differ:\n{}",
        failures.len(),
        table.cases.len(),
        failures.join("\n\n")
    );
}

/// 14 条路由的处理器都是 `State<AppState>` 形态的 `pub async fn`：`lib.rs::build` 里的
/// `.merge(routes_git::router())` 挂钩即可，不需要再包一层。
#[test]
fn the_router_exposes_the_fourteen_migrated_handlers() {
    let _ = meow_server::routes_git::router;
    let _ = meow_server::routes_git::git_status;
    let _ = meow_server::routes_git::git_diff;
    let _ = meow_server::routes_git::git_stage;
    let _ = meow_server::routes_git::git_unstage;
    let _ = meow_server::routes_git::git_discard;
    let _ = meow_server::routes_git::git_commit;
    let _ = meow_server::routes_git::git_commit_detail;
    let _ = meow_server::routes_git::git_branches;
    let _ = meow_server::routes_git::git_branch_switch;
    let _ = meow_server::routes_git::git_branch_create;
    let _ = meow_server::routes_git::git_log;
    let _ = meow_server::routes_git::git_pull;
    let _ = meow_server::routes_git::git_push;
    let _ = meow_server::routes_git::git_resolve;
}

/// 清理函数本身的守卫：只读文件也要删得掉，否则同一用例第二次跑会撞旧仓库。
#[test]
fn remove_tree_clears_readonly_files() {
    let dir = std::env::temp_dir().join(format!("meow-git-remove-tree-{}", std::process::id()));
    std::fs::create_dir_all(dir.join(".git").join("objects")).unwrap();
    let file = dir.join(".git").join("objects").join("pack.pack");
    std::fs::write(&file, b"x").unwrap();
    let mut permissions = std::fs::metadata(&file).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&file, permissions).unwrap();
    remove_tree(&dir);
    assert!(!dir.exists());
}
