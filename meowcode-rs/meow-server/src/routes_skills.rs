//! `GET /skills` 的处理器（↔ `src/server/server.ts:4020`）。
//!
//! 已安装技能列表：输入框「+ → 技能」与 `/` 面板的数据源。三个发现根按
//! project → user → builtin 排，同名先到先得；`cwd` 缺省落到 `pluginsWorkspace`。
//!
//! 挂进 `lib.rs::build` 的 `.route("/skills", get(routes_skills::skills))` 由主会话统一做，
//! 这里只提供 `State<AppState>` 形态的处理器。

use std::path::PathBuf;

use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::response::Response;
use meow_protocol::ErrorBody;
use meow_store::js;
use meow_store::skills::{self, DiscoverOptions, SkillRoot, SkillSource};
use serde::Serialize;

use crate::{AppState, json_response};

/// `{ skills: [...] }`——键序是契约：比的是序列化后的字符串。
#[derive(Serialize)]
struct SkillsResponse {
    skills: Vec<SkillItem>,
}

/// 一条技能的响应形状。`iconUrl` 只在有图标时出现（↔ `...(iconUrl ? { iconUrl } : {})`）。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SkillItem {
    /// 技能目录名（↔ `path.basename(path.dirname(skill.path))`），不是 frontmatter 的 `name`。
    id: String,
    name: String,
    description: String,
    source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    icon_url: Option<String>,
}

/// GET /skills?cwd=… → `{ skills: [{ id, name, description, source, iconUrl? }] }`
pub async fn skills(State(state): State<AppState>, RawQuery(query): RawQuery) -> Response {
    let cwd = resolve_cwd(&state, query_param(query.as_deref(), "cwd").as_deref());
    let home_dir = state.inner.home_dir.clone();
    // 内置技能（AI 自建能力等）随包分发，不需要安装；优先级最低，同名时让位给用户/项目技能
    let builtin_dir = skills::builtin_skills_dir();

    let found = tokio::task::spawn_blocking(move || {
        let mut roots = vec![
            SkillRoot::new(cwd.join(".meowcode").join("skills"), SkillSource::Project),
            SkillRoot::new(home_dir.join(".meowcode").join("skills"), SkillSource::User),
        ];
        if let Some(dir) = builtin_dir {
            roots.push(SkillRoot::new(dir, SkillSource::Builtin));
        }
        // 技能选择器要把缺 description 的条目也列出来
        let options = DiscoverOptions {
            allow_missing_description: true,
            exclude: None,
        };
        skills::discover_skills(&roots, &options)
            .into_iter()
            .map(|skill| SkillItem {
                id: skill.id(),
                name: skill.name,
                description: skill.description,
                source: skill.source.as_str(),
                icon_url: skills::skill_icon_data_url(&skill.path),
            })
            .collect::<Vec<_>>()
    })
    .await;

    match found {
        Ok(items) => json_response(StatusCode::OK, &SkillsResponse { skills: items }),
        // Node 路由链最外层的 catch-all：分支里抛出的任何错误都回 400 `invalid_request`
        Err(error) => invalid_request(error),
    }
}

fn invalid_request(message: impl std::fmt::Display) -> Response {
    json_response(
        StatusCode::BAD_REQUEST,
        &ErrorBody::new("invalid_request", message.to_string()),
    )
}

/// `query.get("cwd")?.trim() || pluginsWorkspace`：trim 后为空就回落到配置里的 workspace。
fn resolve_cwd(state: &AppState, raw: Option<&str>) -> PathBuf {
    raw.map(js::trim_js)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| state.inner.workspace.clone())
}

/// `URLSearchParams.get(name)` 的等价物：与 `routes.rs` 里的同名函数同口径
/// （`+` 视为空格，百分号解码按 UTF-8，非法转义原样保留，同名多个取第一个）。
/// `routes.rs` 里那份是私有的，这条路由暂时自带一份。
fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    let query = query?;
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .find_map(|pair| {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(&key.replace('+', " ")) == name)
                .then(|| percent_decode(&value.replace('+', " ")))
        })
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let Ok(byte) = u8::from_str_radix(&input[index + 1..index + 3], 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_params_follow_url_search_params() {
        assert_eq!(
            query_param(Some("cwd=D%3A%2Fwork"), "cwd").as_deref(),
            Some("D:/work")
        );
        assert_eq!(
            query_param(Some("cwd=%20%20&cwd=second"), "cwd").as_deref(),
            Some("  ")
        );
        assert_eq!(query_param(Some("flag"), "flag").as_deref(), Some(""));
        assert_eq!(query_param(Some("cwd=x"), "missing"), None);
        assert_eq!(query_param(None, "cwd"), None);
    }
}
