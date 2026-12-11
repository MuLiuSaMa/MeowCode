//! Markdown 斜杠命令与插件命令的归并（↔ `src/plugins/commands.ts`）。
//!
//! 发现：`<root>/.meowcode/commands/*.md`，文件名（去掉 `.md`）即命令名；
//! project 先于 user，同名先到先得；正文为空的行跳过；最后按 `localeCompare` 排序。
//! 归并：markdown 命令在前（排序后的顺序），插件命令按注册顺序追加。
//!
//! 只读：`resolve()` 里执行插件 `run(args)` 的那一步属于运行期，不在本层。

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{Map, Value};

use meow_store::js::trim_js;
use meow_store::skills::parse_markdown_frontmatter;

use crate::contrib::ContributionRegistry;
use crate::paths;
use crate::sort::compare_locale;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandSource {
    Project,
    User,
}

impl CommandSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
        }
    }
}

/// 一个 markdown 命令根。
#[derive(Debug, Clone)]
pub struct CommandRoot {
    pub dir: PathBuf,
    pub source: CommandSource,
}

impl CommandRoot {
    pub fn new(dir: impl Into<PathBuf>, source: CommandSource) -> Self {
        Self {
            dir: dir.into(),
            source,
        }
    }
}

/// 一条 markdown 命令（↔ `MarkdownCommand`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkdownCommand {
    pub name: String,
    /// 空字符串按「没有」处理（Node 的 `meta.description ? ... : {}`）。
    pub description: Option<String>,
    pub source: CommandSource,
    pub path: PathBuf,
    pub body: String,
}

impl MarkdownCommand {
    /// 键序 = `{ name, description?, source, path, body }`。
    pub fn to_json(&self) -> Value {
        let mut object = Map::new();
        object.insert("name".to_owned(), self.name.clone().into());
        if let Some(description) = &self.description {
            object.insert("description".to_owned(), description.clone().into());
        }
        object.insert("source".to_owned(), self.source.as_str().into());
        object.insert(
            "path".to_owned(),
            self.path.to_string_lossy().into_owned().into(),
        );
        object.insert("body".to_owned(), self.body.clone().into());
        Value::Object(object)
    }
}

/// `loadCommandIndex` 的两个根：project → user。
pub fn command_roots(workspace: &Path, home_dir: &Path) -> [CommandRoot; 2] {
    [
        CommandRoot::new(
            workspace.join(".meowcode").join("commands"),
            CommandSource::Project,
        ),
        CommandRoot::new(
            home_dir.join(".meowcode").join("commands"),
            CommandSource::User,
        ),
    ]
}

/// `discoverMarkdownCommands(roots)`。
pub fn discover_markdown_commands(roots: &[CommandRoot]) -> Vec<MarkdownCommand> {
    let mut commands: Vec<MarkdownCommand> = Vec::new();

    for root in roots {
        let Ok(read_dir) = std::fs::read_dir(&root.dir) else {
            continue;
        };
        let mut names: Vec<String> = Vec::new();
        let mut failed = false;
        for item in read_dir {
            let Ok(entry) = item else {
                failed = true;
                break;
            };
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
        if failed {
            continue;
        }

        for name in names {
            let lower = name.to_lowercase();
            if !lower.ends_with(".md") {
                continue;
            }
            let full = root.dir.join(&name);
            if !paths::is_file(&full) {
                continue;
            }
            let Ok(bytes) = std::fs::read(&full) else {
                continue;
            };
            let raw = String::from_utf8_lossy(&bytes);
            let parsed = parse_markdown_frontmatter(&raw);
            if parsed.body.is_empty() {
                continue;
            }
            let name = name[..name.len() - 3].to_owned();
            if commands.iter().any(|command| command.name == name) {
                continue; // project 先扫 → 先到先得
            }
            let description = parsed
                .meta
                .get("description")
                .filter(|value| !value.is_empty())
                .cloned();
            commands.push(MarkdownCommand {
                name,
                description,
                source: root.source,
                path: full,
                body: parsed.body,
            });
        }
    }

    commands.sort_by(|left, right| compare_locale(&left.name, &right.name));
    commands
}

/// `expandCommandTemplate(command, args)`：`$ARGUMENTS` 全量替换；没有占位符时把非空参数
/// 追加成第二段。
pub fn expand_command_template(body: &str, args: &str) -> String {
    let trimmed = trim_js(args);
    if body.contains("$ARGUMENTS") {
        return body.replace("$ARGUMENTS", trimmed);
    }
    if trimmed.is_empty() {
        body.to_owned()
    } else {
        format!("{body}\n\nArguments: {trimmed}")
    }
}

/// `CommandIndex.commands()`：markdown（排序后）在前，插件命令按注册顺序在后。
///
/// markdown 条目只带 `{ name, description?, source }`（`loadCommandIndex` 的投影），
/// 不带发现阶段的 `path` / `body`。
pub fn merge_commands(markdown: &[MarkdownCommand], registry: &ContributionRegistry) -> Vec<Value> {
    let mut entries: Vec<Value> = markdown.iter().map(index_entry_json).collect();
    entries.extend(
        registry
            .list_commands()
            .iter()
            .map(crate::contrib::PluginCommandInfo::to_json),
    );
    entries
}

fn index_entry_json(command: &MarkdownCommand) -> Value {
    let mut object = Map::new();
    object.insert("name".to_owned(), command.name.clone().into());
    if let Some(description) = &command.description {
        object.insert("description".to_owned(), description.clone().into());
    }
    object.insert("source".to_owned(), command.source.as_str().into());
    Value::Object(object)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_placeholder_everywhere() {
        assert_eq!(
            expand_command_template("run $ARGUMENTS and $ARGUMENTS", "  a b "),
            "run a b and a b"
        );
    }

    #[test]
    fn appends_arguments_only_when_present() {
        assert_eq!(expand_command_template("body", "  "), "body");
        assert_eq!(
            expand_command_template("body", " x "),
            "body\n\nArguments: x"
        );
    }
}
