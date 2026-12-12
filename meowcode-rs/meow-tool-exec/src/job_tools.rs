//! `job` 工具（对齐 `src/agent/job-tools.ts`）。
//!
//! action 分发的每一条回执文案都是模型的下一步指令（「next offset」「still running
//! after Ns」），改一个字就会让模型多绕一轮。

use meow_context::js::{to_number, trim_js};
use serde_json::{Map, Value, json};

use crate::jobs::{JobChunk, JobManager, JobWaitOptions, StartJobInput, WaitUntil};
use crate::run_command::ToolResult;

pub const DEFAULT_JOB_OUTPUT_CHARS: f64 = 12_000.0;
pub const JOB_WAIT_DEFAULT_MS: f64 = 60_000.0;
pub const JOB_WAIT_MIN_MS: f64 = 1_000.0;
pub const JOB_WAIT_MAX_MS: f64 = 300_000.0;

/// `jobToolDefinition`
pub fn job_tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "job",
            "description": "Inspect or control background jobs: run_command background=true, and commands that were still running at their timeout. Jobs keep running after the turn ends; the user can also open the terminal tab and take over input. Use action=wait to block until the job exits instead of sleeping between polls.",
            "parameters": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "output", "wait", "input", "resize", "kill"],
                        "description": "list = all jobs; output = new text since offset; wait = block until the job exits or the timeout hits (until=\"output\" returns as soon as new output arrives); input = write to stdin; resize = set the terminal size (cols/rows) for a PTY job, needed by TUI programs; kill = stop the job."
                    },
                    "job_id": {
                        "type": "string",
                        "description": "Job id returned by run_command (background=true or after a timeout)."
                    },
                    "offset": {
                        "type": "number",
                        "description": "Next offset from the previous output call; omit to read from the start of the retained buffer (wait: only output after now)."
                    },
                    "timeout_ms": {
                        "type": "number",
                        "description": "wait only: how long to block, 1000-300000 (default 60000)."
                    },
                    "until": {
                        "type": "string",
                        "enum": ["exit", "output"],
                        "description": "wait only: exit (default) blocks until the process ends or the timeout hits and returns everything produced meanwhile; output returns as soon as there is new output."
                    },
                    "data": {
                        "type": "string",
                        "description": "Text to write to the job's stdin (input only)."
                    },
                    "cols": {
                        "type": "number",
                        "description": "resize only: terminal columns (10-500)."
                    },
                    "rows": {
                        "type": "number",
                        "description": "resize only: terminal rows (1-200)."
                    },
                    "max_chars": {
                        "type": "number",
                        "description": "Maximum characters to return for output (default 12000)."
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }
        }
    })
}

/// `isJobTool(tool)`
pub fn is_job_tool(tool: &str) -> bool {
    tool == "job"
}

fn format_job_line(id: &str, command: &str, exited: bool, code: Option<i64>) -> String {
    let status = if exited {
        format!(
            "exited {}",
            code.map(|value| value.to_string())
                .unwrap_or_else(|| "?".to_string())
        )
    } else {
        "running".to_string()
    };
    format!("- {id} [{status}] {command}")
}

/// `Number(input.max_chars)`：键缺失时是 `Number(undefined)` = NaN，不是 0。
enum WaitOutcome {
    Chunk(JobChunk),
    Missing,
    Aborted,
}

/// `job wait` 的中止感知轮询：总超时不变，每 100ms 看一次停止旗标。
fn wait_with_abort(
    manager: &dyn JobManager,
    job_id: &str,
    offset: Option<usize>,
    until: WaitUntil,
    deadline: std::time::Instant,
    should_abort: &dyn Fn() -> bool,
) -> WaitOutcome {
    loop {
        if should_abort() {
            return WaitOutcome::Aborted;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let slice_ms = remaining.as_millis().min(100) as u64;
        let Some(chunk) = manager.wait(
            job_id,
            JobWaitOptions {
                offset,
                timeout_ms: slice_ms as i64,
                until,
            },
        ) else {
            return WaitOutcome::Missing;
        };
        if chunk.exited
            || (until == WaitUntil::Output && !chunk.data.is_empty())
            || std::time::Instant::now() >= deadline
        {
            return WaitOutcome::Chunk(chunk);
        }
    }
}

fn max_chars_of(input: &Map<String, Value>) -> f64 {
    let raw = input.get("max_chars").map(to_number).unwrap_or(f64::NAN);
    if raw.is_finite() {
        (200.0f64).max(raw.floor())
    } else {
        DEFAULT_JOB_OUTPUT_CHARS
    }
}

/// 清掉 PTY 里的 ANSI 控制序列（终端页签要原样，模型不用看这些）。
fn clean_job_output(data: &str) -> String {
    if !data.contains('\u{1b}') {
        return data.to_string();
    }
    let mut stripper = meow_sandbox::capture::AnsiStripper::new();
    let mut out = stripper.push(data.as_bytes());
    out.extend_from_slice(&stripper.flush());
    String::from_utf8_lossy(&out).into_owned()
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn slice_tail_utf16(text: &str, keep: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let start = units.len().saturating_sub(keep);
    String::from_utf16_lossy(&units[start..])
}

/// output / wait 共用的增量块格式。
fn format_chunk(job_id: &str, chunk: &JobChunk, max_chars: f64, note: Option<&str>) -> String {
    // PTY 缓冲里是原始字节（终端页签要留着颜色）：给模型看之前先清掉 ANSI 噪音
    let data = clean_job_output(&chunk.data);
    let max_chars = max_chars.max(0.0) as usize;
    let sliced = if utf16_len(&data) > max_chars {
        format!(
            "[earlier output truncated]\n{}",
            slice_tail_utf16(&data, max_chars)
        )
    } else {
        data.clone()
    };
    let status = if chunk.exited {
        format!(
            "exited (code {})",
            chunk
                .code
                .map(|value| value.to_string())
                .unwrap_or_else(|| "?".to_string())
        )
    } else {
        "running".to_string()
    };
    let mut meta_lines: Vec<String> = vec![format!(
        "[job {job_id} · {status} · next offset {}{}{}]",
        chunk.offset,
        if chunk.truncated {
            " · older output dropped"
        } else {
            ""
        },
        note.map(|value| format!(" · {value}")).unwrap_or_default()
    )];
    if data.is_empty() {
        meta_lines.push("(no new output)".to_string());
    }
    let meta = meta_lines.join("\n");
    if sliced.is_empty() {
        meta
    } else {
        format!("{sliced}\n{meta}")
    }
}

/// `Number(value)`：缺省是 `Number(undefined)` = NaN。
fn clamp_wait_ms(value: Option<&Value>) -> f64 {
    let raw = value.map(to_number).unwrap_or(f64::NAN);
    if !raw.is_finite() {
        return JOB_WAIT_DEFAULT_MS;
    }
    JOB_WAIT_MAX_MS.min(JOB_WAIT_MIN_MS.max(raw.floor()))
}

fn offset_of(input: &Map<String, Value>) -> Option<usize> {
    let raw = input.get("offset").map(to_number).unwrap_or(f64::NAN);
    if raw.is_finite() {
        Some((0.0f64).max(raw.floor()) as usize)
    } else {
        None
    }
}

/// `startBackgroundCommand(manager, command, cwd)`
pub fn start_background_command(manager: &dyn JobManager, command: &str, cwd: &str) -> ToolResult {
    match manager.start(StartJobInput {
        command: command.to_string(),
        cwd: Some(cwd.to_string()),
    }) {
        Ok(job) => ToolResult::ok(format!(
            "Started background job {}: {}\nIt keeps running after this turn. Block until it finishes with job {{action:\"wait\", job_id}} (returns on exit or timeout, default 60s), read what it printed with job {{action:\"output\", job_id}}, and never sleep between polls. The user can open the terminal tab to interact with it.",
            job.id, command
        )),
        Err(message) => ToolResult::fail(format!("Failed to start background job: {message}")),
    }
}

/// `executeJobTool(manager, input)`
pub fn execute_job_tool(manager: &dyn JobManager, input: &Map<String, Value>) -> ToolResult {
    execute_job_tool_impl(manager, input, None)
}

/// 带中止信号的版本：`job wait` 按 100ms 轮询，用户点停止后立刻返回。
pub fn execute_job_tool_with_abort(
    manager: &dyn JobManager,
    input: &Map<String, Value>,
    should_abort: &dyn Fn() -> bool,
) -> ToolResult {
    execute_job_tool_impl(manager, input, Some(should_abort))
}

fn execute_job_tool_impl(
    manager: &dyn JobManager,
    input: &Map<String, Value>,
    should_abort: Option<&dyn Fn() -> bool>,
) -> ToolResult {
    let action = input.get("action").map(js_string_of).unwrap_or_default();
    let job_id = match input.get("job_id").and_then(Value::as_str) {
        Some(value) => trim_js(value).to_string(),
        None => String::new(),
    };

    let outcome = (|| -> Result<ToolResult, String> {
        if action == "list" {
            let jobs = manager.list();
            if jobs.is_empty() {
                return Ok(ToolResult::ok("No background jobs.".to_string()));
            }
            return Ok(ToolResult::ok(
                jobs.iter()
                    .map(|job| format_job_line(&job.id, &job.command, job.exited, job.code))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ));
        }
        if job_id.is_empty() {
            return Ok(ToolResult::fail(format!(
                "job action \"{action}\" requires job_id."
            )));
        }
        if action == "output" {
            let Some(chunk) = manager.read(&job_id, offset_of(input)) else {
                return Ok(ToolResult::fail(format!("Job {job_id} was not found.")));
            };
            return Ok(ToolResult::ok(format_chunk(
                &job_id,
                &chunk,
                max_chars_of(input),
                None,
            )));
        }
        if action == "wait" {
            let timeout_ms = clamp_wait_ms(input.get("timeout_ms"));
            let max_chars = max_chars_of(input);
            let until = if input.get("until").and_then(Value::as_str) == Some("output") {
                WaitUntil::Output
            } else {
                WaitUntil::Exit
            };
            let started_at = std::time::Instant::now();
            let deadline = started_at + std::time::Duration::from_millis(timeout_ms as u64);
            let outcome = match should_abort {
                Some(should_abort) => wait_with_abort(
                    manager,
                    &job_id,
                    offset_of(input),
                    until,
                    deadline,
                    should_abort,
                ),
                None => match manager.wait(
                    &job_id,
                    JobWaitOptions {
                        offset: offset_of(input),
                        timeout_ms: timeout_ms as i64,
                        until,
                    },
                ) {
                    Some(chunk) => WaitOutcome::Chunk(chunk),
                    None => WaitOutcome::Missing,
                },
            };
            let chunk = match outcome {
                WaitOutcome::Chunk(chunk) => chunk,
                WaitOutcome::Missing => {
                    return Ok(ToolResult::fail(format!("Job {job_id} was not found.")));
                }
                WaitOutcome::Aborted => {
                    return Ok(ToolResult::fail(
                        "Tool call not executed: the turn was aborted.".to_string(),
                    ));
                }
            };
            let waited = (started_at.elapsed().as_secs_f64() / 1.0).round();
            let note = if chunk.exited {
                None
            } else {
                Some(format!("still running after {waited}s"))
            };
            return Ok(ToolResult::ok(format_chunk(
                &job_id,
                &chunk,
                max_chars,
                note.as_deref(),
            )));
        }
        if action == "input" {
            let data = input.get("data").and_then(Value::as_str).unwrap_or("");
            if data.is_empty() {
                return Ok(ToolResult::fail(
                    "job action \"input\" requires data.".to_string(),
                ));
            }
            manager.write(&job_id, data)?;
            return Ok(ToolResult::ok(format!(
                "Wrote {} characters to job {job_id}.",
                utf16_len(data)
            )));
        }
        if action == "resize" {
            let cols = to_number(input.get("cols").unwrap_or(&Value::Null)).floor();
            let rows = to_number(input.get("rows").unwrap_or(&Value::Null)).floor();
            if !cols.is_finite()
                || !rows.is_finite()
                || cols < 10.0
                || cols > 500.0
                || rows < 1.0
                || rows > 200.0
            {
                return Ok(ToolResult::fail(
                    "job action \"resize\" requires cols (10-500) and rows (1-200).".to_string(),
                ));
            }
            if !manager.has_resize() {
                return Ok(ToolResult::fail(format!(
                    "Job {job_id} does not support resize (not a PTY)."
                )));
            }
            let resized = manager.resize(&job_id, cols as i64, rows as i64)?;
            return Ok(ToolResult {
                output: if resized {
                    format!("Resized job {job_id} to {}x{}.", cols as i64, rows as i64)
                } else {
                    format!("Job {job_id} was not found or does not support resize.")
                },
                ok: resized,
                ..ToolResult::default()
            });
        }
        if action == "kill" {
            manager.kill(&job_id)?;
            return Ok(ToolResult::ok(format!("Stopped job {job_id}.")));
        }
        Ok(ToolResult::fail(format!("Unknown job action: {action}")))
    })();

    match outcome {
        Ok(result) => result,
        Err(message) => ToolResult::fail(format!("job {action} failed: {message}")),
    }
}

/// `String(value ?? "")`：null / undefined → 空串，其余按 JS 的字符串化。
fn js_string_of(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => {
            meow_context::js::number_to_string(number.as_f64().unwrap_or(f64::NAN))
        }
        other => meow_context::js::stringify(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn definition_exposes_the_six_actions() {
        let definition = job_tool_definition();
        let actions = &definition["function"]["parameters"]["properties"]["action"]["enum"];
        assert_eq!(
            actions,
            &json!(["list", "output", "wait", "input", "resize", "kill"])
        );
    }

    #[test]
    fn max_chars_is_clamped_to_two_hundred() {
        let input: Map<String, Value> =
            [("max_chars".to_string(), json!(10))].into_iter().collect();
        assert_eq!(max_chars_of(&input), 200.0);
        let missing = Map::new();
        assert_eq!(max_chars_of(&missing), DEFAULT_JOB_OUTPUT_CHARS);
    }

    #[test]
    fn wait_timeout_is_clamped_into_the_window() {
        assert_eq!(clamp_wait_ms(Some(&json!(10))), 1_000.0);
        assert_eq!(clamp_wait_ms(Some(&json!(9_999_999))), 300_000.0);
        assert_eq!(clamp_wait_ms(None), JOB_WAIT_DEFAULT_MS);
        assert_eq!(clamp_wait_ms(Some(&json!("abc"))), JOB_WAIT_DEFAULT_MS);
    }

    #[test]
    fn ansi_sequences_are_stripped_from_job_output() {
        assert_eq!(clean_job_output("plain"), "plain");
        assert_eq!(clean_job_output("\u{1b}[31mred\u{1b}[0m"), "red");
    }

    #[test]
    fn chunk_format_reports_next_offset_and_status() {
        let chunk = JobChunk {
            data: "hello".to_string(),
            offset: 5,
            buffer_start: 0,
            truncated: false,
            exited: false,
            code: None,
        };
        let text = format_chunk("job-1", &chunk, 12_000.0, None);
        assert_eq!(text, "hello\n[job job-1 · running · next offset 5]");
    }

    #[test]
    fn empty_chunk_says_no_new_output() {
        let chunk = JobChunk {
            data: String::new(),
            offset: 0,
            buffer_start: 0,
            truncated: true,
            exited: true,
            code: Some(0),
        };
        let text = format_chunk("job-1", &chunk, 12_000.0, None);
        assert_eq!(
            text,
            "[job job-1 · exited (code 0) · next offset 0 · older output dropped]\n(no new output)"
        );
    }
}
