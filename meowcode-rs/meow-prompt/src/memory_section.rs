//! 注入 system 指令块的记忆段（↔ `src/agent/memory.ts` 的 `loadMemorySection`）。
//!
//! 两层范围：user = `<home>/.meowcode/memory/`（跨项目）、project =
//! `<workspace>/.meowcode/memory/`。每层只注入 `MEMORY.md` 索引行
//! （`- [name](name.md) — description`），模型的按需全文读取走 `memory_read`。
//!
//! 判定与文案逐字对齐 Node：
//! - **永远返回段落**：索引为空时只注入准则，冷启动的模型才知道可以主动存记忆
//!   （Node 的注释写明这是「模型从不主动写记忆」的修复，不要改回空值语义）；
//! - 单层索引超过 2000 个 UTF-16 码元就截断并留 `... [memory index truncated]`；
//! - 层内条目来自 [`meow_store::memory::list_memories`]：索引行优先，目录里未登记的
//!   `*.md` 并入尾部（无描述）。
//!
//! 返回 `Option<String>` 只为对上上游的 `catch(() => undefined)`：读盘失败在
//! `list_memories` 里已经退化成空列表，所以正常路径总是 `Some`。

use std::path::Path;

use meow_store::js::utf16_len;
use meow_store::memory::{MemoryScope, list_memories, memory_dir_for, render_index_entry};

/// 每层索引的注入预算：记忆索引不该挤占 AGENTS.md 的指令空间。
const MAX_MEMORY_SECTION_CHARS_PER_SCOPE: usize = 2_000;

/// 使用准则（ZCode 同款分类学）。每类触发条件都要给模型可辨认的信号：
/// 纠错容易被注意到，被默认接受的不寻常做法同样值得记。
const MEMORY_GUIDE: &str = concat!(
    "Long-term memories persist across sessions. Only this index is loaded — read one in full with memory_read(scope, name).",
    " ",
    "Scopes: \"user\" = cross-project, \"project\" = this workspace.",
    " ",
    "Save with memory_write the moment you learn something reusable; do not ask first. Save: who the user is; corrections and quiet confirmations (with why); project decisions and constraints not derivable from code or git; external references and their purpose.",
    " ",
    "One fact per entry; update an existing entry instead of duplicating; delete wrong ones with memory_delete. Convert relative dates to absolute.",
    " ",
    "Never store secrets, what the repo already records, or details that only matter right now.",
);

/// `String.prototype.slice(0, maxUnits)`：按 UTF-16 码元截前缀。
///
/// JS 的切点落在一对代理中间时会留下孤立的高位代理，Rust 的 `String` 表达不了，
/// 这里把整个字符丢掉（最多差一个码元，与 `meow-store` 里同名的私有实现口径一致）。
/// 技能索引的 always 正文与记忆段的单层索引共用这一把尺子。
pub(crate) fn truncate_utf16(text: &str, max_units: usize) -> &str {
    let mut units = 0;
    for (index, character) in text.char_indices() {
        let width = character.len_utf16();
        if units + width > max_units {
            return &text[..index];
        }
        units += width;
    }
    text
}

/// 组装注入 system 指令块的记忆段：两层索引 + 使用准则。
///
/// 层的顺序是 user（跨项目）在前、project（本工作区）在后——与 Node 的 `scopes`
/// 数组一致；索引为空的层整段缺席，不留空标题。
pub fn load_memory_section(workspace: &Path, home: &Path) -> Option<String> {
    let scopes = [
        (
            "User memory (cross-project)",
            memory_dir_for(MemoryScope::User, workspace, home),
        ),
        (
            "Project memory (this workspace)",
            memory_dir_for(MemoryScope::Project, workspace, home),
        ),
    ];
    let mut parts: Vec<String> = Vec::new();
    for (label, dir) in scopes {
        let entries = list_memories(&dir);
        if entries.is_empty() {
            continue;
        }
        let rendered: Vec<String> = entries.iter().map(render_index_entry).collect();
        let mut text = format!("### {label}\n{}", rendered.join("\n"));
        if utf16_len(&text) > MAX_MEMORY_SECTION_CHARS_PER_SCOPE {
            text = format!(
                "{}\n... [memory index truncated]",
                truncate_utf16(&text, MAX_MEMORY_SECTION_CHARS_PER_SCOPE)
            );
        }
        parts.push(text);
    }
    // Node 在索引为空时也只注入准则：冷启动的模型才知道可以主动存记忆。
    Some(if parts.is_empty() {
        format!("## Memory\n\n{MEMORY_GUIDE}")
    } else {
        format!("## Memory\n\n{MEMORY_GUIDE}\n\n{}", parts.join("\n\n"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncation_counts_utf16_units_like_javascript() {
        // CJK 与 ASCII 都是 1 个码元；emoji 是代理对，占 2 个。
        assert_eq!(truncate_utf16("中a😀b", 3), "中a");
        assert_eq!(truncate_utf16("中a😀b", 4), "中a😀");
        assert_eq!(truncate_utf16("中a😀b", 5), "中a😀b");
        assert_eq!(truncate_utf16("short", 99), "short");
    }

    #[test]
    fn an_empty_installation_still_gets_the_guide() {
        let base =
            std::env::temp_dir().join(format!("meow-prompt-memory-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let section =
            load_memory_section(&base.join("ws"), &base.join("home")).expect("always Some");
        assert_eq!(section, format!("## Memory\n\n{MEMORY_GUIDE}"));
    }
}
