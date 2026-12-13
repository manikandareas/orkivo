//! MCP servers installed in provider accounts: listed per account and added or removed through the
//! provider's own `mcp add` / `mcp remove` commands (ADR 0022). Listing never returns env or header
//! values (they may hold tokens), only their names.

use crate::dbhub::{remove_args, run};
use crate::inventory::run_cli;
use crate::provider::ProviderKind;
use crate::storage::Store;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

pub use crate::dbhub::Target;

const LIST_MAX: u64 = 1024 * 1024;
const LIST_TIMEOUT: Duration = Duration::from_secs(30);
/// Shown in previews instead of env and header values.
pub const MASK: &str = "••••";

/// One server as an account has it configured; values that may be secret are left out.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Server {
    pub name: String,
    /// "stdio", "http", "sse" or what the provider reports.
    pub transport: String,
    /// The command line (stdio) or URL (http/sse).
    pub address: String,
    pub env_keys: Vec<String>,
    pub header_keys: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Spec {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    Http {
        url: String,
        headers: Vec<(String, String)>,
    },
}

/// Name for a new server: lowercase letters, digits, `-` and `_`, starting with a letter.
pub fn check_name(name: &str) -> Result<&str> {
    let ok = name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    ok.then_some(name).ok_or_else(|| {
        Error::InvalidInput(
            "name: lowercase letters, digits, - and _, starting with a letter".into(),
        )
    })
}

/// Name of an existing server (it may have been added outside Orkivo): it must not read as an option.
pub fn check_existing_name(name: &str) -> Result<&str> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('-')
        && !name.chars().any(|c| c.is_control() || c.is_whitespace());
    ok.then_some(name)
        .ok_or_else(|| Error::InvalidInput("invalid server name".into()))
}

fn bad(what: &str) -> Error {
    Error::InvalidInput(what.into())
}

/// `https://` anywhere, `http://` only to this computer; no credentials in the URL.
fn check_url(url: &str) -> Result<()> {
    let rest = url
        .strip_prefix("https://")
        .map(|r| (r, true))
        .or_else(|| url.strip_prefix("http://").map(|r| (r, false)));
    let Some((rest, tls)) = rest else {
        return Err(bad(
            "URL must start with https:// (or http:// for this computer)",
        ));
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = if authority.starts_with('[') {
        authority
            .split(']')
            .next()
            .map(|h| format!("{h}]"))
            .unwrap_or_default()
    } else {
        authority.split(':').next().unwrap_or("").to_owned()
    };
    if host.is_empty()
        || authority.contains('@')
        || url.len() > 2048
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(bad("invalid URL"));
    }
    if !tls && !matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]") {
        return Err(bad(
            "http:// is only allowed for 127.0.0.1 or localhost; use https://",
        ));
    }
    Ok(())
}

fn check_value(v: &str, what: &str) -> Result<()> {
    if v.len() > 8192 || v.contains(['\n', '\r', '\0']) {
        return Err(bad(&format!("{what}: one line, at most 8192 characters")));
    }
    Ok(())
}

pub fn check(spec: &Spec) -> Result<()> {
    match spec {
        Spec::Stdio { command, args, env } => {
            if command.trim().is_empty() || command.starts_with('-') {
                return Err(bad("command is required and must not start with -"));
            }
            check_value(command, "command")?;
            for a in args {
                check_value(a, "argument")?;
            }
            for (k, v) in env {
                let ok = k.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                    && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                if !ok {
                    return Err(bad(&format!("invalid environment variable name: {k}")));
                }
                check_value(v, k)?;
            }
        }
        Spec::Http { url, headers } => {
            check_url(url)?;
            for (k, v) in headers {
                let ok = !k.is_empty()
                    && k.chars()
                        .all(|c| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c));
                if !ok {
                    return Err(bad(&format!("invalid header name: {k}")));
                }
                check_value(v, k)?;
            }
        }
    }
    Ok(())
}

/// Provider arguments that add the server at user scope. Codex's CLI cannot set HTTP headers.
pub fn add_args(kind: ProviderKind, name: &str, spec: &Spec) -> Result<Vec<String>> {
    let mut a: Vec<String> = vec!["mcp".into(), "add".into()];
    match (kind, spec) {
        (ProviderKind::ClaudeCode, Spec::Stdio { command, args, env }) => {
            a.extend(["--scope", "user", "--transport", "stdio", name].map(String::from));
            // `-e` takes several values, so it comes after the name and ends at `--`.
            for (k, v) in env {
                a.extend(["-e".into(), format!("{k}={v}")]);
            }
            a.extend(["--".into(), command.clone()]);
            a.extend(args.iter().cloned());
        }
        (ProviderKind::ClaudeCode, Spec::Http { url, headers }) => {
            a.extend(["--scope", "user", "--transport", "http", name, url].map(String::from));
            for (k, v) in headers {
                a.extend(["--header".into(), format!("{k}: {v}")]);
            }
        }
        (ProviderKind::Codex, Spec::Stdio { command, args, env }) => {
            a.push(name.into());
            for (k, v) in env {
                a.extend(["--env".into(), format!("{k}={v}")]);
            }
            a.extend(["--".into(), command.clone()]);
            a.extend(args.iter().cloned());
        }
        (ProviderKind::Codex, Spec::Http { url, headers }) => {
            if !headers.is_empty() {
                return Err(bad(
                    "Codex cannot set HTTP headers from its CLI; remove the headers or use Claude Code",
                ));
            }
            a.extend([name, "--url", url].map(String::from));
        }
    }
    Ok(a)
}

/// The same spec with env and header values replaced by [`MASK`], for previews.
pub fn masked(spec: &Spec) -> Spec {
    let hide = |pairs: &[(String, String)]| {
        pairs
            .iter()
            .map(|(k, _)| (k.clone(), MASK.to_owned()))
            .collect()
    };
    match spec {
        Spec::Stdio { command, args, env } => Spec::Stdio {
            command: command.clone(),
            args: args.clone(),
            env: hide(env),
        },
        Spec::Http { url, headers } => Spec::Http {
            url: url.clone(),
            headers: hide(headers),
        },
    }
}

/// `.claude.json` of the account: in its config folder, or in the home folder for the default login.
pub(crate) fn claude_json(home: Option<&str>) -> Result<PathBuf> {
    Ok(match home {
        Some(dir) => PathBuf::from(dir).join(".claude.json"),
        None => std::env::home_dir()
            .ok_or(Error::NotFound)?
            .join(".claude.json"),
    })
}

fn str_of(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or("").to_owned()
}

fn keys_of(v: Option<&Value>) -> Vec<String> {
    let mut keys: Vec<String> = match v {
        Some(Value::Object(m)) => m.keys().cloned().collect(),
        // Codex lists `env_vars` as names to pass through.
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect(),
        _ => vec![],
    };
    keys.sort();
    keys
}

fn command_line(v: &Value) -> String {
    let args = v
        .get("args")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    std::iter::once(str_of(v, "command"))
        .chain(args.filter_map(Value::as_str).map(String::from))
        .collect::<Vec<_>>()
        .join(" ")
}

/// User-scope servers in a `.claude.json` (its top-level `mcpServers`).
pub fn parse_claude(bytes: &[u8]) -> Result<Vec<Server>> {
    let root: Value = serde_json::from_slice(bytes).map_err(|e| Error::Io(e.to_string()))?;
    let Some(Value::Object(servers)) = root.get("mcpServers") else {
        return Ok(vec![]);
    };
    let mut list: Vec<Server> = servers
        .iter()
        .map(|(name, v)| {
            let transport = match str_of(v, "type") {
                t if t.is_empty() && v.get("url").is_some() => "http".into(),
                t if t.is_empty() => "stdio".into(),
                t => t,
            };
            Server {
                name: name.clone(),
                address: if transport == "stdio" {
                    command_line(v)
                } else {
                    str_of(v, "url")
                },
                transport,
                env_keys: keys_of(v.get("env")),
                header_keys: keys_of(v.get("headers")),
            }
        })
        .collect();
    list.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(list)
}

/// Output of `codex mcp list --json`.
pub fn parse_codex(bytes: &[u8]) -> Result<Vec<Server>> {
    let items: Vec<Value> = serde_json::from_slice(bytes).map_err(|e| Error::Io(e.to_string()))?;
    Ok(items
        .iter()
        .map(|v| {
            let t = v.get("transport").cloned().unwrap_or(Value::Null);
            let kind = str_of(&t, "type");
            let stdio = kind == "stdio";
            let mut env_keys = keys_of(t.get("env"));
            env_keys.extend(keys_of(t.get("env_vars")));
            env_keys.sort();
            env_keys.dedup();
            let mut header_keys = keys_of(t.get("http_headers"));
            header_keys.extend(keys_of(t.get("env_http_headers")));
            if t.get("bearer_token_env_var").is_some_and(|b| !b.is_null()) {
                header_keys.push("Authorization".into());
            }
            Server {
                name: str_of(v, "name"),
                transport: if stdio { "stdio".into() } else { "http".into() },
                address: if stdio {
                    command_line(&t)
                } else {
                    str_of(&t, "url")
                },
                env_keys,
                header_keys,
            }
        })
        .collect())
}

/// Servers configured in one account. Claude's file is read rather than `claude mcp list`, which
/// starts every server to check it.
pub async fn installed(
    store: &Store,
    kind: ProviderKind,
    home: Option<&str>,
) -> Result<Vec<Server>> {
    match kind {
        ProviderKind::ClaudeCode => match tokio::fs::read(claude_json(home)?).await {
            Ok(bytes) => parse_claude(&bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(vec![]),
            Err(e) => Err(e.into()),
        },
        ProviderKind::Codex => {
            let out = run_cli(
                store,
                kind,
                home,
                &["mcp", "list", "--json"],
                LIST_MAX,
                LIST_TIMEOUT,
            )
            .await?;
            parse_codex(&out)
        }
    }
}

/// Runs `mcp add` for one account.
pub async fn install(
    store: &Store,
    kind: ProviderKind,
    home: Option<&str>,
    name: &str,
    spec: &Spec,
) -> Result<()> {
    run(store, kind, home, &add_args(kind, name, spec)?).await
}

/// Runs `mcp remove` for one account.
pub async fn uninstall(
    store: &Store,
    kind: ProviderKind,
    home: Option<&str>,
    name: &str,
) -> Result<()> {
    run(
        store,
        kind,
        home,
        &remove_args(kind, check_existing_name(name)?),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(url: &str, headers: &[(&str, &str)]) -> Spec {
        Spec::Http {
            url: url.into(),
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect(),
        }
    }

    #[test]
    fn inputs_are_validated() {
        assert!(check_name("mintegra-hub").is_ok() && check_name("a_b2").is_ok());
        for n in ["", "-x", "Hub", "a b", "1a", "a;b"] {
            assert!(check_name(n).is_err(), "{n}");
        }
        assert!(check_existing_name("My.Server").is_ok());
        assert!(check_existing_name("--scope").is_err());
        for ok in [
            "https://mcp.example.com/mcp",
            "http://127.0.0.1:8080/mcp",
            "http://localhost/x",
            "http://[::1]:9/",
        ] {
            assert!(check(&http(ok, &[])).is_ok(), "{ok}");
        }
        for no in [
            "http://example.com/mcp",
            "ftp://x",
            "https://u:p@h/",
            "https://",
            "https://h/a b",
            "http://127.0.0.1.evil.com/",
        ] {
            assert!(check(&http(no, &[])).is_err(), "{no}");
        }
        assert!(check(&http("https://h", &[("Bad Header", "x")])).is_err());
        assert!(check(&http("https://h", &[("Authorization", "a\nb")])).is_err());
        let stdio = |command: &str, env: &str| Spec::Stdio {
            command: command.into(),
            args: vec![],
            env: vec![(env.into(), "v".into())],
        };
        assert!(check(&stdio("npx", "API_KEY")).is_ok());
        assert!(check(&stdio("--evil", "API_KEY")).is_err());
        assert!(check(&stdio("npx", "1KEY")).is_err());
    }

    #[test]
    fn args_match_each_provider_cli() {
        let spec = http(
            "http://127.0.0.1:8080/mcp",
            &[("Authorization", "Bearer t")],
        );
        assert_eq!(
            add_args(ProviderKind::ClaudeCode, "hub", &spec).unwrap(),
            [
                "mcp",
                "add",
                "--scope",
                "user",
                "--transport",
                "http",
                "hub",
                "http://127.0.0.1:8080/mcp",
                "--header",
                "Authorization: Bearer t"
            ]
        );
        assert!(add_args(ProviderKind::Codex, "hub", &spec).is_err());
        assert_eq!(
            add_args(ProviderKind::Codex, "hub", &http("https://h/mcp", &[])).unwrap(),
            ["mcp", "add", "hub", "--url", "https://h/mcp"]
        );
        let stdio = Spec::Stdio {
            command: "npx".into(),
            args: vec!["-y".into(), "pkg".into()],
            env: vec![("K".into(), "v".into())],
        };
        assert_eq!(
            add_args(ProviderKind::ClaudeCode, "s", &stdio).unwrap(),
            [
                "mcp",
                "add",
                "--scope",
                "user",
                "--transport",
                "stdio",
                "s",
                "-e",
                "K=v",
                "--",
                "npx",
                "-y",
                "pkg"
            ]
        );
        assert_eq!(
            add_args(ProviderKind::Codex, "s", &stdio).unwrap(),
            ["mcp", "add", "s", "--env", "K=v", "--", "npx", "-y", "pkg"]
        );
        let shown = add_args(ProviderKind::ClaudeCode, "hub", &masked(&spec))
            .unwrap()
            .join(" ");
        assert!(shown.contains("Authorization: ••••") && !shown.contains("Bearer t"));
    }

    #[test]
    fn listings_keep_names_and_drop_values() {
        let claude = br#"{"mcpServers":{
            "hub":{"type":"http","url":"http://127.0.0.1:8080/mcp","headers":{"Authorization":"Bearer SECRET"}},
            "mem":{"command":"/bin/mem","args":["--x"],"env":{"TOKEN":"SECRET"}}}}"#;
        let list = parse_claude(claude).unwrap();
        assert_eq!(
            list,
            [
                Server {
                    name: "hub".into(),
                    transport: "http".into(),
                    address: "http://127.0.0.1:8080/mcp".into(),
                    env_keys: vec![],
                    header_keys: vec!["Authorization".into()]
                },
                Server {
                    name: "mem".into(),
                    transport: "stdio".into(),
                    address: "/bin/mem --x".into(),
                    env_keys: vec!["TOKEN".into()],
                    header_keys: vec![]
                },
            ]
        );
        assert!(parse_claude(b"{}").unwrap().is_empty());
        let codex = br#"[{"name":"m","transport":{"type":"stdio","command":"/bin/m","args":[],"env":{"K":"SECRET"},"env_vars":["PATH"]}},
            {"name":"h","transport":{"type":"streamable_http","url":"https://h/mcp","bearer_token_env_var":"TOK"}}]"#;
        let list = parse_codex(codex).unwrap();
        assert_eq!(list[0].env_keys, ["K", "PATH"]);
        assert_eq!(
            (list[1].transport.as_str(), list[1].header_keys.as_slice()),
            ("http", &["Authorization".to_string()][..])
        );
        assert!(!format!("{list:?}").contains("SECRET"));
    }
}
