//! Providers: detection (PATH + `--version`), capability registry, launch spec and
//! executable trust. No auth inspection, no config/credential file reads, no inference.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ProviderKind {
    ClaudeCode,
    Codex,
}

impl ProviderKind {
    pub const ALL: [ProviderKind; 2] = [ProviderKind::ClaudeCode, ProviderKind::Codex];

    pub fn executable(self) -> &'static str {
        match self {
            ProviderKind::ClaudeCode => "claude",
            ProviderKind::Codex => "codex",
        }
    }

    /// Stable storage/IPC identifier (matches the serde name).
    pub fn as_str(self) -> &'static str {
        match self {
            ProviderKind::ClaudeCode => "claudeCode",
            ProviderKind::Codex => "codex",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == s)
    }

    /// Environment variable that points the CLI at one account's home folder.
    pub fn home_env(self) -> &'static str {
        match self {
            ProviderKind::ClaudeCode => "CLAUDE_CONFIG_DIR",
            ProviderKind::Codex => "CODEX_HOME",
        }
    }

    /// Variables a provider process must not inherit from Orkivo's environment: the home folder
    /// (set again for an account), keys that would replace the account's own login, and what a
    /// Claude Code that launched Orkivo leaves behind (T3 Code clears the same, `ClaudeHome.ts`).
    pub fn cleared_env(self) -> &'static [&'static str] {
        match self {
            ProviderKind::ClaudeCode => &[
                "CLAUDE_CONFIG_DIR",
                "CLAUDECODE",
                "CLAUDE_CODE_SESSION_ID",
                "CLAUDE_CODE_ENTRYPOINT",
            ],
            ProviderKind::Codex => &[
                "CODEX_HOME",
                "OPENAI_API_KEY",
                "CODEX_API_KEY",
                "CODEX_ACCESS_TOKEN",
            ],
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ProviderKind::ClaudeCode => "Claude Code",
            ProviderKind::Codex => "Codex CLI",
        }
    }

    /// Capability registry. Anything not verified is `Unknown`, never assumed `Unsupported`.
    pub fn capabilities(self) -> Capabilities {
        // Both providers ship an interactive CLI; nothing else is verified yet.
        Capabilities {
            pty_launch: Support::Supported,
            structured_chat: Support::Unknown,
            resume: Support::Unknown,
            usage: Support::Unknown,
            multiple_profiles: Support::Unknown,
        }
    }

    /// Launch spec: argv array only, built here; the UI never supplies arguments.
    pub fn launch_argv(self, executable: &Path) -> Vec<String> {
        vec![executable.to_string_lossy().into_owned()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Support {
    Supported,
    Unsupported,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub pty_launch: Support,
    pub structured_chat: Support,
    pub resume: Support,
    pub usage: Support,
    pub multiple_profiles: Support,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", tag = "status")]
pub enum Detection {
    /// `version` is None when the binary exists but `--version` failed or timed out.
    Found {
        path: String,
        version: Option<String>,
    },
    Missing,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderStatus {
    pub kind: ProviderKind,
    pub detection: Detection,
    pub capabilities: Capabilities,
    /// The provider's own login folder (`~/.claude`, `~/.codex`) when it exists. Only its
    /// existence is checked; nothing inside it is read.
    pub default_home: Option<String>,
}

const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_VERSION_LEN: usize = 200;

/// Searches the given PATH-style value (the process PATH in production, fixtures in tests).
pub fn detect(kind: ProviderKind, search_path: Option<&OsStr>) -> ProviderStatus {
    let detection = match locate(kind, search_path) {
        Some(path) => Detection::Found {
            version: read_version(&path),
            path: path.to_string_lossy().into_owned(),
        },
        None => Detection::Missing,
    };
    ProviderStatus {
        kind,
        detection,
        capabilities: kind.capabilities(),
        default_home: crate::inventory::home(kind, None)
            .ok()
            .filter(|p| p.is_dir())
            .map(|p| p.to_string_lossy().into_owned()),
    }
}

/// PATH plus the folders the official installers and package managers use, after the user's own
/// and without duplicates. An app opened from the Dock or a desktop launcher gets a minimal PATH
/// without them, and on Windows a running app never sees a PATH changed by an installer, so an
/// installed CLI would look missing.
pub fn search_path() -> Option<OsString> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    for d in installer_dirs() {
        if !dirs.contains(&d) {
            dirs.push(d);
        }
    }
    std::env::join_paths(dirs).ok()
}

fn installer_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(home) = std::env::home_dir() {
        dirs.push(home.join(".local").join("bin"));
    }
    #[cfg(unix)]
    dirs.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(PathBuf::from));
    #[cfg(target_os = "linux")]
    dirs.push(PathBuf::from("/home/linuxbrew/.linuxbrew/bin"));
    #[cfg(windows)]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA").map(PathBuf::from) {
            dirs.push(local.join(r"Programs\OpenAI\Codex\bin"));
            dirs.push(local.join(r"Microsoft\WinGet\Links"));
        }
        if let Some(roaming) = std::env::var_os("APPDATA").map(PathBuf::from) {
            dirs.push(roaming.join("npm"));
        }
    }
    dirs
}

/// Finds the provider executable on a PATH-style value.
pub fn locate(kind: ProviderKind, search_path: Option<&OsStr>) -> Option<PathBuf> {
    which::which_in(kind.executable(), search_path, crate::work_dir()).ok()
}

pub fn detect_all() -> Vec<ProviderStatus> {
    let path = search_path();
    ProviderKind::ALL
        .into_iter()
        .map(|k| detect(k, path.as_deref()))
        .collect()
}

fn read_version(exe: &Path) -> Option<String> {
    let mut child = crate::no_window(&mut Command::new(exe))
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + VERSION_TIMEOUT;
    loop {
        match child.try_wait().ok()? {
            Some(status) if status.success() => break,
            Some(_) => return None,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
    let mut out = Vec::new();
    child.stdout.take()?.take(4096).read_to_end(&mut out).ok()?;
    let line = String::from_utf8_lossy(&out)
        .lines()
        .next()?
        .trim()
        .to_owned();
    (!line.is_empty()).then(|| line.chars().take(MAX_VERSION_LEN).collect())
}

/// True when `/etc/group` lists group `gid` with no members other than `user`. A group missing
/// from the file (e.g. from LDAP) is not trusted.
#[cfg(unix)]
fn private_group(etc_group: &str, gid: u32, user: Option<&str>) -> bool {
    etc_group.lines().any(|line| {
        let f: Vec<&str> = line.split(':').collect();
        f.len() == 4
            && f[2].parse() == Ok(gid)
            && f[3]
                .split(',')
                .filter(|m| !m.is_empty())
                .all(|m| Some(m) == user)
    })
}

/// A resolved, policy-checked executable and its metadata fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedExecutable {
    pub path: PathBuf,
    pub fingerprint: String,
}

/// Executable trust policy. Resolves symlinks, then requires a regular executable file whose
/// file and every ancestor directory are owned by the current user or root and are not
/// group/world-writable (root-owned sticky directories such as /tmp, and on macOS directories
/// group-writable only by `admin`, are allowed).
/// The fingerprint (dev, inode, size, mtime, ctime) detects replacement after confirmation.
/// Limitation: for script launchers (e.g. `#!/usr/bin/env node`) only the script is checked,
/// not its interpreter.
pub fn verify_executable(path: &Path) -> Result<TrustedExecutable> {
    let untrusted = |why: &str| Error::ExecutableUntrusted(format!("{}: {why}", path.display()));
    let canon = path
        .canonicalize()
        .map_err(|_| untrusted("cannot be resolved"))?;
    let meta = std::fs::metadata(&canon).map_err(|_| untrusted("cannot be read"))?;
    if !meta.is_file() {
        return Err(untrusted("not a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.permissions().mode() & 0o111 == 0 {
            return Err(untrusted("not executable"));
        }
        let uid = rustix::process::getuid().as_raw();
        let ok_owner = |m: &std::fs::Metadata| m.uid() == uid || m.uid() == 0;
        // macOS `admin` (gid 80) members can sudo, so group-writable by admin is root-equivalent;
        // Homebrew on Apple Silicon creates its prefix directories this way.
        // With umask 002 (user private groups) home folders are group-writable by the user's own
        // primary group; that is only "others" when the group has other members.
        let gid = rustix::process::getgid().as_raw();
        let groups = std::fs::read_to_string("/etc/group").unwrap_or_default();
        let user = std::env::var("USER").ok();
        let own_group = |g: u32| g == gid && private_group(&groups, g, user.as_deref());
        let writable_by_others = |m: &std::fs::Metadata| {
            m.mode() & 0o002 != 0
                || (m.mode() & 0o020 != 0
                    && !(cfg!(target_os = "macos") && m.gid() == 80)
                    && !own_group(m.gid()))
        };
        if !ok_owner(&meta) || writable_by_others(&meta) {
            return Err(untrusted(
                "file is writable by others or not owned by you/root",
            ));
        }
        for dir in canon.ancestors().skip(1) {
            let m = std::fs::metadata(dir).map_err(|_| untrusted("parent cannot be read"))?;
            let sticky_root = m.mode() & 0o1000 != 0 && m.uid() == 0;
            if !ok_owner(&m) || (writable_by_others(&m) && !sticky_root) {
                return Err(untrusted(&format!(
                    "directory {} is writable by others or not owned by you/root",
                    dir.display()
                )));
            }
        }
        let fingerprint = format!(
            "{}:{}:{}:{}.{}:{}.{}",
            meta.dev(),
            meta.ino(),
            meta.size(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec()
        );
        Ok(TrustedExecutable {
            path: canon,
            fingerprint,
        })
    }
    #[cfg(not(unix))]
    {
        // Windows trust policy is deferred with Windows PTY (Phase 00 decision).
        let modified = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());
        Ok(TrustedExecutable {
            fingerprint: format!("{}:{modified}", meta.len()),
            path: canon,
        })
    }
}

/// Launch-time check: the executable must still pass policy and match the confirmed one.
pub fn recheck_executable(path: &Path, confirmed_fingerprint: &str) -> Result<TrustedExecutable> {
    let t = verify_executable(path)?;
    if t.path != path || t.fingerprint != confirmed_fingerprint {
        return Err(Error::ExecutableChanged);
    }
    Ok(t)
}

/// Writes a script that can be run at once. `cp` makes the file: if this process had it open for
/// writing, a process another test starts meanwhile would hold it too ("Text file busy").
#[cfg(all(test, unix))]
pub(crate) fn write_script(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    let source = path.with_extension("src");
    std::fs::write(&source, text).unwrap();
    assert!(
        Command::new("cp")
            .arg(&source)
            .arg(path)
            .status()
            .unwrap()
            .success()
    );
    std::fs::remove_file(source).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(test)]
mod search_path_tests {
    use super::*;

    #[test]
    fn search_path_keeps_path_and_adds_installer_folders() {
        let dirs: Vec<PathBuf> = std::env::split_paths(&search_path().unwrap()).collect();
        for d in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()) {
            assert!(dirs.contains(&d), "{}", d.display());
        }
        assert!(dirs.contains(&std::env::home_dir().unwrap().join(".local").join("bin")));
        #[cfg(unix)]
        assert!(dirs.contains(&PathBuf::from("/opt/homebrew/bin")));
        #[cfg(windows)]
        for end in [
            r"Programs\OpenAI\Codex\bin",
            r"Microsoft\WinGet\Links",
            r"Roaming\npm",
        ] {
            assert!(dirs.iter().any(|d| d.ends_with(end)), "{end}");
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn a_provider_process_never_inherits_a_home_folder_or_another_login() {
        use super::ProviderKind::{ClaudeCode, Codex};
        for kind in [ClaudeCode, Codex] {
            assert!(kind.cleared_env().contains(&kind.home_env()), "{kind:?}");
        }
        assert!(ClaudeCode.cleared_env().contains(&"CLAUDECODE"));
        assert!(Codex.cleared_env().contains(&"OPENAI_API_KEY"));
    }

    #[cfg(unix)]
    #[test]
    fn only_a_group_without_other_members_counts_as_private() {
        let groups = "root:x:0:\nme:x:1000:\nshared:x:1001:me,eve\nself:x:1002:me\n";
        assert!(private_group(groups, 1000, Some("me")));
        assert!(private_group(groups, 1002, Some("me")));
        assert!(!private_group(groups, 1001, Some("me")));
        assert!(!private_group(groups, 1003, Some("me")));
        assert!(!private_group(groups, 1002, None));
    }

    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn fake_cli(dir: &Path, name: &str, script: &str) {
        let p = dir.join(name);
        write_script(&p, &format!("#!/bin/sh\n{script}\n"));
    }

    #[test]
    fn found_with_version() {
        let tmp = tempfile::tempdir().unwrap();
        fake_cli(tmp.path(), "claude", "echo '9.9.9 (Claude Code)'");
        let s = detect(ProviderKind::ClaudeCode, Some(tmp.path().as_os_str()));
        assert_eq!(
            s.detection,
            Detection::Found {
                path: tmp.path().join("claude").to_string_lossy().into(),
                version: Some("9.9.9 (Claude Code)".into()),
            }
        );
    }

    #[test]
    fn missing() {
        let tmp = tempfile::tempdir().unwrap();
        let s = detect(ProviderKind::Codex, Some(tmp.path().as_os_str()));
        assert_eq!(s.detection, Detection::Missing);
    }

    #[test]
    fn failing_version_is_unknown_not_missing() {
        let tmp = tempfile::tempdir().unwrap();
        fake_cli(tmp.path(), "codex", "exit 3");
        let s = detect(ProviderKind::Codex, Some(tmp.path().as_os_str()));
        assert!(matches!(
            s.detection,
            Detection::Found { version: None, .. }
        ));
    }

    #[test]
    fn capabilities_are_explicit_and_argv_has_no_extra_args() {
        let c = ProviderKind::Codex.capabilities();
        assert_eq!(c.pty_launch, Support::Supported);
        assert_eq!(c.structured_chat, Support::Unknown);
        assert_eq!(
            ProviderKind::ClaudeCode.launch_argv(Path::new("/x/claude")),
            vec!["/x/claude"]
        );
        assert_eq!(
            ProviderKind::parse("claudeCode"),
            Some(ProviderKind::ClaudeCode)
        );
        assert_eq!(ProviderKind::parse("nope"), None);
    }

    fn private_dir() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        d
    }

    #[test]
    fn trust_accepts_private_executable_and_resolves_symlinks() {
        let tmp = private_dir();
        fake_cli(tmp.path(), "real", "true");
        std::os::unix::fs::symlink(tmp.path().join("real"), tmp.path().join("link")).unwrap();
        let t = verify_executable(&tmp.path().join("link")).unwrap();
        assert_eq!(t.path, tmp.path().join("real").canonicalize().unwrap());
        assert!(recheck_executable(&t.path, &t.fingerprint).is_ok());
    }

    #[test]
    fn trust_rejects_unsafe_files() {
        let tmp = private_dir();
        fake_cli(tmp.path(), "ww", "true");
        std::fs::set_permissions(
            tmp.path().join("ww"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        std::fs::write(tmp.path().join("plain"), "x").unwrap();
        std::fs::create_dir(tmp.path().join("open")).unwrap();
        fake_cli(&tmp.path().join("open"), "inner", "true");
        std::fs::set_permissions(
            tmp.path().join("open"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        // Group-writable by a non-admin group: new directories take the temp dir's group
        // (BSD semantics on macOS, the user's primary group on Linux), which is not `admin`.
        std::fs::create_dir(tmp.path().join("gw")).unwrap();
        fake_cli(&tmp.path().join("gw"), "inner", "true");
        std::fs::set_permissions(
            tmp.path().join("gw"),
            std::fs::Permissions::from_mode(0o775),
        )
        .unwrap();
        for name in ["ww", "plain", "open/inner", "missing"] {
            let err = verify_executable(&tmp.path().join(name)).unwrap_err();
            assert_eq!(err.code(), "EXECUTABLE_UNTRUSTED", "{name}: {err}");
        }
        // Allowed only when that group is the user's own private group (umask 002 setups).
        use std::os::unix::fs::MetadataExt;
        let g = std::fs::metadata(tmp.path().join("gw")).unwrap().gid();
        let private = g == rustix::process::getgid().as_raw()
            && private_group(
                &std::fs::read_to_string("/etc/group").unwrap_or_default(),
                g,
                std::env::var("USER").ok().as_deref(),
            );
        assert_eq!(
            verify_executable(&tmp.path().join("gw/inner")).is_ok(),
            private
        );
    }

    #[test]
    fn trust_detects_replacement_and_symlink_swap() {
        let tmp = private_dir();
        fake_cli(tmp.path(), "cli", "echo one");
        fake_cli(tmp.path(), "other", "echo two");
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(tmp.path().join("cli"), &link).unwrap();
        let t = verify_executable(&link).unwrap();

        // Replaced in place (new inode).
        std::fs::remove_file(tmp.path().join("cli")).unwrap();
        fake_cli(tmp.path(), "cli", "echo evil");
        assert_eq!(
            recheck_executable(&t.path, &t.fingerprint)
                .unwrap_err()
                .code(),
            "EXECUTABLE_CHANGED"
        );

        // Symlink swapped to another binary: the canonical path no longer matches.
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("other"), &link).unwrap();
        let swapped = verify_executable(&link).unwrap();
        assert_ne!(swapped.path, t.path);
    }

    #[test]
    fn non_executable_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("codex"), "not executable").unwrap();
        let s = detect(ProviderKind::Codex, Some(tmp.path().as_os_str()));
        assert_eq!(s.detection, Detection::Missing);
    }
}
