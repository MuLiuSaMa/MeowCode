//! 召回 / 信号 / 整理计划的契约测试。
//!
//! fixtures 由 `node scripts/rust-learning-contract.mjs record-extra` 用真实 Node 函数录制：
//!
//! - `fixtures/learning/recall/`：trigger 匹配、置信度排序、3 条 / 600 码元剪裁、
//!   用户模型段、注记与指纹；
//! - `fixtures/learning/signals/`：纠错、错误签名、轨迹聚合、恢复对、隐式分、
//!   对照组与 outcome 记录；
//! - `fixtures/learning/consolidate/`：两套系统提示词、现有知识消息、trigger 清洗、
//!   模型产出清洗、整理门禁（真实 `LearningController.consolidate` 的可观察结果）。
//!
//! 每一步按 `JSON.stringify` 文本逐字符比；未定义记成 `ret: null`（真正的 `null`
//! 是字符串 `"null"`）。`buildOutcomeRecord` 的 `Date.now()` 由用例里的 `nowMs`
//! 传入，`toISOString()` 用录制下来的脚本时钟回放。

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use meow_learning::consolidate::{
    ConsolidateDecision, ExistingKnowledge, ExistingSkill, LearningMode, LearningPromptInput,
    build_consolidation_plan, build_learning_user_prompt, clean_learning_ops, consolidate_gate,
    normalize_trigger, system_prompt_for,
};
use meow_learning::recall::{
    RecallContext, build_learned_preferences_section, build_recall_note, format_learning_notice,
    glob_to_regexp, match_guidelines, recall_key, summarize_traits,
};
use meow_learning::signals::{
    CommandFingerprint, LearningSignal, OutcomeInput, OutcomeStatus, TurnTrace,
    build_outcome_record, compute_implicit_score, derive_recovery_pairs, detect_signals,
    extract_error_signature, hash_session_turn, is_control_group_holdout, is_user_correction,
    looks_like_learned_skill_path, record_tool_call, repeated_failures, short_path,
    skill_name_from_path,
};
use meow_learning::{js_to_number, js_to_string};
use meow_session::env::Clock;
use meow_session::json::{JsObject, JsString, JsValue};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/learning");
const ROOT_PLACEHOLDER: &str = "<root>";

struct ScriptedClock {
    dates: VecDeque<String>,
    used: usize,
}

impl Clock for ScriptedClock {
    fn now_iso(&mut self) -> String {
        self.used += 1;
        self.dates
            .pop_front()
            .expect("Rust 比 Node 多要了一个时间戳")
    }
}

#[test]
fn recall_matches_the_node_recording() {
    assert_group("recall");
}

#[test]
fn signals_match_the_node_recording() {
    assert_group("signals");
}

#[test]
fn consolidation_matches_the_node_recording() {
    assert_group("consolidate");
}

#[test]
fn consolidation_plan_uses_the_idle_prompt() {
    let profile = JsValue::parse(r#"{"version":1,"traits":[],"updatedAt":""}"#).unwrap();
    let guidelines = JsValue::parse(r#"{"version":1,"items":[],"updatedAt":""}"#).unwrap();
    let plan = build_consolidation_plan(
        ExistingKnowledge {
            profile: &profile,
            guidelines: &guidelines,
            skills: &[],
            max_skills: 20.0,
        },
        "USER: hi",
        "2026-01-01",
    );
    assert_eq!(plan.mode, LearningMode::Idle);
    assert_eq!(plan.system, system_prompt_for(LearningMode::Idle));
    assert!(plan.user.contains("Conversation:\n\nUSER: hi"));
    assert!(plan.user.contains("Existing profile traits: none yet."));
}

fn assert_group(group: &str) {
    let directory = PathBuf::from(FIXTURES).join(group);
    let cases = load_json(&directory.join("cases.json"));
    let cases = cases
        .get("cases")
        .and_then(JsValue::as_array)
        .expect("cases.json 里要有 cases 数组");
    assert!(!cases.is_empty());
    let mut failures = Vec::new();
    for case in cases {
        let name = string_field(case, "name");
        let recording = load_json(&directory.join(format!("{name}.json")));
        if let Err(failure) = run_case(group, case, &recording) {
            failures.push(failure);
        }
    }
    assert!(
        failures.is_empty(),
        "{group}: {} 条用例与 Node 录制不一致：\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

fn run_case(group: &str, case: &JsValue, recording: &JsValue) -> Result<(), String> {
    let name = string_field(case, "name");
    let ops = case
        .get("ops")
        .and_then(JsValue::as_array)
        .ok_or_else(|| format!("{name}: 缺少 ops"))?;
    let steps = recording
        .get("steps")
        .and_then(JsValue::as_array)
        .ok_or_else(|| format!("{name}: 录制缺少 steps"))?;
    if ops.len() != steps.len() {
        return Err(format!(
            "{name}: op 数 {} 与录制步数 {} 不一致",
            ops.len(),
            steps.len()
        ));
    }
    let root = PathBuf::from("C:/meow-learning-fixture/root");
    for (index, (raw_op, step)) in ops.iter().zip(steps).enumerate() {
        let expanded = expand(raw_op);
        let op = &expanded;
        let op_name = string_field(op, "op");
        let recorded_op = string_field(step, "op");
        if op_name != recorded_op {
            return Err(format!(
                "{name}[{index}]: op {op_name} 与录制 {recorded_op} 不一致"
            ));
        }
        let dates: Vec<String> = step
            .get("dates")
            .and_then(JsValue::as_array)
            .unwrap_or(&[])
            .iter()
            .map(js_to_string)
            .collect();
        let mut clock = ScriptedClock {
            dates: dates.iter().cloned().collect(),
            used: 0,
        };
        let value = invoke(group, op, &root, &mut clock)
            .map_err(|error| format!("{name}[{index}] ({op_name}): {error}"))?;
        if op_name != "consolidateGate" && clock.used != dates.len() {
            return Err(format!(
                "{name}[{index}] ({op_name}): 时间戳消耗 {} 次，录制 {} 次",
                clock.used,
                dates.len()
            ));
        }
        let expected = step.get("ret").cloned().unwrap_or(JsValue::Null);
        match (value, expected) {
            (None, JsValue::Null) => {}
            (Some(value), JsValue::String(expected)) => {
                let actual = value.stringify().unwrap_or_default();
                if actual != expected.to_string_lossy() {
                    return Err(format!(
                        "{name}[{index}] ({op_name}):\n  Rust: {actual}\n  Node: {expected}"
                    ));
                }
            }
            (actual, expected) => {
                return Err(format!(
                    "{name}[{index}] ({op_name}): 返回形状不一致：Rust {actual:?} / Node {expected:?}"
                ));
            }
        }
    }
    Ok(())
}

fn invoke(
    group: &str,
    op: &JsValue,
    root: &Path,
    clock: &mut ScriptedClock,
) -> Result<Option<JsValue>, String> {
    let name = string_field(op, "op");
    match group {
        "recall" => invoke_recall(&name, op),
        "signals" => invoke_signals(&name, op, root, clock),
        "consolidate" => invoke_consolidate(&name, op),
        other => Err(format!("未知用例组：{other}")),
    }
}

fn invoke_recall(name: &str, op: &JsValue) -> Result<Option<JsValue>, String> {
    let value = match name {
        "learnedPreferences" => build_learned_preferences_section(field(op, "profile"))
            .map(|text| JsValue::from(text.as_str())),
        "summarizeTraits" => Some(summarize_traits(
            field(op, "traits")
                .as_array()
                .ok_or_else(|| "traits 不是数组".to_owned())?,
        )),
        "globTest" => {
            let pattern = string_field(op, "pattern");
            let candidates = field(op, "candidates")
                .as_array()
                .ok_or_else(|| "candidates 不是数组".to_owned())?;
            match glob_to_regexp(&pattern) {
                Some(regex) => Some(JsValue::Array(
                    candidates
                        .iter()
                        .map(|candidate| JsValue::Bool(regex.is_match(&js_to_string(candidate))))
                        .collect(),
                )),
                None => Some(JsValue::Null),
            }
        }
        "matchGuidelines" => {
            let items = field(op, "items")
                .as_array()
                .ok_or_else(|| "items 不是数组".to_owned())?;
            let context = context_from_json(field(op, "context"));
            Some(JsValue::Array(match_guidelines(items, &context)))
        }
        "recallNote" => build_recall_note(guidelines(op)).map(|text| JsValue::from(text.as_str())),
        "learningNotice" => {
            let applied = field(op, "applied")
                .as_array()
                .ok_or_else(|| "applied 不是数组".to_owned())?
                .iter()
                .map(js_to_string)
                .collect::<Vec<_>>();
            format_learning_notice(&applied).map(|text| JsValue::from(text.as_str()))
        }
        "recallKey" => Some(JsValue::from(recall_key(guidelines(op)))),
        other => return Err(format!("未支持的 recall op：{other}")),
    };
    Ok(value)
}

fn invoke_signals(
    name: &str,
    op: &JsValue,
    root: &Path,
    clock: &mut ScriptedClock,
) -> Result<Option<JsValue>, String> {
    let value = match name {
        "isUserCorrection" => Some(JsValue::Bool(is_user_correction(&string_field(op, "text")))),
        "extractErrorSignature" => Some(
            extract_error_signature(&string_field(op, "text"))
                .map_or(JsValue::Null, |text| JsValue::from(text.as_str())),
        ),
        "recordToolCalls" => Some(build_trace(op).to_json()),
        "detectSignals" => {
            let trace = match op.get("trace") {
                Some(trace) if !matches!(trace, JsValue::Undefined) => trace_from_json(trace),
                _ => build_trace(op),
            };
            Some(JsValue::Array(
                detect_signals(&trace)
                    .iter()
                    .map(LearningSignal::to_json)
                    .collect(),
            ))
        }
        "deriveRecoveryPairs" => Some(JsValue::Array(
            derive_recovery_pairs(&fingerprints(op))
                .iter()
                .map(|pair| {
                    let mut entry = JsObject::new();
                    entry.set("failed", JsValue::from(pair.failed.as_str()));
                    entry.set("recovered", JsValue::from(pair.recovered.as_str()));
                    JsValue::Object(entry)
                })
                .collect(),
        )),
        "repeatedFailures" => Some(JsValue::Array(
            repeated_failures(&fingerprints(op))
                .iter()
                .map(meow_learning::signals::RepeatedFailure::to_json)
                .collect(),
        )),
        "computeImplicitScore" => {
            let status = OutcomeStatus::parse(&string_field(op, "status"))
                .ok_or_else(|| "非法 status".to_owned())?;
            Some(JsValue::Number(compute_implicit_score(
                status,
                number_field(op, "toolErrors") as usize,
                matches!(op.get("userCorrected"), Some(JsValue::Bool(true))),
            )))
        }
        "hashSessionTurn" => Some(JsValue::Number(f64::from(hash_session_turn(
            &string_field(op, "sessionId"),
            number_field(op, "turnIndex"),
        )))),
        "isControlGroupHoldout" => Some(JsValue::Bool(is_control_group_holdout(
            &string_field(op, "sessionId"),
            number_field(op, "turnIndex"),
        ))),
        "buildOutcomeRecord" => {
            let session_id = string_field(field(op, "input"), "sessionId");
            let recalled: Vec<String> = string_array(field(op, "input"), "recalledIds");
            let trace = trace_from_json(field(field(op, "input"), "trace"));
            let input = OutcomeInput {
                session_id: &session_id,
                turn_index: number_field(field(op, "input"), "turnIndex"),
                status: OutcomeStatus::parse(&string_field(field(op, "input"), "status"))
                    .unwrap_or(OutcomeStatus::Completed),
                trace: &trace,
                recalled_ids: &recalled,
                user_corrected: matches!(
                    field(op, "input").get("userCorrected"),
                    Some(JsValue::Bool(true))
                ),
                holdout: matches!(field(op, "input").get("holdout"), Some(JsValue::Bool(true))),
            };
            Some(build_outcome_record(
                &input,
                number_field(op, "nowMs"),
                clock,
            ))
        }
        "skillNameFromPath" => Some(
            skill_name_from_path(&string_field(op, "path"))
                .map_or(JsValue::Null, |text| JsValue::from(text.as_str())),
        ),
        "looksLikeLearnedSkillPath" => Some(JsValue::Bool(looks_like_learned_skill_path(
            &string_field(op, "path"),
        ))),
        "shortPath" => {
            let root_path = substitute(&string_field(op, "root"), root);
            let target = substitute(&string_field(op, "target"), root);
            let result = short_path(Path::new(&root_path), Path::new(&target));
            Some(JsValue::from(result.replace(&root_path, ROOT_PLACEHOLDER)))
        }
        other => return Err(format!("未支持的 signals op：{other}")),
    };
    Ok(value)
}

fn invoke_consolidate(name: &str, op: &JsValue) -> Result<Option<JsValue>, String> {
    let value = match name {
        "systemPromptFor" => {
            let mode = match string_field(op, "mode").as_str() {
                "turn" => LearningMode::Turn,
                "idle" => LearningMode::Idle,
                other => return Err(format!("未知模式：{other}")),
            };
            Some(JsValue::from(system_prompt_for(mode)))
        }
        "buildLearningUserPrompt" => {
            let existing = field(op, "existing");
            let skills: Vec<ExistingSkill> = field(existing, "skills")
                .as_array()
                .ok_or_else(|| "skills 不是数组".to_owned())?
                .iter()
                .map(|skill| ExistingSkill {
                    name: string_field(skill, "name"),
                    description: string_field(skill, "description"),
                    status: string_field(skill, "status"),
                })
                .collect();
            let signals = signals_from_json(field(op, "signals"));
            let transcript = string_field(op, "transcript");
            let today = string_field(op, "today");
            let input = LearningPromptInput {
                transcript: &transcript,
                signals: &signals,
                existing: ExistingKnowledge {
                    profile: field(existing, "profile"),
                    guidelines: field(existing, "guidelines"),
                    skills: &skills,
                    max_skills: number_field(existing, "maxSkills"),
                },
                today: &today,
            };
            Some(JsValue::from(build_learning_user_prompt(&input)))
        }
        "normalizeTrigger" => match normalize_trigger(field(op, "value")) {
            Some(trigger) => Some(JsValue::Object(trigger)),
            None => Some(JsValue::Null),
        },
        "consolidationPlan" => {
            let existing = field(op, "existing");
            let skills: Vec<ExistingSkill> = field(existing, "skills")
                .as_array()
                .ok_or_else(|| "skills 不是数组".to_owned())?
                .iter()
                .map(|skill| ExistingSkill {
                    name: string_field(skill, "name"),
                    description: string_field(skill, "description"),
                    status: string_field(skill, "status"),
                })
                .collect();
            let transcript = string_field(op, "transcript");
            let today = string_field(op, "today");
            let plan = build_consolidation_plan(
                ExistingKnowledge {
                    profile: field(existing, "profile"),
                    guidelines: field(existing, "guidelines"),
                    skills: &skills,
                    max_skills: number_field(existing, "maxSkills"),
                },
                &transcript,
                &today,
            );
            let mut object = JsObject::new();
            object.set("system", JsValue::from(plan.system));
            object.set("user", JsValue::from(plan.user.as_str()));
            Some(JsValue::Object(object))
        }
        "cleanLearningOps" => Some(JsValue::Array(
            clean_learning_ops(&string_field(op, "raw"))
                .iter()
                .map(|planned| planned.to_json())
                .collect(),
        )),
        "consolidateGate" => {
            let enabled = matches!(op.get("enabled"), Some(JsValue::Bool(true)));
            let busy = matches!(op.get("busy"), Some(JsValue::Bool(true)));
            let transcript = string_field(op, "transcript");
            let ledger_count = number_field(op, "ledgerCount");
            let budget_available = ledger_count < 40.0;
            let decision = consolidate_gate(enabled, busy, &transcript, budget_available);
            let ran = decision == ConsolidateDecision::Proceed;
            let mut object = JsObject::new();
            object.set("ran", JsValue::Bool(ran));
            object.set(
                "dailyCount",
                JsValue::Number(if ran {
                    ledger_count + 1.0
                } else {
                    ledger_count
                }),
            );
            Some(JsValue::Object(object))
        }
        other => return Err(format!("未支持的 consolidate op：{other}")),
    };
    Ok(value)
}

fn build_trace(op: &JsValue) -> TurnTrace {
    let mut trace = TurnTrace::new();
    if let Some(texts) = field(op, "userTexts").as_array() {
        trace.user_texts = texts.iter().map(js_to_string).collect();
    }
    if let Some(calls) = field(op, "calls").as_array() {
        for call in calls {
            let args = field(call, "args");
            let output = call.get("output").and_then(JsValue::as_string);
            record_tool_call(
                &mut trace,
                &string_field(call, "name"),
                args,
                matches!(call.get("ok"), Some(JsValue::Bool(true))),
                output.and_then(JsString::to_utf8).as_deref(),
            );
        }
    }
    trace
}

fn trace_from_json(value: &JsValue) -> TurnTrace {
    TurnTrace {
        tool_calls: number_field(value, "toolCalls") as usize,
        tool_errors: number_field(value, "toolErrors") as usize,
        command_fingerprints: value
            .get("commandFingerprints")
            .and_then(JsValue::as_array)
            .unwrap_or(&[])
            .iter()
            .map(|fingerprint| CommandFingerprint {
                command: string_field(fingerprint, "command"),
                exit_code: number_field(fingerprint, "exitCode"),
            })
            .collect(),
        error_signatures: string_array(value, "errorSignatures"),
        skill_reads: string_array(value, "skillReads"),
        user_texts: string_array(value, "userTexts"),
    }
}

fn signals_from_json(value: &JsValue) -> Vec<LearningSignal> {
    value
        .as_array()
        .unwrap_or(&[])
        .iter()
        .filter_map(|signal| {
            let detail = string_field(signal, "detail");
            match string_field(signal, "type").as_str() {
                "correction" => Some(LearningSignal::Correction { detail }),
                "explicit_save" => Some(LearningSignal::ExplicitSave { detail }),
                "command_failure" => Some(LearningSignal::CommandFailure { detail }),
                "recovery" => Some(LearningSignal::Recovery { detail }),
                "heavy_turn" => Some(LearningSignal::HeavyTurn { detail }),
                "skill_recall" => Some(LearningSignal::SkillRecall { detail }),
                _ => None,
            }
        })
        .collect()
}

fn context_from_json(value: &JsValue) -> RecallContext {
    RecallContext {
        text: string_field(value, "text"),
        commands: string_array(value, "commands"),
        errors: string_array(value, "errors"),
    }
}

fn guidelines(op: &JsValue) -> &[JsValue] {
    field(op, "guidelines").as_array().unwrap_or(&[])
}

fn fingerprints(op: &JsValue) -> Vec<CommandFingerprint> {
    field(op, "fingerprints")
        .as_array()
        .unwrap_or(&[])
        .iter()
        .map(|fingerprint| CommandFingerprint {
            command: string_field(fingerprint, "command"),
            exit_code: number_field(fingerprint, "exitCode"),
        })
        .collect()
}

fn load_json(path: &Path) -> JsValue {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("读不到 {}：{error}", path.display()));
    JsValue::parse(&text).unwrap_or_else(|error| panic!("解析不了 {}：{error}", path.display()))
}

fn field<'a>(value: &'a JsValue, key: &str) -> &'a JsValue {
    value.get(key).unwrap_or(&JsValue::Undefined)
}

fn string_field(value: &JsValue, key: &str) -> String {
    value.get(key).map(js_to_string).unwrap_or_default()
}

fn string_array(value: &JsValue, key: &str) -> Vec<String> {
    value
        .get(key)
        .and_then(JsValue::as_array)
        .unwrap_or(&[])
        .iter()
        .map(js_to_string)
        .collect()
}

fn number_field(value: &JsValue, key: &str) -> f64 {
    value.get(key).map(js_to_number).unwrap_or(f64::NAN)
}

fn substitute(text: &str, root: &Path) -> String {
    text.replace(ROOT_PLACEHOLDER, &root.to_string_lossy())
}

/// `{"$repeat":[unit,count]}` / `{"$concat":[...]}`：与录制脚本同一份展开规则。
fn expand(value: &JsValue) -> JsValue {
    match value {
        JsValue::Array(items) => JsValue::Array(items.iter().map(expand).collect()),
        JsValue::Object(object) => {
            if let Some(spec) = object.get("$repeat") {
                let items = spec.as_array().unwrap_or(&[]);
                let unit = items.first().map(expand).unwrap_or(JsValue::Undefined);
                let count = items.get(1).map(js_to_number).unwrap_or(0.0) as usize;
                return JsValue::from(js_to_string(&unit).repeat(count));
            }
            if let Some(parts) = object.get("$concat") {
                let mut text = String::new();
                for part in parts.as_array().unwrap_or(&[]) {
                    text.push_str(&js_to_string(&expand(part)));
                }
                return JsValue::from(text);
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
