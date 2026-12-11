//! `/plugin-ui/<id>/<path>` 的契约测试：状态码、`content-type`、缓存头与响应体逐字节对齐
//! Node 的真实行为（2026-12 用本机 `dist/server/server.js` 逐条实测录制，见用例上的标注）。
//!
//! 钉住的几处不是"顺手实现"而是 Node 的既有语义：
//! - 分支不判方法：`POST /plugin-ui/x/a.css` 照样 200，只有 OPTIONS 预检回 204；
//! - `pathname` 来自 `new URL()`：字面 `..` 段在进入分支前就被消解，于是与兜底 404 同码；
//!   真正能穿出 ui 目录的是 `%2f` / `%5c` 编码后的那些（403）；
//! - 每条响应（含 400/403/404）都带 CORS 头，只有兜底 404 不带。
//!
//! 环境变量（`MEOWCODE_PLUGINS` 的禁用清单、`MEOWCODE_BUILTIN_PLUGINS_DIR`）是进程级的，
//! 本文件只有一个用例，设完再还原；其它测试文件是独立进程，不会互相影响。
//!
//! 路由注册在 `lib.rs`（所有权拆分）：没有那一行 `.merge(routes_plugins::plugin_ui_router())`
//! 之前，这里的用例都会落兜底 404。

use std::path::Path;

use axum::body::Body;
use axum::http::{HeaderMap, Request, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use tower::ServiceExt;

const TOKEN: &str = "plugin-ui-token";

/// 期望的响应体：文件内容 / `sendError` 的紧凑 JSON / 空。
#[derive(Clone, Copy)]
enum BodyExpect {
    Text(&'static str),
    Error(&'static str, &'static str),
    Empty,
}

struct Case {
    method: &'static str,
    path: &'static str,
    status: u16,
    content_type: Option<&'static str>,
    cache_control: Option<&'static str>,
    /// `/plugin-ui/` 分支的响应都带 CORS；兜底 404 不带。
    cors: bool,
    body: BodyExpect,
}

struct Reply {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
}

async fn call(router: &axum::Router, method: &str, path: &str) -> Reply {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("router call failed");
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        headers,
        body: body.to_vec(),
    }
}

fn materialize(base: &Path, tree: &[(&str, &str)]) {
    for (relative, content) in tree {
        let file = base.join(relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, content).unwrap();
    }
}

fn set_env(name: &str, value: &str) -> Option<String> {
    let previous = std::env::var(name).ok();
    // SAFETY: 本文件只有一个用例，且在同一线程里成对设置/还原；测试文件之间是独立进程。
    unsafe { std::env::set_var(name, value) };
    previous
}

fn restore_env(name: &str, previous: Option<String>) {
    // SAFETY: 同上。
    unsafe {
        match previous {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
}

fn error_body(code: &str, message: &str) -> String {
    format!("{{\"error\":{{\"code\":\"{code}\",\"message\":\"{message}\"}}}}")
}

#[tokio::test]
async fn plugin_ui_matches_the_node_recordings() {
    let root = std::env::temp_dir().join(format!("meow-plugin-ui-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let home = root.join("home");
    let workspace = root.join("workspace");
    let builtin = root.join("builtin");
    std::fs::create_dir_all(&builtin).unwrap();

    // 项目层插件（`<workspace>/.meowcode/plugins`）
    materialize(
        &workspace.join(".meowcode").join("plugins"),
        &[
            ("demo-ui/index.js", "export default function () {}\n"),
            ("demo-ui/ui/index.html", "<html>demo</html>\n"),
            ("demo-ui/ui/style.css", "body{color:red}\n"),
            ("demo-ui/ui/raw.bin", "BINARY"),
            ("demo-ui/secret.txt", "project-secret\n"),
            ("plain/index.js", "export default function () {}\n"),
            ("disabled-ui/index.js", "export default function () {}\n"),
            ("disabled-ui/ui/index.html", "<html>disabled</html>\n"),
            ("broken-ui/index.js", "export default function () {}\n"),
            ("broken-ui/ui/index.html", "<html>broken</html>\n"),
            ("broken-ui/plugin.json", "{ not json"),
        ],
    );
    // 用户层插件：单文件插件的 ui 目录取的是**所在根**（Node 的 `detectPluginUi(dirname(entry))`）
    materialize(
        &home.join(".meowcode").join("plugins"),
        &[
            ("u-single.js", "export default function () {}\n"),
            ("ui/index.html", "<html>userroot</html>\n"),
            ("ui/theme.css", ".t{}\n"),
        ],
    );

    let saved_env = [
        set_env(
            "MEOWCODE_PLUGINS",
            r#"{"disabled":["disabled-ui","computer-control"]}"#,
        ),
        set_env(
            "MEOWCODE_BUILTIN_PLUGINS_DIR",
            builtin.to_string_lossy().as_ref(),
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

    let mut cases = vec![
        // 正常文件：content-type 按扩展名，缓存头 no-store
        Case {
            method: "GET",
            path: "/plugin-ui/demo-ui/index.html",
            status: 200,
            content_type: Some("text/html; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Text("<html>demo</html>\n"),
        },
        Case {
            method: "GET",
            path: "/plugin-ui/demo-ui/style.css",
            status: 200,
            content_type: Some("text/css; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Text("body{color:red}\n"),
        },
        // 未知扩展名 → application/octet-stream
        Case {
            method: "GET",
            path: "/plugin-ui/demo-ui/raw.bin",
            status: 200,
            content_type: Some("application/octet-stream"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Text("BINARY"),
        },
        // 单文件插件借用所在根的 ui/
        Case {
            method: "GET",
            path: "/plugin-ui/u-single/theme.css",
            status: 200,
            content_type: Some("text/css; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Text(".t{}\n"),
        },
        Case {
            method: "GET",
            path: "/plugin-ui/u-single/index.html",
            status: 200,
            content_type: Some("text/html; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Text("<html>userroot</html>\n"),
        },
        // HEAD：Node 只去掉响应体，content-length 照留
        Case {
            method: "HEAD",
            path: "/plugin-ui/demo-ui/index.html",
            status: 200,
            content_type: Some("text/html; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Empty,
        },
        // 分支不判方法
        Case {
            method: "POST",
            path: "/plugin-ui/demo-ui/index.html",
            status: 200,
            content_type: Some("text/html; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Text("<html>demo</html>\n"),
        },
        // 预检
        Case {
            method: "OPTIONS",
            path: "/plugin-ui/demo-ui/index.html",
            status: 204,
            content_type: None,
            cache_control: None,
            cors: true,
            body: BodyExpect::Empty,
        },
        // 穿越：编码后的分隔符才会进到分支里，撞上 ui 目录边界 → 403
        Case {
            method: "GET",
            path: "/plugin-ui/demo-ui/..%2f..%2fsecret.txt",
            status: 403,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Error("forbidden", "path outside the plugin ui directory"),
        },
        // 开头就被当成根相对路径（Node 的 `path.resolve` 同样丢掉 ui 前缀）
        Case {
            method: "GET",
            path: "/plugin-ui/demo-ui//index.html",
            status: 403,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Error("forbidden", "path outside the plugin ui directory"),
        },
        // 字面 `..` 段在 `new URL()` 里就消解掉了：Node 走兜底 404，且不带 CORS
        Case {
            method: "GET",
            path: "/plugin-ui/demo-ui/../../secret.txt",
            status: 404,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: false,
            body: BodyExpect::Error("not_found", "No route for GET /secret.txt"),
        },
        // 编码的点段同样在归一阶段被消解
        Case {
            method: "GET",
            path: "/plugin-ui/demo-ui/%2e%2e/%2e%2e/secret.txt",
            status: 404,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: false,
            body: BodyExpect::Error("not_found", "No route for GET /secret.txt"),
        },
        // 归一后回到插件目录，照常 200
        Case {
            method: "GET",
            path: "/plugin-ui/%2e%2e/plugin-ui/demo-ui/index.html",
            status: 200,
            content_type: Some("text/html; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Text("<html>demo</html>\n"),
        },
        // 插件 ui 目录里不存在的文件
        Case {
            method: "GET",
            path: "/plugin-ui/demo-ui/missing.css",
            status: 404,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Error("not_found", "file not found"),
        },
        // ui 目录之外的插件文件也读不到（不在 ui/ 下）
        Case {
            method: "GET",
            path: "/plugin-ui/demo-ui/secret.txt",
            status: 404,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Error("not_found", "file not found"),
        },
        // `%2f` 落在文件段中间：仍然解析到 ui 内，文件不存在
        Case {
            method: "GET",
            path: "/plugin-ui/demo-ui/sub/..%2fx.css",
            status: 404,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Error("not_found", "file not found"),
        },
        // 目标是目录
        Case {
            method: "GET",
            path: "/plugin-ui/demo-ui/",
            status: 404,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Error("not_found", "not a file"),
        },
        // 少一段路径
        Case {
            method: "GET",
            path: "/plugin-ui/demo-ui",
            status: 400,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Error("invalid_request", "expected /plugin-ui/<id>/<path>"),
        },
        Case {
            method: "GET",
            path: "/plugin-ui/",
            status: 400,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Error("invalid_request", "expected /plugin-ui/<id>/<path>"),
        },
        // 前缀本身不在路由里
        Case {
            method: "GET",
            path: "/plugin-ui",
            status: 404,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: false,
            body: BodyExpect::Error("not_found", "No route for GET /plugin-ui"),
        },
        // 非法百分号序列：decodeURIComponent 抛 URIError，被外层 catch 转成 400
        Case {
            method: "GET",
            path: "/plugin-ui/demo-ui/%zz",
            status: 400,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Error("invalid_request", "URI malformed"),
        },
        // 插件 id 不存在 / 没有面板 / manifest 报错 / 大小写不匹配
        Case {
            method: "GET",
            path: "/plugin-ui/nope/index.html",
            status: 404,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Error("not_found", "plugin not found"),
        },
        Case {
            method: "GET",
            path: "/plugin-ui/plain/index.html",
            status: 404,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Error("not_found", "plugin has no ui"),
        },
        Case {
            method: "GET",
            path: "/plugin-ui/disabled-ui/index.html",
            status: 404,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Error("not_found", "plugin has no ui"),
        },
        Case {
            method: "GET",
            path: "/plugin-ui/broken-ui/index.html",
            status: 404,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Error("not_found", "plugin has no ui"),
        },
        Case {
            method: "GET",
            path: "/plugin-ui/DEMO-UI/index.html",
            status: 404,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Error("not_found", "plugin not found"),
        },
    ];
    if cfg!(windows) {
        // 编码反斜杠只在 Windows 上算分隔符（Node 的 `path.resolve` 同样平台相关）
        cases.push(Case {
            method: "GET",
            path: "/plugin-ui/demo-ui/..%5c..%5csecret.txt",
            status: 403,
            content_type: Some("application/json; charset=utf-8"),
            cache_control: Some("no-store"),
            cors: true,
            body: BodyExpect::Error("forbidden", "path outside the plugin ui directory"),
        });
    }

    let mut failures = Vec::new();
    for case in &cases {
        let reply = call(&app.router, case.method, case.path).await;
        let mut problems = Vec::new();
        if reply.status != case.status {
            problems.push(format!("status {} != {}", reply.status, case.status));
        }
        let header_of = |name: header::HeaderName| {
            reply
                .headers
                .get(&name)
                .map(|value| value.to_str().unwrap_or_default().to_owned())
        };
        if header_of(header::CONTENT_TYPE).as_deref() != case.content_type {
            problems.push(format!(
                "content-type {:?} != {:?}",
                header_of(header::CONTENT_TYPE),
                case.content_type
            ));
        }
        if header_of(header::CACHE_CONTROL).as_deref() != case.cache_control {
            problems.push(format!(
                "cache-control {:?} != {:?}",
                header_of(header::CACHE_CONTROL),
                case.cache_control
            ));
        }
        let cors = header_of(header::ACCESS_CONTROL_ALLOW_ORIGIN).as_deref() == Some("*");
        if cors != case.cors {
            problems.push(format!("cors {cors} != {}", case.cors));
        }
        if case.cors
            && header_of(header::ACCESS_CONTROL_ALLOW_METHODS).as_deref()
                != Some("GET, HEAD, OPTIONS")
        {
            problems.push(format!(
                "allow-methods {:?}",
                header_of(header::ACCESS_CONTROL_ALLOW_METHODS)
            ));
        }
        let expected = match case.body {
            BodyExpect::Text(text) => text.as_bytes().to_vec(),
            BodyExpect::Error(code, message) => error_body(code, message).into_bytes(),
            BodyExpect::Empty => Vec::new(),
        };
        if reply.body != expected {
            problems.push(format!(
                "body {:?} != {:?}",
                String::from_utf8_lossy(&reply.body),
                String::from_utf8_lossy(&expected)
            ));
        }
        if matches!(case.body, BodyExpect::Text(_)) {
            // Node 的 content-length 是 buffer.byteLength
            let length = header_of(header::CONTENT_LENGTH);
            let expected_length = expected.len().to_string();
            if length.as_deref() != Some(expected_length.as_str()) {
                problems.push(format!("content-length {length:?} != {expected_length}"));
            }
        }
        if !problems.is_empty() {
            failures.push(format!(
                "{} {}: {}",
                case.method,
                case.path,
                problems.join(", ")
            ));
        }
    }

    for (name, saved) in [
        ("MEOWCODE_PLUGINS", saved_env[0].clone()),
        ("MEOWCODE_BUILTIN_PLUGINS_DIR", saved_env[1].clone()),
    ] {
        restore_env(name, saved);
    }
    let _ = std::fs::remove_dir_all(&root);

    assert!(
        failures.is_empty(),
        "{} of {} cases differ:\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n")
    );
}
