//! 宿主侧插件 / hooks 路由的契约：`meowcode-rs/fixtures/plugins/` 的用例由 Node 真实服务端
//! 录制（`node scripts/rust-plugins-contract.mjs record`），这里逐条重放并**逐字节**比较
//! `meow_store::harness_document::node_json` 的紧凑输出（键序、缺省值、排序与错误文案都是断言）。
//!
//! 唯一的归一化是临时目录：录制里是 `<home>` / `<workspace>` 占位符 + 正斜杠，重放时把真实
//! 根目录的两种写法换回占位符，并把路径段的分隔符统一成正斜杠；其余字符原样比对。
//!
//! 环境变量（scope / runMode / hooks home / 禁用清单）是进程级的：本文件的用例串行跑，
//! 每个用例设置后还原。其它测试文件是独立进程，不会互相影响。

use std::path::Path;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use meow_store::harness_document::node_json;
use serde::Deserialize;
use serde_json::Value;
use tower::ServiceExt;

const TOKEN: &str = "plugins-contract-token";
const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/plugins");

#[derive(Deserialize)]
struct Table {
    #[serde(rename = "homePlaceholder")]
    home_placeholder: String,
    #[serde(rename = "workspacePlaceholder")]
    workspace_placeholder: String,
    cases: Vec<Case>,
}

#[derive(Deserialize, Clone)]
struct Case {
    name: String,
    method: String,
    path: String,
    #[serde(default)]
    env: Option<CaseEnv>,
    #[serde(default)]
    home: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    workspace: std::collections::BTreeMap<String, String>,
}

#[derive(Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
struct CaseEnv {
    hooks_scope: Option<String>,
    hooks_run_mode: Option<String>,
    plugins_disabled: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Recording {
    status: u16,
    #[serde(rename = "contentType")]
    content_type: Option<String>,
    body: Value,
}

fn load_case(name: &str) -> Recording {
    let path = Path::new(FIXTURES)
        .join("node")
        .join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-plugins-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("recording must parse")
}

/// 把响/录制里的真实路径换成占位符，并把该路径里的分隔符统一成正斜杠。
fn normalize(value: &mut Value, root: &Path, placeholder: &str) {
    let native = root.to_string_lossy().into_owned();
    let slashed = native.replace('\\', "/");
    match value {
        Value::String(text) => {
            let mut replaced = None;
            if text.starts_with(&native) {
                replaced = Some(format!(
                    "{placeholder}{}",
                    text[native.len()..].replace('\\', "/")
                ));
            } else if text.starts_with(&slashed) {
                replaced = Some(format!("{placeholder}{}", &text[slashed.len()..]));
            }
            if let Some(text) = replaced {
                *value = Value::String(text);
            }
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| normalize(item, root, placeholder)),
        Value::Object(map) => map
            .iter_mut()
            .for_each(|(_, item)| normalize(item, root, placeholder)),
        _ => {}
    }
}

fn materialize(base: &Path, tree: &std::collections::BTreeMap<String, String>) {
    for (relative, content) in tree {
        let file = base.join(relative);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&file, content).unwrap();
    }
}

/// 设置环境变量；返回上一份值，供用例结束后还原。
fn set_env(name: &str, value: Option<&str>) -> Option<String> {
    let previous = std::env::var(name).ok();
    // SAFETY: 本文件的用例串行执行（见 `cases_match_the_node_recordings` 的注释），
    // 且在同一个测试里成对设置/还原；测试文件之间是独立进程。
    unsafe {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
    previous
}

#[tokio::test]
async fn cases_match_the_node_recordings() {
    let table: Table = serde_json::from_str(
        &std::fs::read_to_string(Path::new(FIXTURES).join("cases.json"))
            .expect("fixtures/plugins/cases.json is missing: run the contract script"),
    )
    .expect("cases.json must parse");
    assert!(table.cases.len() >= 20, "the case table looks truncated");

    let mut failures = Vec::new();
    for case in &table.cases {
        if let Err(error) = run_case(&table, case).await {
            failures.push(format!("{}: {error}", case.name));
        }
    }
    assert!(
        failures.is_empty(),
        "{} of {} cases differ:\n{}",
        failures.len(),
        table.cases.len(),
        failures.join("\n")
    );
}

async fn run_case(table: &Table, case: &Case) -> Result<(), String> {
    let root = std::env::temp_dir().join(format!(
        "meow-plugins-{}-{}",
        std::process::id(),
        case.name.replace('.', "-")
    ));
    let _ = std::fs::remove_dir_all(&root);
    let home = root.join("home");
    let workspace = root.join("workspace");
    materialize(&home, &case.home);
    materialize(&workspace, &case.workspace);

    let env = case.env.clone().unwrap_or_default();
    let previous = [
        set_env("MEOWCODE_CC_HOOKS_SCOPE", env.hooks_scope.as_deref()),
        set_env("MEOWCODE_HOOKS_RUN_MODE", env.hooks_run_mode.as_deref()),
        set_env(
            "MEOWCODE_CC_HOOKS_HOME",
            Some(home.to_string_lossy().as_ref()),
        ),
        set_env(
            "MEOWCODE_PLUGINS",
            Some(
                &serde_json::json!({ "disabled": env.plugins_disabled.unwrap_or_default() })
                    .to_string(),
            ),
        ),
    ];

    let app = meow_server::build(&Config {
        token: TOKEN.to_owned(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: meow_protocol::APP_VERSION.to_owned(),
        workspace: workspace.clone(),
        home_dir: home.clone(),
    });
    let uri = case.path.clone();
    let response = app
        .router
        .oneshot(
            Request::builder()
                .method(case.method.as_str())
                .uri(&uri)
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .map_err(|error| format!("router failed: {error}"))?;
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|value| value.to_str().unwrap_or_default().to_owned());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();

    // 还原环境变量，再比对（失败也要还原，交给外层 drop 不划算）。
    for (name, value) in [
        ("MEOWCODE_CC_HOOKS_SCOPE", previous[0].clone()),
        ("MEOWCODE_HOOKS_RUN_MODE", previous[1].clone()),
        ("MEOWCODE_CC_HOOKS_HOME", previous[2].clone()),
        ("MEOWCODE_PLUGINS", previous[3].clone()),
    ] {
        unsafe {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
    }
    let _ = std::fs::remove_dir_all(&root);

    if status != 200 || content_type.as_deref() != Some("application/json; charset=utf-8") {
        return Err(format!("unexpected status/type: {status} {content_type:?}"));
    }
    let recording = load_case(&case.name);
    if recording.status != status {
        return Err(format!(
            "status differs: node {}, rust {status}",
            recording.status
        ));
    }
    let mut actual: Value =
        serde_json::from_slice(&bytes).map_err(|error| format!("invalid JSON: {error}"))?;
    let expected_type = recording.content_type.clone();
    if expected_type.as_deref() != content_type.as_deref() {
        return Err(format!(
            "content-type differs: node {expected_type:?}, rust {content_type:?}"
        ));
    }
    let expected = recording.body;
    normalize(&mut actual, &home, &table.home_placeholder);
    normalize(&mut actual, &workspace, &table.workspace_placeholder);
    let actual = node_json(&actual, None);
    let expected = node_json(&expected, None);
    if actual != expected {
        return Err(format!(
            "body differs:\n  node: {expected}\n  rust: {actual}"
        ));
    }
    Ok(())
}

#[tokio::test]
async fn hooks_config_requires_the_server_token() {
    let root = std::env::temp_dir().join(format!("meow-plugins-auth-{}", std::process::id()));
    let app = meow_server::build(&Config {
        token: TOKEN.to_owned(),
        port: 0,
        sessions_dir: root.join("sessions"),
        version: meow_protocol::APP_VERSION.to_owned(),
        workspace: root.join("workspace"),
        home_dir: root.join("home"),
    });
    let response = app
        .router
        .oneshot(
            Request::builder()
                .uri("/hooks/config")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
