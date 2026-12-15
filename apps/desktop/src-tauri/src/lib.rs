//! Thin Tauri layer: typed commands over orkivo-core. No generic shell, argv or filesystem IPC:
//! sessions launch only a confirmed provider executable in a stored workspace folder.
mod links;
mod notify;
mod uninstall;
mod updates;

use orkivo_core::accounts::{self, Account};
use orkivo_core::host::{self, Host, HostIdentity, PairingCode, RemoteEvent, RemoteSession};
use orkivo_core::inventory;
use orkivo_core::provider::{self, ProviderKind, ProviderStatus, verify_executable};
use orkivo_core::secrets::{HOST_IDENTITY, OsSecret, SecretStore};
use orkivo_core::session::{Limits, SessionEvent, Sink, Supervisor};
use orkivo_core::storage::{
    AuditEntry, ConnectionProfile, HostDevice, NewWorkspace, RemoteHost, SessionRecord, Store,
    Workspace,
};
use orkivo_core::usage;
use orkivo_core::workspace_inspector::{self, Change, DirectoryListing};
use orkivo_core::{cli_chat, dbhub, mcp_servers, setup};
use serde::Serialize;
use std::sync::Arc;
use std::time::Duration;
use tauri::ipc::{Channel, InvokeResponseBody, Response};
use tauri::{Manager, State};

#[derive(Debug, Serialize)]
pub struct IpcError {
    code: &'static str,
    message: String,
}

impl From<orkivo_core::Error> for IpcError {
    fn from(e: orkivo_core::Error) -> Self {
        Self {
            code: e.code(),
            message: e.to_string(),
        }
    }
}

type R<T> = Result<T, IpcError>;
type Sup = Arc<Supervisor>;
type Secrets = Arc<dyn SecretStore>;
/// The Host's TLS identity in the OS credential store (ADR 0009).
struct HostSecrets(Arc<dyn SecretStore>);
/// The running Host, if the user turned it on. Off at every app start.
type HostSlot = tauri::async_runtime::Mutex<Option<Host>>;
/// The one remote session this window is watching (client side).
type RemoteWatch = std::sync::Mutex<
    Option<(
        tauri::async_runtime::JoinHandle<()>,
        host::RemoteControl,
        String,
    )>,
>;

fn remote_key(host_id: &str) -> Secrets {
    Arc::new(OsSecret(format!("remote-host-{host_id}")))
}

fn parse_addr(address: &str) -> orkivo_core::Result<std::net::SocketAddr> {
    address.trim().parse().map_err(|_| {
        orkivo_core::Error::InvalidInput("enter an address and port, like 100.64.0.1:47300".into())
    })
}

/// Output is sent as a raw frame `[seq: u64 LE][bytes]` (ArrayBuffer in JS, no JSON number
/// arrays); state and exit events are JSON.
#[derive(Serialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "kind"
)]
enum JsonEvent {
    State {
        state: &'static str,
    },
    Exit {
        state: &'static str,
        exit_code: Option<i64>,
        signal: Option<String>,
    },
}

fn channel_sink(ch: Channel<InvokeResponseBody>) -> Sink {
    Arc::new(move |ev| {
        let body = match ev {
            SessionEvent::Output { seq, data } => {
                let mut frame = seq.to_le_bytes().to_vec();
                frame.extend_from_slice(&data);
                InvokeResponseBody::Raw(frame)
            }
            SessionEvent::State { state } => json(JsonEvent::State {
                state: state.as_str(),
            }),
            SessionEvent::Exit {
                state,
                exit_code,
                signal,
            } => json(JsonEvent::Exit {
                state: state.as_str(),
                exit_code,
                signal,
            }),
        };
        // A closed webview is not an error for the session; it can re-attach.
        let _ = ch.send(body);
    })
}

fn json(ev: impl Serialize) -> InvokeResponseBody {
    InvokeResponseBody::Json(serde_json::to_string(&ev).unwrap_or_default())
}

#[tauri::command]
async fn list_workspaces(store: State<'_, Store>) -> R<Vec<Workspace>> {
    Ok(store.list_workspaces().await?)
}

#[tauri::command]
async fn create_workspace(store: State<'_, Store>, input: NewWorkspace) -> R<Workspace> {
    Ok(store.create_workspace(input).await?)
}

#[tauri::command]
async fn rename_workspace(store: State<'_, Store>, id: String, name: String) -> R<Workspace> {
    Ok(store.rename_workspace(&id, &name).await?)
}

#[tauri::command]
async fn delete_workspace(store: State<'_, Store>, id: String) -> R<()> {
    Ok(store.delete_workspace(&id).await?)
}

#[tauri::command]
async fn list_accounts(store: State<'_, Store>) -> R<Vec<Account>> {
    Ok(store.list_accounts().await?)
}

/// Without `config_dir`, creates a new empty folder `<app data>/<claude|codex>-accounts/<name>`;
/// the provider CLI fills it on first login. An existing folder (e.g. an older setup) can be reused.
#[tauri::command]
async fn add_account<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    provider: ProviderKind,
    name: String,
    config_dir: Option<String>,
) -> R<Account> {
    let dir = match config_dir.filter(|d| !d.trim().is_empty()) {
        Some(d) => d,
        None => {
            let dir = app
                .path()
                .app_data_dir()
                .map_err(|e| orkivo_core::Error::Io(e.to_string()))?
                .join(format!("{}-accounts", provider.executable()))
                .join(accounts::check_name(&name)?);
            std::fs::create_dir_all(&dir).map_err(orkivo_core::Error::from)?;
            dir.to_string_lossy().into_owned()
        }
    };
    Ok(store.add_account(provider, &name, &dir).await?)
}

/// Home folder of an Orkivo account of `provider`; `None` = the provider's own default login.
async fn account_home(
    store: &Store,
    provider: ProviderKind,
    account_id: Option<String>,
) -> R<Option<String>> {
    Ok(store.account_home(provider, account_id.as_deref()).await?)
}

/// HTML preview: pages and their linked files are served from a workspace folder over the
/// `orkivo-preview` scheme. Each preview gets a random token mapped to its root; the handler serves
/// only files inside that root, in a sandboxed iframe with its own origin, so a page can load its
/// CSS, images and scripts but cannot reach Orkivo or its IPC.
const PREVIEW_SCHEME: &str = "orkivo-preview";
const PREVIEW_MAX: u64 = 20 * 1024 * 1024;

#[derive(Default)]
struct PreviewRoots(std::sync::Mutex<std::collections::HashMap<String, String>>);

fn preview_base() -> String {
    if cfg!(windows) {
        format!("http://{PREVIEW_SCHEME}.localhost")
    } else {
        format!("{PREVIEW_SCHEME}://localhost")
    }
}

/// Files the in-app preview serves: web pages (with their folder's assets), images and PDFs.
fn previewable(path: &str) -> bool {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "html"
            | "htm"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "avif"
            | "svg"
            | "bmp"
            | "ico"
            | "pdf"
    )
}

/// Returns the URL that previews `path` (a page, image or PDF) from its workspace folder.
#[tauri::command]
async fn open_file_preview(
    store: State<'_, Store>,
    sup: State<'_, Sup>,
    roots: State<'_, PreviewRoots>,
    workspace_id: String,
    session_id: Option<String>,
    path: String,
) -> R<String> {
    if !previewable(&path) {
        return Err(
            orkivo_core::Error::InvalidInput("This file type has no preview.".into()).into(),
        );
    }
    let root = inspect_root(&store, &sup, &workspace_id, session_id.as_deref()).await?;
    Ok(register_preview(&roots, root, &path)?)
}

/// Checks `path` (relative to `root`) can be served and returns its preview URL.
fn register_preview(
    roots: &PreviewRoots,
    root: String,
    path: &str,
) -> Result<String, orkivo_core::Error> {
    workspace_inspector::read_asset(&root, path, PREVIEW_MAX)?;
    let token = uuid::Uuid::new_v4().simple().to_string();
    let mut map = roots.0.lock().unwrap();
    // Bounded: old previews stop resolving once many newer ones exist.
    if map.len() >= 64 {
        map.clear();
    }
    map.insert(token.clone(), root);
    let encoded: Vec<String> = path.split('/').map(percent_encode).collect();
    Ok(format!("{}/{token}/{}", preview_base(), encoded.join("/")))
}

/// Preview URL for a file a chat reply mentions: a page, image or PDF inside the chat's folder.
/// `path` is relative to that folder or an absolute path inside it.
#[tauri::command]
fn chat_file_preview<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    roots: State<'_, PreviewRoots>,
    id: String,
    path: String,
) -> R<String> {
    if !previewable(&path) {
        return Err(
            orkivo_core::Error::InvalidInput("This file type has no preview.".into()).into(),
        );
    }
    let chat = cli_chat::get(&chats_dir(&app)?, &id)?;
    let folder = chat.folder.trim_end_matches(['/', '\\']);
    let rel = path
        .strip_prefix(folder)
        .map(|r| r.trim_start_matches(['/', '\\']))
        .unwrap_or(&path);
    Ok(register_preview(&roots, chat.folder.clone(), rel)?)
}

/// Files Orkivo hands to the user's own apps instead of previewing: web pages, office documents,
/// audio and video. An allowlist, so scripts and executables in a workspace are never launched.
fn opens_externally(lower: &str) -> bool {
    let ext = lower.rsplit('.').next().unwrap_or("");
    matches!(
        ext,
        "html"
            | "htm"
            | "pdf"
            | "doc"
            | "docx"
            | "dot"
            | "dotx"
            | "rtf"
            | "odt"
            | "ott"
            | "pages"
            | "xls"
            | "xlsx"
            | "xlsm"
            | "ods"
            | "csv"
            | "tsv"
            | "numbers"
            | "ppt"
            | "pptx"
            | "pps"
            | "ppsx"
            | "odp"
            | "key"
            | "odg"
            | "vsdx"
            | "epub"
            | "mp3"
            | "wav"
            | "ogg"
            | "oga"
            | "opus"
            | "flac"
            | "m4a"
            | "aac"
            | "wma"
            | "mp4"
            | "m4v"
            | "webm"
            | "mov"
            | "mkv"
            | "avi"
            | "wmv"
    )
}

/// Opens a workspace file with the OS default app, or shows it in the file manager (`reveal`),
/// where the user can pick another app with "Open with".
#[tauri::command]
async fn open_externally<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    sup: State<'_, Sup>,
    workspace_id: String,
    session_id: Option<String>,
    path: String,
    reveal: bool,
) -> R<()> {
    use tauri_plugin_opener::OpenerExt;
    if !opens_externally(&path.to_ascii_lowercase()) {
        return Err(orkivo_core::Error::InvalidInput(
            "Orkivo does not open this file type in other apps.".into(),
        )
        .into());
    }
    let root = inspect_root(&store, &sup, &workspace_id, session_id.as_deref()).await?;
    let file = workspace_inspector::resolve_file(&root, &path)?;
    let result = if reveal {
        app.opener().reveal_item_in_dir(&file)
    } else {
        app.opener().open_path(file.to_string_lossy(), None::<&str>)
    };
    result.map_err(|e| orkivo_core::Error::Io(e.to_string()))?;
    Ok(())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ZipListing {
    entries: Vec<workspace_inspector::ZipEntry>,
    total: usize,
}

/// Compressed files the Files drawer can list. Keep in sync with `ARCHIVE` in WorkspaceDrawers.tsx.
fn is_archive(lower: &str) -> bool {
    [
        ".zip", ".tar", ".tar.gz", ".tgz", ".7z", ".rar", ".gz", ".bz2", ".tbz", ".tbz2", ".xz",
        ".txz", ".zst", ".tzst", ".lz", ".lzma", ".z", ".cab", ".iso", ".arj", ".lzh", ".cpio",
        ".rpm", ".deb", ".wim", ".jar", ".war", ".apk",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

/// Lists a workspace archive: names and sizes of the first 5000 entries. zip and tar/tar.gz are
/// read natively; other formats use the system 7-Zip. Nothing is extracted.
#[tauri::command]
async fn list_archive_entries(
    store: State<'_, Store>,
    sup: State<'_, Sup>,
    workspace_id: String,
    session_id: Option<String>,
    path: String,
) -> R<ZipListing> {
    const LIMIT: usize = 5000;
    let lower = path.to_ascii_lowercase();
    if !is_archive(&lower) {
        return Err(orkivo_core::Error::InvalidInput("Not a supported archive.".into()).into());
    }
    let root = inspect_root(&store, &sup, &workspace_id, session_id.as_deref()).await?;
    let zip = [".zip", ".jar", ".war", ".apk"]
        .iter()
        .any(|e| lower.ends_with(e));
    let tar = [".tar", ".tar.gz", ".tgz"]
        .iter()
        .any(|e| lower.ends_with(e));
    let (entries, total) = if zip || tar {
        tauri::async_runtime::spawn_blocking(move || {
            if zip {
                workspace_inspector::list_zip(&root, &path, LIMIT)
            } else {
                orkivo_core::archive_preview::list_tar(&root, &path, LIMIT)
            }
        })
        .await
        .map_err(|e| orkivo_core::Error::Io(e.to_string()))??
    } else {
        orkivo_core::archive_preview::list_7z(&root, &path, LIMIT).await?
    };
    Ok(ZipListing { entries, total })
}

fn percent_encode(part: &str) -> String {
    part.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn percent_decode(part: &str) -> Option<String> {
    let bytes = part.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = std::str::from_utf8(bytes.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn preview_mime(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" | "map" => "application/json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "ico" => "image/x-icon",
        "bmp" => "image/bmp",
        "pdf" => "application/pdf",
        "woff" => "font/woff",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        "otf" => "font/otf",
        "txt" | "md" => "text/plain; charset=utf-8",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "m4a" | "aac" => "audio/mp4",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

fn preview_response(roots: &PreviewRoots, uri_path: &str) -> tauri::http::Response<Vec<u8>> {
    let respond = |status: u16, mime: &str, body: Vec<u8>| {
        let preview = preview_base();
        tauri::http::Response::builder()
            .status(status)
            .header("Content-Type", mime)
            .header("X-Content-Type-Options", "nosniff")
            // The page may load its own folder's files and public https resources, nothing from the app.
            .header(
                "Content-Security-Policy",
                format!(
                    "default-src {preview} https: data: blob:; script-src {preview} https: 'unsafe-inline' 'unsafe-eval' blob:; \
                     style-src {preview} https: 'unsafe-inline'; img-src {preview} https: data: blob:; \
                     connect-src {preview} https:; frame-ancestors *; form-action 'none'"
                ),
            )
            .body(body)
            .unwrap()
    };
    let mut parts = uri_path.trim_start_matches('/').splitn(2, '/');
    let (Some(token), Some(rest)) = (parts.next(), parts.next()) else {
        return respond(404, "text/plain", b"Not found".to_vec());
    };
    let Some(root) = roots.0.lock().unwrap().get(token).cloned() else {
        return respond(
            404,
            "text/plain",
            b"Preview expired; open it again.".to_vec(),
        );
    };
    let Some(path) = rest
        .split('/')
        .map(percent_decode)
        .collect::<Option<Vec<_>>>()
        .map(|p| p.join("/"))
    else {
        return respond(400, "text/plain", b"Bad path".to_vec());
    };
    match workspace_inspector::read_asset(&root, &path, PREVIEW_MAX) {
        Ok(bytes) => respond(200, preview_mime(&path), bytes),
        Err(_) => respond(404, "text/plain", b"Not found".to_vec()),
    }
}

fn dbhub_dir<Rt: tauri::Runtime>(
    app: &tauri::AppHandle<Rt>,
) -> Result<std::path::PathBuf, orkivo_core::Error> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|e| orkivo_core::Error::Io(e.to_string()))?
        .join("dbhub"))
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DbhubOutcome {
    target: dbhub::Target,
    ok: bool,
    message: String,
}

#[tauri::command]
fn dbhub_list<Rt: tauri::Runtime>(app: tauri::AppHandle<Rt>) -> R<Vec<dbhub::Connection>> {
    let dir = dbhub_dir(&app)?;
    // Older connections may be read-write or lack the agent rules; their configs are rewritten.
    dbhub::upgrade(&dir)?;
    Ok(dbhub::list(&dir))
}

/// Saves the chosen connections, passwords removed, to a file the user picks.
#[tauri::command]
async fn dbhub_export<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    names: Vec<String>,
) -> R<Option<String>> {
    if names.is_empty() {
        return Err(
            orkivo_core::Error::InvalidInput("Choose at least one connection.".into()).into(),
        );
    }
    let bytes = dbhub::export(&dbhub_dir(&app)?, &names)?;
    let Some(file) = rfd::AsyncFileDialog::new()
        .set_title("Export database connections")
        .set_file_name("orkivo-databases.json")
        .add_filter("Orkivo databases", &["json"])
        .save_file()
        .await
    else {
        return Ok(None);
    };
    let mut out = file.path().to_path_buf();
    if out
        .extension()
        .is_none_or(|e| !e.eq_ignore_ascii_case("json"))
    {
        out.set_extension("json");
    }
    std::fs::write(&out, bytes).map_err(orkivo_core::Error::from)?;
    Ok(Some(out.to_string_lossy().into_owned()))
}

/// Reads an export file the user picks; nothing is added until the user reviews each connection.
#[tauri::command]
async fn dbhub_open_import() -> R<Option<Vec<dbhub::Shared>>> {
    let Some(file) = rfd::AsyncFileDialog::new()
        .set_title("Import database connections")
        .add_filter("Orkivo databases", &["json"])
        .pick_file()
        .await
    else {
        return Ok(None);
    };
    let bytes = std::fs::read(file.path()).map_err(orkivo_core::Error::from)?;
    Ok(Some(dbhub::parse_import(&bytes)?))
}

/// Provider commands that `dbhub_add` (for `targets`) or `dbhub_set_targets` (also `removed`)
/// would run; they carry the config path, never the DSN.
#[tauri::command]
fn dbhub_preview<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    name: String,
    targets: Vec<dbhub::Target>,
    removed: Option<Vec<dbhub::Target>>,
) -> R<Vec<String>> {
    let name = dbhub::check_name(&name)?;
    let path = dbhub::config_path(&dbhub_dir(&app)?, name);
    let line = |t: &dbhub::Target, args: Vec<String>| {
        format!("{} {}", t.provider.executable(), args.join(" "))
    };
    Ok(targets
        .iter()
        .map(|t| line(t, dbhub::add_args(t.provider, name, &path)))
        .chain(
            removed
                .iter()
                .flatten()
                .map(|t| line(t, dbhub::remove_args(t.provider, name))),
        )
        .collect())
}

/// Saves the connection (always read-only) and registers it in each account.
#[tauri::command]
async fn dbhub_add<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    name: String,
    dsn: String,
    targets: Vec<dbhub::Target>,
) -> R<Vec<DbhubOutcome>> {
    let name = dbhub::check_name(&name)?.to_owned();
    let engine = dbhub::engine(&dsn)?;
    if targets.is_empty() {
        return Err(orkivo_core::Error::InvalidInput("choose at least one account".into()).into());
    }
    let dir = dbhub_dir(&app)?;
    if dbhub::get(&dir, &name).is_ok() {
        return Err(
            orkivo_core::Error::InvalidInput(format!("a connection named {name} exists")).into(),
        );
    }
    let mut conn = dbhub::Connection {
        name: name.clone(),
        engine,
        readonly: true,
        targets: vec![],
    };
    let path = dbhub::save(&dir, &name, &dsn, &conn)?;
    let mut outcomes = Vec::new();
    for target in targets {
        let result = match account_home(&store, target.provider, target.account_id.clone()).await {
            Ok(home) => dbhub::run(
                &store,
                target.provider,
                home.as_deref(),
                &dbhub::add_args(target.provider, &name, &path),
            )
            .await
            .map_err(|e| e.to_string()),
            Err(e) => Err(e.message),
        };
        if result.is_ok() {
            conn.targets.push(target.clone());
        }
        outcomes.push(DbhubOutcome {
            target,
            ok: result.is_ok(),
            message: result.err().unwrap_or_default(),
        });
    }
    if conn.targets.is_empty() {
        dbhub::delete_files(&dir, &name)?;
    } else {
        dbhub::save(&dir, &name, &dsn, &conn)?;
    }
    Ok(outcomes)
}

/// Changes which accounts have the connection: registers it in added ones and unregisters it from
/// removed ones. A failed account keeps its previous state; the DSN is not needed or changed.
#[tauri::command]
async fn dbhub_set_targets<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    name: String,
    targets: Vec<dbhub::Target>,
) -> R<Vec<DbhubOutcome>> {
    if targets.is_empty() {
        return Err(orkivo_core::Error::InvalidInput(
            "choose at least one account (remove the connection instead)".into(),
        )
        .into());
    }
    let dir = dbhub_dir(&app)?;
    let mut conn = dbhub::get(&dir, &name)?;
    let path = dbhub::config_path(&dir, &conn.name);
    let added: Vec<_> = targets
        .iter()
        .filter(|t| !conn.targets.contains(t))
        .cloned()
        .collect();
    let removed: Vec<_> = conn
        .targets
        .iter()
        .filter(|t| !targets.contains(t))
        .cloned()
        .collect();
    let mut outcomes = Vec::new();
    for (target, add) in added
        .into_iter()
        .map(|t| (t, true))
        .chain(removed.into_iter().map(|t| (t, false)))
    {
        let args = if add {
            dbhub::add_args(target.provider, &conn.name, &path)
        } else {
            dbhub::remove_args(target.provider, &conn.name)
        };
        let result = match account_home(&store, target.provider, target.account_id.clone()).await {
            Ok(home) => dbhub::run(&store, target.provider, home.as_deref(), &args)
                .await
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.message),
        };
        if result.is_ok() {
            if add {
                conn.targets.push(target.clone());
            } else {
                conn.targets.retain(|t| t != &target);
            }
        }
        outcomes.push(DbhubOutcome {
            target,
            ok: result.is_ok(),
            message: result.err().unwrap_or_default(),
        });
    }
    dbhub::save_meta(&dir, &conn)?;
    Ok(outcomes)
}

/// Unregisters the connection from its accounts and deletes its files (the database is untouched).
#[tauri::command]
async fn dbhub_remove<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    name: String,
) -> R<Vec<DbhubOutcome>> {
    let dir = dbhub_dir(&app)?;
    let conn = dbhub::get(&dir, &name)?;
    let mut outcomes = Vec::new();
    for target in conn.targets {
        let result = match account_home(&store, target.provider, target.account_id.clone()).await {
            Ok(home) => dbhub::run(
                &store,
                target.provider,
                home.as_deref(),
                &dbhub::remove_args(target.provider, &conn.name),
            )
            .await
            .map_err(|e| e.to_string()),
            Err(e) => Err(e.message),
        };
        outcomes.push(DbhubOutcome {
            target,
            ok: result.is_ok(),
            message: result.err().unwrap_or_default(),
        });
    }
    dbhub::delete_files(&dir, &conn.name)?;
    Ok(outcomes)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct McpAccount {
    target: dbhub::Target,
    servers: Vec<mcp_servers::Server>,
    error: Option<String>,
}

/// MCP servers of every account: each provider's default login, then the added accounts.
#[tauri::command]
async fn mcp_installed(store: State<'_, Store>) -> R<Vec<McpAccount>> {
    let mut targets: Vec<dbhub::Target> = ProviderKind::ALL
        .into_iter()
        .map(|provider| dbhub::Target {
            provider,
            account_id: None,
        })
        .collect();
    for a in store.list_accounts().await? {
        if let Some(provider) = ProviderKind::parse(&a.provider_kind) {
            targets.push(dbhub::Target {
                provider,
                account_id: Some(a.id),
            });
        }
    }
    let mut out = Vec::new();
    for target in targets {
        let result = match account_home(&store, target.provider, target.account_id.clone()).await {
            Ok(home) => mcp_servers::installed(&store, target.provider, home.as_deref())
                .await
                .map_err(|e| e.to_string()),
            Err(e) => Err(e.message),
        };
        let (servers, error) = match result {
            Ok(servers) => (servers, None),
            Err(e) => (vec![], Some(e)),
        };
        out.push(McpAccount {
            target,
            servers,
            error,
        });
    }
    Ok(out)
}

/// The commands `mcp_install` would run, with env and header values masked.
#[tauri::command]
fn mcp_preview(
    name: String,
    spec: mcp_servers::Spec,
    targets: Vec<dbhub::Target>,
) -> R<Vec<String>> {
    let name = mcp_servers::check_name(&name)?;
    mcp_servers::check(&spec)?;
    let shown = mcp_servers::masked(&spec);
    targets
        .iter()
        .map(|t| {
            let args = mcp_servers::add_args(t.provider, name, &shown)?;
            Ok(format!("{} {}", t.provider.executable(), args.join(" ")))
        })
        .collect::<Result<_, orkivo_core::Error>>()
        .map_err(Into::into)
}

/// Adds the server to each account; one failed account does not stop the others.
#[tauri::command]
async fn mcp_install(
    store: State<'_, Store>,
    name: String,
    spec: mcp_servers::Spec,
    targets: Vec<dbhub::Target>,
) -> R<Vec<DbhubOutcome>> {
    let name = mcp_servers::check_name(&name)?.to_owned();
    mcp_servers::check(&spec)?;
    if targets.is_empty() {
        return Err(orkivo_core::Error::InvalidInput("choose at least one account".into()).into());
    }
    let mut outcomes = Vec::new();
    for target in targets {
        let result = match account_home(&store, target.provider, target.account_id.clone()).await {
            Ok(home) => {
                mcp_servers::install(&store, target.provider, home.as_deref(), &name, &spec)
                    .await
                    .map_err(|e| e.to_string())
            }
            Err(e) => Err(e.message),
        };
        outcomes.push(DbhubOutcome {
            target,
            ok: result.is_ok(),
            message: result.err().unwrap_or_default(),
        });
    }
    Ok(outcomes)
}

/// Removes one server from one account.
#[tauri::command]
async fn mcp_remove(store: State<'_, Store>, name: String, target: dbhub::Target) -> R<()> {
    let home = account_home(&store, target.provider, target.account_id).await?;
    mcp_servers::uninstall(&store, target.provider, home.as_deref(), &name).await?;
    Ok(())
}

#[tauri::command]
fn extension_support(provider: ProviderKind) -> inventory::ExtensionSupport {
    inventory::support(provider)
}

/// Installed plugins and Skills of one account (read-only).
#[tauri::command]
async fn installed_extensions(
    store: State<'_, Store>,
    provider: ProviderKind,
    account_id: Option<String>,
) -> R<inventory::Inventory> {
    let home = account_home(&store, provider, account_id).await?;
    Ok(inventory::installed(&store, provider, home.as_deref()).await?)
}

/// Plugin catalog of the account's configured marketplaces (read-only).
#[tauri::command]
async fn available_plugins(
    store: State<'_, Store>,
    provider: ProviderKind,
    account_id: Option<String>,
) -> R<Vec<inventory::AvailablePlugin>> {
    let home = account_home(&store, provider, account_id).await?;
    Ok(inventory::available(&store, provider, home.as_deref()).await?)
}

/// Installs, removes, enables or disables one plugin in one account (user scope).
#[tauri::command]
async fn change_plugin(
    store: State<'_, Store>,
    provider: ProviderKind,
    account_id: Option<String>,
    action: inventory::PluginAction,
    plugin_id: String,
    approve_code: bool,
) -> R<String> {
    let home = account_home(&store, provider, account_id).await?;
    Ok(inventory::change_plugin(
        &store,
        provider,
        home.as_deref(),
        action,
        &plugin_id,
        approve_code,
    )
    .await?)
}

/// Reads a skill folder the user picked, for review before install (read-only).
#[tauri::command]
async fn preview_skill(source_dir: String) -> R<inventory::SkillPreview> {
    tauri::async_runtime::spawn_blocking(move || inventory::preview_skill(&source_dir))
        .await
        .map_err(|_| orkivo_core::Error::Io("skill task failed".into()))?
        .map_err(Into::into)
}

/// Saves a share package with the chosen account Skills and plugins; None if the user cancels.
#[tauri::command]
async fn export_share_package(
    store: State<'_, Store>,
    provider: ProviderKind,
    account_id: Option<String>,
    skills: Vec<String>,
    plugins: Vec<String>,
) -> R<Option<String>> {
    if skills.is_empty() && plugins.is_empty() {
        return Err(orkivo_core::Error::InvalidInput(
            "Choose at least one skill or plugin.".into(),
        )
        .into());
    }
    let home = account_home(&store, provider, account_id).await?;
    let Some(file) = rfd::AsyncFileDialog::new()
        .set_title("Export Skills and plugins")
        .set_file_name("orkivo-share.zip")
        .add_filter("Orkivo share package", &["zip"])
        .save_file()
        .await
    else {
        return Ok(None);
    };
    let mut out = file.path().to_path_buf();
    if out
        .extension()
        .is_none_or(|e| !e.eq_ignore_ascii_case("zip"))
    {
        out.set_extension("zip");
    }
    let shown = out.to_string_lossy().into_owned();
    tauri::async_runtime::spawn_blocking(move || {
        orkivo_core::share::export(provider, home.as_deref(), &skills, &plugins, &out)
    })
    .await
    .map_err(|_| orkivo_core::Error::Io("export task failed".into()))??;
    Ok(Some(shown))
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct OpenedPackage {
    path: String,
    preview: orkivo_core::share::PackagePreview,
}

/// Picks a share package and returns what it holds, for review; nothing is installed.
#[tauri::command]
async fn open_share_package() -> R<Option<OpenedPackage>> {
    let Some(file) = rfd::AsyncFileDialog::new()
        .set_title("Import Skills and plugins")
        .add_filter("Orkivo share package", &["zip"])
        .pick_file()
        .await
    else {
        return Ok(None);
    };
    let path = file.path().to_path_buf();
    let preview = tauri::async_runtime::spawn_blocking({
        let path = path.clone();
        move || orkivo_core::share::preview(&path)
    })
    .await
    .map_err(|_| orkivo_core::Error::Io("package task failed".into()))??;
    Ok(Some(OpenedPackage {
        path: path.to_string_lossy().into_owned(),
        preview,
    }))
}

/// Imports the chosen items of a package into one account. Skills never overwrite; plugins need
/// `approve_code`. Returns a line per item; fails if any item failed.
#[tauri::command]
async fn import_share_package(
    store: State<'_, Store>,
    provider: ProviderKind,
    account_id: Option<String>,
    path: String,
    skills: Vec<String>,
    plugins: Vec<String>,
    approve_code: bool,
) -> R<String> {
    let path = std::path::PathBuf::from(path);
    if path
        .extension()
        .is_none_or(|e| !e.eq_ignore_ascii_case("zip"))
        || !path.is_file()
    {
        return Err(orkivo_core::Error::InvalidInput(
            "Pick an Orkivo share package (.zip).".into(),
        )
        .into());
    }
    let home = account_home(&store, provider, account_id).await?;
    let preview = {
        let path = path.clone();
        tauri::async_runtime::spawn_blocking(move || orkivo_core::share::preview(&path))
            .await
            .map_err(|_| orkivo_core::Error::Io("package task failed".into()))??
    };
    let mut lines = Vec::new();
    let mut failed = false;
    for name in skills {
        let (home, path, n) = (home.clone(), path.clone(), name.clone());
        let r = tauri::async_runtime::spawn_blocking(move || {
            orkivo_core::share::import_skill(provider, home.as_deref(), &path, &n)
        })
        .await
        .map_err(|_| orkivo_core::Error::Io("import task failed".into()))?;
        failed |= r.is_err();
        lines.push(match r {
            Ok(()) => format!("skill {name}: installed"),
            Err(e) => format!("skill {name}: {e}"),
        });
    }
    for id in plugins {
        let Some(p) = preview.plugins.iter().find(|p| p.id == id) else {
            failed = true;
            lines.push(format!("plugin {id}: not in this package"));
            continue;
        };
        let r =
            orkivo_core::share::import_plugin(&store, provider, home.as_deref(), p, approve_code)
                .await;
        failed |= r.is_err();
        lines.push(match r {
            Ok(_) => format!("plugin {id}: installed"),
            Err(e) => format!("plugin {id}: {e}"),
        });
    }
    if failed {
        return Err(orkivo_core::Error::InvalidInput(lines.join("\n")).into());
    }
    Ok(lines.join("\n"))
}

/// Copies a skill folder into one account; never overwrites an existing skill.
#[tauri::command]
async fn install_skill(
    store: State<'_, Store>,
    provider: ProviderKind,
    account_id: Option<String>,
    source_dir: String,
) -> R<String> {
    let home = account_home(&store, provider, account_id).await?;
    tauri::async_runtime::spawn_blocking(move || {
        inventory::install_skill(provider, home.as_deref(), &source_dir)
    })
    .await
    .map_err(|_| orkivo_core::Error::Io("skill task failed".into()))?
    .map_err(Into::into)
}

#[tauri::command]
async fn plugin_details(
    store: State<'_, Store>,
    provider: ProviderKind,
    account_id: Option<String>,
    plugin_id: String,
) -> R<String> {
    let home = account_home(&store, provider, account_id).await?;
    Ok(inventory::details(&store, provider, home.as_deref(), &plugin_id).await?)
}

#[tauri::command]
async fn remove_account(store: State<'_, Store>, id: String) -> R<()> {
    Ok(store.remove_account(&id).await?)
}

#[tauri::command]
async fn set_default_account(store: State<'_, Store>, id: String) -> R<()> {
    Ok(store.set_default_account(&id).await?)
}

#[tauri::command]
async fn set_account_model(
    store: State<'_, Store>,
    id: String,
    model: Option<String>,
) -> R<Account> {
    Ok(store.set_account_model(&id, model.as_deref()).await?)
}

#[tauri::command]
async fn list_providers() -> R<Vec<ProviderStatus>> {
    tauri::async_runtime::spawn_blocking(provider::detect_all)
        .await
        .map_err(|_| orkivo_core::Error::Io("detection task failed".into()).into())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProfileView {
    #[serde(flatten)]
    profile: ConnectionProfile,
    /// PATH now resolves to a different executable (typically a provider auto-update).
    /// Launches keep using the confirmed one until the user re-confirms.
    path_now: Option<String>,
}

#[tauri::command]
async fn list_connection_profiles(store: State<'_, Store>) -> R<Vec<ProfileView>> {
    let path = provider::search_path();
    Ok(store
        .list_profiles()
        .await?
        .into_iter()
        .map(|profile| {
            let path_now = ProviderKind::parse(&profile.provider_kind)
                .and_then(|k| provider::locate(k, path.as_deref()))
                .and_then(|p| std::fs::canonicalize(p).ok())
                .map(|p| p.to_string_lossy().into_owned())
                .filter(|p| *p != profile.executable_path);
            ProfileView { profile, path_now }
        })
        .collect())
}

/// The user confirms the executable found on PATH for `kind`; it must pass the trust policy.
#[tauri::command]
async fn confirm_executable(store: State<'_, Store>, kind: ProviderKind) -> R<ConnectionProfile> {
    let path = provider::search_path();
    let found = provider::locate(kind, path.as_deref()).ok_or(orkivo_core::Error::NotFound)?;
    let t = verify_executable(&found)?;
    Ok(store
        .upsert_profile(
            kind,
            kind.label(),
            &t.path.to_string_lossy(),
            &t.fingerprint,
        )
        .await?)
}

/// Install or sign-in in progress per provider (ADR 0021); only one at a time each.
#[derive(Default)]
pub(crate) struct SetupRuns(
    std::sync::Mutex<std::collections::HashMap<ProviderKind, Arc<setup::Run>>>,
);

impl SetupRuns {
    /// Claims `kind` and starts the run in one step, so a cancel always finds what is running.
    fn start(
        &self,
        kind: ProviderKind,
        start: impl FnOnce() -> Result<setup::Run, orkivo_core::Error>,
    ) -> Result<Arc<setup::Run>, orkivo_core::Error> {
        let mut runs = self.0.lock().unwrap();
        if runs.contains_key(&kind) {
            return Err(orkivo_core::Error::Busy);
        }
        let run = Arc::new(start()?);
        runs.insert(kind, run.clone());
        Ok(run)
    }
    fn get(&self, kind: ProviderKind) -> Result<Arc<setup::Run>, orkivo_core::Error> {
        self.0
            .lock()
            .unwrap()
            .get(&kind)
            .cloned()
            .ok_or(orkivo_core::Error::NotRunning)
    }
    /// Waits for `run` off the async runtime, then frees `kind`.
    async fn finish(
        &self,
        kind: ProviderKind,
        run: Arc<setup::Run>,
        timeout: Duration,
        on_line: Channel<String>,
    ) -> Result<(), orkivo_core::Error> {
        let waiting = run.clone();
        let result = tauri::async_runtime::spawn_blocking(move || {
            waiting.wait(timeout, |line| {
                let _ = on_line.send(line);
            })
        })
        .await;
        let mut runs = self.0.lock().unwrap();
        if runs.get(&kind).is_some_and(|r| Arc::ptr_eq(r, &run)) {
            runs.remove(&kind);
        }
        result.map_err(|_| orkivo_core::Error::Io("setup task failed".into()))?
    }
    /// App exit: nothing started by setup outlives Orkivo.
    fn cancel_all(&self) {
        for run in self.0.lock().unwrap().values() {
            run.cancel();
        }
    }
}

/// Runs the provider's official installer, which the user confirmed after seeing the command,
/// then detects the provider again. Installer output streams over `on_line`.
#[tauri::command]
async fn install_provider(
    runs: State<'_, SetupRuns>,
    kind: ProviderKind,
    on_line: Channel<String>,
) -> R<ProviderStatus> {
    let run = runs.start(kind, || setup::Run::install(kind))?;
    runs.finish(kind, run, setup::INSTALL_TIMEOUT, on_line)
        .await?;
    Ok(provider::detect(kind, provider::search_path().as_deref()))
}

/// Signs in an Orkivo account's login folder or (`account_id` None) the provider's default one.
/// Codex signs in through its app-server (`account/login/start`, docs/provider-engine.md P5) and
/// Orkivo opens the browser; Claude Code runs its own `claude auth login`. Resolves when the
/// sign-in succeeded; Orkivo never reads what the CLI stores.
#[tauri::command]
async fn provider_login<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    runs: State<'_, SetupRuns>,
    kind: ProviderKind,
    account_id: Option<String>,
    on_line: Channel<String>,
) -> R<()> {
    let home = account_home(&store, kind, account_id).await?;
    if kind == ProviderKind::Codex {
        let open = |url: &str| {
            use tauri_plugin_opener::OpenerExt;
            let ok = is_sign_in_url(url);
            if ok {
                let _ = app.opener().open_url(url, None::<&str>);
            }
            ok
        };
        return Ok(orkivo_core::engine::codex::sign_in(
            &store,
            home.as_deref(),
            setup::LOGIN_TIMEOUT,
            |line| {
                let _ = on_line.send(line);
            },
            open,
        )
        .await?);
    }
    let profile = store
        .list_profiles()
        .await?
        .into_iter()
        .find(|p| p.provider_kind == kind.as_str())
        .ok_or(orkivo_core::Error::NotFound)?;
    let exe = provider::recheck_executable(
        std::path::Path::new(&profile.executable_path),
        &profile.fingerprint,
    )?;
    let run = runs.start(kind, || setup::Run::login(kind, &exe.path, home.as_deref()))?;
    Ok(runs
        .finish(kind, run, setup::LOGIN_TIMEOUT, on_line)
        .await?)
}

/// Sites a provider's own sign-in sends the browser to; nothing else is opened from its output.
const SIGN_IN_HOSTS: &[&str] = &[
    "claude.ai",
    "claude.com",
    "anthropic.com",
    "openai.com",
    "chatgpt.com",
];

/// True for an `https` link on a provider's sign-in site (or a subdomain), without user info.
fn is_sign_in_url(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    u.scheme() == "https"
        && u.username().is_empty()
        && u.password().is_none()
        && u.host_str().is_some_and(|h| {
            SIGN_IN_HOSTS
                .iter()
                .any(|s| h == *s || h.ends_with(&format!(".{s}")))
        })
}

/// Opens the sign-in link the CLI printed in the default browser (Windows: the CLI started in
/// Orkivo's terminal may not open it itself).
#[tauri::command]
fn open_sign_in_page<Rt: tauri::Runtime>(app: tauri::AppHandle<Rt>, url: String) -> R<()> {
    use tauri_plugin_opener::OpenerExt;
    if !is_sign_in_url(&url) {
        return Err(orkivo_core::Error::InvalidInput("not a sign-in link".into()).into());
    }
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|e| orkivo_core::Error::Io(e.to_string()).into())
}

/// A code the browser showed, typed into the running sign-in.
#[tauri::command]
fn provider_login_input(runs: State<'_, SetupRuns>, kind: ProviderKind, text: String) -> R<()> {
    Ok(runs.get(kind)?.send(&text)?)
}

/// Stops the install or sign-in running for `kind`, if any.
#[tauri::command]
fn setup_cancel(runs: State<'_, SetupRuns>, kind: ProviderKind) {
    if let Ok(run) = runs.get(kind) {
        run.cancel();
    }
    if kind == ProviderKind::Codex {
        orkivo_core::engine::codex::cancel_sign_in();
    }
}

/// Whether a Codex login is signed in, and its plan, from the app-server (`account/read`).
#[tauri::command]
async fn account_status(
    store: State<'_, Store>,
    account_id: Option<String>,
) -> R<orkivo_core::engine::codex::AccountStatus> {
    let home = account_home(&store, ProviderKind::Codex, account_id).await?;
    Ok(orkivo_core::engine::codex::account_status(&store, home.as_deref()).await?)
}

#[tauri::command]
async fn start_session(
    sup: State<'_, Sup>,
    workspace_id: String,
    profile_id: String,
    launch: Option<orkivo_core::session::LaunchOptions>,
    rows: u16,
    cols: u16,
    on_event: Channel<InvokeResponseBody>,
) -> R<SessionRecord> {
    Ok(sup
        .start_with(
            &workspace_id,
            &profile_id,
            &launch.unwrap_or_default(),
            rows,
            cols,
            channel_sink(on_event),
        )
        .await?)
}

/// A plain shell for a split pane, started in `cwd` or the workspace folder.
#[tauri::command]
#[allow(clippy::too_many_arguments)] // Tauri injects state; the IPC arguments are flat by design.
async fn start_shell(
    store: State<'_, Store>,
    sup: State<'_, Sup>,
    workspace_id: String,
    cwd: Option<String>,
    host_id: Option<String>,
    rows: u16,
    cols: u16,
    on_event: Channel<InvokeResponseBody>,
) -> R<String> {
    // A pane on an SSH host runs `ssh` instead of a local shell.
    if let Some(host_id) = host_id {
        let host = store.get_ssh_host(&host_id).await?;
        return Ok(sup.start_ssh(&host, rows, cols, channel_sink(on_event))?);
    }
    let cwd = match cwd {
        Some(cwd) => cwd,
        // A plain terminal tab (no workspace) starts in the home folder, like a normal terminal.
        None if workspace_id.is_empty() => std::env::home_dir()
            .map(|home| home.to_string_lossy().into_owned())
            .ok_or_else(|| orkivo_core::Error::InvalidInput("home folder not found".into()))?,
        None => workspace_folder(&store, &workspace_id).await?,
    };
    Ok(sup.start_shell(&cwd, rows, cols, channel_sink(on_event))?)
}

#[tauri::command]
async fn list_ssh_hosts(store: State<'_, Store>) -> R<Vec<orkivo_core::ssh_hosts::SshHost>> {
    Ok(store.list_ssh_hosts().await?)
}

#[tauri::command]
async fn add_ssh_host(
    store: State<'_, Store>,
    name: String,
    destination: String,
    port: Option<i64>,
) -> R<orkivo_core::ssh_hosts::SshHost> {
    Ok(store.add_ssh_host(&name, &destination, port).await?)
}

/// Forgets the host only; panes already open stay until closed.
#[tauri::command]
async fn remove_ssh_host(store: State<'_, Store>, id: String) -> R<()> {
    Ok(store.remove_ssh_host(&id).await?)
}

/// Called once per page load: stops shells from a previous page that no tab re-attaches.
#[tauri::command]
fn stop_orphan_shells(sup: State<'_, Sup>, keep: Vec<String>) -> usize {
    sup.stop_shells(&keep)
}

/// Git branch of a live pane's current folder (follows `cd` on Linux).
#[tauri::command]
async fn session_branch(sup: State<'_, Sup>, id: String) -> R<Option<String>> {
    let cwd = sup.cwd(&id)?;
    Ok(workspace_inspector::current_branch(&cwd).await?)
}

#[tauri::command]
fn session_cwd(sup: State<'_, Sup>, id: String) -> R<String> {
    Ok(sup.cwd(&id)?)
}

/// Chats (ADR 0020): records in `<app data>/chats`, private chat folders in `<app data>/chats/files`.
fn chats_dir<Rt: tauri::Runtime>(
    app: &tauri::AppHandle<Rt>,
) -> Result<std::path::PathBuf, orkivo_core::Error> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|e| orkivo_core::Error::Io(e.to_string()))?
        .join("chats"))
}

/// Replies in progress, by chat id; Stop cancels one.
#[derive(Default)]
pub(crate) struct ChatRuns(
    std::sync::Mutex<std::collections::HashMap<String, cli_chat::CancellationToken>>,
);

impl ChatRuns {
    pub(crate) fn is_idle(&self) -> bool {
        self.0.lock().unwrap().is_empty()
    }
    /// Registers a reply of the chat; refused while the chat is busy.
    fn start(&self, id: &str) -> Result<ChatRun<'_>, orkivo_core::Error> {
        self.reserve(id)
            .ok_or_else(|| orkivo_core::Error::InvalidInput("This chat is still answering.".into()))
    }
    /// Holds the chat for one change (revert, settings, delete, …); refused while it is busy.
    fn idle(&self, id: &str) -> Result<ChatRun<'_>, orkivo_core::Error> {
        self.reserve(id)
            .ok_or_else(|| orkivo_core::Error::Conflict("Wait for the reply to finish.".into()))
    }
    fn reserve(&self, id: &str) -> Option<ChatRun<'_>> {
        let mut map = self.0.lock().unwrap();
        if map.contains_key(id) {
            return None;
        }
        let cancel = cli_chat::CancellationToken::new();
        map.insert(id.to_owned(), cancel.clone());
        Some(ChatRun {
            runs: self,
            id: id.to_owned(),
            cancel,
        })
    }
    fn cancel_all(&self) {
        self.0.lock().unwrap().values().for_each(|c| c.cancel());
    }
}

/// A chat held by one command, taken before it reads the chat or its account and released
/// when dropped, also when the command is cancelled or panics.
struct ChatRun<'a> {
    runs: &'a ChatRuns,
    id: String,
    cancel: cli_chat::CancellationToken,
}

impl Drop for ChatRun<'_> {
    fn drop(&mut self) {
        self.runs.0.lock().unwrap().remove(&self.id);
    }
}

#[tauri::command]
fn chat_list<Rt: tauri::Runtime>(app: tauri::AppHandle<Rt>) -> R<Vec<cli_chat::ChatSummary>> {
    Ok(cli_chat::list(&chats_dir(&app)?))
}

#[tauri::command]
fn chat_get<Rt: tauri::Runtime>(app: tauri::AppHandle<Rt>, id: String) -> R<cli_chat::Chat> {
    Ok(cli_chat::get(&chats_dir(&app)?, &id)?)
}

/// The chat folder's `CLAUDE.md` / `AGENTS.md`, shared by every chat in that folder.
#[tauri::command]
fn chat_memory_get<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    id: String,
) -> R<cli_chat::ProjectMemory> {
    Ok(cli_chat::get_memory(&chats_dir(&app)?, &id)?)
}

#[tauri::command]
fn chat_memory_set<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    id: String,
    read: cli_chat::ProjectMemory,
    content: String,
) -> R<cli_chat::ProjectMemory> {
    Ok(cli_chat::set_memory(
        &chats_dir(&app)?,
        &id,
        &read,
        &content,
    )?)
}

/// Model for the chat's next replies; refused while a reply is running.
#[tauri::command]
fn chat_set_model<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    runs: State<'_, ChatRuns>,
    id: String,
    model: String,
) -> R<cli_chat::Chat> {
    let _run = runs.idle(&id)?;
    Ok(cli_chat::set_model(&chats_dir(&app)?, &id, &model)?)
}

/// Whether the chat's next replies skip the account's MCP servers; refused while a reply is running.
#[tauri::command]
fn chat_set_mcp_off<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    runs: State<'_, ChatRuns>,
    id: String,
    off: bool,
) -> R<cli_chat::Chat> {
    let _run = runs.idle(&id)?;
    Ok(cli_chat::set_mcp_off(&chats_dir(&app)?, &id, off)?)
}

/// Reasoning effort for the chat's next replies ("" = the model's default); refused while a
/// reply is running.
#[tauri::command]
fn chat_set_effort<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    runs: State<'_, ChatRuns>,
    id: String,
    effort: String,
) -> R<cli_chat::Chat> {
    let _run = runs.idle(&id)?;
    Ok(cli_chat::set_effort(&chats_dir(&app)?, &id, &effort)?)
}

/// Whether the AI only plans in the chat's next replies; refused while a reply is running.
#[tauri::command]
async fn chat_set_plan<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    runs: State<'_, ChatRuns>,
    id: String,
    plan: bool,
) -> R<cli_chat::Chat> {
    let _run = runs.idle(&id)?;
    let chat = cli_chat::set_plan(&chats_dir(&app)?, &id, plan)?;
    orkivo_core::engine::claude::apply_mode(&chat).await;
    Ok(chat)
}

/// How much the chat's next replies may do without asking (ADR 0024). Full access needs
/// `confirm`, sent only after the user confirmed it; refused while a reply is running.
#[tauri::command]
async fn chat_set_mode<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    runs: State<'_, ChatRuns>,
    id: String,
    mode: orkivo_core::engine::RuntimeMode,
    confirm: bool,
) -> R<cli_chat::Chat> {
    let _run = runs.idle(&id)?;
    let chat = cli_chat::set_runtime_mode(&chats_dir(&app)?, &id, mode, confirm)?;
    orkivo_core::engine::claude::apply_mode(&chat).await;
    Ok(chat)
}

/// Moves the chat to another account or provider (a new session there, see `set_target`).
#[tauri::command]
async fn chat_set_account<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    runs: State<'_, ChatRuns>,
    id: String,
    provider: ProviderKind,
    account_id: Option<String>,
) -> R<cli_chat::Chat> {
    let _run = runs.idle(&id)?;
    account_home(&store, provider, account_id.clone()).await?;
    let dir = chats_dir(&app)?;
    let chat = cli_chat::get(&dir, &id)?;
    // The chat leaves its session: what that session left running could no longer be listed
    // or stopped from here (a Codex thread's terminals live as long as its app-server).
    if (chat.provider, &chat.account_id) != (provider, &account_id)
        && let Ok(home) = account_home(&store, chat.provider, chat.account_id).await
    {
        let _ = cli_chat::stop_tasks(&dir, &id, home.as_deref(), None).await;
        let _ = cli_chat::close(&dir, &id, home.as_deref()).await;
    }
    Ok(cli_chat::set_target(&dir, &id, provider, account_id)?)
}

/// New chat for an account; `folder` null gives it a private empty folder.
#[tauri::command]
#[allow(clippy::too_many_arguments)] // Tauri command: its arguments are the IPC fields.
async fn chat_create<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    provider: ProviderKind,
    account_id: Option<String>,
    model: String,
    folder: Option<String>,
    effort: Option<String>,
    mcp_off: Option<bool>,
) -> R<cli_chat::Chat> {
    account_home(&store, provider, account_id.clone()).await?;
    let dir = chats_dir(&app)?;
    Ok(cli_chat::create_with(
        &dir,
        &dir.join("files"),
        provider,
        account_id,
        &model,
        folder.as_deref(),
        effort.as_deref().unwrap_or_default(),
        mcp_off == Some(true),
    )?)
}

/// Sends a message; the reply streams over `on_event` and the saved chat is returned.
#[tauri::command]
async fn chat_send<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    runs: State<'_, ChatRuns>,
    id: String,
    text: String,
    attachments: Vec<String>,
    on_event: Channel<InvokeResponseBody>,
) -> R<cli_chat::Chat> {
    let run = runs.start(&id)?;
    let dir = chats_dir(&app)?;
    let chat = cli_chat::get(&dir, &id)?;
    let home = account_home(&store, chat.provider, chat.account_id.clone()).await?;
    Ok(cli_chat::send(
        &store,
        &dir,
        &id,
        home.as_deref(),
        &text,
        &attachments,
        &run.cancel,
        |ev| {
            let _ = on_event.send(json(ev));
        },
    )
    .await?)
}

/// A message for the chat's running reply (docs/provider-engine.md §6.2).
#[tauri::command]
async fn chat_steer(id: String, text: String) -> R<()> {
    Ok(cli_chat::steer(&id, &text).await?)
}

/// Compacts the chat's conversation in the provider, streamed like a reply.
#[tauri::command]
async fn chat_compact<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    runs: State<'_, ChatRuns>,
    id: String,
    on_event: Channel<InvokeResponseBody>,
) -> R<cli_chat::Chat> {
    let run = runs.start(&id)?;
    let dir = chats_dir(&app)?;
    let chat = cli_chat::get(&dir, &id)?;
    let home = account_home(&store, chat.provider, chat.account_id.clone()).await?;
    Ok(
        cli_chat::compact(&store, &dir, &id, home.as_deref(), &run.cancel, |ev| {
            let _ = on_event.send(json(ev));
        })
        .await?,
    )
}

/// Goes back to a reply; later messages go, and Claude restores the files it changed since.
#[tauri::command]
async fn chat_revert<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    runs: State<'_, ChatRuns>,
    id: String,
    index: usize,
) -> R<cli_chat::Reverted> {
    let _run = runs.idle(&id)?;
    let dir = chats_dir(&app)?;
    let chat = cli_chat::get(&dir, &id)?;
    let home = account_home(&store, chat.provider, chat.account_id).await?;
    Ok(cli_chat::revert(&store, &dir, &id, home.as_deref(), index).await?)
}

/// A new chat that continues from a reply of this one.
#[tauri::command]
async fn chat_fork<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    runs: State<'_, ChatRuns>,
    id: String,
    index: usize,
) -> R<cli_chat::Chat> {
    let _run = runs.idle(&id)?;
    let dir = chats_dir(&app)?;
    let chat = cli_chat::get(&dir, &id)?;
    let home = account_home(&store, chat.provider, chat.account_id).await?;
    Ok(cli_chat::fork(&store, &dir, &id, home.as_deref(), index).await?)
}

#[tauri::command]
async fn chat_rename<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    runs: State<'_, ChatRuns>,
    id: String,
    title: String,
) -> R<cli_chat::Chat> {
    // A reply saves the chat when it ends and would put the old title back.
    let _run = runs.idle(&id)?;
    let dir = chats_dir(&app)?;
    let chat = cli_chat::get(&dir, &id)?;
    // A removed account still lets its chats be renamed; only the provider's own list is skipped
    // (its thread is loaded in no running app-server of another login).
    let home = account_home(&store, chat.provider, chat.account_id)
        .await
        .ok()
        .flatten();
    Ok(cli_chat::rename(&dir, &id, home.as_deref(), &title).await?)
}

/// The MCP servers of the chat's running CLI; null while none runs for it.
#[tauri::command]
async fn chat_mcp_status<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    id: String,
) -> R<Option<Vec<orkivo_core::engine::McpServer>>> {
    let dir = chats_dir(&app)?;
    let chat = cli_chat::get(&dir, &id)?;
    let home = account_home(&store, chat.provider, chat.account_id).await?;
    Ok(cli_chat::mcp_status(&dir, &id, home.as_deref()).await?)
}

#[tauri::command]
async fn chat_mcp_reconnect<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    id: String,
    name: String,
) -> R<()> {
    let dir = chats_dir(&app)?;
    let chat = cli_chat::get(&dir, &id)?;
    let home = account_home(&store, chat.provider, chat.account_id).await?;
    Ok(cli_chat::mcp_reconnect(&dir, &id, home.as_deref(), &name).await?)
}

/// Skills a chat of this account in `folder` can invoke (the composer's `/` menu).
#[tauri::command]
async fn chat_skills(
    store: State<'_, Store>,
    provider: ProviderKind,
    account_id: Option<String>,
    folder: Option<String>,
) -> R<Vec<inventory::SkillItem>> {
    let home = account_home(&store, provider, account_id).await?;
    Ok(inventory::chat_skills(&store, provider, home.as_deref(), folder.as_deref()).await?)
}

/// Files in the chat folder matching `query`, as paths relative to it (the composer's `@` menu).
#[tauri::command]
async fn chat_files(folder: String, query: String) -> R<Vec<String>> {
    tauri::async_runtime::spawn_blocking(move || cli_chat::find_files(&folder, &query))
        .await
        .map_err(|_| orkivo_core::Error::Io("file search failed".into()))?
        .map_err(Into::into)
}

/// File picker for chat attachments (the 📎 button); returns absolute paths.
#[tauri::command]
async fn chat_pick_files() -> Vec<String> {
    rfd::AsyncFileDialog::new()
        .set_title("Attach files")
        .pick_files()
        .await
        .unwrap_or_default()
        .iter()
        .map(|f| f.path().to_string_lossy().into_owned())
        .collect()
}

/// The user's Allow / Deny for an action a chat reply asked about.
#[tauri::command]
fn chat_permission(
    id: String,
    allow: bool,
    answers: Option<std::collections::HashMap<String, String>>,
) -> R<()> {
    Ok(cli_chat::answer_permission(&id, allow, answers)?)
}

#[tauri::command]
fn chat_stop(runs: State<'_, ChatRuns>, id: String) {
    if let Some(c) = runs.0.lock().unwrap().get(&id) {
        c.cancel();
    }
}

/// Background terminals or tasks still running for the chat, for its task panel.
#[tauri::command]
async fn chat_tasks<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    id: String,
) -> R<Vec<orkivo_core::engine::TaskInfo>> {
    let dir = chats_dir(&app)?;
    let chat = cli_chat::get(&dir, &id)?;
    let home = account_home(&store, chat.provider, chat.account_id).await?;
    Ok(cli_chat::tasks(&dir, &id, home.as_deref()).await?)
}

/// Stops one of the chat's tasks, or all of them (`task_id` None).
#[tauri::command]
async fn chat_task_stop<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    id: String,
    task_id: Option<String>,
) -> R<()> {
    let dir = chats_dir(&app)?;
    let chat = cli_chat::get(&dir, &id)?;
    let home = account_home(&store, chat.provider, chat.account_id).await?;
    Ok(cli_chat::stop_tasks(&dir, &id, home.as_deref(), task_id.as_deref()).await?)
}

/// The chat's tab closed (the chat is kept): its Codex thread stops streaming here (docs §8).
#[tauri::command]
async fn chat_close<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    runs: State<'_, ChatRuns>,
    id: String,
) -> R<()> {
    let _run = runs.idle(&id)?;
    let dir = chats_dir(&app)?;
    let chat = cli_chat::get(&dir, &id)?;
    // An account removed meanwhile has no engine left to tell.
    let Ok(home) = account_home(&store, chat.provider, chat.account_id).await else {
        return Ok(());
    };
    Ok(cli_chat::close(&dir, &id, home.as_deref()).await?)
}

/// Deletes the chat record and ends what it still runs; files in its folder stay.
#[tauri::command]
async fn chat_delete<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    runs: State<'_, ChatRuns>,
    id: String,
) -> R<()> {
    let _run = runs.idle(&id)?;
    let dir = chats_dir(&app)?;
    // A chat of a removed account is still deleted; only its account's tasks are left to end.
    if let Ok(chat) = cli_chat::get(&dir, &id)
        && let Ok(home) = account_home(&store, chat.provider, chat.account_id).await
    {
        // Codex keeps a thread's terminals while the app-server runs (docs §8).
        let _ = cli_chat::stop_tasks(&dir, &id, home.as_deref(), None).await;
        let _ = cli_chat::close(&dir, &id, home.as_deref()).await;
    }
    orkivo_core::engine::claude::close_idle(Some(&id));
    Ok(cli_chat::delete(&dir, &id)?)
}

/// Folders inside an absolute folder, for the path bar's folder menus (names only, read-only).
#[tauri::command]
async fn list_subfolders(dir: String) -> R<Vec<String>> {
    Ok(
        tauri::async_runtime::spawn_blocking(move || workspace_inspector::subfolders(&dir))
            .await
            .map_err(|_| orkivo_core::Error::Io("listing task failed".into()))??,
    )
}

/// Changes a shell pane to `dir` (path bar navigation); returns the folder.
#[tauri::command]
fn session_cd(sup: State<'_, Sup>, id: String, dir: String) -> R<String> {
    Ok(sup.cd(&id, &dir)?)
}

#[tauri::command]
async fn workspace_branch(store: State<'_, Store>, workspace_id: String) -> R<Option<String>> {
    let root = workspace_folder(&store, &workspace_id).await?;
    Ok(workspace_inspector::current_branch(&root).await?)
}

#[tauri::command]
fn attach_session(
    sup: State<'_, Sup>,
    id: String,
    on_event: Channel<InvokeResponseBody>,
) -> R<Response> {
    // `[sent: u64 LE][scrollback]`: the UI continues its cumulative acks from `sent`.
    let (sent, back) = sup.attach(&id, channel_sink(on_event))?;
    let mut frame = sent.to_le_bytes().to_vec();
    frame.extend_from_slice(&back);
    Ok(Response::new(frame))
}

#[tauri::command]
fn write_session_input(sup: State<'_, Sup>, id: String, data: String) -> R<()> {
    Ok(sup.write(&id, data.as_bytes())?)
}

#[tauri::command]
fn resize_session(sup: State<'_, Sup>, id: String, rows: u16, cols: u16) -> R<()> {
    Ok(sup.resize(&id, rows, cols)?)
}

#[tauri::command]
fn ack_session_output(sup: State<'_, Sup>, id: String, total: u64) -> R<()> {
    Ok(sup.ack(&id, total)?)
}

#[tauri::command]
fn stop_session(sup: State<'_, Sup>, id: String) -> R<()> {
    Ok(sup.stop(&id)?)
}

/// Native folder picker (XDG portal on Linux, NSOpenPanel on macOS). The result is only a
/// suggestion for the form; `create_workspace` validates it like typed input.
#[tauri::command]
async fn pick_folder() -> Option<String> {
    rfd::AsyncFileDialog::new()
        .set_title("Choose workspace folder")
        .pick_folder()
        .await
        .map(|f| f.path().to_string_lossy().into_owned())
}

/// Blocking credential-store calls (D-Bus, Keychain) run off the async runtime.
async fn secrets_call<T: Send + 'static>(
    s: &Secrets,
    f: impl FnOnce(&dyn SecretStore) -> orkivo_core::Result<T> + Send + 'static,
) -> R<T> {
    let s = s.clone();
    tauri::async_runtime::spawn_blocking(move || f(s.as_ref()))
        .await
        .map_err(|_| orkivo_core::Error::Io("credential store task failed".into()))?
        .map_err(Into::into)
}

/// Models a provider login can use, asked from the CLI itself: Codex app-server `model/list`
/// and Claude Code's `initialize` control request, per account.
#[tauri::command]
async fn list_models(
    store: State<'_, Store>,
    provider: ProviderKind,
    account_id: Option<String>,
) -> R<Vec<orkivo_core::usage::ModelInfo>> {
    match provider {
        ProviderKind::Codex => {
            Ok(orkivo_core::usage::codex_models(&store, account_id.as_deref()).await?)
        }
        ProviderKind::ClaudeCode => {
            let home = account_home(&store, provider, account_id).await?;
            Ok(orkivo_core::usage::claude_models(&store, home.as_deref()).await?)
        }
    }
}

/// Where Orkivo keeps its database, shown on the Privacy page.
#[tauri::command]
fn data_folder<Rt: tauri::Runtime>(app: tauri::AppHandle<Rt>) -> R<String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| orkivo_core::Error::Io(e.to_string()))?;
    Ok(dir.to_string_lossy().into_owned())
}

/// Deletes Orkivo's records and chats. Never touches documents, chat folders the user chose or
/// provider CLI data. Refused while a session or a chat reply is running.
#[tauri::command]
async fn delete_all_data<Rt: tauri::Runtime>(
    app: tauri::AppHandle<Rt>,
    store: State<'_, Store>,
    sup: State<'_, Sup>,
    runs: State<'_, ChatRuns>,
    host_slot: State<'_, HostSlot>,
    host_secrets: State<'_, HostSecrets>,
    confirm: String,
) -> R<()> {
    if confirm != "DELETE" {
        return Err(orkivo_core::Error::InvalidInput("type DELETE to confirm".into()).into());
    }
    if !sup.active_ids().is_empty() || !runs.is_idle() {
        return Err(orkivo_core::Error::Busy.into());
    }
    orkivo_core::engine::close_all();
    match std::fs::remove_dir_all(chats_dir(&app)?) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(orkivo_core::Error::from(e).into());
        }
        _ => {}
    }
    let remotes = store.list_remote_hosts().await?;
    store.delete_all().await?;
    for r in remotes {
        secrets_call(&remote_key(&r.id), |s| s.delete()).await?;
    }
    if let Some(h) = host_slot.lock().await.take() {
        h.stop();
    }
    secrets_call(&host_secrets.0, |s| s.delete()).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HostStatus {
    /// `ip:port` while running.
    address: Option<String>,
    fingerprint: Option<String>,
    devices: Vec<HostDevice>,
}

#[tauri::command]
async fn host_status(store: State<'_, Store>, slot: State<'_, HostSlot>) -> R<HostStatus> {
    let slot = slot.lock().await;
    Ok(HostStatus {
        address: slot.as_ref().map(|h| h.local_addr().to_string()),
        fingerprint: slot.as_ref().map(|h| h.fingerprint.clone()),
        devices: store.list_devices().await?,
    })
}

/// Starts the Host on one address of this machine, e.g. its Tailscale IP and a port.
#[tauri::command]
async fn host_start(
    store: State<'_, Store>,
    sup: State<'_, Sup>,
    slot: State<'_, HostSlot>,
    host_secrets: State<'_, HostSecrets>,
    address: String,
) -> R<HostStatus> {
    let addr: std::net::SocketAddr = address.trim().parse().map_err(|_| {
        orkivo_core::Error::InvalidInput("enter an address and port, like 100.64.0.1:47300".into())
    })?;
    host::check_bind(addr)?;
    let mut guard = slot.lock().await;
    if guard.is_some() {
        return Err(orkivo_core::Error::Conflict("the Host is already on".into()).into());
    }
    // Reuse the stored identity so paired devices keep trusting this machine.
    let id = secrets_call(&host_secrets.0, |s| match s.get()? {
        Some(v) => HostIdentity::from_secret(&v),
        None => {
            let id = HostIdentity::generate()?;
            s.set(&id.to_secret())?;
            Ok(id)
        }
    })
    .await?;
    let h = Host::start(addr, id, store.inner().clone(), sup.inner().clone()).await?;
    store
        .audit("host_started", None, Some(&h.local_addr().to_string()))
        .await?;
    *guard = Some(h);
    drop(guard);
    host_status(store, slot).await
}

#[tauri::command]
async fn host_stop(store: State<'_, Store>, slot: State<'_, HostSlot>) -> R<()> {
    if let Some(h) = slot.lock().await.take() {
        h.stop();
        store
            .audit("host_stopped", None, Some(&h.local_addr().to_string()))
            .await?;
    }
    Ok(())
}

/// Shares a running session with paired devices, or stops sharing it (ends remote views).
#[tauri::command]
async fn set_session_shared(
    store: State<'_, Store>,
    sup: State<'_, Sup>,
    id: String,
    shared: bool,
) -> R<()> {
    sup.set_shared(&id, shared)?;
    let event = if shared { "shared" } else { "unshared" };
    store.audit(event, None, None).await?;
    Ok(())
}

#[tauri::command]
fn shared_sessions(sup: State<'_, Sup>) -> Vec<String> {
    sup.shared_ids()
}

/// Client side: pairs this device with a Host using the code and fingerprint shown there.
#[tauri::command]
async fn remote_pair(
    store: State<'_, Store>,
    address: String,
    fingerprint: String,
    code: String,
    name: String,
) -> R<RemoteHost> {
    let addr = parse_addr(&address)?;
    let fingerprint = fingerprint.trim().replace(':', "").to_ascii_lowercase();
    if fingerprint.len() != 64 || !fingerprint.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(orkivo_core::Error::InvalidInput(
            "the fingerprint is the 64 characters shown on the Host".into(),
        )
        .into());
    }
    let (device_id, key) = host::pair(addr, &fingerprint, &code, &name).await?;
    let rec = store
        .insert_remote_host(&addr.to_string(), &fingerprint, &device_id)
        .await?;
    if let Err(e) = secrets_call(&remote_key(&rec.id), move |s| s.set(&key)).await {
        let _ = store.delete_remote_host(&rec.id).await;
        return Err(e);
    }
    Ok(rec)
}

#[tauri::command]
async fn remote_hosts(store: State<'_, Store>) -> R<Vec<RemoteHost>> {
    Ok(store.list_remote_hosts().await?)
}

#[tauri::command]
async fn remote_forget(store: State<'_, Store>, id: String) -> R<()> {
    store.get_remote_host(&id).await?;
    secrets_call(&remote_key(&id), |s| s.delete()).await?;
    Ok(store.delete_remote_host(&id).await?)
}

/// The paired Host's address, fingerprint and this device's key.
async fn remote_creds(store: &Store, id: &str) -> R<(std::net::SocketAddr, String, String)> {
    let rec = store.get_remote_host(id).await?;
    let key = secrets_call(&remote_key(id), |s| s.get())
        .await?
        .ok_or_else(|| {
            orkivo_core::Error::InvalidInput("this device's key is missing; pair it again".into())
        })?;
    Ok((parse_addr(&rec.address)?, rec.fingerprint, key))
}

#[tauri::command]
async fn remote_sessions(store: State<'_, Store>, id: String) -> R<Vec<RemoteSession>> {
    let (addr, fp, key) = remote_creds(&store, &id).await?;
    Ok(host::remote_list(addr, &fp, &key).await?)
}

#[derive(Serialize)]
#[serde(
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    tag = "kind"
)]
enum RemoteJson {
    Lagged,
    Ended { exit_code: Option<i64> },
    Stop { ok: bool, message: Option<String> },
}

/// Read-only: output arrives as raw bytes, `lagged` and `ended` as JSON. Replaces any earlier
/// watch in this window.
#[tauri::command]
async fn remote_watch(
    store: State<'_, Store>,
    watch: State<'_, RemoteWatch>,
    id: String,
    session: String,
    on_event: Channel<InvokeResponseBody>,
) -> R<()> {
    let (addr, fp, key) = remote_creds(&store, &id).await?;
    let (mut stream, control) = host::remote_watch(addr, &fp, &key, &session).await?;
    let task = tauri::async_runtime::spawn(async move {
        let mut ended = false;
        while let Some(e) = stream.next().await {
            let ok = match e {
                RemoteEvent::Output(b) => on_event.send(InvokeResponseBody::Raw(b)).is_ok(),
                RemoteEvent::Lagged => on_event.send(json(RemoteJson::Lagged)).is_ok(),
                RemoteEvent::Ended { exit_code } => {
                    ended = true;
                    let _ = on_event.send(json(RemoteJson::Ended { exit_code }));
                    break;
                }
                RemoteEvent::StopResult { ok, message } => on_event
                    .send(json(RemoteJson::Stop { ok, message }))
                    .is_ok(),
                RemoteEvent::Sessions(_) => true,
            };
            if !ok {
                break;
            }
        }
        if !ended {
            // Connection lost or the Host stopped.
            let _ = on_event.send(json(RemoteJson::Ended { exit_code: None }));
        }
        stream.close().await;
    });
    if let Some((old, ..)) = watch.lock().unwrap().replace((task, control, session)) {
        old.abort();
    }
    Ok(())
}

/// Asks the Host to stop the watched session; the answer arrives as a `stop` event.
#[tauri::command]
fn remote_stop(watch: State<'_, RemoteWatch>) -> R<()> {
    let w = watch.lock().unwrap();
    let (_, control, session) = w.as_ref().ok_or(orkivo_core::Error::NotRunning)?;
    Ok(control.stop(session)?)
}

#[tauri::command]
fn remote_unwatch(watch: State<'_, RemoteWatch>) {
    if let Some((t, ..)) = watch.lock().unwrap().take() {
        t.abort();
    }
}

/// Newest first; never contains session output, keys or codes.
#[tauri::command]
async fn host_audit(store: State<'_, Store>) -> R<Vec<AuditEntry>> {
    Ok(store.list_audit(200).await?)
}

#[tauri::command]
async fn host_pairing_code(slot: State<'_, HostSlot>, can_stop: bool) -> R<PairingCode> {
    let slot = slot.lock().await;
    let h = slot.as_ref().ok_or(orkivo_core::Error::NotRunning)?;
    Ok(h.pairing_code(can_stop)?)
}

#[tauri::command]
async fn host_revoke(store: State<'_, Store>, slot: State<'_, HostSlot>, id: String) -> R<()> {
    match slot.lock().await.as_ref() {
        Some(h) => h.revoke(&id).await?,
        None => host::revoke_device(&store, &id).await?,
    }
    Ok(())
}

#[tauri::command]
async fn codex_usage(store: State<'_, Store>, account_id: String) -> R<()> {
    Ok(usage::refresh_codex(&store, &account_id).await?)
}

#[tauri::command]
async fn account_usage_snapshots(store: State<'_, Store>) -> R<Vec<usage::UsageSnapshot>> {
    Ok(usage::snapshots(&store).await?)
}

#[tauri::command]
async fn list_sessions(sup: State<'_, Sup>) -> R<Vec<SessionRecord>> {
    Ok(sup.list_sessions(100).await?)
}

/// Folder the Files/Changes tools inspect: the selected pane's current folder when given, else the workspace folder.
async fn inspect_root(
    store: &Store,
    sup: &Sup,
    workspace_id: &str,
    session_id: Option<&str>,
) -> Result<String, orkivo_core::Error> {
    match session_id {
        Some(id) => sup.cwd(id),
        None => workspace_folder(store, workspace_id).await,
    }
}

async fn workspace_folder(store: &Store, workspace_id: &str) -> Result<String, orkivo_core::Error> {
    store
        .get_workspace(workspace_id)
        .await?
        .root_path
        .ok_or_else(|| orkivo_core::Error::InvalidInput("This workspace has no folder.".into()))
}

#[tauri::command]
async fn list_workspace_files(
    store: State<'_, Store>,
    sup: State<'_, Sup>,
    workspace_id: String,
    session_id: Option<String>,
    path: String,
) -> R<DirectoryListing> {
    let root = inspect_root(&store, &sup, &workspace_id, session_id.as_deref()).await?;
    let listing = tauri::async_runtime::spawn_blocking(move || {
        workspace_inspector::list_directory(&root, &path)
    })
    .await
    .map_err(|error| orkivo_core::Error::Io(error.to_string()))??;
    Ok(listing)
}

/// Creates an empty file or folder in the workspace (never overwrites).
#[tauri::command]
async fn create_workspace_entry(
    store: State<'_, Store>,
    sup: State<'_, Sup>,
    workspace_id: String,
    session_id: Option<String>,
    parent: String,
    name: String,
    directory: bool,
) -> R<String> {
    let root = inspect_root(&store, &sup, &workspace_id, session_id.as_deref()).await?;
    Ok(tauri::async_runtime::spawn_blocking(move || {
        workspace_inspector::create_entry(&root, &parent, &name, directory)
    })
    .await
    .map_err(|e| orkivo_core::Error::Io(e.to_string()))??)
}

/// Permanently deletes a file or folder in the workspace (the UI confirms first).
#[tauri::command]
async fn delete_workspace_entry(
    store: State<'_, Store>,
    sup: State<'_, Sup>,
    workspace_id: String,
    session_id: Option<String>,
    path: String,
) -> R<()> {
    let root = inspect_root(&store, &sup, &workspace_id, session_id.as_deref()).await?;
    Ok(tauri::async_runtime::spawn_blocking(move || {
        workspace_inspector::delete_entry(&root, &path)
    })
    .await
    .map_err(|e| orkivo_core::Error::Io(e.to_string()))??)
}

/// Pastes a copied file or folder into a folder, possibly of another workspace.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn copy_workspace_entry(
    store: State<'_, Store>,
    sup: State<'_, Sup>,
    from_workspace_id: String,
    from_session_id: Option<String>,
    from_path: String,
    workspace_id: String,
    session_id: Option<String>,
    parent: String,
) -> R<String> {
    let from_root =
        inspect_root(&store, &sup, &from_workspace_id, from_session_id.as_deref()).await?;
    let root = inspect_root(&store, &sup, &workspace_id, session_id.as_deref()).await?;
    Ok(tauri::async_runtime::spawn_blocking(move || {
        workspace_inspector::copy_entry(&from_root, &from_path, &root, &parent)
    })
    .await
    .map_err(|e| orkivo_core::Error::Io(e.to_string()))??)
}

#[tauri::command]
async fn workspace_has_git(
    store: State<'_, Store>,
    sup: State<'_, Sup>,
    workspace_id: String,
    session_id: Option<String>,
) -> R<bool> {
    let root = inspect_root(&store, &sup, &workspace_id, session_id.as_deref()).await?;
    Ok(workspace_inspector::has_git_worktree(&root).await?)
}

/// A text file in the workspace (or the session's folder) for the Files viewer.
#[tauri::command]
async fn preview_workspace_attachment(
    store: State<'_, Store>,
    sup: State<'_, Sup>,
    workspace_id: String,
    session_id: Option<String>,
    path: String,
) -> R<workspace_inspector::TextPreview> {
    let root = inspect_root(&store, &sup, &workspace_id, session_id.as_deref()).await?;
    Ok(tauri::async_runtime::spawn_blocking(move || {
        workspace_inspector::preview_text(&root, &path)
    })
    .await
    .map_err(|error| orkivo_core::Error::Io(error.to_string()))??)
}

#[tauri::command]
async fn list_workspace_changes(
    store: State<'_, Store>,
    sup: State<'_, Sup>,
    workspace_id: String,
    session_id: Option<String>,
) -> R<Option<Vec<Change>>> {
    let root = inspect_root(&store, &sup, &workspace_id, session_id.as_deref()).await?;
    Ok(workspace_inspector::list_changes(&root).await?)
}

#[tauri::command]
async fn workspace_change_diff(
    store: State<'_, Store>,
    sup: State<'_, Sup>,
    workspace_id: String,
    session_id: Option<String>,
    path: String,
) -> R<String> {
    let root = inspect_root(&store, &sup, &workspace_id, session_id.as_deref()).await?;
    Ok(workspace_inspector::change_diff(&root, &path).await?)
}

fn with_commands<Rt: tauri::Runtime>(builder: tauri::Builder<Rt>) -> tauri::Builder<Rt> {
    builder.invoke_handler(tauri::generate_handler![
        updates::check_app_update,
        updates::open_app_releases,
        links::open_link,
        notify::notify_away,
        uninstall::uninstall_info,
        uninstall::uninstall_app,
        open_sign_in_page,
        updates::install_app_update,
        list_accounts,
        add_account,
        remove_account,
        extension_support,
        installed_extensions,
        available_plugins,
        plugin_details,
        change_plugin,
        preview_skill,
        install_skill,
        export_share_package,
        open_share_package,
        import_share_package,
        set_default_account,
        set_account_model,
        list_workspaces,
        list_workspace_files,
        workspace_has_git,
        preview_workspace_attachment,
        create_workspace_entry,
        delete_workspace_entry,
        copy_workspace_entry,
        list_workspace_changes,
        workspace_change_diff,
        workspace_branch,
        start_shell,
        session_cwd,
        session_cd,
        list_subfolders,
        chat_list,
        chat_get,
        chat_create,
        chat_send,
        chat_stop,
        chat_permission,
        chat_tasks,
        chat_task_stop,
        chat_steer,
        chat_compact,
        chat_revert,
        chat_fork,
        chat_rename,
        chat_mcp_status,
        chat_mcp_reconnect,
        chat_file_preview,
        chat_set_model,
        chat_set_mcp_off,
        chat_set_mode,
        chat_set_effort,
        chat_set_plan,
        chat_set_account,
        chat_memory_get,
        chat_memory_set,
        chat_pick_files,
        chat_skills,
        chat_files,
        chat_delete,
        chat_close,
        session_branch,
        open_file_preview,
        list_archive_entries,
        open_externally,
        dbhub_list,
        dbhub_preview,
        dbhub_add,
        dbhub_remove,
        mcp_installed,
        mcp_preview,
        mcp_install,
        mcp_remove,
        dbhub_set_targets,
        dbhub_export,
        dbhub_open_import,
        stop_orphan_shells,
        list_models,
        list_ssh_hosts,
        add_ssh_host,
        remove_ssh_host,
        create_workspace,
        rename_workspace,
        delete_workspace,
        list_providers,
        list_connection_profiles,
        confirm_executable,
        install_provider,
        provider_login,
        account_status,
        provider_login_input,
        setup_cancel,
        start_session,
        attach_session,
        write_session_input,
        resize_session,
        ack_session_output,
        stop_session,
        list_sessions,
        codex_usage,
        account_usage_snapshots,
        pick_folder,
        data_folder,
        delete_all_data,
        host_status,
        host_start,
        host_stop,
        host_pairing_code,
        host_revoke,
        host_audit,
        set_session_shared,
        shared_sessions,
        remote_pair,
        remote_hosts,
        remote_forget,
        remote_sessions,
        remote_watch,
        remote_unwatch,
        remote_stop,
    ])
}

/// Opens the store, marks sessions left over from a previous run as INTERRUPTED and builds
/// the supervisor.
fn init_state(db: &std::path::Path) -> Result<(Store, Sup), orkivo_core::Error> {
    let store = tauri::async_runtime::block_on(async {
        let store = Store::open(db).await?;
        store.reconcile_interrupted().await?;
        Ok::<_, orkivo_core::Error>(store)
    })?;
    let rt = tauri::async_runtime::handle().inner().clone();
    let sup = Supervisor::new(store.clone(), rt, Limits::default());
    Ok((store, sup))
}

/// Helper mode for the session-only Claude status line. It handles bounded stdin and stores
/// only the documented rate limit fields. The GUI and provider are never started here.
#[cfg(unix)]
pub fn claude_usage_statusline() -> bool {
    use std::io::Read;
    if !std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == usage::CLAUDE_STATUSLINE_ARG)
    {
        return false;
    }
    if let (Some(db), Ok(account)) = (
        std::env::var_os(usage::CLAUDE_USAGE_DB_ENV),
        std::env::var(usage::CLAUDE_USAGE_ACCOUNT_ENV),
    ) {
        let mut input = Vec::new();
        if std::io::stdin()
            .take(65_537)
            .read_to_end(&mut input)
            .is_ok()
            && input.len() <= 65_536
        {
            let _ = tauri::async_runtime::block_on(usage::record_claude_statusline(
                std::path::Path::new(&db),
                &account,
                &input,
            ));
        }
    }
    true
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // The app's own PATH can lack the folders installers use. Sessions, chats and a CLI's own
    // `#!/usr/bin/env node` must see the same folders detection searches (ADR 0021).
    if let Some(path) = provider::search_path() {
        // SAFETY: first thing in `run`, before Tauri or anything else starts another thread.
        unsafe { std::env::set_var("PATH", path) };
    }
    with_commands(tauri::Builder::default())
        .manage(PreviewRoots::default())
        .manage(ChatRuns::default())
        .manage(SetupRuns::default())
        .register_uri_scheme_protocol(PREVIEW_SCHEME, |ctx, request| {
            preview_response(
                &ctx.app_handle().state::<PreviewRoots>(),
                request.uri().path(),
            )
        })
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            notify::listen(app.handle());
            let dir = app.path().app_data_dir()?;
            std::fs::create_dir_all(&dir)?;
            orkivo_core::set_data_dir(dir.clone());
            let db = dir.join("orkivo.db");
            let (store, sup) = init_state(&db)?;
            #[cfg(unix)]
            if let Ok(executable) = std::env::current_exe() {
                sup.configure_claude_usage(executable, db);
            }
            // End what provider engines left running when Orkivo last crashed (ADR 0024).
            #[cfg(unix)]
            {
                use orkivo_core::engine::wire::registry;
                let path = registry::path(&dir);
                // Taken before engines can record themselves: the sweep never sees a new one.
                let left = registry::take(&path);
                registry::configure(path);
                std::thread::spawn(move || registry::kill(&left));
            }
            // One-time removal of the API key saved by the removed API-key chat (ADR 0020).
            let marker = dir.join("legacy-api-key-removed");
            if !marker.exists() {
                std::thread::spawn(move || {
                    if OsSecret(orkivo_core::secrets::LEGACY_API_KEY.into())
                        .delete()
                        .is_ok()
                    {
                        let _ = std::fs::write(marker, "");
                    }
                });
            }
            app.manage(store);
            app.manage(sup);
            app.manage(HostSecrets(Arc::new(OsSecret(HOST_IDENTITY.into()))));
            app.manage(HostSlot::default());
            app.manage(RemoteWatch::default());
            app.manage(tauri::async_runtime::Mutex::new(()));
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("failed to build Orkivo")
        .run(|app, event| {
            // Alpha policy: stop all sessions on exit, bounded wait (confirmation is Phase 02).
            if let tauri::RunEvent::Exit = event
                && let Some(runs) = app.try_state::<ChatRuns>()
            {
                runs.cancel_all();
                orkivo_core::engine::close_all();
            }
            if let tauri::RunEvent::Exit = event
                && let Some(runs) = app.try_state::<SetupRuns>()
            {
                runs.cancel_all();
            }
            if let tauri::RunEvent::Exit = event
                && let Some(sup) = app.try_state::<Sup>()
            {
                let pending = sup.shutdown(Duration::from_secs(5));
                if !pending.is_empty() {
                    eprintln!("orkivo: sessions still stopping at exit: {pending:?}");
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_provider_sign_in_links_are_opened() {
        assert!(is_sign_in_url(
            "https://claude.ai/oauth/authorize?code=true&state=x"
        ));
        assert!(is_sign_in_url(
            "https://auth.openai.com/oauth/authorize?x=1"
        ));
        for bad in [
            "http://claude.ai/oauth",
            "https://claude.ai.evil.com/",
            "https://evilclaude.ai/",
            "https://user@claude.ai/",
            "file:///C:/Windows/System32/cmd.exe",
            "https://example.com/?claude.ai",
            "not a url",
        ] {
            assert!(!is_sign_in_url(bad), "{bad}");
        }
    }
    use tauri::ipc::{CallbackFn, InvokeBody};
    use tauri::test::{INVOKE_KEY, get_ipc_response, mock_builder, mock_context, noop_assets};
    use tauri::webview::InvokeRequest;

    #[test]
    fn html_preview_serves_only_files_inside_its_root() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("site")).unwrap();
        std::fs::write(
            dir.path().join("site/index.html"),
            "<link href=\"a b.css\">",
        )
        .unwrap();
        std::fs::write(dir.path().join("site/a b.css"), "h1{}").unwrap();
        let roots = PreviewRoots::default();
        let root = dir.path().join("site").to_string_lossy().into_owned();
        roots.0.lock().unwrap().insert("tok".into(), root);
        let ok = preview_response(&roots, "/tok/a%20b.css");
        assert_eq!(ok.status(), 200);
        assert_eq!(ok.headers()["Content-Type"], "text/css; charset=utf-8");
        assert!(
            ok.headers()["Content-Security-Policy"]
                .to_str()
                .unwrap()
                .contains("form-action 'none'")
        );
        assert_eq!(ok.body(), b"h1{}");
        for bad in [
            "/tok/../site/index.html",
            "/tok/%2e%2e/x",
            "/nope/index.html",
            "/tok",
        ] {
            assert_ne!(preview_response(&roots, bad).status(), 200, "{bad}");
        }
        assert_eq!(
            percent_decode(&percent_encode("a b/%.css")).unwrap(),
            "a b/%.css"
        );
    }

    fn invoke(
        wv: &tauri::WebviewWindow<tauri::test::MockRuntime>,
        cmd: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, serde_json::Value> {
        get_ipc_response(
            wv,
            InvokeRequest {
                cmd: cmd.into(),
                callback: CallbackFn(0),
                error: CallbackFn(1),
                // Windows serves the app from http://tauri.localhost; elsewhere tauri://localhost.
                url: if cfg!(windows) {
                    "http://tauri.localhost"
                } else {
                    "tauri://localhost"
                }
                .parse()
                .unwrap(),
                body: InvokeBody::Json(body),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_string(),
            },
        )
        .map(|b| b.deserialize().unwrap())
    }

    #[test]
    fn a_chat_is_held_by_one_command_until_it_ends() {
        let runs = ChatRuns::default();
        let reply = runs.start("c1").unwrap();
        assert_eq!(runs.idle("c1").err().unwrap().code(), "CONFLICT");
        assert_eq!(runs.start("c1").err().unwrap().code(), "INVALID_INPUT");
        assert!(runs.idle("c2").is_ok(), "other chats are free");
        assert!(!runs.is_idle());
        drop(reply);
        assert!(runs.is_idle());
        // A command that fails or is cancelled still lets go.
        let held = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _run = runs.idle("c1").unwrap();
            panic!("cancelled");
        }));
        assert!(held.is_err());
        assert!(runs.start("c1").is_ok());
    }

    /// The JSON event shape is part of the IPC contract (field names must be camelCase).
    #[test]
    fn session_event_json_contract() {
        let ev = serde_json::to_value(JsonEvent::Exit {
            state: "EXITED",
            exit_code: Some(0),
            signal: None,
        })
        .unwrap();
        assert_eq!(
            ev,
            serde_json::json!({"kind": "exit", "state": "EXITED", "exitCode": 0, "signal": null})
        );
        let st = serde_json::to_value(JsonEvent::State { state: "STOPPING" }).unwrap();
        assert_eq!(
            st,
            serde_json::json!({"kind": "state", "state": "STOPPING"})
        );
    }

    #[test]
    fn typed_ipc_request_result_and_error_contract() {
        let tmp = tempfile::tempdir().unwrap();
        let (store, sup) = init_state(&tmp.path().join("t.db")).unwrap();
        let app = with_commands(mock_builder())
            .manage(store)
            .manage(sup)
            .manage(HostSecrets(Arc::new(
                orkivo_core::secrets::MemoryStore::default(),
            )))
            .manage(HostSlot::default())
            .manage(RemoteWatch::default())
            .manage(ChatRuns::default())
            .manage(SetupRuns::default())
            .build(mock_context(noop_assets()))
            .unwrap();
        let wv = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();

        let root = tmp.path().to_string_lossy();
        let ws = invoke(
            &wv,
            "create_workspace",
            serde_json::json!({"input": {"name": "Demo", "rootPath": root, "category": null}}),
        )
        .unwrap();
        assert_eq!(ws["name"], "Demo");
        assert!(ws["createdAt"].is_string());

        let list = invoke(&wv, "list_workspaces", serde_json::json!({})).unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);

        let err = invoke(
            &wv,
            "create_workspace",
            serde_json::json!({"input": {"name": "x", "rootPath": "rel", "category": null}}),
        )
        .unwrap_err();
        assert_eq!(err["code"], "INVALID_INPUT");

        let err = invoke(&wv, "stop_session", serde_json::json!({"id": "nope"})).unwrap_err();
        assert_eq!(err["code"], "NOT_FOUND");

        let providers = invoke(&wv, "list_providers", serde_json::json!({})).unwrap();
        assert_eq!(providers.as_array().unwrap().len(), 2);
        assert_eq!(providers[0]["capabilities"]["ptyLaunch"], "supported");
        assert_eq!(providers[0]["capabilities"]["structuredChat"], "unknown");

        // Workspace without a folder.
        let notes = invoke(
            &wv,
            "create_workspace",
            serde_json::json!({"input": {"name": "Notes", "rootPath": null, "category": null}}),
        )
        .unwrap();
        assert!(notes["rootPath"].is_null());

        let profiles = invoke(&wv, "list_connection_profiles", serde_json::json!({})).unwrap();
        assert_eq!(profiles, serde_json::json!([]));

        // Session commands validate before touching any process.
        let err = invoke(
            &wv,
            "start_session",
            serde_json::json!({"workspaceId": ws["id"], "profileId": "nope", "rows": 24, "cols": 80,
                               "onEvent": "__CHANNEL__:1"}),
        )
        .unwrap_err();
        assert_eq!(err["code"], "NOT_FOUND");
        for (cmd, body) in [
            (
                "ack_session_output",
                serde_json::json!({"id": "nope", "total": 1}),
            ),
            (
                "resize_session",
                serde_json::json!({"id": "nope", "rows": 10, "cols": 10}),
            ),
            (
                "write_session_input",
                serde_json::json!({"id": "nope", "data": "x"}),
            ),
        ] {
            assert_eq!(
                invoke(&wv, cmd, body).unwrap_err()["code"],
                "NOT_FOUND",
                "{cmd}"
            );
        }
        let big = "x".repeat(64 * 1024 + 1);
        let err = invoke(
            &wv,
            "write_session_input",
            serde_json::json!({"id": "nope", "data": big}),
        )
        .unwrap_err();
        assert_eq!(err["code"], "INVALID_INPUT");
        assert_eq!(
            invoke(&wv, "list_sessions", serde_json::json!({})).unwrap(),
            serde_json::json!([])
        );

        // Chat: the key is write-only; history and turn commands validate first.
        let none = serde_json::json!({});

        // Host: off at start, validates the address, nothing to pair or revoke while off.
        let st = invoke(&wv, "host_status", none.clone()).unwrap();
        assert!(st["address"].is_null());
        assert_eq!(st["devices"], serde_json::json!([]));
        for a in ["0.0.0.0:47300", "nonsense", "127.0.0.1:47300"] {
            let err = invoke(&wv, "host_start", serde_json::json!({"address": a})).unwrap_err();
            assert_eq!(err["code"], "INVALID_INPUT", "{a}");
        }
        let err = invoke(
            &wv,
            "host_pairing_code",
            serde_json::json!({"canStop": false}),
        )
        .unwrap_err();
        assert_eq!(err["code"], "NOT_RUNNING");
        let err = invoke(&wv, "host_revoke", serde_json::json!({"id": "nope"})).unwrap_err();
        assert_eq!(err["code"], "NOT_FOUND");
        assert_eq!(
            invoke(&wv, "host_audit", none.clone()).unwrap(),
            serde_json::json!([])
        );
        let err = invoke(
            &wv,
            "set_session_shared",
            serde_json::json!({"id": "nope", "shared": true}),
        )
        .unwrap_err();
        assert_eq!(err["code"], "NOT_FOUND");
        assert_eq!(
            invoke(&wv, "shared_sessions", none.clone()).unwrap(),
            serde_json::json!([])
        );
        assert_eq!(
            invoke(&wv, "remote_hosts", none.clone()).unwrap(),
            serde_json::json!([])
        );
        let err = invoke(&wv, "remote_forget", serde_json::json!({"id": "nope"})).unwrap_err();
        assert_eq!(err["code"], "NOT_FOUND");
        let err = invoke(&wv, "remote_stop", none.clone()).unwrap_err();
        assert_eq!(err["code"], "NOT_RUNNING");
        let bad = serde_json::json!({"address": "100.64.0.1:47300", "fingerprint": "abc", "code": "X", "name": "Me"});
        assert_eq!(
            invoke(&wv, "remote_pair", bad).unwrap_err()["code"],
            "INVALID_INPUT"
        );

        // Chats: ids are validated and an unknown chat is NOT_FOUND.
        assert_eq!(
            invoke(&wv, "chat_get", serde_json::json!({"id": "../x"})).unwrap_err()["code"],
            "INVALID_INPUT"
        );
        assert!(
            invoke(&wv, "data_folder", none.clone())
                .unwrap()
                .is_string()
        );
        let wipe = |c: &str| invoke(&wv, "delete_all_data", serde_json::json!({"confirm": c}));
        assert_eq!(wipe("yes").unwrap_err()["code"], "INVALID_INPUT");
        wipe("DELETE").unwrap();
        assert_eq!(
            invoke(&wv, "list_workspaces", none.clone()).unwrap(),
            serde_json::json!([])
        );

        // No generic execution surface exists.
        assert!(invoke(&wv, "start_demo_session", serde_json::json!({})).is_err());
    }
}
