//! Session supervisor: persisted lifecycle, bounded output with ack-based backpressure,
//! per-session I/O threads (no cross-session locks during I/O) and process-group cleanup.
//!
//! Threads per session:
//! - reader: PTY -> bounded channel. Blocks when full, so the kernel PTY buffer fills and the
//!   child blocks on write (real backpressure, no unbounded buffering).
//! - forwarder: channel -> sink, at most `ack_window` un-acked bytes in flight; keeps a bounded
//!   scrollback for re-attaching after a UI reload.
//! - writer: bounded input queue -> PTY. A child that never reads stalls only this thread.
//! - waiter: polls for exit, cleans the process group, drains output, persists the end state.
use crate::plain_path;
use crate::provider::{ProviderKind, Support, recheck_executable};
use crate::pty::{self, Pty};
use crate::storage::{SessionLaunchInfo, SessionRecord, SessionState, Store, validate_dir};
use crate::{Error, Result};
use portable_pty::{Child, MasterPty};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
pub enum SessionEvent {
    Output {
        seq: u64,
        data: Vec<u8>,
    },
    State {
        state: SessionState,
    },
    Exit {
        state: SessionState,
        exit_code: Option<i64>,
        signal: Option<String>,
    },
}

pub type Sink = Arc<dyn Fn(SessionEvent) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct Limits {
    pub read_chunk: usize,
    pub channel_chunks: usize,
    pub ack_window: u64,
    pub scrollback: usize,
    pub input_queue: usize,
    pub max_input: usize,
    pub stop_grace: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            read_chunk: 4096,
            channel_chunks: 16,
            ack_window: 512 * 1024,
            scrollback: 1024 * 1024,
            input_queue: 64,
            max_input: 64 * 1024,
            stop_grace: Duration::from_secs(3),
        }
    }
}

struct Flow {
    sent: u64,
    acked: u64,
    sink: Sink,
    scrollback: VecDeque<u8>,
    /// Set once the child exited: drain remaining (bounded) output without waiting for acks.
    draining: bool,
    /// Visible to paired Host devices (ADR 0009). Off by default; gone with the session.
    shared: bool,
    /// Remote viewers. They never count towards the ack window, so their sinks must not
    /// block (drop output instead).
    watchers: Vec<(u64, Sink)>,
}

struct Session {
    id: String,
    /// A split-pane shell (not in session history).
    shell: bool,
    launch_info: SessionLaunchInfo,
    /// Last folder set through `cd`; the current folder where the OS does not expose it.
    cd_hint: Mutex<Option<String>>,
    state: Mutex<SessionState>,
    input: SyncSender<Vec<u8>>,
    /// `None` once closed, which Windows does as soon as the child exits (see `wait_loop`).
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    child: Mutex<Box<dyn Child + Send + Sync>>,
    #[cfg(unix)] // process-group signals are Unix-only
    pid: Option<u32>,
    flow: Mutex<Flow>,
    flow_cv: Condvar,
    done: Mutex<bool>,
    done_cv: Condvar,
}

pub struct Supervisor {
    store: Store,
    rt: tokio::runtime::Handle,
    limits: Limits,
    #[cfg(unix)]
    claude_usage: std::sync::OnceLock<(PathBuf, PathBuf)>,
    /// Held only to look up / insert / remove handles, never across I/O.
    sessions: Mutex<HashMap<String, Arc<Session>>>,
}

/// Per-session launch choices (ADR 0010/0013): account home folder and model. Both optional.
#[derive(Debug, Default, Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchOptions {
    /// Named account selected by the UI, if any.
    pub account_id: Option<String>,
    /// Use Orkivo’s status line for this Claude Code session only.
    #[serde(default)]
    pub collect_claude_usage: bool,
    /// Existing absolute folder passed as the provider's home variable
    /// (`CLAUDE_CONFIG_DIR` / `CODEX_HOME`): one folder = one login.
    pub config_dir: Option<String>,
    /// Model alias or id passed as `--model`.
    pub model: Option<String>,
    /// Existing absolute folder to start in instead of the workspace folder (e.g. a terminal's current folder).
    #[serde(default)]
    pub cwd: Option<String>,
}

/// `cd` for the pane's shell: cmd.exe on Windows, a POSIX shell elsewhere. Ctrl-U first clears a half-typed line.
fn cd_command(dir: &str) -> Result<String> {
    let bad = || Error::InvalidInput("this folder name cannot be typed safely".into());
    if dir.contains(['\r', '\n', '\0']) {
        return Err(bad());
    }
    if cfg!(windows) {
        // Inside quotes cmd.exe still expands %VAR% and !VAR!; refuse instead of escaping.
        if dir.contains(['"', '%', '!', '^']) {
            return Err(bad());
        }
        return Ok(format!("cd /d \"{dir}\"\r"));
    }
    Ok(format!("\u{15}cd -- '{}'\r", dir.replace('\'', r"'\''")))
}

/// A model alias or id safe to pass as one `--model` argument.
pub fn check_model_name(m: &str) -> Result<&str> {
    let ok = (1..=64).contains(&m.len())
        && !m.starts_with('-')
        && m.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-:[]".contains(c));
    ok.then_some(m)
        .ok_or_else(|| Error::InvalidInput("invalid model name".into()))
}

impl LaunchOptions {
    /// Returns extra argv and the canonical config folder, rejecting anything unsafe.
    fn validate(&self) -> Result<(Vec<String>, Option<PathBuf>)> {
        let config_dir = self.config_dir.as_deref().filter(|d| !d.is_empty());
        let model = self.model.as_deref().filter(|m| !m.is_empty());
        let mut args = Vec::new();
        if let Some(m) = model {
            check_model_name(m)?;
            args = vec!["--model".into(), m.into()];
        }
        // Accept `~/…` as typed in the UI; anything else must already be absolute.
        let home = std::env::home_dir().map(|h| h.to_string_lossy().into_owned());
        let dir = config_dir
            .map(|d| match (d.strip_prefix("~/"), &home) {
                (Some(rest), Some(h)) => validate_dir(&format!("{h}/{rest}")),
                _ => validate_dir(d),
            })
            .transpose()?;
        Ok((args, dir))
    }
}

const TERM_ENV: &[(&str, &str)] = &[("TERM", "xterm-256color"), ("COLORTERM", "truecolor")];

impl Supervisor {
    pub fn new(store: Store, rt: tokio::runtime::Handle, limits: Limits) -> Arc<Self> {
        Arc::new(Self {
            store,
            rt,
            limits,
            #[cfg(unix)]
            claude_usage: std::sync::OnceLock::new(),
            sessions: Mutex::default(),
        })
    }

    #[cfg(unix)]
    pub fn configure_claude_usage(&self, executable: PathBuf, db: PathBuf) {
        let _ = self.claude_usage.set((executable, db));
    }

    fn get(&self, id: &str) -> Result<Arc<Session>> {
        self.sessions
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or(Error::NotFound)
    }

    pub fn active_ids(&self) -> Vec<String> {
        self.sessions.lock().unwrap().keys().cloned().collect()
    }

    /// Returns recent session records with the launch details of still-active PTYs.
    pub async fn list_sessions(&self, limit: i64) -> Result<Vec<SessionRecord>> {
        let mut records = self.store.list_sessions(limit).await?;
        let sessions = self.sessions.lock().unwrap();
        for record in &mut records {
            record.launch = sessions
                .get(&record.id)
                .map(|session| session.launch_info.clone());
        }
        Ok(records)
    }

    /// Validates workspace, profile and executable trust, then launches the provider CLI.
    pub async fn start(
        self: &Arc<Self>,
        workspace_id: &str,
        profile_id: &str,
        rows: u16,
        cols: u16,
        sink: Sink,
    ) -> Result<SessionRecord> {
        self.start_with(
            workspace_id,
            profile_id,
            &LaunchOptions::default(),
            rows,
            cols,
            sink,
        )
        .await
    }

    /// Like `start`, with an optional Claude account (config folder) and model.
    pub async fn start_with(
        self: &Arc<Self>,
        workspace_id: &str,
        profile_id: &str,
        opts: &LaunchOptions,
        rows: u16,
        cols: u16,
        sink: Sink,
    ) -> Result<SessionRecord> {
        let ws = self.store.get_workspace(workspace_id).await?;
        let root = ws
            .root_path
            .ok_or_else(|| Error::InvalidInput("workspace has no folder".into()))?;
        let cwd = validate_dir(
            opts.cwd
                .as_deref()
                .filter(|c| !c.is_empty())
                .unwrap_or(&root),
        )?;
        let profile = self.store.get_profile(profile_id).await?;
        let kind = ProviderKind::parse(&profile.provider_kind)
            .ok_or_else(|| Error::Storage("unknown provider kind".into()))?;
        if kind.capabilities().pty_launch != Support::Supported {
            return Err(Error::InvalidInput(
                "provider does not support PTY launch".into(),
            ));
        }
        let (extra_args, config_dir) = opts.validate()?;
        let account_name = if let Some(account_id) = opts.account_id.as_deref() {
            let account = self
                .store
                .list_accounts()
                .await?
                .into_iter()
                .find(|account| account.id == account_id)
                .ok_or(Error::NotFound)?;
            if account.provider_kind != kind.as_str()
                || config_dir.as_deref() != Some(Path::new(&account.config_dir))
            {
                return Err(Error::InvalidInput(
                    "account does not match the launch profile".into(),
                ));
            }
            Some(account.name)
        } else {
            None
        };
        let exe = recheck_executable(Path::new(&profile.executable_path), &profile.fingerprint)?;
        pty::size(rows, cols)?;

        let mut argv = kind.launch_argv(&exe.path);
        argv.extend(extra_args);
        let mut env = TERM_ENV.to_vec();
        let config_dir = config_dir.map(|d| d.to_string_lossy().into_owned());
        if let Some(d) = &config_dir {
            env.push((kind.home_env(), d));
        }
        if opts.collect_claude_usage {
            #[cfg(not(unix))]
            return Err(Error::InvalidInput(
                "Claude usage collection requires Unix.".into(),
            ));
            #[cfg(unix)]
            {
                let account_id = opts
                    .account_id
                    .as_deref()
                    .filter(|_| kind == ProviderKind::ClaudeCode)
                    .ok_or_else(|| {
                        Error::InvalidInput(
                            "Choose a named Claude account to collect usage.".into(),
                        )
                    })?;
                let (executable, db) = self.claude_usage.get().ok_or_else(|| {
                    Error::InvalidInput("Claude usage collection is unavailable.".into())
                })?;
                let db = db
                    .to_str()
                    .ok_or_else(|| Error::InvalidInput("Invalid usage database path.".into()))?;
                argv.push("--settings".into());
                argv.push(crate::usage::claude_statusline_settings(executable)?);
                env.push((crate::usage::CLAUDE_USAGE_DB_ENV, db));
                env.push((crate::usage::CLAUDE_USAGE_ACCOUNT_ENV, account_id));
            }
        }

        let id = uuid::Uuid::new_v4().to_string();
        let mut rec = self
            .store
            .insert_session(&id, workspace_id, profile_id)
            .await?;
        self.store
            .set_session_state(&id, SessionState::Starting, None)
            .await?;
        let pty = match pty::spawn(&argv, &cwd, &env, kind.cleared_env(), rows, cols) {
            Ok(p) => p,
            Err(e) => {
                self.store
                    .set_session_state(&id, SessionState::Failed, None)
                    .await?;
                return Err(e);
            }
        };
        self.store
            .set_session_state(&id, SessionState::Running, None)
            .await?;
        rec.state = SessionState::Running.as_str().into();
        let launch_info = SessionLaunchInfo {
            workspace_folder: plain_path(&cwd.to_string_lossy()).to_owned(),
            profile_label: profile.label,
            account_name,
            config_dir,
            model: opts.model.clone().filter(|model| !model.is_empty()),
        };
        rec.launch = Some(launch_info.clone());
        self.launch(id, launch_info, pty, sink, false);
        Ok(rec)
    }

    /// Starts the user's shell in `cwd` for a split pane. Shell panes are not recorded in session history.
    pub fn start_shell(
        self: &Arc<Self>,
        cwd: &str,
        rows: u16,
        cols: u16,
        sink: Sink,
    ) -> Result<String> {
        let cwd = validate_dir(cwd)?;
        pty::size(rows, cols)?;
        #[cfg(unix)]
        let shell = std::env::var("SHELL")
            .ok()
            .filter(|shell| Path::new(shell).is_absolute())
            .unwrap_or_else(|| "/bin/sh".into());
        #[cfg(not(unix))]
        let shell = std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".into());
        let pty = pty::spawn(
            std::slice::from_ref(&shell),
            &cwd,
            TERM_ENV,
            &[],
            rows,
            cols,
        )?;
        let id = uuid::Uuid::new_v4().to_string();
        let info = SessionLaunchInfo {
            workspace_folder: plain_path(&cwd.to_string_lossy()).to_owned(),
            profile_label: "Shell".into(),
            account_name: None,
            config_dir: None,
            model: None,
        };
        self.launch(id.clone(), info, pty, sink, true);
        Ok(id)
    }

    /// Opens an SSH pane: the system `ssh` client in a PTY, started in the user's home folder.
    /// Treated like a shell pane (no history, re-attachable, stopped as an orphan).
    pub fn start_ssh(
        self: &Arc<Self>,
        host: &crate::ssh_hosts::SshHost,
        rows: u16,
        cols: u16,
        sink: Sink,
    ) -> Result<String> {
        crate::ssh_hosts::check_destination(&host.destination)?;
        pty::size(rows, cols)?;
        let home = std::env::home_dir()
            .filter(|home| home.is_dir())
            .unwrap_or_else(|| PathBuf::from("/"));
        let pty = pty::spawn(&host.argv(), &home, TERM_ENV, &[], rows, cols)?;
        let id = uuid::Uuid::new_v4().to_string();
        let info = SessionLaunchInfo {
            workspace_folder: home.to_string_lossy().into_owned(),
            profile_label: format!("SSH {}", host.name),
            account_name: None,
            config_dir: None,
            model: None,
        };
        self.launch(id.clone(), info, pty, sink, true);
        Ok(id)
    }

    /// Current folder of a live session's process; falls back to its launch folder where the OS does not expose it.
    pub fn cwd(&self, id: &str) -> Result<String> {
        let s = self
            .sessions
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or(Error::NotFound)?;
        #[cfg(target_os = "linux")]
        if let Some(dir) = s
            .pid
            .and_then(|pid| std::fs::read_link(format!("/proc/{pid}/cwd")).ok())
        {
            return Ok(dir.to_string_lossy().into_owned());
        }
        let hint = s.cd_hint.lock().unwrap().clone();
        Ok(hint.unwrap_or_else(|| s.launch_info.workspace_folder.clone()))
    }

    /// Types a `cd` to an existing folder into a shell pane (not an agent) and returns the folder.
    pub fn cd(&self, id: &str, dir: &str) -> Result<String> {
        let s = self.get(id)?;
        if !s.shell {
            return Err(Error::InvalidInput(
                "only a shell pane can change folder".into(),
            ));
        }
        let dir = validate_dir(dir)?.to_string_lossy().into_owned();
        let dir = plain_path(&dir).to_owned();
        self.write(id, cd_command(&dir)?.as_bytes())?;
        *s.cd_hint.lock().unwrap() = Some(dir.clone());
        Ok(dir)
    }

    fn launch(
        self: &Arc<Self>,
        id: String,
        launch_info: SessionLaunchInfo,
        pty: Pty,
        sink: Sink,
        shell: bool,
    ) {
        let l = &self.limits;
        let (in_tx, in_rx) = mpsc::sync_channel::<Vec<u8>>(l.input_queue);
        let (out_tx, out_rx) = mpsc::sync_channel::<Vec<u8>>(l.channel_chunks);
        let Pty {
            master,
            writer,
            reader,
            child,
        } = pty;
        let s = Arc::new(Session {
            id: id.clone(),
            shell,
            launch_info,
            cd_hint: Mutex::new(None),
            state: Mutex::new(SessionState::Running),
            input: in_tx,
            #[cfg(unix)]
            pid: child.process_id(),
            master: Mutex::new(Some(master)),
            child: Mutex::new(child),
            flow: Mutex::new(Flow {
                sent: 0,
                acked: 0,
                sink,
                scrollback: VecDeque::new(),
                draining: false,
                shared: false,
                watchers: Vec::new(),
            }),
            flow_cv: Condvar::new(),
            done: Mutex::new(false),
            done_cv: Condvar::new(),
        });
        self.sessions.lock().unwrap().insert(id, s.clone());

        let chunk = l.read_chunk;
        std::thread::spawn(move || read_loop(reader, out_tx, chunk));
        let (fwd_done_tx, fwd_done_rx) = mpsc::channel::<()>();
        let (fs, window, cap) = (s.clone(), l.ack_window, l.scrollback);
        std::thread::spawn(move || {
            forward_loop(&fs, out_rx, window, cap);
            drop(fwd_done_tx);
        });
        std::thread::spawn(move || write_loop(writer, in_rx));
        let sup = self.clone();
        std::thread::spawn(move || sup.wait_loop(&s, fwd_done_rx));
    }

    /// Persists a transition under the session's state lock so DB order matches memory order.
    /// Must run on a plain thread (uses `block_on`).
    fn transition(&self, s: &Session, next: SessionState, exit_code: Option<i64>) -> bool {
        let mut st = s.state.lock().unwrap();
        if !st.can_become(next) {
            return false;
        }
        *st = next;
        if let Err(e) = self
            .rt
            .block_on(self.store.set_session_state(&s.id, next, exit_code))
        {
            // Metadata only; the process lifecycle continues. Reconciled on next startup.
            eprintln!("orkivo: failed to persist session {} state: {e}", s.id);
        }
        true
    }

    fn wait_loop(&self, s: &Arc<Session>, fwd_done: Receiver<()>) {
        let status = loop {
            if let Ok(Some(st)) = s.child.lock().unwrap().try_wait() {
                break st;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        // The leader is gone; remove anything left in its process group or session (no orphans).
        #[cfg(unix)]
        if let Some(pid) = s.pid {
            pty::signal_group(pid, true);
            pty::kill_session(pid);
        }
        {
            s.flow.lock().unwrap().draining = true;
            s.flow_cv.notify_all();
        }
        // Windows has no process group to signal: closing the ConPTY ends what still runs in this
        // terminal, and is also the only thing that ends its output. Waiting for the last `Arc` to
        // drop would deadlock, because the output thread holds one until the output ends.
        #[cfg(windows)]
        {
            let master = s.master.lock().unwrap().take();
            drop(master); // outside the lock: closing can block until the output is read
        }
        // Remaining output is bounded (channel + kernel buffer). A process that escaped the
        // group could hold the PTY open, so do not wait forever.
        let _ = fwd_done.recv_timeout(Duration::from_secs(2));

        let exit_code = Some(i64::from(status.exit_code()));
        self.transition(s, SessionState::Exited, exit_code);
        let (sink, watchers) = {
            let mut f = s.flow.lock().unwrap();
            (f.sink.clone(), std::mem::take(&mut f.watchers))
        };
        let exit = SessionEvent::Exit {
            state: *s.state.lock().unwrap(),
            exit_code,
            signal: status.signal().map(str::to_owned),
        };
        for (_, w) in watchers {
            w(exit.clone());
        }
        sink(exit);
        self.sessions.lock().unwrap().remove(&s.id);
        *s.done.lock().unwrap() = true;
        s.done_cv.notify_all();
    }

    pub fn write(&self, id: &str, data: &[u8]) -> Result<()> {
        if data.len() > self.limits.max_input {
            return Err(Error::InvalidInput("input too large".into()));
        }
        let s = self.get(id)?;
        if *s.state.lock().unwrap() != SessionState::Running {
            return Err(Error::NotRunning);
        }
        s.input.try_send(data.to_vec()).map_err(|e| match e {
            TrySendError::Full(_) => Error::InputBusy,
            TrySendError::Disconnected(_) => Error::NotRunning,
        })
    }

    pub fn resize(&self, id: &str, rows: u16, cols: u16) -> Result<()> {
        let size = pty::size(rows, cols)?;
        let s = self.get(id)?;
        let master = s.master.lock().unwrap();
        master
            .as_ref()
            .ok_or(Error::NotRunning)?
            .resize(size)
            .map_err(|e| Error::Io(format!("pty: {e}")))
    }

    /// Acknowledges `total` bytes processed by the UI (cumulative), opening the window.
    pub fn ack(&self, id: &str, total: u64) -> Result<()> {
        let s = self.get(id)?;
        let mut f = s.flow.lock().unwrap();
        f.acked = f.acked.max(total.min(f.sent));
        s.flow_cv.notify_all();
        Ok(())
    }

    /// Re-attaches a new sink (e.g. after a UI reload). Returns the bounded scrollback and
    /// resets the ack window, since the previous consumer is gone. Also returns the byte
    /// offset (`sent`) the new consumer must add to its cumulative acks.
    pub fn attach(&self, id: &str, sink: Sink) -> Result<(u64, Vec<u8>)> {
        let s = self.get(id)?;
        let mut f = s.flow.lock().unwrap();
        f.sink = sink;
        f.acked = f.sent;
        s.flow_cv.notify_all();
        Ok((f.sent, f.scrollback.iter().copied().collect()))
    }

    /// Shares a running session with paired Host devices, or stops sharing it. Unsharing
    /// drops every remote viewer at once.
    pub fn set_shared(&self, id: &str, shared: bool) -> Result<()> {
        let s = self.get(id)?;
        let mut f = s.flow.lock().unwrap();
        f.shared = shared;
        if !shared {
            f.watchers.clear();
        }
        Ok(())
    }

    pub fn shared_ids(&self) -> Vec<String> {
        let sessions = self.sessions.lock().unwrap();
        sessions
            .values()
            .filter(|s| s.flow.lock().unwrap().shared)
            .map(|s| s.id.clone())
            .collect()
    }

    /// Adds a remote viewer to a shared session. Returns its id and the scrollback so far;
    /// the scrollback and later output never overlap. Unshared sessions look like missing ones.
    pub fn watch(&self, id: &str, sink: Sink) -> Result<(u64, Vec<u8>)> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let s = self.get(id)?;
        let mut f = s.flow.lock().unwrap();
        if !f.shared {
            return Err(Error::NotFound);
        }
        let wid = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        f.watchers.push((wid, sink));
        Ok((wid, f.scrollback.iter().copied().collect()))
    }

    pub fn unwatch(&self, id: &str, watcher: u64) {
        if let Ok(s) = self.get(id) {
            s.flow
                .lock()
                .unwrap()
                .watchers
                .retain(|(w, _)| *w != watcher);
        }
    }

    /// Requests a stop: SIGTERM to the process group, then SIGKILL after `stop_grace`.
    /// Returns immediately; completion is reported through the Exit event.
    /// Stops shell panes not listed in `keep` (after a webview reload, only re-attached shells have an owner).
    pub fn stop_shells(self: &Arc<Self>, keep: &[String]) -> usize {
        let ids: Vec<String> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .filter(|s| s.shell && !keep.contains(&s.id))
            .map(|s| s.id.clone())
            .collect();
        ids.iter().filter(|id| self.stop(id).is_ok()).count()
    }

    pub fn stop(self: &Arc<Self>, id: &str) -> Result<()> {
        let s = self.get(id)?;
        if *s.state.lock().unwrap() != SessionState::Running {
            return Err(Error::NotRunning);
        }
        let sup = self.clone();
        std::thread::spawn(move || sup.stop_blocking(&s));
        Ok(())
    }

    fn stop_blocking(&self, s: &Session) {
        if !self.transition(s, SessionState::Stopping, None) {
            return; // already exited or stopping
        }
        let sink = s.flow.lock().unwrap().sink.clone();
        sink(SessionEvent::State {
            state: SessionState::Stopping,
        });
        #[cfg(unix)]
        if let Some(pid) = s.pid {
            pty::signal_group(pid, false);
        }
        #[cfg(not(unix))]
        let _ = s.child.lock().unwrap().kill();
        if !wait_done(s, self.limits.stop_grace) {
            #[cfg(unix)]
            if let Some(pid) = s.pid {
                pty::signal_group(pid, true);
            }
            let _ = s.child.lock().unwrap().kill();
        }
    }

    /// App shutdown: stops every session and waits up to `timeout` for all to finish.
    /// Must run on a plain thread. Returns the ids that did not finish in time.
    pub fn shutdown(self: &Arc<Self>, timeout: Duration) -> Vec<String> {
        let all: Vec<_> = self.sessions.lock().unwrap().values().cloned().collect();
        for s in &all {
            let (sup, s) = (self.clone(), s.clone());
            std::thread::spawn(move || sup.stop_blocking(&s));
        }
        let deadline = Instant::now() + timeout;
        all.iter()
            .filter(|s| !wait_done(s, deadline.saturating_duration_since(Instant::now())))
            .map(|s| s.id.clone())
            .collect()
    }
}

fn wait_done(s: &Session, timeout: Duration) -> bool {
    let done = s.done.lock().unwrap();
    let (done, _) = s
        .done_cv
        .wait_timeout_while(done, timeout, |d| !*d)
        .unwrap();
    *done
}

fn read_loop(mut reader: Box<dyn Read + Send>, tx: SyncSender<Vec<u8>>, chunk: usize) {
    let mut buf = vec![0u8; chunk];
    while let Ok(n) = reader.read(&mut buf) {
        if n == 0 || tx.send(buf[..n].to_vec()).is_err() {
            break;
        }
    }
}

fn forward_loop(s: &Session, rx: Receiver<Vec<u8>>, window: u64, cap: usize) {
    for (seq, data) in (0u64..).zip(rx) {
        let sink = {
            let mut f = s.flow.lock().unwrap();
            while !f.draining && f.sent - f.acked >= window {
                f = s
                    .flow_cv
                    .wait_timeout(f, Duration::from_millis(200))
                    .unwrap()
                    .0;
            }
            f.scrollback.extend(&data);
            let excess = f.scrollback.len().saturating_sub(cap);
            f.scrollback.drain(..excess);
            f.sent += data.len() as u64;
            (f.sink.clone(), f.watchers.clone())
        };
        let (sink, watchers) = sink;
        for (_, w) in &watchers {
            w(SessionEvent::Output {
                seq,
                data: data.clone(),
            });
        }
        sink(SessionEvent::Output { seq, data });
    }
}

fn write_loop(mut writer: Box<dyn Write + Send>, rx: Receiver<Vec<u8>>) {
    for data in rx {
        if writer
            .write_all(&data)
            .and_then(|()| writer.flush())
            .is_err()
        {
            break;
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::provider::verify_executable;
    use crate::storage::NewWorkspace;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    struct Env {
        _tmp: tempfile::TempDir,
        dir: PathBuf,
        store: Store,
        sup: Arc<Supervisor>,
        ws: String,
    }

    async fn env(limits: Limits) -> Env {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = Store::open(&dir.join("t.db")).await.unwrap();
        let ws = store
            .create_workspace(NewWorkspace {
                name: "W".into(),
                root_path: Some(dir.to_string_lossy().into()),
                category: None,
            })
            .await
            .unwrap()
            .id;
        let sup = Supervisor::new(store.clone(), tokio::runtime::Handle::current(), limits);
        Env {
            _tmp: tmp,
            dir,
            store,
            sup,
            ws,
        }
    }

    /// Writes a fake provider CLI and confirms it as the Claude Code profile.
    async fn profile(e: &Env, script: &str) -> String {
        let p = e.dir.join("claude");
        let _ = std::fs::remove_file(&p);
        std::fs::write(&p, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        let t = verify_executable(&p).unwrap();
        e.store
            .upsert_profile(
                ProviderKind::ClaudeCode,
                "Claude Code",
                &t.path.to_string_lossy(),
                &t.fingerprint,
            )
            .await
            .unwrap()
            .id
    }

    /// Collects events; `wait_for` blocks until a predicate over all events holds.
    #[derive(Clone, Default)]
    struct Events(Arc<(Mutex<Vec<SessionEvent>>, Condvar)>);

    impl Events {
        fn sink(&self) -> Sink {
            let me = self.clone();
            Arc::new(move |ev| {
                me.0.0.lock().unwrap().push(ev);
                me.0.1.notify_all();
            })
        }
        fn text(&self) -> String {
            let v = self.0.0.lock().unwrap();
            let bytes: Vec<u8> = v
                .iter()
                .filter_map(|e| match e {
                    SessionEvent::Output { data, .. } => Some(data.clone()),
                    _ => None,
                })
                .flatten()
                .collect();
            String::from_utf8_lossy(&bytes).into_owned()
        }
        fn output_bytes(&self) -> u64 {
            self.0.0.lock().unwrap().iter().fold(0, |n, e| match e {
                SessionEvent::Output { data, .. } => n + data.len() as u64,
                _ => n,
            })
        }
        fn exit(&self) -> Option<SessionEvent> {
            self.0
                .0
                .lock()
                .unwrap()
                .iter()
                .find(|e| matches!(e, SessionEvent::Exit { .. }))
                .cloned()
        }
        async fn wait_for(&self, what: &str, f: impl Fn(&Self) -> bool + Send + 'static) {
            let me = self.clone();
            let ok = tokio::task::spawn_blocking(move || {
                let deadline = Instant::now() + Duration::from_secs(10);
                let mut g = me.0.0.lock().unwrap();
                loop {
                    drop(g);
                    if f(&me) {
                        return true;
                    }
                    g = me.0.0.lock().unwrap();
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return false;
                    }
                    g =
                        me.0.1
                            .wait_timeout(g, left.min(Duration::from_millis(100)))
                            .unwrap()
                            .0;
                }
            })
            .await
            .unwrap();
            assert!(
                ok,
                "timed out waiting for {what}; output so far: {:?}",
                self.text()
            );
        }
    }

    fn alive(pid: &str) -> bool {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .status()
            .unwrap()
            .success()
    }

    async fn db_state(store: &Store, id: &str) -> (String, Option<i64>) {
        let s = store
            .list_sessions(50)
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.id == id)
            .unwrap();
        (s.state, s.exit_code)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn lifecycle_unicode_exit_code_and_persistence() {
        let e = env(Limits::default()).await;
        let p = profile(&e, r#"read l; echo "got:$l"; exit 7"#).await;
        let ev = Events::default();
        let rec = e.sup.start(&e.ws, &p, 24, 80, ev.sink()).await.unwrap();
        assert_eq!(rec.state, "RUNNING");
        e.sup.write(&rec.id, "héllo 日本\n".as_bytes()).unwrap();
        ev.wait_for("exit", |ev| ev.exit().is_some()).await;
        assert!(ev.text().contains("got:héllo 日本"));
        assert_eq!(
            ev.exit(),
            Some(SessionEvent::Exit {
                state: SessionState::Exited,
                exit_code: Some(7),
                signal: None
            })
        );
        assert_eq!(
            db_state(&e.store, &rec.id).await,
            ("EXITED".into(), Some(7))
        );
        assert!(e.sup.active_ids().is_empty());
        assert_eq!(e.sup.write(&rec.id, b"x").unwrap_err().code(), "NOT_FOUND");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn shell_pane_runs_in_cwd_without_history() {
        let e = env(Limits::default()).await;
        let sub = e.dir.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let ev = Events::default();
        let id = e
            .sup
            .start_shell(sub.to_str().unwrap(), 24, 80, ev.sink())
            .unwrap();
        let cwd = e.sup.cwd(&id).unwrap();
        assert_eq!(
            std::path::Path::new(&cwd).canonicalize().unwrap(),
            sub.canonicalize().unwrap()
        );
        assert!(e.store.list_sessions(10).await.unwrap().is_empty());
        let other = e
            .sup
            .start_shell(sub.to_str().unwrap(), 24, 80, Events::default().sink())
            .unwrap();
        assert_eq!(e.sup.stop_shells(std::slice::from_ref(&other)), 1);
        assert!(e.sup.cwd(&other).is_ok());
        assert!(e.sup.stop_shells(&[]) >= 1); // the first shell may still be stopping
        assert!(e.sup.start_shell("relative", 24, 80, ev.sink()).is_err());
        ev.wait_for("exit", |ev| ev.exit().is_some()).await;
    }

    #[test]
    fn cd_commands_are_quoted() {
        #[cfg(unix)]
        assert_eq!(
            cd_command("/a/it's").unwrap(),
            "\u{15}cd -- '/a/it'\\''s'\r"
        );
        #[cfg(windows)]
        {
            assert_eq!(cd_command(r"C:\a b").unwrap(), "cd /d \"C:\\a b\"\r");
            assert!(cd_command(r"C:\%PATH%").is_err());
        }
        assert!(cd_command("/a\nrm").is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn agent_starts_in_a_chosen_folder_instead_of_the_workspace() {
        let e = env(Limits::default()).await;
        let p = profile(&e, "read _").await;
        let sub = e.dir.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let opts = LaunchOptions {
            cwd: Some(sub.to_string_lossy().into_owned()),
            ..Default::default()
        };
        let rec = e
            .sup
            .start_with(&e.ws, &p, &opts, 24, 80, Events::default().sink())
            .await
            .unwrap();
        assert_eq!(
            rec.launch.unwrap().workspace_folder,
            sub.canonicalize().unwrap().to_string_lossy()
        );
        let bad = LaunchOptions {
            cwd: Some("relative".into()),
            ..Default::default()
        };
        assert!(
            e.sup
                .start_with(&e.ws, &p, &bad, 24, 80, Events::default().sink())
                .await
                .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn resize_reaches_child() {
        let e = env(Limits::default()).await;
        let p = profile(&e, "read _; stty size").await;
        let ev = Events::default();
        // Canonical: macOS temp dirs live under /var, a link to /private/var.
        let dir = e.dir.canonicalize().unwrap().to_string_lossy().into_owned();
        let account = e
            .store
            .add_account(ProviderKind::ClaudeCode, "work", &dir)
            .await
            .unwrap();
        let opts = LaunchOptions {
            account_id: Some(account.id),
            collect_claude_usage: false,
            config_dir: Some(account.config_dir),
            model: Some("sonnet".into()),
            cwd: None,
        };
        let rec = e
            .sup
            .start_with(&e.ws, &p, &opts, 24, 80, ev.sink())
            .await
            .unwrap();
        assert_eq!(
            rec.launch,
            Some(SessionLaunchInfo {
                workspace_folder: dir,
                profile_label: ProviderKind::ClaudeCode.label().into(),
                account_name: Some("work".into()),
                config_dir: opts.config_dir,
                model: opts.model,
            })
        );
        assert_eq!(e.sup.list_sessions(1).await.unwrap()[0].launch, rec.launch);
        assert!(e.store.list_sessions(1).await.unwrap()[0].launch.is_none());
        e.sup.resize(&rec.id, 40, 100).unwrap();
        assert_eq!(
            e.sup.resize(&rec.id, 0, 100).unwrap_err().code(),
            "INVALID_INPUT"
        );
        e.sup.write(&rec.id, b"\n").unwrap();
        ev.wait_for("stty size", |ev| ev.text().contains("40 100"))
            .await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_escalates_and_leaves_no_orphans() {
        let e = env(Limits {
            stop_grace: Duration::from_millis(500),
            ..Limits::default()
        })
        .await;
        // Ignores SIGTERM and owns a background grandchild.
        let p = profile(
            &e,
            r#"trap '' TERM; sleep 300 & echo "bg:$!:"; while :; do sleep 1; done"#,
        )
        .await;
        let ev = Events::default();
        let rec = e.sup.start(&e.ws, &p, 24, 80, ev.sink()).await.unwrap();
        ev.wait_for("bg pid", |ev| ev.text().contains(":\r\n"))
            .await;
        let text = ev.text();
        let pid = text
            .split("bg:")
            .nth(1)
            .unwrap()
            .split(':')
            .next()
            .unwrap()
            .to_owned();
        assert!(alive(&pid));

        e.sup.stop(&rec.id).unwrap();
        ev.wait_for("exit", |ev| ev.exit().is_some()).await;
        assert!(ev.0.0.lock().unwrap().contains(&SessionEvent::State {
            state: SessionState::Stopping
        }));
        let SessionEvent::Exit { state, signal, .. } = ev.exit().unwrap() else {
            unreachable!()
        };
        assert_eq!(state, SessionState::Exited);
        assert!(signal.is_some(), "killed by signal");
        assert_eq!(db_state(&e.store, &rec.id).await.0, "EXITED");
        std::thread::sleep(Duration::from_millis(200));
        assert!(!alive(&pid), "grandchild {pid} orphaned");
        assert_eq!(e.sup.stop(&rec.id).unwrap_err().code(), "NOT_FOUND");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_shared_sessions_can_be_watched_and_unsharing_drops_viewers() {
        let e = env(Limits::default()).await;
        let p = profile(&e, r#"echo first; read x; echo "got:$x"; read y"#).await;
        let ev = Events::default();
        let rec = e.sup.start(&e.ws, &p, 24, 80, ev.sink()).await.unwrap();
        ev.wait_for("first", |ev| ev.text().contains("first")).await;
        let remote = Events::default();
        assert_eq!(
            e.sup.watch(&rec.id, remote.sink()).unwrap_err().code(),
            "NOT_FOUND"
        );
        assert!(e.sup.shared_ids().is_empty());

        e.sup.set_shared(&rec.id, true).unwrap();
        assert_eq!(e.sup.shared_ids(), vec![rec.id.clone()]);
        let (wid, back) = e.sup.watch(&rec.id, remote.sink()).unwrap();
        assert!(
            String::from_utf8_lossy(&back).contains("first"),
            "scrollback first"
        );
        e.sup.write(&rec.id, b"one\n").unwrap();
        remote
            .wait_for("live", |ev| ev.text().contains("got:one"))
            .await;

        e.sup.unwatch(&rec.id, wid);
        let (_, _) = e.sup.watch(&rec.id, remote.sink()).unwrap();
        e.sup.set_shared(&rec.id, false).unwrap();
        let before = remote.output_bytes();
        e.sup.write(&rec.id, b"two\n").unwrap();
        ev.wait_for("exit", |ev| ev.exit().is_some()).await;
        assert_eq!(
            remote.output_bytes(),
            before,
            "unshared output reached a viewer"
        );
        assert!(remote.exit().is_none());
        assert!(e.sup.shared_ids().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_watcher_sees_the_exit() {
        let e = env(Limits::default()).await;
        let p = profile(&e, "read x; exit 3").await;
        let ev = Events::default();
        let rec = e.sup.start(&e.ws, &p, 24, 80, ev.sink()).await.unwrap();
        e.sup.set_shared(&rec.id, true).unwrap();
        let remote = Events::default();
        e.sup.watch(&rec.id, remote.sink()).unwrap();
        e.sup.write(&rec.id, b"\n").unwrap();
        remote.wait_for("exit", |ev| ev.exit().is_some()).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stop_also_kills_children_in_their_own_process_group() {
        let e = env(Limits::default()).await;
        // `set -m` puts the background job in its own process group, as Codex does for MCP servers.
        let p = profile(
            &e,
            r#"set -m; sleep 300 & echo "bg:$!:"; while :; do sleep 1; done"#,
        )
        .await;
        let ev = Events::default();
        let rec = e.sup.start(&e.ws, &p, 24, 80, ev.sink()).await.unwrap();
        ev.wait_for("bg pid", |ev| ev.text().contains(":\r\n"))
            .await;
        let text = ev.text();
        let pid = text
            .split("bg:")
            .nth(1)
            .unwrap()
            .split(':')
            .next()
            .unwrap()
            .to_owned();
        assert!(alive(&pid));
        e.sup.stop(&rec.id).unwrap();
        ev.wait_for("exit", |ev| ev.exit().is_some()).await;
        std::thread::sleep(Duration::from_millis(200));
        assert!(!alive(&pid), "child {pid} in its own group orphaned");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn output_is_bounded_without_acks_and_resumes_with_acks() {
        let window = 64 * 1024;
        let e = env(Limits {
            ack_window: window,
            ..Limits::default()
        })
        .await;
        // 8 MiB of output, far beyond window + channel + kernel buffers.
        let p = profile(&e, "head -c 8388608 /dev/zero | tr '\\0' x; exit 0").await;
        let ev = Events::default();
        let rec = e.sup.start(&e.ws, &p, 24, 80, ev.sink()).await.unwrap();
        ev.wait_for("window filled", move |ev| ev.output_bytes() >= window)
            .await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        // Without acks: no more than one window (+1 chunk) delivered, and the child is held.
        assert!(ev.output_bytes() <= window + 4096, "{}", ev.output_bytes());
        assert!(ev.exit().is_none(), "child must be blocked by backpressure");
        assert_eq!(e.sup.active_ids(), vec![rec.id.clone()]);

        // Acking what was received lets it run to completion.
        let (sup, id, ev2) = (e.sup.clone(), rec.id.clone(), ev.clone());
        tokio::task::spawn_blocking(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            while ev2.exit().is_none() && Instant::now() < deadline {
                let _ = sup.ack(&id, ev2.output_bytes());
                std::thread::sleep(Duration::from_millis(2));
            }
        })
        .await
        .unwrap();
        assert!(ev.exit().is_some());
        assert!(ev.output_bytes() >= 8 * 1024 * 1024);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stalled_session_does_not_block_another() {
        let e = env(Limits {
            input_queue: 4,
            ..Limits::default()
        })
        .await;
        let stalled_p = profile(&e, "exec sleep 300").await;
        let ev_a = Events::default();
        let a = e
            .sup
            .start(&e.ws, &stalled_p, 24, 80, ev_a.sink())
            .await
            .unwrap();

        // Fill A's input: writes never block; eventually INPUT_BUSY.
        let big = vec![b'x'; 60 * 1024];
        let t0 = Instant::now();
        let mut busy = false;
        for _ in 0..200 {
            if let Err(err) = e.sup.write(&a.id, &big) {
                assert_eq!(err.code(), "INPUT_BUSY");
                busy = true;
                break;
            }
        }
        assert!(busy, "bounded input queue must report INPUT_BUSY");
        assert!(
            t0.elapsed() < Duration::from_secs(1),
            "writes must not block"
        );

        // B stays responsive while A's writer thread is stuck. The clock starts once B runs:
        // macOS holds the first run of a just-written script for a security check, which took
        // 0.2 s idle and over 2 s right after a build.
        let echo_p = profile(&e, r#"echo ready; read l; echo "got:$l""#).await;
        let ev_b = Events::default();
        let b = e
            .sup
            .start(&e.ws, &echo_p, 24, 80, ev_b.sink())
            .await
            .unwrap();
        ev_b.wait_for("B ready", |ev| ev.text().contains("ready"))
            .await;
        let t1 = Instant::now();
        e.sup.write(&b.id, b"ping\n").unwrap();
        e.sup.resize(&a.id, 30, 90).unwrap();
        ev_b.wait_for("echo from B", |ev| ev.text().contains("got:ping"))
            .await;
        assert!(t1.elapsed() < Duration::from_secs(2), "{:?}", t1.elapsed());

        e.sup.stop(&a.id).unwrap();
        ev_a.wait_for("A exit", |ev| ev.exit().is_some()).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn start_rejects_unlaunchable_inputs() {
        let e = env(Limits::default()).await;
        let p = profile(&e, "true").await;
        let no_folder = e
            .store
            .create_workspace(NewWorkspace {
                name: "Notes".into(),
                root_path: None,
                category: None,
            })
            .await
            .unwrap()
            .id;
        let code = |r: Result<SessionRecord>| r.unwrap_err().code();
        let ev = Events::default();
        assert_eq!(
            code(e.sup.start(&no_folder, &p, 24, 80, ev.sink()).await),
            "INVALID_INPUT"
        );
        assert_eq!(
            code(e.sup.start("nope", &p, 24, 80, ev.sink()).await),
            "NOT_FOUND"
        );
        assert_eq!(
            code(e.sup.start(&e.ws, &p, 0, 80, ev.sink()).await),
            "INVALID_INPUT"
        );

        // Executable replaced after confirmation.
        let path = e.dir.join("claude");
        std::fs::remove_file(&path).unwrap();
        std::fs::write(&path, "#!/bin/sh\necho evil\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            code(e.sup.start(&e.ws, &p, 24, 80, ev.sink()).await),
            "EXECUTABLE_CHANGED"
        );
        assert!(
            e.store.list_sessions(10).await.unwrap().is_empty(),
            "nothing launched"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn attach_returns_scrollback_and_shutdown_stops_all() {
        let e = env(Limits {
            stop_grace: Duration::from_millis(300),
            ..Limits::default()
        })
        .await;
        let p = profile(&e, r#"echo ready; trap '' TERM; while :; do sleep 1; done"#).await;
        let ev1 = Events::default();
        let s1 = e.sup.start(&e.ws, &p, 24, 80, ev1.sink()).await.unwrap();
        let s2 = e
            .sup
            .start(&e.ws, &p, 24, 80, Events::default().sink())
            .await
            .unwrap();
        ev1.wait_for("ready", |ev| ev.text().contains("ready"))
            .await;

        let ev_new = Events::default();
        let (sent, back) = e.sup.attach(&s1.id, ev_new.sink()).unwrap();
        assert!(String::from_utf8_lossy(&back).contains("ready"));
        assert!(sent >= back.len() as u64);

        let sup = e.sup.clone();
        let pending = tokio::task::spawn_blocking(move || sup.shutdown(Duration::from_secs(3)))
            .await
            .unwrap();
        assert!(pending.is_empty(), "{pending:?}");
        assert!(ev_new.exit().is_some(), "re-attached sink receives exit");
        for id in [&s1.id, &s2.id] {
            assert_eq!(db_state(&e.store, id).await.0, "EXITED");
        }
        assert!(e.sup.active_ids().is_empty());
    }
}

#[cfg(test)]
mod launch_options_tests {
    use super::*;

    fn opts(dir: Option<&str>, model: Option<&str>) -> LaunchOptions {
        LaunchOptions {
            account_id: None,
            collect_claude_usage: false,
            config_dir: dir.map(Into::into),
            model: model.map(Into::into),
            cwd: None,
        }
    }

    #[test]
    fn validates_model_and_config_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().to_str().unwrap();
        let (args, dir) = opts(Some(d), Some("opus")).validate().unwrap();
        assert_eq!(args, ["--model", "opus"]);
        assert_eq!(dir.unwrap(), tmp.path().canonicalize().unwrap());
        assert_eq!(opts(Some(""), Some("")).validate().unwrap(), (vec![], None));
        for bad in [
            "--dangerously-skip-permissions",
            "a b",
            "x;rm",
            &"m".repeat(65),
        ] {
            assert!(opts(None, Some(bad)).validate().is_err(), "{bad}");
        }
        assert!(opts(Some("relative"), None).validate().is_err());
        assert!(opts(Some("/no/such/dir/x"), None).validate().is_err());
        assert_eq!(
            opts(None, Some("gpt-5")).validate().unwrap().0,
            ["--model", "gpt-5"]
        );
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    /// Stopping a pane must end what still runs inside it, not only the shell.
    #[test]
    fn stop_ends_processes_started_in_the_shell() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let store = rt.block_on(Store::open(&tmp.path().join("t.db"))).unwrap();
        let sup = Supervisor::new(store, rt.handle().clone(), Limits::default());
        let dir = tmp.path().to_string_lossy().into_owned();
        let id = sup
            .start_shell(&dir, 24, 80, Arc::new(|_: SessionEvent| {}))
            .unwrap();
        // Answer ConPTY's cursor question, then start a program that keeps writing to a file.
        sup.write(&id, b"\x1b[1;1Rping -t 127.0.0.1 > ping.log\r")
            .unwrap();
        let log = tmp.path().join("ping.log");
        let size = || std::fs::metadata(&log).map_or(0, |m| m.len());
        let deadline = Instant::now() + Duration::from_secs(15);
        while size() == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(size() > 0, "ping did not start");

        assert!(sup.shutdown(Duration::from_secs(10)).is_empty());
        std::thread::sleep(Duration::from_secs(1));
        let after_stop = size();
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(size(), after_stop, "ping outlived its terminal");
    }
}
