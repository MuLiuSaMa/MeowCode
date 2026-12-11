//! 媒体工具的宿主装配：`read_video` / `show_video` 与 `read_file` 的 PDF / 图片分支
//! （对齐 `src/agent/tools.ts` 的 `executeTool`）。
//!
//! 语义（入参校验、文案、MIME 表、PDF 文本层渲染、`images` / `documents` 附件）都在
//! [`meow_tool_media`] 里；这一层只补宿主才知道的东西：
//!
//! - **工作区**：`resolveToolPath` 的根、越界开关（`full` 模式）与用户额外附加的根；
//! - **模型模态**：`vision` ↔ `runtime.ts:10176` 的 `toolVisionEnabled()`，
//!   `pdfDocuments` ↔ `:10189` 的 `toolPdfEnabled()`；
//! - **ffmpeg / ffprobe 入口**：生产用 [`meow_tool_media::video::DefaultRunner`]；
//! - **图片缩图器**：桌面端在 Node 里注入 `nativeImage`，Rust 侧还没有，缺省不接。
//!
//! # read_file 的分工
//!
//! Node 的 `readFile` 先过媒体分支（`.pdf` → 文本层；图片 + `vision` → 附件），再落到
//! 「按行切片」的文本通道。这里同样：[`MediaTools::execute`] 只在
//! [`MediaOutcome::NotMedia`] 时返回 `None`，由宿主继续交给 `meow-tool-read`。
//! **分派顺序不能反**：PDF 进了行切片器会被当二进制拒绝，图片会变成乱码文本。
//!
//! # 没有 PDF 文本层引擎
//!
//! `meow-tool-media` 只定义了 [`PdfLoader`] 注入点（Node 用 `pdfjs-dist`），工作区里没有
//! 等价的解析 crate，本批也不许加依赖。默认装载 [`MissingPdfEngine`]：任何 PDF 都回
//! `Could not parse <name> as PDF: ...`，并写明是「本构建没有引擎」，而不是把 PDF 当文本
//! 读成乱码、也不是谎称文件损坏。真引擎到位后用 [`MediaTools::with_pdf_loader`] 注入，
//! 这一层与上层都不用改。
//!
//! # `videos` 附件
//!
//! `show_video` 的结果带 `videos`（桌面端据此内嵌播放器），但
//! [`ToolOutcome`](meow_core::tools::ToolOutcome) 目前只有 `images` / `documents`。
//! [`MediaTools::execute_json`] 保留完整 JSON，[`attachments_of`] 能把 `videos` 取出来；
//! 等 `ToolOutcome` 长出该字段，在 [`outcome_of`] 里补一行即可（见 handoff）。

use std::path::PathBuf;

use meow_core::tools::{ToolCallInput, ToolOutcome};
use meow_tool_media::video::{self, ProcessRunner};
use meow_tool_media::{
    MediaOutcome, PdfDocumentLike, PdfLoader, ShrinkImage, ToolOptions, read_file_media,
    read_video, show_video,
};
use serde_json::Value;

/// 媒体工具的宿主装配：工作区 + 越界开关 + 模型模态 + 三个注入点。
///
/// `execute` 返回 `None` = 本次调用不归这一批：非 `read_video` / `show_video` / `read_file`
/// 的名字，以及 read_file 的 [`MediaOutcome::NotMedia`]（文本通道负责）。
pub struct MediaTools {
    workspace: PathBuf,
    allow_outside_workspace: bool,
    /// 用户显式附加的可读根（`ToolRunOptions.extraReadRoots`）
    extra_read_roots: Vec<String>,
    /// `toolVisionEnabled()`：`provider.inputModalities` 含 `image`
    vision: bool,
    /// `toolPdfEnabled()`：含 `pdf` 且协议能承载 document 块
    pdf_documents: bool,
    /// ffmpeg / ffprobe 的进程入口（`Arc`/`Box` 都行；这里用 `Box`，测试可直接换假实现）
    runner: Box<dyn ProcessRunner + Send + Sync>,
    pdf_loader: Box<dyn PdfLoader + Send + Sync>,
    shrink_image: Option<Box<dyn ShrinkImage + Send + Sync>>,
}

impl MediaTools {
    pub fn new(workspace: impl Into<PathBuf>, allow_outside_workspace: bool) -> Self {
        Self {
            workspace: workspace.into(),
            allow_outside_workspace,
            extra_read_roots: Vec::new(),
            // Node 在拿不到 provider 时 `toolVisionEnabled()` / `toolPdfEnabled()` 都回 false；
            // 宿主还没有 provider 模态表，缺省同样关掉，等调用方用 `with_vision` 打开。
            vision: false,
            pdf_documents: false,
            runner: Box::new(video::DefaultRunner),
            pdf_loader: Box::new(MissingPdfEngine),
            shrink_image: None,
        }
    }

    /// `vision`：图片能不能直接当附件回给模型（`tools.ts:1466` 的 `vision`）。
    pub fn with_vision(mut self, vision: bool) -> Self {
        self.vision = vision;
        self
    }

    /// `pdfDocuments`：扫描件能否回退成原生 document 块（`tools.ts:1538`）。
    pub fn with_pdf_documents(mut self, pdf_documents: bool) -> Self {
        self.pdf_documents = pdf_documents;
        self
    }

    /// `extraReadRoots`：工作区外可读的用户附加根，原样传给路径守卫。
    pub fn with_extra_read_roots(mut self, roots: Vec<String>) -> Self {
        self.extra_read_roots = roots;
        self
    }

    /// 换掉 PDF 文本层引擎（Node 的 `pdfjs-dist`）。
    pub fn with_pdf_loader(mut self, loader: Box<dyn PdfLoader + Send + Sync>) -> Self {
        self.pdf_loader = loader;
        self
    }

    /// 换掉 ffmpeg / ffprobe 的进程入口（契约测试与无 ffmpeg 环境用）。
    pub fn with_process_runner(mut self, runner: Box<dyn ProcessRunner + Send + Sync>) -> Self {
        self.runner = runner;
        self
    }

    /// 接上图片缩图器（桌面端 `nativeImage` 的等价物）。
    pub fn with_shrink_image(mut self, shrink: Box<dyn ShrinkImage + Send + Sync>) -> Self {
        self.shrink_image = Some(shrink);
        self
    }

    /// 执行一次媒体工具调用；`None` = 不归这一批（read_file 的文本通道负责）。
    pub fn execute(&self, call: &ToolCallInput) -> Option<ToolOutcome> {
        self.execute_json(call).map(|value| outcome_of(&value))
    }

    /// 同上，但保留 Node `executeTool` 的完整 JSON（含 `videos`）。
    ///
    /// 给「ToolOutcome 还没有 `videos` 字段」与按 JSON 逐字节比的契约测试留的缝：
    /// 语义与 [`MediaTools::execute`] 完全同一条路径。
    pub fn execute_json(&self, call: &ToolCallInput) -> Option<Value> {
        // 沿用 `tool_exec.rs` 的口径：非法 JSON / 非对象都当空入参，
        // 由各工具自己回默认值或门禁文案（Node 的 `input ?? {}`）。
        let input = match serde_json::from_str::<Value>(&call.arguments) {
            Ok(Value::Object(map)) => Value::Object(map),
            _ => Value::Object(serde_json::Map::new()),
        };
        let workspace = self.workspace.to_string_lossy();
        let options = self.tool_options();
        match call.name.as_str() {
            "read_video" => Some(read_video(
                &input,
                &workspace,
                &options,
                self.runner.as_ref(),
            )),
            "show_video" => Some(show_video(&input, &workspace, &options)),
            // 非媒体路径回 `NotMedia`：PDF 与「图片 + vision」已经在这里处理完，
            // 剩下的（文本 / 无 vision 的图片 / 不存在的路径）交给读文本那条通道。
            "read_file" => {
                match read_file_media(&input, &workspace, &options, self.pdf_loader.as_ref()) {
                    MediaOutcome::Handled(value) => Some(value),
                    MediaOutcome::NotMedia => None,
                }
            }
            _ => None,
        }
    }

    fn tool_options(&self) -> ToolOptions<'_> {
        ToolOptions {
            allow_outside_workspace: self.allow_outside_workspace,
            // `ToolOptions` 持有 `Vec<String>`（与 Node 的只读数组语义一致），每次调用拷一份，
            // 附加根通常为空。
            extra_read_roots: self.extra_read_roots.clone(),
            vision: Value::Bool(self.vision),
            pdf_documents: self.pdf_documents,
            shrink_image: self
                .shrink_image
                .as_deref()
                .map(|shrink| shrink as &dyn ShrinkImage),
        }
    }
}

/// `read_file` 结果里的附件（Node 的 `images` / `documents` / `videos`，都可缺省）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaAttachments {
    pub images: Vec<Value>,
    pub documents: Vec<Value>,
    pub videos: Vec<Value>,
}

/// 从工具结果的 JSON 里取三类附件；缺键 / 非数组都按空。
pub fn attachments_of(value: &Value) -> MediaAttachments {
    let attached = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    MediaAttachments {
        images: attached("images"),
        documents: attached("documents"),
        videos: attached("videos"),
    }
}

/// `executeTool` 的结果 JSON → [`ToolOutcome`]。
///
/// 键序不影响这里：正常返回 `{ ok, output, ... }`，抛出的分支 `{ output, ok }`，
/// 两种形状都按同一套取值。
fn outcome_of(value: &Value) -> ToolOutcome {
    let attachments = attachments_of(value);
    ToolOutcome {
        ok: value.get("ok").and_then(Value::as_bool).unwrap_or(false),
        output: value
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        images: attachments.images,
        documents: attachments.documents,
        videos: attachments.videos,
        sandbox_denial: None,
    }
}

/// 本构建没有 PDF 文本层引擎时的占位 `PdfLoader`。
///
/// 不假装「文件损坏」：`read_pdf_text` 会包成
/// `Could not parse <name> as PDF: <这句话>`，模型能从原因里看出是宿主缺少解析器，
/// 而不是 PDF 本身有问题。
#[derive(Debug, Default, Clone, Copy)]
pub struct MissingPdfEngine;

impl PdfLoader for MissingPdfEngine {
    fn load(&self, _data: &[u8]) -> Result<Box<dyn PdfDocumentLike>, String> {
        Err(
            "PDF text extraction is not available in this build (no PDF engine is linked); \
             convert the pages to images or read a text export instead."
                .to_owned(),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use meow_tool_media::video::RunResult;
    use serde_json::json;

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "meow-server-tool-media-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn call(name: &str, arguments: &str) -> ToolCallInput {
        ToolCallInput {
            id: "call-1".to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
        }
    }

    fn write(dir: &Path, name: &str, bytes: &[u8]) {
        std::fs::write(dir.join(name), bytes).expect("write fixture");
    }

    /// 假的进程入口：`ffmpeg -version` 成功（假装装了），ffprobe 失败（假 mp4 没有 moov）。
    /// 这样 read_video 的失败分支不依赖开发机是否真有 ffmpeg。
    struct FakeRunner;

    impl ProcessRunner for FakeRunner {
        fn run(&self, _command: &str, args: &[String]) -> RunResult {
            if args.first().map(String::as_str) == Some("-version") {
                return RunResult {
                    status: Some(0),
                    stdout: String::new(),
                    stderr: String::new(),
                };
            }
            RunResult {
                status: Some(1),
                stdout: String::new(),
                stderr: "moov atom not found".to_owned(),
            }
        }
    }

    struct BrokenLoader;

    impl PdfLoader for BrokenLoader {
        fn load(&self, _data: &[u8]) -> Result<Box<dyn PdfDocumentLike>, String> {
            Err("bad xref".to_owned())
        }
    }

    #[test]
    fn media_tools_is_send_and_sync_for_parallel_batches() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<MediaTools>();
    }

    #[test]
    fn read_video_surfaces_the_ffprobe_failure() {
        let dir = temp_dir("read-video");
        write(&dir, "clip.mp4", b"not really an mp4");
        let tools = MediaTools::new(&dir, false).with_process_runner(Box::new(FakeRunner));

        let outcome = tools
            .execute(&call("read_video", r#"{"path":"clip.mp4"}"#))
            .expect("read_video 属于媒体入口");
        assert!(!outcome.ok);
        assert_eq!(
            outcome.output,
            "Could not probe clip.mp4 with ffprobe: moov atom not found"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_video_requires_a_path_before_touching_the_process_runner() {
        let dir = temp_dir("read-video-empty");
        let tools = MediaTools::new(&dir, false).with_process_runner(Box::new(FakeRunner));
        let outcome = tools
            .execute(&call("read_video", r#"{"path":"   "}"#))
            .expect("read_video 属于媒体入口");
        assert!(!outcome.ok);
        assert_eq!(outcome.output, "read_video requires a \"path\".");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn show_video_returns_the_inline_player_reference() {
        let dir = temp_dir("show-video");
        write(&dir, "clip.mp4", b"RIFF");
        let tools = MediaTools::new(&dir, false);

        let value = tools
            .execute_json(&call("show_video", r#"{"path":"clip.mp4"}"#))
            .expect("show_video 属于媒体入口");
        assert_eq!(value["ok"], json!(true));
        let attachments = attachments_of(&value);
        assert_eq!(attachments.videos.len(), 1);
        let reference = &attachments.videos[0];
        assert_eq!(reference["path"], json!("clip.mp4"));
        assert_eq!(reference["mimeType"], json!("video/mp4"));
        assert_eq!(reference["name"], json!("clip.mp4"));
        assert_eq!(reference["sizeBytes"], json!(4));

        let outcome = tools
            .execute(&call("show_video", r#"{"path":"clip.mp4"}"#))
            .expect("show_video 属于媒体入口");
        assert!(outcome.ok);
        assert!(
            outcome.output.starts_with(
                "Shown to the user as an inline player: clip.mp4 (4 bytes, video/mp4)."
            ),
            "{}",
            outcome.output
        );
        // Playback 引用不在 ToolOutcome 里（见模块文档），文本回执不能丢。
        assert!(outcome.images.is_empty());
        assert!(outcome.documents.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn show_video_mime_table_matches_the_server_preview_table() {
        let table = meow_tool_media::show_video_mime_by_ext();
        let expected = [
            ("mp4", "video/mp4"),
            ("webm", "video/webm"),
            ("mov", "video/quicktime"),
            ("m4v", "video/x-m4v"),
            ("ogv", "video/ogg"),
        ];
        for (extension, mime_type) in expected {
            assert_eq!(table.get(extension).copied(), Some(mime_type));
        }
        assert_eq!(table.len(), expected.len());
    }

    #[test]
    fn show_video_rejects_formats_it_cannot_inline() {
        let dir = temp_dir("show-video-unsupported");
        let tools = MediaTools::new(&dir, false);
        let outcome = tools
            .execute(&call("show_video", r#"{"path":"clip.avi"}"#))
            .expect("show_video 属于媒体入口");
        assert!(!outcome.ok);
        assert_eq!(
            outcome.output,
            "show_video supports mp4/webm/mov/m4v/ogv; \".avi\" cannot be played inline. Use read_video to inspect it, or tell the user it cannot be shown."
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_file_hands_text_to_the_text_channel() {
        let dir = temp_dir("read-file-text");
        write(&dir, "notes.txt", b"hello\n");
        let tools = MediaTools::new(&dir, false);
        assert!(
            tools
                .execute(&call("read_file", r#"{"path":"notes.txt"}"#))
                .is_none()
        );
        // `String(args.path)`：没给 path 时是字面量 "undefined"，同样不是媒体
        assert!(tools.execute(&call("read_file", "{}")).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_file_attaches_images_only_when_vision_is_on() {
        let dir = temp_dir("read-file-image");
        write(&dir, "shot.png", b"\x89PNG");

        let text_only = MediaTools::new(&dir, false);
        assert!(
            text_only
                .execute(&call("read_file", r#"{"path":"shot.png"}"#))
                .is_none()
        );

        let vision = MediaTools::new(&dir, false).with_vision(true);
        let outcome = vision
            .execute(&call("read_file", r#"{"path":"shot.png"}"#))
            .expect("有 vision 时图片由媒体入口接走");
        assert!(outcome.ok, "{}", outcome.output);
        assert_eq!(
            outcome.output,
            "Image shot.png (image/png, 4 bytes) is attached. Look at it directly."
        );
        assert_eq!(outcome.images.len(), 1);
        assert_eq!(outcome.images[0]["mimeType"], json!("image/png"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_file_takes_pdfs_before_the_text_channel() {
        let dir = temp_dir("read-file-pdf");
        // 全部是 ASCII：如果落进行切片器，会被当成普通文本读出来
        write(&dir, "report.pdf", b"%PDF-1.4\n1 0 obj\n<<>>\nendobj\n");
        let tools = MediaTools::new(&dir, false);

        let outcome = tools
            .execute(&call("read_file", r#"{"path":"report.pdf"}"#))
            .expect("PDF 必须由媒体入口接走，不能落到文本通道");
        assert!(!outcome.ok);
        assert!(
            outcome
                .output
                .starts_with("Could not parse report.pdf as PDF: "),
            "{}",
            outcome.output
        );
        assert!(
            outcome.output.contains("no PDF engine is linked"),
            "{}",
            outcome.output
        );
        assert!(!outcome.output.starts_with("1: "), "{}", outcome.output);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_file_pdf_uses_the_injected_loader() {
        let dir = temp_dir("read-file-pdf-loader");
        write(&dir, "report.pdf", b"%PDF-1.4\n");
        let tools = MediaTools::new(&dir, false).with_pdf_loader(Box::new(BrokenLoader));
        let outcome = tools
            .execute(&call("read_file", r#"{"path":"report.pdf"}"#))
            .expect("PDF 必须由媒体入口接走");
        assert!(!outcome.ok);
        assert_eq!(
            outcome.output,
            "Could not parse report.pdf as PDF: bad xref"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_file_outside_the_workspace_keeps_the_thrown_message() {
        let dir = temp_dir("read-file-outside");
        let tools = MediaTools::new(&dir, false);
        let outcome = tools
            .execute(&call("read_file", r#"{"path":"../escape.txt"}"#))
            .expect("路径越界是可返回给模型的结果，不是 NotMedia");
        assert!(!outcome.ok);
        assert_eq!(
            outcome.output,
            "Path is outside the workspace: ../escape.txt"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_media_tools_are_handled() {
        let dir = temp_dir("unwired");
        let tools = MediaTools::new(&dir, false);
        for (name, arguments) in [
            ("read_many", r#"{"paths":["a.txt"]}"#),
            ("list_dir", "{}"),
            ("write_file", r#"{"path":"a.txt","content":"x"}"#),
            ("nope", "{}"),
        ] {
            assert!(
                tools.execute(&call(name, arguments)).is_none(),
                "{name} 不该被媒体入口接走"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
