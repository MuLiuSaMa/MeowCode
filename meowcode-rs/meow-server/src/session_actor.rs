//! 会话 actor：一条会话一个专用线程持有 [`HostSession`]，回合经通道投递、串行执行。
//!
//! 为什么要这一层：[`HostSession`] 不能跨线程（`SessionStore` 里的 `Box<dyn IdSource>` /
//! `Box<dyn Clock>` 没有 `Send`，见 `turn_host` 的模块文档缺口 3），同一会话也没有内部互斥。
//! Node 端的形状是「每个会话一个 `AgentRuntime`」：`AgentRuntime.prompt()` 发现本会话已有回合在
//! 跑时，把新消息写进 `promptQueue` 并在当前回合结束后按 FIFO 继续（`src/agent/runtime.ts:3530`
//! 起的 `if (this.turnAbort) { … appendQueuedPrompt … }` 与随后的 `while (this.promptQueue.length)`）；
//! 服务端路由的注释把口径写死了：「每个会话独立 runtime：别的会话在跑不影响这里；同一会话
//! 运行中会自动排队」（`src/server/server.ts` 的 `/session/prompt`）。
//!
//! 所以这里选**排队**而不是拒绝：
//!
//! - 一条会话 = 一个 [`SessionActor`] = 一个专用 OS 线程 + 一个 current-thread tokio 运行时；
//! - 线程独占 `HostSession` 与 `ServerTurnHost`，`run_turn` 一个接一个跑，编译期上就不可能并发；
//! - 外部用 [`SessionActor::run_turn`] 投递 `TurnPlan`，请求进 FIFO 队列（容量满了等空位，
//!   不拒绝），结果经 oneshot 回传；
//! - 事件仍由宿主写进共享的 [`EventHub`]：`seq` 全局单调，按 `sessionId` 区分归属；
//! - 不同会话是不同线程、不同 `HostSession`、不同会话文件，因此可以真正并行。
//!
//! 与 Node 的差异：这个句柄的通道队列只在内存里，不落 `queued_prompt`。生产路径
//! （`POST /session/prompt`）用的是 `routes_prompt` 自己的会话线程，那边带可寻址的排队队列与
//! 落盘（见该模块的「排队项」一节）。
//!
//! 打开会话之后、放行第一个 job 之前先跑一次 [`recover_host_session`]：上次进程被杀时留下的
//! 半截回合（只有 `turn_start`、缺 tool 结果、`.partial/` 残文、未决审批、未闭合压缩）按
//! Node `recoverSession` 的口径收尾，历史才合法，新回合也不会和旧回合缠在一起。
//!
//! [`HostSession`]: crate::turn_host::HostSession
//! [`EventHub`]: crate::events::EventHub

use std::fmt;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::mpsc as std_mpsc;
use std::thread::{self, JoinHandle};

use meow_core::resume::{RecoveryResult, recover_session};
use meow_core::turn::{TurnOutcome, TurnPlan};
use meow_session::{RandomIds, SessionError};
use tokio::sync::{mpsc, oneshot};

use crate::events::EventHub;
use crate::turn_host::{HostError, HostSession, ServerTurnHost};

/// 待跑回合的队列深度。满了之后 [`SessionActor::run_turn`] 等空位（背压），不拒绝请求。
/// Node 的 `promptQueue` 是数组、没有上限；这里给一个上限只是为了内存有界，语义仍是排队。
const QUEUE_CAPACITY: usize = 64;

/// actor 的失败。会话 / 宿主错误是「打开会话、装配宿主」阶段的；`Closed` / `ThreadPanic`
/// 是 actor 生命周期错误。
#[derive(Debug)]
pub enum ActorError {
    /// 会话打不开（文件损坏、头部缺失、IO）。
    Session(SessionError),
    /// 宿主装配失败（生产路径上只有传输建不起来）。
    Host(HostError),
    /// 线程建不起来。
    ThreadSpawn(std::io::Error),
    /// actor 线程内的 tokio 运行时建不起来。
    Runtime(std::io::Error),
    /// actor 线程已经退出（通道关闭或回合执行中 panic 后 oneshot 被丢弃）。
    Closed,
    /// 投递的 `TurnPlan.session_id` 与 actor 持有的会话不一致：拒绝，避免事件和会话文件串台。
    WrongSession { expected: String, got: String },
    /// actor 线程 panic（`shutdown` 回收句柄时发现）。
    ThreadPanic,
}

impl fmt::Display for ActorError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session(error) => write!(formatter, "session error: {error}"),
            Self::Host(error) => write!(formatter, "turn host error: {error}"),
            Self::ThreadSpawn(error) => {
                write!(formatter, "cannot spawn the session actor thread: {error}")
            }
            Self::Runtime(error) => {
                write!(formatter, "cannot build the session actor runtime: {error}")
            }
            Self::Closed => formatter.write_str("session actor is closed"),
            Self::WrongSession { expected, got } => write!(
                formatter,
                "turn for session {got} was submitted to the actor for session {expected}"
            ),
            Self::ThreadPanic => formatter.write_str("session actor thread panicked"),
        }
    }
}

impl std::error::Error for ActorError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Session(error) => Some(error),
            Self::Host(error) => Some(error),
            Self::ThreadSpawn(error) | Self::Runtime(error) => Some(error),
            Self::Closed | Self::WrongSession { .. } | Self::ThreadPanic => None,
        }
    }
}

impl From<SessionError> for ActorError {
    fn from(error: SessionError) -> Self {
        Self::Session(error)
    }
}

impl From<HostError> for ActorError {
    fn from(error: HostError) -> Self {
        Self::Host(error)
    }
}

enum Command {
    Turn {
        // TurnPlan 比 Shutdown 的分支大一个量级，装箱避免整条通道按最大变体占位。
        plan: Box<TurnPlan>,
        reply: oneshot::Sender<Result<TurnOutcome, ActorError>>,
    },
    Shutdown {
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
}

/// 一条会话的句柄：投递回合、关停、回收线程。
///
/// 句柄本身可以跨线程共享（`Send + Sync`），用 `Arc<SessionActor>` 给多个请求方即可；同一会话的
/// 回合按投递顺序串行执行。最后一次 `Arc` 被丢弃时通道关闭，actor 在跑完当前回合后关闭会话文件
/// 并退出（不阻塞调用方）；需要确定性回收时用 [`SessionActor::shutdown`]。
pub struct SessionActor {
    session_id: String,
    sender: mpsc::Sender<Command>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl SessionActor {
    /// 生产装配：actor 线程里用真实 HTTP 传输建宿主，事件写进 `events`。
    pub fn spawn<F>(events: std::sync::Arc<EventHub>, open: F) -> Result<Self, ActorError>
    where
        F: FnOnce() -> Result<HostSession, SessionError> + Send + 'static,
    {
        Self::spawn_with(open, move || ServerTurnHost::new(events))
    }

    /// 注入装配：`open` 与 `make_host` 都在 actor 线程上执行。
    ///
    /// `open` 负责打开 / 新建会话（`HostSession` 是 `!Send`，只能在它最终运行的线程上构造）；
    /// `make_host` 负责装配该会话的宿主（时钟 / id / trace / 桩传输都从这里注入）。
    pub fn spawn_with<F, H>(open: F, make_host: H) -> Result<Self, ActorError>
    where
        F: FnOnce() -> Result<HostSession, SessionError> + Send + 'static,
        H: FnOnce() -> Result<ServerTurnHost, HostError> + Send + 'static,
    {
        let (sender, receiver) = mpsc::channel(QUEUE_CAPACITY);
        let (ready_tx, ready_rx) = std_mpsc::sync_channel(1);
        let join = thread::Builder::new()
            .name("meow-session-actor".to_owned())
            .spawn(move || actor_thread(open, make_host, receiver, ready_tx))
            .map_err(ActorError::ThreadSpawn)?;
        match ready_rx.recv() {
            Ok(Ok(session_id)) => Ok(Self {
                session_id,
                sender,
                join: Mutex::new(Some(join)),
            }),
            Ok(Err(error)) => {
                let _ = join.join();
                Err(error)
            }
            Err(_) => {
                let _ = join.join();
                Err(ActorError::Closed)
            }
        }
    }

    /// 本 actor 持有的会话 id（会话头的 `id`）。
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// actor 线程是否已经结束。`shutdown` 回收过句柄后恒为 `true`。
    pub fn is_finished(&self) -> bool {
        self.join
            .lock()
            .expect("actor join mutex")
            .as_ref()
            .is_none_or(JoinHandle::is_finished)
    }

    /// 投递一个回合并等结果。同一 actor 上的并发调用按通道 FIFO 排队，一次只跑一个。
    ///
    /// 事件不进返回值：宿主已经把帧写进 [`EventHub`]（`/event` 的补发 / 整流语义因此不变）。
    pub async fn run_turn(&self, plan: TurnPlan) -> Result<TurnOutcome, ActorError> {
        let (reply, receiver) = oneshot::channel();
        self.sender
            .send(Command::Turn {
                plan: Box::new(plan),
                reply,
            })
            .await
            .map_err(|_| ActorError::Closed)?;
        receiver.await.map_err(|_| ActorError::Closed)?
    }

    /// 关停：排在已投递的回合之后，关闭会话文件，回收线程。幂等。
    pub async fn shutdown(&self) -> Result<(), ActorError> {
        let (reply, receiver) = oneshot::channel();
        let delivered = self.sender.send(Command::Shutdown { reply }).await.is_ok();
        let outcome = if delivered {
            receiver.await.map_err(|_| ActorError::Closed)?
        } else {
            Ok(())
        };
        self.join_thread().await?;
        Ok(outcome?)
    }

    async fn join_thread(&self) -> Result<(), ActorError> {
        let handle = self.join.lock().expect("actor join mutex").take();
        let Some(handle) = handle else {
            return Ok(());
        };
        tokio::task::spawn_blocking(move || handle.join())
            .await
            .map_err(|_| ActorError::ThreadPanic)?
            .map_err(|_| ActorError::ThreadPanic)?;
        Ok(())
    }
}

/// 进程重启后的收尾：把上一次没闭合的回合按 Node 的 `recoverSession` 口径处理掉。
///
/// `HostSession::load` 只把文件读进内存；不先跑这一步，下一个回合会把新的 `turn_start`
/// 接在一个还开着的回合后面，模型历史里也会缺 tool 配对 / 半截回答。幂等：已经收尾过的
/// 会话不写任何东西（第二次加载 `recovered` 为 `false`）。
pub(crate) fn recover_host_session(
    session: &mut HostSession,
) -> Result<RecoveryResult, SessionError> {
    recover_session(session.store_mut(), &mut RandomIds::default())
}

/// actor 线程主体：建运行时 → 打开会话 / 装配宿主 → 启动握手 → 串行消费命令。
fn actor_thread(
    open: impl FnOnce() -> Result<HostSession, SessionError> + Send,
    make_host: impl FnOnce() -> Result<ServerTurnHost, HostError> + Send,
    mut receiver: mpsc::Receiver<Command>,
    ready: std_mpsc::SyncSender<Result<String, ActorError>>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = ready.send(Err(ActorError::Runtime(error)));
            return;
        }
    };
    runtime.block_on(async move {
        let mut session = match open() {
            Ok(session) => session,
            Err(error) => {
                let _ = ready.send(Err(ActorError::Session(error)));
                return;
            }
        };
        let session_id = match session.id() {
            Ok(id) => id,
            Err(error) => {
                let _ = session.close();
                let _ = ready.send(Err(ActorError::Session(error)));
                return;
            }
        };
        let mut host = match make_host() {
            Ok(host) => host,
            Err(error) => {
                let _ = session.close();
                let _ = ready.send(Err(ActorError::Host(error)));
                return;
            }
        };
        // 会话文件可能来自被杀掉的进程：先收尾再放行第一个 job。
        match recover_host_session(&mut session) {
            Ok(recovery) if recovery.recovered => eprintln!(
                "[meow-server] recovered session {session_id}: {}",
                recovery.actions.join(", ")
            ),
            Ok(_) => {}
            Err(error) => {
                let _ = session.close();
                let _ = ready.send(Err(ActorError::Session(error)));
                return;
            }
        }
        let session_cwd = session_cwd(&session);
        crate::node_peer::emit_session_start(
            &session_id,
            &session_cwd
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
        );
        if ready.send(Ok(session_id.clone())).is_err() {
            // 调用方没等启动握手就走了：按关停处理
            let _ = session.close();
            return;
        }

        while let Some(command) = receiver.recv().await {
            match command {
                Command::Turn { plan, reply } => {
                    let result = run_one(
                        &mut session,
                        &mut host,
                        &session_id,
                        session_cwd.as_deref(),
                        *plan,
                    )
                    .await;
                    // 接收方取消（调用方不再等）时回合也已经跑完，不影响会话一致性
                    let _ = reply.send(result);
                }
                Command::Shutdown { reply } => {
                    emit_session_end(&session_id, session_cwd.as_deref());
                    let _ = reply.send(session.close());
                    return;
                }
            }
        }
        // 所有句柄都 drop 了：把会话文件关掉再结束线程
        emit_session_end(&session_id, session_cwd.as_deref());
        let _ = session.close();
    });
}

/// 会话关闭前的观察 hook：`interrupt(shutdown)` + `session_end(shutdown)`。
fn emit_session_end(session_id: &str, cwd: Option<&std::path::Path>) {
    let cwd = cwd
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    crate::node_peer::emit_hook(
        "interrupt",
        serde_json::json!({
            "hook": "interrupt",
            "sessionId": session_id,
            "reason": "shutdown",
            "source": "system",
        }),
    );
    crate::node_peer::emit_session_end(session_id, &cwd, "shutdown");
}

async fn run_one(
    session: &mut HostSession,
    host: &mut ServerTurnHost,
    session_id: &str,
    session_cwd: Option<&std::path::Path>,
    plan: TurnPlan,
) -> Result<TurnOutcome, ActorError> {
    if plan.session_id != session_id {
        return Err(ActorError::WrongSession {
            expected: session_id.to_owned(),
            got: plan.session_id,
        });
    }
    let workspace = plan
        .workspace
        .as_deref()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| session_cwd.map(std::path::Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let vision = crate::provider_registry::accepts_images(Some(&plan.provider));
    let pdf_documents = crate::provider_registry::accepts_pdf(Some(&plan.provider));
    let read_roots = crate::turn_host::attachment_read_roots(&plan.messages, &plan.text);
    host.set_hook_modes(
        &plan.approval_mode,
        &crate::routes_prompt::chat_mode(session.store()),
    );
    let mut runner = host
        .runner(&workspace, &plan.approval_mode)
        .with_chat_mode(&crate::routes_prompt::chat_mode(session.store()))
        .with_session_id(&session.id().unwrap_or_default())
        .with_vision(vision)
        .with_pdf_documents(pdf_documents)
        .with_extra_read_roots(read_roots)
        .with_remote_jobs_if_configured();
    if let Ok(sessions_dir) = std::env::var("MEOWCODE_SESSIONS_DIR") {
        if !sessions_dir.trim().is_empty() {
            runner = runner.with_session_search(sessions_dir, Some(plan.session_id.clone()));
        }
    }
    Ok(session.run_turn(host, &runner, &plan).await)
}

/// 会话头的 `cwd`（`path.resolve(cwd)` 后的绝对路径）。只读第一行。
fn session_cwd(session: &HostSession) -> Option<PathBuf> {
    let header = session.store().entries().first()?;
    let cwd = header.get("cwd")?.as_string()?.to_utf8()?;
    Some(PathBuf::from(cwd))
}
