//! JSON-lines transport to a provider CLI (ADR 0024, docs/provider-engine.md §3 and §8).
//!
//! Stopping a CLI must also end the commands and background tasks its agent started. Those leave
//! the CLI's process group, and Codex even starts each command in a session of its own, so on
//! Unix the engine runs in its own OS session *and* its descendants are tracked by parent pid
//! (with start times, so a reused pid is never killed) and recorded on disk for crash recovery.
//! On Windows a Job Object with kill-on-close covers the whole tree.
use crate::{Error, Result, plain_path};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Longest line read from a CLI; a longer one is dropped whole.
pub const MAX_LINE: usize = 4 * 1024 * 1024;
const OUT_QUEUE: usize = 64;
const IN_QUEUE: usize = 1024;
const STDERR_LINES: usize = 50;
const STDERR_LINE_CHARS: usize = 2000;
/// How long a CLI gets to exit after its stdin closes, before everything in its session is killed.
const GRACE: Duration = Duration::from_secs(2);
/// How often the engine's descendants are listed (Unix).
#[cfg(unix)]
const TRACK: Duration = Duration::from_secs(2);

/// Sends frames to the CLI's stdin, one JSON value per line.
#[derive(Clone)]
pub struct Outbox(mpsc::Sender<Value>);

impl Outbox {
    pub async fn send(&self, frame: Value) -> Result<()> {
        self.0.send(frame).await.map_err(|_| Error::NotRunning)
    }
}

/// Writes a transcript in T3 Code's replay shape (`expect_outbound` / `emit_inbound`).
/// Only for recording test fixtures by hand: it holds prompts and replies, so the app never
/// turns it on.
#[derive(Clone)]
pub struct Recorder(Arc<Mutex<std::fs::File>>);

impl Recorder {
    pub fn create(path: &Path) -> Result<Self> {
        Ok(Self(Arc::new(Mutex::new(std::fs::File::create(path)?))))
    }

    fn write(&self, kind: &str, frame: &Value) {
        use std::io::Write;
        if let Ok(mut f) = self.0.lock() {
            let _ = writeln!(f, "{}", json!({"type": kind, "frame": frame}));
        }
    }
}

/// Starts the writer and reader tasks over any byte streams: a child's pipes, or a test duplex.
/// Cancelling `close` ends the writer, which closes the CLI's stdin. Lines that are not JSON or
/// longer than [`MAX_LINE`] are skipped.
pub fn connect<R, W>(
    reader: R,
    writer: W,
    close: CancellationToken,
    record: Option<Recorder>,
) -> (Outbox, mpsc::Receiver<Value>)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::channel::<Value>(OUT_QUEUE);
    let rec = record.clone();
    tokio::spawn(async move {
        let mut writer = writer;
        loop {
            // Frames queued before the close (e.g. Claude's stop_task) are still written.
            let frame = tokio::select! {
                biased;
                frame = out_rx.recv() => match frame {
                    Some(frame) => frame,
                    None => break,
                },
                _ = close.cancelled() => break,
            };
            if let Some(r) = &rec {
                r.write("expect_outbound", &frame);
            }
            let mut line = frame.to_string();
            line.push('\n');
            if writer.write_all(line.as_bytes()).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await; // EOF is the CLI's cue to exit
    });

    let (in_tx, in_rx) = mpsc::channel::<Value>(IN_QUEUE);
    tokio::spawn(async move {
        let mut reader = BufReader::new(reader);
        let mut buf = Vec::new();
        while let Ok(Some(fits)) = read_line_capped(&mut reader, &mut buf, MAX_LINE).await {
            if !fits {
                continue;
            }
            let Ok(frame) = serde_json::from_slice::<Value>(&buf) else {
                continue;
            };
            if let Some(r) = &record {
                r.write("emit_inbound", &frame);
            }
            if in_tx.send(frame).await.is_err() {
                break;
            }
        }
    });
    (Outbox(out_tx), in_rx)
}

/// Reads one line into `buf`, without the newline. `Ok(None)` at end of input, `Ok(Some(false))`
/// when the line was longer than `cap` (its bytes are discarded), `Ok(Some(true))` otherwise.
async fn read_line_capped<R: AsyncBufRead + Unpin>(
    r: &mut R,
    buf: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<Option<bool>> {
    buf.clear();
    let mut fits = true;
    let mut any = false;
    loop {
        let chunk = r.fill_buf().await?;
        if chunk.is_empty() {
            return Ok(any.then_some(fits));
        }
        any = true;
        let newline = chunk.iter().position(|&b| b == b'\n');
        let part = &chunk[..newline.unwrap_or(chunk.len())];
        if fits && buf.len() + part.len() <= cap {
            buf.extend_from_slice(part);
        } else {
            fits = false;
            buf.clear();
        }
        let used = newline.map_or(chunk.len(), |i| i + 1);
        r.consume(used);
        if newline.is_some() {
            return Ok(Some(fits));
        }
    }
}

/// What to start. `program` is the confirmed executable (the driver re-checks its fingerprint).
pub struct Spec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<String>,
    /// File listing running engine sessions, so the next start can end what a crash left (Unix).
    pub registry: Option<PathBuf>,
}

/// A running CLI. Dropping it kills the CLI and everything in its session or Job Object.
pub struct Process {
    child: tokio::process::Child,
    close: CancellationToken,
    stderr: Arc<Mutex<VecDeque<String>>>,
    /// Cancelled once the CLI closed its stderr (it exited): the tail is complete then.
    stderr_closed: CancellationToken,
    #[cfg(unix)]
    sid: u32,
    #[cfg(unix)]
    registry: Option<PathBuf>,
    /// Descendants seen so far: pid → start time.
    #[cfg(unix)]
    known: Arc<Mutex<std::collections::HashMap<u32, String>>>,
    #[cfg(windows)]
    _job: job::Job,
}

/// Starts the CLI and connects to its stdin and stdout.
pub fn spawn(
    spec: &Spec,
    record: Option<Recorder>,
) -> Result<(Process, Outbox, mpsc::Receiver<Value>)> {
    if !spec.cwd.is_dir() {
        return Err(Error::InvalidInput("the folder does not exist".into()));
    }
    let program = spec.program.to_string_lossy();
    let mut cmd = tokio::process::Command::new(plain_path(&program));
    crate::no_window(cmd.as_std_mut());
    cmd.args(&spec.args)
        .current_dir(&spec.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for key in &spec.env_remove {
        cmd.env_remove(key);
    }
    for (key, value) in &spec.env {
        cmd.env(key, value);
    }
    #[cfg(unix)]
    // SAFETY: setsid is async-signal-safe; the hook does no I/O or allocation.
    unsafe {
        cmd.pre_exec(|| rustix::process::setsid().map(|_| ()).map_err(Into::into));
    }
    let name = spec
        .program
        .file_name()
        .map_or_else(|| program.to_string(), |n| n.to_string_lossy().into_owned());
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::Io(format!("could not start {name}: {e}")))?;
    let pid = child
        .id()
        .ok_or_else(|| Error::Io(format!("{name} exited during startup")))?;
    #[cfg(windows)]
    let job = job::Job::for_child(&child)?;
    #[cfg(unix)]
    if let Some(path) = &spec.registry {
        registry::add(path, pid);
    }
    #[cfg(not(unix))]
    let _ = pid;
    let close = CancellationToken::new();
    #[cfg(unix)]
    let known = Arc::new(Mutex::new(std::collections::HashMap::new()));
    #[cfg(unix)]
    {
        let (known, close, registry) = (known.clone(), close.clone(), spec.registry.clone());
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = close.cancelled() => break,
                    _ = tokio::time::sleep(TRACK) => {}
                }
                let _ = tokio::task::spawn_blocking({
                    let (known, registry) = (known.clone(), registry.clone());
                    move || tree::track(pid, &known, registry.as_deref())
                })
                .await;
            }
        });
    }

    let stderr = Arc::new(Mutex::new(VecDeque::new()));
    let stderr_closed = CancellationToken::new();
    if let Some(err) = child.stderr.take() {
        let (tail, closed) = (stderr.clone(), stderr_closed.clone());
        tokio::spawn(async move {
            let _closed = closed.drop_guard();
            let mut err = BufReader::new(err);
            let mut buf = Vec::new();
            // Bounded like stdout: a CLI printing one endless line cannot fill the memory.
            while let Ok(Some(fits)) =
                read_line_capped(&mut err, &mut buf, STDERR_LINE_CHARS * 4).await
            {
                let line = if fits {
                    String::from_utf8_lossy(&buf)
                        .chars()
                        .take(STDERR_LINE_CHARS)
                        .collect()
                } else {
                    "(a line too long to show)".to_owned()
                };
                let mut tail = tail.lock().unwrap();
                if tail.len() == STDERR_LINES {
                    tail.pop_front();
                }
                tail.push_back(line);
            }
        });
    } else {
        stderr_closed.cancel();
    }
    let stdout = child.stdout.take().expect("stdout is piped");
    let stdin = child.stdin.take().expect("stdin is piped");
    let (outbox, inbound) = connect(stdout, stdin, close.clone(), record);
    let process = Process {
        child,
        close,
        stderr,
        stderr_closed,
        #[cfg(unix)]
        sid: pid,
        #[cfg(unix)]
        registry: spec.registry.clone(),
        #[cfg(unix)]
        known,
        #[cfg(windows)]
        _job: job,
    };
    Ok((process, outbox, inbound))
}

impl Process {
    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    /// The last lines the CLI wrote to stderr, for an error message.
    pub fn stderr_tail(&self) -> Vec<String> {
        self.stderr.lock().unwrap().iter().cloned().collect()
    }

    /// The stderr tail of a CLI that stopped answering: once it closed stderr (exited), so the
    /// lines on their way are in it, or after `wait` if it is still open.
    pub async fn last_words(&self, wait: Duration) -> String {
        let _ = tokio::time::timeout(wait, self.stderr_closed.cancelled()).await;
        self.stderr_tail().join("\n").trim().to_owned()
    }

    /// Records the engine's descendants right away. Drivers call it whenever the CLI reports a
    /// tool or task starting, so a crash just after the start still finds it in the registry;
    /// a timer does the same every 2 s for anything not reported. On Windows the Job Object
    /// already holds every descendant, so there is nothing to do.
    pub async fn track_now(&self) {
        #[cfg(unix)]
        {
            let (sid, known, registry) = (self.sid, self.known.clone(), self.registry.clone());
            let _ =
                tokio::task::spawn_blocking(move || tree::track(sid, &known, registry.as_deref()))
                    .await;
        }
    }

    /// Stop order (docs/provider-engine.md §8): note the current descendants, close stdin, give
    /// the CLI [`GRACE`] to exit, then kill whatever is left (done by `Drop`).
    pub async fn shutdown(mut self) {
        #[cfg(unix)]
        {
            let (sid, known) = (self.sid, self.known.clone());
            let _ = tokio::task::spawn_blocking(move || tree::track(sid, &known, None)).await;
        }
        self.close.cancel();
        let _ = tokio::time::timeout(GRACE, self.child.wait()).await;
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.close.cancel();
        #[cfg(unix)]
        {
            tree::track(self.sid, &self.known, None);
            let known = std::mem::take(&mut *self.known.lock().unwrap());
            tree::kill_known(&known);
            crate::pty::kill_session(self.sid);
            if let Some(path) = &self.registry {
                registry::remove(path, self.sid);
            }
        }
        // Windows: dropping the Job ends every process in it.
    }
}

/// The process table and the engine's descendants (Unix).
#[cfg(unix)]
pub(crate) mod tree {
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::Mutex;

    /// (parent pid, start time) of one process; None if it is gone or not readable.
    /// Start times are exact enough that a reused pid never matches: clock ticks on Linux,
    /// microseconds on macOS.
    #[cfg(target_os = "linux")]
    fn entry(pid: u32) -> Option<(u32, String)> {
        // "pid (comm) state ppid …": ppid is index 1 and starttime index 19 after comm.
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let mut f = stat[stat.rfind(')')? + 1..].split_whitespace();
        let ppid = f.nth(1)?.parse().ok()?;
        Some((ppid, f.nth(17)?.to_owned()))
    }

    #[cfg(target_os = "linux")]
    fn pids() -> Vec<u32> {
        std::fs::read_dir("/proc")
            .map(|dir| {
                dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[cfg(target_os = "macos")]
    fn entry(pid: u32) -> Option<(u32, String)> {
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        // SAFETY: proc_bsdinfo is plain data; libproc writes at most `size` bytes into it.
        let (info, read) = unsafe {
            let mut info: libc::proc_bsdinfo = std::mem::zeroed();
            let read = libc::proc_pidinfo(
                i32::try_from(pid).ok()?,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            );
            (info, read)
        };
        (read == size).then(|| {
            let start = format!("{}.{:06}", info.pbi_start_tvsec, info.pbi_start_tvusec);
            (info.pbi_ppid, start)
        })
    }

    #[cfg(target_os = "macos")]
    fn pids() -> Vec<u32> {
        // SAFETY: the buffer holds `buf.len()` c_ints and libproc is told its size in bytes.
        unsafe {
            let count = libc::proc_listallpids(std::ptr::null_mut(), 0);
            if count <= 0 {
                return Vec::new();
            }
            let mut buf = vec![0 as libc::c_int; count as usize + 64];
            let bytes = (buf.len() * std::mem::size_of::<libc::c_int>()) as libc::c_int;
            let n = libc::proc_listallpids(buf.as_mut_ptr().cast(), bytes);
            buf.truncate(n.max(0) as usize);
            buf.into_iter()
                .filter_map(|p| u32::try_from(p).ok())
                .collect()
        }
    }

    /// pid → (parent pid, start time) for every process.
    pub fn table() -> HashMap<u32, (u32, String)> {
        pids()
            .into_iter()
            .filter_map(|pid| Some((pid, entry(pid)?)))
            .collect()
    }

    pub fn start_time(pid: u32) -> Option<String> {
        entry(pid).map(|(_, start)| start)
    }

    /// Everything below `root`, with start times.
    pub fn below(table: &HashMap<u32, (u32, String)>, root: u32) -> HashMap<u32, String> {
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for (&pid, &(ppid, _)) in table {
            children.entry(ppid).or_default().push(pid);
        }
        let mut found = HashMap::new();
        let mut todo = vec![root];
        while let Some(pid) = todo.pop() {
            for &child in children.get(&pid).into_iter().flatten() {
                if child != root && !found.contains_key(&child) {
                    found.insert(child, table[&child].1.clone());
                    todo.push(child);
                }
            }
        }
        found
    }

    /// Adds `root`'s current descendants to `known`, forgets the ones that are gone, and
    /// records them for crash recovery.
    pub fn track(root: u32, known: &Mutex<HashMap<u32, String>>, registry: Option<&Path>) {
        let table = table();
        let now = below(&table, root);
        let snapshot = {
            let mut known = known.lock().unwrap();
            known.retain(|pid, start| table.get(pid).is_some_and(|(_, s)| s == start));
            known.extend(now);
            known.clone()
        };
        if let Some(path) = registry {
            super::registry::set_tools(path, root, &snapshot);
        }
    }

    /// SIGKILLs each pid that still has the recorded start time, and what runs below it now.
    pub fn kill_known(known: &HashMap<u32, String>) {
        use rustix::process::{Pid, Signal, kill_process};
        let table = table();
        let mut doomed: Vec<u32> = Vec::new();
        for (&pid, start) in known {
            if table.get(&pid).is_some_and(|(_, s)| s == start) {
                doomed.push(pid);
                doomed.extend(below(&table, pid).into_keys());
            }
        }
        for pid in doomed {
            if let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
                let _ = kill_process(pid, Signal::KILL); // ESRCH is expected during cleanup
            }
        }
    }
}

#[cfg(windows)]
mod job {
    use crate::{Error, Result};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    /// A Job Object that ends all its processes when closed, also when Orkivo itself exits.
    pub struct Job(HANDLE);

    // SAFETY: a job handle is a kernel object handle, usable from any thread.
    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    impl Job {
        /// shortcut: the child runs briefly before it is assigned, so a process it starts in
        /// that moment is outside the job; start suspended if a CLI ever does that.
        pub fn for_child(child: &tokio::process::Child) -> Result<Job> {
            let process = child
                .raw_handle()
                .ok_or_else(|| Error::Io("the CLI exited during startup".into()))?;
            // SAFETY: plain Win32 calls with valid arguments; the handle is closed on failure.
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return Err(Error::Io("could not create a job object".into()));
                }
                let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                let ok = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                ) != 0
                    && AssignProcessToJobObject(job, process as HANDLE) != 0;
                if !ok {
                    CloseHandle(job);
                    return Err(Error::Io("could not put the CLI in a job object".into()));
                }
                Ok(Job(job))
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the handle is owned and valid until here.
            unsafe {
                TerminateJobObject(self.0, 1);
                CloseHandle(self.0);
            }
        }
    }
}

/// Running engine sessions on disk, so the next start ends what a crash of Orkivo left behind.
#[cfg(unix)]
pub mod registry {
    use super::tree::start_time;
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::path::Path;
    use std::sync::Mutex;

    static FILE: Mutex<()> = Mutex::new(());

    /// Where the registry lives: `<app data>/engine-sessions.json`.
    pub fn path(app_data: &Path) -> std::path::PathBuf {
        app_data.join("engine-sessions.json")
    }

    static CONFIGURED: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

    /// Set once at app start; engines started afterwards record themselves there.
    pub fn configure(path: std::path::PathBuf) {
        let _ = CONFIGURED.set(path);
    }

    pub fn configured() -> Option<std::path::PathBuf> {
        CONFIGURED.get().cloned()
    }

    fn read(path: &Path) -> Vec<Value> {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Vec<Value>>(&b).ok())
            .unwrap_or_default()
    }

    /// Whole or not at all: a crash while writing leaves the previous file, never half of one.
    fn write(path: &Path, entries: &[Value]) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, Value::from(entries.to_vec()).to_string()).is_ok()
            && std::fs::rename(&tmp, path).is_err()
        {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    pub(super) fn add(path: &Path, sid: u32) {
        let _guard = FILE.lock().unwrap();
        let mut entries = read(path);
        entries.push(json!({"sid": sid, "start": start_time(sid), "tools": {}}));
        write(path, &entries);
    }

    /// Records the engine's descendants (pid → start time), so a sweep can end them after a crash.
    pub(super) fn set_tools(path: &Path, sid: u32, tools: &HashMap<u32, String>) {
        let _guard = FILE.lock().unwrap();
        let mut entries = read(path);
        let tools: serde_json::Map<String, Value> = tools
            .iter()
            .map(|(pid, start)| (pid.to_string(), Value::from(start.as_str())))
            .collect();
        let mut changed = false;
        for e in entries
            .iter_mut()
            .filter(|e| e["sid"].as_u64() == Some(u64::from(sid)))
        {
            if e["tools"] != Value::Object(tools.clone()) {
                e["tools"] = Value::Object(tools.clone());
                changed = true;
            }
        }
        if changed {
            write(path, &entries);
        }
    }

    pub(super) fn remove(path: &Path, sid: u32) {
        let _guard = FILE.lock().unwrap();
        let entries: Vec<Value> = read(path)
            .into_iter()
            .filter(|e| e["sid"].as_u64() != Some(u64::from(sid)))
            .collect();
        write(path, &entries);
    }

    /// Kills what is left of every recorded engine, then empties the file: its recorded tools
    /// that still have their start time, and its session unless the leader's pid was reused
    /// (alive with another start time).
    pub fn sweep(path: &Path) {
        kill(&take(path));
    }

    /// Takes every recorded engine out of the file. At start, before `configure`, these are the
    /// ones a crash left: an engine started afterwards can never be among them.
    pub fn take(path: &Path) -> Vec<Value> {
        let _guard = FILE.lock().unwrap();
        let entries = read(path);
        write(path, &[]);
        entries
    }

    /// Kills what is left of engines `take` returned: their recorded tools that still have their
    /// start time, and their session unless the leader's pid was reused.
    pub fn kill(entries: &[Value]) {
        for entry in entries {
            let tools: HashMap<u32, String> = entry["tools"]
                .as_object()
                .into_iter()
                .flatten()
                .filter_map(|(pid, start)| Some((pid.parse().ok()?, start.as_str()?.to_owned())))
                .collect();
            super::tree::kill_known(&tools);
            let Some(sid) = entry["sid"].as_u64().and_then(|s| u32::try_from(s).ok()) else {
                continue;
            };
            match (start_time(sid), entry["start"].as_str()) {
                (Some(now), Some(then)) if now != then => {}
                (Some(_), None) => {}
                _ => crate::pty::kill_session(sid),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn long_and_non_json_lines_are_skipped_and_the_next_line_still_arrives() {
        let long = "x".repeat(MAX_LINE + 1);
        let input = format!("{long}\nnot json\n{{\"a\":1}}\n{{\"b\":2}}");
        let (_out, mut rx) = connect(
            std::io::Cursor::new(input.into_bytes()),
            tokio::io::sink(),
            CancellationToken::new(),
            None,
        );
        assert_eq!(rx.recv().await, Some(json!({"a": 1})));
        assert_eq!(
            rx.recv().await,
            Some(json!({"b": 2})),
            "last line without a newline"
        );
        assert_eq!(rx.recv().await, None);
    }

    #[tokio::test]
    async fn frames_are_written_one_per_line_and_close_ends_the_stream() {
        let (client, server) = tokio::io::duplex(1024);
        let (read_half, write_half) = tokio::io::split(client);
        let close = CancellationToken::new();
        let (out, _rx) = connect(read_half, write_half, close.clone(), None);
        out.send(json!({"id": 1})).await.unwrap();
        out.send(json!({"method": "x"})).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        close.cancel();
        let mut text = String::new();
        let mut server = server;
        tokio::io::AsyncReadExt::read_to_string(&mut server, &mut text)
            .await
            .unwrap();
        assert_eq!(text, "{\"id\":1}\n{\"method\":\"x\"}\n");
    }

    #[tokio::test]
    async fn frames_queued_before_close_are_still_written() {
        // Unbiased, the writer picked the close half the time and dropped the frame.
        for _ in 0..20 {
            let (client, mut server) = tokio::io::duplex(1024);
            let (read_half, write_half) = tokio::io::split(client);
            let close = CancellationToken::new();
            let (out, _rx) = connect(read_half, write_half, close.clone(), None);
            out.send(json!({"stop": 1})).await.unwrap();
            close.cancel();
            let mut text = String::new();
            tokio::io::AsyncReadExt::read_to_string(&mut server, &mut text)
                .await
                .unwrap();
            assert_eq!(text, "{\"stop\":1}\n");
        }
    }

    #[cfg(unix)]
    fn alive(pid: u32) -> bool {
        rustix::process::test_kill_process(rustix::process::Pid::from_raw(pid as i32).unwrap())
            .is_ok()
    }

    #[cfg(unix)]
    async fn gone(pid: u32) -> bool {
        for _ in 0..40 {
            if !alive(pid) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        false
    }

    /// Tools the agent starts: one in its own process group (Claude's background Bash, the
    /// 2026-12-14 spike) and one in its own session, as Codex starts every command.
    #[cfg(unix)]
    const TOOLS: [&str; 2] = [
        "set -m; sleep 300 & echo \"{\\\"pid\\\": $!}\"; cat >/dev/null; sleep 300",
        "perl -MPOSIX -e 'POSIX::setsid(); exec q(sleep), q(300)' & echo \"{\\\"pid\\\": $!}\"; cat >/dev/null; sleep 300",
    ];

    #[cfg(unix)]
    #[tokio::test]
    async fn an_ended_clis_last_stderr_lines_are_kept_and_an_endless_line_is_cut() {
        let spec = sh(
            "head -c 100000 /dev/zero | tr '\\0' x >&2; echo >&2; echo 'config.toml: bad key' >&2; exit 3",
            None,
        );
        let (p, _out, mut inbound) = spawn(&spec, None).unwrap();
        assert!(
            inbound.recv().await.is_none(),
            "stdout closes when it exits"
        );
        let why = p.last_words(Duration::from_secs(5)).await;
        assert_eq!(why, "(a line too long to show)\nconfig.toml: bad key");
    }

    #[cfg(unix)]
    fn sh(script: &str, registry: Option<PathBuf>) -> Spec {
        Spec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: std::env::temp_dir(),
            env: vec![],
            env_remove: vec![],
            registry,
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_process_table_knows_this_process_its_parent_and_a_stable_start_time() {
        let me = std::process::id();
        let table = tree::table();
        assert_eq!(table[&me].0, std::os::unix::process::parent_id());
        assert_eq!(tree::start_time(me).as_deref(), Some(table[&me].1.as_str()));
        #[cfg(target_os = "macos")]
        assert!(
            table[&me].1.contains('.'),
            "microsecond start time on macOS"
        );
    }

    // A stopped engine leaves nothing running, whatever group or session its tools use.
    #[cfg(unix)]
    #[tokio::test]
    async fn shutdown_ends_tools_in_their_own_group_or_session() {
        for script in TOOLS {
            let (process, _out, mut rx) = spawn(&sh(script, None), None).unwrap();
            let tool = rx.recv().await.unwrap()["pid"].as_u64().unwrap() as u32;
            let engine = process.id().unwrap();
            assert!(alive(tool));
            let started = std::time::Instant::now();
            process.shutdown().await;
            assert!(gone(tool).await, "tool survived shutdown: {script}");
            assert!(gone(engine).await, "engine survived shutdown");
            assert!(started.elapsed() < GRACE + Duration::from_secs(2));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_the_process_also_ends_its_tools() {
        for script in TOOLS {
            let (process, _out, mut rx) = spawn(&sh(script, None), None).unwrap();
            let tool = rx.recv().await.unwrap()["pid"].as_u64().unwrap() as u32;
            drop(process);
            assert!(gone(tool).await, "tool survived drop: {script}");
        }
    }

    // Crash: Orkivo dies, so no Drop runs and the engine is gone; its tools live on, and the
    // next start's sweep ends them from the registry.
    #[cfg(unix)]
    #[tokio::test]
    async fn sweep_ends_what_a_crash_left_and_spares_reused_pids() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("engine-sessions.json");
        let (process, _out, mut rx) = spawn(&sh(TOOLS[1], Some(file.clone())), None).unwrap();
        let tool = rx.recv().await.unwrap()["pid"].as_u64().unwrap() as u32;
        let engine = process.id().unwrap();
        process.track_now().await; // a driver calls this when the CLI reports the tool
        let tracker = process.close.clone();
        std::mem::forget(process);
        tracker.cancel(); // a crash ends the tracker too
        rustix::process::kill_process(
            rustix::process::Pid::from_raw(engine as i32).unwrap(),
            rustix::process::Signal::KILL,
        )
        .unwrap();
        // Entries whose pids now belong to someone else must be left alone.
        let me = std::process::id();
        let mut entries: Vec<Value> =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        entries.push(
            json!({"sid": me, "start": "not my start", "tools": {me.to_string(): "not my start"}}),
        );
        std::fs::write(&file, Value::from(entries).to_string()).unwrap();

        assert!(alive(tool));
        registry::sweep(&file);
        assert!(gone(tool).await, "sweep left the tool running");
        assert!(alive(me));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "[]");
    }

    /// At start the crash's entries are taken before any engine can record itself, so one that
    /// starts while they are being killed is never among them.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_engine_started_while_a_crash_is_swept_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("engine-sessions.json");
        std::fs::write(&file, r#"[{"sid": 4000000, "start": "gone", "tools": {}}]"#).unwrap();
        let left = registry::take(&file);
        assert_eq!(left.len(), 1);
        let (process, _out, _rx) = spawn(&sh("sleep 30", Some(file.clone())), None).unwrap();
        let engine = process.id().unwrap();
        registry::kill(&left);
        assert!(alive(engine), "the new engine was killed");
        let now: Vec<Value> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(now.len(), 1, "the new engine stays recorded");
        assert!(!file.with_extension("json.tmp").exists());
    }
}
