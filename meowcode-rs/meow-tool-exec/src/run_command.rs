//! `run_command` 的工具适配层（对齐 `src/agent/tools.ts` 的 `runCommand` / `truncateMiddle`
//! / `clampCommandTimeout` / `sleepHint`）。
//!
//! 执行面只回原始字节；截断、落盘、退出码与超时文案、沙箱拒绝都在这里收口 ——
//! 这层一旦和 Node 分叉，模型看到的回执就变了。

use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use meow_context::js::{number_to_string, to_number, trim_js};
use meow_context::tool_budget::truncate_to_tokens;
use meow_sandbox::denial::{SandboxDenialInput, classify_sandbox_denial};
use meow_sandbox::policy::get_sandbox_settings;
use meow_sandbox::types::SandboxDenial;
use serde_json::{Map, Value, json};

use crate::guidance::{command_timeout_hint, shell_misuse_hint};
use crate::jobs::{AdoptJobInput, JobManager};
use crate::shell::{SandboxOverride, ShellRunOptions, run_shell_command};
use crate::types::{DEFAULT_COMMAND_TIMEOUT_MS, MAX_COMMAND_OUTPUT_BYTES, MAX_COMMAND_TIMEOUT_MS};

/// `MAX_COMMAND_TOKENS`：命令输出按 token 预算（中文 1 字 ≈ 1 token）。
pub const MAX_COMMAND_TOKENS: f64 = 3_000.0;

/// `ToolResult`（只保留执行类工具真正会填的字段）。
#[derive(Debug, Clone, Default)]
pub struct ToolResult {
    pub output: String,
    pub ok: bool,
    /// 完整内容已落盘的相对路径；UI 用「已落盘」区分于「已截断」。
    pub spilled: Option<String>,
    /// 内部用：run_command 被写沙箱拒绝的证据；不进入模型可见输出。
    pub sandbox_denial: Option<SandboxDenial>,
}

impl ToolResult {
    pub fn ok(output: String) -> Self {
        Self {
            output,
            ok: true,
            ..Self::default()
        }
    }

    pub fn fail(output: String) -> Self {
        Self {
            output,
            ok: false,
            ..Self::default()
        }
    }

    /// 按 Node 的键序序列化（`output` → `ok` → `spilled` → `sandboxDenial`）。
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("output".to_string(), Value::from(self.output.clone()));
        map.insert("ok".to_string(), Value::from(self.ok));
        if let Some(spilled) = &self.spilled {
            map.insert("spilled".to_string(), Value::from(spilled.clone()));
        }
        if let Some(denial) = &self.sandbox_denial {
            map.insert(
                "sandboxDenial".to_string(),
                serde_json::to_value(denial).unwrap_or(Value::Null),
            );
        }
        Value::Object(map)
    }
}

/// `truncateMiddle(text, maxTokens)`：保留头 + 尾，中段省略。
///
/// 开头常有运行环境 / 首个错误，结尾常有汇总诊断；完整内容由调用方落盘。
#[derive(Debug, Clone)]
pub struct MiddleTruncation {
    pub output: String,
    pub truncated: bool,
    pub omitted: f64,
    pub lines: usize,
}

pub fn truncate_middle(text: &str, max_tokens: f64) -> MiddleTruncation {
    let lines = count_lines(text);
    let truncated = truncate_to_tokens(
        text,
        max_tokens,
        Some(1.0 / 3.0),
        Some(&|omitted: f64, total: f64| {
            format!(
                "... [truncated {} of {} tokens in the middle; {lines} lines total]",
                number_to_string(omitted),
                number_to_string(total)
            )
        }),
    );
    MiddleTruncation {
        output: truncated.text,
        truncated: truncated.truncated,
        omitted: truncated.omitted_tokens,
        lines,
    }
}

/// `text.split(/\r?\n/).length`
fn count_lines(text: &str) -> usize {
    let mut count = 1usize;
    let bytes = text.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'\r' && index + 1 < bytes.len() && bytes[index + 1] == b'\n' {
            // CRLF 算一个分隔点：`\r?\n` 只吃一次
            count += 1;
            index += 2;
        } else if bytes[index] == b'\n' {
            count += 1;
            index += 1;
        } else {
            index += 1;
        }
    }
    count
}

/// `clampCommandTimeout(value)`：1s–10min，缺省 120s。
pub fn clamp_command_timeout(value: Option<&Value>) -> i64 {
    let raw = to_number(value.unwrap_or(&Value::Null));
    if !raw.is_finite() || raw <= 0.0 {
        return DEFAULT_COMMAND_TIMEOUT_MS;
    }
    (MAX_COMMAND_TIMEOUT_MS as f64).min((1_000.0f64).max(raw.floor())) as i64
}

const SLEEP_HINT_TEXT: &str = "Sleeping inside a command blocks the whole turn. For a server or long job use background=true and job {action:\"wait\"}; for a deliberate short delay keep it under 2s.";

/// `sleepHint(command)`：不拦，只给一行改写建议。
///
/// 对齐 Claude Code 的 sleep 拦截（那里直接 block，这里只提示，避免误伤固定节流的脚本）。
pub fn sleep_hint(command: &str) -> Option<&'static str> {
    const RULES: &[(&str, bool)] = &[
        (r"\bStart-Sleep\b[^\n;|]*?-Seconds\s+(\d+)", false),
        (r"\bStart-Sleep\b[^\n;|]*?-Milliseconds\s+(\d+)", true),
        (r"\bStart-Sleep\s+(\d+)\b", false),
        (r"\bsleep\s+(\d+)(?:\.\d+)?s?\b", false),
        (r"\btimeout\s+/t\s+(\d+)", false),
    ];
    for (pattern, milliseconds) in RULES {
        let regex = regex::bytes::RegexBuilder::new(pattern)
            .case_insensitive(true)
            .unicode(false)
            .build()
            .expect("sleep 模式是静态的");
        let Some(captures) = regex.captures(command.as_bytes()) else {
            continue;
        };
        let Some(group) = captures.get(1) else {
            continue;
        };
        let raw: f64 = std::str::from_utf8(group.as_bytes())
            .ok()
            .and_then(|text| text.parse().ok())
            .unwrap_or(f64::NAN);
        let value = if *milliseconds { raw / 1000.0 } else { raw };
        if value.is_finite() && value > 2.0 {
            return Some(SLEEP_HINT_TEXT);
        }
    }
    None
}

/// `runCommand(workspace, command, signal, sandbox, options)`
pub struct RunCommandOptions<'a> {
    pub timeout_ms: Option<&'a Value>,
    pub sandbox: Option<SandboxOverride>,
    pub aborted: Option<Arc<AtomicBool>>,
    pub jobs: Option<Arc<dyn JobManager>>,
}

pub fn run_command(workspace: &Path, command: &str, options: RunCommandOptions<'_>) -> ToolResult {
    if trim_js(command).is_empty() {
        return ToolResult::fail("command is empty.".to_string());
    }
    if options
        .aborted
        .as_ref()
        .map(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
        .unwrap_or(false)
    {
        return ToolResult::fail("Command aborted by the user.".to_string());
    }
    let timeout_ms = clamp_command_timeout(options.timeout_ms);
    let platform = crate::posix_shell::current_platform();

    let adopted_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let on_timeout = options.jobs.as_ref().and_then(|jobs| {
        if !jobs.has_adopt() {
            return None;
        }
        let jobs = Arc::clone(jobs);
        let adopted_id = Arc::clone(&adopted_id);
        let command = command.to_string();
        let cwd = workspace.to_string_lossy().to_string();
        Some(Box::new(
            move |process: crate::capture::PromotedProcess,
                  captured: crate::capture::CaptureHandoff|
                  -> bool {
                match jobs.adopt(AdoptJobInput {
                    command,
                    cwd,
                    process,
                    stdout: captured.stdout,
                    stderr: captured.stderr,
                }) {
                    Ok(id) => {
                        *adopted_id.lock().unwrap_or_else(|p| p.into_inner()) = Some(id);
                        true
                    }
                    // 接管失败就当普通超时处理：杀掉，避免留下没人管的进程
                    Err(_) => false,
                }
            },
        ) as crate::capture::OnTimeout)
    });

    let result = run_shell_command(ShellRunOptions {
        workspace: workspace.to_string_lossy().to_string(),
        command: command.to_string(),
        timeout_ms,
        sandbox: options.sandbox,
        aborted: options.aborted.clone(),
        on_timeout,
    });

    if let Some(unavailable) = &result.exec.sandbox_unavailable {
        return ToolResult::fail(format!(
            "Command was not run: the command sandbox is unavailable ({}: {}). Fix or disable it in Settings, or run a command without the sandbox after approval.",
            unavailable.code, unavailable.detail
        ));
    }

    let settings = get_sandbox_settings();
    let denial = if result.sandboxed {
        classify_sandbox_denial(&SandboxDenialInput {
            exit_code: result.exec.code,
            output: result.combined.clone(),
            command: command.to_string(),
            timed_out: result.exec.timed_out,
            aborted: result.exec.aborted,
            spawn_error: result.exec.spawn_error.clone(),
            writable_roots: Some(settings.writable_roots.clone()),
        })
    } else {
        None
    };
    let denied = |output: String| -> String {
        match &denial {
            Some(_) => format!("{output}\n[sandbox] The command was blocked by the write sandbox."),
            None => output,
        }
    };
    // 命中「bash 写法」特征时给一行定向改写建议 —— 只在这一趟付 token。
    // 刻意不看退出码：PowerShell 的「命令不存在」是**非终止错误**，进程仍退出 0，
    // 只按 code 判断会漏掉最常见的那类写法错误。
    let misuse = if !result.exec.timed_out && !result.exec.aborted {
        shell_misuse_hint(&result.combined, platform)
    } else {
        None
    };
    let report = |output: String| -> String {
        let base = denied(output);
        let mut hints: Vec<&str> = Vec::new();
        if let Some(hint) = misuse {
            hints.push(hint);
        }
        if !result.promoted {
            if let Some(hint) = sleep_hint(command) {
                hints.push(hint);
            }
        }
        if hints.is_empty() {
            base
        } else {
            format!("{base}\n[hint] {}", hints.join("\n[hint] "))
        }
    };
    let with_denial = |mut result: ToolResult| -> ToolResult {
        result.sandbox_denial = denial.clone();
        result
    };

    if result.exec.aborted {
        return with_denial(ToolResult::fail("Command aborted by the user.".to_string()));
    }
    if result.promoted {
        // 超时不杀：进程还在跑，只是从「等它结束」换成「后台任务」
        let partial = truncate_middle(&result.combined, MAX_COMMAND_TOKENS);
        let seconds = js_round(timeout_ms as f64 / 1000.0);
        let id = adopted_id
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .unwrap_or_else(|| "(unknown)".to_string());
        let mut parts = vec![format!(
            "Command is still running after {seconds}s, so it was moved to background job {id}. Nothing was killed and no output is lost."
        )];
        if !partial.output.is_empty() {
            parts.push(format!("Output so far:\n{}", partial.output));
        }
        parts.push(format!(
            "Wait for it with job {{action:\"wait\", job_id:\"{id}\"}} (returns when it exits or the wait times out), read more with job {{action:\"output\", job_id:\"{id}\"}}, or stop it with job {{action:\"kill\", job_id:\"{id}\"}}."
        ));
        return with_denial(ToolResult::ok(denied(parts.join("\n"))));
    }
    if result.exec.timed_out {
        let partial = truncate_middle(&result.combined, MAX_COMMAND_TOKENS);
        let seconds =
            js_round(result.exec.timeout_ms.unwrap_or(DEFAULT_COMMAND_TIMEOUT_MS) as f64 / 1000.0);
        let mut output = format!("Command timed out after {seconds}s and was terminated.");
        if !partial.output.is_empty() {
            output.push('\n');
            output.push_str(&partial.output);
        }
        output.push_str(&format!("\n[hint] {}", command_timeout_hint(platform)));
        return with_denial(ToolResult::fail(denied(output)));
    }
    if let Some(spawn_error) = &result.exec.spawn_error {
        return with_denial(ToolResult::fail(spawn_error.clone()));
    }

    let full = result.combined.clone();
    let capped = result.exec.capped;
    let preview = truncate_middle(&full, MAX_COMMAND_TOKENS);
    if !preview.truncated && !capped {
        return with_denial(ToolResult {
            output: report(preview.output),
            ok: result.exec.code == Some(0),
            ..ToolResult::default()
        });
    }
    match meow_tool_core::persist_tool_output(workspace, "run_command", &full) {
        Ok(saved) => with_denial(ToolResult {
            output: report(format!(
                "{}\n... [{}the log is saved to {saved}; read it with read_file]",
                preview.output,
                if capped {
                    format!(
                        "output was capped at {MAX_COMMAND_OUTPUT_BYTES} bytes (first and last part kept); "
                    )
                } else {
                    String::new()
                }
            )),
            ok: result.exec.code == Some(0),
            spilled: Some(saved),
            sandbox_denial: None,
        }),
        Err(_) => with_denial(ToolResult {
            output: report(preview.output),
            ok: result.exec.code == Some(0),
            ..ToolResult::default()
        }),
    }
}

/// `Math.round`：一半向 +∞ 取整。
fn js_round(value: f64) -> f64 {
    (value + 0.5).floor()
}

/// `run_command` 的 JSON 入参 → `RunCommandOptions` 的便捷转换。
pub fn timeout_value(input: &Map<String, Value>) -> Option<&Value> {
    input.get("timeout_ms")
}

/// `run_command` 的 `background=true` 分支（`tools.ts` 的 case）。
pub fn run_command_background(
    manager: &dyn JobManager,
    command: &str,
    workspace: &Path,
) -> ToolResult {
    crate::job_tools::start_background_command(manager, command, &workspace.to_string_lossy())
}

/// 供契约测试使用：把 `ToolResult` 渲染成 Node 的 `JSON.stringify` 形状。
pub fn to_json(result: &ToolResult) -> Value {
    result.to_json()
}

/// 便于断言的空 JSON。
pub fn empty_args() -> Map<String, Value> {
    Map::new()
}

/// 占位：让 `json!` 在本模块可用（契约测试会用到）。
pub fn value_of(value: Value) -> Value {
    json!(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_count_treats_crlf_as_one_break() {
        assert_eq!(count_lines(""), 1);
        assert_eq!(count_lines("a"), 1);
        assert_eq!(count_lines("a\nb"), 2);
        assert_eq!(count_lines("a\r\nb"), 2);
        assert_eq!(count_lines("a\n\nb"), 3);
    }

    #[test]
    fn timeout_is_clamped_between_one_second_and_ten_minutes() {
        assert_eq!(clamp_command_timeout(None), DEFAULT_COMMAND_TIMEOUT_MS);
        assert_eq!(
            clamp_command_timeout(Some(&json!(0))),
            DEFAULT_COMMAND_TIMEOUT_MS
        );
        assert_eq!(clamp_command_timeout(Some(&json!(10))), 1_000);
        assert_eq!(clamp_command_timeout(Some(&json!(9_999_999))), 600_000);
        assert_eq!(clamp_command_timeout(Some(&json!(5_000))), 5_000);
    }

    #[test]
    fn sleep_hint_only_fires_above_two_seconds() {
        assert!(sleep_hint("Start-Sleep -Seconds 5").is_some());
        assert!(sleep_hint("Start-Sleep -Seconds 1").is_none());
        assert!(sleep_hint("sleep 30").is_some());
        assert!(sleep_hint("timeout /t 10").is_some());
        assert!(sleep_hint("Start-Sleep -Milliseconds 5000").is_some());
        assert!(sleep_hint("Get-ChildItem").is_none());
    }

    #[test]
    fn middle_truncation_keeps_head_and_tail() {
        let long = "line\n".repeat(4_000);
        let result = truncate_middle(&long, 100.0);
        assert!(result.truncated);
        assert!(result.output.contains("tokens in the middle;"));
        assert!(result.lines > 1_000);
    }

    #[test]
    fn tool_result_json_keeps_node_key_order() {
        let result = ToolResult {
            output: "x".to_string(),
            ok: true,
            spilled: Some("p".to_string()),
            sandbox_denial: None,
        };
        assert_eq!(
            result.to_json().to_string(),
            r#"{"output":"x","ok":true,"spilled":"p"}"#
        );
    }
}
