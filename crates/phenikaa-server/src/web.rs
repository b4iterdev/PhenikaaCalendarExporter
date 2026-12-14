use crate::api_v1::{api_router, AppState};
use crate::config::ServerConfig;
use crate::db::Database;
use crate::sync::SyncEngine;
use axum::{
    body::Body,
    extract::Path,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::get,
    Json, Router,
};
use std::sync::Arc;
use tower_http::cors::CorsLayer;
use tower_http::services::ServeDir;

use crate::pages;

pub async fn healthz_handler() -> impl IntoResponse {
    Json(serde_json::json!({ "ok": true }))
}

pub fn lang_from_headers(headers: &HeaderMap) -> &'static str {
    let Some(raw) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) else {
        return "en";
    };
    for part in raw.split(';') {
        if let Some(val) = part.trim().strip_prefix("phenikaa_lang=") {
            if val == "vi" {
                return "vi";
            }
            if val == "en" {
                return "en";
            }
        }
    }
    "en"
}

pub async fn root_handler(headers: HeaderMap) -> Html<String> {
    Html(pages::home_page_lang(lang_from_headers(&headers)))
}

pub async fn about_handler(headers: HeaderMap) -> Html<String> {
    Html(pages::about_page_lang(lang_from_headers(&headers)))
}

pub async fn privacy_handler(headers: HeaderMap) -> Html<String> {
    Html(pages::privacy_page_lang(lang_from_headers(&headers)))
}

pub async fn terms_handler(headers: HeaderMap) -> Html<String> {
    Html(pages::terms_page_lang(lang_from_headers(&headers)))
}

pub async fn download_export(
    Path((session_id, filename)): Path<(String, String)>,
    config: ServerConfig,
) -> impl IntoResponse {
    // Validate session_id to avoid path traversal
    if session_id.is_empty()
        || session_id.contains('/')
        || session_id.contains('\\')
        || session_id.contains("..")
    {
        return (StatusCode::BAD_REQUEST, "Invalid session id").into_response();
    }

    let allowed = ["calendar.ics", "calendar.json", "calendar.xlsx"];
    if !allowed.contains(&filename.as_str()) {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }

    let file_path = config.exports_dir().join(&session_id).join(&filename);
    if !file_path.exists() {
        return (StatusCode::NOT_FOUND, "Export file not found").into_response();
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

            Response::builder()
                .status(StatusCode::OK)
                .header(header::CONTENT_TYPE, HeaderValue::from_static(mime))
                .body(Body::from(bytes))
                .unwrap()
        }
        Err(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read export").into_response(),
    }
}

pub fn create_app(
    config: ServerConfig,
    database: Database,
    sync_engine: Arc<SyncEngine>,
    google_service: Option<crate::google::GoogleCalendarService>,
    vault: crate::crypto::TokenVault,
) -> Router {
    let app_state = AppState {
        config: config.clone(),
        database: database.clone(),
        sync_engine: sync_engine.clone(),
        google_service: google_service.clone(),
        sessions: crate::session::SignedSessions::new(vault_secret(&vault)),
        rate_limiter: crate::api_v1::RateLimiter::new(60, 60),
    };

    let ui_state = crate::ui::WebState {
        config: config.clone(),
        database,
        sync_engine,
        google: google_service.clone(),
        google_config: if config.google_oauth_configured() {
            Some(crate::google::GoogleOAuthConfig {
                client_id: config.google_client_id.clone(),
                client_secret: config.google_client_secret.clone(),
                redirect_uri: config.google_redirect_uri.clone(),
            })
        } else {
            None
        },
        sessions: app_state.sessions.clone(),
        vault,
        http: reqwest::Client::new(),
        broker: crate::portal_login::LoginBroker::new(),
    };

    let static_dir = std::env::var_os("PHENIKAA_STATIC_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::current_exe().ok().and_then(|exe| {
                exe.parent()
                    .map(|bin| bin.join("../share/phenikaa/static"))
                    .filter(|p| p.join("styles.css").is_file())
            })
        })
        .or_else(|| {
            std::env::current_dir()
                .ok()
                .map(|p| p.join("server/static"))
                .filter(|p| p.join("styles.css").is_file())
        })
        .unwrap_or_else(|| "server/static".into());

    let conf = config.clone();

    Router::new()
        .route("/healthz", get(healthz_handler))
        .route("/", get(root_handler))
        .route("/about", get(about_handler))
        .route("/privacy", get(privacy_handler))
        .route("/terms", get(terms_handler))
        .route(
            "/exports/{session_id}/{filename}",
            get(move |p| download_export(p, conf.clone())),
        )
        .nest("/api/v1", api_router(app_state))
        .merge(crate::ui::ui_router(ui_state))
        .nest_service("/static", ServeDir::new(static_dir))
        .layer(
            tower_http::set_header::SetResponseHeaderLayer::overriding(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self';"),
            ),
        )
        .layer(
            tower_http::set_header::SetResponseHeaderLayer::overriding(
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        )
        .layer(
            tower_http::set_header::SetResponseHeaderLayer::overriding(
                header::X_FRAME_OPTIONS,
                HeaderValue::from_static("DENY"),
            ),
        )
        .layer(CorsLayer::permissive())
}

fn vault_secret(vault: &crate::crypto::TokenVault) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    Sha256::digest(vault.encrypt("phenikaa-session-key").as_bytes()).to_vec()
}
