//! magpie 覆盖层并入服务商表（↔ `server.ts` 的 `readMagpieProviders` / `readProvidersFromEnv`）。
//!
//! 生产里桌面端把 magpie 模型写进 `MEOWCODE_MAGPIE_FILE`（env 有 Windows 32767 上限），
//! 服务端启动时要按 Node 的过滤/映射/去重规则并进 `MEOWCODE_PROVIDERS`，否则设置里选中的
//! `magpie/…` 激活项在 Rust 会解析失败、静默回落到第一条服务商。

use std::fs;

use serde_json::json;

fn set_env(key: &str, value: &str) {
    // SAFETY: 本测试进程独占，进入断言前一次写完
    unsafe { std::env::set_var(key, value) }
}

#[test]
fn magpie_overlay_is_merged_with_node_rules() {
    let dir = std::env::temp_dir().join(format!("meow-magpie-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("magpie.json");
    fs::write(
        &file,
        json!({
            "providers": [
                {
                    "id": "magpie/bridge/model-a",
                    "name": "",
                    "baseUrl": "http://127.0.0.1:3425/v1",
                    "model": "vendor/model-a",
                    "displayName": "Model A",
                    "contextWindow": 200000,
                    "maxTokens": -1,
                    "inputModalities": ["text", "image", "audio"],
                    "extraHeaders": { "x-one": "a\r\nb", "x-two": 3 },
                    "enabled": true
                },
                { "id": "magpie/bridge/model-a", "baseUrl": "http://localhost:1", "model": "dup" },
                { "id": "magpie/remote/model-b", "baseUrl": "https://example.com/v1", "model": "x" },
                { "id": "other/model-c", "baseUrl": "http://127.0.0.1:1/v1", "model": "x" },
                { "id": "magpie/bridge/model-d", "baseUrl": "http://[::1]:9", "model": " " }
            ]
        })
        .to_string(),
    )
    .unwrap();
    let file_text = file.to_string_lossy().into_owned();
    set_env("MEOWCODE_MAGPIE_FILE", &file_text);
    set_env(
        "MEOWCODE_PROVIDER_PREFS",
        &json!({ "magpie/bridge/model-a": { "reasoningEffort": "high" } }).to_string(),
    );
    set_env(
        "MEOWCODE_PROVIDERS",
        &json!([
            { "id": "own-1", "baseUrl": "https://api.example.com", "model": "m", "enabled": true },
            { "id": "magpie/bridge/model-a", "baseUrl": "https://stale.example.com", "model": "old" }
        ])
        .to_string(),
    );
    set_env("MEOWCODE_PROVIDER_ID", "magpie/bridge/model-a");

    meow_server::provider_registry::reseed_from_env();
    let providers = meow_server::provider_registry::providers();
    let ids: Vec<&str> = providers
        .iter()
        .filter_map(|provider| provider.get("id").and_then(|id| id.as_str()))
        .collect();
    // 同名旧记录被覆盖层替换；非回环 / 非 magpie / 空 model 的条目被丢掉
    assert_eq!(ids, vec!["own-1", "magpie/bridge/model-a"]);

    let magpie = &providers[1];
    assert_eq!(magpie["name"], "Magpie");
    assert_eq!(magpie["protocol"], "openai-chat-completions");
    assert_eq!(magpie["authStyle"], "none");
    assert_eq!(magpie["reasoningEffort"], "high");
    assert_eq!(magpie["contextWindow"], 200000);
    // 负数 maxTokens 不输出；模态只留 text/image；换行压成一个空格
    assert!(magpie.get("maxTokens").is_none());
    assert_eq!(magpie["inputModalities"], json!(["text", "image"]));
    assert_eq!(magpie["extraHeaders"]["x-one"], "a b");
    assert!(magpie["extraHeaders"].get("x-two").is_none());

    let active = meow_server::provider_registry::active_provider().expect("an active provider");
    assert_eq!(active["id"], "magpie/bridge/model-a");

    unsafe {
        for key in [
            "MEOWCODE_MAGPIE_FILE",
            "MEOWCODE_PROVIDER_PREFS",
            "MEOWCODE_PROVIDERS",
            "MEOWCODE_PROVIDER_ID",
        ] {
            std::env::remove_var(key);
        }
    }
    let _ = fs::remove_dir_all(&dir);
}
