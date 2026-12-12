use crate::crypto::token_fingerprint;
use crate::db::Database;
use crate::sync::{encode_eduone_credentials, SyncEngine};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use chrono::NaiveDate;
use phenikaa_core::{fetch_calendar, login_with_credentials, EduOneSession};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone)]
pub struct AppState {
    pub database: Database,
    pub sync_engine: Arc<SyncEngine>,
    pub google_service: Option<crate::google::GoogleCalendarService>,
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

pub async fn set_credentials_handler(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(payload): Json<CredentialsRequest>,
) -> impl IntoResponse {
    match state.database.get_session_by_id(&id).await {
        Ok(Some(_)) => {}
        Ok(None) => return err_resp(StatusCode::NOT_FOUND, "not_found", "session not found").into_response(),
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db_error", &e.to_string()).into_response(),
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
        Err(e) => return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "encode_error", &e.to_string()).into_response(),
    };
    let encrypted = state.sync_engine.vault().encrypt(&stored);
    let fp = token_fingerprint(Some(&eduone.access_token)).unwrap_or_default();
    let profile_id = eduone.profile_id.as_deref().unwrap_or("student");

    if let Err(e) = state
        .database
        .update_session_credentials(&id, profile_id, &encrypted, &fp)
        .await
    {
        return err_resp(StatusCode::INTERNAL_SERVER_ERROR, "db_error", &e.to_string()).into_response();
    }

    state.sync_engine.request_sync(&id).await;
    ok_resp(serde_json::json!({
        "session_id": id,
        "profile_id": profile_id,
        "status": "active"
    }))
    .into_response()
}

pub async fn one_shot_export_handler(
    Json(payload): Json<OneShotExportRequest>,
) -> impl IntoResponse {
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
        Err(e) => err_resp(StatusCode::BAD_GATEWAY, "export_failed", &e.to_string()).into_response(),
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
    axum::extract::Query(query): axum::extract::Query<GoogleCallbackQuery>,
) -> impl IntoResponse {
    match &state.google_service {
        Some(gsync) => match gsync.exchange_code(&query.state, &query.code).await {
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
        },
        None => err_resp(
            StatusCode::BAD_REQUEST,
            "not_configured",
            "Google OAuth is not configured on this server",
        )
        .into_response(),
    }
}

pub fn api_router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health_handler))
        .route("/export/one-shot", post(one_shot_export_handler))
        .route("/sessions", get(list_sessions_handler).post(create_session_handler))
        .route("/sessions/{id}", get(get_session_handler))
        .route("/sessions/{id}/credentials", post(set_credentials_handler))
        .route("/sessions/{id}/sync", post(trigger_sync_handler))
        .route("/sessions/{id}/sync_runs", get(get_sync_runs_handler))
        .route("/google/auth_url", get(google_auth_url_handler))
        .route("/google/callback", get(google_callback_handler))
        .with_state(state)
}
