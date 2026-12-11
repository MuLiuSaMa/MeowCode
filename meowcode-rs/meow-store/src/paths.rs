//! 工作区边界：与 `src/agent/paths.ts` 的 `resolveWithinWorkspace` 对齐。
//!
//! 规则与技能都落在 `<workspace>/.meowcode/` 下，而 `.meowcode` 本身可能是指向工作区外的
//! junction / 符号链接。名字校验挡得住 `..`，挡不住这个——所以必须 realpath 之后再判包含关系。
//!
//! 对齐 Node 的三件事：
//! - `canonicalWorkspace`：工作区本身 realpath，失败回退词法路径（工作区可能还不存在）；
//! - `realpathWithMissingSegments`：尾部尚不存在的路径向上找到最近存在的祖先再拼回去，
//!   这样「新建文件」也能查出父目录是不是已经被链接出去了；
//! - 包含判断先词法、后规范，Windows 上不区分大小写（`path.relative` 的行为）。

use std::path::{Component, Path, PathBuf};

/// `fs.realpath`：展开符号链接，Windows 上同时展开 junction 与 8.3 短名。
fn realpath(path: &Path) -> std::io::Result<PathBuf> {
    std::fs::canonicalize(path)
}

/// 尾部尚不存在的路径：向上找到最近存在的祖先做 realpath，再把缺失段拼回去。
/// 非 ENOENT 的错误照旧抛出——读不了就不该当作「在边界内」。
fn realpath_with_missing_segments(target: &Path) -> std::io::Result<PathBuf> {
    let resolved = resolve_absolute(target);
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut current = resolved.clone();
    loop {
        match realpath(&current) {
            Ok(real) => {
                let mut out = real;
                for segment in missing.iter().rev() {
                    out.push(segment);
                }
                return Ok(out);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let Some(parent) = current.parent().map(Path::to_path_buf) else {
                    return Ok(resolved);
                };
                if parent == current {
                    return Ok(resolved);
                }
                let Some(name) = current.file_name() else {
                    return Ok(resolved);
                };
                missing.push(name.to_os_string());
                current = parent;
            }
            Err(error) => return Err(error),
        }
    }
}

/// `path.resolve(value)` 的子集：相对路径接当前目录，消解 `.` 与 `..`。
fn resolve_absolute(path: &Path) -> PathBuf {
    let base = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for component in base.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Windows 上路径比较不区分大小写（Node 的 `path.relative` 也是）。
fn component_eq(left: Component, right: Component) -> bool {
    if cfg!(windows) {
        left.as_os_str().to_string_lossy().to_lowercase()
            == right.as_os_str().to_string_lossy().to_lowercase()
    } else {
        left == right
    }
}

/// `target` 落在 `base` 之内（含相等）时返回 `target` 去掉前缀后的部分。
fn strip_prefix_ci<'a>(base: &Path, target: &'a Path) -> Option<&'a Path> {
    let mut base_components = base.components();
    let mut target_components = target.components();
    loop {
        match (base_components.next(), target_components.next()) {
            (None, _) => return Some(target_components.as_path()),
            (Some(left), Some(right)) => {
                if !component_eq(left, right) {
                    return None;
                }
            }
            (Some(_), None) => return None,
        }
    }
}

/// `containsLexically`：两侧都是绝对路径时，`target` 是否在 `base` 之内（含相等）。
fn contains_lexically(base: &Path, target: &Path) -> bool {
    strip_prefix_ci(base, target).is_some()
}

/// `isWithinWorkspace`：先按词法判一次，再按真实路径判一次——
/// 工作区可能来自 8.3 短路径 / junction，而目标已被 realpath 展开。
///
/// 第二步两侧都用 [`realpath_with_missing_segments`]（Node 的 `canonicalPathSync`），
/// 不能用裸 `realpath`：工作区本身不存在、且它的祖先是 junction 时，裸 realpath 会回退到
/// 词法路径，而目标侧已经展开过，两边前缀对不上就误判成「在工作区外」。
pub fn is_within_workspace(workspace: &Path, target: &Path) -> bool {
    let resolved_workspace = resolve_absolute(workspace);
    let resolved_target = resolve_absolute(target);
    if contains_lexically(&resolved_workspace, &resolved_target) {
        return true;
    }
    // 非 ENOENT 的错误（读不了）Node 也是回退词法路径
    let canonical = |path: &Path| {
        realpath_with_missing_segments(path).unwrap_or_else(|_| resolve_absolute(path))
    };
    contains_lexically(
        &canonical(&resolved_workspace),
        &canonical(&resolved_target),
    )
}

/// 工作区本身可能是 junction / 8.3 短路径；不存在时回退词法路径。
fn canonical_workspace(workspace: &Path) -> PathBuf {
    let resolved = resolve_absolute(workspace);
    realpath(&resolved).unwrap_or(resolved)
}

/// `resolveWithinWorkspace`：`target` 是相对工作区的路径（调用方自己拼好）。
/// 解析出的真实路径不在工作区内时返回错误——`.meowcode` 被链接到外面就靠这个挡住。
pub fn resolve_within_workspace(workspace: &Path, target: &Path) -> Result<PathBuf, String> {
    let real_workspace = canonical_workspace(workspace);
    let joined = resolve_absolute(&workspace.join(target));
    let real_target = realpath_with_missing_segments(&joined)
        .map_err(|error| format!("cannot resolve {target:?}: {error}"))?;
    if !is_within_workspace(&real_workspace, &real_target) {
        return Err(format!(
            "Path is outside the workspace: {}",
            target.display()
        ));
    }
    Ok(real_target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meow-paths-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // 临时目录本身可能经过 junction（Windows 的 Temp 常是软链），基准取真实路径
        fs::canonicalize(&dir).unwrap()
    }

    #[test]
    fn a_plain_path_inside_the_workspace_resolves() {
        let workspace = temp_dir("inside");
        fs::create_dir_all(workspace.join(".meowcode").join("rules")).unwrap();
        let resolved =
            resolve_within_workspace(&workspace, Path::new(".meowcode/rules/a.md")).unwrap();
        assert!(resolved.ends_with("a.md"));
        assert!(is_within_workspace(&workspace, &resolved));
    }

    #[test]
    fn a_missing_tail_still_resolves_against_the_nearest_existing_ancestor() {
        let workspace = temp_dir("missing");
        fs::create_dir_all(workspace.join(".meowcode")).unwrap();
        // rules/ 与 a.md 都还不存在
        let resolved =
            resolve_within_workspace(&workspace, Path::new(".meowcode/rules/a.md")).unwrap();
        assert!(resolved.ends_with("a.md"));
    }

    #[test]
    fn a_missing_workspace_falls_back_to_the_lexical_path() {
        let workspace = temp_dir("nowhere");
        fs::remove_dir_all(&workspace).unwrap();
        // 工作区不存在时 Node 回退词法路径，不该直接报错
        let resolved = resolve_within_workspace(&workspace, Path::new(".meowcode/rules/a.md"));
        assert!(resolved.is_ok());
    }

    #[test]
    fn a_missing_workspace_behind_a_junction_still_counts_as_inside() {
        // 工作区不存在，且它的祖先是 junction：裸 realpath 会让两边前缀对不上而误拒。
        // Node 的 `canonicalPathSync` 两侧都回溯到最近存在的祖先，所以放行。
        let real = temp_dir("junction-real");
        let holder = temp_dir("junction-holder");
        let link = holder.join("link");
        if !make_directory_link(&real, &link) {
            eprintln!("本机建不了目录链接，跳过这条断言");
            return;
        }
        let workspace = link.join("missing-ws");
        let resolved = resolve_within_workspace(&workspace, Path::new(".meowcode/rules/a.md"));
        assert!(resolved.is_ok(), "不该被误判成在工作区外：{resolved:?}");
    }

    #[test]
    fn a_symlinked_directory_pointing_outside_the_workspace_is_rejected() {
        let workspace = temp_dir("escape-ws");
        let outside = temp_dir("escape-outside");
        fs::create_dir_all(outside.join("rules")).unwrap();
        fs::create_dir_all(workspace.join(".meowcode")).unwrap();

        // .meowcode/rules → 工作区外。用 junction 而不是符号链接：junction 不需要
        // 开发者模式或管理员权限，测试因此总能真的跑到拒绝分支。
        let link = workspace.join(".meowcode").join("rules");
        let linked = make_directory_link(&outside.join("rules"), &link);
        assert!(linked, "本机应当能创建目录链接，否则这条断言形同虚设");

        let result = resolve_within_workspace(&workspace, Path::new(".meowcode/rules/a.md"));
        assert!(
            result.is_err(),
            "junction 指向工作区外必须被拒绝：{result:?}"
        );
    }

    /// Windows 上建 junction（`mklink /J`），其它平台建符号链接。
    fn make_directory_link(target: &Path, link: &Path) -> bool {
        #[cfg(windows)]
        {
            std::process::Command::new("cmd.exe")
                .args(["/d", "/s", "/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .map(|output| output.status.success())
                .unwrap_or(false)
        }
        #[cfg(not(windows))]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    #[test]
    fn containment_is_case_insensitive_on_windows() {
        let workspace = temp_dir("case");
        let child = workspace.join("Child");
        fs::create_dir_all(&child).unwrap();
        if cfg!(windows) {
            assert!(is_within_workspace(&workspace, &workspace.join("child")));
        } else {
            assert!(!is_within_workspace(&workspace, &workspace.join("child")));
        }
    }

    #[test]
    fn a_sibling_directory_is_not_inside_the_workspace() {
        let workspace = temp_dir("sibling");
        let sibling = temp_dir("sibling-other");
        assert!(!is_within_workspace(&workspace, &sibling));
        assert!(!is_within_workspace(&workspace, &sibling.join("x.md")));
    }

    #[test]
    fn equal_paths_count_as_inside() {
        let workspace = temp_dir("equal");
        assert!(is_within_workspace(&workspace, &workspace));
    }
}
