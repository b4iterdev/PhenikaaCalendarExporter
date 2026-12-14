use crate::config::ServerConfig;
use crate::db::Database;
use crate::sync::SyncEngine;
use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct RateLimiter {
    limit: usize,
    window: Duration,
    buckets: Arc<Mutex<HashMap<String, VecDeque<Instant>>>>,
}

impl RateLimiter {
    pub fn new(limit: usize, window_secs: u64) -> Self {
        Self {
            limit,
            window: Duration::from_secs(window_secs),
            buckets: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn check(&self, key: &str) -> Result<(), u64> {
        let now = Instant::now();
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
    pub sessions: crate::session::SignedSessions,
    pub rate_limiter: RateLimiter,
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

#[derive(Deserialize)]
pub struct CreateSessionRequest {
    pub id: String,
    pub owner_id: i64,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub range_start: Option<String>,
    #[serde(default)]
    pub range_end: Option<String>,
    #[serde(default = "default_sync_interval")]
    pub sync_interval_hours: f64,
}

fn default_sync_interval() -> f64 {
    24.0
}

pub async fn health_handler() -> impl IntoResponse {
    let payload = serde_json::json!({
        "status": "ok",
        "service": "phenikaa-calendar-server",
        "version": "1.0.0"
    });
    ok_resp(payload)
}

pub async fn list_sessions_handler(State(state): State<AppState>) -> impl IntoResponse {
    match state.database.list_due_sessions().await {
        Ok(sessions) => ok_resp(serde_json::json!(sessions)).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db_error", &e.to_string()).into_response(),
    }
}

pub async fn create_session_handler(
    State(state): State<AppState>,
    Json(payload): Json<CreateSessionRequest>,
) -> impl IntoResponse {
    if payload.id.is_empty()
        || payload.id.contains('/')
        || payload.id.contains('\\')
        || payload.id.contains("..")
    {
        return err_resp(StatusCode::BAD_REQUEST, "invalid_id", "invalid session id").into_response();
    }
    match state
        .database
        .create_session(
            &payload.id,
            payload.owner_id,
            &payload.label,
            payload.range_start.as_deref(),
            payload.range_end.as_deref(),
            payload.sync_interval_hours,
        )
        .await
    {
        Ok(session) => ok_resp(serde_json::json!(session)).into_response(),
        Err(crate::db::DbError::OwnerSessionExists) => err_resp(
            StatusCode::CONFLICT,
            "session_exists",
            "user already has an active session",
        )
        .into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db_error", &e.to_string()).into_response(),
    }
}

pub async fn get_session_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.database.get_session_by_id(&id).await {
        Ok(Some(sess)) => ok_resp(serde_json::json!(sess)).into_response(),
        Ok(None) => err_resp(StatusCode::NOT_FOUND, "not_found", "session not found").into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db_error", &e.to_string()).into_response(),
    }
}

pub async fn trigger_sync_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.database.get_session_by_id(&id).await {
        Ok(Some(sess)) => {
            state.sync_engine.request_sync(&sess.id).await;
            ok_resp(serde_json::json!({
                "message": "sync requested",
                "session_id": sess.id
            }))
            .into_response()
        }
        Ok(None) => err_resp(StatusCode::NOT_FOUND, "not_found", "session not found").into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db_error", &e.to_string()).into_response(),
    }
}

pub async fn get_sync_runs_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> impl IntoResponse {
    match state.database.get_sync_runs(&id, 20).await {
        Ok(runs) => ok_resp(serde_json::json!(runs)).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db_error", &e.to_string()).into_response(),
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
    axum::extract::Query(query): axum::extract::Query<GoogleAuthUrlQuery>,
) -> impl IntoResponse {
    match &state.google_service {
        Some(gsync) => {
            let url = crate::google::authorization_url(&gsync.config, &query.session_id);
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
    headers: axum::http::HeaderMap,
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
    if let Some(cookie) = headers
        .get(axum::http::header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| {
            raw.split(';').find_map(|part| {
                let part = part.trim();
                part.strip_prefix("phenikaa_google_oauth=")
                    .map(|v| v.to_string())
            })
        })
    {
        if let Some(tx) = state.sessions.verify(&cookie) {
            if tx.get("purpose").and_then(|v| v.as_str()) == Some("google_calendar") {
                let expected = tx.get("state").and_then(|v| v.as_str()).unwrap_or("");
                let session_id = tx.get("session_id").and_then(|v| v.as_str()).unwrap_or("");
                if expected == query.state && !query.code.is_empty() && !session_id.is_empty() {
                    if gsync.exchange_code(session_id, &query.code).await.is_ok() {
                        state.sync_engine.request_sync(session_id).await;
                    }
                    let mut res = axum::response::Redirect::to("/dashboard").into_response();
                    res.headers_mut().insert(
                        axum::http::header::SET_COOKIE,
                        axum::http::HeaderValue::from_static(
                            "phenikaa_google_oauth=; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=0",
                        ),
                    );
                    return res;
                }
            }
        }
    }
    match gsync.exchange_code(&query.state, &query.code).await {
        Ok(_) => {
            state.sync_engine.request_sync(&query.state).await;
            ok_resp(serde_json::json!({
                "message": "Google Calendar connected successfully",
                "session_id": query.state
            }))
            .into_response()
        }
        Err(e) => err_resp(
            StatusCode::INTERNAL_SERVER_ERROR,
            "oauth_exchange_failed",
            &e.to_string(),
        )
        .into_response(),
    }
}

const ALLOWED_SCOPES: &[&str] = &[
    "me:read",
    "tokens:read",
    "tokens:write",
    "sessions:read",
    "sessions:write",
    "events:read",
    "sync:write",
];

pub struct Bearer {
    pub token_id: String,
    pub owner_user_id: i64,
    pub scopes: Vec<String>,
    pub name: String,
}

pub async fn authenticate_bearer(state: &AppState, headers: &axum::http::HeaderMap) -> Option<Bearer> {
    let raw = headers.get(axum::http::header::AUTHORIZATION)?.to_str().ok()?;
    let token = raw.strip_prefix("Bearer ")?.trim();
    if token.is_empty() || token.chars().any(char::is_whitespace) || token.len() < 12 {
        return None;
    }
    use sha2::{Digest, Sha256};
    let hash = format!("{:x}", Sha256::digest(token.as_bytes()));
    let prefix = &token[..12];
    let candidates = state.database.api_token_candidates(prefix).await.ok()?;
    for (id, stored, owner, scopes, name) in candidates {
        if stored.len() == hash.len()
            && stored.bytes().zip(hash.bytes()).fold(0u8, |a, (x, y)| a | (x ^ y)) == 0
        {
            let _ = state.database.mark_api_token_used(&id).await;
            return Some(Bearer {
                token_id: id,
                owner_user_id: owner,
                scopes: scopes.split_whitespace().map(|s| s.to_string()).collect(),
                name,
            });
        }
    }
    None
}

pub async fn require_bearer(
    state: &AppState,
    headers: &HeaderMap,
    scope: &str,
) -> Result<Bearer, axum::response::Response> {
    let Some(bearer) = authenticate_bearer(state, headers).await else {
        return Err(err_resp(StatusCode::UNAUTHORIZED, "invalid_auth", "A valid Bearer API token is required.").into_response());
    };
    if let Err(retry_after) = state.rate_limiter.check(&bearer.token_id) {
        let mut resp = err_resp(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "Rate limit exceeded. Retry later.",
        )
        .into_response();
        if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, val);
        }
        return Err(resp);
    }
    if !bearer.scopes.iter().any(|s| s == scope) {
        return Err(err_resp(
            StatusCode::FORBIDDEN,
            "insufficient_scope",
            &format!("The token requires the {scope} scope."),
        )
        .into_response());
    }
    Ok(bearer)
}

pub async fn me_handler(State(state): State<AppState>, headers: axum::http::HeaderMap) -> impl IntoResponse {
    let bearer = match require_bearer(&state, &headers, "me:read").await {
        Ok(b) => b,
        Err(resp) => return resp.into_response(),
    };
    let user = match state.database.find_user_by_id(bearer.owner_user_id).await {
        Ok(Some(user)) => user,
        _ => {
            return err_resp(StatusCode::UNAUTHORIZED, "invalid_auth", "The token owner no longer exists.")
                .into_response()
        }
    };
    ok_resp(serde_json::json!({
        "user": {"id": user.id, "display_name": user.display_name},
        "token": {"id": bearer.token_id, "name": bearer.name},
        "scopes": bearer.scopes,
    }))
    .into_response()
}

pub async fn list_tokens_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
) -> impl IntoResponse {
    let bearer = match require_bearer(&state, &headers, "tokens:read").await {
        Ok(b) => b,
        Err(resp) => return resp.into_response(),
    };
    match state.database.list_api_tokens(bearer.owner_user_id).await {
        Ok(tokens) => ok_resp(serde_json::json!({"tokens": tokens})).into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db_error", &e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
pub struct CreateTokenRequest {
    #[serde(default)]
    name: String,
    #[serde(default)]
    scopes: Vec<String>,
}

pub async fn create_token_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Json(body): Json<CreateTokenRequest>,
) -> impl IntoResponse {
    let cookie = headers
        .get(axum::http::header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| {
            raw.split(';').find_map(|part| {
                part.trim()
                    .strip_prefix("phenikaa_session=")
                    .map(|v| v.to_string())
            })
        });
    let Some(cookie) = cookie else {
        return err_resp(StatusCode::UNAUTHORIZED, "invalid_auth", "Sign in with the application session to create a token.").into_response();
    };
    let Some(claims) = state.sessions.verify(&cookie) else {
        return err_resp(StatusCode::UNAUTHORIZED, "invalid_auth", "A valid application session is required.").into_response();
    };
    let csrf = headers
        .get("x-csrf-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if csrf.is_empty() || csrf != claims.get("csrf").and_then(|v| v.as_str()).unwrap_or("missing") {
        return err_resp(StatusCode::FORBIDDEN, "invalid_csrf", "A valid X-CSRF-Token header is required.").into_response();
    }
    if body.name.len() > 100 {
        return err_resp(StatusCode::BAD_REQUEST, "invalid_request", "Token name must be at most 100 characters.").into_response();
    }
    let requested = if body.scopes.is_empty() { vec!["me:read".into()] } else { body.scopes };
    if requested.iter().any(|s| !ALLOWED_SCOPES.contains(&s.as_str())) {
        return err_resp(StatusCode::BAD_REQUEST, "invalid_scope", "One or more requested scopes are not supported.").into_response();
    }
    let mut scopes = requested;
    scopes.sort();
    scopes.dedup();
    let sub = claims.get("sub").and_then(|v| v.as_str()).unwrap_or("");
    let Some(user) = state.database.find_user(sub).await.ok().flatten() else {
        return err_resp(StatusCode::UNAUTHORIZED, "invalid_auth", "A valid application session is required.").into_response();
    };
    let secret = format!("phk_{}", crate::session::random_token(32));
    let token_id = crate::session::random_token(12);
    use sha2::{Digest, Sha256};
    let hash = format!("{:x}", Sha256::digest(secret.as_bytes()));
    let scope_str = scopes.join(" ");
    if let Err(e) = state
        .database
        .create_api_token(&token_id, user.id, &hash, &secret[..12], &body.name, &scope_str)
        .await
    {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", &e.to_string()).into_response();
    }
    (
        StatusCode::CREATED,
        Json(ApiResponse {
            ok: true,
            data: Some(serde_json::json!({
                "id": token_id,
                "name": body.name,
                "token": secret,
                "scopes": scopes,
            })),
            error: None,
        }),
    )
        .into_response()
}

pub async fn revoke_token_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(token_id): Path<String>,
) -> impl IntoResponse {
    let bearer = match require_bearer(&state, &headers, "tokens:write").await {
        Ok(b) => b,
        Err(resp) => return resp.into_response(),
    };
    match state.database.revoke_api_token(bearer.owner_user_id, &token_id).await {
        Ok(true) => ok_resp(serde_json::json!({"revoked": true})).into_response(),
        Ok(false) => err_resp(StatusCode::NOT_FOUND, "not_found", "API token not found.").into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db_error", &e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
pub struct PatchSessionRequest {
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    range_start: Option<String>,
    #[serde(default)]
    range_end: Option<String>,
    #[serde(default)]
    sync_interval_hours: Option<f64>,
}

pub async fn patch_session_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<PatchSessionRequest>,
) -> impl IntoResponse {
    let bearer = match require_bearer(&state, &headers, "sessions:write").await {
        Ok(b) => b,
        Err(resp) => return resp.into_response(),
    };
    match state
        .database
        .update_session_range(
            &id,
            bearer.owner_user_id,
            body.range_start.as_deref(),
            body.range_end.as_deref(),
            body.sync_interval_hours,
            body.label.as_deref(),
        )
        .await
    {
        Ok(true) => match state.database.get_session_by_id(&id).await {
            Ok(Some(session)) => ok_resp(serde_json::json!(session)).into_response(),
            _ => err_resp(StatusCode::NOT_FOUND, "not_found", "session not found").into_response(),
        },
        Ok(false) => err_resp(StatusCode::NOT_FOUND, "not_found", "session not found").into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db_error", &e.to_string()).into_response(),
    }
}

pub async fn delete_session_handler(
    State(state): State<AppState>,
    headers: axum::http::HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let bearer = match require_bearer(&state, &headers, "sessions:write").await {
        Ok(b) => b,
        Err(resp) => return resp.into_response(),
    };
    match state.database.delete_session(&id, bearer.owner_user_id).await {
        Ok(true) => ok_resp(serde_json::json!({"deleted": true})).into_response(),
        Ok(false) => err_resp(StatusCode::NOT_FOUND, "not_found", "session not found").into_response(),
        Err(e) => err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db_error", &e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
pub struct OneShotRequest {
    user_id: String,
    token_jwt: String,
    #[serde(default)]
    start: Option<String>,
    #[serde(default)]
    end: Option<String>,
}

pub async fn one_shot_handler(Json(body): Json<OneShotRequest>) -> impl IntoResponse {
    if body.user_id.is_empty() || body.token_jwt.is_empty() {
        return err_resp(StatusCode::BAD_REQUEST, "invalid_request", "user_id and token_jwt are required").into_response();
    }
    let (default_start, default_end) = crate::config::academic_year_range(None);
    let start = body
        .start
        .as_deref()
        .and_then(|s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        .unwrap_or(default_start);
    let end = body
        .end
        .as_deref()
        .and_then(|s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok())
        .unwrap_or(default_end);
    let session = phenikaa_core::crypto::BootstrapSession {
        user_id: body.user_id,
        token_jwt: body.token_jwt,
        root_path: None,
        extra: std::collections::HashMap::new(),
    };
    let dir = std::env::temp_dir().join(format!("phenikaa-oneshot-{}", uuid::Uuid::new_v4()));
    let result = phenikaa_core::client::export_calendar_files(
        &session,
        start,
        end,
        &dir,
        "calendar",
        "Phenikaa",
        None,
    )
    .await;
    let response = match result {
        Ok(summary) => {
            let json_path = dir.join("calendar.json");
            let ics_path = dir.join("calendar.ics");
            let events: serde_json::Value = std::fs::read_to_string(&json_path)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or(serde_json::json!([]));
            let ics = std::fs::read_to_string(&ics_path).unwrap_or_default();
            ok_resp(serde_json::json!({
                "summary": {"total": summary.events, "classes": summary.classes, "exams": summary.exams},
                "events": events,
                "ics": ics,
            }))
            .into_response()
        }
        Err(e) => err_resp(StatusCode::BAD_GATEWAY, "export_failed", &e.to_string()).into_response(),
    };
    let _ = std::fs::remove_dir_all(&dir);
    response
}

pub async fn status_handler() -> impl IntoResponse {
    ok_resp(serde_json::json!({
        "status": "ok",
        "service": "phenikaa-calendar-server",
    }))
}

#[derive(Deserialize)]
pub struct EventsQuery {
    #[serde(default)]
    start: Option<String>,
    #[serde(default)]
    end: Option<String>,
    #[serde(default)]
    kind: Option<String>,
}

pub async fn session_events_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<EventsQuery>,
) -> impl IntoResponse {
    let bearer = match require_bearer(&state, &headers, "events:read").await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let Some(session) = state.database.get_session_by_id(&id).await.ok().flatten() else {
        return err_resp(StatusCode::NOT_FOUND, "not_found", "session not found").into_response();
    };
    if session.owner_user_id != bearer.owner_user_id {
        return err_resp(StatusCode::NOT_FOUND, "not_found", "session not found").into_response();
    }
    let json_path = state.config.exports_dir().join(&id).join("calendar.json");
    if !json_path.is_file() {
        return ok_resp(serde_json::json!({ "events": [], "count": 0 })).into_response();
    }
    let Ok(raw) = tokio::fs::read_to_string(&json_path).await else {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "read_error", "failed to read events").into_response();
    };
    let events: Vec<phenikaa_core::models::CalendarEvent> = serde_json::from_str(&raw).unwrap_or_default();
    let start_d = query.start.as_deref().and_then(|s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok());
    let end_d = query.end.as_deref().and_then(|s| chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d").ok());
    let filtered: Vec<_> = events
        .into_iter()
        .filter(|ev| {
            if let Some(kind) = query.kind.as_deref() {
                if kind == "exam" && !ev.is_exam() {
                    return false;
                }
                if kind == "class" && ev.is_exam() {
                    return false;
                }
            }
            if start_d.is_some() || end_d.is_some() {
                let Some(d) = ev.parse_date() else { return false; };
                if let Some(s) = start_d {
                    if d < s { return false; }
                }
                if let Some(e) = end_d {
                    if d > e { return false; }
                }
            }
            true
        })
        .collect();
    let count = filtered.len();
    ok_resp(serde_json::json!({ "events": filtered, "count": count })).into_response()
}

pub async fn list_exports_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> impl IntoResponse {
    let bearer = match require_bearer(&state, &headers, "sessions:read").await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let Some(session) = state.database.get_session_by_id(&id).await.ok().flatten() else {
        return err_resp(StatusCode::NOT_FOUND, "not_found", "session not found").into_response();
    };
    if session.owner_user_id != bearer.owner_user_id {
        return err_resp(StatusCode::NOT_FOUND, "not_found", "session not found").into_response();
    }
    let dir = state.config.exports_dir().join(&id);
    let mut files = Vec::new();
    for name in ["calendar.ics", "calendar.json", "calendar.xlsx"] {
        let p = dir.join(name);
        if let Ok(meta) = tokio::fs::metadata(&p).await {
            if meta.is_file() {
                files.push(serde_json::json!({
                    "name": name,
                    "size": meta.len(),
                    "url": format!("/api/v1/sessions/{id}/exports/{name}"),
                }));
            }
        }
    }
    ok_resp(serde_json::json!({ "exports": files })).into_response()
}

pub async fn download_session_export_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path((id, filename)): Path<(String, String)>,
) -> impl IntoResponse {
    let bearer = match require_bearer(&state, &headers, "sessions:read").await {
        Ok(b) => b,
        Err(resp) => return resp,
    };
    let Some(session) = state.database.get_session_by_id(&id).await.ok().flatten() else {
        return err_resp(StatusCode::NOT_FOUND, "not_found", "session not found").into_response();
    };
    if session.owner_user_id != bearer.owner_user_id {
        return err_resp(StatusCode::NOT_FOUND, "not_found", "session not found").into_response();
    }
    let allowed = ["calendar.ics", "calendar.json", "calendar.xlsx"];
    if !allowed.contains(&filename.as_str()) {
        return err_resp(StatusCode::NOT_FOUND, "not_found", "export not found").into_response();
    }
    let dir = state.config.exports_dir().join(&id);
    let file_path = dir.join(&filename);
    if filename == "calendar.xlsx" && !file_path.is_file() {
        let json_path = dir.join("calendar.json");
        if json_path.is_file() {
            if let Ok(raw) = tokio::fs::read_to_string(&json_path).await {
                if let Ok(events) = serde_json::from_str::<Vec<phenikaa_core::models::CalendarEvent>>(&raw) {
                    let _ = phenikaa_core::xlsx::write_xlsx(&file_path, &events);
                }
            }
        }
    }
    match tokio::fs::read(&file_path).await {
        Ok(bytes) => {
            let mime = if filename.ends_with(".ics") {
                "text/calendar; charset=utf-8"
            } else if filename.ends_with(".json") {
                "application/json"
            } else {
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
            };
            axum::response::Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, mime)
                .header(header::CONTENT_DISPOSITION, format!(r#"attachment; filename="{filename}""#))
                .body(axum::body::Body::from(bytes))
                .unwrap()
        }
        Err(_) => err_resp(StatusCode::NOT_FOUND, "not_found", "export file not found").into_response(),
    }
}

pub async fn openapi_handler() -> impl IntoResponse {
    ok_resp(serde_json::json!({
        "openapi": "3.0.3",
        "info": {"title": "Phenikaa Calendar Exporter", "version": "1.0.0"},
        "paths": {
            "/api/v1/health": {"get": {"summary": "Health"}},
            "/api/v1/status": {"get": {"summary": "Status"}},
            "/api/v1/me": {"get": {"summary": "Token profile", "security": [{"bearer": ["me:read"]}]}},
            "/api/v1/tokens": {"get": {"summary": "List tokens"}, "post": {"summary": "Create token (session cookie)"}},
            "/api/v1/tokens/{id}/revoke": {"post": {"summary": "Revoke token"}},
            "/api/v1/sessions": {"get": {"summary": "List sessions"}, "post": {"summary": "Create session"}},
            "/api/v1/sessions/{id}": {"get": {"summary": "Get session"}, "patch": {"summary": "Update session"}, "delete": {"summary": "Delete session"}},
            "/api/v1/sessions/{id}/events": {"get": {"summary": "Filter session events"}},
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
        .route("/tokens/{id}/revoke", post(revoke_token_handler))
        .route("/sessions", get(list_sessions_handler).post(create_session_handler))
        .route(
            "/sessions/{id}",
            get(get_session_handler)
                .patch(patch_session_handler)
                .delete(delete_session_handler),
        )
        .route("/sessions/{id}/events", get(session_events_handler))
        .route("/sessions/{id}/exports", get(list_exports_handler))
        .route("/sessions/{id}/exports/{filename}", get(download_session_export_handler))
        .route("/sessions/{id}/sync", post(trigger_sync_handler))
        .route("/sessions/{id}/sync_runs", get(get_sync_runs_handler))
        .route("/export/one-shot", post(one_shot_handler))
        .route("/google/auth_url", get(google_auth_url_handler))
        .route("/google/callback", get(google_callback_handler))
        .with_state(state)
}
