//! MeowCode 的补丁解析与文本编辑（对齐 `src/agent/patch.ts` / `edit-content.ts` / `multi-edit.ts`）。
//!
//! 这三块是编辑类工具的地基：匹配与偏移一律按 **UTF-16 码元**（与 Node 的
//! `String.prototype.length` 同一口径），命中后替换永远落在原文的真实偏移上——
//! 归一化只用于"找得到"，绝不用于"写回去"，否则会把弯引号"修正"成直引号。
//!
//! 落盘统一走 [`meow_fs::write_text_atomic`]，与 Node 的 `writeTextAtomic` 同口径。

pub mod multi_edit;
pub mod patch;
pub mod paths;
pub mod read_text;
pub mod text;
mod utf16;

pub use multi_edit::{
    MultiEditGroup, MultiEditItem, MultiEditOutcome, multi_edit_paths, read_multi_edit_groups,
};
pub use patch::{
    Hunk, PatchError, PatchKind, PatchOperation, PatchResult, PlanError, PlannedPatchFile,
    apply_patch, parse_patch, patch_paths, plan_patch,
};
pub use paths::resolve_tool_path;
pub use read_text::read_text_file;
pub use text::{
    EditFailure, EditLevel, EditOutcome, LEVEL_LABEL, LEVEL_ORDER, LineEnding, LocateOptions,
    LocatedText, MAX_TEXT_BYTES, ReadTextOutcome, TextEncoding, TextFailure, TextFile,
    apply_text_edit, decode_text, decode_utf8_strict, detect_line_ending, encode_text,
    force_line_ending, level_label, line_of_offset, locate_all, looks_binary, shape_for_write,
    with_bom,
};
