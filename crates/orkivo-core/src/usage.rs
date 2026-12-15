//! Usage from Codex's documented account RPCs and Claude Code's status line.
use crate::{Error, Result, storage::Store};
use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexUsage {
    pub lifetime_tokens: Option<u64>,
    pub daily_tokens: Vec<DailyTokens>,
    pub limits: Vec<UsageLimit>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DailyTokens {
    pub start_date: String,
    pub tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageLimit {
    pub used_percent: f64,
    pub window_duration_mins: Option<u64>,
    pub resets_at: Option<u64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageSnapshot {
    pub account_id: String,
    pub data: CodexUsage,
    pub observed_at_ms: i64,
    pub refresh_failed: bool,
}

pub async fn snapshots(store: &Store) -> Result<Vec<UsageSnapshot>> {
    let rows: Vec<(String, String, i64, bool)> = sqlx::query_as(
        "SELECT account_id, payload, observed_at_ms, refresh_failed FROM account_usage_snapshots",
    )
    .fetch_all(&store.pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(account_id, payload, observed_at_ms, refresh_failed)| {
            let data = serde_json::from_str(&payload).ok()?;
            Some(UsageSnapshot {
                account_id,
                data,
                observed_at_ms,
                refresh_failed,
            })
        })
        .collect())
}

fn snapshot_query<'a>(
    account_id: &'a str,
    provider: &'a str,
    payload: String,
) -> sqlx::query::Query<'a, sqlx::Sqlite, sqlx::sqlite::SqliteArguments> {
    sqlx::query(
        "INSERT INTO account_usage_snapshots (account_id, payload, observed_at_ms, refresh_failed)
         SELECT id, ?, CAST(unixepoch('subsec') * 1000 AS INTEGER), 0
         FROM accounts WHERE id = ? AND provider_kind = ?
         ON CONFLICT (account_id) DO UPDATE SET payload = excluded.payload,
             observed_at_ms = excluded.observed_at_ms, refresh_failed = 0",
    )
    .bind(payload)
    .bind(account_id)
    .bind(provider)
}

/// Merges limits a Claude chat reported (`rate_limit_event`, one window each) into the named
/// account's snapshot, keeping the windows it did not report. Unknown accounts are ignored.
pub async fn record_claude_limits(
    store: &Store,
    account_id: &str,
    limits: Vec<UsageLimit>,
) -> Result<()> {
    if limits.is_empty() {
        return Ok(());
    }
    let old: Option<String> =
        sqlx::query_scalar("SELECT payload FROM account_usage_snapshots WHERE account_id = ?")
            .bind(account_id)
            .fetch_optional(&store.pool)
            .await?;
    let mut data: CodexUsage = old
        .and_then(|p| serde_json::from_str(&p).ok())
        .unwrap_or_default();
    for limit in limits {
        data.limits
            .retain(|l| l.window_duration_mins != limit.window_duration_mins);
        data.limits.push(limit);
    }
    data.limits.sort_by_key(|l| l.window_duration_mins);
    let payload = serde_json::to_string(&data).map_err(|e| Error::Storage(e.to_string()))?;
    snapshot_query(account_id, "claudeCode", payload)
        .execute(&store.pool)
        .await?;
    Ok(())
}

pub async fn refresh_codex(store: &Store, account_id: &str) -> Result<()> {
    match codex_usage(store, account_id).await {
        Ok(usage) => {
            let payload =
                serde_json::to_string(&usage).map_err(|e| Error::Storage(e.to_string()))?;
            snapshot_query(account_id, "codex", payload)
                .execute(&store.pool)
                .await?;
            Ok(())
        }
        Err(error) => {
            if !matches!(error, Error::Conflict(_) | Error::NotFound) {
                sqlx::query("UPDATE account_usage_snapshots SET refresh_failed = 1 WHERE account_id = ?
                             AND account_id IN (SELECT id FROM accounts WHERE provider_kind = 'codex')")
                    .bind(account_id).execute(&store.pool).await?;
            }
            Err(error)
        }
    }
}

#[cfg(unix)]
pub const CLAUDE_STATUSLINE_ARG: &str = "--orkivo-claude-usage-statusline";
#[cfg(unix)]
pub const CLAUDE_USAGE_DB_ENV: &str = "ORKIVO_CLAUDE_USAGE_DB";
#[cfg(unix)]
pub const CLAUDE_USAGE_ACCOUNT_ENV: &str = "ORKIVO_CLAUDE_USAGE_ACCOUNT";

#[cfg(unix)]
pub fn claude_statusline_settings(executable: &std::path::Path) -> Result<String> {
    let path = executable
        .to_str()
        .filter(|_| executable.is_absolute())
        .ok_or_else(|| {
            Error::InvalidInput("Invalid Orkivo executable path for Claude usage.".into())
        })?;
    // Claude runs status line commands in a shell. Only the trusted app path and a fixed
    // argument enter the command, with POSIX single-quote escaping for the entire path.
    let command = format!(
        "'{}' {}",
        path.replace('\'', "'\\''"),
        CLAUDE_STATUSLINE_ARG
    );
    Ok(
        serde_json::json!({"statusLine": {"type": "command", "command": command, "padding": 0}})
            .to_string(),
    )
}

#[cfg(unix)]
fn claude_statusline_usage(input: &[u8]) -> Option<CodexUsage> {
    let value: serde_json::Value = serde_json::from_slice(input).ok()?;
    let limits: Vec<_> = [("five_hour", 300), ("seven_day", 10080)]
        .into_iter()
        .filter_map(|(key, minutes)| {
            let window = value.get("rate_limits")?.get(key)?;
            let percent = window.get("used_percentage")?.as_f64()?;
            (0.0..=100.0).contains(&percent).then(|| UsageLimit {
                used_percent: percent,
                window_duration_mins: Some(minutes),
                resets_at: window["resets_at"].as_u64(),
            })
        })
        .collect();
    (!limits.is_empty()).then_some(CodexUsage {
        limits,
        ..Default::default()
    })
}

#[cfg(unix)]
pub async fn record_claude_statusline(
    db: &std::path::Path,
    account_id: &str,
    input: &[u8],
) -> Result<()> {
    use sqlx::{
        Connection,
        sqlite::{SqliteConnectOptions, SqliteConnection},
    };
    let Some(data) = claude_statusline_usage(input) else {
        return Ok(());
    };
    let mut connection = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(db)
            .foreign_keys(true)
            .busy_timeout(std::time::Duration::from_secs(2)),
    )
    .await?;
    let payload = serde_json::to_string(&data).map_err(|e| Error::Storage(e.to_string()))?;
    snapshot_query(account_id, "claudeCode", payload)
        .execute(&mut connection)
        .await?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub async fn codex_usage(_: &Store, _: &str) -> Result<CodexUsage> {
    Err(Error::InvalidInput(
        "Codex usage refresh is available on Linux.".into(),
    ))
}

// The model list also runs on macOS; usage refresh stays Linux-only (ADR 0017).
#[cfg(unix)]
mod codex {
    use super::*;
    use crate::{engine::rpc::RpcError, provider::ProviderKind, storage::validate_dir};
    use serde_json::{Value, json};
    use std::{path::Path, time::Duration};
    #[cfg(target_os = "linux")]
    use tokio::sync::Mutex;

    #[cfg(target_os = "linux")]
    static REFRESH: Mutex<()> = Mutex::const_new(());

    #[cfg(target_os = "linux")]
    pub(super) async fn read(store: &Store, account_id: &str) -> Result<CodexUsage> {
        let _refresh = REFRESH
            .try_lock()
            .map_err(|_| Error::Conflict("Another Codex usage refresh is running.".into()))?;
        let home = account_home(store, account_id).await?;
        let results = app_server(
            store,
            Some(&home),
            &["account/rateLimits/read", "account/usage/read"],
        )
        .await
        .map_err(|error| match error {
            Error::Io(message) if message == TIMED_OUT => {
                Error::Io("Codex usage refresh timed out.".into())
            }
            other => other,
        })?;
        let usage = summarize(results[0].as_ref(), results[1].as_ref());
        if usage.limits.is_empty()
            && usage.lifetime_tokens.is_none()
            && usage.daily_tokens.is_empty()
        {
            return Err(Error::Io(
                "Codex usage unavailable for this login or CLI version.".into(),
            ));
        }
        Ok(usage)
    }

    /// Models this Codex login can use, from the app-server `model/list` call (`None`: the provider's own login).
    pub(super) async fn models(store: &Store, account_id: Option<&str>) -> Result<Vec<ModelInfo>> {
        let home = match account_id {
            Some(id) => Some(account_home(store, id).await?),
            None => None,
        };
        let results = app_server(store, home.as_deref(), &["model/list"]).await?;
        let list = results[0]
            .as_ref()
            .and_then(|value| value.get("data")?.as_array())
            .ok_or_else(|| Error::Io("Codex did not return a model list.".into()))?;
        Ok(list
            .iter()
            .filter(|model| !model["hidden"].as_bool().unwrap_or(false))
            .filter_map(|model| {
                let id = model["model"].as_str().or_else(|| model["id"].as_str())?;
                Some(ModelInfo {
                    id: id.into(),
                    display_name: model["displayName"].as_str().unwrap_or(id).into(),
                    description: model_description(model),
                    is_default: model["isDefault"].as_bool().unwrap_or(false),
                    efforts: model["supportedReasoningEfforts"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|e| {
                            Some(EffortInfo {
                                id: e["reasoningEffort"].as_str()?.chars().take(32).collect(),
                                description: model_description(e),
                            })
                        })
                        .collect(),
                    default_effort: model["defaultReasoningEffort"]
                        .as_str()
                        .map(|e| e.chars().take(32).collect()),
                })
            })
            .collect())
    }

    async fn account_home(store: &Store, account_id: &str) -> Result<std::path::PathBuf> {
        let account = store
            .list_accounts()
            .await?
            .into_iter()
            .find(|account| {
                account.id == account_id && account.provider_kind == ProviderKind::Codex.as_str()
            })
            .ok_or(Error::NotFound)?;
        validate_dir(&account.config_dir)
    }

    const TIMED_OUT: &str = "Codex did not answer in time.";

    /// The result of each method, called in order on the login's Codex engine (ADR 0024), which
    /// chats share. `None`: Codex answered that method with an error.
    async fn app_server(
        store: &Store,
        home: Option<&Path>,
        methods: &[&str],
    ) -> Result<Vec<Option<Value>>> {
        let home = home.map(|h| h.to_string_lossy().into_owned());
        let engine = crate::engine::codex::engine(store, home.as_deref()).await?;
        let mut results = Vec::new();
        for method in methods {
            // Codex 0.166+ rejects a request without `params`.
            match engine
                .request(method, json!({}), Duration::from_secs(10))
                .await
            {
                Ok(value) => results.push(Some(value)),
                Err(RpcError::Remote { .. }) => results.push(None),
                Err(RpcError::Timeout) => return Err(Error::Io(TIMED_OUT.into())),
                Err(RpcError::Closed) => return Err(Error::Io("Codex did not answer.".into())),
            }
        }
        Ok(results)
    }

    #[cfg(target_os = "linux")]
    fn summarize(limits: Option<&Value>, usage: Option<&Value>) -> CodexUsage {
        let limits = limits.and_then(|value| {
            value
                .pointer("/rateLimitsByLimitId/codex")
                .or_else(|| value.get("rateLimits"))
        });
        let parsed = ["primary", "secondary"]
            .into_iter()
            .filter_map(|window| {
                let limit: UsageLimit =
                    serde_json::from_value(limits?.get(window)?.clone()).ok()?;
                (0.0..=100.0).contains(&limit.used_percent).then_some(limit)
            })
            .collect();
        CodexUsage {
            lifetime_tokens: usage
                .and_then(|value| value.pointer("/summary/lifetimeTokens")?.as_u64()),
            daily_tokens: usage
                .and_then(|value| value.get("dailyUsageBuckets")?.as_array())
                .into_iter()
                .flatten()
                .filter_map(|value| serde_json::from_value(value.clone()).ok())
                .collect(),
            limits: parsed,
        }
    }
}

#[cfg(target_os = "linux")]
pub async fn codex_usage(store: &Store, account_id: &str) -> Result<CodexUsage> {
    codex::read(store, account_id).await
}

/// One model a provider login can use.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelInfo {
    pub id: String,
    pub display_name: String,
    /// The provider's one-line summary, shown under the name in the picker.
    pub description: Option<String>,
    pub is_default: bool,
    /// Reasoning effort levels the model offers (Codex); empty where the CLI lists none.
    pub efforts: Vec<EffortInfo>,
    pub default_effort: Option<String>,
}

/// One reasoning effort level of a model.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EffortInfo {
    pub id: String,
    pub description: Option<String>,
}

/// A provider's model summary, trimmed and bounded: it is CLI output shown in the UI.
fn model_description(model: &serde_json::Value) -> Option<String> {
    let text = model["description"].as_str()?.trim();
    (!text.is_empty()).then(|| text.chars().take(200).collect())
}

/// Models this Claude login offers, from Claude Code's own `initialize` control request (the
/// one the Agent SDK's `supportedModels()` uses). No prompt is sent, so no model is called.
/// `home`: the account's config folder, `None` for the provider's own login.
pub async fn claude_models(store: &Store, home: Option<&str>) -> Result<Vec<ModelInfo>> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let mut cmd =
        crate::inventory::cli_command(store, crate::provider::ProviderKind::ClaudeCode, home)
            .await?;
    cmd.args([
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
    ])
    .stdin(std::process::Stdio::piped())
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null());
    let mut child = cmd
        .spawn()
        .map_err(|e| Error::Io(format!("cannot run claude: {e}")))?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    stdin
        .write_all(b"{\"type\":\"control_request\",\"request_id\":\"orkivo-models\",\"request\":{\"subtype\":\"initialize\"}}\n")
        .await?;
    let mut lines = tokio::io::BufReader::new(child.stdout.take().expect("piped stdout")).lines();
    let read = async {
        // Bounded: hook and system lines come first; the answer is one line.
        for _ in 0..200 {
            let Some(line) = lines.next_line().await? else {
                break;
            };
            if line.len() > 1024 * 1024 {
                continue;
            }
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line)
                && v["type"] == "control_response"
                && v.pointer("/response/request_id").and_then(|r| r.as_str())
                    == Some("orkivo-models")
            {
                return Ok(parse_claude_models(&v));
            }
        }
        Err(Error::Io("Claude Code did not return a model list.".into()))
    };
    let out = tokio::time::timeout(std::time::Duration::from_secs(30), read).await;
    drop(stdin);
    let _ = child.kill().await;
    out.map_err(|_| Error::Io("Claude Code model list timed out.".into()))?
}

/// `default` is Claude Code's own choice, marked on the model it resolves to.
fn parse_claude_models(v: &serde_json::Value) -> Vec<ModelInfo> {
    let list = v
        .pointer("/response/response/models")
        .and_then(|m| m.as_array());
    let Some(list) = list else { return vec![] };
    let default = list
        .iter()
        .find(|m| m["value"] == "default")
        .and_then(|m| m["resolvedModel"].as_str());
    let mut marked = false;
    list.iter()
        .filter(|m| m["value"] != "default")
        .filter_map(|m| {
            let id = m["value"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 64)?;
            let is_default = !marked && default.is_some() && m["resolvedModel"].as_str() == default;
            marked |= is_default;
            Some(ModelInfo {
                id: id.into(),
                display_name: m["displayName"].as_str().unwrap_or(id).into(),
                description: model_description(m),
                is_default,
                efforts: m["supportedEffortLevels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|e| {
                        Some(EffortInfo {
                            id: e.as_str()?.chars().take(32).collect(),
                            description: None,
                        })
                    })
                    .collect(),
                default_effort: None,
            })
        })
        .collect()
}

#[cfg(unix)]
pub async fn codex_models(store: &Store, account_id: Option<&str>) -> Result<Vec<ModelInfo>> {
    codex::models(store, account_id).await
}

#[cfg(not(unix))]
pub async fn codex_models(_: &Store, _: Option<&str>) -> Result<Vec<ModelInfo>> {
    Err(Error::InvalidInput(
        "Codex model list is available on Linux and macOS.".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_statusline_caches_only_limits_for_its_account_across_restart() {
        use crate::provider::ProviderKind;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("usage.db");
        let store = Store::open(&db).await.unwrap();
        let account = store
            .add_account(
                ProviderKind::ClaudeCode,
                "work",
                dir.path().to_str().unwrap(),
            )
            .await
            .unwrap();
        let other = store
            .add_account(
                ProviderKind::ClaudeCode,
                "personal",
                dir.path().to_str().unwrap(),
            )
            .await
            .unwrap();
        let input = br#"{"transcript_path":"private.jsonl","rate_limits":{"five_hour":{"used_percentage":21.5,"resets_at":2000000000},"seven_day":{"used_percentage":-1}}}"#;
        record_claude_statusline(&db, &account.id, input)
            .await
            .unwrap();
        record_claude_statusline(&db, &other.id, b"{}")
            .await
            .unwrap();
        drop(store);
        let store = Store::open(&db).await.unwrap();
        let cached = snapshots(&store).await.unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].account_id, account.id);
        assert_eq!(cached[0].data.limits.len(), 1);
        assert_eq!(cached[0].data.limits[0].used_percent, 21.5);
        let payload: String = sqlx::query_scalar("SELECT payload FROM account_usage_snapshots")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert!(!payload.contains("private.jsonl"));
        store.remove_account(&account.id).await.unwrap();
        assert!(snapshots(&store).await.unwrap().is_empty());
    }

    #[test]
    fn claude_models_come_from_the_initialize_answer() {
        let v: serde_json::Value = serde_json::from_str(r#"{"type":"control_response","response":{"request_id":"orkivo-models","response":{"models":[
            {"value":"default","resolvedModel":"claude-opus-5-5","displayName":"Default (recommended)"},
            {"value":"opus","resolvedModel":"claude-opus-5-5","displayName":"Opus 5.5","description":"  Most capable  "},
            {"value":"sonnet","resolvedModel":"claude-sonnet-5-5","displayName":"Sonnet 5.5"},
            {"value":"","displayName":"bad"}]}}}"#).unwrap();
        let models = parse_claude_models(&v);
        let ids: Vec<_> = models
            .iter()
            .map(|m| (m.id.as_str(), m.display_name.as_str(), m.is_default))
            .collect();
        assert_eq!(
            ids,
            [("opus", "Opus 5.5", true), ("sonnet", "Sonnet 5.5", false)]
        );
        assert_eq!(models[0].description.as_deref(), Some("Most capable"));
        assert_eq!(models[1].description, None);
    }

    #[tokio::test]
    async fn chat_limits_merge_into_the_snapshot_by_window() {
        use crate::provider::ProviderKind;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("u.db")).await.unwrap();
        let account = store
            .add_account(
                ProviderKind::ClaudeCode,
                "work",
                dir.path().to_str().unwrap(),
            )
            .await
            .unwrap();
        let limit = |pct: f64, mins: u64| UsageLimit {
            used_percent: pct,
            window_duration_mins: Some(mins),
            resets_at: None,
        };
        record_claude_limits(&store, &account.id, vec![limit(10.0, 10080)])
            .await
            .unwrap();
        record_claude_limits(&store, &account.id, vec![limit(42.0, 300)])
            .await
            .unwrap();
        record_claude_limits(&store, &account.id, vec![limit(50.0, 300)])
            .await
            .unwrap();
        record_claude_limits(&store, "no-such-account", vec![limit(1.0, 300)])
            .await
            .unwrap();
        let cached = snapshots(&store).await.unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(
            cached[0].data.limits,
            vec![limit(50.0, 300), limit(10.0, 10080)]
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn codex_refresh_uses_a_named_home_and_only_account_rpcs() {
        use crate::provider::{ProviderKind, verify_executable};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("usage.db")).await.unwrap();
        let home = dir.path().join("selected");
        std::fs::create_dir(&home).unwrap();
        let account = store
            .add_account(ProviderKind::Codex, "selected", home.to_str().unwrap())
            .await
            .unwrap();
        let cli = dir.path().join("codex");
        // One app-server for every refresh, answering each request by its id. `codex.fail`
        // makes the account reads fail, as a CLI that cannot read the usage does.
        std::fs::write(&cli, r#"#!/bin/sh
[ "$*" = app-server ] || exit 2
[ "${CODEX_HOME##*/}" = selected ] || exit 3
while IFS= read -r request; do
  id=$(printf '%s' "$request" | sed -n 's/^{"id":\([0-9]*\),.*/\1/p')
  [ -n "$id" ] || continue
  if [ -e "$0.fail" ]; then
    printf '{"id":%s,"error":{"code":-32603,"message":"failed"}}\n' "$id"
    continue
  fi
  case "$request" in
    *'"initialize"'*) printf '{"id":%s,"result":{}}\n' "$id" ;;
    *'"account/rateLimits/read"'*) printf '{"id":%s,"result":{"rateLimits":{"primary":{"usedPercent":23,"windowDurationMins":300,"resetsAt":2000000000}}}}\n' "$id" ;;
    *'"account/usage/read"'*) printf '{"id":%s,"result":{"summary":{"lifetimeTokens":12345},"dailyUsageBuckets":[{"startDate":"2026-12-06","tokens":150}]}}\n' "$id" ;;
    *) exit 6 ;;
  esac
done
"#).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        let trusted = verify_executable(&cli).unwrap();
        store
            .upsert_profile(
                ProviderKind::Codex,
                "Codex CLI",
                cli.to_str().unwrap(),
                &trusted.fingerprint,
            )
            .await
            .unwrap();
        let data = codex_usage(&store, &account.id).await.unwrap();
        assert_eq!(data.lifetime_tokens, Some(12345));
        assert_eq!(data.daily_tokens[0].tokens, 150);
        assert_eq!(data.limits[0].used_percent, 23.0);
        refresh_codex(&store, &account.id).await.unwrap();
        let original = snapshots(&store).await.unwrap().pop().unwrap();
        assert!(!original.refresh_failed);
        std::fs::write(dir.path().join("codex.fail"), "").unwrap();
        assert!(refresh_codex(&store, &account.id).await.is_err());
        let stale = snapshots(&store).await.unwrap().pop().unwrap();
        assert!(stale.refresh_failed);
        assert_eq!(stale.observed_at_ms, original.observed_at_ms);
        assert_eq!(stale.data.lifetime_tokens, Some(12345));
        assert!(matches!(
            codex_usage(&store, "unknown").await,
            Err(Error::NotFound)
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn codex_models_come_from_model_list_and_skip_hidden() {
        use crate::provider::{ProviderKind, verify_executable};
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("m.db")).await.unwrap();
        let home = dir.path().join("work");
        std::fs::create_dir(&home).unwrap();
        let account = store
            .add_account(ProviderKind::Codex, "work", home.to_str().unwrap())
            .await
            .unwrap();
        let cli = dir.path().join("codex");
        std::fs::write(&cli, r#"#!/bin/sh
[ "${CODEX_HOME##*/}" = work ] || exit 3
IFS= read -r request
printf '%s\n' '{"id":1,"result":{}}'
IFS= read -r request
IFS= read -r request; case "$request" in *'"model/list"'*'"params"'*) ;; *) exit 6;; esac
printf '%s\n' '{"id":2,"result":{"data":[{"id":"a","model":"m-a","displayName":"Model A","description":"Fast","hidden":false,"isDefault":true},{"id":"h","model":"m-h","hidden":true}]}}'
"#).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        let trusted = verify_executable(&cli).unwrap();
        store
            .upsert_profile(
                ProviderKind::Codex,
                "Codex CLI",
                // The resolved path: macOS temp folders sit behind the /var symlink.
                trusted.path.to_str().unwrap(),
                &trusted.fingerprint,
            )
            .await
            .unwrap();
        let models = codex_models(&store, Some(&account.id)).await.unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "m-a");
        assert_eq!(models[0].display_name, "Model A");
        assert_eq!(models[0].description.as_deref(), Some("Fast"));
        assert!(models[0].is_default);
    }
}
