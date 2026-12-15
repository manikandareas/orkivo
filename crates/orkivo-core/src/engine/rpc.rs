//! JSON-RPC 2.0 over a JSON-lines transport, as `codex app-server` speaks it: frames carry no
//! `"jsonrpc"` field, and the server sends requests of its own (approvals, questions).
//!
//! Ported from T3 Code (MIT, © 2026 T3 Tools Inc.; see THIRD_PARTY_LICENSES.md):
//! `packages/effect-codex-app-server`.
use super::wire::Outbox;
use crate::Error;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

const INCOMING_QUEUE: usize = 1024;
const MESSAGE_CHARS: usize = 500;

/// A frame the server sent on its own.
#[derive(Debug, PartialEq)]
pub enum Incoming {
    Notification {
        method: String,
        params: Value,
    },
    /// Must be answered with [`Rpc::respond`] or [`Rpc::respond_error`].
    Request {
        id: Value,
        method: String,
        params: Value,
    },
}

#[derive(Debug, PartialEq)]
pub enum RpcError {
    Remote { code: i64, message: String },
    Timeout,
    Closed,
}

impl From<RpcError> for Error {
    fn from(e: RpcError) -> Self {
        match e {
            RpcError::Remote { message, .. } => Error::Io(message),
            RpcError::Timeout => Error::Io("the CLI did not answer in time".into()),
            RpcError::Closed => Error::NotRunning,
        }
    }
}

type Reply = std::result::Result<Value, RpcError>;

#[derive(Default)]
struct Pending {
    waiting: Mutex<HashMap<u64, oneshot::Sender<Reply>>>,
    closed: AtomicBool,
}

#[derive(Clone)]
pub struct Rpc {
    out: Outbox,
    next: Arc<AtomicU64>,
    pending: Arc<Pending>,
}

impl Rpc {
    /// Routes `inbound` frames: responses complete their request, everything else goes to the
    /// returned receiver in arrival order.
    pub fn start(
        out: Outbox,
        mut inbound: mpsc::Receiver<Value>,
    ) -> (Rpc, mpsc::Receiver<Incoming>) {
        let pending = Arc::new(Pending::default());
        let (tx, rx) = mpsc::channel(INCOMING_QUEUE);
        let router = pending.clone();
        tokio::spawn(async move {
            while let Some(frame) = inbound.recv().await {
                let method = frame
                    .get("method")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let params = || frame.get("params").cloned().unwrap_or(Value::Null);
                let incoming = match (method, frame.get("id")) {
                    (Some(method), Some(id)) => Incoming::Request {
                        id: id.clone(),
                        method,
                        params: params(),
                    },
                    (Some(method), None) => Incoming::Notification {
                        method,
                        params: params(),
                    },
                    (None, Some(id)) => {
                        let waiter = id
                            .as_u64()
                            .and_then(|id| router.waiting.lock().unwrap().remove(&id));
                        if let Some(waiter) = waiter {
                            // `"error": null` is no error (JSON-RPC 2.0).
                            let _ =
                                waiter.send(match frame.get("error").filter(|e| !e.is_null()) {
                                    Some(e) => Err(RpcError::Remote {
                                        code: e["code"].as_i64().unwrap_or(0),
                                        message: e["message"]
                                            .as_str()
                                            .unwrap_or("the CLI reported an error")
                                            .chars()
                                            .take(MESSAGE_CHARS)
                                            .collect(),
                                    }),
                                    None => Ok(frame.get("result").cloned().unwrap_or(Value::Null)),
                                });
                        }
                        continue;
                    }
                    (None, None) => continue,
                };
                if tx.send(incoming).await.is_err() {
                    break;
                }
            }
            router.closed.store(true, Ordering::SeqCst);
            router.waiting.lock().unwrap().clear(); // dropped senders answer Closed
        });
        let rpc = Rpc {
            out,
            next: Arc::new(AtomicU64::new(1)),
            pending,
        };
        (rpc, rx)
    }

    pub async fn request(&self, method: &str, params: Value, timeout: Duration) -> Reply {
        /// Forgets the request however it ends: answered, timed out, or dropped by a caller that
        /// stopped waiting (a `select!` it lost, a stopped turn).
        struct Waiting<'a>(&'a Pending, u64);
        impl Drop for Waiting<'_> {
            fn drop(&mut self) {
                self.0.waiting.lock().unwrap().remove(&self.1);
            }
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.waiting.lock().unwrap().insert(id, tx);
        let _waiting = Waiting(&self.pending, id);
        if self.pending.closed.load(Ordering::SeqCst)
            || self
                .out
                .send(json!({"id": id, "method": method, "params": params}))
                .await
                .is_err()
        {
            return Err(RpcError::Closed);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(_)) => Err(RpcError::Closed),
            Err(_) => Err(RpcError::Timeout),
        }
    }

    /// A notification; `None` sends no `params` field (Codex's `initialized` has none).
    pub async fn notify(&self, method: &str, params: Option<Value>) -> crate::Result<()> {
        let mut frame = json!({"method": method});
        if let Some(params) = params {
            frame["params"] = params;
        }
        self.out.send(frame).await
    }

    pub async fn respond(&self, id: Value, result: Value) -> crate::Result<()> {
        self.out.send(json!({"id": id, "result": result})).await
    }

    pub async fn respond_error(&self, id: Value, code: i64, message: &str) -> crate::Result<()> {
        self.out
            .send(json!({"id": id, "error": {"code": code, "message": message}}))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{replay, wire};
    use tokio_util::sync::CancellationToken;

    const SECOND: Duration = Duration::from_secs(1);

    fn client(transcript: &'static str) -> (Rpc, mpsc::Receiver<Incoming>, replay::Server) {
        let (read, write, server) = replay::serve(transcript);
        let (out, inbound) = wire::connect(read, write, CancellationToken::new(), None);
        let (rpc, incoming) = Rpc::start(out, inbound);
        (rpc, incoming, server)
    }

    #[tokio::test]
    async fn codex_handshake_and_a_declined_approval_replay() {
        let (rpc, mut incoming, server) = client(include_str!(
            "../../tests/fixtures/engine/codex/handshake_approval.ndjson"
        ));
        let init = rpc
            .request(
                "initialize",
                json!({"clientInfo": {"name": "orkivo", "title": "Orkivo", "version": "0.0.0"},
                       "capabilities": {"experimentalApi": true, "optOutNotificationMethods": ["turn/diff/updated"]}}),
                SECOND,
            )
            .await
            .unwrap();
        assert_eq!(init["codexHome"], "<codex home>");
        rpc.notify("initialized", None).await.unwrap();
        let account = rpc
            .request("account/read", json!({}), SECOND)
            .await
            .unwrap();
        assert_eq!(account["account"]["type"], "chatgpt");

        // A notification and a server request arrive while the client waits for nothing.
        assert_eq!(
            incoming.recv().await,
            Some(Incoming::Notification {
                method: "turn/started".into(),
                params: json!({"threadId": "t1", "turn": {"id": "u1"}})
            })
        );
        let Some(Incoming::Request { id, method, .. }) = incoming.recv().await else {
            panic!("expected the approval request")
        };
        assert_eq!(method, "item/commandExecution/requestApproval");
        rpc.respond(id, json!({"decision": "decline"}))
            .await
            .unwrap();

        let err = rpc
            .request("thread/read", json!({"threadId": "nope"}), SECOND)
            .await;
        assert_eq!(
            err,
            Err(RpcError::Remote {
                code: -32600,
                message: "thread not found".into()
            })
        );
        server.finish().await;
    }

    #[tokio::test]
    async fn a_null_error_is_an_answer_and_a_dropped_request_is_forgotten() {
        let (rpc, _incoming, server) = client(concat!(
            r#"{"type":"expect_outbound","frame":{"id":1,"method":"a","params":{}}}"#,
            "\n",
            r#"{"type":"emit_inbound","frame":{"id":1,"result":{"ok":true},"error":null}}"#,
            "\n",
            r#"{"type":"expect_outbound","frame":{"id":2,"method":"b","params":{}}}"#,
            "\n",
        ));
        let ok = rpc.request("a", json!({}), SECOND).await.unwrap();
        assert_eq!(ok, json!({"ok": true}));
        // The caller stops waiting (a select! it lost): nothing stays behind for it.
        let gave_up = tokio::time::timeout(
            Duration::from_millis(50),
            rpc.request("b", json!({}), SECOND),
        )
        .await;
        assert!(gave_up.is_err());
        assert!(rpc.pending.waiting.lock().unwrap().is_empty());
        server.finish().await;
    }

    #[tokio::test]
    async fn a_request_fails_closed_when_the_cli_goes_away_and_times_out_when_silent() {
        let (rpc, _incoming, server) = client("");
        server.finish().await; // the "CLI" ends without answering
        assert_eq!(
            rpc.request("x", Value::Null, SECOND).await,
            Err(RpcError::Closed)
        );

        let (read, _keep_open) = tokio::io::duplex(64);
        let (out, inbound) = wire::connect(read, tokio::io::sink(), CancellationToken::new(), None);
        let (rpc, _incoming) = Rpc::start(out, inbound);
        assert_eq!(
            rpc.request("x", Value::Null, Duration::from_millis(50))
                .await,
            Err(RpcError::Timeout)
        );
    }
}
