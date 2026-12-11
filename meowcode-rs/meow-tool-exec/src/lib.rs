//! MeowCode 执行类工具（对齐 `src/agent/exec/**`、`src/agent/tools.ts` 的 run_command /
//! run_code / job 三个 case、`src/agent/code-mode.ts`、`src/agent/job-tools.ts`、`src/agent/jobs.ts`）。
//!
//! 分三块落地：
//! - **run_command**：[`shell::run_shell_command`] 只负责「怎么起进程、拿到什么字节」，
//!   [`run_command::run_command`] 负责工具语义（截断、落盘、退出码与超时文案、沙箱拒绝）。
//!   这条分层是 Node 的原样结构 —— 执行面不认识 `ToolResult`。
//! - **run_code**：[`code_mode::run_code_in_sandbox`] 用 QuickJS 复刻 Node `vm` 沙箱，
//!   只暴露 `meow` 桥与受限 `console`；只读桥自己实现，写 / 命令桥一律转给宿主的
//!   [`code_mode::HostToolBridge`]（路径守卫与审批都在宿主，沙箱不复制这些规则）。
//! - **job**：[`jobs`] 是后台任务管理器接口与本地实现，[`job_tools`] 是 `job` 工具的
//!   action 分发与回执文案。
//!
//! 沙箱：策略 / 拒绝理由 / 运行参数 / Windows 执行器全部来自 `meow-sandbox`，
//! **没有任何一条隔离手段在这里被放宽** —— 沙箱不可用时如实报 `sandboxUnavailable`，
//! 绝不回退到无沙箱执行。

pub mod capture;
pub mod code_mode;
pub mod encoding;
pub mod env;
pub mod guidance;
pub mod job_tools;
pub mod jobs;
pub mod posix_shell;
pub mod powershell;
pub mod process_tree;
pub mod read_state;
pub mod run_command;
pub mod search;
pub mod shell;
pub mod types;

pub use capture::{CaptureHandoff, run_capture};
pub use code_mode::{
    CODE_MODE_MAX_CALLS, CODE_MODE_MAX_LOG_CHARS, CODE_MODE_MAX_READ_CHARS,
    CODE_MODE_MAX_RESULT_CHARS, CODE_MODE_TIMEOUT_MS, CodeModeInput, CodeModeResult,
    HostToolBridge, HostToolResult, run_code_in_sandbox,
};
pub use encoding::{decode_command_output, get_legacy_output_label};
pub use env::{command_env, with_plain_output_env, with_python_utf8_env};
pub use guidance::{command_timeout_hint, run_command_tool_description, shell_misuse_hint};
pub use job_tools::{
    JOB_WAIT_DEFAULT_MS, JOB_WAIT_MAX_MS, JOB_WAIT_MIN_MS, execute_job_tool, is_job_tool,
    job_tool_definition, start_background_command,
};
pub use jobs::{
    AdoptJobInput, JobChunk, JobInfo, JobManager, JobWaitOptions, combine_job_managers,
    create_local_job_manager,
};
pub use posix_shell::{default_shell_label, is_posix_shell_path, posix_shell_argv};
pub use powershell::{EXIT_CODE_SUFFIX, UTF8_OUTPUT_PREAMBLE, power_shell_argv};
pub use process_tree::kill_process_tree;
pub use run_command::{
    MAX_COMMAND_TOKENS, ToolResult, clamp_command_timeout, run_command, sleep_hint, truncate_middle,
};
pub use shell::{ShellRunOptions, ShellRunResult, run_shell_command};
pub use types::{DEFAULT_COMMAND_TIMEOUT_MS, MAX_COMMAND_OUTPUT_BYTES, MAX_COMMAND_TIMEOUT_MS};

/// `src/agent/exec/types.ts` 的 `ExecSpec` / `ExecResult` / `Unavailable` 直接复用
/// `meow-sandbox`：执行面与沙箱 runner 本来就是同一份契约，复制一份只会让两处漂移。
pub use meow_sandbox::exec::{ExecResult, ExecSpec, Unavailable};
