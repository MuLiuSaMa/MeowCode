//! 命令沙箱：策略判定、拒绝理由、运行参数拼装与执行器（对齐 `src/agent/sandbox/`）。
//!
//! 分两档落地：
//! - **纯逻辑档**（`types` / `policy` / `denial` / `errors` / `runner_args` / `exec` /
//!   `abi` / `sid` / `boundary` / `winpath` / `jsstr` / `sha256`）：不碰 Win32，
//!   与 Node 的 `dist/agent/sandbox/**` 逐字段、逐字节对齐，由
//!   `scripts/rust-sandbox-contract.mjs record` 录制的矩阵（`meowcode-rs/fixtures/sandbox/`）
//!   在 `tests/pure_logic.rs` 里逐条比对；
//! - **执行器档**（`win`）：作业对象 + 受限令牌 + Low 完整性 + ACL 授权，
//!   由 `tests/executor.rs` 与 Node 的等价入口真实双跑。
//!
//! 隔离强度是硬约束：任何一条手段无法等价实现时都必须停下来报告，
//! 而不是换一个更弱的实现顶上。

pub mod abi;
pub mod boundary;
pub mod capture;
pub mod denial;
pub mod errors;
pub mod exec;
pub mod jsstr;
pub mod policy;
pub mod runner_args;
pub mod sha256;
pub mod sid;
pub mod types;
pub mod winpath;

#[cfg(windows)]
pub mod win;

pub use denial::{SandboxDenialInput, classify_sandbox_denial};
pub use errors::{SandboxConfigError, SandboxConfigErrorCode, Win32Error, sandbox_error_message};
pub use exec::{
    ExecResult, ExecSpec, Unavailable, cleanup_old_sandbox_temp_dirs, default_sandbox_temp_root,
    runner_env, sandbox_node_path, sandbox_runner_path, unavailable, wrap_exec_spec,
};
pub use policy::{
    EnvSettingsOutcome, get_sandbox_settings, normalize_sandbox_settings,
    read_sandbox_settings_from_env, reset_sandbox_settings_for_tests, set_sandbox_settings,
};
pub use runner_args::{
    RunnerInvocation, SandboxRunnerArgumentError, build_runner_argv, build_windows_command_line,
    parse_runner_argv, resolve_executable_on_path,
};
pub use sid::{temp_write_sid, workspace_write_sid};
pub use types::{
    DEFAULT_SANDBOX_TIMEOUT_MS, MAX_SANDBOX_TIMEOUT_MS, MIN_SANDBOX_TIMEOUT_MS, SandboxDenial,
    SandboxDenialKind, SandboxMode, SandboxSettings, default_sandbox_settings,
};
