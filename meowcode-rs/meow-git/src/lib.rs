//! meow-git：MeowCode 的 Git 服务（Rust 侧）。
//!
//! 逐条对齐 `src/git/git.ts`（Node 是唯一事实来源）：
//! - 只用 `git` 子进程，不经 shell，路径一律 `--` 分隔 → 天然免疫命令注入；
//! - `core.quotepath=false` 让 `git diff` 头里的中文路径不被转成八进制；
//! - `GIT_TERMINAL_PROMPT=0` 是关键：没凭据时 push/pull 立刻失败而不是挂住等输入；
//! - 写操作串行（`write` 里的进程级互斥量），避免 `.git/index.lock` 冲突；读操作不进锁；
//! - stdout 用字节收集：`-z` 输出里路径与记录分隔都靠 NUL，先转字符串会丢信息。
//!
//! # 为什么是同步 API
//!
//! Node 的 `runGit` 是 Promise，但它底下同样是「spawn 一个进程、等它结束」。这里做成
//! 同步阻塞调用，由 meow-server 用 `spawn_blocking` 包住：`withLock` 于是退化成一把普通
//! 互斥量，超时/截断的轮询循环也不必和 tokio 的 timer 抢调度，代码短得多，
//! 行为（超时、截断、进程树 kill）与 Node 逐项对应。
//!
//! # 模块边界
//!
//! - [`exec`]：spawn、超时、stdout 上限、进程树 kill（`killProcessTree`）；
//! - [`env`]：`commandEnv` / `withBotIdentityEnv`（凭据剥离、机器人贡献者钩子）；
//! - [`paths`]：`normalizeRepoPath` / `assertInsideWorkspace` / `canonicalPathSync`；
//! - `parse`：porcelain v2、numstat、log 三个纯解析器；
//! - `service`：把工作区绑定到一组方法上（`createGitService`）。

mod commit;
mod diff;
pub mod env;
pub mod error;
pub mod exec;
mod parse;
pub mod paths;
mod read;
mod service;
mod status;
pub mod worktree;
mod write;

pub use commit::{CommitContext, collect_commit_context};
pub use diff::DiffScope;
pub use error::{GitError, GitErrorCode};
pub use service::GitService;
pub use write::ResolveSide;
