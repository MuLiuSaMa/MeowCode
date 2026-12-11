//! `GET /plugins`（`server.ts:3726`）与 `GET /marketplace/mine`（`:4438`）的集成断言。
//!
//! 用例在临时目录里造真实插件树（沿用 `meow-plugin` 契约测试的构造方式：目录型插件的
//! `plugin.json` + `index.js`、单文件插件、命令目录、manual 标记），走一遍真实路由，
//! 逐字节比较 **键序 + 缺省值 + 排序**（`serde_json` 开了 `preserve_order`，`to_string`
//! 就是 `JSON.stringify` 的紧凑形态）。
//!
//! 环境变量（`MEOWCODE_PLUGINS` / `MEOWCODE_BUILTIN_PLUGINS_DIR` / 缺省凭据探测用的两个
//! 变量）是进程级的：本文件的用例全部先拿 [`env_lock`]，串行执行并成对还原。
//!
//! 路由的接线（`lib.rs` 的 `.route(...)`）由主线程贴 handoff 片段完成；这里直接用
//! `meow_server::build`，与 `tests/plugins.rs` 一样验证的是真实路由表。

use std::path::PathBuf;
use tokio::sync::{Mutex, MutexGuard};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use meow_server::config::Config;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "plugin-registry-token";
const MISSING_TOKEN_ENV: &str = "S7_TEST_MISSING_TOKEN";
const SECOND_MISSING_ENV: &str = "S7_TEST_SECOND_MISSING";
const MINE_MISSING_ENV: &str = "S7_MINE_MISSING";

/// 同一进程里的用例共享环境变量：整段用例期间持有，避免互相读到对方的禁用清单。
///
/// 用 tokio 的 Mutex 而不是 std：guard 会跨 `await` 持有（这不是同步锁能安全做的事）。
async fn env_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::const_new(());
    LOCK.lock().await
}

/// 设置环境变量并在 drop 时还原（panic 也还原）。
struct EnvGuard {
    name: &'static str,
    previous: Option<String>,
}

impl EnvGuard {
    fn set(name: &'static str, value: Option<&str>) -> Self {
        let previous = std::env::var(name).ok();
        // SAFETY: 调用方持有 [`env_lock`]，本文件内没有并发读写。
        unsafe {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        Self { name, previous }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        // SAFETY: 同上，env_lock 在 EnvGuard 之后才释放。
        unsafe {
            match &self.previous {
                Some(value) => std::env::set_var(self.name, value),
                None => std::env::remove_var(self.name),
            }
        }
    }
}

struct Fixture {
    root: PathBuf,
    home: PathBuf,
    workspace: PathBuf,
    builtin: PathBuf,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "meow-plugin-registry-routes-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let fixture = Self {
            home: root.join("home"),
            workspace: root.join("workspace"),
            builtin: root.join("builtin"),
            root,
        };
        for dir in [&fixture.home, &fixture.workspace, &fixture.builtin] {
            std::fs::create_dir_all(dir).expect("临时目录必须可创建");
        }
        fixture
    }

    /// 相对 `root` 写一个文件（路径用 `/` 分隔）。
    fn put(&self, relative: &str, text: &str) -> PathBuf {
        let file = relative
            .split('/')
            .filter(|part| !part.is_empty())
            .fold(self.root.clone(), |base, part| base.join(part));
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).expect("父目录必须可创建");
        }
        std::fs::write(&file, text).expect("fixture 文件必须可写");
        file
    }

    fn path_text(&self, relative: &str) -> String {
        relative
            .split('/')
            .filter(|part| !part.is_empty())
            .fold(self.root.clone(), |base, part| base.join(part))
            .display()
            .to_string()
    }

    fn app(&self) -> Router {
        meow_server::build(&Config {
            token: TOKEN.to_owned(),
            port: 0,
            sessions_dir: self.root.join("sessions"),
            version: meow_protocol::APP_VERSION.to_owned(),
            workspace: self.workspace.clone(),
            home_dir: self.home.clone(),
        })
        .router
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

async fn get(app: &Router, path: &str) -> (StatusCode, String, String) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("router 必须能应答");
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|value| value.to_str().unwrap_or_default().to_owned())
        .unwrap_or_default();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = String::from_utf8(bytes.to_vec()).expect("响应必须是 UTF-8");
    (status, content_type, body)
}

async fn get_json(app: &Router, path: &str) -> Value {
    let (status, content_type, body) = get(app, path).await;
    assert_eq!(status, StatusCode::OK, "{path} 状态码：{body}");
    assert_eq!(content_type, "application/json; charset=utf-8");
    serde_json::from_str(&body).expect("响应必须是 JSON")
}

fn assert_json(actual: &Value, expected: &Value, label: &str) {
    assert_eq!(
        serde_json::to_string(actual).expect("必须可序列化"),
        serde_json::to_string(expected).expect("必须可序列化"),
        "{label}"
    );
}

fn keys(value: &Value) -> Vec<String> {
    value
        .as_object()
        .expect("必须是对象")
        .keys()
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// 空环境：与 Node 的 `JSON.stringify` 逐字节一致
// ---------------------------------------------------------------------------

#[tokio::test]
async fn empty_environment_matches_the_node_empty_shape() {
    let _lock = env_lock().await;
    let fixture = Fixture::new("empty");
    let _builtin = EnvGuard::set(
        "MEOWCODE_BUILTIN_PLUGINS_DIR",
        Some(fixture.builtin.to_str().expect("临时目录必须是 UTF-8")),
    );
    let _plugins = EnvGuard::set("MEOWCODE_PLUGINS", Some(r#"{"disabled":[]}"#));
    let app = fixture.app();

    let (status, content_type, body) = get(&app, "/plugins").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "application/json; charset=utf-8");
    assert_eq!(
        body,
        r#"{"plugins":[],"errors":[],"mcp":{},"mcpErrors":[],"commands":[]}"#
    );

    let (status, _, body) = get(&app, "/marketplace/mine").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, r#"{"skills":[],"plugins":[],"mcp":[]}"#);
}

// ---------------------------------------------------------------------------
// GET /plugins：列表、启用态、manifest、ui、命令、MCP
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plugins_overview_matches_the_loader_semantics() {
    let _lock = env_lock().await;
    let fixture = Fixture::new("overview");
    let _builtin = EnvGuard::set(
        "MEOWCODE_BUILTIN_PLUGINS_DIR",
        Some(fixture.builtin.to_str().expect("临时目录必须是 UTF-8")),
    );
    let _plugins = EnvGuard::set("MEOWCODE_PLUGINS", Some(r#"{"disabled":["off"]}"#));
    let _token_env = EnvGuard::set(MISSING_TOKEN_ENV, None);
    let _second_env = EnvGuard::set(SECOND_MISSING_ENV, None);

    // project：单文件（头注释）、目录（manifest + client）、坏 manifest、禁用、大小写混排
    fixture.put(
        "workspace/.meowcode/plugins/alpha.ts",
        "// @meowcode name: Alpha 名称\n// @meowcode description: 项目版\nmodule.exports = () => {};\n",
    );
    fixture.put(
        "workspace/.meowcode/plugins/beta/plugin.json",
        r#"{"id":"beta","name":"Beta 显示名","version":"2.0.0","apiVersion":2,"permissions":["tools","ui"],"client":"ui/client.js"}"#,
    );
    fixture.put(
        "workspace/.meowcode/plugins/beta/index.js",
        "module.exports = () => {};\n",
    );
    fixture.put(
        "workspace/.meowcode/plugins/beta/ui/client.js",
        "// client\n",
    );
    fixture.put(
        "workspace/.meowcode/plugins/broken/plugin.json",
        r#"{"id":"broken","version":"1","apiVersion":1,"permissions":[]}"#,
    );
    fixture.put(
        "workspace/.meowcode/plugins/broken/index.js",
        "module.exports = () => {};\n",
    );

    // manifest 报错的插件在读 ui 之前就 continue：面板文件存在也不能进 descriptors
    fixture.put(
        "workspace/.meowcode/plugins/broken/ui/index.html",
        "<html></html>\n",
    );
    fixture.put(
        "workspace/.meowcode/plugins/off/plugin.json",
        r#"{"id":"off","version":"1.0.0","apiVersion":2,"permissions":[]}"#,
    );
    fixture.put(
        "workspace/.meowcode/plugins/off/index.js",
        "module.exports = () => {};\n",
    );
    // 禁用插件的 ui 不会被探测，但 manifest 照样读
    fixture.put(
        "workspace/.meowcode/plugins/off/ui/index.html",
        "<html></html>\n",
    );
    fixture.put(
        "workspace/.meowcode/plugins/Upper.ts",
        "// @meowcode name: Upper\nmodule.exports = () => {};\n",
    );

    // user：同 id 遮蔽 + 无 manifest 的旧插件（AI 自建标记）
    fixture.put(
        "home/.meowcode/plugins/alpha.ts",
        "// @meowcode name: 用户版\nmodule.exports = () => {};\n",
    );
    fixture.put(
        "home/.meowcode/plugins/gamma/index.js",
        "module.exports = () => {};\n",
    );
    fixture.put("home/.meowcode/.marketplace/ai-plugin-gamma.json", "{}");

    // builtin：带面板的目录型插件
    fixture.put(
        "builtin/bp/plugin.json",
        r#"{"id":"bp","version":"1.0.0","apiVersion":2,"permissions":[]}"#,
    );
    fixture.put("builtin/bp/index.js", "module.exports = () => {};\n");
    fixture.put("builtin/bp/ui/index.html", "<html></html>\n");

    // markdown 命令：project 先扫、同名先到先得，最后按 localeCompare 排
    fixture.put(
        "workspace/.meowcode/commands/zeta.md",
        "---\ndescription: z 命令\n---\nz body\n",
    );
    fixture.put("workspace/.meowcode/commands/Alpha.md", "alpha body\n");
    fixture.put(
        "home/.meowcode/commands/alpha.md",
        "---\ndescription: user alpha\n---\nuser alpha body\n",
    );

    // MCP：user 两个（一个缺凭据、一个禁用），project 覆盖 need（只剩一个缺变量）
    fixture.put(
        "home/.meowcode/mcp.json",
        r#"{"mcpServers":{"need":{"url":"https://example.com/mcp","headers":{"Authorization":"Bearer ${S7_TEST_MISSING_TOKEN}"},"env":{"B":"${S7_TEST_SECOND_MISSING}"}},"off":{"command":"nope","enabled":false}}}"#,
    );
    fixture.put(
        "workspace/.meowcode/mcp.json",
        r#"{"mcpServers":{"need":{"url":"https://example.org/mcp","headers":{"Authorization":"Bearer ${S7_TEST_MISSING_TOKEN}"}}}}"#,
    );

    let app = fixture.app();
    let body = get_json(&app, "/plugins").await;

    // 响应体的键序
    assert_eq!(
        keys(&body),
        vec!["plugins", "errors", "mcp", "mcpErrors", "commands"]
    );

    let plugins = body["plugins"].as_array().expect("plugins 是数组");
    let order: Vec<(String, String, bool)> = plugins
        .iter()
        .map(|plugin| {
            (
                plugin["id"].as_str().unwrap().to_owned(),
                plugin["source"].as_str().unwrap().to_owned(),
                plugin["enabled"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        order,
        vec![
            // 被遮蔽的排在数组最前
            ("alpha".to_owned(), "user".to_owned(), false),
            ("alpha".to_owned(), "project".to_owned(), true),
            ("beta".to_owned(), "project".to_owned(), true),
            ("broken".to_owned(), "project".to_owned(), true),
            ("off".to_owned(), "project".to_owned(), false),
            ("Upper".to_owned(), "project".to_owned(), true),
            ("gamma".to_owned(), "user".to_owned(), true),
            ("bp".to_owned(), "builtin".to_owned(), true),
        ]
    );

    // 被遮蔽项：路径 + 说明文案
    assert_eq!(
        plugins[0]["path"].as_str().unwrap(),
        fixture.path_text("home/.meowcode/plugins/alpha.ts")
    );
    assert_eq!(
        plugins[0]["error"].as_str().unwrap(),
        "shadowed by a project plugin with the same id"
    );
    assert_eq!(
        keys(&plugins[0]),
        vec!["id", "path", "source", "enabled", "error"]
    );

    // 单文件插件的文件头元数据（displayName / description 在 manifest 之前）
    assert_eq!(
        plugins[1]["path"].as_str().unwrap(),
        fixture.path_text("workspace/.meowcode/plugins/alpha.ts")
    );
    assert_eq!(plugins[1]["displayName"].as_str().unwrap(), "Alpha 名称");
    assert_eq!(plugins[1]["description"].as_str().unwrap(), "项目版");
    assert_eq!(
        keys(&plugins[1]),
        vec![
            "id",
            "path",
            "source",
            "enabled",
            "displayName",
            "description"
        ]
    );

    // 目录型插件：manifest（含键序）+ manifest.name 覆盖 displayName + ui.client 指纹
    let beta = plugins[2].clone();
    assert_eq!(
        keys(&beta),
        vec![
            "id",
            "path",
            "source",
            "enabled",
            "version",
            "manifest",
            "displayName",
            "ui",
        ]
    );
    assert_eq!(beta["version"].as_str().unwrap(), "2.0.0");
    assert_eq!(
        serde_json::to_string(&beta["manifest"]).unwrap(),
        r#"{"id":"beta","name":"Beta 显示名","version":"2.0.0","apiVersion":2,"client":"ui/client.js","permissions":["tools","ui"]}"#
    );
    assert_eq!(beta["displayName"].as_str().unwrap(), "Beta 显示名");
    let rev = beta["ui"]["client"]["rev"]
        .as_str()
        .expect("client 有 rev")
        .to_owned();
    let parts: Vec<&str> = rev.split(':').collect();
    assert_eq!(parts.len(), 6, "rev = {rev}");
    assert_eq!(parts[0], "client.js");
    assert!(parts[1].parse::<f64>().unwrap() > 0.0, "rev = {rev}");
    assert!(parts[2].parse::<f64>().unwrap() > 0.0, "rev = {rev}");
    assert_eq!(parts[3], "10");
    assert_eq!(parts[4], "2.0.0");
    assert_eq!(parts[5], "tools,ui");
    let mut beta_without_rev = beta.clone();
    beta_without_rev["ui"]["client"]
        .as_object_mut()
        .unwrap()
        .remove("rev");
    assert_json(
        &beta_without_rev["ui"],
        &json!({"client": {"entry": "client.js", "permissions": ["tools", "ui"]}}),
        "ui 只含 client（没有 ui/index.html）",
    );

    // 坏 manifest：descriptor 带 error、照样 enabled，且不进 ui
    assert_eq!(
        plugins[3]["error"].as_str().unwrap(),
        "plugin.json apiVersion must be 2"
    );
    assert_eq!(
        keys(&plugins[3]),
        vec!["id", "path", "source", "enabled", "error"]
    );
    assert_eq!(
        body["errors"],
        json!([{
            "path": fixture.path_text("workspace/.meowcode/plugins/broken/index.js"),
            "error": "plugin.json apiVersion must be 2",
        }])
    );

    // 禁用插件：manifest 照读、没有 ui
    assert_eq!(
        keys(&plugins[4]),
        vec!["id", "path", "source", "enabled", "version", "manifest"]
    );

    // 大小写混排的 id：localeCompare(en) 下 off < Upper
    assert_eq!(plugins[5]["id"], json!("Upper"));
    assert_eq!(plugins[5]["displayName"], json!("Upper"));

    // 旧插件 + AI 自建标记：aiAuthored 在 ui 之前、没有 manifest
    assert_eq!(
        keys(&plugins[6]),
        vec!["id", "path", "source", "enabled", "aiAuthored"]
    );
    assert_eq!(plugins[6]["aiAuthored"], json!(true));

    // 内置插件：面板探测照做。`bp` 不在 builtin-meta 的三项里，Node 也不会给它
    // displayName/description/iconUrl——两边在这里逐字节一致；真实内置 id 的元数据
    // 见 `plugins_overview_fills_builtin_meta`。
    assert_eq!(
        keys(&plugins[7]),
        vec![
            "id", "path", "source", "enabled", "version", "manifest", "ui"
        ]
    );
    assert_eq!(
        plugins[7]["ui"],
        json!({"panel": {"title": "bp", "entry": "index.html"}})
    );

    // MCP：只有缺凭据的 server 有确定状态；禁用的 server 完全不出现
    assert_eq!(
        body["mcp"],
        json!({"need": {"status": "unconfigured", "toolCount": 0, "missingEnv": ["S7_TEST_MISSING_TOKEN"]}})
    );
    assert_eq!(body["mcpErrors"], json!([]));

    // 命令：markdown（user alpha 与 project Alpha 是两个名字）在前、按 localeCompare 排
    assert_eq!(
        body["commands"],
        json!([
            {"name": "alpha", "description": "user alpha", "source": "user"},
            {"name": "Alpha", "source": "project"},
            {"name": "zeta", "description": "z 命令", "source": "project"},
        ])
    );

    // 只接 GET：Node 的其余方法落到 404 兜底
    let (status, _, _) = get_method(&app, "POST", "/plugins").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

async fn get_method(app: &Router, method: &str, path: &str) -> (StatusCode, String, String) {
    let response = app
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
        .expect("router 必须能应答");
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        String::new(),
        String::from_utf8(bytes.to_vec()).unwrap_or_default(),
    )
}

// ---------------------------------------------------------------------------
// GET /marketplace/mine：标记 × 存在状态 × descriptors/mcp 运行状态
// ---------------------------------------------------------------------------

#[tokio::test]
async fn marketplace_mine_joins_markers_descriptors_and_mcp_status() {
    let _lock = env_lock().await;
    let fixture = Fixture::new("mine");
    let _builtin = EnvGuard::set(
        "MEOWCODE_BUILTIN_PLUGINS_DIR",
        Some(fixture.builtin.to_str().expect("临时目录必须是 UTF-8")),
    );
    let _plugins = EnvGuard::set("MEOWCODE_PLUGINS", Some(r#"{"disabled":[]}"#));
    let _missing = EnvGuard::set(MINE_MISSING_ENV, None);

    // 三个技能：两个有标记、一个是旧版导入（无标记，首次请求补标记）
    fixture.put(
        "home/.meowcode/skills/sk1/SKILL.md",
        "---\nname: 技能一\ndescription: 一\n---\nbody\n",
    );
    fixture.put(
        "home/.meowcode/skills/sk2/SKILL.md",
        "---\nname: 技能二\n---\nbody\n",
    );
    fixture.put(
        "home/.meowcode/skills/fresh/SKILL.md",
        "---\nname: 新建\ndescription: 新\n---\nbody\n",
    );

    // 手动插件：man 存在（头注释给显示名）；gone 的 target 不存在
    fixture.put(
        "home/.meowcode/plugins/man.ts",
        "// @meowcode name: 手工插件\nmodule.exports = () => {};\n",
    );

    // 手动 MCP：need 在 mcp.json 里且缺凭据；off 禁用；nowhere 不在配置里
    fixture.put(
        "home/.meowcode/mcp.json",
        r#"{"mcpServers":{"need":{"url":"https://example.com/mcp","headers":{"Authorization":"Bearer ${S7_MINE_MISSING}"}},"off":{"command":"x","enabled":false}}}"#,
    );

    let marker = |id: &str, kind: &str, added_at: &str, target: &str| {
        format!(r#"{{"id":"{id}","type":"{kind}","target":"{target}","addedAt":"{added_at}"}}"#)
    };
    fixture.put(
        "home/.meowcode/.marketplace/manual-skill-sk1.json",
        &marker("sk1", "skill", "2024-01-01T00:00:00.000Z", "skills/sk1"),
    );
    fixture.put(
        "home/.meowcode/.marketplace/manual-skill-sk2.json",
        &marker("sk2", "skill", "2024-01-02T00:00:00.000Z", "skills/sk2"),
    );
    fixture.put(
        "home/.meowcode/.marketplace/manual-plugin-man.json",
        &marker(
            "man",
            "plugin",
            "2024-01-03T00:00:00.000Z",
            "plugins/man.ts",
        ),
    );
    fixture.put(
        "home/.meowcode/.marketplace/manual-plugin-gone.json",
        &marker(
            "gone",
            "plugin",
            "2024-01-04T00:00:00.000Z",
            "plugins/gone.ts",
        ),
    );
    fixture.put(
        "home/.meowcode/.marketplace/manual-mcp-need.json",
        &marker("need", "mcp", "2024-01-05T00:00:00.000Z", "mcp.json"),
    );
    fixture.put(
        "home/.meowcode/.marketplace/manual-mcp-off.json",
        &marker("off", "mcp", "2024-01-06T00:00:00.000Z", "mcp.json"),
    );
    fixture.put(
        "home/.meowcode/.marketplace/manual-mcp-nowhere.json",
        &marker("nowhere", "mcp", "2024-01-07T00:00:00.000Z", "mcp.json"),
    );
    // 非法 id / 非法标记内容：跳过，不影响整条路由
    fixture.put(
        "home/.meowcode/.marketplace/manual-skill-BAD..id.json",
        &marker(
            "BAD..id",
            "skill",
            "2024-01-08T00:00:00.000Z",
            "skills/BAD..id",
        ),
    );
    fixture.put(
        "home/.meowcode/.marketplace/manual-skill-badtype.json",
        r#"{"id":"badtype","type":"skill","addedAt":1,"target":3}"#,
    );
    fixture.put(
        "home/.meowcode/.marketplace/manual-skill-noadd.json",
        r#"{"id":"noadd","type":"skill","target":"skills/sk1"}"#,
    );

    let app = fixture.app();
    let body = get_json(&app, "/marketplace/mine").await;
    assert_eq!(keys(&body), vec!["skills", "plugins", "mcp"]);

    // 排序：addedAt 倒序；fresh 是补标记写进去的（now 最新）
    let skills = body["skills"].as_array().unwrap();
    let skill_ids: Vec<&str> = skills
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect();
    assert_eq!(skill_ids, vec!["fresh", "sk2", "sk1"]);

    let mut fresh = skills[0].clone();
    let fresh_added = fresh["addedAt"].as_str().unwrap().to_owned();
    assert!(
        fresh_added.starts_with("20") && fresh_added.ends_with('Z'),
        "{fresh_added}"
    );
    fresh["addedAt"] = json!("<now>");
    assert_json(
        &fresh,
        &json!({
            "type": "skill",
            "id": "fresh",
            "addedAt": "<now>",
            "status": "ok",
            "name": "新建",
            "description": "新",
        }),
        "补标记的技能出现在首次响应里",
    );
    assert_json(
        &skills[1],
        &json!({
            "type": "skill",
            "id": "sk2",
            "addedAt": "2024-01-02T00:00:00.000Z",
            "status": "ok",
            "name": "技能二",
            "description": "",
        }),
        "缺 description 的技能在「我的」里 description 是空串",
    );
    assert_json(
        &skills[2],
        &json!({
            "type": "skill",
            "id": "sk1",
            "addedAt": "2024-01-01T00:00:00.000Z",
            "status": "ok",
            "name": "技能一",
            "description": "一",
        }),
        "手动标记的技能",
    );

    // 补标记的落盘字节与 Node 一致（紧凑、键序 id/type/target/addedAt）
    let written = std::fs::read_to_string(
        fixture
            .home
            .join(".meowcode/.marketplace/manual-skill-fresh.json"),
    )
    .expect("补标记必须写盘");
    assert!(
        written.starts_with(r#"{"id":"fresh","type":"skill","target":"skills/fresh","addedAt":""#)
    );
    assert!(written.ends_with("\"}"));

    // 插件：gone 缺文件；man 从描述符 join 出 displayName / enabled
    let plugins = body["plugins"].as_array().unwrap();
    assert_eq!(plugins.len(), 2);
    assert_json(
        &plugins[0],
        &json!({
            "type": "plugin",
            "id": "gone",
            "addedAt": "2024-01-04T00:00:00.000Z",
            "status": "missing",
            "enabled": false,
        }),
        "target 不存在的插件",
    );
    assert_eq!(
        keys(&plugins[1]),
        vec!["type", "id", "addedAt", "status", "displayName", "enabled"]
    );
    assert_eq!(plugins[1]["status"], json!("ok"));
    assert_eq!(plugins[1]["displayName"], json!("手工插件"));
    assert_eq!(plugins[1]["enabled"], json!(true));

    // MCP：nowhere 不在配置里；off 禁用；need 有确定状态 + oauthCapable
    let mcps = body["mcp"].as_array().unwrap();
    assert_eq!(mcps.len(), 3);
    assert_json(
        &mcps[0],
        &json!({
            "type": "mcp",
            "id": "nowhere",
            "addedAt": "2024-01-07T00:00:00.000Z",
            "status": "missing",
            "enabled": false,
        }),
        "不在 mcp.json 里的手动 MCP",
    );
    assert_json(
        &mcps[1],
        &json!({
            "type": "mcp",
            "id": "off",
            "addedAt": "2024-01-06T00:00:00.000Z",
            "status": "ok",
            "enabled": false,
        }),
        "enabled:false 的手动 MCP",
    );
    assert_eq!(
        keys(&mcps[2]),
        vec![
            "type",
            "id",
            "addedAt",
            "status",
            "enabled",
            "oauthCapable",
            "mcpStatus",
            "toolCount",
            "missingEnv",
        ]
    );
    assert_json(
        &mcps[2],
        &json!({
            "type": "mcp",
            "id": "need",
            "addedAt": "2024-01-05T00:00:00.000Z",
            "status": "ok",
            "enabled": true,
            "oauthCapable": true,
            "mcpStatus": "unconfigured",
            "toolCount": 0,
            "missingEnv": ["S7_MINE_MISSING"],
        }),
        "缺凭据的远程 MCP",
    );

    // 补标记只跑一次：之后新建的无标记技能不出现
    fixture.put(
        "home/.meowcode/skills/later/SKILL.md",
        "---\nname: 后来\ndescription: 不该出现\n---\nbody\n",
    );
    let second = get_json(&app, "/marketplace/mine").await;
    let ids: Vec<&str> = second["skills"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["fresh", "sk2", "sk1"]);
}

#[tokio::test]
async fn marketplace_mine_reports_broken_markers_as_invalid_request() {
    let _lock = env_lock().await;
    let fixture = Fixture::new("mine-broken");
    let _builtin = EnvGuard::set(
        "MEOWCODE_BUILTIN_PLUGINS_DIR",
        Some(fixture.builtin.to_str().expect("临时目录必须是 UTF-8")),
    );
    let _plugins = EnvGuard::set("MEOWCODE_PLUGINS", Some(r#"{"disabled":[]}"#));

    fixture.put("home/.meowcode/.marketplace/manual-skill-bad.json", "{oops");
    let app = fixture.app();
    let (status, content_type, body) = get(&app, "/marketplace/mine").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(content_type, "application/json; charset=utf-8");
    let parsed: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(parsed["error"]["code"], json!("invalid_request"));
    // Node 是 V8 的 JSON.parse 文案；这里只钉错误码（文案差异见模块文档）
    assert!(
        !parsed["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .is_empty(),
        "{body}"
    );

    // 同一棵树上 /plugins 不受影响
    let overview = get_json(&app, "/plugins").await;
    assert_eq!(overview["plugins"], json!([]));
}

// ---------------------------------------------------------------------------
// GET /plugins：内置插件补 builtin-meta.ts 的三段元数据
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plugins_overview_fills_builtin_meta() {
    let _lock = env_lock().await;
    let fixture = Fixture::new("builtin-meta");
    let _builtin = EnvGuard::set(
        "MEOWCODE_BUILTIN_PLUGINS_DIR",
        Some(fixture.builtin.to_str().expect("临时目录必须是 UTF-8")),
    );
    let _plugins = EnvGuard::set("MEOWCODE_PLUGINS", Some(r#"{"disabled":[]}"#));
    let _token_env = EnvGuard::set(MISSING_TOKEN_ENV, None);
    let _second_env = EnvGuard::set(SECOND_MISSING_ENV, None);

    for id in [
        "claude-code-hooks",
        "computer-control",
        "extension-authoring",
    ] {
        fixture.put(
            &format!("builtin/{id}/index.js"),
            "module.exports = () => {};\n",
        );
    }

    let app = fixture.app();
    let body = get_json(&app, "/plugins").await;
    let plugins = body["plugins"].as_array().expect("plugins 必须是数组");
    assert_eq!(plugins.len(), 3, "{body}");

    // 同 source 按 localeCompare；键序 = Node 的赋值序：三段紧跟 enabled。
    for (index, id) in [
        "claude-code-hooks",
        "computer-control",
        "extension-authoring",
    ]
    .iter()
    .enumerate()
    {
        assert_eq!(plugins[index]["id"], json!(id));
        // Node 的键序：基础四段 → displayName/description/iconUrl → 能力字段（非空才有）。
        // 电脑控制插件没有 MEOWCODE_COMPUTER_HOST 就什么都不注册，所以它没有能力字段。
        let mut expected_keys = vec![
            "id",
            "path",
            "source",
            "enabled",
            "displayName",
            "description",
            "iconUrl",
        ];
        match *id {
            "claude-code-hooks" => expected_keys.extend(["commandNames", "hookEvents"]),
            "extension-authoring" => expected_keys.extend(["toolNames", "hookEvents"]),
            _ => {}
        }
        assert_eq!(keys(&plugins[index]), expected_keys);
        assert_eq!(plugins[index]["source"], json!("builtin"));
        assert_eq!(plugins[index]["enabled"], json!(true));
    }

    assert_eq!(plugins[0]["displayName"], json!("Claude Code hooks 桥接"));
    assert_eq!(
        plugins[0]["description"],
        json!(
            "读取 ~/.claude 与工作区 .claude 下的 settings.json，把 Claude Code 生态的 hook 脚本桥接进 MeowCode：PreToolUse / PostToolUse / UserPromptSubmit / Stop / SessionStart 五个事件，退出码与 JSON stdout 语义与 Claude Code 一致。脚本即配即用，不需要时在插件页停用。"
        )
    );
    assert_eq!(
        plugins[0]["iconUrl"],
        json!(
            "data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCA0OCA0OCI+PHJlY3Qgd2lkdGg9IjQ4IiBoZWlnaHQ9IjQ4IiByeD0iMTIiIGZpbGw9IiMxODE4MTgiLz48ZyB0cmFuc2Zvcm09InRyYW5zbGF0ZSgxMS40LDExLjQpIHNjYWxlKDEuNTc1KSI+PGcgZmlsbD0iI2ZmNzA0MyI+PHBhdGggZD0ibTE0LjM3NSA2LjQ4LjQ5LjI4di4yMDlsLS4xNC40ODktNS45MzcgMS4zOTctLjU1OC0xLjM4N3ptMCAwIi8+PHBhdGggZD0ibTEyLjE1NSAyLjM3My42ODMuMTQzLjE4Mi4yMjQuMTczLjUzNS0uMDcyLjM0Mi0zLjk4MyA1LjQ0N0w3LjgxIDcuNzM3bDMuNjczLTQuODJ6Ii8+PHBhdGggZD0ibTguNzE5IDEuNTIyLjQxOS0uMjguMzQ5LjE0LjM0OS40OS0uOTU3IDUuNzQ4LS42NS0uNDQxLS4yNzktLjc2OS40OS00LjMzeiIvPjxwYXRoIGQ9Im00LjIzOSAxLjYxNC40My0uNTVMNC45NSAxbC41NTguMDgxLjI3NS4yMTYgMi4wMDQgNC40NDIuNzI0IDIuMTEtLjg0OC40NzEtMy4yMzEtNS44NjR6Ii8+PHBhdGggZD0ibTIuMTU0IDQuNjY1LS4xNC0uNTYuNDItLjQ4OC40ODguMDdoLjE0bDIuOTMzIDIuMTY1LjkwOC42OTggMS4yNTcuOTc4LS42OTggMS4xODctLjYyOS0uNDg5LS40MTktLjQxOS00LjA1LTIuODYzeiIvPjxwYXRoIGQ9Ik0xLjMxNiA4LjI5NiAxIDcuOTQ2di0uMzFsLjMxNi0uMTA4IDMuNTYyLjIxIDMuNDkxLjI3OS0uMTEzLjY5NS02LjY2LS4zNDZ6Ii8+PHBhdGggZD0iTTMuNDExIDExLjkzMWgtLjY5OGwtLjI3OC0uMzJ2LS4zODJsMS4xODYtLjgzOCA0LjgyLTMuMDY4LjQ4Ny44MzN6Ii8+PHBhdGggZD0ibTQuNzM4IDEzLjg4My0uMjguMDctLjQxOC0uMjEuMDctLjM1IDQuMTItNS40NDYuNTU4Ljc2OC0zLjA3MiA0LjA1eiIvPjxwYXRoIGQ9Im04LjIzIDE0LjU4MS0uMjEuMjgtLjQxOS4xNC0uMzQ5LS4yOC0uMjEtLjQyTDguMDkgOC42NDZsLjYyOS4wN3oiLz48cGF0aCBkPSJNMTEuNzkxIDEzLjA0NXYuNTU4bC0uMDcuMjEtLjI3OS4xNC0uNDg5LS4wNjYtMy4zNTYtNC45OTYgMS4zMzEtMS4wMTQgMS4xMTcgMi4wMjUuMTA1LjczM3oiLz48cGF0aCBkPSJtMTMuMzk4IDEyLjIwNy4wNy4zNDktLjIxLjI3OS0uMjEtLjA3LTEuMTg3LS44MzgtMS44MTUtMS42MDYtMS4zOTctLjk3OC40MTktMS4zMjYuNjk4LjQxOS40Mi43Njh6Ii8+PHBhdGggZD0ibTEyLjQ5IDguNjQ1IDEuNzQ2LjE0LjQxOS4yOC4yNzkuNDE4di4zMDJsLS43NjguMzI3LTMuOTExLS45NzgtMS42MDYtLjA3LjQxOS0xLjQ2NiAxLjExNy44Mzh6Ii8+PC9nPjwvZz48L3N2Zz4="
        )
    );

    assert_eq!(plugins[1]["displayName"], json!("电脑控制"));
    assert_eq!(
        plugins[1]["description"],
        json!(
            "让 agent 看到并操作这台电脑：截屏、鼠标点击、键盘输入、滚动、拖拽、窗口切换、剪贴板读写（10 个 computer_* 工具）。坐标以最近一次截图的像素空间为准并自动换算 DPI。启用插件即授权 agent 控机，时间线里每个动作可见可中止。"
        )
    );
    assert_eq!(
        plugins[1]["iconUrl"],
        json!(
            "data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCA0OCA0OCI+PHJlY3Qgd2lkdGg9IjQ4IiBoZWlnaHQ9IjQ4IiByeD0iMTIiIGZpbGw9IiMxODE4MTgiLz48cmVjdCB4PSIxMCIgeT0iMTIiIHdpZHRoPSIyOCIgaGVpZ2h0PSIxOSIgcng9IjIuNSIgZmlsbD0ibm9uZSIgc3Ryb2tlPSIjNENDMkZGIiBzdHJva2Utd2lkdGg9IjIuNCIvPjxwYXRoIGQ9Ik0yNCAzMXY2TTE3IDM3aDE0IiBmaWxsPSJub25lIiBzdHJva2U9IiM0Q0MyRkYiIHN0cm9rZS13aWR0aD0iMi40IiBzdHJva2UtbGluZWNhcD0icm91bmQiLz48Y2lyY2xlIGN4PSIyNCIgY3k9IjIxLjUiIHI9IjYuNSIgZmlsbD0ibm9uZSIgc3Ryb2tlPSIjNENDMkZGIiBzdHJva2Utd2lkdGg9IjIuMiIvPjxwYXRoIGQ9Ik0yNCAxM3YxN00xNS41IDIxLjVoMTciIHN0cm9rZT0iIzRDQzJGRiIgc3Ryb2tlLXdpZHRoPSIyLjIiIHN0cm9rZS1saW5lY2FwPSJyb3VuZCIvPjwvc3ZnPg=="
        )
    );

    assert_eq!(plugins[2]["displayName"], json!("技能与插件创作"));
    assert_eq!(
        plugins[2]["description"],
        json!(
            "让 AI 直接帮你新建技能或插件：技能写入 ~/.meowcode/skills 并即刻可用，插件写入 ~/.meowcode/plugins 后热重载加载。插件是任意代码，创建前会弹审批。"
        )
    );
    assert_eq!(
        plugins[2]["iconUrl"],
        json!(
            "data:image/svg+xml;base64,PHN2ZyB4bWxucz0iaHR0cDovL3d3dy53My5vcmcvMjAwMC9zdmciIHZpZXdCb3g9IjAgMCA0OCA0OCI+PHJlY3Qgd2lkdGg9IjQ4IiBoZWlnaHQ9IjQ4IiByeD0iMTIiIGZpbGw9IiMxODE4MTgiLz48ZyB0cmFuc2Zvcm09InRyYW5zbGF0ZSgxMS40LDExLjQpIHNjYWxlKDEuMDUpIiBmaWxsPSJub25lIiBzdHJva2U9IiNGNUM0NTEiIHN0cm9rZS13aWR0aD0iMiIgc3Ryb2tlLWxpbmVjYXA9InJvdW5kIiBzdHJva2UtbGluZWpvaW49InJvdW5kIj48cGF0aCBkPSJNOS45MzcgMTUuNUEyIDIgMCAwIDAgOC41IDE0LjA2M2wtNi4xMzUtMS41ODJhLjUuNSAwIDAgMSAwLS45NjJMOC41IDkuOTM2QTIgMiAwIDAgMCA5LjkzNyA4LjVsMS41ODItNi4xMzVhLjUuNSAwIDAgMSAuOTYzIDBMMTQuMDYzIDguNUEyIDIgMCAwIDAgMTUuNSA5LjkzN2w2LjEzNSAxLjU4MWEuNS41IDAgMCAxIDAgLjk2NEwxNS41IDE0LjA2M2EyIDIgMCAwIDAtMS40MzcgMS40MzdsLTEuNTgyIDYuMTM1YS41LjUgMCAwIDEtLjk2MyAweiIvPjxwYXRoIGQ9Ik0yMCAzdjQiLz48cGF0aCBkPSJNMjIgNWgtNCIvPjxwYXRoIGQ9Ik00IDE3djIiLz48cGF0aCBkPSJNNSAxOEgzIi8+PC9nPjwvc3ZnPg=="
        )
    );
}

#[tokio::test]
async fn both_routes_require_the_server_token() {
    let fixture = Fixture::new("auth");
    let app = fixture.app();
    for path in ["/plugins", "/marketplace/mine"] {
        let response = app
            .clone()
            .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
}
