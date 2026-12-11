//! 杀整棵子进程树（对齐 `src/agent/exec/process-tree.ts`）。
//!
//! Windows 走 `taskkill /T /F`；POSIX 走进程组 `kill(-pid, SIGKILL)`。
//! 调用方**要等它真的收工**：spawn 完就返回的话，taskkill 还在跑、孙进程可能已经
//! 脱离成孤儿并继续持有管道句柄。

use std::process::{Command, Stdio};

/// 杀掉以 `pid` 为根的整棵进程树；失败时尽力而为（进程可能已经退出）。
pub fn kill_process_tree(pid: u32) {
    if pid == 0 {
        return;
    }
    if cfg!(windows) {
        let mut command = Command::new("taskkill");
        command
            .args(["/pid", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .env_clear()
            .envs(
                crate::env::command_env(&crate::env::process_env())
                    .iter()
                    .map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())),
            );
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        let _ = command.status();
        return;
    }
    #[cfg(unix)]
    {
        // 负 pid = 整个进程组：spawn 时用 `process_group(0)` 建了组，所以这里能带走孙进程。
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn killing_pid_zero_is_a_no_op() {
        // pid 0 在 POSIX 上是「当前进程组」，误杀会带走调用方自己
        kill_process_tree(0);
    }
}
