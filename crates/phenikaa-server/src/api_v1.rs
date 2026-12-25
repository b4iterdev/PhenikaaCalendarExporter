use crate::config::ServerConfig;
use crate::crypto::token_fingerprint;
use crate::db::{ApiToken, Database};
use crate::sync::{encode_eduone_credentials, SyncEngine};
use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
    Json, Router,
};
use chrono::{Duration, NaiveDate, Utc};
use phenikaa_core::{fetch_calendar, login_with_credentials, EduOneSession};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;

pub const ALLOWED_SCOPES: &[&str] = &[
    "me:read",
    "sessions:read",
    "sessions:write",
    "events:read",
    "sync:write",
    "tokens:read",
    "tokens:write",
];

#[derive(Clone)]
pub struct TokenRateLimiter {
    limit: usize,
    window: std::time::Duration,
    buckets: Arc<std::sync::Mutex<std::collections::HashMap<String, std::collections::VecDeque<std::time::Instant>>>>,
}

impl TokenRateLimiter {
    pub fn new(limit: usize, window_secs: u64) -> Self {
        Self {
            limit,
            window: std::time::Duration::from_secs(window_secs),
            buckets: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        }
    }

    pub fn check(&self, key: &str) -> Result<(), u64> {
        let now = std::time::Instant::now();
        let mut map = self.buckets.lock().unwrap();
        let q = map.entry(key.to_string()).or_default();
        while let Some(&front) = q.front() {
            if now.duration_since(front) >= self.window {
                q.pop_front();
            } else {
                break;
            }
        }
        if q.len() >= self.limit {
            let wait = q
                .front()
                .map(|&f| self.window.saturating_sub(now.duration_since(f)).as_secs().max(1))
                .unwrap_or(1);
            return Err(wait);
        }
        q.push_back(now);
        Ok(())
    }
}

#[derive(Clone)]
pub struct AppState {
    pub config: ServerConfig,
    pub database: Database,
    pub sync_engine: Arc<SyncEngine>,
    pub google_service: Option<crate::google::GoogleCalendarService>,
    pub oneshot_limiter: Arc<crate::rate_limit::IpRateLimiter>,
    pub token_limiter: TokenRateLimiter,
    pub sessions: crate::session::SignedSessions,
}

#[derive(Serialize)]
pub struct ApiResponse<T: Serialize> {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ApiErrorDetail>,
}

#[derive(Serialize)]
pub struct ApiErrorDetail {
    pub code: String,
    pub message: String,
}

pub fn ok_resp<T: Serialize>(data: T) -> (StatusCode, Json<ApiResponse<T>>) {
    (
        StatusCode::OK,
        Json(ApiResponse {
            ok: true,
            data: Some(data),
            error: None,
        }),
    )
}

pub fn err_resp(status: StatusCode, code: &str, msg: &str) -> (StatusCode, Json<ApiResponse<()>>) {
    (
        status,
        Json(ApiResponse {
            ok: false,
            data: None,
            error: Some(ApiErrorDetail {
                code: code.to_string(),
                message: msg.to_string(),
            }),
        }),
    )
}

fn default_notify_on_sync_error() -> bool {
    true
}

#[derive(Deserialize)]
pub struct CreateSessionRequest {
    pub id: String,
    #[serde(default)]
    pub owner_id: Option<i64>,
    #[serde(default)]
    pub label: String,
    #[serde(default, alias = "rangeStart")]
    pub range_start: Option<String>,
    #[serde(default, alias = "rangeEnd")]
    pub range_end: Option<String>,
    #[serde(default = "default_sync_interval", alias = "syncIntervalHours")]
    pub sync_interval_hours: f64,
    #[serde(default = "default_notify_on_sync_error", alias = "notifyOnSyncError")]
    pub notify_on_sync_error: bool,
}

#[derive(Deserialize)]
pub struct CredentialsRequest {
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default, alias = "accessToken")]
    pub access_token: Option<String>,
    #[serde(default, alias = "refreshToken")]
    pub refresh_token: Option<String>,
    #[serde(default, alias = "profileId")]
    pub profile_id: Option<String>,
}

#[derive(Deserialize)]
pub struct OneShotExportRequest {
    pub start: String,
    pub end: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default, alias = "accessToken")]
    pub access_token: Option<String>,
    #[serde(default, alias = "refreshToken")]
    pub refresh_token: Option<String>,
}

fn default_sync_interval() -> f64 {
    24.0
}

fn parse_flexible_date(input: &str) -> Option<NaiveDate> {
    let s = input.trim();
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .or_else(|_| NaiveDate::parse_from_str(s, "%d/%m/%Y"))
        .ok()
}

fn sanitize_interval(val: f64, fallback: f64) -> f64 {
    let base = if val.is_finite() { val } else { fallback };
    let safe = if base.is_finite() { base } else { 24.0 };
    safe.clamp(1.0, 168.0)
}

fn validate_optional_date_range(
    start: Option<&str>,
    end: Option<&str>,
) -> Result<(Option<String>, Option<String>), &'static str> {
    let parsed_start = match start.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Some(parse_flexible_date(s).ok_or("Invalid range_start date.")?),
        None => None,
    };
    let parsed_end = match end.map(str::trim).filter(|s| !s.is_empty()) {
        Some(e) => Some(parse_flexible_date(e).ok_or("Invalid range_end date.")?),
        None => None,
    };
    if let (Some(s), Some(e)) = (parsed_start, parsed_end) {
        if s > e {
            return Err("range_start must not be after range_end.");
        }
    }
    Ok((
        parsed_start.map(|d| d.format("%Y-%m-%d").to_string()),
        parsed_end.map(|d| d.format("%Y-%m-%d").to_string()),
    ))
}

async fn require_api_auth(
    state: &AppState,
    headers: &HeaderMap,
    required_scope: &str,
) -> Result<i64, Response> {
    if let Some(auth_hdr) = headers.get(header::AUTHORIZATION) {
        let auth = auth_hdr.to_str().unwrap_or("");
        let Some(secret) = auth.strip_prefix("Bearer ").map(str::trim) else {
            return Err(err_resp(
                StatusCode::UNAUTHORIZED,
                "invalid_token",
                "Provide Authorization: Bearer phk_... header.",
            )
            .into_response());
        };
        if secret.is_empty() {
            return Err(err_resp(
                StatusCode::UNAUTHORIZED,
                "invalid_token",
                "Bearer token is empty.",
            )
            .into_response());
        }
        let hash = hash_api_token(secret);
        let tok = match state.database.get_active_api_token_by_hash(&hash).await {
            Ok(Some(t)) => t,
            Ok(None) => {
                return Err(err_resp(
                    StatusCode::UNAUTHORIZED,
                    "invalid_token",
                    "API token is invalid or has been revoked.",
                )
                .into_response());
            }
            Err(e) => {
                tracing::error!("db error verifying api token: {e}");
                return Err(err_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "Internal server error.",
                )
                .into_response());
            }
        };
        let has_scope = tok
            .scopes
            .split(',')
            .map(str::trim)
            .any(|s| s == required_scope);
        if !has_scope {
            return Err(err_resp(
                StatusCode::FORBIDDEN,
                "insufficient_scope",
                "API token lacks the required scope for this operation.",
            )
            .into_response());
        }
        if let Err(wait) = state.token_limiter.check(&tok.id) {
            let mut resp = err_resp(
                StatusCode::TOO_MANY_REQUESTS,
                "rate_limited",
                "API token rate limit exceeded. Please slow down.",
            )
            .into_response();
            if let Ok(val) = axum::http::HeaderValue::from_str(&wait.to_string()) {
                resp.headers_mut().insert(header::RETRY_AFTER, val);
            }
            return Err(resp);
        }
        let _ = state.database.touch_api_token_last_used(&tok.id).await;
        return Ok(tok.owner_user_id);
    }

    if let Some(uid) =
        crate::auth::resolve_session_cookie_user(&state.sessions, &state.database, headers).await
    {
        if required_scope.ends_with(":write") {
            if let Err(resp) = crate::web::check_same_origin(headers, &state.config) {
                return Err(resp);
            }
        }
        return Ok(uid);
    }

    if state.config.auth_mode.eq_ignore_ascii_case("disabled") {
        let user = state
            .database
            .get_or_create_user("local-workspace", "Phenikaa Student")
            .await
            .map_err(|e| {
                tracing::error!("db error resolving local user: {e}");
                err_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "Internal server error.",
                )
                .into_response()
            })?;
        return Ok(user.id);
    }

    Err(err_resp(
        StatusCode::UNAUTHORIZED,
        "missing_token",
        "Authentication required. Provide Authorization: Bearer phk_... header.",
    )
    .into_response())
}

async fn load_owned_session(
    state: &AppState,
    session_id: &str,
    owner_user_id: i64,
) -> Result<crate::db::Session, Response> {
    match state.database.get_session_by_id(session_id).await {
        Ok(Some(sess)) if sess.owner_user_id == owner_user_id => Ok(sess),
        Ok(Some(_)) | Ok(None) => {
            Err(err_resp(StatusCode::NOT_FOUND, "not_found", "session not found").into_response())
        }
        Err(e) => {
            tracing::error!("db error loading session {session_id}: {e}");
            Err(err_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error.",
            )
            .into_response())
        }
    }
}

async fn resolve_eduone_session(
    email: Option<&str>,
    password: Option<&str>,
    access_token: Option<&str>,
    refresh_token: Option<&str>,
    profile_id: Option<&str>,
) -> Result<EduOneSession, (StatusCode, &'static str, &'static str)> {
    let has_creds = email.is_some_and(|s| !s.trim().is_empty())
        || password.is_some_and(|s| !s.is_empty());
    let has_tokens = access_token.is_some_and(|s| !s.trim().is_empty())
        || refresh_token.is_some_and(|s| !s.trim().is_empty());

    if has_creds == has_tokens {
        return Err((
            StatusCode::BAD_REQUEST,
            "invalid_auth",
            "Provide either email and password, or accessToken.",
        ));
    }

    if has_creds {
        let user = email.map(str::trim).unwrap_or("");
        let pass = password.unwrap_or("");
        if user.is_empty() || pass.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                "invalid_auth",
                "Both email and password are required.",
            ));
        }
        match login_with_credentials(user, pass, None, None).await {
            Ok(session) => Ok(session),
            Err(phenikaa_core::ClientError::SessionExpired) => Err((
                StatusCode::UNAUTHORIZED,
                "auth_expired",
                "EduOne rejected the email or password.",
            )),
            Err(phenikaa_core::ClientError::RateLimited { .. }) => Err((
                StatusCode::TOO_MANY_REQUESTS,
                "upstream_rate_limited",
                "EduOne is temporarily rate-limiting requests; please try again shortly.",
            )),
            Err(_) => Err((
                StatusCode::BAD_GATEWAY,
                "upstream_failed",
                "EduOne sign-in failed.",
            )),
        }
    } else {
        let token = access_token.map(str::trim).unwrap_or("");
        if token.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                "invalid_auth",
                "accessToken is required.",
            ));
        }
        Ok(EduOneSession {
            access_token: token.to_string(),
            refresh_token: refresh_token
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            profile_id: profile_id
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from),
            student_profile_info_ids: Vec::new(),
            extra: Default::default(),
        })
    }
}

pub async fn health_handler() -> impl IntoResponse {
    let payload = serde_json::json!({
        "status": "ok",
        "service": "phenikaa-calendar-server",
        "portal": "student.eduone.edu.vn",
        "version": "1.0.0"
    });
    ok_resp(payload)
}

pub async fn list_sessions_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let owner_id = match require_api_auth(&state, &headers, "sessions:read").await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    match state.database.list_sessions_by_owner(owner_id).await {
        Ok(sessions) => ok_resp(serde_json::json!(sessions)).into_response(),
        Err(e) => {
            tracing::error!("list_sessions db error: {e}");
            err_resp(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "Internal server error.").into_response()
        }
    }
}

pub async fn create_session_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<CreateSessionRequest>,
) -> impl IntoResponse {
    let owner_id = match require_api_auth(&state, &headers, "sessions:write").await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if let Some(requested_owner) = payload.owner_id {
        if requested_owner != owner_id {
            return err_resp(
                StatusCode::FORBIDDEN,
                "forbidden",
                "Cannot create a session for another user.",
            )
            .into_response();
        }
    }
    if !is_safe_session_id(&payload.id) {
        return err_resp(StatusCode::BAD_REQUEST, "invalid_id", "invalid session id").into_response();
    }
    let (range_start, range_end) = match validate_optional_date_range(
        payload.range_start.as_deref(),
        payload.range_end.as_deref(),
    ) {
        Ok(r) => r,
        Err(msg) => return err_resp(StatusCode::BAD_REQUEST, "invalid_range", msg).into_response(),
    };
    let interval = sanitize_interval(payload.sync_interval_hours, state.config.sync_interval_hours);
    match state
        .database
        .create_session_with_options(
            &payload.id,
            owner_id,
            &payload.label,
            range_start.as_deref(),
            range_end.as_deref(),
            interval,
            payload.notify_on_sync_error,
        )
        .await
    {
        Ok(session) => {
            if let Err(err) = crate::google::link_google_grant_to_session(
                &state.database,
                state.sync_engine.vault(),
                owner_id,
                &session.id,
            )
            .await
            {
                tracing::warn!(
                    "failed to auto-link Google Calendar for API session {}: {err}",
                    session.id
                );
            }
            ok_resp(serde_json::json!(session)).into_response()
        }
        Err(crate::db::DbError::OwnerSessionExists) => err_resp(
            StatusCode::CONFLICT,
            "session_exists",
            "user already has an active session",
        )
        .into_response(),
        Err(e) => {
            tracing::error!("create_session db error: {e}");
            err_resp(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "Internal server error.").into_response()
        }
    }
}

pub async fn get_session_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let owner_id = match require_api_auth(&state, &headers, "sessions:read").await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    match load_owned_session(&state, &id, owner_id).await {
        Ok(sess) => ok_resp(serde_json::json!(sess)).into_response(),
        Err(resp) => resp,
    }
}

pub async fn set_credentials_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(payload): Json<CredentialsRequest>,
) -> impl IntoResponse {
    let owner_id = match require_api_auth(&state, &headers, "sessions:write").await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    if let Err(resp) = load_owned_session(&state, &id, owner_id).await {
        return resp;
    }

    let eduone = match resolve_eduone_session(
        payload.email.as_deref(),
        payload.password.as_deref(),
        payload.access_token.as_deref(),
        payload.refresh_token.as_deref(),
        payload.profile_id.as_deref(),
    )
    .await
    {
        Ok(sess) => sess,
        Err((status, code, msg)) => return err_resp(status, code, msg).into_response(),
    };

    let stored = match encode_eduone_credentials(&eduone) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("encode_eduone_credentials error: {e}");
            return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "Internal server error.").into_response();
        }
    };
    let encrypted = state.sync_engine.vault().encrypt(&stored);
    let fp = token_fingerprint(Some(&eduone.access_token)).unwrap_or_default();
    let profile_id = eduone.profile_id.as_deref().unwrap_or("student");

    if let Err(e) = state
        .database
        .update_session_credentials(&id, profile_id, &encrypted, &fp)
        .await
    {
        tracing::error!("update_session_credentials db error: {e}");
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "Internal server error.").into_response();
    }

    let _ = state
        .sync_engine
        .request_sync_with_reason(&id, crate::sync::SyncReason::Login)
        .await;
    ok_resp(serde_json::json!({
        "session_id": id,
        "profile_id": profile_id,
        "status": "active"
    }))
    .into_response()
}

pub async fn one_shot_export_handler(
    State(state): State<AppState>,
    connect_info: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    headers: HeaderMap,
    Json(payload): Json<OneShotExportRequest>,
) -> impl IntoResponse {
    let client_ip = crate::rate_limit::extract_client_ip(
        &headers,
        connect_info.map(|c| c.0 .0.ip()),
        &state.config.trusted_proxies,
    );
    if let Err(retry_after) = state.oneshot_limiter.check(&client_ip) {
        let msg = format!("Too many one-shot export requests; wait {retry_after}s before retrying.");
        let mut resp = err_resp(StatusCode::TOO_MANY_REQUESTS, "rate_limited", &msg).into_response();
        if let Ok(val) = axum::http::HeaderValue::from_str(&retry_after.to_string()) {
            resp.headers_mut().insert(axum::http::header::RETRY_AFTER, val);
        }
        return resp;
    }
    let (Some(start), Some(end)) = (
        parse_flexible_date(&payload.start),
        parse_flexible_date(&payload.end),
    ) else {
        return err_resp(
            StatusCode::BAD_REQUEST,
            "invalid_range",
            "Provide valid start and end dates (YYYY-MM-DD or DD/MM/YYYY).",
        )
        .into_response();
    };
    if start > end {
        return err_resp(
            StatusCode::BAD_REQUEST,
            "invalid_range",
            "Start date must not be after end date.",
        )
        .into_response();
    }

    let mut eduone = match resolve_eduone_session(
        payload.email.as_deref(),
        payload.password.as_deref(),
        payload.access_token.as_deref(),
        payload.refresh_token.as_deref(),
        None,
    )
    .await
    {
        Ok(sess) => sess,
        Err((status, code, msg)) => return err_resp(status, code, msg).into_response(),
    };

    match fetch_calendar(&mut eduone, start, end, None, None).await {
        Ok((events, _)) => {
            let classes = events.iter().filter(|e| !e.is_exam()).count();
            let exams = events.iter().filter(|e| e.is_exam()).count();
            ok_resp(serde_json::json!({
                "summary": {
                    "events": events.len(),
                    "classes": classes,
                    "exams": exams,
                },
                "events": events
            }))
            .into_response()
        }
        Err(phenikaa_core::ClientError::SessionExpired) => err_resp(
            StatusCode::UNAUTHORIZED,
            "auth_expired",
            "EduOne authentication expired; refresh your credentials.",
        )
        .into_response(),
        Err(phenikaa_core::ClientError::RateLimited {
            retry_after_secs, ..
        }) => {
            let mut resp = err_resp(
                StatusCode::TOO_MANY_REQUESTS,
                "upstream_rate_limited",
                "EduOne is temporarily rate-limiting requests; please try again shortly.",
            )
            .into_response();
            if let Some(secs) = retry_after_secs {
                if let Ok(val) = axum::http::HeaderValue::from_str(&secs.to_string()) {
                    resp.headers_mut().insert(axum::http::header::RETRY_AFTER, val);
                }
            }
            resp
        }
        Err(e) => {
            tracing::error!("one_shot_export upstream error: {e}");
            err_resp(
                StatusCode::BAD_GATEWAY,
                "export_failed",
                "Failed to fetch calendar from EduOne.",
            )
            .into_response()
        }
    }
}

pub async fn trigger_sync_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let owner_id = match require_api_auth(&state, &headers, "sync:write").await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    let sess = match load_owned_session(&state, &id, owner_id).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    match state.sync_engine.request_sync(&sess.id).await {
        crate::sync::EnqueueOutcome::Queued { position } => ok_resp(serde_json::json!({
            "message": "sync queued",
            "session_id": sess.id,
            "queue_status": "queued",
            "position": position
        }))
        .into_response(),
        crate::sync::EnqueueOutcome::AlreadyQueued { position } => ok_resp(serde_json::json!({
            "message": "sync already queued",
            "session_id": sess.id,
            "queue_status": "already_queued",
            "position": position
        }))
        .into_response(),
        crate::sync::EnqueueOutcome::AlreadyRunning => ok_resp(serde_json::json!({
            "message": "sync already running",
            "session_id": sess.id,
            "queue_status": "already_running"
        }))
        .into_response(),
        crate::sync::EnqueueOutcome::Cooldown { retry_after_secs } => {
            let msg = format!(
                "Session was synced recently; wait {retry_after_secs}s before requesting another refresh."
            );
            let mut resp = err_resp(
                StatusCode::TOO_MANY_REQUESTS,
                "sync_cooldown",
                &msg,
            )
            .into_response();
            if let Ok(val) = axum::http::HeaderValue::from_str(&retry_after_secs.to_string()) {
                resp.headers_mut().insert(axum::http::header::RETRY_AFTER, val);
            }
            resp
        }
        crate::sync::EnqueueOutcome::QueueFull => err_resp(
            StatusCode::SERVICE_UNAVAILABLE,
            "sync_queue_full",
            "Sync queue is full; try again shortly.",
        )
        .into_response(),
    }
}

pub async fn get_sync_runs_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let owner_id = match require_api_auth(&state, &headers, "sessions:read").await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    if let Err(resp) = load_owned_session(&state, &id, owner_id).await {
        return resp;
    }
    match state.database.get_sync_runs(&id, 20).await {
        Ok(runs) => ok_resp(serde_json::json!(runs)).into_response(),
        Err(e) => {
            tracing::error!("get_sync_runs db error: {e}");
            err_resp(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "Internal server error.").into_response()
        }
    }
}

#[derive(Deserialize)]
pub struct GoogleAuthUrlQuery {
    pub session_id: String,
}

#[derive(Deserialize)]
pub struct GoogleCallbackQuery {
    pub code: String,
    pub state: String,
}

pub async fn google_auth_url_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    axum::extract::Query(query): axum::extract::Query<GoogleAuthUrlQuery>,
) -> impl IntoResponse {
    let owner_id = match require_api_auth(&state, &headers, "sessions:write").await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    let sess = match load_owned_session(&state, &query.session_id, owner_id).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    match &state.google_service {
        Some(gsync) => {
            let oauth_state = format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            );
            let expires_at = (Utc::now() + Duration::minutes(10)).to_rfc3339();
            if let Err(e) = state
                .database
                .create_oauth_state(&oauth_state, &sess.id, owner_id, &expires_at)
                .await
            {
                tracing::error!("create_oauth_state db error: {e}");
                return err_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "Internal server error.",
                )
                .into_response();
            }
            let url = crate::google::authorization_url(&gsync.config, &oauth_state);
            ok_resp(serde_json::json!({ "url": url })).into_response()
        }
        None => err_resp(
            StatusCode::BAD_REQUEST,
            "not_configured",
            "Google OAuth is not configured on this server",
        )
        .into_response(),
    }
}

pub async fn google_callback_handler(
    State(state): State<AppState>,
    axum::extract::Query(query): axum::extract::Query<GoogleCallbackQuery>,
) -> impl IntoResponse {
    let Some(gsync) = &state.google_service else {
        return err_resp(
            StatusCode::BAD_REQUEST,
            "not_configured",
            "Google OAuth is not configured on this server",
        )
        .into_response();
    };
    let (session_id, _owner_id) = match state.database.consume_oauth_state(&query.state).await {
        Ok(Some(pair)) => pair,
        Ok(None) => {
            return err_resp(
                StatusCode::BAD_REQUEST,
                "invalid_state",
                "Invalid or expired OAuth state parameter.",
            )
            .into_response();
        }
        Err(e) => {
            tracing::error!("consume_oauth_state db error: {e}");
            return err_resp(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error.",
            )
            .into_response();
        }
    };
    match gsync.exchange_code(&session_id, &query.code).await {
        Ok(_) => {
            let _ = state
                .sync_engine
                .request_sync_with_reason(&session_id, crate::sync::SyncReason::OAuthCallback)
                .await;
            ok_resp(serde_json::json!({
                "message": "Google Calendar connected successfully",
                "session_id": session_id
            }))
            .into_response()
        }
        Err(e) => {
            tracing::error!("google oauth exchange failed: {e}");
            err_resp(
                StatusCode::BAD_GATEWAY,
                "oauth_exchange_failed",
                "Google OAuth token exchange failed.",
            )
            .into_response()
        }
    }
}

#[derive(Deserialize)]
pub struct GoogleDisconnectRequest {
    pub session_id: String,
}

pub async fn google_disconnect_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<GoogleDisconnectRequest>,
) -> impl IntoResponse {
    let owner_id = match require_api_auth(&state, &headers, "sessions:write").await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    let sid = payload.session_id.trim();
    if sid.is_empty() {
        return err_resp(StatusCode::BAD_REQUEST, "invalid_id", "session_id is required").into_response();
    }
    if let Err(resp) = load_owned_session(&state, sid, owner_id).await {
        return resp;
    }
    let res = if let Some(ref gsync) = state.google_service {
        gsync
            .revoke_and_disconnect(sid)
            .await
            .map_err(|e| e.to_string())
    } else {
        state
            .database
            .delete_google_connection(sid)
            .await
            .map_err(|e| e.to_string())
    };
    match res {
        Ok(()) => {
            if let Err(err) = state.database.set_google_user_sync(owner_id, false).await {
                tracing::error!("failed to disable google_user_sync for user {owner_id}: {err}");
                return err_resp(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "Internal server error.",
                )
                .into_response();
            }
            ok_resp(serde_json::json!({
                "disconnected": true,
                "session_id": sid
            }))
            .into_response()
        }
        Err(e) => {
            tracing::error!("google_disconnect error: {e}");
            err_resp(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "Internal server error.").into_response()
        }
    }
}

pub async fn status_handler(State(state): State<AppState>) -> impl IntoResponse {
    ok_resp(serde_json::json!({
        "status": "ok",
        "service": "phenikaa-calendar-server",
        "portal": "student.eduone.edu.vn",
        "auth_mode": state.config.auth_mode,
        "google_oauth_configured": state.config.google_oauth_configured(),
    }))
}

#[derive(Deserialize)]
pub struct PatchSessionRequest {
    #[serde(default, alias = "rangeStart")]
    pub range_start: Option<String>,
    #[serde(default, alias = "rangeEnd")]
    pub range_end: Option<String>,
    #[serde(default, alias = "syncIntervalHours")]
    pub sync_interval_hours: Option<f64>,
    #[serde(default, alias = "notifyOnSyncError")]
    pub notify_on_sync_error: Option<bool>,
}

pub async fn patch_session_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(payload): Json<PatchSessionRequest>,
) -> impl IntoResponse {
    let owner_id = match require_api_auth(&state, &headers, "sessions:write").await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    let existing = match load_owned_session(&state, &id, owner_id).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };
    let start_raw = payload.range_start.or(existing.range_start);
    let end_raw = payload.range_end.or(existing.range_end);
    let (start, end) = match validate_optional_date_range(start_raw.as_deref(), end_raw.as_deref()) {
        Ok(r) => r,
        Err(msg) => return err_resp(StatusCode::BAD_REQUEST, "invalid_range", msg).into_response(),
    };
    let interval = sanitize_interval(
        payload
            .sync_interval_hours
            .or(existing.sync_interval_hours)
            .unwrap_or(state.config.sync_interval_hours),
        state.config.sync_interval_hours,
    );
    let notify_on_sync_error = payload
        .notify_on_sync_error
        .unwrap_or(existing.notify_on_sync_error);
    if let Err(e) = state
        .database
        .update_session_settings(&id, start.as_deref(), end.as_deref(), interval, notify_on_sync_error)
        .await
    {
        tracing::error!("patch_session db error: {e}");
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "Internal server error.").into_response();
    }
    if existing.notify_on_sync_error && !notify_on_sync_error {
        state.sync_engine.clear_sync_error_notification(&id).await;
    }
    match state.database.get_session_by_id(&id).await {
        Ok(Some(updated)) => ok_resp(serde_json::json!(updated)).into_response(),
        Ok(None) => err_resp(StatusCode::NOT_FOUND, "not_found", "session not found").into_response(),
        Err(e) => {
            tracing::error!("patch_session reload db error: {e}");
            err_resp(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "Internal server error.").into_response()
        }
    }
}

fn is_safe_session_id(id: &str) -> bool {
    !id.is_empty() && !id.contains('/') && !id.contains('\\') && !id.contains("..")
}

pub async fn delete_session_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let owner_id = match require_api_auth(&state, &headers, "sessions:write").await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    if !is_safe_session_id(&id) {
        return err_resp(StatusCode::BAD_REQUEST, "invalid_id", "invalid session id").into_response();
    }
    if let Err(resp) = load_owned_session(&state, &id, owner_id).await {
        return resp;
    }
    match state.database.delete_session(&id).await {
        Ok(true) => {
            let export_dir = state.config.exports_dir().join(&id);
            if export_dir.exists() {
                let _ = tokio::fs::remove_dir_all(&export_dir).await;
            }
            let profile_dir = state.config.state_dir.join("browser-profiles").join(&id);
            if profile_dir.exists() {
                let _ = tokio::fs::remove_dir_all(&profile_dir).await;
            }
            ok_resp(serde_json::json!({ "deleted": true, "id": id })).into_response()
        }
        Ok(false) => err_resp(StatusCode::NOT_FOUND, "not_found", "session not found").into_response(),
        Err(e) => {
            tracing::error!("delete_session db error: {e}");
            err_resp(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "Internal server error.").into_response()
        }
    }
}

pub async fn get_session_events_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let owner_id = match require_api_auth(&state, &headers, "events:read").await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    if !is_safe_session_id(&id) {
        return err_resp(StatusCode::BAD_REQUEST, "invalid_id", "invalid session id").into_response();
    }
    if let Err(resp) = load_owned_session(&state, &id, owner_id).await {
        return resp;
    }
    let path = state.config.exports_dir().join(&id).join("calendar.json");
    if !path.is_file() {
        return ok_resp(serde_json::json!({ "session_id": id, "events": [] })).into_response();
    }
    match tokio::fs::read_to_string(&path).await {
        Ok(raw) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(val) => ok_resp(serde_json::json!({ "session_id": id, "events": val })).into_response(),
            Err(_) => ok_resp(serde_json::json!({ "session_id": id, "events": [] })).into_response(),
        },
        Err(_) => ok_resp(serde_json::json!({ "session_id": id, "events": [] })).into_response(),
    }
}

pub async fn get_session_exports_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let owner_id = match require_api_auth(&state, &headers, "events:read").await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    if !is_safe_session_id(&id) {
        return err_resp(StatusCode::BAD_REQUEST, "invalid_id", "invalid session id").into_response();
    }
    if let Err(resp) = load_owned_session(&state, &id, owner_id).await {
        return resp;
    }
    let dir = state.config.exports_dir().join(&id);
    let mut files = Vec::new();
    for name in ["calendar.ics", "calendar.xlsx", "calendar.json"] {
        if dir.join(name).is_file() {
            files.push(serde_json::json!({
                "filename": name,
                "url": format!("/exports/{id}/{name}"),
            }));
        }
    }
    ok_resp(serde_json::json!({ "session_id": id, "exports": files })).into_response()
}

pub async fn download_session_export_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, filename)): Path<(String, String)>,
) -> impl IntoResponse {
    let owner_id = match require_api_auth(&state, &headers, "events:read").await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    if !is_safe_session_id(&id) {
        return err_resp(StatusCode::BAD_REQUEST, "invalid_id", "invalid session id").into_response();
    }
    let content_type = match filename.as_str() {
        "calendar.ics" => "text/calendar; charset=utf-8",
        "calendar.xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "calendar.json" => "application/json; charset=utf-8",
        _ => {
            return err_resp(
                StatusCode::BAD_REQUEST,
                "invalid_filename",
                "Allowed filenames: calendar.ics, calendar.xlsx, calendar.json.",
            )
            .into_response();
        }
    };
    if let Err(resp) = load_owned_session(&state, &id, owner_id).await {
        return resp;
    }
    let file_path = state.config.exports_dir().join(&id).join(&filename);
    match tokio::fs::read(&file_path).await {
        Ok(bytes) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type)
            .header(
                header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{filename}\""),
            )
            .header(header::CACHE_CONTROL, "no-store")
            .body(axum::body::Body::from(bytes))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        Err(_) => err_resp(StatusCode::NOT_FOUND, "not_found", "Export file not found.").into_response(),
    }
}

fn hash_api_token(secret: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(secret.as_bytes());
    hex::encode(hasher.finalize())
}

fn token_summary(t: &ApiToken) -> serde_json::Value {
    let scopes: Vec<&str> = t
        .scopes
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    serde_json::json!({
        "id": t.id,
        "name": t.name,
        "token_prefix": t.token_prefix,
        "scopes": scopes,
        "created_at": t.created_at,
        "last_used_at": t.last_used_at,
        "revoked_at": t.revoked_at,
    })
}

#[derive(Deserialize)]
pub struct CreateApiTokenRequest {
    pub name: String,
    #[serde(default)]
    pub scopes: Vec<String>,
}

pub async fn list_tokens_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let owner_id = match require_api_auth(&state, &headers, "tokens:read").await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    match state.database.list_api_tokens(owner_id).await {
        Ok(tokens) => {
            let items: Vec<serde_json::Value> = tokens.iter().map(token_summary).collect();
            ok_resp(serde_json::json!(items)).into_response()
        }
        Err(e) => {
            tracing::error!("list_tokens db error: {e}");
            err_resp(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "Internal server error.").into_response()
        }
    }
}

pub async fn create_token_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(payload): Json<CreateApiTokenRequest>,
) -> impl IntoResponse {
    let owner_id = match require_api_auth(&state, &headers, "tokens:write").await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    let name = payload.name.trim();
    if name.is_empty() || name.len() > 100 {
        return err_resp(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            "Token name must be between 1 and 100 characters.",
        )
        .into_response();
    }
    if payload.scopes.is_empty() {
        return err_resp(
            StatusCode::BAD_REQUEST,
            "invalid_scopes",
            "Select at least one scope.",
        )
        .into_response();
    }
    let mut clean_scopes = Vec::new();
    for s in &payload.scopes {
        let trimmed = s.trim();
        if !ALLOWED_SCOPES.contains(&trimmed) {
            return err_resp(
                StatusCode::BAD_REQUEST,
                "invalid_scopes",
                &format!("Unsupported scope: {trimmed}"),
            )
            .into_response();
        }
        if !clean_scopes.contains(&trimmed.to_string()) {
            clean_scopes.push(trimmed.to_string());
        }
    }

    let id = uuid::Uuid::new_v4().to_string();
    let secret = format!(
        "phk_{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let prefix = secret[..12].to_string();
    let hash = hash_api_token(&secret);
    let scopes_csv = clean_scopes.join(",");

    match state
        .database
        .create_api_token(&id, owner_id, &hash, &prefix, name, &scopes_csv)
        .await
    {
        Ok(tok) => {
            let mut body = token_summary(&tok);
            if let Some(obj) = body.as_object_mut() {
                obj.insert("token".to_string(), serde_json::json!(secret));
            }
            (
                StatusCode::CREATED,
                Json(ApiResponse {
                    ok: true,
                    data: Some(body),
                    error: None,
                }),
            )
                .into_response()
        }
        Err(e) => {
            tracing::error!("create_token db error: {e}");
            err_resp(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "Internal server error.").into_response()
        }
    }
}

pub async fn revoke_token_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let owner_id = match require_api_auth(&state, &headers, "tokens:write").await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    match state.database.revoke_api_token_for_owner(&id, owner_id).await {
        Ok(true) => ok_resp(serde_json::json!({ "revoked": true, "id": id })).into_response(),
        Ok(false) => err_resp(StatusCode::NOT_FOUND, "not_found", "API token not found or already revoked").into_response(),
        Err(e) => {
            tracing::error!("revoke_token db error: {e}");
            err_resp(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", "Internal server error.").into_response()
        }
    }
}

pub async fn me_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let Some(secret) = auth.strip_prefix("Bearer ").map(str::trim) else {
        return err_resp(
            StatusCode::UNAUTHORIZED,
            "missing_token",
            "Provide Authorization: Bearer phk_... header.",
        )
        .into_response();
    };
    if secret.is_empty() {
        return err_resp(StatusCode::UNAUTHORIZED, "invalid_token", "Bearer token is empty.").into_response();
    }
    let hash = hash_api_token(secret);
    match state.database.get_active_api_token_by_hash(&hash).await {
        Ok(Some(tok)) => {
            let _ = state.database.touch_api_token_last_used(&tok.id).await;
            ok_resp(token_summary(&tok)).into_response()
        }
        Ok(None) => err_resp(
            StatusCode::UNAUTHORIZED,
            "invalid_token",
            "API token is invalid or has been revoked.",
        )
        .into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db_error", &e.to_string()).into_response(),
    }
}

pub async fn openapi_handler() -> impl IntoResponse {
    Json(serde_json::json!({
        "openapi": "3.0.3",
        "info": {
            "title": "Phenikaa Calendar API",
            "version": "1.0.0"
        },
        "paths": {
            "/api/v1/health": {"get": {"summary": "Health check"}},
            "/api/v1/status": {"get": {"summary": "Service status"}},
            "/api/v1/me": {"get": {"summary": "Current user and token scopes"}},
            "/api/v1/tokens": {
                "get": {"summary": "List API tokens"},
                "post": {"summary": "Create API token"}
            },
            "/api/v1/tokens/{id}": {"delete": {"summary": "Revoke API token"}},
            "/api/v1/tokens/{id}/revoke": {"post": {"summary": "Revoke API token"}},
            "/api/v1/sessions": {
                "get": {"summary": "List sessions"},
                "post": {"summary": "Create session"}
            },
            "/api/v1/sessions/{id}": {
                "get": {"summary": "Get session"},
                "patch": {"summary": "Update session"},
                "delete": {"summary": "Delete session"}
            },
            "/api/v1/sessions/{id}/credentials": {"post": {"summary": "Set EduOne credentials"}},
            "/api/v1/sessions/{id}/events": {"get": {"summary": "Get session events"}},
            "/api/v1/sessions/{id}/exports": {"get": {"summary": "List session exports"}},
            "/api/v1/sessions/{id}/exports/{filename}": {"get": {"summary": "Download session export"}},
            "/api/v1/sessions/{id}/sync": {"post": {"summary": "Trigger sync"}},
            "/api/v1/sessions/{id}/sync_runs": {"get": {"summary": "List sync runs"}},
            "/api/v1/export/one-shot": {"post": {"summary": "One-shot export"}}
        }
    }))
}

pub fn api_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .route("/status", get(status_handler))
        .route("/openapi.json", get(openapi_handler))
        .route("/me", get(me_handler))
        .route("/tokens", get(list_tokens_handler).post(create_token_handler))
        .route("/tokens/{id}", delete(revoke_token_handler))
        .route("/tokens/{id}/revoke", post(revoke_token_handler))
        .route("/export/one-shot", post(one_shot_export_handler))
        .route("/sessions", get(list_sessions_handler).post(create_session_handler))
        .route(
            "/sessions/{id}",
            get(get_session_handler)
                .patch(patch_session_handler)
                .delete(delete_session_handler),
        )
        .route("/sessions/{id}/credentials", post(set_credentials_handler))
        .route("/sessions/{id}/sync", post(trigger_sync_handler))
        .route("/sessions/{id}/sync_runs", get(get_sync_runs_handler))
        .route("/sessions/{id}/events", get(get_session_events_handler))
        .route("/sessions/{id}/exports", get(get_session_exports_handler))
        .route(
            "/sessions/{id}/exports/{filename}",
            get(download_session_export_handler),
        )
        .route("/google/auth_url", get(google_auth_url_handler))
        .route("/google/callback", get(google_callback_handler))
        .route("/google/disconnect", post(google_disconnect_handler))
        .with_state(state)
}
