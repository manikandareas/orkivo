//! Per-action approval for Chats (ADR 0020). Claude Code in print mode cannot ask the user, so a
//! chat run passes `--permission-prompt-tool mcp__orkivo_permissions__approve`, served by Orkivo's
//! own executable in helper mode (`MCP_ARG`). The helper forwards each request over a loopback
//! socket, guarded by a per-process token, to the running app, which shows Allow / Deny in the chat
//! and answers. No answer (Stop, app closed) is a deny.

use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};

pub const MCP_ARG: &str = "--chat-permission-mcp";
pub const ADDR_ENV: &str = "ORKIVO_PERMISSION_ADDR";
pub const TOKEN_ENV: &str = "ORKIVO_PERMISSION_TOKEN";
pub const SERVER: &str = "orkivo_permissions";
pub const TOOL: &str = "mcp__orkivo_permissions__approve";
const MAX_LINE: u64 = 4 * 1024 * 1024;

/// `--mcp-config` value that starts the helper for one Claude process.
pub fn mcp_config(exe: &str, addr: &str, token: &str) -> String {
    json!({"mcpServers": {SERVER: {
        "type": "stdio",
        "command": exe,
        "args": [MCP_ARG],
        "env": {ADDR_ENV: addr, TOKEN_ENV: token},
    }}})
    .to_string()
}

/// The user's answer: `None` denies; `Some(answers)` allows, where `answers` (an object of
/// question → answer, or null) is added to the input of `AskUserQuestion`.
pub type Reply = Option<Value>;

/// What the tool returns to Claude Code: one text block holding the decision.
pub fn decision(reply: &Reply, input: &Value) -> String {
    match reply {
        Some(answers) => {
            let mut updated = input.clone();
            if answers.is_object()
                && let Some(map) = updated.as_object_mut()
            {
                map.insert("answers".into(), answers.clone());
            }
            json!({"behavior": "allow", "updatedInput": updated}).to_string()
        }
        None => json!({"behavior": "deny", "message": "The user declined this action in Orkivo."})
            .to_string(),
    }
}

/// One JSON-RPC message from Claude Code; returns the response line, if any.
fn handle(msg: &Value, ask: &mut impl FnMut(&str, &Value) -> Reply) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let method = msg
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let result = match method {
        "initialize" => json!({
            "protocolVersion": msg.pointer("/params/protocolVersion").cloned().unwrap_or(json!("2025-06-18")),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "orkivo-permissions", "version": env!("CARGO_PKG_VERSION")},
        }),
        "ping" => json!({}),
        "tools/list" => json!({"tools": [{
            "name": "approve",
            "description": "Asks the Orkivo user to allow or deny a tool call.",
            "inputSchema": {"type": "object", "properties": {
                "tool_name": {"type": "string"},
                "input": {"type": "object"},
                "tool_use_id": {"type": "string"},
            }, "required": ["tool_name", "input"]},
        }]}),
        "tools/call" => {
            let args = msg
                .pointer("/params/arguments")
                .cloned()
                .unwrap_or(json!({}));
            let tool = args
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("tool");
            let input = args.get("input").cloned().unwrap_or(json!({}));
            let reply = ask(tool, &input);
            json!({"content": [{"type": "text", "text": decision(&reply, &input)}]})
        }
        _ => {
            return Some(json!({"jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": "method not found"}}));
        }
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// Helper mode: an MCP stdio server whose only tool asks the app. Returns when stdin closes.
pub fn run_mcp_server() {
    let addr = std::env::var(ADDR_ENV).unwrap_or_default();
    let token = std::env::var(TOKEN_ENV).unwrap_or_default();
    let mut ask = |tool: &str, input: &Value| ask_app(&addr, &token, tool, input).unwrap_or(None);
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut line = String::new();
    loop {
        line.clear();
        match (&mut reader).take(MAX_LINE).read_line(&mut line) {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let Ok(msg) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(reply) = handle(&msg, &mut ask)
            && writeln!(out, "{reply}").and_then(|()| out.flush()).is_err()
        {
            return;
        }
    }
}

/// Sends one request to the app and waits for the user's answer.
fn ask_app(addr: &str, token: &str, tool: &str, input: &Value) -> std::io::Result<Reply> {
    let mut stream = std::net::TcpStream::connect(addr)?;
    writeln!(
        stream,
        "{}",
        json!({"token": token, "tool": tool, "input": input})
    )?;
    let mut answer = String::new();
    BufReader::new(stream)
        .take(ANSWER_MAX)
        .read_line(&mut answer)?;
    Ok(parse_answer(&answer))
}

/// Largest app answer: `allow` plus the answers JSON.
pub const ANSWER_MAX: u64 = 256 * 1024;

/// `deny`, `allow` or `allow <answers JSON>` (one line, from the app).
pub fn parse_answer(line: &str) -> Reply {
    let line = line.trim();
    if line == "allow" {
        return Some(Value::Null);
    }
    let answers = line.strip_prefix("allow ")?;
    serde_json::from_str::<Value>(answers)
        .ok()
        .filter(Value::is_object)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaks_mcp_and_returns_one_text_block() {
        let asked = std::cell::RefCell::new(vec![]);
        let mut ask = |tool: &str, _: &Value| {
            asked.borrow_mut().push(tool.to_owned());
            match tool {
                "Write" => Some(Value::Null),
                "AskUserQuestion" => Some(json!({"Which DB?": "Postgres"})),
                _ => None,
            }
        };
        let init = handle(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}),
            &mut ask,
        )
        .unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert!(
            handle(
                &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
                &mut ask
            )
            .is_none()
        );
        let list = handle(
            &json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            &mut ask,
        )
        .unwrap();
        assert_eq!(list["result"]["tools"][0]["name"], "approve");
        let call = |tool: &str| {
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{"name":"approve","arguments":{"tool_name":tool,"input":{"file_path":"/x/a.md"}}}})
        };
        let allow = handle(&call("Write"), &mut ask).unwrap();
        let text: Value =
            serde_json::from_str(allow["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text["behavior"], "allow");
        assert_eq!(text["updatedInput"]["file_path"], "/x/a.md");
        let deny = handle(&call("WebFetch"), &mut ask).unwrap();
        assert!(
            deny["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("deny")
        );
        let asked_q = handle(&call("AskUserQuestion"), &mut ask).unwrap();
        let text: Value =
            serde_json::from_str(asked_q["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(text["updatedInput"]["answers"]["Which DB?"], "Postgres");
        assert_eq!(text["updatedInput"]["file_path"], "/x/a.md");
        assert!(text["updatedInput"].get("answers").is_some());
        assert_eq!(*asked.borrow(), ["Write", "WebFetch", "AskUserQuestion"]);
        assert_eq!(parse_answer("deny\n"), None);
        assert_eq!(parse_answer("allow\n"), Some(Value::Null));
        assert_eq!(parse_answer("allow [1]"), None);
        assert_eq!(parse_answer("allowx"), None);
        assert_eq!(
            handle(&json!({"jsonrpc":"2.0","id":4,"method":"nope"}), &mut ask).unwrap()["error"]["code"],
            -32601
        );
    }

    #[test]
    fn config_names_the_helper_and_the_tool_matches() {
        let c: Value =
            serde_json::from_str(&mcp_config("/bin/orkivo", "127.0.0.1:5", "t")).unwrap();
        assert_eq!(c["mcpServers"][SERVER]["args"][0], MCP_ARG);
        assert_eq!(TOOL, format!("mcp__{SERVER}__approve"));
    }
}
