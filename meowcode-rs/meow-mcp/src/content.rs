//! MCP 的 content blocks → `ToolResult`。
//!
//! 对齐 `src/plugins/mcp.ts` 的 `mcpContentToResult`：
//!
//! - `text` → 直接拼进输出；
//! - `image` / `audio` → 转成附件（`images`），同时在文本里留一行
//!   `[<type>: <mime>, <bytes> bytes]`（字节数按 base64 长度 × 3/4 四舍五入）；
//! - `resource` → 有 `text` 就内联，没有就给 `[resource: <uri>]`（uri 缺失写 `unknown`）；
//! - `resource_link` → `[resource link: <uri> (<name>)]`，`name` 为假值时不带括号；
//! - 其他形态 → `[<type> block]`，`type` 为假值时写 `unknown`。
//!
//! 输出键序固定为 `output` → `ok` → `images`（`images` 只在有附件时出现）。

use serde_json::{Map, Value};

use crate::js::{is_truthy, js_nullish_string, js_to_string, utf16_len};

/// 工具结果附带的图片（base64，不含 `data:` 前缀）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolImage {
    pub data: String,
    pub mime_type: String,
}

/// `ToolResult` 中 MCP 会用到的子集。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolResult {
    pub output: String,
    pub ok: bool,
    pub images: Vec<ToolImage>,
}

impl ToolResult {
    pub fn ok(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            ok: true,
            images: Vec::new(),
        }
    }

    pub fn failed(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            ok: false,
            images: Vec::new(),
        }
    }

    /// `{ output, ok, images? }`：键序与 Node 的对象展开一致。
    pub fn to_value(&self) -> Value {
        let mut out = Map::new();
        out.insert("output".to_owned(), Value::String(self.output.clone()));
        out.insert("ok".to_owned(), Value::Bool(self.ok));
        if !self.images.is_empty() {
            out.insert(
                "images".to_owned(),
                Value::Array(
                    self.images
                        .iter()
                        .map(|image| {
                            let mut entry = Map::new();
                            entry.insert("data".to_owned(), Value::String(image.data.clone()));
                            entry.insert(
                                "mimeType".to_owned(),
                                Value::String(image.mime_type.clone()),
                            );
                            Value::Object(entry)
                        })
                        .collect(),
                ),
            );
        }
        Value::Object(out)
    }
}

/// `Math.round((data.length * 3) / 4)`：`data.length` 是 UTF-16 码元数。
fn base64_byte_estimate(data: &str) -> u64 {
    ((utf16_len(data) as f64) * 3.0 / 4.0).round() as u64
}

/// `mcpContentToResult(result)`。
///
/// `result` 是 `tools/call` 的原始结果（`{ content?, isError? }`）。
pub fn mcp_content_to_result(result: &Value) -> ToolResult {
    let blocks = result
        .get("content")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();

    let mut texts: Vec<String> = Vec::new();
    let mut images: Vec<ToolImage> = Vec::new();

    for block in blocks {
        let block_type = block.get("type");
        let type_text = block_type.and_then(Value::as_str);
        match type_text {
            Some("text") if block.get("text").is_some_and(Value::is_string) => {
                texts.push(block["text"].as_str().unwrap_or_default().to_owned());
            }
            Some("image" | "audio") if block.get("data").is_some_and(Value::is_string) => {
                let data = block["data"].as_str().unwrap_or_default();
                let mime = block
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("application/octet-stream")
                    .to_owned();
                images.push(ToolImage {
                    data: data.to_owned(),
                    mime_type: mime.clone(),
                });
                texts.push(format!(
                    "[{}: {mime}, {} bytes]",
                    type_text.unwrap_or_default(),
                    base64_byte_estimate(data)
                ));
            }
            Some("resource") if is_truthy(block.get("resource").unwrap_or(&Value::Null)) => {
                let resource = block.get("resource").expect("刚判过真值");
                if resource.get("text").is_some_and(Value::is_string) {
                    texts.push(resource["text"].as_str().unwrap_or_default().to_owned());
                } else {
                    texts.push(format!(
                        "[resource: {}]",
                        js_nullish_string(resource.get("uri"), "unknown")
                    ));
                }
            }
            Some("resource_link") if block.get("uri").is_some_and(Value::is_string) => {
                let uri = block["uri"].as_str().unwrap_or_default();
                let name = block.get("name");
                let suffix = if name.is_some_and(is_truthy) {
                    format!(" ({})", js_to_string(name.expect("刚判过存在")))
                } else {
                    String::new()
                };
                texts.push(format!("[resource link: {uri}{suffix}]"));
            }
            _ => {
                // `[${block.type || "unknown"} block]`：type 为假值（含缺字段）写 unknown
                let label = match block_type {
                    Some(value) if is_truthy(value) => js_to_string(value),
                    _ => "unknown".to_owned(),
                };
                texts.push(format!("[{label} block]"));
            }
        }
    }

    // `texts.join("\n") || "(empty response)"`：只有一个空串 block 时 join 出来还是空串
    let joined = texts.join("\n");
    let output = if joined.is_empty() {
        "(empty response)".to_owned()
    } else {
        joined
    };
    ToolResult {
        output,
        // `result.isError !== true`：只有严格 true 才算失败
        ok: !matches!(result.get("isError"), Some(Value::Bool(true))),
        images,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_blocks_join_with_newlines() {
        let result = mcp_content_to_result(&json!({
            "content": [{ "type": "text", "text": "a" }, { "type": "text", "text": "b" }]
        }));
        assert_eq!(result.output, "a\nb");
        assert!(result.ok);
        assert!(result.images.is_empty());
    }

    #[test]
    fn image_audio_resource_and_link_shapes() {
        let result = mcp_content_to_result(&json!({
            "content": [
                { "type": "image", "data": "aGk=", "mimeType": "image/png" },
                { "type": "audio", "data": "aGk=" },
                { "type": "resource", "resource": { "uri": "file:///x", "text": "res text" } },
                { "type": "resource", "resource": { "uri": "file:///y" } },
                { "type": "resource", "resource": {} },
                { "type": "resource_link", "uri": "http://y", "name": "Y" },
                { "type": "resource_link", "uri": "http://z" },
                { "type": "weird" }
            ]
        }));
        assert_eq!(
            result.images,
            vec![
                ToolImage {
                    data: "aGk=".to_owned(),
                    mime_type: "image/png".to_owned()
                },
                ToolImage {
                    data: "aGk=".to_owned(),
                    mime_type: "application/octet-stream".to_owned()
                }
            ]
        );
        assert_eq!(
            result.output,
            [
                "[image: image/png, 3 bytes]",
                "[audio: application/octet-stream, 3 bytes]",
                "res text",
                "[resource: file:///y]",
                "[resource: unknown]",
                "[resource link: http://y (Y)]",
                "[resource link: http://z]",
                "[weird block]",
            ]
            .join("\n")
        );
    }

    #[test]
    fn empty_and_error_results() {
        assert_eq!(mcp_content_to_result(&json!({})).output, "(empty response)");
        // 只有一个空串 block：join 出来还是空串 → 回落
        assert_eq!(
            mcp_content_to_result(&json!({ "content": [{ "type": "text", "text": "" }] })).output,
            "(empty response)"
        );
        let error = mcp_content_to_result(&json!({
            "content": [{ "type": "text", "text": "e" }],
            "isError": true
        }));
        assert!(!error.ok);
        // 只有严格 true 才算失败
        let not_error = mcp_content_to_result(&json!({ "isError": "true" }));
        assert!(not_error.ok);
    }

    #[test]
    fn serialized_shape_keeps_the_key_order() {
        let result = mcp_content_to_result(&json!({
            "content": [{ "type": "image", "data": "aGk=", "mimeType": "image/png" }]
        }));
        assert_eq!(
            serde_json::to_string(&result.to_value()).expect("可序列化"),
            r#"{"output":"[image: image/png, 3 bytes]","ok":true,"images":[{"data":"aGk=","mimeType":"image/png"}]}"#
        );
    }

    #[test]
    fn byte_estimate_rounds_like_math_round() {
        // `Math.round((data.length * 3) / 4)`：长度 3 → 2.25 → 2；4 → 3；5 → 3.75 → 4
        assert_eq!(base64_byte_estimate("aGk"), 2);
        assert_eq!(base64_byte_estimate("aGk="), 3);
        assert_eq!(base64_byte_estimate("aGkXY"), 4);
    }
}
