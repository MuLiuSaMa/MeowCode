//! MeowCode 只读文件工具（对齐 `src/agent/tools.ts`、`search.ts`、`read-state.ts`）。
//!
//! 移植范围：
//! - `list_dir`（`MAX_LIST_ENTRIES = 500` / `MAX_LIST_DIR_TOKENS = 1000` / `IGNORED_ENTRY_NAMES`）；
//! - `read_file`（`MAX_READ_LINES = 400`、切片器、1MB 之外的 `MAX_TEXT_BYTES` / 二进制判定、
//!   图片附件与 `vision` / `shrinkImage` 分支、超长文件落盘 + 头尾预览）；
//! - `read_many`（`READ_MANY_MAX_PATHS`、`MAX_READ_MANY_TOKENS = 4000`、`overflowSection`）；
//! - `glob` / `grep`（结构化结果 + `degradeStructuredOutput`，ripgrep 真实子进程）；
//! - `read-state`（`changedSinceRead` / `recordRead` / `recordWrite`）。
//!
//! 刻意没有移植：写类工具、`read_video` / `show_video`、PDF（`meow-tool-media` 负责）。
//!
//! 契约：`meowcode-rs/fixtures/tool-read/`（`node scripts/rust-tool-read-contract.mjs record`）
//! + `tests/contract.rs`。逐字节比对 `ToolResult` 的 `JSON.stringify` 文本与请求之后的文件树。

pub mod collate;
pub mod degrade;
pub mod execute;
pub mod image;
pub mod jsutil;
pub mod list_dir;
pub mod paths;
pub mod read_file;
pub mod read_many;
pub mod read_state;
pub mod result;
pub mod search;
pub mod text;

pub use degrade::{Degraded, STRUCTURED_OUTPUT_TOKENS, degrade_structured_output};
pub use execute::{ToolRunOptions, execute_tool};
pub use image::{
    IMAGE_MIME_BY_EXT, MAX_IMAGE_BYTES, MAX_IMAGE_EDGE, ShrinkImage, ShrinkOutcome, ShrinkRequest,
    attach_oversized_image, image_mime_for, try_long_edge_shrink,
};
pub use list_dir::{IGNORED_ENTRY_NAMES, MAX_LIST_DIR_TOKENS, MAX_LIST_ENTRIES, list_dir};
pub use paths::{
    canonical_path_sync, contains_lexically, display_path, is_inside_tool_output, path_relative,
    resolve_absolute, resolve_tool_path, resolve_within_workspace,
};
pub use read_file::{
    MAX_READ_LINES, MAX_READ_TOKENS, PdfReader, PdfRequest, READ_HEAD_PREVIEW_LINES,
    READ_SAVE_THRESHOLD_TOKENS, READ_TAIL_PREVIEW_LINES, READ_TAIL_PREVIEW_TOKENS, ReadFileOptions,
    read_file,
};
pub use read_many::{
    MAX_READ_MANY_TOKENS, READ_MANY_MIN_FILE_TOKENS, ReadCoverage, ReadManyOptions, read_many,
};
pub use read_state::{FileState, ReadState};
pub use result::{ReadRange, ReadRangeEntry, ToolImage, ToolResult};
pub use search::{
    DEFAULT_GLOB_RESULTS, DEFAULT_GREP_RESULTS, GrepMatch, GrepOptions, IGNORED_GLOBS,
    MAX_CONTEXT_LINES, MAX_GREP_LINE_CHARS, MAX_LISTED_FILES, MAX_SEARCH_RESULTS,
    MAX_SEARCH_TOKENS, SEARCH_TIMEOUT_MS, glob_paths, grep_matches, list_workspace_files,
    normalize_results, resolve_ripgrep_path, search_glob, search_grep, search_root, spawn_ripgrep,
};
pub use text::{split_lines, strip_trailing_newline, text_file_problem};
