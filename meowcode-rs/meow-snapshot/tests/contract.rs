//! 快照 / 回滚契约重放：`node scripts/rust-snapshot-contract.mjs record` 录下的
//! 每一步结果、最终文件树、journal 原始字节与 blob 内容，这里逐条重放并比对。
//!
//! - 每一步的成功值按 `JSON.stringify` 的**原文**比较（键序本身是契约）；
//! - 失败按 `RewindError.code` + 文案逐字比；
//! - 文件树逐字节比（JSON 文件里的 `<root>` 是唯一归一化）；
//! - journal / blob 另有独立副本，直接比原始字节。

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use meow_snapshot::{
    ApplyRewindResult, Clock, DeriveFn, DerivedSession, RewindEnv, RewindError, RewindIds,
    RewindJournal, RewindMode, RewindPlan, RewindTrace, SessionEntry, SessionView, SnapshotFiles,
    SnapshotStore, SnapshotStoreOptions, SnapshotTarget, UndoPlan, apply_rewind, apply_undo,
    find_undoable, hash_file_bytes, plan_rewind, plan_undo, sha256_hex,
};
use serde::Deserialize;
use serde_json::{Map, Value};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../fixtures/snapshot");

#[derive(Deserialize)]
struct CaseTable {
    cases: Vec<CaseDef>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaseDef {
    name: String,
    clock_ms: i64,
    store: StoreSpec,
    #[serde(default)]
    sessions: BTreeMap<String, SessionView>,
    steps: Vec<Value>,
    #[serde(default)]
    env: EnvSpec,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct StoreSpec {
    dir: String,
    cwd: String,
    #[serde(default)]
    max_blob_bytes: Option<u64>,
    #[serde(default)]
    gc_interval: Option<u64>,
    #[serde(default)]
    keep_checkpoints: Option<usize>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct EnvSpec {
    #[serde(default)]
    plan_ids: Vec<String>,
    #[serde(default)]
    rewind_ids: Vec<String>,
}

#[derive(Deserialize)]
struct TreeEntry {
    path: String,
    bytes: u64,
    sha256: String,
}

/// 实际产出：成功值 / 原始文本 / 二进制 / 错误。
enum Actual {
    None,
    Json(Value),
    Text(String),
    Bytes(Vec<u8>),
    Error { code: String, message: String },
}

#[derive(Clone)]
struct SharedClock(Arc<AtomicI64>);

impl Clock for SharedClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::Relaxed)
    }
}

struct ScriptedIds {
    plans: VecDeque<String>,
    rewinds: VecDeque<String>,
}

impl RewindIds for ScriptedIds {
    fn next_plan_id(&mut self, _now_ms: i64) -> String {
        self.plans
            .pop_front()
            .expect("契约 env.planIds 已耗尽：重放的 planRewind/planUndo 次数比录制多")
    }

    fn next_rewind_id(&mut self, _now_ms: i64) -> String {
        self.rewinds
            .pop_front()
            .expect("契约 env.rewindIds 已耗尽：重放的 applyRewind 次数比录制多")
    }
}

struct Harness {
    root: PathBuf,
    store: SnapshotStore,
    store_spec: StoreSpec,
    sessions: BTreeMap<String, SessionView>,
    clock: Arc<AtomicI64>,
    shared_clock: SharedClock,
    ids: ScriptedIds,
    last_plan: Option<RewindPlan>,
    last_undo: Option<UndoPlan>,
    last_journal: Option<RewindJournal>,
    last_apply: Option<ApplyRewindResult>,
}

fn main_root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "meow-snapshot-contract-{}-{}",
        std::process::id(),
        name.replace('.', "-")
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn expand(text: &str, root: &Path) -> String {
    let root = root.to_string_lossy();
    text.replace("<root>", root.as_ref())
}

fn native(text: &str) -> String {
    #[cfg(windows)]
    {
        text.replace('/', "\\")
    }
    #[cfg(not(windows))]
    {
        text.to_owned()
    }
}

fn json_escape(text: &str) -> String {
    let quoted = serde_json::to_string(text).expect("字符串必须能序列化");
    quoted[1..quoted.len() - 1].to_owned()
}

fn replace_all(bytes: &[u8], needle: &[u8], replacement: &[u8]) -> Vec<u8> {
    if needle.is_empty() {
        return bytes.to_vec();
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut offset = 0;
    while let Some(index) = bytes[offset..]
        .windows(needle.len())
        .position(|window| window == needle)
    {
        let index = offset + index;
        out.extend_from_slice(&bytes[offset..index]);
        out.extend_from_slice(replacement);
        offset = index + needle.len();
    }
    out.extend_from_slice(&bytes[offset..]);
    out
}

fn to_placeholder(bytes: &[u8], root: &Path, json: bool) -> Vec<u8> {
    let needle = if json {
        json_escape(&root.to_string_lossy())
    } else {
        root.to_string_lossy().into_owned()
    };
    replace_all(bytes, needle.as_bytes(), b"<root>")
}

fn restore_placeholder(bytes: &[u8], root: &Path, json: bool) -> Vec<u8> {
    let replacement = if json {
        json_escape(&root.to_string_lossy())
    } else {
        root.to_string_lossy().into_owned()
    };
    replace_all(bytes, b"<root>", replacement.as_bytes())
}

fn is_json_file(path: &str) -> bool {
    path.ends_with(".json") || path.ends_with(".jsonl")
}

fn walk_files(root: &Path, relative: &str, out: &mut Vec<String>) -> io::Result<()> {
    let directory = if relative.is_empty() {
        root.to_path_buf()
    } else {
        root.join(relative)
    };
    let mut names: Vec<String> = fs::read_dir(&directory)?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for name in names {
        let next = if relative.is_empty() {
            name.clone()
        } else {
            format!("{relative}/{name}")
        };
        let full = directory.join(&name);
        if full.is_dir() {
            walk_files(root, &next, out)?;
        } else {
            out.push(next);
        }
    }
    Ok(())
}

fn build_store(spec: &StoreSpec, root: &Path, clock: Arc<AtomicI64>) -> SnapshotStore {
    let mut options = SnapshotStoreOptions::new(
        PathBuf::from(native(&expand(&spec.dir, root))),
        expand(&spec.cwd, root),
    );
    if let Some(max) = spec.max_blob_bytes {
        options.max_blob_bytes = max;
    }
    if let Some(interval) = spec.gc_interval {
        options.gc_interval = interval;
    }
    if let Some(keep) = spec.keep_checkpoints {
        options.keep_checkpoints = keep;
    }
    SnapshotStore::with_clock(options, Box::new(SharedClock(clock)))
}

impl Harness {
    fn new(case: &CaseDef, root: PathBuf) -> Self {
        let clock = Arc::new(AtomicI64::new(case.clock_ms));
        let store = build_store(&case.store, &root, clock.clone());
        let sessions = case
            .sessions
            .iter()
            .map(|(name, session)| {
                let mut session = session.clone();
                session.file_path = expand(&session.file_path, &root);
                session.cwd = expand(&session.cwd, &root);
                (name.clone(), session)
            })
            .collect();
        Self {
            root,
            store,
            store_spec: case.store.clone(),
            sessions,
            shared_clock: SharedClock(clock.clone()),
            clock,
            ids: ScriptedIds {
                plans: case.env.plan_ids.clone().into(),
                rewinds: case.env.rewind_ids.clone().into(),
            },
            last_plan: None,
            last_undo: None,
            last_journal: None,
            last_apply: None,
        }
    }

    fn session(&self, name: &str) -> SessionView {
        self.sessions
            .get(name)
            .unwrap_or_else(|| panic!("未知会话 {name}"))
            .clone()
    }

    fn session_mut(&mut self, name: &str) -> &mut SessionView {
        self.sessions
            .get_mut(name)
            .unwrap_or_else(|| panic!("未知会话 {name}"))
    }

    fn now_iso(&self) -> String {
        meow_snapshot::format_iso_millis(self.shared_clock.now_ms())
    }
}

fn field<'a>(step: &'a Value, key: &str) -> Option<&'a Value> {
    step.get(key)
}

fn text_field<'a>(step: &'a Value, key: &str) -> &'a str {
    field(step, key)
        .and_then(Value::as_str)
        .unwrap_or_else(|| panic!("步骤缺字符串字段 {key}: {step}"))
}

fn opt_text<'a>(step: &'a Value, key: &str) -> Option<&'a str> {
    field(step, key).and_then(Value::as_str)
}

fn opt_bool(step: &Value, key: &str) -> bool {
    field(step, key).and_then(Value::as_bool).unwrap_or(false)
}

fn opt_i64(step: &Value, key: &str) -> Option<i64> {
    field(step, key).and_then(Value::as_i64)
}

fn content_bytes(step: &Value) -> Vec<u8> {
    if let Some(encoded) = opt_text(step, "base64") {
        BASE64.decode(encoded).expect("fixture base64 非法")
    } else {
        opt_text(step, "content")
            .unwrap_or_default()
            .as_bytes()
            .to_vec()
    }
}

fn targets(step: &Value, root: &Path) -> Vec<SnapshotTarget> {
    field(step, "targets")
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("步骤缺 targets: {step}"))
        .iter()
        .map(|item| SnapshotTarget {
            path: expand(text_field(item, "path"), root),
            file: PathBuf::from(expand(text_field(item, "file"), root)),
        })
        .collect()
}

fn to_json(value: &impl serde::Serialize) -> Actual {
    Actual::Json(serde_json::to_value(value).expect("值必须能序列化"))
}

fn error_actual(error: RewindError) -> Actual {
    Actual::Error {
        code: error
            .code_str()
            .map(str::to_owned)
            .unwrap_or_else(|| "rewind_failed".to_owned()),
        message: error.message(),
    }
}

fn snapshot_error_actual(error: meow_snapshot::SnapshotError) -> Actual {
    Actual::Error {
        code: "Error".to_owned(),
        message: error.to_string(),
    }
}

fn exec_step(harness: &mut Harness, step: &Value) -> Result<Actual, Actual> {
    let op = text_field(step, "op");
    let root = harness.root.clone();
    match op {
        "writeFile" => {
            let path = PathBuf::from(expand(text_field(step, "path"), &root));
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(io_actual)?;
            }
            fs::write(&path, content_bytes(step)).map_err(io_actual)?;
            Ok(Actual::None)
        }
        "deleteFile" => {
            let path = PathBuf::from(expand(text_field(step, "path"), &root));
            match fs::remove_file(&path) {
                Ok(()) => Ok(Actual::None),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Actual::None),
                Err(error) => Err(io_actual(error)),
            }
        }
        "setMtime" => {
            let path = PathBuf::from(expand(text_field(step, "path"), &root));
            let millis = opt_i64(step, "ms").expect("setMtime 缺 ms");
            let handle = fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .map_err(io_actual)?;
            handle
                .set_modified(UNIX_EPOCH + Duration::from_millis(millis.max(0) as u64))
                .map_err(io_actual)?;
            Ok(Actual::None)
        }
        "setClock" => {
            let millis = opt_i64(step, "ms").expect("setClock 缺 ms");
            harness.clock.store(millis, Ordering::Relaxed);
            Ok(Actual::None)
        }
        "restart" => {
            harness.store = build_store(&harness.store_spec, &root, harness.clock.clone());
            Ok(Actual::None)
        }
        "noteBefore" => {
            harness
                .store
                .note_before(&targets(step, &root))
                .map_err(snapshot_error_actual)?;
            Ok(Actual::None)
        }
        "noteAfter" => {
            harness
                .store
                .note_after(&targets(step, &root))
                .map_err(snapshot_error_actual)?;
            Ok(Actual::None)
        }
        "checkpoint" => {
            let reference = harness
                .store
                .checkpoint(text_field(step, "id"))
                .map_err(snapshot_error_actual)?;
            Ok(to_json(&reference))
        }
        "appendCheckpoint" => {
            let id = text_field(step, "id").to_owned();
            let timestamp = opt_text(step, "timestamp")
                .map(str::to_owned)
                .unwrap_or_else(|| harness.now_iso());
            let label = opt_text(step, "label").map(str::to_owned);
            let reference = harness
                .store
                .checkpoint(&id)
                .map_err(snapshot_error_actual)?;
            let session = harness.session_mut(text_field(step, "session"));
            session.entries.push(SessionEntry::checkpoint(
                &id,
                &timestamp,
                label.as_deref(),
                Some(reference.clone()),
            ));
            Ok(to_json(&reference))
        }
        "appendCheckpointOnly" => {
            let id = text_field(step, "id").to_owned();
            let timestamp = opt_text(step, "timestamp")
                .map(str::to_owned)
                .unwrap_or_else(|| harness.now_iso());
            let label = opt_text(step, "label").map(str::to_owned);
            let session = harness.session_mut(text_field(step, "session"));
            session.entries.push(SessionEntry::checkpoint(
                &id,
                &timestamp,
                label.as_deref(),
                None,
            ));
            Ok(Actual::None)
        }
        "appendMessage" => {
            harness
                .session_mut(text_field(step, "session"))
                .append_message();
            Ok(Actual::None)
        }
        "appendEntry" => {
            harness
                .session_mut(text_field(step, "session"))
                .append_entry(text_field(step, "type"));
            Ok(Actual::None)
        }
        "appendRewind" => {
            let mode = RewindMode::parse(text_field(step, "mode")).expect("未知回滚模式");
            let trace = RewindTrace {
                journal: text_field(step, "journal").to_owned(),
                checkpoint_id: text_field(step, "checkpointId").to_owned(),
                mode,
                timestamp: opt_text(step, "timestamp")
                    .map(str::to_owned)
                    .unwrap_or_else(|| harness.now_iso()),
                file_count: opt_i64(step, "fileCount").unwrap_or(0) as u64,
                source_session_id: opt_text(step, "sourceSessionId").map(str::to_owned),
            };
            let session = harness.session_mut(text_field(step, "session"));
            session.entries.push(SessionEntry {
                kind: "rewind".to_owned(),
                ..SessionEntry::default()
            });
            session.last_rewind = Some(trace);
            Ok(Actual::None)
        }
        "recordLastRewind" => {
            let apply = harness
                .last_apply
                .as_ref()
                .expect("recordLastRewind 前没有 applyRewind")
                .clone();
            let plan = harness
                .last_plan
                .as_ref()
                .expect("recordLastRewind 前没有 plan")
                .clone();
            let timestamp = harness.now_iso();
            let session = harness.session_mut(text_field(step, "session"));
            let trace = RewindTrace {
                journal: apply.rewind_id.clone(),
                checkpoint_id: plan.checkpoint.id.clone(),
                mode: plan.mode,
                timestamp,
                file_count: apply.applied + apply.deleted,
                source_session_id: Some(session.id.clone()),
            };
            session.entries.push(SessionEntry {
                kind: "rewind".to_owned(),
                ..SessionEntry::default()
            });
            session.last_rewind = Some(trace);
            Ok(Actual::None)
        }
        "gc" => {
            harness
                .store
                .gc(opt_i64(step, "keep").map(|keep| keep as usize))
                .map_err(snapshot_error_actual)?;
            Ok(Actual::None)
        }
        "ensureState" => {
            harness.store.ensure_state();
            Ok(Actual::Json(harness.store.state_snapshot().to_value()))
        }
        "state" => Ok(Actual::Json(harness.store.state_snapshot().to_value())),
        "readIndex" => {
            let files = harness
                .store
                .read_index_file(text_field(step, "file"))
                .map_err(snapshot_error_actual)?;
            Ok(match files {
                Some(files) => Actual::Json(files.to_value()),
                None => Actual::Json(Value::Null),
            })
        }
        "readBlob" => {
            let bytes = harness
                .store
                .read_blob(text_field(step, "sha"))
                .map_err(snapshot_error_actual)?;
            Ok(match bytes {
                None => Actual::Json(Value::Null),
                Some(bytes) => match String::from_utf8(bytes) {
                    Ok(text) => Actual::Text(text),
                    Err(error) => Actual::Bytes(error.into_bytes()),
                },
            })
        }
        "ensureBlob" => {
            let sha = harness
                .store
                .ensure_blob(&content_bytes(step))
                .map_err(snapshot_error_actual)?;
            Ok(Actual::Json(Value::String(sha)))
        }
        "journalFile" => match harness.store.journal_file(text_field(step, "name")) {
            Ok(path) => Ok(Actual::Json(Value::String(
                path.to_string_lossy().into_owned(),
            ))),
            Err(error) => Err(snapshot_error_actual(error)),
        },
        "hashFile" => {
            let path = PathBuf::from(expand(text_field(step, "path"), &root));
            let observed = hash_file_bytes(&path).map_err(io_actual)?;
            Ok(match observed {
                None => Actual::Json(Value::Null),
                Some(observed) => {
                    let mut object = Map::new();
                    object.insert(
                        "sha".to_owned(),
                        match observed.sha {
                            Some(sha) => Value::String(sha),
                            None => Value::Null,
                        },
                    );
                    object.insert(
                        "bytes".to_owned(),
                        match observed.bytes {
                            Some(bytes) => Value::from(bytes.len() as u64),
                            None => Value::Null,
                        },
                    );
                    Actual::Json(Value::Object(object))
                }
            })
        }
        "buildTarget" => {
            let index: SnapshotFiles = serde_json::from_value(
                field(step, "index").cloned().expect("buildTarget 缺 index"),
            )
            .expect("index 不是对象");
            let base: SnapshotFiles =
                serde_json::from_value(field(step, "base").cloned().expect("buildTarget 缺 base"))
                    .expect("base 不是对象");
            Ok(Actual::Json(
                meow_snapshot::build_target(&index, &base).to_value(),
            ))
        }
        "isTracked" => Ok(Actual::Json(Value::Bool(
            harness.store.is_tracked(text_field(step, "path")),
        ))),
        "forget" => {
            harness.store.forget(text_field(step, "path"));
            Ok(Actual::None)
        }
        "assignState" => {
            let files: SnapshotFiles = serde_json::from_value(
                field(step, "state").cloned().expect("assignState 缺 state"),
            )
            .expect("state 不是对象");
            harness.store.assign_state(&files);
            Ok(Actual::None)
        }
        "setSessionCwd" => {
            let cwd = expand(text_field(step, "cwd"), &root);
            harness.session_mut(text_field(step, "session")).cwd = cwd;
            Ok(Actual::None)
        }
        "planRewind" => {
            let session = harness.session(text_field(step, "session"));
            let mode = RewindMode::parse(text_field(step, "mode")).expect("未知回滚模式");
            let keep_new = opt_bool(step, "keepNewFiles");
            let clock = SharedClock(harness.clock.clone());
            let mut env = RewindEnv {
                clock: &clock,
                ids: &mut harness.ids,
            };
            let plan = plan_rewind(
                &session,
                text_field(step, "checkpointId"),
                mode,
                &mut harness.store,
                keep_new,
                &mut env,
            )
            .map_err(error_actual)?;
            harness.last_plan = Some(plan.clone());
            Ok(Actual::Json(plan.to_value()))
        }
        "applyRewind" => {
            let session = harness.session(opt_text(step, "session").unwrap_or("main"));
            let plan = harness
                .last_plan
                .as_ref()
                .expect("applyRewind 前没有 plan")
                .clone();
            let derive_kind = field(step, "derive").cloned();
            let derive_message = opt_text(step, "deriveMessage")
                .unwrap_or("derive boom")
                .to_owned();
            let mut derive = move |_: &RewindPlan| -> Result<DerivedSession, RewindError> {
                match &derive_kind {
                    Some(Value::String(marker)) if marker == "fail" => {
                        Err(RewindError::derive_failed(derive_message.clone()))
                    }
                    Some(Value::Object(object)) => Ok(DerivedSession {
                        id: object
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        file_path: expand(
                            object
                                .get("filePath")
                                .and_then(Value::as_str)
                                .unwrap_or_default(),
                            &root,
                        ),
                    }),
                    None => Err(RewindError::derive_failed("unused derive")),
                    Some(_) => Err(RewindError::derive_failed("unused derive")),
                }
            };
            let derive_ref: Option<DeriveFn<'_>> = if field(step, "derive").is_some() {
                Some(&mut derive)
            } else {
                None
            };
            let force = opt_bool(step, "force");
            let clock = SharedClock(harness.clock.clone());
            let mut env = RewindEnv {
                clock: &clock,
                ids: &mut harness.ids,
            };
            let result = apply_rewind(
                &session,
                &plan,
                &mut harness.store,
                force,
                derive_ref,
                &mut env,
            )
            .map_err(error_actual)?;
            harness.last_apply = Some(result.clone());
            Ok(Actual::Json(result.to_value()))
        }
        "planUndo" => {
            let session = harness.session(text_field(step, "session"));
            let clock = SharedClock(harness.clock.clone());
            let mut env = RewindEnv {
                clock: &clock,
                ids: &mut harness.ids,
            };
            let (plan, journal) = plan_undo(
                &session,
                &harness.store,
                opt_text(step, "rewindId"),
                &mut env,
            )
            .map_err(error_actual)?;
            harness.last_undo = Some(plan.clone());
            harness.last_journal = Some(journal);
            let mut object = Map::new();
            object.insert("plan".to_owned(), plan.to_value());
            object.insert(
                "undoable".to_owned(),
                find_undoable(&session, &harness.store)
                    .map(|undoable| undoable.to_value())
                    .unwrap_or(Value::Null),
            );
            Ok(Actual::Json(Value::Object(object)))
        }
        "applyUndo" => {
            let session = harness.session(opt_text(step, "session").unwrap_or("main"));
            let plan: UndoPlan = harness
                .last_undo
                .clone()
                .expect("applyUndo 前没有 planUndo");
            let result = apply_undo(&session, &plan, &mut harness.store, opt_bool(step, "force"))
                .map_err(error_actual)?;
            Ok(Actual::Json(result.to_value()))
        }
        "findUndoable" => Ok(Actual::Json(
            find_undoable(
                &harness.session(text_field(step, "session")),
                &harness.store,
            )
            .map(|undoable| undoable.to_value())
            .unwrap_or(Value::Null),
        )),
        other => panic!("未知 op {other}"),
    }
}

fn io_actual(error: io::Error) -> Actual {
    Actual::Error {
        code: "Error".to_owned(),
        message: error.to_string(),
    }
}

fn compare(step_index: usize, case: &str, expected: &Map<String, Value>, actual: &Actual) {
    let ok = expected
        .get("ok")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| panic!("{case}#{step_index}: expected 缺 ok"));
    if ok {
        if let Some(expected_json) = expected.get("json") {
            let Actual::Json(actual_json) = actual else {
                panic!("{case}#{step_index}: 期望 JSON，实际 {}", describe(actual));
            };
            let expected_text = serde_json::to_string(expected_json).expect("expected JSON");
            let actual_text = serde_json::to_string(actual_json).expect("actual JSON");
            assert_eq!(
                actual_text, expected_text,
                "{case}#{step_index}: JSON 原文不一致"
            );
            return;
        }
        if let Some(text) = expected.get("text").and_then(Value::as_str) {
            let Actual::Text(actual_text) = actual else {
                panic!("{case}#{step_index}: 期望文本，实际 {}", describe(actual));
            };
            assert_eq!(actual_text, text, "{case}#{step_index}: 文本不一致");
            return;
        }
        if let Some(encoded) = expected.get("base64").and_then(Value::as_str) {
            let Actual::Bytes(actual_bytes) = actual else {
                panic!("{case}#{step_index}: 期望二进制，实际 {}", describe(actual));
            };
            assert_eq!(
                actual_bytes,
                &BASE64.decode(encoded).expect("expected base64"),
                "{case}#{step_index}: 二进制不一致"
            );
            return;
        }
        assert!(
            matches!(actual, Actual::None),
            "{case}#{step_index}: 期望无返回值，实际 {}",
            describe(actual)
        );
        return;
    }

    let expected_code = expected
        .get("code")
        .and_then(Value::as_str)
        .expect("expected 缺 code");
    let expected_message = expected
        .get("message")
        .and_then(Value::as_str)
        .expect("expected 缺 message");
    let Actual::Error { code, message } = actual else {
        panic!(
            "{case}#{step_index}: 期望错误 {expected_code}，实际 {}",
            describe(actual)
        );
    };
    assert_eq!(code, expected_code, "{case}#{step_index}: 错误码不一致");
    assert_eq!(
        message, expected_message,
        "{case}#{step_index}: 错误文案不一致"
    );
}

fn describe(actual: &Actual) -> String {
    match actual {
        Actual::None => "无返回值".to_owned(),
        Actual::Json(value) => format!("JSON {}", serde_json::to_string(value).unwrap_or_default()),
        Actual::Text(text) => format!("文本 {text:?}"),
        Actual::Bytes(bytes) => format!("二进制 {} 字节", bytes.len()),
        Actual::Error { code, message } => format!("错误 {code}: {message}"),
    }
}

fn read_case_table() -> CaseTable {
    let text = fs::read_to_string(Path::new(FIXTURES).join("cases.json")).expect("读 cases.json");
    serde_json::from_str(&text).expect("cases.json 解析失败")
}

#[test]
fn replays_every_recorded_case() {
    let table = read_case_table();
    assert!(!table.cases.is_empty(), "cases.json 为空");
    for case in &table.cases {
        replay_case(case);
    }
}

fn replay_case(case: &CaseDef) {
    let root = main_root(&case.name);
    let mut harness = Harness::new(case, root.clone());

    let expected_bytes = fs::read(Path::new(FIXTURES).join(&case.name).join("expected.json"))
        .expect("读 expected.json");
    let expected_value: Value =
        serde_json::from_slice(&restore_placeholder(&expected_bytes, &root, true))
            .expect("expected.json 解析失败");
    let expected_steps = expected_value
        .get("steps")
        .and_then(Value::as_array)
        .expect("expected.steps 缺失");
    assert_eq!(
        expected_steps.len(),
        case.steps.len(),
        "{}: steps 数量与 expected 不一致",
        case.name
    );

    for (index, step) in case.steps.iter().enumerate() {
        let outcome = exec_step(&mut harness, step);
        let expected_step = expected_steps[index]
            .as_object()
            .unwrap_or_else(|| panic!("{}#{index}: expected 不是对象", case.name));
        match outcome {
            Ok(actual) => compare(index, &case.name, expected_step, &actual),
            Err(actual) => compare(index, &case.name, expected_step, &actual),
        }
    }

    assert_tree(&case.name, &root);
    assert_journal_and_blobs(case, &harness);

    let _ = fs::remove_dir_all(&root);
}

fn assert_tree(case: &str, root: &Path) {
    let mut actual_files = Vec::new();
    walk_files(root, "", &mut actual_files).expect("遍历实际文件树");
    let fixture_root = Path::new(FIXTURES).join(case).join("tree");
    let mut expected_files = Vec::new();
    walk_files(&fixture_root, "", &mut expected_files).expect("遍历 fixture 文件树");
    assert_eq!(actual_files, expected_files, "{case}: 文件树路径集合不一致");

    for relative in &actual_files {
        let actual = fs::read(root.join(relative)).expect("读实际文件");
        let fixture = fs::read(fixture_root.join(relative)).expect("读 fixture 文件");
        let expected = restore_placeholder(&fixture, root, is_json_file(relative));
        assert_eq!(
            actual,
            expected,
            "{case}: {relative} 字节不一致（实际 {} / 期望 {}）",
            actual.len(),
            expected.len()
        );
    }

    let listing_text =
        fs::read(Path::new(FIXTURES).join(case).join("tree.json")).expect("读 tree.json");
    let listing: Vec<TreeEntry> = serde_json::from_slice(&listing_text).expect("tree.json 解析");
    let actual_listing: Vec<TreeEntry> = actual_files
        .iter()
        .map(|relative| {
            let bytes = fs::read(root.join(relative)).expect("读实际文件");
            let normalized = to_placeholder(&bytes, root, is_json_file(relative));
            TreeEntry {
                path: relative.clone(),
                bytes: normalized.len() as u64,
                sha256: sha256_hex(&normalized),
            }
        })
        .collect();
    assert_eq!(
        actual_listing.len(),
        listing.len(),
        "{case}: tree.json 条数不一致"
    );
    for (actual, expected) in actual_listing.iter().zip(listing.iter()) {
        assert_eq!(actual.path, expected.path, "{case}: tree.json 路径不一致");
        assert_eq!(
            actual.bytes, expected.bytes,
            "{case}: {} 字节数不一致",
            expected.path
        );
        assert_eq!(
            actual.sha256, expected.sha256,
            "{case}: {} sha 不一致",
            expected.path
        );
    }
}

fn assert_journal_and_blobs(case: &CaseDef, harness: &Harness) {
    let store_dir = PathBuf::from(native(&expand(&case.store.dir, &harness.root)));
    let fixture_root = Path::new(FIXTURES).join(&case.name);

    let journal_fixtures = fixture_root.join("journal");
    if journal_fixtures.is_dir() {
        let mut journal_files = Vec::new();
        walk_files(&journal_fixtures, "", &mut journal_files).expect("遍历 journal fixtures");
        for name in journal_files {
            let expected =
                fs::read(fixture_root.join("journal").join(&name)).expect("读 journal fixture");
            let expected = restore_placeholder(&expected, &harness.root, true);
            let actual = fs::read(store_dir.join("journal").join(&name)).expect("读实际 journal");
            assert_eq!(actual, expected, "{}: journal {name} 字节不一致", case.name);
        }
    }

    let blob_fixtures = fixture_root.join("blobs");
    if !blob_fixtures.is_dir() {
        return;
    }
    let mut blob_files = Vec::new();
    walk_files(&blob_fixtures, "", &mut blob_files).expect("遍历 blob fixtures");
    for name in blob_files {
        let expected = fs::read(fixture_root.join("blobs").join(&name)).expect("读 blob fixture");
        let actual =
            fs::read(store_dir.join("blobs").join(&name[..2]).join(&name)).expect("读实际 blob");
        assert_eq!(actual, expected, "{}: blob {name} 字节不一致", case.name);
    }
}
