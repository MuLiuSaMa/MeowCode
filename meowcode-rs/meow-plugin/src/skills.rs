//! 技能目录的优先级（↔ `src/plugins/skills.ts` 的 `loadSkillIndexDetail`）。
//!
//! 插件本身不声明技能；技能发现属于 `meow-store::skills`。这里只提供**根的排序**：
//! 项目手写 → 项目学习 → 用户手写 → 用户学习 → 内置。同名先到先得，所以学习产物
//! 永远顶不掉人写的技能，内置技能优先级最低。
//!
//! 只读：不写任何目录。

use std::path::Path;

use meow_store::skills::{DiscoverOptions, SkillEntry, SkillRoot, SkillSource, discover_skills};

/// `loadSkillIndexDetail` 的根列表；`home_dir` / `builtin_dir` 为 `None` 时不加对应层。
pub fn skill_roots(
    workspace: &Path,
    home_dir: Option<&Path>,
    builtin_dir: Option<&Path>,
) -> Vec<SkillRoot> {
    let mut roots = vec![
        SkillRoot::new(
            workspace.join(".meowcode").join("skills"),
            SkillSource::Project,
        ),
        SkillRoot::learned(
            workspace.join(".meowcode").join("learning").join("skills"),
            SkillSource::Project,
        ),
    ];
    if let Some(home_dir) = home_dir {
        roots.push(SkillRoot::new(
            home_dir.join(".meowcode").join("skills"),
            SkillSource::User,
        ));
        roots.push(SkillRoot::learned(
            home_dir.join(".meowcode").join("learning").join("skills"),
            SkillSource::User,
        ));
    }
    if let Some(builtin_dir) = builtin_dir {
        roots.push(SkillRoot::new(builtin_dir, SkillSource::Builtin));
    }
    roots
}

/// 按上面的根顺序做一次只读发现（`allow_missing_description: false`）。
pub fn discover_available_skills(
    workspace: &Path,
    home_dir: Option<&Path>,
    builtin_dir: Option<&Path>,
) -> Vec<SkillEntry> {
    let roots: Vec<SkillRoot> = skill_roots(workspace, home_dir, builtin_dir);
    discover_skills(&roots, &DiscoverOptions::default())
}

/// 与 Node 的 `SkillEntry` 对齐的 JSON：`{ name, description, always, source, origin?, path }`。
pub fn skill_to_json(skill: &SkillEntry) -> serde_json::Value {
    let mut object = serde_json::Map::new();
    object.insert("name".to_owned(), skill.name.clone().into());
    object.insert("description".to_owned(), skill.description.clone().into());
    object.insert("always".to_owned(), skill.always.into());
    object.insert("source".to_owned(), skill.source.as_str().into());
    if let Some(origin) = skill.origin {
        object.insert("origin".to_owned(), origin.into());
    }
    object.insert(
        "path".to_owned(),
        skill.path.to_string_lossy().into_owned().into(),
    );
    serde_json::Value::Object(object)
}
