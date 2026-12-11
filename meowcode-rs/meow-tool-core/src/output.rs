//! 工具输出的落盘与清理（对齐 `src/agent/tool-output.ts`）。
//!
//! 单独成模块的原因：`run_code` 的沙箱日志也要落到同一个目录并参与 7 天清理。
//! 路径校验仍走 realpath 边界——输出目录同样可能被替换成指向外部的 junction。
//!
//! 落盘文件名带时间戳与随机后缀（Node 用 `randomUUID().slice(0, 8)`），所以契约只钉
//! 「返回的相对路径形状 + 文件内容 + 清理行为」，不钉具体文件名。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// `.meowcode/tool-output`（Node 的 `path.join(".meowcode", "tool-output")`）。
pub const TOOL_OUTPUT_DIR: &str = ".meowcode/tool-output";
/// 落盘文件保留 7 天。
pub const TOOL_OUTPUT_RETENTION_MS: u64 = 7 * 24 * 60 * 60 * 1000;

static UNIQUE: AtomicU64 = AtomicU64::new(0);

/// 文本版落盘；返回工作区相对路径（正斜杠），模型可用 `read_file` 续读。
pub fn persist_tool_output(workspace: &Path, tool: &str, text: &str) -> Result<String, String> {
    persist_tool_output_bytes(workspace, tool, text.as_bytes())
}

/// 二进制版：MCP blob 等非文本内容按原始字节落盘。
pub fn persist_tool_output_bytes(
    workspace: &Path,
    tool: &str,
    data: &[u8],
) -> Result<String, String> {
    let dir = meow_patch::paths::resolve_tool_path(workspace, TOOL_OUTPUT_DIR, false)?;
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let file = dir.join(format!("{tool}-{}-{}.log", iso_stamp(), random_suffix()));
    std::fs::write(&file, data).map_err(|error| error.to_string())?;
    cleanup_tool_output(&dir);
    // dir 来自 realpath；workspace 可能是短路径 / junction，直接 relative 会得到一串 ..
    Ok(relative_posix(&canonical(workspace), &file))
}

/// 只清理旧文件、不落新文件；失败一律吞掉。
pub fn sweep_tool_output(workspace: &Path) {
    if let Ok(dir) = meow_patch::paths::resolve_tool_path(workspace, TOOL_OUTPUT_DIR, false) {
        cleanup_tool_output(&dir);
    }
}

/// 删除超过保留期的落盘文件；并发删除或文件已消失都不影响本次调用。
fn cleanup_tool_output(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_millis(TOOL_OUTPUT_RETENTION_MS))
        .unwrap_or(UNIX_EPOCH);
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        if modified < cutoff {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `path.relative(base, target)`，分隔符统一成 `/`。
fn relative_posix(base: &Path, target: &Path) -> String {
    let base_parts: Vec<String> = base
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    let target_parts: Vec<String> = target
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect();
    let same = |left: &str, right: &str| {
        if cfg!(windows) {
            left.eq_ignore_ascii_case(right)
        } else {
            left == right
        }
    };
    let mut common = 0;
    while common < base_parts.len()
        && common < target_parts.len()
        && same(&base_parts[common], &target_parts[common])
    {
        common += 1;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..base_parts.len() {
        parts.push("..".to_owned());
    }
    parts.extend(target_parts[common..].iter().cloned());
    parts.join("/")
}

/// `new Date().toISOString().replace(/[:.]/g, "-")`（UTC）。
fn iso_stamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let millis = now.subsec_millis();
    let (year, month, day, hour, minute, second) = civil_from_secs(now.as_secs() as i64);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}-{minute:02}-{second:02}-{millis:03}Z")
}

fn random_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos
        ^ ((std::process::id() as u64) << 32)
        ^ UNIQUE
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    format!("{:08x}", (mixed >> 16) as u32)
}

/// UTC 秒 → 年月日时分秒（Howard Hinnant 的 civil_from_days）。
fn civil_from_secs(seconds: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = seconds.div_euclid(86_400);
    let rem = seconds.rem_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_year = z - era * 146_097;
    let year_of_era =
        (day_of_year - day_of_year / 1460 + day_of_year / 36_524 - day_of_year / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_year - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (
        year,
        month,
        day,
        (rem / 3_600) as u32,
        ((rem % 3_600) / 60) as u32,
        (rem % 60) as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_workspace(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("meow-tool-core-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn persists_text_and_returns_a_workspace_relative_path() {
        let workspace = temp_workspace("persist");
        let relative = persist_tool_output(&workspace, "grep", "hello\n").unwrap();
        assert!(relative.starts_with(".meowcode/tool-output/grep-"));
        assert!(relative.ends_with(".log"));
        let file = workspace.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "hello\n");
        std::fs::remove_dir_all(&workspace).unwrap();
    }

    #[test]
    fn persists_binary_verbatim() {
        let workspace = temp_workspace("binary");
        let relative = persist_tool_output_bytes(&workspace, "mcp", &[0, 159, 146, 150]).unwrap();
        let file = workspace.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
        assert_eq!(std::fs::read(&file).unwrap(), vec![0, 159, 146, 150]);
        std::fs::remove_dir_all(&workspace).unwrap();
    }

    #[test]
    fn cleanup_removes_files_older_than_the_retention_window() {
        let workspace = temp_workspace("cleanup");
        let dir = workspace.join(".meowcode").join("tool-output");
        std::fs::create_dir_all(&dir).unwrap();
        let old = dir.join("old.log");
        std::fs::write(&old, "x").unwrap();
        // mtime 拨到 8 天前
        let eight_days_ago = SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
        filetime_set(&old, eight_days_ago);
        let fresh = dir.join("fresh.log");
        std::fs::write(&fresh, "y").unwrap();

        sweep_tool_output(&workspace);

        assert!(!old.exists(), "超期文件应被清掉");
        assert!(fresh.exists(), "未超期文件应保留");
        std::fs::remove_dir_all(&workspace).unwrap();
    }

    #[test]
    fn sweep_is_a_no_op_when_the_directory_is_missing() {
        let workspace = temp_workspace("sweep-missing");
        sweep_tool_output(&workspace);
        std::fs::remove_dir_all(&workspace).unwrap();
    }

    #[test]
    fn iso_stamp_has_no_colons_or_dots() {
        let stamp = iso_stamp();
        assert!(!stamp.contains(':'));
        assert!(!stamp.contains('.'));
        assert!(stamp.ends_with('Z'));
        assert_eq!(stamp.len(), "2026-12-05T18-30-00-123Z".len());
    }

    fn filetime_set(path: &Path, time: SystemTime) {
        // std 没有 set_mtime；用「打开写入 + 依赖平台 API」不可移植，这里直接用临时改名法：
        // 通过 utime 语义缺失时退化为不设置——测试里改用 filetime 之外的办法不可行，
        // 所以用 std::fs::File 的 set_modified（1.75+ 稳定）。
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(time).unwrap();
    }
}
