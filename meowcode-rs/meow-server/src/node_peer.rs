//! 薄 Node 插件宿主：主路模式下 Rust 是唯一服务端，但插件 JS 执行仍在 Node。
//!
//! 地址由桌面主进程经 stdin 控制行 `{"type":"peer","url":"http://127.0.0.1:<port>"}`
//! 注入（Node 就绪后发；Node 退出 / 重启时改发 null）。未注入（契约测试、纯 Rust
//! 冒烟、以及 Node 还没起来的那一小段）时所有入口回 `None`，调用方走本地静态兜底。
//!
//! 只走本机回环：客户端显式 `no_proxy()`，鉴权与 Node 同一个 `MEOWCODE_SERVER_TOKEN`。
//! 用 blocking 客户端是因为工具执行面是同步 trait（actor 线程里没有可用的 async 上下文
//! 去 `block_on`）。

use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

fn slot() -> &'static Mutex<Option<String>> {
    static SLOT: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// 主进程注入 / 撤销 Node 地址。空串与 `None` 都视为「没有宿主」。
pub fn set_url(url: Option<String>) {
    let mut slot = slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = url
        .map(|url| url.trim().trim_end_matches('/').to_owned())
        .filter(|url| !url.is_empty());
    // 换了宿主（或摘掉）：工具快照立即失效，别把旧进程的注册表缓存下来
    *tools_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

pub fn url() -> Option<String> {
    slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

fn client() -> reqwest::blocking::Client {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::blocking::Client::builder()
                .no_proxy()
                // 宿主机同在本机回环：连不上要尽快失败，不能占住调用线程
                .connect_timeout(Duration::from_secs(2))
                .build()
                .expect("the loopback HTTP client must build")
        })
        .clone()
}

#[derive(Debug, Clone)]
pub struct PeerReply {
    pub status: u16,
    pub content_type: Option<String>,
    pub body: String,
}

fn request(
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
    raw_body: Option<Vec<u8>>,
    timeout: Duration,
) -> Option<PeerReply> {
    let base = url()?;
    let token = std::env::var("MEOWCODE_SERVER_TOKEN").ok()?;
    // reqwest::blocking 在 tokio 上下文里静默丢内部 runtime 会 panic；放到无 runtime 的
    // 独立线程里发。调用方本身也是阻塞面（路由 / 同步工具执行），代价只是一次线程切换。
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let mut builder = client()
                    .request(method, format!("{base}{path}"))
                    .timeout(timeout)
                    .header("authorization", format!("Bearer {token}"));
                if let Some(body) = body {
                    builder = builder.json(&body);
                } else if let Some(raw) = raw_body {
                    builder = builder.header("content-type", "application/json").body(raw);
                }
                let response = match builder.send() {
                    Ok(response) => response,
                    Err(error) => {
                        eprintln!("[meow-server] plugin host request failed ({path}): {error}");
                        return None;
                    }
                };
                let status = response.status().as_u16();
                let content_type = response
                    .headers()
                    .get("content-type")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                let body = response.text().ok()?;
                Some(PeerReply {
                    status,
                    content_type,
                    body,
                })
            })
            .join()
            .ok()
            .flatten()
    })
}

/// 代理一条插件运行态读写：原样返回状态码与正文，交给路由层透传。
pub fn proxy_get(path: &str) -> Option<PeerReply> {
    request(
        reqwest::Method::GET,
        path,
        None,
        None,
        Duration::from_secs(15),
    )
}

pub fn proxy_post(path: &str, body: &[u8]) -> Option<PeerReply> {
    request(
        reqwest::Method::POST,
        path,
        None,
        Some(body.to_vec()),
        Duration::from_secs(30),
    )
}

/// `commandIndex.resolve`：`Some(None)` = 宿主明确未命中；`None` = 没有宿主 / 调用失败。
pub fn resolve_command(text: &str) -> Option<Option<String>> {
    let reply = request(
        reqwest::Method::POST,
        "/internal/command-resolve",
        Some(json!({ "text": text })),
        None,
        Duration::from_secs(15),
    )?;
    if reply.status != 200 {
        return None;
    }
    let value: Value = serde_json::from_str(&reply.body).ok()?;
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        eprintln!("[meow-server] plugin command resolve failed: {error}");
        return None;
    }
    match value.get("expanded") {
        Some(Value::String(text)) => Some(Some(text.clone())),
        Some(Value::Null) | None => Some(None),
        _ => None,
    }
}

/// 工具注册表的短缓存：每个写类工具的调用都会查一次「是否动态工具」，
/// 不能每次都走一遍本机 HTTP；插件装卸 1s 内生效即可。
fn tools_cache() -> &'static Mutex<Option<(Instant, Value)>> {
    static CACHE: OnceLock<Mutex<Option<(Instant, Value)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

/// `/internal/plugins/tools` 的文档（1s 缓存）。
fn tools_document() -> Option<Value> {
    {
        let cache = tools_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((at, value)) = cache.as_ref()
            && at.elapsed() < Duration::from_secs(1)
        {
            return Some(value.clone());
        }
    }
    let reply = proxy_get("/internal/plugins/tools")?;
    if reply.status != 200 {
        return None;
    }
    let value: Value = serde_json::from_str(&reply.body).ok()?;
    *tools_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((Instant::now(), value.clone()));
    Some(value)
}

/// 宿主里当前可见的动态工具定义（含插件三件套，Node 已按缓存治理排好序）。
pub fn dynamic_tool_definitions() -> Option<Vec<Value>> {
    tools_document()?
        .get("definitions")
        .and_then(Value::as_array)
        .cloned()
}

/// 动态工具是否注册在宿主里，以及是否需要逐调用审批。
pub fn dynamic_tool_approval(name: &str) -> Option<bool> {
    let value = tools_document()?;
    let approvals = value.get("requiresApproval")?.as_object()?;
    // 键不存在 = 宿主没注册这个工具；值不是布尔时按「需要审批」处理（宁严勿松）
    approvals
        .get(name)
        .map(|value| value.as_bool().unwrap_or(true))
}

/// 把一次动态工具调用转给宿主执行；`Some(Err)` = 宿主执行失败（工具结果文案）。
pub fn execute_dynamic_tool(
    name: &str,
    input: &str,
    workspace: &str,
    allow_outside_workspace: bool,
    vision: bool,
) -> Option<Result<Value, String>> {
    let input: Value = serde_json::from_str(input).unwrap_or(Value::Null);
    let reply = request(
        reqwest::Method::POST,
        "/internal/tools/execute",
        Some(json!({
            "name": name,
            "input": input,
            "workspace": workspace,
            "allowOutsideWorkspace": allow_outside_workspace,
            "vision": vision,
        })),
        None,
        Duration::from_secs(600),
    )?;
    let value: Value = serde_json::from_str(&reply.body).ok()?;
    if reply.status != 200 {
        // Node 的 `sendError` 形状是 `{ error: { code, message } }`
        let message = value
            .pointer("/error/message")
            .and_then(Value::as_str)
            .or_else(|| value.get("message").and_then(Value::as_str))
            .unwrap_or("the plugin host rejected the tool call");
        return Some(Err(message.to_owned()));
    }
    Some(Ok(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_url_is_normalized_and_cleared() {
        set_url(Some("http://127.0.0.1:1234/".to_owned()));
        assert_eq!(url().as_deref(), Some("http://127.0.0.1:1234"));
        set_url(Some("   ".to_owned()));
        assert_eq!(url(), None);
        set_url(Some("http://127.0.0.1:1".to_owned()));
        set_url(None);
        assert_eq!(url(), None);
    }
}
