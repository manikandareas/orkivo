//! Named provider accounts (ADR 0013): metadata only. A login lives in its own home folder
//! (`CLAUDE_CONFIG_DIR` / `CODEX_HOME`) and is created by the provider CLI itself.
use crate::provider::ProviderKind;
use crate::storage::{Store, validate_dir};
use crate::{Error, Result, plain_path};
use serde::Serialize;

#[derive(Debug, Serialize, sqlx::FromRow, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub id: String,
    /// `claudeCode` or `codex` (`ProviderKind::as_str`).
    pub provider_kind: String,
    pub name: String,
    pub config_dir: String,
    /// `None` = Claude Code's own default model.
    pub model: Option<String>,
    pub is_default: bool,
}

/// 1-32 of `[A-Za-z0-9_-]`, starting alphanumeric: safe as a folder name.
pub fn check_name(name: &str) -> Result<&str> {
    let ok = (1..=32).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    ok.then_some(name)
        .ok_or_else(|| Error::InvalidInput("account name: 1-32 letters, digits, - or _".into()))
}

fn check_model(model: Option<&str>) -> Result<Option<&str>> {
    match model.filter(|m| !m.is_empty()) {
        // Model lists come from the provider at runtime, so only the argument shape is checked here.
        Some(m) => crate::session::check_model_name(m).map(Some),
        None => Ok(None),
    }
}

impl Store {
    pub async fn list_accounts(&self) -> Result<Vec<Account>> {
        let mut all: Vec<Account> = sqlx::query_as("SELECT id, provider_kind, name, config_dir, model, is_default FROM accounts ORDER BY name COLLATE NOCASE")
        .fetch_all(&self.pool)
        .await?;
        // Accounts added before 0.5 were saved as `\\?\C:\…` on Windows.
        for a in &mut all {
            a.config_dir = plain_path(&a.config_dir).to_owned();
        }
        Ok(all)
    }

    /// The login folder of an account of `kind` (`CLAUDE_CONFIG_DIR` / `CODEX_HOME`), as saved;
    /// `None` for the provider's own login. Everything that starts a CLI for an account uses
    /// this, so one folder is always the same string (Codex keeps one app-server per login).
    pub async fn account_home(
        &self,
        kind: ProviderKind,
        id: Option<&str>,
    ) -> Result<Option<String>> {
        let Some(id) = id else { return Ok(None) };
        self.list_accounts()
            .await?
            .into_iter()
            .find(|a| a.id == id && a.provider_kind == kind.as_str())
            .map(|a| Some(a.config_dir))
            .ok_or(Error::NotFound)
    }

    /// `config_dir` must already exist; the provider's first account becomes its default.
    pub async fn add_account(
        &self,
        kind: ProviderKind,
        name: &str,
        config_dir: &str,
    ) -> Result<Account> {
        let name = check_name(name)?;
        let dir = validate_dir(config_dir)?;
        sqlx::query_as("INSERT INTO accounts (id, provider_kind, name, config_dir, is_default)
             VALUES (?, ?, ?, ?, NOT EXISTS (SELECT 1 FROM accounts WHERE provider_kind = ?)) RETURNING id, provider_kind, name, config_dir, model, is_default")
        .bind(uuid::Uuid::new_v4().to_string())
        .bind(kind.as_str())
        .bind(name)
        // Plain on Windows: CLIs started through cmd.exe refuse `\\?\C:\…`.
        .bind(plain_path(&dir.to_string_lossy()))
        .bind(kind.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| match e {
            sqlx::Error::Database(d) if d.is_unique_violation() => {
                Error::Conflict("an account with this name already exists".into())
            }
            e => e.into(),
        })
    }

    /// Forgets the account only; its folder and login stay on disk.
    pub async fn remove_account(&self, id: &str) -> Result<()> {
        let n = sqlx::query("DELETE FROM accounts WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?
            .rows_affected();
        if n == 0 { Err(Error::NotFound) } else { Ok(()) }
    }

    pub async fn set_default_account(&self, id: &str) -> Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "UPDATE accounts SET is_default = 0 WHERE is_default = 1
             AND provider_kind = (SELECT provider_kind FROM accounts WHERE id = ?)",
        )
        .bind(id)
        .execute(&mut *tx)
        .await?;
        let n = sqlx::query("UPDATE accounts SET is_default = 1 WHERE id = ?")
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if n == 0 {
            return Err(Error::NotFound);
        }
        tx.commit().await?;
        Ok(())
    }

    /// Only Claude Code models are known; other providers keep their CLI default.
    pub async fn set_account_model(&self, id: &str, model: Option<&str>) -> Result<Account> {
        Ok(sqlx::query_as("UPDATE accounts SET model = ? WHERE id = ? AND provider_kind = 'claudeCode' RETURNING id, provider_kind, name, config_dir, model, is_default")
        .bind(check_model(model)?)
        .bind(id)
        .fetch_one(&self.pool)
        .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_accounts_home_is_one_plain_string_for_every_caller() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(&tmp.path().join("db.sqlite")).await.unwrap();
        let dir = tmp.path().to_str().unwrap();
        let a = store
            .add_account(ProviderKind::Codex, "cx", dir)
            .await
            .unwrap();
        let home = store
            .account_home(ProviderKind::Codex, Some(&a.id))
            .await
            .unwrap();
        assert_eq!(home, Some(a.config_dir.clone()));
        assert_eq!(
            store.account_home(ProviderKind::Codex, None).await.unwrap(),
            None
        );
        assert!(matches!(
            store
                .account_home(ProviderKind::ClaudeCode, Some(&a.id))
                .await,
            Err(Error::NotFound)
        ));
        // As Windows saved it before: read back without the `\\?\` prefix.
        sqlx::query("UPDATE accounts SET config_dir = ? WHERE id = ?")
            .bind(r"\\?\C:\Users\a\.codex")
            .bind(&a.id)
            .execute(&store.pool)
            .await
            .unwrap();
        let home = store
            .account_home(ProviderKind::Codex, Some(&a.id))
            .await
            .unwrap();
        assert_eq!(home.as_deref(), Some(r"C:\Users\a\.codex"));
    }

    #[tokio::test]
    async fn account_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(&tmp.path().join("db.sqlite")).await.unwrap();
        let dir = tmp.path().to_str().unwrap();
        let a = store
            .add_account(ProviderKind::ClaudeCode, "work", dir)
            .await
            .unwrap();
        assert!(a.is_default);
        let b = store
            .add_account(ProviderKind::ClaudeCode, "home", dir)
            .await
            .unwrap();
        assert!(!b.is_default);
        assert!(matches!(
            store
                .add_account(ProviderKind::ClaudeCode, "WORK", dir)
                .await,
            Err(Error::Conflict(_))
        ));
        assert!(
            store
                .add_account(ProviderKind::ClaudeCode, "--all", dir)
                .await
                .is_err()
        );
        assert!(
            store
                .add_account(ProviderKind::ClaudeCode, "x", "/no/such/dir")
                .await
                .is_err()
        );

        store.set_default_account(&b.id).await.unwrap();
        let all = store.list_accounts().await.unwrap();
        assert_eq!(all.iter().filter(|x| x.is_default).count(), 1);
        assert!(all.iter().find(|x| x.id == b.id).unwrap().is_default);

        assert_eq!(
            store
                .set_account_model(&a.id, Some("opus"))
                .await
                .unwrap()
                .model
                .as_deref(),
            Some("opus")
        );
        assert!(store.set_account_model(&a.id, Some("--x")).await.is_err());
        assert_eq!(
            store
                .set_account_model(&a.id, Some(""))
                .await
                .unwrap()
                .model,
            None
        );

        // Each provider has its own default; Codex models are not managed here.
        let c = store
            .add_account(ProviderKind::Codex, "cx", dir)
            .await
            .unwrap();
        assert!(c.is_default && c.provider_kind == "codex");
        store.set_default_account(&a.id).await.unwrap();
        let all = store.list_accounts().await.unwrap();
        assert!(all.iter().find(|x| x.id == c.id).unwrap().is_default);
        assert!(store.set_account_model(&c.id, Some("opus")).await.is_err());
        store.remove_account(&a.id).await.unwrap();
        assert!(matches!(
            store.remove_account(&a.id).await,
            Err(Error::NotFound)
        ));
        assert!(tmp.path().exists(), "folder is kept");
    }
}
