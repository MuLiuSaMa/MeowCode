//! MeowCode 工具执行器（meow-tool-media）。
//!
//! 视频（ffmpeg 封装）、PDF 文本层与 read_file 的图片附件分支，逐一对应：
//! - [`video`] ↔ `src/agent/video.ts`
//! - [`pdf`] ↔ `src/agent/pdf.ts`
//! - [`image`] ↔ `src/agent/tools.ts` 的 `attachOversizedImage` 与内联长边缩图
//! - [`tool`] ↔ `src/agent/tools.ts` 的 `read_video` / `show_video` 与 read_file 的两个分支
//!
//! 支撑模块：[`nodepath`]（`node:path` 的逐字节移植）、[`paths`]（`src/agent/paths.ts`）、
//! [`js`]（`toFixed` / `Math.round` / `String(x)` 等 JS 语义）、[`sha256`]（PDF 缓存键）。
//!
//! 已知边界：
//! - **pdfjs 不移植**：`read_pdf_text` 必须注入 [`pdf::PdfLoader`]，Rust 侧没有与
//!   `pdfjs-dist` 逐字节等价的文本层抽取；
//! - read_file 的**文本**分支不在这：非媒体路径回 [`tool::MediaOutcome::NotMedia`]。

pub mod image;
pub mod js;
pub mod native_shrink;
pub mod nodepath;
pub mod paths;
pub mod pdf;
pub mod sha256;
pub mod tool;
pub mod video;

pub use image::{
    MAX_IMAGE_BYTES, MAX_IMAGE_EDGE, ShrinkImage, ShrinkRequest, ShrinkResult,
    attach_oversized_image, image_mime_by_ext,
};
pub use native_shrink::NativeShrinker;
pub use nodepath::PathStyle;
pub use pdf::{
    MAX_PDF_BYTES, MAX_PDF_PAGES, PDF_TOKENS_PER_CALL, PDF_TOKENS_PER_PAGE, PdfDocumentLike,
    PdfLoader, PdfPage, PdfStats, PdfTextResult, ReadPdfOptions, RenderInput, RenderOutput,
    SCANNED_CHARS_PER_PAGE, is_scanned, parse_page_range, pdf_cache_dir, read_pdf_base64,
    read_pdf_page_count, read_pdf_text, render_pdf_text,
};
pub use tool::{
    MediaOutcome, ToolOptions, read_file_media, read_video, show_video, show_video_mime_by_ext,
};
pub use video::{
    DefaultRunner, Image, MAX_FRAMES, ProcessRunner, RunResult, STORYBOARD_FRAMES, VideoMeta,
    VideoToolResult, describe_video_meta, ffmpeg_path, ffprobe_path, grab_frames, grab_storyboard,
    has_ffmpeg, parse_ffprobe_json, parse_timestamp, probe_video,
};
