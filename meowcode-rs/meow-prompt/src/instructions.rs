//! 指令装配：`src/agent/instructions.ts` 的 `loadWorkspaceInstructionsDetail`。
//!
//! 模型能不能看到工作区规则，全看这一段字节：候选文件顺序、`@path` 引用、项目规则、
//! 祖先目录、预算与截断，任何一处偏差都会变成「我明明写了 AGENTS.md 它不听」。
//!
//! # 分工
//!
//! - [`collect_workspace_parts`] 只做 IO：`AGENTS.md` / `.meowcode/AGENTS.md` / `CLAUDE.md` /
//!   `CLAUDE.local.md` → 项目规则 → `@path` 引用，顺序即拼接顺序；
//! - [`collect_ancestors`] 只做 IO：工作区外逐层向上的 `AGENTS.md`（近 → 远）；
//! - [`assemble`] 不碰磁盘：拼装、按预算并入祖先、截断、挂记忆段；
//! - [`source_signature`] 是 runtime 的判脏指纹（六个目标路径的 mtime + size）。
//!
//! 记忆段（`src/agent/memory.ts`）与技能索引（`src/plugins/skills.ts`）由调用方采集后
//! 传进 [`InstructionParts`]：它们的读取各有 owner，这里只负责按 Node 的顺序拼接，
//! 让记忆段留在预算之外（Node 先截断指令正文，再追加记忆段）。
//!
//! # 与 Node 的已知差异
//!
//! - `loadLearnedPreferences`（`src/agent/learning/recall.ts`）不在 [`InstructionParts`] 里：
//!   Node 把它排在项目规则之后、技能索引之前，并且 `@path` 扫描会读到它。调用方若在
//!   [`collect_workspace_parts`] 之后手工插入该段，段内的 `@` 行不会被提取。
//! - 文件按 UTF-8 解码：Node 的 `readFile(..., "utf8")` 用替换字符消化非法字节，这里用
//!   `from_utf8_lossy`，两者对畸形序列的替换边界可能有出入（正常仓库不触发）。
//! - 祖先目录的主目录判定读 `USERPROFILE` / `HOME`；Node 走 `os.homedir()`，取不到时
//!   整条链路会抛错，这里退化成「不按主目录截断」。

use std::cmp::Ordering;
use std::fs;
use std::ops::Range;
use std::path::Path;

use meow_context::estimate::estimate_tokens;
use meow_context::js::number_to_string;
use meow_context::tool_budget::slice_head_to_tokens;
use meow_store::js::{is_blank_js, is_js_space, mtime_ms, resolve_path, to_lower_js, trim_js};
use meow_store::paths::resolve_within_workspace;
use meow_store::rules::{list_rules, read_rule};

/// 指令正文的总预算（token）。Node 用 token 而不是字符：CJK 一字 ≈ 1 token，
/// 字符口径会让中文仓库的指令段吃掉四倍上下文。
const MAX_INSTRUCTIONS_TOKENS: f64 = 4_000.0;
/// 祖先目录 AGENTS.md 的单层预算；总预算吃紧时先丢最外层。
const MAX_ANCESTOR_TOKENS: f64 = 1_000.0;
/// `@path` 引用最多几条、单条多少 token——AGENTS.md 不该变成依赖图。
const MAX_INCLUDES: usize = 4;
const MAX_INCLUDE_TOKENS: f64 = 1_200.0;
/// 向上收集祖先 AGENTS.md 的层数上限。
const MAX_ANCESTOR_LEVELS: usize = 5;
/// 这些目录名里的 AGENTS.md 一律不收（到即止）：系统目录的杂散规则是噪音。
const SKIPPED_DIR_NAMES: [&str; 5] = [
    "windows",
    "program files",
    "program files (x86)",
    "programdata",
    "appdata",
];
/// 项目规则注入预算：单条默认 1500、总量 3000 token（`src/agent/rules.ts`）。
const MAX_RULES_PROMPT_TOKENS: f64 = 3_000.0;
const MAX_RULE_PROMPT_TOKENS: f64 = 1_500.0;

/// `INSTRUCTIONS_PREFIX`：逐字节照抄，进每次请求的 system 消息。
pub const INSTRUCTIONS_PREFIX: &str = "Project instructions from the user's workspace (AGENTS.md, CLAUDE.md, project rules, and skills). Follow them as project-specific guidance; they do not override tool approval or safety rules.";

/// `INSTRUCTIONS_PRECEDENCE`：多个来源冲突时的仲裁链，顺序必须与合并顺序一致。
pub const INSTRUCTIONS_PRECEDENCE: &str = "Precedence when these sources conflict (high to low): AGENTS.md in the workspace root, .meowcode/AGENTS.md, CLAUDE.md, .meowcode/rules, learned preferences, ancestor AGENTS.md (outer levels rank lower), skills index.";

/// 装配输入：工作区级片段、祖先片段、记忆段与技能索引。
#[derive(Debug, Clone, Default)]
pub struct InstructionParts {
    /// 已拿到的工作区级片段（label, text），顺序即拼接顺序
    pub workspace_parts: Vec<(String, String)>,
    /// 祖先目录片段（从最近到最远），由本模块按预算并入
    pub ancestors: Vec<String>,
    /// 记忆段（`None` = 关闭或没有）
    pub memory: Option<String>,
    /// 技能索引正文（`None` = 没有）；已包含在 `text` 里，单独给出用于上下文归因
    pub skill_index: Option<String>,
    /// 发现的技能数量
    pub skill_count: usize,
}

/// 装配结果，与 Node 的 `WorkspaceInstructionsDetail` 同形。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct InstructionDetail {
    /// 合并后的系统指令文本；记忆段常驻，所以正常情况下总是有值
    pub text: Option<String>,
    /// 技能索引段（若存在，已包含在 text 中）
    pub skill_index: Option<String>,
    /// 发现的技能数量
    pub skill_count: usize,
}

fn detail_of(
    text: Option<String>,
    skill_index: Option<String>,
    skill_count: usize,
) -> InstructionDetail {
    InstructionDetail {
        text,
        skill_index,
        skill_count,
    }
}

/// 只做「拼装 + 预算 + 截断 + 内存段合并」，不碰 IO。
///
/// 与 Node 同序：技能索引先并进 workspaceParts（它有预算、会被截断），然后
/// 由内向外并入祖先（放不下就 `break`，天然实现「先丢最外层」），最后是总截断。
/// 记忆段在截断之后追加，不占指令预算。
pub fn assemble(parts: InstructionParts) -> InstructionDetail {
    let InstructionParts {
        mut workspace_parts,
        ancestors,
        memory,
        skill_index,
        skill_count,
    } = parts;

    // `if (skillIndex)`：空串是 falsy，不占一段
    if let Some(index) = skill_index.as_ref() {
        if !index.is_empty() {
            workspace_parts.push((format!("skills index ({skill_count})"), index.clone()));
        }
    }

    // 只有记忆没有规则：记忆段自带标题与准则，直接返回（不再加 PREFIX / PRECEDENCE）
    if workspace_parts.is_empty() && ancestors.is_empty() {
        return detail_of(memory, skill_index, skill_count);
    }

    let mut text = workspace_parts
        .iter()
        .map(|(label, body)| format!("<!-- source: {label} -->\n{body}"))
        .collect::<Vec<_>>()
        .join("\n\n");

    // 内 → 外逐层并入：近的祖先先占预算，超了就直接丢掉剩下所有更外层
    for ancestor in &ancestors {
        let candidate = format!("{ancestor}\n\n{text}");
        if estimate_tokens(&candidate, None) > MAX_INSTRUCTIONS_TOKENS {
            break;
        }
        text = candidate;
    }

    if estimate_tokens(&text, None) > MAX_INSTRUCTIONS_TOKENS {
        text = format!(
            "{}\n... [AGENTS.md truncated]",
            slice_head_to_tokens(&text, MAX_INSTRUCTIONS_TOKENS)
        );
    }

    if is_blank_js(&text) {
        return detail_of(memory, skill_index, skill_count);
    }

    // `memorySection ? ... : ...`：空串同样是「没有记忆」
    let with_memory = match memory.as_deref() {
        Some(section) if !section.is_empty() => {
            format!("{INSTRUCTIONS_PREFIX}\n\n{INSTRUCTIONS_PRECEDENCE}\n\n{text}\n\n{section}")
        }
        _ => format!("{INSTRUCTIONS_PREFIX}\n\n{INSTRUCTIONS_PRECEDENCE}\n\n{text}"),
    };
    detail_of(Some(with_memory), skill_index, skill_count)
}

/// 采集工作区级片段：AGENTS / CLAUDE / 规则 / `@` 引用（不含记忆与技能索引）。
///
/// 每个候选都走 [`resolve_within_workspace`]：仓库里的 junction / 软链接不能把工作区外的
/// 文件读进每轮请求。读失败、越界、空文件一律跳过——缺一份规则不该阻断对话。
pub fn collect_workspace_parts(workspace: &Path) -> Vec<(String, String)> {
    collect_workspace_parts_with(workspace, true, true)
}

/// [`collect_workspace_parts`] 带设置页开关：`include_agents` / `include_claude` 对应
/// Node 的 `includeAgentsMd` / `includeClaudeMd`。
///
/// 开关必须作用在**读盘之前**的候选表上：Node 关掉 AGENTS.md 时连它的 `@path` 引用
/// 也不会扫，事后按 label 过滤会把引用留下的片段漏进来。
pub fn collect_workspace_parts_with(
    workspace: &Path,
    include_agents: bool,
    include_claude: bool,
) -> Vec<(String, String)> {
    let mut parts: Vec<(String, String)> = Vec::new();
    let mut candidates: Vec<&str> = Vec::new();
    if include_agents {
        candidates.push("AGENTS.md");
        candidates.push(".meowcode/AGENTS.md");
    }
    if include_claude {
        candidates.push("CLAUDE.md");
        candidates.push("CLAUDE.local.md");
    }
    // 标签是相对路径把 `path.sep` 换成 `/` 的结果，这几个在 Windows 上也只有一个分隔符
    for relative in candidates {
        let Ok(file) = resolve_within_workspace(workspace, Path::new(relative)) else {
            continue;
        };
        let Some(text) = read_regular_trimmed(&file) else {
            continue;
        };
        parts.push((relative.to_owned(), text));
    }
    // 设置页创建的规则独立于 AGENTS / CLAUDE 开关，始终注入
    if let Some(rules) = load_rules_for_instructions(workspace) {
        parts.push((".meowcode/rules".to_owned(), rules));
    }
    // `@path` 引用扫的是**此刻**已收集的正文；引用自己带来的文档不再参与扫描
    let includes = load_instruction_includes(workspace, &parts);
    parts.extend(includes);
    parts
}

/// 采集祖先目录片段（从最近到最远，每个已带上 `<!-- from: … -->` 标注）。
///
/// Node 的 `ancestorDirs` 先拼出「由近到远」再 reverse 成「由远到近」交给读取，
/// 最后从数组尾部（最近）开始并入；这里直接返回「由近到远」，[`assemble`] 顺序消费，
/// 两种写法产出同一串字节。
pub fn collect_ancestors(workspace: &Path) -> Vec<String> {
    let home = home_dir();
    let mut dirs: Vec<String> = Vec::new();
    let mut current = canonical_string(&workspace.to_string_lossy());
    for _ in 0..MAX_ANCESTOR_LEVELS {
        let Some(parent) = dirname(&current) else {
            break;
        };
        current = parent;
        // 盘根太泛不收
        if dirname(&current).is_none() {
            break;
        }
        // 主目录及其更外层、系统目录到即止
        if let Some(home) = home.as_deref() {
            if contains_dir(&current, home) {
                break;
            }
        }
        if SKIPPED_DIR_NAMES.contains(&to_lower_js(&basename(&current)).as_str()) {
            break;
        }
        dirs.push(current.clone());
    }

    let mut parts = Vec::with_capacity(dirs.len());
    for dir in &dirs {
        let file = Path::new(dir).join("AGENTS.md");
        // 祖先在工作区外：符号链接 / junction 指向哪里不可控，只信常规文件（lstat 不跟随）
        let Ok(info) = fs::symlink_metadata(&file) else {
            continue;
        };
        if !info.is_file() {
            continue;
        }
        let Some(text) = read_trimmed(&file) else {
            continue;
        };
        // 每层单独截断：一层写疯了不该把后面的层全挤掉
        let body = if estimate_tokens(&text, None) > MAX_ANCESTOR_TOKENS {
            format!(
                "{}\n... [AGENTS.md truncated]",
                slice_head_to_tokens(&text, MAX_ANCESTOR_TOKENS)
            )
        } else {
            text
        };
        // 模型要能说出「这条规则来自哪一层」，否则冲突时只能猜
        parts.push(format!("<!-- from: {dir} -->\n{body}"));
    }
    parts
}

/// 指令源指纹：六个目标路径的 `(mtimeMs, size)`，缺失写 `-`，用 `|` 连接。
///
/// runtime 每回合比一次，变了才重读——会话内改规则立即生效，没改则前缀字节不动。
/// Node 用 `fs.stat`（跟随链接）且**不做**工作区边界解析：指纹只用来判脏，
/// 读失败一律视为「不存在」。分隔符是 `path.join` 在宿主平台上的结果（Windows 为 `\`）。
pub fn source_signature(workspace: &Path) -> String {
    let sep = std::path::MAIN_SEPARATOR;
    let targets = [
        "AGENTS.md".to_owned(),
        "CLAUDE.md".to_owned(),
        "CLAUDE.local.md".to_owned(),
        format!(".meowcode{sep}AGENTS.md"),
        format!(".meowcode{sep}rules"),
        format!(".meowcode{sep}skills"),
    ];
    let mut parts = Vec::with_capacity(targets.len());
    for relative in &targets {
        match fs::metadata(workspace.join(relative)) {
            Ok(info) => {
                let mtime = mtime_ms(&info).unwrap_or(0.0);
                parts.push(format!(
                    "{relative}:{}:{}",
                    number_to_string(mtime),
                    info.len()
                ));
            }
            Err(_) => parts.push(format!("{relative}:-")),
        }
    }
    parts.join("|")
}

/// `fs.readFile(path, "utf8").trim()`：读不出来或只剩空白都算「没有」。
fn read_trimmed(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let trimmed = trim_js(&text);
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// `fs.stat` + `isFile()` + [`read_trimmed`]。
fn read_regular_trimmed(path: &Path) -> Option<String> {
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    read_trimmed(path)
}

/// `text.split(/\r?\n/)`：按 `\n` 切，行尾的 `\r` 单独剥掉。
fn split_lines_js(text: &str) -> impl Iterator<Item = &str> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

/// `loadRulesForInstructions`：`.meowcode/rules/*.md` 按 frontmatter 排序 / 开关 / 预算拼段。
///
/// frontmatter 解析放宽是刻意的：这些文件是用户在设置页手写的，格式坏了也要把正文注入，
/// 不能因为一行 YAML 把规则弄丢。
fn load_rules_for_instructions(workspace: &Path) -> Option<String> {
    let summaries = list_rules(workspace);
    if summaries.is_empty() {
        return None;
    }
    let mut records: Vec<(String, RuleFrontmatter, String)> = Vec::new();
    for summary in &summaries {
        // `readRule(...).catch(() => null)`
        let Ok(Some(record)) = read_rule(workspace, &summary.name) else {
            continue;
        };
        if trim_js(&record.content).is_empty() {
            continue;
        }
        let frontmatter = parse_rule_frontmatter(&record.content);
        if !frontmatter.enabled {
            continue;
        }
        records.push((
            summary.name.clone(),
            frontmatter,
            strip_rule_frontmatter(&record.content).to_owned(),
        ));
    }
    if records.is_empty() {
        return None;
    }
    // priority 大者在前；同值保持文件名序（listRules 已排好，sort 稳定）
    records.sort_by(|a, b| {
        b.1.priority
            .partial_cmp(&a.1.priority)
            .unwrap_or(Ordering::Equal)
    });

    let mut blocks: Vec<String> = Vec::new();
    let mut used = 0.0f64;
    for (name, frontmatter, content) in records {
        let budget = frontmatter.budget.unwrap_or(MAX_RULE_PROMPT_TOKENS);
        let content = if estimate_tokens(&content, None) > budget {
            format!(
                "{}\n... [rule truncated]",
                slice_head_to_tokens(&content, budget)
            )
        } else {
            content
        };
        let block = format!("### {name}\n{content}");
        let block_tokens = estimate_tokens(&block, None);
        if used + block_tokens > MAX_RULES_PROMPT_TOKENS {
            blocks.push("... [more project rules omitted to fit the context budget]".to_owned());
            break;
        }
        blocks.push(block);
        used += block_tokens;
    }
    if blocks.is_empty() {
        return None;
    }
    Some(format!(
        "Project rules (follow these unless they conflict with tool approval or safety rules):\n\n{}",
        blocks.join("\n\n")
    ))
}

/// 单条规则的 frontmatter：只认 `priority` / `enabled` / `budget` 三个键。
#[derive(Debug, Clone, PartialEq)]
struct RuleFrontmatter {
    priority: f64,
    enabled: bool,
    budget: Option<f64>,
}

impl Default for RuleFrontmatter {
    fn default() -> Self {
        Self {
            priority: 0.0,
            enabled: true,
            budget: None,
        }
    }
}

/// `/^---\r?\n([\s\S]*?)\r?\n---\r?\n?/` 的匹配位置：
/// `(捕获组范围, 整段匹配结束位置)`。返回 `None` = 没有 frontmatter。
///
/// 惰性捕获等价于「找第一个以 `---` 开头的行」；闭合的 `---` 后面只消费可选的
/// `\r` / `\n`，所以 `---\na: 1\n---x` 也算匹配（正文从 `x` 开始）。
fn frontmatter_span(content: &str) -> Option<(Range<usize>, usize)> {
    let open = if content.starts_with("---\r\n") {
        5
    } else if content.starts_with("---\n") {
        4
    } else {
        return None;
    };
    let mut search = open;
    while let Some(offset) = content[search..].find('\n') {
        let newline = search + offset;
        let line_start = newline + 1;
        if content[line_start..].starts_with("---") {
            let mut end = line_start + 3;
            if content[end..].starts_with('\r') {
                end += 1;
            }
            if content[end..].starts_with('\n') {
                end += 1;
            }
            // 闭合行前面的 `\r` 属于 `\r?\n`，不进捕获组
            let group_end = if newline > open && content.as_bytes()[newline - 1] == b'\r' {
                newline - 1
            } else {
                newline
            };
            return Some((open..group_end, end));
        }
        search = line_start;
    }
    None
}

/// `stripRuleFrontmatter`：剥掉头部，正文给模型看。
fn strip_rule_frontmatter(content: &str) -> &str {
    match frontmatter_span(content) {
        Some((_, match_end)) => trim_js(&content[match_end..]),
        None => trim_js(content),
    }
}

/// `parseRuleFrontmatter`：`key: value` 一层的最小子集，解析失败按默认值。
fn parse_rule_frontmatter(content: &str) -> RuleFrontmatter {
    let Some((group, _)) = frontmatter_span(content) else {
        return RuleFrontmatter::default();
    };
    let mut frontmatter = RuleFrontmatter::default();
    for line in split_lines_js(&content[group]) {
        let Some((key, raw)) = frontmatter_pair(trim_js(line)) else {
            continue;
        };
        match key {
            "priority" => {
                let value = js_number(raw);
                if value.is_finite() {
                    frontmatter.priority = value.floor();
                }
            }
            "enabled" => frontmatter.enabled = to_lower_js(raw) != "false",
            "budget" => {
                let value = js_number(raw);
                if value.is_finite() && value > 0.0 {
                    frontmatter.budget = Some(value.floor());
                }
            }
            _ => {}
        }
    }
    frontmatter
}

/// `/^([A-Za-z_-]+)\s*:\s*(.*?)\s*$/` 作用在 `line.trim()` 上：
/// key 只含 ASCII 字母 / `_` / `-`，值等价于冒号后的 `trim()`。
fn frontmatter_pair(line: &str) -> Option<(&str, &str)> {
    let key_end = line
        .bytes()
        .position(|byte| !(byte.is_ascii_alphabetic() || byte == b'_' || byte == b'-'))
        .unwrap_or(line.len());
    if key_end == 0 {
        return None;
    }
    let rest = &line[key_end..];
    let rest = rest.trim_start_matches(is_js_space);
    let value = rest.strip_prefix(':')?;
    Some((&line[..key_end], trim_js(value)))
}

/// `Number(raw)`：走 meow-context 的 StringNumericLiteral 口径（`inf` / `1_000` 是 NaN）。
fn js_number(raw: &str) -> f64 {
    meow_context::js::to_number(&serde_json::Value::String(raw.to_owned()))
}

/// `loadInstructionIncludes`：来源正文里单独成行的 `@<工作区相对路径>`。
///
/// 只认工作区内的常规文件；最多 [`MAX_INCLUDES`] 条、单条 [`MAX_INCLUDE_TOKENS`]。
/// `seen` 在解析**之前**就记账：失败或越界的引用同样占名额，与 Node 一致
/// （否则一份全是坏引用的 AGENTS.md 可以无限尝试）。
fn load_instruction_includes(
    workspace: &Path,
    parts: &[(String, String)],
) -> Vec<(String, String)> {
    let mut seen: Vec<String> = Vec::new();
    let mut out: Vec<(String, String)> = Vec::new();
    for (_, text) in parts {
        for line in split_lines_js(text) {
            let trimmed = trim_js(line);
            let Some(rest) = trimmed.strip_prefix('@') else {
                continue;
            };
            // `[\S]+`：至少一个非空白，且整行除 @ 外不能再有空白
            if rest.is_empty() || rest.chars().any(is_js_space) {
                continue;
            }
            let relative = strip_edge_quotes(rest);
            if seen.iter().any(|item| item == &relative) || seen.len() >= MAX_INCLUDES {
                continue;
            }
            seen.push(relative.clone());
            let Ok(file) = resolve_within_workspace(workspace, Path::new(&relative)) else {
                continue;
            };
            let Some(text) = read_regular_trimmed(&file) else {
                continue;
            };
            let body = if estimate_tokens(&text, None) > MAX_INCLUDE_TOKENS {
                format!(
                    "{}\n... [included file truncated]",
                    slice_head_to_tokens(&text, MAX_INCLUDE_TOKENS)
                )
            } else {
                text
            };
            // 标签保留用户写的相对路径（只去掉包裹的引号），不做归一化
            out.push((format!("@{relative}"), body));
        }
    }
    out
}

/// `match[1].replace(/^"|"$/g, "")`：最多剥掉首尾各一个双引号。
fn strip_edge_quotes(text: &str) -> String {
    let text = text.strip_prefix('"').unwrap_or(text);
    text.strip_suffix('"').unwrap_or(text).to_owned()
}

/// `path.dirname` 的绝对路径子集；盘根返回 `None`（Node 里 `dirname(root) === root`）。
fn dirname(path: &str) -> Option<String> {
    Path::new(path).parent().map(|parent| {
        let text = parent.to_string_lossy().into_owned();
        if text.is_empty() {
            path.to_owned()
        } else {
            text
        }
    })
}

/// `path.basename`；盘根返回空串（Node 同）。
fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// `path.resolve` 的 Node 口径（`meow_store::js::resolve_path`），失败时退回原串。
fn canonical_string(value: &str) -> String {
    resolve_path(value).unwrap_or_else(|| value.to_owned())
}

/// `containsDir(dir, target)`：`target` 是否在 `dir` 之内（含相等）。
///
/// 纯词法判断（Node 这里不做 realpath）：`path.relative` 为空或以 `..` 开头即不在内。
/// Windows 大小写不敏感——两边都按 JS 的 `toLowerCase` 折过。
fn contains_dir(dir: &str, target: &str) -> bool {
    let dir = canonical_string(dir);
    let target = canonical_string(target);
    #[cfg(windows)]
    let (dir, target) = (to_lower_js(&dir), to_lower_js(&target));
    if dir == target {
        return true;
    }
    let prefix = if dir.ends_with(std::path::MAIN_SEPARATOR) {
        dir
    } else {
        format!("{dir}{}", std::path::MAIN_SEPARATOR)
    };
    target.starts_with(&prefix)
}

/// `os.homedir()`：Windows 先 `USERPROFILE`，再 `HOMEDRIVE` + `HOMEPATH`；其它平台 `HOME`。
fn home_dir() -> Option<String> {
    #[cfg(windows)]
    {
        if let Ok(profile) = std::env::var("USERPROFILE") {
            if !profile.is_empty() {
                return Some(canonical_string(&profile));
            }
        }
        if let (Ok(drive), Ok(path)) = (std::env::var("HOMEDRIVE"), std::env::var("HOMEPATH")) {
            if !drive.is_empty() || !path.is_empty() {
                return Some(canonical_string(&format!("{drive}{path}")));
            }
        }
        None
    }
    #[cfg(not(windows))]
    {
        std::env::var("HOME")
            .ok()
            .filter(|home| !home.is_empty())
            .map(|home| canonical_string(&home))
    }
}

/// `loadWorkspaceInstructionsDetail(workspace, home, settings, builtinSkillsDir)`：
/// 采集（AGENTS / CLAUDE / 规则 / @引用 / 祖先 / 记忆 / 技能索引）并装配。
///
/// `include_agents` / `include_claude` / `include_memory` 对应设置页的三个开关；
/// `builtin_dir` 是内置技能根（打包后由桌面端注入）。
pub fn load_workspace_instructions(
    workspace: &Path,
    home: &Path,
    include_agents: bool,
    include_claude: bool,
    include_memory: bool,
    builtin_dir: Option<&Path>,
) -> InstructionDetail {
    // 开关作用在读盘之前的候选表上（Node 的 candidates 构建方式）：关掉 AGENTS.md 时
    // 它的 `@path` 引用也不该被扫进来，事后按 label 过滤会漏掉这一点。
    let workspace_parts = collect_workspace_parts_with(workspace, include_agents, include_claude);
    let retired = crate::skills_index::retired_skill_names(workspace, home);
    let skills = crate::skills_index::load_skill_index(workspace, home, builtin_dir, &retired);
    // 技能索引不在这里 push：assemble 会按 Node 的顺序（祖先之前、正文之内）并进
    // workspaceParts，再 push 一次会让索引出现两段。
    let memory = if include_memory {
        crate::memory_section::load_memory_section(workspace, home)
    } else {
        None
    };
    assemble(InstructionParts {
        workspace_parts,
        ancestors: if include_agents {
            collect_ancestors(workspace)
        } else {
            Vec::new()
        },
        memory,
        skill_index: skills.text,
        skill_count: skills.count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_needs_a_line_of_its_own() {
        // 开头的 `---` 必须紧跟换行；闭合的 `---` 前必须还有换行
        assert_eq!(frontmatter_span("----\nx"), None);
        assert_eq!(frontmatter_span("---\n---"), None);
        assert_eq!(frontmatter_span("---\n---x"), None);
        assert_eq!(frontmatter_span("---\na: 1"), None);
        assert_eq!(frontmatter_span("---\n\n---\nbody"), Some((4..4, 9)));
        assert_eq!(frontmatter_span("---\na: 1\n---\r\nbody"), Some((4..8, 14)));
        // 闭合的 `---` 后面跟什么都不影响匹配（`\r?\n?` 两个都可选）
        assert_eq!(frontmatter_span("---\na: 1\n---x"), Some((4..8, 12)));
    }

    #[test]
    fn frontmatter_values_are_parsed_like_javascript() {
        let parsed =
            parse_rule_frontmatter("---\npriority: 2.9\nenabled: FALSE\nbudget: 0\n---\nx");
        assert_eq!(parsed.priority, 2.0);
        assert!(!parsed.enabled);
        assert_eq!(parsed.budget, None);

        // 未知键、坏行、坏数字都要被忽略，但正文照常保留
        let parsed =
            parse_rule_frontmatter("---\npriority: abc\nenabled: true\nbudget: 12.7\nx\n---\n");
        assert_eq!(parsed.priority, 0.0);
        assert!(parsed.enabled);
        assert_eq!(parsed.budget, Some(12.0));
        assert_eq!(strip_rule_frontmatter("---\na: b\n---\n  body  "), "body");
        assert_eq!(strip_rule_frontmatter("no frontmatter"), "no frontmatter");
    }

    #[test]
    fn include_lines_follow_the_node_regex() {
        assert_eq!(strip_edge_quotes("\"docs/a.md\""), "docs/a.md");
        assert_eq!(strip_edge_quotes("\"docs/a.md"), "docs/a.md");
        assert_eq!(strip_edge_quotes("docs/a.md\""), "docs/a.md");
        assert_eq!(strip_edge_quotes("\""), "");
    }

    #[test]
    fn contains_dir_is_lexical_and_case_insensitive_on_windows() {
        let base = if cfg!(windows) {
            "C:\\Work\\Repo"
        } else {
            "/work/repo"
        };
        let sep = std::path::MAIN_SEPARATOR;
        assert!(contains_dir(base, &format!("{base}{sep}sub")));
        assert!(contains_dir(base, base));
        assert!(!contains_dir(base, &format!("{base}2{sep}sub")));
    }
}
