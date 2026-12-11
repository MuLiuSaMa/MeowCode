//! 29 个工具的静态定义（↔ `src/agent/tools.ts` 的 `toolDefinitions`）。
//!
//! Rust 侧的定义只在这里：名称、描述、参数 Schema 的文本与键序都照 Node 逐字抄录，
//! 契约测试（`tests/definitions.rs`）拿序列化结果与 `fixtures/tools/tool-definitions.json`
//! 逐字节比对。改描述 / 改键序必须两边一起改，并重跑
//! `node scripts/rust-tools-contract.mjs record`。

use serde_json::{Value, json};

/// 按 `toolDefinitions` 的数组顺序构建（`Value` 的 Map 开了 preserve_order，键序即书写序）。
pub(crate) fn build() -> Value {
    Value::Array(vec![
        // ---- 文件读取与搜索 ----
        tool(
            "list_dir",
            "List files and directories; build/dependency folders are skipped; large listings spill to .meowcode/tool-output/.",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative path (full-access mode allows absolute).",
                    },
                },
                "additionalProperties": false,
            }),
        ),
        tool(
            "read_file",
            r#"Read a UTF-8 text file (default 400 lines; result reports the next offset). Images (png/jpg/webp/gif, max 4 MB) are attached when the model accepts them. PDFs: text layer, 20 pages per call — page with pages="1-5". Oversized files and truncated tool output are saved to .meowcode/tool-output/ and can be re-read by path."#,
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative path (full-access mode allows absolute).",
                    },
                    "offset": {
                        "type": "integer",
                        "description": "1-based start line.",
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Max lines to read.",
                    },
                    "pages": {
                        "type": "string",
                        "description": r#"PDF only: page range, e.g. "1-5" or "1-3,7"."#,
                    },
                },
                "required": ["path"],
                "additionalProperties": false,
            }),
        ),
        tool(
            "read_many",
            r#"Read several text files in one call. Budget is shared fairly across files, each returned in read_file's "N: " format; files that do not fit are marked skipped. Images/binaries: use read_file."#,
            json!({
                "type": "object",
                "properties": {
                    "paths": {
                        "type": "array",
                        "description": "Workspace-relative file paths, in reading priority order (max 12).",
                        "items": {
                            "type": "string",
                        },
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Optional max lines per file (default is a fair share of the total budget).",
                    },
                },
                "required": ["paths"],
                "additionalProperties": false,
            }),
        ),
        // ---- 媒体预览 ----
        tool(
            "read_video",
            r#"Inspect a video via ffmpeg. meta: duration/resolution/fps/audio, 0 images. storyboard: 9 evenly spaced frames as one 3x3 sheet (~1.5k tokens) — start here. frames: up to 4 exact timestamps at 2048px. Needs ffmpeg (or MEOWCODE_FFMPEG)."#,
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative video path.",
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["meta", "storyboard", "frames"],
                        "description": "meta (default) / storyboard / frames.",
                    },
                    "start": {
                        "type": "string",
                        "description": r#"Range start (e.g. "00:01:30"). Default 0."#,
                    },
                    "end": {
                        "type": "string",
                        "description": "Range end. Default: duration.",
                    },
                    "timestamps": {
                        "type": "array",
                        "description": r#"frames only: <=4 timestamps, e.g. ["00:03", "1:20.5"]."#,
                        "items": {
                            "type": "string",
                        },
                    },
                },
                "required": ["path"],
                "additionalProperties": false,
            }),
        ),
        tool(
            "show_video",
            r#"Show an existing video file to the user as an inline player in the tool row and at the end of the turn. Read-only and permission-free: it does not generate, transcode or upload anything, and any path works (workspace-relative or absolute, inside or outside the workspace; mp4/webm/mov/m4v/ogv). Call it once per file when the user should watch the result; you cannot see the video yourself — use read_video when you need to inspect its frames."#,
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Path to an existing video file (workspace-relative or absolute).",
                    },
                },
                "required": ["path"],
                "additionalProperties": false,
            }),
        ),
        tool(
            "glob",
            "Find files by glob pattern without reading contents.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Glob pattern relative to the workspace.",
                    },
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative path (full-access mode allows absolute).",
                    },
                    "maxResults": {
                        "type": "integer",
                        "description": "Max paths to return (default 100, max 500).",
                    },
                },
                "required": ["pattern"],
                "additionalProperties": false,
            }),
        ),
        tool(
            "grep",
            "Search file contents with ripgrep; returns path, line number, and matching text.",
            json!({
                "type": "object",
                "properties": {
                    "pattern": {
                        "type": "string",
                        "description": "Regex, or a literal string when fixed=true.",
                    },
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative path (full-access mode allows absolute).",
                    },
                    "fixed": {
                        "type": "boolean",
                        "description": "Literal string match.",
                    },
                    "caseSensitive": {
                        "type": "boolean",
                        "description": "Case-sensitive (default true).",
                    },
                    "contextLines": {
                        "type": "integer",
                        "description": "Context lines around each match (0-10).",
                    },
                    "maxResults": {
                        "type": "integer",
                        "description": "Max matches (default 100, max 500).",
                    },
                },
                "required": ["pattern"],
                "additionalProperties": false,
            }),
        ),
        // ---- 联网 ----
        tool(
            "web_search",
            "Search the public web for current information. Use when the answer depends on recent events, releases, prices, or facts past your knowledge cutoff. Returns titles, URLs, and summaries; cite the URLs you use. Available only when the current model provider offers search.",
            json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Natural-language search query.",
                    },
                },
                "required": ["query"],
                "additionalProperties": false,
            }),
        ),
        tool(
            "web_fetch",
            "Fetch a public web page and return its readable text as Markdown. Use after web_search when snippets are not enough. HTML/text only; binary files and localhost/private hosts are rejected.",
            json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "Absolute http(s) URL.",
                    },
                },
                "required": ["url"],
                "additionalProperties": false,
            }),
        ),
        // ---- 代码沙箱 ----
        tool(
            "run_code",
            r#"Sandboxed JS for batched reads/searches/edits; only the return value is billed. `meow`: read/readMany/grep/glob/listDir (grep→[{path,line,text}], glob→[paths]); write(path,content)/edit(path,old,new)/multiEdit(edits)/run(command) use host tools and their approvals (denial→{ok:false,output}). No require/process/fetch; 30s/200 calls. Return a short excerpt."#,
            json!({
                "type": "object",
                "properties": {
                    "code": {
                        "type": "string",
                        "description": "Async body; `return` the value.",
                    },
                },
                "required": ["code"],
                "additionalProperties": false,
            }),
        ),
        // ---- 文件写入 ----
        tool(
            "write_file",
            r#"Create or fully rewrite a file. Prefer edit_file/multi_edit for existing files (much cheaper). Preserves line endings and BOM. Requires approval. Put "path" first."#,
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative path (full-access mode allows absolute).",
                    },
                    "content": {
                        "type": "string",
                        "description": "Complete file content.",
                    },
                    "force": {
                        "type": "boolean",
                        "description": "Overwrite even when the rewrite keeps most old lines (refused by default).",
                    },
                },
                "required": ["path", "content"],
                "additionalProperties": false,
            }),
        ),
        tool(
            "edit_file",
            r#"Replace oldString in a text file. Tolerates CRLF/LF, line-number prefixes, whitespace and smart-quote drift. Ambiguous matches fail (add context or set replaceAll). Result shows changed lines — do not re-read. Requires approval. Put "path" first."#,
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Workspace-relative path (full-access mode allows absolute).",
                    },
                    "oldString": {
                        "type": "string",
                        "description": "Text to replace, without read_file line-number prefixes.",
                    },
                    "newString": {
                        "type": "string",
                        "description": "Replacement text.",
                    },
                    "replaceAll": {
                        "type": "boolean",
                        "description": "Replace every occurrence (default false).",
                    },
                },
                "required": ["path", "oldString", "newString"],
                "additionalProperties": false,
            }),
        ),
        tool(
            "multi_edit",
            r#"Apply several edits in one call, optionally across files: one approval and one round trip. Same-file edits apply in order; if any fails nothing is written. Result lists changed files — do not re-read. Requires approval. Put each edit's "path" first."#,
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Default path for edits without their own.",
                    },
                    "edits": {
                        "type": "array",
                        "description": "Edits in application order.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": {
                                    "type": "string",
                                    "description": "Target file; defaults to top-level path.",
                                },
                                "oldString": {
                                    "type": "string",
                                    "description": "Text to replace, without line-number prefixes.",
                                },
                                "newString": {
                                    "type": "string",
                                    "description": "Replacement text.",
                                },
                                "replaceAll": {
                                    "type": "boolean",
                                    "description": "Replace every occurrence (default false).",
                                },
                            },
                            "required": ["oldString", "newString"],
                            "additionalProperties": false,
                        },
                    },
                },
                "required": ["edits"],
                "additionalProperties": false,
            }),
        ),
        // ---- 命令执行 ----
        tool(
            "run_command",
            r#"Run a PowerShell command in the workspace. Routine commands run automatically; only destructive ones (disk, registry, shutdown) ask first. Long output keeps head and tail; full log is saved under .meowcode/tool-output/. When the command sandbox is enabled, writes outside the workspace and configured extra roots are blocked; a blocked command may ask once to retry outside the sandbox. A command that is still running at its timeout is not killed: it becomes a background job and you get its id, so long builds and test suites can be waited on with job wait. background=true starts a long-running job (dev server, watcher) in a terminal and returns immediately. This is PowerShell, not bash: no rm -rf / export / cat / grep -r — use Remove-Item -Recurse -Force, $env:NAME='value', Get-Content, Select-String. Windows PowerShell 5.1 has no && or ||: chain with ';'. There is no stdin, so interactive prompts (Read-Host, pause, git commit without -m) hang until the timeout; for an interactive program (REPL, TUI, password-style prompt) restart it with background=true and drive it with job input instead. Edit files with edit_file/multi_edit, never by piping through PowerShell (Get-Content | Set-Content, Out-File and '>' rewrite every byte and can truncate the target). For many files at once use run_code or the project's own formatter. The shell is for build/test/run and for projecting large output (Select-Object, Select-String)."#,
            json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "PowerShell command.",
                    },
                    "background": {
                        "type": "boolean",
                        "description": "Start as a background job in a terminal and return immediately (default false). Use job wait to block for output. The user can take over in the terminal tab.",
                    },
                    "timeout_ms": {
                        "type": "number",
                        "description": r#"How long to wait before handing the command to a background job: 1000-600000 (default 120000). On timeout nothing is killed — you get a job id and keep waiting with job wait. Raise it for long builds instead of guessing."#,
                    },
                },
                "required": ["command"],
                "additionalProperties": false,
            }),
        ),
        // ---- 子 Agent 与上下文 ----
        tool(
            "task",
            r#"Spawn a subagent for one self-contained task; only its report returns. Use for broad independent work; handle quick searches and coupled edits yourself. It sees the current request and plan — give a short description and scope; pick the role via agent_type. background=true returns immediately with an agent id and notifies later; when its result is needed, use mode="wait" with agent_id and timeout_ms instead of sleeping or repeated polling. mode=resume continues an earlier subagent by agent_id (its history is kept); mode=fork copies this conversation prefix for prompt-cache reuse. mode=list shows every subagent in this session and whether it can be resumed. mode=interrupt stops a running subagent but keeps its history (resume works); mode=stop ends it permanently (resume is rejected). Concurrent agents are capped; finished slots can be reused this turn."#,
            json!({
                "type": "object",
                "properties": {
                    "description": {
                        "type": "string",
                        "description": "Short label shown in the UI; required for spawn, resume, and fork.",
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Initial instruction (spawn) or follow-up (resume). Omit on spawn to derive it from the current request and plan.",
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["spawn", "resume", "fork", "wait", "list", "interrupt", "stop"],
                        "description": "spawn = new fresh subagent (default); resume = continue agent_id; fork = copy this conversation prefix into a general subagent; wait = wait for a background subagent result; list = show subagents in this session; interrupt = stop a running subagent and keep it resumable; stop = stop it permanently (no resume).",
                    },
                    "agent_id": {
                        "type": "string",
                        "description": "Existing subagent id for mode=resume, wait, interrupt, or stop.",
                    },
                    "timeout_ms": {
                        "type": "number",
                        "description": "Wait duration for mode=wait: 1000-300000 milliseconds (default 60000). A timeout returns while the subagent keeps running.",
                    },
                    "agent_type": {
                        "type": "string",
                        "enum": ["general", "explore", "planner", "implementer", "reviewer", "verifier", "custom"],
                        "description": "general = full tools (default); explore = read-only cheapest; planner = plan; implementer = write+verify; reviewer = findings; verifier = run checks; custom = user-defined (architecture graph).",
                    },
                    "lane_id": {
                        "type": "string",
                        "description": "Lane id for gate roles in T2 governed runs.",
                    },
                    "background": {
                        "type": "boolean",
                        "description": "Return immediately; notify on completion. Default false.",
                    },
                    "provider": {
                        "type": "string",
                        "description": "Provider id; omit to inherit current.",
                    },
                    "reasoning_effort": {
                        "type": "string",
                        "description": "Reasoning effort; omit to inherit.",
                    },
                },
                "additionalProperties": false,
            }),
        ),
        tool(
            "update_plan",
            r#"Set the checklist to short, current steps. Create it early when the work needs 3+ steps or touches several files; skip quick fixes. Keep it live: when you start a step set it in_progress; once done mark it completed and start the next step in the same update. Never leave finished work open or batch updates — the checklist is the user's only progress view."#,
            json!({
                "type": "object",
                "properties": {
                    "steps": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "title": {
                                    "type": "string",
                                },
                                "status": {
                                    "type": "string",
                                    "enum": ["pending", "in_progress", "completed", "cancelled"],
                                },
                            },
                            "required": ["title", "status"],
                            "additionalProperties": false,
                        },
                        "description": "At most 12 short steps in execution order.",
                    },
                    "explanation": {
                        "type": "string",
                        "description": "Optional one-sentence status note.",
                    },
                },
                "required": ["steps"],
                "additionalProperties": false,
            }),
        ),
        tool(
            "context_status",
            "Context-window usage: tokens used, window size, headroom, compaction advice. Call before large explorations or near the limit. action=compact schedules a compaction at the next safe point (after the current tool batch) when the context is getting full.",
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["status", "compact"],
                        "description": "status = report usage (default); compact = schedule a compaction before the next model request.",
                    },
                },
                "additionalProperties": false,
            }),
        ),
        tool(
            "diagnostics",
            "Get language-server type errors/warnings for a file or directory. Read-only.",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File or directory (default '.').",
                    },
                    "maxResults": {
                        "type": "integer",
                        "description": "Max results (1-100).",
                    },
                },
                "additionalProperties": false,
            }),
        ),
        tool(
            "ask_user",
            "Ask the user and wait. Ask only when the answer would change the outcome. Batch ALL questions into ONE call (up to 4); each has 2-4 exclusive short options, plus free text.",
            json!({
                "type": "object",
                "properties": {
                    "questions": {
                        "type": "array",
                        "description": "1-4 questions",
                        "items": {
                            "type": "object",
                            "properties": {
                                "question": {
                                    "type": "string",
                                    "description": "Specific question in the user's language",
                                },
                                "options": {
                                    "type": "array",
                                    "items": {
                                        "type": "string",
                                    },
                                    "description": "2-4 mutually exclusive short options",
                                },
                            },
                            "required": ["question", "options"],
                            "additionalProperties": false,
                        },
                    },
                },
                "required": ["questions"],
                "additionalProperties": false,
            }),
        ),
        // ---- 记忆与会话检索 ----
        tool(
            "memory_read",
            "Read one long-term memory file in full; the Memory index lists saved entries.",
            json!({
                "type": "object",
                "properties": {
                    "scope": {
                        "type": "string",
                        "enum": ["user", "project"],
                        "description": r#""user" = cross-project, "project" = workspace."#,
                    },
                    "name": {
                        "type": "string",
                        "description": "Entry name from the index (kebab-case slug).",
                    },
                },
                "required": ["scope", "name"],
                "additionalProperties": false,
            }),
        ),
        tool(
            "memory_write",
            "Save or update a long-term memory across sessions. Use proactively for reusable facts (preferences, conventions, decisions): one fact per file, check the index first, never store secrets or what code/git shows.",
            json!({
                "type": "object",
                "properties": {
                    "scope": {
                        "type": "string",
                        "enum": ["user", "project"],
                        "description": r#""user" = cross-project, "project" = workspace."#,
                    },
                    "name": {
                        "type": "string",
                        "description": "Kebab-case slug, e.g. docker-cli.",
                    },
                    "description": {
                        "type": "string",
                        "description": "One-line summary for the index.",
                    },
                    "content": {
                        "type": "string",
                        "description": "Full body with the context needed later.",
                    },
                },
                "required": ["scope", "name", "description", "content"],
                "additionalProperties": false,
            }),
        ),
        tool(
            "memory_delete",
            "Delete an outdated or wrong memory and remove it from the index.",
            json!({
                "type": "object",
                "properties": {
                    "scope": {
                        "type": "string",
                        "enum": ["user", "project"],
                        "description": r#""user" = cross-project, "project" = workspace."#,
                    },
                    "name": {
                        "type": "string",
                        "description": "Entry name from the index (kebab-case slug).",
                    },
                },
                "required": ["scope", "name"],
                "additionalProperties": false,
            }),
        ),
        tool(
            "session_search",
            r#"Search this workspace's earlier sessions for past decisions, fixes, and reasons. Use when the user refers to earlier work ("last time", "before", "remember") or before asking again. Indexes user/assistant text only."#,
            json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Keywords or a short phrase (1-200 chars).",
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Max sessions to return (1-10, default 3).",
                    },
                },
                "required": ["query"],
                "additionalProperties": false,
            }),
        ),
        tool(
            "tool_search",
            "Search registered MCP/plugin tools by keyword. A match surfaces deferred tools so they become callable next turn; use it before assuming a capability is missing.",
            json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": r#"Keywords, e.g. "browser screenshot" or "figma"."#,
                    },
                    "limit": {
                        "type": "integer",
                        "description": "Max matches to surface (1-10, default 5).",
                    },
                },
                "required": ["query"],
                "additionalProperties": false,
            }),
        ),
        // ---- 后台任务与 Git ----
        tool(
            "job",
            "Inspect or control background jobs: run_command background=true, and commands that were still running at their timeout. Jobs keep running after the turn ends; the user can also open the terminal tab and take over input. Use action=wait to block until the job exits instead of sleeping between polls.",
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "output", "wait", "input", "resize", "kill"],
                        "description": r#"list = all jobs; output = new text since offset; wait = block until the job exits or the timeout hits (until="output" returns as soon as new output arrives); input = write to stdin; resize = set the terminal size (cols/rows) for a PTY job, needed by TUI programs; kill = stop the job."#,
                    },
                    "job_id": {
                        "type": "string",
                        "description": "Job id returned by run_command (background=true or after a timeout).",
                    },
                    "offset": {
                        "type": "number",
                        "description": "Next offset from the previous output call; omit to read from the start of the retained buffer (wait: only output after now).",
                    },
                    "timeout_ms": {
                        "type": "number",
                        "description": "wait only: how long to block, 1000-300000 (default 60000).",
                    },
                    "until": {
                        "type": "string",
                        "enum": ["exit", "output"],
                        "description": "wait only: exit (default) blocks until the process ends or the timeout hits and returns everything produced meanwhile; output returns as soon as there is new output.",
                    },
                    "data": {
                        "type": "string",
                        "description": "Text to write to the job's stdin (input only).",
                    },
                    "cols": {
                        "type": "number",
                        "description": "resize only: terminal columns (10-500).",
                    },
                    "rows": {
                        "type": "number",
                        "description": "resize only: terminal rows (1-200).",
                    },
                    "max_chars": {
                        "type": "number",
                        "description": "Maximum characters to return for output (default 12000).",
                    },
                },
                "required": ["action"],
                "additionalProperties": false,
            }),
        ),
        tool(
            "git",
            "Structured git operations (status/diff/log/branches/stage/commit/pull/push...). Read actions run without approval; mutating actions follow the approval mode and discard/push/pull always ask.",
            json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["status", "diff", "log", "branches", "stage", "unstage", "stage_all", "unstage_all", "discard", "commit", "branch_create", "branch_switch", "pull", "push", "resolve", "commit_context"],
                    },
                    "path": {
                        "type": "string",
                        "description": "Single path for diff/resolve (relative to the workspace).",
                    },
                    "paths": {
                        "type": "array",
                        "items": {
                            "type": "string",
                        },
                        "description": "Paths for stage/unstage/discard.",
                    },
                    "scope": {
                        "type": "string",
                        "enum": ["worktree", "index", "commit"],
                        "description": "diff scope (default worktree).",
                    },
                    "sha": {
                        "type": "string",
                        "description": "Revision for diff scope=commit.",
                    },
                    "limit": {
                        "type": "integer",
                        "description": "log entries (1-100, default 20).",
                    },
                    "message": {
                        "type": "string",
                        "description": "Commit message.",
                    },
                    "name": {
                        "type": "string",
                        "description": "Branch name.",
                    },
                    "start_point": {
                        "type": "string",
                        "description": "Branch start point (branch_create).",
                    },
                    "force": {
                        "type": "boolean",
                        "description": "branch_switch: discard changes; push: force-with-lease.",
                    },
                    "stash": {
                        "type": "boolean",
                        "description": "branch_switch: stash before switching.",
                    },
                    "set_upstream": {
                        "type": "boolean",
                        "description": "push: set upstream.",
                    },
                    "side": {
                        "type": "string",
                        "enum": ["ours", "theirs", "mark"],
                        "description": "resolve conflict side.",
                    },
                },
                "required": ["action"],
                "additionalProperties": false,
            }),
        ),
        // ---- 文件操作 ----
        tool(
            "delete_file",
            "Delete one file (or a symbolic link itself). Directories are not supported. The file is snapshotted before deletion so session rewind can restore it.",
            json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "File path.",
                    },
                },
                "required": ["path"],
                "additionalProperties": false,
            }),
        ),
        tool(
            "move_file",
            "Move or rename a file, preserving bytes, BOM and line endings. Refuses to overwrite an existing target unless overwrite=true.",
            json!({
                "type": "object",
                "properties": {
                    "from": {
                        "type": "string",
                        "description": "Source path.",
                    },
                    "to": {
                        "type": "string",
                        "description": "Destination path.",
                    },
                    "overwrite": {
                        "type": "boolean",
                        "description": "Replace an existing destination (default false).",
                    },
                },
                "required": ["from", "to"],
                "additionalProperties": false,
            }),
        ),
        tool(
            "apply_patch",
            "Apply a Codex-style patch with *** Begin Patch / *** Update File / *** Add File / *** Delete File and @@ hunks. All hunks must match or nothing is written.",
            json!({
                "type": "object",
                "properties": {
                    "patch": {
                        "type": "string",
                        "description": "The patch text.",
                    },
                },
                "required": ["patch"],
                "additionalProperties": false,
            }),
        ),
    ])
}

/// 统一外壳：`type` / `function{name,description,parameters}`，键序与 Node 一致。
fn tool(name: &str, description: &str, parameters: Value) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": parameters,
        },
    })
}
