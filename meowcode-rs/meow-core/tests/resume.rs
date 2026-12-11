//! 中断 / 恢复契约（`fixtures/resume/`）：用真实的 `recover_session` 重放 Node 录下的场景。
//!
//! 比什么（全部逐字节）：
//! - **恢复前后的整份会话文件**：`before` 是进程被杀那一刻的原始字节，`after` 是真实
//!   `recoverSession` 跑完后的原始字节（补 user / 审批拒绝 / tool 配对 / 半截回答 /
//!   `turn_end(interrupted)` / 压缩收尾 / `recovery` 记录的顺序与键序全在里面）；
//! - **恢复后的内存状态**：`RecoveryResult` 的 `JSON.stringify` 原文（`recoveryJson`）；
//! - **partial 的存亡**：恢复前 `.partial/<会话 id>.json` 的原文由 fixture 提供，恢复后必须被删掉；
//! - **目录树**：`.partial/` 目录留下、里面清空；
//! - **幂等**：第二次恢复不写任何东西、不再消耗 id / 时间戳。
//!
//! 确定性：恢复阶段消耗的 uuid / 时间戳按 fixture 的 `recoveryIds` / `recoveryDates` 回放；
//! 队列耗尽或多出一个都会 panic。会话文件名不影响字节，统一用 `session.jsonl`。
//!
//! 覆盖的场景（`scripts/rust-resume-contract.mjs` 定义）：`stream-interrupt` / `tool-killed` /
//! `resume-open` / `resume-complete` / `dangling-user` / `partial-already-persisted`。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use meow_core::resume::{RecoveryResult, recover_session};
use meow_session::env::{Clock, IdSource};
use meow_session::{SessionStore, StoreEnv};
use serde_json::Value;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("fixtures")
        .join("resume")
}

fn load_cases() -> Value {
    let text =
        std::fs::read_to_string(fixture_dir().join("cases.json")).expect("读不到 cases.json");
    serde_json::from_str(&text).expect("cases.json 不是合法 JSON")
}

fn load_recorded(name: &str) -> Value {
    let path = fixture_dir().join("node").join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("读不到 {}：{error}", path.display()));
    serde_json::from_str(&text).expect("resume fixture 不是合法 JSON")
}

// ---- 脚本化的 id / 时钟：与 fixture 里恢复阶段消耗的序列一一对应 ----

struct SharedIds {
    queue: Arc<Mutex<VecDeque<String>>>,
}

impl IdSource for SharedIds {
    fn next_uuid(&mut self) -> String {
        self.queue
            .lock()
            .expect("uuid 队列锁中毒")
            .pop_front()
            .expect("uuid 队列耗尽：恢复多消耗了一个 randomUUID()")
    }
}

struct ScriptedClock {
    dates: VecDeque<String>,
}

impl Clock for ScriptedClock {
    fn now_iso(&mut self) -> String {
        self.dates
            .pop_front()
            .expect("时间戳队列耗尽：恢复多消耗了一个 new Date()")
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("meow-core-resume-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("建临时目录失败");
    dir
}

fn strings(value: &Value, key: &str) -> Vec<String> {
    value[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} 不是数组"))
        .iter()
        .map(|item| item.as_str().expect("数组元素不是字符串").to_owned())
        .collect()
}

fn assert_eq_text(label: &str, expected: &str, actual: &str) {
    if expected == actual {
        return;
    }
    let index = expected
        .char_indices()
        .zip(actual.char_indices())
        .find(|((_, left), (_, right))| left != right)
        .map(|((index, _), _)| index)
        .unwrap_or_else(|| expected.len().min(actual.len()));
    let window = |text: &str| -> String {
        let mut start = index.saturating_sub(160).min(text.len());
        while start > 0 && !text.is_char_boundary(start) {
            start -= 1;
        }
        let mut end = (index + 240).min(text.len());
        while end > start && !text.is_char_boundary(end) {
            end -= 1;
        }
        text[start..end].to_owned()
    };
    panic!(
        "{label} 不一致（第 {index} 字节）：\n期望 …{}…\n实际 …{}…",
        window(expected),
        window(actual),
    );
}

fn run_case(name: &str) {
    let fixture = load_recorded(name);
    let root = temp_dir(name);
    let sessions = root.join("sessions");
    std::fs::create_dir_all(&sessions).expect("建 sessions 目录失败");
    let session_file = sessions.join("session.jsonl");
    std::fs::write(
        &session_file,
        fixture["before"].as_str().expect("before 不是字符串"),
    )
    .expect("写 before 失败");

    let session_id = fixture["sessionId"].as_str().expect("sessionId 不是字符串");
    let partial_path = sessions.join(".partial").join(format!("{session_id}.json"));
    match fixture["partialBefore"].as_str() {
        Some(partial) => {
            std::fs::create_dir_all(sessions.join(".partial")).expect("建 .partial 失败");
            std::fs::write(&partial_path, partial).expect("写 partial 失败");
        }
        None => assert!(
            !partial_path.exists(),
            "{name}: 没录到 partial 却在磁盘上找到了"
        ),
    }
    // `.partial/` 目录由 partial 写创建，清理只删文件、不删目录：录制时留下的空目录要在
    // 恢复前重建，才能逐项比对恢复后的目录树。
    if fixture["tree"]["dirs"]
        .as_array()
        .is_some_and(|dirs| dirs.iter().any(|dir| dir == ".partial"))
    {
        std::fs::create_dir_all(sessions.join(".partial")).expect("建 .partial 失败");
    }

    let queue: Arc<Mutex<VecDeque<String>>> =
        Arc::new(Mutex::new(strings(&fixture, "recoveryIds").into()));
    let env = StoreEnv::new(
        Box::new(SharedIds {
            queue: Arc::clone(&queue),
        }),
        Box::new(ScriptedClock {
            dates: strings(&fixture, "recoveryDates").into(),
        }),
    );
    let mut store = SessionStore::load_with(&session_file, env).expect("加载 before 失败");

    let result: RecoveryResult = recover_session(
        &mut store,
        &mut SharedIds {
            queue: Arc::clone(&queue),
        },
    )
    .expect("recover_session 失败");
    assert_eq_text(
        &format!("{name}: recoveryJson"),
        fixture["recoveryJson"]
            .as_str()
            .expect("recoveryJson 不是字符串"),
        &result.to_json_string(),
    );
    assert!(
        queue.lock().expect("锁中毒").is_empty(),
        "{name}: 恢复后 uuid 队列还剩值（少消耗了 id）"
    );

    let after = std::fs::read_to_string(&session_file).expect("读 after 失败");
    assert_eq_text(
        &format!("{name}: after"),
        fixture["after"].as_str().expect("after 不是字符串"),
        &after,
    );

    assert!(!partial_path.exists(), "{name}: 恢复后 partial 还在");
    assert!(
        fixture["partialAfter"].is_null(),
        "{name}: fixture 里 partialAfter 不是 null"
    );

    // 目录树：`.partial/` 目录（如果录到）必须还在；会话文件用占位符比。
    let tree = &fixture["tree"];
    let mut dirs: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(&sessions).expect("读 sessions 失败") {
        let entry = entry.expect("目录项");
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.path().is_dir() {
            if name == ".partial" {
                let nested: Vec<_> = std::fs::read_dir(entry.path())
                    .expect("读 .partial 失败")
                    .collect();
                assert!(
                    nested.is_empty(),
                    "{name}: .partial 里留下了 {} 个文件",
                    nested.len()
                );
            }
            dirs.push(name.clone());
        } else if name == "session.jsonl" {
            files.push("<sessionFile>".to_owned());
        } else {
            files.push(name);
        }
    }
    dirs.sort();
    files.sort();
    assert_eq!(dirs, strings(tree, "dirs"), "{name}: 目录树不一致");
    assert_eq!(files, strings(tree, "files"), "{name}: 文件列表不一致");

    // 幂等：再恢复一次不写任何东西
    let entries_before = store.entries().len();
    let second =
        recover_session(&mut store, &mut SharedIds { queue }).expect("第二次 recover_session 失败");
    assert!(!second.recovered, "{name}: 第二次恢复又写了东西");
    assert!(second.actions.is_empty(), "{name}: 第二次恢复又有 actions");
    assert_eq!(
        store.entries().len(),
        entries_before,
        "{name}: 第二次恢复改了内存条目"
    );
    assert_eq_text(
        &format!("{name}: 第二次恢复后"),
        &after,
        &std::fs::read_to_string(&session_file).expect("再读 after 失败"),
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn stream_interrupt_is_already_closed_by_the_runtime() {
    run_case("stream-interrupt");
}

#[test]
fn turn_killed_during_tool_execution_repairs_the_missing_result() {
    run_case("tool-killed");
}

#[test]
fn open_session_gets_the_full_recovery_treatment() {
    run_case("resume-open");
}

#[test]
fn usage_anchor_counts_only_the_effective_messages() {
    run_case("resume-usage-anchor");
}

#[test]
fn completed_session_is_left_byte_for_byte_untouched() {
    let fixture = load_recorded("resume-complete");
    assert!(
        fixture["recoveryIds"]
            .as_array()
            .expect("recoveryIds")
            .is_empty(),
        "正常结束的会话不该消耗 id"
    );
    run_case("resume-complete");
}

#[test]
fn dangling_user_message_gets_a_recovered_turn_end() {
    run_case("dangling-user");
}

#[test]
fn already_persisted_partial_is_not_duplicated() {
    run_case("partial-already-persisted");
}

#[test]
fn every_case_in_cases_json_has_a_fixture() {
    let cases = load_cases();
    let names: Vec<&str> = cases["cases"]
        .as_array()
        .expect("cases 不是数组")
        .iter()
        .map(|case| case["name"].as_str().expect("用例缺 name"))
        .collect();
    assert_eq!(
        names,
        vec![
            "stream-interrupt",
            "tool-killed",
            "resume-open",
            "resume-usage-anchor",
            "resume-complete",
            "dangling-user",
            "partial-already-persisted",
        ]
    );
    for name in names {
        let path = fixture_dir().join("node").join(format!("{name}.json"));
        assert!(path.exists(), "缺 fixture：{}", path.display());
    }
}
