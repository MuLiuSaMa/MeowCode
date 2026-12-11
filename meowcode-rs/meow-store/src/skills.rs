//! 技能发现（↔ `src/plugins/skills.ts` 的 `discoverSkills`）。
//!
//! 三个必须与 Node 逐字节对齐的点：
//! - **排序**：`name.localeCompare(b.name, "en")` 是 ICU 的三级 Unicode 排序，
//!   字节序 ≠ ICU "en" 序（标点 `_` < `-` < 数字 < 字母；大小写是第三级；重音是第二级；
//!   CJK 排在拉丁之后）。这里用 `icu_collator` 复刻，不手写比较器。
//!   V8 的 `Array.prototype.sort` 是稳定排序，并列（规范等价的两个名字）时保留发现顺序，
//!   所以这里也必须用稳定排序。
//! - **frontmatter**：`parseMarkdownFrontmatter` 的正则、`trim()`、引号剥离都有 JS 特有的
//!   边界（`\s` 的字符集、`.` 不匹配 `\r`/`U+2028`/`U+2029`、全局替换只剥一层引号）。
//! - **Dirent**：`entry.isDirectory()` 不跟随符号链接，指向目录的软链会被跳过。
//!
//! 只读：整个模块不写盘。
//!
//! 范围只有 `discoverSkills` 及其直接依赖（frontmatter 解析、图标 data URL）。
//! `buildSkillIndexText` / `loadSkillIndex` 属于 system 上下文注入那一刀，不在这里。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use base64::Engine;
use icu_collator::options::CollatorOptions;
use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering};
use icu_collator::{Collator, CollatorPreferences};
use icu_locale_core::locale;

use crate::js::{self, is_js_space};

/// 图标文件的字节上限（↔ `buf.length > 64 * 1024`）。
pub const MAX_ICON_BYTES: usize = 64 * 1024;

/// 技能从哪一层来（↔ `SkillEntry["source"]`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillSource {
    Project,
    User,
    Builtin,
}

impl SkillSource {
    /// 响应体里的字面量。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::User => "user",
            Self::Builtin => "builtin",
        }
    }
}

/// 一个发现根（↔ `discoverSkills` 的 `roots` 元素）。
#[derive(Debug, Clone)]
pub struct SkillRoot {
    pub dir: PathBuf,
    pub source: SkillSource,
    /// `true` = 学习产物（`origin: "learned"`，且 `status: retired` 的条目不进索引）。
    pub learned: bool,
}

impl SkillRoot {
    pub fn new(dir: impl Into<PathBuf>, source: SkillSource) -> Self {
        Self {
            dir: dir.into(),
            source,
            learned: false,
        }
    }

    pub fn learned(dir: impl Into<PathBuf>, source: SkillSource) -> Self {
        Self {
            dir: dir.into(),
            source,
            learned: true,
        }
    }
}

/// `discoverSkills` 的 `options`。
#[derive(Debug, Clone, Default)]
pub struct DiscoverOptions {
    /// `true` = 缺 `description` 的条目也列出（技能选择器用）。
    pub allow_missing_description: bool,
    /// 这些名字的技能不进结果（退役的学习技能）。
    pub exclude: Option<HashSet<String>>,
}

/// 一条技能（↔ `SkillEntry`）。
#[derive(Debug, Clone)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub always: bool,
    /// `<dir>/<entry>/SKILL.md`。响应体里不出现，只用来算 `id` 与读图标。
    pub path: PathBuf,
    pub source: SkillSource,
    /// 学习产物带 `origin: "learned"`，手写技能不带。
    pub origin: Option<&'static str>,
    pub body: String,
}

impl SkillEntry {
    /// `path.basename(path.dirname(skill.path))`：技能目录名。
    pub fn id(&self) -> String {
        self.path
            .parent()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// `parseMarkdownFrontmatter` 的返回值。
#[derive(Debug, Clone, Default)]
pub struct Frontmatter {
    /// 键已 `toLowerCase`，值已 trim 并剥掉一层首尾引号。
    pub meta: HashMap<String, String>,
    pub body: String,
}

/// `src/plugins/frontmatter.ts` 的逐条对齐实现。
///
/// - 只把 `\r\n` 归一成 `\n`（孤立的 `\r` 原样留着）；
/// - 开头不是 `---\n`、或从下标 4 起找不到 `\n---`，就整个文件当正文；
/// - 每行先 `trim()` 再匹配 `/^([A-Za-z_][A-Za-z0-9_-]*)\s*:\s*(.*)$/`。
pub fn parse_markdown_frontmatter(raw: &str) -> Frontmatter {
    let normalized = raw.replace("\r\n", "\n");
    if !normalized.starts_with("---\n") {
        return Frontmatter {
            meta: HashMap::new(),
            body: js::trim_js(&normalized).to_owned(),
        };
    }
    // `indexOf("\n---", 4)`：从下标 4 起找，所以文件自带的 `---\n` 结尾不会被当成闭合符。
    let Some(end) = normalized[4..].find("\n---").map(|index| index + 4) else {
        return Frontmatter {
            meta: HashMap::new(),
            body: js::trim_js(&normalized).to_owned(),
        };
    };
    let header_block = &normalized[4..end];
    // `slice(end + 4).replace(/^\n+/, "").trim()`
    let body = js::trim_js(normalized[end + 4..].trim_start_matches('\n')).to_owned();

    let mut meta: HashMap<String, String> = HashMap::new();
    for line in header_block.split('\n') {
        let Some((key, value)) = parse_frontmatter_line(line) else {
            continue;
        };
        // 同名键后者覆盖前者（JS 对象的赋值语义）
        meta.insert(key, value);
    }
    Frontmatter { meta, body }
}

/// `/^([A-Za-z_][A-Za-z0-9_-]*)\s*:\s*(.*)$/.exec(line.trim())`。
///
/// `(.*)$` 里的 `.` 不匹配 `\r` / `U+2028` / `U+2029`（`\n` 已经按行切掉了），而 `$`
/// 没有 `m` 标志、只认串尾——所以冒号之后一旦在首个非空白字符之后还留着行终止符，
/// 整行就匹配不上，会被跳过。`\s*` 本身能吃掉行终止符，所以只检查剥掉空白前缀之后的部分。
fn parse_frontmatter_line(line: &str) -> Option<(String, String)> {
    let line = js::trim_js(line);
    let mut chars = line.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    let key_end = line
        .char_indices()
        .skip(1)
        .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '_' || *c == '-'))
        .map_or(line.len(), |(index, _)| index);
    let key = &line[..key_end];

    // 键字符里既没有空白也没有冒号，所以 `\s*` 只可能取到最长那段空白
    let rest = line[key_end..].trim_start_matches(is_js_space);
    let after_colon = rest.strip_prefix(':')?;
    let value = after_colon.trim_start_matches(is_js_space);
    if value.contains(['\r', '\u{2028}', '\u{2029}']) {
        return None;
    }
    Some((key.to_ascii_lowercase(), strip_one_quote_layer(value)))
}

/// `value.trim().replace(/^["']|["']$/g, "")`：首尾各剥一层引号。
///
/// 全局替换是单趟扫描：串首的引号剥掉之后，游标已经越过它，不会再被当成串尾的引号
/// 剥第二次——所以单个 `"` 只会被剥一次。
fn strip_one_quote_layer(value: &str) -> String {
    let is_quote = |c: char| c == '"' || c == '\'';
    let value = js::trim_js(value);
    let value = value.strip_prefix(is_quote).unwrap_or(value);
    let value = value.strip_suffix(is_quote).unwrap_or(value);
    value.to_owned()
}

/// `discoverSkills`：按 `roots` 顺序扫 `<dir>/<entry>/SKILL.md`，同名先到先得，
/// 最后按 `name.localeCompare(b.name, "en")` 稳定排序。
///
/// 任何一层读不到（目录不存在、不是目录、没有 SKILL.md、读失败）都静默跳过，
/// 与 Node 端 `try { … } catch { continue }` 一致。
pub fn discover_skills(roots: &[SkillRoot], options: &DiscoverOptions) -> Vec<SkillEntry> {
    let mut by_name: Vec<SkillEntry> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for root in roots {
        // Node 的 `fs.readdir` 是整目录读：中途出错会整体 reject，根被跳过。
        let Ok(read_dir) = std::fs::read_dir(&root.dir) else {
            continue;
        };
        let mut entries = Vec::new();
        let mut failed = false;
        for item in read_dir {
            match item {
                Ok(entry) => entries.push(entry),
                Err(_) => {
                    failed = true;
                    break;
                }
            }
        }
        if failed {
            continue;
        }

        for entry in entries {
            // `Dirent.isDirectory()` 走的是 lstat 语义：指向目录的软链不算目录
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if !file_type.is_dir() {
                continue;
            }
            let dir_name = entry.file_name();
            let skill_file = root.dir.join(&dir_name).join("SKILL.md");
            let Ok(bytes) = std::fs::read(&skill_file) else {
                continue;
            };
            // `readFile(…, "utf8")`：非法字节序列变 U+FFFD，不是报错
            let raw = String::from_utf8_lossy(&bytes);
            let Frontmatter { meta, body } = parse_markdown_frontmatter(&raw);

            let description = meta.get("description");
            if !options.allow_missing_description && description.is_none_or(String::is_empty) {
                continue; // 无描述的技能没有索引价值，跳过
            }
            // 退役的学习技能不进索引；手写技能不会被 exclude 命中（名字来自账本）
            if root.learned && meta.get("status").map(String::as_str) == Some("retired") {
                continue;
            }
            // `meta.name || entry.name`：空串也是假值，回落到目录名
            let name = match meta.get("name") {
                Some(name) if !name.is_empty() => name.clone(),
                _ => dir_name.to_string_lossy().into_owned(),
            };
            if options
                .exclude
                .as_ref()
                .is_some_and(|exclude| exclude.contains(&name))
            {
                continue;
            }
            if !seen.insert(name.clone()) {
                continue; // 先到先得
            }
            by_name.push(SkillEntry {
                name,
                description: description.cloned().unwrap_or_default(),
                always: meta.get("always").map(String::as_str) == Some("true"),
                path: skill_file,
                source: root.source,
                origin: root.learned.then_some("learned"),
                body,
            });
        }
    }

    // locale 钉死为 en：技能索引进 system[1]，进程换语言重启后顺序漂移会让 system
    // 前缀字节变化、缓存失效。`sort_by` 是稳定排序，并列时保留发现顺序。
    let collator = Collator::try_new(en_collator_preferences(), CollatorOptions::default())
        .expect("the baked en collator is always constructible");
    by_name.sort_by(|left, right| collator.compare(&left.name, &right.name));
    by_name
}

/// `new Intl.Collator("en")` 的默认选项：`sensitivity: "variant"`（三级）、
/// `ignorePunctuation: false`、`numeric: false`、`caseFirst: "false"`（= 按 locale 默认，
/// en 是小写在前）。
fn en_collator_preferences() -> CollatorPreferences {
    let mut preferences = CollatorPreferences::from(&locale!("en"));
    preferences.case_first = Some(CollationCaseFirst::False);
    preferences.numeric_ordering = Some(CollationNumericOrdering::False);
    preferences
}

/// `builtinSkillsDir()`：`MEOWCODE_MARKETPLACE_DIR` 设了且 trim 后非空，就用
/// `<marketplace>/builtin-skills`；否则返回 `None`（该根不存在，发现流程自然跳过）。
///
/// **与 Node 的唯一偏差**：Node 在变量没设时回落到 `import.meta.url` 上两级的
/// `resources/marketplace/builtin-skills`——那是 Node 自己的安装布局，Rust 进程无从得知。
/// 桌面端（`desktop/main.cjs` 的 `marketplaceDir()`）总是注入这个变量，所以生产环境一致。
///
/// 注意 Node 用的是**未 trim 的原值**去 `path.join`，只有判空才用 trim 后的值。
pub fn builtin_skills_dir() -> Option<PathBuf> {
    let marketplace = std::env::var("MEOWCODE_MARKETPLACE_DIR").ok()?;
    if marketplace.is_empty() || js::trim_js(&marketplace).is_empty() {
        return None;
    }
    Some(Path::new(&marketplace).join("builtin-skills"))
}

/// `skillIconDataUrl`：技能目录里的 `icon.svg` / `icon.png` → data URL。
///
/// 空文件与超过 64 KiB 的文件跳过，试下一个；两个都没有（或都读不到）时返回 `None`，
/// 响应体里就不带 `iconUrl` 这个键。
pub fn skill_icon_data_url(skill_path: &Path) -> Option<String> {
    let dir = skill_path.parent()?;
    for (file, mime) in [("icon.svg", "image/svg+xml"), ("icon.png", "image/png")] {
        let Ok(bytes) = std::fs::read(dir.join(file)) else {
            continue; // 没有这个图标就试下一个
        };
        if bytes.is_empty() || bytes.len() > MAX_ICON_BYTES {
            continue;
        }
        return Some(format!(
            "data:{mime};base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&bytes)
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meow-skills-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_skill(root: &Path, dir_name: &str, content: &str) {
        let dir = root.join(dir_name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), content).unwrap();
    }

    #[test]
    fn frontmatter_matches_the_js_parser() {
        let parsed = parse_markdown_frontmatter(
            "---\r\nname: \"alpha\"\r\ndescription: '  spaced  '\r\nAlways: true\r\nbad line\r\n1digit: x\r\n---\r\n\r\nbody\r\n",
        );
        assert_eq!(parsed.meta.get("name").map(String::as_str), Some("alpha"));
        // trim 之后再剥引号：引号里的空白是值的一部分
        assert_eq!(
            parsed.meta.get("description").map(String::as_str),
            Some("  spaced  ")
        );
        // 键名 toLowerCase
        assert_eq!(parsed.meta.get("always").map(String::as_str), Some("true"));
        assert!(!parsed.meta.contains_key("bad line"));
        assert!(!parsed.meta.contains_key("1digit"));
        assert_eq!(parsed.body, "body");
    }

    #[test]
    fn frontmatter_without_a_closing_fence_is_all_body() {
        // `---\n---` 里的那个 `\n---` 在下标 3，`indexOf(…, 4)` 找不到闭合符
        let parsed = parse_markdown_frontmatter("---\n---\nfoo");
        assert!(parsed.meta.is_empty());
        assert_eq!(parsed.body, "---\n---\nfoo");

        let plain = parse_markdown_frontmatter("  no frontmatter  ");
        assert!(plain.meta.is_empty());
        assert_eq!(plain.body, "no frontmatter");
    }

    #[test]
    fn a_lone_carriage_return_in_the_value_drops_the_line() {
        // `.` 不匹配 `\r`，`$` 又只认串尾 → 整行匹配不上
        let parsed = parse_markdown_frontmatter("---\ndescription: a\rb\nname: kept\n---\n");
        assert!(!parsed.meta.contains_key("description"));
        assert_eq!(parsed.meta.get("name").map(String::as_str), Some("kept"));
    }

    #[test]
    fn quotes_are_stripped_one_layer_at_a_time() {
        assert_eq!(strip_one_quote_layer("\"a\""), "a");
        assert_eq!(strip_one_quote_layer("'a'"), "a");
        assert_eq!(strip_one_quote_layer("\"a\"b\""), "a\"b");
        assert_eq!(strip_one_quote_layer("\"\""), "");
        assert_eq!(strip_one_quote_layer("\""), "");
        assert_eq!(strip_one_quote_layer("a\""), "a");
        assert_eq!(strip_one_quote_layer("none"), "none");
    }

    #[test]
    fn names_come_from_frontmatter_then_the_directory() {
        let root = temp_dir("names");
        write_skill(
            &root,
            "alpha",
            "---\nname: alpha\ndescription: Alpha\n---\nbody",
        );
        write_skill(&root, "dirname", "---\ndescription: desc only\n---\nbody");
        write_skill(&root, "emptyname", "---\nname:\ndescription: d\n---\nbody");
        let skills = discover_skills(
            &[SkillRoot::new(&root, SkillSource::Project)],
            &DiscoverOptions {
                allow_missing_description: true,
                exclude: None,
            },
        );
        let names: Vec<&str> = skills.iter().map(|skill| skill.name.as_str()).collect();
        assert_eq!(names, ["alpha", "dirname", "emptyname"]);
        assert_eq!(skills[1].id(), "dirname");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_description_is_skipped_unless_allowed() {
        let root = temp_dir("nodesc");
        write_skill(&root, "nodesc", "---\nname: nodesc\n---\nbody");
        write_skill(&root, "ok", "---\nname: ok\ndescription: fine\n---\nbody");

        let default = discover_skills(
            &[SkillRoot::new(&root, SkillSource::Project)],
            &DiscoverOptions::default(),
        );
        assert_eq!(default.len(), 1);
        assert_eq!(default[0].name, "ok");

        let allowed = discover_skills(
            &[SkillRoot::new(&root, SkillSource::Project)],
            &DiscoverOptions {
                allow_missing_description: true,
                exclude: None,
            },
        );
        assert_eq!(allowed.len(), 2);
        assert_eq!(allowed[0].description, "");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn earlier_roots_win_and_symlinked_directories_are_skipped() {
        let project = temp_dir("shadow-project");
        let user = temp_dir("shadow-user");
        write_skill(
            &project,
            "alpha",
            "---\nname: alpha\ndescription: project\n---\n",
        );
        write_skill(&user, "alpha", "---\nname: alpha\ndescription: user\n---\n");
        write_skill(
            &user,
            "beta",
            "---\nname: beta\ndescription: user beta\n---\n",
        );
        // 目录里的普通文件不是技能；没有 SKILL.md 的目录也不是
        std::fs::write(
            user.join("loose.md"),
            "---\nname: loose\ndescription: x\n---\n",
        )
        .unwrap();
        std::fs::create_dir_all(user.join("empty-dir")).unwrap();

        let skills = discover_skills(
            &[
                SkillRoot::new(&project, SkillSource::Project),
                SkillRoot::new(&user, SkillSource::User),
            ],
            &DiscoverOptions {
                allow_missing_description: true,
                exclude: None,
            },
        );
        let seen: Vec<(&str, &str)> = skills
            .iter()
            .map(|skill| (skill.name.as_str(), skill.source.as_str()))
            .collect();
        assert_eq!(seen, [("alpha", "project"), ("beta", "user")]);
        assert_eq!(skills[0].description, "project");

        #[cfg(unix)]
        {
            let link = user.join("linked");
            std::os::unix::fs::symlink(project.join("alpha"), &link).unwrap();
            let with_link = discover_skills(
                &[SkillRoot::new(&user, SkillSource::User)],
                &DiscoverOptions {
                    allow_missing_description: true,
                    exclude: None,
                },
            );
            assert!(with_link.iter().all(|skill| skill.id() != "linked"));
        }
        let _ = std::fs::remove_dir_all(&project);
        let _ = std::fs::remove_dir_all(&user);
    }

    #[test]
    fn retired_learned_skills_and_excluded_names_are_dropped() {
        let root = temp_dir("learned");
        write_skill(
            &root,
            "gone",
            "---\nname: gone\ndescription: d\nstatus: retired\n---\n",
        );
        write_skill(&root, "kept", "---\nname: kept\ndescription: d\n---\n");
        write_skill(&root, "banned", "---\nname: banned\ndescription: d\n---\n");

        let skills = discover_skills(
            &[SkillRoot::learned(&root, SkillSource::Project)],
            &DiscoverOptions {
                allow_missing_description: true,
                exclude: Some(HashSet::from(["banned".to_owned()])),
            },
        );
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "kept");
        assert_eq!(skills[0].origin, Some("learned"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_collator_reproduces_the_en_locale_order() {
        let collator = Collator::try_new(en_collator_preferences(), CollatorOptions::default())
            .expect("baked data");
        // 标点 < 数字 < 字母；重音是第二级；大小写是第三级
        assert_eq!(collator.compare("a_b", "a-b"), Ordering::Less);
        assert_eq!(collator.compare("a-b", "a1"), Ordering::Less);
        assert_eq!(collator.compare("a1", "ab"), Ordering::Less);
        assert_eq!(collator.compare("resume", "résumé"), Ordering::Less);
        // 次级（重音）先于第三级（大小写）判胜负：résumé 的重音更多，所以排在 Resumé 之后
        assert_eq!(collator.compare("résumé", "Resumé"), Ordering::Greater);
        assert_eq!(collator.compare("resume", "Resume"), Ordering::Less);
        assert_eq!(collator.compare("alpha", "Alpha"), Ordering::Less);
        // CJK 排在拉丁之后
        assert_eq!(collator.compare("zebra", "中文"), Ordering::Less);
        // 规范等价的两个名字并列，稳定排序必须保住发现顺序
        assert_eq!(
            collator.compare("caf\u{e9}", "cafe\u{301}"),
            Ordering::Equal
        );
    }

    /// 与 Node 的 `localeCompare(b, "en")` 逐个名字对一遍：ICU4X 与 Node 自带的 ICU
    /// 是两份数据，排序规则真漂了的话这里会红，而不是等契约测试才发现。
    #[test]
    fn the_collator_agrees_with_node_locale_compare() {
        let names = [
            "a_b",
            "a-b",
            "a b",
            "a.b",
            "a1",
            "a10",
            "a2",
            "ab",
            "A",
            "a",
            "alpha",
            "Alpha",
            "ALPHA",
            "beta",
            "resume",
            "résumé",
            "reśume",
            "Resumé",
            "zebra",
            "中文",
            "日本語",
            "한글",
            "Ünicode",
            "cafe\u{e9}",
            "cafe\u{301}",
            "ß",
            "ss",
            "_leading",
            "-leading",
            "0",
            "9",
            "~tilde",
            "z",
            "Z",
        ];
        let script = r#"
            const names = JSON.parse(process.argv[1]);
            const sorted = [...names].sort((a, b) => a.localeCompare(b, "en"));
            process.stdout.write(JSON.stringify(sorted));
        "#;
        let output = std::process::Command::new("node")
            .arg("-e")
            .arg(script)
            .arg(serde_json::to_string(&names[..]).unwrap())
            .output()
            .expect("node is part of this repository's toolchain");
        assert!(output.status.success(), "node failed: {output:?}");
        let theirs: Vec<String> = serde_json::from_slice(&output.stdout).unwrap();

        let collator = Collator::try_new(en_collator_preferences(), CollatorOptions::default())
            .expect("baked data");
        let mut ours = names.map(ToOwned::to_owned).to_vec();
        ours.sort_by(|left, right| collator.compare(left, right));
        assert_eq!(ours, theirs);
    }

    #[test]
    fn icons_become_data_urls_and_respect_the_size_limits() {
        let root = temp_dir("icons");
        write_skill(&root, "svg", "---\ndescription: d\n---\n");
        std::fs::write(root.join("svg").join("icon.svg"), b"<svg/>").unwrap();

        write_skill(&root, "both", "---\ndescription: d\n---\n");
        std::fs::write(root.join("both").join("icon.svg"), b"svg").unwrap();
        std::fs::write(root.join("both").join("icon.png"), b"png").unwrap();

        write_skill(&root, "emptysvg", "---\ndescription: d\n---\n");
        std::fs::write(root.join("emptysvg").join("icon.svg"), b"").unwrap();
        std::fs::write(root.join("emptysvg").join("icon.png"), b"png").unwrap();

        write_skill(&root, "toolarge", "---\ndescription: d\n---\n");
        std::fs::write(
            root.join("toolarge").join("icon.svg"),
            vec![b'x'; MAX_ICON_BYTES + 1],
        )
        .unwrap();

        write_skill(&root, "exact", "---\ndescription: d\n---\n");
        std::fs::write(
            root.join("exact").join("icon.png"),
            vec![b'x'; MAX_ICON_BYTES],
        )
        .unwrap();

        write_skill(&root, "none", "---\ndescription: d\n---\n");

        let url = |name: &str| skill_icon_data_url(&root.join(name).join("SKILL.md"));
        assert_eq!(
            url("svg").as_deref(),
            Some("data:image/svg+xml;base64,PHN2Zy8+")
        );
        // icon.svg 先试：两个都在时 svg 赢
        assert_eq!(
            url("both").as_deref(),
            Some("data:image/svg+xml;base64,c3Zn")
        );
        // 空文件跳过，试 icon.png
        assert_eq!(
            url("emptysvg").as_deref(),
            Some("data:image/png;base64,cG5n")
        );
        // 超限且没有备选：整个 iconUrl 键都不出现
        assert_eq!(url("toolarge"), None);
        // 恰好 65536 字节：算在上限之内
        assert!(url("exact").is_some());
        assert_eq!(url("none"), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn invalid_utf8_in_a_skill_file_becomes_replacement_characters() {
        let root = temp_dir("utf8");
        let dir = root.join("broken");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), b"---\ndescription: a\xffb\n---\n").unwrap();
        let skills = discover_skills(
            &[SkillRoot::new(&root, SkillSource::Project)],
            &DiscoverOptions {
                allow_missing_description: true,
                exclude: None,
            },
        );
        assert_eq!(skills[0].description, "a\u{fffd}b");
        let _ = std::fs::remove_dir_all(&root);
    }
}
