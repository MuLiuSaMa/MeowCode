//! `meow-agent-server`：agent server 的 Rust 旁路（阶段 1：只读路由）。
//!
//! 启动流程与 Node 服务端对齐（`src/server/server.ts` 的入口）：
//! 1. 读同一组 `MEOWCODE_*` 环境变量；
//! 2. 在 127.0.0.1 的临时端口上监听；
//! 3. 往 stdout 写一行 `{"type":"ready","url":"http://127.0.0.1:<port>","version":"…"}`。
//!
//! 区别只在传输：Node 是 fork 出来的子进程，用 IPC 通道报就绪；这里是普通子进程，
//! 用 stdout 的一行 JSON（见 `desktop/rust-sidecar.cjs`）。stdout 上不得出现任何别的内容。

use std::net::Ipv4Addr;

use meow_protocol::ServerMessage;
use meow_server::config::Config;
use meow_server::control::{self, Outbound};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

#[tokio::main]
async fn main() {
    if let Err(message) = run().await {
        eprintln!("[meow-agent-server] {message}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), String> {
    let config = Config::from_env()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, config.port))
        .await
        .map_err(|error| format!("cannot listen on 127.0.0.1:{}: {error}", config.port))?;
    let port = listener
        .local_addr()
        .map_err(|error| format!("cannot resolve the listening port: {error}"))?
        .port();
    let app = meow_server::build(&config);

    // 老版本安装的社区插件没有图标 sidecar：等插件宿主的文件监听就绪后后台补齐。
    // 只在确有缺口时访问社区源；失败下个启动再试，不影响服务就绪。
    let repair_home = config.home_dir.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        meow_server::routes_marketplace::repair_installed_plugin_icons(repair_home).await;
    });

    let (shutdown, shutdown_signal) = oneshot::channel::<()>();
    let outbound = Outbound::default();
    tokio::spawn(control::listen(
        outbound.clone(),
        app.state.events().clone(),
        shutdown,
    ));
    outbound.emit(&ServerMessage::Ready {
        url: format!("http://127.0.0.1:{port}"),
        version: config.version.clone(),
    });

    // 关停由控制通道触发：收到 shutdown 或 stdin 关闭（见 control::listen）
    let router = app.router;
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            let _ = shutdown_signal.await;
        })
        .await
        .map_err(|error| format!("server error: {error}"))
}
