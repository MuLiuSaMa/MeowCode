//! `executeTool` 里与媒体相关的三个入口：`read_video` / `show_video` 与 read_file 的
//! PDF / 图片分支（对齐 `src/agent/tools.ts`）。
//!
//! read_file 的**文本**分支不在本 crate：非 PDF、非「图片 + vision」的路径一律回
//! [`MediaOutcome::NotMedia`]，交给读文本的那条通道（`meow-tool-read`），避免两处各写一份
//! 行切片器。
//!
//! 键序是契约：`executeTool` 正常返回时是 `{ ok, output, ... }`，而它外层的 catch 返回的是
//! `{ output, ok }` —— 顺序不同，序列化出来就不同。

use serde_json::{Map, Value, json};

use crate::image::{self, ShrinkImage};
use crate::js::{number_to_string, trim_js, truthy, value_to_string};
use crate::nodepath::{self, PathStyle};
use crate::paths::{display_path, resolve_tool_path};
use crate::pdf::{self, PdfLoader, ReadPdfOptions};
use crate::video::{self, ProcessRunner};

/// show_video 可内联播放的扩展名 → MIME（与 server 的预览 MIME 表保持一致）。
pub fn show_video_mime_by_ext() -> &'static std::collections::HashMap<&'static str, &'static str> {
    static TABLE: std::sync::OnceLock<std::collections::HashMap<&'static str, &'static str>> =
        std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        std::collections::HashMap::from([
            ("mp4", "video/mp4"),
            ("webm", "video/webm"),
            ("mov", "video/quicktime"),
            ("m4v", "video/x-m4v"),
            ("ogv", "video/ogg"),
        ])
    })
}

/// `ToolRunOptions` 里本 crate 用得到的部分。
pub struct ToolOptions<'a> {
    pub allow_outside_workspace: bool,
    pub extra_read_roots: Vec<String>,
    /// `vision` 在 Node 里是任意值，用真值判定（不是 `=== true`）。
    pub vision: Value,
    /// `pdfDocuments` 在 Node 里是 `options.pdfDocuments === true`。
    pub pdf_documents: bool,
    pub shrink_image: Option<&'a dyn ShrinkImage>,
}

impl Default for ToolOptions<'_> {
    fn default() -> Self {
        Self {
            allow_outside_workspace: false,
            extra_read_roots: Vec::new(),
            vision: Value::Bool(false),
            pdf_documents: false,
            shrink_image: None,
        }
    }
}

fn failure(output: impl Into<String>) -> Value {
    let mut map = Map::new();
    map.insert("ok".to_owned(), json!(false));
    map.insert("output".to_owned(), json!(output.into()));
    Value::Object(map)
}

/// `executeTool` 外层 catch 的形状：`{ output, ok }`（键序与正常返回相反）。
fn thrown(message: impl Into<String>) -> Value {
    let mut map = Map::new();
    map.insert("output".to_owned(), json!(message.into()));
    map.insert("ok".to_owned(), json!(false));
    Value::Object(map)
}

fn ok_text(output: impl Into<String>) -> Value {
    let mut map = Map::new();
    map.insert("ok".to_owned(), json!(true));
    map.insert("output".to_owned(), json!(output.into()));
    Value::Object(map)
}

fn args_of(input: &Value) -> Map<String, Value> {
    match input {
        Value::Object(map) => map.clone(),
        // `const args = (input ?? {}) as Record<string, unknown>`：非对象一律按空对象算
        _ => Map::new(),
    }
}

/// `typeof args.x === "string" ? args.x : fallback`。
fn string_arg(args: &Map<String, Value>, key: &str, fallback: &str) -> String {
    match args.get(key) {
        Some(Value::String(text)) => text.clone(),
        _ => fallback.to_owned(),
    }
}

/// `typeof args.x === "string" ? args.x : undefined`。
fn optional_string_arg<'a>(args: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    match args.get(key) {
        Some(Value::String(text)) => Some(text.as_str()),
        _ => None,
    }
}

/// `case "read_video"`。
pub fn read_video(
    input: &Value,
    workspace: &str,
    options: &ToolOptions<'_>,
    runner: &dyn ProcessRunner,
) -> Value {
    let style = PathStyle::native();
    let args = args_of(input);
    let target = trim_js(&string_arg(&args, "path", "")).to_owned();
    if target.is_empty() {
        return failure("read_video requires a \"path\".");
    }
    let file = match resolve_tool_path(
        style,
        workspace,
        &target,
        options.allow_outside_workspace,
        &options.extra_read_roots,
    ) {
        Ok(file) => file,
        Err(message) => return thrown(message),
    };
    let name = nodepath::basename(style, &file);
    let mode = string_arg(&args, "mode", "meta");
    // 视频会给模型回图片：模型不吃图时 meta 仍然有用，另外两种模式明确拒绝，
    // 免得白白渲染 9 帧再被丢掉（token 已经花了）。
    let wants_images = mode == "storyboard" || mode == "frames";
    if wants_images && !truthy(&options.vision) {
        return failure(
            "This model is configured as text-only, so video frames cannot be attached. Use mode=\"meta\" for duration/resolution, or enable the \"Image\" input modality for this model.",
        );
    }

    let result = if mode == "storyboard" {
        video::grab_storyboard(
            &file,
            &name,
            optional_string_arg(&args, "start"),
            optional_string_arg(&args, "end"),
            runner,
        )
    } else if mode == "frames" {
        let timestamps: Vec<String> = match args.get("timestamps") {
            Some(Value::Array(items)) => items.iter().map(value_to_string).collect(),
            _ => Vec::new(),
        };
        video::grab_frames(&file, &name, &timestamps, runner)
    } else {
        video::probe_video(&file, &name, runner)
    };

    match result {
        Err(message) => thrown(message),
        Ok(result) if !result.ok => failure(result.output),
        Ok(result) => {
            let mut map = Map::new();
            map.insert("ok".to_owned(), json!(true));
            map.insert("output".to_owned(), json!(result.output));
            if !result.images.is_empty() {
                map.insert(
                    "images".to_owned(),
                    Value::Array(
                        result
                            .images
                            .iter()
                            .map(|image| {
                                let mut item = Map::new();
                                item.insert("data".to_owned(), json!(image.data));
                                item.insert("mimeType".to_owned(), json!(image.mime_type));
                                Value::Object(item)
                            })
                            .collect(),
                    ),
                );
            }
            Value::Object(map)
        }
    }
}

/// `case "show_video"`：只读、不设权限门槛，工作区外的绝对路径也照常展示。
pub fn show_video(input: &Value, workspace: &str, options: &ToolOptions<'_>) -> Value {
    let style = PathStyle::native();
    let args = args_of(input);
    let target = trim_js(&string_arg(&args, "path", "")).to_owned();
    if target.is_empty() {
        return failure("show_video requires a \"path\".");
    }

    let extension = nodepath::extname(style, &target);
    let key = meow_store::js::to_lower_js(&extension.chars().skip(1).collect::<String>());
    let Some(mime_type) = show_video_mime_by_ext().get(key.as_str()) else {
        let shown = if extension.is_empty() {
            target.clone()
        } else {
            extension.clone()
        };
        return failure(format!(
            "show_video supports mp4/webm/mov/m4v/ogv; \"{shown}\" cannot be played inline. Use read_video to inspect it, or tell the user it cannot be shown."
        ));
    };

    // 展示视频不设权限门槛：工作区外的绝对路径也照常展示（只读、不外发），
    // 流式路由按同一条规则解析，不要求切到完全访问模式。
    let file = match resolve_tool_path(style, workspace, &target, true, &options.extra_read_roots) {
        Ok(file) => file,
        Err(message) => return thrown(message),
    };
    let Ok(info) = std::fs::metadata(&file) else {
        return failure(format!(
            "\"{target}\" not found. Produce the file first, then call show_video."
        ));
    };
    if !info.is_file() {
        return failure(format!(
            "\"{target}\" not found. Produce the file first, then call show_video."
        ));
    }
    if info.len() == 0 {
        return failure(format!(
            "\"{target}\" is empty (0 bytes); there is nothing to play."
        ));
    }

    let shown = display_path(style, workspace, &file).replace('\\', "/");
    let name = nodepath::basename(style, &file);
    let mut video_ref = Map::new();
    video_ref.insert("path".to_owned(), json!(shown));
    video_ref.insert("mimeType".to_owned(), json!(*mime_type));
    video_ref.insert("name".to_owned(), json!(name));
    video_ref.insert("sizeBytes".to_owned(), json!(info.len()));

    let mut map = Map::new();
    map.insert("ok".to_owned(), json!(true));
    map.insert(
        "output".to_owned(),
        json!(format!(
            "Shown to the user as an inline player: {shown} ({} bytes, {mime_type}). You cannot see the video yourself — the user is watching it. Do not call show_video again for the same file.",
            number_to_string(info.len() as f64)
        )),
    );
    map.insert(
        "videos".to_owned(),
        Value::Array(vec![Value::Object(video_ref)]),
    );
    Value::Object(map)
}

/// read_file 的分发结果：非媒体路径交给文本通道。
#[derive(Debug, Clone, PartialEq)]
pub enum MediaOutcome {
    Handled(Value),
    NotMedia,
}

/// read_file 的 PDF 分支与图片附件分支。
pub fn read_file_media(
    input: &Value,
    workspace: &str,
    options: &ToolOptions<'_>,
    loader: &dyn PdfLoader,
) -> MediaOutcome {
    let style = PathStyle::native();
    let args = args_of(input);
    // `String(args.path)`：缺省时是字面量 "undefined"
    let target = args
        .get("path")
        .map(value_to_string)
        .unwrap_or_else(|| "undefined".to_owned());
    let file = match resolve_tool_path(
        style,
        workspace,
        &target,
        options.allow_outside_workspace,
        &options.extra_read_roots,
    ) {
        Ok(file) => file,
        Err(message) => return MediaOutcome::Handled(thrown(message)),
    };
    let name = nodepath::basename(style, &file);

    // PDF 走独立的文本层通道：不进「按行切片」的文本路径（二进制会被读成乱码）
    let extension = meow_store::js::to_lower_js(&nodepath::extname(style, &file));
    if extension == ".pdf" {
        return MediaOutcome::Handled(read_pdf_file(
            &file, &name, workspace, &args, options, loader,
        ));
    }

    let image_mime = image::image_mime_by_ext().get(extension.as_str()).copied();
    if let Some(image_mime) = image_mime {
        if truthy(&options.vision) {
            return MediaOutcome::Handled(read_image_file(&file, &name, image_mime, options));
        }
    }
    MediaOutcome::NotMedia
}

fn read_pdf_file(
    file: &str,
    name: &str,
    workspace: &str,
    args: &Map<String, Value>,
    options: &ToolOptions<'_>,
    loader: &dyn PdfLoader,
) -> Value {
    let result = pdf::read_pdf_text(
        &ReadPdfOptions {
            file,
            name,
            pages: optional_string_arg(args, "pages"),
            workspace: Some(workspace),
            data: None,
        },
        loader,
    );
    if !result.ok {
        return failure(result.output);
    }
    if !result.scanned {
        return ok_text(result.output);
    }
    if !options.pdf_documents {
        return ok_text(format!(
            "{}\n[This looks like a scanned PDF with no usable text layer. To let the model read it directly, enable the \"PDF\" input modality for this model in Settings → Models (Anthropic / Responses endpoints only), or convert the pages to images and read those.]",
            result.output
        ));
    }
    let Some(data) = pdf::read_pdf_base64(file) else {
        return ok_text(format!(
            "{}\n[The original file could not be read for attachment.]",
            result.output
        ));
    };
    let mut document = Map::new();
    document.insert("data".to_owned(), json!(data));
    document.insert("mimeType".to_owned(), json!("application/pdf"));
    document.insert("name".to_owned(), json!(name));
    let mut map = Map::new();
    map.insert("ok".to_owned(), json!(true));
    map.insert(
        "output".to_owned(),
        json!(format!(
            "{}\n[The original PDF is attached as a document — read it directly; the text above is only what the text layer yielded.]",
            result.output
        )),
    );
    map.insert(
        "documents".to_owned(),
        Value::Array(vec![Value::Object(document)]),
    );
    Value::Object(map)
}

fn read_image_file(file: &str, name: &str, image_mime: &str, options: &ToolOptions<'_>) -> Value {
    let Ok(info) = std::fs::metadata(file) else {
        return failure(format!("File not found: {name}"));
    };
    if !info.is_file() {
        return failure(format!("File not found: {name}"));
    }
    let size = info.len() as f64;
    if size > image::MAX_IMAGE_BYTES {
        return image::attach_oversized_image(file, name, image_mime, size, options.shrink_image);
    }
    if let Some(shrink) = options.shrink_image {
        if let Some(downscaled) = image::maybe_downscale_by_edge(file, name, image_mime, shrink) {
            return downscaled;
        }
    }
    match image::attach_original(file, name, image_mime, size) {
        Ok(value) => value,
        Err(message) => thrown(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_video_rejects_unsupported_extensions_with_the_node_wording() {
        let value = show_video(
            &json!({ "path": "clip.avi" }),
            "C:\\ws",
            &ToolOptions::default(),
        );
        assert_eq!(
            value["output"].as_str().unwrap(),
            "show_video supports mp4/webm/mov/m4v/ogv; \".avi\" cannot be played inline. Use read_video to inspect it, or tell the user it cannot be shown."
        );
        assert_eq!(value["ok"], json!(false));
    }

    #[test]
    fn show_video_requires_a_path() {
        let value = show_video(&json!({}), "C:\\ws", &ToolOptions::default());
        assert_eq!(
            value["output"].as_str().unwrap(),
            "show_video requires a \"path\"."
        );
    }

    #[test]
    fn read_video_requires_a_path() {
        struct NoopRunner;
        impl ProcessRunner for NoopRunner {
            fn run(&self, _command: &str, _args: &[String]) -> video::RunResult {
                video::RunResult {
                    status: None,
                    stdout: String::new(),
                    stderr: String::new(),
                }
            }
        }
        let value = read_video(&json!({}), "C:\\ws", &ToolOptions::default(), &NoopRunner);
        assert_eq!(
            value["output"].as_str().unwrap(),
            "read_video requires a \"path\"."
        );
    }
}
