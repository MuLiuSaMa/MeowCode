//! loop-guard 依赖的两个外部动作：工具路径解析与文件版本捕获。
//!
//! Node 侧它们分散在 `src/agent/paths.ts`（`resolveToolPath`）与 `src/agent/read-state.ts`
//! （`captureVersion`）；这里按同样语义收敛成同步函数，因为 loop 的调用点本来就等在
//! 同一个回合里，没有并发收益，同步版本反而让状态机可以整体单测。
//!
//! 版本键的**格式**允许和 Node 不同：它只在进程内回答「这个文件还是不是我看到的那一版」，
//! 从不进入任何给模型看的文本。Node 用 `inode:size:mtimeNs` 是为了识别「原子替换成同大小、
//! 同秒级时间的文件」；`std` 在 Windows 上没有稳定的 inode 接口（`file_index` 高版本才有），
//! 这里退到 `size:mtimeNs`——纳秒级 mtime 已经能分辨任何真实写入，代价只是「同大小且
//! mtime 完全不变的异 inode 替换」识别不出来，而那种情况在本地单写者场景里不存在。

use std::ffi::OsString;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// 文件当前版本的稳定标识；不存在（或读不了）时返回 `"absent"`。
pub fn capture_version(file: &Path) -> String {
    match std::fs::metadata(file) {
        Ok(metadata) => {
            let nanos = metadata
                .modified()
                .ok()
                .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or(0);
            format!("{}:{nanos}", metadata.len())
        }
        Err(_) => "absent".to_owned(),
    }
}

/// `path.resolve(cwd, target)`：相对路径接工作区，绝对路径原样归一。
///
/// 复用 `meow_store::js::resolve_path`（它就是 `path.resolve` 的子集实现：消解 `.` / `..`、
/// Windows 上把 `/` 归一成 `\`），避免在三个 crate 里各写一份路径消解。
fn resolve_join(cwd: &str, target: &str) -> Option<PathBuf> {
    let joined = if Path::new(target).is_absolute() {
        target.to_owned()
    } else {
        format!("{}{}{}", cwd, std::path::MAIN_SEPARATOR, target)
    };
    meow_store::js::resolve_path(&joined).map(PathBuf::from)
}

/// `resolveToolPath(workspace, target, allowOutsideWorkspace)`。
///
/// 完全访问模式直接用 `path.resolve`；否则先过工作区边界（realpath 之后判包含，挡住
/// junction 逃逸），失败再看是不是落在应用数据目录（`~/.meowcode`）这个可信根里。
/// `extraRoots` 没有对应物：loop 的调用点从不传它。
pub fn resolve_tool_path(
    workspace: &str,
    target: &str,
    allow_outside_workspace: bool,
) -> Result<PathBuf, String> {
    if allow_outside_workspace {
        return resolve_join(workspace, target).ok_or_else(|| format!("cannot resolve {target}"));
    }
    match meow_store::paths::resolve_within_workspace(Path::new(workspace), Path::new(target)) {
        Ok(path) => Ok(path),
        Err(error) => {
            // 应用数据目录是可信根：读写记忆/技能/插件配置不该要求切到完全访问模式。
            // 仍然 realpath 后再判一次，目录内指向外部的软链接照旧被拒。
            let Some(absolute) = resolve_join(workspace, target) else {
                return Err(error);
            };
            if is_within_app_data_root(&absolute) {
                let real = realpath_with_missing_segments(&absolute);
                if is_within_app_data_root(&real) {
                    return Ok(real);
                }
            }
            Err(error)
        }
    }
}

/// 应用自己的用户数据根（`~/.meowcode`）。
///
/// Node 在模块加载时算一次、测试里可以用 `setAppDataRoot` 注入；Rust 这边按环境变量现算，
/// 不提供注入口（loop 的契约用例全在临时工作区里，碰不到这条分支）。
fn app_data_root() -> Option<PathBuf> {
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"))?;
    Some(PathBuf::from(home).join(".meowcode"))
}

fn is_within_app_data_root(target: &Path) -> bool {
    app_data_root().is_some_and(|root| meow_store::paths::is_within_workspace(&root, target))
}

/// 尾部尚不存在的路径向上找到最近存在的祖先做 realpath，再把缺失段拼回去。
///
/// `meow_store::paths` 里有同一份逻辑但没公开：这里为了「读不了就退回词法路径」的
/// 兜底语义重写一份，非 ENOENT 的错误也退回词法路径（Node 会抛，但调用方紧接着
/// 用 `isWithinAppDataRoot` 再判一次，方向一致）。
fn realpath_with_missing_segments(target: &Path) -> PathBuf {
    let mut missing: Vec<OsString> = Vec::new();
    let mut current = target.to_path_buf();
    loop {
        match std::fs::canonicalize(&current) {
            Ok(real) => {
                let mut out = real;
                for segment in missing.iter().rev() {
                    out.push(segment);
                }
                return out;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                let parent = current.parent().map(Path::to_path_buf);
                let name = current.file_name().map(|name| name.to_os_string());
                match (parent, name) {
                    (Some(parent), Some(name)) if parent != current => {
                        missing.push(name);
                        current = parent;
                    }
                    _ => return target.to_path_buf(),
                }
            }
            Err(_) => return target.to_path_buf(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "meow-loop-probe-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn version_changes_with_content_and_is_absent_for_missing_files() {
        let dir = temp_dir("version");
        let file = dir.join("a.txt");
        assert_eq!(capture_version(&file), "absent");
        std::fs::write(&file, "one").unwrap();
        let first = capture_version(&file);
        assert_ne!(first, "absent");
        std::fs::write(&file, "a longer content").unwrap();
        assert_ne!(capture_version(&file), first);
    }

    #[test]
    fn a_relative_target_resolves_inside_the_workspace() {
        let dir = temp_dir("inside");
        std::fs::write(dir.join("a.ts"), "x").unwrap();
        let resolved = resolve_tool_path(&dir.to_string_lossy(), "a.ts", false).expect("在边界内");
        assert!(resolved.ends_with("a.ts"));
        let outside = resolve_tool_path(&dir.to_string_lossy(), "../escape.ts", false);
        assert!(outside.is_err(), "工作区外必须被拒");
        // 完全访问模式放行同一路径（文件不存在也给路径）。
        assert!(resolve_tool_path(&dir.to_string_lossy(), "../escape.ts", true).is_ok());
    }
}
