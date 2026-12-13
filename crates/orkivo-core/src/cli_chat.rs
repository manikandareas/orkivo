//! Chats for non-developers through the provider CLI's documented non-interactive
//! mode (`claude -p --output-format stream-json`, `codex exec --json`), with the chosen account's
//! login and the conversation continued by the provider's own session id (ADR 0020). Codex runs once
//! per message; a Claude process stays up between messages (`Process`) so its MCP servers do too.
//!
//! Claude runs with `--permission-mode acceptEdits` and Bash disabled: it can read and edit files
//! in the chat folder, search the web and use the account's MCP servers, but not run commands.
//! Codex runs with `--sandbox workspace-write`. Each chat is a JSON file in Orkivo's data folder.

use crate::chat_permission;
use crate::inventory::cli_command;
use crate::provider::ProviderKind;
use crate::storage::{Store, validate_dir};
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::{JoinHandle, JoinSet};
pub use tokio_util::sync::CancellationToken;

static HELPER: OnceLock<String> = OnceLock::new();
static PENDING: std::sync::LazyLock<
    Mutex<HashMap<String, oneshot::Sender<chat_permission::Reply>>>,
> = std::sync::LazyLock::new(Default::default);

pub const MAX_PROMPT: usize = 100 * 1024;
const MAX_LINE: usize = 4 * 1024 * 1024;
const MAX_REPLY: usize = 2 * 1024 * 1024;
const MAX_STEPS: usize = 200;
const TURN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const TITLE_CHARS: usize = 60;
/// How long a Claude process waits for the chat's next message, and how many may wait at once.
const IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MAX_IDLE: usize = 3;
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
    /// Claude only: skip the account's MCP servers, which delay a new process's first reply.
    #[serde(default)]
    pub mcp_off: bool,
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

/// What one line of CLI output means.
#[derive(Debug, PartialEq)]
enum Parsed {
    Session(String),
    /// Claude Code is ready; the MCP servers that are not connected.
    Ready(Vec<String>),
    /// A request to the API failed and is tried again.
    Retry(String),
    Text(String),
    /// A new text block starts (e.g. after a tool call); separates it from the text before.
    Break,
    Step(Step),
    /// Final reply text when no text was streamed.
    Final(String),
    Failed(String),
    /// A plan limit Claude reported (`rate_limit_event`), for the Overview usage.
    Limit(crate::usage::UsageLimit),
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

fn check_id(id: &str) -> Result<&str> {
    uuid::Uuid::parse_str(id)
        .map(|_| id)
        .map_err(|_| Error::InvalidInput("invalid chat id".into()))
}

/// A model alias or id the CLI gets as one argument.
fn check_model(model: &str) -> Result<&str> {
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
    let tmp = dir.join(format!("{}.json.tmp", chat.id));
    std::fs::write(
        &tmp,
        serde_json::to_vec(chat).map_err(|e| Error::Io(e.to_string()))?,
    )?;
    std::fs::rename(tmp, chat_path(dir, &chat.id))?;
    Ok(())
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
#[derive(Debug, Serialize)]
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
    let content = match std::fs::metadata(&path) {
        Ok(m) if m.len() > MAX_MEMORY => {
            return Err(Error::InvalidInput(
                "The file is larger than 256 KB.".into(),
            ));
        }
        Ok(_) => std::fs::read_to_string(&path)?,
        Err(_) => String::new(),
    };
    Ok(ProjectMemory {
        file: path.to_string_lossy().into_owned(),
        content,
    })
}

/// Writes the instructions file (created if missing); other files are untouched.
pub fn set_memory(dir: &Path, id: &str, content: &str) -> Result<ProjectMemory> {
    if content.len() as u64 > MAX_MEMORY {
        return Err(Error::InvalidInput("Keep it under 256 KB.".into()));
    }
    let path = memory_path(&get(dir, id)?)?;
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
        chat.provider = provider;
        chat.account_id = account_id;
        chat.session = None;
        save(dir, &chat)?;
    }
    Ok(chat)
}

const MAX_RECAP: usize = 24 * 1024;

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

/// `\\?\C:\x` as `C:\x`. Windows canonical paths carry that prefix, and cmd.exe (which runs a `.cmd`
/// CLI) refuses it as the current folder and silently works in `C:\Windows` instead.
fn plain_dir(path: &str) -> &str {
    match path.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => rest,
        _ => path,
    }
}

/// Chats saved before `plain_dir` existed: fix the folder. Claude finds a session by the folder it
/// ran in, which changes here, so the next message starts a new one with a recap.
fn fix_folder(chat: &mut Chat) {
    let plain = plain_dir(&chat.folder);
    if plain != chat.folder {
        chat.folder = plain.to_owned();
        if chat.provider == ProviderKind::ClaudeCode {
            chat.session = None;
        }
    }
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
        folder: plain_dir(&folder.to_string_lossy()).to_owned(),
        title: "New chat".into(),
        session: None,
        mcp_off: false,
        updated_at: now_ms(),
        messages: vec![],
    };
    save(dir, &chat)?;
    Ok(chat)
}

/// Tells Claude that Orkivo draws charts (Markdown.tsx renders ```chart blocks with Chart.js).
/// One line: Windows refuses line breaks in arguments to a `.cmd` CLI ("batch file arguments are invalid").
pub const CHART_HINT: &str = "Orkivo renders charts. Whenever you show numbers as a chart or graph, do not draw it with ASCII or Unicode blocks; write a fenced code block whose language is `chart` (the opening fence ```chart on its own line) and whose body is a plain JSON Chart.js config such as {\"type\": \"bar\", \"data\": {\"labels\": [\"A\", \"B\"], \"datasets\": [{\"label\": \"Count\", \"data\": [3, 5]}]}}, then a closing ``` line. Types: bar, line, pie, doughnut, polarArea, radar, scatter, bubble. JSON only (no functions or comments); colours and options are optional; at most 5000 data points.";

/// CLI arguments for the chat; the prompt itself goes to stdin. `extra_dir` is another folder
/// the AI may read (the chat's attachments when it works in a folder the user chose).
/// `permission` is the approval helper's `--mcp-config`: with it every action, Bash included, is
/// asked in the chat; without it Claude may edit files unasked and Bash is disabled.
pub fn args(chat: &Chat, extra_dir: Option<&str>, permission: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = match chat.provider {
        ProviderKind::ClaudeCode => [
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--include-partial-messages",
            "--append-system-prompt",
            CHART_HINT,
        ]
        .map(str::to_owned)
        .into_iter()
        .chain(match permission {
            Some(config) => vec![
                "--permission-mode".into(),
                "default".into(),
                "--mcp-config".into(),
                config.into(),
                "--permission-prompt-tool".into(),
                chat_permission::TOOL.into(),
            ],
            // Without the helper nobody could approve a command, so Bash stays off.
            None => vec![
                "--permission-mode".into(),
                "acceptEdits".into(),
                "--disallowedTools".into(),
                "Bash".into(),
            ],
        })
        .collect(),
        ProviderKind::Codex => [
            "exec",
            "--json",
            "--skip-git-repo-check",
            "--sandbox",
            "workspace-write",
            "-C",
            &chat.folder,
        ]
        .map(str::to_owned)
        .to_vec(),
    };
    if chat.mcp_off && chat.provider == ProviderKind::ClaudeCode {
        // Keeps only `--mcp-config`, i.e. the approval helper.
        a.push("--strict-mcp-config".into());
    }
    if !chat.model.is_empty() {
        a.extend(["--model".into(), chat.model.clone()]);
    }
    if let Some(d) = extra_dir {
        a.extend(["--add-dir".into(), d.into()]);
    }
    match (chat.provider, &chat.session) {
        (ProviderKind::ClaudeCode, Some(s)) => a.extend(["--resume".into(), s.clone()]),
        (ProviderKind::Codex, Some(s)) => a.extend(["resume".into(), s.clone(), "-".into()]),
        (ProviderKind::Codex, None) => a.push("-".into()),
        _ => {}
    }
    a
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn step(kind: &str, label: impl Into<String>) -> Parsed {
    let label: String = label.into().chars().take(200).collect();
    Parsed::Step(Step {
        kind: kind.into(),
        label,
    })
}

/// Plain-language description of a Claude Code tool call.
fn claude_tool(name: &str, input: &Value) -> Parsed {
    let s = |k: &str| input.get(k).and_then(Value::as_str).unwrap_or_default();
    match name {
        "Read" => step("read", format!("Read {}", file_name(s("file_path")))),
        "Write" => step("edit", format!("Wrote {}", file_name(s("file_path")))),
        "Edit" | "MultiEdit" | "NotebookEdit" => step(
            "edit",
            format!(
                "Edited {}",
                file_name(if s("file_path").is_empty() {
                    s("notebook_path")
                } else {
                    s("file_path")
                })
            ),
        ),
        "Glob" | "Grep" | "LS" => step(
            "search",
            format!("Searched files for {}", s("pattern"))
                .trim()
                .to_owned(),
        ),
        "WebSearch" => step("web", format!("Searched the web: {}", s("query"))),
        "WebFetch" => step("web", format!("Opened {}", s("url"))),
        "Bash" => step("command", format!("Ran {}", s("command"))),
        other => match other.strip_prefix("mcp__") {
            Some(rest) => {
                let (server, tool) = rest.split_once("__").unwrap_or((rest, ""));
                step("tool", format!("Used {tool} ({server})"))
            }
            None => step("tool", format!("Used {other}")),
        },
    }
}

fn parse_claude(v: &Value) -> Vec<Parsed> {
    let str_at = |p: &str| v.pointer(p).and_then(Value::as_str);
    match str_at("/type") {
        Some("system") if str_at("/subtype") == Some("init") => {
            let off = v
                .get("mcp_servers")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|s| s.get("status").and_then(Value::as_str) != Some("connected"))
                .filter_map(|s| s.get("name").and_then(Value::as_str))
                .take(20)
                .map(|n| n.chars().take(100).collect())
                .collect();
            str_at("/session_id")
                .map(|s| Parsed::Session(s.into()))
                .into_iter()
                .chain([Parsed::Ready(off)])
                .collect()
        }
        Some("system") if str_at("/subtype") == Some("api_retry") => {
            let error = str_at("/error").unwrap_or("connection failed");
            let status = v.get("error_status").and_then(Value::as_u64);
            let reason = status.map_or(error.to_owned(), |s| format!("{error}, {s}"));
            vec![Parsed::Retry(reason.chars().take(200).collect())]
        }
        Some("stream_event")
            if str_at("/event/type") == Some("content_block_start")
                && str_at("/event/content_block/type") == Some("text") =>
        {
            vec![Parsed::Break]
        }
        Some("stream_event")
            if str_at("/event/type") == Some("content_block_delta")
                && str_at("/event/delta/type") == Some("text_delta") =>
        {
            str_at("/event/delta/text")
                .map(|t| vec![Parsed::Text(t.into())])
                .unwrap_or_default()
        }
        // Only the main conversation: a subagent's own tool calls are left out.
        Some("assistant") if v.get("parent_tool_use_id").is_none_or(Value::is_null) => v
            .pointer("/message/content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_use"))
            .map(|b| {
                claude_tool(
                    b.get("name").and_then(Value::as_str).unwrap_or("tool"),
                    b.get("input").unwrap_or(&Value::Null),
                )
            })
            .collect(),
        Some("rate_limit_event") => {
            let info = |k: &str| v.pointer(&format!("/rate_limit_info/{k}"));
            let minutes = match info("rateLimitType").and_then(Value::as_str) {
                Some("five_hour") => 300,
                Some("seven_day") => 10080,
                _ => return vec![],
            };
            // `utilization` is a 0–1 fraction.
            match info("utilization").and_then(Value::as_f64) {
                Some(u) if (0.0..=1.0).contains(&u) => {
                    vec![Parsed::Limit(crate::usage::UsageLimit {
                        used_percent: u * 100.0,
                        window_duration_mins: Some(minutes),
                        resets_at: info("resetsAt").and_then(Value::as_u64),
                    })]
                }
                _ => vec![],
            }
        }
        Some("result") => {
            let mut out: Vec<Parsed> = str_at("/session_id")
                .map(|s| Parsed::Session(s.into()))
                .into_iter()
                .collect();
            let failed = v.get("is_error").and_then(Value::as_bool) == Some(true)
                || str_at("/subtype").is_some_and(|s| s != "success");
            if failed {
                let why = str_at("/result").map(str::to_owned).unwrap_or_else(|| {
                    v.get("errors")
                        .and_then(Value::as_array)
                        .map(|e| {
                            e.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join("; ")
                        })
                        .unwrap_or_else(|| "The reply failed.".into())
                });
                out.push(Parsed::Failed(why));
            } else if let Some(text) = str_at("/result") {
                out.push(Parsed::Final(text.into()));
            }
            out
        }
        _ => vec![],
    }
}

fn parse_codex(v: &Value) -> Vec<Parsed> {
    let str_at = |p: &str| v.pointer(p).and_then(Value::as_str);
    match str_at("/type") {
        Some("thread.started") => str_at("/thread_id")
            .map(|s| vec![Parsed::Session(s.into())])
            .unwrap_or_default(),
        Some("item.completed") if str_at("/item/type") == Some("agent_message") => {
            str_at("/item/text")
                .map(|t| vec![Parsed::Text(format!("{t}\n\n"))])
                .unwrap_or_default()
        }
        Some("item.started") => match str_at("/item/type") {
            Some("command_execution") => vec![step(
                "command",
                format!("Ran {}", str_at("/item/command").unwrap_or_default()),
            )],
            Some("web_search") => vec![step(
                "web",
                format!(
                    "Searched the web: {}",
                    str_at("/item/query").unwrap_or_default()
                ),
            )],
            Some("mcp_tool_call") => vec![step(
                "tool",
                format!(
                    "Used {} ({})",
                    str_at("/item/tool").unwrap_or_default(),
                    str_at("/item/server").unwrap_or_default()
                ),
            )],
            _ => vec![],
        },
        Some("item.completed") if str_at("/item/type") == Some("file_change") => v
            .pointer("/item/changes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|c| c.get("path").and_then(Value::as_str))
            .map(|p| step("edit", format!("Edited {}", file_name(p))))
            .collect(),
        Some("turn.failed") => vec![Parsed::Failed(
            str_at("/error/message")
                .unwrap_or("The reply failed.")
                .into(),
        )],
        Some("error") => vec![Parsed::Failed(
            str_at("/message").unwrap_or("The reply failed.").into(),
        )],
        _ => vec![],
    }
}

fn parse(kind: ProviderKind, line: &str) -> Vec<Parsed> {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return vec![];
    };
    match kind {
        ProviderKind::ClaudeCode => parse_claude(&v),
        ProviderKind::Codex => parse_codex(&v),
    }
}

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
    if chat.session.is_none()
        && let Some(r) = recap(&chat.messages)
    {
        prompt.insert_str(0, &r);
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
        &prompt,
        extra.as_deref(),
        cancel,
        &mut reply,
        &mut emit,
    )
    .await;
    if let Err(e) = outcome {
        reply.error = Some(e.to_string());
    }
    chat.messages.push(reply);
    chat.updated_at = now_ms();
    save(dir, &chat)?;
    Ok(chat)
}

type PermissionRequest = (String, Value, oneshot::Sender<chat_permission::Reply>);

/// A running provider CLI. Fields drop in order: closing stdin first lets the CLI (and, behind a
/// Windows `.cmd`, the real process `child` is not) end by itself.
struct Process {
    stdin: Option<tokio::process::ChildStdin>,
    child: tokio::process::Child,
    lines: mpsc::Receiver<String>,
    permissions: mpsc::Receiver<PermissionRequest>,
    errors: JoinHandle<String>,
    /// Output reader and approval listener; aborted on drop.
    _tasks: JoinSet<()>,
    /// `context_key` it was started with.
    key: u64,
}

/// A Claude process waiting for its chat's next message.
struct Idle {
    process: Process,
    session: Option<String>,
    /// Order of parking: finds the oldest, and tells an expiry timer whether it is still its process.
    turn: u64,
}

static IDLE: std::sync::LazyLock<Mutex<HashMap<String, Idle>>> =
    std::sync::LazyLock::new(Default::default);

impl Process {
    async fn start(
        mut cmd: tokio::process::Command,
        chat: &Chat,
        extra_dir: Option<&str>,
        key: u64,
    ) -> Result<Process> {
        // Claude asks the user through Orkivo's approval helper when it is available.
        let (perm_tx, permissions) = mpsc::channel(8);
        let mut tasks = JoinSet::new();
        let mut permission = None;
        if chat.provider == ProviderKind::ClaudeCode
            && let Some(exe) = HELPER.get()
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?.to_string();
            let token = uuid::Uuid::new_v4().to_string();
            permission = Some(chat_permission::mcp_config(exe, &addr, &token));
            tasks.spawn(serve_permissions(listener, token, perm_tx));
        }
        cmd.args(args(chat, extra_dir, permission.as_deref()))
            .current_dir(&chat.folder)
            // A task outliving its reply would start turns nobody asked for while the process waits.
            .env("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|e| Error::Io(format!("cannot run {}: {e}", chat.provider.executable())))?;
        let mut stderr = child.stderr.take().expect("piped stderr");
        let errors = tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = (&mut stderr).take(64 * 1024).read_to_end(&mut buf).await;
            // Drain the rest so the CLI never blocks on a full pipe.
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
            String::from_utf8_lossy(&buf).into_owned()
        });
        // Lines arrive over a channel so waiting for them can be combined with approval requests.
        let (line_tx, lines) = mpsc::channel::<String>(64);
        let mut stdout = BufReader::new(child.stdout.take().expect("piped stdout"));
        tasks.spawn(async move {
            let mut line = String::new();
            loop {
                line.clear();
                match (&mut stdout)
                    .take(MAX_LINE as u64)
                    .read_line(&mut line)
                    .await
                {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if line_tx.send(line.clone()).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Ok(Process {
            stdin: child.stdin.take(),
            child,
            lines,
            permissions,
            errors,
            _tasks: tasks,
            key,
        })
    }

    /// Still running, and silent since its last reply (leftover output would be read as the next one).
    fn is_ready(&mut self) -> bool {
        loop {
            match self.lines.try_recv() {
                Ok(line) if parse(ProviderKind::ClaudeCode, &line).is_empty() => {}
                Ok(_) | Err(mpsc::error::TryRecvError::Disconnected) => return false,
                Err(mpsc::error::TryRecvError::Empty) => break,
            }
        }
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Lets the CLI end by itself (stopping its MCP servers); killed after 5 seconds.
    async fn close(mut self) {
        drop(self.stdin.take());
        let _ = tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await;
    }
}

/// Everything a running Claude read at start. A change (another model, account or MCP server, an
/// edited CLAUDE.md, a new sign-in) gives another key, so the next message starts a new process.
fn context_key(program: &Path, chat: &Chat, home: Option<&str>, extra_dir: Option<&str>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    let plain = Chat {
        session: None,
        messages: vec![],
        ..chat.clone()
    };
    (args(&plain, extra_dir, None), &chat.folder, home).hash(&mut h);
    let folder = Path::new(&chat.folder);
    let mut files = vec![program.to_owned()];
    files.extend(
        [
            "CLAUDE.md",
            "CLAUDE.local.md",
            ".mcp.json",
            ".claude/settings.json",
            ".claude/settings.local.json",
        ]
        .map(|f| folder.join(f)),
    );
    if let Ok(dir) = crate::inventory::home(chat.provider, home) {
        files.extend(["CLAUDE.md", "settings.json", ".credentials.json"].map(|f| dir.join(f)));
    }
    for f in files {
        let stamp: Option<(u64, Option<SystemTime>)> = std::fs::metadata(&f)
            .ok()
            .map(|m| (m.len(), m.modified().ok()));
        (f, stamp).hash(&mut h);
    }
    // Claude rewrites `.claude.json` all the time; only its MCP servers matter here.
    if let Some(v) = crate::mcp_servers::claude_json(home)
        .ok()
        .and_then(|f| std::fs::read(f).ok())
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    {
        for servers in [
            v.get("mcpServers"),
            v.get("projects")
                .and_then(|p| p.get(&chat.folder))
                .and_then(|p| p.get("mcpServers")),
        ] {
            servers.map(Value::to_string).hash(&mut h);
        }
    }
    h.finish()
}

/// The chat's waiting process, when it still fits. One that does not is closed.
fn take_idle(chat: &Chat, key: u64) -> Option<Process> {
    let mut idle = IDLE.lock().unwrap().remove(&chat.id)?;
    if idle.process.key == key && idle.session == chat.session && idle.process.is_ready() {
        return Some(idle.process);
    }
    tokio::spawn(idle.process.close());
    None
}

/// Keeps the process for the chat's next message, for at most `IDLE_TIMEOUT`.
fn park(chat: &Chat, process: Process) {
    static TURN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let turn = TURN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let oldest = {
        let mut all = IDLE.lock().unwrap();
        all.insert(
            chat.id.clone(),
            Idle {
                process,
                session: chat.session.clone(),
                turn,
            },
        );
        let oldest = all
            .iter()
            .min_by_key(|(_, i)| i.turn)
            .map(|(k, _)| k.clone());
        (all.len() > MAX_IDLE)
            .then(|| all.remove(&oldest?))
            .flatten()
    };
    if let Some(i) = oldest {
        tokio::spawn(i.process.close());
    }
    let id = chat.id.clone();
    tokio::spawn(async move {
        tokio::time::sleep(IDLE_TIMEOUT).await;
        let expired = {
            let mut all = IDLE.lock().unwrap();
            (all.get(&id).map(|i| i.turn) == Some(turn))
                .then(|| all.remove(&id))
                .flatten()
        };
        if let Some(i) = expired {
            i.process.close().await;
        }
    });
}

/// Ends waiting Claude processes: one chat's, or all (`None`).
pub fn close_idle(id: Option<&str>) {
    let mut all = IDLE.lock().unwrap();
    match id {
        Some(id) => drop(all.remove(id)),
        None => all.clear(),
    }
}

/// One message as the CLI reads it on stdin: a JSON line for Claude, plain text for Codex.
fn input(provider: ProviderKind, text: &str) -> String {
    match provider {
        ProviderKind::ClaudeCode => {
            let message =
                serde_json::json!({"type": "user", "message": {"role": "user", "content": text}});
            format!("{message}\n")
        }
        ProviderKind::Codex => text.to_owned(),
    }
}

/// Claude's last line for a message; the process then waits for the next one.
fn ends_turn(line: &str) -> bool {
    line.contains("\"result\"")
        && serde_json::from_str::<Value>(line).is_ok_and(|v| v["type"] == "result")
}

#[allow(clippy::too_many_arguments)] // one turn's inputs; grouping them adds nothing.
async fn run(
    store: &Store,
    chat: &mut Chat,
    home: Option<&str>,
    text: &str,
    extra_dir: Option<&str>,
    cancel: &CancellationToken,
    reply: &mut Message,
    emit: &mut impl FnMut(ChatEvent),
) -> Result<()> {
    let claude = chat.provider == ProviderKind::ClaudeCode;
    let started = Instant::now();
    if claude {
        emit(ChatEvent::Waiting {
            text: Some("Starting Claude Code".into()),
        });
    }
    let cmd = cli_command(store, chat.provider, home).await?;
    let key = context_key(Path::new(cmd.as_std().get_program()), chat, home, extra_dir);
    let mut process = match take_idle(chat, key) {
        Some(p) => p,
        None => Process::start(cmd, chat, extra_dir, key).await?,
    };
    let mut stdin = process.stdin.take().expect("piped stdin");
    let prompt = input(chat.provider, text);
    // Written concurrently so a CLI that streams before reading all input cannot deadlock.
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(prompt.as_bytes()).await;
        let _ = stdin.flush().await;
        // Codex starts when its input ends; Claude's stays open for the next message.
        claude.then_some(stdin)
    });
    let (mut failed, mut final_text) = (None, None);
    let mut limits = Vec::new();
    let mut waiting: Vec<String> = Vec::new();
    let mut answered = false;
    // `None`: the reply is complete and the process still runs.
    let read = async {
        loop {
            tokio::select! {
                line = process.lines.recv() => {
                    let Some(line) = line else { break };
                    for p in parse(chat.provider, &line) {
                        if matches!(p, Parsed::Text(_) | Parsed::Step(_) | Parsed::Final(_) | Parsed::Failed(_))
                            && !answered
                            && let Some(w) = &mut reply.wait
                        {
                            answered = true;
                            w.model_ms = (started.elapsed().as_millis() as u64).saturating_sub(w.start_ms);
                            emit(ChatEvent::Waiting { text: None });
                        }
                        match p {
                            Parsed::Session(s) => chat.session = Some(s),
                            Parsed::Ready(mcp) if reply.wait.is_none() => {
                                reply.wait = Some(Wait {
                                    start_ms: started.elapsed().as_millis() as u64,
                                    mcp,
                                    ..Default::default()
                                });
                                emit(ChatEvent::Waiting { text: None });
                            }
                            Parsed::Retry(reason) => {
                                if let Some(w) = &mut reply.wait {
                                    w.retries += 1;
                                    emit(ChatEvent::Waiting {
                                        text: Some(format!("Claude is trying again ({reason})")),
                                    });
                                    w.reason = Some(reason);
                                }
                            }
                            Parsed::Text(t) if reply.text.len() < MAX_REPLY => {
                                reply.text.push_str(&t);
                                emit(ChatEvent::Text { text: t });
                            }
                            Parsed::Break if !reply.text.is_empty() && !reply.text.ends_with("\n\n") => {
                                let gap = if reply.text.ends_with('\n') { "\n" } else { "\n\n" };
                                reply.text.push_str(gap);
                                emit(ChatEvent::Text { text: gap.into() });
                            }
                            Parsed::Step(s) if reply.steps.len() < MAX_STEPS => {
                                reply.steps.push(s.clone());
                                emit(ChatEvent::Step { step: s });
                            }
                            Parsed::Final(t) => final_text = Some(t),
                            Parsed::Failed(why) => failed = Some(why),
                            Parsed::Limit(l) => limits.push(l),
                            _ => {}
                        }
                    }
                    if claude && ends_turn(&line) {
                        return Ok(None);
                    }
                }
                Some((tool, input, answer)) = process.permissions.recv() => {
                    let id = uuid::Uuid::new_v4().to_string();
                    let Parsed::Step(step) = claude_tool(&tool, &input) else { continue };
                    let detail: String = serde_json::to_string_pretty(&input)
                        .unwrap_or_default()
                        .chars()
                        .take(4000)
                        .collect();
                    let questions = (tool == "AskUserQuestion")
                        .then(|| input.get("questions").cloned())
                        .flatten();
                    PENDING.lock().unwrap().insert(id.clone(), answer);
                    waiting.push(id.clone());
                    emit(ChatEvent::Permission { id, tool, step, detail, questions });
                }
            }
        }
        process.child.wait().await.map(Some)
    };
    let outcome = tokio::select! {
        status = tokio::time::timeout(TURN_TIMEOUT, read) => Some(status),
        () = cancel.cancelled() => None,
    };
    // Unanswered requests are denied when their senders drop.
    {
        let mut pending = PENDING.lock().unwrap();
        for id in &waiting {
            pending.remove(id);
        }
    }
    let Some(status) = outcome else {
        writer.abort();
        let _ = process.child.kill().await;
        return Err(Error::Io("Stopped.".into()));
    };
    let status = match status {
        Ok(status) => status?,
        Err(_) => {
            writer.abort();
            return Err(Error::Io(
                "The reply took longer than 30 minutes and was stopped.".into(),
            ));
        }
    };
    // Default logins have no usage snapshot; a failed write must not fail the reply.
    if let Some(account) = chat.account_id.as_deref() {
        let _ = crate::usage::record_claude_limits(store, account, limits).await;
    }
    if reply.text.trim().is_empty()
        && let Some(t) = final_text
    {
        reply.text = t.chars().take(MAX_REPLY).collect();
        emit(ChatEvent::Text {
            text: reply.text.clone(),
        });
    }
    let Some(status) = status else {
        process.stdin = writer.await.ok().flatten();
        // After a failure (e.g. signed out) the next message starts clean.
        if failed.is_none() && process.stdin.is_some() {
            park(chat, process);
        } else {
            tokio::spawn(process.close());
        }
        return failed.map_or(Ok(()), |why| {
            Err(Error::Io(why.chars().take(2000).collect()))
        });
    };
    writer.abort();
    if let Some(why) = failed {
        return Err(Error::Io(why.chars().take(2000).collect()));
    }
    // Claude always ends a reply with a result, so its exit without one is a failure too.
    if (claude || !status.success()) && reply.text.trim().is_empty() {
        let stderr = process.errors.await.unwrap_or_default();
        let why: String = stderr
            .trim()
            .chars()
            .rev()
            .take(2000)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        return Err(Error::Io(if why.is_empty() {
            format!("{} exited with {status}", chat.provider.executable())
        } else {
            why
        }));
    }
    Ok(())
}

/// Accepts the approval helper's requests for one process: `{token, tool, input}` in, `allow`/`deny` out.
async fn serve_permissions(
    listener: tokio::net::TcpListener,
    token: String,
    requests: mpsc::Sender<(String, Value, oneshot::Sender<chat_permission::Reply>)>,
) {
    while let Ok((stream, _)) = listener.accept().await {
        let (token, requests) = (token.clone(), requests.clone());
        tokio::spawn(async move {
            let (read, mut write) = stream.into_split();
            let mut line = String::new();
            if BufReader::new(read)
                .take(MAX_LINE as u64)
                .read_line(&mut line)
                .await
                .is_err()
            {
                return;
            }
            let Ok(req) = serde_json::from_str::<Value>(&line) else {
                return;
            };
            let reply = if req.get("token").and_then(Value::as_str) == Some(token.as_str()) {
                let (tx, rx) = oneshot::channel();
                let tool = req
                    .get("tool")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_owned();
                let input = req.get("input").cloned().unwrap_or(Value::Null);
                if requests.send((tool, input, tx)).await.is_ok() {
                    rx.await.unwrap_or(None)
                } else {
                    None
                }
            } else {
                None
            };
            let line = match reply {
                None => "deny\n".to_owned(),
                Some(Value::Null) => "allow\n".to_owned(),
                Some(answers) => format!("allow {answers}\n"),
            };
            let _ = write.write_all(line.as_bytes()).await;
        });
    }
}

/// Answers an approval request shown in a chat. `answers` (question → answer) is for
/// `AskUserQuestion`; it is bounded so it fits the helper's answer line.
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

/// Orkivo's own executable, run in `chat_permission::MCP_ARG` helper mode.
pub fn configure_permission_helper(exe: &Path) {
    let _ = HELPER.set(exe.to_string_lossy().into_owned());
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
            mcp_off: false,
            updated_at: 0,
            messages: vec![],
        }
    }

    #[test]
    fn windows_verbatim_folders_become_plain_and_restart_claude_sessions() {
        assert_eq!(plain_dir(r"\\?\C:\Users\a"), r"C:\Users\a");
        for same in [r"C:\a", r"\\?\UNC\srv\share", "/home/a"] {
            assert_eq!(plain_dir(same), same);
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
    fn mcp_off_is_saved_and_only_changes_claude() {
        let dir = tempfile::tempdir().unwrap();
        let strict = |c: &Chat| args(c, None, Some("{}")).contains(&"--strict-mcp-config".into());
        for (provider, expected) in [
            (ProviderKind::ClaudeCode, true),
            (ProviderKind::Codex, false),
        ] {
            let c = chat(provider, None, "");
            assert!(!strict(&c));
            save(dir.path(), &c).unwrap();
            set_mcp_off(dir.path(), &c.id, true).unwrap();
            let off = get(dir.path(), &c.id).unwrap();
            assert!(off.mcp_off);
            assert_eq!(strict(&off), expected);
        }
        // Chats saved before this setting keep their servers.
        let mut old = serde_json::to_value(chat(ProviderKind::ClaudeCode, None, "")).unwrap();
        old.as_object_mut().unwrap().remove("mcpOff");
        assert!(!serde_json::from_value::<Chat>(old).unwrap().mcp_off);
    }

    #[test]
    fn args_resume_and_keep_the_prompt_off_the_command_line() {
        let claude = args(
            &chat(ProviderKind::ClaudeCode, Some("s1"), "haiku"),
            None,
            None,
        );
        assert!(
            claude
                .windows(2)
                .any(|w| w == ["--disallowedTools", "Bash"])
        );
        assert!(
            claude
                .windows(2)
                .any(|w| w == ["--permission-mode", "acceptEdits"])
        );
        assert!(claude.ends_with(&[
            "--model".into(),
            "haiku".into(),
            "--resume".into(),
            "s1".into()
        ]));
        let first = args(
            &chat(ProviderKind::Codex, None, ""),
            Some("/data/att"),
            None,
        );
        assert!(first.windows(2).any(|w| w == ["--add-dir", "/data/att"]));
        assert!(
            first
                .windows(2)
                .any(|w| w == ["--sandbox", "workspace-write"])
        );
        assert_eq!(first.last().unwrap(), "-");
        let next = args(&chat(ProviderKind::Codex, Some("t1"), ""), None, None);
        let asks = args(&chat(ProviderKind::ClaudeCode, None, ""), None, Some("{}"));
        assert!(
            asks.windows(2)
                .any(|w| w == ["--permission-prompt-tool", chat_permission::TOOL])
        );
        assert!(
            asks.windows(2)
                .any(|w| w == ["--permission-mode", "default"])
        );
        assert!(!asks.iter().any(|a| a == "--disallowedTools"));
        assert!(
            asks.windows(2)
                .any(|w| w == ["--append-system-prompt", CHART_HINT])
        );
        // A `.cmd` CLI on Windows rejects arguments with line breaks.
        assert!(asks.iter().all(|a| !a.contains(['\n', '\r'])));
        assert!(next.ends_with(&["resume".into(), "t1".into(), "-".into()]));
        assert!(check_model("--dangerous").is_err());
        assert!(check_model("claude-opus-5-5[1m]").is_ok());
    }

    #[test]
    fn claude_reports_unconnected_mcp_servers_and_retries() {
        let claude = |l: &str| parse(ProviderKind::ClaudeCode, l);
        assert_eq!(
            claude(
                r#"{"type":"system","subtype":"init","session_id":"s1","mcp_servers":[{"name":"ok","status":"connected"},{"name":"slow","status":"pending"},{"name":"bad","status":"failed"}]}"#
            ),
            [
                Parsed::Session("s1".into()),
                Parsed::Ready(vec!["slow".into(), "bad".into()])
            ]
        );
        assert_eq!(
            claude(
                r#"{"type":"system","subtype":"api_retry","attempt":1,"error_status":529,"error":"overloaded"}"#
            ),
            [Parsed::Retry("overloaded, 529".into())]
        );
        assert_eq!(
            claude(r#"{"type":"system","subtype":"api_retry","error_status":null}"#),
            [Parsed::Retry("connection failed".into())]
        );
    }

    #[test]
    fn claude_stream_json_is_parsed() {
        let lines = [
            r#"{"type":"system","subtype":"init","session_id":"s1","cwd":"/x"}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hel"}}}"#,
            r#"{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/x/notes.txt"}},{"type":"tool_use","name":"mcp__dbhub__execute_sql","input":{}}]}}"#,
            r#"{"type":"assistant","parent_tool_use_id":"t9","message":{"content":[{"type":"tool_use","name":"Read","input":{}}]}}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour","utilization":0.42,"resetsAt":1700000000}}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"overage","utilization":0.9}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"hello","session_id":"s1"}"#,
            r#"{"type":"result","subtype":"error_max_turns","is_error":true,"errors":["too many turns"],"session_id":"s1"}"#,
            "not json",
        ];
        let got: Vec<Parsed> = lines
            .iter()
            .flat_map(|l| parse(ProviderKind::ClaudeCode, l))
            .collect();
        assert_eq!(
            got,
            vec![
                Parsed::Session("s1".into()),
                Parsed::Ready(vec![]),
                Parsed::Break,
                Parsed::Text("hel".into()),
                Parsed::Step(Step {
                    kind: "read".into(),
                    label: "Read notes.txt".into()
                }),
                Parsed::Step(Step {
                    kind: "tool".into(),
                    label: "Used execute_sql (dbhub)".into()
                }),
                Parsed::Limit(crate::usage::UsageLimit {
                    used_percent: 42.0,
                    window_duration_mins: Some(300),
                    resets_at: Some(1_700_000_000),
                }),
                Parsed::Session("s1".into()),
                Parsed::Final("hello".into()),
                Parsed::Session("s1".into()),
                Parsed::Failed("too many turns".into()),
            ]
        );
    }

    #[test]
    fn codex_json_is_parsed() {
        let lines = [
            r#"{"type":"thread.started","thread_id":"t1"}"#,
            r#"{"type":"item.started","item":{"id":"i1","type":"command_execution","command":"cat notes.txt","status":"in_progress"}}"#,
            r#"{"type":"item.completed","item":{"id":"i2","type":"agent_message","text":"120"}}"#,
            r#"{"type":"item.completed","item":{"id":"i3","type":"file_change","changes":[{"path":"/x/a.md","kind":"update"}]}}"#,
            r#"{"type":"turn.failed","error":{"message":"usage limit"}}"#,
        ];
        let got: Vec<Parsed> = lines
            .iter()
            .flat_map(|l| parse(ProviderKind::Codex, l))
            .collect();
        assert_eq!(
            got,
            vec![
                Parsed::Session("t1".into()),
                Parsed::Step(Step {
                    kind: "command".into(),
                    label: "Ran cat notes.txt".into()
                }),
                Parsed::Text("120\n\n".into()),
                Parsed::Step(Step {
                    kind: "edit".into(),
                    label: "Edited a.md".into()
                }),
                Parsed::Failed("usage limit".into()),
            ]
        );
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
        assert_eq!(get_memory(data.path(), &c.id).unwrap().content, "");
        set_memory(data.path(), &c.id, "Use metric units.").unwrap();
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
        set_memory(data.path(), &x.id, "codex").unwrap();
        assert!(canon.join("AGENTS.md").is_file());
        assert!(set_memory(data.path(), &c.id, &"x".repeat(300 * 1024)).is_err());
        #[cfg(unix)]
        {
            std::fs::remove_file(canon.join("CLAUDE.md")).unwrap();
            std::os::unix::fs::symlink("/etc/hostname", canon.join("CLAUDE.md")).unwrap();
            assert!(set_memory(data.path(), &c.id, "x").is_err());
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

    /// A stand-in for Claude's stream-json mode: each reply is its process id and some flags.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_claude_process_serves_messages_until_something_changes() {
        use std::os::unix::fs::PermissionsExt;
        let data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let home = home.path().to_str();
        let bin = tempfile::tempdir().unwrap();
        std::fs::set_permissions(bin.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let exe = bin.path().join("claude");
        crate::provider::write_script(
            &exe,
            r#"#!/bin/sh
flags=
for a in "$@"; do case "$a" in --resume|--strict-mcp-config) flags="$flags $a" ;; esac; done
while read -r line; do
  case "$line" in *hang*) sleep 60 ;; esac
  echo '{"type":"system","subtype":"init","session_id":"s1"}'
  case "$line" in
    *fail*) echo '{"type":"result","subtype":"error","is_error":true,"result":"nope"}' ;;
    *) echo "{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"$$$flags\"}" ;;
  esac
done
"#,
        );
        let trusted = crate::provider::verify_executable(&exe).unwrap();
        let store = Store::open(&data.path().join("db")).await.unwrap();
        let path = trusted.path.to_str().unwrap();
        store
            .upsert_profile(
                ProviderKind::ClaudeCode,
                "Claude Code",
                path,
                &trusted.fingerprint,
            )
            .await
            .unwrap();
        let dir = data.path();
        let c = create(
            dir,
            &dir.join("files"),
            ProviderKind::ClaudeCode,
            None,
            "",
            folder.path().to_str(),
        )
        .unwrap();
        let ask = async |text: &str, cancel: &CancellationToken| {
            let chat = send(&store, dir, &c.id, home, text, &[], cancel, |_| {})
                .await
                .unwrap();
            chat.messages.last().unwrap().clone()
        };
        let go = CancellationToken::new();
        let pid = |m: &Message| m.text.split(' ').next().unwrap().to_owned();

        let first = ask("one", &go).await;
        assert!(!pid(&first).is_empty() && !first.text.contains("--resume"));
        assert_eq!(pid(&ask("two\nlines", &go).await), pid(&first));

        // Another setting or edited instructions: a new process that continues the session.
        set_mcp_off(dir, &c.id, true).unwrap();
        let off = ask("three", &go).await;
        assert_ne!(pid(&off), pid(&first));
        assert!(off.text.contains("--strict-mcp-config") && off.text.contains("--resume"));
        set_memory(dir, &c.id, "Use metric units.").unwrap();
        let memory = ask("four", &go).await;
        assert_ne!(pid(&memory), pid(&off));

        // A failed or stopped reply does not leave its process waiting.
        assert!(ask("fail", &go).await.error.unwrap().contains("nope"));
        assert!(!IDLE.lock().unwrap().contains_key(&c.id));
        let stop = CancellationToken::new();
        let (stopped, ()) = tokio::join!(ask("hang", &stop), async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            stop.cancel();
        });
        assert!(stopped.error.unwrap().contains("Stopped"));
        assert!(!IDLE.lock().unwrap().contains_key(&c.id));

        let last = ask("five", &go).await;
        assert!(IDLE.lock().unwrap().contains_key(&c.id));
        close_idle(Some(&c.id));
        assert_ne!(pid(&ask("six", &go).await), pid(&last));
        close_idle(Some(&c.id));
    }
}
