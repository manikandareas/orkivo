//! Read-only Skills and plugins per provider account (ADR 0013). Each provider has its own
//! adapter and declares what it supports; nothing unverified is guessed.
//!
//! Claude Code: plugins from the documented `claude plugin list --json [--available]` and
//! `claude plugin details <id>` (text); Skills from `skills/*/SKILL.md` frontmatter in the
//! account folder, in installed plugins and in workspace folders (`.claude/skills`).
//! Nothing is written and no credential file is read.
use crate::provider::{ProviderKind, Support, recheck_executable};
use crate::storage::Store;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;

const MAX_INSTALLED_JSON: u64 = 4 * 1024 * 1024;
/// The public catalog lists thousands of plugins.
const MAX_AVAILABLE_JSON: u64 = 32 * 1024 * 1024;
const MAX_DETAILS: u64 = 64 * 1024;
const MAX_SKILLS: usize = 500;
const MAX_DESCRIPTION: usize = 300;
const CLI_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionSupport {
    pub installed: Support,
    pub available: Support,
    pub details: Support,
    pub skills: Support,
}

/// Verified per provider; Codex stays Unknown until its spike validates the output formats.
pub fn support(kind: ProviderKind) -> ExtensionSupport {
    let s = match kind {
        ProviderKind::ClaudeCode => Support::Supported,
        // Spike 2026-12-06, codex-cli 0.174.0: `codex plugin list [--json]` gave no output
        // within 60 s; Skills use the same SKILL.md frontmatter under `CODEX_HOME/skills`.
        ProviderKind::Codex => Support::Unknown,
    };
    ExtensionSupport {
        installed: s,
        available: s,
        details: s,
        skills: Support::Supported,
    }
}

fn require(kind: ProviderKind, s: Support) -> Result<()> {
    match s {
        Support::Supported => Ok(()),
        _ => Err(Error::InvalidInput(format!(
            "{} Skills and plugins are not supported in Orkivo yet",
            kind.label()
        ))),
    }
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PluginItem {
    /// `name@marketplace`.
    pub id: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub last_updated: Option<String>,
    /// Used to find the plugin's own Skills; not sent to the UI.
    #[serde(default, skip_serializing)]
    pub install_path: Option<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SkillItem {
    pub name: String,
    pub description: Option<String>,
    /// `account`, `plugin` or `project`.
    pub source: &'static str,
    /// Plugin id or workspace name; None for account Skills.
    pub origin: Option<String>,
    /// Its `SKILL.md`; stays in the core (Codex invokes a Skill by this path).
    #[serde(skip)]
    pub path: PathBuf,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Inventory {
    pub home: String,
    pub plugins: Vec<PluginItem>,
    /// Set when the plugin list could not be read; Skills are still shown.
    pub plugins_error: Option<String>,
    pub skills: Vec<SkillItem>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AvailablePlugin {
    #[serde(rename(deserialize = "pluginId"))]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, rename(deserialize = "marketplaceName"))]
    pub marketplace: Option<String>,
    #[serde(default)]
    pub install_count: Option<u64>,
}

/// The account's home folder; `None` = the provider's own default (`~/.claude`).
pub(crate) fn home(kind: ProviderKind, config_dir: Option<&str>) -> Result<PathBuf> {
    match config_dir {
        Some(d) => Ok(PathBuf::from(d)),
        None => {
            let home = std::env::home_dir().ok_or(Error::NotFound)?;
            Ok(match kind {
                ProviderKind::ClaudeCode => home.join(".claude"),
                ProviderKind::Codex => home.join(".codex"),
            })
        }
    }
}

pub async fn installed(
    store: &Store,
    kind: ProviderKind,
    config_dir: Option<&str>,
) -> Result<Inventory> {
    // Only Claude Code's project folder is verified; Codex project Skills are not listed yet.
    inventory(store, kind, config_dir, kind == ProviderKind::ClaudeCode).await
}

/// The account's plugins and Skills; with `workspaces`, also every workspace's project Skills.
async fn inventory(
    store: &Store,
    kind: ProviderKind,
    config_dir: Option<&str>,
    workspaces: bool,
) -> Result<Inventory> {
    let caps = support(kind);
    require(kind, caps.skills)?;
    let dir = home(kind, config_dir)?;
    let listed = match caps.installed {
        Support::Supported => run_cli(
            store,
            kind,
            config_dir,
            &["plugin", "list", "--json"],
            MAX_INSTALLED_JSON,
            CLI_TIMEOUT,
        )
        .await
        .and_then(|out| parse_installed(&out)),
        _ => Err(Error::InvalidInput(format!(
            "listing {} plugins is not supported yet",
            kind.label()
        ))),
    };
    let (plugins, plugins_error) = match listed {
        Ok(p) => (p, None),
        Err(e) => (vec![], Some(e.to_string())),
    };
    let projects: Vec<(String, PathBuf)> = if workspaces {
        store
            .list_workspaces()
            .await?
            .into_iter()
            .filter_map(|w| Some((w.name, PathBuf::from(w.root_path?))))
            .collect()
    } else {
        vec![]
    };
    let plugin_dirs: Vec<(String, PathBuf)> = plugins
        .iter()
        .filter_map(|p| Some((p.id.clone(), PathBuf::from(p.install_path.as_ref()?))))
        .collect();
    let skills_dir = dir.join("skills");
    let skills = tokio::task::spawn_blocking(move || {
        let mut all = read_skills(&skills_dir, "account", None);
        // Codex ships built-in Skills in `skills/.system`.
        all.extend(read_skills(
            &skills_dir.join(".system"),
            "account",
            Some("built-in"),
        ));
        for (id, path) in plugin_dirs {
            all.extend(read_skills(&path.join("skills"), "plugin", Some(&id)));
        }
        for (name, root) in projects {
            all.extend(read_skills(
                &root.join(".claude/skills"),
                "project",
                Some(&name),
            ));
        }
        all.truncate(MAX_SKILLS);
        all
    })
    .await
    .map_err(|_| Error::Io("skills task failed".into()))?;
    Ok(Inventory {
        home: dir.to_string_lossy().into_owned(),
        plugins,
        plugins_error,
        skills,
    })
}

/// The Skills a chat of this account can invoke: the account's and its plugins', plus Claude
/// Code's project Skills of the chat folder only (other workspaces' are not loaded there).
pub async fn chat_skills(
    store: &Store,
    kind: ProviderKind,
    config_dir: Option<&str>,
    folder: Option<&str>,
) -> Result<Vec<SkillItem>> {
    // Without the workspaces' project Skills: they are not loaded there, and would take the
    // room of the account's own in the limit.
    let mut skills = inventory(store, kind, config_dir, false).await?.skills;
    if kind == ProviderKind::ClaudeCode
        && let Some(folder) = folder
    {
        let dir = crate::storage::validate_dir(folder)?.join(".claude/skills");
        let project = tokio::task::spawn_blocking(move || read_skills(&dir, "project", None))
            .await
            .map_err(|_| Error::Io("skills task failed".into()))?;
        skills.extend(project);
    }
    skills.truncate(MAX_SKILLS);
    Ok(skills)
}

pub async fn available(
    store: &Store,
    kind: ProviderKind,
    config_dir: Option<&str>,
) -> Result<Vec<AvailablePlugin>> {
    require(kind, support(kind).available)?;
    let out = run_cli(
        store,
        kind,
        config_dir,
        &["plugin", "list", "--json", "--available"],
        MAX_AVAILABLE_JSON,
        CLI_TIMEOUT,
    )
    .await?;
    parse_available(&out)
}

/// `name@marketplace`-style id; never a flag.
pub(crate) fn check_plugin_id(id: &str) -> Result<&str> {
    let ok = (1..=200).contains(&id.len())
        && !id.starts_with('-')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._@-".contains(c));
    ok.then_some(id)
        .ok_or_else(|| Error::InvalidInput("invalid plugin id".into()))
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum PluginAction {
    Install,
    Uninstall,
    Enable,
    Disable,
    /// Refreshes the plugin's marketplace, then updates the plugin to its latest version.
    Update,
}

/// Install may download the plugin.
const CHANGE_TIMEOUT: Duration = Duration::from_secs(300);

/// Changes one plugin in one account through the provider CLI, user scope only.
/// Install and Enable activate code the plugin may run (hooks, MCP servers), so they need
/// `approve_code`; hook status is not knowable before install and counts as present.
/// No `-y`: a plugin that needs a marketplace-declared command is refused by the CLI.
pub async fn change_plugin(
    store: &Store,
    kind: ProviderKind,
    config_dir: Option<&str>,
    action: PluginAction,
    plugin_id: &str,
    approve_code: bool,
) -> Result<String> {
    require(kind, support(kind).installed)?;
    let id = check_plugin_id(plugin_id)?;
    if matches!(
        action,
        PluginAction::Install | PluginAction::Enable | PluginAction::Update
    ) && !approve_code
    {
        return Err(Error::InvalidInput(
            "approve that this plugin may run code on this computer first".into(),
        ));
    }
    let args: &[&str] = match action {
        PluginAction::Install => &["plugin", "install", id, "--scope", "user", "--json"],
        // Keep the plugin's saved data; removing it is a separate, destructive choice.
        PluginAction::Uninstall => &[
            "plugin",
            "uninstall",
            id,
            "--scope",
            "user",
            "--keep-data",
            "--json",
        ],
        PluginAction::Enable => &["plugin", "enable", id, "--scope", "user", "--json"],
        PluginAction::Disable => &["plugin", "disable", id, "--scope", "user", "--json"],
        PluginAction::Update => &["plugin", "update", id, "--scope", "user", "--json"],
    };
    if action == PluginAction::Update {
        // Without a refresh the CLI compares against a stale catalog and finds nothing new.
        let market = id.split_once('@').map(|(_, m)| m).unwrap_or_default();
        run_cli(
            store,
            kind,
            config_dir,
            &["plugin", "marketplace", "update", market],
            MAX_DETAILS,
            CHANGE_TIMEOUT,
        )
        .await?;
    }
    let out = run_cli(store, kind, config_dir, args, MAX_DETAILS, CHANGE_TIMEOUT).await?;
    Ok(String::from_utf8_lossy(&out).trim().to_owned())
}

/// Plain text from `claude plugin details` (it has no JSON output), bounded.
pub async fn details(
    store: &Store,
    kind: ProviderKind,
    config_dir: Option<&str>,
    plugin_id: &str,
) -> Result<String> {
    require(kind, support(kind).details)?;
    let plugin_id = check_plugin_id(plugin_id)?;
    let out = run_cli(
        store,
        kind,
        config_dir,
        &["plugin", "details", plugin_id],
        MAX_DETAILS,
        CLI_TIMEOUT,
    )
    .await?;
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Runs the confirmed provider executable with the account's home folder; stdout only, bounded.
/// The confirmed provider executable (fingerprint re-checked) as a command, with the account's home set.
pub(crate) async fn cli_command(
    store: &Store,
    kind: ProviderKind,
    config_dir: Option<&str>,
) -> Result<tokio::process::Command> {
    let profile = store
        .list_profiles()
        .await?
        .into_iter()
        .find(|p| p.provider_kind == kind.as_str())
        .ok_or_else(|| {
            Error::InvalidInput(format!("confirm the {} executable first", kind.label()))
        })?;
    let exe = recheck_executable(Path::new(&profile.executable_path), &profile.fingerprint)?;
    let mut cmd = tokio::process::Command::new(&exe.path);
    crate::no_window(cmd.as_std_mut());
    cmd.kill_on_drop(true);
    // The default login is the provider's own folder (`home`), never one inherited from a shell.
    for v in kind.cleared_env() {
        cmd.env_remove(v);
    }
    if let Some(d) = config_dir {
        cmd.env(kind.home_env(), d);
    }
    Ok(cmd)
}

pub(crate) async fn run_cli(
    store: &Store,
    kind: ProviderKind,
    config_dir: Option<&str>,
    args: &[&str],
    max: u64,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let mut cmd = cli_command(store, kind, config_dir).await?;
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::Io(format!("cannot run {}: {e}", kind.executable())))?;
    let mut out = Vec::new();
    let mut so = child.stdout.take().unwrap().take(max);
    let status = tokio::time::timeout(timeout, async {
        let _ = so.read_to_end(&mut out).await;
        // Close the pipe so a child still writing past the cap gets EPIPE instead of blocking.
        drop(so);
        child.wait().await
    })
    .await
    .map_err(|_| Error::Io(format!("{} timed out", args.join(" "))))?
    .map_err(|e| Error::Io(e.to_string()))?;
    if !status.success() {
        // `--json` commands report why on stdout; show a bounded part of it.
        let why: String = String::from_utf8_lossy(&out)
            .trim()
            .chars()
            .take(2000)
            .collect();
        return Err(Error::Io(format!(
            "{} {} failed{}{why}",
            kind.executable(),
            args.join(" "),
            if why.is_empty() { "" } else { ": " }
        )));
    }
    Ok(out)
}

/// Built-in features of Claude Code itself are not installed plugins; leave them out.
fn parse_installed(json: &[u8]) -> Result<Vec<PluginItem>> {
    let all: Vec<PluginItem> =
        serde_json::from_slice(json).map_err(|e| Error::Io(format!("plugin list: {e}")))?;
    Ok(all
        .into_iter()
        .filter(|p| !p.id.ends_with("@builtin"))
        .collect())
}

fn parse_available(json: &[u8]) -> Result<Vec<AvailablePlugin>> {
    #[derive(Deserialize)]
    struct List {
        available: Vec<AvailablePlugin>,
    }
    let mut list: List =
        serde_json::from_slice(json).map_err(|e| Error::Io(format!("plugin catalog: {e}")))?;
    for p in &mut list.available {
        if let Some(d) = &mut p.description {
            *d = d.chars().take(MAX_DESCRIPTION).collect();
        }
    }
    Ok(list.available)
}

/// The start of a file (8 KiB) as text, cut safely inside a character; `None` unless it is a
/// regular file, since opening a FIFO would block for good.
fn read_head(path: &Path) -> Option<String> {
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(8 * 1024)
        .read_to_end(&mut bytes)
        .ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Skills in `dir`. An account's may link elsewhere (skill managers install them as links, and
/// the CLIs follow them); a project's come with the folder, so each must stay inside it.
fn read_skills(dir: &Path, source: &'static str, origin: Option<&str>) -> Vec<SkillItem> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let root = (source == "project").then(|| dir.canonicalize().ok());
    let mut out: Vec<SkillItem> = entries
        .flatten()
        .filter_map(|e| {
            let path = e.path().join("SKILL.md");
            if let Some(root) = &root {
                let real = path.canonicalize().ok()?;
                if !root.as_ref().is_some_and(|r| real.starts_with(r)) {
                    return None;
                }
            }
            let head = read_head(&path)?;
            Some(SkillItem {
                name: frontmatter(&head, "name:")
                    .unwrap_or_else(|| e.file_name().to_string_lossy().into_owned()),
                description: frontmatter(&head, "description:"),
                source,
                origin: origin.map(Into::into),
                path,
            })
        })
        .take(MAX_SKILLS)
        .collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_chats_skills_are_never_crowded_out_by_other_workspaces() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(&tmp.path().join("db")).await.unwrap();
        let skill = |dir: &Path, name: &str| {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(
                dir.join(name).join("SKILL.md"),
                format!("---\nname: {name}\n---\n"),
            )
            .unwrap();
        };
        let home = tmp.path().join("home");
        skill(&home.join("skills"), "zz-mine");
        let other = tmp.path().join("other");
        for i in 0..MAX_SKILLS {
            skill(&other.join(".claude/skills"), &format!("p{i}"));
        }
        store
            .create_workspace(crate::storage::NewWorkspace {
                name: "other".into(),
                root_path: Some(other.to_string_lossy().into_owned()),
                category: None,
            })
            .await
            .unwrap();
        let home = home.to_string_lossy().into_owned();
        let chat = chat_skills(&store, ProviderKind::ClaudeCode, Some(&home), None)
            .await
            .unwrap();
        assert_eq!(
            chat.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["zz-mine"]
        );
        // Settings still lists every workspace's project Skills.
        let all = installed(&store, ProviderKind::ClaudeCode, Some(&home))
            .await
            .unwrap();
        assert!(all.skills.iter().any(|s| s.source == "project"));
    }

    #[test]
    fn a_frontmatter_value_loses_either_kind_of_quotes() {
        let head = "---\nname: 'tdd'\ndescription: \"Test first\"\n---\nbody";
        assert_eq!(frontmatter(head, "name:").as_deref(), Some("tdd"));
        assert_eq!(
            frontmatter(head, "description:").as_deref(),
            Some("Test first")
        );
    }

    #[test]
    fn parses_cli_json_and_skills() {
        let p = parse_installed(br#"[{"id":"a@m","version":"1","scope":"user","enabled":true,"installPath":"/x","lastUpdated":"t"},{"id":"b@builtin","enabled":true}]"#).unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].install_path.as_deref(), Some("/x"));
        assert!(
            !serde_json::to_string(&p[0]).unwrap().contains("/x"),
            "install path stays in the core"
        );

        let a = parse_available(br#"{"installed":[],"available":[{"pluginId":"x@m","name":"x","description":"d","marketplaceName":"m","installCount":5,"source":{}}]}"#).unwrap();
        assert_eq!(
            a,
            [AvailablePlugin {
                id: "x@m".into(),
                name: "x".into(),
                description: Some("d".into()),
                marketplace: Some("m".into()),
                install_count: Some(5)
            }]
        );

        let tmp = tempfile::tempdir().unwrap();
        let s = tmp.path().join("grill");
        std::fs::create_dir(&s).unwrap();
        std::fs::write(
            s.join("SKILL.md"),
            "---\nname: grill-me\ndescription: \"Ask hard questions\"\n---\nbody",
        )
        .unwrap();
        std::fs::create_dir(tmp.path().join("bare")).unwrap();
        std::fs::write(tmp.path().join("bare/SKILL.md"), "no frontmatter").unwrap();
        std::fs::create_dir(tmp.path().join("empty")).unwrap();
        let got = read_skills(tmp.path(), "plugin", Some("p@m"));
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].name, "grill-me");
        assert_eq!(got[1].description.as_deref(), Some("Ask hard questions"));
        assert_eq!(got[1].path, s.join("SKILL.md"));
        assert!(
            !serde_json::to_string(&got[1]).unwrap().contains("SKILL.md"),
            "skill path stays in the core"
        );
        assert_eq!(
            (
                got[0].name.as_str(),
                got[0].source,
                got[0].origin.as_deref()
            ),
            ("bare", "plugin", Some("p@m"))
        );
        assert!(read_skills(&tmp.path().join("missing"), "account", None).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn project_skills_stay_in_their_folder_and_special_files_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let (skills, outside) = (tmp.path().join("skills"), tmp.path().join("outside"));
        let skill = |dir: &Path, name: &str, text: &str| {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("SKILL.md"), text).unwrap();
        };
        skill(&skills, "plain", "---\nname: plain\n---\n");
        // A multibyte character across the 8 KiB cut still reads.
        skill(
            &skills,
            "long",
            &format!("---\nname: long\n---\n{}é", "x".repeat(8 * 1024 - 17)),
        );
        skill(&outside, "linked", "---\nname: linked\n---\n");
        std::os::unix::fs::symlink(outside.join("linked"), skills.join("linked")).unwrap();
        std::fs::create_dir(skills.join("fifo")).unwrap();
        let fifo = skills.join("fifo/SKILL.md");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let names = |source| -> Vec<String> {
            read_skills(&skills, source, None)
                .into_iter()
                .map(|s| s.name)
                .collect()
        };
        // Returns at all: the FIFO is never opened.
        assert_eq!(names("project"), ["long", "plain"]);
        // An account's linked skill is its own choice (skill managers install links).
        assert_eq!(names("account"), ["linked", "long", "plain"]);
    }

    #[tokio::test]
    async fn rejects_unverified_providers_and_bad_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(&tmp.path().join("db")).await.unwrap();
        // Codex: Skills are listed, plugins are reported as unsupported instead of guessed.
        let codex_home = tmp.path().join("codex");
        std::fs::create_dir_all(codex_home.join("skills/.system/imagegen")).unwrap();
        std::fs::write(
            codex_home.join("skills/.system/imagegen/SKILL.md"),
            "---\nname: \"imagegen\"\n---\n",
        )
        .unwrap();
        let inv = installed(&store, ProviderKind::Codex, codex_home.to_str())
            .await
            .unwrap();
        assert!(inv.plugins.is_empty() && inv.plugins_error.is_some());
        assert_eq!(
            (inv.skills[0].name.as_str(), inv.skills[0].origin.as_deref()),
            ("imagegen", Some("built-in"))
        );
        assert!(matches!(
            available(&store, ProviderKind::Codex, None).await,
            Err(Error::InvalidInput(_))
        ));
        for bad in ["--help", "a b", "x;y", ""] {
            assert!(
                matches!(
                    details(&store, ProviderKind::ClaudeCode, None, bad).await,
                    Err(Error::InvalidInput(_))
                ),
                "{bad}"
            );
        }
    }
}

/// One `key: value` field of a SKILL.md YAML frontmatter, trimmed and bounded.
pub(crate) fn frontmatter(head: &str, key: &str) -> Option<String> {
    head.strip_prefix("---")?
        .split("\n---")
        .next()?
        .lines()
        .find_map(|l| l.strip_prefix(key))
        .map(|v| {
            v.trim()
                .trim_matches(|c| c == '"' || c == '\'')
                .chars()
                .take(MAX_DESCRIPTION)
                .collect::<String>()
        })
        .filter(|v| !v.is_empty())
}

// ---- Skill install (ADR 0016): copy a folder the user picked into `<home>/skills/<name>`. ----

const MAX_SKILL_FILES: usize = 200;
const MAX_SKILL_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SkillPreview {
    /// Folder name used under `skills/`.
    pub name: String,
    pub description: Option<String>,
    pub files: usize,
    pub bytes: u64,
    /// Start of SKILL.md, for review before install.
    pub skill_md: String,
}

/// Regular files of a skill folder, relative paths. Symlinks and special files are refused so
/// a copy can never reach outside the picked folder.
pub(crate) fn skill_files(src: &Path) -> Result<(Vec<PathBuf>, u64)> {
    let mut files = Vec::new();
    let mut bytes = 0u64;
    let mut stack = vec![PathBuf::new()];
    while let Some(rel) = stack.pop() {
        for e in std::fs::read_dir(src.join(&rel))? {
            let e = e?;
            let t = e.file_type()?;
            let r = rel.join(e.file_name());
            if t.is_symlink() {
                return Err(Error::InvalidInput(format!(
                    "skill contains a link: {}",
                    r.display()
                )));
            } else if t.is_dir() {
                stack.push(r);
            } else if t.is_file() {
                bytes += e.metadata()?.len();
                files.push(r);
            } else {
                return Err(Error::InvalidInput(format!(
                    "unsupported file: {}",
                    r.display()
                )));
            }
            if files.len() > MAX_SKILL_FILES || bytes > MAX_SKILL_BYTES {
                return Err(Error::InvalidInput(
                    "skill folder is too large (max 200 files, 5 MiB)".into(),
                ));
            }
        }
    }
    Ok((files, bytes))
}

fn skill_name(src: &Path) -> Result<String> {
    let name = src.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    crate::accounts::check_name(name)
        .map(str::to_owned)
        .map_err(|_| Error::InvalidInput("skill folder name: 1-32 letters, digits, - or _".into()))
}

pub fn preview_skill(source_dir: &str) -> Result<SkillPreview> {
    let src = crate::storage::validate_dir(source_dir)?;
    let name = skill_name(&src)?;
    let (files, bytes) = skill_files(&src)?;
    if !files.iter().any(|f| f == Path::new("SKILL.md")) {
        return Err(Error::InvalidInput("the folder has no SKILL.md".into()));
    }
    let skill_md = read_head(&src.join("SKILL.md"))
        .ok_or_else(|| Error::InvalidInput("SKILL.md cannot be read".into()))?;
    let description = frontmatter(&skill_md, "description:");
    Ok(SkillPreview {
        name,
        description,
        files: files.len(),
        bytes,
        skill_md,
    })
}

/// Copies the skill into one account. Refuses (Conflict) if a skill with that name exists:
/// Orkivo never overwrites a user's skill. Writes into a temp folder, then renames.
pub fn install_skill(
    kind: ProviderKind,
    config_dir: Option<&str>,
    source_dir: &str,
) -> Result<String> {
    require(kind, support(kind).skills)?;
    let src = crate::storage::validate_dir(source_dir)?;
    let name = skill_name(&src)?;
    let (files, _) = skill_files(&src)?;
    if !files.iter().any(|f| f == Path::new("SKILL.md")) {
        return Err(Error::InvalidInput("the folder has no SKILL.md".into()));
    }
    let skills = home(kind, config_dir)?.join("skills");
    let dest = skills.join(&name);
    if dest.exists() {
        return Err(Error::Conflict(format!("skill {name} already exists")));
    }
    let tmp = skills.join(format!(".{name}.orkivo-tmp"));
    let _ = std::fs::remove_dir_all(&tmp); // leftover of an interrupted copy, ours only
    let copy = || -> Result<()> {
        for f in &files {
            let to = tmp.join(f);
            std::fs::create_dir_all(to.parent().unwrap())?;
            std::fs::copy(src.join(f), to)?;
        }
        std::fs::rename(&tmp, &dest)?;
        Ok(())
    };
    std::fs::create_dir_all(&skills)?;
    copy().inspect_err(|_| {
        let _ = std::fs::remove_dir_all(&tmp);
    })?;
    Ok(name)
}

#[cfg(test)]
mod skill_install_tests {
    use super::*;

    #[test]
    fn previews_and_installs_without_overwriting() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src/grill-me");
        std::fs::create_dir_all(src.join("refs")).unwrap();
        std::fs::write(
            src.join("SKILL.md"),
            "---\nname: grill-me\ndescription: Ask\n---\nbody",
        )
        .unwrap();
        std::fs::write(src.join("refs/a.md"), "x").unwrap();
        let p = preview_skill(src.to_str().unwrap()).unwrap();
        assert_eq!(
            (p.name.as_str(), p.files, p.description.as_deref()),
            ("grill-me", 2, Some("Ask"))
        );

        let home = tmp.path().join("acct");
        std::fs::create_dir(&home).unwrap();
        let h = home.to_str();
        assert_eq!(
            install_skill(ProviderKind::ClaudeCode, h, src.to_str().unwrap()).unwrap(),
            "grill-me"
        );
        assert_eq!(
            std::fs::read_to_string(home.join("skills/grill-me/refs/a.md")).unwrap(),
            "x"
        );
        std::fs::write(home.join("skills/grill-me/SKILL.md"), "mine").unwrap();
        assert!(matches!(
            install_skill(ProviderKind::ClaudeCode, h, src.to_str().unwrap()),
            Err(Error::Conflict(_))
        ));
        assert_eq!(
            std::fs::read_to_string(home.join("skills/grill-me/SKILL.md")).unwrap(),
            "mine",
            "never overwritten"
        );

        // No SKILL.md, or a link inside: refused.
        let bad = tmp.path().join("src/bad");
        std::fs::create_dir(&bad).unwrap();
        assert!(preview_skill(bad.to_str().unwrap()).is_err());
        #[cfg(unix)]
        {
            std::fs::write(bad.join("SKILL.md"), "---\nname: bad\n---").unwrap();
            std::os::unix::fs::symlink("/etc/passwd", bad.join("p")).unwrap();
            assert!(install_skill(ProviderKind::ClaudeCode, h, bad.to_str().unwrap()).is_err());
            assert!(!home.join("skills/bad").exists());
        }
    }
}
