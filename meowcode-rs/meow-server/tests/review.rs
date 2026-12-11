//! `POST /review/start` 的契约测试：错误分支逐字节 + prompt 组装与 Node 一致。
//!
//! 用例直接走真实 HTTP（`tower::ServiceExt::oneshot`），仓库用 `git` 现场搭建；prompt 的
//! 期望值有两种来源：
//!
//! - 纯模板 + 现场 `git diff`（覆盖「暂存 + 工作区 + 未跟踪」，含同一路径在两组里各出现一次）；
//! - Node 真实录制（只有未跟踪文件的仓库）：起 Node 服务端 + 桩 provider，从 reviewer 子 Agent
//!   的模型请求里取出 prompt。录制文本与 `routes_review.rs` 的单测同源。
//!
//! 覆盖的分支：
//! 1. 没有活动会话 → 400 `no_session`（注意是 400，不是其它会话路由的 404）；
//! 2. 非仓库 → 400 `not_a_repo`；
//! 3. 干净仓库 → 400 `no_changes`；
//! 4. 有改动 → 文件清单（不去重）与 prompt 逐字节；
//! 5. 只有未跟踪文件 → `Diff:` 走 `(binary or too large to inline; open the files)`；
//! 6. 校验通过后 → 500 `review_failed`：reviewer 子 Agent 运行时不在 Rust 侧（模块文档的偏差）。
//!
//! 已知偏差：`body.sessionId` 的解析用「会话目录里同 id 的会话文件」代表后台 runtime
//! （见 `routes_review` 模块文档）；审查面板传的是当前会话 id，不触发这条缝隙。

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::App;
use meow_server::config::Config;
use serde_json::json;
use tower::ServiceExt;

const TOKEN: &str = "review-contract-token";

/// 只有未跟踪文件时，Node 真实录制到的 prompt（子 Agent 侧 `.trim()` 之后的最终文本）。
const UNTRACKED_ONLY_PROMPT: &str = concat!(
    "Review the uncommitted changes below. Read the affected files for context when needed.\n",
    "Report findings grouped by file: severity (critical/major/minor), file:line, the problem, and a concrete fix.\n",
    "Only report real defects (correctness, security, data loss, regressions). Do not restate the diff or praise the code.\n",
    "If nothing is wrong, say \"No blocking issues found\" and list any minor notes.\n",
    "\n",
    "Changed files:\n",
    "only-untracked.txt (untracked)\n",
    "\n",
    "Diff:\n",
    "(binary or too large to inline; open the files)",
);

// ---------------------------------------------------------------------------
// 环境与仓库
// ---------------------------------------------------------------------------

/// 与录制一致的 git 环境：空 HOME（没有用户配置）、关掉系统配置、固定身份。
///
/// meow-git 的子进程环境来自 `meow_git::env::command_env()`（读进程环境），所以这些变量
/// 必须在本进程里设置。`OnceLock` 保证只写一次；同一测试二进制里的其它用例都在它之后
/// 才起 git 子进程。
fn install_git_env() {
    static INSTALLED: OnceLock<()> = OnceLock::new();
    INSTALLED.get_or_init(|| {
        let home =
            std::env::temp_dir().join(format!("meow-review-git-home-{}", std::process::id()));
        std::fs::create_dir_all(&home).expect("create git home");
        unsafe {
            std::env::set_var("HOME", &home);
            std::env::set_var("USERPROFILE", &home);
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
            std::env::set_var("GIT_TERMINAL_PROMPT", "0");
            std::env::set_var("GIT_AUTHOR_NAME", "Meow Contract");
            std::env::set_var("GIT_AUTHOR_EMAIL", "contract@meowcode.test");
            std::env::set_var("GIT_COMMITTER_NAME", "Meow Contract");
            std::env::set_var("GIT_COMMITTER_EMAIL", "contract@meowcode.test");
            std::env::set_var("GIT_AUTHOR_DATE", "2026-01-02T03:04:05+0000");
            std::env::set_var("GIT_COMMITTER_DATE", "2026-01-02T03:04:05+0000");
            // 机器人贡献者钩子会往提交里注入 Co-authored-by，和本用例无关
            std::env::remove_var("MEOWCODE_GIT_HOOKS_DIR");
            std::env::remove_var("MEOWCODE_BOT_CONTRIBUTOR");
        }
    });
}

/// 与 meow-git 完全相同的全局参数（`--no-pager -c core.quotepath=false`），
/// 期望的 diff 才能和路由里跑出来的逐字节相同。
fn git(cwd: &Path, args: &[&str]) -> String {
    install_git_env();
    let mut command = Command::new("git");
    command
        .arg("--no-pager")
        .arg("-c")
        .arg("core.quotepath=false")
        .args(args);
    command.current_dir(cwd);
    command.env_clear();
    command.envs(meow_git::env::command_env());
    let output = command.output().expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed in {}: {}",
        cwd.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn temp_root(name: &str) -> PathBuf {
    install_git_env();
    let root = std::env::temp_dir().join(format!("meow-review-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("sessions")).expect("create sessions dir");
    std::fs::create_dir_all(root.join("workspace")).expect("create workspace dir");
    root
}

fn app(root: &Path) -> App {
    meow_server::build(&Config {
        token: TOKEN.to_owned(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: "test".to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.join("home"),
    })
}

/// 造一条会话 + 指向它的 `state.json`，返回会话文件路径。
fn seed_current_session(root: &Path, cwd: &Path) -> PathBuf {
    let sessions = root.join("sessions");
    let file = sessions.join("current.jsonl");
    let mut store = meow_session::SessionStore::create(
        &file,
        &cwd.to_string_lossy(),
        &meow_session::CreateOptions::default(),
    )
    .expect("create session");
    store.flush().expect("flush");
    store.close().expect("close");
    meow_store::session_state::SessionStateStore::new(&sessions)
        .remember_active_session(&file)
        .expect("write state.json");
    file
}

fn init_repo(dir: &Path) {
    std::fs::create_dir_all(dir).expect("create repo dir");
    git(dir, &["init", "-q", "-b", "main", "."]);
}

/// 录制里的仓库形态：`a.txt` 暂存一版、工作区再改一版，外加一个未跟踪文件。
fn repo_with_changes(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    init_repo(&repo);
    std::fs::write(repo.join("a.txt"), "one\n").expect("seed a.txt");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    std::fs::write(repo.join("a.txt"), "one\ntwo\n").expect("stage a.txt");
    git(&repo, &["add", "a.txt"]);
    std::fs::write(repo.join("a.txt"), "one\ntwo\nthree\n").expect("edit a.txt");
    std::fs::write(repo.join("new file.txt"), "hello\n").expect("add untracked");
    repo
}

fn clean_repo(root: &Path) -> PathBuf {
    let repo = root.join("clean");
    init_repo(&repo);
    std::fs::write(repo.join("tracked.txt"), "keep\n").expect("seed tracked.txt");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    repo
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

async fn post(app: &App, body: &str) -> (StatusCode, String) {
    let response = app
        .router
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/review/start")
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body collects")
        .to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// `server.ts:1490-1501` 的模板，独立于实现再抄一遍（期望值不能和被测代码共用一份）。
fn node_prompt(files: &str, diff: &str) -> String {
    [
        "Review the uncommitted changes below. Read the affected files for context when needed.",
        "Report findings grouped by file: severity (critical/major/minor), file:line, the problem, and a concrete fix.",
        "Only report real defects (correctness, security, data loss, regressions). Do not restate the diff or praise the code.",
        "If nothing is wrong, say \"No blocking issues found\" and list any minor notes.",
        "",
        "Changed files:",
        files,
        "",
        "Diff:",
        diff,
    ]
    .join("\n")
}

// ---------------------------------------------------------------------------
// 用例
// ---------------------------------------------------------------------------

#[tokio::test]
async fn without_a_session_the_node_message_is_returned() {
    let root = temp_root("no-session");
    let app = app(&root);
    let (status, body) = post(&app, "{}").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"no_session","message":"No active session."}}"#
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_non_repository_returns_not_a_repo() {
    let root = temp_root("not-a-repo");
    let plain = root.join("plain");
    std::fs::create_dir_all(&plain).expect("create plain dir");
    seed_current_session(&root, &plain);
    let app = app(&root);
    let (status, body) = post(&app, "{}").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"not_a_repo","message":"The workspace is not a git repository."}}"#
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_clean_repository_returns_no_changes() {
    let root = temp_root("no-changes");
    let repo = clean_repo(&root);
    seed_current_session(&root, &repo);
    let app = app(&root);
    let (status, body) = post(&app, "{}").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"no_changes","message":"There are no uncommitted changes to review."}}"#
    );
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn staged_and_worktree_changes_produce_the_node_prompt() {
    let root = temp_root("changes");
    let repo = repo_with_changes(&root);
    seed_current_session(&root, &repo);
    let app = app(&root);

    let plan = meow_server::routes_review::review_plan(&app.state, &json!({}))
        .await
        .expect("the plan is assembled");

    // 同一路径在 staged / unstaged 各出现一次：Node 不去重，按列出顺序打印两行
    assert_eq!(
        plan.files,
        vec![
            "a.txt (modified)",
            "a.txt (modified)",
            "new file.txt (untracked)",
        ]
    );

    let staged = git(
        &repo,
        &["diff", "--no-ext-diff", "--no-textconv", "-U3", "--cached"],
    );
    let worktree = git(&repo, &["diff", "--no-ext-diff", "--no-textconv", "-U3"]);
    let expected_patch = format!("{staged}\n{worktree}");
    assert_eq!(plan.patch, expected_patch);
    assert_eq!(
        plan.prompt,
        node_prompt(
            "a.txt (modified)\na.txt (modified)\nnew file.txt (untracked)",
            &expected_patch,
        )
    );

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn untracked_only_changes_use_the_fallback_diff_text() {
    let root = temp_root("untracked");
    let repo = root.join("repo");
    init_repo(&repo);
    std::fs::write(repo.join("tracked.txt"), "keep\n").expect("seed tracked.txt");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    std::fs::write(repo.join("only-untracked.txt"), "hello\n").expect("add untracked");
    seed_current_session(&root, &repo);
    let app = app(&root);

    let plan = meow_server::routes_review::review_plan(&app.state, &json!({}))
        .await
        .expect("the plan is assembled");
    assert_eq!(plan.files, vec!["only-untracked.txt (untracked)"]);
    assert_eq!(plan.patch, "");
    assert_eq!(plan.prompt, UNTRACKED_ONLY_PROMPT);

    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn the_reviewer_runtime_is_reported_as_missing() {
    let root = temp_root("unavailable");
    let repo = repo_with_changes(&root);
    seed_current_session(&root, &repo);
    let app = app(&root);
    // 校验与拼 prompt 都成功，但 reviewer 子 Agent 起不了：固定回 Node 的 500 错误码，
    // 文案写明是 Rust 侧的限制（不要冒充 `{ ok, output }`）。
    let (status, body) = post(&app, "{}").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        r#"{"error":{"code":"review_failed","message":"Review is not available on the Rust server."}}"#
    );
    let _ = std::fs::remove_dir_all(root);
}

/// `readJsonBody` 空 body 等于 `{}`：没有会话时仍是 no_session，不是 invalid_request。
#[tokio::test]
async fn an_empty_body_is_treated_as_an_empty_object() {
    let root = temp_root("empty-body");
    let app = app(&root);
    let (status, body) = post(&app, "").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"no_session","message":"No active session."}}"#
    );
    let _ = std::fs::remove_dir_all(root);
}

/// Node 的 `resolveRuntime`：不存在的 sessionId 回落到当前 runtime，不是错误分支。
#[tokio::test]
async fn an_unknown_session_id_falls_back_to_the_current_session() {
    let root = temp_root("bogus-session");
    let repo = clean_repo(&root);
    seed_current_session(&root, &repo);
    let app = app(&root);
    let (status, body) = post(&app, r#"{"sessionId":"nope"}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"no_changes","message":"There are no uncommitted changes to review."}}"#
    );
    // 非字符串 id 同样回落（Node 的 `!sessionId` / `Map.get` 都不会报错）
    let (status, body) = post(&app, r#"{"sessionId":123}"#).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"no_changes","message":"There are no uncommitted changes to review."}}"#
    );
    let _ = std::fs::remove_dir_all(root);
}

/// body 是字面量 `null`：Node 读 `body.sessionId` 抛 TypeError，被最外层 catch 成 400。
#[tokio::test]
async fn a_null_body_is_invalid_request() {
    let root = temp_root("null-body");
    let app = app(&root);
    let (status, body) = post(&app, "null").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body,
        r#"{"error":{"code":"invalid_request","message":"Cannot read properties of null (reading 'sessionId')"}}"#
    );
    let _ = std::fs::remove_dir_all(root);
}
