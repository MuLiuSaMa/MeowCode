//! `src/agent/sandbox/errors.ts`：稳定错误码与对外文案。
//!
//! server 路由与 UI 都按 code 分支，不靠文案匹配——所以这里的文案必须逐字节一致。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SandboxConfigErrorCode {
    #[serde(rename = "not_win32")]
    NotWin32,
    #[serde(rename = "not_ntfs")]
    NotNtfs,
    #[serde(rename = "network_path")]
    NetworkPath,
    #[serde(rename = "no_write_owner")]
    NoWriteOwner,
    #[serde(rename = "temp_inside_workspace")]
    TempInsideWorkspace,
    #[serde(rename = "writable_root_missing")]
    WritableRootMissing,
    #[serde(rename = "grant_timeout")]
    GrantTimeout,
    #[serde(rename = "koffi_missing")]
    KoffiMissing,
    #[serde(rename = "runner_missing")]
    RunnerMissing,
    #[serde(rename = "read_only_unsupported")]
    ReadOnlyUnsupported,
    #[serde(rename = "probe_failed")]
    ProbeFailed,
}

impl SandboxConfigErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotWin32 => "not_win32",
            Self::NotNtfs => "not_ntfs",
            Self::NetworkPath => "network_path",
            Self::NoWriteOwner => "no_write_owner",
            Self::TempInsideWorkspace => "temp_inside_workspace",
            Self::WritableRootMissing => "writable_root_missing",
            Self::GrantTimeout => "grant_timeout",
            Self::KoffiMissing => "koffi_missing",
            Self::RunnerMissing => "runner_missing",
            Self::ReadOnlyUnsupported => "read_only_unsupported",
            Self::ProbeFailed => "probe_failed",
        }
    }
}

/// `sandboxErrorMessage(code)`
pub fn sandbox_error_message(code: SandboxConfigErrorCode) -> &'static str {
    match code {
        SandboxConfigErrorCode::NotWin32 => "The command sandbox is only available on Windows.",
        SandboxConfigErrorCode::NotNtfs => "The workspace must be on a local NTFS volume.",
        SandboxConfigErrorCode::NetworkPath => "Network (UNC) paths cannot be sandboxed.",
        SandboxConfigErrorCode::NoWriteOwner => {
            "The workspace directory must be owned by the current user and grant WRITE_OWNER."
        }
        SandboxConfigErrorCode::TempInsideWorkspace => {
            "The sandbox temp root must be outside the workspace."
        }
        SandboxConfigErrorCode::WritableRootMissing => {
            "An extra writable root does not exist or is not a directory."
        }
        SandboxConfigErrorCode::GrantTimeout => "Granting the workspace write ACL timed out.",
        SandboxConfigErrorCode::KoffiMissing => {
            "koffi is not installed; the Windows sandbox runner cannot load."
        }
        SandboxConfigErrorCode::RunnerMissing => "The sandbox runner entry point is missing.",
        SandboxConfigErrorCode::ReadOnlyUnsupported => {
            "read-only sandbox mode is not implemented yet."
        }
        SandboxConfigErrorCode::ProbeFailed => "The sandbox capability probe failed.",
    }
}

/// `SandboxConfigError`：`name` / `message` / `code` / `detail` 四个字段都要对齐。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxConfigError {
    pub code: SandboxConfigErrorCode,
    pub message: String,
    pub detail: Option<String>,
}

impl SandboxConfigError {
    pub fn new(code: SandboxConfigErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
        }
    }

    pub fn with_detail(
        code: SandboxConfigErrorCode,
        message: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            detail: Some(detail.into()),
        }
    }

    pub fn name(&self) -> &'static str {
        "SandboxConfigError"
    }
}

impl std::fmt::Display for SandboxConfigError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

impl std::error::Error for SandboxConfigError {}

/// `windows/errors.ts` 的 `Win32Error`：失败契约靠 API 名 + 精确错误码。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Win32Error {
    pub api: String,
    pub win32_code: u32,
    pub detail: Option<String>,
}

impl Win32Error {
    pub fn new(api: impl Into<String>, win32_code: u32, detail: Option<String>) -> Self {
        Self {
            api: api.into(),
            win32_code,
            detail,
        }
    }

    pub fn name(&self) -> &'static str {
        "Win32Error"
    }

    pub fn message(&self) -> String {
        match &self.detail {
            Some(detail) => format!("{} failed (Win32 {}): {detail}", self.api, self.win32_code),
            None => format!("{} failed (Win32 {})", self.api, self.win32_code),
        }
    }
}

impl std::fmt::Display for Win32Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message())
    }
}

impl std::error::Error for Win32Error {}
