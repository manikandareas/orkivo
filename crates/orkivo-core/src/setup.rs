//! First-run setup (ADR 0021): runs a provider's official installer and the provider's own
//! sign-in command. URLs and arguments are fixed here (argv arrays, never a shell string from
//! the UI); output is streamed as short, cleaned lines. Orkivo never reads what the CLI stores.
use crate::provider::{self, ProviderKind};
use crate::{Error, Result, pty};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const INSTALL_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// Sign-in links can be several hundred characters long.
const MAX_LINE: usize = 2000;
const MAX_READ: u64 = 64 * 1024;
const MAX_INPUT: usize = 4096;

/// The official one-line installer, `curl -fsSL <url> | <shell>` (macOS and Linux).
pub fn installer(kind: ProviderKind) -> (&'static str, &'static str) {
    match kind {
        ProviderKind::ClaudeCode => ("https://claude.ai/install.sh", "bash"),
        ProviderKind::Codex => ("https://chatgpt.com/codex/install.sh", "sh"),
    }
}

/// The provider's own sign-in command: it opens the browser and stores the login itself.
pub fn login_args(kind: ProviderKind) -> &'static [&'static str] {
    match kind {
        ProviderKind::ClaudeCode => &["auth", "login"],
        ProviderKind::Codex => &["login"],
    }
}

/// The download half of the installer: curl, or wget where curl is missing (stock Ubuntu
/// desktop ships wget only). Both refuse anything but HTTPS, redirects included.
fn fetcher(path: Option<&std::ffi::OsStr>, url: &str) -> Result<Command> {
    let find = |name: &str| which::which_in(name, path, std::env::temp_dir()).ok();
    if let Some(curl) = find("curl") {
        let mut c = Command::new(curl);
        c.args(["-fsSL", "--proto", "=https", "--tlsv1.2", url]);
        Ok(c)
    } else if let Some(wget) = find("wget") {
        let mut c = Command::new(wget);
        c.args(["-q", "-O", "-", "--https-only", url]);
        Ok(c)
    } else {
        Err(Error::InvalidInput(
            "installing needs curl or wget; install one with your system's package manager, then try again".into(),
        ))
    }
}

fn find_shell(path: Option<&std::ffi::OsStr>, shell: &str) -> Result<PathBuf> {
    which::which_in(shell, path, std::env::temp_dir()).map_err(|_| {
        Error::InvalidInput(format!(
            "installing needs {shell}; install it with your system's package manager, then try again"
        ))
    })
}

/// A process started by setup.
enum Proc {
    /// An installer stage, in its own process group so a cancel reaches what the script started.
    Pipe(Child),
    /// A sign-in on a terminal, as the CLI expects. The master is kept so the terminal stays open.
    Pty {
        child: Box<dyn portable_pty::Child + Send + Sync>,
        _master: Box<dyn portable_pty::MasterPty + Send>,
    },
}

impl Proc {
    fn poll(&mut self) -> std::io::Result<Option<bool>> {
        Ok(match self {
            Proc::Pipe(c) => c.try_wait()?.map(|s| s.success()),
            Proc::Pty { child, .. } => child.try_wait()?.map(|s| s.success()),
        })
    }

    fn kill(&mut self) {
        match self {
            Proc::Pipe(c) => {
                // Only while not yet reaped: after that the pid (= group id) may belong to
                // another process, which must not be signalled.
                #[cfg(unix)]
                if matches!(c.try_wait(), Ok(None)) {
                    pty::signal_group(c.id(), true);
                }
                let _ = c.kill();
                let _ = c.wait();
            }
            // Only the CLI itself: a browser it launched may share its group and must survive.
            Proc::Pty { child, .. } => {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

type Input = Arc<Mutex<Option<Box<dyn Write + Send>>>>;

/// A running install or sign-in. It can be cancelled from another thread while `wait` runs,
/// and is killed when the app exits.
pub struct Run {
    procs: Mutex<Vec<Proc>>,
    input: Input,
    lines: Mutex<Receiver<String>>,
    what: &'static str,
}

impl Run {
    /// Starts the official installer (macOS and Linux).
    pub fn install(kind: ProviderKind) -> Result<Run> {
        if cfg!(windows) {
            return Err(Error::InvalidInput(
                "installing from Orkivo is not available on Windows yet".into(),
            ));
        }
        let path = provider::search_path();
        let (url, shell) = installer(kind);
        let fetch = fetcher(path.as_deref(), url)?;
        let shell = find_shell(path.as_deref(), shell)?;
        Self::pipeline(fetch, Command::new(shell))
    }

    /// Starts the executable's own sign-in on a terminal. `home`: an Orkivo account's login
    /// folder (`CLAUDE_CONFIG_DIR` / `CODEX_HOME`); `None` = the provider's default login.
    pub fn login(kind: ProviderKind, executable: &Path, home: Option<&str>) -> Result<Run> {
        let mut argv = vec![executable.to_string_lossy().into_owned()];
        argv.extend(login_args(kind).iter().map(|a| (*a).to_owned()));
        let mut env = vec![("TERM", "xterm-256color")];
        if let Some(home) = home {
            env.push((kind.home_env(), home));
        }
        Self::terminal(&argv, &env, &[kind.home_env()])
    }

    fn terminal(argv: &[String], env: &[(&str, &str)], remove: &[&str]) -> Result<Run> {
        // 1000 columns: a long sign-in link is never wrapped onto two lines.
        let p = pty::spawn(argv, &std::env::temp_dir(), env, remove, 40, 1000)?;
        let (tx, rx) = mpsc::channel();
        let input: Input = Arc::new(Mutex::new(Some(p.writer)));
        let screen = Screen {
            reader: p.reader,
            input: input.clone(),
            seq: Vec::new(),
            out: Vec::new(),
        };
        read_lines(Some(screen), &tx);
        Ok(Run {
            procs: Mutex::new(vec![Proc::Pty {
                child: p.child,
                _master: p.master,
            }]),
            input,
            lines: Mutex::new(rx),
            what: "sign-in",
        })
    }

    /// `first | second`; streams `first`'s stderr and both outputs of `second`.
    fn pipeline(mut first: Command, mut second: Command) -> Result<Run> {
        for c in [&mut first, &mut second] {
            prepare(c);
        }
        let mut a = first
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let piped = a.stdout.take().expect("stdout is piped");
        let mut b = match second
            .stdin(Stdio::from(piped))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(b) => b,
            Err(e) => {
                Proc::Pipe(a).kill();
                return Err(e.into());
            }
        };
        let (tx, rx) = mpsc::channel();
        read_lines(a.stderr.take(), &tx);
        read_lines(b.stdout.take(), &tx);
        read_lines(b.stderr.take(), &tx);
        Ok(Run {
            procs: Mutex::new(vec![Proc::Pipe(a), Proc::Pipe(b)]),
            input: Input::default(),
            lines: Mutex::new(rx),
            what: "install",
        })
    }

    /// Sends a code the browser showed (one line, no control characters).
    pub fn send(&self, text: &str) -> Result<()> {
        let text = text.trim();
        if text.is_empty() || text.len() > MAX_INPUT || text.chars().any(char::is_control) {
            return Err(Error::InvalidInput("invalid sign-in code".into()));
        }
        let mut input = self.input.lock().unwrap();
        let w = input.as_mut().ok_or(Error::NotRunning)?;
        // Enter on a terminal is CR; a line-reading prompt sees it as a newline too.
        write!(w, "{text}\r")?;
        w.flush()?;
        Ok(())
    }

    pub fn cancel(&self) {
        for p in self.procs.lock().unwrap().iter_mut() {
            p.kill();
        }
    }

    /// Blocks until every process exits; Ok only when all exit successfully.
    pub fn wait(&self, timeout: Duration, on_line: impl FnMut(String)) -> Result<()> {
        let rx = self.lines.lock().unwrap();
        let result = supervise(
            &rx,
            timeout,
            || {
                let mut ok = true;
                for p in self.procs.lock().unwrap().iter_mut() {
                    match p.poll()? {
                        Some(success) => ok &= success,
                        None => return Ok(None),
                    }
                }
                Ok(Some(ok))
            },
            || self.cancel(),
            self.what,
            on_line,
        );
        self.input.lock().unwrap().take();
        result
    }
}

/// Own process group (so a cancel can end the whole installer) and, inside an AppImage, none of
/// its bundled-library overrides, which can break the system's curl and shell.
fn prepare(c: &mut Command) {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(c, 0);
    if std::env::var_os("APPIMAGE").is_some() {
        c.env_remove("LD_LIBRARY_PATH").env_remove("LD_PRELOAD");
    }
}

/// Streams lines until `poll` reports the exit (`Some(success)`), killing on timeout.
/// The error carries the last line printed, which is usually the reason.
fn supervise(
    rx: &Receiver<String>,
    timeout: Duration,
    mut poll: impl FnMut() -> std::io::Result<Option<bool>>,
    mut kill: impl FnMut(),
    what: &str,
    mut on_line: impl FnMut(String),
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let mut last = String::new();
    let mut emit = |line: String| {
        last.clone_from(&line);
        on_line(line);
    };
    let ok = loop {
        while let Ok(line) = rx.try_recv() {
            emit(line);
        }
        if let Some(ok) = poll()? {
            break ok;
        }
        if Instant::now() >= deadline {
            kill();
            return Err(Error::Io(format!("{what} timed out")));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // Late output. A grandchild that keeps the pipe open (e.g. a browser launcher) must not block.
    while let Ok(line) = rx.recv_timeout(Duration::from_millis(300)) {
        emit(line);
    }
    match (ok, last.is_empty()) {
        (true, _) => Ok(()),
        (false, true) => Err(Error::Io(format!("{what} failed"))),
        (false, false) => Err(Error::Io(last)),
    }
}

/// A terminal's output as plain lines. It answers the questions a terminal must answer: Windows'
/// ConPTY holds back everything the program prints until it is told where the cursor is.
struct Screen {
    reader: Box<dyn Read + Send>,
    input: Input,
    /// An escape sequence whose end has not arrived yet.
    seq: Vec<u8>,
    out: Vec<u8>,
}

impl Screen {
    fn byte(&mut self, b: u8) {
        if self.seq.is_empty() && b != 0x1b {
            self.out.push(b);
            return;
        }
        self.seq.push(b);
        let csi = self.seq.len() < 2 || self.seq[1] == b'[';
        if csi && self.seq.len() < 64 && (self.seq.len() < 3 || !(0x40..=0x7e).contains(&b)) {
            return;
        }
        let seq = std::mem::take(&mut self.seq);
        match seq.strip_prefix(b"\x1b[") {
            Some(b"6n") => self.answer("\x1b[1;1R"),
            Some(b"c" | b"0c") => self.answer("\x1b[?1;0c"),
            // ConPTY may move the cursor to the next line instead of sending a newline.
            Some([.., b'H' | b'f' | b'E' | b'B']) => self.out.push(b'\n'),
            _ => self.out.extend(seq),
        }
    }

    fn answer(&self, text: &str) {
        if let Some(w) = self.input.lock().unwrap().as_mut() {
            let _ = w.write_all(text.as_bytes()).and_then(|()| w.flush());
        }
    }
}

impl Read for Screen {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        while self.out.is_empty() {
            let mut chunk = [0; 4096];
            let n = self.reader.read(&mut chunk)?;
            if n == 0 {
                return Ok(0);
            }
            for &b in &chunk[..n] {
                self.byte(b);
            }
        }
        let n = buf.len().min(self.out.len());
        buf[..n].copy_from_slice(&self.out[..n]);
        self.out.drain(..n);
        Ok(n)
    }
}

/// Reads a pipe on its own thread and sends each non-empty, cleaned line.
fn read_lines(pipe: Option<impl Read + Send + 'static>, tx: &Sender<String>) {
    let Some(pipe) = pipe else { return };
    let tx = tx.clone();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(pipe);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match (&mut reader).take(MAX_READ).read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            // Progress bars redraw with \r: keep the latest state of the line.
            let text = String::from_utf8_lossy(&buf);
            let line = clean(
                text.rsplit('\r')
                    .find(|s| !s.trim().is_empty())
                    .unwrap_or(""),
            );
            if !line.is_empty() && tx.send(line).is_err() {
                break;
            }
        }
    });
}

/// Drops terminal escape sequences and control characters; caps the length.
fn clean(s: &str) -> String {
    let mut out = String::new();
    let mut len = 0;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.next() {
                // CSI: ends with a byte in @..~ (colours, cursor moves).
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                // OSC: ends with BEL or ESC \ (titles, hyperlinks).
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' {
                            chars.next();
                            break;
                        }
                    }
                }
                // Charset selection (ESC ( B); other escapes are one character.
                Some('(' | ')') => {
                    chars.next();
                }
                _ => {}
            }
        } else if !c.is_control() {
            out.push(c);
            len += 1;
            if len >= MAX_LINE {
                break;
            }
        }
    }
    out.trim().to_owned()
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn a_sign_in_link_arrives_through_conpty() {
        let argv = [
            "cmd.exe",
            "/c",
            "echo https://example.test/login&& set /p code=Code:",
        ];
        let login = Run::terminal(&argv.map(String::from), &[]).unwrap();
        // The link must arrive while the sign-in still waits for its code.
        let first = login
            .lines
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(20));
        assert_eq!(first.unwrap(), "https://example.test/login");
        login.send("abc-123").unwrap();
        login.wait(Duration::from_secs(20), |_| {}).unwrap();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script]);
        c
    }

    fn sh_terminal(script: &str) -> Run {
        Run::terminal(&["/bin/sh".into(), "-c".into(), script.into()], &[], &[]).unwrap()
    }

    #[test]
    fn a_terminal_drops_removed_variables_and_sets_the_given_ones_after() {
        let run = Run::terminal(
            &[
                "/bin/sh".into(),
                "-c".into(),
                r#"echo "[$HOME][$ORKIVO_T]""#.into(),
            ],
            &[("ORKIVO_T", "set")],
            &["HOME", "ORKIVO_T"],
        )
        .unwrap();
        let mut lines = Vec::new();
        run.wait(Duration::from_secs(10), |l| lines.push(l))
            .unwrap();
        assert_eq!(lines, ["[][set]"]);
    }

    #[test]
    fn pipeline_runs_the_fetched_script_and_streams_its_output() {
        let mut lines = Vec::new();
        Run::pipeline(
            sh("printf 'echo one\\necho two >&2\\n'"),
            Command::new("/bin/sh"),
        )
        .unwrap()
        .wait(Duration::from_secs(10), |l| lines.push(l))
        .unwrap();
        lines.sort();
        assert_eq!(lines, ["one", "two"]);
    }

    #[test]
    fn pipeline_reports_the_download_error() {
        let err = Run::pipeline(
            sh("echo 'curl: (6) Could not resolve host: claude.ai' >&2; exit 6"),
            Command::new("/bin/sh"),
        )
        .unwrap()
        .wait(Duration::from_secs(10), |_| {})
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "curl: (6) Could not resolve host: claude.ai"
        );
    }

    #[test]
    fn pipeline_times_out_and_kills() {
        let err = Run::pipeline(sh("true"), sh("sleep 5"))
            .unwrap()
            .wait(Duration::from_millis(200), |_| {})
            .unwrap_err();
        assert_eq!(err.to_string(), "install timed out");
    }

    #[test]
    fn install_can_be_cancelled_with_what_the_script_started() {
        let run = Arc::new(Run::pipeline(sh("true"), sh("sleep 30 & sleep 30; wait")).unwrap());
        let other = run.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            other.cancel();
        });
        let started = Instant::now();
        assert!(run.wait(Duration::from_secs(20), |_| {}).is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn fetcher_falls_back_to_wget_and_explains_when_both_are_missing() {
        let dir = tempfile::tempdir().unwrap();
        let path = Some(dir.path().as_os_str());
        assert!(
            fetcher(path, "https://x")
                .unwrap_err()
                .to_string()
                .contains("curl or wget")
        );
        let wget = dir.path().join("wget");
        std::fs::write(&wget, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&wget, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let c = fetcher(path, "https://x").unwrap();
        assert_eq!(c.get_program(), wget.as_os_str());
        assert!(c.get_args().any(|a| a == "--https-only"));
    }

    #[test]
    fn login_runs_on_a_terminal_and_takes_a_pasted_code() {
        let login = sh_terminal(
            "[ -t 0 ] || exit 3; echo 'Open https://example.test/login'; read code; [ \"$code\" = abc-123 ] && echo 'Login successful'",
        );
        assert!(login.send("bad\ncode").is_err());
        login.send(" abc-123 ").unwrap();
        let mut lines = Vec::new();
        login
            .wait(Duration::from_secs(10), |l| lines.push(l))
            .unwrap();
        // The terminal echoes the typed code, possibly before the prompt's own output.
        assert!(lines.iter().any(|l| l == "Open https://example.test/login"));
        assert_eq!(lines.last().unwrap(), "Login successful");
    }

    #[test]
    fn terminal_questions_are_answered_and_cursor_moves_split_lines() {
        // Like ConPTY: nothing is printed until the cursor position arrives.
        let login = sh_terminal(
            r"stty raw -echo; printf '\033[6n'; p=$(dd bs=1 count=6 2>/dev/null); stty sane; printf 'at %s\033[3;1Hhttps://example.test/a\033[5;1HPaste code\n' ${#p}",
        );
        let mut lines = Vec::new();
        login
            .wait(Duration::from_secs(10), |l| lines.push(l))
            .unwrap();
        assert_eq!(lines, ["at 6", "https://example.test/a", "Paste code"]);
    }

    #[test]
    fn login_fails_when_the_command_fails_or_is_cancelled() {
        let failed = sh_terminal("echo 'Login cancelled'; exit 1");
        assert_eq!(
            failed
                .wait(Duration::from_secs(10), |_| {})
                .unwrap_err()
                .to_string(),
            "Login cancelled"
        );
        let waiting = Arc::new(sh_terminal("sleep 5"));
        let other = waiting.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            other.cancel();
        });
        assert!(waiting.wait(Duration::from_secs(10), |_| {}).is_err());
    }

    #[test]
    fn clean_strips_escapes_and_caps_length() {
        assert_eq!(clean("\x1b[1;32m✔ Done\x1b[0m\x07"), "✔ Done");
        assert_eq!(clean("\x1b]8;;https://x\x1b\\link\x1b]8;;\x1b\\"), "link");
        assert_eq!(clean("\x1b(Bplain"), "plain");
        assert_eq!(clean(&"a".repeat(3000)).len(), MAX_LINE);
    }
}
