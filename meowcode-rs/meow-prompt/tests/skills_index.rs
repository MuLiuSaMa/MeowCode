//! `loadSkillIndexDetail` / `buildSkillIndexText` / `listRetiredSkillNames`
//! （`src/plugins/skills.ts`、`src/agent/learning/store.ts`）的逐字节契约。
//!
//! 期望文本一律由 `node -e` 现场调用 `dist/plugins/skills.js` 与
//! `dist/agent/learning/store.js` 生成——同一份 fixture、同一台机器，Node 是唯一权威。
//! 技能索引里的绝对路径会因临时目录不同而变化，所以更不能手写期望。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use meow_prompt::skills_index::{SkillIndex, load_skill_index, retired_skill_names};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("meowcode-rs")
        .parent()
        .expect("repository root")
        .to_path_buf()
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meow-prompt-skills-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_file(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// 在 `<root>/<dir>/SKILL.md` 写一份技能；`header` 是 `---` 之间的 frontmatter 行。
fn write_skill(root: &Path, dir: &str, header: &str, body: &str) {
    write_file(
        &root.join(dir).join("SKILL.md"),
        &format!("---\n{header}---\n{body}"),
    );
}

fn run_node(script: &str, args: &[String]) -> serde_json::Value {
    let mut command = Command::new("node");
    command.arg("-e").arg(script).arg(repo_root());
    for arg in args {
        command.arg(arg);
    }
    let output = command
        .output()
        .expect("node is part of this repository's toolchain");
    assert!(
        output.status.success(),
        "node failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

const SKILL_INDEX_SCRIPT: &str = r#"
const path = require("node:path");
const { pathToFileURL } = require("node:url");
(async () => {
  const root = process.argv[1];
  const { loadSkillIndexDetail } = await import(
    pathToFileURL(path.join(root, "dist", "plugins", "skills.js")).href
  );
  const roots = {
    workspace: process.argv[2],
    homeDir: process.argv[3],
    exclude: new Set(JSON.parse(process.argv[4])),
  };
  const builtinDir = process.argv[5];
  if (builtinDir) roots.builtinDir = builtinDir;
  const detail = await loadSkillIndexDetail(roots);
  process.stdout.write(JSON.stringify({ text: detail.text ?? null, count: detail.count }));
})().catch((error) => {
  console.error(error);
  process.exit(1);
});
"#;

fn node_skill_index(
    workspace: &Path,
    home: &Path,
    builtin: Option<&Path>,
    exclude: &[&str],
) -> (Option<String>, usize) {
    let exclude_json = serde_json::to_string(exclude).unwrap();
    let builtin_arg = builtin
        .map(|path| path.display().to_string())
        .unwrap_or_default();
    let parsed = run_node(
        SKILL_INDEX_SCRIPT,
        &[
            workspace.display().to_string(),
            home.display().to_string(),
            exclude_json,
            builtin_arg,
        ],
    );
    let text = parsed["text"].as_str().map(ToOwned::to_owned);
    let count = parsed["count"].as_u64().unwrap() as usize;
    (text, count)
}

fn assert_matches_node(
    workspace: &Path,
    home: &Path,
    builtin: Option<&Path>,
    exclude: &[&str],
) -> (Option<String>, usize) {
    let excluded: HashSet<String> = exclude.iter().map(|name| (*name).to_owned()).collect();
    let ours = load_skill_index(workspace, home, builtin, &excluded);
    let (text, count) = node_skill_index(workspace, home, builtin, exclude);
    assert_eq!(ours.text, text);
    assert_eq!(ours.count, count);
    (ours.text, ours.count)
}

const RETIRED_SCRIPT: &str = r#"
const path = require("node:path");
const { pathToFileURL } = require("node:url");
(async () => {
  const root = process.argv[1];
  const { listRetiredSkillNames } = await import(
    pathToFileURL(path.join(root, "dist", "agent", "learning", "store.js")).href
  );
  const names = [...(await listRetiredSkillNames(process.argv[2], process.argv[3]))].sort();
  process.stdout.write(JSON.stringify({ names }));
})().catch((error) => {
  console.error(error);
  process.exit(1);
});
"#;

#[test]
fn empty_roots_produce_no_text_and_zero_count() {
    let base = temp_dir("empty");
    let workspace = base.join("ws");
    let home = base.join("home");
    let (text, count) = assert_matches_node(&workspace, &home, None, &[]);
    assert_eq!(text, None);
    assert_eq!(count, 0);
    assert_eq!(
        load_skill_index(&workspace, &home, None, &HashSet::new()),
        SkillIndex::default()
    );
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn project_beats_user_beats_builtin_and_order_is_icu_en() {
    let base = temp_dir("precedence");
    let workspace = base.join("ws");
    let home = base.join("home");
    let project = workspace.join(".meowcode").join("skills");
    let user = home.join(".meowcode").join("skills");
    let builtin = base.join("builtin");

    write_skill(
        &project,
        "shared",
        "name: shared\ndescription: 项目侧\n",
        "p",
    );
    write_skill(&project, "zeta", "description: 项目独有\n", "z");
    write_skill(&user, "shared", "name: shared\ndescription: 用户侧\n", "u");
    write_skill(
        &user,
        "bar",
        "name: bar\ndescription: 用户技能\nalways: \"true\"\n",
        "用户正文",
    );
    write_skill(
        &builtin,
        "shared",
        "name: shared\ndescription: 内置侧\n",
        "b",
    );
    write_skill(&builtin, "baz", "name: baz\ndescription: 内置\n", "body");

    let (text, count) = assert_matches_node(&workspace, &home, Some(&builtin), &[]);
    let text = text.expect("有技能就有文本");
    assert_eq!(count, 4);
    // ICU "en"：bar < baz < shared < zeta；同名先到先得所以是「项目侧」。
    let order: Vec<&str> = text
        .lines()
        .filter(|line| line.starts_with("- "))
        .map(|line| line.split(':').next().unwrap().trim_start_matches("- "))
        .collect();
    assert_eq!(order, vec!["bar", "baz", "shared", "zeta"]);
    assert!(text.contains("- shared: 项目侧"));
    assert!(!text.contains("用户侧"));
    assert!(text.contains("## Skill: bar\n用户正文"));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn retired_and_excluded_learned_skills_are_skipped() {
    let base = temp_dir("retired");
    let workspace = base.join("ws");
    let home = base.join("home");
    let project_learning = workspace.join(".meowcode").join("learning").join("skills");
    let user_learning = home.join(".meowcode").join("learning").join("skills");

    write_skill(
        &project_learning,
        "old",
        "description: 退役的\nstatus: retired\n",
        "old",
    );
    write_skill(
        &project_learning,
        "keep",
        "description: 有效的\nstatus: active\n",
        "keep",
    );
    write_skill(
        &user_learning,
        "user-old",
        "description: 用户层退役\nstatus: retired\n",
        "u",
    );
    write_skill(
        &user_learning,
        "user-keep",
        "description: 用户层有效\nstatus: active\n",
        "u",
    );

    let (text, count) = assert_matches_node(&workspace, &home, None, &["user-keep"]);
    let text = text.expect("还有 keep");
    assert_eq!(count, 1);
    assert!(text.contains("- keep: 有效的"));
    assert!(!text.contains("old"));
    assert!(!text.contains("user-keep"));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn skills_without_a_description_or_a_readable_skill_md_are_skipped() {
    let base = temp_dir("missing");
    let workspace = base.join("ws");
    let home = base.join("home");
    let project = workspace.join(".meowcode").join("skills");

    write_skill(&project, "described", "description: 有描述\n", "body");
    write_skill(&project, "undefined", "name: undefined-skill\n", "body");
    write_file(
        &project.join("no-skill-md").join("README.md"),
        "不是 SKILL.md",
    );
    // 技能根本身是个文件：readdir 的 Dirent 不是目录，跳过。
    write_file(&project.join("stray.txt"), "x");
    // frontmatter 里的 name 才是索引名，目录名只做回退。
    write_skill(
        &project,
        "dir-name",
        "name: from-frontmatter\ndescription: 改名\n",
        "b",
    );

    let (text, count) = assert_matches_node(&workspace, &home, None, &[]);
    let text = text.expect("有技能");
    assert_eq!(count, 2);
    assert!(text.contains("- described: 有描述"));
    assert!(text.contains("- from-frontmatter: 改名"));
    assert!(!text.contains("undefined-skill"));
    assert!(!text.contains("no-skill-md"));
    assert!(!text.contains("stray"));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn the_budget_drops_normal_lines_but_never_always_skills() {
    let base = temp_dir("budget");
    let workspace = base.join("ws");
    let home = base.join("home");
    let project = workspace.join(".meowcode").join("skills");

    let long_description = "x".repeat(100);
    for i in 0..40 {
        write_skill(
            &project,
            &format!("s{i:02}"),
            &format!("description: {long_description}\n"),
            "body",
        );
    }
    // 排在最前的 always 技能：小正文，内联。
    write_skill(
        &project,
        "aa-always",
        "description: 常驻小\nalways: \"true\"\n",
        "一下",
    );
    // 排在最后：索引行必须保留（always 不受预算约束），正文超 4000 截断。
    write_skill(
        &project,
        "zz-always",
        "description: 常驻大\nalways: \"true\"\n",
        &"b".repeat(5_000),
    );
    // always 但没有正文：索引行保留，不内联。
    write_skill(
        &project,
        "zy-empty",
        "description: 空正文\nalways: \"true\"\n",
        "",
    );

    let (text, count) = assert_matches_node(&workspace, &home, None, &[]);
    let text = text.expect("有技能");
    assert_eq!(count, 43);
    assert!(text.contains("more skills omitted to fit the context budget"));
    assert!(text.contains("- zz-always: 常驻大 (read "));
    assert!(text.contains("- zy-empty: 空正文 (read "));
    assert!(text.contains("## Skill: aa-always\n一下"));
    assert!(text.contains("... [skill \"zz-always\" truncated]"));
    assert!(!text.contains("## Skill: zy-empty"));

    // 被丢掉的普通技能一定在末尾（列表按名字升序，先到先得保留前缀）。
    let normal_lines = text
        .lines()
        .take_while(|line| !line.starts_with("- ... ["))
        .filter(|line| line.starts_with("- s"))
        .count();
    assert!(normal_lines < 40);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn always_bodies_are_truncated_at_four_thousand_utf16_units() {
    let base = temp_dir("always-body");
    let workspace = base.join("ws");
    let home = base.join("home");
    let project = workspace.join(".meowcode").join("skills");

    // emoji 在 UTF-16 里占 2 个码元：按字节截会提前断在错误的位置。
    write_skill(
        &project,
        "big",
        "description: 大正文\nalways: \"true\"\n",
        &"😀".repeat(4_000),
    );
    write_skill(
        &project,
        "edge",
        "description: 刚好\nalways: \"true\"\n",
        &"a".repeat(4_000),
    );

    let (text, _) = assert_matches_node(&workspace, &home, None, &[]);
    let text = text.expect("有技能");
    assert!(text.contains("... [skill \"big\" truncated]"));
    assert!(!text.contains("... [skill \"edge\" truncated]"));
    let big_body = text.split("## Skill: big\n").nth(1).unwrap();
    assert_eq!(big_body.matches("😀").count(), 2_000);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn retired_names_merge_skill_files_and_the_ledger() {
    let base = temp_dir("retired-names");
    let workspace = base.join("ws");
    let home = base.join("home");
    let project_learning = workspace.join(".meowcode").join("learning");

    write_skill(
        &project_learning.join("skills"),
        "one",
        "description: 文件投影退役\nstatus: retired\n",
        "b",
    );
    write_skill(
        &project_learning.join("skills"),
        "live",
        "description: 仍有效\nstatus: active\n",
        "b",
    );
    write_file(
        &home.join(".meowcode").join("learning").join("ledger.json"),
        r#"{"version":1,"updatedAt":"","perAdaptation":{"user:skill:two":{"helped":0,"hurt":3,"applied":3,"status":"retired","revision":1,"lastOutcomeAt":""},"user:skill:three":{"helped":1,"hurt":0,"applied":1,"status":"active","revision":1,"lastOutcomeAt":""},"user:trait:x":{"helped":0,"hurt":2,"applied":2,"status":"retired","revision":1,"lastOutcomeAt":""},"project:skill:nested:name":{"helped":0,"hurt":2,"applied":2,"status":"retired","revision":1,"lastOutcomeAt":""}}}"#,
    );

    let ours = retired_skill_names(&workspace, &home);
    let mut ours_sorted: Vec<String> = ours.into_iter().collect();
    ours_sorted.sort();

    let parsed = run_node(
        RETIRED_SCRIPT,
        &[workspace.display().to_string(), home.display().to_string()],
    );
    let theirs: Vec<String> = parsed["names"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ours_sorted, theirs);
    assert!(ours_sorted.contains(&"one".to_owned()));
    assert!(ours_sorted.contains(&"two".to_owned()));
    assert!(ours_sorted.contains(&"nested:name".to_owned()));
    assert!(!ours_sorted.contains(&"live".to_owned()));
    let _ = std::fs::remove_dir_all(&base);
}
