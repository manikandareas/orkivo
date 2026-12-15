//! Chats for non-developers through the provider CLIs, with the chosen account's login and the
//! conversation continued by the provider's own session or thread id (ADR 0020, ADR 0024).
//! Both run in the provider engine (docs/provider-engine.md): Claude in `engine::claude` (one
//! process per chat on its control protocol), Codex in `engine::codex` (`codex app-server`), with
//! the chat's runtime mode. Each chat is a JSON file in Orkivo's data folder.

use crate::engine::{McpServer, RuntimeMode, TaskInfo, check_task_id};
use crate::engine::{claude, codex};
use crate::inventory::cli_command;
use crate::plain_path;
use crate::provider::ProviderKind;
use crate::storage::{Store, validate_dir};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tokio::sync::{mpsc, oneshot};
pub use tokio_util::sync::CancellationToken;

/// The user's answer to a request: `None` denies; `Some(answers)` allows, where `answers` (an
/// object of question → answer, or null) is added to the input of a question tool.
pub type Reply = Option<Value>;

/// A message for the running reply, and where to say whether the AI got it.
pub(crate) type Steer = (String, oneshot::Sender<Result<()>>);
pub(crate) type SteerRx = mpsc::Receiver<Steer>;

/// Replies running now, by chat id: where a message sent meanwhile goes (`steer`).
static STEERS: std::sync::LazyLock<Mutex<HashMap<String, mpsc::Sender<Steer>>>> =
    std::sync::LazyLock::new(Default::default);

/// Requests waiting for the user's answer in a chat, by request id.
pub(crate) static PENDING: std::sync::LazyLock<Mutex<HashMap<String, oneshot::Sender<Reply>>>> =
    std::sync::LazyLock::new(Default::default);

pub const MAX_PROMPT: usize = 100 * 1024;
const TITLE_CHARS: usize = 60;
const MAX_ATTACHMENTS: usize = 10;
const MAX_ATTACHMENT: u64 = 25 * 1024 * 1024;

/// Private folder of a chat: its default working folder and where attached files are copied.
pub fn private_dir(dir: &Path, id: &str) -> PathBuf {
    dir.join("files").join(id)
}

/// Copies attached files (absolute paths of regular files) into `target`; a taken name gets " (2)".
fn copy_attachments(target: &Path, paths: &[String]) -> Result<Vec<PathBuf>> {
    if paths.len() > MAX_ATTACHMENTS {
        return Err(Error::InvalidInput(
            "Attach at most 10 files at a time.".into(),
        ));
    }
    std::fs::create_dir_all(target)?;
    let mut out = Vec::new();
    for p in paths {
        let src = Path::new(p);
        let bad = || Error::InvalidInput(format!("{p} is not a file that can be attached."));
        if !src.is_absolute() {
            return Err(bad());
        }
        let src = src.canonicalize().map_err(|_| bad())?;
        let meta = std::fs::metadata(&src)?;
        if !meta.is_file() {
            return Err(bad());
        }
        if meta.len() > MAX_ATTACHMENT {
            return Err(Error::InvalidInput(format!("{p} is larger than 25 MB.")));
        }
        let name = src
            .file_name()
            .ok_or_else(bad)?
            .to_string_lossy()
            .into_owned();
        let (stem, ext) = match name.rsplit_once('.') {
            Some((s, e)) if !s.is_empty() => (s.to_owned(), format!(".{e}")),
            _ => (name.clone(), String::new()),
        };
        let mut dest = target.join(&name);
        let mut n = 2;
        while dest.exists() {
            dest = target.join(format!("{stem} ({n}){ext}"));
            n += 1;
        }
        std::fs::copy(&src, &dest)?;
        out.push(dest);
    }
    Ok(out)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Chat {
    pub id: String,
    pub provider: ProviderKind,
    /// Named account, or None for the provider's default login.
    pub account_id: Option<String>,
    /// Empty: the provider's default model.
    pub model: String,
    /// Absolute folder the CLI runs in; the AI can read and edit files here.
    pub folder: String,
    pub title: String,
    /// Provider session (Claude) or thread (Codex) id, set after the first reply.
    pub session: Option<String>,
    /// Claude only: the next process resumes `session` up to this message and forks it (after a
    /// revert or in a fork); cleared once Claude reports the new session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_at: Option<String>,
    /// Claude only: skip the account's MCP servers, which delay a new process's first reply.
    #[serde(default)]
    pub mcp_off: bool,
    /// How much the agent may do without asking (ADR 0024); Codex chats follow it.
    #[serde(default)]
    pub runtime_mode: RuntimeMode,
    /// Reasoning effort for later replies, as the model lists it ("" = the model's default).
    #[serde(default)]
    pub effort: String,
    /// The AI plans and changes nothing until this is turned off (Claude also when it is
    /// allowed to carry the plan out).
    #[serde(default)]
    pub plan: bool,
    /// Milliseconds since the Unix epoch.
    pub updated_at: u64,
    pub messages: Vec<Message>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    /// "user" or "assistant".
    pub role: String,
    pub text: String,
    /// What the AI did while answering, in plain words.
    #[serde(default)]
    pub steps: Vec<Step>,
    #[serde(default)]
    pub error: Option<String>,
    /// Names of files attached to a user message.
    #[serde(default)]
    pub attachments: Vec<String>,
    /// Claude only: where the time before the first answer went.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait: Option<Wait>,
    /// Tokens the reply used, where the provider reports them (Codex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    /// Where the provider can revert or fork to: a Codex turn id (on replies), or a Claude
    /// message uuid (the reply's last assistant message, or the user message).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// The user stopped this reply (Stop): it ended early, but nothing failed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
}

/// Step kind of the marker a compaction leaves in the chat.
pub const COMPACT_STEP: &str = "compact";

/// Tokens one reply used, summed over the model calls it made.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TokenUsage {
    pub input: u64,
    /// Part of `input` read from the provider's cache.
    pub cached_input: u64,
    pub output: u64,
    /// Part of `output` spent on reasoning.
    pub reasoning: u64,
}

/// The wait before a reply's first output.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Wait {
    /// Until Claude Code was ready: its start, hooks and MCP servers.
    pub start_ms: u64,
    /// From then until the first output: the model and any retries.
    pub model_ms: u64,
    /// MCP servers that were not connected when Claude Code was ready.
    pub mcp: Vec<String>,
    /// Requests to the provider's API that failed and were tried again, and the last reason.
    pub retries: u32,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    /// read, edit, search, web, command or tool.
    pub kind: String,
    pub label: String,
}

/// Streamed to the UI while a reply is produced.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ChatEvent {
    /// What the reply is waiting for; `None` = the model.
    Waiting {
        text: Option<String>,
    },
    Text {
        text: String,
    },
    Step {
        step: Step,
    },
    /// The AI wants to do something that needs the user's OK; answer with `answer_permission`.
    /// A message the user sent while the reply ran now goes to the AI: the reply so far ends
    /// here, the message follows it, and a new reply starts.
    Steer {
        text: String,
    },
    Permission {
        id: String,
        tool: String,
        step: Step,
        detail: String,
        /// `AskUserQuestion`'s questions, answered with `answer_permission`'s `answers`.
        #[serde(skip_serializing_if = "Option::is_none")]
        questions: Option<Value>,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChatSummary {
    pub id: String,
    pub title: String,
    pub provider: ProviderKind,
    pub account_id: Option<String>,
    pub updated_at: u64,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Only the form Orkivo creates (lowercase, hyphenated): on case-insensitive disks (macOS,
/// Windows) another spelling would name the same file under another key of the running chats.
fn check_id(id: &str) -> Result<&str> {
    uuid::Uuid::parse_str(id)
        .ok()
        .filter(|u| u.hyphenated().to_string() == id)
        .map(|_| id)
        .ok_or_else(|| Error::InvalidInput("invalid chat id".into()))
}

/// A model alias or id the CLI gets as one argument.
/// A model id as later passed to the CLI (`--model`, `model`): also what a listed model must be.
pub(crate) fn check_model(model: &str) -> Result<&str> {
    let ok = model.len() <= 100
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-._:[]/".contains(c))
        && !model.starts_with('-');
    ok.then_some(model)
        .ok_or_else(|| Error::InvalidInput("invalid model name".into()))
}

fn chat_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

pub fn save(dir: &Path, chat: &Chat) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    // Its own temporary file per save: two saves of one chat never write into the same file.
    let tmp = dir.join(format!("{}.{}.tmp", chat.id, uuid::Uuid::new_v4()));
    let bytes = serde_json::to_vec(chat).map_err(|e| Error::Io(e.to_string()))?;
    let saved =
        std::fs::write(&tmp, bytes).and_then(|()| std::fs::rename(&tmp, chat_path(dir, &chat.id)));
    if saved.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(saved?)
}

pub fn get(dir: &Path, id: &str) -> Result<Chat> {
    let bytes = std::fs::read(chat_path(dir, check_id(id)?)).map_err(|_| Error::NotFound)?;
    serde_json::from_slice(&bytes).map_err(|e| Error::Io(e.to_string()))
}

/// Newest first.
pub fn list(dir: &Path) -> Vec<ChatSummary> {
    let mut out: Vec<ChatSummary> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| serde_json::from_slice::<Chat>(&std::fs::read(e.path()).ok()?).ok())
        .map(|c| ChatSummary {
            id: c.id,
            title: c.title,
            provider: c.provider,
            account_id: c.account_id,
            updated_at: c.updated_at,
        })
        .collect();
    out.sort_by_key(|c| std::cmp::Reverse(c.updated_at));
    out
}

/// Removes the chat record (files in its folder are left alone).
pub fn delete(dir: &Path, id: &str) -> Result<()> {
    match std::fs::remove_file(chat_path(dir, check_id(id)?)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

/// New chat. `folder` None makes a private empty folder under `files_dir`.
/// The folder's instructions file every chat there reads: `CLAUDE.md` or `AGENTS.md` (Codex).
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectMemory {
    pub file: String,
    pub content: String,
}

const MAX_MEMORY: u64 = 256 * 1024;

fn memory_path(chat: &Chat) -> Result<PathBuf> {
    let name = match chat.provider {
        ProviderKind::ClaudeCode => "CLAUDE.md",
        ProviderKind::Codex => "AGENTS.md",
    };
    let path = validate_dir(&chat.folder)?.join(name);
    // A link could point the write outside the folder.
    if path.symlink_metadata().is_ok_and(|m| !m.is_file()) {
        return Err(Error::InvalidInput(format!(
            "{name} is not a regular file."
        )));
    }
    Ok(path)
}

pub fn get_memory(dir: &Path, id: &str) -> Result<ProjectMemory> {
    let path = memory_path(&get(dir, id)?)?;
    Ok(ProjectMemory {
        content: read_memory(&path)?,
        file: path.to_string_lossy().into_owned(),
    })
}

fn read_memory(path: &Path) -> Result<String> {
    match std::fs::metadata(path) {
        Ok(m) if m.len() > MAX_MEMORY => Err(Error::InvalidInput(
            "The file is larger than 256 KB.".into(),
        )),
        Ok(_) => Ok(std::fs::read_to_string(path)?),
        Err(_) => Ok(String::new()),
    }
}

/// Writes the instructions file (created if missing); other files are untouched. `read` is what
/// the editor showed: the write is refused when the chat's file is another one now (its provider
/// changed) or someone changed it since, so neither is overwritten with text meant for the other.
pub fn set_memory(
    dir: &Path,
    id: &str,
    read: &ProjectMemory,
    content: &str,
) -> Result<ProjectMemory> {
    if content.len() as u64 > MAX_MEMORY {
        return Err(Error::InvalidInput("Keep it under 256 KB.".into()));
    }
    let path = memory_path(&get(dir, id)?)?;
    if path.to_string_lossy() != read.file || read_memory(&path)? != read.content {
        return Err(Error::Conflict(
            "The project memory changed since you opened it. Open it again to see the new text."
                .into(),
        ));
    }
    std::fs::write(&path, content)?;
    Ok(ProjectMemory {
        file: path.to_string_lossy().into_owned(),
        content: content.into(),
    })
}

/// Changes the model later replies use ("" = the account's default).
pub fn set_model(dir: &Path, id: &str, model: &str) -> Result<Chat> {
    let mut chat = get(dir, id)?;
    chat.model = check_model(model.trim())?.to_owned();
    // Each model lists its own effort levels.
    chat.effort.clear();
    save(dir, &chat)?;
    Ok(chat)
}

/// Reasoning effort for later replies ("" = the model's default), one of the levels the model
/// lists; the CLI refuses any other.
pub fn set_effort(dir: &Path, id: &str, effort: &str) -> Result<Chat> {
    let effort = effort.trim();
    // One CLI argument (`--effort <level>`): never something that reads as a flag.
    let ok = effort.len() <= 32
        && !effort.starts_with('-')
        && effort
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
    if !ok {
        return Err(Error::InvalidInput("invalid effort level".into()));
    }
    let mut chat = get(dir, id)?;
    chat.effort = effort.to_owned();
    save(dir, &chat)?;
    Ok(chat)
}

/// Whether the AI only plans (changes nothing) in later replies.
pub fn set_plan(dir: &Path, id: &str, plan: bool) -> Result<Chat> {
    let mut chat = get(dir, id)?;
    chat.plan = plan;
    save(dir, &chat)?;
    Ok(chat)
}

/// Whether later replies skip the account's MCP servers.
pub fn set_mcp_off(dir: &Path, id: &str, off: bool) -> Result<Chat> {
    let mut chat = get(dir, id)?;
    chat.mcp_off = off;
    save(dir, &chat)?;
    Ok(chat)
}

/// How much later replies may do without asking. Full access (no sandbox, no questions) needs
/// `confirm`, which the app sends only after the user confirmed it for this chat.
pub fn set_runtime_mode(dir: &Path, id: &str, mode: RuntimeMode, confirm: bool) -> Result<Chat> {
    if mode == RuntimeMode::FullAccess && !confirm {
        return Err(Error::InvalidInput(
            "Confirm full access for this chat first.".into(),
        ));
    }
    let mut chat = get(dir, id)?;
    chat.runtime_mode = mode;
    save(dir, &chat)?;
    Ok(chat)
}

/// Switches the chat to another account (or provider). Sessions live in each account's own
/// config folder, so the conversation restarts there; the next message carries a recap.
pub fn set_target(
    dir: &Path,
    id: &str,
    provider: ProviderKind,
    account_id: Option<String>,
) -> Result<Chat> {
    let mut chat = get(dir, id)?;
    if chat.provider != provider || chat.account_id != account_id {
        // Model ids differ between providers and plans; start from the account's default.
        if chat.provider != provider {
            chat.model.clear();
        }
        chat.effort.clear();
        chat.provider = provider;
        chat.account_id = account_id;
        chat.session = None;
        chat.resume_at = None;
        save(dir, &chat)?;
    }
    Ok(chat)
}

const MAX_RECAP: usize = 24 * 1024;

/// What a provider starting a new conversation for the chat is told about it: the messages
/// before the one it now answers (the last, when it is the user's). Each engine puts it where
/// it reaches the model without changing the message: Claude's system prompt (a `/skill` must
/// stay at the start of the message), the start of the input for Codex.
pub(crate) fn recap_for_new_session(chat: &Chat) -> Option<String> {
    let earlier = match chat.messages.last() {
        Some(m) if m.role == "user" => &chat.messages[..chat.messages.len() - 1],
        _ => &chat.messages[..],
    };
    recap(earlier)
}

/// The latest messages as plain text (at most `MAX_RECAP`), for a chat that lost its session.
fn recap(messages: &[Message]) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut size = 0;
    for m in messages.iter().rev().filter(|m| !m.text.trim().is_empty()) {
        let who = if m.role == "user" {
            "User"
        } else {
            "Assistant"
        };
        let line = format!("{who}: {}", m.text.trim());
        if size + line.len() > MAX_RECAP {
            break;
        }
        size += line.len();
        lines.push(line);
    }
    (!lines.is_empty()).then(|| {
        lines.reverse();
        format!(
            "Earlier conversation in this chat (continued in a new session, so you have no memory of it):\n\n{}\n\n---\n\n",
            lines.join("\n\n")
        )
    })
}

/// Chats saved before `plain_path` existed: fix the folder. Claude finds a session by the folder it
/// ran in, which changes here, so the next message starts a new one with a recap.
fn fix_folder(chat: &mut Chat) {
    let plain = plain_path(&chat.folder);
    if plain != chat.folder {
        chat.folder = plain.to_owned();
        if chat.provider == ProviderKind::ClaudeCode {
            chat.session = None;
        }
    }
}

/// `create`, then its effort and MCP setting: with all of them or not at all, so a setting that
/// fails (an effort the CLI would refuse) leaves no empty chat behind.
#[allow(clippy::too_many_arguments)] // a new chat's settings; grouping them adds nothing.
pub fn create_with(
    dir: &Path,
    files_dir: &Path,
    provider: ProviderKind,
    account_id: Option<String>,
    model: &str,
    folder: Option<&str>,
    effort: &str,
    mcp_off: bool,
) -> Result<Chat> {
    let chat = create(dir, files_dir, provider, account_id, model, folder)?;
    let set = (|| {
        let mut set = chat.clone();
        if !effort.is_empty() {
            set = set_effort(dir, &chat.id, effort)?;
        }
        if mcp_off && provider == ProviderKind::ClaudeCode {
            set = set_mcp_off(dir, &chat.id, true)?;
        }
        Ok(set)
    })();
    if set.is_err() {
        let _ = delete(dir, &chat.id);
    }
    set
}

pub fn create(
    dir: &Path,
    files_dir: &Path,
    provider: ProviderKind,
    account_id: Option<String>,
    model: &str,
    folder: Option<&str>,
) -> Result<Chat> {
    let id = uuid::Uuid::new_v4().to_string();
    let folder = match folder.filter(|f| !f.is_empty()) {
        Some(f) => validate_dir(f)?,
        None => {
            let f = files_dir.join(&id);
            std::fs::create_dir_all(&f)?;
            f.canonicalize()?
        }
    };
    let chat = Chat {
        id,
        provider,
        account_id,
        model: check_model(model.trim())?.to_owned(),
        folder: plain_path(&folder.to_string_lossy()).to_owned(),
        title: "New chat".into(),
        session: None,
        resume_at: None,
        mcp_off: false,
        runtime_mode: RuntimeMode::default(),
        effort: String::new(),
        plan: false,
        updated_at: now_ms(),
        messages: vec![],
    };
    save(dir, &chat)?;
    Ok(chat)
}

/// Tells Claude that Orkivo draws charts (Markdown.tsx renders ```chart blocks with Chart.js).
/// One line: Windows refuses line breaks in arguments to a `.cmd` CLI ("batch file arguments are invalid").
pub const CHART_HINT: &str = "Orkivo renders charts. Whenever you show numbers as a chart or graph, do not draw it with ASCII or Unicode blocks; write a fenced code block whose language is `chart` (the opening fence ```chart on its own line) and whose body is a plain JSON Chart.js config such as {\"type\": \"bar\", \"data\": {\"labels\": [\"A\", \"B\"], \"datasets\": [{\"label\": \"Count\", \"data\": [3, 5]}]}}, then a closing ``` line. Types: bar, line, pie, doughnut, polarArea, radar, scatter, bubble. JSON only (no functions or comments); colours and options are optional; at most 5000 data points.";

fn title_from(text: &str) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("Chat");
    let mut t: String = line.trim().chars().take(TITLE_CHARS).collect();
    if line.trim().chars().count() > TITLE_CHARS {
        t.push('…');
    }
    t
}

/// Sends one message and streams the reply. The chat (with both messages) is saved before
/// returning, also when the reply failed or was stopped.
#[allow(clippy::too_many_arguments)] // one turn's inputs; grouping them adds nothing.
pub async fn send(
    store: &Store,
    dir: &Path,
    id: &str,
    home: Option<&str>,
    text: &str,
    attachments: &[String],
    cancel: &CancellationToken,
    mut emit: impl FnMut(ChatEvent),
) -> Result<Chat> {
    let text = text.trim();
    if (text.is_empty() && attachments.is_empty()) || text.len() > MAX_PROMPT {
        return Err(Error::InvalidInput(
            "Write a message (at most 100 KB).".into(),
        ));
    }
    let mut chat = get(dir, id)?;
    fix_folder(&mut chat);
    validate_dir(&chat.folder)?;
    // A missing or replaced CLI fails here with its code, before the message is stored.
    cli_command(store, chat.provider, home).await?;
    let skills = resolve_skills(store, &chat, home, text).await?;
    let private = private_dir(dir, &chat.id);
    let copied = copy_attachments(&private, attachments)?;
    let names: Vec<String> = copied
        .iter()
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    let mut prompt = if text.is_empty() {
        "Please look at the attached files.".to_owned()
    } else {
        text.to_owned()
    };
    if !copied.is_empty() {
        prompt.push_str("\n\nAttached files:");
        for p in &copied {
            prompt.push_str(&format!("\n- {}", p.to_string_lossy()));
        }
    }
    if chat.messages.is_empty() {
        chat.title = title_from(if text.is_empty() { &names[0] } else { text });
    }
    chat.messages.push(Message {
        role: "user".into(),
        text: text.into(),
        attachments: names,
        ..Default::default()
    });
    let mut reply = Message {
        role: "assistant".into(),
        ..Default::default()
    };
    let private = private.to_string_lossy().into_owned();
    let extra = (private != chat.folder && Path::new(&private).is_dir()).then_some(private);
    let outcome = run(
        store,
        &mut chat,
        home,
        Some(&prompt),
        &skills,
        extra.as_deref(),
        cancel,
        &mut reply,
        &mut emit,
    )
    .await;
    match outcome {
        // The CLI is too old to run any chat: the message stays unsent, like one refused before
        // it ran (an untrusted executable), so the app can offer the update and send it again.
        Err(e @ Error::Unsupported(_)) => return Err(e),
        Err(_) if cancel.is_cancelled() => reply.stopped = true,
        Err(e) => reply.error = Some(e.to_string()),
        Ok(()) => {}
    }
    chat.messages.push(reply);
    chat.updated_at = now_ms();
    save(dir, &chat)?;
    Ok(chat)
}

const MAX_SKILLS_PER_MESSAGE: usize = 5;

/// `$name` words of a message, as Codex marks a Skill: each once, in order, at most 100 (only
/// those naming an installed Skill count toward its limit, see `resolve_skills`). Code (in
/// backticks or a fenced block) is text, not a mention; punctuation around a word is not part
/// of the name.
fn skill_mentions(text: &str) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        // Inline code sits between backticks: every other piece of the line.
        for prose in line.split('`').step_by(2) {
            for word in prose.split_whitespace() {
                let word = word.trim_start_matches(|c: char| "([{\"'".contains(c));
                let Some(name) = word.strip_prefix('$') else {
                    continue;
                };
                let name = name.trim_end_matches(|c: char| ".,;:!?)]}\"'".contains(c));
                let ok = !name.is_empty()
                    && name.len() <= 128
                    && name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || "-_:".contains(c));
                if ok && !out.contains(&name) {
                    out.push(name);
                    if out.len() == 100 {
                        return out;
                    }
                }
            }
        }
    }
    out
}

/// Codex invokes a Skill as its own input item with the `SKILL.md` path: each `$name` of the
/// message that names one of the chat account's Skills becomes one (other `$words` stay text).
/// Claude Code reads `/<name>` at the start of the text instead, so it needs none.
async fn resolve_skills(
    store: &Store,
    chat: &Chat,
    home: Option<&str>,
    text: &str,
) -> Result<Vec<(String, String)>> {
    let names = skill_mentions(text);
    if names.is_empty() || chat.provider != ProviderKind::Codex {
        return Ok(vec![]);
    }
    let installed =
        crate::inventory::chat_skills(store, chat.provider, home, Some(&chat.folder)).await?;
    Ok(names
        .into_iter()
        .filter_map(|n| installed.iter().find(|s| s.name == n))
        // Codex takes the path as a string: one that is not valid UTF-8 cannot be sent.
        .filter_map(|s| Some((s.name.clone(), s.path.to_str()?.to_owned())))
        // Counted among Skills only: prices or `$HOME` before a Skill never push it out.
        .take(MAX_SKILLS_PER_MESSAGE)
        .collect())
}

const MAX_FILE_RESULTS: usize = 50;
const MAX_FILES_SCANNED: usize = 20_000;
const SKIPPED_DIRS: [&str; 8] = [
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    ".venv",
    "__pycache__",
];

/// Files in `folder` whose relative path contains `query` (any case), for `@` in the composer:
/// shallow ones first, symlinks not followed, bounded in what is read and returned.
pub fn find_files(folder: &str, query: &str) -> Result<Vec<String>> {
    if query.len() > 200 {
        return Err(Error::InvalidInput("The search is too long.".into()));
    }
    let root = validate_dir(folder)?;
    // Results use `/`, so a Windows user typing `src\app` matches them too.
    let query = query.replace('\\', "/").to_lowercase();
    let mut out = Vec::new();
    let mut scanned = 0;
    let mut queue = std::collections::VecDeque::from([root.clone()]);
    while let Some(dir) = queue.pop_front() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        // Sorted for a stable order, but never more read than the scan may still look at.
        let mut entries: Vec<_> = entries
            .flatten()
            .take(MAX_FILES_SCANNED + 1 - scanned)
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            scanned += 1;
            if scanned > MAX_FILES_SCANNED {
                return Ok(out);
            }
            // Not `is_dir` on the path: a symlink, or a junction on Windows, is not followed.
            let Ok(kind) = e.file_type() else { continue };
            let name = e.file_name().to_string_lossy().into_owned();
            if kind.is_dir() {
                // Any case: `Node_Modules` is the same folder on macOS and Windows.
                if !SKIPPED_DIRS.iter().any(|s| s.eq_ignore_ascii_case(&name)) {
                    queue.push_back(e.path());
                }
            } else if kind.is_file() {
                let Ok(rel) = e.path().strip_prefix(&root).map(|r| r.to_path_buf()) else {
                    continue;
                };
                // `/` on every platform: the AI reads it as a path relative to the chat folder.
                let rel = rel.to_string_lossy().replace('\\', "/");
                if rel.to_lowercase().contains(&query) {
                    out.push(rel);
                    if out.len() == MAX_FILE_RESULTS {
                        return Ok(out);
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Compacts the chat's conversation in the provider (docs §6.4), streamed like a reply. The chat
/// keeps a marker message; later replies continue from the summary.
pub async fn compact(
    store: &Store,
    dir: &Path,
    id: &str,
    home: Option<&str>,
    cancel: &CancellationToken,
    mut emit: impl FnMut(ChatEvent),
) -> Result<Chat> {
    let mut chat = get(dir, id)?;
    // As for a message: an old folder form drops a Claude session, and a CLI that changed or is
    // no longer trusted is refused here, so the app can ask to confirm it again.
    fix_folder(&mut chat);
    if chat.session.is_none() {
        return Err(Error::InvalidInput(
            "There is nothing to compact yet.".into(),
        ));
    }
    validate_dir(&chat.folder)?;
    cli_command(store, chat.provider, home).await?;
    let mut reply = Message {
        role: "assistant".into(),
        ..Default::default()
    };
    let outcome = run(
        store,
        &mut chat,
        home,
        None,
        &[],
        None,
        cancel,
        &mut reply,
        &mut emit,
    )
    .await;
    match outcome {
        Err(e @ Error::Unsupported(_)) => return Err(e),
        Err(_) if cancel.is_cancelled() => reply.stopped = true,
        Err(e) => reply.error = Some(e.to_string()),
        Ok(()) => {
            // Claude reports nothing that marks it in the reply.
            if !reply.steps.iter().any(|s| s.kind == COMPACT_STEP) {
                reply.steps.push(Step {
                    kind: COMPACT_STEP.into(),
                    label: "Compacted the conversation".into(),
                });
            }
            reply.text.clear();
        }
    }
    chat.messages.push(reply);
    chat.updated_at = now_ms();
    save(dir, &chat)?;
    Ok(chat)
}

/// Sends a message to the chat's running reply (docs §6.2). The reply so far, then the message,
/// are saved when the AI takes it.
pub async fn steer(id: &str, text: &str) -> Result<()> {
    let text = text.trim();
    if text.is_empty() || text.len() > MAX_PROMPT {
        return Err(Error::InvalidInput(
            "Write a message (at most 100 KB).".into(),
        ));
    }
    let tx = STEERS
        .lock()
        .unwrap()
        .get(check_id(id)?)
        .cloned()
        .ok_or(Error::NotRunning)?;
    let (done, answer) = oneshot::channel();
    tx.send((text.to_owned(), done))
        .await
        .map_err(|_| Error::NotRunning)?;
    answer.await.map_err(|_| Error::NotRunning)?
}

/// Keeps a chat's steer channel registered while its reply runs.
struct Steering(String);

impl Drop for Steering {
    fn drop(&mut self) {
        STEERS.lock().unwrap().remove(&self.0);
    }
}

/// One reply (`prompt`), or a compaction (`None`).
#[allow(clippy::too_many_arguments)] // one turn's inputs; grouping them adds nothing.
async fn run(
    store: &Store,
    chat: &mut Chat,
    home: Option<&str>,
    prompt: Option<&str>,
    skills: &[(String, String)],
    extra_dir: Option<&str>,
    cancel: &CancellationToken,
    reply: &mut Message,
    emit: &mut impl FnMut(ChatEvent),
) -> Result<()> {
    let (tx, mut steer) = mpsc::channel(4);
    // A compaction takes no messages: its summary replaces the reply text they would join.
    let _steering = prompt.is_some().then(|| {
        STEERS.lock().unwrap().insert(chat.id.clone(), tx);
        Steering(chat.id.clone())
    });
    if chat.provider == ProviderKind::Codex {
        let engine = codex::engine(store, home).await?;
        return engine
            .turn(chat, prompt, skills, cancel, &mut steer, reply, emit)
            .await;
    }
    let (text, user) = match prompt {
        Some(p) => (p, true),
        None => ("/compact", false),
    };
    claude::turn(
        store, chat, home, text, user, extra_dir, cancel, &mut steer, reply, emit,
    )
    .await
}

/// Where a revert or fork to reply `index` goes in the provider: the reply's own id, and the
/// first later user message and reply ids. Refused for a reply that is not the end of its turn.
struct Cut<'a> {
    at: Option<&'a str>,
    next_user: Option<&'a str>,
    next_reply: Option<&'a str>,
    /// False when the first later message or reply has no id (a failed turn, an older chat): the
    /// provider cannot be cut there, so nothing after the cut may be kept by an id further on.
    exact: bool,
}

fn cut(chat: &Chat, index: usize) -> Result<Cut<'_>> {
    let m = chat
        .messages
        .get(index)
        .filter(|m| m.role == "assistant")
        .ok_or_else(|| Error::InvalidInput("Pick a reply.".into()))?;
    let later = &chat.messages[index + 1..];
    let first = |role: &str| later.iter().find(|m| m.role == role);
    let id_of = |role: &str| first(role).and_then(|m| m.turn_id.as_deref());
    let c = Cut {
        at: m.turn_id.as_deref(),
        next_user: id_of("user"),
        next_reply: id_of("assistant"),
        exact: ["user", "assistant"]
            .iter()
            .all(|r| first(r).is_none_or(|m| m.turn_id.is_some())),
    };
    if chat.provider == ProviderKind::Codex && c.at.is_some() && c.next_reply == c.at {
        return Err(Error::InvalidInput(
            "Pick the end of that reply: a message sent while it ran belongs to it.".into(),
        ));
    }
    Ok(c)
}

/// A compaction after reply `index`: Claude cannot resume before it.
fn compacted_after(chat: &Chat, index: usize) -> bool {
    chat.messages[index + 1..]
        .iter()
        .any(|m| m.steps.iter().any(|s| s.kind == COMPACT_STEP))
}

/// What a revert did; `files_restored` is for Claude: `None` when no files needed it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Reverted {
    pub chat: Chat,
    pub files_restored: Option<bool>,
}

/// Goes back to reply `index` (docs §6.4): later messages are removed and the AI forgets them.
/// Claude also restores the files it changed since, while its process runs (decision
/// 2026-12-14); Codex keeps the files. Without provider ids the next message starts a new
/// session with a recap of what is left.
pub async fn revert(
    store: &Store,
    dir: &Path,
    id: &str,
    home: Option<&str>,
    index: usize,
) -> Result<Reverted> {
    let mut chat = get(dir, id)?;
    let c = cut(&chat, index)?;
    let (at, next_user, next_reply, exact) = (
        c.at.map(str::to_owned),
        c.next_user.map(str::to_owned),
        c.next_reply.map(str::to_owned),
        c.exact,
    );
    let mut files_restored = None;
    match chat.provider {
        ProviderKind::Codex => match (at, next_reply) {
            (Some(_), Some(before)) if chat.session.is_some() && exact => {
                codex::engine(store, home)
                    .await?
                    .revert(&mut chat, &before)
                    .await?;
            }
            (_, None) if exact => {}
            _ => chat.session = None,
        },
        ProviderKind::ClaudeCode => {
            if let Some(user) = &next_user {
                files_restored = Some(claude::rewind(&chat.id, user).await);
            } else if !exact {
                // A later message without its id: where Claude's file checkpoint is is unknown.
                files_restored = Some(false);
            }
            // The next message starts a process that resumes up to the reply and forks.
            claude::close_idle(Some(&chat.id));
            match at {
                Some(at) if chat.session.is_some() && !compacted_after(&chat, index) => {
                    chat.resume_at = Some(at);
                }
                _ => chat.session = None,
            }
        }
    }
    chat.messages.truncate(index + 1);
    chat.updated_at = now_ms();
    save(dir, &chat)?;
    Ok(Reverted {
        chat,
        files_restored,
    })
}

/// A new chat with the messages up to reply `index`, continuing from there in a new provider
/// session or thread; the files are shared.
pub async fn fork(
    store: &Store,
    dir: &Path,
    id: &str,
    home: Option<&str>,
    index: usize,
) -> Result<Chat> {
    let mut chat = get(dir, id)?;
    let c = cut(&chat, index)?;
    let (at, next_reply, exact) = (
        c.at.map(str::to_owned),
        c.next_reply.map(str::to_owned),
        c.exact,
    );
    let mut forked = Chat {
        id: uuid::Uuid::new_v4().to_string(),
        title: format!("{} (fork)", chat.title)
            .chars()
            .take(TITLE_CHARS + 7)
            .collect(),
        messages: chat.messages[..=index].to_vec(),
        updated_at: now_ms(),
        resume_at: None,
        // Full access is confirmed per chat; the fork is another chat, so it asks first again.
        runtime_mode: match chat.runtime_mode {
            RuntimeMode::FullAccess => RuntimeMode::ApprovalRequired,
            mode => mode,
        },
        ..chat.clone()
    };
    match chat.provider {
        ProviderKind::Codex => {
            // Without exact ids the fork starts a new thread with a recap of its messages.
            forked.session = match (&at, chat.session.is_some() && exact) {
                (Some(_), true) => Some(
                    codex::engine(store, home)
                        .await?
                        .fork(&mut chat, next_reply.as_deref())
                        .await?,
                ),
                _ => None,
            };
        }
        ProviderKind::ClaudeCode => match at {
            Some(at) if chat.session.is_some() && !compacted_after(&chat, index) => {
                forked.resume_at = Some(at);
            }
            _ => forked.session = None,
        },
    }
    save(dir, &forked)?;
    Ok(forked)
}

/// Renames the chat; the provider's own list follows while its CLI runs.
pub async fn rename(dir: &Path, id: &str, home: Option<&str>, title: &str) -> Result<Chat> {
    let title = title.trim();
    if title.is_empty() || title.chars().count() > 200 || title.chars().any(char::is_control) {
        return Err(Error::InvalidInput(
            "Use one line of at most 200 characters.".into(),
        ));
    }
    let mut chat = get(dir, id)?;
    chat.title = title.to_owned();
    save(dir, &chat)?;
    if let Some(session) = &chat.session {
        // Best effort: the provider's list is a convenience, Orkivo's title is what counts.
        let _ = match chat.provider {
            ProviderKind::Codex => codex::rename(home, session, title).await,
            ProviderKind::ClaudeCode => claude::rename(&chat.id, session, title).await,
        };
    }
    Ok(chat)
}

/// The MCP servers of the chat's running CLI; `None` while none runs for it.
pub async fn mcp_status(
    dir: &Path,
    id: &str,
    home: Option<&str>,
) -> Result<Option<Vec<McpServer>>> {
    let chat = get(dir, id)?;
    match chat.provider {
        ProviderKind::Codex => codex::mcp_status(home).await,
        ProviderKind::ClaudeCode => match claude::mcp_status(&chat.id).await {
            Err(Error::NotRunning) => Ok(None),
            other => other.map(Some),
        },
    }
}

/// Connects an MCP server of the chat's running CLI again (Codex reloads all of them).
pub async fn mcp_reconnect(dir: &Path, id: &str, home: Option<&str>, name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 100 || name.chars().any(char::is_control) {
        return Err(Error::InvalidInput("invalid MCP server name".into()));
    }
    let chat = get(dir, id)?;
    match chat.provider {
        ProviderKind::Codex => codex::mcp_reload(home).await,
        ProviderKind::ClaudeCode => claude::mcp_reconnect(&chat.id, name).await,
    }
}

/// Background terminals (Codex) or tasks (Claude) still running for the chat (docs §6.6).
pub async fn tasks(dir: &Path, id: &str, home: Option<&str>) -> Result<Vec<TaskInfo>> {
    let chat = get(dir, id)?;
    Ok(match (chat.provider, &chat.session) {
        (ProviderKind::ClaudeCode, _) => claude::tasks(&chat.id),
        (ProviderKind::Codex, Some(thread)) => codex::tasks(home, thread).await,
        (ProviderKind::Codex, None) => vec![],
    })
}

/// Stops one of the chat's tasks, or all (`task` None).
pub async fn stop_tasks(
    dir: &Path,
    id: &str,
    home: Option<&str>,
    task: Option<&str>,
) -> Result<()> {
    let task = task.map(check_task_id).transpose()?;
    let chat = get(dir, id)?;
    match (chat.provider, &chat.session) {
        (ProviderKind::ClaudeCode, _) => claude::stop_tasks(&chat.id, task).await,
        (ProviderKind::Codex, Some(thread)) => codex::stop_tasks(home, thread, task).await,
        (ProviderKind::Codex, None) => Ok(()),
    }
}

/// The chat's tab closed: a Codex thread stops streaming to its app-server (docs §8); what it
/// left running stays, listed and stoppable when the chat opens again.
pub async fn close(dir: &Path, id: &str, home: Option<&str>) -> Result<()> {
    let chat = get(dir, id)?;
    match (chat.provider, &chat.session) {
        (ProviderKind::Codex, Some(thread)) => codex::unsubscribe(home, thread).await,
        _ => Ok(()),
    }
}

/// Answers an approval request shown in a chat. `answers` (question → answer) is for
/// `AskUserQuestion`; it is bounded before it goes to the CLI.
pub fn answer_permission(
    id: &str,
    allow: bool,
    answers: Option<HashMap<String, String>>,
) -> Result<()> {
    let reply = match (allow, answers) {
        (false, _) => None,
        (true, None) => Some(Value::Null),
        (true, Some(a)) => {
            let ok = a.len() <= 20 && a.iter().all(|(q, v)| q.len() <= 2000 && v.len() <= 8000);
            if !ok {
                return Err(Error::InvalidInput("The answers are too long.".into()));
            }
            Some(serde_json::to_value(a).map_err(|e| Error::Io(e.to_string()))?)
        }
    };
    let tx = PENDING.lock().unwrap().remove(id).ok_or(Error::NotFound)?;
    let _ = tx.send(reply);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chat(provider: ProviderKind, session: Option<&str>, model: &str) -> Chat {
        Chat {
            id: uuid::Uuid::new_v4().to_string(),
            provider,
            account_id: None,
            model: model.into(),
            folder: "/data/chat".into(),
            title: "t".into(),
            session: session.map(Into::into),
            resume_at: None,
            mcp_off: false,
            runtime_mode: RuntimeMode::default(),
            effort: String::new(),
            plan: false,
            updated_at: 0,
            messages: vec![],
        }
    }

    #[test]
    fn windows_verbatim_folders_become_plain_and_restart_claude_sessions() {
        assert_eq!(plain_path(r"\\?\C:\Users\a"), r"C:\Users\a");
        for same in [r"C:\a", r"\\?\UNC\srv\share", "/home/a"] {
            assert_eq!(plain_path(same), same);
        }
        let mut old = chat(ProviderKind::ClaudeCode, Some("s1"), "");
        fix_folder(&mut old);
        assert_eq!(old.session.as_deref(), Some("s1")); // nothing to fix, session kept
        old.folder = r"\\?\C:\work".into();
        fix_folder(&mut old);
        assert_eq!((old.folder.as_str(), old.session), (r"C:\work", None));
        let mut codex = chat(ProviderKind::Codex, Some("t1"), "");
        codex.folder = r"\\?\C:\work".into();
        fix_folder(&mut codex);
        assert_eq!(codex.session.as_deref(), Some("t1"));
    }

    #[test]
    fn mcp_off_and_runtime_mode_are_saved() {
        let dir = tempfile::tempdir().unwrap();
        let strict = |c: &Chat| claude::args(c, None).contains(&"--strict-mcp-config".into());
        let c = chat(ProviderKind::ClaudeCode, None, "");
        assert!(!strict(&c));
        save(dir.path(), &c).unwrap();
        set_mcp_off(dir.path(), &c.id, true).unwrap();
        let off = get(dir.path(), &c.id).unwrap();
        assert!(off.mcp_off);
        assert!(strict(&off));

        let auto = set_runtime_mode(dir.path(), &c.id, RuntimeMode::Auto, false).unwrap();
        assert_eq!(
            get(dir.path(), &c.id).unwrap().runtime_mode,
            RuntimeMode::Auto
        );
        assert_eq!(auto.runtime_mode, RuntimeMode::Auto);
        let refused = set_runtime_mode(dir.path(), &c.id, RuntimeMode::FullAccess, false);
        assert_eq!(refused.unwrap_err().code(), "INVALID_INPUT");
        let full = set_runtime_mode(dir.path(), &c.id, RuntimeMode::FullAccess, true).unwrap();
        assert_eq!(full.runtime_mode, RuntimeMode::FullAccess);
        assert_eq!(
            serde_json::to_value(&full).unwrap()["runtimeMode"],
            "full-access"
        );

        // Effort: one of the model's levels; another model clears it.
        let high = set_effort(dir.path(), &c.id, "high").unwrap();
        assert_eq!(high.effort, "high");
        assert!(
            claude::args(&high, None)
                .windows(2)
                .any(|w| w == ["--effort", "high"])
        );
        assert!(set_effort(dir.path(), &c.id, "--max").is_err());
        assert!(
            set_model(dir.path(), &c.id, "sonnet")
                .unwrap()
                .effort
                .is_empty()
        );
        assert!(set_plan(dir.path(), &c.id, true).unwrap().plan);

        // Chats saved before these settings keep their servers and ask first.
        let mut old = serde_json::to_value(chat(ProviderKind::ClaudeCode, None, "")).unwrap();
        old.as_object_mut().unwrap().remove("mcpOff");
        old.as_object_mut().unwrap().remove("runtimeMode");
        let old = serde_json::from_value::<Chat>(old).unwrap();
        assert!(!old.mcp_off);
        assert_eq!(old.runtime_mode, RuntimeMode::ApprovalRequired);
    }

    #[tokio::test]
    async fn revert_and_fork_go_back_to_a_reply_or_restart_with_a_recap() {
        let data = tempfile::tempdir().unwrap();
        let store = Store::open(&data.path().join("db")).await.unwrap();
        let dir = data.path();
        let msg = |role: &str, text: &str, id: Option<&str>| Message {
            role: role.into(),
            text: text.into(),
            turn_id: id.map(Into::into),
            ..Default::default()
        };
        let mut c = chat(ProviderKind::ClaudeCode, Some("s1"), "");
        c.messages = vec![
            msg("user", "one", Some("u1")),
            msg("assistant", "1", Some("a1")),
            msg("user", "two", Some("u2")),
            msg("assistant", "2", Some("a2")),
        ];
        save(dir, &c).unwrap();

        // Claude: resume up to the reply and fork; no process runs, so no files came back.
        let r = revert(&store, dir, &c.id, None, 1).await.unwrap();
        assert_eq!(r.chat.messages.len(), 2);
        assert_eq!(
            (r.chat.session.as_deref(), r.chat.resume_at.as_deref()),
            (Some("s1"), Some("a1"))
        );
        assert_eq!(r.files_restored, Some(false));
        assert_eq!(get(dir, &c.id).unwrap(), r.chat);
        assert!(
            revert(&store, dir, &c.id, None, 0).await.is_err(),
            "a user message"
        );

        // A fork is a new chat continuing from the reply; the original is unchanged. Full access
        // was confirmed for the original only: the fork asks first.
        let mut full = c.clone();
        full.runtime_mode = RuntimeMode::FullAccess;
        save(dir, &full).unwrap();
        let f = fork(&store, dir, &c.id, None, 1).await.unwrap();
        assert_eq!(f.runtime_mode, RuntimeMode::ApprovalRequired);
        assert_eq!(
            get(dir, &c.id).unwrap().runtime_mode,
            RuntimeMode::FullAccess
        );
        save(dir, &c).unwrap();
        assert_ne!(f.id, c.id);
        assert_eq!((f.messages.len(), f.resume_at.as_deref()), (2, Some("a1")));
        assert_eq!(f.title, "t (fork)");
        assert_eq!(get(dir, &c.id).unwrap().messages.len(), 4);

        // After a compaction, or without ids, the next message starts over with a recap.
        let mut compacted = c.clone();
        compacted.messages.push(Message {
            role: "assistant".into(),
            steps: vec![Step {
                kind: COMPACT_STEP.into(),
                label: "Compacted the conversation".into(),
            }],
            ..Default::default()
        });
        save(dir, &compacted).unwrap();
        let r = revert(&store, dir, &c.id, None, 1).await.unwrap();
        assert_eq!((r.chat.session, r.chat.resume_at), (None, None));

        // Codex: a message sent while a reply ran belongs to its turn.
        let mut x = chat(ProviderKind::Codex, Some("t1"), "");
        x.messages = vec![
            msg("user", "count", None),
            msg("assistant", "1 2", Some("u3")),
            msg("user", "stop", Some("u3")),
            msg("assistant", "STEERED", Some("u3")),
        ];
        save(dir, &x).unwrap();
        let e = revert(&store, dir, &x.id, None, 1).await.unwrap_err();
        assert!(e.to_string().contains("end of that reply"), "{e}");
        // The last reply: nothing later to drop, so Codex is not asked.
        assert_eq!(
            revert(&store, dir, &x.id, None, 3)
                .await
                .unwrap()
                .chat
                .messages
                .len(),
            4
        );

        // A later reply without its id (a failed turn): Codex cannot be cut there, so the
        // thread is dropped for a recap instead of keeping what came after.
        let mut y = chat(ProviderKind::Codex, Some("t2"), "");
        y.messages = vec![
            msg("user", "one", None),
            msg("assistant", "1", Some("v1")),
            msg("user", "two", None),
            msg("assistant", "failed", None),
            msg("user", "three", None),
            msg("assistant", "3", Some("v3")),
        ];
        save(dir, &y).unwrap();
        let f = fork(&store, dir, &y.id, None, 1).await.unwrap();
        assert_eq!((f.messages.len(), f.session), (2, None));
        let r = revert(&store, dir, &y.id, None, 1).await.unwrap();
        assert_eq!((r.chat.messages.len(), r.chat.session), (2, None));

        // Claude: without the later message's id its file checkpoint is unknown.
        let mut z = chat(ProviderKind::ClaudeCode, Some("s2"), "");
        z.messages = vec![
            msg("user", "one", Some("w1")),
            msg("assistant", "1", Some("b1")),
            msg("user", "two", None),
            msg("assistant", "2", Some("b2")),
        ];
        save(dir, &z).unwrap();
        let r = revert(&store, dir, &z.id, None, 1).await.unwrap();
        assert_eq!(r.files_restored, Some(false));
        assert_eq!(r.chat.resume_at.as_deref(), Some("b1"));
    }

    #[tokio::test]
    async fn rename_and_steer_check_their_input() {
        let data = tempfile::tempdir().unwrap();
        let c = chat(ProviderKind::ClaudeCode, None, "");
        save(data.path(), &c).unwrap();
        let r = rename(data.path(), &c.id, None, "  Budget review ")
            .await
            .unwrap();
        assert_eq!(get(data.path(), &c.id).unwrap().title, "Budget review");
        assert_eq!(r.title, "Budget review");
        assert!(
            rename(data.path(), &c.id, None, "two\nlines")
                .await
                .is_err()
        );
        assert!(rename(data.path(), &c.id, None, "  ").await.is_err());
        assert_eq!(
            steer(&c.id, "more").await.unwrap_err().code(),
            Error::NotRunning.code()
        );
        assert!(steer(&c.id, " ").await.is_err());
    }

    #[test]
    fn switching_account_restarts_the_session_with_a_recap() {
        let data = tempfile::tempdir().unwrap();
        let mut c = create(
            data.path(),
            &data.path().join("files"),
            ProviderKind::ClaudeCode,
            None,
            "opus",
            None,
        )
        .unwrap();
        c.session = Some("s1".into());
        c.messages = vec![
            Message {
                role: "user".into(),
                text: "Budget?".into(),
                ..Default::default()
            },
            Message {
                role: "assistant".into(),
                text: "120.".into(),
                ..Default::default()
            },
        ];
        save(data.path(), &c).unwrap();
        let same = set_target(data.path(), &c.id, ProviderKind::ClaudeCode, None).unwrap();
        assert_eq!(same.session.as_deref(), Some("s1"));
        let moved = set_target(
            data.path(),
            &c.id,
            ProviderKind::ClaudeCode,
            Some("a2".into()),
        )
        .unwrap();
        assert_eq!((moved.session, moved.model.as_str()), (None, "opus"));
        let codex = set_target(data.path(), &c.id, ProviderKind::Codex, None).unwrap();
        assert_eq!(codex.model, "");
        let r = recap(&codex.messages).unwrap();
        assert!(r.contains("User: Budget?\n\nAssistant: 120."));
        assert!(recap(&[]).is_none());
    }

    #[test]
    fn project_memory_is_the_folders_instructions_file() {
        let data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let folder_s = folder.path().to_str().unwrap();
        let c = create(
            data.path(),
            &data.path().join("files"),
            ProviderKind::ClaudeCode,
            None,
            "",
            Some(folder_s),
        )
        .unwrap();
        let read = get_memory(data.path(), &c.id).unwrap();
        assert_eq!(read.content, "");
        set_memory(data.path(), &c.id, &read, "Use metric units.").unwrap();
        // Text read before that save is stale now, and would overwrite it.
        let stale = set_memory(data.path(), &c.id, &read, "Use imperial units.").unwrap_err();
        assert!(matches!(stale, Error::Conflict(_)), "{stale:?}");
        let canon = folder.path().canonicalize().unwrap();
        assert_eq!(
            std::fs::read_to_string(canon.join("CLAUDE.md")).unwrap(),
            "Use metric units."
        );
        let x = create(
            data.path(),
            &data.path().join("files"),
            ProviderKind::Codex,
            None,
            "",
            Some(folder_s),
        )
        .unwrap();
        // CLAUDE.md as read for the Claude chat never lands in the Codex chat's AGENTS.md.
        let claude = get_memory(data.path(), &c.id).unwrap();
        let other = set_memory(data.path(), &x.id, &claude, "codex").unwrap_err();
        assert!(matches!(other, Error::Conflict(_)), "{other:?}");
        assert!(!canon.join("AGENTS.md").exists());
        set_memory(
            data.path(),
            &x.id,
            &get_memory(data.path(), &x.id).unwrap(),
            "codex",
        )
        .unwrap();
        assert!(canon.join("AGENTS.md").is_file());
        assert!(set_memory(data.path(), &c.id, &claude, &"x".repeat(300 * 1024)).is_err());
        #[cfg(unix)]
        {
            std::fs::remove_file(canon.join("CLAUDE.md")).unwrap();
            std::os::unix::fs::symlink("/etc/hostname", canon.join("CLAUDE.md")).unwrap();
            assert!(set_memory(data.path(), &c.id, &claude, "x").is_err());
        }
    }

    #[test]
    fn attachments_are_copied_without_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("report.pdf");
        std::fs::write(&src, "x").unwrap();
        let target = dir.path().join("att");
        let src = src.to_string_lossy().into_owned();
        let got = copy_attachments(&target, &[src.clone(), src.clone()]).unwrap();
        let names: Vec<_> = got
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["report.pdf", "report (2).pdf"]);
        assert!(copy_attachments(&target, &["relative.txt".into()]).is_err());
        assert!(copy_attachments(&target, &[dir.path().to_string_lossy().into_owned()]).is_err());
    }

    #[test]
    fn chats_are_saved_listed_and_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let files = dir.path().join("files");
        let c = create(dir.path(), &files, ProviderKind::Codex, None, "", None).unwrap();
        assert!(Path::new(&c.folder).is_dir());
        assert_eq!(get(dir.path(), &c.id).unwrap(), c);
        assert_eq!(list(dir.path())[0].id, c.id);
        assert!(get(dir.path(), "../x").is_err());
        // Another spelling of the same id is refused (the same file on macOS and Windows).
        for other in [
            c.id.to_uppercase(),
            format!("{{{}}}", c.id),
            c.id.replace('-', ""),
        ] {
            assert_eq!(get(dir.path(), &other).unwrap_err().code(), "INVALID_INPUT");
        }
        // Saves leave no temporary files behind.
        save(dir.path(), &c).unwrap();
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            2,
            "files/ and the chat"
        );
        assert!(
            create(
                dir.path(),
                &files,
                ProviderKind::Codex,
                None,
                "",
                Some("relative")
            )
            .is_err()
        );
        assert_eq!(
            title_from("\n  Plan my trip to Bali\nmore"),
            "Plan my trip to Bali"
        );
        delete(dir.path(), &c.id).unwrap();
        assert!(list(dir.path()).is_empty());
    }

    #[tokio::test]
    async fn send_refuses_a_vanished_cli_before_storing_the_message() {
        let data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let store = Store::open(&data.path().join("db")).await.unwrap();
        // The confirmed CLI was removed, e.g. an old version deleted by the CLI's own updater.
        store
            .upsert_profile(
                ProviderKind::ClaudeCode,
                "Claude Code",
                "/nonexistent/claude",
                "fp",
            )
            .await
            .unwrap();
        let c = create(
            data.path(),
            &data.path().join("files"),
            ProviderKind::ClaudeCode,
            None,
            "",
            folder.path().to_str(),
        )
        .unwrap();
        let e = send(
            &store,
            data.path(),
            &c.id,
            None,
            "hi",
            &[],
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(e, Error::ExecutableUntrusted(_)), "{e:?}");
        assert!(get(data.path(), &c.id).unwrap().messages.is_empty());
    }

    #[test]
    fn a_new_chat_comes_with_its_settings_or_not_at_all() {
        let data = tempfile::tempdir().unwrap();
        let files = data.path().join("files");
        let c = create_with(
            data.path(),
            &files,
            ProviderKind::ClaudeCode,
            None,
            "",
            None,
            "high",
            true,
        )
        .unwrap();
        assert_eq!((c.effort.as_str(), c.mcp_off), ("high", true));
        assert_eq!(get(data.path(), &c.id).unwrap(), c);
        // An effort the CLI would refuse: no chat is left.
        let bad = create_with(
            data.path(),
            &files,
            ProviderKind::ClaudeCode,
            None,
            "",
            None,
            "--x",
            false,
        );
        assert!(bad.is_err());
        assert_eq!(list(data.path()).len(), 1);
    }

    #[test]
    fn finds_files_for_mentions() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("src/deep")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/x")).unwrap();
        std::fs::create_dir_all(root.join("Target/x")).unwrap();
        std::fs::write(root.join("App.tsx"), "").unwrap();
        std::fs::write(root.join("src/deep/app.rs"), "").unwrap();
        std::fs::write(root.join("node_modules/x/app.js"), "").unwrap();
        std::fs::write(root.join("Target/x/app.o"), "").unwrap();
        let folder = root.to_str().unwrap();
        assert_eq!(
            find_files(folder, "APP").unwrap(),
            ["App.tsx", "src/deep/app.rs"],
            "shallow first, any case, skipped folders left out"
        );
        assert_eq!(find_files(folder, "").unwrap().len(), 2);
        assert_eq!(
            find_files(folder, "src\\deep").unwrap(),
            ["src/deep/app.rs"]
        );
        assert!(find_files("relative", "a").is_err());
        assert!(find_files(folder, &"a".repeat(201)).is_err());
    }

    #[test]
    fn skill_mentions_are_dollar_words() {
        assert_eq!(
            skill_mentions("$tdd then $pdf, $tdd and $ $5 cost$x $a/b"),
            ["tdd", "pdf", "5"]
        );
        // Every word is a candidate; which are Skills is known only against the installed ones.
        assert_eq!(
            skill_mentions("$10 $20 $30 $40 $50 $HOME $myskill").len(),
            7
        );
        assert_eq!(
            skill_mentions(r#"Use ($tdd), "$pdf" or '$docx'."#),
            ["tdd", "pdf", "docx"]
        );
        assert_eq!(
            skill_mentions("Run `echo $tdd` then\n```sh\nexport $pdf\n```\nand $docx"),
            ["docx"]
        );
    }
}
