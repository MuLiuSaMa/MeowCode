//! 工具路径解析（对齐 `src/agent/paths.ts`）。
//!
//! 只读工具的路径守卫有三层，缺一层就会出现「模型能读工作区外」或者「工作区里的 junction
//! 把读请求带到外面」：
//! 1. `resolveWithinWorkspace`：工作区与目标都 realpath 后再判包含，尾段还不存在的目标
//!    向上找最近存在的祖先（新建文件也要能判）；
//! 2. 应用数据根 `~/.meowcode` 是可信根：记忆 / 技能 / 插件配置不该要求切到完全访问模式；
//! 3. `extraRoots`：用户显式附加的根，realpath 后仍落在根内才放行。
//!
//! 这里没有复用 `meow-store::paths`：那边只导出 `is_within_workspace` /
//! `resolve_within_workspace`，缺 `resolveToolPath` 的三层回落与 `displayPath`。

use std::io;
use std::path::Path;
use std::sync::RwLock;

use crate::nodepath::{self, PathStyle};

/// `fs.realpath`：展开符号链接 / junction / 8.3 短名。
///
/// Rust 的 `canonicalize` 在 Windows 上返回 `\\?\C:\...` 设备命名空间形式，
/// Node 给的是普通形式，所以这里剥掉前缀（`\\?\UNC\` → `\\`）。
pub fn realpath(path: &str) -> io::Result<String> {
    let canonical = std::fs::canonicalize(Path::new(path))?;
    let text = canonical.to_string_lossy().into_owned();
    Ok(strip_verbatim_prefix(&text))
}

fn strip_verbatim_prefix(path: &str) -> String {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    if let Some(rest) = path.strip_prefix(r"\\?\") {
        return rest.to_owned();
    }
    path.to_owned()
}

/// 允许尾部尚不存在：向上找到最近存在的祖先做 realpath，再把缺失段拼回去。
fn realpath_with_missing_segments(style: PathStyle, target: &str) -> io::Result<String> {
    let mut missing: Vec<String> = Vec::new();
    let resolved = nodepath::resolve_one(style, target);
    let mut current = resolved.clone();
    loop {
        match realpath(&current) {
            Ok(real) => {
                if missing.is_empty() {
                    return Ok(real);
                }
                let mut parts: Vec<&str> = Vec::with_capacity(missing.len() + 1);
                parts.push(&real);
                for segment in missing.iter().rev() {
                    parts.push(segment);
                }
                return Ok(nodepath::join(style, &parts));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let parent = nodepath::dirname(style, &current);
                if parent == current {
                    return Ok(resolved);
                }
                missing.push(nodepath::basename(style, &current));
                current = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

/// `canonicalPathSync`：同步版，失败（非 ENOENT）回退词法路径。
pub fn canonical_path_sync(style: PathStyle, value: &str) -> String {
    let resolved = nodepath::resolve_one(style, value);
    let mut missing: Vec<String> = Vec::new();
    let mut current = resolved.clone();
    loop {
        match realpath(&current) {
            Ok(real) => {
                if missing.is_empty() {
                    return real;
                }
                let mut parts: Vec<&str> = Vec::with_capacity(missing.len() + 1);
                parts.push(&real);
                for segment in missing.iter().rev() {
                    parts.push(segment);
                }
                return nodepath::join(style, &parts);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let parent = nodepath::dirname(style, &current);
                if parent == current {
                    return resolved;
                }
                missing.push(nodepath::basename(style, &current));
                current = parent;
            }
            Err(_) => return resolved,
        }
    }
}

/// 词法包含判断（两侧都必须是绝对路径）。
fn contains_lexically(style: PathStyle, base: &str, target: &str) -> bool {
    let relative = nodepath::relative(style, base, target);
    relative.is_empty() || (!relative.starts_with("..") && !nodepath::is_absolute(style, &relative))
}

/// `isWithinWorkspace`：先词法判一次，再按真实路径判一次。
pub fn is_within_workspace(style: PathStyle, workspace: &str, target: &str) -> bool {
    let resolved_workspace = nodepath::resolve_one(style, workspace);
    let resolved_target = nodepath::resolve_one(style, target);
    if contains_lexically(style, &resolved_workspace, &resolved_target) {
        return true;
    }
    contains_lexically(
        style,
        &canonical_path_sync(style, &resolved_workspace),
        &canonical_path_sync(style, &resolved_target),
    )
}

/// 工作区本身可能是 junction / 8.3 短路径；不存在时回退词法路径。
fn canonical_workspace(style: PathStyle, workspace: &str) -> String {
    let resolved = nodepath::resolve_one(style, workspace);
    realpath(&resolved).unwrap_or(resolved)
}

/// `resolveWithinWorkspace`：`target` 是相对工作区的路径；越界时错误文案带的是**原始** target。
pub fn resolve_within_workspace(
    style: PathStyle,
    workspace: &str,
    target: &str,
) -> Result<String, String> {
    let real_workspace = canonical_workspace(style, workspace);
    let joined = nodepath::resolve(style, workspace, target);
    let real_target =
        realpath_with_missing_segments(style, &joined).map_err(|error| format!("{error}"))?;
    if !is_within_workspace(style, &real_workspace, &real_target) {
        return Err(format!("Path is outside the workspace: {target}"));
    }
    Ok(real_target)
}

/// 应用数据根（`~/.meowcode`）：与工作区一样属于可信根。
static APP_DATA_ROOT: RwLock<Option<String>> = RwLock::new(None);

fn home_dir() -> String {
    if cfg!(windows) {
        std::env::var("USERPROFILE").unwrap_or_default()
    } else {
        std::env::var("HOME").unwrap_or_default()
    }
}

/// `setAppDataRoot`：测试 / 嵌入用临时目录覆盖；传 `None` 复位成 `~/.meowcode`。
pub fn set_app_data_root(root: Option<&str>) {
    let value = root.map(|root| nodepath::resolve_one(PathStyle::native(), root));
    *APP_DATA_ROOT.write().expect("应用数据根锁不该中毒") = value;
}

fn app_data_root(style: PathStyle) -> String {
    if let Some(root) = APP_DATA_ROOT.read().expect("应用数据根锁不该中毒").clone() {
        return root;
    }
    nodepath::join(style, &[&home_dir(), ".meowcode"])
}

fn is_within_app_data_root(style: PathStyle, target: &str) -> bool {
    let root = app_data_root(style);
    !root.is_empty() && is_within_workspace(style, &root, target)
}

/// `resolveToolPath`：完全访问模式直接 `path.resolve`；否则三层回落。
pub fn resolve_tool_path(
    style: PathStyle,
    workspace: &str,
    target: &str,
    allow_outside_workspace: bool,
    extra_roots: &[String],
) -> Result<String, String> {
    if allow_outside_workspace {
        return Ok(nodepath::resolve(style, workspace, target));
    }
    let error = match resolve_within_workspace(style, workspace, target) {
        Ok(resolved) => return Ok(resolved),
        Err(error) => error,
    };

    let absolute = nodepath::resolve(style, workspace, target);
    if is_within_app_data_root(style, &absolute) {
        if let Ok(real) = realpath_with_missing_segments(style, &absolute) {
            if is_within_app_data_root(style, &real) {
                return Ok(real);
            }
        }
    }
    if !extra_roots.is_empty() {
        let Ok(real_target) = realpath_with_missing_segments(style, &absolute) else {
            return Err(error);
        };
        for root in extra_roots {
            let Ok(real_root) =
                realpath_with_missing_segments(style, &nodepath::resolve_one(style, root))
            else {
                continue;
            };
            if contains_lexically(style, &real_root, &real_target) {
                return Ok(absolute);
            }
        }
    }
    Err(error)
}

/// `displayPath`：工作区内给相对路径，工作区外给绝对路径（避免满屏 `..\..\`）。
pub fn display_path(style: PathStyle, workspace: &str, target: &str) -> String {
    let base = nodepath::resolve_one(style, workspace);
    let resolved = nodepath::resolve(style, &base, target);
    if contains_lexically(style, &base, &resolved) {
        let relative = nodepath::relative(style, &base, &resolved);
        return if relative.is_empty() {
            ".".to_owned()
        } else {
            relative
        };
    }
    let real_base = canonical_path_sync(style, &base);
    let real_resolved = canonical_path_sync(style, &resolved);
    if contains_lexically(style, &real_base, &real_resolved) {
        let relative = nodepath::relative(style, &real_base, &real_resolved);
        return if relative.is_empty() {
            ".".to_owned()
        } else {
            relative
        };
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> String {
        let dir =
            std::env::temp_dir().join(format!("meow-media-paths-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        realpath(&dir.to_string_lossy()).unwrap()
    }

    #[test]
    fn a_path_inside_the_workspace_resolves() {
        let style = PathStyle::native();
        let workspace = temp_dir("inside");
        fs::write(Path::new(&workspace).join("clip.mp4"), b"x").unwrap();
        let resolved = resolve_tool_path(style, &workspace, "clip.mp4", false, &[]).unwrap();
        assert!(resolved.ends_with("clip.mp4"), "{resolved}");
    }

    #[test]
    fn a_missing_tail_still_resolves() {
        let style = PathStyle::native();
        let workspace = temp_dir("missing");
        let resolved = resolve_tool_path(style, &workspace, "sub/nope.mp4", false, &[]).unwrap();
        assert!(resolved.ends_with("nope.mp4"), "{resolved}");
    }

    #[test]
    fn outside_the_workspace_is_rejected_with_the_raw_target() {
        let style = PathStyle::native();
        let workspace = temp_dir("escape-ws");
        let outside = temp_dir("escape-out");
        fs::write(Path::new(&outside).join("x.mp4"), b"x").unwrap();
        let error = resolve_tool_path(style, &workspace, &format!("{outside}/x.mp4"), false, &[])
            .unwrap_err();
        assert!(
            error.starts_with("Path is outside the workspace: "),
            "{error}"
        );
    }

    #[test]
    fn allow_outside_returns_the_lexical_path() {
        let style = PathStyle::native();
        let workspace = temp_dir("lexical");
        let resolved = resolve_tool_path(style, &workspace, "sub/../a.mp4", true, &[]).unwrap();
        assert!(resolved.ends_with("a.mp4"), "{resolved}");
    }

    #[test]
    fn display_path_is_relative_inside_and_absolute_outside() {
        let style = PathStyle::native();
        let workspace = temp_dir("display");
        fs::create_dir_all(Path::new(&workspace).join("sub")).unwrap();
        assert_eq!(
            display_path(style, &workspace, &format!("{workspace}/sub/x.mp4")),
            "sub\\x.mp4".replace('\\', &style.separator().to_string())
        );
        let outside = temp_dir("display-out");
        assert!(display_path(style, &workspace, &format!("{outside}/x.mp4")).contains("x.mp4"));
    }
}
