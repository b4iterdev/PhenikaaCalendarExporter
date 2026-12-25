use crate::config::{rolling_window_range, ServerConfig};
use crate::crypto::{token_fingerprint, TokenVault};
use crate::db::{Database, Session};
use crate::google::{GoogleCalendarService, SYNC_ERROR_ALERT_SUMMARY};
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, Utc};

pub const DAILY_SYNC_HOUR_ICT: u32 = 22;
pub const ALERT_NIGHT_START_HOUR_ICT: u32 = 19;
pub const ALERT_NIGHT_END_HOUR_ICT: u32 = 23;

/// Computes the evening notification window (19:00–23:00 Asia/Ho_Chi_Minh) for a sync error
/// occurring at `now_utc`: same day if before 19:00 ICT, otherwise next day.
pub fn sync_error_alert_window(now_utc: DateTime<Utc>) -> (NaiveDateTime, NaiveDateTime) {
    let ict = FixedOffset::east_opt(7 * 3600).expect("valid +07:00 offset");
    let now_ict = now_utc.with_timezone(&ict);
    let today = now_ict.date_naive();
    let cutoff = today
        .and_hms_opt(ALERT_NIGHT_START_HOUR_ICT, 0, 0)
        .expect("valid 19:00:00");
    let target_date = if now_ict.naive_local() < cutoff {
        today
    } else {
        today + chrono::Duration::days(1)
    };
    let start = target_date
        .and_hms_opt(ALERT_NIGHT_START_HOUR_ICT, 0, 0)
        .expect("valid 19:00:00");
    let end = target_date
        .and_hms_opt(ALERT_NIGHT_END_HOUR_ICT, 0, 0)
        .expect("valid 23:00:00");
    (start, end)
}

/// Returns the most recent 22:00:00 ICT (UTC+7) schedule slot at or before `now_utc`.
pub fn latest_daily_sync_slot(now_utc: DateTime<Utc>) -> DateTime<Utc> {
    let ict = FixedOffset::east_opt(7 * 3600).expect("valid +07:00 offset");
    let now_ict = now_utc.with_timezone(&ict);
    let today_sync = now_ict
        .date_naive()
        .and_hms_opt(DAILY_SYNC_HOUR_ICT, 0, 0)
        .expect("valid 22:00:00")
        .and_local_timezone(ict)
        .single()
        .expect("unambiguous fixed offset");
    let slot = if now_ict >= today_sync {
        today_sync
    } else {
        today_sync - chrono::Duration::days(1)
    };
    slot.with_timezone(&Utc)
}
use phenikaa_core::models::normalize_events;
use phenikaa_core::{
    fetch_calendar, generate_ics, generate_ics_with_alerts, generate_xlsx_bytes, CalendarEvent,
    EduOneSession, IcsAlertEvent,
};

const MAX_EXISTING_CALENDAR_JSON_BYTES: u64 = 10 * 1024 * 1024;
const MAX_STORED_EVENTS: usize = 20_000;

fn is_safe_export_session_id(id: &str) -> bool {
    !id.is_empty() && !id.contains('/') && !id.contains('\\') && !id.contains("..")
}

async fn merge_with_historical_events(
    json_target: &std::path::Path,
    window_start: NaiveDate,
    fetched_events: Vec<CalendarEvent>,
) -> Vec<CalendarEvent> {
    let mut combined = Vec::new();

    match tokio::fs::metadata(json_target).await {
        Ok(meta) if meta.is_file() && meta.len() <= MAX_EXISTING_CALENDAR_JSON_BYTES => {
            match tokio::fs::read(json_target).await {
                Ok(bytes) => match serde_json::from_slice::<Vec<CalendarEvent>>(&bytes) {
                    Ok(existing) => {
                        for ev in existing {
                            let is_past = ev
                                .start_datetime()
                                .is_some_and(|dt| dt.date() < window_start);
                            if is_past {
                                combined.push(ev);
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!(
                            "ignoring unreadable historical calendar.json during merge: {e}"
                        );
                    }
                },
                Err(e) => {
                    tracing::warn!("could not read historical calendar.json during merge: {e}");
                }
            }
        }
        Ok(meta) if meta.len() > MAX_EXISTING_CALENDAR_JSON_BYTES => {
            tracing::warn!(
                "skipping historical calendar.json merge: file exceeds {} bytes",
                MAX_EXISTING_CALENDAR_JSON_BYTES
            );
        }
        _ => {}
    }

    combined.extend(fetched_events);
    let mut merged = normalize_events(combined);
    if merged.len() > MAX_STORED_EVENTS {
        let excess = merged.len() - MAX_STORED_EVENTS;
        merged.drain(0..excess);
    }
    merged
}
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use thiserror::Error;
use tokio::sync::Notify;
use tokio::time::Instant;

const MAX_RATE_LIMIT_RETRIES: u32 = 3;

static SYNC_JITTER_COUNTER: AtomicU64 = AtomicU64::new(1);

fn compute_sync_jitter_ms(max_jitter_ms: u64) -> u64 {
    if max_jitter_ms == 0 {
        return 0;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let seq = SYNC_JITTER_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mixed = nanos ^ seq.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    if max_jitter_ms == u64::MAX {
        mixed
    } else {
        mixed % (max_jitter_ms + 1)
    }
}

#[derive(Error, Debug)]
pub enum SyncError {
    #[error("db error: {0}")]
    Db(#[from] crate::db::DbError),
    #[error("crypto error: {0}")]
    Crypto(#[from] crate::crypto::CryptoError),
    #[error("core client error: {0}")]
    Client(#[from] phenikaa_core::ClientError),
    #[error("session needs human interaction: {0}")]
    NeedsHuman(String),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Clone, Debug)]
pub struct SyncResult {
    pub ok: bool,
    pub events: usize,
    pub refreshed: bool,
    pub detail: String,
    pub rate_limited: bool,
    pub rate_limit_status: Option<u16>,
    pub retry_after_secs: Option<u64>,
}

pub fn encode_eduone_credentials(session: &EduOneSession) -> Result<String, serde_json::Error> {
    if let Some(ref refresh) = session.refresh_token {
        if !refresh.trim().is_empty() {
            return serde_json::to_string(&serde_json::json!({
                "access_token": session.access_token,
                "refresh_token": refresh,
            }));
        }
    }
    Ok(session.access_token.clone())
}

pub fn decode_eduone_credentials(decrypted: &str, profile_id: Option<&str>) -> EduOneSession {
    if decrypted.starts_with('{') {
        if let Ok(mut parsed) = serde_json::from_str::<EduOneSession>(decrypted) {
            if !parsed.access_token.trim().is_empty() {
                if parsed.profile_id.is_none() {
                    parsed.profile_id = profile_id.map(String::from);
                }
                return parsed;
            }
        }
    }
    EduOneSession {
        access_token: decrypted.to_string(),
        refresh_token: None,
        profile_id: profile_id.map(String::from),
        student_profile_info_ids: Vec::new(),
        extra: Default::default(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncReason {
    Manual,
    Scheduled,
    Login,
    OAuthCallback,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnqueueOutcome {
    Queued { position: usize },
    AlreadyQueued { position: usize },
    AlreadyRunning,
    Cooldown { retry_after_secs: u64 },
    QueueFull,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueSnapshot {
    pub depth: usize,
    pub in_flight: Option<String>,
    pub paused_for_secs: Option<u64>,
}

#[derive(Clone, Debug)]
struct QueuedSyncJob {
    session_id: String,
    #[allow(dead_code)]
    reason: SyncReason,
    attempts: u32,
}

struct InFlightGuard {
    queue: Arc<Mutex<SyncQueueState>>,
    armed: bool,
}

impl InFlightGuard {
    fn new(queue: Arc<Mutex<SyncQueueState>>) -> Self {
        Self { queue, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if self.armed {
            let mut state = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            state.in_flight = None;
        }
    }
}

#[derive(Default)]
struct SyncQueueState {
    pending: VecDeque<QueuedSyncJob>,
    in_flight: Option<String>,
    last_completed: HashMap<String, Instant>,
    backoff_until: Option<Instant>,
    consecutive_rate_limits: u32,
    last_403_session: Option<String>,
}

#[derive(Clone)]
pub struct SyncEngine {
    config: ServerConfig,
    database: Database,
    vault: TokenVault,
    google_service: Option<GoogleCalendarService>,
    eduone_base_url: Option<String>,
    wake_notify: Arc<Notify>,
    queue: Arc<Mutex<SyncQueueState>>,
}

impl SyncEngine {
    pub fn new(
        config: ServerConfig,
        database: Database,
        vault: TokenVault,
        google_service: Option<GoogleCalendarService>,
    ) -> Self {
        Self {
            config,
            database,
            vault,
            google_service,
            eduone_base_url: None,
            wake_notify: Arc::new(Notify::new()),
            queue: Arc::new(Mutex::new(SyncQueueState::default())),
        }
    }

    pub fn with_eduone_base_url(mut self, base_url: Option<String>) -> Self {
        self.eduone_base_url = base_url;
        self
    }

    pub fn vault(&self) -> &TokenVault {
        &self.vault
    }

    pub async fn request_sync(&self, session_id: &str) -> EnqueueOutcome {
        self.request_sync_with_reason(session_id, SyncReason::Manual)
            .await
    }

    pub async fn request_sync_with_reason(
        &self,
        session_id: &str,
        reason: SyncReason,
    ) -> EnqueueOutcome {
        let mut state = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if state.in_flight.as_deref() == Some(session_id)
            && matches!(reason, SyncReason::Manual | SyncReason::Scheduled)
        {
            return EnqueueOutcome::AlreadyRunning;
        }
        if let Some(pos) = state
            .pending
            .iter()
            .position(|j| j.session_id == session_id)
        {
            return EnqueueOutcome::AlreadyQueued { position: pos + 1 };
        }
        if reason == SyncReason::Manual && self.config.sync_cooldown_secs > 0 {
            if let Some(completed_at) = state.last_completed.get(session_id) {
                let elapsed = completed_at.elapsed();
                let cooldown = Duration::from_secs(self.config.sync_cooldown_secs);
                if elapsed < cooldown {
                    let remaining = (cooldown - elapsed).as_secs().max(1);
                    return EnqueueOutcome::Cooldown {
                        retry_after_secs: remaining,
                    };
                }
            }
        }
        if state.pending.len() >= self.config.sync_max_queue_size {
            return EnqueueOutcome::QueueFull;
        }
        state.pending.push_back(QueuedSyncJob {
            session_id: session_id.to_string(),
            reason,
            attempts: 0,
        });
        let position = state.pending.len();
        drop(state);
        self.wake_notify.notify_one();
        EnqueueOutcome::Queued { position }
    }

    pub async fn queue_snapshot(&self) -> QueueSnapshot {
        let state = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let paused_for_secs = state.backoff_until.and_then(|until| {
            if until > now {
                Some((until - now).as_secs().max(1))
            } else {
                None
            }
        });
        QueueSnapshot {
            depth: state.pending.len(),
            in_flight: state.in_flight.clone(),
            paused_for_secs,
        }
    }

    pub async fn enqueue_due_sessions(&self) -> usize {
        let sessions = match self.database.list_due_sessions().await {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("failed to list due sessions: {e}");
                return 0;
            }
        };

        let latest_slot = latest_daily_sync_slot(Utc::now());
        let mut enqueued = 0;

        for session in sessions {
            let is_due = match &session.last_sync_at {
                None => true,
                Some(ts) => match DateTime::parse_from_rfc3339(ts) {
                    Ok(parsed) => parsed.with_timezone(&Utc) < latest_slot,
                    Err(_) => true,
                },
            };

            if is_due
                && matches!(
                    self.request_sync_with_reason(&session.id, SyncReason::Scheduled)
                        .await,
                    EnqueueOutcome::Queued { .. }
                )
            {
                enqueued += 1;
            }
        }

        enqueued
    }

    pub async fn process_next_queued(&self) -> Option<SyncResult> {
        let mut job = {
            let mut state = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            if state.in_flight.is_some() {
                return None;
            }
            if let Some(until) = state.backoff_until {
                if until > Instant::now() {
                    return None;
                }
                state.backoff_until = None;
            }
            let job = state.pending.pop_front()?;
            state.in_flight = Some(job.session_id.clone());
            job
        };

        // RAII guard ensures `in_flight` is cleared even if this future is cancelled or panics.
        let mut guard = InFlightGuard::new(self.queue.clone());

        let session = match self.database.get_session_by_id(&job.session_id).await {
            Ok(Some(s)) => s,
            Ok(None) => return None,
            Err(e) => {
                tracing::error!("failed to load queued session {}: {e}", job.session_id);
                return None;
            }
        };

        let skip_onboarding_alert = job.reason == SyncReason::OAuthCallback
            && session.status == crate::db::STATUS_PENDING_LOGIN
            && session.token_encrypted.is_none();

        let res = self.sync_session_inner(&session).await;

        let mut requeued = false;
        {
            let mut state = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            state.in_flight = None;
            guard.disarm();
            if res.rate_limited {
                let is_single_account_403 = res.rate_limit_status == Some(403)
                    && state
                        .last_403_session
                        .as_deref()
                        .is_none_or(|prev| prev == job.session_id);

                if is_single_account_403 {
                    state.last_403_session = Some(job.session_id.clone());
                    tracing::warn!(
                        "EduOne returned HTTP 403 for session {}; not pausing global queue until a second distinct session also fails with 403",
                        job.session_id
                    );
                } else {
                    state.consecutive_rate_limits = state.consecutive_rate_limits.saturating_add(1);
                    let shift = state.consecutive_rate_limits.saturating_sub(1).min(6);
                    let exp_secs = self
                        .config
                        .sync_backoff_base_secs
                        .saturating_mul(1u64 << shift)
                        .min(self.config.sync_backoff_max_secs);
                    let capped_retry_after = res
                        .retry_after_secs
                        .unwrap_or(0)
                        .min(self.config.sync_backoff_max_secs);
                    let pause_secs = capped_retry_after.max(exp_secs).max(1);
                    state.backoff_until =
                        Instant::now().checked_add(Duration::from_secs(pause_secs));
                    job.attempts = job.attempts.saturating_add(1);
                    if job.attempts < MAX_RATE_LIMIT_RETRIES
                        && state.pending.len() < self.config.sync_max_queue_size
                        && !state.pending.iter().any(|j| j.session_id == job.session_id)
                    {
                        state.pending.push_back(job);
                        requeued = true;
                    }
                    tracing::warn!(
                        "EduOne rate-limited/blocked sync (status={:?}); pausing queue for {pause_secs}s (consecutive={})",
                        res.rate_limit_status,
                        state.consecutive_rate_limits
                    );
                }
            } else {
                state.last_403_session = None;
                if res.ok {
                    state.consecutive_rate_limits = 0;
                    state.backoff_until = None;
                }
                if self.config.sync_cooldown_secs > 0 {
                    let cooldown = Duration::from_secs(self.config.sync_cooldown_secs);
                    state
                        .last_completed
                        .retain(|_, ts| ts.elapsed() < cooldown);
                    state.last_completed.insert(job.session_id, Instant::now());
                }
            }
        }

        if !res.ok && !requeued && !skip_onboarding_alert {
            self.handle_sync_error_notification(&session, &res.detail, Utc::now())
                .await;
        }

        Some(res)
    }

    pub fn start_worker(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(60));
            loop {
                let snap = self.queue_snapshot().await;
                if let Some(pause_secs) = snap.paused_for_secs {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(pause_secs)) => {}
                        _ = interval.tick() => {
                            self.enqueue_due_sessions().await;
                        }
                    }
                    continue;
                }

                if snap.depth > 0 {
                    let _ = self.process_next_queued().await;
                    let remaining = self.queue_snapshot().await;
                    if remaining.depth > 0 && remaining.paused_for_secs.is_none() {
                        let delay_ms = self
                            .config
                            .sync_min_delay_ms
                            .saturating_add(compute_sync_jitter_ms(self.config.sync_jitter_ms));
                        if delay_ms > 0 {
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        }
                    }
                    continue;
                }

                tokio::select! {
                    _ = interval.tick() => {
                        self.enqueue_due_sessions().await;
                    }
                    _ = self.wake_notify.notified() => {}
                }
            }
        })
    }

    pub async fn sync_due(&self) -> Vec<SyncResult> {
        self.enqueue_due_sessions().await;
        let mut results = Vec::new();
        while let Some(res) = self.process_next_queued().await {
            results.push(res);
            let remaining = self.queue_snapshot().await;
            if remaining.depth > 0 && remaining.paused_for_secs.is_none() {
                let delay_ms = self
                    .config
                    .sync_min_delay_ms
                    .saturating_add(compute_sync_jitter_ms(self.config.sync_jitter_ms));
                if delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
            }
        }
        results
    }

    pub async fn sync_session(&self, session: &Session) -> SyncResult {
        self.sync_session_at(session, Utc::now()).await
    }

    pub async fn sync_session_at(&self, session: &Session, now_utc: DateTime<Utc>) -> SyncResult {
        let res = self.sync_session_inner(session).await;
        if !res.ok {
            self.handle_sync_error_notification(session, &res.detail, now_utc)
                .await;
        }
        res
    }

    async fn sync_session_inner(&self, session: &Session) -> SyncResult {
        let started_at = Utc::now().to_rfc3339();
        let run_id = match self
            .database
            .record_sync_run(&crate::db::NewSyncRun {
                session_id: &session.id,
                started_at: &started_at,
                finished_at: None,
                ok: false,
                refreshed_token: false,
                events: None,
                detail: None,
            })
            .await
        {
            Ok(id) => id,
            Err(e) => {
                return SyncResult {
                    ok: false,
                    events: 0,
                    refreshed: false,
                    detail: format!("db error recording run: {e}"),
                    rate_limited: false,
                    rate_limit_status: None,
                    retry_after_secs: None,
                };
            }
        };

        match self.do_sync_session(session).await {
            Ok((events, refreshed, detail)) => {
                let finished_at = Utc::now().to_rfc3339();
                let _ = self
                    .database
                    .update_sync_run(
                        run_id,
                        &finished_at,
                        true,
                        refreshed,
                        Some(events.len() as i64),
                        Some(&detail),
                    )
                    .await;
                let _ = self
                    .database
                    .update_session_sync_result(
                        &session.id,
                        &finished_at,
                        "ok",
                        None,
                        Some(crate::db::STATUS_ACTIVE),
                    )
                    .await;
                SyncResult {
                    ok: true,
                    events: events.len(),
                    refreshed,
                    detail,
                    rate_limited: false,
                    rate_limit_status: None,
                    retry_after_secs: None,
                }
            }
            Err(e) => {
                let finished_at = Utc::now().to_rfc3339();
                let detail = e.to_string();
                let (rate_limited, rate_limit_status, retry_after_secs) = match &e {
                    SyncError::Client(phenikaa_core::ClientError::RateLimited {
                        status,
                        retry_after_secs,
                        ..
                    }) => (true, Some(*status), *retry_after_secs),
                    _ => (false, None, None),
                };
                let needs_human = matches!(
                    e,
                    SyncError::NeedsHuman(_)
                        | SyncError::Client(phenikaa_core::ClientError::SessionExpired)
                );
                let new_status = if needs_human {
                    Some(crate::db::STATUS_NEEDS_HUMAN)
                } else {
                    None
                };
                let _ = self
                    .database
                    .update_sync_run(run_id, &finished_at, false, false, None, Some(&detail))
                    .await;
                let _ = self
                    .database
                    .update_session_sync_result(
                        &session.id,
                        &finished_at,
                        "error",
                        Some(&detail),
                        new_status,
                    )
                    .await;
                SyncResult {
                    ok: false,
                    events: 0,
                    refreshed: false,
                    detail,
                    rate_limited,
                    rate_limit_status,
                    retry_after_secs,
                }
            }
        }
    }

    async fn do_sync_session(
        &self,
        session: &Session,
    ) -> Result<(Vec<CalendarEvent>, bool, String), SyncError> {
        let encrypted = session
            .token_encrypted
            .as_deref()
            .ok_or_else(|| SyncError::NeedsHuman("session requires interactive login".into()))?;
        let decrypted = self.vault.decrypt(encrypted)?;
        let mut eduone = decode_eduone_credentials(&decrypted, session.phenikaa_user_id.as_deref());

        if !is_safe_export_session_id(&session.id) {
            return Err(SyncError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid session id",
            )));
        }

        let (default_start, default_end) = rolling_window_range(None);
        let start = match &session.range_start {
            Some(s) => NaiveDate::parse_from_str(s, "%Y-%m-%d").unwrap_or(default_start),
            None => default_start,
        };
        let end = match &session.range_end {
            Some(e) => NaiveDate::parse_from_str(e, "%Y-%m-%d").unwrap_or(default_end),
            None => default_end,
        };
        if start > end {
            return Err(SyncError::Client(phenikaa_core::ClientError::InvalidDateRange));
        }

        let (fetched_events, refreshed) =
            fetch_calendar(&mut eduone, start, end, self.eduone_base_url.as_deref(), None).await?;

        if refreshed {
            let stored = encode_eduone_credentials(&eduone)?;
            let enc = self.vault.encrypt(&stored);
            let fp = token_fingerprint(Some(&eduone.access_token)).unwrap_or_default();
            let profile_id = eduone
                .profile_id
                .as_deref()
                .or(session.phenikaa_user_id.as_deref())
                .unwrap_or("student");
            self.database
                .update_session_credentials(&session.id, profile_id, &enc, &fp)
                .await?;
        }

        // Write outputs atomically, preserving historical events before `start`
        let session_export_dir = self.config.exports_dir().join(&session.id);
        tokio::fs::create_dir_all(&session_export_dir).await?;

        let json_tmp = session_export_dir.join("calendar.json.tmp");
        let json_target = session_export_dir.join("calendar.json");
        let events =
            merge_with_historical_events(&json_target, start, fetched_events.clone()).await;

        let json_bytes = serde_json::to_string_pretty(&events)?;
        tokio::fs::write(&json_tmp, json_bytes.as_bytes()).await?;
        tokio::fs::rename(&json_tmp, &json_target).await?;

        let ics_tmp = session_export_dir.join("calendar.ics.tmp");
        let ics_target = session_export_dir.join("calendar.ics");
        let ics_content = generate_ics(&events, "Phenikaa Learning Calendar");
        tokio::fs::write(&ics_tmp, ics_content.as_bytes()).await?;
        tokio::fs::rename(&ics_tmp, &ics_target).await?;

        if !events.is_empty() {
            let events_for_xlsx = events.clone();
            if let Ok(Ok(xlsx_bytes)) =
                tokio::task::spawn_blocking(move || generate_xlsx_bytes(&events_for_xlsx)).await
            {
                let xlsx_tmp = session_export_dir.join("calendar.xlsx.tmp");
                let xlsx_target = session_export_dir.join("calendar.xlsx");
                tokio::fs::write(&xlsx_tmp, &xlsx_bytes).await?;
                tokio::fs::rename(&xlsx_tmp, &xlsx_target).await?;
            }
        }

        let mut detail = format!("saved {} events", events.len());

        if let Some(ref gsync) = self.google_service {
            match gsync
                .sync_events(&session.id, &fetched_events, Some((start, end)))
                .await
            {
                Ok(gres) if gres.attempted => {
                    detail.push_str("; ");
                    detail.push_str(&gres.detail);
                }
                Err(ge) => {
                    detail.push_str(&format!("; Google sync error: {ge}"));
                }
                _ => {}
            }
        }

        Ok((events, refreshed, detail))
    }

    fn build_sync_error_alert_details(
        &self,
        session: &Session,
        error_detail: &str,
        now_utc: DateTime<Utc>,
    ) -> (String, String, String) {
        let ict = FixedOffset::east_opt(7 * 3600).expect("valid +07:00 offset");
        let ts_ict = now_utc.with_timezone(&ict).format("%Y-%m-%d %H:%M").to_string();
        let label = if session.label.trim().is_empty() {
            "Phenikaa Session"
        } else {
            session.label.trim()
        };
        let dashboard_url = self.config.public_dashboard_url();
        let location = dashboard_url
            .clone()
            .unwrap_or_else(|| "Phenikaa Calendar Exporter".to_string());
        let (en_link, vi_link) = match dashboard_url {
            Some(ref url) => (format!("\nDashboard: {url}"), format!("\nBảng điều khiển: {url}")),
            None => (String::new(), String::new()),
        };
        let description = format!(
            "Automatic calendar sync for session \"{label}\" failed at {ts_ict} (ICT).\nReason: {error_detail}\n\nPlease log into Phenikaa Calendar Exporter to reconnect your EduOne session and resolve the issue.{en_link}\n\n---\nĐồng bộ lịch tự động cho phiên \"{label}\" gặp lỗi lúc {ts_ict} (ICT).\nChi tiết: {error_detail}\n\nVui lòng đăng nhập vào Phenikaa Calendar Exporter để kết nối lại và khắc phục sự cố.{vi_link}"
        );
        (SYNC_ERROR_ALERT_SUMMARY.to_string(), location, description)
    }

    async fn handle_sync_error_notification(
        &self,
        session: &Session,
        error_detail: &str,
        now_utc: DateTime<Utc>,
    ) {
        let current = match self.database.get_session_by_id(&session.id).await {
            Ok(Some(s)) => s,
            _ => session.clone(),
        };
        if !current.notify_on_sync_error {
            self.clear_sync_error_notification(&current.id).await;
            return;
        }

        let (alert_start, alert_end) = sync_error_alert_window(now_utc);
        let (summary, location, description) =
            self.build_sync_error_alert_details(&current, error_detail, now_utc);

        let session_export_dir = self.config.exports_dir().join(&current.id);
        let json_target = session_export_dir.join("calendar.json");
        if json_target.is_file() {
            if let Ok(raw) = tokio::fs::read_to_string(&json_target).await {
                if let Ok(existing_events) = serde_json::from_str::<Vec<CalendarEvent>>(&raw) {
                    let alert = IcsAlertEvent {
                        uid: format!("sync-error-alert-{}", current.id),
                        start: alert_start,
                        end: alert_end,
                        summary: summary.clone(),
                        location: location.clone(),
                        description: description.clone(),
                    };
                    let ics_content = generate_ics_with_alerts(
                        &existing_events,
                        "Phenikaa Learning Calendar",
                        &[alert],
                    );
                    let ics_tmp = session_export_dir.join("calendar.ics.tmp");
                    let ics_target = session_export_dir.join("calendar.ics");
                    if tokio::fs::write(&ics_tmp, ics_content.as_bytes()).await.is_ok() {
                        let _ = tokio::fs::rename(&ics_tmp, &ics_target).await;
                    }
                }
            }
        }

        if let Some(ref gsync) = self.google_service {
            if let Err(e) = gsync
                .upsert_sync_error_alert(
                    &current.id,
                    alert_start,
                    alert_end,
                    &summary,
                    &location,
                    &description,
                )
                .await
            {
                tracing::warn!(
                    "failed to upsert Google Calendar sync error alert for session {}: {e}",
                    current.id
                );
            }
        }
    }

    pub async fn clear_sync_error_notification(&self, session_id: &str) {
        let session_export_dir = self.config.exports_dir().join(session_id);
        let json_target = session_export_dir.join("calendar.json");
        if json_target.is_file() {
            if let Ok(raw) = tokio::fs::read_to_string(&json_target).await {
                if let Ok(existing_events) = serde_json::from_str::<Vec<CalendarEvent>>(&raw) {
                    let ics_content = generate_ics(&existing_events, "Phenikaa Learning Calendar");
                    let ics_tmp = session_export_dir.join("calendar.ics.tmp");
                    let ics_target = session_export_dir.join("calendar.ics");
                    if tokio::fs::write(&ics_tmp, ics_content.as_bytes()).await.is_ok() {
                        let _ = tokio::fs::rename(&ics_tmp, &ics_target).await;
                    }
                }
            }
        }

        if let Some(ref gsync) = self.google_service {
            if let Err(e) = gsync.clear_sync_error_alert(session_id).await {
                tracing::warn!(
                    "failed to clear Google Calendar sync error alert for session {session_id}: {e}"
                );
            }
        }
    }
}

#[cfg(test)]
mod sync_error_alert_tests {
    use super::*;
    use chrono::TimeZone;

    fn ict(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        FixedOffset::east_opt(7 * 3600)
            .unwrap()
            .with_ymd_and_hms(y, m, d, h, min, 0)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn at(y: i32, m: u32, d: u32, h: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, m, d).unwrap().and_hms_opt(h, 0, 0).unwrap()
    }

    #[test]
    fn morning_failure_alerts_same_night() {
        let (s, e) = sync_error_alert_window(ict(2026, 12, 21, 5, 0));
        assert_eq!(s, at(2026, 12, 21, 19));
        assert_eq!(e, at(2026, 12, 21, 23));
    }

    #[test]
    fn evening_failure_alerts_next_night() {
        let (s, e) = sync_error_alert_window(ict(2026, 12, 21, 19, 0));
        assert_eq!(s, at(2026, 12, 22, 19));
        assert_eq!(e, at(2026, 12, 22, 23));
    }

    #[test]
    fn utc_date_boundary_uses_ict_date() {
        // 2026-12-31 23:30 UTC == 2027-01-01 06:30 ICT
        let now = Utc.with_ymd_and_hms(2026, 12, 31, 23, 30, 0).unwrap();
        let (s, _) = sync_error_alert_window(now);
        assert_eq!(s, at(2027, 1, 1, 19));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_event(id: &str, ngay_hoc: &str, name: &str) -> CalendarEvent {
        serde_json::from_value(serde_json::json!({
            "ID": id,
            "TENHOCPHAN": name,
            "TENLOPHOCPHAN": name,
            "NGAYHOC": ngay_hoc,
            "GIOBATDAU": 8.0,
            "PHUTBATDAU": 0.0,
            "GIOKETTHUC": 10.0,
            "PHUTKETTHUC": 0.0
        }))
        .unwrap()
    }

    #[test]
    fn test_is_safe_export_session_id_blocks_traversal() {
        assert!(is_safe_export_session_id("abc-123"));
        assert!(!is_safe_export_session_id(""));
        assert!(!is_safe_export_session_id("../etc"));
        assert!(!is_safe_export_session_id("a/b"));
        assert!(!is_safe_export_session_id("a\\b"));
    }

    #[tokio::test]
    async fn test_merge_with_historical_events_preserves_past_and_replaces_window() {
        let temp = tempfile::tempdir().unwrap();
        let json_path = temp.path().join("calendar.json");

        let existing = vec![
            sample_event("past-1", "10/08/2026", "Past Class"),
            sample_event("cancelled-1", "25/08/2026", "Cancelled In-Window Class"),
        ];
        tokio::fs::write(&json_path, serde_json::to_vec(&existing).unwrap())
            .await
            .unwrap();

        let fetched = vec![sample_event("active-1", "01/09/2026", "Active Class")];
        let win_start = NaiveDate::from_ymd_opt(2026, 8, 20).unwrap();

        let merged = merge_with_historical_events(&json_path, win_start, fetched).await;
        let ids: Vec<&str> = merged.iter().filter_map(|e| e.id.as_deref()).collect();
        assert_eq!(ids, vec!["past-1", "active-1"]);

        // Corrupt JSON falls back cleanly to fetched events
        tokio::fs::write(&json_path, b"{not valid json")
            .await
            .unwrap();
        let fallback = merge_with_historical_events(
            &json_path,
            win_start,
            vec![sample_event("active-2", "02/09/2026", "Fallback Class")],
        )
        .await;
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].id.as_deref(), Some("active-2"));
    }

    #[test]
    fn test_latest_daily_sync_slot_at_22_ict() {
        assert_eq!(DAILY_SYNC_HOUR_ICT, 22);

        // 2026-12-24 21:59:59 ICT == 2026-12-24 14:59:59 UTC -> previous day 22:00 ICT (2026-12-23 15:00:00 UTC)
        let before = DateTime::parse_from_rfc3339("2026-12-24T14:59:59Z")
            .unwrap()
            .with_timezone(&Utc);
        let expected_prev = DateTime::parse_from_rfc3339("2026-12-23T15:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(latest_daily_sync_slot(before), expected_prev);

        // 2026-12-24 22:00:00 ICT == 2026-12-24 15:00:00 UTC -> same day 22:00 ICT (2026-12-24 15:00:00 UTC)
        let exact = DateTime::parse_from_rfc3339("2026-12-24T15:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(latest_daily_sync_slot(exact), exact);

        // 2026-12-24 23:30:00 ICT == 2026-12-24 16:30:00 UTC -> same day 22:00 ICT (2026-12-24 15:00:00 UTC)
        let after = DateTime::parse_from_rfc3339("2026-12-24T16:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(latest_daily_sync_slot(after), exact);
    }
}
