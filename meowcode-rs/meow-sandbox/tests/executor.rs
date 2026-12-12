//! 执行器档契约：真实命令跑 Rust 执行器。
//!
//! Node 参考实现已随服务端 Rust 化删除，测试不再现场双跑 `dist/`；退出码、
//! stdout / stderr 原始字节、截断边界、超时行为、进程树清理与授权撤销都在
//! [`meow_sandbox::win::run_sandboxed`] / `meow-sandbox-runner` 上直接断言。
//!
//! **契约里没有任何放宽隔离的开关**：沙箱不可用时如实报 `sandboxUnavailable`，
//! 绝不回退无沙箱执行。

#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Map, Value, json};

/// 执行器用例必须串行：各自起 cmd + powershell，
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

// ---------------------------------------------------------------------------
// 用例
// ---------------------------------------------------------------------------

#[test]
fn exit_code_and_empty_output_match() {
    let _guard = serial();
    let fixture = Fixture::new("exit");
    let request = request_for(&fixture, &["/d", "/s", "/c", "exit 3"], 30_000, 65_536);
    let rust = rust_run(&fixture, &request);
    assert!(
        rust.unavailable.is_none(),
        "沙箱不可用：{:?}",
        rust.unavailable
    );
    assert_eq!(
        rust.code,
        Some(3),
        "cmd /c exit 3 应该回 3：{}",
        describe(&rust)
    );
    assert!(rust.stdout.is_empty() && rust.stderr.is_empty());
    fixture.cleanup();
}

#[test]
fn stdout_and_stderr_bytes_match() {
    let _guard = serial();
    let fixture = Fixture::new("bytes");
    // 混合 ASCII / UTF-8 / CRLF 的原始字节；`type` 原样吐出来。
    let mut data = Vec::new();
    data.extend_from_slice(
        "行 1
"
        .as_bytes(),
    );
    data.extend_from_slice(
        b"line 2
",
    );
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
    let rust = rust_run(&fixture, &request);
    assert_eq!(rust.code, Some(0), "{}", describe(&rust));
    assert!(
        rust.stdout.starts_with(&data),
        "stdout 必须原样带出文件字节：{}",
        describe(&rust)
    );
    assert!(
        String::from_utf8_lossy(&rust.stderr).contains("to-stderr"),
        "stderr 必须带出重定向内容：{}",
        describe(&rust)
    );
    fixture.cleanup();
}

#[test]
fn ansi_sequences_are_stripped_identically() {
    let _guard = serial();
    let fixture = Fixture::new("ansi");
    let data = b"[31mred[0m plain ]0;title tail [1;32mgreen[0m";
    std::fs::write(fixture.workspace.join("ansi.bin"), data).expect("write ansi.bin");

    let request = request_for(
        &fixture,
        &["/d", "/s", "/c", "type ansi.bin"],
        30_000,
        65_536,
    );
    let rust = rust_run(&fixture, &request);
    assert!(
        !rust.stdout.contains(&0x1b),
        "ANSI 控制字节必须被清掉：{}",
        describe(&rust)
    );
    assert!(
        rust.stdout.starts_with(b"red plain  tail "),
        "{}",
        describe(&rust)
    );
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
    let rust = rust_run(&fixture, &request);

    let head_limit = ((limit as f64) * 0.75).floor() as usize;
    assert_eq!(rust.stdout.len(), head_limit, "head 必须是上限的 3/4");
    assert!(rust.capped, "超上限必须标记 capped：{}", describe(&rust));
    assert_eq!(
        rust.stdout_omitted,
        total - rust.stdout.len() - rust.stdout_tail.len(),
        "omitted 必须等于中间丢掉的字节数"
    );
    assert!(
        rust.stdout_tail.len() <= limit - head_limit,
        "tail 不得超过剩余份额"
    );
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
        data.extend_from_slice(
            format!(
                "line {index:05} 中文内容
"
            )
            .as_bytes(),
        );
    }
    std::fs::write(fixture.workspace.join("mixed.bin"), &data).expect("write mixed.bin");

    let limit = 4_096usize;
    let request = request_for(
        &fixture,
        &["/d", "/s", "/c", "type mixed.bin"],
        30_000,
        limit,
    );
    let rust = rust_run(&fixture, &request);

    assert!(rust.capped, "超上限必须 capped：{}", describe(&rust));
    assert_eq!(
        rust.stdout,
        data[..rust.stdout.len()].to_vec(),
        "head 必须逐字节等于输出的开头"
    );
    assert!(
        rust.stdout_tail.len() <= limit - rust.stdout.len(),
        "tail 不得超过剩余份额"
    );
    assert!(data.ends_with(&rust.stdout_tail), "tail 必须是输出的后缀");
    assert_eq!(
        rust.stdout_omitted,
        data.len() - rust.stdout.len() - rust.stdout_tail.len(),
        "omitted 必须等于中间丢掉的字节数"
    );
    fixture.cleanup();
}

#[test]
fn writes_inside_the_workspace_succeed() {
    let _guard = serial();
    let fixture = Fixture::new("write-in");
    let request = request_for(
        &fixture,
        &["/d", "/s", "/c", "echo hello > inside.txt"],
        30_000,
        65_536,
    );
    let rust = rust_run(&fixture, &request);
    assert_eq!(rust.code, Some(0), "{}", describe(&rust));
    assert!(
        fixture.workspace.join("inside.txt").is_file(),
        "工作区内的写入必须成功"
    );
    fixture.cleanup();
}

#[test]
fn writes_outside_the_workspace_are_denied() {
    let _guard = serial();
    let fixture = Fixture::new("write-out");
    let target = fixture.outside.join("escape.txt");
    let command = format!("echo x > \"{}\"", target.to_string_lossy());
    let request = request_for(&fixture, &["/d", "/s", "/c", &command], 30_000, 65_536);

    let rust = rust_run(&fixture, &request);
    assert_ne!(
        rust.code,
        Some(0),
        "工作区外的写入必须失败：{}",
        describe(&rust)
    );
    assert!(!target.exists(), "工作区外的文件不能被创建");
    fixture.cleanup();
}

#[test]
fn deletes_outside_the_workspace_are_denied() {
    let _guard = serial();
    let fixture = Fixture::new("delete-out");
    let target = fixture.outside.join("keep.txt");
    std::fs::write(&target, b"keep").expect("write keep.txt");
    let command = format!("del /f /q \"{}\"", target.to_string_lossy());
    let request = request_for(&fixture, &["/d", "/s", "/c", &command], 30_000, 65_536);

    let rust = rust_run(&fixture, &request);
    assert_ne!(
        rust.code,
        Some(0),
        "工作区外的删除必须失败：{}",
        describe(&rust)
    );
    assert!(target.exists(), "工作区外的文件不能被删掉");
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

    let rust = rust_run(&fixture, &request);
    assert_ne!(
        rust.code,
        Some(0),
        "Everyone Modify 不能穿透 Low 标签：{}",
        describe(&rust)
    );
    assert!(!target.exists());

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
fn timeout_kills_the_whole_process_tree() {
    let _guard = serial();
    let fixture = Fixture::new("tree");
    // 每层各自写自己的 pid 文件：没有跨进程写同一个文件，顺序与先后都不影响结果。
    // 起子进程用 .NET ProcessStartInfo（UseShellExecute=false）而不是 Start-Process：
    // 后者带 -WindowStyle 时走 ShellExecute，在 CI 的服务会话里起不来；
    // 可执行文件直接取父进程自己的路径，不依赖子进程拿到的 PATH。
    // 不能设 CreateNoWindow：沙箱的受限令牌下 CREATE_NO_WINDOW 会破坏 DLL 初始化，
    // 进程创建成功但启动即挂（既没有 pid 文件也没有异常）。隐藏窗口用 WindowStyle。
    let spawn = |script: &str| {
        format!(
            concat!(
                "try {{\n",
                "  $root = $PSScriptRoot\n",
                "  $target = Join-Path $root '{script}'\n",
                "  $psi = New-Object System.Diagnostics.ProcessStartInfo\n",
                "  $psi.FileName = (Get-Process -Id $PID).Path\n",
                "  $psi.Arguments = '-NoProfile -ExecutionPolicy Bypass -File \"' + $target + '\"'\n",
                "  $psi.WorkingDirectory = $root\n",
                "  $psi.UseShellExecute = $false\n",
                "  $psi.WindowStyle = 'Hidden'\n",
                "  $proc = [System.Diagnostics.Process]::Start($psi)\n",
                "  Start-Sleep -Seconds 3\n",
                "  $state = if ($proc.HasExited) {{ \"exited=$($proc.ExitCode)\" }} ",
                "else {{ 'running' }}\n",
                "  Set-Content -Path (Join-Path $root '{script}.spawned') ",
                "-Value \"$($proc.Id) $state root=$root\"\n",
                "}} catch {{\n",
                "  Set-Content -Path (Join-Path $PSScriptRoot 'spawn-error.txt') ",
                "-Value $_.Exception.Message\n",
                "}}\n",
            ),
            script = script
        )
    };
    std::fs::write(
        fixture.workspace.join("grandchild.ps1"),
        concat!(
            "Set-Content -Path (Join-Path $PSScriptRoot 'grandchild.pid') -Value $PID\n",
            "Start-Sleep -Seconds 180\n",
        ),
    )
    .expect("write grandchild.ps1");
    std::fs::write(
        fixture.workspace.join("child.ps1"),
        format!(
            concat!(
                "Set-Content -Path (Join-Path $PSScriptRoot 'child.pid') -Value $PID\n",
                "{spawn}",
                "Start-Sleep -Seconds 180\n",
            ),
            spawn = spawn("grandchild.ps1")
        ),
    )
    .expect("write child.ps1");
    std::fs::write(
        fixture.workspace.join("parent.ps1"),
        format!(
            concat!(
                "Set-Content -Path (Join-Path $PSScriptRoot 'parent.pid') -Value $PID\n",
                "{spawn}",
                "Write-Output 'spawned'\n",
                "Start-Sleep -Seconds 180\n",
            ),
            spawn = spawn("child.ps1")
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
        // 三层 PowerShell 冷启动在慢机器上要好几秒（CI 2 核），8s 会在树长全之前就超时，
        // pids 一个都记不到。超时只是为了让树被杀，预算给足。
        30_000,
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
    request["pidFiles"] = json!(["parent.pid", "child.pid", "grandchild.pid"]);

    let rust = rust_run(&fixture, &request);
    let read = |name: &str| {
        std::fs::read_to_string(fixture.workspace.join(name))
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    let spawn_error = read("spawn-error.txt");
    let child_spawned = read("child.ps1.spawned");
    let grandchild_spawned = read("grandchild.ps1.spawned");
    assert!(rust.timed_out, "必须超时：{}", describe(&rust));
    assert_eq!(rust.code, None, "超时不能回退出码");
    // 父/子自己报 pid；孙进程用 spawn 方记下的 pid —— 它在受限令牌下未必写得动文件，
    // 而这条契约要验的是「三层进程树存在且超时后全死」，不是孙进程能不能落盘。
    assert!(
        rust.checked_pids.len() >= 2,
        "至少记到父/子两个 pid（spawn 报错：{spawn_error}；spawner 记到：child={child_spawned} \
         grandchild={grandchild_spawned}）：{}",
        describe(&rust)
    );
    let grandchild_pid: u32 = grandchild_spawned
        .split_whitespace()
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| {
            panic!(
                "孙进程必须被拉起（spawn 报错：{spawn_error}；child={child_spawned} \
                 grandchild={grandchild_spawned}）"
            )
        });
    assert!(
        grandchild_spawned.contains("running"),
        "孙进程必须真的在跑：{grandchild_spawned}（spawn 报错：{spawn_error}）"
    );
    let mut leftover = rust.leftover_pids.clone();
    if process_running(grandchild_pid) {
        leftover.push(grandchild_pid);
    }
    assert!(
        leftover.is_empty(),
        "超时后进程树必须被杀干净（残留 {leftover:?}）：{}",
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
    let rust = rust_run(&fixture, &request);
    assert_eq!(rust.code, Some(0), "{}", describe(&rust));
    let rust_temp = std::fs::read_to_string(fixture.workspace.join("temp-path.txt"))
        .expect("read temp-path.txt");
    assert!(
        rust_temp.contains("sandbox-temp") && rust_temp.contains("mb-"),
        "TEMP 必须指向私有沙箱 temp：{rust_temp:?}"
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

fn runner_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_meow-sandbox-runner"));
    // 调试输出与 koffi 覆盖都要摘掉，否则 stderr 会多出 `meowcode-sandbox-run: ...`。
    command
        .env_remove("MEOWCODE_SANDBOX_DEBUG")
        .env_remove("MEOWCODE_SANDBOX_KOFFI")
        .env("ELECTRON_RUN_AS_NODE", "1")
        .env("NODE_NO_WARNINGS", "1");
    command
}

fn run_runner(argv: &[String], cwd: &Path) -> RunnerOutput {
    let output = runner_command()
        .args(argv)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|error| panic!("spawn runner: {error}"));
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

/// 退出码 + 原始字节：runner 档的核心用例。
#[test]
fn runner_bin_preserves_raw_bytes_and_exit_code() {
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

    let rust = run_runner(&argv, &fixture.workspace);
    assert_eq!(rust.code, Some(7), "{}", describe_runner(&rust));
    assert!(
        rust.stdout.starts_with(&data),
        "runner 必须原样带出字节（含 ANSI）：{}",
        describe_runner(&rust)
    );
    assert!(
        String::from_utf8_lossy(&rust.stderr).contains("to-stderr"),
        "stderr 必须带出重定向内容：{}",
        describe_runner(&rust)
    );
    assert!(
        rust.stdout.contains(&0x1b),
        "runner 不做 ANSI 清理（那是外层采集的职责）：{}",
        describe_runner(&rust)
    );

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

    let rust = run_runner(&argv, &fixture.workspace);
    assert_eq!(rust.code, Some(127), "{}", describe_runner(&rust));
    assert_eq!(
        String::from_utf8_lossy(&rust.stderr),
        format!(
            "meowcode-sandbox-run: --workspace is not an existing directory: {}\n",
            not_a_dir.to_string_lossy()
        ),
        "失败契约文案必须逐字节一致：{}",
        describe_runner(&rust)
    );
    assert!(rust.stdout.is_empty(), "失败时不能有 stdout");

    // 2) read-only 模式：必须拒绝执行，而不是降级成更弱的实现。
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

    let rust = run_runner(&argv, &fixture.workspace);
    assert_eq!(rust.code, Some(127), "{}", describe_runner(&rust));
    assert_eq!(
        String::from_utf8_lossy(&rust.stderr),
        "meowcode-sandbox-run: read-only sandbox mode is not implemented yet\n",
        "read-only 必须明确报未实现：{}",
        describe_runner(&rust)
    );

    // 3) argv 解析错误：`meowcode-sandbox-run: <message>` + 127。
    let argv = vec![
        "--workspace".to_string(),
        fixture.workspace.to_string_lossy().to_string(),
        "--bogus".to_string(),
        "x".to_string(),
    ];
    let rust = run_runner(&argv, &fixture.workspace);
    assert_eq!(rust.code, Some(127), "{}", describe_runner(&rust));
    assert_eq!(
        String::from_utf8_lossy(&rust.stderr),
        "meowcode-sandbox-run: unknown argument: --bogus\n",
        "argv 错误文案必须逐字节一致：{}",
        describe_runner(&rust)
    );

    fixture.cleanup();
}

/// revoke：stdout `revoked` / `no-grant` + 退出码 0，且两个实现互相认对方的撤销结果。
#[test]
fn runner_revoke_output_is_idempotent() {
    let _guard = serial();
    let fixture = Fixture::new("runner-revoke");
    let run = run_argv(&fixture, "cmd.exe", &["/d", "/s", "/c", "exit 0"]);
    let revoke = revoke_argv(&fixture);

    // 先跑一次把授权建起来，再撤销。
    let _ = run_runner(&run, &fixture.workspace);
    let first = run_runner(&revoke, &fixture.workspace);
    assert_eq!(first.code, Some(0), "{}", describe_runner(&first));
    assert_eq!(first.stdout, b"revoked\n", "{}", describe_runner(&first));
    assert!(first.stderr.is_empty(), "revoke 不写 stderr");

    // 撤干净后再撤必须如实回 no-grant，而不是假装撤掉了。
    let second = run_runner(&revoke, &fixture.workspace);
    assert_eq!(second.code, Some(0), "{}", describe_runner(&second));
    assert_eq!(second.stdout, b"no-grant\n", "{}", describe_runner(&second));

    // 再跑一次可以重新建授权并再次撤销。
    let _ = run_runner(&run, &fixture.workspace);
    let third = run_runner(&revoke, &fixture.workspace);
    assert_eq!(third.stdout, b"revoked\n", "{}", describe_runner(&third));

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

    let mut child = runner_command()
        .args(&argv)
        .current_dir(&fixture.workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap_or_else(|error| panic!("spawn runner: {error}"));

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
        "taskkill /F /PID {runner_pid} 失败：{}",
        String::from_utf8_lossy(&killed.stderr)
    );
    let _ = child.wait();

    // 残留探测：Job 的 kill-on-close 是异步投递终止，固定 sleep 会偶发误报。
    // 轮询到整棵树消失为止（10s 上限）；断言的是「最终不留残留」。
    let pids: Vec<u32> = std::fs::read_to_string(&pid_file)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .filter(|pid| *pid > 0)
        .collect();
    assert!(pids.len() >= 3, "应该记到父/子/孙三个 pid：{pids:?}");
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
        "runner 被硬杀后进程树必须被 kill-on-close 清干净，残留：{leftover:?}\n{}",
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

    fixture.cleanup();
}

/// `wrapExecSpec` 拿不到 runner / 解析不到可执行文件时必须回 unavailable，
/// **绝不回退成无沙箱执行**。两侧的错误码与文案逐字节一致。
#[test]
fn wrap_exec_spec_unavailable_never_falls_back() {
    let _guard = serial();
    let fixture = Fixture::new("unavailable");
    let bogus = "meow-sandbox-no-such-binary-xyz";
    use meow_sandbox::exec::{ExecSpec, wrap_exec_spec};
    use meow_sandbox::types::default_sandbox_settings;

    let mut env = process_env_map();
    env.insert(
        "MEOWCODE_SANDBOX_RUNNER".to_string(),
        Value::from(env!("CARGO_BIN_EXE_meow-sandbox-runner")),
    );
    env.insert(
        "MEOWCODE_SANDBOX_NODE".to_string(),
        Value::from(
            std::env::current_exe()
                .expect("current exe")
                .to_string_lossy()
                .to_string(),
        ),
    );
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
        &std::env::current_exe()
            .expect("current exe")
            .to_string_lossy(),
        "win32",
    )
    .expect_err("解析不到可执行文件时必须 unavailable");

    assert_eq!(error.code, "runner_missing");
    assert!(
        error.detail.contains(bogus),
        "detail 必须指出解析不到的可执行文件：{}",
        error.detail
    );

    fixture.cleanup();
}
