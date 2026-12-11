//! `src/agent/sandbox/windows/path-boundary.ts`：temp 根与可写根的边界检查。
//!
//! 私有 temp 根不能落在工作区里，否则临时目录反过来扩大了可写面——
//! 这是隔离面的几何约束，`relative` 的每一条返回都要与 Node 一致。

use crate::winpath;

fn normalize_for_compare(
    value: &str,
    cwd: &str,
    drive_cwd: &dyn Fn(&str) -> Option<String>,
) -> String {
    // `process.platform === "win32"`：沙箱只在 Windows 上跑，恒走小写。
    winpath::resolve(value, cwd, drive_cwd).to_lowercase()
}

fn is_inside_or_equal(
    child: &str,
    parent: &str,
    cwd: &str,
    drive_cwd: &dyn Fn(&str) -> Option<String>,
) -> bool {
    let parent_normalized = normalize_for_compare(parent, cwd, drive_cwd);
    let child_normalized = normalize_for_compare(child, cwd, drive_cwd);
    let relative = winpath::relative(&parent_normalized, &child_normalized, cwd, drive_cwd);
    relative.is_empty() || (!relative.starts_with("..") && !winpath::is_absolute(&relative))
}

/// `assertTempRootOutsideWorkspace(workspace, tempRoot)`
pub fn temp_root_is_inside_workspace(
    workspace: &str,
    temp_root: &str,
    cwd: &str,
    drive_cwd: &dyn Fn(&str) -> Option<String>,
) -> bool {
    is_inside_or_equal(temp_root, workspace, cwd, drive_cwd)
}

/// `assertPrivateTempDisjoint(writableDirs, tempDir)`：返回第一处重叠的目录。
pub fn private_temp_overlap(
    writable_dirs: &[String],
    temp_dir: &str,
    cwd: &str,
    drive_cwd: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    for dir in writable_dirs {
        if is_inside_or_equal(temp_dir, dir, cwd, drive_cwd)
            || is_inside_or_equal(dir, temp_dir, cwd, drive_cwd)
        {
            return Some(dir.clone());
        }
    }
    None
}

pub fn temp_root_error_message(temp_root: &str) -> String {
    format!("sandbox temp root is inside the workspace: {temp_root}")
}

pub fn private_temp_error_message(temp_dir: &str, dir: &str) -> String {
    format!("sandbox temp dir and writable root overlap: {temp_dir} vs {dir}")
}
