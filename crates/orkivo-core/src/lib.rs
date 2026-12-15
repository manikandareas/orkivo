//! Orkivo core: storage, providers (detection, capabilities, executable trust), PTY and the
//! session supervisor, structured chat (Anthropic Messages API) and the credential store.
//! No Tauri dependency.
pub mod accounts;
pub mod archive_preview;
pub mod cli_chat;
pub mod dbhub;
pub mod engine;
pub mod host;
pub mod inventory;
pub mod mcp_servers;
pub mod provider;
pub mod pty;
pub mod secrets;
pub mod session;
pub mod setup;
pub mod share;
pub mod ssh_hosts;
pub mod storage;
pub mod usage;
pub mod workspace_inspector;

use std::fmt;

/// Windows: a console program started from the GUI would flash a cmd window; start it hidden.
pub fn no_window(cmd: &mut std::process::Command) -> &mut std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

static DATA_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Orkivo's data folder, set once at app start (see `work_dir`).
pub fn set_data_dir(dir: std::path::PathBuf) {
    let _ = DATA_DIR.set(dir);
}

/// The folder the CLIs Orkivo starts outside any chat or workspace run in (app-servers, sign-in
/// terminals, PATH lookups): Orkivo's data folder, which only this user can write. Never `/tmp`,
/// where another user could leave a `.claude` or `.codex` folder the CLI would read as project
/// settings. The temp folder is left only where no app set one (tests).
pub(crate) fn work_dir() -> std::path::PathBuf {
    DATA_DIR.get().cloned().unwrap_or_else(std::env::temp_dir)
}

/// `\\?\C:\x` as `C:\x`; any other path is unchanged. Windows canonical paths carry that prefix,
/// and cmd.exe refuses it: as the current folder it silently works in `C:\Windows` instead, and a
/// `.cmd` CLI named that way is not found.
pub(crate) fn plain_path(path: &str) -> &str {
    match path.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest,
        _ => path,
    }
}

/// Errors carry a stable machine code; messages never include secrets.
#[derive(Debug)]
pub enum Error {
    InvalidInput(String),
    NotFound,
    Conflict(String),
    ExecutableUntrusted(String),
    ExecutableChanged,
    InputBusy,
    NotRunning,
    Storage(String),
    Io(String),
    /// The OS credential store is missing or refused access. There is no plaintext fallback.
    CredentialStore(String),
    Busy,
    /// The installed CLI is older than Orkivo supports (ADR 0024).
    Unsupported(String),
}

impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Error::InvalidInput(_) => "INVALID_INPUT",
            Error::NotFound => "NOT_FOUND",
            Error::Conflict(_) => "CONFLICT",
            Error::ExecutableUntrusted(_) => "EXECUTABLE_UNTRUSTED",
            Error::ExecutableChanged => "EXECUTABLE_CHANGED",
            Error::InputBusy => "INPUT_BUSY",
            Error::NotRunning => "NOT_RUNNING",
            Error::Storage(_) => "STORAGE",
            Error::Io(_) => "IO",
            Error::CredentialStore(_) => "CREDENTIAL_STORE_UNAVAILABLE",
            Error::Busy => "BUSY",
            Error::Unsupported(_) => "UNSUPPORTED",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::InvalidInput(m)
            | Error::Conflict(m)
            | Error::ExecutableUntrusted(m)
            | Error::Storage(m)
            | Error::Io(m)
            | Error::CredentialStore(m)
            | Error::Unsupported(m) => f.write_str(m),
            Error::Busy => f.write_str("something is still running; wait for it or stop it"),
            Error::NotFound => f.write_str("not found"),
            Error::ExecutableChanged => {
                f.write_str("executable changed since it was confirmed; confirm it again")
            }
            Error::InputBusy => f.write_str("session input queue is full"),
            Error::NotRunning => f.write_str("session is not running"),
        }
    }
}

impl std::error::Error for Error {}

impl From<sqlx::Error> for Error {
    fn from(e: sqlx::Error) -> Self {
        match e {
            sqlx::Error::RowNotFound => Error::NotFound,
            e => Error::Storage(e.to_string()),
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, Error>;
