//! 学习产物路由：`GET /learning/items`、`POST /learning/skill`、`POST /learning/clear`
//! （↔ `src/server/server.ts:4860-4904`、`runtime.learningSnapshot` / `manageLearnedSkill` /
//! `clearLearning` 与 `src/agent/learning/index.ts`）。
//!
//! 这三条只依赖磁盘：两层学习根（`<workspace>/.meowcode/learning` 与
//! `<home>/.meowcode/learning`）和 `state.json` 指向的当前会话。Node 的
//! `LearningController.snapshot()` 在「有当前会话」时先 `setWorkspace(session.cwd)`，
//! 这里用 `meow_store::active_cwd` 复刻同一条选择（含启动时「工作区里最近更新的会话」回落）。
//!
//! `learningSnapshot()` 的响应键序（`enabled` / `profile` / `guidelines` / `skills` / `ledger` /
//! `journal` / `dailyCalls`）就是 Node 对象字面量的顺序；数组的拼接顺序与账本展开顺序也照抄：
//! profile = user ++ project、guidelines = project ++ user、skills = project ++ user、
//! ledger = {...user, ...project}。所以这里全部用 `meow_session::json` 的 `JsValue` 拼装，
//! 不用 serde 的结构体（字段顺序会变成声明序而不是 Node 的插入序）。
//!
//! `POST /learning/skill` 的三次写操作在 Node 里是：
//!  - delete → `deleteLearnedSkill` + 一帧 `journal`（`reason: "removed from settings"`）；
//!  - reactivate → `setSkillStatus(root, name, "tentative")`；
//!  - rollback → `rollbackSkill` + 一帧 `journal`（`reason: "manual rollback"`）。
//!
//! journal 的 `id` / `ts` 由 `RandomIds` / `SystemClock` 生成，与 Node 的
//! `randomUUID().slice(0, 8)` / `new Date().toISOString()` 同形；契约里这两项按占位符比对。
//!
//! 契约：`meowcode-rs/fixtures/routes-batch2/cases.json` +
//! `scripts/rust-routes-batch2-contract.mjs` + `tests/routes_batch2_contract.rs`。

use std::path::{Path, PathBuf};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;

use meow_learning::LearningScope;
use meow_protocol::ErrorBody;
use meow_session::json::{JsObject, JsValue};
use meow_session::{RandomIds, SystemClock};

use crate::{AppState, json_response, json_text};

fn error(status: StatusCode, code: &str, message: impl Into<String>) -> Response {
    json_response(status, &ErrorBody::new(code, message))
}

fn invalid_request(message: impl Into<String>) -> Response {
    error(StatusCode::BAD_REQUEST, "invalid_request", message)
}

/// `runtime.current?.cwd ?? options.workspace`：当前会话的 cwd 优先，没有会话就用工作区。
///
/// 会话头里的 cwd 可能是 `D:/work` 这种正斜杠写法；Node 的 `path.join` 会把它归一成宿主
/// 分隔符（技能条目的 `path` 字段按归一后的形态落盘），这里照做。Windows 之外不做替换。
fn learning_workspace(state: &AppState) -> PathBuf {
    let workspace =
        meow_store::active_cwd(state.inner.catalog.sessions_dir(), &state.inner.workspace)
            .map(PathBuf::from)
            .unwrap_or_else(|| state.inner.workspace.clone());
    #[cfg(windows)]
    {
        PathBuf::from(workspace.to_string_lossy().replace('/', "\\"))
    }
    #[cfg(not(windows))]
    {
        workspace
    }
}

fn traits_of(profile: &JsValue) -> Vec<JsValue> {
    profile
        .get("traits")
        .and_then(JsValue::as_array)
        .map(<[JsValue]>::to_vec)
        .unwrap_or_default()
}

fn items_of(guidelines: &JsValue) -> Vec<JsValue> {
    guidelines
        .get("items")
        .and_then(JsValue::as_array)
        .map(<[JsValue]>::to_vec)
        .unwrap_or_default()
}

fn adaptation_of(ledger: &JsValue) -> Option<&JsValue> {
    ledger.get("perAdaptation")
}

/// `learningController.snapshot()`：两层产物按 Node 的拼接顺序合成一个对象。
fn snapshot(workspace: &Path, home: &Path) -> JsValue {
    let roots = meow_learning::learning_roots(workspace, home);
    let project_profile = meow_learning::read_profile(&roots.project);
    let user_profile = meow_learning::read_profile(&roots.user);
    let project_guidelines = meow_learning::read_guidelines(&roots.project);
    let user_guidelines = meow_learning::read_guidelines(&roots.user);
    let project_ledger = meow_learning::read_ledger(&roots.project);
    let user_ledger = meow_learning::read_ledger(&roots.user);
    let project_skills = meow_learning::list_learned_skills(&roots.project);
    let user_skills = meow_learning::list_learned_skills(&roots.user);
    let journal = meow_learning::read_journal(&roots.project, 50);

    let mut profile = traits_of(&user_profile);
    profile.extend(traits_of(&project_profile));

    let mut guidelines = items_of(&project_guidelines);
    guidelines.extend(items_of(&user_guidelines));

    let mut skills = Vec::with_capacity(project_skills.len() + user_skills.len());
    for (scope, list) in [
        (LearningScope::Project, project_skills),
        (LearningScope::User, user_skills),
    ] {
        for skill in list {
            let JsValue::Object(mut object) = skill.to_json() else {
                continue;
            };
            object.set("scope", JsValue::string(scope.as_str()));
            skills.push(JsValue::Object(object));
        }
    }

    let mut ledger = JsObject::new();
    for source in [&user_ledger, &project_ledger] {
        if let Some(JsValue::Object(entries)) = adaptation_of(source) {
            for (key, value) in entries.iter() {
                ledger.set(key, value.clone());
            }
        }
    }

    let mut object = JsObject::new();
    object.set(
        "enabled",
        // 跟 `PUT /config/learning` 走；env 只在 RuntimeSettings 构造时作初值
        JsValue::Bool(
            crate::runtime_settings::RuntimeSettings::shared().learning_enabled()
                && !workspace.as_os_str().is_empty(),
        ),
    );
    object.set("profile", JsValue::Array(profile));
    object.set("guidelines", JsValue::Array(guidelines));
    object.set("skills", JsValue::Array(skills));
    object.set("ledger", JsValue::Object(ledger));
    object.set("journal", JsValue::Array(journal));
    object.set(
        "dailyCalls",
        project_ledger
            .get("dailyCalls")
            .cloned()
            .unwrap_or(JsValue::Null),
    );
    JsValue::Object(object)
}

/// GET /learning/items → 设置页的只读快照。
///
/// Node 的 `runtime.learningSnapshot()` 任何读取失败都退化成默认值，`catch` 分支实际上到不了；
/// 这里同样只回 200。
pub async fn learning_items(State(state): State<AppState>) -> Response {
    let workspace = learning_workspace(&state);
    let home = state.inner.home_dir.clone();
    let payload = tokio::task::spawn_blocking(move || snapshot(&workspace, &home)).await;
    match payload {
        Ok(value) => match value.stringify() {
            Some(text) => json_text(StatusCode::OK, text),
            None => error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "snapshot_failed",
                "could not read learning state",
            ),
        },
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "snapshot_failed",
            "could not read learning state",
        ),
    }
}

/// 只接受 `delete` / `reactivate` / `rollback` 三个动作。
fn parse_action(raw: Option<&serde_json::Value>) -> Option<&'static str> {
    match raw?.as_str()? {
        "delete" => Some("delete"),
        "reactivate" => Some("reactivate"),
        "rollback" => Some("rollback"),
        _ => None,
    }
}

fn parse_scope(raw: Option<&serde_json::Value>) -> Option<LearningScope> {
    match raw?.as_str()? {
        "user" => Some(LearningScope::User),
        "project" => Some(LearningScope::Project),
        _ => None,
    }
}

fn journal_entry(action: &str, scope: LearningScope, name: &str, reason: &str) -> JsObject {
    let mut entry = JsObject::new();
    entry.set("action", JsValue::string(action));
    entry.set("scope", JsValue::string(scope.as_str()));
    entry.set("kind", JsValue::string("skill"));
    entry.set("name", JsValue::string(name));
    entry.set("revision", JsValue::Number(0.0));
    entry.set("actor", JsValue::string("model"));
    entry.set("reason", JsValue::string(reason));
    entry
}

fn manage_skill(root: &Path, action: &str, scope: LearningScope, name: &str) -> bool {
    match action {
        "delete" => {
            let removed = meow_learning::delete_learned_skill(root, name);
            if removed {
                let mut clock = SystemClock;
                let mut ids = RandomIds::default();
                let _ = meow_learning::append_journal(
                    root,
                    &journal_entry("rollback", scope, name, "removed from settings"),
                    &mut clock,
                    &mut ids,
                );
            }
            removed
        }
        "reactivate" => meow_learning::set_skill_status(root, name, "tentative").unwrap_or(false),
        _ => {
            let done = meow_learning::rollback_skill(root, name).unwrap_or(false);
            if done {
                let mut clock = SystemClock;
                let mut ids = RandomIds::default();
                let _ = meow_learning::append_journal(
                    root,
                    &journal_entry("rollback", scope, name, "manual rollback"),
                    &mut clock,
                    &mut ids,
                );
            }
            done
        }
    }
}

/// POST /learning/skill ← `{ action, scope, name }` → `{ ok }`。
///
/// 校验顺序照抄 Node：三个字段都必须合法，否则 400 `invalid_request`
/// （"action, scope and name are required"）。之后 `manageLearnedSkill` 的失败一律折叠成
/// `{ ok: false }`，不再区分「名字不存在 / 没有历史版本 / IO 错」。
pub async fn learning_skill(State(state): State<AppState>, body: Bytes) -> Response {
    let parsed: serde_json::Value = if body.is_empty() {
        serde_json::Value::Object(serde_json::Map::new())
    } else {
        match serde_json::from_slice(&body) {
            Ok(value) => value,
            // Node 的 JSON.parse 文案是 V8 版本相关的，契约不覆盖这一支
            Err(_) => return invalid_request("invalid JSON body"),
        }
    };
    let Some(fields) = parsed.as_object() else {
        return invalid_request("action, scope and name are required");
    };
    let action = parse_action(fields.get("action"));
    let scope = parse_scope(fields.get("scope"));
    let name = fields.get("name").and_then(serde_json::Value::as_str);
    let (Some(action), Some(scope), Some(name)) = (action, scope, name) else {
        return invalid_request("action, scope and name are required");
    };
    if meow_store::js::trim_js(name).is_empty() {
        return invalid_request("action, scope and name are required");
    }

    let workspace = learning_workspace(&state);
    let home = state.inner.home_dir.clone();
    let name = name.to_owned();
    let ok = tokio::task::spawn_blocking(move || {
        let root = meow_learning::learning_root_for(scope, &workspace, &home);
        manage_skill(&root, action, scope, &name)
    })
    .await
    .unwrap_or(false);

    let mut object = JsObject::new();
    object.set("ok", JsValue::Bool(ok));
    match JsValue::Object(object).stringify() {
        Some(text) => json_text(StatusCode::OK, text),
        None => json_response(StatusCode::OK, &serde_json::json!({ "ok": ok })),
    }
}

/// POST /learning/clear → `{ cleared: ["project", "user"] }`。
///
/// Node 的顺序是先 project 后 user；两层都清完才返回，单项的 IO 失败被吞掉。
pub async fn learning_clear(State(state): State<AppState>) -> Response {
    let workspace = learning_workspace(&state);
    let home = state.inner.home_dir.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let roots = meow_learning::learning_roots(&workspace, &home);
        meow_learning::clear_learning_root(&roots.project);
        meow_learning::clear_learning_root(&roots.user);
    })
    .await;
    json_response(
        StatusCode::OK,
        &serde_json::json!({ "cleared": ["project", "user"] }),
    )
}
