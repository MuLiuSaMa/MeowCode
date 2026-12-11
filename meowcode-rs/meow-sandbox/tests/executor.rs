//! 执行器档契约：真实命令双跑。
//!
//! - Node 侧：`node scripts/rust-sandbox-contract.mjs exec`（`wrapExecSpec` + `runCapture`，
//!   也就是生产里 `run_command` 真正走的那条路）；
//! - Rust 侧：`meow_sandbox::win::run_sandboxed`（自己的执行器）。
//!
//! 比的是可观测行为：退出码、stdout / stderr 原始字节、截断边界、超时行为、
//! 以及**进程树不留残留**（起一个会 spawn 子进程/孙进程的命令，超时后全部被杀）。
//!
//! **契约里没有任何放宽隔离的开关**：两侧都用同一份 settings、同一组可写根、
//! 同一条命令；沙箱不可用时如实报 `sandboxUnavailable`，绝不回退无沙箱执行。

#![cfg(windows)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Map, Value, json};

/// 执行器用例必须串行：12 条各自起 node + cmd + powershell，
/// 并行时 Windows 会很快回收 PID，「残留进程」探测就会误报成别的进程。
static TEST_LOCK: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("..")
}

fn contract_script() -> PathBuf {
    repo_root()
        .join("scripts")
        .join("rust-sandbox-contract.mjs")
}

fn dist_runner() -> PathBuf {
    repo_root()
        .join("dist")
        .join("agent")
        .join("sandbox")
        .join("windows")
        .join("runner.js")
}

/// 在 PATH 里找 node.exe（Rust 侧没有 `process.execPath`）。
fn node_exe() -> String {
    let path = std::env::var("PATH").unwrap_or_default();
    for dir in path.split(';').filter(|part| !part.is_empty()) {
        let candidate = Path::new(dir).join("node.exe");
        if candidate.is_file() {
            return candidate.to_string_lossy().to_string();
        }
    }
    panic!("node.exe not found on PATH; the executor contract needs the Node side");
}

/// 一次双跑的公共结果形状（两侧都归一化成它再比）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Outcome {
    unavailable: Option<String>,
    code: Option<i64>,
    timed_out: bool,
    capped: bool,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_tail: Vec<u8>,
    stderr_tail: Vec<u8>,
    stdout_omitted: usize,
    stderr_omitted: usize,
    leftover_pids: Vec<u32>,
    checked_pids: Vec<u32>,
}

struct Fixture {
    workspace: PathBuf,
    outside: PathBuf,
    local_app_data: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().join(format!(
            "meow-sandbox-exec-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let workspace = base.join("workspace");
        let outside = base.join("outside");
        let local_app_data = base.join("localappdata");
        for dir in [&workspace, &outside, &local_app_data] {
            std::fs::create_dir_all(dir).expect("create fixture dir");
        }
        Self {
            workspace,
            outside,
            local_app_data,
        }
    }

    fn cleanup(&self) {
        let base = self.workspace.parent().unwrap_or(&self.workspace);
        // 被硬杀的进程树在「已退出」之后仍会短暂占着文件句柄，第一次 remove_dir_all
        // 经常吃 ERROR_SHARING_VIOLATION / ERROR_ACCESS_DENIED。重试几次再放弃，
        // 否则 TEMP 里会越堆越多（实测树形用例每次都漏一个目录）。
        for attempt in 0..10 {
            match std::fs::remove_dir_all(base) {
                Ok(()) => return,
                Err(_) if attempt < 9 => std::thread::sleep(Duration::from_millis(200)),
                Err(_) => break,
            }
        }
        // 兜底：先 icacls 把我们加的能力 ACE / deny / Low 标签清掉，再删一次。
        let _ = Command::new("icacls")
            .arg(base)
            .args(["/reset", "/t", "/c", "/q"])
            .output();
        let _ = std::fs::remove_dir_all(base);
    }
}

fn base_env() -> Map<String, Value> {
    let mut env = Map::new();
    for key in ["PATH", "SystemRoot", "COMSPEC", "WINDIR", "PATHEXT"] {
        if let Ok(value) = std::env::var(key) {
            env.insert(key.to_string(), Value::from(value));
        }
    }
    env
}

fn request_for(fixture: &Fixture, args: &[&str], timeout_ms: u32, max_capture: usize) -> Value {
    json!({
        "mode": "run",
        "workspace": fixture.workspace.to_string_lossy(),
        "writableRoots": [],
        "allowTemp": true,
        "executable": "cmd.exe",
        "args": args,
        "env": base_env(),
        "timeoutMs": timeout_ms,
        "maxCaptureBytes": max_capture,
    })
}

/// Node 侧等价入口：把请求喂给 `scripts/rust-sandbox-contract.mjs exec`。
fn node_run(fixture: &Fixture, request: &Value) -> Outcome {
    let mut child = Command::new(node_exe())
        .arg(contract_script())
        .arg("exec")
        .current_dir(repo_root())
        .env("MEOWCODE_SANDBOX_RUNNER", dist_runner())
        .env("MEOWCODE_SANDBOX_NODE", node_exe())
        .env("LOCALAPPDATA", &fixture.local_app_data)
        .env_remove("MEOWCODE_SANDBOX_KOFFI")
        .env_remove("MEOWCODE_SANDBOX_DEBUG")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn node contract runner");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(request.to_string().as_bytes())
        .expect("write request");
    let output = child
        .wait_with_output()
        .expect("node contract runner finishes");
    if !output.status.success() {
        panic!(
            "node exec failed: status={:?}\nstdout={}\nstderr={}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let payload: Value =
        serde_json::from_slice(&output.stdout).expect("node exec prints a JSON payload");
    outcome_from_json(&payload)
}

fn decode_base64(value: &Value) -> Vec<u8> {
    let text = value.as_str().unwrap_or_default();
    base64_decode(text)
}

fn base64_decode(text: &str) -> Vec<u8> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut lookup = [255u8; 256];
    for (index, byte) in TABLE.iter().enumerate() {
        lookup[*byte as usize] = index as u8;
    }
    let mut out = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0u32;
    for byte in text.bytes() {
        if byte == b'=' || byte == b'\n' || byte == b'\r' {
            continue;
        }
        let value = lookup[byte as usize];
        if value == 255 {
            continue;
        }
        buffer = (buffer << 6) | value as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
        }
    }
    out
}

fn outcome_from_json(payload: &Value) -> Outcome {
    Outcome {
        unavailable: payload
            .get("sandboxUnavailable")
            .and_then(Value::as_object)
            .map(|object| serde_json::to_string(object).unwrap()),
        code: payload.get("code").and_then(Value::as_i64),
        timed_out: payload
            .get("timedOut")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        capped: payload
            .get("capped")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        stdout: decode_base64(&payload["stdout"]),
        stderr: decode_base64(&payload["stderr"]),
        stdout_tail: decode_base64(&payload["stdoutTail"]),
        stderr_tail: decode_base64(&payload["stderrTail"]),
        stdout_omitted: payload
            .get("stdoutOmittedBytes")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
        stderr_omitted: payload
            .get("stderrOmittedBytes")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
        leftover_pids: payload
            .get("leftoverPids")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_u64)
                    .map(|pid| pid as u32)
                    .collect()
            })
            .unwrap_or_default(),
        checked_pids: payload
            .get("checkedPids")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_u64)
                    .map(|pid| pid as u32)
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Rust 侧执行器：同一份请求，交给 `run_sandboxed`。
fn rust_run(fixture: &Fixture, request: &Value) -> Outcome {
    use meow_sandbox::types::SandboxMode;
    use meow_sandbox::win::{SandboxRunRequest, run_sandboxed};

    let env = request
        .get("env")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // Node 侧子进程拿的是 `runnerEnv(spec.env)`，Rust 侧要拼出同一份。
    let child_env = meow_sandbox::runner_env(&env, &Map::new());

    let requested_executable = request
        .get("executable")
        .and_then(Value::as_str)
        .unwrap_or("cmd.exe")
        .to_string();
    let executable = meow_sandbox::resolve_executable_on_path(&requested_executable, &env, "win32")
        .unwrap_or_else(|| panic!("{requested_executable} resolves on PATH"));
    let args: Vec<String> = request
        .get("args")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_str().unwrap_or_default().to_string())
                .collect()
        })
        .unwrap_or_default();

    let outcome = run_sandboxed(&SandboxRunRequest {
        workspace: request
            .get("workspace")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        writable_roots: Vec::new(),
        temp_root: Some(
            fixture
                .local_app_data
                .join("MeowCode")
                .join("sandbox-temp")
                .to_string_lossy()
                .to_string(),
        ),
        mode: SandboxMode::WorkspaceWrite,
        executable,
        args,
        env: child_env,
        timeout_ms: request
            .get("timeoutMs")
            .and_then(Value::as_u64)
            .unwrap_or(30_000) as u32,
        max_capture_bytes: request
            .get("maxCaptureBytes")
            .and_then(Value::as_u64)
            .unwrap_or(65_536) as usize,
    });

    // 与 Node 侧同口径：补 500ms 再探测残留。
    std::thread::sleep(Duration::from_millis(500));
    let pid_files: Vec<String> = request
        .get("pidFiles")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| item.as_str().unwrap_or_default().to_string())
                .collect()
        })
        .unwrap_or_default();
    let mut checked = Vec::new();
    for file in pid_files {
        let path = fixture.workspace.join(file);
        if let Ok(text) = std::fs::read_to_string(&path) {
            for line in text.lines() {
                if let Ok(pid) = line.trim().parse::<u32>() {
                    if pid > 0 {
                        checked.push(pid);
                    }
                }
            }
        }
    }
    // 用严格判定（内核信号量已置位 = 已退出）：`OpenProcess` 对「已退出但仍被
    // 句柄持有的僵尸对象」照样成功，Job 的 kill-on-close 又是异步投递，用
    // `process_alive` 会把已死的 pid 误报成残留。
    let leftover: Vec<u32> = checked
        .iter()
        .copied()
        .filter(|pid| process_running(*pid))
        .collect();

    Outcome {
        unavailable: None,
        code: outcome.result.code,
        timed_out: outcome.result.timed_out,
        capped: outcome.result.capped,
        stdout: outcome.result.stdout,
        stderr: outcome.result.stderr,
        stdout_tail: outcome.result.stdout_tail,
        stderr_tail: outcome.result.stderr_tail,
        stdout_omitted: outcome.result.stdout_omitted_bytes,
        stderr_omitted: outcome.result.stderr_omitted_bytes,
        leftover_pids: leftover,
        checked_pids: checked,
    }
}

/// 「还在跑」的严格判定：进程对象在所有句柄关闭前都不会消失，
/// `OpenProcess` 对**已退出但仍被某处持有句柄**的僵尸对象照样成功
/// （实测 `tasklist` 已报「没有运行的任务」，`OpenProcess` 仍返回有效句柄）。
/// 所以必须再问一次内核：信号量已置位 = 已退出。
///
/// 硬杀 runner 的用例必须用这个：Job 的 kill-on-close 是异步投递，
/// 父进程（cargo test）持有的句柄会让僵尸对象短暂存活，误报成「残留」。
fn process_running(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    // SAFETY: 只请求查询 + 同步权限，句柄立刻关闭。
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        )
    };
    if handle.is_null() {
        return false;
    }
    // SAFETY: 句柄有效；超时传 0 = 只做一次非阻塞探测。
    let waited = unsafe { WaitForSingleObject(handle, 0) };
    unsafe {
        CloseHandle(handle);
    }
    waited == WAIT_TIMEOUT
}

fn describe(outcome: &Outcome) -> String {
    format!(
        "code={:?} timedOut={} capped={} stdout={:?} stderr={:?} tail={:?} omitted={}/{} leftover={:?} checked={:?}",
        outcome.code,
        outcome.timed_out,
        outcome.capped,
        String::from_utf8_lossy(&outcome.stdout),
        String::from_utf8_lossy(&outcome.stderr),
        String::from_utf8_lossy(&outcome.stdout_tail),
        outcome.stdout_omitted,
        outcome.stderr_omitted,
        outcome.leftover_pids,
        outcome.checked_pids,
    )
}

fn assert_same(case: &str, node: &Outcome, rust: &Outcome) {
    assert_eq!(
        node,
        rust,
        "双跑不一致 [{case}]\n  node: {}\n  rust: {}",
        describe(node),
        describe(rust)
    );
}

// ---------------------------------------------------------------------------
// 用例
// ---------------------------------------------------------------------------

#[test]
fn exit_code_and_empty_output_match() {
    let _guard = serial();
    let fixture = Fixture::new("exit");
    let request = request_for(&fixture, &["/d", "/s", "/c", "exit 3"], 30_000, 65_536);
    let node = node_run(&fixture, &request);
    let rust = rust_run(&fixture, &request);
    assert!(
        node.unavailable.is_none(),
        "Node 侧沙箱不可用：{:?}",
        node.unavailable
    );
    assert_eq!(
        node.code,
        Some(3),
        "cmd /c exit 3 应该回 3：{}",
        describe(&node)
    );
    assert!(node.stdout.is_empty() && node.stderr.is_empty());
    assert_same("exit 3", &node, &rust);
    fixture.cleanup();
}

#[test]
fn stdout_and_stderr_bytes_match() {
    let _guard = serial();
    let fixture = Fixture::new("bytes");
    // 混合 ASCII / UTF-8 / CRLF 的原始字节；`type` 原样吐出来。
    let mut data = Vec::new();
    data.extend_from_slice("行 1\r\n".as_bytes());
    data.extend_from_slice(b"line 2\n");
    data.extend_from_slice(&[0x00, 0xff, 0xfe, 0x41]);
    std::fs::write(fixture.workspace.join("data.bin"), &data).expect("write data.bin");

    let request = request_for(
        &fixture,
        &[
            "/d",
            "/s",
            "/c",
            "type data.bin & echo to-stderr 1>&2 & echo to-stdout",
        ],
        30_000,
        65_536,
    );
    let node = node_run(&fixture, &request);
    let rust = rust_run(&fixture, &request);
    assert_eq!(node.code, Some(0), "{}", describe(&node));
    assert!(
        node.stdout.starts_with(&data),
        "stdout 必须原样带出文件字节：{}",
        describe(&node)
    );
    assert!(
        String::from_utf8_lossy(&node.stderr).contains("to-stderr"),
        "stderr 必须带出重定向内容：{}",
        describe(&node)
    );
    assert_same("stdout/stderr 字节", &node, &rust);
    fixture.cleanup();
}

#[test]
fn ansi_sequences_are_stripped_identically() {
    let _guard = serial();
    let fixture = Fixture::new("ansi");
    let data = b"\x1b[31mred\x1b[0m plain \x1b]0;title\x07 tail \x1b[1;32mgreen\x1b[0m";
    std::fs::write(fixture.workspace.join("ansi.bin"), data).expect("write ansi.bin");

    let request = request_for(
        &fixture,
        &["/d", "/s", "/c", "type ansi.bin"],
        30_000,
        65_536,
    );
    let node = node_run(&fixture, &request);
    let rust = rust_run(&fixture, &request);
    assert!(
        !node.stdout.contains(&0x1b),
        "ANSI 控制字节必须被清掉：{}",
        describe(&node)
    );
    assert!(
        node.stdout.starts_with(b"red plain  tail "),
        "{}",
        describe(&node)
    );
    assert_same("ANSI 清理", &node, &rust);
    fixture.cleanup();
}

/// 截断边界：内容全是 `\n` 时 `trimTail` 的行对齐结果与 chunk 划分无关
/// （`indexOf(0x0a, excess) === excess` → `cut = excess + 1`），
/// 所以 head / tail / omitted 三段都能逐字节比。
#[test]
fn output_truncation_boundary_matches() {
    let _guard = serial();
    let fixture = Fixture::new("trunc");
    let total = 20_000usize;
    let data = vec![b'\n'; total];
    std::fs::write(fixture.workspace.join("big.bin"), &data).expect("write big.bin");

    let limit = 4_096usize;
    let request = request_for(&fixture, &["/d", "/s", "/c", "type big.bin"], 30_000, limit);
    let node = node_run(&fixture, &request);
    let rust = rust_run(&fixture, &request);

    let head_limit = ((limit as f64) * 0.75).floor() as usize;
    assert_eq!(node.stdout.len(), head_limit, "head 必须是上限的 3/4");
    assert!(node.capped, "超上限必须标记 capped：{}", describe(&node));
    assert_eq!(
        node.stdout_omitted,
        total - node.stdout.len() - node.stdout_tail.len(),
        "omitted 必须等于中间丢掉的字节数"
    );
    assert!(
        node.stdout_tail.len() <= limit - head_limit,
        "tail 不得超过剩余份额"
    );
    assert_same("截断边界", &node, &rust);
    fixture.cleanup();
}

/// 行内容混排时，`trimTail` 的行对齐依赖**读到的 chunk 边界**（Node 用 libuv 的管道读，
/// Rust 用自己的 64KB 缓冲），所以这一条只断言与 chunk 无关的不变量。
#[test]
fn output_truncation_invariants_hold_for_mixed_lines() {
    let _guard = serial();
    let fixture = Fixture::new("trunc-mixed");
    let mut data = Vec::new();
    for index in 0..4000u32 {
        data.extend_from_slice(format!("line {index:05} 中文内容\n").as_bytes());
    }
    std::fs::write(fixture.workspace.join("mixed.bin"), &data).expect("write mixed.bin");

    let limit = 4_096usize;
    let request = request_for(
        &fixture,
        &["/d", "/s", "/c", "type mixed.bin"],
        30_000,
        limit,
    );
    let node = node_run(&fixture, &request);
    let rust = rust_run(&fixture, &request);

    for (label, outcome) in [("node", &node), ("rust", &rust)] {
        assert!(
            outcome.capped,
            "[{label}] 超上限必须 capped：{}",
            describe(outcome)
        );
        assert_eq!(
            outcome.stdout,
            data[..outcome.stdout.len()].to_vec(),
            "[{label}] head 必须逐字节等于输出的开头"
        );
        assert!(
            outcome.stdout_tail.len() <= limit - outcome.stdout.len(),
            "[{label}] tail 不得超过剩余份额"
        );
        assert!(
            data.ends_with(&outcome.stdout_tail),
            "[{label}] tail 必须是输出的后缀"
        );
        assert_eq!(
            outcome.stdout_omitted,
            data.len() - outcome.stdout.len() - outcome.stdout_tail.len(),
            "[{label}] omitted 必须等于中间丢掉的字节数"
        );
    }
    fixture.cleanup();
}

#[test]
fn writes_inside_the_workspace_succeed_on_both_sides() {
    let _guard = serial();
    let fixture = Fixture::new("write-in");
    let request = request_for(
        &fixture,
        &["/d", "/s", "/c", "echo hello > inside.txt"],
        30_000,
        65_536,
    );
    let node = node_run(&fixture, &request);
    assert_eq!(node.code, Some(0), "{}", describe(&node));
    assert!(
        fixture.workspace.join("inside.txt").is_file(),
        "工作区内的写入必须成功"
    );
    let rust = rust_run(&fixture, &request);
    assert_eq!(rust.code, Some(0), "{}", describe(&rust));
    assert_same("工作区内写入", &node, &rust);
    fixture.cleanup();
}

#[test]
fn writes_outside_the_workspace_are_denied_on_both_sides() {
    let _guard = serial();
    let fixture = Fixture::new("write-out");
    let target = fixture.outside.join("escape.txt");
    let command = format!("echo x > \"{}\"", target.to_string_lossy());
    let request = request_for(&fixture, &["/d", "/s", "/c", &command], 30_000, 65_536);

    let node = node_run(&fixture, &request);
    assert_ne!(
        node.code,
        Some(0),
        "工作区外的写入必须失败：{}",
        describe(&node)
    );
    assert!(!target.exists(), "工作区外的文件不能被创建");

    let rust = rust_run(&fixture, &request);
    assert_ne!(
        rust.code,
        Some(0),
        "Rust 侧工作区外的写入必须失败：{}",
        describe(&rust)
    );
    assert!(!target.exists(), "Rust 侧工作区外的文件不能被创建");
    assert_same("工作区外写入被拒", &node, &rust);
    fixture.cleanup();
}

#[test]
fn deletes_outside_the_workspace_are_denied_on_both_sides() {
    let _guard = serial();
    let fixture = Fixture::new("delete-out");
    let target = fixture.outside.join("keep.txt");
    std::fs::write(&target, b"keep").expect("write keep.txt");
    let command = format!("del /f /q \"{}\"", target.to_string_lossy());
    let request = request_for(&fixture, &["/d", "/s", "/c", &command], 30_000, 65_536);

    let node = node_run(&fixture, &request);
    assert_ne!(
        node.code,
        Some(0),
        "工作区外的删除必须失败：{}",
        describe(&node)
    );
    assert!(target.exists(), "工作区外的文件不能被删掉");

    let rust = rust_run(&fixture, &request);
    assert_ne!(
        rust.code,
        Some(0),
        "Rust 侧工作区外的删除必须失败：{}",
        describe(&rust)
    );
    assert!(target.exists(), "Rust 侧工作区外的文件不能被删掉");
    assert_same("工作区外删除被拒", &node, &rust);
    fixture.cleanup();
}

/// 即使目录额外给了 Everyone Modify，Low 完整性标签仍然必须拦住写入。
#[test]
fn everyone_modify_directory_is_still_blocked_by_the_low_label() {
    let _guard = serial();
    let fixture = Fixture::new("everyone");
    let shared = fixture.outside.join("everyone");
    std::fs::create_dir_all(&shared).expect("create shared dir");
    let icacls = Command::new("icacls")
        .arg(&shared)
        .arg("/grant")
        .arg("*S-1-1-0:(OI)(CI)M")
        .output()
        .expect("run icacls");
    assert!(icacls.status.success(), "icacls 授权失败");

    let target = shared.join("escape.txt");
    let command = format!("echo x > \"{}\"", target.to_string_lossy());
    let request = request_for(&fixture, &["/d", "/s", "/c", &command], 30_000, 65_536);

    let node = node_run(&fixture, &request);
    assert_ne!(
        node.code,
        Some(0),
        "Everyone Modify 不能穿透 Low 标签：{}",
        describe(&node)
    );
    assert!(!target.exists());

    let rust = rust_run(&fixture, &request);
    assert_ne!(
        rust.code,
        Some(0),
        "Rust 侧 Everyone Modify 不能穿透 Low 标签：{}",
        describe(&rust)
    );
    assert!(!target.exists());
    assert_same("Everyone Modify 仍被拦", &node, &rust);

    let _ = Command::new("icacls")
        .arg(&shared)
        .arg("/remove:g")
        .arg("*S-1-1-0")
        .output();
    fixture.cleanup();
}

/// 超时 + 进程树清理：父进程 spawn 子进程，子进程再 spawn 孙进程；
/// 超时后三者必须全部消失。
#[test]
fn timeout_kills_the_whole_process_tree_on_both_sides() {
    let _guard = serial();
    let fixture = Fixture::new("tree");
    std::fs::write(
        fixture.workspace.join("grandchild.ps1"),
        "Start-Sleep -Seconds 180\n",
    )
    .expect("write grandchild.ps1");
    std::fs::write(
        fixture.workspace.join("child.ps1"),
        concat!(
            "$grand = Start-Process -FilePath 'powershell.exe' -ArgumentList ",
            "'-NoProfile','-ExecutionPolicy','Bypass','-File','grandchild.ps1' ",
            "-WorkingDirectory $PSScriptRoot -WindowStyle Hidden -PassThru\n",
            "Add-Content -Path (Join-Path $PSScriptRoot 'pids.txt') -Value $grand.Id\n",
            "Start-Sleep -Seconds 180\n",
        ),
    )
    .expect("write child.ps1");
    std::fs::write(
        fixture.workspace.join("parent.ps1"),
        concat!(
            "$child = Start-Process -FilePath 'powershell.exe' -ArgumentList ",
            "'-NoProfile','-ExecutionPolicy','Bypass','-File','child.ps1' ",
            "-WorkingDirectory $PSScriptRoot -WindowStyle Hidden -PassThru\n",
            "Set-Content -Path (Join-Path $PSScriptRoot 'pids.txt') -Value \"$PID`n$($child.Id)\"\n",
            "Write-Output 'spawned'\n",
            "Start-Sleep -Seconds 180\n",
        ),
    )
    .expect("write parent.ps1");

    let mut request = request_for(
        &fixture,
        &[
            "/d",
            "/s",
            "/c",
            "powershell.exe -NoProfile -ExecutionPolicy Bypass -File parent.ps1",
        ],
        8_000,
        65_536,
    );
    request["executable"] = Value::from("powershell.exe");
    request["args"] = json!([
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        "parent.ps1"
    ]);
    request["pidFiles"] = json!(["pids.txt"]);

    let node = node_run(&fixture, &request);
    assert!(node.timed_out, "Node 侧必须超：{}", describe(&node));
    assert_eq!(node.code, None, "超时不能回退出码");
    assert!(
        node.checked_pids.len() >= 3,
        "应该记到父/子/孙三个 pid：{}",
        describe(&node)
    );
    assert!(
        node.leftover_pids.is_empty(),
        "Node 侧超时后进程树必须被杀干净：{}",
        describe(&node)
    );

    // 重新落脚本：Node 那次跑完后 pids.txt 还在，但内容会被下一次覆盖。
    let rust = rust_run(&fixture, &request);
    assert!(rust.timed_out, "Rust 侧必须超时：{}", describe(&rust));
    assert_eq!(rust.code, None, "超时不能回退出码");
    assert!(
        rust.checked_pids.len() >= 3,
        "Rust 侧应该记到父/子/孙三个 pid：{}",
        describe(&rust)
    );
    assert!(
        rust.leftover_pids.is_empty(),
        "Rust 侧超时后进程树必须被杀干净：{}",
        describe(&rust)
    );

    fixture.cleanup();
}

/// 私有 temp：子进程拿到的 TMP/TEMP 必须落在 `sandbox-temp/mb-*` 里，
/// 执行结束后目录不能留下 `mb-*` 残留。
#[test]
fn private_temp_directory_is_granted_and_removed() {
    let _guard = serial();
    let fixture = Fixture::new("temp");
    let request = request_for(
        &fixture,
        &["/d", "/s", "/c", "echo %TEMP% > temp-path.txt"],
        30_000,
        65_536,
    );
    let node = node_run(&fixture, &request);
    assert_eq!(node.code, Some(0), "{}", describe(&node));
    let node_temp = std::fs::read_to_string(fixture.workspace.join("temp-path.txt"))
        .expect("read temp-path.txt");
    assert!(
        node_temp.contains("sandbox-temp") && node_temp.contains("mb-"),
        "TEMP 必须指向私有沙箱 temp：{node_temp:?}"
    );

    let rust = rust_run(&fixture, &request);
    assert_eq!(rust.code, Some(0), "{}", describe(&rust));
    let rust_temp = std::fs::read_to_string(fixture.workspace.join("temp-path.txt"))
        .expect("read temp-path.txt");
    assert!(
        rust_temp.contains("sandbox-temp") && rust_temp.contains("mb-"),
        "Rust 侧 TEMP 必须指向私有沙箱 temp：{rust_temp:?}"
    );

    let temp_root = fixture.local_app_data.join("MeowCode").join("sandbox-temp");
    let leftovers: Vec<String> = std::fs::read_dir(&temp_root)
        .map(|entries| {
            entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().to_string())
                .filter(|name| name.starts_with("mb-"))
                .collect()
        })
        .unwrap_or_default();
    assert!(
        leftovers.is_empty(),
        "私有 temp 执行完必须删干净，残留：{leftovers:?}"
    );
    fixture.cleanup();
}

/// 撤销授权：Node 侧 `revokeSandboxGrantsRemote` 与 Rust 侧 `revoke_sandbox_grants`
/// 都必须把能力 ACE 与 Low 标签撤干净，且二次撤销是幂等的。
#[test]
fn revoke_removes_the_capability_aces_and_is_idempotent() {
    let _guard = serial();
    use meow_sandbox::win::revoke_sandbox_grants;

    let fixture = Fixture::new("revoke");
    // 先跑一次把授权建起来。
    let request = request_for(&fixture, &["/d", "/s", "/c", "exit 0"], 30_000, 65_536);
    let _ = node_run(&fixture, &request);
    let _ = rust_run(&fixture, &request);

    let capability_count = |dir: &Path| -> usize {
        let output = Command::new("icacls")
            .arg(dir)
            .output()
            .expect("run icacls");
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| line.contains("S-1-4-"))
            .count()
    };
    let has_low_label = |dir: &Path| -> bool {
        let output = Command::new("icacls")
            .arg(dir)
            .output()
            .expect("run icacls");
        String::from_utf8_lossy(&output.stdout).contains("(NW)")
    };

    assert_eq!(
        capability_count(&fixture.workspace),
        1,
        "工作区上应该只有一条能力 ACE"
    );
    assert!(has_low_label(&fixture.workspace), "工作区必须带 Low 标签");

    let first =
        revoke_sandbox_grants(&fixture.workspace.to_string_lossy(), &[]).expect("revoke grants");
    assert!(first, "第一次撤销应该真的撤掉了东西");
    assert_eq!(
        capability_count(&fixture.workspace),
        0,
        "能力 ACE 必须撤干净"
    );
    assert!(!has_low_label(&fixture.workspace), "Low 标签必须撤干净");

    let second = revoke_sandbox_grants(&fixture.workspace.to_string_lossy(), &[])
        .expect("revoke grants again");
    assert!(!second, "第二次撤销必须幂等（无事可做）");

    fixture.cleanup();
}

// ---------------------------------------------------------------------------
// runner 档：`windows/runner.ts` ↔ `meow-sandbox-runner`
//
// 上面 12 条比的是「wrapExecSpec + runCapture」对「run_sandboxed」，也就是**生产里
// server 真正走的那条路**。这一档再往下一层，直接比 runner 进程本身的可观测行为：
// argv 契约、失败契约（stderr `meowcode-sandbox-run: <detail>` + 127）、revoke 输出、
// 以及「runner 被外层硬杀时整棵进程树不留残留」。
//
// 关键差别：runner 档比的是**原始字节**——runner 不做 ANSI 清理、不做截断，
// 那是外层采集的职责。库内采集再回放的实现会在这一档露馅。
// ---------------------------------------------------------------------------

/// runner 档的可观测结果：退出码 + 原始字节（成功时 runner 自己一个字节都不写）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct RunnerOutput {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Side {
    Node,
    Rust,
}

impl Side {
    fn label(self) -> &'static str {
        match self {
            Side::Node => "node",
            Side::Rust => "rust",
        }
    }
}

fn runner_command(side: Side) -> Command {
    let mut command = match side {
        // Node 侧等价入口：编译产物 `dist/agent/sandbox/windows/runner.js`。
        Side::Node => {
            let mut command = Command::new(node_exe());
            command.arg(dist_runner());
            command
        }
        // Rust 侧：本次构建出来的 `meow-sandbox-runner`。
        Side::Rust => Command::new(env!("CARGO_BIN_EXE_meow-sandbox-runner")),
    };
    // 两侧必须拿到同一份环境：runner 的调试输出与 koffi 覆盖都要摘掉，
    // 否则 stderr 会多出 `meowcode-sandbox-run: ...` 的 debug 行。
    command
        .env_remove("MEOWCODE_SANDBOX_DEBUG")
        .env_remove("MEOWCODE_SANDBOX_KOFFI")
        .env("ELECTRON_RUN_AS_NODE", "1")
        .env("NODE_NO_WARNINGS", "1");
    command
}

fn run_runner(side: Side, argv: &[String], cwd: &Path) -> RunnerOutput {
    let output = runner_command(side)
        .args(argv)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|error| panic!("[{}] spawn runner: {error}", side.label()));
    RunnerOutput {
        code: output.status.code(),
        stdout: output.stdout,
        stderr: output.stderr,
    }
}

fn process_env_map() -> Map<String, Value> {
    std::env::vars()
        .map(|(key, value)| (key, Value::from(value)))
        .collect()
}

fn resolve_tool(name: &str) -> String {
    meow_sandbox::resolve_executable_on_path(name, &process_env_map(), "win32")
        .unwrap_or_else(|| panic!("{name} resolves on PATH"))
}

fn temp_root_of(fixture: &Fixture) -> PathBuf {
    fixture.local_app_data.join("MeowCode").join("sandbox-temp")
}

fn run_argv(fixture: &Fixture, executable: &str, args: &[&str]) -> Vec<String> {
    use meow_sandbox::runner_args::{RunnerInvocation, build_runner_argv};
    use meow_sandbox::types::SandboxMode;
    build_runner_argv(&RunnerInvocation::Run {
        workspace: fixture.workspace.to_string_lossy().to_string(),
        writable_roots: Vec::new(),
        temp_root: Some(temp_root_of(fixture).to_string_lossy().to_string()),
        mode: SandboxMode::WorkspaceWrite,
        executable: resolve_tool(executable),
        args: args.iter().map(|item| item.to_string()).collect(),
    })
}

fn revoke_argv(fixture: &Fixture) -> Vec<String> {
    use meow_sandbox::runner_args::{RunnerInvocation, build_runner_argv};
    build_runner_argv(&RunnerInvocation::Revoke {
        workspace: fixture.workspace.to_string_lossy().to_string(),
        writable_roots: Vec::new(),
    })
}

fn describe_runner(output: &RunnerOutput) -> String {
    format!(
        "code={:?} stdout={:?} stderr={:?}",
        output.code,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    )
}

fn assert_runner_same(case: &str, node: &RunnerOutput, rust: &RunnerOutput) {
    assert_eq!(
        node,
        rust,
        "runner 双跑不一致 [{case}]\n  node: {}\n  rust: {}",
        describe_runner(node),
        describe_runner(rust)
    );
}

/// 退出码 + 原始字节：runner 档的核心用例。
#[test]
fn runner_bin_matches_node_runner_bytes_and_exit_code() {
    let _guard = serial();
    let fixture = Fixture::new("runner-bytes");

    // 刻意混入 ANSI 控制序列与非法 UTF-8：runner **不能**清理、**不能**截断，
    // 字节必须原样流到调用方的管道（库内采集再回放的实现会在这里露馅）。
    let mut data = Vec::new();
    data.extend_from_slice(b"\x1b[31mred\x1b[0m \x1b]0;title\x07 ");
    data.extend_from_slice("中文\r\n".as_bytes());
    data.extend_from_slice(&[0x00, 0xff, 0xfe, 0x41, b'\n']);
    std::fs::write(fixture.workspace.join("data.bin"), &data).expect("write data.bin");

    let argv = run_argv(
        &fixture,
        "cmd.exe",
        &[
            "/d",
            "/s",
            "/c",
            "type data.bin & echo to-stderr 1>&2 & echo to-stdout & exit 7",
        ],
    );

    let node = run_runner(Side::Node, &argv, &fixture.workspace);
    assert_eq!(node.code, Some(7), "[node] {}", describe_runner(&node));
    assert!(
        node.stdout.starts_with(&data),
        "[node] runner 必须原样带出字节（含 ANSI）：{}",
        describe_runner(&node)
    );
    assert!(
        String::from_utf8_lossy(&node.stderr).contains("to-stderr"),
        "[node] stderr 必须带出重定向内容：{}",
        describe_runner(&node)
    );
    assert!(
        node.stdout.contains(&0x1b),
        "[node] runner 不做 ANSI 清理（那是外层采集的职责）：{}",
        describe_runner(&node)
    );

    let rust = run_runner(Side::Rust, &argv, &fixture.workspace);
    assert_runner_same("runner 退出码/字节", &node, &rust);

    fixture.cleanup();
}

/// 失败契约：stderr `meowcode-sandbox-run: <detail>` + 退出码 127，且**子进程绝不启动**。
#[test]
fn runner_failure_contract_matches() {
    let _guard = serial();
    let fixture = Fixture::new("runner-fail");

    // 1) --workspace 指向一个文件而不是目录。
    let not_a_dir = fixture.workspace.join("not-a-dir.txt");
    std::fs::write(&not_a_dir, b"x").expect("write not-a-dir.txt");
    let mut argv = run_argv(
        &fixture,
        "cmd.exe",
        &["/d", "/s", "/c", "echo should-not-run"],
    );
    argv[1] = not_a_dir.to_string_lossy().to_string();

    let node = run_runner(Side::Node, &argv, &fixture.workspace);
    let rust = run_runner(Side::Rust, &argv, &fixture.workspace);
    assert_eq!(node.code, Some(127), "[node] {}", describe_runner(&node));
    assert_eq!(
        String::from_utf8_lossy(&node.stderr),
        format!(
            "meowcode-sandbox-run: --workspace is not an existing directory: {}\n",
            not_a_dir.to_string_lossy()
        ),
        "[node] 失败契约文案必须逐字节一致：{}",
        describe_runner(&node)
    );
    assert!(node.stdout.is_empty(), "[node] 失败时不能有 stdout");
    assert_runner_same("--workspace 非目录", &node, &rust);

    // 2) read-only 模式：Node 与 Rust 都必须拒绝执行，而不是降级成更弱的实现。
    let mut argv = run_argv(
        &fixture,
        "cmd.exe",
        &["/d", "/s", "/c", "echo should-not-run"],
    );
    let mode_index = argv
        .iter()
        .position(|token| token == "--mode")
        .expect("--mode in argv");
    argv[mode_index + 1] = "read-only".to_string();

    let node = run_runner(Side::Node, &argv, &fixture.workspace);
    let rust = run_runner(Side::Rust, &argv, &fixture.workspace);
    assert_eq!(node.code, Some(127), "[node] {}", describe_runner(&node));
    assert_eq!(
        String::from_utf8_lossy(&node.stderr),
        "meowcode-sandbox-run: read-only sandbox mode is not implemented yet\n",
        "[node] read-only 必须明确报未实现：{}",
        describe_runner(&node)
    );
    assert_runner_same("read-only 拒绝", &node, &rust);

    // 3) argv 解析错误：两侧都是 `meowcode-sandbox-run: <message>` + 127。
    let argv = vec![
        "--workspace".to_string(),
        fixture.workspace.to_string_lossy().to_string(),
        "--bogus".to_string(),
        "x".to_string(),
    ];
    let node = run_runner(Side::Node, &argv, &fixture.workspace);
    let rust = run_runner(Side::Rust, &argv, &fixture.workspace);
    assert_eq!(node.code, Some(127), "[node] {}", describe_runner(&node));
    assert_eq!(
        String::from_utf8_lossy(&node.stderr),
        "meowcode-sandbox-run: unknown argument: --bogus\n",
        "[node] argv 错误文案必须逐字节一致：{}",
        describe_runner(&node)
    );
    assert_runner_same("argv 解析错误", &node, &rust);

    fixture.cleanup();
}

/// revoke：stdout `revoked` / `no-grant` + 退出码 0，且两个实现互相认对方的撤销结果。
#[test]
fn runner_revoke_output_matches() {
    let _guard = serial();
    let fixture = Fixture::new("runner-revoke");
    let run = run_argv(&fixture, "cmd.exe", &["/d", "/s", "/c", "exit 0"]);
    let revoke = revoke_argv(&fixture);

    // 先让 Node 侧把授权建起来。
    let _ = run_runner(Side::Node, &run, &fixture.workspace);

    let node = run_runner(Side::Node, &revoke, &fixture.workspace);
    assert_eq!(node.code, Some(0), "[node] {}", describe_runner(&node));
    assert_eq!(
        node.stdout,
        b"revoked\n",
        "[node] {}",
        describe_runner(&node)
    );
    assert!(node.stderr.is_empty(), "[node] revoke 不写 stderr");

    // Node 已经撤干净了：Rust 侧必须如实回 no-grant，而不是假装撤掉了。
    let rust = run_runner(Side::Rust, &revoke, &fixture.workspace);
    assert_eq!(rust.code, Some(0), "[rust] {}", describe_runner(&rust));
    assert_eq!(
        rust.stdout,
        b"no-grant\n",
        "[rust] {}",
        describe_runner(&rust)
    );

    // 反过来：Rust 侧建授权，Rust 撤，Node 再撤必须也是 no-grant。
    let _ = run_runner(Side::Rust, &run, &fixture.workspace);
    let rust = run_runner(Side::Rust, &revoke, &fixture.workspace);
    assert_eq!(
        rust.stdout,
        b"revoked\n",
        "[rust] {}",
        describe_runner(&rust)
    );
    let node = run_runner(Side::Node, &revoke, &fixture.workspace);
    assert_eq!(
        node.stdout,
        b"no-grant\n",
        "[node] {}",
        describe_runner(&node)
    );

    fixture.cleanup();
}

/// runner 被外层**硬杀**（`taskkill /F /PID`，不带 `/T`）时，整棵进程树必须由
/// Job 的 kill-on-close 兜底杀干净——这是「进程树不留残留」的最后一道防线。
#[test]
fn runner_bin_kills_the_process_tree_when_the_runner_is_hard_killed() {
    let _guard = serial();
    let fixture = Fixture::new("runner-tree");
    std::fs::write(
        fixture.workspace.join("grandchild.ps1"),
        "Start-Sleep -Seconds 180\n",
    )
    .expect("write grandchild.ps1");
    std::fs::write(
        fixture.workspace.join("child.ps1"),
        concat!(
            "$grand = Start-Process -FilePath 'powershell.exe' -ArgumentList ",
            "'-NoProfile','-ExecutionPolicy','Bypass','-File','grandchild.ps1' ",
            "-WorkingDirectory $PSScriptRoot -WindowStyle Hidden -PassThru\n",
            "Add-Content -Path (Join-Path $PSScriptRoot 'pids.txt') -Value $grand.Id\n",
            "Start-Sleep -Seconds 180\n",
        ),
    )
    .expect("write child.ps1");
    std::fs::write(
        fixture.workspace.join("parent.ps1"),
        concat!(
            "$child = Start-Process -FilePath 'powershell.exe' -ArgumentList ",
            "'-NoProfile','-ExecutionPolicy','Bypass','-File','child.ps1' ",
            "-WorkingDirectory $PSScriptRoot -WindowStyle Hidden -PassThru\n",
            "Set-Content -Path (Join-Path $PSScriptRoot 'pids.txt') -Value \"$PID`n$($child.Id)\"\n",
            "Write-Output 'spawned'\n",
            "Start-Sleep -Seconds 180\n",
        ),
    )
    .expect("write parent.ps1");

    let argv = run_argv(
        &fixture,
        "powershell.exe",
        &[
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
            "parent.ps1",
        ],
    );

    for side in [Side::Node, Side::Rust] {
        // 每轮都要重新落 pids.txt：上一轮的脚本已经跑过。
        let _ = std::fs::remove_file(fixture.workspace.join("pids.txt"));
        let mut child = runner_command(side)
            .args(&argv)
            .current_dir(&fixture.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|error| panic!("[{}] spawn runner: {error}", side.label()));

        // 等三层的 pid 都落盘，再硬杀 runner 本身（**不带 /T**）。
        let pid_file = fixture.workspace.join("pids.txt");
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let ready = std::fs::read_to_string(&pid_file)
                .map(|text| text.lines().filter(|line| !line.trim().is_empty()).count() >= 3)
                .unwrap_or(false);
            if ready || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }

        let runner_pid = child.id();
        let killed = Command::new("taskkill")
            .args(["/F", "/PID", &runner_pid.to_string()])
            .output()
            .expect("run taskkill");
        assert!(
            killed.status.success(),
            "[{}] taskkill /F /PID {runner_pid} 失败：{}",
            side.label(),
            String::from_utf8_lossy(&killed.stderr)
        );
        let _ = child.wait();

        // 残留探测：Job 的 kill-on-close 是异步投递终止，固定 sleep 会偶发误报。
        // 这里轮询到整棵树消失为止（10s 上限），断言的是「最终不留残留」而不是
        // 「500ms 内一定消失」——后者不是契约，Node 侧同样不保证。
        let pids: Vec<u32> = std::fs::read_to_string(&pid_file)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .filter(|pid| *pid > 0)
            .collect();
        assert!(
            pids.len() >= 3,
            "[{}] 应该记到父/子/孙三个 pid：{pids:?}",
            side.label()
        );
        let settle_deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut leftover: Vec<u32> = pids
            .iter()
            .copied()
            .filter(|pid| process_running(*pid))
            .collect();
        while !leftover.is_empty() && std::time::Instant::now() < settle_deadline {
            std::thread::sleep(Duration::from_millis(100));
            leftover = pids
                .iter()
                .copied()
                .filter(|pid| process_running(*pid))
                .collect();
        }
        assert!(
            leftover.is_empty(),
            "[{}] runner 被硬杀后进程树必须被 kill-on-close 清干净，残留：{leftover:?}\n{}",
            side.label(),
            leftover
                .iter()
                .map(|pid| {
                    let listing = Command::new("tasklist")
                        .args(["/FI", &format!("PID eq {pid}"), "/NH"])
                        .output()
                        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
                        .unwrap_or_default();
                    format!("  pid {pid}: {listing}")
                })
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    fixture.cleanup();
}

/// `wrapExecSpec` 拿不到 runner / 解析不到可执行文件时必须回 unavailable，
/// **绝不回退成无沙箱执行**。两侧的错误码与文案逐字节一致。
#[test]
fn wrap_exec_spec_unavailable_never_falls_back() {
    let _guard = serial();
    let fixture = Fixture::new("unavailable");
    let bogus = "meow-sandbox-no-such-binary-xyz";

    // Node 侧：走契约脚本的 `exec`（wrapExecSpec + runCapture）。
    let mut request = request_for(
        &fixture,
        &["/d", "/s", "/c", "echo should-not-run"],
        30_000,
        65_536,
    );
    request["executable"] = Value::from(bogus);
    let node = node_run(&fixture, &request);
    let node_unavailable = node
        .unavailable
        .clone()
        .expect("Node 侧必须报 sandboxUnavailable，不能执行");
    assert_eq!(node.code, None, "unavailable 时不能有退出码");
    assert!(node.stdout.is_empty() && node.stderr.is_empty());
    assert!(node.checked_pids.is_empty());

    // Rust 侧：同一个 wrapExecSpec 纯函数。
    use meow_sandbox::exec::{ExecSpec, wrap_exec_spec};
    use meow_sandbox::types::default_sandbox_settings;
    let mut env = process_env_map();
    env.insert(
        "MEOWCODE_SANDBOX_RUNNER".to_string(),
        Value::from(dist_runner().to_string_lossy().to_string()),
    );
    env.insert("MEOWCODE_SANDBOX_NODE".to_string(), Value::from(node_exe()));
    let spec = ExecSpec {
        file: bogus.to_string(),
        args: vec!["/d".to_string(), "/s".to_string(), "/c".to_string()],
        cwd: fixture.workspace.to_string_lossy().to_string(),
        env: base_env(),
        timeout_ms: 30_000,
        max_capture_bytes: 65_536,
        close_stdin: true,
        windows_hide: Some(true),
    };
    let error = wrap_exec_spec(
        &spec,
        &default_sandbox_settings(),
        &env,
        &repo_root().to_string_lossy(),
        &node_exe(),
        "win32",
    )
    .expect_err("解析不到可执行文件时必须 unavailable");

    let rust_unavailable = serde_json::to_string(&serde_json::json!({
        "code": error.code,
        "detail": error.detail,
    }))
    .expect("serialize unavailable");
    assert_eq!(
        node_unavailable, rust_unavailable,
        "unavailable 的 code/detail 必须与 Node 逐字节一致"
    );

    fixture.cleanup();
}
