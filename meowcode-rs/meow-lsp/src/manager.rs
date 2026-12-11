//! 按 workspace 缓存语言服务进程（对齐 `src/lsp/manager.ts`）。
//!
//! 不同 workspace 的请求并发；同一 workspace 串行，避免 tsserver/didChange 事件交叉。
//! 结果只读，失败/超时都降级为空诊断。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use icu_collator::options::CollatorOptions;
use icu_collator::preferences::{CollationCaseFirst, CollationNumericOrdering};
use icu_collator::{Collator, CollatorPreferences};
use icu_locale_core::locale;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::abort::AbortSignal;
use crate::client::LspError;
use crate::config::{
    LspConfig, LspServerRef, find_executable, load_lsp_config, resolve_typescript_server,
    server_for_file,
};
use crate::js::js_number_to_string;
use crate::language_server::{LanguageServer, LanguageServerOptions};
use crate::path;
use crate::types::{LspDiagnostic, LspDiagnosticsResult};
use crate::typescript::{TypeScriptServer, TypeScriptServerOptions};

const MAX_ENTRIES: usize = 4;
const IDLE_MS: u64 = 10 * 60_000;
const FAILURE_COOLDOWN_MS: u64 = 30_000;
const IDLE_TICK_MS: u64 = 60_000;

pub struct DiagnoseInput {
    pub cwd: String,
    pub files: Vec<String>,
    pub signal: Option<AbortSignal>,
    pub timeout_ms: Option<f64>,
}

enum Adapter {
    TypeScript(TypeScriptServer),
    Language(LanguageServer),
}

impl Adapter {
    async fn diagnose(
        &self,
        files: &[String],
        signal: Option<&AbortSignal>,
    ) -> Result<Vec<LspDiagnostic>, LspError> {
        match self {
            Adapter::TypeScript(server) => server.diagnose(files, signal).await,
            Adapter::Language(server) => server.diagnose(files, signal).await,
        }
    }

    fn dispose(&self) {
        match self {
            Adapter::TypeScript(server) => server.dispose(),
            Adapter::Language(server) => server.dispose(),
        }
    }
}

struct Entry {
    key: String,
    adapter: Adapter,
    last_used: AtomicU64,
    /// 同一 workspace 串行：Node 用 promise chain，这里用异步互斥锁（公平、FIFO）。
    chain: AsyncMutex<()>,
    busy: AtomicUsize,
}

impl Entry {
    fn new(key: String, adapter: Adapter) -> Self {
        Self {
            key,
            adapter,
            last_used: AtomicU64::new(now_ms()),
            chain: AsyncMutex::new(()),
            busy: AtomicUsize::new(0),
        }
    }

    fn touch(&self) {
        self.last_used.store(now_ms(), Ordering::SeqCst);
    }
}

#[derive(Default)]
struct Shared {
    entries: Mutex<HashMap<String, Arc<Entry>>>,
    failures: Mutex<HashMap<String, Instant>>,
}

#[derive(Default)]
pub struct LspManager {
    shared: Arc<Shared>,
    idle_task: Mutex<Option<JoinHandle<()>>>,
}

struct Group {
    key: String,
    label: String,
    files: Vec<String>,
    server: Option<crate::config::LspServerConfig>,
    /// typescript 组用：`.meowcode/lsp.json` 里配置的 `typescript.serverPath`。
    typescript_server_path: Option<String>,
}

struct GroupOutcome {
    label: String,
    diagnostics: Option<Vec<LspDiagnostic>>,
    warning: Option<String>,
}

impl LspManager {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                entries: Mutex::new(HashMap::new()),
                failures: Mutex::new(HashMap::new()),
            }),
            idle_task: Mutex::new(None),
        }
    }

    pub async fn diagnose(&self, input: DiagnoseInput) -> LspDiagnosticsResult {
        let mut seen = HashSet::new();
        let mut files = Vec::new();
        for file in &input.files {
            let resolved = path::resolve(&[file]);
            if seen.insert(resolved.clone()) {
                files.push(resolved);
            }
        }
        if files.is_empty() {
            return LspDiagnosticsResult::default();
        }

        let config = load_lsp_config(&input.cwd).config;
        if config.disabled {
            return LspDiagnosticsResult {
                server_names: Vec::new(),
                diagnostics: Vec::new(),
                unavailable: Some("LSP diagnostics are disabled by .meowcode/lsp.json.".to_owned()),
            };
        }

        let timeout_ms = input
            .timeout_ms
            .unwrap_or(config.timeout_ms)
            .clamp(1_000.0, 20_000.0);

        let (groups, unsupported) = build_groups(&config, &files);
        self.start_idle_timer();

        let (sender, mut receiver) = mpsc::unbounded_channel::<GroupOutcome>();
        for group in groups {
            let shared = Arc::clone(&self.shared);
            let sender = sender.clone();
            let cwd = input.cwd.clone();
            let signal = input.signal.clone();
            tokio::spawn(async move {
                let outcome = run_group(shared, group, cwd, timeout_ms, signal).await;
                let _ = sender.send(outcome);
            });
        }
        drop(sender);

        let mut diagnostics: Vec<LspDiagnostic> = Vec::new();
        let mut server_names: Vec<String> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();
        while let Some(outcome) = receiver.recv().await {
            if let Some(items) = outcome.diagnostics {
                diagnostics.extend(items);
                server_names.push(outcome.label);
            } else if let Some(warning) = outcome.warning {
                warnings.push(warning);
            }
        }

        let mut unique_servers: Vec<String> = Vec::new();
        for name in server_names {
            if !unique_servers.contains(&name) {
                unique_servers.push(name);
            }
        }

        let mut result = LspDiagnosticsResult {
            server_names: unique_servers.clone(),
            diagnostics: dedupe(diagnostics),
            unavailable: None,
        };
        if unique_servers.is_empty() {
            let mut reasons = warnings;
            if !unsupported.is_empty() {
                reasons.push(format!(
                    "no language server configured for: {}",
                    unsupported.join(", ")
                ));
            }
            result.unavailable = Some(if reasons.is_empty() {
                "No language server is available.".to_owned()
            } else {
                reasons.join("; ")
            });
        }
        result
    }

    pub fn dispose_all(&self) {
        if let Some(task) = self.idle_task.lock().expect("idle_task 锁").take() {
            task.abort();
        }
        let entries: Vec<Arc<Entry>> = {
            let mut guard = self.shared.entries.lock().expect("entries 锁");
            guard.drain().map(|(_, entry)| entry).collect()
        };
        for entry in entries {
            entry.adapter.dispose();
        }
        self.shared.failures.lock().expect("failures 锁").clear();
    }

    fn start_idle_timer(&self) {
        let mut slot = self.idle_task.lock().expect("idle_task 锁");
        if slot.is_some() {
            return;
        }
        // 没有运行时（同步上下文里构造）时跳过：空闲回收退化成「下次 diagnose 时顺手做」。
        if tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        let shared = Arc::clone(&self.shared);
        *slot = Some(tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(IDLE_TICK_MS));
            loop {
                interval.tick().await;
                if !evict_idle(&shared) {
                    break;
                }
            }
        }));
    }
}

/// 按语言服务分组：TS 一个组，每个已配置服务器一个组。
fn build_groups(config: &LspConfig, files: &[String]) -> (Vec<Group>, Vec<String>) {
    let mut groups: Vec<Group> = Vec::new();
    let mut unsupported: Vec<String> = Vec::new();
    for file in files {
        match server_for_file(config, file) {
            None => {
                let ext = path::extname(file);
                let ext = ext.strip_prefix('.').unwrap_or(ext);
                let label = if ext.is_empty() {
                    "unknown".to_owned()
                } else {
                    ext.to_owned()
                };
                if !unsupported.contains(&label) {
                    unsupported.push(label);
                }
            }
            Some(LspServerRef::TypeScript) => {
                let position = groups.iter().position(|group| group.key == "typescript");
                let index = match position {
                    Some(index) => index,
                    None => {
                        groups.push(Group {
                            key: "typescript".to_owned(),
                            label: "typescript".to_owned(),
                            files: Vec::new(),
                            server: None,
                            typescript_server_path: config.typescript.server_path.clone(),
                        });
                        groups.len() - 1
                    }
                };
                groups[index].files.push(file.clone());
            }
            Some(LspServerRef::Server { name, config }) => {
                let key = format!("lsp:{name}");
                let position = groups.iter().position(|group| group.key == key);
                let index = match position {
                    Some(index) => index,
                    None => {
                        groups.push(Group {
                            key,
                            label: name.clone(),
                            files: Vec::new(),
                            server: Some(*config),
                            typescript_server_path: None,
                        });
                        groups.len() - 1
                    }
                };
                groups[index].files.push(file.clone());
            }
        }
    }
    let _ = ();
    (groups, unsupported)
}

async fn run_group(
    shared: Arc<Shared>,
    group: Group,
    cwd: String,
    timeout_ms: f64,
    signal: Option<AbortSignal>,
) -> GroupOutcome {
    let entry_key = format!("{}:{}", group.key, cwd);

    {
        let failures = shared.failures.lock().expect("failures 锁");
        if let Some(failed_at) = failures.get(&entry_key) {
            if failed_at.elapsed() < Duration::from_millis(FAILURE_COOLDOWN_MS) {
                return GroupOutcome {
                    label: group.label.clone(),
                    diagnostics: None,
                    warning: Some(format!(
                        "{}: temporarily unavailable after a startup failure.",
                        group.label
                    )),
                };
            }
        }
    }

    let is_typescript = group.key == "typescript";
    let available = match &group.server {
        None => resolve_typescript_server(&cwd, group.typescript_server_path.as_deref()),
        Some(server) => find_executable(&server.command),
    };
    let Some(available) = available else {
        let warning = if is_typescript {
            "typescript: tsserver not found (install typescript in the project).".to_owned()
        } else {
            format!("{}: command not found.", group.label)
        };
        return GroupOutcome {
            label: group.label.clone(),
            diagnostics: None,
            warning: Some(warning),
        };
    };

    let entry = get_entry(&shared, &entry_key, || {
        if is_typescript {
            Adapter::TypeScript(TypeScriptServer::new(TypeScriptServerOptions {
                workspace: cwd.clone(),
                server_path: available.clone(),
                timeout_ms: timeout_ms as u64,
                node_path: node_path(),
            }))
        } else {
            let server = group
                .server
                .clone()
                .expect("非 typescript 组一定带 server 配置");
            Adapter::Language(LanguageServer::new(LanguageServerOptions {
                name: group.label.clone(),
                config: server,
                workspace: cwd.clone(),
                timeout_ms: timeout_ms as u64,
            }))
        }
    });

    entry.busy.fetch_add(1, Ordering::SeqCst);
    let (sender, receiver) = oneshot::channel();
    let run_entry = Arc::clone(&entry);
    let files = group.files.clone();
    let run_signal = signal.clone();
    tokio::spawn(async move {
        // busy 计数跟随 run 的生命周期（Node 用 `run.finally`），超时后仍要减回去。
        struct BusyGuard(Arc<Entry>);
        impl Drop for BusyGuard {
            fn drop(&mut self) {
                // 每个 run 只加一次、减一次，不会下溢。
                let _ = self.0.busy.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let _busy = BusyGuard(Arc::clone(&run_entry));
        let _chain = run_entry.chain.lock().await;
        run_entry.touch();
        let result = run_entry
            .adapter
            .diagnose(&files, run_signal.as_ref())
            .await;
        let _ = sender.send(result);
    });

    let outcome = with_timeout(receiver, timeout_ms, signal.as_ref()).await;

    match outcome {
        Ok(result) => match result {
            Ok(items) => GroupOutcome {
                label: group.label.clone(),
                diagnostics: Some(items),
                warning: None,
            },
            Err(error) => {
                note_failure(&shared, &entry_key, &error);
                GroupOutcome {
                    label: group.label.clone(),
                    diagnostics: None,
                    warning: Some(format!("{}: {}", group.label, error.message())),
                }
            }
        },
        Err(message) => {
            // 超时/取消不进失败冷却（Node 的正则也匹配不上这两句）。
            GroupOutcome {
                label: group.label.clone(),
                diagnostics: None,
                warning: Some(format!("{}: {message}", group.label)),
            }
        }
    }
}

fn note_failure(shared: &Arc<Shared>, entry_key: &str, error: &LspError) {
    let message = error.message();
    let cooldown = error.is_unavailable() || matches_startup_failure(message);
    if !cooldown {
        return;
    }
    shared
        .failures
        .lock()
        .expect("failures 锁")
        .insert(entry_key.to_owned(), Instant::now());
    drop_entry(shared, entry_key);
}

/// `/exited|not found|failed to start|initialize failed/i`。
fn matches_startup_failure(message: &str) -> bool {
    let lower = message.to_lowercase();
    [
        "exited",
        "not found",
        "failed to start",
        "initialize failed",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

async fn with_timeout(
    receiver: oneshot::Receiver<Result<Vec<LspDiagnostic>, LspError>>,
    timeout_ms: f64,
    signal: Option<&AbortSignal>,
) -> Result<Result<Vec<LspDiagnostic>, LspError>, String> {
    if signal.is_some_and(AbortSignal::is_aborted) {
        return Err("LSP diagnostics aborted.".to_owned());
    }
    let timeout = tokio::time::sleep(Duration::from_millis(timeout_ms as u64));
    tokio::pin!(timeout);
    let abort = async {
        match signal {
            Some(signal) => signal.wait().await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::select! {
        result = receiver => match result {
            Ok(result) => Ok(result),
            // 任务被丢弃：按失败处理，文案对齐「连接关闭」。
            Err(_) => Ok(Err(LspError::Other("LSP diagnostics aborted.".to_owned()))),
        },
        _ = &mut timeout => Err(format!(
            "LSP diagnostics timed out after {}ms.",
            js_number_to_string(timeout_ms)
        )),
        _ = abort => Err("LSP diagnostics aborted.".to_owned()),
    }
}

fn get_entry(shared: &Arc<Shared>, key: &str, create: impl FnOnce() -> Adapter) -> Arc<Entry> {
    let mut entries = shared.entries.lock().expect("entries 锁");
    if let Some(entry) = entries.get(key) {
        entry.touch();
        return Arc::clone(entry);
    }
    let entry = Arc::new(Entry::new(key.to_owned(), create()));
    entries.insert(key.to_owned(), Arc::clone(&entry));
    drop(entries);
    evict_if_needed(shared);
    entry.touch();
    entry
}

fn drop_entry(shared: &Arc<Shared>, key: &str) {
    let entry = shared.entries.lock().expect("entries 锁").remove(key);
    if let Some(entry) = entry {
        entry.adapter.dispose();
    }
}

fn evict_if_needed(shared: &Arc<Shared>) {
    loop {
        let candidate = {
            let entries = shared.entries.lock().expect("entries 锁");
            if entries.len() <= MAX_ENTRIES {
                return;
            }
            entries
                .values()
                .filter(|entry| entry.busy.load(Ordering::SeqCst) == 0)
                .min_by_key(|entry| entry.last_used.load(Ordering::SeqCst))
                .cloned()
        };
        match candidate {
            None => return,
            Some(oldest) => {
                oldest.adapter.dispose();
                shared
                    .entries
                    .lock()
                    .expect("entries 锁")
                    .remove(&oldest.key);
            }
        }
    }
}

/// 空闲回收；返回 `false` 表示表已空、可以停掉定时器。
fn evict_idle(shared: &Arc<Shared>) -> bool {
    let now = now_ms();
    let expired: Vec<Arc<Entry>> = {
        let entries = shared.entries.lock().expect("entries 锁");
        entries
            .values()
            .filter(|entry| {
                entry.busy.load(Ordering::SeqCst) == 0
                    && now.saturating_sub(entry.last_used.load(Ordering::SeqCst)) > IDLE_MS
            })
            .cloned()
            .collect()
    };
    for entry in expired {
        entry.adapter.dispose();
        shared
            .entries
            .lock()
            .expect("entries 锁")
            .remove(&entry.key);
    }
    !shared.entries.lock().expect("entries 锁").is_empty()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// `dedupe`：按 `file|line|column|severity|code|message` 去重，再按文件/行/列/严重度排序。
fn dedupe(diagnostics: Vec<LspDiagnostic>) -> Vec<LspDiagnostic> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut result: Vec<LspDiagnostic> = Vec::new();
    for item in diagnostics {
        let key = format!(
            "{}|{}|{}|{}|{}|{}",
            item.file,
            js_number_to_string(item.line),
            js_number_to_string(item.column),
            item.severity.as_str(),
            item.code.clone().unwrap_or_default(),
            item.message
        );
        if !seen.insert(key) {
            continue;
        }
        result.push(item);
    }

    let collator = Collator::try_new(en_collator_preferences(), CollatorOptions::default())
        .expect("the baked en collator is always constructible");
    result.sort_by(|left, right| {
        collator
            .compare(&left.file, &right.file)
            .then_with(|| {
                left.line
                    .partial_cmp(&right.line)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| {
                left.column
                    .partial_cmp(&right.column)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| collator.compare(left.severity.as_str(), right.severity.as_str()))
    });
    result
}

/// `new Intl.Collator("en")` 的默认选项（`sensitivity: "variant"`、`caseFirst: "false"`）。
fn en_collator_preferences() -> CollatorPreferences {
    let mut preferences = CollatorPreferences::from(&locale!("en"));
    preferences.case_first = Some(CollationCaseFirst::False);
    preferences.numeric_ordering = Some(CollationNumericOrdering::False);
    preferences
}

/// Node 侧是 `process.execPath`；Rust 进程自己不是 node，用环境变量或 PATH 里的 node。
pub fn node_path() -> String {
    std::env::var("MEOWCODE_NODE").unwrap_or_else(|_| "node".to_owned())
}

static MANAGER: OnceLock<Mutex<Option<Arc<LspManager>>>> = OnceLock::new();

pub fn get_lsp_manager() -> Arc<LspManager> {
    let slot = MANAGER.get_or_init(|| Mutex::new(None));
    let mut guard = slot.lock().expect("manager 单例锁");
    if let Some(manager) = guard.as_ref() {
        return Arc::clone(manager);
    }
    let manager = Arc::new(LspManager::new());
    *guard = Some(Arc::clone(&manager));
    manager
}

/// 测试用：丢弃进程级单例。
pub fn reset_lsp_manager() {
    let slot = MANAGER.get_or_init(|| Mutex::new(None));
    let previous = slot.lock().expect("manager 单例锁").take();
    if let Some(manager) = previous {
        manager.dispose_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Severity;

    fn diagnostic(
        file: &str,
        line: f64,
        column: f64,
        severity: Severity,
        message: &str,
    ) -> LspDiagnostic {
        LspDiagnostic {
            file: file.to_owned(),
            line,
            column,
            severity,
            code: None,
            message: message.to_owned(),
            source: None,
        }
    }

    #[test]
    fn dedupe_drops_identical_keys_and_sorts() {
        let items = vec![
            diagnostic("b.ts", 1.0, 1.0, Severity::Error, "x"),
            diagnostic("a.ts", 2.0, 1.0, Severity::Error, "y"),
            diagnostic("b.ts", 1.0, 1.0, Severity::Error, "x"),
            diagnostic("a.ts", 1.0, 5.0, Severity::Warning, "z"),
        ];
        let result = dedupe(items);
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].file, "a.ts");
        assert_eq!(result[0].line, 1.0);
        assert_eq!(result[1].file, "a.ts");
        assert_eq!(result[1].line, 2.0);
        assert_eq!(result[2].file, "b.ts");
    }

    #[test]
    fn startup_failure_pattern_matches_node_regex() {
        assert!(matches_startup_failure("Language server exited (0)."));
        assert!(matches_startup_failure("fake: command not found (x)."));
        assert!(matches_startup_failure("fake: initialize failed (boom)."));
        assert!(!matches_startup_failure(
            "LSP diagnostics timed out after 1000ms."
        ));
    }
}
