//! meow-store：会话落盘数据的只读取口（阶段 1：只读旁路）。
//!
//! 与 Node 端逐条对齐的三件事：
//! - [`SessionCatalog::list_sessions`] ↔ `listSessions()`（`src/agent/session-store.ts`）
//! - [`SessionCatalog::search`] ↔ `searchSessions()`（`src/agent/session-search.ts`）
//! - [`history::history`] ↔ `SessionStore` 的 8 个投影 getter（`GET /session/messages`）
//!
//! 只读：不写 `index.json`，不写影子索引，不删任何东西。缓存全部在进程内，键是
//! (size, mtimeMs)——与 Node 的判增量口径一致，Node 写下来的缓存文件命中时直接复用。
//! 桌面端里 Node 与 Rust 两个进程并存，同一个缓存文件不该有两个写入方。
//!
//! 所有 IO 都是同步阻塞的：Web 层放在阻塞线程池里调用（见 meow-server）。

/// 主 Agent 架构图（↔ `src/agent/harness-document.ts` 的 list / delete）。
pub mod harness;
/// 架构图文档的校验、补全与内置种子（↔ `harness-document.ts` 的 create / rename）。
pub mod harness_document;
pub mod history;
/// 图标文件 → data URL：技能图标与市场插件的本地 sidecar 共用。
pub mod icon;
/// JS 语义工具。对 meow-server 公开：SSE 游标、查询参数的 trim / 长度都要同一套口径。
pub mod js;
/// 跨会话持久记忆（↔ `src/agent/memory.ts`）：`/memory` 与 `/memory/file` 五个路由的底座。
pub mod memory;
/// 工作区边界（↔ `src/agent/paths.ts` 的 `resolveWithinWorkspace`）：挡 junction 逃逸。
pub mod paths;
/// 项目规则（↔ `src/agent/rules.ts`）：`GET /rules` 与 `GET /rules/file` 的底座。
pub mod rules;
mod search;
pub mod session_state;
/// 技能发现（↔ `src/plugins/skills.ts` 的 `discoverSkills`）。
pub mod skills;
mod summary;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use meow_protocol::{SearchResult, SessionSummary};

use search::SearchCache;
use summary::IndexCache;

pub use search::SearchOptions;

/// `runtime.current?.cwd` 的等价物。
///
/// Node 每次激活会话（新建 / 切换 / 分支 / 回退 / 恢复 / 删除）都会把会话文件路径写进
/// `state.json` 的 `lastSessionFile`，会话头部记着它的工作区目录。读不到（没有活动会话、
/// 文件不存在或头部损坏）时返回 `None`，对应 Node 的 `runtime.current` 为空。
///
/// 已知偏差：Node 在启动时 `runtime.restore()` 失败会让 `runtime.current` 变成空，而
/// `state.json` 仍留着旧值——Rust 这边会把旧值当成当前会话。文件本身不存在或头部解析不了
/// 时两边一致（都当作没有），所以只有「文件能解析但 Node 加载失败」这一种情况会分叉。
pub fn current_cwd(sessions_dir: &Path) -> Option<String> {
    summary::session_cwd(&history::current_session_file(sessions_dir)?)
}

/// `runtime.current?.cwd` **含启动回落**的等价物。
///
/// Node 启动时是 `runtime.restore(workspace, lastSessionFile)`：`state.json` 的会话能切过去就用它；
/// 切不过去（没有 / 文件没了 / 头部坏了）就 `loadLatestForWorkspace(workspace)`——取**工作区里
/// 最近更新的那个会话**；再没有才是「无活动会话」。所以「无活动会话」在 Node 侧其实很少见，
/// 只靠 `current_cwd` 会把一大批请求误判成 404。
///
/// 路径比较用 [`js::same_path`]（Windows 不区分大小写）：Node 是 `path.resolve` 后逐字比较，
/// 这里更宽松一点，代价是极少见的大小写差异会话会被算作同一个工作区。
pub fn active_cwd(sessions_dir: &Path, workspace: &Path) -> Option<String> {
    if let Some(cwd) = current_cwd(sessions_dir) {
        return Some(cwd);
    }
    let workspace_text = workspace.to_string_lossy();
    let (_, sessions) = summary::list(sessions_dir, &IndexCache::default());
    sessions
        .into_iter()
        .find(|session| js::same_path(&session.cwd, &workspace_text))
        .map(|session| session.cwd)
}

/// 一个会话目录的只读视图。缓存进程内共享，多个请求共用一份（放进 axum 的 State）。
pub struct SessionCatalog {
    sessions_dir: PathBuf,
    /// 用 `Arc` 做读写分离：请求只在取快照 / 换回新快照时持锁，目录扫描与解析在锁外
    /// 并行进行；否则 20 个并发请求会被这把锁串行化成一条 1ms 的流水线。
    index: Mutex<Arc<IndexCache>>,
    search: Mutex<SearchCache>,
}

impl SessionCatalog {
    pub fn new(sessions_dir: impl Into<PathBuf>) -> Self {
        Self {
            sessions_dir: sessions_dir.into(),
            index: Mutex::new(Arc::new(IndexCache::default())),
            search: Mutex::new(SearchCache::default()),
        }
    }

    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    /// 按 updatedAt 倒序，其次 createdAt 倒序。目录读不了时返回空列表，与 Node 端一致。
    ///
    /// # Panics
    ///
    /// 仅在内部缓存的锁被毒化（另一个线程在持锁时 panic）时 panic；本 crate 持锁期间不 panic。
    pub fn list_sessions(&self) -> Vec<SessionSummary> {
        // 锁被毒化时数据仍然可用：缓存只是加速，最坏情况是重新读盘
        let cached = self
            .index
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let (next, sessions) = summary::list(&self.sessions_dir, &cached);
        if let Some(next) = next {
            *self
                .index
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(next);
        }
        sessions
    }

    /// 空查询直接返回空结果，不碰磁盘。
    ///
    /// # Panics
    ///
    /// 同 [`Self::list_sessions`]。
    pub fn search(&self, query: &str, options: &SearchOptions) -> SearchResult {
        search::search(
            &mut self
                .search
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            &self.sessions_dir,
            query,
            options,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("meow-catalog-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn session(id: &str, cwd: &str, created_at: &str, body: &str) -> String {
        format!(
            "{{\"type\":\"session\",\"version\":1,\"id\":\"{id}\",\"cwd\":\"{cwd}\",\"createdAt\":\"{created_at}\"}}\n{body}\n"
        )
    }

    fn message(role: &str, content: &str, timestamp: &str) -> String {
        format!(
            "{{\"type\":\"message\",\"id\":\"m\",\"timestamp\":\"{timestamp}\",\"message\":{{\"role\":\"{role}\",\"content\":{content}}}}}\n"
        )
    }

    #[test]
    fn catalog_is_read_only_and_survives_a_missing_directory() {
        let missing = temp_dir("missing");
        std::fs::remove_dir(&missing).unwrap();
        let catalog = SessionCatalog::new(&missing);
        assert!(catalog.list_sessions().is_empty());
        let found = catalog.search("anything", &SearchOptions::default());
        assert_eq!((found.scanned, found.hits.len()), (0, 0));

        let dir = temp_dir("readonly");
        std::fs::write(
            dir.join("a.jsonl"),
            session(
                "a",
                "D:/a",
                "2026-01-01T00:00:00.000Z",
                &format!(
                    "{}{}",
                    message(
                        "user",
                        "\"Find the needle here\"",
                        "2026-01-02T00:00:00.000Z"
                    ),
                    message("assistant", "\"A needle too\"", "2026-01-02T00:00:05.000Z"),
                ),
            ),
        )
        .unwrap();
        let catalog = SessionCatalog::new(&dir);
        assert_eq!(catalog.list_sessions().len(), 1);
        let found = catalog.search("needle", &SearchOptions::default());
        assert_eq!(found.hits.len(), 1);
        // 两次调用之后目录里仍然只有会话文件本身：没有 index.json，没有 .search/
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["a.jsonl"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
