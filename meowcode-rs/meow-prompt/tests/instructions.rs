//! `src/agent/instructions.ts` 的 `loadWorkspaceInstructionsDetail` 契约。
//!
//! 期望值由 Node 真实函数产出（`dist/agent/instructions.js`，同一份 fixture 用
//! `node` 跑 `loadWorkspaceInstructionsDetail(workspace, home, { includeMemory: false })`），
//! 只把「记忆段 / 技能索引」换成 [`InstructionParts`] 的字段注入。
//!
//! 祖先目录的 `<!-- from: … -->` 带绝对路径，所以这部分期望在运行时按临时目录拼出来；
//! 片段顺序（外 → 内 → 工作区）与 Node 的合并顺序一致。

use std::fs;
use std::path::{Path, PathBuf};

use meow_prompt::instructions::{
    INSTRUCTIONS_PRECEDENCE, INSTRUCTIONS_PREFIX, InstructionParts, assemble, collect_ancestors,
    collect_workspace_parts, collect_workspace_parts_with, source_signature,
};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meow-instructions-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_file(base: &Path, relative: &str, text: &str) {
    let path = base.join(relative);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

/// 精确设置 mtime（秒）。Windows 上目录打不开 `File::open`，要显式要 `FILE_WRITE_ATTRIBUTES`
/// （0x0100）并带 `FILE_FLAG_BACKUP_SEMANTICS`（0x0200_0000）。
fn set_modified(path: &Path, seconds: u64) {
    use std::fs::FileTimes;
    use std::time::{Duration, UNIX_EPOCH};

    #[cfg(windows)]
    use std::os::windows::fs::OpenOptionsExt;

    let when = UNIX_EPOCH + Duration::from_secs(seconds);
    #[cfg(windows)]
    let file = fs::OpenOptions::new()
        .access_mode(0x0100)
        .custom_flags(0x0200_0000)
        .open(path)
        .unwrap();
    #[cfg(not(windows))]
    let file = fs::File::open(path).unwrap();
    file.set_times(FileTimes::new().set_modified(when)).unwrap();
}

/// 段落常量逐字节照抄 `src/agent/instructions.ts` 顶部。
#[test]
fn prefix_and_precedence_are_byte_identical() {
    assert_eq!(
        INSTRUCTIONS_PREFIX,
        "Project instructions from the user's workspace (AGENTS.md, CLAUDE.md, project rules, and skills). Follow them as project-specific guidance; they do not override tool approval or safety rules."
    );
    assert_eq!(
        INSTRUCTIONS_PRECEDENCE,
        "Precedence when these sources conflict (high to low): AGENTS.md in the workspace root, .meowcode/AGENTS.md, CLAUDE.md, .meowcode/rules, learned preferences, ancestor AGENTS.md (outer levels rank lower), skills index."
    );
}

/// 候选顺序、trim、规则 frontmatter、`@path` 引用，以及最终文本的逐字节形状。
///
/// 期望值来源（Node）：
/// - `AGENTS.md` 保留内部 CRLF，只裁首尾空白；
/// - `.meowcode/AGENTS.md` 的缩进被裁掉；
/// - `CLAUDE.local.md` 只有空白 → 不出现；
/// - 规则按 priority 降序（alpha 5、gamma 1），disabled 的 beta 不出现，
///   gamma 的 `budget: 3` 把正文截到 `# Gamma\n\nGam`；
/// - `@docs/style.md` 最后注入，标签是用户写的相对路径。
#[test]
fn workspace_parts_and_text_match_node() {
    let ws = temp_dir("workspace");
    write_file(
        &ws,
        "AGENTS.md",
        "\r\n# Root rules\r\n\r\n- Follow the root.\r\n\r\n@docs/style.md\r\n",
    );
    write_file(&ws, ".meowcode/AGENTS.md", "  Local rule  \n");
    write_file(&ws, "CLAUDE.md", "Claude rule");
    write_file(&ws, "CLAUDE.local.md", "\u{3000}\r\n  ");
    write_file(
        &ws,
        ".meowcode/rules/alpha.md",
        "---\npriority: 5\n---\n# Alpha\n\nAlpha body.\n",
    );
    write_file(
        &ws,
        ".meowcode/rules/beta.md",
        "---\nenabled: false\n---\n# Beta\n\nBeta body.\n",
    );
    write_file(
        &ws,
        ".meowcode/rules/gamma.md",
        "---\npriority: 1\nbudget: 3\n---\n# Gamma\n\nGamma body is long enough to truncate.\n",
    );
    write_file(&ws, "docs/style.md", "\n  Style guide body.  \n");

    let parts = collect_workspace_parts(&ws);
    let labels: Vec<&str> = parts.iter().map(|(label, _)| label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "AGENTS.md",
            ".meowcode/AGENTS.md",
            "CLAUDE.md",
            ".meowcode/rules",
            "@docs/style.md"
        ]
    );
    assert_eq!(
        parts[0].1,
        "# Root rules\r\n\r\n- Follow the root.\r\n\r\n@docs/style.md"
    );
    assert_eq!(parts[1].1, "Local rule");
    assert_eq!(
        parts[3].1,
        "Project rules (follow these unless they conflict with tool approval or safety rules):\n\n### alpha\n# Alpha\n\nAlpha body.\n\n### gamma\n# Gamma\n\nGam\n... [rule truncated]"
    );
    assert_eq!(parts[4].1, "Style guide body.");

    let detail = assemble(InstructionParts {
        workspace_parts: parts,
        ..InstructionParts::default()
    });
    let expected = format!(
        "{}\n\n{}\n\n<!-- source: AGENTS.md -->\n# Root rules\r\n\r\n- Follow the root.\r\n\r\n@docs/style.md\n\n<!-- source: .meowcode/AGENTS.md -->\nLocal rule\n\n<!-- source: CLAUDE.md -->\nClaude rule\n\n<!-- source: .meowcode/rules -->\nProject rules (follow these unless they conflict with tool approval or safety rules):\n\n### alpha\n# Alpha\n\nAlpha body.\n\n### gamma\n# Gamma\n\nGam\n... [rule truncated]\n\n<!-- source: @docs/style.md -->\nStyle guide body.",
        INSTRUCTIONS_PREFIX, INSTRUCTIONS_PRECEDENCE
    );
    assert_eq!(detail.text.as_deref(), Some(expected.as_str()));
    assert_eq!(detail.skill_index, None);
    assert_eq!(detail.skill_count, 0);
}

/// `@path`：同一目标只收一次、最多四条、越界与缺失都跳过、引号剥掉后当标签。
///
/// 期望值来源（Node）：只出现 d0 / dup / d1 / d2 四段；d3 与 missing 因为名额已满被跳过；
/// `@ spaced.md` 不符合 `^@(\S+)\s*$`，不参与（也不占名额）。
#[test]
fn includes_are_deduped_capped_and_escape_checked() {
    let ws = temp_dir("includes");
    for name in ["d0", "d1", "d2", "d3", "d4", "dup"] {
        write_file(&ws, &format!("docs/{name}.md"), &format!("{name} body"));
    }
    write_file(
        &ws,
        "AGENTS.md",
        "@docs/d0.md\n@docs/d0.md\n@\"docs/dup.md\"\n@docs/d1.md\n@docs/d2.md\n@docs/d3.md\n@missing.md\n@ spaced.md\n",
    );

    let detail = assemble(InstructionParts {
        workspace_parts: collect_workspace_parts(&ws),
        ..InstructionParts::default()
    });
    let expected = format!(
        "{}\n\n{}\n\n<!-- source: AGENTS.md -->\n@docs/d0.md\n@docs/d0.md\n@\"docs/dup.md\"\n@docs/d1.md\n@docs/d2.md\n@docs/d3.md\n@missing.md\n@ spaced.md\n\n<!-- source: @docs/d0.md -->\nd0 body\n\n<!-- source: @docs/dup.md -->\ndup body\n\n<!-- source: @docs/d1.md -->\nd1 body\n\n<!-- source: @docs/d2.md -->\nd2 body",
        INSTRUCTIONS_PREFIX, INSTRUCTIONS_PRECEDENCE
    );
    assert_eq!(detail.text.as_deref(), Some(expected.as_str()));
}

/// 引用文件超预算：截到 1200 token 再标 `[included file truncated]`。
#[test]
fn oversized_include_is_truncated() {
    let ws = temp_dir("include-truncated");
    write_file(&ws, "docs/big.md", &"中".repeat(1300));
    write_file(&ws, "AGENTS.md", "@docs/big.md\n");

    let parts = collect_workspace_parts(&ws);
    assert_eq!(parts[1].0, "@docs/big.md");
    assert_eq!(
        parts[1].1,
        format!("{}\n... [included file truncated]", "中".repeat(1200))
    );

    let detail = assemble(InstructionParts {
        workspace_parts: parts,
        ..InstructionParts::default()
    });
    let expected = format!(
        "{}\n\n{}\n\n<!-- source: AGENTS.md -->\n@docs/big.md\n\n<!-- source: @docs/big.md -->\n{}\n... [included file truncated]",
        INSTRUCTIONS_PREFIX,
        INSTRUCTIONS_PRECEDENCE,
        "中".repeat(1200)
    );
    assert_eq!(detail.text.as_deref(), Some(expected.as_str()));
}

/// 项目规则总量超 3000 token：第一条就放不下时只留省略标记（Node 是先判后 push）。
#[test]
fn rules_are_dropped_when_the_total_budget_is_used_up() {
    let ws = temp_dir("rules-budget");
    write_file(
        &ws,
        ".meowcode/rules/big.md",
        &format!("---\nbudget: 4000\n---\n{}", "中".repeat(3100)),
    );
    write_file(&ws, ".meowcode/rules/small.md", "# Small\n\nsmall body");

    let detail = assemble(InstructionParts {
        workspace_parts: collect_workspace_parts(&ws),
        ..InstructionParts::default()
    });
    let expected = format!(
        "{}\n\n{}\n\n<!-- source: .meowcode/rules -->\nProject rules (follow these unless they conflict with tool approval or safety rules):\n\n... [more project rules omitted to fit the context budget]",
        INSTRUCTIONS_PREFIX, INSTRUCTIONS_PRECEDENCE
    );
    assert_eq!(detail.text.as_deref(), Some(expected.as_str()));
}

/// 祖先目录：内层靠后出现（外 → 内 → 工作区），`collect_ancestors` 自身是「近 → 远」。
#[test]
fn ancestors_merge_outer_to_inner() {
    let base = temp_dir("ancestors");
    let ws = base.join("L1/L2/L3/L4/L5/ws");
    fs::create_dir_all(&ws).unwrap();
    write_file(&ws, "AGENTS.md", "WORKSPACE RULE");
    let mut levels: Vec<PathBuf> = Vec::new();
    let mut current = base.clone();
    for name in ["L1", "L2", "L3", "L4", "L5"] {
        current = current.join(name);
        levels.push(current.clone());
        write_file(&current, "AGENTS.md", &format!("RULE {}", name));
    }

    let ancestors = collect_ancestors(&ws);
    assert_eq!(ancestors.len(), 5);
    // 最近的在最前：L5 → L1
    for (index, part) in ancestors.iter().enumerate() {
        let level = 5 - index;
        assert!(
            part.starts_with(&format!(
                "<!-- from: {} -->\nRULE L{level}",
                levels[level - 1].display()
            )),
            "第 {index} 段应是 L{level}：{part}"
        );
    }

    let detail = assemble(InstructionParts {
        workspace_parts: collect_workspace_parts(&ws),
        ancestors,
        ..InstructionParts::default()
    });
    let expected = format!(
        "{}\n\n{}\n\n<!-- from: {} -->\nRULE L1\n\n<!-- from: {} -->\nRULE L2\n\n<!-- from: {} -->\nRULE L3\n\n<!-- from: {} -->\nRULE L4\n\n<!-- from: {} -->\nRULE L5\n\n<!-- source: AGENTS.md -->\nWORKSPACE RULE",
        INSTRUCTIONS_PREFIX,
        INSTRUCTIONS_PRECEDENCE,
        levels[0].display(),
        levels[1].display(),
        levels[2].display(),
        levels[3].display(),
        levels[4].display()
    );
    assert_eq!(detail.text.as_deref(), Some(expected.as_str()));
}

/// 单层祖先超 1000 token：各自截断，但不会被丢掉。
#[test]
fn oversized_ancestor_is_truncated_per_level() {
    let base = temp_dir("ancestor-truncated");
    let ws = base.join("L2/ws");
    fs::create_dir_all(&ws).unwrap();
    write_file(&ws, "AGENTS.md", "WORKSPACE");
    let level = base.join("L2");
    write_file(&level, "AGENTS.md", &"中".repeat(1200));

    let detail = assemble(InstructionParts {
        workspace_parts: collect_workspace_parts(&ws),
        ancestors: collect_ancestors(&ws),
        ..InstructionParts::default()
    });
    let expected = format!(
        "{}\n\n{}\n\n<!-- from: {} -->\n{}\n... [AGENTS.md truncated]\n\n<!-- source: AGENTS.md -->\nWORKSPACE",
        INSTRUCTIONS_PREFIX,
        INSTRUCTIONS_PRECEDENCE,
        level.display(),
        "中".repeat(1000)
    );
    assert_eq!(detail.text.as_deref(), Some(expected.as_str()));
}

/// 总预算吃紧时从最外层开始丢：5 层各 900 token，L1（最远）放不下。
#[test]
fn outermost_ancestors_are_dropped_first() {
    let base = temp_dir("ancestor-budget");
    let ws = base.join("L1/L2/L3/L4/L5/ws");
    fs::create_dir_all(&ws).unwrap();
    write_file(&ws, "AGENTS.md", &"中".repeat(200));
    let mut levels: Vec<PathBuf> = Vec::new();
    let mut current = base.clone();
    for name in ["L1", "L2", "L3", "L4", "L5"] {
        current = current.join(name);
        levels.push(current.clone());
        write_file(&current, "AGENTS.md", &"中".repeat(900));
    }

    let detail = assemble(InstructionParts {
        workspace_parts: collect_workspace_parts(&ws),
        ancestors: collect_ancestors(&ws),
        ..InstructionParts::default()
    });
    let text = detail.text.unwrap();
    assert!(!text.contains("[AGENTS.md truncated]"));
    assert!(!text.contains(&format!("{} -->", levels[0].display())));
    for (index, dir) in levels.iter().enumerate().skip(1) {
        assert!(
            text.contains(&format!("<!-- from: {} -->", dir.display())),
            "L{} 应当保留",
            index + 1
        );
    }
    // 保留的层仍按外 → 内排列
    let l2 = text
        .find(&format!("<!-- from: {} -->", levels[1].display()))
        .unwrap();
    let l5 = text
        .find(&format!("<!-- from: {} -->", levels[4].display()))
        .unwrap();
    assert!(l2 < l5);
}

/// 工作区正文超 4000 token：头部截断 + `[AGENTS.md truncated]`。
#[test]
fn instructions_are_truncated_to_the_token_budget() {
    let ws = temp_dir("truncated");
    write_file(&ws, "AGENTS.md", &"中".repeat(4100));

    let detail = assemble(InstructionParts {
        workspace_parts: collect_workspace_parts(&ws),
        ..InstructionParts::default()
    });
    let expected = format!(
        "{}\n\n{}\n\n<!-- source: AGENTS.md -->\n{}\n... [AGENTS.md truncated]",
        INSTRUCTIONS_PREFIX,
        INSTRUCTIONS_PRECEDENCE,
        "中".repeat(3993)
    );
    assert_eq!(detail.text.as_deref(), Some(expected.as_str()));
}

/// 记忆段在预算之外：正文截断之后才追加，且只有记忆时不再加 PREFIX / PRECEDENCE。
#[test]
fn memory_is_appended_outside_the_budget() {
    let detail = assemble(InstructionParts {
        workspace_parts: vec![("AGENTS.md".to_owned(), "A".to_owned())],
        memory: Some("## Memory\n\npersisted".to_owned()),
        ..InstructionParts::default()
    });
    assert_eq!(
        detail.text.as_deref(),
        Some(
            format!(
                "{}\n\n{}\n\n<!-- source: AGENTS.md -->\nA\n\n## Memory\n\npersisted",
                INSTRUCTIONS_PREFIX, INSTRUCTIONS_PRECEDENCE
            )
            .as_str()
        )
    );

    let detail = assemble(InstructionParts {
        workspace_parts: vec![("AGENTS.md".to_owned(), "中".repeat(4100))],
        memory: Some("## Memory\n\npersisted".to_owned()),
        ..InstructionParts::default()
    });
    let text = detail.text.unwrap();
    assert!(text.contains("[AGENTS.md truncated]"));
    assert!(text.ends_with("\n\n## Memory\n\npersisted"));

    let detail = assemble(InstructionParts {
        memory: Some("## Memory\n\npersisted".to_owned()),
        skill_count: 3,
        ..InstructionParts::default()
    });
    assert_eq!(detail.text.as_deref(), Some("## Memory\n\npersisted"));
    assert_eq!(detail.skill_count, 3);

    // 空记忆串在 JS 里是 falsy：只有它时返回原串，有正文时不追加空段
    let detail = assemble(InstructionParts {
        workspace_parts: vec![("AGENTS.md".to_owned(), "A".to_owned())],
        memory: Some(String::new()),
        ..InstructionParts::default()
    });
    assert_eq!(
        detail.text.as_deref(),
        Some(
            format!(
                "{}\n\n{}\n\n<!-- source: AGENTS.md -->\nA",
                INSTRUCTIONS_PREFIX, INSTRUCTIONS_PRECEDENCE
            )
            .as_str()
        )
    );
    assert_eq!(assemble(InstructionParts::default()).text, None);
}

/// 技能索引：先于祖先并入（有预算、会被截断），并带 `skills index (n)` 标签。
#[test]
fn skill_index_is_labelled_and_ordered_before_ancestors() {
    let detail = assemble(InstructionParts {
        workspace_parts: vec![("AGENTS.md".to_owned(), "A".to_owned())],
        ancestors: vec!["<!-- from: /outer -->\nOUTER".to_owned()],
        skill_index: Some("SKILL IDX".to_owned()),
        skill_count: 3,
        memory: None,
    });
    let expected = format!(
        "{}\n\n{}\n\n<!-- from: /outer -->\nOUTER\n\n<!-- source: AGENTS.md -->\nA\n\n<!-- source: skills index (3) -->\nSKILL IDX",
        INSTRUCTIONS_PREFIX, INSTRUCTIONS_PRECEDENCE
    );
    assert_eq!(detail.text.as_deref(), Some(expected.as_str()));
    assert_eq!(detail.skill_index.as_deref(), Some("SKILL IDX"));
    assert_eq!(detail.skill_count, 3);

    // 只有技能索引也算有内容，仍要包 PREFIX / PRECEDENCE
    let detail = assemble(InstructionParts {
        skill_index: Some("ONLY".to_owned()),
        skill_count: 1,
        ..InstructionParts::default()
    });
    assert_eq!(
        detail.text.as_deref(),
        Some(
            format!(
                "{}\n\n{}\n\n<!-- source: skills index (1) -->\nONLY",
                INSTRUCTIONS_PREFIX, INSTRUCTIONS_PRECEDENCE
            )
            .as_str()
        )
    );

    // 空串是 falsy：不占一段
    let detail = assemble(InstructionParts {
        workspace_parts: vec![("AGENTS.md".to_owned(), "A".to_owned())],
        skill_index: Some(String::new()),
        skill_count: 0,
        ..InstructionParts::default()
    });
    // 注意：INSTRUCTIONS_PREFIX / PRECEDENCE 本身就提到 "skills index"，这里断言的是
    // 没有那一段 `<!-- source: skills index (n) -->`。
    let text = detail.text.unwrap();
    assert!(!text.contains("<!-- source: skills index"), "{text}");
}

/// 设置页开关在读盘之前过滤候选（也过滤 AGENTS.md / CLAUDE.md 自己的 `@path` 引用）。
///
/// 期望值来源（Node）：`includeAgentsMd: false` 时只剩 CLAUDE 两条与 CLAUDE 的引用；
/// 反过来只剩 AGENTS 两条与它的引用；两个都关则没有任何片段。
#[test]
fn flag_switches_filter_candidates_before_reading() {
    let ws = temp_dir("flags");
    write_file(&ws, "AGENTS.md", "@docs/from-agents.md\n");
    write_file(&ws, ".meowcode/AGENTS.md", "MEOW AGENTS");
    write_file(&ws, "CLAUDE.md", "@docs/from-claude.md\n");
    write_file(&ws, "CLAUDE.local.md", "LOCAL CLAUDE");
    write_file(&ws, "docs/from-agents.md", "AGENTS INCLUDE");
    write_file(&ws, "docs/from-claude.md", "CLAUDE INCLUDE");

    let labels = |parts: &[(String, String)]| {
        parts
            .iter()
            .map(|(label, _)| label.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        labels(&collect_workspace_parts_with(&ws, false, true)),
        ["CLAUDE.md", "CLAUDE.local.md", "@docs/from-claude.md"]
    );
    assert_eq!(
        labels(&collect_workspace_parts_with(&ws, true, false)),
        ["AGENTS.md", ".meowcode/AGENTS.md", "@docs/from-agents.md"]
    );
    assert!(collect_workspace_parts_with(&ws, false, false).is_empty());
}

/// 只有祖先没有工作区文件：正文以祖先片段开头（Node 拼接后带两个换行）。
#[test]
fn ancestor_only_text_matches_node() {
    let base = temp_dir("ancestor-only");
    let ws = base.join("ws");
    fs::create_dir_all(&ws).unwrap();
    write_file(&base, "AGENTS.md", "ONLY ANCESTOR");

    let detail = assemble(InstructionParts {
        workspace_parts: collect_workspace_parts(&ws),
        ancestors: collect_ancestors(&ws),
        ..InstructionParts::default()
    });
    let expected = format!(
        "{}\n\n{}\n\n<!-- from: {} -->\nONLY ANCESTOR\n\n",
        INSTRUCTIONS_PREFIX,
        INSTRUCTIONS_PRECEDENCE,
        base.display()
    );
    assert_eq!(detail.text.as_deref(), Some(expected.as_str()));
}

/// 指令源指纹：六项、缺失写 `-`、Windows 用 `\` 分隔、mtime 按 JS 的 `String(number)`。
#[test]
fn source_signature_covers_the_six_targets() {
    let ws = temp_dir("signature");
    write_file(&ws, "AGENTS.md", "12345");
    write_file(&ws, "CLAUDE.local.md", "local");
    write_file(&ws, ".meowcode/rules/a.md", "x");
    write_file(&ws, ".meowcode/skills/demo/SKILL.md", "# demo");
    set_modified(&ws.join("AGENTS.md"), 1_700_000_000);
    set_modified(&ws.join("CLAUDE.local.md"), 1_700_000_456);
    set_modified(&ws.join(".meowcode").join("rules"), 1_700_000_123);
    set_modified(&ws.join(".meowcode").join("skills"), 1_700_000_789);

    let sep = std::path::MAIN_SEPARATOR;
    let expected = format!(
        "AGENTS.md:1700000000000:5|CLAUDE.md:-|CLAUDE.local.md:1700000456000:5|.meowcode{sep}AGENTS.md:-|.meowcode{sep}rules:1700000123000:0|.meowcode{sep}skills:1700000789000:0"
    );
    assert_eq!(source_signature(&ws), expected);
}

/// `.meowcode` / `docs` 被 junction 到工作区外：候选文件与 `@path` 引用都必须拒绝。
#[test]
fn junctions_outside_the_workspace_are_ignored() {
    let ws = temp_dir("junction");
    let outside = temp_dir("junction-outside");
    write_file(&outside, "AGENTS.md", "OUTSIDE RULE");
    write_file(&outside, "leak.md", "OUTSIDE SECRET");
    fs::create_dir_all(ws.join(".meowcode")).unwrap();

    let meowcode_link = ws.join(".meowcode");
    fs::remove_dir_all(&meowcode_link).unwrap();
    if !make_directory_link(&outside, &meowcode_link) {
        eprintln!("本机建不了目录链接，跳过这条断言");
        return;
    }
    let docs_link = ws.join("docs");
    if !make_directory_link(&outside, &docs_link) {
        eprintln!("本机建不了目录链接，跳过这条断言");
        return;
    }
    write_file(&ws, "AGENTS.md", "@docs/leak.md\n");

    let parts = collect_workspace_parts(&ws);
    // .meowcode/AGENTS.md 越界 → 跳过；@ 引用同样不能把工作区外读进来
    assert_eq!(
        parts
            .iter()
            .map(|(label, _)| label.as_str())
            .collect::<Vec<_>>(),
        ["AGENTS.md"]
    );
    let detail = assemble(InstructionParts {
        workspace_parts: parts,
        ..InstructionParts::default()
    });
    let text = detail.text.unwrap();
    assert!(!text.contains("OUTSIDE"));
    assert!(!text.contains("[included file truncated]"));
}

/// Windows 上建 junction（`mklink /J`），其它平台建目录符号链接。
fn make_directory_link(target: &Path, link: &Path) -> bool {
    #[cfg(windows)]
    let linked = {
        std::process::Command::new("cmd.exe")
            .args(["/d", "/s", "/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .map(|output| output.status.success())
            .unwrap_or(false)
    };
    #[cfg(not(windows))]
    let linked = std::os::unix::fs::symlink(target, link).is_ok();
    linked
}
