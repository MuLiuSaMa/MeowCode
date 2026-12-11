//! `src/agent/sandbox/denial.ts`：从一次被沙箱包住的执行结果里判断「是不是写/删被拦」。
//!
//! codex 的 denial.rs 同思路，但这里额外区分强/弱信号：
//! 裸 `permission denied`（git/ssh 常见）必须同时有写/删上下文才算；
//! 否则归 `unknown_denied` —— runtime 不会为它弹「关沙箱重试」。
//!
//! 四条正则全是「字面量交替 + 可选 `\b` + `/i`」，用 `jsstr::AltPattern` 逐条复刻，
//! 判定与文案（含 400 码元截断）都要与 Node 一致。

use crate::jsstr::{AltPattern, Term, js_trim, slice_utf16_units, split_lines, utf16_to_string};
use crate::types::{SandboxDenial, SandboxDenialKind};

const RUNNER_FAILURE_PREFIX: &str = "meowcode-sandbox-run:";

fn strong_denial() -> AltPattern {
    AltPattern::new(vec![
        Term::new("access is denied", false, false),
        Term::new("access to the path", false, false),
        Term::new("拒绝访问", false, false),
        Term::new("访问被拒绝", false, false),
        Term::new("0x80070005", false, false),
        Term::new("unauthorizedaccessexception", false, false),
    ])
}

fn bare_denial() -> AltPattern {
    AltPattern::new(vec![
        Term::new("permission denied", false, false),
        Term::new("operation not permitted", false, false),
        Term::new("eperm", true, true),
        Term::new("eacces", true, true),
        Term::new("权限不足", false, false),
    ])
}

fn delete_context() -> AltPattern {
    AltPattern::new(vec![
        Term::new("remove-item", false, false),
        Term::new("del", true, true),
        Term::new("rm", true, true),
        Term::new("rmdir", true, true),
        Term::new("unlink", true, true),
        Term::new("delete", true, true),
        Term::new("remove", true, true),
        Term::new("rename", true, true),
        Term::new("move", true, true),
        Term::new("删除", false, false),
        Term::new("移除", false, false),
        Term::new("重命名", false, false),
        Term::new("移动", false, false),
    ])
}

fn write_context() -> AltPattern {
    AltPattern::new(vec![
        Term::new("set-content", false, false),
        Term::new("out-file", false, false),
        Term::new("new-item", false, false),
        Term::new("copy-item", false, false),
        Term::new("add-content", false, false),
        Term::new("write", true, true),
        Term::new("create", true, true),
        Term::new("mkdir", true, true),
        Term::new("copy", true, true),
        Term::new("cp", true, true),
        Term::new("写入", false, false),
        Term::new("创建", false, false),
        Term::new("新建", false, false),
        Term::new("复制", false, false),
        Term::new("保存", false, false),
        Term::new("生成", false, false),
    ])
}

#[derive(Debug, Clone, Default)]
pub struct SandboxDenialInput {
    pub exit_code: Option<i64>,
    /// stdout + stderr 合并后的可读输出
    pub output: String,
    pub command: String,
    pub timed_out: bool,
    pub aborted: bool,
    pub spawn_error: Option<String>,
    pub writable_roots: Option<Vec<String>>,
}

/// `classifySandboxDenial(input)`
pub fn classify_sandbox_denial(input: &SandboxDenialInput) -> Option<SandboxDenial> {
    if input.timed_out || input.aborted || input.spawn_error.is_some() {
        return None;
    }
    let exit_code = input.exit_code?;
    if exit_code == 0 {
        return None;
    }
    if exit_code == 127 && input.output.contains(RUNNER_FAILURE_PREFIX) {
        return None;
    }

    let strong_pattern = strong_denial();
    let bare_pattern = bare_denial();
    let strong = strong_pattern.test(&input.output);
    let bare = !strong && bare_pattern.test(&input.output);
    if !strong && !bare {
        return None;
    }

    let context = format!("{}\n{}", input.command, input.output);
    let delete_context = delete_context().test(&context);
    let write_context = write_context().test(&context);
    let writable_roots = input.writable_roots.clone().unwrap_or_default();

    if bare && !delete_context && !write_context {
        let evidence_utf16 = evidence_for(&input.output, &bare_pattern);
        return Some(SandboxDenial {
            kind: SandboxDenialKind::UnknownDenied,
            evidence: utf16_to_string(&evidence_utf16),
            exit_code: Some(exit_code),
            writable_roots,
            evidence_utf16,
        });
    }

    let kind = if delete_context && !write_context {
        SandboxDenialKind::DeleteDenied
    } else {
        SandboxDenialKind::WriteDenied
    };
    let evidence_utf16 = evidence_for(
        &input.output,
        if strong {
            &strong_pattern
        } else {
            &bare_pattern
        },
    );
    Some(SandboxDenial {
        kind,
        evidence: utf16_to_string(&evidence_utf16),
        exit_code: Some(exit_code),
        writable_roots,
        evidence_utf16,
    })
}

/// `evidenceFor(output, pattern)`：逐行 trim、丢空行、取第一条命中的行，再按 UTF-16 码元截到 400。
fn evidence_for(output: &str, pattern: &AltPattern) -> Vec<u16> {
    let hit = split_lines(output)
        .into_iter()
        .map(js_trim)
        .filter(|line| !line.is_empty())
        .find(|line| pattern.test(line));
    slice_utf16_units(hit.unwrap_or(output), 400)
}
