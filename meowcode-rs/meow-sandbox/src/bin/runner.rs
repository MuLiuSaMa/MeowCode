//! `meow-sandbox-runner`：与 `src/agent/sandbox/windows/runner.ts` 逐条对齐的独立执行器。
//!
//! 稳定 argv 契约（server 侧构建）：
//! ```text
//! meow-sandbox-runner --workspace <absReal> [--writable <abs>...]
//!                     [--temp <abs>|--no-temp] --mode workspace-write
//!                     -- <exe> [argv...]
//! meow-sandbox-runner --revoke --workspace <absReal> [--writable <abs>...]
//! ```
//!
//! 失败契约：stderr `meowcode-sandbox-run: <detail>` + 退出码 127。
//! **子进程永远不会被无限制地起出来**；成功时不写任何字节。
//!
//! stdio 与 Node 一致地**直接继承**（`run_sandboxed_inherited`）：runner 不建第二层
//! 管道、不缓冲、不做 ANSI 清理与截断——那是外层采集（`runCapture`）的职责。
//! 早先的「库内采集再回放」实现会让长命令直到结束才吐字节、且 stdout/stderr 交错顺序
//! 丢失，属于可观测行为偏差，已按契约改掉。

use std::io::Write;

use meow_sandbox::runner_args::{RunnerInvocation, parse_runner_argv};
use meow_sandbox::types::SandboxMode;
use meow_sandbox::win::{
    RUNNER_FAILURE_EXIT, RUNNER_SIGNATURE, RunnerFailure, SandboxRunRequest, revoke_sandbox_grants,
    run_sandboxed_inherited,
};
use serde_json::{Map, Value};

fn debug_log(detail: &str) {
    if std::env::var("MEOWCODE_SANDBOX_DEBUG").as_deref() == Ok("1") {
        let mut stderr = std::io::stderr();
        let _ = writeln!(stderr, "{RUNNER_SIGNATURE}: {detail}");
    }
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let parsed = match parse_runner_argv(&argv) {
        Ok(parsed) => parsed,
        Err(error) => {
            let mut stderr = std::io::stderr();
            let _ = writeln!(stderr, "{RUNNER_SIGNATURE}: {error}");
            std::process::exit(RUNNER_FAILURE_EXIT as i32);
        }
    };

    match parsed {
        RunnerInvocation::Revoke {
            workspace,
            writable_roots,
        } => match revoke_sandbox_grants(&workspace, &writable_roots) {
            Ok(revoked) => {
                let mut stdout = std::io::stdout();
                let _ = write!(
                    stdout,
                    "{}",
                    if revoked { "revoked\n" } else { "no-grant\n" }
                );
                std::process::exit(0);
            }
            Err(failure) => fail(failure),
        },
        RunnerInvocation::Run {
            workspace,
            writable_roots,
            temp_root,
            mode,
            executable,
            args,
        } => {
            if mode == SandboxMode::ReadOnly {
                fail(RunnerFailure(
                    "read-only sandbox mode is not implemented yet".to_string(),
                ));
            }
            let env: Map<String, Value> = std::env::vars()
                .map(|(key, value)| (key, Value::from(value)))
                .collect();
            let request = SandboxRunRequest {
                workspace,
                writable_roots,
                temp_root,
                mode,
                executable,
                args,
                env,
                // runner 自身不设超时：外层（server / runCapture）负责，
                // 超时时杀 runner 进程树，Job 的 kill-on-close 兜底。
                timeout_ms: u32::MAX,
                max_capture_bytes: usize::MAX,
            };
            match run_sandboxed_inherited(&request) {
                Ok(outcome) => {
                    debug_log(&format!("pid {}", outcome.pid));
                    // 全 32 位回传：GetExitCodeProcess 的 uint32 直接交给退出码。
                    std::process::exit(outcome.exit_code as i32);
                }
                Err(failure) => fail(failure),
            }
        }
    }
}

fn fail(failure: RunnerFailure) -> ! {
    let mut stderr = std::io::stderr();
    let _ = writeln!(stderr, "{RUNNER_SIGNATURE}: {failure}");
    std::process::exit(RUNNER_FAILURE_EXIT as i32);
}
