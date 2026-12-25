use chrono::Utc;
use serde::{Deserialize, Serialize};
use sqlx::{
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteRow},
    FromRow, Pool, Row, Sqlite,
};
use std::path::Path;
use std::time::Duration;
use thiserror::Error;

pub const STATUS_PENDING_LOGIN: &str = "pending_login";
pub const STATUS_ACTIVE: &str = "active";
pub const STATUS_NEEDS_HUMAN: &str = "needs_human";
pub const STATUS_DISABLED: &str = "disabled";

pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS users (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    oidc_sub TEXT UNIQUE NOT NULL,
    display_name TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY,
    owner_user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    label TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'pending_login',
    phenikaa_user_id TEXT,
    token_encrypted TEXT,
    token_fingerprint TEXT,
    range_start TEXT,
    range_end TEXT,
    sync_interval_hours REAL,
    notify_on_sync_error INTEGER NOT NULL DEFAULT 1,
    last_sync_at TEXT,
    last_sync_status TEXT,
    last_sync_error TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS google_user_grants (
    user_id INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    google_sub TEXT UNIQUE NOT NULL,
    email TEXT NOT NULL,
    credentials_encrypted TEXT NOT NULL,
    sync_enabled INTEGER NOT NULL DEFAULT 1,
    last_error TEXT
);
CREATE TABLE IF NOT EXISTS sync_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    started_at TEXT NOT NULL,
    finished_at TEXT,
    ok INTEGER NOT NULL DEFAULT 0,
    refreshed_token INTEGER NOT NULL DEFAULT 0,
    events INTEGER,
    detail TEXT
);
CREATE TABLE IF NOT EXISTS google_connections (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    access_token_encrypted TEXT NOT NULL,
    refresh_token_encrypted TEXT NOT NULL,
    token_type TEXT NOT NULL DEFAULT 'Bearer',
    scope TEXT NOT NULL DEFAULT '',
    expires_at TEXT NOT NULL,
    calendar_id TEXT,
    migration_state TEXT NOT NULL DEFAULT 'app_calendar_ready',
    connected_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    last_error TEXT
);
CREATE TABLE IF NOT EXISTS google_calendar_state (
    session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
    calendar_id TEXT,
    migration_state TEXT NOT NULL DEFAULT 'app_calendar_ready',
    updated_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS google_event_links (
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    calendar_id TEXT NOT NULL DEFAULT 'primary',
    source_key TEXT NOT NULL,
    google_event_id TEXT NOT NULL,
    event_date TEXT,
    updated_at TEXT NOT NULL,
    PRIMARY KEY (session_id, calendar_id, source_key)
);
CREATE TABLE IF NOT EXISTS api_tokens (
    id TEXT PRIMARY KEY,
    owner_user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    token_hash TEXT NOT NULL UNIQUE,
    token_prefix TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    scopes TEXT NOT NULL DEFAULT '',
    created_at TEXT NOT NULL,
    last_used_at TEXT,
    revoked_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_api_tokens_owner_created_at
    ON api_tokens(owner_user_id, created_at);
CREATE TABLE IF NOT EXISTS oauth_states (
    state TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    owner_user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    expires_at TEXT NOT NULL
);
"#;

#[derive(Error, Debug)]
pub enum DbError {
    #[error("sqlx error: {0}")]
    Sqlx(#[from] sqlx::Error),
    #[error("user not found")]
    UserNotFound,
    #[error("session not found")]
    SessionNotFound,
    #[error("user already has a session")]
    OwnerSessionExists,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct User {
    pub id: i64,
    pub oidc_sub: String,
    pub display_name: String,
    pub created_at: String,
}

impl<'r> FromRow<'r, SqliteRow> for User {
    fn from_row(row: &'r SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            oidc_sub: row.try_get("oidc_sub")?,
            display_name: row.try_get("display_name")?,
            created_at: row.try_get("created_at")?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub owner_user_id: i64,
    pub label: String,
    pub status: String,
    pub phenikaa_user_id: Option<String>,
    #[serde(skip_serializing)]
    pub token_encrypted: Option<String>,
    pub token_fingerprint: Option<String>,
    pub range_start: Option<String>,
    pub range_end: Option<String>,
    pub sync_interval_hours: Option<f64>,
    pub notify_on_sync_error: bool,
    pub last_sync_at: Option<String>,
    pub last_sync_status: Option<String>,
    pub last_sync_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl<'r> FromRow<'r, SqliteRow> for Session {
    fn from_row(row: &'r SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            owner_user_id: row.try_get("owner_user_id")?,
            label: row.try_get("label")?,
            status: row.try_get("status")?,
            phenikaa_user_id: row.try_get("phenikaa_user_id")?,
            token_encrypted: row.try_get("token_encrypted")?,
            token_fingerprint: row.try_get("token_fingerprint")?,
            range_start: row.try_get("range_start")?,
            range_end: row.try_get("range_end")?,
            sync_interval_hours: row.try_get("sync_interval_hours")?,
            notify_on_sync_error: row.try_get::<i64, _>("notify_on_sync_error").unwrap_or(1) != 0,
            last_sync_at: row.try_get("last_sync_at")?,
            last_sync_status: row.try_get("last_sync_status")?,
            last_sync_error: row.try_get("last_sync_error")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyncRun {
    pub id: i64,
    pub session_id: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub ok: i64,
    pub refreshed_token: i64,
    pub events: Option<i64>,
    pub detail: Option<String>,
}

impl<'r> FromRow<'r, SqliteRow> for SyncRun {
    fn from_row(row: &'r SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            session_id: row.try_get("session_id")?,
            started_at: row.try_get("started_at")?,
            finished_at: row.try_get("finished_at")?,
            ok: row.try_get("ok")?,
            refreshed_token: row.try_get("refreshed_token")?,
            events: row.try_get("events")?,
            detail: row.try_get("detail")?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GoogleConnection {
    pub session_id: String,
    #[serde(skip_serializing)]
    pub access_token_encrypted: String,
    #[serde(skip_serializing)]
    pub refresh_token_encrypted: String,
    pub token_type: String,
    pub scope: String,
    pub expires_at: String,
    pub calendar_id: Option<String>,
    pub migration_state: String,
    pub connected_at: String,
    pub updated_at: String,
    pub last_error: Option<String>,
}

impl<'r> FromRow<'r, SqliteRow> for GoogleConnection {
    fn from_row(row: &'r SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            session_id: row.try_get("session_id")?,
            access_token_encrypted: row.try_get("access_token_encrypted")?,
            refresh_token_encrypted: row.try_get("refresh_token_encrypted")?,
            token_type: row.try_get("token_type")?,
            scope: row.try_get("scope")?,
            expires_at: row.try_get("expires_at")?,
            calendar_id: row.try_get("calendar_id")?,
            migration_state: row.try_get("migration_state")?,
            connected_at: row.try_get("connected_at")?,
            updated_at: row.try_get("updated_at")?,
            last_error: row.try_get("last_error")?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GoogleUserGrant {
    pub user_id: i64,
    pub google_sub: String,
    pub email: String,
    pub credentials_encrypted: String,
    pub sync_enabled: i64,
    pub last_error: Option<String>,
}

impl<'r> FromRow<'r, SqliteRow> for GoogleUserGrant {
    fn from_row(row: &'r SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            user_id: row.try_get("user_id")?,
            google_sub: row.try_get("google_sub")?,
            email: row.try_get("email")?,
            credentials_encrypted: row.try_get("credentials_encrypted")?,
            sync_enabled: row.try_get("sync_enabled")?,
            last_error: row.try_get("last_error")?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GoogleEventLink {
    pub session_id: String,
    pub calendar_id: String,
    pub source_key: String,
    pub google_event_id: String,
    pub event_date: Option<String>,
    pub updated_at: String,
}

impl<'r> FromRow<'r, SqliteRow> for GoogleEventLink {
    fn from_row(row: &'r SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            session_id: row.try_get("session_id")?,
            calendar_id: row.try_get("calendar_id")?,
            source_key: row.try_get("source_key")?,
            google_event_id: row.try_get("google_event_id")?,
            event_date: row.try_get("event_date").ok().flatten(),
            updated_at: row.try_get("updated_at")?,
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApiToken {
    pub id: String,
    pub owner_user_id: i64,
    #[serde(skip_serializing)]
    pub token_hash: String,
    pub token_prefix: String,
    pub name: String,
    pub scopes: String,
    pub created_at: String,
    pub last_used_at: Option<String>,
    pub revoked_at: Option<String>,
}

impl<'r> FromRow<'r, SqliteRow> for ApiToken {
    fn from_row(row: &'r SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            id: row.try_get("id")?,
            owner_user_id: row.try_get("owner_user_id")?,
            token_hash: row.try_get("token_hash")?,
            token_prefix: row.try_get("token_prefix")?,
            name: row.try_get("name")?,
            scopes: row.try_get("scopes")?,
            created_at: row.try_get("created_at")?,
            last_used_at: row.try_get("last_used_at")?,
            revoked_at: row.try_get("revoked_at")?,
        })
    }
}

#[derive(Clone)]
pub struct Database {
    pool: Pool<Sqlite>,
}

#[derive(Clone, Debug, Default)]
pub struct NewSyncRun<'a> {
    pub session_id: &'a str,
    pub started_at: &'a str,
    pub finished_at: Option<&'a str>,
    pub ok: bool,
    pub refreshed_token: bool,
    pub events: Option<i64>,
    pub detail: Option<&'a str>,
}

impl Database {
    pub async fn connect<P: AsRef<Path>>(path: P) -> Result<Self, DbError> {
        let p = path.as_ref();
        if let Some(parent) = p.parent() {
            tokio::fs::create_dir_all(parent).await.ok();
        }
        let opts = SqliteConnectOptions::new()
            .filename(p)
            .create_if_missing(true)
            .foreign_keys(true)
            .journal_mode(SqliteJournalMode::Wal)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(5)
            .connect_with(opts)
            .await?;

        for stmt in SCHEMA.split(';') {
            let trimmed = stmt.trim();
            if !trimmed.is_empty() {
                sqlx::query(trimmed).execute(&pool).await?;
            }
        }

        // Idempotent migration: ensure google_event_links.event_date exists on upgraded databases.
        let link_rows = sqlx::query("PRAGMA table_info(google_event_links)")
            .persistent(false)
            .fetch_all(&pool)
            .await?;
        let has_event_date = link_rows.iter().any(|row| {
            row.try_get::<String, _>("name")
                .is_ok_and(|name| name == "event_date")
        });
        if !has_event_date {
            sqlx::query("ALTER TABLE google_event_links ADD COLUMN event_date TEXT")
                .persistent(false)
                .execute(&pool)
                .await?;
        }

        let has_notify_col = sqlx::query("PRAGMA table_info(sessions)")
            .fetch_all(&pool)
            .await?
            .iter()
            .any(|row| {
                row.try_get::<String, _>("name")
                    .is_ok_and(|n| n == "notify_on_sync_error")
            });
        if !has_notify_col {
            sqlx::query(
                "ALTER TABLE sessions ADD COLUMN notify_on_sync_error INTEGER NOT NULL DEFAULT 1",
            )
            .execute(&pool)
            .await?;
        }
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &Pool<Sqlite> {
        &self.pool
    }

    pub async fn get_or_create_user(
        &self,
        oidc_sub: &str,
        display_name: &str,
    ) -> Result<User, DbError> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            "INSERT OR IGNORE INTO users (oidc_sub, display_name, created_at) VALUES (?, ?, ?)",
        )
        .bind(oidc_sub)
        .bind(display_name)
        .bind(&now)
        .execute(&self.pool)
        .await?;

        let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE oidc_sub = ?")
            .bind(oidc_sub)
            .fetch_optional(&self.pool)
            .await?
            .ok_or(DbError::UserNotFound)?;
        Ok(user)
    }

    pub async fn get_session_by_id(&self, id: &str) -> Result<Option<Session>, DbError> {
        let sess = sqlx::query_as::<_, Session>("SELECT * FROM sessions WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(sess)
    }

    pub async fn get_session_by_owner(&self, owner_id: i64) -> Result<Option<Session>, DbError> {
        let sess = sqlx::query_as::<_, Session>("SELECT * FROM sessions WHERE owner_user_id = ?")
            .bind(owner_id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(sess)
    }

    pub async fn find_user(&self, subject: &str) -> Result<Option<User>, DbError> {
        let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE oidc_sub = ?")
            .bind(subject)
            .fetch_optional(&self.pool)
            .await?;
        Ok(user)
    }

    pub async fn find_user_by_id(&self, id: i64) -> Result<Option<User>, DbError> {
        let user = sqlx::query_as::<_, User>("SELECT * FROM users WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await?;
        Ok(user)
    }

    pub async fn get_google_user_grant(
        &self,
        user_id: i64,
    ) -> Result<Option<GoogleUserGrant>, DbError> {
        let grant = sqlx::query_as::<_, GoogleUserGrant>(
            "SELECT * FROM google_user_grants WHERE user_id = ?",
        )
        .bind(user_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(grant)
    }

    pub async fn save_google_user_grant(
        &self,
        user_id: i64,
        google_sub: &str,
        email: &str,
        credentials_encrypted: &str,
    ) -> Result<(), DbError> {
        self.save_google_user_grant_with_sync(
            user_id,
            google_sub,
            email,
            credentials_encrypted,
            true,
        )
        .await
    }

    pub async fn save_google_user_grant_with_sync(
        &self,
        user_id: i64,
        google_sub: &str,
        email: &str,
        credentials_encrypted: &str,
        sync_enabled: bool,
    ) -> Result<(), DbError> {
        let sync_flag: i64 = if sync_enabled { 1 } else { 0 };
        sqlx::query(
            r#"INSERT INTO google_user_grants (user_id, google_sub, email, credentials_encrypted, sync_enabled)
               VALUES (?, ?, ?, ?, ?)
               ON CONFLICT(user_id) DO UPDATE SET
                 google_sub = excluded.google_sub,
                 email = excluded.email,
                 credentials_encrypted = excluded.credentials_encrypted,
                 sync_enabled = excluded.sync_enabled,
                 last_error = NULL"#,
        )
        .bind(user_id)
        .bind(google_sub)
        .bind(email)
        .bind(credentials_encrypted)
        .bind(sync_flag)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn create_session(
        &self,
        id: &str,
        owner_id: i64,
        label: &str,
        range_start: Option<&str>,
        range_end: Option<&str>,
        sync_interval_hours: f64,
    ) -> Result<Session, DbError> {
        self.create_session_with_options(
            id,
            owner_id,
            label,
            range_start,
            range_end,
            sync_interval_hours,
            true,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_session_with_options(
        &self,
        id: &str,
        owner_id: i64,
        label: &str,
        range_start: Option<&str>,
        range_end: Option<&str>,
        sync_interval_hours: f64,
        notify_on_sync_error: bool,
    ) -> Result<Session, DbError> {
        if self.get_session_by_owner(owner_id).await?.is_some() {
            return Err(DbError::OwnerSessionExists);
        }

        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"INSERT INTO sessions (
                id, owner_user_id, label, status, range_start, range_end,
                sync_interval_hours, notify_on_sync_error, created_at, updated_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(id)
        .bind(owner_id)
        .bind(label)
        .bind(STATUS_PENDING_LOGIN)
        .bind(range_start)
        .bind(range_end)
        .bind(sync_interval_hours)
        .bind(if notify_on_sync_error { 1 } else { 0 })
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await?;

        self.get_session_by_id(id)
            .await?
            .ok_or(DbError::SessionNotFound)
    }

    pub async fn update_session_credentials(
        &self,
        session_id: &str,
        phenikaa_user_id: &str,
        token_encrypted: &str,
        token_fingerprint: &str,
    ) -> Result<(), DbError> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"UPDATE sessions SET
                phenikaa_user_id = ?,
                token_encrypted = ?,
                token_fingerprint = ?,
                status = ?,
                last_sync_error = NULL,
                updated_at = ?
            WHERE id = ?"#,
        )
        .bind(phenikaa_user_id)
        .bind(token_encrypted)
        .bind(token_fingerprint)
        .bind(STATUS_ACTIVE)
        .bind(&now)
        .bind(session_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn list_due_sessions(&self) -> Result<Vec<Session>, DbError> {
        let rows = sqlx::query_as::<_, Session>(
            "SELECT * FROM sessions WHERE status = ? AND token_encrypted IS NOT NULL",
        )
        .bind(STATUS_ACTIVE)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn list_all_sessions(&self) -> Result<Vec<Session>, DbError> {
        let rows = sqlx::query_as::<_, Session>(
            "SELECT * FROM sessions ORDER BY created_at DESC",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn list_sessions_by_owner(&self, owner_user_id: i64) -> Result<Vec<Session>, DbError> {
        let rows = sqlx::query_as::<_, Session>(
            "SELECT * FROM sessions WHERE owner_user_id = ? ORDER BY created_at DESC",
        )
        .bind(owner_user_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn update_session_sync_result(
        &self,
        session_id: &str,
        last_sync_at: &str,
        last_sync_status: &str,
        last_sync_error: Option<&str>,
        new_status: Option<&str>,
    ) -> Result<(), DbError> {
        let now = Utc::now().to_rfc3339();
        if let Some(status) = new_status {
            sqlx::query(
                r#"UPDATE sessions SET
                    last_sync_at = ?,
                    last_sync_status = ?,
                    last_sync_error = ?,
                    status = ?,
                    updated_at = ?
                WHERE id = ?"#,
            )
            .bind(last_sync_at)
            .bind(last_sync_status)
            .bind(last_sync_error)
            .bind(status)
            .bind(&now)
            .bind(session_id)
            .execute(&self.pool)
            .await?;
        } else {
            sqlx::query(
                r#"UPDATE sessions SET
                    last_sync_at = ?,
                    last_sync_status = ?,
                    last_sync_error = ?,
                    updated_at = ?
                WHERE id = ?"#,
            )
            .bind(last_sync_at)
            .bind(last_sync_status)
            .bind(last_sync_error)
            .bind(&now)
            .bind(session_id)
            .execute(&self.pool)
            .await?;
        }
        Ok(())
    }

    pub async fn update_session_settings(
        &self,
        session_id: &str,
        range_start: Option<&str>,
        range_end: Option<&str>,
        sync_interval_hours: f64,
        notify_on_sync_error: bool,
    ) -> Result<(), DbError> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"UPDATE sessions SET
                range_start = ?,
                range_end = ?,
                sync_interval_hours = ?,
                notify_on_sync_error = ?,
                updated_at = ?
            WHERE id = ?"#,
        )
        .bind(range_start)
        .bind(range_end)
        .bind(sync_interval_hours)
        .bind(if notify_on_sync_error { 1 } else { 0 })
        .bind(&now)
        .bind(session_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn record_sync_run(
        &self,
        run: &NewSyncRun<'_>,
    ) -> Result<i64, DbError> {
        let res = sqlx::query(
            r#"INSERT INTO sync_runs (
                session_id, started_at, finished_at, ok, refreshed_token, events, detail
            ) VALUES (?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(run.session_id)
        .bind(run.started_at)
        .bind(run.finished_at)
        .bind(if run.ok { 1 } else { 0 })
        .bind(if run.refreshed_token { 1 } else { 0 })
        .bind(run.events)
        .bind(run.detail)
        .execute(&self.pool)
        .await?;
        Ok(res.last_insert_rowid())
    }

    pub async fn update_sync_run(
        &self,
        run_id: i64,
        finished_at: &str,
        ok: bool,
        refreshed_token: bool,
        events: Option<i64>,
        detail: Option<&str>,
    ) -> Result<(), DbError> {
        sqlx::query(
            r#"UPDATE sync_runs SET
                finished_at = ?,
                ok = ?,
                refreshed_token = ?,
                events = ?,
                detail = ?
            WHERE id = ?"#,
        )
        .bind(finished_at)
        .bind(if ok { 1 } else { 0 })
        .bind(if refreshed_token { 1 } else { 0 })
        .bind(events)
        .bind(detail)
        .bind(run_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn get_sync_runs(&self, session_id: &str, limit: i64) -> Result<Vec<SyncRun>, DbError> {
        let rows = sqlx::query_as::<_, SyncRun>(
            "SELECT * FROM sync_runs WHERE session_id = ? ORDER BY started_at DESC LIMIT ?",
        )
        .bind(session_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn get_google_connection(&self, session_id: &str) -> Result<Option<GoogleConnection>, DbError> {
        let conn = sqlx::query_as::<_, GoogleConnection>(
            "SELECT * FROM google_connections WHERE session_id = ?",
        )
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await?;
        Ok(conn)
    }

    pub async fn upsert_google_connection(
        &self,
        session_id: &str,
        access_token_encrypted: &str,
        refresh_token_encrypted: &str,
        token_type: &str,
        scope: &str,
        expires_at: &str,
    ) -> Result<(), DbError> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"INSERT INTO google_connections (
                session_id, access_token_encrypted, refresh_token_encrypted,
                token_type, scope, expires_at, connected_at, updated_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?)
            ON CONFLICT(session_id) DO UPDATE SET
                access_token_encrypted = excluded.access_token_encrypted,
                refresh_token_encrypted = excluded.refresh_token_encrypted,
                token_type = excluded.token_type,
                scope = excluded.scope,
                expires_at = excluded.expires_at,
                updated_at = excluded.updated_at,
                last_error = NULL"#,
        )
        .bind(session_id)
        .bind(access_token_encrypted)
        .bind(refresh_token_encrypted)
        .bind(token_type)
        .bind(scope)
        .bind(expires_at)
        .bind(&now)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn update_google_access_token_if_matching(
        &self,
        session_id: &str,
        expected_refresh_token_encrypted: &str,
        new_access_token_encrypted: &str,
        new_expires_at: &str,
    ) -> Result<bool, DbError> {
        let now = Utc::now().to_rfc3339();
        let res = sqlx::query(
            r#"UPDATE google_connections
               SET access_token_encrypted = ?, expires_at = ?, updated_at = ?
               WHERE session_id = ? AND refresh_token_encrypted = ?"#,
        )
        .bind(new_access_token_encrypted)
        .bind(new_expires_at)
        .bind(&now)
        .bind(session_id)
        .bind(expected_refresh_token_encrypted)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn delete_google_connection(&self, session_id: &str) -> Result<(), DbError> {
        sqlx::query("DELETE FROM google_connections WHERE session_id = ?")
            .bind(session_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_google_connection_error(&self, session_id: &str, error: Option<&str>) -> Result<(), DbError> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE google_connections SET last_error = ?, updated_at = ? WHERE session_id = ?")
            .bind(error)
            .bind(&now)
            .bind(session_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn set_google_calendar_id(&self, session_id: &str, calendar_id: &str) -> Result<(), DbError> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE google_connections SET calendar_id = ?, updated_at = ? WHERE session_id = ?")
            .bind(calendar_id)
            .bind(&now)
            .bind(session_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn get_google_calendar_state_id(&self, session_id: &str) -> Result<Option<String>, DbError> {
        let row = sqlx::query("SELECT calendar_id FROM google_calendar_state WHERE session_id = ?")
            .bind(session_id)
            .fetch_optional(&self.pool)
            .await?;
        let cal_id = row
            .and_then(|r| r.try_get::<Option<String>, _>("calendar_id").ok().flatten())
            .filter(|s| !s.trim().is_empty());
        Ok(cal_id)
    }

    pub async fn list_sessions_missing_google_connection_with_grant(
        &self,
    ) -> Result<Vec<(String, i64)>, DbError> {
        let rows = sqlx::query(
            r#"SELECT s.id, s.owner_user_id
               FROM sessions s
               INNER JOIN google_user_grants g ON g.user_id = s.owner_user_id
               LEFT JOIN google_connections gc ON gc.session_id = s.id
               WHERE gc.session_id IS NULL AND g.sync_enabled != 0
               ORDER BY s.owner_user_id ASC, s.created_at ASC"#,
        )
        .fetch_all(&self.pool)
        .await?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let sid: String = row.try_get("id")?;
            let owner_id: i64 = row.try_get("owner_user_id")?;
            out.push((sid, owner_id));
        }
        Ok(out)
    }

    pub async fn list_all_google_sessions(
        &self,
    ) -> Result<Vec<(Session, GoogleConnection)>, DbError> {
        let sessions = sqlx::query_as::<_, Session>(
            r#"SELECT s.* FROM sessions s
               INNER JOIN google_connections g ON g.session_id = s.id
               ORDER BY s.created_at ASC"#,
        )
        .fetch_all(&self.pool)
        .await?;

        let mut out = Vec::with_capacity(sessions.len());
        for s in sessions {
            if let Some(conn) = self.get_google_connection(&s.id).await? {
                out.push((s, conn));
            }
        }
        Ok(out)
    }

    pub async fn list_unmigrated_google_sessions(
        &self,
        cutoff_iso: Option<&str>,
    ) -> Result<Vec<(Session, GoogleConnection)>, DbError> {
        let cutoff_utc = cutoff_iso
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc));

        let sessions = sqlx::query_as::<_, Session>(
            r#"SELECT s.* FROM sessions s
               INNER JOIN google_connections g ON g.session_id = s.id
               ORDER BY s.created_at ASC"#,
        )
        .fetch_all(&self.pool)
        .await?;

        let mut out = Vec::new();
        for s in sessions {
            let needs_migration = if s.status != STATUS_ACTIVE
                || s.last_sync_status.as_deref() != Some("ok")
            {
                true
            } else if let Some(cutoff) = cutoff_utc {
                let last_sync_after_cutoff = s
                    .last_sync_at
                    .as_deref()
                    .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
                    .is_some_and(|dt| dt.with_timezone(&Utc) >= cutoff);

                if !last_sync_after_cutoff {
                    true
                } else {
                    let runs = self.get_sync_runs(&s.id, 20).await?;
                    !runs.iter().any(|r| {
                        r.ok != 0
                            && r.finished_at
                                .as_deref()
                                .or(Some(r.started_at.as_str()))
                                .and_then(|ts| chrono::DateTime::parse_from_rfc3339(ts).ok())
                                .is_some_and(|dt| dt.with_timezone(&Utc) >= cutoff)
                    })
                }
            } else {
                false
            };

            if needs_migration {
                if let Some(conn) = self.get_google_connection(&s.id).await? {
                    out.push((s, conn));
                }
            }
        }
        Ok(out)
    }

    pub async fn list_google_event_links(
        &self,
        session_id: &str,
        calendar_id: &str,
    ) -> Result<Vec<GoogleEventLink>, DbError> {
        let rows = sqlx::query_as::<_, GoogleEventLink>(
            "SELECT session_id, calendar_id, source_key, google_event_id, event_date, updated_at FROM google_event_links WHERE session_id = ? AND calendar_id = ?",
        )
        .bind(session_id)
        .bind(calendar_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn upsert_google_event_link(
        &self,
        session_id: &str,
        source_key: &str,
        google_event_id: &str,
        calendar_id: &str,
        event_date: Option<&str>,
    ) -> Result<(), DbError> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"INSERT INTO google_event_links (
                session_id, calendar_id, source_key, google_event_id, event_date, updated_at
            ) VALUES (?, ?, ?, ?, ?, ?)
            ON CONFLICT(session_id, calendar_id, source_key) DO UPDATE SET
                google_event_id = excluded.google_event_id,
                event_date = COALESCE(excluded.event_date, google_event_links.event_date),
                updated_at = excluded.updated_at"#,
        )
        .bind(session_id)
        .bind(calendar_id)
        .bind(source_key)
        .bind(google_event_id)
        .bind(event_date)
        .bind(&now)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_google_event_link(
        &self,
        session_id: &str,
        source_key: &str,
        calendar_id: &str,
    ) -> Result<(), DbError> {
        sqlx::query(
            "DELETE FROM google_event_links WHERE session_id = ? AND calendar_id = ? AND source_key = ?",
        )
        .bind(session_id)
        .bind(calendar_id)
        .bind(source_key)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn delete_google_event_links_for_calendar(
        &self,
        session_id: &str,
        calendar_id: &str,
    ) -> Result<(), DbError> {
        sqlx::query(
            "DELETE FROM google_event_links WHERE session_id = ? AND calendar_id = ?",
        )
        .bind(session_id)
        .bind(calendar_id)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn set_google_user_sync(&self, user_id: i64, enabled: bool) -> Result<(), DbError> {
        sqlx::query("UPDATE google_user_grants SET sync_enabled = ? WHERE user_id = ?")
            .bind(if enabled { 1 } else { 0 })
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn delete_session(&self, id: &str) -> Result<bool, DbError> {
        let res = sqlx::query("DELETE FROM sessions WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn delete_user(&self, user_id: i64) -> Result<bool, DbError> {
        let res = sqlx::query("DELETE FROM users WHERE id = ?")
            .bind(user_id)
            .execute(&self.pool)
            .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn create_api_token(
        &self,
        id: &str,
        owner_user_id: i64,
        token_hash: &str,
        token_prefix: &str,
        name: &str,
        scopes: &str,
    ) -> Result<ApiToken, DbError> {
        let now = Utc::now().to_rfc3339();
        sqlx::query(
            r#"INSERT INTO api_tokens (
                id, owner_user_id, token_hash, token_prefix, name, scopes, created_at
            ) VALUES (?, ?, ?, ?, ?, ?, ?)"#,
        )
        .bind(id)
        .bind(owner_user_id)
        .bind(token_hash)
        .bind(token_prefix)
        .bind(name)
        .bind(scopes)
        .bind(&now)
        .execute(&self.pool)
        .await?;

        Ok(ApiToken {
            id: id.to_string(),
            owner_user_id,
            token_hash: token_hash.to_string(),
            token_prefix: token_prefix.to_string(),
            name: name.to_string(),
            scopes: scopes.to_string(),
            created_at: now,
            last_used_at: None,
            revoked_at: None,
        })
    }

    pub async fn list_api_tokens(&self, owner_user_id: i64) -> Result<Vec<ApiToken>, DbError> {
        let rows = sqlx::query_as::<_, ApiToken>(
            "SELECT * FROM api_tokens WHERE owner_user_id = ? ORDER BY created_at DESC",
        )
        .bind(owner_user_id)
        .fetch_all(&self.pool)
        .await?;
        Ok(rows)
    }

    pub async fn get_active_api_token_by_hash(
        &self,
        token_hash: &str,
    ) -> Result<Option<ApiToken>, DbError> {
        let tok = sqlx::query_as::<_, ApiToken>(
            "SELECT * FROM api_tokens WHERE token_hash = ? AND revoked_at IS NULL",
        )
        .bind(token_hash)
        .fetch_optional(&self.pool)
        .await?;
        Ok(tok)
    }

    pub async fn touch_api_token_last_used(&self, id: &str) -> Result<(), DbError> {
        let now = Utc::now().to_rfc3339();
        sqlx::query("UPDATE api_tokens SET last_used_at = ? WHERE id = ?")
            .bind(&now)
            .bind(id)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    pub async fn revoke_api_token(&self, id: &str) -> Result<bool, DbError> {
        let now = Utc::now().to_rfc3339();
        let res = sqlx::query(
            "UPDATE api_tokens SET revoked_at = ? WHERE id = ? AND revoked_at IS NULL",
        )
        .bind(&now)
        .bind(id)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn revoke_api_token_for_owner(
        &self,
        id: &str,
        owner_user_id: i64,
    ) -> Result<bool, DbError> {
        let now = Utc::now().to_rfc3339();
        let res = sqlx::query(
            "UPDATE api_tokens SET revoked_at = ? WHERE id = ? AND owner_user_id = ? AND revoked_at IS NULL",
        )
        .bind(&now)
        .bind(id)
        .bind(owner_user_id)
        .execute(&self.pool)
        .await?;
        Ok(res.rows_affected() > 0)
    }

    pub async fn create_oauth_state(
        &self,
        state: &str,
        session_id: &str,
        owner_user_id: i64,
        expires_at: &str,
    ) -> Result<(), DbError> {
        let now = Utc::now().to_rfc3339();
        let _ = sqlx::query("DELETE FROM oauth_states WHERE expires_at <= ?")
            .bind(&now)
            .execute(&self.pool)
            .await;

        sqlx::query(
            "INSERT INTO oauth_states (state, session_id, owner_user_id, expires_at) VALUES (?, ?, ?, ?)",
        )
        .bind(state)
        .bind(session_id)
        .bind(owner_user_id)
        .bind(expires_at)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn consume_oauth_state(&self, state: &str) -> Result<Option<(String, i64)>, DbError> {
        let now = Utc::now().to_rfc3339();
        let row = sqlx::query(
            "SELECT session_id, owner_user_id, expires_at FROM oauth_states WHERE state = ?",
        )
        .bind(state)
        .fetch_optional(&self.pool)
        .await?;

        sqlx::query("DELETE FROM oauth_states WHERE state = ?")
            .bind(state)
            .execute(&self.pool)
            .await?;

        let Some(r) = row else {
            return Ok(None);
        };
        let expires_at: String = r.try_get("expires_at")?;
        if expires_at <= now {
            return Ok(None);
        }
        let session_id: String = r.try_get("session_id")?;
        let owner_user_id: i64 = r.try_get("owner_user_id")?;
        Ok(Some((session_id, owner_user_id)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_db_lifecycle() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("test.db");
        let db = Database::connect(&db_path).await.unwrap();

        let user = db.get_or_create_user("sub-1", "Test User").await.unwrap();
        assert_eq!(user.oidc_sub, "sub-1");

        let session = db
            .create_session("sess-1", user.id, "My Calendar", None, None, 24.0)
            .await
            .unwrap();
        assert_eq!(session.status, STATUS_PENDING_LOGIN);
        assert!(session.notify_on_sync_error, "sync error alerts default to on");

        db.update_session_settings("sess-1", None, None, 24.0, false)
            .await
            .unwrap();
        let toggled = db.get_session_by_id("sess-1").await.unwrap().unwrap();
        assert!(!toggled.notify_on_sync_error);
        db.update_session_settings("sess-1", None, None, 24.0, true)
            .await
            .unwrap();

        db.update_session_sync_result(
            "sess-1",
            "2026-08-01T00:00:00Z",
            "error",
            Some("core client error: EduOne session expired"),
            Some(STATUS_NEEDS_HUMAN),
        )
        .await
        .unwrap();
        let expired = db.get_session_by_id("sess-1").await.unwrap().unwrap();
        assert_eq!(expired.status, STATUS_NEEDS_HUMAN);
        assert!(expired.last_sync_error.is_some());

        db.update_session_credentials("sess-1", "std-1", "enc-tok", "fp-1")
            .await
            .unwrap();
        let updated = db.get_session_by_id("sess-1").await.unwrap().unwrap();
        assert_eq!(updated.status, STATUS_ACTIVE);
        assert_eq!(updated.phenikaa_user_id.as_deref(), Some("std-1"));
        assert!(updated.last_sync_error.is_none());

        db.record_sync_run(&NewSyncRun {
            session_id: "sess-1",
            started_at: "2026-08-01T00:00:00Z",
            finished_at: None,
            ok: true,
            refreshed_token: false,
            events: Some(15),
            detail: None,
        })
        .await
        .unwrap();
        let runs = db.get_sync_runs("sess-1", 10).await.unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].events, Some(15));
    }

    #[tokio::test]
    async fn test_api_token_lifecycle() {
        let temp = tempfile::tempdir().unwrap();
        let db = Database::connect(temp.path().join("tokens.db")).await.unwrap();
        let user = db.get_or_create_user("sub-tok", "Token User").await.unwrap();

        let created = db
            .create_api_token("tok-1", user.id, "hash-abc", "phk_12345678", "CLI", "me:read,sessions:read")
            .await
            .unwrap();
        assert_eq!(created.id, "tok-1");
        assert_eq!(created.name, "CLI");
        assert!(created.revoked_at.is_none());

        let list = db.list_api_tokens(user.id).await.unwrap();
        assert_eq!(list.len(), 1);

        let found = db.get_active_api_token_by_hash("hash-abc").await.unwrap().unwrap();
        assert_eq!(found.id, "tok-1");

        db.touch_api_token_last_used("tok-1").await.unwrap();
        let touched = db.get_active_api_token_by_hash("hash-abc").await.unwrap().unwrap();
        assert!(touched.last_used_at.is_some());

        assert!(db.revoke_api_token("tok-1").await.unwrap());
        assert!(!db.revoke_api_token("tok-1").await.unwrap());
        assert!(db.get_active_api_token_by_hash("hash-abc").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_delete_session_cascades() {
        let temp = tempfile::tempdir().unwrap();
        let db = Database::connect(temp.path().join("del.db")).await.unwrap();
        let user = db.get_or_create_user("sub-del", "Del User").await.unwrap();
        db.create_session("sess-del", user.id, "Temp", None, None, 24.0)
            .await
            .unwrap();
        db.record_sync_run(&NewSyncRun {
            session_id: "sess-del",
            started_at: "2026-08-01T00:00:00Z",
            finished_at: None,
            ok: true,
            refreshed_token: false,
            events: Some(3),
            detail: None,
        })
        .await
        .unwrap();

        assert!(db.delete_session("sess-del").await.unwrap());
        assert!(!db.delete_session("sess-del").await.unwrap());
        assert!(db.get_session_by_id("sess-del").await.unwrap().is_none());
        assert!(db.get_sync_runs("sess-del", 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_google_event_links_migration_and_event_date_preservation() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("legacy.db");

        // Pre-seed a legacy database without google_event_links.event_date
        {
            let opts = SqliteConnectOptions::new()
                .filename(&db_path)
                .create_if_missing(true);
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(opts)
                .await
                .unwrap();
            sqlx::query(
                r#"CREATE TABLE users (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    oidc_subject TEXT NOT NULL UNIQUE,
                    display_name TEXT NOT NULL DEFAULT '',
                    created_at TEXT NOT NULL
                )"#,
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                r#"CREATE TABLE sessions (
                    id TEXT PRIMARY KEY,
                    owner_user_id INTEGER NOT NULL,
                    label TEXT NOT NULL DEFAULT '',
                    status TEXT NOT NULL,
                    range_start TEXT,
                    range_end TEXT,
                    sync_interval_hours REAL NOT NULL DEFAULT 24.0,
                    phenikaa_user_id TEXT,
                    token_encrypted TEXT,
                    token_fingerprint TEXT,
                    last_sync_at TEXT,
                    last_sync_status TEXT,
                    last_sync_error TEXT,
                    created_at TEXT NOT NULL,
                    updated_at TEXT NOT NULL
                )"#,
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                r#"CREATE TABLE google_event_links (
                    session_id TEXT NOT NULL,
                    calendar_id TEXT NOT NULL DEFAULT 'primary',
                    source_key TEXT NOT NULL,
                    google_event_id TEXT NOT NULL,
                    updated_at TEXT NOT NULL,
                    PRIMARY KEY (session_id, calendar_id, source_key)
                )"#,
            )
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query("INSERT INTO users (id, oidc_subject, display_name, created_at) VALUES (1, 'u1', 'U', '2026-01-01T00:00:00Z')")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO sessions (id, owner_user_id, label, status, created_at, updated_at) VALUES ('s1', 1, 'S', 'active', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO google_event_links (session_id, calendar_id, source_key, google_event_id, updated_at) VALUES ('s1', 'cal1', 'legacy-key', 'g-legacy', '2026-01-01T00:00:00Z')")
                .execute(&pool)
                .await
                .unwrap();
        }

        // Connecting runs idempotent migration
        let db = Database::connect(&db_path).await.unwrap();
        let links = db.list_google_event_links("s1", "cal1").await.unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].source_key, "legacy-key");
        assert_eq!(links[0].event_date, None);

        // Backfill date, then upsert with None must preserve the existing event_date
        db.upsert_google_event_link("s1", "legacy-key", "g-legacy", "cal1", Some("2026-08-24"))
            .await
            .unwrap();
        db.upsert_google_event_link("s1", "legacy-key", "g-legacy-2", "cal1", None)
            .await
            .unwrap();
        let links = db.list_google_event_links("s1", "cal1").await.unwrap();
        assert_eq!(links[0].google_event_id, "g-legacy-2");
        assert_eq!(links[0].event_date.as_deref(), Some("2026-08-24"));
    }
}
