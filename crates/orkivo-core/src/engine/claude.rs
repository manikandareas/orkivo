//! Claude Code driver (ADR 0024, docs/provider-engine.md §4.2, §5, §6): one `claude` process per
//! chat on stream-json with the control protocol, kept between replies (ADR 0020). Approvals and
//! questions arrive as `can_use_tool` and are answered in the chat; the runtime mode and Plan
//! switch through `set_permission_mode`; Stop interrupts the turn and keeps the process.
use super::{RuntimeMode, TaskInfo, version, wire};
use crate::cli_chat::{CHART_HINT, Chat, ChatEvent, Message, PENDING, Reply, Step, Wait};
use crate::inventory::cli_command;
use crate::provider::ProviderKind;
use crate::storage::Store;
use crate::usage::UsageLimit;
use crate::{Error, Result};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const MAX_REPLY: usize = 2 * 1024 * 1024;
const MAX_STEPS: usize = 200;
const DETAIL_CHARS: usize = 4000;
const TURN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long a control request (initialize, mode change) may take.
const CALL: Duration = Duration::from_secs(60);
/// How long an interrupted turn gets to report its end before the process is ended.
const STOP_WAIT: Duration = Duration::from_secs(5);
/// How long a Claude process waits for the chat's next message, and how many may wait at once.
const IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MAX_IDLE: usize = 3;
/// Set by a Claude Code that started Orkivo; it must not leak into the chat's process.
const LEAKED_ENV: [&str; 3] = [
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_ENTRYPOINT",
];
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
        "--append-system-prompt",
        CHART_HINT,
    ]
    .map(str::to_owned)
    .into();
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
}

impl Drop for Session {
    fn drop(&mut self) {
        // Its tasks end with the process (`wire::Process` kills what is left).
        self.tasks.lock().unwrap().clear();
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
        }
    }

    async fn start(
        program: PathBuf,
        home: Option<&str>,
        chat: &Chat,
        extra_dir: Option<&str>,
        key: u64,
    ) -> Result<Session> {
        let mut env = Vec::new();
        if let Some(h) = home {
            env.push((ProviderKind::ClaudeCode.home_env().to_owned(), h.to_owned()));
        }
        let spec = wire::Spec {
            program,
            args: args(chat, extra_dir),
            cwd: PathBuf::from(&chat.folder),
            env,
            env_remove: LEAKED_ENV.map(str::to_owned).to_vec(),
            #[cfg(unix)]
            registry: wire::registry::configured(),
            #[cfg(not(unix))]
            registry: None,
        };
        let (process, out, inbound) = wire::spawn(&spec, None)?;
        let mut s = Session::connect(out, inbound, Some(process), mode_name(chat), key);
        if let Err(e) = s.initialize().await {
            let why = s.exit_reason();
            s.close().await;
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
                Ok(v) if v["type"] != "control_request" && parse(&v).is_empty() => {}
                Ok(_) | Err(mpsc::error::TryRecvError::Disconnected) => return false,
                Err(mpsc::error::TryRecvError::Empty) => return self.healthy,
            }
        }
    }

    fn exit_reason(&self) -> String {
        let tail = self
            .process
            .as_ref()
            .map(|p| p.stderr_tail().join("\n"))
            .unwrap_or_default();
        let tail: String = tail.trim().chars().rev().take(2000).collect();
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
    /// limits Claude reported.
    #[allow(clippy::too_many_arguments)] // one turn's inputs; grouping them adds nothing.
    pub(crate) async fn turn(
        &mut self,
        chat: &mut Chat,
        text: &str,
        started: Instant,
        cancel: &CancellationToken,
        reply: &mut Message,
        limits: &mut Vec<UsageLimit>,
        emit: &mut impl FnMut(ChatEvent),
    ) -> Result<()> {
        self.out
            .send(json!({"type": "user", "message": {"role": "user", "content": text}, "parent_tool_use_id": null}))
            .await?;
        let mut st = TurnState::default();
        let plan_left = Arc::new(AtomicBool::new(false));
        let after_plan = runtime_name(chat.runtime_mode);
        let limit = tokio::time::sleep(TURN_TIMEOUT);
        tokio::pin!(limit);
        let outcome = loop {
            tokio::select! {
                v = self.inbound.recv() => {
                    let Some(v) = v else {
                        self.healthy = false;
                        break Err(Error::Io(self.exit_reason()));
                    };
                    if self.note_tasks(&v).await {
                        continue;
                    }
                    match v["type"].as_str() {
                        Some("control_request") => self.ask(&v, &mut st, &plan_left, after_plan, reply, emit),
                        Some("result") => {
                            self.show(&v, started, &mut st, reply, limits, chat, emit).await;
                            break match st.failed.take() {
                                Some(why) => {
                                    // After a failure (e.g. signed out) the next message starts clean.
                                    self.healthy = false;
                                    Err(Error::Io(why.chars().take(2000).collect()))
                                }
                                None => Ok(()),
                            };
                        }
                        _ => self.show(&v, started, &mut st, reply, limits, chat, emit).await,
                    }
                }
                () = cancel.cancelled() => {
                    self.stop(&st).await;
                    break Err(Error::Io("Stopped.".into()));
                }
                () = &mut limit => {
                    self.stop(&st).await;
                    break Err(Error::Io("The reply took longer than 30 minutes and was stopped.".into()));
                }
            }
        };
        // Requests still open are denied when their senders drop.
        forget(&st.asks);
        if plan_left.load(Ordering::SeqCst) {
            chat.plan = false;
            self.mode = after_plan;
        }
        if reply.text.trim().is_empty()
            && let Some(t) = st.final_text.take()
        {
            reply.text = t.chars().take(MAX_REPLY).collect();
            emit(ChatEvent::Text {
                text: reply.text.clone(),
            });
        }
        outcome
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
            if matches!(
                p,
                Parsed::Text(_) | Parsed::Step(_) | Parsed::Final(_) | Parsed::Failed(_)
            ) && !st.answered
                && let Some(w) = &mut reply.wait
            {
                st.answered = true;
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
                let questions = (tool == "AskUserQuestion")
                    .then(|| input.get("questions").cloned())
                    .flatten();
                let key = uuid::Uuid::new_v4().to_string();
                let (tx, rx) = oneshot::channel();
                PENDING.lock().unwrap().insert(key.clone(), tx);
                st.asks.push(key.clone());
                emit(ChatEvent::Permission {
                    id: key,
                    step: tool_step(&tool, &input),
                    tool: tool.clone(),
                    detail: detail.chars().take(DETAIL_CHARS).collect(),
                    questions,
                });
                let plan_left = plan_left.clone();
                tokio::spawn(async move {
                    let answer = rx.await.unwrap_or(None);
                    if tool == "ExitPlanMode" && answer.is_some() {
                        plan_left.store(true, Ordering::SeqCst);
                    }
                    let result = permission_result(&tool, &input, answer, after_plan);
                    let _ = out.send(success(&request_id, result)).await;
                });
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
    async fn stop(&mut self, st: &TurnState) {
        forget(&st.asks);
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
                    this.note_tasks(&v).await;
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
        if !ended {
            self.healthy = false;
        }
    }
}

#[derive(Default)]
struct TurnState {
    /// Open requests in `PENDING`.
    asks: Vec<String>,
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

/// A Claude process waiting for its chat's next message, read by `wait_idle` meanwhile.
/// The session stays here, so ending it never waits for the reader; the reader holds its
/// output while it waits.
struct Idle {
    session: Session,
    handback: CancellationToken,
    reader: tokio::task::JoinHandle<Reader>,
    chat_session: Option<String>,
    /// Order of parking: finds the oldest, and tells an expiry timer whether it is still its process.
    turn: u64,
}

impl Idle {
    fn has_tasks(&self) -> bool {
        !self.session.tasks.lock().unwrap().is_empty()
    }
}

/// What a waiting process's reader gives back: its output, and whether it is still usable.
type Reader = (mpsc::Receiver<Value>, bool);

static IDLE: LazyLock<Mutex<HashMap<String, Idle>>> = LazyLock::new(Default::default);

/// Each chat's latest process, for the task panel: where to send `stop_task`, and its tasks
/// (empty once the process ended).
type Live = (wire::Outbox, Arc<Mutex<Vec<TaskInfo>>>);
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
    chat_id: String,
    handback: CancellationToken,
) -> Reader {
    let mut busy = false;
    let mut healthy = true;
    loop {
        tokio::select! {
            biased;
            v = inbound.recv() => {
                let Some(v) = v else {
                    healthy = false;
                    break;
                };
                if note_tasks(&tasks, &v) {
                    continue;
                }
                match v["type"].as_str() {
                    Some("control_request") => {
                        let _ = out.send(answer_unasked(&v, false)).await;
                    }
                    Some("result") => {
                        busy = false;
                        if v["is_error"] == true {
                            healthy = false;
                        } else if let Some(text) = v["result"].as_str().filter(|t| !t.trim().is_empty()) {
                            let mut left = LEFT.lock().unwrap();
                            let replies = left.entry(chat_id.clone()).or_default();
                            if replies.len() < 20 {
                                replies.push(text.chars().take(MAX_REPLY).collect());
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
async fn take_idle(chat: &Chat, key: u64) -> Option<Session> {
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
    match tokio::time::timeout(TURN_TIMEOUT, reader).await {
        Ok(Ok((inbound, healthy))) => {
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
    let reader = tokio::spawn(wait_idle(
        inbound,
        session.out.clone(),
        session.tasks.clone(),
        chat.id.clone(),
        handback.clone(),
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
            },
        );
        let oldest = all
            .iter()
            .filter(|(_, i)| !i.has_tasks())
            .min_by_key(|(_, i)| i.turn)
            .map(|(k, _)| k.clone());
        (all.len() > MAX_IDLE)
            .then(|| all.remove(&oldest?))
            .flatten()
    };
    if let Some(i) = evicted {
        tokio::spawn(close_parked(i));
    }
    let id = chat.id.clone();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(IDLE_TIMEOUT).await;
            let expired = {
                let mut all = IDLE.lock().unwrap();
                match all.get(&id) {
                    Some(i) if i.turn == turn && i.has_tasks() => continue,
                    Some(i) if i.turn == turn => all.remove(&id),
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

/// Ends waiting Claude processes and their tasks: one chat's, or all (`None`).
pub fn close_idle(id: Option<&str>) {
    let mut all = IDLE.lock().unwrap();
    let gone: Vec<Idle> = match id {
        Some(id) => all.remove(id).into_iter().collect(),
        None => all.drain().map(|(_, i)| i).collect(),
    };
    // Dropping a session kills its process tree right away (`wire::Process`).
    for i in gone {
        i.reader.abort();
    }
}

/// Background tasks still running in the chat's Claude process.
pub fn tasks(chat_id: &str) -> Vec<TaskInfo> {
    LIVE.lock()
        .unwrap()
        .get(chat_id)
        .map(|(_, t)| t.lock().unwrap().clone())
        .unwrap_or_default()
}

/// Stops one listed task of the chat's Claude process, or all (`None`). Claude reports the end
/// in its task list.
pub async fn stop_tasks(chat_id: &str, task: Option<&str>) -> Result<()> {
    let Some((out, tasks)) = LIVE.lock().unwrap().get(chat_id).cloned() else {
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
#[allow(clippy::too_many_arguments)] // one turn's inputs; grouping them adds nothing.
pub(crate) async fn turn(
    store: &Store,
    chat: &mut Chat,
    home: Option<&str>,
    text: &str,
    extra_dir: Option<&str>,
    cancel: &CancellationToken,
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
    let session = take_idle(chat, key).await;
    // Replies Claude wrote by itself while the chat waited come before the new message.
    let left = LEFT.lock().unwrap().remove(&chat.id).unwrap_or_default();
    let at = chat.messages.len().saturating_sub(1);
    for (n, text) in left.into_iter().enumerate() {
        let message = Message {
            role: "assistant".into(),
            text,
            ..Default::default()
        };
        chat.messages.insert(at + n, message);
    }
    let mut session = match session {
        Some(s) => s,
        None => Session::start(program, home, chat, extra_dir, key).await?,
    };
    LIVE.lock().unwrap().insert(
        chat.id.clone(),
        (session.out.clone(), session.tasks.clone()),
    );
    if let Err(e) = session.set_mode(mode_name(chat)).await {
        session.close().await;
        return Err(e);
    }
    let mut limits = Vec::new();
    let outcome = session
        .turn(chat, text, started, cancel, reply, &mut limits, emit)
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
        let r = s
            .turn(
                chat,
                text,
                Instant::now(),
                cancel,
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
        LIVE.lock()
            .unwrap()
            .insert(c.id.clone(), (s.out.clone(), s.tasks.clone()));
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
            c.id.clone(),
            handback.clone(),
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
while read -r line; do
  case "$line" in
    *'"initialize"'*) echo '{"type":"control_response","response":{"subtype":"success","request_id":"o-1","response":{"claude_code_version":"2.1.332"}}}' ;;
    *'"interrupt"'*) echo '{"type":"result","subtype":"error_during_execution","is_error":true,"session_id":"s1"}' ;;
    *hang*) echo "$init" ;;
    *background*) echo "$init"; echo "{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"$$\"}"
      echo "$init"; echo '{"type":"result","subtype":"success","result":"The task finished."}' ;;
    *fail*) echo "$init"; echo '{"type":"result","subtype":"error","is_error":true,"result":"nope"}' ;;
    *) echo "$init"; echo "{\"type\":\"result\",\"subtype\":\"success\",\"result\":\"$$$flags\"}" ;;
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
        set_memory(dir, &c.id, "Use metric units.").unwrap();
        let memory = ask("four", &go).await;
        assert_ne!(pid(&memory), pid(&off));

        // Stop interrupts the turn and keeps the process; a failed reply does not.
        let stop = CancellationToken::new();
        let (stopped, ()) = tokio::join!(ask("hang", &stop), async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            stop.cancel();
        });
        assert!(stopped.error.unwrap().contains("Stopped"));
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
        let mut s = Session::start(program, None, &c, None, 0).await.unwrap();
        let none = CancellationToken::new();
        let background = |n: u32| {
            format!(
                "Use the Bash tool with run_in_background=true to run exactly: sleep {n}. Do not wait for it. Then reply with just: started"
            )
        };
        let (r, _, _) = turn(&mut s, &mut c, &background(302), &none, |_| {}).await;
        r.unwrap();
        LIVE.lock()
            .unwrap()
            .insert(c.id.clone(), (s.out.clone(), s.tasks.clone()));
        assert_eq!(tasks(&c.id).len(), 1, "the task is listed");
        assert!(alive("^sleep 302$"));
        park(&c, s);
        stop_tasks(&c.id, None).await.unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(tasks(&c.id).is_empty(), "the list follows stop_task");
        assert!(!alive("^sleep 302$"), "stop_task ended it");

        let mut s = take_idle(&c, 0).await.expect("still waiting");
        let (r, _, _) = turn(&mut s, &mut c, &background(303), &none, |_| {}).await;
        r.unwrap();
        assert!(alive("^sleep 303$"));
        park(&c, s);
        close_idle(Some(&c.id));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!alive("^sleep 303$"), "closing the chat ended its task");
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
        let mut s = Session::start(program, None, &c, None, 0).await.unwrap();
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
