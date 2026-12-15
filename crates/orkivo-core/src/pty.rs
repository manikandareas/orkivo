//! Low-level PTY spawn and process-group signals on top of portable-pty (ConPTY on Windows).
//! Lifecycle, flow control and threading live in `session`.
use crate::{Error, Result, plain_path};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::path::Path;

pub struct Pty {
    pub master: Box<dyn MasterPty + Send>,
    pub writer: Box<dyn Write + Send>,
    pub reader: Box<dyn Read + Send>,
    pub child: Box<dyn Child + Send + Sync>,
}

fn pty_err(e: impl std::fmt::Display) -> Error {
    Error::Io(format!("pty: {e}"))
}

pub fn size(rows: u16, cols: u16) -> Result<PtySize> {
    if !(1..=1000).contains(&rows) || !(1..=1000).contains(&cols) {
        return Err(Error::InvalidInput("rows/cols must be 1-1000".into()));
    }
    Ok(PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    })
}

/// Spawns `argv` (argument array, never a shell string) in `cwd` with extra `env`.
/// The child inherits the app environment, minus `remove`, so provider CLIs find HOME/PATH.
pub fn spawn(
    argv: &[String],
    cwd: &Path,
    env: &[(&str, &str)],
    remove: &[&str],
    rows: u16,
    cols: u16,
) -> Result<Pty> {
    let Some((prog, args)) = argv.split_first() else {
        return Err(Error::InvalidInput("empty argv".into()));
    };
    if !cwd.is_dir() {
        return Err(Error::InvalidInput("cwd is not a directory".into()));
    }
    let pair = native_pty_system()
        .openpty(size(rows, cols)?)
        .map_err(pty_err)?;
    let mut cmd = CommandBuilder::new(plain_path(prog));
    cmd.args(args);
    cmd.cwd(cwd.to_str().map_or(cwd, |d| Path::new(plain_path(d))));
    for k in remove {
        cmd.env_remove(k);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let child = pair.slave.spawn_command(cmd).map_err(pty_err)?;
    drop(pair.slave);
    Ok(Pty {
        reader: pair.master.try_clone_reader().map_err(pty_err)?,
        writer: pair.master.take_writer().map_err(pty_err)?,
        master: pair.master,
        child,
    })
}

/// Signals the child's whole process group. portable-pty makes the child a session leader,
/// so its pid is also its process-group id and background grandchildren share the group.
#[cfg(unix)]
pub fn signal_group(pid: u32, kill: bool) {
    use rustix::process::{Pid, Signal, kill_process_group};
    if let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
        let sig = if kill { Signal::KILL } else { Signal::TERM };
        // ESRCH (group already gone) is expected during cleanup.
        let _ = kill_process_group(pid, sig);
    }
}

/// SIGKILLs every process left in the session the child leads (sid = child pid). Catches
/// descendants that moved to their own process group, such as MCP servers started by Codex
/// app-server (ADR 0008). A process that called `setsid` itself is out of reach.
#[cfg(unix)]
pub fn kill_session(sid: u32) {
    use rustix::process::{Pid, Signal, kill_process};
    for pid in session_members(sid) {
        if let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
            let _ = kill_process(pid, Signal::KILL); // ESRCH is expected during cleanup
        }
    }
}

#[cfg(target_os = "linux")]
fn session_members(sid: u32) -> Vec<u32> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            // /proc/<pid>/stat: "pid (comm) state ppid pgrp session ..."; comm may hold spaces.
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|st| {
                    let rest = &st[st.rfind(')')? + 1..];
                    rest.split_whitespace().nth(3)?.parse::<u32>().ok()
                })
                == Some(sid)
        })
        .collect()
}

/// shortcut: lists pids with `ps` because macOS has no /proc; untested natively until macOS UAT (P6-07).
#[cfg(all(unix, not(target_os = "linux")))]
fn session_members(sid: u32) -> Vec<u32> {
    use rustix::process::{Pid, getsid};
    // `pgrep -s` matched nothing on macOS CI, so ask the kernel for each pid's session instead.
    let Ok(out) = std::process::Command::new("/bin/ps")
        .args(["-A", "-o", "pid="])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .filter(|&pid| {
            i32::try_from(pid)
                .ok()
                .and_then(Pid::from_raw)
                .and_then(|p| getsid(Some(p)).ok())
                .is_some_and(|s| s.as_raw_nonzero().get() as u32 == sid)
        })
        .collect()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    /// Runs `argv` on a PTY, types `input` and collects output until `needle` or a timeout.
    fn output_until(argv: &[String], cwd: &Path, input: &[u8], needle: &str) -> String {
        let mut pty = spawn(argv, cwd, &[], &[], 24, 200).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut reader = pty.reader;
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                if tx.send(buf[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        // ConPTY holds output until its cursor-position question (ESC[6n) is answered.
        pty.writer.write_all(b"\x1b[1;1R").unwrap();
        pty.writer.write_all(input).unwrap();
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut out = String::new();
        while std::time::Instant::now() < end && !out.contains(needle) {
            if let Ok(chunk) = rx.recv_timeout(std::time::Duration::from_millis(100)) {
                out.push_str(&String::from_utf8_lossy(&chunk));
            }
        }
        let _ = pty.child.kill();
        out
    }

    /// Workspace folders are canonical (`\\?\C:\…`); cmd.exe must still start inside them.
    #[test]
    fn cmd_starts_in_a_canonical_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("orkivo-cwd-check");
        std::fs::create_dir(&dir).unwrap();
        let argv = ["cmd.exe".to_string()];
        let dir = dir.canonicalize().unwrap();
        let out = output_until(&argv, &dir, b"cd\r", "orkivo-cwd-check>");
        assert!(out.contains("orkivo-cwd-check>"), "{out:?}");
    }

    /// npm installs CLIs as `.cmd` files, and detection stores their canonical path.
    #[test]
    fn batch_cli_runs_from_its_canonical_path() {
        let tmp = tempfile::tempdir().unwrap();
        let cli = tmp.path().join("cli.cmd");
        std::fs::write(&cli, "@echo off\r\necho batch-cli-%1\r\n").unwrap();
        let cli = cli.canonicalize().unwrap().to_string_lossy().into_owned();
        let out = output_until(&[cli, "ok".into()], tmp.path(), b"", "batch-cli-ok");
        assert!(out.contains("batch-cli-ok"), "{out:?}");
    }
}
