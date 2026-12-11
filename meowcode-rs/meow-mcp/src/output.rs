//! 工具输出的落盘（`src/agent/tool-output.ts` 的 `persistToolOutput` / `persistToolOutputBytes`）。
//!
//! MCP 的 `read_resource` 用它把超大文本与二进制 blob 落到 `.meowcode/tool-output/`，
//! 返回路径 + mime + 大小（模型读不了二进制，路径给用户与工具链用）。
//!
//! 与 Node 的差异（见 crate 文档「已知偏差」）：
//! - 没有走 `paths.ts` 的 `resolveToolPath` / `canonicalPathSync` 边界校验（junction / 软链接
//!   逃逸），只按 `canonicalize(workspace)` 拼目录；
//! - 清理过期文件按 mtime 判定，语义一致但不保证并发下的行为逐字节相同。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// `.meowcode/tool-output`
pub const TOOL_OUTPUT_DIR: [&str; 2] = [".meowcode", "tool-output"];
/// 保留期 7 天。
pub const TOOL_OUTPUT_RETENTION: Duration = Duration::from_millis(7 * 24 * 60 * 60 * 1000);

/// `new Date().toISOString().replace(/[:.]/g, "-")`
fn timestamp() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_millis = now.as_millis() as i64;
    let (days, millis_of_day) = {
        let day = total_millis.div_euclid(86_400_000);
        let rest = total_millis.rem_euclid(86_400_000);
        (day, rest)
    };
    let (year, month, day) = civil_from_days(days);
    let millis = millis_of_day % 1000;
    let seconds = (millis_of_day / 1000) % 60;
    let minutes = (millis_of_day / 60_000) % 60;
    let hours = millis_of_day / 3_600_000;
    format!("{year:04}-{month:02}-{day:02}T{hours:02}-{minutes:02}-{seconds:02}-{millis:03}Z")
}

/// Howard Hinnant 的 `civil_from_days`（1970-01-01 → 0）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn output_dir(workspace: &str) -> PathBuf {
    // Node 用 `canonicalPathSync(workspace)`；这里 canonicalize 失败（目录不存在）时退回原路径
    let root = std::fs::canonicalize(workspace).unwrap_or_else(|_| PathBuf::from(workspace));
    root.join(TOOL_OUTPUT_DIR[0]).join(TOOL_OUTPUT_DIR[1])
}

/// 删除超过保留期的落盘文件；失败一律吞掉（并发清理 / 文件已消失不影响本次调用）。
fn cleanup(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let cutoff = SystemTime::now()
        .checked_sub(TOOL_OUTPUT_RETENTION)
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

/// 相对工作区的 posix 路径（`path.relative(...).split(path.sep).join("/")`）。
fn relative_posix(root: &Path, file: &Path) -> String {
    let relative = file.strip_prefix(root).unwrap_or(file);
    relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// 文本版本：UTF-8 落盘。
pub fn persist_tool_output(workspace: &str, tool: &str, text: &str) -> std::io::Result<String> {
    persist_tool_output_bytes(workspace, tool, text.as_bytes())
}

/// 二进制版本：MCP blob 等非文本内容按原始字节落盘。
pub fn persist_tool_output_bytes(
    workspace: &str,
    tool: &str,
    data: &[u8],
) -> std::io::Result<String> {
    let dir = output_dir(workspace);
    std::fs::create_dir_all(&dir)?;
    let root = std::fs::canonicalize(workspace).unwrap_or_else(|_| PathBuf::from(workspace));
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let file = dir.join(format!("{tool}-{}-{}.log", timestamp(), &suffix[..8]));
    let mut handle = std::fs::File::create(&file)?;
    handle.write_all(data)?;
    handle.flush()?;
    drop(handle);
    cleanup(&dir);
    Ok(relative_posix(&root, &file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_from_days_matches_known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
        assert_eq!(civil_from_days(20_454), (2026, 1, 1));
    }

    #[test]
    fn output_is_written_under_the_workspace_and_returned_relative() {
        let workspace = std::env::temp_dir().join(format!("meow-mcp-out-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&workspace).expect("建临时工作区");
        let saved = persist_tool_output(
            workspace.to_str().expect("路径可转字符串"),
            "mcp-demo",
            "hello",
        )
        .expect("落盘成功");
        assert!(saved.starts_with(".meowcode/tool-output/mcp-demo-"));
        assert!(saved.ends_with(".log"));
        let bytes = std::fs::read(workspace.join(&saved)).expect("文件存在");
        assert_eq!(bytes, b"hello");
        let _ = std::fs::remove_dir_all(&workspace);
    }
}
