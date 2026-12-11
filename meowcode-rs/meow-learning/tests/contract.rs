//! 学习存储的契约测试：把 `scripts/rust-learning-contract.mjs` 用 Node 真实 `store.ts` 录下来的
//! 那一串操作逐条回放，**逐字节**比文件树、逐字符串比每一步的返回值。
//!
//! - 用例表：`meowcode-rs/fixtures/learning/cases.json`（`node scripts/rust-learning-contract.mjs write`）
//! - 录制：`meowcode-rs/fixtures/learning/node/<name>.json`（`… record`）
//!
//! # 为什么能做到逐字节
//!
//! 录制脚本把 Node 的 `crypto.randomUUID` 与 `globalThis.Date` 换成确定性序列，并把每一步
//! **真正落盘**的 uuid（审计 id；原子写的临时文件名后缀不算）与时间戳记进录制。这里用同一串
//! 值驱动 [`ScriptedIds`] / [`ScriptedClock`]，于是随机量也是契约的一部分。
//!
//! 唯一的归一化是临时目录：`<root>` 占位符在入参里替换成真实路径、在输出与文件内容里换回来。
//!
//! # 比什么
//!
//! - 每一步的返回值：`JSON.stringify` 的结果（`undefined` 记成缺失）；
//! - 每一步消耗的 uuid / 时间戳个数：`mergeTraits` 为每条陈述取一次 `today()`，多要一个
//!   都会在下一段 JSON / 文件内容里错位；
//! - 最终文件树：每个文件的原始字节 + 文件名集合。

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use meow_learning::store::{
    ApplyContext, Effect, GuidelineInput, LearningOp, SkillWriteInput, TraitInput,
};
use meow_learning::{
    LearningActor, LearningScope, append_journal, append_outcome, apply_learning_ops,
    clear_learning_root, consume_daily_budget, delete_learned_skill, guideline_id,
    learning_root_for, learning_roots, list_learned_skills, list_retired_skill_names,
    merge_guidelines, merge_traits, read_guidelines, read_journal, read_learned_skill, read_ledger,
    read_outcomes, read_profile, read_state, record_applied, record_effect, rollback_skill,
    set_skill_status, write_guidelines, write_learned_skill, write_ledger, write_profile,
    write_proposal, write_state,
};
use meow_session::env::{Clock, IdSource};
use meow_session::json::{JsObject, JsString, JsValue};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/learning");
const ROOT_PLACEHOLDER: &str = "<root>";

// ---- 脚本化的 id / 时钟 ----

struct Script {
    uuids: VecDeque<String>,
    dates: VecDeque<String>,
    used_uuids: usize,
    used_dates: usize,
}

struct ScriptedIds(Arc<Mutex<Script>>);

impl IdSource for ScriptedIds {
    fn next_uuid(&mut self) -> String {
        let mut script = self.0.lock().unwrap();
        script.used_uuids += 1;
        script
            .uuids
            .pop_front()
            .expect("Rust 比 Node 多要了一个 uuid：两边消耗随机量的顺序不一致")
    }
}

struct ScriptedClock(Arc<Mutex<Script>>);

impl Clock for ScriptedClock {
    fn now_iso(&mut self) -> String {
        let mut script = self.0.lock().unwrap();
        script.used_dates += 1;
        script
            .dates
            .pop_front()
            .expect("Rust 比 Node 多要了一个时间戳：两边消耗随机量的顺序不一致")
    }
}

// ---- 回放上下文 ----

struct Context {
    workspace: PathBuf,
    home: PathBuf,
    script: Arc<Mutex<Script>>,
}

impl Context {
    fn scope_root(&self, scope: LearningScope) -> PathBuf {
        learning_root_for(scope, &self.workspace, &self.home)
    }
}

// ---- 入口 ----

#[test]
fn learning_store_matches_the_node_recording_byte_for_byte() {
    let table = load_table();
    let cases = table
        .get("cases")
        .and_then(JsValue::as_array)
        .expect("cases.json 里要有 cases 数组");
    assert!(cases.len() >= 20, "用例表看起来被截断了：{}", cases.len());

    let mut failures = Vec::new();
    for case in cases {
        let name = str_field(case, "name");
        if let Err(failure) = run_case(case, &name) {
            failures.push(failure);
        }
    }
    assert!(
        failures.is_empty(),
        "{} / {} 条用例与 Node 录制不一致：\n\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n\n")
    );
}

fn load_table() -> JsValue {
    load_json(&Path::new(FIXTURES).join("cases.json"), "write")
}

fn load_recording(name: &str) -> JsValue {
    load_json(
        &Path::new(FIXTURES)
            .join("node")
            .join(format!("{name}.json")),
        "record",
    )
}

fn load_json(path: &Path, command: &str) -> JsValue {
    let text = std::fs::read_to_string(path).unwrap_or_else(|error| {
        panic!(
            "{} 读不到（{error}）：先跑 `node scripts/rust-learning-contract.mjs {command}`",
            path.display()
        )
    });
    JsValue::parse(&text).expect("fixture 必须能解析")
}

fn temp_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-learning-contract-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

// ---- 取值小工具 ----

fn str_field(value: &JsValue, key: &str) -> String {
    value
        .get(key)
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy)
        .unwrap_or_default()
}

fn string_list(value: Option<&JsValue>) -> Vec<String> {
    value
        .and_then(JsValue::as_array)
        .map(|items| {
            items
                .iter()
                .map(|item| match item {
                    JsValue::String(text) => text.to_string_lossy(),
                    other => other.stringify().unwrap_or_default(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn scope_of(value: &JsValue) -> LearningScope {
    match str_field(value, "scope").as_str() {
        "user" => LearningScope::User,
        _ => LearningScope::Project,
    }
}

fn object_of(value: Option<&JsValue>) -> JsObject {
    value
        .and_then(JsValue::as_object)
        .cloned()
        .unwrap_or_default()
}

/// `{"$repeat": [unit, count]}` / `{"$concat": [...]}`：与录制脚本同一份展开规则。
fn expand(value: &JsValue) -> JsValue {
    match value {
        JsValue::Array(items) => JsValue::Array(items.iter().map(expand).collect()),
        JsValue::Object(object) => {
            if let Some(spec) = object.get("$repeat") {
                let items = spec.as_array().unwrap_or(&[]);
                let unit = items.first().map(expand).unwrap_or(JsValue::Undefined);
                let count = items
                    .get(1)
                    .and_then(|count| match count {
                        JsValue::Number(number) => Some(*number),
                        _ => None,
                    })
                    .unwrap_or(0.0);
                let unit = unit.as_string().cloned().unwrap_or_default();
                let mut units = Vec::with_capacity(unit.len() * count as usize);
                for _ in 0..count as usize {
                    units.extend_from_slice(unit.units());
                }
                return JsValue::String(JsString::new(units));
            }
            if let Some(parts) = object.get("$concat") {
                let mut units = Vec::new();
                for part in parts.as_array().unwrap_or(&[]) {
                    if let JsValue::String(text) = expand(part) {
                        units.extend_from_slice(text.units());
                    }
                }
                return JsValue::String(JsString::new(units));
            }
            let mut out = JsObject::new();
            for (key, item) in object.iter() {
                out.set(key, expand(item));
            }
            JsValue::Object(out)
        }
        other => other.clone(),
    }
}

/// 用例表里的路径是 `/` 分隔的；`Path::join` 不会把分隔符归一化，Node 的 `path.join` 会。
fn join_relative(root: &Path, relative: &str) -> PathBuf {
    relative
        .split('/')
        .filter(|part| !part.is_empty())
        .fold(root.to_path_buf(), |acc, part| acc.join(part))
}

/// 输出里的临时目录换回占位符：JSON 里是转义过的反斜杠，正文里是原始路径。
fn normalize_root(text: &str, root: &Path) -> String {
    let root = root.to_string_lossy().into_owned();
    let escaped = root.replace('\\', "\\\\");
    let forward = root.replace('\\', "/");
    text.replace(&escaped, ROOT_PLACEHOLDER)
        .replace(&root, ROOT_PLACEHOLDER)
        .replace(&forward, ROOT_PLACEHOLDER)
}

// ---- 单步执行 ----

fn apply(context: &mut Context, raw_op: &JsValue) -> Result<Option<JsValue>, String> {
    let op = expand(raw_op);
    let scope = scope_of(&op);
    let root = context.scope_root(scope);
    let mut clock = ScriptedClock(Arc::clone(&context.script));
    let mut ids = ScriptedIds(Arc::clone(&context.script));

    match str_field(&op, "op").as_str() {
        "learningRootFor" => {
            let path = learning_root_for(scope, &context.workspace, &context.home);
            Ok(Some(JsValue::from(path.to_string_lossy().into_owned())))
        }
        "learningRoots" => {
            let roots = learning_roots(&context.workspace, &context.home);
            let mut object = JsObject::new();
            object.set(
                "user",
                JsValue::from(roots.user.to_string_lossy().into_owned()),
            );
            object.set(
                "project",
                JsValue::from(roots.project.to_string_lossy().into_owned()),
            );
            Ok(Some(JsValue::Object(object)))
        }
        "readProfile" => Ok(Some(read_profile(&root))),
        "writeProfile" => {
            let profile = object_of(op.get("profile"));
            write_profile(&root, &profile, &mut clock).map_err(|error| error.to_string())?;
            Ok(None)
        }
        "mergeTraits" => {
            let incoming: Vec<TraitInput> = op
                .get("incoming")
                .and_then(JsValue::as_array)
                .unwrap_or(&[])
                .iter()
                .map(|item| TraitInput {
                    dimension: str_field(item, "dimension"),
                    statement: str_field(item, "statement"),
                    user_stated: item.get("userStated").is_some_and(JsValue::is_truthy),
                    evidence: item
                        .get("evidence")
                        .and_then(JsValue::as_string)
                        .map(JsString::to_string_lossy)
                        .filter(|text| !text.is_empty()),
                })
                .collect();
            let merged =
                merge_traits(&root, &incoming, &mut clock).map_err(|error| error.to_string())?;
            Ok(Some(merged.to_json()))
        }
        "readGuidelines" => Ok(Some(read_guidelines(&root))),
        "writeGuidelines" => {
            let file = object_of(op.get("file"));
            write_guidelines(&root, &file, &mut clock).map_err(|error| error.to_string())?;
            Ok(None)
        }
        "guidelineId" => Ok(Some(JsValue::from(guideline_id(&str_field(&op, "text"))))),
        "mergeGuidelines" => {
            let incoming: Vec<GuidelineInput> = op
                .get("incoming")
                .and_then(JsValue::as_array)
                .unwrap_or(&[])
                .iter()
                .map(|item| GuidelineInput {
                    id: item
                        .get("id")
                        .and_then(JsValue::as_string)
                        .map(JsString::to_string_lossy),
                    text: str_field(item, "text"),
                    trigger: item
                        .get("trigger")
                        .cloned()
                        .filter(|value| !matches!(value, JsValue::Undefined)),
                })
                .collect();
            let merged = merge_guidelines(&root, &incoming, &mut clock)
                .map_err(|error| error.to_string())?;
            Ok(Some(merged.to_json()))
        }
        "listLearnedSkills" => Ok(Some(JsValue::Array(
            list_learned_skills(&root)
                .iter()
                .map(|skill| skill.to_json())
                .collect(),
        ))),
        "readLearnedSkill" => Ok(Some(
            read_learned_skill(&root, &str_field(&op, "name"))
                .map(|skill| skill.to_json())
                .unwrap_or(JsValue::Null),
        )),
        "writeLearnedSkill" => {
            let input = op.get("input").cloned().unwrap_or(JsValue::Undefined);
            let actor =
                LearningActor::parse(&str_field(&input, "actor")).unwrap_or(LearningActor::Learner);
            let name = str_field(&input, "name");
            let description = str_field(&input, "description");
            let content = str_field(&input, "content");
            let written = write_learned_skill(
                &root,
                &SkillWriteInput {
                    name: &name,
                    description: &description,
                    content: &content,
                    scope,
                    actor,
                },
                &mut clock,
                &mut ids,
            )
            .map_err(|error| error.to_string())?;
            Ok(Some(written.to_json()))
        }
        "setSkillStatus" => {
            let name = str_field(&op, "name");
            let status = str_field(&op, "status");
            let changed =
                set_skill_status(&root, &name, &status).map_err(|error| error.to_string())?;
            Ok(Some(JsValue::Bool(changed)))
        }
        "rollbackSkill" => {
            let name = str_field(&op, "name");
            let changed = rollback_skill(&root, &name).map_err(|error| error.to_string())?;
            Ok(Some(JsValue::Bool(changed)))
        }
        "deleteLearnedSkill" => Ok(Some(JsValue::Bool(delete_learned_skill(
            &root,
            &str_field(&op, "name"),
        )))),
        "clearLearningRoot" => {
            clear_learning_root(&root);
            Ok(None)
        }
        "writeProposal" => {
            let name = str_field(&op, "name");
            let content = str_field(&op, "content");
            let written =
                write_proposal(&root, &name, &content).map_err(|error| error.to_string())?;
            Ok(Some(JsValue::Bool(written)))
        }
        "readLedger" => Ok(Some(read_ledger(&root))),
        "writeLedger" => {
            let ledger = object_of(op.get("ledger"));
            write_ledger(&root, &ledger, &mut clock).map_err(|error| error.to_string())?;
            Ok(None)
        }
        "recordEffect" => {
            let ids: Vec<String> = string_list(op.get("ids"));
            let effect = match str_field(&op, "effect").as_str() {
                "hurt" => Effect::Hurt,
                _ => Effect::Helped,
            };
            let outcome = record_effect(&root, &ids, effect, &mut clock)
                .map_err(|error| error.to_string())?;
            Ok(Some(outcome.to_json()))
        }
        "recordApplied" => {
            let ids: Vec<String> = string_list(op.get("ids"));
            record_applied(&root, &ids, &mut clock).map_err(|error| error.to_string())?;
            Ok(None)
        }
        "consumeDailyBudget" => {
            let budget = match op.get("budget") {
                Some(JsValue::Number(number)) => *number,
                _ => 40.0,
            };
            let allowed = consume_daily_budget(&root, budget, &mut clock)
                .map_err(|error| error.to_string())?;
            Ok(Some(JsValue::Bool(allowed)))
        }
        "listRetiredSkillNames" => Ok(Some(JsValue::Array(
            list_retired_skill_names(&context.workspace, &context.home)
                .into_iter()
                .map(JsValue::from)
                .collect(),
        ))),
        "appendJournal" => {
            let entry = object_of(op.get("entry"));
            append_journal(&root, &entry, &mut clock, &mut ids)
                .map_err(|error| error.to_string())?;
            Ok(None)
        }
        "readJournal" => {
            let limit = match op.get("limit") {
                Some(JsValue::Number(number)) => *number as i64,
                _ => 100,
            };
            Ok(Some(JsValue::Array(read_journal(&root, limit))))
        }
        "appendOutcome" => {
            let record = op.get("record").cloned().unwrap_or(JsValue::Undefined);
            append_outcome(&root, &record).map_err(|error| error.to_string())?;
            Ok(None)
        }
        "readOutcomes" => {
            let limit = match op.get("limit") {
                Some(JsValue::Number(number)) => *number as i64,
                _ => 500,
            };
            Ok(Some(JsValue::Array(read_outcomes(&root, limit))))
        }
        "readState" => Ok(Some(read_state(&root))),
        "writeState" => {
            let state = object_of(op.get("state"));
            write_state(&root, &state).map_err(|error| error.to_string())?;
            Ok(None)
        }
        "applyLearningOps" => {
            let ops: Vec<LearningOp> = op
                .get("ops")
                .and_then(JsValue::as_array)
                .unwrap_or(&[])
                .iter()
                .map(parse_learning_op)
                .collect();
            let context_value = op.get("context").cloned().unwrap_or(JsValue::Undefined);
            let max_skills = match context_value.get("maxSkills") {
                Some(JsValue::Number(number)) => *number,
                _ => 20.0,
            };
            let actor = LearningActor::parse(&str_field(&context_value, "actor"))
                .unwrap_or(LearningActor::Learner);
            let apply_context = ApplyContext {
                workspace: context.workspace.clone(),
                home_dir: context.home.clone(),
                max_skills,
                actor,
                handwritten_skills: string_list(context_value.get("handwrittenSkills")),
                evidence: context_value
                    .get("evidence")
                    .and_then(JsValue::as_string)
                    .map(JsString::to_string_lossy),
            };
            let result = apply_learning_ops(&ops, &apply_context, &mut clock, &mut ids);
            Ok(Some(result.to_json()))
        }
        other => panic!("测试没实现 op：{other}"),
    }
}

fn parse_learning_op(value: &JsValue) -> LearningOp {
    let scope = scope_of(value);
    let reason = value
        .get("reason")
        .and_then(JsValue::as_string)
        .map(JsString::to_string_lossy);
    match str_field(value, "op").as_str() {
        "profile" => LearningOp::Profile {
            scope,
            dimension: str_field(value, "dimension"),
            statement: str_field(value, "statement"),
            user_stated: value.get("userStated").is_some_and(JsValue::is_truthy),
        },
        "guideline" => LearningOp::Guideline {
            scope,
            id: value
                .get("id")
                .and_then(JsValue::as_string)
                .map(JsString::to_string_lossy),
            text: str_field(value, "text"),
            trigger: value
                .get("trigger")
                .cloned()
                .filter(|trigger| !matches!(trigger, JsValue::Undefined)),
        },
        "skill" => LearningOp::Skill {
            scope,
            name: str_field(value, "name"),
            description: str_field(value, "description"),
            content: str_field(value, "content"),
            replaces: value
                .get("replaces")
                .and_then(JsValue::as_string)
                .map(JsString::to_string_lossy),
            reason,
        },
        "proposal" => LearningOp::Proposal {
            scope,
            name: str_field(value, "name"),
            content: str_field(value, "content"),
            reason,
        },
        _ => LearningOp::Unknown,
    }
}

// ---- 单条用例 ----

fn run_case(case: &JsValue, name: &str) -> Result<(), String> {
    let recording = load_recording(name);
    let root = temp_root(name);
    materialize(&root, case);

    let mut context = Context {
        workspace: root.join("workspace"),
        home: root.join("home"),
        script: Arc::new(Mutex::new(Script {
            uuids: VecDeque::new(),
            dates: VecDeque::new(),
            used_uuids: 0,
            used_dates: 0,
        })),
    };

    let mut mismatches = Vec::new();
    let ops = case.get("ops").and_then(JsValue::as_array).unwrap_or(&[]);
    let steps = recording
        .get("steps")
        .and_then(JsValue::as_array)
        .unwrap_or(&[]);
    assert_eq!(
        ops.len(),
        steps.len(),
        "{name}: 录制里的步骤数与用例表不一致，重新跑一次 record"
    );

    for (index, (op, step)) in ops.iter().zip(steps).enumerate() {
        {
            let mut script = context.script.lock().unwrap();
            script.uuids = string_list(step.get("uuids")).into();
            script.dates = string_list(step.get("dates")).into();
            script.used_uuids = 0;
            script.used_dates = 0;
        }

        let actual = apply(&mut context, op);
        compare_outcome(
            &format!("步骤 {index}（{}）", str_field(op, "op")),
            &actual,
            step,
            &root,
            &mut mismatches,
        );

        // 队列里剩下的就是 Node 消耗了、Rust 没要的；少了则是 Rust 多要（Scripted* 会先 panic）。
        let script = context.script.lock().unwrap();
        if !script.uuids.is_empty() || !script.dates.is_empty() {
            mismatches.push(format!(
                "步骤 {index}（{}）少消耗了随机量：uuid 剩 {} 个、时间戳剩 {} 个",
                str_field(op, "op"),
                script.uuids.len(),
                script.dates.len()
            ));
        }
    }

    compare_trees(&root, &recording, &mut mismatches);
    let _ = std::fs::remove_dir_all(&root);
    if mismatches.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{name} 与 Node 录制不一致：\n  {}",
            mismatches.join("\n  ")
        ))
    }
}

fn materialize(root: &Path, case: &JsValue) {
    let Some(seed) = case.get("seed").and_then(JsValue::as_object) else {
        return;
    };
    for (relative, content) in seed.iter() {
        let file = join_relative(root, relative);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        match expand(content) {
            JsValue::String(text) => {
                std::fs::write(&file, text.to_string_lossy()).unwrap();
            }
            JsValue::Object(object) if object.get("$base64").is_some() => {
                let encoded = object
                    .get("$base64")
                    .and_then(JsValue::as_string)
                    .map(JsString::to_string_lossy)
                    .unwrap_or_default();
                std::fs::write(&file, decode_base64(&encoded)).unwrap();
            }
            other => {
                std::fs::write(&file, other.stringify().unwrap_or_default()).unwrap();
            }
        }
    }
}

fn compare_outcome(
    label: &str,
    actual: &Result<Option<JsValue>, String>,
    expected: &JsValue,
    root: &Path,
    mismatches: &mut Vec<String>,
) {
    let expected_ret = match expected.get("ret") {
        Some(JsValue::String(text)) => Some(normalize_root(&text.to_string_lossy(), root)),
        _ => None,
    };
    let expected_error = match expected.get("error") {
        Some(JsValue::Null) | None | Some(JsValue::Undefined) => None,
        Some(other) => Some(normalize_root(
            &other.stringify().unwrap_or_else(|| "undefined".to_owned()),
            root,
        )),
    };

    let (actual_ret, actual_error) = match actual {
        Ok(Some(value)) => (
            Some(normalize_root(
                &value.stringify().unwrap_or_else(|| "undefined".to_owned()),
                root,
            )),
            None,
        ),
        Ok(None) => (None, None),
        Err(error) => (None, Some(normalize_root(error, root))),
    };

    if actual_ret != expected_ret {
        mismatches.push(format!(
            "{label} 返回值：\n    Node: {}\n    Rust: {}",
            show_text(expected_ret.as_deref()),
            show_text(actual_ret.as_deref())
        ));
    }
    if actual_error != expected_error {
        mismatches.push(format!(
            "{label} 错误：\n    Node: {}\n    Rust: {}",
            show_text(expected_error.as_deref()),
            show_text(actual_error.as_deref())
        ));
    }
}

fn show_text(value: Option<&str>) -> String {
    match value {
        Some(text) => text.to_owned(),
        None => "<undefined>".to_owned(),
    }
}

// ---- 文件树 ----

fn compare_trees(root: &Path, recording: &JsValue, mismatches: &mut Vec<String>) {
    let tree = read_tree(root);
    let expected_files = recording.get("files").and_then(JsValue::as_object);
    let mut expected_paths = Vec::new();
    if let Some(files) = expected_files {
        for (path, entry) in files.iter() {
            expected_paths.push(path.to_owned());
            let expected_bytes = expected_file_bytes(entry);
            match tree.get(path) {
                None => mismatches.push(format!("文件 `{path}`：Node 有，Rust 没有")),
                Some(actual) => {
                    let actual_bytes = normalize_bytes(actual, root);
                    if expected_bytes != actual_bytes {
                        mismatches.push(format!(
                            "文件 `{path}`：{}\n{}",
                            first_difference(&expected_bytes, &actual_bytes),
                            describe_bytes(&expected_bytes, &actual_bytes)
                        ));
                    }
                }
            }
        }
    }
    for path in tree.keys() {
        if !expected_paths.contains(path) {
            mismatches.push(format!(
                "文件 `{path}`：Rust 多写了一个（Node 没有）\n    内容：{:?}",
                String::from_utf8_lossy(&tree[path])
            ));
        }
    }
}

fn read_tree(root: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    walk(root, "", &mut out);
    out
}

fn walk(directory: &Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>) {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let relative = if prefix.is_empty() {
            entry.file_name().to_string_lossy().into_owned()
        } else {
            format!("{prefix}/{}", entry.file_name().to_string_lossy())
        };
        let path = entry.path();
        if path.is_dir() {
            walk(&path, &relative, out);
        } else {
            out.insert(relative, std::fs::read(&path).unwrap_or_default());
        }
    }
}

fn expected_file_bytes(entry: &JsValue) -> Vec<u8> {
    if let Some(JsValue::String(text)) = entry.get("utf8") {
        return text.to_string_lossy().into_bytes();
    }
    if let Some(JsValue::String(base64)) = entry.get("base64") {
        return decode_base64(&base64.to_string_lossy());
    }
    Vec::new()
}

fn normalize_bytes(bytes: &[u8], root: &Path) -> Vec<u8> {
    match std::str::from_utf8(bytes) {
        Ok(text) => normalize_root(text, root).into_bytes(),
        Err(_) => bytes.to_vec(),
    }
}

fn first_difference(expected: &[u8], actual: &[u8]) -> String {
    let offset = expected
        .iter()
        .zip(actual)
        .position(|(left, right)| left != right)
        .unwrap_or_else(|| expected.len().min(actual.len()));
    format!(
        "第一个差异在字节偏移 {offset}（Node {} 字节 / Rust {} 字节）",
        expected.len(),
        actual.len()
    )
}

fn describe_bytes(expected: &[u8], actual: &[u8]) -> String {
    let offset = expected
        .iter()
        .zip(actual)
        .position(|(left, right)| left != right)
        .unwrap_or_else(|| expected.len().min(actual.len()));
    let window = |bytes: &[u8]| {
        let start = offset.saturating_sub(40);
        let end = (offset + 40).min(bytes.len());
        String::from_utf8_lossy(&bytes[start..end])
            .escape_debug()
            .to_string()
    };
    format!(
        "    Node: …{}\n    Rust: …{}",
        window(expected),
        window(actual)
    )
}

fn decode_base64(text: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut accumulator = 0u32;
    let mut bits = 0u32;
    for byte in text.bytes() {
        let Some(value) = (match byte {
            b'A'..=b'Z' => Some(byte - b'A'),
            b'a'..=b'z' => Some(byte - b'a' + 26),
            b'0'..=b'9' => Some(byte - b'0' + 52),
            b'+' | b'-' => Some(62),
            b'/' | b'_' => Some(63),
            _ => None,
        }) else {
            continue;
        };
        accumulator = (accumulator << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((accumulator >> bits) & 0xFF) as u8);
            accumulator &= (1 << bits) - 1;
        }
    }
    out
}
