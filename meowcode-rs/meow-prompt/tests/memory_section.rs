//! `loadMemorySection`（`src/agent/memory.ts`）的逐字节契约。
//!
//! 期望文本一律由 `node -e` 现场调用 `dist/agent/memory.js` 生成——同一份 fixture、
//! 同一台机器、同一时刻，Node 是唯一权威。这里不手写任何期望字符串。

use std::path::{Path, PathBuf};
use std::process::Command;

use meow_prompt::memory_section::load_memory_section;

/// 仓库根：`<root>/meowcode-rs/meow-prompt` 往上两级（`dist/` 在根上）。
fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("meowcode-rs")
        .parent()
        .expect("repository root")
        .to_path_buf()
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meow-prompt-memory-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_file(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

/// 调 Node 的真实实现，返回它眼里的段落（永远有值）。
fn node_memory_section(workspace: &Path, home: &Path) -> String {
    let script = r#"
const path = require("node:path");
const { pathToFileURL } = require("node:url");
(async () => {
  const root = process.argv[1];
  const { loadMemorySection } = await import(
    pathToFileURL(path.join(root, "dist", "agent", "memory.js")).href
  );
  const text = await loadMemorySection(process.argv[2], process.argv[3]);
  process.stdout.write(JSON.stringify({ text: text ?? null }));
})().catch((error) => {
  console.error(error);
  process.exit(1);
});
"#;
    let output = Command::new("node")
        .arg("-e")
        .arg(script)
        .arg(repo_root())
        .arg(workspace)
        .arg(home)
        .output()
        .expect("node is part of this repository's toolchain");
    assert!(
        output.status.success(),
        "node failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    parsed["text"]
        .as_str()
        .expect("loadMemorySection always returns a section")
        .to_owned()
}

fn assert_matches_node(workspace: &Path, home: &Path) -> String {
    let ours = load_memory_section(workspace, home).expect("always Some");
    assert_eq!(ours, node_memory_section(workspace, home));
    ours
}

#[test]
fn empty_layers_render_only_the_guide() {
    let base = temp_dir("empty");
    let workspace = base.join("ws");
    let home = base.join("home");
    // 两层目录都不存在：Node 仍然注入准则段，冷启动的模型才知道可以主动存记忆。
    let section = assert_matches_node(&workspace, &home);

    assert!(section.starts_with("## Memory\n\nLong-term memories persist across sessions."));
    assert!(!section.contains("### "));
    assert!(!section.ends_with('\n'));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn user_layer_comes_first_and_unregistered_files_are_merged() {
    let base = temp_dir("layers");
    let workspace = base.join("ws");
    let home = base.join("home");
    let user_dir = home.join(".meowcode").join("memory");
    let project_dir = workspace.join(".meowcode").join("memory");

    write_file(
        &user_dir.join("MEMORY.md"),
        "# 索引标题（保留，不参与渲染）\n- [user-note](user-note.md) — 跨项目的用户事实\n",
    );
    write_file(
        &user_dir.join("unlisted.md"),
        "---\ndescription: 没有登记进索引\n---\n正文\n",
    );

    write_file(
        &project_dir.join("MEMORY.md"),
        "- [alpha](alpha.md) — 甲条\n- [beta](beta.md) — 乙条\n- [alpha](alpha.md) — 重复行应去重\n",
    );
    // 未登记索引的文件排在索引行之后，且不带描述。
    write_file(
        &project_dir.join("gamma.md"),
        "---\ndescription: frontmatter 不参与索引渲染\n---\n",
    );
    write_file(&project_dir.join("zeta.md"), "纯正文，没有 frontmatter\n");
    // 非法名字（大写 + 下划线）不进列表。
    write_file(&project_dir.join("Bad_Name.md"), "x");

    let section = assert_matches_node(&workspace, &home);

    let user_at = section.find("### User memory (cross-project)").unwrap();
    let project_at = section.find("### Project memory (this workspace)").unwrap();
    assert!(user_at < project_at, "user 层必须排在 project 层之前");
    assert_eq!(section.matches("[alpha](alpha.md)").count(), 1);
    assert!(section.contains("- [gamma](gamma.md)\n") || section.ends_with("- [gamma](gamma.md)"));
    assert!(section.contains("- [zeta](zeta.md)"));
    assert!(section.contains("- [unlisted](unlisted.md)"));
    assert!(!section.contains("Bad_Name"));
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn each_layer_is_truncated_after_two_thousand_utf16_units() {
    let base = temp_dir("budget");
    let workspace = base.join("ws");
    let home = base.join("home");
    let project_dir = workspace.join(".meowcode").join("memory");
    std::fs::create_dir_all(&project_dir).unwrap();

    // 60 条带 emoji 的长描述：UTF-16 码元（emoji 占 2）一定越过 2000，
    // 按字节截断会在不同的位置断掉，Node 的期望值能抓住这个差。
    let mut index = String::new();
    for i in 0..60 {
        index.push_str(&format!(
            "- [note-{i:02}](note-{i:02}.md) — 记忆----------😀😀\n"
        ));
    }
    write_file(&project_dir.join("MEMORY.md"), &index);

    let section = assert_matches_node(&workspace, &home);

    assert!(section.contains("### Project memory (this workspace)"));
    assert!(section.contains("\n... [memory index truncated]"));
    assert!(!section.contains("### User memory"));
    assert!(section.ends_with("\n... [memory index truncated]"));
    // 截断后的层不会超过预算（标题行也在这 2000 里；chars ≤ UTF-16 码元）。
    let layer = section
        .split("### Project memory (this workspace)\n")
        .nth(1)
        .unwrap();
    assert!(layer.chars().count() <= 2_030);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn layers_that_fit_keep_every_entry_and_no_marker() {
    let base = temp_dir("fits");
    let workspace = base.join("ws");
    let home = base.join("home");
    let project_dir = workspace.join(".meowcode").join("memory");
    write_file(
        &project_dir.join("MEMORY.md"),
        "- [a](a.md) — 甲\n- [b](b.md)\n",
    );

    let section = assert_matches_node(&workspace, &home);

    assert!(section.contains("- [a](a.md) — 甲\n- [b](b.md)"));
    assert!(!section.contains("truncated"));
    let _ = std::fs::remove_dir_all(&base);
}
