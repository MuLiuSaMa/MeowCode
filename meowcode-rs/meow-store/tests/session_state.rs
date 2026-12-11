//! `state.json` 契约测试：把 `scripts/rust-session-state-contract.mjs record` 用真实 Node
//! 服务端录下来的每一步 `state.json` 原始字节逐条回放比对。
//!
//! - 用例表：`meowcode-rs/fixtures/session-state/cases.json`
//! - 录制：`meowcode-rs/fixtures/session-state/node/<name>.json`
//!
//! 录制里每一步是一组原子操作（`remember` / `sideLast` / `clearSide` / `concurrent`），
//! 后面跟着这一步写完之后的文件字节。`updatedAt` 由录制时的固定时钟决定，回放用同一个值，
//! 所以 fixture 里不需要时间占位符。
//!
//! 唯一的归一化是 `<root>`：fixture 里出现路径的地方都换成测试自己的临时目录；反斜杠已经
//! 在录制时统一成正斜杠。

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};

use base64::Engine;
use meow_store::session_state::{SessionState, SessionStatePatch, SessionStateStore};
use serde_json::{Map, Value, json};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/session-state");
const ROOT_PLACEHOLDER: &str = "<root>";

static NEXT_DIR: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let suffix = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "meow-session-state-{tag}-{}-{suffix}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn read_json(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap())
        .unwrap_or_else(|error| panic!("{} 不是合法 JSON：{error}", path.display()))
}

/// `<root>` → 临时目录（正斜杠，与录制时的归一化一致）。
fn materialize(text: &str, root: &Path) -> String {
    let root = root.to_string_lossy().replace('\\', "/");
    text.replace(ROOT_PLACEHOLDER, &root)
}

/// `state.json` 的当前字节；不存在时 `None`。
fn state_text(sessions: &Path) -> Option<String> {
    match fs::read(sessions.join("state.json")) {
        Ok(bytes) => Some(String::from_utf8(bytes).expect("state.json 必须是 UTF-8")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => panic!("读 state.json 失败：{error}"),
    }
}

fn expected_text(snapshot: &Value, root: &Path) -> Option<String> {
    snapshot.get("raw").and_then(Value::as_str).map(|raw| {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(raw)
            .expect("fixture 的 raw 不是合法 base64");
        let text = String::from_utf8(bytes).expect("fixture 的 state.json 必须是 UTF-8");
        materialize(&text, root)
    })
}

/// `update()` 返回的只读视图 ↔ 录制里 state.json 解析出来的对象（去掉 `updatedAt`）。
fn state_fields(state: &SessionState) -> Value {
    let mut map = Map::new();
    map.insert("version".into(), json!(state.version));
    if let Some(path) = &state.last_session_file {
        map.insert("lastSessionFile".into(), json!(path));
    }
    if let Some(path) = &state.side_last_session_file {
        map.insert("sideLastSessionFile".into(), json!(path));
    }
    Value::Object(map)
}

fn recorded_fields(snapshot: &Value, root: &Path) -> Value {
    let Some(object) = snapshot.get("json").and_then(Value::as_object) else {
        return Value::Object(Map::new());
    };
    let mut map = Map::new();
    for key in ["version", "lastSessionFile", "sideLastSessionFile"] {
        if let Some(Value::String(path)) = object.get(key) {
            map.insert(key.to_owned(), json!(materialize(path, root)));
        } else if let Some(value) = object.get(key) {
            map.insert(key.to_owned(), value.clone());
        }
    }
    Value::Object(map)
}

#[derive(Clone)]
enum Op {
    Remember(String),
    SideLast(String),
    ClearSide,
}

fn parse_op(value: &Value, root: &Path) -> Op {
    let file = value
        .get("file")
        .and_then(Value::as_str)
        .map(|file| materialize(file, root));
    match value.get("op").and_then(Value::as_str) {
        Some("remember") => Op::Remember(file.expect("remember 缺 file")),
        Some("sideLast") => Op::SideLast(file.expect("sideLast 缺 file")),
        Some("clearSide") => Op::ClearSide,
        other => panic!("未知 op：{other:?}"),
    }
}

fn apply(store: &SessionStateStore, op: &Op) -> SessionState {
    match op {
        Op::Remember(file) => store
            .update(SessionStatePatch::last_session_file(file.clone()))
            .unwrap(),
        Op::SideLast(file) => store
            .update(SessionStatePatch::side_last_session_file(file.clone()))
            .unwrap(),
        Op::ClearSide => store
            .update(SessionStatePatch::clear_side_last_session_file())
            .unwrap(),
    }
}

#[test]
fn session_state_matches_the_node_recording_byte_for_byte() {
    let table = read_json(&Path::new(FIXTURES).join("cases.json"));
    let clock = table["clock"]
        .as_str()
        .expect("cases.json 缺 clock")
        .to_owned();
    let cases = table["cases"].as_array().expect("cases.json 缺 cases");
    assert!(cases.len() >= 11, "用例表看起来被截断了：{}", cases.len());

    let mut failures = Vec::new();
    for case in cases {
        let name = case["name"].as_str().expect("用例缺 name");
        if let Err(failure) = run_case(name, case, &clock) {
            failures.push(format!("{name}: {failure}"));
        }
    }
    assert!(
        failures.is_empty(),
        "{} / {} 条 state.json 用例与 Node 录制不一致：\n\n{}",
        failures.len(),
        cases.len(),
        failures.join("\n\n")
    );
}

fn run_case(name: &str, case: &Value, clock: &str) -> Result<(), String> {
    let recording = read_json(
        &Path::new(FIXTURES)
            .join("node")
            .join(format!("{name}.json")),
    );
    assert_eq!(recording["name"].as_str(), Some(name));

    let root = temp_dir(name);
    let sessions = root.join("sessions");
    fs::create_dir_all(&sessions).unwrap();

    let seed = if case["seedState"].is_null() {
        None
    } else {
        Some(materialize(
            case["seedState"].as_str().expect("seedState 必须是字符串"),
            &root,
        ))
    };
    if let Some(text) = &seed {
        fs::write(sessions.join("state.json"), text).unwrap();
    }

    let store = SessionStateStore::with_clock(&sessions, {
        let clock = clock.to_owned();
        move || clock.clone()
    });
    // 读不能落盘：Node 的 readSessionState 只读
    let _ = store.read();
    if state_text(&sessions) != seed {
        return Err(format!(
            "read() 改写了文件：seed={seed:?} now={:?}",
            state_text(&sessions)
        ));
    }

    let steps = recording["steps"].as_array().expect("录制缺 steps");
    for (index, step) in steps.iter().enumerate() {
        let ops = step["ops"].as_array().expect("step 缺 ops");
        let mut returned = None;
        if ops.len() == 1 && ops[0]["op"] == "concurrent" {
            let inner = ops[0]["ops"].as_array().expect("concurrent 缺 ops");
            let parsed: Vec<Op> = inner.iter().map(|op| parse_op(op, &root)).collect();
            run_concurrent(&store, &parsed);
        } else {
            for op in ops {
                returned = Some(apply(&store, &parse_op(op, &root)));
            }
        }

        let expected = expected_text(&step["state"], &root);
        let actual = state_text(&sessions);
        if actual != expected {
            return Err(format!(
                "第 {index} 步（{}）字节不一致：\n  want {expected:?}\n  got  {actual:?}",
                step["label"].as_str().unwrap_or("?")
            ));
        }
        if let Some(state) = returned {
            let want = recorded_fields(&step["state"], &root);
            let got = state_fields(&state);
            if got != want {
                return Err(format!(
                    "第 {index} 步（{}）返回结构不一致：\n  want {want}\n  got  {got}",
                    step["label"].as_str().unwrap_or("?")
                ));
            }
        }
    }

    let _ = fs::remove_dir_all(&root);
    Ok(())
}

/// 两条写真正并发：`updateSessionState` 的链不能丢字段。
fn run_concurrent(store: &SessionStateStore, ops: &[Op]) {
    let barrier = Barrier::new(ops.len());
    std::thread::scope(|scope| {
        for op in ops {
            let barrier = &barrier;
            scope.spawn(move || {
                barrier.wait();
                apply(store, op);
            });
        }
    });
}

// ---------------------------------------------------------------------------
// 读的边界：Node 的 readSessionState 永远不抛，坏形态一律回落 { version: 1 }
// ---------------------------------------------------------------------------

fn store_with_state(tag: &str, bytes: &[u8]) -> (PathBuf, SessionStateStore) {
    let root = temp_dir(tag);
    let sessions = root.join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    fs::write(sessions.join("state.json"), bytes).unwrap();
    let store = SessionStateStore::with_clock(&sessions, || "t".into());
    (root, store)
}

#[test]
fn read_falls_back_for_missing_and_broken_shapes() {
    let root = temp_dir("read-missing");
    let store = SessionStateStore::new(&root);
    assert_eq!(store.read(), SessionState::default());
    assert!(!root.join("state.json").exists());

    for (tag, bytes) in [
        ("empty", &b""[..]),
        ("null", b"null"),
        ("array", b"[]"),
        ("string", b"\"state\""),
        ("number", b"1"),
        ("bool", b"true"),
        ("truncated", b"{\"version\":1,\"lastSessionFile\":"),
        ("trailing", b"{\"version\":1} x"),
        ("bom", b"\xef\xbb\xbf{\"version\":1}"),
    ] {
        let (dir, store) = store_with_state(tag, bytes);
        assert_eq!(store.read(), SessionState::default(), "{tag}");
        let _ = fs::remove_dir_all(dir);
    }
}

#[test]
fn read_only_keeps_string_fields_and_forces_version_one() {
    let (dir, store) = store_with_state(
        "read-filter",
        br#"{"version":9,"lastSessionFile":"a.jsonl","sideLastSessionFile":5,"updatedAt":"1999-01-01T00:00:00.000Z","extra":true}"#,
    );
    assert_eq!(
        store.read(),
        SessionState {
            version: 1,
            last_session_file: Some("a.jsonl".into()),
            side_last_session_file: None,
        }
    );
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn read_decodes_invalid_utf8_with_replacement_like_node() {
    let (dir, store) = store_with_state("read-lossy", b"{\"lastSessionFile\":\"a\xFFb.jsonl\"}");
    assert_eq!(
        store.read().last_session_file.as_deref(),
        Some("a\u{FFFD}b.jsonl")
    );
    let _ = fs::remove_dir_all(dir);
}

// ---------------------------------------------------------------------------
// 写：键序、原子性、并发
// ---------------------------------------------------------------------------

#[test]
fn writes_compact_json_in_javascript_key_order() {
    let root = temp_dir("write-order");
    let store = SessionStateStore::with_clock(&root, || "2026-01-01T00:00:00.000Z".into());

    store
        .remember_side_session("D:/sessions/side/s.jsonl")
        .unwrap();
    assert_eq!(
        fs::read_to_string(root.join("state.json")).unwrap(),
        r#"{"version":1,"sideLastSessionFile":"D:/sessions/side/s.jsonl","updatedAt":"2026-01-01T00:00:00.000Z"}"#
    );

    // side 已经占了 updatedAt 前面的位置：后写的 lastSessionFile 追加在末尾
    let state = store
        .update(SessionStatePatch::last_session_file("D:/sessions/m.jsonl"))
        .unwrap();
    assert_eq!(
        state.last_session_file.as_deref(),
        Some("D:/sessions/m.jsonl")
    );
    assert_eq!(
        fs::read_to_string(root.join("state.json")).unwrap(),
        r#"{"version":1,"sideLastSessionFile":"D:/sessions/side/s.jsonl","updatedAt":"2026-01-01T00:00:00.000Z","lastSessionFile":"D:/sessions/m.jsonl"}"#
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn clearing_side_keeps_its_slot_for_the_next_write() {
    let root = temp_dir("write-clear");
    fs::write(
        root.join("state.json"),
        r#"{"version":1,"lastSessionFile":"a.jsonl","sideLastSessionFile":"old.jsonl"}"#,
    )
    .unwrap();
    let store = SessionStateStore::with_clock(&root, || "t".into());
    store.read();
    store.forget_side_session().unwrap();
    assert_eq!(
        fs::read_to_string(root.join("state.json")).unwrap(),
        r#"{"version":1,"lastSessionFile":"a.jsonl","updatedAt":"t"}"#
    );
    store.remember_side_session("new.jsonl").unwrap();
    assert_eq!(
        fs::read_to_string(root.join("state.json")).unwrap(),
        r#"{"version":1,"lastSessionFile":"a.jsonl","sideLastSessionFile":"new.jsonl","updatedAt":"t"}"#
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn concurrent_writers_do_not_lose_each_others_fields() {
    let root = temp_dir("write-concurrent");
    let store = Arc::new(SessionStateStore::with_clock(&root, || "t".into()));
    store.read();
    let barrier = Arc::new(Barrier::new(2));
    let writer = |store: Arc<SessionStateStore>, barrier: Arc<Barrier>, side: bool| {
        std::thread::spawn(move || {
            barrier.wait();
            for index in 0..100 {
                if side {
                    store
                        .remember_side_session(format!("side-{index}.jsonl"))
                        .unwrap();
                } else {
                    store
                        .remember_active_session(format!("main-{index}.jsonl"))
                        .unwrap();
                }
            }
        })
    };
    let first = writer(Arc::clone(&store), Arc::clone(&barrier), false);
    let second = writer(Arc::clone(&store), Arc::clone(&barrier), true);
    first.join().unwrap();
    second.join().unwrap();

    let text = fs::read_to_string(root.join("state.json")).unwrap();
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["lastSessionFile"], "main-99.jsonl");
    assert_eq!(parsed["sideLastSessionFile"], "side-99.jsonl");
    assert!(parsed["updatedAt"].is_string());
    // 只留目标文件，没有 tmp 残留
    let names: Vec<String> = fs::read_dir(&root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["state.json"]);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn update_merges_into_the_cached_read_state_not_a_fresh_read() {
    let root = temp_dir("write-cache");
    fs::write(
        root.join("state.json"),
        r#"{"version":1,"lastSessionFile":"first.jsonl"}"#,
    )
    .unwrap();
    let store = SessionStateStore::with_clock(&root, || "t".into());
    store.read();

    // Node 的 sessionState 已经在内存里：外部改写文件不会影响下一次合并
    fs::write(
        root.join("state.json"),
        r#"{"version":1,"lastSessionFile":"external.jsonl"}"#,
    )
    .unwrap();
    store.remember_side_session("side.jsonl").unwrap();
    assert_eq!(
        fs::read_to_string(root.join("state.json")).unwrap(),
        r#"{"version":1,"lastSessionFile":"first.jsonl","sideLastSessionFile":"side.jsonl","updatedAt":"t"}"#
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn readers_never_observe_a_partial_file() {
    let root = temp_dir("write-atomic");
    let store = SessionStateStore::with_clock(&root, || "t".into());
    store.remember_active_session("a.jsonl").unwrap();

    let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let reader = {
        let root = root.clone();
        let running = Arc::clone(&running);
        std::thread::spawn(move || {
            let mut reads = 0usize;
            while running.load(Ordering::Relaxed) {
                let text = match fs::read_to_string(root.join("state.json")) {
                    Ok(text) => text,
                    // Windows 的 replace 在极短窗口里可能查不到名字：跳过这一次
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => panic!("读 state.json 失败：{error}"),
                };
                let value: Value = serde_json::from_str(&text)
                    .unwrap_or_else(|error| panic!("读到半截文件：{text:?}（{error}）"));
                assert!(
                    value["lastSessionFile"] == "a.jsonl" || value["lastSessionFile"] == "b.jsonl"
                );
                reads += 1;
            }
            reads
        })
    };
    for _ in 0..100 {
        store.remember_active_session("b.jsonl").unwrap();
        store.remember_active_session("a.jsonl").unwrap();
    }
    running.store(false, Ordering::Relaxed);
    assert!(reader.join().unwrap() > 0);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn failed_write_still_advances_the_in_memory_state_like_node() {
    let root = temp_dir("write-failure");
    let store = SessionStateStore::with_clock(&root, || "t".into());
    store.read();
    // 目标位置是个目录：rename 必失败
    fs::create_dir(root.join("state.json")).unwrap();
    assert!(store.remember_active_session("a.jsonl").is_err());
    fs::remove_dir(root.join("state.json")).unwrap();

    // Node 在写盘前就更新了 sessionState：下一次写会把上一笔一起带上
    store.remember_side_session("s.jsonl").unwrap();
    assert_eq!(
        fs::read_to_string(root.join("state.json")).unwrap(),
        r#"{"version":1,"lastSessionFile":"a.jsonl","updatedAt":"t","sideLastSessionFile":"s.jsonl"}"#
    );
    let _ = fs::remove_dir_all(root);
}
