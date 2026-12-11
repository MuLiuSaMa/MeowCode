//! 启动配置：与 Node 服务端读同一组 `MEOWCODE_*` 环境变量（桌面端 `buildServerEnv` 注入）。
//!
//! 阶段 1 只用到令牌、端口、会话目录三项；其余变量原样忽略——同一份环境同时交给
//! Node 与 Rust 两个进程，Rust 这边不认识的键不该导致启动失败。

use std::path::PathBuf;

use meow_protocol::APP_VERSION;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// 请求必须带 `Authorization: Bearer <token>`。
    pub token: String,
    /// 0 = 由系统分配临时端口（桌面端固定传 0）。
    pub port: u16,
    pub sessions_dir: PathBuf,
    /// `/global/health` 与就绪握手里报的版本。
    pub version: String,
    /// Node 端的 `pluginsWorkspace`：项目层记忆与规则落在它下面的 `.meowcode/`。
    pub workspace: PathBuf,
    /// Node 端的 `homeDir`：user 层记忆落在它下面的 `.meowcode/memory/`。
    pub home_dir: PathBuf,
}

impl Config {
    /// 读不到必填项时返回给人和日志看的说明；调用方负责以非零码退出。
    pub fn from_env() -> Result<Self, String> {
        let read = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };
        let token = read("MEOWCODE_SERVER_TOKEN").ok_or("MEOWCODE_SERVER_TOKEN is required")?;
        let port = match read("MEOWCODE_SERVER_PORT") {
            None => 0,
            Some(raw) => raw
                .parse()
                .map_err(|_| format!("MEOWCODE_SERVER_PORT must be a port number, got {raw:?}"))?,
        };
        let sessions_dir = read("MEOWCODE_SESSIONS_DIR")
            .ok_or("MEOWCODE_SESSIONS_DIR is required")?
            .into();
        // Node 是 `workspace ?? process.cwd()`：`??` 只在 null/undefined 时回落，
        // 桌面端总是注入这个键（可能是空串），所以空串要照用，不能再回落到 cwd。
        let workspace = match std::env::var("MEOWCODE_WORKSPACE") {
            Ok(value) => PathBuf::from(value),
            Err(_) => std::env::current_dir().unwrap_or_default(),
        };
        // Node 是 `MEOWCODE_HOME_DIR || os.homedir()`：`||` 连空串一起回落。
        let home_dir = read("MEOWCODE_HOME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(default_home_dir);
        Ok(Self {
            token,
            port,
            sessions_dir,
            version: APP_VERSION.to_owned(),
            workspace,
            home_dir,
        })
    }
}

/// Node 的 `os.homedir()`：Windows 读 `USERPROFILE`，其它平台读 `HOME`。
fn default_home_dir() -> PathBuf {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(name)
        .map(PathBuf::from)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 同一进程里的测试共享环境变量：改写与还原必须串行，否则两个用例会互相读到对方的值
    /// （`from_env` 读不到必填项就 `unwrap` 炸）。
    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn lock_env() -> std::sync::MutexGuard<'static, ()> {
        ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn reads_the_same_variable_names_as_the_node_server() {
        let _guard = lock_env();
        let vars = [
            ("MEOWCODE_SERVER_TOKEN", "secret"),
            ("MEOWCODE_SERVER_PORT", "43123"),
            ("MEOWCODE_SESSIONS_DIR", "D:\\data\\sessions"),
        ];
        let previous: Vec<(String, Option<std::ffi::OsString>)> = vars
            .iter()
            .map(|(key, _)| ((*key).to_owned(), std::env::var_os(key)))
            .collect();
        for (key, value) in vars {
            // 同一进程里的测试共享环境变量：这里改写的只有本用例用到的三个键
            unsafe { std::env::set_var(key, value) };
        }
        let config = Config::from_env();
        for (key, value) in previous {
            match value {
                Some(value) => unsafe { std::env::set_var(&key, value) },
                None => unsafe { std::env::remove_var(&key) },
            }
        }
        let config = config.unwrap();
        assert_eq!(config.token, "secret");
        assert_eq!(config.port, 43123);
        assert_eq!(config.sessions_dir, PathBuf::from("D:\\data\\sessions"));
        assert_eq!(config.version, APP_VERSION);
    }

    #[test]
    fn workspace_keeps_an_empty_value_while_home_dir_falls_back() {
        let _guard = lock_env();
        let vars = [
            ("MEOWCODE_SERVER_TOKEN", "secret"),
            ("MEOWCODE_SESSIONS_DIR", "D:\\data\\sessions"),
            // 桌面端总是注入这两个键，可能为空串
            ("MEOWCODE_WORKSPACE", ""),
            ("MEOWCODE_HOME_DIR", ""),
        ];
        let previous: Vec<(String, Option<std::ffi::OsString>)> = vars
            .iter()
            .map(|(key, _)| ((*key).to_owned(), std::env::var_os(key)))
            .collect();
        for (key, value) in vars {
            unsafe { std::env::set_var(key, value) };
        }
        let config = Config::from_env().unwrap();
        for (key, value) in previous {
            match value {
                Some(value) => unsafe { std::env::set_var(&key, value) },
                None => unsafe { std::env::remove_var(&key) },
            }
        }
        // `??` 不回落：空串照用，project 层记忆因此落在相对路径 .meowcode/memory
        assert_eq!(config.workspace, PathBuf::from(""));
        // `||` 回落：空串等于没配
        assert_eq!(config.home_dir, default_home_dir());
    }
}
