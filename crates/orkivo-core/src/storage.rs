//! SQLite storage: migrations, workspaces, connection profiles and session metadata.
use crate::provider::ProviderKind;
use crate::{Error, Result, plain_path};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Workspace {
    pub id: String,
    pub name: String,
    /// None: a workspace without a folder (allowed since Phase 01).
    pub root_path: Option<String>,
    pub category: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewWorkspace {
    pub name: String,
    pub root_path: Option<String>,
    pub category: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionProfile {
    pub id: String,
    pub provider_kind: String,
    pub label: String,
    pub executable_path: String,
    #[serde(skip)]
    pub fingerprint: String,
    pub created_at: String,
    pub updated_at: String,
}

/// A device paired with this machine's Host (ADR 0009). The key hash never leaves the store.
#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct HostDevice {
    pub id: String,
    pub name: String,
    #[serde(skip)]
    pub key_hash: String,
    pub can_stop: bool,
    pub created_at: String,
}

/// One Host audit row (ADR 0009).
#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct AuditEntry {
    pub id: i64,
    pub at: String,
    pub event: String,
    pub device_id: Option<String>,
    pub device_name: Option<String>,
    pub address: Option<String>,
    pub session_id: Option<String>,
}

const AUDIT_KEEP: i64 = 10_000;

/// A Host this device is paired with (client side). The key lives in the OS credential store.
#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct RemoteHost {
    pub id: String,
    pub address: String,
    pub fingerprint: String,
    pub device_id: String,
    pub created_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SessionState {
    Created,
    Starting,
    Running,
    Stopping,
    Exited,
    Failed,
    Interrupted,
}

impl SessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Created => "CREATED",
            Self::Starting => "STARTING",
            Self::Running => "RUNNING",
            Self::Stopping => "STOPPING",
            Self::Exited => "EXITED",
            Self::Failed => "FAILED",
            Self::Interrupted => "INTERRUPTED",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Exited | Self::Failed | Self::Interrupted)
    }

    /// Allowed lifecycle transitions (docs/ARCHITECTURE.md, session supervisor).
    pub fn can_become(self, next: SessionState) -> bool {
        use SessionState::*;
        matches!(
            (self, next),
            (Created, Starting)
                | (Starting, Running)
                | (Starting, Failed)
                | (Running, Stopping)
                | (Running, Exited)
                | (Running, Failed)
                | (Stopping, Exited)
                | (Stopping, Failed)
        )
    }
}

/// Resolved launch metadata retained only while the PTY is alive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLaunchInfo {
    pub workspace_folder: String,
    pub profile_label: String,
    pub account_name: Option<String>,
    pub config_dir: Option<String>,
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct SessionRecord {
    pub id: String,
    pub workspace_id: String,
    pub connection_profile_id: String,
    pub state: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub exit_code: Option<i64>,
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub launch: Option<SessionLaunchInfo>,
}

const MAX_NAME: usize = 100;

#[derive(Clone)]
pub struct Store {
    pub(crate) pool: SqlitePool,
}

impl Store {
    /// Opens (creating if missing) the database file and applies pending migrations.
    pub async fn open(path: &Path) -> Result<Self> {
        let opts = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(opts)
            .await?;
        sqlx::migrate!("./migrations")
            .run(&pool)
            .await
            .map_err(|e| Error::Storage(e.to_string()))?;
        // Folders saved before `plain_path`: drop `\\?\` from drive paths. Not a migration file, so an
        // older Orkivo can still open the database.
        sqlx::query(
            r"UPDATE workspaces SET root_path = substr(root_path, 5)
              WHERE substr(root_path, 1, 4) = '\\?\' AND substr(root_path, 6, 1) = ':'",
        )
        .execute(&pool)
        .await?;
        Ok(Self { pool })
    }

    pub async fn list_workspaces(&self) -> Result<Vec<Workspace>> {
        Ok(
            sqlx::query_as("SELECT * FROM workspaces ORDER BY updated_at DESC, name")
                .fetch_all(&self.pool)
                .await?,
        )
    }

    pub async fn get_workspace(&self, id: &str) -> Result<Workspace> {
        Ok(sqlx::query_as("SELECT * FROM workspaces WHERE id = ?")
            .bind(id)
            .fetch_one(&self.pool)
            .await?)
    }

    pub async fn create_workspace(&self, input: NewWorkspace) -> Result<Workspace> {
        let name = validate_name(&input.name)?;
        let root = match input.root_path.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(p) => Some(plain_path(&validate_dir(p)?.to_string_lossy()).to_owned()),
        };
        let id = uuid::Uuid::new_v4().to_string();
        Ok(sqlx::query_as(
            "INSERT INTO workspaces (id, name, root_path, category) VALUES (?, ?, ?, ?) RETURNING *",
        )
        .bind(id)
        .bind(name)
        .bind(root)
        .bind(input.category)
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn rename_workspace(&self, id: &str, name: &str) -> Result<Workspace> {
        let name = validate_name(name)?;
        Ok(sqlx::query_as(
            "UPDATE workspaces SET name = ?, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = ? RETURNING *",
        )
        .bind(name)
        .bind(id)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Removes workspace metadata (and its session history) only. Never touches files under
    /// root_path. Refused while a session for the workspace is active.
    pub async fn delete_workspace(&self, id: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let active: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM agent_sessions WHERE workspace_id = ?
             AND state IN ('CREATED', 'STARTING', 'RUNNING', 'STOPPING')",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        if active > 0 {
            return Err(Error::Conflict("workspace has an active session".into()));
        }
        let res = sqlx::query("DELETE FROM workspaces WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        if res.rows_affected() == 0 {
            return Err(Error::NotFound);
        }
        tx.commit().await?;
        Ok(())
    }

    /// "Delete all Orkivo data": every workspace (and by cascade its sessions) and every
    /// connection profile. Files on disk
    /// are never touched. Refused while a session is active.
    pub async fn delete_all(&self) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        let active: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM agent_sessions
             WHERE state IN ('CREATED', 'STARTING', 'RUNNING', 'STOPPING')",
        )
        .fetch_one(&mut *tx)
        .await?;
        if active > 0 {
            return Err(Error::Conflict("a session is still running".into()));
        }
        sqlx::query("DELETE FROM workspaces")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM connection_profiles")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM host_devices")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM host_audit")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM remote_hosts")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM account_usage_snapshots")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    pub async fn insert_device(
        &self,
        name: &str,
        key_hash: &str,
        can_stop: bool,
    ) -> Result<HostDevice> {
        Ok(sqlx::query_as(
            "INSERT INTO host_devices (id, name, key_hash, can_stop) VALUES (?, ?, ?, ?) RETURNING *",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(name)
        .bind(key_hash)
        .bind(can_stop)
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn list_devices(&self) -> Result<Vec<HostDevice>> {
        Ok(
            sqlx::query_as("SELECT * FROM host_devices ORDER BY created_at")
                .fetch_all(&self.pool)
                .await?,
        )
    }

    pub async fn device_by_key_hash(&self, key_hash: &str) -> Result<Option<HostDevice>> {
        Ok(
            sqlx::query_as("SELECT * FROM host_devices WHERE key_hash = ?")
                .bind(key_hash)
                .fetch_optional(&self.pool)
                .await?,
        )
    }

    pub async fn delete_device(&self, id: &str) -> Result<()> {
        let res = sqlx::query("DELETE FROM host_devices WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        if res.rows_affected() == 0 {
            return Err(Error::NotFound);
        }
        Ok(())
    }

    pub async fn insert_remote_host(
        &self,
        address: &str,
        fingerprint: &str,
        device_id: &str,
    ) -> Result<RemoteHost> {
        Ok(sqlx::query_as(
            "INSERT INTO remote_hosts (id, address, fingerprint, device_id) VALUES (?, ?, ?, ?)
             RETURNING *",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(address)
        .bind(fingerprint)
        .bind(device_id)
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn list_remote_hosts(&self) -> Result<Vec<RemoteHost>> {
        Ok(
            sqlx::query_as("SELECT * FROM remote_hosts ORDER BY created_at")
                .fetch_all(&self.pool)
                .await?,
        )
    }

    pub async fn get_remote_host(&self, id: &str) -> Result<RemoteHost> {
        sqlx::query_as("SELECT * FROM remote_hosts WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(Error::NotFound)
    }

    pub async fn delete_remote_host(&self, id: &str) -> Result<()> {
        let res = sqlx::query("DELETE FROM remote_hosts WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        if res.rows_affected() == 0 {
            return Err(Error::NotFound);
        }
        Ok(())
    }

    /// Appends a row and keeps only the newest `AUDIT_KEEP`.
    pub async fn audit(
        &self,
        event: &str,
        device: Option<(&str, &str)>,
        address: Option<&str>,
    ) -> Result<()> {
        self.audit_session(event, device, address, None).await
    }

    pub async fn audit_session(
        &self,
        event: &str,
        device: Option<(&str, &str)>,
        address: Option<&str>,
        session: Option<&str>,
    ) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO host_audit (event, device_id, device_name, address, session_id)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(event)
        .bind(device.map(|d| d.0))
        .bind(device.map(|d| d.1))
        .bind(address)
        .bind(session)
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM host_audit WHERE id <= (SELECT MAX(id) FROM host_audit) - ?")
            .bind(AUDIT_KEEP)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Newest first.
    pub async fn list_audit(&self, limit: u32) -> Result<Vec<AuditEntry>> {
        Ok(
            sqlx::query_as("SELECT * FROM host_audit ORDER BY id DESC LIMIT ?")
                .bind(limit.min(1000))
                .fetch_all(&self.pool)
                .await?,
        )
    }

    pub async fn list_profiles(&self) -> Result<Vec<ConnectionProfile>> {
        Ok(
            sqlx::query_as("SELECT * FROM connection_profiles ORDER BY provider_kind")
                .fetch_all(&self.pool)
                .await?,
        )
    }

    pub async fn get_profile(&self, id: &str) -> Result<ConnectionProfile> {
        Ok(
            sqlx::query_as("SELECT * FROM connection_profiles WHERE id = ?")
                .bind(id)
                .fetch_one(&self.pool)
                .await?,
        )
    }

    /// Creates or replaces the single profile for `kind`, keeping its id stable.
    pub async fn upsert_profile(
        &self,
        kind: ProviderKind,
        label: &str,
        executable_path: &str,
        fingerprint: &str,
    ) -> Result<ConnectionProfile> {
        Ok(sqlx::query_as(
            "INSERT INTO connection_profiles (id, provider_kind, label, executable_path, fingerprint)
             VALUES (?, ?, ?, ?, ?)
             ON CONFLICT (provider_kind) DO UPDATE SET label = excluded.label,
               executable_path = excluded.executable_path, fingerprint = excluded.fingerprint,
               updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             RETURNING *",
        )
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(kind.as_str())
        .bind(label)
        .bind(executable_path)
        .bind(fingerprint)
        .fetch_one(&self.pool)
        .await?)
    }

    pub async fn insert_session(
        &self,
        id: &str,
        workspace_id: &str,
        profile_id: &str,
    ) -> Result<SessionRecord> {
        Ok(sqlx::query_as(
            "INSERT INTO agent_sessions (id, workspace_id, connection_profile_id, state)
             VALUES (?, ?, ?, 'CREATED') RETURNING *",
        )
        .bind(id)
        .bind(workspace_id)
        .bind(profile_id)
        .fetch_one(&self.pool)
        .await?)
    }

    /// Persists a transition. Terminal states also record ended_at and the exit code.
    pub async fn set_session_state(
        &self,
        id: &str,
        state: SessionState,
        exit_code: Option<i64>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE agent_sessions SET state = ?,
               ended_at = CASE WHEN ? THEN strftime('%Y-%m-%dT%H:%M:%fZ', 'now') END,
               exit_code = ? WHERE id = ?",
        )
        .bind(state.as_str())
        .bind(state.is_terminal())
        .bind(exit_code)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_sessions(&self, limit: i64) -> Result<Vec<SessionRecord>> {
        Ok(
            sqlx::query_as("SELECT * FROM agent_sessions ORDER BY started_at DESC LIMIT ?")
                .bind(limit.clamp(1, 500))
                .fetch_all(&self.pool)
                .await?,
        )
    }

    /// Startup reconciliation: no session survives the app process, so any record still
    /// marked active is from a crash or kill and becomes INTERRUPTED.
    pub async fn reconcile_interrupted(&self) -> Result<u64> {
        Ok(sqlx::query(
            "UPDATE agent_sessions SET state = 'INTERRUPTED',
               ended_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE state IN ('CREATED', 'STARTING', 'RUNNING', 'STOPPING')",
        )
        .execute(&self.pool)
        .await?
        .rows_affected())
    }
}

fn validate_name(name: &str) -> Result<&str> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME || name.chars().any(char::is_control) {
        return Err(Error::InvalidInput(format!(
            "name must be 1-{MAX_NAME} printable characters"
        )));
    }
    Ok(name)
}

/// Directory selection is metadata, not a sandbox; we only check it exists now.
pub(crate) fn validate_dir(path: &str) -> Result<PathBuf> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return Err(Error::InvalidInput("root path must be absolute".into()));
    }
    let canon = p
        .canonicalize()
        .map_err(|_| Error::InvalidInput("root path does not exist".into()))?;
    if !canon.is_dir() {
        return Err(Error::InvalidInput("root path is not a directory".into()));
    }
    Ok(canon)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn store(tmp: &tempfile::TempDir) -> Store {
        Store::open(&tmp.path().join("t.db")).await.unwrap()
    }

    fn ws(name: &str, root: Option<&Path>) -> NewWorkspace {
        NewWorkspace {
            name: name.into(),
            root_path: root.map(|p| p.to_string_lossy().into_owned()),
            category: None,
        }
    }

    #[tokio::test]
    async fn migration_and_crud_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let folder = tmp.path().join("project");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("keep.txt"), "user data").unwrap();
        let store = store(&tmp).await;

        let ws = store
            .create_workspace(ws("  Demo ", Some(&folder)))
            .await
            .unwrap();
        assert_eq!(ws.name, "Demo");
        assert_eq!(store.list_workspaces().await.unwrap(), vec![ws.clone()]);

        let renamed = store.rename_workspace(&ws.id, "Renamed").await.unwrap();
        assert_eq!(renamed.name, "Renamed");

        store.delete_workspace(&ws.id).await.unwrap();
        assert!(store.list_workspaces().await.unwrap().is_empty());
        assert!(matches!(
            store.delete_workspace(&ws.id).await,
            Err(Error::NotFound)
        ));
        // Deleting a workspace never deletes user files.
        assert!(folder.join("keep.txt").exists());

        // Reopen: migrations are idempotent and data persists on disk.
        drop(store);
        Store::open(&tmp.path().join("t.db")).await.unwrap();
    }

    #[tokio::test]
    async fn workspace_without_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store(&tmp).await;
        let a = store.create_workspace(ws("Notes", None)).await.unwrap();
        let mut empty = ws("Blank", None);
        empty.root_path = Some("  ".into());
        let b = store.create_workspace(empty).await.unwrap();
        assert_eq!((a.root_path, b.root_path), (None, None));
    }

    #[tokio::test]
    async fn rejects_invalid_input() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store(&tmp).await;
        let dir = tmp.path().to_string_lossy().into_owned();
        let bad = |name: &str, root: &str| NewWorkspace {
            name: name.into(),
            root_path: Some(root.into()),
            category: None,
        };
        for input in [
            bad("", &dir),
            bad(&"x".repeat(101), &dir),
            bad("a\u{7}b", &dir),
            bad("ok", "relative/path"),
            bad("ok", &format!("{dir}/missing")),
            bad("ok", &format!("{dir}/t.db")),
        ] {
            let err = store.create_workspace(input).await.unwrap_err();
            assert_eq!(err.code(), "INVALID_INPUT", "{err}");
        }
        assert!(matches!(
            store.rename_workspace("nope", "x").await,
            Err(Error::NotFound)
        ));
    }

    /// Upgrade path: a database created by Phase 00 (migration 0001 only) keeps its rows.
    #[tokio::test]
    async fn upgrades_phase_00_database() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("old.db");
        let dir = tmp.path().to_string_lossy().into_owned();
        {
            let opts = SqliteConnectOptions::new()
                .filename(&db)
                .create_if_missing(true);
            let pool = SqlitePoolOptions::new().connect_with(opts).await.unwrap();
            let mut m = sqlx::migrate!("./migrations");
            m.migrations.to_mut().retain(|m| m.version == 1);
            m.run(&pool).await.unwrap();
            sqlx::query("INSERT INTO workspaces (id, name, root_path) VALUES ('w1', 'Old', ?)")
                .bind(&dir)
                .execute(&pool)
                .await
                .unwrap();
            pool.close().await;
        }
        let store = Store::open(&db).await.unwrap();
        let list = store.list_workspaces().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(
            (list[0].id.as_str(), list[0].root_path.as_deref()),
            ("w1", Some(plain_path(&dir)))
        );
        store.create_workspace(ws("New", None)).await.unwrap();
    }

    #[tokio::test]
    async fn profiles_are_one_per_provider() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store(&tmp).await;
        let a = store
            .upsert_profile(ProviderKind::Codex, "Codex", "/a", "f1")
            .await
            .unwrap();
        let b = store
            .upsert_profile(ProviderKind::Codex, "Codex", "/b", "f2")
            .await
            .unwrap();
        assert_eq!(a.id, b.id);
        assert_eq!(
            (b.executable_path.as_str(), b.fingerprint.as_str()),
            ("/b", "f2")
        );
        assert_eq!(store.list_profiles().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn audit_keeps_the_newest_rows() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store(&tmp).await;
        sqlx::query(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?)
             INSERT INTO host_audit (event) SELECT 'old' FROM n",
        )
        .bind(AUDIT_KEEP + 5)
        .execute(&store.pool)
        .await
        .unwrap();
        store
            .audit("revoked", Some(("d", "Laptop")), None)
            .await
            .unwrap();
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM host_audit")
            .fetch_one(&store.pool)
            .await
            .unwrap();
        assert_eq!(n, AUDIT_KEEP);
        assert_eq!(store.list_audit(1).await.unwrap()[0].event, "revoked");
    }

    #[tokio::test]
    async fn delete_all_waits_for_sessions_and_keeps_files() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store(&tmp).await;
        let w = store
            .create_workspace(ws("W", Some(tmp.path())))
            .await
            .unwrap();
        let p = store
            .upsert_profile(ProviderKind::ClaudeCode, "Claude", "/c", "f")
            .await
            .unwrap();
        store.insert_session("s1", &w.id, &p.id).await.unwrap();
        store.insert_device("Laptop", "h", false).await.unwrap();
        store.audit("host_started", None, None).await.unwrap();
        store
            .insert_remote_host("100.64.0.2:47300", "ab", "d")
            .await
            .unwrap();
        assert_eq!(store.delete_all().await.unwrap_err().code(), "CONFLICT");
        store
            .set_session_state("s1", SessionState::Exited, Some(0))
            .await
            .unwrap();
        store.delete_all().await.unwrap();
        assert!(store.list_workspaces().await.unwrap().is_empty());
        assert!(store.list_profiles().await.unwrap().is_empty());
        assert!(store.list_devices().await.unwrap().is_empty());
        assert!(store.list_audit(10).await.unwrap().is_empty());
        assert!(store.list_remote_hosts().await.unwrap().is_empty());
        assert!(store.list_sessions(10).await.unwrap().is_empty());
        assert!(
            tmp.path().join("t.db").exists(),
            "the workspace folder is untouched"
        );
    }

    #[tokio::test]
    async fn session_lifecycle_and_reconciliation() {
        let tmp = tempfile::tempdir().unwrap();
        let store = store(&tmp).await;
        let w = store.create_workspace(ws("W", None)).await.unwrap();
        let p = store
            .upsert_profile(ProviderKind::ClaudeCode, "Claude", "/c", "f")
            .await
            .unwrap();
        store.insert_session("s1", &w.id, &p.id).await.unwrap();
        store.insert_session("s2", &w.id, &p.id).await.unwrap();
        store
            .set_session_state("s1", SessionState::Running, None)
            .await
            .unwrap();
        store
            .set_session_state("s2", SessionState::Exited, Some(0))
            .await
            .unwrap();

        // Active session blocks workspace removal.
        assert_eq!(
            store.delete_workspace(&w.id).await.unwrap_err().code(),
            "CONFLICT"
        );

        assert_eq!(store.reconcile_interrupted().await.unwrap(), 1);
        let all = store.list_sessions(10).await.unwrap();
        let get = |id: &str| all.iter().find(|s| s.id == id).unwrap().clone();
        assert_eq!(get("s1").state, "INTERRUPTED");
        assert!(get("s1").ended_at.is_some());
        assert_eq!(
            (get("s2").state.as_str(), get("s2").exit_code),
            ("EXITED", Some(0))
        );

        store.delete_workspace(&w.id).await.unwrap();
        assert!(store.list_sessions(10).await.unwrap().is_empty());
    }

    #[test]
    fn state_machine_transitions() {
        use SessionState::*;
        assert!(Created.can_become(Starting));
        assert!(Running.can_become(Stopping));
        assert!(Stopping.can_become(Exited));
        for (a, b) in [
            (Created, Running),
            (Exited, Running),
            (Stopping, Running),
            (Interrupted, Running),
            (Failed, Exited),
        ] {
            assert!(!a.can_become(b), "{a:?} -> {b:?}");
        }
    }
}
