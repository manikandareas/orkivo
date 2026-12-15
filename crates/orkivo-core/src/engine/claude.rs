//! Claude Code driver (ADR 0024, docs/provider-engine.md §4.2, §5, §6): one `claude` process per
//! chat on stream-json with the control protocol, kept between replies (ADR 0020). Approvals and
//! questions arrive as `can_use_tool` and are answered in the chat; the runtime mode and Plan
//! switch through `set_permission_mode`; Stop interrupts the turn and keeps the process.
//!
//! Ported from T3 Code (MIT, © 2026 T3 Tools Inc.; see THIRD_PARTY_LICENSES.md):
//! `apps/server/src/orchestration-v2/Adapters/ClaudeAdapterV2.ts` and `ClaudeHome.ts`.
use super::{
    MAX_REPLY, McpServer, RuntimeMode, TaskInfo, append_reply, approval_detail, chat_questions,
    cut, version, wire,
};
use crate::cli_chat::{CHART_HINT, Chat, ChatEvent, Message, PENDING, Reply, SteerRx, Step, Wait};
use crate::inventory::cli_command;
use crate::provider::ProviderKind;
use crate::storage::Store;
use crate::usage::UsageLimit;
use crate::{Error, Result};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const MAX_STEPS: usize = 200;
const TURN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long a control request (initialize, mode change) may take.
const CALL: Duration = Duration::from_secs(60);
/// How long a request from the chat view (MCP status, rewind) may take.
const UI_CALL: Duration = Duration::from_secs(15);
/// How long an interrupted turn gets to report its end before the process is ended.
const STOP_WAIT: Duration = Duration::from_secs(5);
/// How long an ended CLI's last stderr lines may take to arrive, for its error message.
const STDERR_WAIT: Duration = Duration::from_secs(1);
/// How long a Claude process waits for the chat's next message, and how many may wait at once.
const IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MAX_IDLE: usize = 3;
const DECLINED: &str = "The user declined this action in Orkivo.";

/// Claude's permission mode for the chat (docs §5): Plan wins over the runtime mode.
fn mode_name(chat: &Chat) -> &'static str {
    if chat.plan {
        return "plan";
    }
    runtime_name(chat.runtime_mode)
}

fn runtime_name(mode: RuntimeMode) -> &'static str {
    match mode {
        RuntimeMode::ApprovalRequired => "default",
        RuntimeMode::AutoAcceptEdits => "acceptEdits",
        RuntimeMode::Auto => "auto",
        RuntimeMode::FullAccess => "bypassPermissions",
    }
}

/// CLI arguments for the chat (the Agent SDK's argv, docs §4.2); messages go to stdin.
/// `extra_dir` is another folder the AI may read (the chat's attachments when it works in a
/// folder the user chose).
pub(crate) fn args(chat: &Chat, extra_dir: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = [
        "--output-format",
        "stream-json",
        "--verbose",
        "--input-format",
        "stream-json",
        "--permission-prompt-tool=stdio",
        "--setting-sources=user,project,local",
        "--include-partial-messages",
        // Echoes each user message with its uuid, which revert and `rewind_files` need.
        "--replay-user-messages",
    ]
    .map(str::to_owned)
    .into();
    // A new conversation for a chat with earlier messages learns them here, not in the message.
    let recap = chat
        .session
        .is_none()
        .then(|| crate::cli_chat::recap_for_new_session(chat))
        .flatten();
    a.push("--append-system-prompt".into());
    a.push(match recap {
        Some(r) => format!("{CHART_HINT}\n\n{r}"),
        None => CHART_HINT.into(),
    });
    a.push(format!("--permission-mode={}", mode_name(chat)));
    // Only a full-access chat may ever switch to bypassPermissions.
    if chat.runtime_mode == RuntimeMode::FullAccess {
        a.push("--allow-dangerously-skip-permissions".into());
    }
    if chat.mcp_off {
        a.extend([
            "--mcp-config".into(),
            r#"{"mcpServers":{}}"#.into(),
            "--strict-mcp-config".into(),
        ]);
    }
    if !chat.model.is_empty() {
        a.extend(["--model".into(), chat.model.clone()]);
    }
    if !chat.effort.is_empty() {
        a.extend(["--effort".into(), chat.effort.clone()]);
    }
    if let Some(d) = extra_dir {
        a.extend(["--add-dir".into(), d.into()]);
    }
    if let Some(s) = &chat.session {
        a.extend(["--resume".into(), s.clone()]);
        if let Some(at) = &chat.resume_at {
            a.extend([
                "--resume-session-at".into(),
                at.clone(),
                "--fork-session".into(),
            ]);
        }
    }
    a
}

/// Everything a running Claude read at start. A change (another model, effort, account or MCP
/// server, an edited CLAUDE.md, a new sign-in) gives another key, so the next message starts a
/// new process that resumes the session. The mode and Plan switch in place, except into or out
/// of full access, which needs another start flag.
fn context_key(program: &Path, chat: &Chat, home: Option<&str>, extra_dir: Option<&str>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    let plain = Chat {
        session: None,
        resume_at: None,
        messages: vec![],
        plan: false,
        runtime_mode: match chat.runtime_mode {
            RuntimeMode::FullAccess => RuntimeMode::FullAccess,
            _ => RuntimeMode::ApprovalRequired,
        },
        ..chat.clone()
    };
    (args(&plain, extra_dir), &chat.folder, home).hash(&mut h);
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
    if let Ok(dir) = crate::inventory::home(ProviderKind::ClaudeCode, home) {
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

/// What one line of Claude's output means.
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
    Limit(UsageLimit),
}

fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn step(kind: &str, label: impl Into<String>) -> Step {
    Step {
        kind: kind.into(),
        label: label.into().chars().take(200).collect(),
    }
}

/// Plain-language description of a Claude Code tool call.
fn tool_step(name: &str, input: &Value) -> Step {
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
        "ExitPlanMode" => step("tool", "Carry out the plan"),
        other => match other.strip_prefix("mcp__") {
            Some(rest) => {
                let (server, tool) = rest.split_once("__").unwrap_or((rest, ""));
                step("tool", format!("Used {tool} ({server})"))
            }
            None => step("tool", format!("Used {other}")),
        },
    }
}

/// An id Claude printed that a later start passes back as an argument (`--resume`,
/// `--resume-session-at`): only a plain token, so it can never read as another flag.
fn cli_id(v: &Value, pointer: &str) -> Option<String> {
    let id = v.pointer(pointer)?.as_str()?;
    let plain = !id.is_empty()
        && id.len() <= 128
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    plain.then(|| id.to_owned())
}

/// A `result` that ended in an error: flagged, or any subtype but `success`.
fn result_failed(v: &Value) -> bool {
    v["is_error"] == true || v["subtype"].as_str().is_some_and(|s| s != "success")
}

fn parse(v: &Value) -> Vec<Parsed> {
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
            cli_id(v, "/session_id")
                .map(Parsed::Session)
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
        // A subagent streams too (with its `parent_tool_use_id`): only the main reply shows.
        Some("stream_event") if !v.get("parent_tool_use_id").is_none_or(Value::is_null) => vec![],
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
                Parsed::Step(tool_step(
                    b.get("name").and_then(Value::as_str).unwrap_or("tool"),
                    b.get("input").unwrap_or(&Value::Null),
                ))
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
                Some(u) if (0.0..=1.0).contains(&u) => vec![Parsed::Limit(UsageLimit {
                    used_percent: u * 100.0,
                    window_duration_mins: Some(minutes),
                    resets_at: info("resetsAt").and_then(Value::as_u64),
                })],
                _ => vec![],
            }
        }
        Some("result") => {
            let mut out: Vec<Parsed> = cli_id(v, "/session_id")
                .map(Parsed::Session)
                .into_iter()
                .collect();
            if result_failed(v) {
                let why = str_at("/result").map(str::to_owned).unwrap_or_else(|| {
                    v.get("errors")
                        .and_then(Value::as_array)
                        .map(|e| {
                            e.iter()
                                .filter_map(Value::as_str)
                                .collect::<Vec<_>>()
                                .join("; ")
                        })
                        .unwrap_or_default()
                });
                // An empty reason would show as no error at all.
                let why = match why.trim() {
                    "" => format!(
                        "Claude Code reported an error ({}).",
                        str_at("/subtype").unwrap_or("no reason given")
                    ),
                    why => why.to_owned(),
                };
                out.push(Parsed::Failed(why));
            } else if let Some(text) = str_at("/result") {
                out.push(Parsed::Final(text.into()));
            }
            out
        }
        _ => vec![],
    }
}

/// The answer to `can_use_tool` (the Agent SDK's `PermissionResult`). Allowing `ExitPlanMode`
/// also leaves Plan for `after_plan`, the chat's runtime mode.
fn permission_result(tool: &str, input: &Value, reply: Reply, after_plan: &str) -> Value {
    let Some(answers) = reply else {
        return json!({"behavior": "deny", "message": DECLINED, "interrupt": false});
    };
    let mut updated = input.clone();
    if answers.is_object()
        && let Some(map) = updated.as_object_mut()
    {
        map.insert("answers".into(), answers);
    }
    let mut result = json!({"behavior": "allow", "updatedInput": updated});
    if tool == "ExitPlanMode" {
        result["updatedPermissions"] =
            json!([{"type": "setMode", "mode": after_plan, "destination": "session"}]);
    }
    result
}

fn success(request_id: &Value, response: Value) -> Value {
    json!({"type": "control_response", "response": {
        "subtype": "success", "request_id": request_id, "response": response,
    }})
}

fn refusal(request_id: &Value) -> Value {
    json!({"type": "control_response", "response": {
        "subtype": "error", "request_id": request_id, "error": "not supported by Orkivo",
    }})
}

/// A running `claude` for one chat.
pub(crate) struct Session {
    out: wire::Outbox,
    inbound: mpsc::Receiver<Value>,
    /// `None` in replay tests.
    process: Option<wire::Process>,
    next: u64,
    /// The permission mode Claude runs in now.
    mode: &'static str,
    /// `context_key` it was started with.
    key: u64,
    /// False once the process cannot take another message (it failed or exited).
    healthy: bool,
    /// Background tasks still running, as Claude last listed them.
    tasks: Arc<Mutex<Vec<TaskInfo>>>,
    /// Control requests sent from outside a reply (`control`), by request id.
    waiters: Waiters,
}

type Waiters = Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>;

/// Hands a `control_response` to whoever waits for it; true when someone did.
fn deliver(waiters: &Waiters, v: &Value) -> bool {
    if v["type"] != "control_response" {
        return false;
    }
    let id = v["response"]["request_id"].as_str().unwrap_or_default();
    let waiter = waiters.lock().unwrap().remove(id);
    match waiter {
        Some(tx) => {
            let _ = tx.send(v["response"].clone());
            true
        }
        None => false,
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Its tasks end with the process (`wire::Process` kills what is left), and nobody will
        // answer a control request sent to it.
        self.tasks.lock().unwrap().clear();
        self.waiters.lock().unwrap().clear();
    }
}

impl Session {
    /// Wires a session to a transport: a CLI's pipes, or a replay in tests.
    pub(crate) fn connect(
        out: wire::Outbox,
        inbound: mpsc::Receiver<Value>,
        process: Option<wire::Process>,
        mode: &'static str,
        key: u64,
    ) -> Session {
        Session {
            out,
            inbound,
            process,
            next: 0,
            mode,
            key,
            healthy: true,
            tasks: Arc::default(),
            waiters: Arc::default(),
        }
    }

    async fn start(
        program: PathBuf,
        home: Option<&str>,
        chat: &mut Chat,
        extra_dir: Option<&str>,
        key: u64,
    ) -> Result<Session> {
        // File checkpoints, so a revert can restore what Claude changed (`rewind_files`).
        let mut env = vec![(
            "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING".to_owned(),
            "true".to_owned(),
        )];
        if let Some(h) = home {
            env.push((ProviderKind::ClaudeCode.home_env().to_owned(), h.to_owned()));
        }
        let spec = wire::Spec {
            program,
            args: args(chat, extra_dir),
            cwd: PathBuf::from(&chat.folder),
            env,
            // Unset for the default login (docs §4.2); set again above for an account's folder.
            env_remove: ProviderKind::ClaudeCode
                .cleared_env()
                .iter()
                .map(|v| (*v).to_owned())
                .collect(),
            #[cfg(unix)]
            registry: wire::registry::configured(),
            #[cfg(not(unix))]
            registry: None,
        };
        let (process, out, inbound) = wire::spawn(&spec, None)?;
        let mut s = Session::connect(out, inbound, Some(process), mode_name(chat), key);
        if let Err(e) = s.initialize().await {
            let mut why = s.exit_reason().await;
            s.close().await;
            // Exiting before it answers means Claude could not load what it was told to resume
            // ("No conversation found", or no message to resume at). Keeping that session would
            // fail every later message the same way, so the next one starts over with a recap.
            if matches!(e, Error::NotRunning) && chat.session.take().is_some() {
                chat.resume_at = None;
                why.push_str(
                    "\nThe next message starts a new conversation with a recap of this chat.",
                );
            }
            return Err(match e {
                Error::NotRunning => Error::Io(why),
                e => e,
            });
        }
        Ok(s)
    }

    pub(crate) async fn initialize(&mut self) -> Result<()> {
        let init = self
            .call(json!({"subtype": "initialize", "hooks": {}}))
            .await?;
        version::check(
            ProviderKind::ClaudeCode,
            init["claude_code_version"].as_str().unwrap_or(""),
        )
    }

    /// Sends a control request and waits for its answer. Between replies Claude only reports
    /// its own state (hooks, status), which is dropped here.
    async fn call(&mut self, request: Value) -> Result<Value> {
        self.next += 1;
        let id = format!("o-{}", self.next);
        self.out
            .send(json!({"type": "control_request", "request_id": id, "request": request}))
            .await?;
        let answer = async {
            while let Some(v) = self.inbound.recv().await {
                if deliver(&self.waiters, &v) {
                    continue;
                }
                self.note_tasks(&v).await;
                match v["type"].as_str() {
                    Some("control_response") if v["response"]["request_id"] == id.as_str() => {
                        return match v["response"]["subtype"].as_str() {
                            Some("success") => Ok(v["response"]["response"].clone()),
                            _ => Err(Error::Io(format!(
                                "Claude Code refused {}: {}",
                                request["subtype"].as_str().unwrap_or("a request"),
                                v["response"]["error"].as_str().unwrap_or("no reason given")
                            ))),
                        };
                    }
                    Some("control_request") => {
                        let _ = self.out.send(refusal(&v["request_id"])).await;
                    }
                    _ => {}
                }
            }
            Err(Error::NotRunning)
        };
        match tokio::time::timeout(CALL, answer).await {
            Ok(r) => r,
            Err(_) => Err(Error::Io("Claude Code did not answer in time.".into())),
        }
    }

    /// Switches the permission mode when the chat's differs from the process's.
    pub(crate) async fn set_mode(&mut self, mode: &'static str) -> Result<()> {
        if self.mode != mode {
            self.call(json!({"subtype": "set_permission_mode", "mode": mode}))
                .await?;
            self.mode = mode;
        }
        Ok(())
    }

    /// Still running, and silent since its last reply (leftover output would be read as the
    /// next one).
    fn is_ready(&mut self) -> bool {
        loop {
            match self.inbound.try_recv() {
                Ok(v) if deliver(&self.waiters, &v) || note_tasks(&self.tasks, &v) => {}
                Ok(v) if v["type"] != "control_request" && parse(&v).is_empty() => {}
                Ok(_) | Err(mpsc::error::TryRecvError::Disconnected) => return false,
                Err(mpsc::error::TryRecvError::Empty) => return self.healthy,
            }
        }
    }

    async fn exit_reason(&self) -> String {
        let tail = match &self.process {
            Some(p) => p.last_words(STDERR_WAIT).await,
            None => String::new(),
        };
        let tail: String = tail.chars().rev().take(2000).collect();
        let tail: String = tail.chars().rev().collect();
        if tail.is_empty() {
            "Claude Code exited without a reply.".into()
        } else {
            tail
        }
    }

    /// Stop order (docs §8): stop its tasks, let the CLI end by itself (stopping its MCP
    /// servers), then end what is left.
    async fn close(mut self) {
        let tasks = self.tasks.lock().unwrap().clone();
        for t in tasks {
            let _ = self.out.send(stop_task_frame(&t.id)).await;
        }
        if let Some(p) = self.process.take() {
            p.shutdown().await;
        }
    }

    /// Keeps the task list current; returns true when `v` was a task message.
    async fn note_tasks(&self, v: &Value) -> bool {
        let noted = note_tasks(&self.tasks, v);
        // So a crash right after the start still finds the task (docs §8).
        if noted
            && v["subtype"] == "task_started"
            && let Some(process) = &self.process
        {
            process.track_now().await;
        }
        noted
    }

    /// Runs one reply, streaming it to `emit` and into `reply`; `limits` collects the plan
    /// limits Claude reported. `user`: the chat's last message is the one sent here (it gets
    /// Claude's uuid). A message from `steer` is queued in Claude; when the current reply ends,
    /// it is added to the chat with that reply and the next reply streams into `reply`.
    #[allow(clippy::too_many_arguments)] // one turn's inputs; grouping them adds nothing.
    pub(crate) async fn turn(
        &mut self,
        chat: &mut Chat,
        text: &str,
        user: bool,
        started: Instant,
        cancel: &CancellationToken,
        steer: &mut SteerRx,
        reply: &mut Message,
        limits: &mut Vec<UsageLimit>,
        emit: &mut impl FnMut(ChatEvent),
    ) -> Result<()> {
        self.out.send(user_line(text)).await?;
        let mut st = TurnState {
            ours: true,
            ..Default::default()
        };
        if user && !chat.messages.is_empty() {
            st.unechoed.push((chat.messages.len() - 1, text.to_owned()));
        }
        let plan_left = Arc::new(AtomicBool::new(false));
        let after_plan = runtime_name(chat.runtime_mode);
        let limit = tokio::time::sleep(TURN_TIMEOUT);
        tokio::pin!(limit);
        let outcome = loop {
            tokio::select! {
                v = self.inbound.recv() => {
                    let Some(v) = v else {
                        self.healthy = false;
                        break Err(Error::Io(self.exit_reason().await));
                    };
                    if deliver(&self.waiters, &v) || self.note_tasks(&v).await {
                        continue;
                    }
                    // Each reply Claude writes starts with `init`, then the echo of the message it
                        // answers (Claude Code 2.1.332, verified natively). A reply Claude starts by
                        // itself when a background task ends has no echo: until the echo, the output
                        // is that reply's, not this turn's.
                    if v["type"] == "system" && v["subtype"] == "init" {
                        st.ours = false;
                    }
                    let theirs = !st.ours && matches!(v["type"].as_str(), Some("assistant" | "stream_event" | "user" | "control_request" | "result"))
                        && v["isReplay"] != true;
                    if theirs {
                        match v["type"].as_str() {
                            // Nobody can answer it: denied, as while the chat waits.
                            Some("control_request") => {
                                let _ = self.out.send(answer_unasked(&v, false)).await;
                            }
                            Some("result") => {
                                self.left_by_itself(&v, chat, &mut st);
                                // Its `init` began the wait; this turn's reply begins it again.
                                reply.wait = None;
                                st.answered = false;
                            }
                            _ => {}
                        }
                        continue;
                    }
                    match v["type"].as_str() {
                        Some("control_request") => self.ask(&v, &mut st, &plan_left, after_plan, reply, emit),
                        // The echo of a message Orkivo sent: its uuid is where a revert goes. Told
                        // apart by its text, not its place: a steered message can be echoed before
                        // the reply it waits for ends, and Claude echoes other input too (command
                        // output).
                        Some("user") if v["isReplay"] == true => {
                            st.ours = true;
                            if let (Some(sent), Some(uuid)) = (v["message"]["content"].as_str(), cli_id(&v, "/uuid")) {
                                if let Some(at) = st.unechoed.iter().position(|(_, t)| t == sent) {
                                    let (i, _) = st.unechoed.remove(at);
                                    if let Some(m) = chat.messages.get_mut(i) {
                                        m.turn_id = Some(uuid);
                                    }
                                } else if st.queued.iter().any(|q| q == sent) {
                                    st.echoed.push((sent.to_owned(), uuid));
                                }
                            }
                        }
                        Some("result") => {
                            self.show(&v, started, &mut st, reply, limits, chat, emit).await;
                            if let Some(why) = st.failed.take() {
                                // After a failure (e.g. signed out) the next message starts clean.
                                self.healthy = false;
                                break Err(Error::Io(why.chars().take(2000).collect()));
                            }
                            let Some(next) = st.queued.pop_front() else {
                                break Ok(());
                            };
                            finish_part(&mut st, reply, emit);
                            let done = std::mem::replace(reply, Message {
                                role: "assistant".into(),
                                ..Default::default()
                            });
                            chat.messages.push(Message {
                                role: "assistant".into(),
                                ..done
                            });
                            let echoed = st.echoed.iter().position(|(t, _)| *t == next).map(|at| st.echoed.remove(at).1);
                            chat.messages.push(Message {
                                role: "user".into(),
                                text: next.clone(),
                                turn_id: echoed.clone(),
                                ..Default::default()
                            });
                            if echoed.is_none() {
                                st.unechoed.push((chat.messages.len() - 1, next.clone()));
                            }
                            // The next part waits for its own first output.
                            st.answered = false;
                            emit(ChatEvent::Steer { text: next });
                        }
                        _ => {
                            if v["type"] == "assistant" && v["parent_tool_use_id"].is_null() {
                                st.last_assistant = cli_id(&v, "/uuid");
                            }
                            self.show(&v, started, &mut st, reply, limits, chat, emit).await
                        }
                    }
                }
                Some((text, done)) = steer.recv() => {
                    let sent = self.out.send(user_line(&text)).await;
                    if sent.is_ok() {
                        st.queued.push_back(text);
                    }
                    let _ = done.send(sent);
                }
                () = cancel.cancelled() => {
                    self.stop(&mut st, chat).await;
                    break Err(Error::Io("Stopped.".into()));
                }
                () = &mut limit => {
                    self.stop(&mut st, chat).await;
                    break Err(Error::Io("The reply took longer than 30 minutes and was stopped.".into()));
                }
            }
        };
        // Requests still open are denied; an ExitPlanMode answered just now counts below.
        settle(&mut st).await;
        if plan_left.load(Ordering::SeqCst) {
            chat.plan = false;
            self.mode = after_plan;
        }
        finish_part(&mut st, reply, emit);
        outcome
    }

    /// Keeps a reply Claude wrote by itself during this turn, where it happened: before the
    /// first message Claude has not started on yet.
    fn left_by_itself(&self, v: &Value, chat: &mut Chat, st: &mut TurnState) {
        let Some(text) = v["result"].as_str().filter(|t| !t.trim().is_empty()) else {
            return;
        };
        let message = Message {
            role: "assistant".into(),
            text: cut(text, MAX_REPLY).into(),
            ..Default::default()
        };
        let at = st
            .unechoed
            .iter()
            .map(|(i, _)| *i)
            .min()
            .unwrap_or(chat.messages.len());
        chat.messages.insert(at, message);
        for (i, _) in &mut st.unechoed {
            if *i >= at {
                *i += 1;
            }
        }
    }

    /// Shows one output line in the reply.
    #[allow(clippy::too_many_arguments)]
    async fn show(
        &self,
        v: &Value,
        started: Instant,
        st: &mut TurnState,
        reply: &mut Message,
        limits: &mut Vec<UsageLimit>,
        chat: &mut Chat,
        emit: &mut impl FnMut(ChatEvent),
    ) {
        for p in parse(v) {
            // The first output ends the wait, also when no `init` came first (a compaction),
            // so "Starting Claude Code" never stays up while Claude works.
            if matches!(
                p,
                Parsed::Text(_) | Parsed::Step(_) | Parsed::Final(_) | Parsed::Failed(_)
            ) && !st.answered
            {
                st.answered = true;
                if let Some(w) = &mut reply.wait {
                    w.model_ms = (started.elapsed().as_millis() as u64).saturating_sub(w.start_ms);
                }
                emit(ChatEvent::Waiting { text: None });
            }
            match p {
                Parsed::Session(s) => {
                    // A resume at a message forks: this is the new session.
                    chat.session = Some(s);
                    chat.resume_at = None;
                }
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
                Parsed::Text(t) => {
                    let added = append_reply(&mut reply.text, &t);
                    if !added.is_empty() {
                        emit(ChatEvent::Text { text: added.into() });
                    }
                }
                Parsed::Break if !reply.text.is_empty() && !reply.text.ends_with("\n\n") => {
                    let gap = if reply.text.ends_with('\n') {
                        "\n"
                    } else {
                        "\n\n"
                    };
                    reply.text.push_str(gap);
                    emit(ChatEvent::Text { text: gap.into() });
                }
                Parsed::Step(s) => {
                    // So a crash right after the start still finds the command (docs §8).
                    if s.kind == "command"
                        && let Some(process) = &self.process
                    {
                        process.track_now().await;
                    }
                    if reply.steps.len() < MAX_STEPS {
                        reply.steps.push(s.clone());
                        emit(ChatEvent::Step { step: s });
                    }
                }
                Parsed::Final(t) => st.final_text = Some(t),
                Parsed::Failed(why) => st.failed = Some(why),
                Parsed::Limit(l) => limits.push(l),
                _ => {}
            }
        }
    }

    /// Shows a request from Claude in the chat; the user's answer (or none) goes back to Claude.
    fn ask(
        &self,
        v: &Value,
        st: &mut TurnState,
        plan_left: &Arc<AtomicBool>,
        after_plan: &'static str,
        reply: &mut Message,
        emit: &mut impl FnMut(ChatEvent),
    ) {
        let request_id = v["request_id"].clone();
        let req = &v["request"];
        let out = self.out.clone();
        match req["subtype"].as_str() {
            Some("can_use_tool") => {
                let tool = req["tool_name"].as_str().unwrap_or("tool").to_owned();
                let input = req["input"].clone();
                let detail = match input["plan"].as_str() {
                    Some(plan) if tool == "ExitPlanMode" => plan.to_owned(),
                    _ => serde_json::to_string_pretty(&input).unwrap_or_default(),
                };
                let questions = match tool.as_str() {
                    "AskUserQuestion" => match chat_questions(&input["questions"]) {
                        Some(q) => Some(q),
                        None => {
                            let label =
                                "Claude asked more than a chat can show; Orkivo declined it.";
                            if reply.steps.len() < MAX_STEPS {
                                let s = step("tool", label);
                                reply.steps.push(s.clone());
                                emit(ChatEvent::Step { step: s });
                            }
                            let answer = permission_result(&tool, &input, None, after_plan);
                            tokio::spawn(
                                async move { out.send(success(&request_id, answer)).await },
                            );
                            return;
                        }
                    },
                    _ => None,
                };
                let key = uuid::Uuid::new_v4().to_string();
                let (tx, rx) = oneshot::channel();
                PENDING.lock().unwrap().insert(key.clone(), tx);
                st.asks.push(key.clone());
                emit(ChatEvent::Permission {
                    id: key,
                    step: tool_step(&tool, &input),
                    tool: tool.clone(),
                    detail: approval_detail(&detail, ""),
                    questions,
                });
                let plan_left = plan_left.clone();
                st.answering.push(tokio::spawn(async move {
                    let answer = rx.await.unwrap_or(None);
                    if tool == "ExitPlanMode" && answer.is_some() {
                        plan_left.store(true, Ordering::SeqCst);
                    }
                    let result = permission_result(&tool, &input, answer, after_plan);
                    let _ = out.send(success(&request_id, result)).await;
                }));
            }
            Some("elicitation") => {
                // MCP forms are declined, and said so (as in Codex chats).
                let label = "An MCP server asked for input; Orkivo declined it.";
                if reply.steps.len() < MAX_STEPS {
                    let s = step("tool", label);
                    reply.steps.push(s.clone());
                    emit(ChatEvent::Step { step: s });
                }
                tokio::spawn(async move {
                    let _ = out
                        .send(success(&request_id, json!({"action": "decline"})))
                        .await;
                });
            }
            _ => {
                tokio::spawn(async move {
                    let _ = out.send(refusal(&request_id)).await;
                });
            }
        }
    }

    /// Stop (docs §8): deny open requests, interrupt the turn, and wait briefly for its end.
    /// A turn that does not end leaves the process unusable, so it is closed after the reply.
    async fn stop(&mut self, st: &mut TurnState, chat: &mut Chat) {
        // Stop order (§8): the open requests are answered before the interrupt.
        settle(st).await;
        self.next += 1;
        let id = format!("o-{}", self.next);
        let sent = self
            .out
            .send(json!({"type": "control_request", "request_id": id, "request": {"subtype": "interrupt"}}))
            .await;
        let ended = {
            let this = &mut *self;
            let drain = async {
                while let Some(v) = this.inbound.recv().await {
                    if deliver(&this.waiters, &v) {
                        continue;
                    }
                    this.note_tasks(&v).await;
                    // A stopped reply still made its session (a fork at a message makes a new
                    // one): the next message resumes it, not the one before.
                    for p in parse(&v) {
                        if let Parsed::Session(s) = p {
                            chat.session = Some(s);
                            chat.resume_at = None;
                        }
                    }
                    match v["type"].as_str() {
                        Some("result") => return true,
                        Some("control_request") => {
                            let _ = this.out.send(answer_unasked(&v, true)).await;
                        }
                        _ => {}
                    }
                }
                false
            };
            sent.is_ok()
                && tokio::time::timeout(STOP_WAIT, drain)
                    .await
                    .unwrap_or(false)
        };
        // A steered message still queued on stdin would run unseen once the process is parked.
        if !ended || !st.queued.is_empty() {
            self.healthy = false;
        }
    }
}

/// One message as Claude reads it on stdin.
fn user_line(text: &str) -> Value {
    json!({"type": "user", "message": {"role": "user", "content": text}, "parent_tool_use_id": null})
}

/// Ends one reply of a turn: the result's text when none streamed, and where to revert to.
fn finish_part(st: &mut TurnState, reply: &mut Message, emit: &mut impl FnMut(ChatEvent)) {
    if let Some(t) = st.final_text.take()
        && reply.text.trim().is_empty()
    {
        reply.text = cut(&t, MAX_REPLY).into();
        emit(ChatEvent::Text {
            text: reply.text.clone(),
        });
    }
    if let Some(id) = st.last_assistant.take() {
        reply.turn_id = Some(id);
    }
}

#[derive(Default)]
struct TurnState {
    /// The chat's user messages still waiting for their uuid: index, and the text Claude got.
    unechoed: Vec<(usize, String)>,
    /// Echoes of steered messages that came before the message joined the chat: text, uuid.
    echoed: Vec<(String, String)>,
    /// The output now read answers a message Orkivo sent (see the turn loop).
    ours: bool,
    /// Messages sent while the reply ran, in Claude's queue.
    queued: VecDeque<String>,
    /// The reply's last assistant message: where a revert to this reply resumes.
    last_assistant: Option<String>,
    /// Open requests in `PENDING`.
    asks: Vec<String>,
    /// The tasks that answer them: awaited before an interrupt and before Plan's end is read.
    answering: Vec<tokio::task::JoinHandle<()>>,
    failed: Option<String>,
    final_text: Option<String>,
    /// The first output arrived (ends the wait).
    answered: bool,
}

/// Drops open requests; their tasks then answer Claude with a deny.
fn forget(asks: &[String]) {
    let mut pending = PENDING.lock().unwrap();
    for id in asks {
        pending.remove(id);
    }
}

/// Denies the turn's open requests and waits until every answer went out.
async fn settle(st: &mut TurnState) {
    forget(&st.asks);
    for answering in std::mem::take(&mut st.answering) {
        let _ = tokio::time::timeout(UI_CALL, answering).await;
    }
}

/// A Claude process waiting for its chat's next message, read by `wait_idle` meanwhile.
/// The session stays here, so ending it never waits for the reader; the reader holds its
/// output while it waits.
struct Idle {
    session: Session,
    handback: CancellationToken,
    reader: tokio::task::JoinHandle<Reader>,
    chat_session: Option<String>,
    /// Order of parking: tells an expiry timer whether it is still its process.
    turn: u64,
    activity: Activity,
}

/// What a waiting process did last, kept by `wait_idle`: whether it is writing a reply it
/// started by itself, and when it last said anything.
type Activity = Arc<Mutex<(bool, Instant)>>;

impl Idle {
    /// Never ended for being idle: it has live tasks (docs §8), or is in the middle of a reply.
    fn in_use(&self) -> bool {
        !self.session.tasks.lock().unwrap().is_empty() || self.activity.lock().unwrap().0
    }

    fn last_seen(&self) -> Instant {
        self.activity.lock().unwrap().1
    }
}

/// What a waiting process's reader gives back: its output, and whether it is still usable.
type Reader = (mpsc::Receiver<Value>, bool);

static IDLE: LazyLock<Mutex<HashMap<String, Idle>>> = LazyLock::new(Default::default);

/// Each chat's latest process, for the task panel: where to send `stop_task`, and its tasks
/// (empty once the process ended).
type Live = (wire::Outbox, Arc<Mutex<Vec<TaskInfo>>>, Waiters);
static LIVE: LazyLock<Mutex<HashMap<String, Live>>> = LazyLock::new(Default::default);

/// Replies Claude wrote by itself while its chat waited, saved with the chat's next message.
// shortcut: kept in memory, so quitting Orkivo first loses them (Claude's session still has
// them); store them in the chat file if users miss them.
static LEFT: LazyLock<Mutex<HashMap<String, Vec<String>>>> = LazyLock::new(Default::default);

/// Reads a waiting process until `handback`, and until a reply it started by itself has ended:
/// Claude starts one when a background task ends (docs §6.6). Its text is kept for the chat;
/// nobody can answer its requests, so they are denied.
async fn wait_idle(
    mut inbound: mpsc::Receiver<Value>,
    out: wire::Outbox,
    tasks: Arc<Mutex<Vec<TaskInfo>>>,
    waiters: Waiters,
    chat_id: String,
    handback: CancellationToken,
    activity: Activity,
) -> Reader {
    let mut busy = false;
    let mut healthy = true;
    loop {
        // Claude starts its reply just after the task that prompted it ended (and left the task
        // list): seen as activity, so the process is not idle in between.
        *activity.lock().unwrap() = (busy, Instant::now());
        tokio::select! {
            biased;
            v = inbound.recv() => {
                let Some(v) = v else {
                    // The process is gone: its tasks with it, so the reaper can end what is left.
                    tasks.lock().unwrap().clear();
                    waiters.lock().unwrap().clear();
                    healthy = false;
                    break;
                };
                if deliver(&waiters, &v) || note_tasks(&tasks, &v) {
                    continue;
                }
                match v["type"].as_str() {
                    Some("control_request") => {
                        let _ = out.send(answer_unasked(&v, false)).await;
                    }
                    Some("result") => {
                        busy = false;
                        if result_failed(&v) {
                            healthy = false;
                        } else if let Some(text) = v["result"].as_str().filter(|t| !t.trim().is_empty()) {
                            let mut left = LEFT.lock().unwrap();
                            let replies = left.entry(chat_id.clone()).or_default();
                            if replies.len() < 20 {
                                replies.push(cut(text, MAX_REPLY).into());
                            }
                        }
                    }
                    Some("stream_event" | "assistant" | "user") => busy = true,
                    Some("system") if v["subtype"] == "init" => busy = true,
                    _ => {}
                }
            }
            () = handback.cancelled(), if !busy => break,
        }
    }
    (inbound, healthy)
}

/// Keeps `tasks` current from Claude's task messages; true when `v` was one.
fn note_tasks(tasks: &Mutex<Vec<TaskInfo>>, v: &Value) -> bool {
    if v["type"] != "system" {
        return false;
    }
    match v["subtype"].as_str() {
        Some("background_tasks_changed") => {
            *tasks.lock().unwrap() = v["tasks"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|t| {
                    Some(TaskInfo {
                        id: t["task_id"].as_str()?.chars().take(128).collect(),
                        label: t["description"]
                            .as_str()
                            .unwrap_or("Background task")
                            .chars()
                            .take(300)
                            .collect(),
                    })
                })
                .take(100)
                .collect();
            true
        }
        Some("task_started" | "task_progress" | "task_updated" | "task_notification") => true,
        _ => false,
    }
}

/// The answer to a request nobody can show: a deny for a tool, an error for anything else.
fn answer_unasked(v: &Value, interrupt: bool) -> Value {
    match v["request"]["subtype"].as_str() {
        Some("can_use_tool") => success(
            &v["request_id"],
            json!({"behavior": "deny", "message": DECLINED, "interrupt": interrupt}),
        ),
        _ => refusal(&v["request_id"]),
    }
}

fn stop_task_frame(task_id: &str) -> Value {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed) + 1;
    json!({"type": "control_request", "request_id": format!("t-{n}"),
        "request": {"subtype": "stop_task", "task_id": task_id}})
}

/// The chat's waiting process, when it still fits. One that does not is closed. Waits for a
/// reply Claude started by itself to end.
async fn take_idle(chat: &Chat, key: u64, cancel: &CancellationToken) -> Option<Session> {
    let idle = IDLE.lock().unwrap().remove(&chat.id)?;
    let Idle {
        mut session,
        handback,
        reader,
        chat_session,
        ..
    } = idle;
    handback.cancel();
    let abort = reader.abort_handle();
    let waited = tokio::select! {
        r = tokio::time::timeout(TURN_TIMEOUT, reader) => r.ok(),
        // Stop while Claude finishes a reply of its own: that reply ends with its process.
        () = cancel.cancelled() => None,
    };
    match waited {
        Some(Ok((inbound, healthy))) => {
            session.inbound = inbound;
            session.healthy &= healthy;
        }
        _ => {
            abort.abort();
            return None; // dropping the session ends it
        }
    }
    if session.key == key && chat_session == chat.session && session.is_ready() {
        return Some(session);
    }
    tokio::spawn(session.close());
    None
}

/// Ends a waiting process: its tasks first, then the CLI, gently.
async fn close_parked(i: Idle) {
    i.reader.abort();
    i.session.close().await;
}

/// Keeps the process for the chat's next message, for at most `IDLE_TIMEOUT` once it has no
/// live tasks. A process with live tasks is never ended for being idle (docs §8).
fn park(chat: &Chat, mut session: Session) {
    static TURN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let turn = TURN.fetch_add(1, Ordering::Relaxed);
    let handback = CancellationToken::new();
    let (_, closed) = mpsc::channel(1);
    let inbound = std::mem::replace(&mut session.inbound, closed);
    let activity: Activity = Arc::new(Mutex::new((false, Instant::now())));
    let reader = tokio::spawn(wait_idle(
        inbound,
        session.out.clone(),
        session.tasks.clone(),
        session.waiters.clone(),
        chat.id.clone(),
        handback.clone(),
        activity.clone(),
    ));
    let evicted = {
        let mut all = IDLE.lock().unwrap();
        all.insert(
            chat.id.clone(),
            Idle {
                session,
                handback,
                reader,
                chat_session: chat.session.clone(),
                turn,
                activity,
            },
        );
        let spare = all.iter().filter(|(_, i)| !i.in_use());
        over_limit(spare.map(|(k, i)| (k, i.last_seen()))).and_then(|k| all.remove(&k))
    };
    if let Some(i) = evicted {
        tokio::spawn(close_parked(i));
    }
    let id = chat.id.clone();
    tokio::spawn(async move {
        let mut wait = IDLE_TIMEOUT;
        loop {
            tokio::time::sleep(wait).await;
            let expired = {
                let mut all = IDLE.lock().unwrap();
                match all.get(&id) {
                    Some(i) if i.turn == turn => {
                        // Idle counts from the last thing it said, not from when it was parked.
                        let quiet = i.last_seen().elapsed();
                        if i.in_use() || quiet < IDLE_TIMEOUT {
                            wait = if i.in_use() {
                                IDLE_TIMEOUT
                            } else {
                                IDLE_TIMEOUT - quiet
                            };
                            continue;
                        }
                        all.remove(&id)
                    }
                    _ => None,
                }
            };
            if let Some(i) = expired {
                close_parked(i).await;
            }
            return;
        }
    });
}

/// The longest quiet of the waiting processes not in use (chat id, when last seen) when there
/// are more than `MAX_IDLE`. Processes in use are kept anyway (docs §8), so only these count.
fn over_limit<'a, T: Ord>(spare: impl Iterator<Item = (&'a String, T)>) -> Option<String> {
    let spare: Vec<_> = spare.collect();
    (spare.len() > MAX_IDLE)
        .then(|| {
            spare
                .iter()
                .min_by_key(|(_, seen)| seen)
                .map(|(k, _)| (*k).clone())
        })
        .flatten()
}

/// Gives the chat's waiting process its permission mode (and Plan) now, not at the next
/// message: a process with live tasks can start a reply by itself (docs §6.6), which must not
/// run under a mode the user has left. One that does not take it is ended.
pub async fn apply_mode(chat: &Chat) {
    let mode = mode_name(chat);
    let parked = IDLE.lock().unwrap().get(&chat.id).map(|i| i.session.mode);
    // Into full access needs a start flag: the next message starts another process anyway.
    if parked.is_none_or(|m| m == mode) || chat.runtime_mode == RuntimeMode::FullAccess {
        return;
    }
    let set = control(
        &chat.id,
        json!({"subtype": "set_permission_mode", "mode": mode}),
    )
    .await;
    let mut all = IDLE.lock().unwrap();
    match set {
        Ok(_) => {
            if let Some(i) = all.get_mut(&chat.id) {
                i.session.mode = mode;
            }
        }
        Err(_) => {
            if let Some(i) = all.remove(&chat.id) {
                tokio::spawn(close_parked(i));
            }
        }
    }
}

/// Ends waiting Claude processes and their tasks: one chat's, or all (`None`).
pub fn close_idle(id: Option<&str>) {
    let mut all = IDLE.lock().unwrap();
    let gone: Vec<Idle> = match id {
        Some(id) => all.remove(id).into_iter().collect(),
        None => all.drain().map(|(_, i)| i).collect(),
    };
    drop(all);
    // Its task-panel entry goes too, and replies it wrote by itself belong to the timeline
    // being left (revert, delete).
    {
        let (mut live, mut left) = (LIVE.lock().unwrap(), LEFT.lock().unwrap());
        match id {
            Some(id) => {
                live.remove(id);
                left.remove(id);
            }
            None => {
                live.clear();
                left.clear();
            }
        }
    }
    // No lock is held here: dropping a session kills its process tree right away (`wire::Process`).
    for i in gone {
        i.reader.abort();
    }
}

/// Background tasks still running in the chat's Claude process.
pub fn tasks(chat_id: &str) -> Vec<TaskInfo> {
    LIVE.lock()
        .unwrap()
        .get(chat_id)
        .map(|(_, t, _)| t.lock().unwrap().clone())
        .unwrap_or_default()
}

/// Sends a control request to the chat's Claude process, from outside a reply. Its answer comes
/// through whichever reader has the process (a reply or `wait_idle`).
async fn control(chat_id: &str, request: Value) -> Result<Value> {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let Some((out, _, waiters)) = LIVE.lock().unwrap().get(chat_id).cloned() else {
        return Err(Error::NotRunning);
    };
    let id = format!("c-{}", N.fetch_add(1, Ordering::Relaxed) + 1);
    let (tx, rx) = oneshot::channel();
    waiters.lock().unwrap().insert(id.clone(), tx);
    let sent = out
        .send(json!({"type": "control_request", "request_id": id, "request": request}))
        .await;
    // A process that ended drops the waiter (not running); one that is busy does not answer
    // in time, which is not the same and is said so.
    let answer = match sent {
        Ok(()) => tokio::time::timeout(UI_CALL, rx).await.map(|r| r.ok()),
        Err(_) => Ok(None),
    };
    waiters.lock().unwrap().remove(&id);
    let answer = match answer {
        Ok(Some(answer)) => answer,
        Ok(None) => return Err(Error::NotRunning),
        Err(_) => return Err(Error::Io("Claude Code did not answer in time.".into())),
    };
    match answer["subtype"].as_str() {
        Some("success") => Ok(answer["response"].clone()),
        _ => Err(Error::Io(
            answer["error"]
                .as_str()
                .unwrap_or("Claude Code refused the request.")
                .chars()
                .take(500)
                .collect(),
        )),
    }
}

/// Names the session in Claude Code's own list too, while its process runs.
pub async fn rename(chat_id: &str, session: &str, title: &str) -> Result<()> {
    control(
        chat_id,
        json!({"subtype": "rename_session", "title": title, "session_id": session}),
    )
    .await
    .map(drop)
}

/// The MCP servers of the chat's running Claude process.
pub async fn mcp_status(chat_id: &str) -> Result<Vec<McpServer>> {
    let status = control(chat_id, json!({"subtype": "mcp_status"})).await?;
    Ok(status["mcpServers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| {
            Some(McpServer {
                name: m["name"].as_str()?.chars().take(100).collect(),
                status: m["status"]
                    .as_str()
                    .unwrap_or("unknown")
                    .chars()
                    .take(40)
                    .collect(),
            })
        })
        .take(100)
        .collect())
}

/// Connects one MCP server of the chat's running Claude process again.
pub async fn mcp_reconnect(chat_id: &str, name: &str) -> Result<()> {
    control(
        chat_id,
        json!({"subtype": "mcp_reconnect", "serverName": name}),
    )
    .await
    .map(drop)
}

/// Restores the files Claude changed since `user_message` (docs §6.4). Only the running process
/// has the checkpoints: false when it has ended or cannot rewind.
pub async fn rewind(chat_id: &str, user_message: &str) -> bool {
    control(
        chat_id,
        json!({"subtype": "rewind_files", "user_message_id": user_message}),
    )
    .await
    .is_ok_and(|r| r["canRewind"] == true)
}

/// Stops one listed task of the chat's Claude process, or all (`None`). Claude reports the end
/// in its task list.
pub async fn stop_tasks(chat_id: &str, task: Option<&str>) -> Result<()> {
    let Some((out, tasks, _)) = LIVE.lock().unwrap().get(chat_id).cloned() else {
        return Ok(());
    };
    let ids: Vec<String> = tasks
        .lock()
        .unwrap()
        .iter()
        .filter(|t| task.is_none_or(|id| id == t.id))
        .map(|t| t.id.clone())
        .collect();
    for id in ids {
        out.send(stop_task_frame(&id)).await?;
    }
    Ok(())
}

/// Runs one reply in the chat's Claude process, started (or resumed) when it has none that fits.
/// `user`: the chat's last message is the user's message this reply answers.
#[allow(clippy::too_many_arguments)] // one turn's inputs; grouping them adds nothing.
pub(crate) async fn turn(
    store: &Store,
    chat: &mut Chat,
    home: Option<&str>,
    text: &str,
    user: bool,
    extra_dir: Option<&str>,
    cancel: &CancellationToken,
    steer: &mut SteerRx,
    reply: &mut Message,
    emit: &mut impl FnMut(ChatEvent),
) -> Result<()> {
    let started = Instant::now();
    emit(ChatEvent::Waiting {
        text: Some("Starting Claude Code".into()),
    });
    let cmd = cli_command(store, ProviderKind::ClaudeCode, home).await?;
    let program = PathBuf::from(cmd.as_std().get_program());
    let key = context_key(&program, chat, home, extra_dir);
    let session = take_idle(chat, key, cancel).await;
    // Replies Claude wrote by itself while the chat waited come before the new message.
    let left = LEFT.lock().unwrap().remove(&chat.id).unwrap_or_default();
    let at = chat.messages.len().saturating_sub(usize::from(user));
    for (n, text) in left.into_iter().enumerate() {
        let message = Message {
            role: "assistant".into(),
            text,
            ..Default::default()
        };
        chat.messages.insert(at + n, message);
    }
    let stopped = || Error::Io("Stopped.".into());
    let resumes = chat.session.is_some();
    let mut session = match session {
        Some(s) => s,
        // Dropping a start that was stopped ends its process.
        None => match tokio::select! {
            s = Session::start(program.clone(), home, chat, extra_dir, key) => s,
            () = cancel.cancelled() => return Err(stopped()),
        } {
            Ok(s) => s,
            // Claude could not load the session (the start dropped it): this message starts a
            // new conversation now, with a recap of the chat.
            Err(_) if resumes && chat.session.is_none() => tokio::select! {
                s = Session::start(program, home, chat, extra_dir, key) => s?,
                () = cancel.cancelled() => return Err(stopped()),
            },
            Err(e) => return Err(e),
        },
    };
    LIVE.lock().unwrap().insert(
        chat.id.clone(),
        (
            session.out.clone(),
            session.tasks.clone(),
            session.waiters.clone(),
        ),
    );
    let set = tokio::select! {
        r = session.set_mode(mode_name(chat)) => r,
        () = cancel.cancelled() => Err(stopped()),
    };
    if let Err(e) = set {
        session.close().await;
        return Err(e);
    }
    if cancel.is_cancelled() {
        // Stopped before the message went out: nothing reached Claude, so the process stays.
        park(chat, session);
        return Err(stopped());
    }
    let mut limits = Vec::new();
    let outcome = session
        .turn(
            chat,
            text,
            user,
            started,
            cancel,
            steer,
            reply,
            &mut limits,
            emit,
        )
        .await;
    // Default logins have no usage snapshot; a failed write must not fail the reply.
    if let Some(account) = chat.account_id.as_deref() {
        let _ = crate::usage::record_claude_limits(store, account, limits).await;
    }
    if session.healthy {
        park(chat, session);
    } else {
        tokio::spawn(session.close());
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_chat::answer_permission;
    use crate::engine::replay;

    fn chat() -> Chat {
        Chat {
            id: uuid::Uuid::new_v4().to_string(),
            provider: ProviderKind::ClaudeCode,
            account_id: None,
            model: String::new(),
            folder: "/data/chat".into(),
            title: "t".into(),
            session: None,
            resume_at: None,
            mcp_off: false,
            runtime_mode: RuntimeMode::default(),
            effort: String::new(),
            plan: false,
            updated_at: 0,
            messages: vec![],
        }
    }

    async fn session(transcript: &'static str) -> (Session, replay::Server) {
        let (read, write, server) = replay::serve(transcript);
        let (out, inbound) = wire::connect(read, write, CancellationToken::new(), None);
        let mut s = Session::connect(out, inbound, None, "default", 0);
        s.initialize().await.unwrap();
        (s, server)
    }

    /// As Claude Code 2.1.332 does when a background task ends just as a message goes out: the
    /// reply it starts by itself comes first, with no echo, then the message's own reply.
    #[tokio::test]
    async fn a_reply_claude_starts_by_itself_as_a_message_goes_out_stays_out_of_its_reply() {
        let (mut s, server) = session(concat!(
            r#"{"type":"expect_outbound","frame":{"type":"control_request","request_id":"o-1","request":{"subtype":"initialize","hooks":{}}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"control_response","response":{"subtype":"success","request_id":"o-1","response":{"claude_code_version":"2.1.332"}}}}"#,
            "\n",
            r#"{"type":"expect_outbound","frame":{"type":"user","message":{"role":"user","content":"hi"},"parent_tool_use_id":null}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"system","subtype":"init","session_id":"s1"}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"The build finished."}}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"control_request","request_id":"r9","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"rm -rf dist"}}}}"#,
            "\n",
            r#"{"type":"expect_outbound","frame":{"type":"control_response","response":{"subtype":"success","request_id":"r9","response":{"behavior":"deny","message":"<any>","interrupt":false}}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"result","subtype":"success","result":"The build finished.","session_id":"s1"}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"system","subtype":"init","session_id":"s1"}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"user","isReplay":true,"uuid":"u1","message":{"role":"user","content":"hi"}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello."}}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"result","subtype":"success","result":"Hello.","session_id":"s1"}}"#,
            "\n",
        ))
        .await;
        let mut c = chat();
        c.messages.push(Message {
            role: "user".into(),
            text: "hi".into(),
            ..Default::default()
        });
        let (_steer_tx, mut steer) = mpsc::channel(1);
        let mut reply = Message::default();
        let mut asked = false;
        s.turn(
            &mut c,
            "hi",
            true,
            Instant::now(),
            &CancellationToken::new(),
            &mut steer,
            &mut reply,
            &mut vec![],
            &mut |ev| {
                asked |= matches!(ev, ChatEvent::Permission { .. });
            },
        )
        .await
        .unwrap();
        assert_eq!(reply.text, "Hello.");
        assert!(!asked, "a request of the other reply was shown");
        let shown: Vec<_> = c
            .messages
            .iter()
            .map(|m| (m.role.as_str(), m.text.as_str(), m.turn_id.as_deref()))
            .collect();
        assert_eq!(
            shown,
            [
                ("assistant", "The build finished.", None),
                ("user", "hi", Some("u1"))
            ]
        );
        server.finish().await;
    }

    /// One turn after setting the chat's mode; `on` sees each event (and may answer or cancel).
    async fn turn(
        s: &mut Session,
        chat: &mut Chat,
        text: &str,
        cancel: &CancellationToken,
        mut on: impl FnMut(&ChatEvent),
    ) -> (Result<()>, Message, Vec<ChatEvent>) {
        s.set_mode(mode_name(chat)).await.unwrap();
        let mut reply = Message::default();
        let mut events = Vec::new();
        // Kept open: a closed channel would only disable steering, but this matches the app.
        let (_steer_tx, mut steer) = mpsc::channel(1);
        let r = s
            .turn(
                chat,
                text,
                false,
                Instant::now(),
                cancel,
                &mut steer,
                &mut reply,
                &mut vec![],
                &mut |ev| {
                    on(&ev);
                    events.push(ev);
                },
            )
            .await;
        (r, reply, events)
    }

    fn labels(m: &Message) -> Vec<&str> {
        m.steps.iter().map(|s| s.label.as_str()).collect()
    }

    #[tokio::test]
    async fn a_reply_streams_its_text_and_steps_and_keeps_the_session() {
        let (mut s, server) = session(include_str!(
            "../../tests/fixtures/engine/claude/turn_text.ndjson"
        ))
        .await;
        let mut c = chat();
        let (r, reply, _) = turn(
            &mut s,
            &mut c,
            "Count the notes",
            &CancellationToken::new(),
            |_| {},
        )
        .await;
        r.unwrap();
        assert_eq!(reply.text, "Let me check.\n\nThere are 3.");
        assert_eq!(labels(&reply), ["Read notes.txt"]);
        assert_eq!(c.session.as_deref(), Some("s1"));
        assert!(reply.wait.is_some());
        assert!(s.healthy);
        server.finish().await;
    }

    #[tokio::test]
    async fn approvals_and_questions_are_answered_in_the_chat_and_never_allowed_unasked() {
        let (mut s, server) = session(include_str!(
            "../../tests/fixtures/engine/claude/approvals.ndjson"
        ))
        .await;
        let mut c = chat();
        let (r, reply, events) = turn(&mut s, &mut c, "Tidy up", &CancellationToken::new(), |ev| {
            let ChatEvent::Permission { id, tool, .. } = ev else {
                return;
            };
            let answers = (tool == "AskUserQuestion")
                .then(|| HashMap::from([("Which color?".to_owned(), "Blue".to_owned())]));
            answer_permission(id, tool != "Bash", answers).unwrap();
        })
        .await;
        r.unwrap();
        let asked: Vec<(&str, &str)> = events
            .iter()
            .filter_map(|ev| match ev {
                ChatEvent::Permission { tool, step, .. } => {
                    Some((tool.as_str(), step.label.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            asked,
            [
                ("Bash", "Ran rm notes.txt"),
                ("Write", "Wrote a.md"),
                ("AskUserQuestion", "Used AskUserQuestion"),
            ]
        );
        let Some(ChatEvent::Permission { questions, .. }) = events
            .iter()
            .filter(|e| matches!(e, ChatEvent::Permission { .. }))
            .nth(2)
        else {
            panic!()
        };
        assert_eq!(questions.as_ref().unwrap()[0]["options"][1]["label"], "Red");
        assert_eq!(
            labels(&reply),
            ["An MCP server asked for input; Orkivo declined it."]
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn plan_mode_switches_in_place_and_an_approved_plan_restores_the_mode() {
        let (mut s, server) = session(include_str!(
            "../../tests/fixtures/engine/claude/plan_exit.ndjson"
        ))
        .await;
        let mut c = chat();
        c.plan = true;
        c.runtime_mode = RuntimeMode::AutoAcceptEdits;
        let none = CancellationToken::new();
        let (r, _, events) = turn(&mut s, &mut c, "Plan the summary", &none, |ev| {
            if let ChatEvent::Permission { id, .. } = ev {
                answer_permission(id, true, None).unwrap();
            }
        })
        .await;
        r.unwrap();
        let Some(ChatEvent::Permission { step, detail, .. }) = events
            .iter()
            .find(|e| matches!(e, ChatEvent::Permission { .. }))
        else {
            panic!()
        };
        assert_eq!(
            (step.label.as_str(), detail.as_str()),
            ("Carry out the plan", "1. Read notes\n2. Write sum.md")
        );
        assert!(!c.plan);
        assert_eq!(s.mode, "acceptEdits");
        // Claude already left Plan, so the next turn sends no mode change.
        let (r, _, _) = turn(&mut s, &mut c, "Do it", &none, |_| {}).await;
        r.unwrap();
        server.finish().await;
    }

    #[tokio::test]
    async fn stop_interrupts_the_turn_and_keeps_the_process() {
        let (mut s, server) = session(include_str!(
            "../../tests/fixtures/engine/claude/interrupt.ndjson"
        ))
        .await;
        let mut c = chat();
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let (r, reply, _) = turn(&mut s, &mut c, "Run sleep 300", &cancel, |ev| {
            if matches!(ev, ChatEvent::Text { .. }) {
                stop.cancel();
            }
        })
        .await;
        assert_eq!(r.unwrap_err().to_string(), "Stopped.");
        assert_eq!(reply.text, "Waiting");
        assert!(s.healthy);
        let (r, reply, _) = turn(&mut s, &mut c, "Again", &CancellationToken::new(), |_| {}).await;
        r.unwrap();
        assert_eq!(reply.text, "Done.");
        server.finish().await;
    }

    #[tokio::test]
    async fn stop_denies_an_open_request_before_it_interrupts() {
        let (mut s, server) = session(concat!(
            r#"{"type":"expect_outbound","frame":{"type":"control_request","request_id":"o-1","request":{"subtype":"initialize","hooks":{}}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"control_response","response":{"subtype":"success","request_id":"o-1","response":{}}}}"#,
            "\n",
            r#"{"type":"expect_outbound","frame":{"type":"user","message":{"role":"user","content":"Go"},"parent_tool_use_id":null}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"rm -rf build"}}}}"#,
            "\n",
            r#"{"type":"expect_outbound","frame":{"type":"control_response","response":{"subtype":"success","request_id":"r1","response":{"behavior":"deny","message":"<any>","interrupt":false}}}}"#,
            "\n",
            r#"{"type":"expect_outbound","frame":{"type":"control_request","request_id":"o-2","request":{"subtype":"interrupt"}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"control_response","response":{"subtype":"success","request_id":"o-2","response":{}}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"s1"}}"#,
            "\n",
        ))
        .await;
        let mut c = chat();
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let (r, _, _) = turn(&mut s, &mut c, "Go", &cancel, |ev| {
            if matches!(ev, ChatEvent::Permission { .. }) {
                stop.cancel();
            }
        })
        .await;
        assert_eq!(r.unwrap_err().to_string(), "Stopped.");
        server.finish().await;
    }

    #[test]
    fn a_subagents_streamed_text_stays_out_of_the_reply() {
        let delta = |parent: Value| {
            json!({"type": "stream_event", "parent_tool_use_id": parent,
                "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "hi"}}})
        };
        assert!(matches!(&parse(&delta(Value::Null))[..], [Parsed::Text(t)] if t == "hi"));
        assert!(parse(&delta(json!("toolu_1"))).is_empty());
    }

    #[test]
    fn only_processes_without_live_tasks_count_toward_the_idle_limit() {
        let ids: Vec<String> = (0..5).map(|n| format!("c{n}")).collect();
        // Three with live tasks are not passed in: the one just parked is never evicted for them.
        assert_eq!(over_limit([(&ids[3], 9)].into_iter()), None);
        let spare = [(&ids[0], 4), (&ids[1], 2), (&ids[2], 7), (&ids[3], 9)];
        assert_eq!(over_limit(spare.into_iter()), Some("c1".into()));
        assert_eq!(over_limit(spare[..3].iter().copied()), None);
    }

    #[tokio::test]
    async fn a_waiting_process_that_exits_drops_its_tasks_and_pending_control_requests() {
        let (tx, inbound) = mpsc::channel(4);
        let (out, _) = wire::connect(
            tokio::io::empty(),
            tokio::io::sink(),
            CancellationToken::new(),
            None,
        );
        let tasks: Arc<Mutex<Vec<TaskInfo>>> = Arc::default();
        let waiters: Waiters = Arc::default();
        let (answer, answered) = oneshot::channel();
        waiters.lock().unwrap().insert("c-1".into(), answer);
        tx.send(
            json!({"type": "system", "subtype": "background_tasks_changed",
            "tasks": [{"task_id": "t1", "description": "sleep 300"}]}),
        )
        .await
        .unwrap();
        drop(tx); // the CLI exited
        let (_, healthy) = wait_idle(
            inbound,
            out,
            tasks.clone(),
            waiters.clone(),
            uuid::Uuid::new_v4().to_string(),
            CancellationToken::new(),
            Arc::new(Mutex::new((false, Instant::now()))),
        )
        .await;
        assert!(!healthy);
        assert!(tasks.lock().unwrap().is_empty(), "the reaper may end it");
        assert!(answered.await.is_err(), "a control request ends at once");
    }

    #[tokio::test]
    async fn stop_does_not_wait_for_a_reply_claude_started_while_the_chat_waited() {
        let (client, mut server) = tokio::io::duplex(1 << 16);
        let (read, write) = tokio::io::split(client);
        let (out, inbound) = wire::connect(read, write, CancellationToken::new(), None);
        let c = chat();
        park(&c, Session::connect(out, inbound, None, "default", 0));
        // Claude starts a reply of its own and never ends it.
        tokio::io::AsyncWriteExt::write_all(
            &mut server,
            b"{\"type\":\"stream_event\",\"event\":{\"type\":\"message_start\"}}\n",
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let stop = CancellationToken::new();
        stop.cancel();
        let taken = tokio::time::timeout(Duration::from_secs(5), take_idle(&c, 0, &stop))
            .await
            .expect("Stop waited for Claude's own reply");
        assert!(taken.is_none());
        assert!(!IDLE.lock().unwrap().contains_key(&c.id));
    }

    #[tokio::test]
    async fn stop_with_a_queued_steer_closes_the_process_so_the_message_never_runs() {
        let (mut s, server) = session(concat!(
            r#"{"type":"expect_outbound","frame":{"type":"control_request","request_id":"o-1","request":{"subtype":"initialize","hooks":{}}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"control_response","response":{"subtype":"success","request_id":"o-1","response":{}}}}"#,
            "\n",
            r#"{"type":"expect_outbound","frame":{"type":"user","message":{"role":"user","content":"Run"},"parent_tool_use_id":null}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Working"}},"session_id":"s1","parent_tool_use_id":null}}"#,
            "\n",
            r#"{"type":"expect_outbound","frame":{"type":"user","message":{"role":"user","content":"Also this"},"parent_tool_use_id":null}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"."}},"session_id":"s1","parent_tool_use_id":null}}"#,
            "\n",
            r#"{"type":"expect_outbound","frame":{"type":"control_request","request_id":"o-2","request":{"subtype":"interrupt"}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"control_response","response":{"subtype":"success","request_id":"o-2","response":{"still_queued":["Also this"]}}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"s1"}}"#,
            "\n",
        ))
        .await;
        let mut c = chat();
        let cancel = CancellationToken::new();
        let (steer_tx, mut steer) = mpsc::channel(1);
        let mut texts = 0;
        let mut reply = Message::default();
        let r = s
            .turn(
                &mut c,
                "Run",
                false,
                Instant::now(),
                &cancel,
                &mut steer,
                &mut reply,
                &mut vec![],
                &mut |ev| {
                    if matches!(ev, ChatEvent::Text { .. }) {
                        texts += 1;
                        if texts == 1 {
                            let (done, _) = oneshot::channel();
                            steer_tx.try_send(("Also this".into(), done)).unwrap();
                        } else {
                            cancel.cancel();
                        }
                    }
                },
            )
            .await;
        assert_eq!(r.unwrap_err().to_string(), "Stopped.");
        assert!(!s.healthy, "a parked process would run the queued message");
        server.finish().await;
    }

    #[tokio::test]
    async fn tasks_are_listed_and_stopped_and_a_reply_claude_starts_while_idle_is_kept() {
        let (mut s, server) = session(include_str!(
            "../../tests/fixtures/engine/claude/tasks.ndjson"
        ))
        .await;
        let mut c = chat();
        let (r, reply, _) = turn(
            &mut s,
            &mut c,
            "Start the dev server and the build",
            &CancellationToken::new(),
            |_| {},
        )
        .await;
        r.unwrap();
        assert_eq!(labels(&reply), ["Ran npm run dev"]);
        LIVE.lock().unwrap().insert(
            c.id.clone(),
            (s.out.clone(), s.tasks.clone(), s.waiters.clone()),
        );
        let ids = |list: Vec<TaskInfo>| list.into_iter().map(|t| t.id).collect::<Vec<_>>();
        assert_eq!(ids(tasks(&c.id)), ["b1", "b2"]);
        // Only a listed task can be stopped.
        stop_tasks(&c.id, Some("nope")).await.unwrap();
        stop_tasks(&c.id, Some("b1")).await.unwrap();

        // Waiting for the next message: the build ends, Claude replies by itself and asks to
        // run something, which nobody can answer, so it is denied.
        let handback = CancellationToken::new();
        let (_, closed) = mpsc::channel(1);
        let inbound = std::mem::replace(&mut s.inbound, closed);
        let reader = tokio::spawn(wait_idle(
            inbound,
            s.out.clone(),
            s.tasks.clone(),
            s.waiters.clone(),
            c.id.clone(),
            handback.clone(),
            Arc::new(Mutex::new((false, Instant::now()))),
        ));
        server.finish().await;
        let kept = async {
            while !LEFT.lock().unwrap().contains_key(&c.id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(5), kept)
            .await
            .unwrap();
        handback.cancel();
        reader.await.unwrap();
        assert!(tasks(&c.id).is_empty());
        assert_eq!(
            LEFT.lock().unwrap().remove(&c.id).unwrap(),
            ["The build finished."]
        );
        drop(s);
        LIVE.lock().unwrap().remove(&c.id);
    }

    #[tokio::test]
    async fn a_message_sent_while_replying_is_queued_and_compact_runs_as_a_turn() {
        let (mut s, server) = session(include_str!(
            "../../tests/fixtures/engine/claude/steer_compact.ndjson"
        ))
        .await;
        let mut c = chat();
        c.messages.push(Message {
            role: "user".into(),
            text: "Count from 1 to 40".into(),
            ..Default::default()
        });
        let (steer_tx, mut steer) = mpsc::channel(1);
        let mut answer = None;
        let mut reply = Message {
            role: "assistant".into(),
            ..Default::default()
        };
        let mut events = Vec::new();
        let none = CancellationToken::new();
        s.turn(
            &mut c,
            "Count from 1 to 40",
            true,
            Instant::now(),
            &none,
            &mut steer,
            &mut reply,
            &mut vec![],
            &mut |ev| {
                if matches!(ev, ChatEvent::Text { .. }) && answer.is_none() {
                    let (done, rx) = oneshot::channel();
                    steer_tx
                        .try_send(("Stop counting and reply with just: STEERED".into(), done))
                        .unwrap();
                    answer = Some(rx);
                }
                events.push(ev);
            },
        )
        .await
        .unwrap();
        answer.unwrap().await.unwrap().unwrap();
        // The queued message shows when Claude takes it: after the first reply ends.
        assert!(events.contains(&ChatEvent::Steer {
            text: "Stop counting and reply with just: STEERED".into()
        }));
        let got: Vec<(&str, &str, Option<&str>)> = c
            .messages
            .iter()
            .map(|m| (m.role.as_str(), m.text.as_str(), m.turn_id.as_deref()))
            .collect();
        assert_eq!(
            got,
            [
                ("user", "Count from 1 to 40", Some("u1")),
                ("assistant", "1\n2\n", Some("a1")),
                (
                    "user",
                    "Stop counting and reply with just: STEERED",
                    Some("u2")
                ),
            ]
        );
        assert_eq!(
            (reply.text.as_str(), reply.turn_id.as_deref()),
            ("STEERED", Some("a2"))
        );

        let mut compacted = Message::default();
        s.turn(
            &mut c,
            "/compact",
            false,
            Instant::now(),
            &none,
            &mut steer,
            &mut compacted,
            &mut vec![],
            &mut |_| {},
        )
        .await
        .unwrap();
        assert_eq!(
            c.messages.len(),
            3,
            "the compaction's echo names no message"
        );
        server.finish().await;
    }

    /// Requests from the chat view reach the process while it waits, through its reader.
    #[tokio::test]
    async fn rename_mcp_status_reconnect_and_rewind_reach_a_waiting_process() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (client_read, mut server_write) = tokio::io::duplex(1 << 16);
        let (server_read, client_write) = tokio::io::duplex(1 << 16);
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(server_read).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let v: Value = serde_json::from_str(&line).unwrap();
                let sub = v["request"]["subtype"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                log.lock().unwrap().push(sub.clone());
                let response = match sub.as_str() {
                    "initialize" => json!({"claude_code_version": "2.1.332"}),
                    "mcp_status" => {
                        json!({"mcpServers": [{"name": "docs", "status": "connected"}, {"name": "db", "status": "failed"}]})
                    }
                    "rewind_files" => json!({"canRewind": true, "skippedLinks": 0}),
                    _ => json!({}),
                };
                let mut out = success(&v["request_id"], response).to_string();
                out.push('\n');
                server_write.write_all(out.as_bytes()).await.unwrap();
            }
        });
        let (out, inbound) =
            wire::connect(client_read, client_write, CancellationToken::new(), None);
        let mut s = Session::connect(out, inbound, None, "default", 0);
        s.initialize().await.unwrap();
        let c = chat();
        LIVE.lock().unwrap().insert(
            c.id.clone(),
            (s.out.clone(), s.tasks.clone(), s.waiters.clone()),
        );
        park(&c, s);

        rename(&c.id, "s1", "Budget review").await.unwrap();
        assert_eq!(
            mcp_status(&c.id).await.unwrap(),
            [
                McpServer {
                    name: "docs".into(),
                    status: "connected".into()
                },
                McpServer {
                    name: "db".into(),
                    status: "failed".into()
                },
            ]
        );
        mcp_reconnect(&c.id, "db").await.unwrap();
        assert!(rewind(&c.id, "u2").await);
        assert_eq!(
            *seen.lock().unwrap(),
            [
                "initialize",
                "rename_session",
                "mcp_status",
                "mcp_reconnect",
                "rewind_files"
            ]
        );
        close_idle(Some(&c.id));
        LIVE.lock().unwrap().remove(&c.id);
        assert!(!rewind(&c.id, "u2").await, "no process, no checkpoints");
    }

    #[tokio::test]
    async fn a_failed_reply_is_reported_and_closes_the_process() {
        let (mut s, server) = session(concat!(
            r#"{"type":"expect_outbound","frame":{"type":"control_request","request_id":"o-1","request":{"subtype":"initialize","hooks":{}}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"control_response","response":{"subtype":"success","request_id":"o-1","response":{"claude_code_version":"2.1.337"}}}}"#,
            "\n",
            r#"{"type":"expect_outbound","frame":{"type":"user","message":{"role":"user","content":"hi"},"parent_tool_use_id":null}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"result","subtype":"success","is_error":true,"result":"Not logged in","session_id":"s1"}}"#,
            "\n"
        ))
        .await;
        let (r, _, _) = turn(&mut s, &mut chat(), "hi", &CancellationToken::new(), |_| {}).await;
        assert_eq!(r.unwrap_err().to_string(), "Not logged in");
        assert!(!s.healthy);
        server.finish().await;
    }

    #[tokio::test]
    async fn a_claude_older_than_the_floor_is_refused() {
        let (read, write, _server) = replay::serve(concat!(
            r#"{"type":"expect_outbound","frame":{"type":"control_request","request_id":"o-1","request":"<any>"}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"type":"control_response","response":{"subtype":"success","request_id":"o-1","response":{"claude_code_version":"2.1.300"}}}}"#,
            "\n"
        ));
        let (out, inbound) = wire::connect(read, write, CancellationToken::new(), None);
        let mut s = Session::connect(out, inbound, None, "default", 0);
        assert_eq!(s.initialize().await.unwrap_err().code(), "UNSUPPORTED");
    }

    #[test]
    fn args_follow_the_agent_sdk_and_keep_the_prompt_off_the_command_line() {
        let mut c = chat();
        c.session = Some("s1".into());
        c.model = "haiku".into();
        let a = args(&c, Some("/data/att"));
        for flag in [
            "--permission-prompt-tool=stdio",
            "--permission-mode=default",
            "--input-format",
        ] {
            assert!(a.iter().any(|x| x == flag), "{flag}");
        }
        assert!(
            a.windows(2)
                .any(|w| w == ["--append-system-prompt", CHART_HINT])
        );
        assert!(a.windows(2).any(|w| w == ["--add-dir", "/data/att"]));
        assert!(a.ends_with(&["--resume".into(), "s1".into()]));
        // A new conversation for a chat with earlier messages learns them in the system prompt;
        // the message (a `/skill` at its start) is left as it is.
        let mut new = c.clone();
        new.session = None;
        new.messages = vec![
            Message {
                role: "user".into(),
                text: "Budget is 5k".into(),
                ..Default::default()
            },
            Message {
                role: "assistant".into(),
                text: "Noted.".into(),
                ..Default::default()
            },
            Message {
                role: "user".into(),
                text: "/tidy the folder".into(),
                ..Default::default()
            },
        ];
        let system = args(&new, None);
        let system = &system[system
            .iter()
            .position(|x| x == "--append-system-prompt")
            .unwrap()
            + 1];
        assert!(
            system.starts_with(CHART_HINT)
                && system.contains("User: Budget is 5k\n\nAssistant: Noted.")
        );
        assert!(
            !system.contains("/tidy"),
            "the message being answered is not part of its recap"
        );
        assert!(a.iter().any(|x| x == "--replay-user-messages"));
        // After a revert or in a fork, the next process resumes up to a message and forks.
        let mut at = c.clone();
        at.resume_at = Some("a1".into());
        assert!(args(&at, None).ends_with(&[
            "--resume".into(),
            "s1".into(),
            "--resume-session-at".into(),
            "a1".into(),
            "--fork-session".into()
        ]));
        assert!(
            !a.iter()
                .any(|x| x == "--allow-dangerously-skip-permissions")
        );
        assert!(!a.iter().any(|x| x == "--strict-mcp-config"));
        // A `.cmd` CLI on Windows rejects arguments with line breaks.
        assert!(a.iter().all(|x| !x.contains(['\n', '\r'])));

        c.runtime_mode = RuntimeMode::FullAccess;
        c.mcp_off = true;
        let a = args(&c, None);
        assert!(a.iter().any(|x| x == "--permission-mode=bypassPermissions"));
        assert!(
            a.iter()
                .any(|x| x == "--allow-dangerously-skip-permissions")
        );
        assert!(a.iter().any(|x| x == "--strict-mcp-config"));
        c.plan = true;
        assert!(args(&c, None).iter().any(|x| x == "--permission-mode=plan"));
    }

    #[test]
    fn mode_and_plan_switch_in_place_but_full_access_needs_a_new_process() {
        let mut c = chat();
        let key = |c: &Chat| context_key(Path::new("/bin/claude"), c, None, None);
        let first = key(&c);
        c.plan = true;
        c.runtime_mode = RuntimeMode::Auto;
        assert_eq!(key(&c), first);
        c.runtime_mode = RuntimeMode::FullAccess;
        assert_ne!(key(&c), first);
        c.runtime_mode = RuntimeMode::default();
        c.effort = "high".into();
        assert_ne!(key(&c), first);
    }

    #[test]
    fn deny_and_allow_follow_the_permission_result_contract() {
        let input = json!({"file_path": "/x/a.md"});
        assert_eq!(
            permission_result("Write", &input, None, "default"),
            json!({"behavior": "deny", "message": DECLINED, "interrupt": false})
        );
        let allow = permission_result("Write", &input, Some(Value::Null), "default");
        assert_eq!(allow["updatedInput"], input);
        assert!(allow.get("updatedPermissions").is_none());
        let q = permission_result(
            "AskUserQuestion",
            &input,
            Some(json!({"Q?": "A"})),
            "default",
        );
        assert_eq!(q["updatedInput"]["answers"]["Q?"], "A");
        let plan = permission_result(
            "ExitPlanMode",
            &json!({"plan": "p"}),
            Some(Value::Null),
            "auto",
        );
        assert_eq!(
            plan["updatedPermissions"],
            json!([{"type": "setMode", "mode": "auto", "destination": "session"}])
        );
    }

    #[test]
    fn stream_json_is_parsed() {
        let lines = [
            r#"{"type":"system","subtype":"init","session_id":"s1","cwd":"/x","mcp_servers":[{"name":"ok","status":"connected"},{"name":"slow","status":"pending"}]}"#,
            r#"{"type":"system","subtype":"api_retry","attempt":1,"error_status":529,"error":"overloaded"}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}"#,
            r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hel"}}}"#,
            r#"{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","name":"Read","input":{"file_path":"/x/notes.txt"}},{"type":"tool_use","name":"mcp__dbhub__execute_sql","input":{}}]}}"#,
            r#"{"type":"assistant","parent_tool_use_id":"t9","message":{"content":[{"type":"tool_use","name":"Read","input":{}}]}}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"five_hour","utilization":0.42,"resetsAt":1700000000}}"#,
            r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","rateLimitType":"overage","utilization":0.9}}"#,
            r#"{"type":"result","subtype":"success","is_error":false,"result":"hello","session_id":"s1"}"#,
            r#"{"type":"result","subtype":"error_max_turns","is_error":true,"errors":["too many turns"],"session_id":"s1"}"#,
        ];
        let got: Vec<Parsed> = lines
            .iter()
            .flat_map(|l| parse(&serde_json::from_str(l).unwrap()))
            .collect();
        assert_eq!(
            got,
            vec![
                Parsed::Session("s1".into()),
                Parsed::Ready(vec!["slow".into()]),
                Parsed::Retry("overloaded, 529".into()),
                Parsed::Break,
                Parsed::Text("hel".into()),
                Parsed::Step(step("read", "Read notes.txt")),
                Parsed::Step(step("tool", "Used execute_sql (dbhub)")),
                Parsed::Limit(UsageLimit {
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
    fn ids_passed_back_as_arguments_are_plain_tokens() {
        let session =
            |id: &str| parse(&json!({"type": "result", "subtype": "success", "session_id": id}));
        assert_eq!(
            session("0b1c-2d_3e")[0],
            Parsed::Session("0b1c-2d_3e".into())
        );
        for bad in [
            "--dangerously-skip-permissions",
            "",
            "a b",
            "a\nb",
            &"a".repeat(129),
        ] {
            assert!(
                !session(bad).contains(&Parsed::Session(bad.into())),
                "{bad:?}"
            );
        }
        assert_eq!(cli_id(&json!({"uuid": "-p"}), "/uuid"), None);
    }

    /// As Claude Code 2.1.332 does when told to resume a conversation it no longer has.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_session_claude_cannot_load_is_dropped_for_a_recap() {
        use std::os::unix::fs::PermissionsExt;
        let bin = tempfile::tempdir().unwrap();
        std::fs::set_permissions(bin.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let exe = bin.path().join("claude");
        crate::provider::write_script(
            &exe,
            r#"#!/bin/sh
case " $* " in *" --resume "*)
  echo "No conversation found with session ID: gone" >&2
  echo '{"type":"result","subtype":"error_during_execution","is_error":true,"num_turns":0}'
  exit 1 ;;
esac
while read -r line; do
  echo '{"type":"control_response","response":{"subtype":"success","request_id":"o-1","response":{}}}'
done
"#,
        );
        let folder = tempfile::tempdir().unwrap();
        let mut c = chat();
        c.folder = folder.path().to_string_lossy().into_owned();
        c.session = Some("gone".into());
        c.resume_at = Some("a1".into());
        let e = Session::start(exe.clone(), None, &mut c, None, 0)
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("No conversation found"), "{e}");
        assert!(e.contains("new conversation with a recap"), "{e}");
        assert_eq!((&c.session, &c.resume_at), (&None, &None));
        // The next start no longer resumes, so it works.
        let s = Session::start(exe, None, &mut c, None, 0).await.unwrap();
        s.close().await;
    }

    #[tokio::test]
    async fn a_waiting_process_is_in_use_from_the_end_of_its_task_until_its_own_reply_ends() {
        let (tx, inbound) = mpsc::channel(8);
        let (out, _sent) = wire::connect(
            tokio::io::empty(),
            tokio::io::sink(),
            CancellationToken::new(),
            None,
        );
        let activity: Activity = Arc::new(Mutex::new((false, Instant::now())));
        let reader = tokio::spawn(wait_idle(
            inbound,
            out,
            Arc::default(),
            Arc::default(),
            uuid::Uuid::new_v4().to_string(),
            CancellationToken::new(),
            activity.clone(),
        ));
        let seen = |want: bool| {
            let activity = activity.clone();
            async move {
                while activity.lock().unwrap().0 != want {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        };
        let before = activity.lock().unwrap().1;
        tx.send(json!({"type": "system", "subtype": "background_tasks_changed", "tasks": []}))
            .await
            .unwrap();
        tx.send(json!({"type": "system", "subtype": "init", "session_id": "s1"}))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), seen(true))
            .await
            .unwrap();
        assert!(
            activity.lock().unwrap().1 > before,
            "the task's end counts as activity"
        );
        tx.send(json!({"type": "result", "subtype": "success", "result": "done"}))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), seen(false))
            .await
            .unwrap();
        reader.abort();
    }

    /// Lowering the mode reaches a waiting process at once; one that refuses it is ended.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_waiting_process_takes_a_new_mode_at_once_or_is_ended() {
        use std::os::unix::fs::PermissionsExt;
        let bin = tempfile::tempdir().unwrap();
        std::fs::set_permissions(bin.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let exe = bin.path().join("claude");
        let log = bin.path().join("modes");
        crate::provider::write_script(
            &exe,
            &format!(
                r#"#!/bin/sh
while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"mode":"plan"'*) echo "{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"error\",\"request_id\":\"$id\",\"error\":\"no\"}}}}" ;;
    *set_permission_mode*) printf '%s\n' "$line" | sed -n 's/.*"mode":"\([^"]*\)".*/\1/p' >> '{log}'
      echo "{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"success\",\"request_id\":\"$id\",\"response\":{{}}}}}}" ;;
    *) echo "{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"success\",\"request_id\":\"$id\",\"response\":{{}}}}}}" ;;
  esac
done
"#,
                log = log.display()
            ),
        );
        let folder = tempfile::tempdir().unwrap();
        let mut c = chat();
        c.folder = folder.path().to_string_lossy().into_owned();
        c.runtime_mode = RuntimeMode::AutoAcceptEdits;
        let s = Session::start(exe, None, &mut c, None, 0).await.unwrap();
        LIVE.lock().unwrap().insert(
            c.id.clone(),
            (s.out.clone(), s.tasks.clone(), s.waiters.clone()),
        );
        park(&c, s);
        c.runtime_mode = RuntimeMode::ApprovalRequired;
        apply_mode(&c).await;
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "default\n");
        assert_eq!(IDLE.lock().unwrap()[&c.id].session.mode, "default");
        c.plan = true;
        apply_mode(&c).await;
        assert!(
            !IDLE.lock().unwrap().contains_key(&c.id),
            "a refused mode ends the process"
        );
        close_idle(Some(&c.id));
    }

    /// A message to a chat whose session Claude no longer has gets its reply at once, from a
    /// new conversation that knows the chat (as Claude Code 2.1.332 refuses `--resume`).
    #[cfg(unix)]
    #[tokio::test]
    async fn a_session_claude_lost_is_replaced_within_the_same_message() {
        use crate::cli_chat::{create, get, save, send};
        use std::os::unix::fs::PermissionsExt;
        let data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        std::fs::set_permissions(bin.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let exe = bin.path().join("claude");
        crate::provider::write_script(
            &exe,
            r#"#!/bin/sh
case " $* " in *" --resume "*)
  echo "No conversation found with session ID: gone" >&2
  echo '{"type":"result","subtype":"error_during_execution","is_error":true,"num_turns":0}'
  exit 1 ;;
esac
case "$*" in *"User: Budget is 5k"*) knows=recap ;; *) knows=nothing ;; esac
while read -r line; do
  case "$line" in
    *'"initialize"'*) echo '{"type":"control_response","response":{"subtype":"success","request_id":"o-1","response":{"claude_code_version":"2.1.332"}}}' ;;
    *) echo '{"type":"system","subtype":"init","session_id":"s2"}'
       echo '{"type":"user","isReplay":true,"uuid":"e1","message":{"role":"user","content":"(echo)"}}'
       echo "{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"$knows\"}" ;;
  esac
done
"#,
        );
        let trusted = crate::provider::verify_executable(&exe).unwrap();
        let store = Store::open(&data.path().join("db")).await.unwrap();
        store
            .upsert_profile(
                ProviderKind::ClaudeCode,
                "Claude Code",
                trusted.path.to_str().unwrap(),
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
        let mut saved = get(dir, &c.id).unwrap();
        saved.session = Some("gone".into());
        saved.messages = vec![
            Message {
                role: "user".into(),
                text: "Budget is 5k".into(),
                ..Default::default()
            },
            Message {
                role: "assistant".into(),
                text: "Noted.".into(),
                ..Default::default()
            },
        ];
        save(dir, &saved).unwrap();
        let chat = send(
            &store,
            dir,
            &c.id,
            None,
            "/tidy the folder",
            &[],
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap();
        let reply = chat.messages.last().unwrap();
        assert_eq!(
            (reply.text.as_str(), reply.error.as_deref()),
            ("recap", None)
        );
        assert_eq!(chat.session.as_deref(), Some("s2"));
        close_idle(Some(&c.id));
    }

    /// A Claude Code older than Orkivo supports: the message is not sent and not kept, and the
    /// app gets `UNSUPPORTED`, to offer the update.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_message_to_a_cli_too_old_stays_unsent() {
        use crate::cli_chat::{create, get, send};
        use std::os::unix::fs::PermissionsExt;
        let data = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        std::fs::set_permissions(bin.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let exe = bin.path().join("claude");
        crate::provider::write_script(
            &exe,
            r#"#!/bin/sh
while read -r line; do
  echo '{"type":"control_response","response":{"subtype":"success","request_id":"o-1","response":{"claude_code_version":"1.0.0"}}}'
done
"#,
        );
        let trusted = crate::provider::verify_executable(&exe).unwrap();
        let store = Store::open(&data.path().join("db")).await.unwrap();
        store
            .upsert_profile(
                ProviderKind::ClaudeCode,
                "Claude Code",
                trusted.path.to_str().unwrap(),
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
        let e = send(
            &store,
            dir,
            &c.id,
            None,
            "hi",
            &[],
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .unwrap_err();
        assert_eq!(e.code(), "UNSUPPORTED");
        assert!(get(dir, &c.id).unwrap().messages.is_empty());
    }

    /// A stand-in for Claude's control protocol: each reply is its process id and some flags.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_claude_process_serves_messages_until_something_changes() {
        use crate::cli_chat::{create, send, set_mcp_off, set_memory};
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
init='{"type":"system","subtype":"init","session_id":"s1"}'
# As Claude Code does: a reply to a message starts with its echo; one it starts by itself has none.
echo='{"type":"user","isReplay":true,"uuid":"e1","message":{"role":"user","content":"(echo)"}}'
while read -r line; do
  case "$line" in
    *'"initialize"'*) echo '{"type":"control_response","response":{"subtype":"success","request_id":"o-1","response":{"claude_code_version":"2.1.332"}}}' ;;
    *'"interrupt"'*) echo '{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"s1"}' ;;
    *hang*) echo "$init"; echo "$echo" ;;
    *background*) echo "$init"; echo "$echo"; echo "{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"$$\"}"
      echo "$init"; echo '{"type":"result","subtype":"success","result":"The task finished."}' ;;
    *fail*) echo "$init"; echo "$echo"; echo '{"type":"result","subtype":"error","is_error":true,"result":"nope"}' ;;
    *) echo "$init"; echo "$echo"; echo "{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"$$$flags\"}" ;;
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
        let waiting = || IDLE.lock().unwrap().contains_key(&c.id);

        let first = ask("one", &go).await;
        assert!(!pid(&first).is_empty() && !first.text.contains("--resume"));
        assert_eq!(pid(&ask("two\nlines", &go).await), pid(&first));

        // Another setting or edited instructions: a new process that continues the session.
        set_mcp_off(dir, &c.id, true).unwrap();
        let off = ask("three", &go).await;
        assert_ne!(pid(&off), pid(&first));
        assert!(off.text.contains("--strict-mcp-config") && off.text.contains("--resume"));
        let read = crate::cli_chat::get_memory(dir, &c.id).unwrap();
        set_memory(dir, &c.id, &read, "Use metric units.").unwrap();
        let memory = ask("four", &go).await;
        assert_ne!(pid(&memory), pid(&off));

        // Stop interrupts the turn and keeps the process; a failed reply does not.
        let stop = CancellationToken::new();
        let (stopped, ()) = tokio::join!(ask("hang", &stop), async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            stop.cancel();
        });
        assert_eq!(
            (stopped.stopped, stopped.error),
            (true, None),
            "stopped, not failed"
        );
        assert!(waiting());
        assert_eq!(pid(&ask("five", &go).await), pid(&memory));
        assert!(ask("fail", &go).await.error.unwrap().contains("nope"));
        assert!(!waiting());

        // A reply Claude wrote by itself while the chat waited is saved before the next message.
        ask("background", &go).await;
        let after = send(&store, dir, &c.id, home, "after", &[], &go, |_| {})
            .await
            .unwrap();
        let texts: Vec<&str> = after.messages[after.messages.len() - 4..]
            .iter()
            .map(|m| m.text.as_str())
            .collect();
        assert_eq!(&texts[1..3], ["The task finished.", "after"]);

        let last = ask("six", &go).await;
        assert!(waiting());
        close_idle(Some(&c.id));
        assert_ne!(pid(&ask("seven", &go).await), pid(&last));
        close_idle(Some(&c.id));
    }

    /// G3 with the real Claude Code CLI (uses quota): a background task is listed, `stop_task`
    /// ends it, and closing the chat's waiting process ends another one. Run by hand:
    /// `ORKIVO_NATIVE_CLAUDE=$(which claude) cargo test -p orkivo-core native_claude_tasks -- --ignored`
    #[tokio::test]
    #[ignore = "runs the real Claude Code CLI and uses quota"]
    async fn native_claude_tasks() {
        let program =
            PathBuf::from(std::env::var("ORKIVO_NATIVE_CLAUDE").expect("ORKIVO_NATIVE_CLAUDE"));
        let dir = tempfile::tempdir().unwrap();
        let mut c = chat();
        c.model = "haiku".into();
        c.runtime_mode = RuntimeMode::FullAccess;
        c.folder = dir
            .path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let alive = |pat: &str| {
            let out = std::process::Command::new("pgrep")
                .args(["-f", pat])
                .output()
                .unwrap();
            !out.stdout.is_empty()
        };
        assert!(!alive("^sleep 30[23]$"), "end other `sleep 302/303` first");
        let mut s = Session::start(program, None, &mut c, None, 0)
            .await
            .unwrap();
        let none = CancellationToken::new();
        let background = |n: u32| {
            format!(
                "Use the Bash tool with run_in_background=true to run exactly: sleep {n}. Do not wait for it. Then reply with just: started"
            )
        };
        let (r, _, _) = turn(&mut s, &mut c, &background(302), &none, |_| {}).await;
        r.unwrap();
        LIVE.lock().unwrap().insert(
            c.id.clone(),
            (s.out.clone(), s.tasks.clone(), s.waiters.clone()),
        );
        assert_eq!(tasks(&c.id).len(), 1, "the task is listed");
        assert!(alive("^sleep 302$"));
        park(&c, s);
        stop_tasks(&c.id, None).await.unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(tasks(&c.id).is_empty(), "the list follows stop_task");
        assert!(!alive("^sleep 302$"), "stop_task ended it");

        let mut s = take_idle(&c, 0, &CancellationToken::new())
            .await
            .expect("still waiting");
        let (r, _, _) = turn(&mut s, &mut c, &background(303), &none, |_| {}).await;
        r.unwrap();
        assert!(alive("^sleep 303$"));
        park(&c, s);
        close_idle(Some(&c.id));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!alive("^sleep 303$"), "closing the chat ended its task");
    }

    /// G4 with the real Claude Code CLI (uses quota): a queued message, `rewind_files` restoring
    /// a file, a fork resumed at a reply, and `/compact`. Run by hand:
    /// `ORKIVO_NATIVE_CLAUDE=$(which claude) cargo test -p orkivo-core native_claude_thread_ops -- --ignored`
    #[tokio::test]
    #[ignore = "runs the real Claude Code CLI and uses quota"]
    async fn native_claude_thread_ops() {
        let program =
            PathBuf::from(std::env::var("ORKIVO_NATIVE_CLAUDE").expect("ORKIVO_NATIVE_CLAUDE"));
        let dir = tempfile::tempdir().unwrap();
        let mut c = chat();
        c.model = "haiku".into();
        c.runtime_mode = RuntimeMode::FullAccess;
        c.folder = dir
            .path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let file = dir.path().join("a.txt");
        let mut s = Session::start(program.clone(), None, &mut c, None, 0)
            .await
            .unwrap();
        let none = CancellationToken::new();
        let (steer_tx, mut steer) = mpsc::channel(1);
        let mut ask =
            async |s: &mut Session, c: &mut Chat, text: &str, steer_with: Option<&str>| {
                c.messages.push(Message {
                    role: "user".into(),
                    text: text.into(),
                    ..Default::default()
                });
                let mut reply = Message {
                    role: "assistant".into(),
                    ..Default::default()
                };
                let mut sent = None;
                s.turn(
                    c,
                    text,
                    true,
                    Instant::now(),
                    &none,
                    &mut steer,
                    &mut reply,
                    &mut vec![],
                    &mut |ev| {
                        if let (Some(t), ChatEvent::Text { .. }, None) = (steer_with, &ev, &sent) {
                            let (done, rx) = oneshot::channel();
                            steer_tx.try_send((t.to_owned(), done)).unwrap();
                            sent = Some(rx);
                        }
                    },
                )
                .await
                .unwrap();
                c.messages.push(reply);
            };
        ask(&mut s, &mut c, "Use the Write tool to create a.txt containing exactly: one. Then reply with just: done1", None).await;
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one");
        ask(
            &mut s,
            &mut c,
            "Use the Write tool to overwrite a.txt with exactly: two. Then count from 1 to 40, one number per line.",
            Some("Stop counting and reply with just: STEERED"),
        )
        .await;
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");
        assert!(
            c.messages
                .iter()
                .any(|m| m.role == "user" && m.text.contains("STEERED")),
            "the queued message is in the chat"
        );
        assert!(c.messages.last().unwrap().text.contains("STEERED"));
        let reply1 = c.messages[1].turn_id.clone().expect("reply id");
        let user2 = c.messages[2].turn_id.clone().expect("user message id");

        // Go back to the first reply: the file comes back, and a fork resumes there.
        LIVE.lock().unwrap().insert(
            c.id.clone(),
            (s.out.clone(), s.tasks.clone(), s.waiters.clone()),
        );
        park(&c, s);
        assert!(rewind(&c.id, &user2).await, "rewind_files");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "one");
        close_idle(Some(&c.id));
        c.resume_at = Some(reply1);
        c.messages.truncate(2);
        let mut s = Session::start(program, None, &mut c, None, 1)
            .await
            .unwrap();
        let first_session = c.session.clone();
        ask(&mut s, &mut c, "Without using tools: what was the last word you replied with before this message? Reply with that word only.", None).await;
        assert!(
            c.messages.last().unwrap().text.contains("done1"),
            "{}",
            c.messages.last().unwrap().text
        );
        assert_ne!(c.session, first_session, "the resume forked");
        assert_eq!(c.resume_at, None);

        let mut compacted = Message::default();
        s.turn(
            &mut c,
            "/compact",
            false,
            Instant::now(),
            &none,
            &mut steer,
            &mut compacted,
            &mut vec![],
            &mut |_| {},
        )
        .await
        .unwrap();
        s.close().await;
    }

    /// The real Claude Code CLI (uses the login's quota): allow, deny, a question, Plan and its
    /// exit, and Stop that keeps the process. Run by hand:
    /// `ORKIVO_NATIVE_CLAUDE=$(which claude) cargo test -p orkivo-core native_claude -- --ignored`
    #[tokio::test]
    #[ignore = "runs the real Claude Code CLI and uses quota"]
    async fn native_claude() {
        let program =
            PathBuf::from(std::env::var("ORKIVO_NATIVE_CLAUDE").expect("ORKIVO_NATIVE_CLAUDE"));
        let dir = tempfile::tempdir().unwrap();
        let mut c = chat();
        c.model = "haiku".into();
        c.folder = dir
            .path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let mut s = Session::start(program, None, &mut c, None, 0)
            .await
            .unwrap();
        let none = CancellationToken::new();
        let answer = |allow: bool| {
            move |ev: &ChatEvent| {
                if let ChatEvent::Permission { id, tool, .. } = ev {
                    let answers = (tool == "AskUserQuestion")
                        .then(|| HashMap::from([("Which color?".to_owned(), "Blue".to_owned())]));
                    answer_permission(id, allow, answers).unwrap();
                }
            }
        };

        let (r, reply, events) = turn(
            &mut s,
            &mut c,
            "Create denied.txt containing x with the Write tool.",
            &none,
            answer(false),
        )
        .await;
        r.unwrap();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ChatEvent::Permission { .. })),
            "{}",
            reply.text
        );
        assert!(!dir.path().join("denied.txt").exists());

        let (r, _, _) = turn(
            &mut s,
            &mut c,
            "Create allowed.txt containing x with the Write tool.",
            &none,
            answer(true),
        )
        .await;
        r.unwrap();
        assert!(dir.path().join("allowed.txt").exists());

        let (r, reply, events) = turn(&mut s, &mut c, "Use AskUserQuestion to ask me 'Which color?' with options Blue and Red, then reply with my answer only.", &none, answer(true)).await;
        r.unwrap();
        assert!(
            events.iter().any(
                |e| matches!(e, ChatEvent::Permission { tool, .. } if tool == "AskUserQuestion")
            )
        );
        assert!(reply.text.contains("Blue"), "{}", reply.text);

        c.plan = true;
        let (r, _, events) = turn(
            &mut s,
            &mut c,
            "Plan creating plan.txt containing hi, then exit plan mode.",
            &none,
            answer(true),
        )
        .await;
        r.unwrap();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, ChatEvent::Permission { tool, .. } if tool == "ExitPlanMode"))
        );
        assert!(!c.plan, "approving the plan leaves Plan");

        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let (r, _, _) = turn(&mut s, &mut c, "Write a 2000-word story.", &cancel, |ev| {
            if matches!(ev, ChatEvent::Text { .. }) {
                stop.cancel();
            }
        })
        .await;
        assert_eq!(r.unwrap_err().to_string(), "Stopped.");
        assert!(s.healthy, "the process survives Stop");
        let (r, reply, _) = turn(
            &mut s,
            &mut c,
            "Reply with exactly: orkivo ok",
            &none,
            |_| {},
        )
        .await;
        r.unwrap();
        assert!(reply.text.contains("orkivo ok"), "{}", reply.text);
        s.close().await;
    }
}
