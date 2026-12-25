use crate::config::ServerConfig;
use crate::crypto::TokenVault;
use crate::db::Database;
use crate::google::{
    authorization_url, extract_grant_tokens, has_calendar_scope, link_google_grant_to_session,
    GoogleCalendarService, GoogleOAuthConfig,
};
use crate::session::{
    pkce_challenge, random_token, SignedSessions, APP_COOKIE, GOOGLE_OAUTH_COOKIE,
};
use crate::sync::{SyncEngine, SyncReason};
use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use chrono::{Duration, Utc};
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::Arc;

pub const LOGIN_SCOPE: &str =
    "openid email profile https://www.googleapis.com/auth/calendar.app.created";
const GOOGLE_CERTS: &str = "https://www.googleapis.com/oauth2/v3/certs";
const GOOGLE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const OIDC_COOKIE: &str = "phenikaa_oidc";

#[derive(Clone)]
pub struct AuthState {
    pub config: ServerConfig,
    pub database: Database,
    pub sessions: SignedSessions,
    pub vault: TokenVault,
    pub google_config: Option<GoogleOAuthConfig>,
    pub google_service: Option<GoogleCalendarService>,
    pub sync_engine: Arc<SyncEngine>,
    pub http: reqwest::Client,
}

pub fn load_or_create_cookie_secret(state_dir: &Path) -> Vec<u8> {
    let path = state_dir.join("cookie.secret");
    if let Ok(bytes) = std::fs::read(&path) {
        if bytes.len() >= 16 {
            return bytes;
        }
    }
    let secret = random_token(32).into_bytes();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, &secret);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    secret
}

pub fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix(name) {
            if let Some(value) = rest.strip_prefix('=') {
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
    }
    None
}

fn cookie_attr_secure(config: &ServerConfig) -> &'static str {
    if config.base_url.starts_with("https://") {
        "Secure; "
    } else {
        ""
    }
}

fn set_cookie(config: &ServerConfig, name: &str, value: &str, max_age: i64) -> String {
    let secure = cookie_attr_secure(config);
    format!("{name}={value}; HttpOnly; {secure}SameSite=Lax; Path=/; Max-Age={max_age}")
}

pub(crate) fn clear_cookie(config: &ServerConfig, name: &str) -> String {
    let secure = cookie_attr_secure(config);
    format!("{name}=; HttpOnly; {secure}SameSite=Lax; Path=/; Max-Age=0")
}

fn redirect(location: &str, cookies: &[String]) -> Response {
    let mut builder = Response::builder()
        .status(StatusCode::SEE_OTHER)
        .header(header::LOCATION, location)
        .header(header::CACHE_CONTROL, "no-store");
    for cookie in cookies {
        builder = builder.header(header::SET_COOKIE, cookie);
    }
    builder.body(Body::empty()).unwrap()
}

fn html_err(status: StatusCode, msg: &str) -> Response {
    (status, Html(crate::web::escape_html(msg))).into_response()
}

/// Resolves an authenticated user ID from a verified `phenikaa_session` cookie.
pub async fn resolve_session_cookie_user(
    sessions: &SignedSessions,
    database: &Database,
    headers: &HeaderMap,
) -> Option<i64> {
    let token = cookie_value(headers, APP_COOKIE)?;
    let claims = sessions.verify(&token)?;
    let mode = claims.get("auth_mode").and_then(|v| v.as_str()).unwrap_or("");
    let sub = claims.get("sub").and_then(|v| v.as_str())?;
    let user = database.find_user(sub).await.ok()??;
    if mode == "google" {
        let grant = database.get_google_user_grant(user.id).await.ok()??;
        let google_sub = claims.get("google_sub").and_then(|v| v.as_str())?;
        if grant.google_sub != google_sub {
            return None;
        }
        return Some(user.id);
    }
    if mode == "oidc" {
        return Some(user.id);
    }
    None
}

fn google_login_url(
    config: &GoogleOAuthConfig,
    state: &str,
    nonce: &str,
    challenge: &str,
) -> String {
    let mut url = reqwest::Url::parse("https://accounts.google.com/o/oauth2/v2/auth").unwrap();
    url.query_pairs_mut()
        .append_pair("client_id", &config.client_id)
        .append_pair("redirect_uri", &config.redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", LOGIN_SCOPE)
        .append_pair("state", state)
        .append_pair("nonce", nonce)
        .append_pair("code_challenge", challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent");
    url.to_string()
}

async fn oidc_discovery(http: &reqwest::Client, issuer: &str) -> Result<Value, String> {
    let issuer = issuer.trim_end_matches('/');
    let url = format!("{issuer}/.well-known/openid-configuration");
    let val: Value = http
        .get(&url)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    let got_iss = val["issuer"].as_str().unwrap_or("").trim_end_matches('/');
    if got_iss != issuer {
        return Err("OIDC discovery issuer did not match configured issuer".into());
    }
    Ok(val)
}

async fn start_oidc_login(state: &AuthState) -> Response {
    if state.config.oidc_issuer.is_empty()
        || state.config.oidc_client_id.is_empty()
        || state.config.oidc_redirect_uri.is_empty()
    {
        return html_err(StatusCode::SERVICE_UNAVAILABLE, "OIDC login is not configured");
    }
    let meta = match oidc_discovery(&state.http, &state.config.oidc_issuer).await {
        Ok(m) => m,
        Err(e) => return html_err(StatusCode::BAD_GATEWAY, &e),
    };
    let Some(auth_endpoint) = meta["authorization_endpoint"].as_str() else {
        return html_err(StatusCode::BAD_GATEWAY, "OIDC missing authorization_endpoint");
    };
    let oauth_state = random_token(24);
    let nonce = random_token(24);
    let verifier = random_token(48);
    let challenge = pkce_challenge(&verifier);
    let Ok(mut url) = reqwest::Url::parse(auth_endpoint) else {
        return html_err(StatusCode::BAD_GATEWAY, "invalid OIDC authorization_endpoint");
    };
    url.query_pairs_mut()
        .append_pair("client_id", &state.config.oidc_client_id)
        .append_pair("redirect_uri", &state.config.oidc_redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", "openid profile email")
        .append_pair("state", &oauth_state)
        .append_pair("nonce", &nonce)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256");

    let mut claims = Map::new();
    claims.insert("purpose".into(), json!("oidc_login"));
    claims.insert("state".into(), json!(oauth_state));
    claims.insert("nonce".into(), json!(nonce));
    claims.insert("verifier".into(), json!(verifier));
    let transaction = state.sessions.create(&claims, Some(600));
    redirect(
        url.as_str(),
        &[set_cookie(&state.config, OIDC_COOKIE, &transaction, 600)],
    )
}

pub async fn start_login_handler(State(state): State<AuthState>) -> Response {
    if state.config.auth_mode.eq_ignore_ascii_case("disabled") {
        return redirect("/dashboard", &[]);
    }
    if !state.config.auth_mode.eq_ignore_ascii_case("google") {
        return start_oidc_login(&state).await;
    }
    let Some(config) = &state.google_config else {
        return html_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "Google login is not configured",
        );
    };
    let oauth_state = random_token(24);
    let nonce = random_token(24);
    let verifier = random_token(48);
    let challenge = pkce_challenge(&verifier);
    let mut claims = Map::new();
    claims.insert("purpose".into(), json!("google_login"));
    claims.insert("state".into(), json!(oauth_state));
    claims.insert("nonce".into(), json!(nonce));
    claims.insert("verifier".into(), json!(verifier));
    let transaction = state.sessions.create(&claims, Some(600));
    let url = google_login_url(config, &oauth_state, &nonce, &challenge);
    redirect(
        &url,
        &[set_cookie(&state.config, GOOGLE_OAUTH_COOKIE, &transaction, 600)],
    )
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

pub async fn finish_oidc_login_handler(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let Some(tx) = cookie_value(&headers, OIDC_COOKIE).and_then(|c| state.sessions.verify(&c))
    else {
        return html_err(StatusCode::BAD_REQUEST, "invalid OIDC login callback");
    };
    if tx.get("purpose").and_then(|v| v.as_str()) != Some("oidc_login") {
        return html_err(StatusCode::BAD_REQUEST, "invalid OIDC login callback");
    }
    let expected_state = tx.get("state").and_then(|v| v.as_str()).unwrap_or("");
    if expected_state != query.state.as_deref().unwrap_or("") || query.error.is_some() {
        return redirect("/", &[clear_cookie(&state.config, OIDC_COOKIE)]);
    }
    let Some(code) = query.code.as_deref() else {
        return redirect("/", &[clear_cookie(&state.config, OIDC_COOKIE)]);
    };
    let verifier = tx.get("verifier").and_then(|v| v.as_str()).unwrap_or("");
    let nonce = tx.get("nonce").and_then(|v| v.as_str()).unwrap_or("");
    let meta = match oidc_discovery(&state.http, &state.config.oidc_issuer).await {
        Ok(m) => m,
        Err(e) => return html_err(StatusCode::BAD_GATEWAY, &e),
    };
    let token_endpoint = meta["token_endpoint"].as_str().unwrap_or("");
    let jwks_uri = meta["jwks_uri"].as_str().unwrap_or("");
    let res = state
        .http
        .post(token_endpoint)
        .basic_auth(
            &state.config.oidc_client_id,
            Some(&state.config.oidc_client_secret),
        )
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", state.config.oidc_redirect_uri.as_str()),
            ("client_id", state.config.oidc_client_id.as_str()),
            ("code_verifier", verifier),
        ])
        .send()
        .await;
    let token: Value = match res {
        Ok(r) if r.status().is_success() => match r.json().await {
            Ok(v) => v,
            Err(e) => return html_err(StatusCode::BAD_GATEWAY, &e.to_string()),
        },
        Ok(r) => {
            let body = r.text().await.unwrap_or_default();
            return html_err(
                StatusCode::BAD_GATEWAY,
                &format!("OIDC token exchange failed: {body}"),
            );
        }
        Err(e) => return html_err(StatusCode::BAD_GATEWAY, &e.to_string()),
    };
    let id_token = token["id_token"].as_str().unwrap_or("");
    let header = match decode_header(id_token) {
        Ok(h) => h,
        Err(e) => return html_err(StatusCode::BAD_GATEWAY, &e.to_string()),
    };
    let Some(kid) = header.kid else {
        return html_err(StatusCode::BAD_GATEWAY, "OIDC id_token missing kid");
    };
    let jwks: Value = match state.http.get(jwks_uri).send().await {
        Ok(r) => r.json().await.unwrap_or(json!({})),
        Err(e) => return html_err(StatusCode::BAD_GATEWAY, &e.to_string()),
    };
    let Some(jwk) = jwks["keys"]
        .as_array()
        .and_then(|arr| arr.iter().find(|k| k["kid"].as_str() == Some(kid.as_str())))
    else {
        return html_err(StatusCode::BAD_GATEWAY, "OIDC signing key not found");
    };
    let (Some(n), Some(e)) = (jwk["n"].as_str(), jwk["e"].as_str()) else {
        return html_err(StatusCode::BAD_GATEWAY, "OIDC jwk missing n/e");
    };
    let Ok(key) = DecodingKey::from_rsa_components(n, e) else {
        return html_err(StatusCode::BAD_GATEWAY, "OIDC invalid rsa key");
    };
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_audience(&[&state.config.oidc_client_id]);
    validation.set_issuer(&[state.config.oidc_issuer.trim_end_matches('/')]);
    let data = match decode::<Map<String, Value>>(id_token, &key, &validation) {
        Ok(d) => d,
        Err(e) => return html_err(StatusCode::BAD_GATEWAY, &e.to_string()),
    };
    if data.claims.get("nonce").and_then(|v| v.as_str()).unwrap_or("") != nonce {
        return html_err(StatusCode::BAD_GATEWAY, "OIDC nonce did not match");
    }
    let subject = data.claims.get("sub").and_then(|v| v.as_str()).unwrap_or("");
    if subject.is_empty() {
        return html_err(StatusCode::BAD_GATEWAY, "OIDC id_token missing sub");
    }
    let name = data
        .claims
        .get("name")
        .and_then(|v| v.as_str())
        .or_else(|| data.claims.get("email").and_then(|v| v.as_str()))
        .unwrap_or(subject);
    let Ok(user) = state.database.get_or_create_user(subject, name).await else {
        return html_err(StatusCode::INTERNAL_SERVER_ERROR, "failed to create user");
    };
    let mut app_claims = Map::new();
    app_claims.insert("sub".into(), json!(user.oidc_sub));
    app_claims.insert("name".into(), json!(user.display_name));
    app_claims.insert("auth_mode".into(), json!("oidc"));
    app_claims.insert("csrf".into(), json!(random_token(18)));
    let app_session = state.sessions.create(&app_claims, None);
    redirect(
        "/dashboard",
        &[
            set_cookie(&state.config, APP_COOKIE, &app_session, 8 * 60 * 60),
            clear_cookie(&state.config, OIDC_COOKIE),
        ],
    )
}

async fn exchange_google_login_code(
    http: &reqwest::Client,
    config: &GoogleOAuthConfig,
    code: &str,
    verifier: &str,
) -> Result<Value, String> {
    let res = http
        .post(GOOGLE_TOKEN_URL)
        .form(&[
            ("code", code),
            ("code_verifier", verifier),
            ("client_id", config.client_id.as_str()),
            ("client_secret", config.client_secret.as_str()),
            ("redirect_uri", config.redirect_uri.as_str()),
            ("grant_type", "authorization_code"),
        ])
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !res.status().is_success() {
        let body = res.text().await.unwrap_or_default();
        return Err(format!("token exchange failed: {body}"));
    }
    res.json().await.map_err(|e| e.to_string())
}

async fn verify_google_id_token(
    http: &reqwest::Client,
    id_token: &str,
    audience: &str,
    nonce: &str,
) -> Result<Map<String, Value>, String> {
    let header = decode_header(id_token).map_err(|e| e.to_string())?;
    let kid = header.kid.ok_or_else(|| "id_token missing kid".to_string())?;
    let certs: Value = http
        .get(GOOGLE_CERTS)
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    let keys = certs["keys"]
        .as_array()
        .ok_or_else(|| "certs missing keys".to_string())?;
    let jwk = keys
        .iter()
        .find(|k| k["kid"].as_str() == Some(kid.as_str()))
        .ok_or_else(|| "signing key not found".to_string())?;
    let n = jwk["n"].as_str().ok_or_else(|| "jwk missing n".to_string())?;
    let e = jwk["e"].as_str().ok_or_else(|| "jwk missing e".to_string())?;
    let key = DecodingKey::from_rsa_components(n, e).map_err(|err| err.to_string())?;
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_audience(&[audience]);
    validation.set_issuer(&["https://accounts.google.com", "accounts.google.com"]);
    let data =
        decode::<Map<String, Value>>(id_token, &key, &validation).map_err(|err| err.to_string())?;
    let got = data.claims.get("nonce").and_then(|v| v.as_str()).unwrap_or("");
    if got != nonce {
        return Err("Google nonce did not match".into());
    }
    Ok(data.claims)
}

async fn finish_calendar_oauth_callback(
    state: &AuthState,
    headers: &HeaderMap,
    query: &CallbackQuery,
    session_id: String,
    owner_id: i64,
) -> Response {
    if let Some(current_uid) =
        resolve_session_cookie_user(&state.sessions, &state.database, headers).await
    {
        if current_uid != owner_id {
            return html_err(StatusCode::FORBIDDEN, "Google Calendar session mismatch");
        }
    }
    if query.error.is_some() {
        return redirect("/dashboard", &[]);
    }
    let Some(code) = query.code.as_deref().filter(|c| !c.is_empty()) else {
        return redirect("/dashboard", &[]);
    };
    let Some(gsync) = &state.google_service else {
        return html_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "Google Calendar OAuth is not configured",
        );
    };
    if let Err(err) = gsync.exchange_code(&session_id, code).await {
        tracing::error!("google calendar oauth exchange failed: {err}");
        return html_err(StatusCode::BAD_GATEWAY, "Google OAuth token exchange failed");
    }
    let _ = state
        .sync_engine
        .request_sync_with_reason(&session_id, SyncReason::OAuthCallback)
        .await;
    redirect("/dashboard", &[])
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn persist_google_login_grant(
    database: &Database,
    vault: &TokenVault,
    user_id: i64,
    google_sub: &str,
    email: &str,
    access: &str,
    refresh: &str,
    scope: &str,
    expires_at: &str,
) -> Result<(), String> {
    let prior_grant = database
        .get_google_user_grant(user_id)
        .await
        .map_err(|e| e.to_string())?;
    let prior_tokens = prior_grant
        .as_ref()
        .and_then(|g| extract_grant_tokens(vault, &g.credentials_encrypted));
    let prior_grant_refresh_enc = prior_tokens
        .as_ref()
        .map(|t| t.refresh_token_encrypted.clone());

    let refresh_enc = if refresh.trim().is_empty() {
        let can_preserve = prior_grant
            .as_ref()
            .is_some_and(|g| g.sync_enabled != 0)
            && prior_tokens
                .as_ref()
                .is_some_and(|t| has_calendar_scope(&t.scope));
        if can_preserve {
            prior_grant_refresh_enc
                .clone()
                .unwrap_or_else(|| vault.encrypt(""))
        } else {
            vault.encrypt("")
        }
    } else {
        vault.encrypt(refresh)
    };
    let has_refresh = vault
        .decrypt(&refresh_enc)
        .ok()
        .is_some_and(|t| !t.trim().is_empty());

    let calendar_granted = has_calendar_scope(scope);
    let stored = json!({
        "access_token_encrypted": vault.encrypt(access),
        "refresh_token_encrypted": refresh_enc,
        "has_refresh": has_refresh,
        "scope": scope,
        "expires_at": expires_at,
    });
    database
        .save_google_user_grant_with_sync(
            user_id,
            google_sub,
            email,
            &vault.encrypt(&stored.to_string()),
            calendar_granted,
        )
        .await
        .map_err(|e| e.to_string())?;

    if calendar_granted {
        if let Ok(sessions) = database.list_sessions_by_owner(user_id).await {
            for s in sessions {
                let existing = database.get_google_connection(&s.id).await.ok().flatten();
                let should_link = match existing {
                    None => true,
                    Some(conn) => {
                        conn.last_error.is_some()
                            || prior_grant_refresh_enc
                                .as_deref()
                                .is_some_and(|prev| prev == conn.refresh_token_encrypted)
                    }
                };
                if should_link {
                    if let Err(err) =
                        link_google_grant_to_session(database, vault, user_id, &s.id).await
                    {
                        tracing::warn!(
                            "failed to auto-link Google Calendar for session {}: {err}",
                            s.id
                        );
                    }
                }
            }
        }
    }

    Ok(())
}

pub async fn finish_google_login_handler(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let Some(config) = &state.google_config else {
        return html_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "Google login is not configured",
        );
    };
    let got_state = query.state.as_deref().unwrap_or("");
    let login_tx = cookie_value(&headers, GOOGLE_OAUTH_COOKIE)
        .and_then(|c| state.sessions.verify(&c))
        .filter(|tx| tx.get("purpose").and_then(|v| v.as_str()) == Some("google_login"));

    let login_state_matches = login_tx
        .as_ref()
        .and_then(|tx| tx.get("state").and_then(|v| v.as_str()))
        .is_some_and(|expected| expected == got_state);

    if !login_state_matches && !got_state.is_empty() {
        match state.database.consume_oauth_state(got_state).await {
            Ok(Some((session_id, owner_id))) => {
                return finish_calendar_oauth_callback(&state, &headers, &query, session_id, owner_id)
                    .await;
            }
            Ok(None) => {}
            Err(err) => {
                tracing::error!("consume_oauth_state db error: {err}");
                return html_err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
            }
        }
    }

    let Some(transaction) = login_tx else {
        return html_err(StatusCode::BAD_REQUEST, "invalid Google login callback");
    };
    if !login_state_matches || query.error.is_some() {
        return redirect("/", &[clear_cookie(&state.config, GOOGLE_OAUTH_COOKIE)]);
    }
    let Some(code) = query.code.as_deref() else {
        return redirect("/", &[clear_cookie(&state.config, GOOGLE_OAUTH_COOKIE)]);
    };
    let verifier = transaction.get("verifier").and_then(|v| v.as_str()).unwrap_or("");
    let nonce = transaction.get("nonce").and_then(|v| v.as_str()).unwrap_or("");
    let token = match exchange_google_login_code(&state.http, config, code, verifier).await {
        Ok(token) => token,
        Err(err) => return html_err(StatusCode::BAD_GATEWAY, &err),
    };
    let id_token = token.get("id_token").and_then(|v| v.as_str()).unwrap_or("");
    let claims = match verify_google_id_token(&state.http, id_token, &config.client_id, nonce).await
    {
        Ok(claims) => claims,
        Err(err) => return html_err(StatusCode::BAD_GATEWAY, &err),
    };
    let subject = claims.get("sub").and_then(|v| v.as_str()).unwrap_or("");
    if subject.is_empty() {
        return html_err(StatusCode::BAD_GATEWAY, "Google sign-in failed");
    }
    let email = claims.get("email").and_then(|v| v.as_str()).unwrap_or("");
    let name = claims
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(if email.is_empty() { subject } else { email });
    let access = token.get("access_token").and_then(|v| v.as_str()).unwrap_or("");
    if access.is_empty() {
        return html_err(
            StatusCode::BAD_GATEWAY,
            "Google did not return an access token",
        );
    }
    let refresh = token.get("refresh_token").and_then(|v| v.as_str()).unwrap_or("");
    let scope = token.get("scope").and_then(|v| v.as_str()).unwrap_or("");
    let expires_in = token.get("expires_in").and_then(|v| v.as_i64()).unwrap_or(3600);
    let expires_at = (Utc::now() + Duration::seconds(expires_in)).to_rfc3339();
    let oidc_sub = format!("google:{subject}");
    let user = match state.database.get_or_create_user(&oidc_sub, name).await {
        Ok(user) => user,
        Err(err) => return html_err(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string()),
    };
    if let Err(err) = persist_google_login_grant(
        &state.database,
        &state.vault,
        user.id,
        subject,
        email,
        access,
        refresh,
        scope,
        &expires_at,
    )
    .await
    {
        return html_err(StatusCode::INTERNAL_SERVER_ERROR, &err);
    }
    let mut app_claims = Map::new();
    app_claims.insert("sub".into(), json!(user.oidc_sub));
    app_claims.insert("google_sub".into(), json!(subject));
    app_claims.insert("name".into(), json!(user.display_name));
    app_claims.insert("auth_mode".into(), json!("google"));
    app_claims.insert("csrf".into(), json!(random_token(18)));
    let app_session = state.sessions.create(&app_claims, None);
    redirect(
        "/dashboard",
        &[
            set_cookie(&state.config, APP_COOKIE, &app_session, 8 * 60 * 60),
            clear_cookie(&state.config, GOOGLE_OAUTH_COOKIE),
        ],
    )
}

pub async fn logout_handler(State(state): State<AuthState>, headers: HeaderMap) -> Response {
    if let Err(resp) = crate::web::check_same_origin(&headers, &state.config) {
        return resp;
    }
    redirect("/", &[clear_cookie(&state.config, APP_COOKIE)])
}

#[derive(Deserialize)]
pub struct AuthorizeQuery {
    session_id: String,
}

pub async fn start_calendar_oauth_handler(
    State(state): State<AuthState>,
    headers: HeaderMap,
    Query(query): Query<AuthorizeQuery>,
) -> Response {
    let Some(google_config) = &state.google_config else {
        return html_err(
            StatusCode::SERVICE_UNAVAILABLE,
            "Google Calendar OAuth is not configured",
        );
    };
    let owner_id = if let Some(uid) =
        resolve_session_cookie_user(&state.sessions, &state.database, &headers).await
    {
        uid
    } else if state.config.auth_mode.eq_ignore_ascii_case("disabled") {
        match state
            .database
            .get_or_create_user("local-workspace", "Phenikaa Student")
            .await
        {
            Ok(u) => u.id,
            Err(_) => return html_err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"),
        }
    } else {
        return redirect("/auth/login", &[]);
    };

    let sid = query.session_id.trim();
    match state.database.get_session_by_id(sid).await {
        Ok(Some(s)) if s.owner_user_id == owner_id => {}
        Ok(_) => return html_err(StatusCode::NOT_FOUND, "Session not found"),
        Err(_) => return html_err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"),
    }

    let oauth_state = uuid::Uuid::new_v4().to_string();
    let expires_at = (Utc::now() + Duration::minutes(15)).to_rfc3339();
    if state
        .database
        .create_oauth_state(&oauth_state, sid, owner_id, &expires_at)
        .await
        .is_err()
    {
        return html_err(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error");
    }

    let url = authorization_url(google_config, &oauth_state);
    redirect(&url, &[])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::google::APP_CREATED_SCOPE;
    use tempfile::tempdir;

    #[tokio::test]
    async fn test_persist_google_login_grant_links_existing_session_with_calendar_scope() {
        let temp = tempdir().unwrap();
        let db = Database::connect(temp.path().join("auth_link.db")).await.unwrap();
        let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();

        let user = db.get_or_create_user("google:sub-a", "Alice").await.unwrap();
        db.create_session("sess-a", user.id, "HK1", None, None, 24.0)
            .await
            .unwrap();
        db.upsert_google_connection(
            "sess-a",
            &vault.encrypt("old-at"),
            &vault.encrypt("old-rt"),
            "Bearer",
            APP_CREATED_SCOPE,
            "2000-01-01T00:00:00Z",
        )
        .await
        .unwrap();
        db.set_google_connection_error("sess-a", Some("stale error"))
            .await
            .unwrap();

        persist_google_login_grant(
            &db,
            &vault,
            user.id,
            "sub-a",
            "alice@example.com",
            "new-at",
            "new-rt",
            LOGIN_SCOPE,
            "2099-01-01T00:00:00Z",
        )
        .await
        .unwrap();

        let grant = db.get_google_user_grant(user.id).await.unwrap().unwrap();
        assert_eq!(grant.sync_enabled, 1);

        let conn = db.get_google_connection("sess-a").await.unwrap().unwrap();
        assert_eq!(vault.decrypt(&conn.access_token_encrypted).unwrap(), "new-at");
        assert_eq!(vault.decrypt(&conn.refresh_token_encrypted).unwrap(), "new-rt");
        assert_eq!(conn.last_error, None);
    }

    #[tokio::test]
    async fn test_persist_google_login_grant_preserves_refresh_token_on_repeat_login() {
        let temp = tempdir().unwrap();
        let db = Database::connect(temp.path().join("auth_rt.db")).await.unwrap();
        let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();

        let user = db.get_or_create_user("google:sub-b", "Bob").await.unwrap();
        db.create_session("sess-b", user.id, "HK1", None, None, 24.0)
            .await
            .unwrap();

        persist_google_login_grant(
            &db,
            &vault,
            user.id,
            "sub-b",
            "bob@example.com",
            "at-1",
            "rt-initial",
            LOGIN_SCOPE,
            "2099-01-01T00:00:00Z",
        )
        .await
        .unwrap();

        // Second login where Google omits refresh_token
        persist_google_login_grant(
            &db,
            &vault,
            user.id,
            "sub-b",
            "bob@example.com",
            "at-2",
            "",
            LOGIN_SCOPE,
            "2099-02-01T00:00:00Z",
        )
        .await
        .unwrap();

        let grant = db.get_google_user_grant(user.id).await.unwrap().unwrap();
        let tokens = crate::google::extract_grant_tokens(&vault, &grant.credentials_encrypted).unwrap();
        assert_eq!(vault.decrypt(&tokens.access_token_encrypted).unwrap(), "at-2");
        assert_eq!(vault.decrypt(&tokens.refresh_token_encrypted).unwrap(), "rt-initial");

        let conn = db.get_google_connection("sess-b").await.unwrap().unwrap();
        assert_eq!(vault.decrypt(&conn.access_token_encrypted).unwrap(), "at-2");
        assert_eq!(vault.decrypt(&conn.refresh_token_encrypted).unwrap(), "rt-initial");
    }

    #[tokio::test]
    async fn test_persist_google_login_grant_respects_granular_opt_out() {
        let temp = tempdir().unwrap();
        let db = Database::connect(temp.path().join("auth_optout.db")).await.unwrap();
        let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();

        let user = db.get_or_create_user("google:sub-c", "Carol").await.unwrap();
        db.create_session("sess-c", user.id, "HK1", None, None, 24.0)
            .await
            .unwrap();

        persist_google_login_grant(
            &db,
            &vault,
            user.id,
            "sub-c",
            "carol@example.com",
            "at-only-id",
            "rt-only-id",
            "openid email profile",
            "2099-01-01T00:00:00Z",
        )
        .await
        .unwrap();

        let grant = db.get_google_user_grant(user.id).await.unwrap().unwrap();
        assert_eq!(grant.sync_enabled, 0);
        assert!(db.get_google_connection("sess-c").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_persist_google_login_grant_does_not_revive_revoked_refresh_token_after_disconnect() {
        let temp = tempdir().unwrap();
        let db = Database::connect(temp.path().join("auth_no_revive.db")).await.unwrap();
        let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();

        let user = db.get_or_create_user("google:sub-rev", "Rev").await.unwrap();
        persist_google_login_grant(
            &db,
            &vault,
            user.id,
            "sub-rev",
            "rev@example.com",
            "at-1",
            "rt-revoked",
            LOGIN_SCOPE,
            "2099-01-01T00:00:00Z",
        )
        .await
        .unwrap();

        // User disconnects Google Calendar -> sync_enabled = 0
        db.set_google_user_sync(user.id, false).await.unwrap();

        // Later re-login where Google omits refresh_token -> must NOT revive rt-revoked
        persist_google_login_grant(
            &db,
            &vault,
            user.id,
            "sub-rev",
            "rev@example.com",
            "at-2",
            "",
            LOGIN_SCOPE,
            "2099-02-01T00:00:00Z",
        )
        .await
        .unwrap();

        let grant = db.get_google_user_grant(user.id).await.unwrap().unwrap();
        let tokens = crate::google::extract_grant_tokens(&vault, &grant.credentials_encrypted).unwrap();
        assert_eq!(vault.decrypt(&tokens.refresh_token_encrypted).unwrap(), "");
    }

    #[tokio::test]
    async fn test_persist_google_login_grant_preserves_manually_connected_different_account() {
        let temp = tempdir().unwrap();
        let db = Database::connect(temp.path().join("auth_diff_acct.db")).await.unwrap();
        let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();

        let user = db.get_or_create_user("google:sub-a2", "Multi").await.unwrap();
        db.create_session("sess-multi", user.id, "HK1", None, None, 24.0)
            .await
            .unwrap();
        // User manually connected Google Account B to their session
        db.upsert_google_connection(
            "sess-multi",
            &vault.encrypt("acct-b-at"),
            &vault.encrypt("acct-b-rt"),
            "Bearer",
            APP_CREATED_SCOPE,
            "2099-01-01T00:00:00Z",
        )
        .await
        .unwrap();
        db.set_google_calendar_id("sess-multi", "acct-b-cal-id").await.unwrap();

        // User signs back in with Google Account A
        persist_google_login_grant(
            &db,
            &vault,
            user.id,
            "sub-a2",
            "a@example.com",
            "acct-a-at",
            "acct-a-rt",
            LOGIN_SCOPE,
            "2099-01-01T00:00:00Z",
        )
        .await
        .unwrap();

        // Account B's connection & calendar_id must NOT be clobbered by Account A
        let conn = db.get_google_connection("sess-multi").await.unwrap().unwrap();
        assert_eq!(conn.calendar_id.as_deref(), Some("acct-b-cal-id"));
        assert_eq!(vault.decrypt(&conn.refresh_token_encrypted).unwrap(), "acct-b-rt");
    }
}
