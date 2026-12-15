//! Codex driver (ADR 0024, docs/provider-engine.md §4.1, §5, §6): one `codex app-server` per
//! login, one thread per chat, replies streamed as chat events, approvals and questions answered
//! in the chat, and Stop that interrupts the turn and ends the commands it started.
//!
//! Ported from T3 Code (MIT, © 2026 T3 Tools Inc.; see THIRD_PARTY_LICENSES.md):
//! `apps/server/src/orchestration-v2/Adapters/CodexAdapterV2.ts`.
use super::rpc::{Incoming, Rpc, RpcError};
use super::{
    McpServer, RuntimeMode, TaskInfo, append_reply, approval_detail, chat_questions, version, wire,
};
use crate::cli_chat::{Chat, ChatEvent, Message, PENDING, SteerRx, Step, TokenUsage};
use crate::provider::ProviderKind;
use crate::storage::Store;
use crate::{Error, Result};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const CALL: Duration = Duration::from_secs(60);
const STOP_CALL: Duration = Duration::from_secs(10);
/// An engine with no chat for this long is ended.
const IDLE: Duration = Duration::from_secs(5 * 60);
const TURN_LIMIT: Duration = Duration::from_secs(30 * 60);
const MAX_STEPS: usize = 200;

/// A running `codex app-server` for one login.
pub struct Engine {
    rpc: Rpc,
    /// `None` in replay tests.
    process: Option<wire::Process>,
    routes: Arc<Mutex<HashMap<String, mpsc::Sender<Incoming>>>>,
    /// Where `account/login/completed` goes while a sign-in waits for it.
    login: Login,
    /// Threads opened in this app-server: their background terminals live as long as it does.
    loaded: Mutex<HashSet<String>>,
    /// The loaded threads that stream their events here; a closed chat's thread leaves (it is
    /// unsubscribed), its terminals stay with `loaded`.
    subscribed: Mutex<HashSet<String>>,
    alive: Arc<AtomicBool>,
    used: Mutex<Instant>,
}

type Key = (PathBuf, Option<String>);
type Login = Arc<Mutex<Option<mpsc::Sender<Value>>>>;

/// What `account/read` says about a login, reduced to what the UI shows (docs §9: no email).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountStatus {
    pub signed_in: bool,
    /// `chatgpt`, `apiKey`, … as Codex names the login.
    pub kind: Option<String>,
    /// The ChatGPT plan, e.g. `plus`.
    pub plan: Option<String>,
}

/// The sign-in running now (one at a time, as for the PTY sign-in): Cancel ends it.
static SIGN_IN: LazyLock<Mutex<Option<CancellationToken>>> = LazyLock::new(Default::default);

/// Signs a login in through the app-server (docs §6.1, P5): `account/login/start` gives the
/// browser link, `open` opens it, and `account/login/completed` ends it. No code to paste; Orkivo
/// never sees the credentials. `home` is the account's `CODEX_HOME`, `None` for Codex's own.
pub async fn sign_in(
    store: &Store,
    home: Option<&str>,
    timeout: Duration,
    mut on_line: impl FnMut(String),
    open: impl FnOnce(&str) -> bool,
) -> Result<()> {
    let cancel = {
        let mut running = SIGN_IN.lock().unwrap();
        // Also while a cancelled one still ends (`account/login/cancel`): both would share the
        // engine's completion channel, and the first to end would take the other's.
        if running.is_some() {
            return Err(Error::Busy);
        }
        let c = CancellationToken::new();
        *running = Some(c.clone());
        c
    };
    // Cleared however this ends, also when the caller drops it.
    struct Running;
    impl Drop for Running {
        fn drop(&mut self) {
            SIGN_IN.lock().unwrap().take();
        }
    }
    let _running = Running;
    on_line("Starting Codex".into());
    let e = tokio::select! {
        e = engine(store, home) => e?,
        () = cancel.cancelled() => return Err(Error::Io("Sign-in cancelled.".into())),
    };
    e.sign_in(&cancel, timeout, &mut on_line, open).await
}

/// Cancels the running Codex sign-in, if any.
pub fn cancel_sign_in() {
    if let Some(c) = SIGN_IN.lock().unwrap().as_ref() {
        c.cancel();
    }
}

/// Whether the login is signed in, from the app-server's `account/read`.
pub async fn account_status(store: &Store, home: Option<&str>) -> Result<AccountStatus> {
    engine(store, home).await?.account().await
}

static ENGINES: LazyLock<tokio::sync::Mutex<HashMap<Key, Arc<Engine>>>> =
    LazyLock::new(Default::default);

/// The engine for this login, started on first use. `home`: the account's `CODEX_HOME`, `None`
/// for Codex's own login. The executable is the confirmed one, fingerprint re-checked.
pub async fn engine(store: &Store, home: Option<&str>) -> Result<Arc<Engine>> {
    let cmd = crate::inventory::cli_command(store, ProviderKind::Codex, home).await?;
    let program = PathBuf::from(cmd.as_std().get_program());
    let key = (program.clone(), home.map(str::to_owned));
    let alive = |all: &HashMap<Key, Arc<Engine>>| {
        all.get(&key)
            .filter(|e| e.alive.load(Ordering::SeqCst))
            .cloned()
    };
    if let Some(e) = alive(&*ENGINES.lock().await) {
        e.touch();
        return Ok(e);
    }
    // Started without the lock: a start takes up to a minute, and other logins (and Quit's
    // `close_all`) must not wait for it. A start that lost a race is dropped, ending its CLI.
    let e = Arc::new(Engine::start(program, home).await?);
    let mut all = ENGINES.lock().await;
    if let Some(won) = alive(&all) {
        won.touch();
        return Ok(won);
    }
    all.insert(key.clone(), e.clone());
    reap_when_idle(key, Arc::downgrade(&e));
    Ok(e)
}

/// The running engine for this login and whether it has the thread loaded. Never starts one:
/// background terminals end with their app-server, so without one there is nothing to list.
async fn running(home: Option<&str>, thread: &str) -> Option<Arc<Engine>> {
    let all = ENGINES.lock().await;
    all.iter()
        .find(|((_, h), e)| {
            h.as_deref() == home
                && e.alive.load(Ordering::SeqCst)
                && e.loaded.lock().unwrap().contains(thread)
        })
        .map(|(_, e)| e.clone())
}

/// The running engine for this login, if any.
async fn running_login(home: Option<&str>) -> Option<Arc<Engine>> {
    let all = ENGINES.lock().await;
    all.iter()
        .find(|((_, h), e)| h.as_deref() == home && e.alive.load(Ordering::SeqCst))
        .map(|(_, e)| e.clone())
}

/// Names the thread in Codex's own list too, while its app-server runs.
pub async fn rename(home: Option<&str>, thread: &str, name: &str) -> Result<()> {
    match running(home, thread).await {
        Some(e) => e.set_name(thread, name).await,
        None => Ok(()),
    }
}

/// The MCP servers of the login's running app-server; `None` when none runs.
pub async fn mcp_status(home: Option<&str>) -> Result<Option<Vec<McpServer>>> {
    match running_login(home).await {
        Some(e) => e.mcp_servers().await.map(Some),
        None => Ok(None),
    }
}

/// Reloads the MCP servers of the login's running app-server (Codex reloads all of them).
pub async fn mcp_reload(home: Option<&str>) -> Result<()> {
    match running_login(home).await {
        Some(e) => e.mcp_reload().await,
        None => Ok(()),
    }
}

/// Commands still running in the chat's thread (docs §6.6).
pub async fn tasks(home: Option<&str>, thread: &str) -> Vec<TaskInfo> {
    match running(home, thread).await {
        Some(e) => e.terminals(thread).await,
        None => vec![],
    }
}

/// The chat closed: its thread stops streaming to the engine (`thread/unsubscribe`, docs §8).
/// Its background terminals keep running and stay listed (codex-cli 0.177.4, verified
/// natively), so they still keep the engine; the next message resumes the thread.
pub async fn unsubscribe(home: Option<&str>, thread: &str) -> Result<()> {
    match running(home, thread).await {
        Some(e) => e.unsubscribe(thread).await,
        None => Ok(()),
    }
}

/// Ends one background terminal of the chat's thread, or all (`None`).
pub async fn stop_tasks(home: Option<&str>, thread: &str, process: Option<&str>) -> Result<()> {
    match running(home, thread).await {
        Some(e) => e.stop_terminals(thread, process).await,
        None => Ok(()),
    }
}

/// Ends every engine (Orkivo is quitting).
pub fn close_all() {
    if let Ok(mut all) = ENGINES.try_lock() {
        all.clear();
    }
}

fn reap_when_idle(key: Key, weak: Weak<Engine>) {
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(60)).await;
            let Some(e) = weak.upgrade() else { return };
            if !e.idle() {
                continue;
            }
            // Background terminals end with their app-server: one still running keeps it,
            // as live tasks keep a Claude process (docs §8).
            if e.alive.load(Ordering::SeqCst) && e.has_terminals().await {
                e.touch();
                continue;
            }
            let mut all = ENGINES.lock().await;
            // Checked again under the lock: a chat may have taken it meanwhile.
            if e.idle() && all.get(&key).is_some_and(|x| Arc::ptr_eq(x, &e)) {
                all.remove(&key);
                return;
            }
            if !e.alive.load(Ordering::SeqCst) {
                return;
            }
        }
    });
}

impl Engine {
    async fn start(program: PathBuf, home: Option<&str>) -> Result<Engine> {
        let spec = wire::Spec {
            program,
            args: vec!["app-server".into()],
            cwd: crate::work_dir(),
            env: home
                .map(|h| vec![(ProviderKind::Codex.home_env().to_owned(), h.to_owned())])
                .unwrap_or_default(),
            // Unset for the default login (docs §4.1); set again above for an account's folder.
            env_remove: ProviderKind::Codex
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
        let engine = Engine::connect(out, inbound, Some(process));
        if let Err(e) = engine.handshake().await {
            // Why Codex did not answer (a bad config.toml, a refused flag) is on its stderr.
            let why = match &engine.process {
                Some(p) => p.last_words(Duration::from_secs(1)).await,
                None => String::new(),
            };
            let why: String = why.chars().take(2000).collect();
            return Err(match e {
                Error::NotRunning if !why.is_empty() => Error::Io(why),
                Error::Io(m) if !why.is_empty() => Error::Io(format!("{m}\n{why}")),
                e => e,
            });
        }
        Ok(engine)
    }

    /// Wires an engine to a transport: a CLI's pipes, or a replay in tests.
    pub(crate) fn connect(
        out: wire::Outbox,
        inbound: mpsc::Receiver<Value>,
        process: Option<wire::Process>,
    ) -> Engine {
        let (rpc, incoming) = Rpc::start(out, inbound);
        let routes: Arc<Mutex<HashMap<String, mpsc::Sender<Incoming>>>> = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        let login = Login::default();
        tokio::spawn(route(
            incoming,
            routes.clone(),
            login.clone(),
            rpc.clone(),
            alive.clone(),
        ));
        Engine {
            rpc,
            process,
            routes,
            login,
            loaded: Mutex::default(),
            subscribed: Mutex::default(),
            alive,
            used: Mutex::new(Instant::now()),
        }
    }

    pub(crate) async fn handshake(&self) -> Result<()> {
        // Unused output deltas are opted out: a noisy command would otherwise fill the routing
        // queues while a Stop or steer waits for its answer.
        let init = self
            .rpc
            .request(
                "initialize",
                json!({
                    "clientInfo": {"name": "orkivo", "title": "Orkivo", "version": env!("CARGO_PKG_VERSION")},
                    "capabilities": {"experimentalApi": true, "optOutNotificationMethods": ["turn/diff/updated", "item/commandExecution/outputDelta", "item/fileChange/outputDelta", "process/outputDelta"]},
                }),
                CALL,
            )
            .await?;
        version::check(
            ProviderKind::Codex,
            init["userAgent"].as_str().unwrap_or(""),
        )?;
        self.rpc.notify("initialized", None).await
    }

    fn touch(&self) {
        *self.used.lock().unwrap() = Instant::now();
    }

    /// Exited, or with no turn, no sign-in and no use for `IDLE`.
    fn idle(&self) -> bool {
        !self.alive.load(Ordering::SeqCst)
            || (self.routes.lock().unwrap().is_empty()
                && self.login.lock().unwrap().is_none()
                && self.used.lock().unwrap().elapsed() > IDLE)
    }

    /// Whether a thread open here still runs a background terminal.
    async fn unsubscribe(&self, thread: &str) -> Result<()> {
        if !self.subscribed.lock().unwrap().remove(thread) {
            return Ok(());
        }
        self.rpc
            .request("thread/unsubscribe", json!({"threadId": thread}), STOP_CALL)
            .await?;
        Ok(())
    }

    /// A thread started, resumed or forked here: loaded, and streaming to this engine.
    fn opened(&self, thread: &str) {
        self.loaded.lock().unwrap().insert(thread.to_owned());
        self.subscribed.lock().unwrap().insert(thread.to_owned());
    }

    async fn has_terminals(&self) -> bool {
        let threads: Vec<String> = self.loaded.lock().unwrap().iter().cloned().collect();
        for thread in threads {
            if !self.terminals(&thread).await.is_empty() {
                return true;
            }
        }
        false
    }

    /// One request outside a turn (`model/list`, `account/rateLimits/read`, …).
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> std::result::Result<Value, RpcError> {
        self.touch();
        self.rpc.request(method, params, timeout).await
    }

    pub(crate) async fn account(&self) -> Result<AccountStatus> {
        let read = self.request("account/read", json!({}), CALL).await?;
        let a = &read["account"];
        let text = |v: &Value| v.as_str().map(|s| s.chars().take(40).collect::<String>());
        Ok(AccountStatus {
            signed_in: a.is_object(),
            kind: text(&a["type"]),
            plan: text(&a["planType"]),
        })
    }

    pub(crate) async fn sign_in(
        &self,
        cancel: &CancellationToken,
        timeout: Duration,
        on_line: &mut impl FnMut(String),
        open: impl FnOnce(&str) -> bool,
    ) -> Result<()> {
        let (tx, mut done) = mpsc::channel(4);
        *self.login.lock().unwrap() = Some(tx);
        let outcome = async {
            let started = self
                .request("account/login/start", json!({"type": "chatgpt"}), CALL)
                .await?;
            let (Some(url), Some(id)) = (started["authUrl"].as_str(), started["loginId"].as_str())
            else {
                return Err(Error::Io("Codex did not start a sign-in.".into()));
            };
            // Cancelled while Codex started it: no browser tab for a sign-in nobody wants.
            if cancel.is_cancelled() {
                let _ = self.request("account/login/cancel", json!({"loginId": id}), STOP_CALL).await;
                return Err(Error::Io("Sign-in cancelled.".into()));
            }
            // `open` checks the link before it opens it: one it refuses is neither shown nor waited for.
            if !open(url) {
                let _ = self.request("account/login/cancel", json!({"loginId": id}), STOP_CALL).await;
                return Err(Error::Io("Codex gave a sign-in link that is not on OpenAI's or ChatGPT's site.".into()));
            }
            on_line(format!("Sign in in your browser: {url}"));
            let limit = tokio::time::sleep(timeout);
            tokio::pin!(limit);
            loop {
                tokio::select! {
                    p = done.recv() => {
                        let Some(p) = p else {
                            return Err(Error::Io("Codex stopped unexpectedly.".into()));
                        };
                        // A completion without an id answers the only sign-in that runs.
                        if p["loginId"].as_str().is_some_and(|l| l != id) {
                            continue;
                        }
                        return match p["success"].as_bool() {
                            Some(true) => Ok(()),
                            _ => Err(Error::Io(
                                p["error"].as_str().unwrap_or("The sign-in did not finish.").chars().take(500).collect(),
                            )),
                        };
                    }
                    () = cancel.cancelled() => {
                        let _ = self.request("account/login/cancel", json!({"loginId": id}), STOP_CALL).await;
                        return Err(Error::Io("Sign-in cancelled.".into()));
                    }
                    () = &mut limit => {
                        let _ = self.request("account/login/cancel", json!({"loginId": id}), STOP_CALL).await;
                        return Err(Error::Io("The sign-in took too long and was cancelled.".into()));
                    }
                }
            }
        }
        .await;
        self.login.lock().unwrap().take();
        outcome
    }

    async fn set_name(&self, thread: &str, name: &str) -> Result<()> {
        self.rpc
            .request(
                "thread/name/set",
                json!({"threadId": thread, "name": name}),
                STOP_CALL,
            )
            .await?;
        Ok(())
    }

    async fn mcp_servers(&self) -> Result<Vec<McpServer>> {
        let list = self
            .rpc
            .request(
                "mcpServerStatus/list",
                json!({"detail": "toolsAndAuthOnly"}),
                CALL,
            )
            .await?;
        Ok(list["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| {
                Some(McpServer {
                    name: m["name"].as_str()?.chars().take(100).collect(),
                    status: m["runtimeStatus"]
                        .as_str()
                        .unwrap_or("notStarted")
                        .chars()
                        .take(40)
                        .collect(),
                })
            })
            .take(100)
            .collect())
    }

    async fn mcp_reload(&self) -> Result<()> {
        self.rpc
            .request("config/mcpServer/reload", Value::Null, CALL)
            .await?;
        Ok(())
    }

    /// A new thread with the chat's history, before `before` (a turn id) when given.
    pub(crate) async fn fork(&self, chat: &mut Chat, before: Option<&str>) -> Result<String> {
        self.touch();
        let (thread, _) = self.thread(chat).await?;
        let mut params = json!({"threadId": thread, "cwd": chat.folder, "excludeTurns": true});
        if let Some(b) = before {
            params["beforeTurnId"] = json!(b);
        }
        let forked = self.rpc.request("thread/fork", params, CALL).await?;
        let id = forked["thread"]["id"]
            .as_str()
            .ok_or_else(|| Error::Io("Codex did not fork the conversation.".into()))?
            .to_owned();
        self.opened(&id);
        Ok(id)
    }

    /// Drops turn `before` and every later turn from the chat's thread (files stay as they are).
    pub(crate) async fn revert(&self, chat: &mut Chat, before: &str) -> Result<()> {
        self.touch();
        let (thread, _) = self.thread(chat).await?;
        self.rpc
            .request(
                "thread/revert",
                json!({"threadId": thread, "beforeTurnId": before}),
                CALL,
            )
            .await?;
        Ok(())
    }

    /// Background terminals of a thread (experimental API).
    // shortcut: a Codex without `thread/backgroundTerminals/*` lists nothing here (Stop during
    // a reply still ends its commands); track `item/*` commands if such a Codex is supported.
    async fn terminals(&self, thread: &str) -> Vec<TaskInfo> {
        self.all_terminals(thread)
            .await
            .into_iter()
            .map(|t| TaskInfo {
                id: t.process.chars().take(128).collect(),
                label: t.command.chars().take(300).collect(),
            })
            .collect()
    }

    /// Every background terminal of the thread, page by page (`nextCursor`), at most
    /// `MAX_TERMINALS`; an error (a build without the API) lists none.
    async fn all_terminals(&self, thread: &str) -> Vec<Terminal> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut params = json!({"threadId": thread});
            if let Some(c) = &cursor {
                params["cursor"] = json!(c);
            }
            let Ok(page) = self
                .rpc
                .request("thread/backgroundTerminals/list", params, STOP_CALL)
                .await
            else {
                return out;
            };
            for t in page["data"].as_array().into_iter().flatten() {
                // Passed back to `terminate`: only the string ids Codex hands out.
                if let Some(process) = t["processId"].as_str() {
                    out.push(Terminal {
                        item: t["itemId"].as_str().unwrap_or_default().to_owned(),
                        process: process.to_owned(),
                        command: t["command"].as_str().unwrap_or_default().to_owned(),
                    });
                }
            }
            cursor = page["nextCursor"]
                .as_str()
                .filter(|c| !c.is_empty())
                .map(str::to_owned);
            if cursor.is_none() || out.len() >= MAX_TERMINALS {
                out.truncate(MAX_TERMINALS);
                return out;
            }
        }
    }

    async fn stop_terminals(&self, thread: &str, process: Option<&str>) -> Result<()> {
        let (method, params) = match process {
            Some(p) => (
                "thread/backgroundTerminals/terminate",
                json!({"threadId": thread, "processId": p}),
            ),
            None => (
                "thread/backgroundTerminals/clean",
                json!({"threadId": thread}),
            ),
        };
        self.rpc.request(method, params, STOP_CALL).await?;
        Ok(())
    }

    /// The chat's thread in this engine, resumed if the chat has one, otherwise started; with
    /// the model it runs.
    async fn thread(&self, chat: &mut Chat) -> Result<(String, bool)> {
        if let Some(id) = chat.session.clone() {
            if self.subscribed.lock().unwrap().contains(&id) {
                return Ok((id, false));
            }
            match self
                .rpc
                .request(
                    "thread/resume",
                    json!({"threadId": id, "cwd": chat.folder, "excludeTurns": true}),
                    CALL,
                )
                .await
            {
                Ok(_) => {
                    self.opened(&id);
                    return Ok((id, false));
                }
                // A thread Codex no longer has: a new one, which the turn gives a recap.
                Err(RpcError::Remote { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
        let mut params = json!({"cwd": chat.folder});
        if !chat.model.is_empty() {
            params["model"] = json!(chat.model);
        }
        let started = self.rpc.request("thread/start", params, CALL).await?;
        let id = started["thread"]["id"]
            .as_str()
            .ok_or_else(|| Error::Io("Codex did not start a conversation.".into()))?
            .to_owned();
        self.opened(&id);
        chat.session = Some(id.clone());
        Ok((id, true))
    }

    /// Runs one reply in the chat's thread, streaming it to `emit` and into `reply`. `text`
    /// `None` compacts the thread instead. A message from `steer` joins the running turn
    /// (`turn/steer`): the reply so far and the message are added to the chat, and the rest
    /// streams into `reply`.
    #[allow(clippy::too_many_arguments)] // one turn's inputs; grouping them adds nothing.
    pub(crate) async fn turn(
        &self,
        chat: &mut Chat,
        text: Option<&str>,
        skills: &[(String, String)],
        cancel: &CancellationToken,
        steer: &mut SteerRx,
        reply: &mut Message,
        emit: &mut impl FnMut(ChatEvent),
    ) -> Result<()> {
        self.touch();
        let stopped = || Error::Io("Stopped.".into());
        let (thread, new) = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(stopped()),
            t = self.thread(chat) => t?,
        };
        let (tx, rx) = mpsc::channel(256);
        let _route = Route::add(&self.routes, &thread, tx);
        let mut st = TurnState::default();
        let Some(text) = text else {
            // Its turn id comes with `turn/started`.
            self.rpc
                .request("thread/compact/start", json!({"threadId": thread}), CALL)
                .await?;
            return self
                .run_turn(&thread, chat, st, rx, cancel, steer, reply, emit)
                .await;
        };
        let mut params = mode_params(chat.runtime_mode);
        params["threadId"] = json!(thread);
        // A new thread for a chat with earlier messages (also one Codex could not resume)
        // learns them first.
        let text = match new
            .then(|| crate::cli_chat::recap_for_new_session(chat))
            .flatten()
        {
            Some(recap) => format!("{recap}{text}"),
            None => text.to_owned(),
        };
        params["input"] = turn_input(&text, skills);
        params["cwd"] = json!(chat.folder);
        params["summary"] = json!("auto");
        if !chat.model.is_empty() {
            params["model"] = json!(chat.model);
        }
        if !chat.effort.is_empty() {
            params["effort"] = json!(chat.effort);
        }
        // Sent on every turn, so turning Plan off also ends it in Codex (as T3 Code does). It
        // names a model, which the thread then keeps: "Account default" names the default.
        let model = if chat.model.is_empty() {
            self.default_model(&chat.folder).await?
        } else {
            chat.model.clone()
        };
        let mut settings = json!({"model": model});
        if !chat.effort.is_empty() {
            settings["reasoning_effort"] = json!(chat.effort);
        }
        params["collaborationMode"] = json!({
            "mode": if chat.plan { "plan" } else { "default" },
            "settings": settings,
        });
        // Stopped before the message went out: nothing reached Codex.
        if cancel.is_cancelled() {
            return Err(stopped());
        }
        let started = self.rpc.request("turn/start", params, CALL).await?;
        // Without its id the turn's end could never be told apart from another's.
        let Some(turn) = started["turn"]["id"].as_str() else {
            return Err(Error::Io("Codex did not start the reply.".into()));
        };
        st.turn = Some(turn.to_owned());
        self.run_turn(&thread, chat, st, rx, cancel, steer, reply, emit)
            .await
    }

    /// The model a new thread in `cwd` gets: the effective config's, else Codex's default.
    async fn default_model(&self, cwd: &str) -> Result<String> {
        let config = self
            .rpc
            .request("config/read", json!({"cwd": cwd}), CALL)
            .await?;
        if let Some(m) = config["config"]["model"].as_str().filter(|m| !m.is_empty()) {
            return Ok(m.to_owned());
        }
        let list = self.rpc.request("model/list", json!({}), CALL).await?;
        list["data"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|m| m["isDefault"] == true)
            .and_then(|m| m["model"].as_str().or(m["id"].as_str()))
            .map(str::to_owned)
            .ok_or_else(|| {
                Error::Io("Codex did not say which model to use; choose one for this chat.".into())
            })
    }

    /// Reads a started turn to its end.
    #[allow(clippy::too_many_arguments)] // one turn's state; grouping it adds nothing.
    async fn run_turn(
        &self,
        thread: &str,
        chat: &mut Chat,
        mut st: TurnState,
        mut rx: mpsc::Receiver<Incoming>,
        cancel: &CancellationToken,
        steer: &mut SteerRx,
        reply: &mut Message,
        emit: &mut impl FnMut(ChatEvent),
    ) -> Result<()> {
        let thread = thread.to_owned();
        let limit = tokio::time::sleep(TURN_LIMIT);
        tokio::pin!(limit);
        let outcome = loop {
            tokio::select! {
                msg = rx.recv() => {
                    let Some(msg) = msg else {
                        break Err(Error::Io("Codex stopped unexpectedly.".into()));
                    };
                    // Codex reaches a steered message at its next step and records it as a
                    // `userMessage` item (codex-cli 0.177.4, verified natively); output before that
                    // item still belongs to the reply that was running. The reply splits there.
                    if let Incoming::Notification { method, params } = &msg
                        && method == "item/started"
                        && params["item"]["type"] == "userMessage"
                        && params["turnId"].as_str() == st.turn.as_deref()
                        && st.steered.front().is_some_and(|t| *t == user_text(&params["item"]))
                        && let Some(text) = st.steered.pop_front()
                    {
                        let turn = st.turn.clone();
                        // Both parts belong to this turn: a revert goes before or after all of it.
                        let done_part = std::mem::replace(reply, Message {
                            role: "assistant".into(),
                            ..Default::default()
                        });
                        chat.messages.push(Message {
                            role: "assistant".into(),
                            turn_id: turn.clone(),
                            ..done_part
                        });
                        chat.messages.push(Message {
                            role: "user".into(),
                            text: text.clone(),
                            turn_id: turn,
                            ..Default::default()
                        });
                        emit(ChatEvent::Steer { text });
                        continue;
                    }
                    if let Some(done) = self.handle(msg, &mut st, reply, emit).await {
                        break done;
                    }
                }
                Some((text, done)) = steer.recv() => {
                    let Some(turn) = st.turn.clone() else {
                        let _ = done.send(Err(Error::Conflict("The reply has not started yet.".into())));
                        continue;
                    };
                    let sent = self
                        .rpc
                        .request(
                            "turn/steer",
                            json!({"threadId": thread, "expectedTurnId": turn, "input": [{"type": "text", "text": text}]}),
                            CALL,
                        )
                        .await
                        .map(drop)
                        .map_err(Error::from);
                    if sent.is_ok() {
                        st.steered.push_back(text);
                    }
                    let _ = done.send(sent);
                }
                () = cancel.cancelled() => {
                    self.stop(&thread, &mut st, &mut rx).await;
                    break Err(Error::Io("Stopped.".into()));
                }
                () = &mut limit => {
                    self.stop(&thread, &mut st, &mut rx).await;
                    break Err(Error::Io("The reply took longer than 30 minutes and was stopped.".into()));
                }
            }
        };
        // Questions still open are cancelled when their senders drop.
        forget(&st.asks);
        // Messages Codex took but never reached (the turn was stopped first) stay in the chat
        // as sent, after the reply, so nothing the user wrote disappears.
        for text in std::mem::take(&mut st.steered) {
            let done_part = std::mem::replace(
                reply,
                Message {
                    role: "assistant".into(),
                    ..Default::default()
                },
            );
            chat.messages.push(Message {
                role: "assistant".into(),
                turn_id: st.turn.clone(),
                ..done_part
            });
            chat.messages.push(Message {
                role: "user".into(),
                text: text.clone(),
                ..Default::default()
            });
            emit(ChatEvent::Steer { text });
        }
        // Idle time counts from the end of the turn, not its start.
        self.touch();
        if st.usage != TokenUsage::default() {
            reply.usage = Some(st.usage);
        }
        reply.turn_id = st.turn;
        outcome
    }

    /// Handles one frame of the turn; `Some` when the turn is over.
    async fn handle(
        &self,
        msg: Incoming,
        st: &mut TurnState,
        reply: &mut Message,
        emit: &mut impl FnMut(ChatEvent),
    ) -> Option<Result<()>> {
        let (id, method, p) = match msg {
            Incoming::Request { id, method, params } => (Some(id), method, params),
            Incoming::Notification { method, params } => (None, method, params),
        };
        // A turn that was stopped can still send frames while it ends; they are not this reply's.
        if let (Some(turn), Some(mine)) = (p["turnId"].as_str(), st.turn.as_deref())
            && turn != mine
        {
            if let Some(id) = id {
                let _ = refuse(&self.rpc, id, &method, true).await;
            }
            return None;
        }
        if let Some(id) = id {
            self.ask(id, &method, &p, st, reply, emit);
            return None;
        }
        let str_at = |ptr: &str| p.pointer(ptr).and_then(Value::as_str);
        match method.as_str() {
            // A compaction's turn: started by Codex, so its id comes here.
            "turn/started" if st.turn.is_none() => {
                st.turn = str_at("/turn/id").map(str::to_owned);
            }
            "item/started" if str_at("/item/type") == Some("contextCompaction") => {
                push_step(
                    reply,
                    emit,
                    crate::cli_chat::COMPACT_STEP,
                    "Compacted the conversation".into(),
                );
            }
            "turn/completed" if st.turn.is_some() && str_at("/turn/id") == st.turn.as_deref() => {
                return Some(match str_at("/turn/status") {
                    Some("completed") => Ok(()),
                    Some("interrupted") => Err(Error::Io("Stopped.".into())),
                    _ => Err(Error::Io(
                        str_at("/turn/error/message")
                            .map(|m| m.chars().take(2000).collect())
                            .or(st.failed.take())
                            .unwrap_or_else(|| "The reply failed.".into()),
                    )),
                });
            }
            "item/started" => self.item_started(&p["item"], st, reply, emit).await,
            "item/completed" if str_at("/item/type") == Some("fileChange") => {
                // Its paths were kept for an approval of it, which cannot come any more.
                if let Some(id) = str_at("/item/id") {
                    st.changes.remove(id);
                }
                for path in changed_paths(&p["item"]) {
                    push_step(reply, emit, "edit", format!("Edited {}", file_name(&path)));
                }
            }
            // A plan (Plan mode) streams like a message.
            "item/agentMessage/delta" | "item/plan/delta" => {
                let added = append_reply(&mut reply.text, str_at("/delta").unwrap_or_default());
                if !added.is_empty() {
                    emit(ChatEvent::Text { text: added.into() });
                }
            }
            "thread/tokenUsage/updated" => {
                // `last` is one model call; a reply can make several.
                let last = &p["tokenUsage"]["last"];
                let n = |k: &str| last[k].as_u64().unwrap_or(0);
                // Saturating: a bogus count from the CLI must not panic the reply.
                st.usage.input = st.usage.input.saturating_add(n("inputTokens"));
                st.usage.cached_input =
                    st.usage.cached_input.saturating_add(n("cachedInputTokens"));
                st.usage.output = st.usage.output.saturating_add(n("outputTokens"));
                st.usage.reasoning = st
                    .usage
                    .reasoning
                    .saturating_add(n("reasoningOutputTokens"));
            }
            "error" => {
                let message = str_at("/error/message").unwrap_or("Codex reported an error.");
                if p["willRetry"].as_bool() == Some(true) {
                    let short: String = message.chars().take(200).collect();
                    emit(ChatEvent::Waiting {
                        text: Some(format!("Codex is trying again ({short})")),
                    });
                } else {
                    st.failed = Some(message.chars().take(2000).collect());
                }
            }
            _ => {}
        }
        None
    }

    async fn item_started(
        &self,
        item: &Value,
        st: &mut TurnState,
        reply: &mut Message,
        emit: &mut impl FnMut(ChatEvent),
    ) {
        let str_at = |ptr: &str| item.pointer(ptr).and_then(Value::as_str);
        match str_at("/type") {
            Some("commandExecution") => {
                if let Some(id) = str_at("/id") {
                    st.commands.insert(id.to_owned());
                }
                let command = str_at("/commandActions/0/command")
                    .or(str_at("/command"))
                    .unwrap_or_default();
                push_step(reply, emit, "command", format!("Ran {command}"));
                // So a crash right after the start still finds the command (docs §8).
                if let Some(process) = &self.process {
                    process.track_now().await;
                }
            }
            Some("fileChange") => {
                if let Some(id) = str_at("/id") {
                    st.changes.insert(id.to_owned(), changed_paths(item));
                }
            }
            Some("webSearch") => push_step(
                reply,
                emit,
                "web",
                format!("Searched the web: {}", str_at("/query").unwrap_or_default()),
            ),
            Some("mcpToolCall") => push_step(
                reply,
                emit,
                "tool",
                format!(
                    "Used {} ({})",
                    str_at("/tool").unwrap_or_default(),
                    str_at("/server").unwrap_or_default()
                ),
            ),
            Some("agentMessage" | "plan")
                if !reply.text.is_empty() && !reply.text.ends_with("\n\n") =>
            {
                let gap = if reply.text.ends_with('\n') {
                    "\n"
                } else {
                    "\n\n"
                };
                reply.text.push_str(gap);
                emit(ChatEvent::Text { text: gap.into() });
            }
            _ => {}
        }
    }

    /// Shows a request from Codex in the chat; the user's answer (or none) goes back to Codex.
    fn ask(
        &self,
        id: Value,
        method: &str,
        p: &Value,
        st: &mut TurnState,
        reply: &mut Message,
        emit: &mut impl FnMut(ChatEvent),
    ) {
        let why = |p: &Value| {
            p["reason"]
                .as_str()
                .map(|r| format!("\n\nWhy: {r}"))
                .unwrap_or_default()
        };
        let (tool, step, detail, questions) = match method {
            "item/commandExecution/requestApproval" | "execCommandApproval" => {
                let command = match &p["command"] {
                    Value::Array(parts) => parts
                        .iter()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join(" "),
                    other => other.as_str().unwrap_or_default().to_owned(),
                };
                let mut notes = why(p);
                if let Some(cwd) = p["cwd"].as_str() {
                    notes.push_str(&format!("\nIn: {cwd}"));
                }
                (
                    "Command",
                    step("command", format!("Run {command}")),
                    approval_detail(&command, &notes),
                    None,
                )
            }
            "item/fileChange/requestApproval" | "applyPatchApproval" => {
                let mut paths: Vec<String> = p["itemId"]
                    .as_str()
                    .and_then(|i| st.changes.get(i).cloned())
                    .unwrap_or_default();
                if let Some(changes) = p["fileChanges"].as_object() {
                    paths.extend(changes.keys().cloned());
                }
                let detail = approval_detail(&paths.join("\n"), &why(p));
                ("Edit", step("edit", "Edit files"), detail, None)
            }
            "item/permissions/requestApproval" => {
                let permissions =
                    serde_json::to_string_pretty(&p["permissions"]).unwrap_or_default();
                (
                    "Permissions",
                    step("tool", "Use more permissions"),
                    approval_detail(&permissions, &why(p)),
                    None,
                )
            }
            "item/tool/requestUserInput" => {
                let Some(questions) = chat_questions(&p["questions"]) else {
                    let label = "Codex asked more than a chat can show; Orkivo declined it.";
                    push_step(reply, emit, "tool", label.into());
                    let rpc = self.rpc.clone();
                    let method = method.to_owned();
                    tokio::spawn(async move { refuse(&rpc, id, &method, false).await });
                    return;
                };
                (
                    "Question",
                    step("tool", "Answer a question"),
                    String::new(),
                    Some(questions),
                )
            }
            _ => {
                // MCP forms (elicitation) and anything newer: declined, and said so.
                if method == "mcpServer/elicitation/request" {
                    let label = "An MCP server asked for input; Orkivo declined it.".to_owned();
                    push_step(reply, emit, "tool", label);
                }
                let rpc = self.rpc.clone();
                let method = method.to_owned();
                tokio::spawn(async move { refuse(&rpc, id, &method, false).await });
                return;
            }
        };
        let key = uuid::Uuid::new_v4().to_string();
        let (tx, rx) = oneshot::channel();
        PENDING.lock().unwrap().insert(key.clone(), tx);
        st.asks.push(key.clone());
        emit(ChatEvent::Permission {
            id: key,
            tool: tool.into(),
            step,
            detail,
            questions,
        });
        let rpc = self.rpc.clone();
        let (method, p) = (method.to_owned(), p.clone());
        st.answering.push(tokio::spawn(async move {
            let _ = match rx.await {
                Ok(reply) => match answer(&method, &p, reply) {
                    Some(result) => rpc.respond(id, result).await,
                    None => refuse(&rpc, id, &method, false).await,
                },
                // Still open when the turn ended or was stopped (docs §6.3).
                Err(_) => refuse(&rpc, id, &method, true).await,
            };
        }));
    }

    /// Stop: interrupt the turn, then end the commands it started, which Codex keeps running
    /// after an interrupt (docs/provider-engine.md §8), and wait briefly for the turn to end.
    async fn stop(&self, thread: &str, st: &mut TurnState, rx: &mut mpsc::Receiver<Incoming>) {
        // Stop order (§8): open requests are answered first, then the turn is interrupted.
        forget(&st.asks);
        for answering in std::mem::take(&mut st.answering) {
            let _ = tokio::time::timeout(STOP_CALL, answering).await;
        }
        if let Some(turn) = &st.turn {
            let _ = self
                .rpc
                .request(
                    "turn/interrupt",
                    json!({"threadId": thread, "turnId": turn}),
                    STOP_CALL,
                )
                .await;
        }
        for t in self.all_terminals(thread).await {
            if st.commands.contains(&t.item) {
                let _ = self
                    .rpc
                    .request(
                        "thread/backgroundTerminals/terminate",
                        json!({"threadId": thread, "processId": t.process}),
                        STOP_CALL,
                    )
                    .await;
            }
        }
        let ended = async {
            while let Some(msg) = rx.recv().await {
                match msg {
                    // Nobody can answer it now: it would hold the turn open.
                    Incoming::Request { id, method, .. } => {
                        let _ = refuse(&self.rpc, id, &method, true).await;
                    }
                    Incoming::Notification { method, params }
                        if method == "turn/completed"
                            && params.pointer("/turn/id").and_then(Value::as_str)
                                == st.turn.as_deref() =>
                    {
                        return;
                    }
                    Incoming::Notification { .. } => {}
                }
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(5), ended).await;
    }
}

#[derive(Default)]
struct TurnState {
    turn: Option<String>,
    /// Commands this turn started (item ids), to end them on Stop.
    commands: HashSet<String>,
    /// File changes by item id, shown in an edit approval.
    changes: HashMap<String, Vec<String>>,
    /// Open questions in `PENDING`.
    asks: Vec<String>,
    /// The tasks that answer them, awaited on Stop so the answers go before the interrupt.
    answering: Vec<tokio::task::JoinHandle<()>>,
    failed: Option<String>,
    usage: TokenUsage,
    /// Steered messages Codex took but has not reached yet, oldest first.
    steered: VecDeque<String>,
}

/// How many background terminals of one thread Orkivo lists or looks through.
const MAX_TERMINALS: usize = 100;

/// One of a thread's background terminals.
struct Terminal {
    /// The command item that started it.
    item: String,
    process: String,
    command: String,
}

/// The text of a `userMessage` item.
fn user_text(item: &Value) -> String {
    item["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Keeps a thread's frames coming to one turn; removed when the turn ends.
struct Route(Arc<Mutex<HashMap<String, mpsc::Sender<Incoming>>>>, String);

impl Route {
    fn add(
        routes: &Arc<Mutex<HashMap<String, mpsc::Sender<Incoming>>>>,
        thread: &str,
        tx: mpsc::Sender<Incoming>,
    ) -> Route {
        routes.lock().unwrap().insert(thread.to_owned(), tx);
        Route(routes.clone(), thread.to_owned())
    }
}

impl Drop for Route {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

/// Sends each frame to the turn of its thread. A request no turn waits for is declined.
async fn route(
    mut incoming: mpsc::Receiver<Incoming>,
    routes: Arc<Mutex<HashMap<String, mpsc::Sender<Incoming>>>>,
    login: Login,
    rpc: Rpc,
    alive: Arc<AtomicBool>,
) {
    while let Some(msg) = incoming.recv().await {
        let params = match &msg {
            Incoming::Notification { params, .. } | Incoming::Request { params, .. } => params,
        };
        if let Incoming::Notification { method, params } = &msg
            && method == "account/login/completed"
        {
            let waiting = login.lock().unwrap().clone();
            if let Some(tx) = waiting {
                let _ = tx.send(params.clone()).await;
            }
            continue;
        }
        // The legacy approvals (`execCommandApproval`, `applyPatchApproval`) name the thread
        // `conversationId`.
        let to = ["threadId", "conversationId"]
            .iter()
            .find_map(|k| params.get(*k).and_then(Value::as_str))
            .and_then(|t| routes.lock().unwrap().get(t).cloned());
        let unsent = match to {
            Some(tx) => tx.send(msg).await.err().map(|e| e.0),
            None => Some(msg),
        };
        if let Some(Incoming::Request { id, method, .. }) = unsent {
            let _ = refuse(&rpc, id, &method, false).await;
        }
    }
    alive.store(false, Ordering::SeqCst);
    // Dropping the senders ends waiting turns and sign-ins now, not at their time limits.
    routes.lock().unwrap().clear();
    login.lock().unwrap().take();
}

/// Drops open questions from `PENDING`; their answering tasks then cancel them.
fn forget(asks: &[String]) {
    let mut pending = PENDING.lock().unwrap();
    for id in asks {
        pending.remove(id);
    }
}

/// The answer to a request the user allowed; `None` when there is no such answer.
fn answer(method: &str, p: &Value, reply: Option<Value>) -> Option<Value> {
    let reply = reply?;
    Some(match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            json!({"decision": "accept"})
        }
        "execCommandApproval" | "applyPatchApproval" => json!({"decision": "approved"}),
        "item/permissions/requestApproval" => {
            json!({"permissions": p["permissions"], "scope": "turn"})
        }
        "item/tool/requestUserInput" => {
            // The chat answers by question text (as for Claude); Codex wants question ids.
            let mut answers = serde_json::Map::new();
            for q in p["questions"].as_array().into_iter().flatten() {
                if let (Some(id), Some(text)) = (
                    q["id"].as_str(),
                    q["question"].as_str().and_then(|t| reply.get(t)?.as_str()),
                ) {
                    answers.insert(id.into(), json!({"answers": [text]}));
                }
            }
            json!({"answers": answers})
        }
        _ => return None,
    })
}

/// Declines a request; never approves. `cancel`: the turn is over or stopped, so the request
/// also ends it. Unknown requests get a JSON-RPC error.
async fn refuse(rpc: &Rpc, id: Value, method: &str, cancel: bool) -> Result<()> {
    let declined = match method {
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => {
            json!({"decision": if cancel { "cancel" } else { "decline" }})
        }
        "execCommandApproval" | "applyPatchApproval" if cancel => json!({"decision": "abort"}),
        "execCommandApproval" | "applyPatchApproval" => {
            json!({"decision": {"denied": {"rejection": "The user declined this in Orkivo."}}})
        }
        "item/permissions/requestApproval" => json!({"permissions": {}, "scope": "turn"}),
        "item/tool/requestUserInput" => json!({"answers": {}}),
        "mcpServer/elicitation/request" => json!({"action": "decline"}),
        _ => {
            return rpc
                .respond_error(id, -32601, "not supported by Orkivo")
                .await;
        }
    };
    rpc.respond(id, declined).await
}

/// `turn/start` input: the text, then each Skill the user picked (`UserInput::Skill`).
fn turn_input(text: &str, skills: &[(String, String)]) -> Value {
    let mut input = vec![json!({"type": "text", "text": text})];
    input.extend(
        skills
            .iter()
            .map(|(name, path)| json!({"type": "skill", "name": name, "path": path})),
    );
    Value::Array(input)
}

/// `turn/start` approval and sandbox settings for a runtime mode (T3 Code's table).
fn mode_params(mode: RuntimeMode) -> Value {
    match mode {
        RuntimeMode::ApprovalRequired => json!({
            "approvalPolicy": "untrusted", "approvalsReviewer": "user",
            "sandboxPolicy": {"type": "readOnly"},
        }),
        RuntimeMode::AutoAcceptEdits => json!({
            "approvalPolicy": "on-request", "approvalsReviewer": "user",
            "sandboxPolicy": {"type": "workspaceWrite"},
        }),
        RuntimeMode::Auto => json!({
            "approvalPolicy": "on-request", "approvalsReviewer": "auto_review",
            "sandboxPolicy": {"type": "workspaceWrite"},
        }),
        // `never` would also refuse MCP forms before Orkivo sees them.
        RuntimeMode::FullAccess => json!({
            "approvalPolicy": {"granular": {
                "mcp_elicitations": true, "request_permissions": false, "rules": false,
                "sandbox_approval": false, "skill_approval": false,
            }},
            "approvalsReviewer": "user",
            "sandboxPolicy": {"type": "dangerFullAccess"},
        }),
    }
}

fn changed_paths(item: &Value) -> Vec<String> {
    item["changes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|c| c["path"].as_str().map(str::to_owned))
        .collect()
}

fn file_name(path: &str) -> &str {
    // `dir/` names `dir`, not "".
    let path = path.trim_end_matches(['/', '\\']);
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn step(kind: &str, label: impl Into<String>) -> Step {
    Step {
        kind: kind.into(),
        label: label.into().chars().take(300).collect(),
    }
}

fn push_step(reply: &mut Message, emit: &mut impl FnMut(ChatEvent), kind: &str, label: String) {
    if reply.steps.len() < MAX_STEPS {
        let s = step(kind, label);
        reply.steps.push(s.clone());
        emit(ChatEvent::Step { step: s });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli_chat::answer_permission;
    use crate::engine::{replay, wire};

    #[test]
    fn skills_follow_the_text() {
        let input = turn_input("$tdd go", &[("tdd".into(), "/s/tdd/SKILL.md".into())]);
        assert_eq!(
            input,
            json!([
                {"type": "text", "text": "$tdd go"},
                {"type": "skill", "name": "tdd", "path": "/s/tdd/SKILL.md"},
            ])
        );
        assert_eq!(turn_input("hi", &[]).as_array().unwrap().len(), 1);
    }

    fn engine(transcript: &'static str) -> (Engine, replay::Server) {
        let (read, write, server) = replay::serve(transcript);
        let (out, inbound) = wire::connect(read, write, CancellationToken::new(), None);
        (Engine::connect(out, inbound, None), server)
    }

    fn chat(session: Option<&str>) -> Chat {
        Chat {
            id: uuid::Uuid::new_v4().to_string(),
            provider: ProviderKind::Codex,
            account_id: None,
            model: String::new(),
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

    /// One turn; `on` sees each event (and may answer it or cancel the turn).
    async fn turn(
        e: &Engine,
        chat: &mut Chat,
        text: &str,
        cancel: &CancellationToken,
        mut on: impl FnMut(&ChatEvent),
    ) -> (Result<()>, Message, Vec<ChatEvent>) {
        let mut reply = Message::default();
        let mut events = Vec::new();
        let (_steer_tx, mut steer) = mpsc::channel(1);
        let r = e
            .turn(
                chat,
                Some(text),
                &[],
                cancel,
                &mut steer,
                &mut reply,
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
    async fn a_reply_streams_its_text_and_steps_and_keeps_the_thread() {
        let (e, server) = engine(include_str!(
            "../../tests/fixtures/engine/codex/turn_text.ndjson"
        ));
        e.handshake().await.unwrap();
        let mut c = chat(None);
        let (r, reply, _) = turn(
            &e,
            &mut c,
            "Count the notes",
            &CancellationToken::new(),
            |_| {},
        )
        .await;
        r.unwrap();
        assert_eq!(reply.text, "Let me check.\n\nThere are 3.");
        assert_eq!(
            labels(&reply),
            [
                "Ran ls notes",
                "Searched the web: note counting",
                "Edited sum.md"
            ]
        );
        assert_eq!(c.session.as_deref(), Some("t1"));
        // Two model calls, summed.
        assert_eq!(
            reply.usage,
            Some(TokenUsage {
                input: 42021,
                cached_input: 32048,
                output: 80,
                reasoning: 5
            })
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn plan_mode_and_effort_go_with_each_turn_and_the_plan_shows_as_text() {
        let (e, server) = engine(include_str!(
            "../../tests/fixtures/engine/codex/plan_effort.ndjson"
        ));
        let mut c = chat(None);
        c.plan = true;
        c.effort = "high".into();
        let none = CancellationToken::new();
        let (r, reply, _) = turn(&e, &mut c, "Plan the notes summary", &none, |_| {}).await;
        r.unwrap();
        assert_eq!(
            reply.text,
            "Here is the plan.\n\n1. Read notes\n2. Write sum.md"
        );
        assert_eq!(reply.usage, None);
        // Turning Plan off sends the default mode, which ends Plan in Codex.
        c.plan = false;
        let (r, _, _) = turn(&e, &mut c, "Do it", &none, |_| {}).await;
        r.unwrap();
        server.finish().await;
    }

    #[tokio::test]
    async fn approvals_and_questions_are_answered_in_the_chat_and_never_approved_unasked() {
        let (e, server) = engine(include_str!(
            "../../tests/fixtures/engine/codex/approvals.ndjson"
        ));
        let mut c = chat(None);
        let (r, reply, events) = turn(&e, &mut c, "Tidy up", &CancellationToken::new(), |ev| {
            let ChatEvent::Permission { id, tool, .. } = ev else {
                return;
            };
            let answers = (tool == "Question")
                .then(|| HashMap::from([("Which color?".to_owned(), "Blue".to_owned())]));
            answer_permission(id, tool != "Command", answers).unwrap();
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
                ("Command", "Run /bin/zsh -lc \"rm notes.txt\""),
                ("Question", "Answer a question"),
                ("Edit", "Edit files"),
            ]
        );
        let ChatEvent::Permission {
            questions, detail, ..
        } = &events[1]
        else {
            panic!()
        };
        assert_eq!(questions.as_ref().unwrap()[0]["options"][1]["label"], "Red");
        assert!(detail.is_empty());
        let ChatEvent::Permission { detail, .. } = &events[2] else {
            panic!()
        };
        assert_eq!(detail, "/data/chat/a.md");
        assert_eq!(
            labels(&reply),
            ["An MCP server asked for input; Orkivo declined it."]
        );
        let answered = |ev: &ChatEvent| match ev {
            ChatEvent::Permission { id, .. } => !PENDING.lock().unwrap().contains_key(id),
            _ => true,
        };
        assert!(events.iter().all(answered));
        server.finish().await;
    }

    #[tokio::test]
    async fn stop_interrupts_and_ends_only_the_commands_of_this_turn() {
        let (e, server) = engine(include_str!(
            "../../tests/fixtures/engine/codex/interrupt.ndjson"
        ));
        let mut c = chat(None);
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let (r, reply, _) = turn(&e, &mut c, "Run sleep 300", &cancel, |ev| {
            if matches!(ev, ChatEvent::Text { .. }) {
                stop.cancel();
            }
        })
        .await;
        assert_eq!(r.unwrap_err().to_string(), "Stopped.");
        assert_eq!(reply.text, "Waiting");
        server.finish().await; // "earlier" (npm run dev) was not terminated
    }

    #[tokio::test]
    async fn stop_cancels_open_approvals_before_it_interrupts() {
        let (e, server) = engine(concat!(
            r#"{"type": "expect_outbound", "frame": {"id": 1, "method": "thread/start", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 1, "result": {"thread": {"id": "t1"}, "model": "m"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 2, "method": "config/read", "params": {"cwd": "/data/chat"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 2, "result": {"config": {"model": "m"}, "origins": {}}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 3, "method": "turn/start", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 3, "result": {"turn": {"id": "u1"}}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 0, "method": "item/commandExecution/requestApproval", "params": {"threadId": "t1", "turnId": "u1", "itemId": "c1", "command": "rm -rf build"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 0, "result": {"decision": "cancel"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 4, "method": "turn/interrupt", "params": {"threadId": "t1", "turnId": "u1"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 9, "method": "item/fileChange/requestApproval", "params": {"threadId": "t1", "turnId": "u1", "itemId": "f1"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 4, "result": {}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 5, "method": "thread/backgroundTerminals/list", "params": {"threadId": "t1"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 5, "result": {"data": []}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 9, "result": {"decision": "cancel"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"method": "turn/completed", "params": {"threadId": "t1", "turn": {"id": "u1", "status": "interrupted"}}}}"#,
            "\n",
        ));
        let mut c = chat(None);
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let (r, _, _) = turn(&e, &mut c, "clean up", &cancel, |ev| {
            if matches!(ev, ChatEvent::Permission { .. }) {
                stop.cancel();
            }
        })
        .await;
        assert_eq!(r.unwrap_err().to_string(), "Stopped.");
        server.finish().await;
    }

    #[tokio::test]
    async fn a_legacy_approval_reaches_the_chat_by_its_conversation_id() {
        let (e, server) = engine(concat!(
            r#"{"type": "expect_outbound", "frame": {"id": 1, "method": "thread/start", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 1, "result": {"thread": {"id": "t1"}, "model": "m"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 2, "method": "config/read", "params": {"cwd": "/data/chat"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 2, "result": {"config": {"model": "m"}, "origins": {}}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 3, "method": "turn/start", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 3, "result": {"turn": {"id": "u1"}}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 0, "method": "execCommandApproval", "params": {"conversationId": "t1", "callId": "c1", "command": ["rm", "-rf", "build"], "cwd": "/data/chat", "parsedCmd": []}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 0, "result": {"decision": "abort"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 4, "method": "turn/interrupt", "params": {"threadId": "t1", "turnId": "u1"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 4, "result": {}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 5, "method": "thread/backgroundTerminals/list", "params": {"threadId": "t1"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 5, "result": {"data": []}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"method": "turn/completed", "params": {"threadId": "t1", "turn": {"id": "u1", "status": "interrupted"}}}}"#,
            "\n",
        ));
        let mut c = chat(None);
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let mut asked = None;
        let (r, _, _) = turn(&e, &mut c, "clean up", &cancel, |ev| {
            if let ChatEvent::Permission { step, .. } = ev {
                asked = Some(step.label.clone());
                stop.cancel();
            }
        })
        .await;
        assert_eq!(asked.as_deref(), Some("Run rm -rf build"));
        assert_eq!(r.unwrap_err().to_string(), "Stopped.");
        server.finish().await;
    }

    #[tokio::test]
    async fn account_default_names_the_model_codex_would_pick_for_a_new_thread() {
        let (e, server) = engine(concat!(
            r#"{"type": "expect_outbound", "frame": {"id": 1, "method": "thread/start", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 1, "result": {"thread": {"id": "t1"}, "model": "m"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 2, "method": "config/read", "params": {"cwd": "/data/chat"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 2, "result": {"config": {"model": null}, "origins": {}}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 3, "method": "model/list", "params": {}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 3, "result": {"data": [{"model": "other", "isDefault": false}, {"model": "d1", "isDefault": true}]}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 4, "method": "turn/start", "params": {"approvalPolicy": "untrusted", "approvalsReviewer": "user", "sandboxPolicy": {"type": "readOnly"}, "threadId": "t1", "input": [{"type": "text", "text": "hi"}], "cwd": "/data/chat", "summary": "auto", "collaborationMode": {"mode": "plan", "settings": {"model": "d1"}}}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 4, "result": {"turn": {"id": "u1"}}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"method": "turn/completed", "params": {"threadId": "t1", "turn": {"id": "u1", "status": "completed"}}}}"#,
            "\n",
        ));
        let mut c = chat(None);
        c.plan = true;
        let (r, _, _) = turn(&e, &mut c, "hi", &CancellationToken::new(), |_| {}).await;
        r.unwrap();
        server.finish().await;
    }

    #[tokio::test]
    async fn frames_of_a_turn_that_is_still_ending_stay_out_of_the_next_reply() {
        let (e, server) = engine(concat!(
            r#"{"type": "expect_outbound", "frame": {"id": 1, "method": "thread/start", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 1, "result": {"thread": {"id": "t1"}, "model": "m"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 2, "method": "config/read", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 2, "result": {"config": {"model": "m"}, "origins": {}}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 3, "method": "turn/start", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 3, "result": {"turn": {"id": "u2"}}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"method": "item/agentMessage/delta", "params": {"threadId": "t1", "turnId": "u1", "itemId": "old", "delta": "stale "}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 7, "method": "item/commandExecution/requestApproval", "params": {"threadId": "t1", "turnId": "u1", "itemId": "c0", "command": "rm -rf build"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 7, "result": {"decision": "cancel"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"method": "item/agentMessage/delta", "params": {"threadId": "t1", "turnId": "u2", "itemId": "new", "delta": "fresh"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"method": "turn/completed", "params": {"threadId": "t1", "turn": {"id": "u2", "status": "completed"}}}}"#,
            "\n",
        ));
        let mut c = chat(None);
        let mut asked = false;
        let (r, reply, _) = turn(&e, &mut c, "hi", &CancellationToken::new(), |ev| {
            asked |= matches!(ev, ChatEvent::Permission { .. });
        })
        .await;
        r.unwrap();
        assert_eq!(reply.text, "fresh");
        assert!(!asked, "an approval of the old turn was shown");
        server.finish().await;
    }

    #[tokio::test]
    async fn a_turn_codex_starts_without_an_id_fails_at_once_and_a_stopped_one_never_starts() {
        let (e, server) = engine(concat!(
            r#"{"type": "expect_outbound", "frame": {"id": 1, "method": "thread/start", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 1, "result": {"thread": {"id": "t1"}, "model": "m"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 2, "method": "config/read", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 2, "result": {"config": {"model": "m"}, "origins": {}}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 3, "method": "turn/start", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 3, "result": {"turn": {}}}}"#,
            "\n",
        ));
        let mut c = chat(None);
        let (r, _, _) = tokio::time::timeout(
            Duration::from_secs(5),
            turn(&e, &mut c, "hi", &CancellationToken::new(), |_| {}),
        )
        .await
        .expect("the turn waited for an end it could not recognize");
        assert_eq!(r.unwrap_err().to_string(), "Codex did not start the reply.");
        let stopped = CancellationToken::new();
        stopped.cancel();
        let (r, _, _) = turn(&e, &mut c, "again", &stopped, |_| {}).await;
        assert_eq!(r.unwrap_err().to_string(), "Stopped.");
        server.finish().await;
    }

    #[tokio::test]
    async fn a_thread_codex_no_longer_has_restarts_with_a_recap() {
        let (e, server) = engine(concat!(
            r#"{"type": "expect_outbound", "frame": {"id": 1, "method": "thread/resume", "params": {"threadId": "gone", "cwd": "/data/chat", "excludeTurns": true}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 1, "error": {"code": -32600, "message": "thread not found"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 2, "method": "thread/start", "params": {"cwd": "/data/chat", "model": "m"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 2, "result": {"thread": {"id": "t2"}, "model": "m"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 3, "method": "turn/start", "params": {"approvalPolicy": "untrusted", "approvalsReviewer": "user", "sandboxPolicy": {"type": "readOnly"}, "threadId": "t2", "input": [{"type": "text", "text": "Earlier conversation in this chat (continued in a new session, so you have no memory of it):\n\nUser: Budget is 5k\n\nAssistant: Noted.\n\n---\n\nAnd now?"}], "cwd": "/data/chat", "summary": "auto", "model": "m", "collaborationMode": {"mode": "default", "settings": {"model": "m"}}}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 3, "result": {"turn": {"id": "u1"}}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"method": "turn/completed", "params": {"threadId": "t2", "turn": {"id": "u1", "status": "completed"}}}}"#,
            "\n",
        ));
        let mut c = chat(Some("gone"));
        c.model = "m".into();
        c.messages = vec![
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
                text: "And now?".into(),
                ..Default::default()
            },
        ];
        let (r, _, _) = turn(&e, &mut c, "And now?", &CancellationToken::new(), |_| {}).await;
        r.unwrap();
        assert_eq!(c.session.as_deref(), Some("t2"));
        server.finish().await;
    }

    #[tokio::test]
    async fn a_closed_chats_thread_is_unsubscribed_keeps_its_terminals_and_resumes_later() {
        let (e, server) = engine(concat!(
            r#"{"type": "expect_outbound", "frame": {"id": 1, "method": "thread/start", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 1, "result": {"thread": {"id": "t1"}, "model": "m"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 2, "method": "config/read", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 2, "result": {"config": {"model": "m"}, "origins": {}}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 3, "method": "turn/start", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 3, "result": {"turn": {"id": "u1"}}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"method": "turn/completed", "params": {"threadId": "t1", "turn": {"id": "u1", "status": "completed"}}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 4, "method": "thread/unsubscribe", "params": {"threadId": "t1"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 4, "result": {"status": "unsubscribed"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 5, "method": "thread/backgroundTerminals/list", "params": {"threadId": "t1"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 5, "result": {"data": [{"itemId": "c1", "processId": "36895", "command": "npm run dev"}]}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 6, "method": "thread/resume", "params": {"threadId": "t1", "cwd": "/data/chat", "excludeTurns": true}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 6, "result": {"thread": {"id": "t1"}, "model": "m"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 7, "method": "config/read", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 7, "result": {"config": {"model": "m"}, "origins": {}}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 8, "method": "turn/start", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 8, "result": {"turn": {"id": "u2"}}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"method": "turn/completed", "params": {"threadId": "t1", "turn": {"id": "u2", "status": "completed"}}}}"#,
            "\n",
        ));
        let mut c = chat(None);
        turn(
            &e,
            &mut c,
            "Start the dev server",
            &CancellationToken::new(),
            |_| {},
        )
        .await
        .0
        .unwrap();
        e.unsubscribe("t1").await.unwrap();
        // Closing again sends nothing: it is no longer subscribed.
        e.unsubscribe("t1").await.unwrap();
        // Its terminal still keeps the engine (the reaper asks this).
        assert!(e.has_terminals().await);
        // The next message resumes the thread, which subscribes it again.
        turn(&e, &mut c, "And now?", &CancellationToken::new(), |_| {})
            .await
            .0
            .unwrap();
        server.finish().await;
    }

    #[tokio::test]
    async fn stop_ends_this_turns_commands_on_every_page_of_terminals() {
        let (e, server) = engine(concat!(
            r#"{"type": "expect_outbound", "frame": {"id": 1, "method": "thread/start", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 1, "result": {"thread": {"id": "t1"}, "model": "m"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 2, "method": "config/read", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 2, "result": {"config": {"model": "m"}, "origins": {}}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 3, "method": "turn/start", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 3, "result": {"turn": {"id": "u1"}}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"method": "item/started", "params": {"threadId": "t1", "turnId": "u1", "item": {"type": "commandExecution", "id": "c1", "command": "npm run dev"}}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 4, "method": "turn/interrupt", "params": {"threadId": "t1", "turnId": "u1"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 4, "result": {}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 5, "method": "thread/backgroundTerminals/list", "params": {"threadId": "t1"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 5, "result": {"data": [{"itemId": "earlier", "processId": "111", "command": "vite"}, {"itemId": "odd", "processId": 7, "command": "x"}], "nextCursor": "p2"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 6, "method": "thread/backgroundTerminals/list", "params": {"threadId": "t1", "cursor": "p2"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 6, "result": {"data": [{"itemId": "c1", "processId": "222", "command": "npm run dev"}], "nextCursor": null}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 7, "method": "thread/backgroundTerminals/terminate", "params": {"threadId": "t1", "processId": "222"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 7, "result": {"terminated": true}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"method": "turn/completed", "params": {"threadId": "t1", "turn": {"id": "u1", "status": "interrupted"}}}}"#,
            "\n",
        ));
        let mut c = chat(None);
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let (r, _, _) = turn(&e, &mut c, "Run the dev server", &cancel, |ev| {
            if matches!(ev, ChatEvent::Step { .. }) {
                stop.cancel();
            }
        })
        .await;
        assert_eq!(r.unwrap_err().to_string(), "Stopped.");
        server.finish().await;
    }

    #[test]
    fn a_file_name_is_the_last_part_of_a_path() {
        assert_eq!(file_name("src/app.rs"), "app.rs");
        assert_eq!(file_name("C:\\x\\notes.md"), "notes.md");
        assert_eq!(file_name("build/"), "build");
    }

    #[tokio::test]
    async fn a_turn_ends_at_once_when_the_app_server_exits() {
        let (e, server) = engine(concat!(
            r#"{"type": "expect_outbound", "frame": {"id": 1, "method": "thread/start", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 1, "result": {"thread": {"id": "t1"}, "model": "m"}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 2, "method": "config/read", "params": {"cwd": "/data/chat"}}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 2, "result": {"config": {"model": "m"}, "origins": {}}}}"#,
            "\n",
            r#"{"type": "expect_outbound", "frame": {"id": 3, "method": "turn/start", "params": "<any>"}}"#,
            "\n",
            r#"{"type": "emit_inbound", "frame": {"id": 3, "result": {"turn": {"id": "u1"}}}}"#,
            "\n",
            r#"{"type": "runtime_exit"}"#,
        ));
        let mut c = chat(None);
        let ended = tokio::time::timeout(
            Duration::from_secs(5),
            turn(&e, &mut c, "hi", &CancellationToken::new(), |_| {}),
        )
        .await
        .expect("the turn waited for its time limit");
        assert_eq!(
            ended.0.unwrap_err().to_string(),
            "Codex stopped unexpectedly."
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn a_saved_thread_is_resumed_once_with_the_chats_mode_and_failures_are_reported() {
        let (e, server) = engine(include_str!(
            "../../tests/fixtures/engine/codex/resume_failed.ndjson"
        ));
        let mut c = chat(Some("t9"));
        c.runtime_mode = RuntimeMode::Auto;
        c.model = "gpt-6.2-sol".into();
        let (r, _, events) = turn(&e, &mut c, "Again", &CancellationToken::new(), |_| {}).await;
        assert_eq!(r.unwrap_err().to_string(), "You've hit your usage limit.");
        assert!(events.contains(&ChatEvent::Waiting {
            text: Some("Codex is trying again (Reconnecting)".into())
        }));
        // Same engine, same thread: no second resume.
        let (r, _, _) = turn(&e, &mut c, "Once more", &CancellationToken::new(), |_| {}).await;
        r.unwrap();
        server.finish().await;
    }

    #[tokio::test]
    async fn background_terminals_are_listed_and_stopped() {
        let (e, server) = engine(include_str!(
            "../../tests/fixtures/engine/codex/terminals.ndjson"
        ));
        let listed = e.terminals("t1").await;
        assert_eq!(
            listed,
            [TaskInfo {
                id: "69790".into(),
                label: "sleep 301".into()
            }]
        );
        e.stop_terminals("t1", Some("69790")).await.unwrap();
        assert!(e.terminals("t1").await.is_empty());
        e.stop_terminals("t1", None).await.unwrap();
        // A Codex without the experimental API lists nothing.
        assert!(e.terminals("t1").await.is_empty());
        server.finish().await;
    }

    #[tokio::test]
    async fn steer_compact_fork_revert_name_and_mcp_status_speak_the_app_server() {
        let (e, server) = engine(include_str!(
            "../../tests/fixtures/engine/codex/thread_ops.ndjson"
        ));
        let mut c = chat(Some("t1"));
        c.messages.push(Message {
            role: "user".into(),
            text: "Count from 1 to 60".into(),
            ..Default::default()
        });
        // A message sent while the reply runs joins the turn and splits the reply there.
        let (steer_tx, mut steer) = mpsc::channel(1);
        let mut answer = None;
        let mut reply = Message::default();
        let mut events = Vec::new();
        e.turn(
            &mut c,
            Some("Count from 1 to 60"),
            &[],
            &CancellationToken::new(),
            &mut steer,
            &mut reply,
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
        assert!(events.contains(&ChatEvent::Steer {
            text: "Stop counting and reply with just: STEERED".into()
        }));
        let roles: Vec<(&str, &str, Option<&str>)> = c
            .messages
            .iter()
            .map(|m| (m.role.as_str(), m.text.as_str(), m.turn_id.as_deref()))
            .collect();
        assert_eq!(
            roles,
            [
                ("user", "Count from 1 to 60", None),
                ("assistant", "1\n2\n3\n", Some("u3")),
                (
                    "user",
                    "Stop counting and reply with just: STEERED",
                    Some("u3")
                ),
            ]
        );
        assert_eq!(
            (reply.text.as_str(), reply.turn_id.as_deref()),
            ("STEERED", Some("u3"))
        );

        // A compaction runs as a turn Codex starts.
        let mut compacted = Message::default();
        e.turn(
            &mut c,
            None,
            &[],
            &CancellationToken::new(),
            &mut steer,
            &mut compacted,
            &mut |_| {},
        )
        .await
        .unwrap();
        assert_eq!(compacted.steps[0].kind, crate::cli_chat::COMPACT_STEP);
        assert_eq!(compacted.turn_id.as_deref(), Some("u4"));

        assert_eq!(e.fork(&mut c, Some("u2")).await.unwrap(), "t2");
        e.revert(&mut c, "u3").await.unwrap();
        e.set_name("t1", "Budget review").await.unwrap();
        let servers = e.mcp_servers().await.unwrap();
        assert_eq!(
            servers,
            [
                McpServer {
                    name: "docs".into(),
                    status: "connected".into()
                },
                McpServer {
                    name: "db".into(),
                    status: "notStarted".into()
                },
            ]
        );
        e.mcp_reload().await.unwrap();
        server.finish().await;
    }

    #[tokio::test]
    async fn sign_in_opens_the_link_and_ends_with_codex_report_or_cancel() {
        let (e, server) = engine(include_str!(
            "../../tests/fixtures/engine/codex/login.ndjson"
        ));
        let signed_out = AccountStatus {
            signed_in: false,
            kind: None,
            plan: None,
        };
        assert_eq!(e.account().await.unwrap(), signed_out);
        let long = Duration::from_secs(60);
        let none = CancellationToken::new();
        let mut lines = Vec::new();
        let mut opened = Vec::new();
        e.sign_in(&none, long, &mut |l| lines.push(l), |u| {
            opened.push(u.to_owned());
            true
        })
        .await
        .unwrap();
        assert_eq!(opened, ["https://auth.openai.com/oauth/authorize?state=s1"]);
        assert!(lines[0].contains("https://auth.openai.com/oauth/authorize?state=s1"));
        // The status keeps no email.
        assert_eq!(
            e.account().await.unwrap(),
            AccountStatus {
                signed_in: true,
                kind: Some("chatgpt".into()),
                plan: Some("plus".into())
            }
        );
        let denied = e
            .sign_in(&none, long, &mut |_| {}, |_| true)
            .await
            .unwrap_err();
        assert_eq!(denied.to_string(), "Login was denied.");
        // Cancel asks Codex to stop waiting for the browser.
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let cancelled = e
            .sign_in(&cancel, long, &mut |_| {}, |_| {
                stop.cancel();
                true
            })
            .await
            .unwrap_err();
        assert_eq!(cancelled.to_string(), "Sign-in cancelled.");
        server.finish().await;
    }

    #[tokio::test]
    async fn a_sign_in_link_orkivo_refuses_is_cancelled_and_never_shown() {
        let (e, server) = engine(concat!(
            r#"{"type":"expect_outbound","frame":{"id":1,"method":"account/login/start","params":{"type":"chatgpt"}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"id":1,"result":{"authUrl":"https://evil.example/login","loginId":"l7"}}}"#,
            "\n",
            r#"{"type":"expect_outbound","frame":{"id":2,"method":"account/login/cancel","params":{"loginId":"l7"}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"id":2,"result":{}}}"#,
            "\n",
        ));
        let mut lines = Vec::new();
        let r = tokio::time::timeout(
            Duration::from_secs(5),
            e.sign_in(
                &CancellationToken::new(),
                Duration::from_secs(900),
                &mut |l| lines.push(l),
                |_| false,
            ),
        )
        .await
        .expect("the sign-in waited for a link nobody opened");
        assert!(r.unwrap_err().to_string().contains("not on OpenAI"));
        assert!(lines.iter().all(|l| !l.contains("evil")), "{lines:?}");
        server.finish().await;
    }

    #[tokio::test]
    async fn a_sign_in_cancelled_while_codex_starts_it_opens_no_browser() {
        let (e, server) = engine(concat!(
            r#"{"type":"expect_outbound","frame":{"id":1,"method":"account/login/start","params":{"type":"chatgpt"}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"id":1,"result":{"authUrl":"https://auth.openai.com/oauth/authorize?state=s9","loginId":"l9"}}}"#,
            "\n",
            r#"{"type":"expect_outbound","frame":{"id":2,"method":"account/login/cancel","params":{"loginId":"l9"}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"id":2,"result":{}}}"#,
            "\n",
        ));
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut opened = Vec::new();
        let r = e
            .sign_in(&cancel, Duration::from_secs(60), &mut |_| {}, |u| {
                opened.push(u.to_owned());
                true
            })
            .await;
        assert_eq!(r.unwrap_err().to_string(), "Sign-in cancelled.");
        assert!(opened.is_empty());
        server.finish().await;
    }

    #[tokio::test]
    async fn a_codex_older_than_the_floor_is_refused() {
        let (e, _server) = engine(concat!(
            r#"{"type":"expect_outbound","frame":{"id":1,"method":"initialize","params":"<any>"}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"id":1,"result":{"userAgent":"orkivo/0.170.2 (Linux; x86_64)"}}}"#,
            "\n"
        ));
        assert_eq!(e.handshake().await.unwrap_err().code(), "UNSUPPORTED");
    }

    /// The real Codex CLI (uses the login's quota): a reply with low effort and its tokens, a
    /// declined command, Plan (nothing written), Stop during a running command, and resuming
    /// the thread in a new app-server. Run by hand:
    /// `ORKIVO_NATIVE_CODEX=$(which codex) cargo test -p orkivo-core native_codex -- --ignored`
    #[tokio::test]
    #[ignore = "runs the real Codex CLI and uses quota"]
    async fn native_codex() {
        let program =
            PathBuf::from(std::env::var("ORKIVO_NATIVE_CODEX").expect("ORKIVO_NATIVE_CODEX"));
        let dir = tempfile::tempdir().unwrap();
        let mut c = chat(None);
        c.folder = dir
            .path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let e = Engine::start(program.clone(), None).await.unwrap();
        let none = CancellationToken::new();

        c.effort = "low".into();
        let (r, reply, _) = turn(&e, &mut c, "Reply with exactly: orkivo ok", &none, |_| {}).await;
        r.unwrap();
        assert!(reply.text.contains("orkivo ok"), "{}", reply.text);
        assert!(
            reply.usage.is_some_and(|u| u.input > 0 && u.output > 0),
            "{:?}",
            reply.usage
        );

        let (r, _, events) = turn(
            &e,
            &mut c,
            "Create denied.txt containing x with a shell command.",
            &none,
            |ev| {
                if let ChatEvent::Permission { id, .. } = ev {
                    answer_permission(id, false, None).unwrap();
                }
            },
        )
        .await;
        r.unwrap();
        assert!(
            events
                .iter()
                .any(|ev| matches!(ev, ChatEvent::Permission { .. }))
        );
        assert!(!dir.path().join("denied.txt").exists());

        c.plan = true;
        let (r, reply, _) = turn(&e, &mut c, "Create plan.txt containing hi.", &none, |ev| {
            if let ChatEvent::Permission { id, .. } = ev {
                answer_permission(id, true, None).unwrap();
            }
        })
        .await;
        r.unwrap();
        assert!(!reply.text.trim().is_empty());
        assert!(
            !dir.path().join("plan.txt").exists(),
            "Plan mode wrote a file"
        );
        c.plan = false;

        let sleeping = || {
            let out = std::process::Command::new("pgrep")
                .args(["-f", "^sleep 300$"])
                .output()
                .unwrap();
            !out.stdout.is_empty()
        };
        assert!(!sleeping(), "end other `sleep 300` processes first");
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let (r, _, _) = turn(
            &e,
            &mut c,
            "Run the shell command `sleep 300` and wait for it.",
            &cancel,
            |ev| {
                if let ChatEvent::Permission { id, .. } = ev {
                    answer_permission(id, true, None).unwrap();
                }
                if let ChatEvent::Step { step } = ev
                    && step.label.contains("sleep 300")
                {
                    let stop = stop.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        stop.cancel();
                    });
                }
            },
        )
        .await;
        assert_eq!(r.unwrap_err().to_string(), "Stopped.");
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!sleeping(), "the command outlived Stop");
        drop(e);

        let e = Engine::start(program, None).await.unwrap();
        let (r, reply, _) = turn(
            &e,
            &mut c,
            "What exact text did you reply with first?",
            &none,
            |_| {},
        )
        .await;
        r.unwrap();
        assert!(
            reply.text.contains("orkivo ok"),
            "resume lost the thread: {}",
            reply.text
        );
    }

    /// G3 with the real Codex CLI (uses quota): a command left running is listed, `terminate`
    /// ends it, and ending the engine ends another one. Run by hand:
    /// `ORKIVO_NATIVE_CODEX=$(which codex) cargo test -p orkivo-core native_codex_terminals -- --ignored`
    #[tokio::test]
    #[ignore = "runs the real Codex CLI and uses quota"]
    async fn native_codex_terminals() {
        let program =
            PathBuf::from(std::env::var("ORKIVO_NATIVE_CODEX").expect("ORKIVO_NATIVE_CODEX"));
        let dir = tempfile::tempdir().unwrap();
        let mut c = chat(None);
        c.runtime_mode = RuntimeMode::FullAccess;
        c.effort = "low".into();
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
        assert!(!alive("sleep 30[45]"), "end other `sleep 304/305` first");
        let e = Engine::start(program, None).await.unwrap();
        let none = CancellationToken::new();
        let background = |n: u32| {
            format!(
                "Start the shell command `sleep {n}` so that it keeps running in the background as a background terminal, and do not wait for it to finish. Then reply with just: started"
            )
        };
        let (r, _, _) = turn(&e, &mut c, &background(304), &none, |_| {}).await;
        r.unwrap();
        let thread = c.session.clone().unwrap();
        let listed = e.terminals(&thread).await;
        assert_eq!(listed.len(), 1, "{listed:?}");
        e.stop_terminals(&thread, Some(&listed[0].id))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!alive("sleep 304"), "terminate ended it");

        let (r, _, _) = turn(&e, &mut c, &background(305), &none, |_| {}).await;
        r.unwrap();
        assert!(alive("sleep 305"));
        drop(e);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!alive("sleep 305"), "ending the engine ended its terminal");
    }

    /// G4 with the real Codex CLI (uses quota): steer, fork before a turn, revert, compact,
    /// rename and MCP status. Run by hand:
    /// `ORKIVO_NATIVE_CODEX=$(which codex) cargo test -p orkivo-core native_codex_thread_ops -- --ignored`
    #[tokio::test]
    #[ignore = "runs the real Codex CLI and uses quota"]
    async fn native_codex_thread_ops() {
        let program =
            PathBuf::from(std::env::var("ORKIVO_NATIVE_CODEX").expect("ORKIVO_NATIVE_CODEX"));
        let dir = tempfile::tempdir().unwrap();
        let mut c = chat(None);
        c.effort = "low".into();
        c.folder = dir
            .path()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let e = Engine::start(program, None).await.unwrap();
        let none = CancellationToken::new();
        let (steer_tx, mut steer) = mpsc::channel(1);
        let mut ask = async |c: &mut Chat, text: &str, steer_with: Option<&str>| {
            let mut reply = Message {
                role: "assistant".into(),
                ..Default::default()
            };
            let mut sent = None;
            e.turn(
                c,
                Some(text),
                &[],
                &none,
                &mut steer,
                &mut reply,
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
        ask(&mut c, "Reply with just: one", None).await;
        ask(&mut c, "Reply with just: two", None).await;
        ask(
            &mut c,
            "Count from 1 to 60, one number per line.",
            Some("Stop counting and reply with just: STEERED"),
        )
        .await;
        assert!(
            c.messages.last().unwrap().text.contains("STEERED"),
            "{:?}",
            c.messages
        );
        let (t2, t3) = (
            c.messages[1].turn_id.clone().unwrap(),
            c.messages.last().unwrap().turn_id.clone().unwrap(),
        );

        let mut fork = c.clone();
        fork.session = Some(e.fork(&mut c, Some(&t2)).await.unwrap());
        fork.messages.truncate(1);
        ask(&mut fork, "Without tools: what was the last word you replied with before this message? Only that word.", None).await;
        assert!(
            fork.messages.last().unwrap().text.contains("one"),
            "{:?}",
            fork.messages.last()
        );

        e.revert(&mut c, &t3).await.unwrap();
        ask(&mut c, "Without tools: what was the last word you replied with before this message? Only that word.", None).await;
        assert!(
            c.messages.last().unwrap().text.contains("two"),
            "{:?}",
            c.messages.last()
        );

        let mut compacted = Message::default();
        e.turn(
            &mut c,
            None,
            &[],
            &none,
            &mut steer,
            &mut compacted,
            &mut |_| {},
        )
        .await
        .unwrap();
        assert_eq!(compacted.steps[0].kind, crate::cli_chat::COMPACT_STEP);
        e.set_name(c.session.as_deref().unwrap(), "Orkivo native test")
            .await
            .unwrap();
        e.mcp_servers().await.unwrap();
    }

    /// G5 with the real Codex CLI, no quota: a fresh login folder is signed out, sign-in gives a
    /// browser link on OpenAI's site, and Cancel ends it. Run by hand:
    /// `ORKIVO_NATIVE_CODEX=$(which codex) cargo test -p orkivo-core native_codex_sign_in_cancel -- --ignored`
    #[tokio::test]
    #[ignore = "runs the real Codex CLI"]
    async fn native_codex_sign_in_cancel() {
        let program =
            PathBuf::from(std::env::var("ORKIVO_NATIVE_CODEX").expect("ORKIVO_NATIVE_CODEX"));
        let home = tempfile::tempdir().unwrap();
        let e = Engine::start(program, home.path().to_str()).await.unwrap();
        assert!(
            !e.account().await.unwrap().signed_in,
            "a new folder has no login"
        );
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let mut link = String::new();
        let r = e
            .sign_in(&cancel, Duration::from_secs(60), &mut |_| {}, |url| {
                link = url.to_owned();
                stop.cancel();
                true
            })
            .await;
        assert_eq!(r.unwrap_err().to_string(), "Sign-in cancelled.");
        let host = link
            .strip_prefix("https://")
            .and_then(|r| r.split('/').next());
        assert!(host.is_some_and(|h| h.ends_with("openai.com")), "{link}");
        // Another sign-in can start after a cancel.
        let again = CancellationToken::new();
        let stop = again.clone();
        let r = e
            .sign_in(&again, Duration::from_secs(60), &mut |_| {}, |_| {
                stop.cancel();
                true
            })
            .await;
        assert_eq!(r.unwrap_err().to_string(), "Sign-in cancelled.");
    }

    #[test]
    fn modes_map_to_t3_codes_turn_settings() {
        assert_eq!(
            mode_params(RuntimeMode::ApprovalRequired)["sandboxPolicy"]["type"],
            "readOnly"
        );
        assert_eq!(
            mode_params(RuntimeMode::AutoAcceptEdits)["sandboxPolicy"]["type"],
            "workspaceWrite"
        );
        assert_eq!(
            mode_params(RuntimeMode::Auto)["approvalsReviewer"],
            "auto_review"
        );
        let full = mode_params(RuntimeMode::FullAccess);
        assert_eq!(full["sandboxPolicy"]["type"], "dangerFullAccess");
        assert_eq!(full["approvalPolicy"]["granular"]["mcp_elicitations"], true);
    }
}
