//! 会话级 worktree 的契约测试：Rust 的返回值/错误、操作后的 git stdout 与目录树必须与
//! Node 录制的逐字节相等（`meowcode-rs/fixtures/worktree/`）。
//!
//! 录制脚本：`node scripts/rust-worktree-contract.mjs record`（先 `pnpm build:agent`）。
//! 用例表与 Node 端共用同一串 git setup 命令、固定身份与时间，因此 commit sha 逐位相同。
//!
//! 生成出来的 worktree id 含时间戳与随机后缀，两边必然不同：录制端把第 N 次 create 的
//! id 归一成 `<id:N>`、冲突重试里的失败 id 归一成 `<id>`、`createdAt` 归一成 `<createdAt>`；
//! 这里回放时做同一套替换。归一之后仍然逐字节比较目录名、分支名、`.git` 指针文件内容与
//! `git worktree list` 的 stdout。

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Once;
use std::time::Duration;

use meow_git::env::git_env;
use meow_git::error::GitError;
use meow_git::worktree::{
    CreateWorktreeOptions, PruneWorktreesOptions, SessionWorktree, create_session_worktree,
    prune_session_worktrees, remove_session_worktree,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/worktree");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaseTable {
    root_placeholder: String,
    id_pattern: String,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    #[serde(default)]
    files: BTreeMap<String, String>,
    #[serde(default)]
    setup: Vec<Setup>,
    steps: Vec<Step>,
    #[serde(default)]
    probes: Vec<Probe>,
    #[serde(default)]
    sleep_after_step_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Setup {
    #[serde(default)]
    files: BTreeMap<String, String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    tolerate_failure: bool,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "lowercase")]
enum Step {
    Create {
        source: String,
        #[serde(rename = "worktreesDir")]
        worktrees_dir: String,
        #[serde(default, rename = "fetchUpstream")]
        fetch_upstream: bool,
    },
    Remove {
        worktree: String,
    },
    Prune {
        #[serde(rename = "worktreesDir")]
        worktrees_dir: String,
        #[serde(rename = "maxKeep")]
        max_keep: i64,
        #[serde(default)]
        referenced: Vec<String>,
    },
    Write {
        path: String,
        #[serde(default)]
        content: String,
    },
}

#[derive(Deserialize, Clone)]
struct Probe {
    cwd: String,
    args: Vec<String>,
}

#[derive(Deserialize)]
struct Recording {
    steps: Vec<StepRecord>,
    probes: Vec<ProbeRecord>,
    tree: Option<Vec<TreeRow>>,
}

#[derive(Deserialize)]
struct StepRecord {
    #[serde(default)]
    result: Value,
    #[serde(default)]
    error: Option<Value>,
}

#[derive(Deserialize)]
struct ProbeRecord {
    cwd: String,
    args: Vec<String>,
    code: i32,
    stdout: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct TreeRow {
    path: String,
    value: String,
}

fn fixtures_dir() -> PathBuf {
    Path::new(FIXTURES).to_path_buf()
}

fn load_table() -> CaseTable {
    let path = fixtures_dir().join("cases.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-worktree-contract.mjs write`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("cases.json must parse")
}

fn load_recording(name: &str) -> Recording {
    let path = fixtures_dir().join("node").join(format!("{name}.json"));
    let text = fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "{} is missing ({error}): run `node scripts/rust-worktree-contract.mjs record`",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("recording must parse")
}

fn init_identity() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        std::env::set_var("GIT_AUTHOR_NAME", "Meow Contract");
        std::env::set_var("GIT_AUTHOR_EMAIL", "contract@meowcode.test");
        std::env::set_var("GIT_COMMITTER_NAME", "Meow Contract");
        std::env::set_var("GIT_COMMITTER_EMAIL", "contract@meowcode.test");
        std::env::set_var("GIT_AUTHOR_DATE", "2026-01-02T03:04:05+0000");
        std::env::set_var("GIT_COMMITTER_DATE", "2026-01-02T03:04:05+0000");
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        std::env::set_var("GIT_TERMINAL_PROMPT", "0");
    });
}

fn temp_root(name: &str) -> PathBuf {
    let safe = name.replace(['/', '\\', ':'], "-");
    let root = std::env::temp_dir().join(format!(
        "meow-worktree-contract-{safe}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("temp root");
    // CI 的临时目录可能是 8.3 短路径（RUNNER~1）：git 会把它打印成长路径，而被测代码
    // 原样回显我们传进去的短路径，两边对不上就整体 drift。统一成长路径再往下用。
    let canonical = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    PathBuf::from(strip_verbatim(&canonical.to_string_lossy()))
}

fn materialize(root: &Path, files: &BTreeMap<String, String>) {
    for (relative, content) in files {
        let file = root.join(relative);
        fs::create_dir_all(file.parent().expect("file has parent")).expect("parent dir");
        fs::write(&file, substitute_root(content, root)).expect("fixture file");
    }
}

fn substitute_root(text: &str, root: &Path) -> String {
    text.replace("<root>", &root.to_string_lossy())
}

fn substitute_worktrees(text: &str, created: &[SessionWorktree]) -> String {
    let mut out = text.to_owned();
    for (index, worktree) in created.iter().enumerate() {
        out = out.replace(&format!("<wt:{}>", index + 1), &worktree.path);
    }
    out
}

fn git_raw(root: &Path, cwd: &str, args: &[String]) -> (i32, String, String) {
    let output = Command::new("git")
        .arg("--no-pager")
        .arg("-c")
        .arg("core.quotepath=false")
        .args(args)
        .current_dir(root.join(cwd))
        .env_clear()
        .envs(git_env())
        .output()
        .expect("git spawns");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn run_setup(root: &Path, case: &Case) {
    for setup in &case.setup {
        if !setup.files.is_empty() {
            for (relative, content) in &setup.files {
                let file = root.join(relative);
                fs::create_dir_all(file.parent().expect("file has parent")).expect("parent dir");
                fs::write(&file, substitute_root(content, root)).expect("setup file");
            }
            continue;
        }
        let args: Vec<String> = setup
            .args
            .iter()
            .map(|arg| substitute_root(arg, root))
            .collect();
        let (code, _stdout, stderr) = git_raw(root, setup.cwd.as_deref().unwrap_or("."), &args);
        if code != 0 && !setup.tolerate_failure {
            panic!(
                "git {} failed ({code}) in {}: {stderr}",
                args.join(" "),
                setup.cwd.as_deref().unwrap_or(".")
            );
        }
    }
}

struct Normalize {
    roots: Vec<String>,
    ids: Vec<(String, String)>,
}

impl Normalize {
    fn new(root: &Path) -> Self {
        // Windows 的临时目录可能是 8.3 短路径（CI 的 RUNNER~1）：git 打印长路径，被测代码
        // 原样回显传进去的那一个。两种写法都登记，替换时谁出现就替换谁。
        let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let mut roots: Vec<String> = Vec::new();
        for candidate in [canonical.to_string_lossy(), root.to_string_lossy()] {
            let candidate = strip_verbatim(&candidate);
            if !roots.contains(&candidate) {
                roots.push(candidate);
            }
        }
        roots.sort_by_key(|text| std::cmp::Reverse(text.len()));
        Self {
            roots,
            ids: Vec::new(),
        }
    }

    fn add_id(&mut self, path: &str) {
        let concrete = Path::new(path)
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let label = format!("<id:{}>", self.ids.len() + 1);
        self.ids.push((concrete, label));
    }

    fn text(&self, text: &str) -> String {
        let mut out = text.to_owned();
        let mut ids = self.ids.clone();
        ids.sort_by_key(|left| std::cmp::Reverse(left.0.len()));
        for (concrete, label) in ids {
            out = out.replace(&concrete, &label);
        }
        for root in &self.roots {
            out = out.replace(root, "<root>");
            out = out.replace(&root.replace('\\', "/"), "<root>");
        }
        replace_generated_ids(&out)
    }

    fn value(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => Value::String(self.text(text)),
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| self.value(item)).collect())
            }
            Value::Object(map) => {
                let mut out = Map::new();
                for (key, item) in map {
                    out.insert(
                        key.clone(),
                        if key == "createdAt" {
                            Value::String("<createdAt>".to_owned())
                        } else {
                            self.value(item)
                        },
                    );
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }
}

fn is_id_char(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
}

fn is_stamp_suffix(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 21 {
        return false;
    }
    if bytes[0] != b'-' || bytes[9] != b'-' || bytes[16] != b'-' {
        return false;
    }
    bytes[1..9].iter().all(u8::is_ascii_digit)
        && bytes[10..16].iter().all(u8::is_ascii_digit)
        && bytes[17..21]
            .iter()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

/// 把 `base-YYYYMMDD-HHMMSS-hhhh` 换成 `<id>`（冲突重试里失败的那几个 id 不在已知表里）。
fn replace_generated_ids(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if !is_id_char(bytes[index]) {
            out.push(bytes[index] as char);
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && is_id_char(bytes[index]) {
            index += 1;
        }
        let run = &text[start..index];
        if run.len() > 21 && is_stamp_suffix(&run[run.len() - 21..]) {
            out.push_str("<id>");
        } else {
            out.push_str(run);
        }
    }
    out
}

fn error_value(error: &GitError) -> Value {
    let mut map = Map::new();
    map.insert("code".to_owned(), json!(error.code.as_str()));
    map.insert("message".to_owned(), json!(error.message));
    if let Some(detail) = &error.detail {
        map.insert("detail".to_owned(), json!(detail));
    }
    Value::Object(map)
}

fn probe_result(root: &Path, probe: &Probe) -> (i32, String) {
    let cwd = probe.cwd.replace("<root>", &root.to_string_lossy());
    let args: Vec<String> = probe
        .args
        .iter()
        .map(|arg| arg.replace("<root>", &root.to_string_lossy()))
        .collect();
    let (code, stdout, _stderr) = git_raw(root, &cwd, &args);
    (code, stdout)
}

fn strip_verbatim(text: &str) -> String {
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    text.strip_prefix(r"\\?\").unwrap_or(text).to_owned()
}

fn build_tree(dir: &Path, normalize: &Normalize) -> Option<Vec<TreeRow>> {
    fs::read_dir(dir).ok()?;
    let mut rows: Vec<TreeRow> = Vec::new();
    walk_tree(dir, "", normalize, &mut rows);
    rows.sort_by(|left, right| left.path.cmp(&right.path));
    Some(rows)
}

fn walk_tree(dir: &Path, relative: &str, normalize: &Normalize, rows: &mut Vec<TreeRow>) {
    let entries = fs::read_dir(dir).expect("tree dir readable");
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative_path = if relative.is_empty() {
            name
        } else {
            format!("{relative}/{name}")
        };
        let full = entry.path();
        let info = fs::symlink_metadata(&full).expect("lstat");
        let key = normalize.text(&relative_path);
        if info.file_type().is_symlink() {
            let target = fs::read_link(&full).expect("read_link");
            rows.push(TreeRow {
                path: key,
                value: format!(
                    "link:{}",
                    normalize.text(&strip_verbatim(&target.to_string_lossy()))
                ),
            });
        } else if info.is_dir() {
            rows.push(TreeRow {
                path: key,
                value: "dir".to_owned(),
            });
            walk_tree(&full, &relative_path, normalize, rows);
        } else {
            let content = fs::read_to_string(&full).expect("tree file is UTF-8");
            rows.push(TreeRow {
                path: key,
                value: format!("file:{}", normalize.text(&content)),
            });
        }
    }
}

/// 只对「列举」类 git 命令放宽顺序：它们的输出顺序由随机目录名决定。
fn is_listing_command(args: &[String]) -> bool {
    let joined = args.join(" ");
    joined.starts_with("worktree list") || joined.starts_with("branch --list")
}

fn sorted_lines(text: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = text.split('\n').collect();
    lines.sort_unstable();
    lines
}

fn matches_id_pattern(id: &str, pattern: &str) -> bool {
    assert_eq!(
        pattern, r"[a-z0-9._-]+-\d{8}-\d{6}-[0-9a-f]{4}",
        "cases.json idPattern changed; update this matcher"
    );
    let Some((base, suffix)) = id.rsplit_once('-') else {
        return false;
    };
    let Some((base, seconds)) = base.rsplit_once('-') else {
        return false;
    };
    let Some((base, days)) = base.rsplit_once('-') else {
        return false;
    };
    !base.is_empty()
        && base.bytes().all(is_id_char)
        && days.len() == 8
        && days.bytes().all(|byte| byte.is_ascii_digit())
        && seconds.len() == 6
        && seconds.bytes().all(|byte| byte.is_ascii_digit())
        && suffix.len() == 4
        && suffix
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn assert_created_at(value: &str) {
    let bytes = value.as_bytes();
    assert_eq!(bytes.len(), 24, "createdAt must be an ISO string: {value}");
    for (index, byte) in bytes.iter().enumerate() {
        let expected_separator = match index {
            4 | 7 => Some(b'-'),
            10 => Some(b'T'),
            13 | 16 => Some(b':'),
            19 => Some(b'.'),
            23 => Some(b'Z'),
            _ => None,
        };
        match expected_separator {
            Some(separator) => assert_eq!(*byte, separator, "createdAt: {value}"),
            None => assert!(byte.is_ascii_digit(), "createdAt: {value}"),
        }
    }
}

#[test]
fn rust_matches_the_node_worktree_contract() {
    init_identity();
    let table = load_table();
    assert!(!table.cases.is_empty(), "cases.json is empty");
    assert_eq!(table.root_placeholder, "<root>");
    let mut failures = Vec::new();

    for case in &table.cases {
        let recording = load_recording(&case.name);
        let root = temp_root(&case.name);
        unsafe {
            std::env::set_var("HOME", &root);
            std::env::set_var("USERPROFILE", &root);
        }
        materialize(&root, &case.files);
        run_setup(&root, case);

        let mut normalize = Normalize::new(&root);
        let mut created: Vec<SessionWorktree> = Vec::new();
        let mut actual_steps: Vec<Value> = Vec::new();

        for step in &case.steps {
            let value = match step {
                Step::Create {
                    source,
                    worktrees_dir,
                    fetch_upstream,
                } => {
                    let source = root.join(substitute_root(source, &root));
                    let worktrees_dir = root.join(substitute_root(worktrees_dir, &root));
                    match create_session_worktree(
                        &source.to_string_lossy(),
                        &worktrees_dir.to_string_lossy(),
                        CreateWorktreeOptions {
                            fetch_upstream: *fetch_upstream,
                        },
                    ) {
                        Ok(created_worktree) => {
                            let path = created_worktree.worktree.path.clone();
                            let id = Path::new(&path)
                                .file_name()
                                .expect("worktree path has a name")
                                .to_string_lossy()
                                .into_owned();
                            assert!(
                                matches_id_pattern(&id, &table.id_pattern),
                                "case {}: id {id} does not match {}",
                                case.name,
                                table.id_pattern
                            );
                            assert_eq!(
                                created_worktree.worktree.branch,
                                format!("meowcode/{id}"),
                                "case {}: branch must be derived from id",
                                case.name
                            );
                            assert_created_at(&created_worktree.worktree.created_at);
                            created.push(created_worktree.worktree.clone());
                            normalize.add_id(&created_worktree.worktree.path);
                            serde_json::to_value(&created_worktree).expect("serializable")
                        }
                        Err(error) => error_value(&error),
                    }
                }
                Step::Remove { worktree } => {
                    let index = placeholder_index(worktree, &case.name);
                    let target = created.get(index).unwrap_or_else(|| {
                        panic!("case {}: unknown placeholder {worktree}", case.name)
                    });
                    remove_session_worktree(target);
                    Value::Null
                }
                Step::Prune {
                    worktrees_dir,
                    max_keep,
                    referenced,
                } => {
                    let dir = root.join(substitute_root(worktrees_dir, &root));
                    let paths: Vec<String> = referenced
                        .iter()
                        .map(|item| {
                            let index = placeholder_index(item, &case.name);
                            created
                                .get(index)
                                .map(|worktree| worktree.path.clone())
                                .unwrap_or_else(|| {
                                    panic!("case {}: unknown placeholder {item}", case.name)
                                })
                        })
                        .collect();
                    let dir_text = dir.to_string_lossy().into_owned();
                    let result = prune_session_worktrees(PruneWorktreesOptions {
                        worktrees_dir: &dir_text,
                        max_keep: *max_keep,
                        referenced_paths: &paths,
                    });
                    serde_json::to_value(result).expect("serializable")
                }
                Step::Write { path, content } => {
                    let resolved = substitute_root(path, &root);
                    let resolved = substitute_worktrees(&resolved, &created);
                    let file = root.join(resolved);
                    fs::create_dir_all(file.parent().expect("file has parent")).expect("parent");
                    fs::write(&file, content).expect("step file");
                    Value::Null
                }
            };
            actual_steps.push(normalize.value(&value));
            if let Some(delay) = case.sleep_after_step_ms {
                std::thread::sleep(Duration::from_millis(delay));
            }
        }

        if actual_steps.len() != recording.steps.len() {
            failures.push(format!(
                "case {}: step count {} != recorded {}",
                case.name,
                actual_steps.len(),
                recording.steps.len()
            ));
            let _ = fs::remove_dir_all(&root);
            continue;
        }
        for (index, (actual, recorded)) in actual_steps.iter().zip(&recording.steps).enumerate() {
            let expected = match &recorded.error {
                Some(error) => {
                    // 录制的 error 也是同一个归一化口径；这里只比字段与文本。
                    error.clone()
                }
                None => recorded.result.clone(),
            };
            if serde_json::to_string(actual).unwrap() != serde_json::to_string(&expected).unwrap() {
                failures.push(format!(
                    "case {} step {}:\n  expected: {}\n  actual:   {}",
                    case.name,
                    index + 1,
                    serde_json::to_string(&expected).expect("serializable"),
                    serde_json::to_string(actual).expect("serializable")
                ));
            }
        }

        if recording.probes.len() != case.probes.len() {
            failures.push(format!(
                "case {}: probe count {} != recorded {}",
                case.name,
                case.probes.len(),
                recording.probes.len()
            ));
        } else {
            for (index, (_probe, recorded)) in case.probes.iter().zip(&recording.probes).enumerate()
            {
                let probe = Probe {
                    cwd: recorded.cwd.clone(),
                    args: recorded.args.clone(),
                };
                let (code, stdout) = probe_result(&root, &probe);
                let stdout = normalize.text(&stdout);
                // `git worktree list` / `git branch --list` 按路径排序，而路径里的 4 位后缀
                // 是随机的：两次运行里 `<id:2>` 与 `<id:3>` 的先后会互换。录制里的相对顺序
                // 是那一次随机后缀的产物，不是行为契约，所以这两个列举命令按行多重集比。
                let listing = is_listing_command(&probe.args);
                let same_stdout = if listing {
                    sorted_lines(&stdout) == sorted_lines(&recorded.stdout)
                } else {
                    stdout == recorded.stdout
                };
                if code != recorded.code || !same_stdout {
                    failures.push(format!(
                        "case {} probe {} (git {}):\n  expected code {} stdout {:?}\n  actual   code {} stdout {:?}",
                        case.name,
                        index + 1,
                        probe.args.join(" "),
                        recorded.code,
                        recorded.stdout,
                        code,
                        stdout
                    ));
                }
            }
        }

        let tree = build_tree(&root.join("worktrees"), &normalize);
        match (tree, recording.tree) {
            (Some(actual), Some(expected)) => {
                if actual != expected {
                    failures.push(format!(
                        "case {}: worktree tree drifted\n  expected: {:?}\n  actual:   {:?}",
                        case.name, expected, actual
                    ));
                }
            }
            (None, None) => {}
            (actual, expected) => failures.push(format!(
                "case {}: worktree dir presence drifted (actual {:?}, recorded {:?})",
                case.name,
                actual.is_some(),
                expected.is_some()
            )),
        }

        let _ = fs::remove_dir_all(&root);
    }

    if !failures.is_empty() {
        panic!(
            "worktree contract drifted ({} case(s)):\n{}",
            failures.len(),
            failures.join("\n\n")
        );
    }
}

fn placeholder_index(text: &str, case: &str) -> usize {
    let inner = text
        .strip_prefix("<wt:")
        .and_then(|rest| rest.strip_suffix('>'))
        .unwrap_or_else(|| panic!("case {case}: not a worktree placeholder: {text}"));
    inner.parse::<usize>().expect("placeholder index") - 1
}
