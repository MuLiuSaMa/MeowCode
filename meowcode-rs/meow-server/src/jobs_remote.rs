//! 桌面 job-host 的客户端：后台任务跑在主进程的终端 PTY 里，用户可以在终端页签接管输入。
//!
//! 协议见 `desktop/job-host.cjs`：loopback HTTP + `x-meow-job-token`。`JobManager` 的方法是
//! 同步的，而回合在 tokio current-thread runtime 里跑，所以 HTTP 调用统一丢给一条独立线程
//!（`reqwest::blocking` 不能在 async runtime 上下文里直接用）。

use std::sync::Arc;

use meow_tool_exec::jobs::{
    JobChunk, JobInfo, JobManager, JobWaitOptions, StartJobInput, StartedJob, WaitUntil,
};
use serde_json::{Value, json};

enum Command {
    Get {
        path: String,
        query: Vec<(String, String)>,
        wait: bool,
        reply: std::sync::mpsc::Sender<Result<Value, String>>,
    },
    Post {
        path: String,
        body: Value,
        reply: std::sync::mpsc::Sender<Result<Value, String>>,
    },
}

pub struct RemoteJobManager {
    commands: std::sync::mpsc::Sender<Command>,
}

/// 进程内只建一次（env 启动后不变）：每个回合都新建会白起一条客户端线程。
pub fn shared_manager_from_env() -> Option<Arc<dyn JobManager>> {
    static SHARED: std::sync::OnceLock<Option<Arc<dyn JobManager>>> = std::sync::OnceLock::new();
    SHARED.get_or_init(manager_from_env).clone()
}

/// `MEOWCODE_JOB_HOST` / `MEOWCODE_JOB_HOST_TOKEN` 都在时启用；否则返回 `None`（本地 job）。
pub fn manager_from_env() -> Option<Arc<dyn JobManager>> {
    let base = std::env::var("MEOWCODE_JOB_HOST").ok()?.trim().to_owned();
    let token = std::env::var("MEOWCODE_JOB_HOST_TOKEN")
        .ok()?
        .trim()
        .to_owned();
    if base.is_empty() || token.is_empty() {
        return None;
    }
    Some(Arc::new(RemoteJobManager::connect(base, token)?))
}

fn worker(base: String, token: String, receiver: std::sync::mpsc::Receiver<Command>) {
    let base = base.trim_end_matches('/').to_owned();
    // loopback 控制面必须直连：环境里的 HTTP_PROXY 不能把 job-host 请求带走。
    let normal = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(30))
        .build();
    let long = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(None)
        .build();
    let (Ok(normal), Ok(long)) = (normal, long) else {
        return;
    };
    while let Ok(command) = receiver.recv() {
        match command {
            Command::Get {
                path,
                query,
                wait,
                reply,
            } => {
                let client = if wait { &long } else { &normal };
                let result = client
                    .get(format!("{base}{path}"))
                    .header("x-meow-job-token", &token)
                    .query(&query)
                    .send()
                    .and_then(|response| response.error_for_status())
                    .and_then(|response| response.json::<Value>())
                    .map_err(|error| error.to_string());
                let _ = reply.send(result);
            }
            Command::Post { path, body, reply } => {
                let result = normal
                    .post(format!("{base}{path}"))
                    .header("x-meow-job-token", &token)
                    .json(&body)
                    .send()
                    .and_then(|response| response.error_for_status())
                    .and_then(|response| response.json::<Value>())
                    .map_err(|error| error.to_string());
                let _ = reply.send(result);
            }
        }
    }
}

impl RemoteJobManager {
    fn connect(base: String, token: String) -> Option<Self> {
        let (commands, receiver) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("meow-job-host-client".to_owned())
            .spawn(move || worker(base, token, receiver))
            .ok()?;
        Some(Self { commands })
    }

    fn get(&self, path: &str, query: Vec<(String, String)>, wait: bool) -> Result<Value, String> {
        let (reply, response) = std::sync::mpsc::channel();
        self.commands
            .send(Command::Get {
                path: path.to_owned(),
                query,
                wait,
                reply,
            })
            .map_err(|_| "job host client is gone".to_owned())?;
        response
            .recv()
            .map_err(|_| "job host client is gone".to_owned())?
    }

    fn post(&self, path: &str, body: Value) -> Result<Value, String> {
        let (reply, response) = std::sync::mpsc::channel();
        self.commands
            .send(Command::Post {
                path: path.to_owned(),
                body,
                reply,
            })
            .map_err(|_| "job host client is gone".to_owned())?;
        response
            .recv()
            .map_err(|_| "job host client is gone".to_owned())?
    }
}

fn chunk(value: &Value) -> Option<JobChunk> {
    Some(JobChunk {
        data: value.get("data")?.as_str()?.to_owned(),
        offset: value.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize,
        buffer_start: value
            .get("bufferStart")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
        truncated: value
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        exited: value
            .get("exited")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        code: value.get("code").and_then(Value::as_i64),
    })
}

impl JobManager for RemoteJobManager {
    fn start(&self, input: StartJobInput) -> Result<StartedJob, String> {
        let mut body = json!({ "command": input.command });
        if let Some(cwd) = input.cwd {
            body["cwd"] = Value::String(cwd);
        }
        let value = self.post("/job/start", body)?;
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| "job host returned no id".to_owned())?;
        Ok(StartedJob {
            id: id.to_owned(),
            shell: value
                .get("shell")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    fn read(&self, id: &str, offset: Option<usize>) -> Option<JobChunk> {
        let mut query = vec![("id".to_owned(), id.to_owned())];
        if let Some(offset) = offset {
            query.push(("offset".to_owned(), offset.to_string()));
        }
        chunk(&self.get("/job/read", query, false).ok()?)
    }

    fn wait(&self, id: &str, options: JobWaitOptions) -> Option<JobChunk> {
        let mut query = vec![
            ("id".to_owned(), id.to_owned()),
            ("timeout_ms".to_owned(), options.timeout_ms.to_string()),
            (
                "until".to_owned(),
                match options.until {
                    WaitUntil::Output => "output",
                    WaitUntil::Exit => "exit",
                }
                .to_owned(),
            ),
        ];
        if let Some(offset) = options.offset {
            query.push(("offset".to_owned(), offset.to_string()));
        }
        chunk(&self.get("/job/wait", query, true).ok()?)
    }

    fn write(&self, id: &str, data: &str) -> Result<(), String> {
        self.post("/job/input", json!({ "id": id, "data": data }))?;
        Ok(())
    }

    fn resize(&self, id: &str, cols: i64, rows: i64) -> Result<bool, String> {
        self.post(
            "/job/resize",
            json!({ "id": id, "cols": cols, "rows": rows }),
        )?;
        Ok(true)
    }

    fn kill(&self, id: &str) -> Result<(), String> {
        self.post("/job/kill", json!({ "id": id }))?;
        Ok(())
    }

    fn list(&self) -> Vec<JobInfo> {
        let Ok(value) = self.get("/job/list", Vec::new(), false) else {
            return Vec::new();
        };
        value
            .get("jobs")
            .and_then(Value::as_array)
            .map(|jobs| {
                jobs.iter()
                    .filter_map(|job| {
                        Some(JobInfo {
                            id: job.get("id")?.as_str()?.to_owned(),
                            command: job
                                .get("command")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            cwd: job.get("cwd").and_then(Value::as_str).map(str::to_owned),
                            started_at: job
                                .get("startedAt")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            exited: job.get("exited").and_then(Value::as_bool).unwrap_or(false),
                            code: job.get("code").and_then(Value::as_i64),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn push_crlf(text: &mut String) {
        text.push(char::from(13));
        text.push(char::from(10));
    }

    fn serve(listener: TcpListener) {
        for _ in 0..7 {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buffer = Vec::new();
            let mut chunk = [0u8; 1024];
            let mut header_end = None;
            let mut content_length = 0usize;
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(read) => {
                        buffer.extend_from_slice(&chunk[..read]);
                        if header_end.is_none() {
                            if let Some(position) = buffer
                                .windows(4)
                                .position(|window| window == [13, 10, 13, 10])
                            {
                                header_end = Some(position + 4);
                                let headers = String::from_utf8_lossy(&buffer[..position]);
                                for line in headers.lines() {
                                    let lower = line.to_ascii_lowercase();
                                    if let Some(value) = lower.strip_prefix("content-length:") {
                                        content_length = value.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                        if let Some(end) = header_end {
                            if buffer.len() >= end + content_length {
                                break;
                            }
                        }
                    }
                    Err(_) => return,
                }
            }
            let text = String::from_utf8_lossy(&buffer);
            let request_line = text.lines().next().unwrap_or_default().to_owned();
            let path = request_line
                .split_whitespace()
                .nth(1)
                .unwrap_or("/")
                .to_owned();
            let body = if path.starts_with("/job/start") {
                r#"{"id":"job-1","shell":"pwsh"}"#
            } else if path.starts_with("/job/read") || path.starts_with("/job/wait") {
                r#"{"data":"hello","offset":5,"bufferStart":0,"truncated":false,"exited":true,"code":0}"#
            } else if path.starts_with("/job/list") {
                r#"{"jobs":[{"id":"job-1","command":"echo hi","cwd":"C:/x","startedAt":"2026-01-01T00:00:00.000Z","exited":true,"code":0}]}"#
            } else {
                r#"{"ok":true}"#
            };
            let mut response = String::new();
            response.push_str("HTTP/1.1 200 OK");
            push_crlf(&mut response);
            response.push_str("content-type: application/json");
            push_crlf(&mut response);
            response.push_str(&format!("content-length: {}", body.len()));
            push_crlf(&mut response);
            response.push_str("connection: close");
            push_crlf(&mut response);
            push_crlf(&mut response);
            response.push_str(body);
            let _ = stream.write_all(response.as_bytes());
        }
    }

    #[test]
    fn remote_job_manager_speaks_the_desktop_job_host_protocol() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock job host");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let server = std::thread::spawn(move || serve(listener));
        let manager = RemoteJobManager::connect(base, "token".to_owned()).expect("manager");
        let started = manager
            .start(StartJobInput {
                command: "echo hi".to_owned(),
                cwd: Some("C:/x".to_owned()),
            })
            .expect("start");
        assert_eq!(started.id, "job-1");
        assert_eq!(started.shell.as_deref(), Some("pwsh"));
        let chunk = manager.read("job-1", None).expect("read");
        assert_eq!(chunk.data, "hello");
        let chunk = manager
            .wait(
                "job-1",
                JobWaitOptions {
                    offset: None,
                    timeout_ms: 10,
                    until: WaitUntil::Exit,
                },
            )
            .expect("wait");
        assert!(chunk.exited);
        manager.write("job-1", "hi").expect("write");
        manager.resize("job-1", 80, 24).expect("resize");
        manager.kill("job-1").expect("kill");
        let jobs = manager.list();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].id, "job-1");
        assert!(jobs[0].exited);
        server.join().ok();
    }
}
