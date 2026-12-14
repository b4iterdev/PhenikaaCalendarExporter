use crate::crypto::TokenVault;
use crate::db::Database;
use crate::google::{authorization_url, GoogleCalendarService, GoogleOAuthConfig, APP_CREATED_SCOPE};
use crate::pages;
use crate::session::{pkce_challenge, random_token, SignedSessions, APP_COOKIE, GOOGLE_OAUTH_COOKIE};
use crate::sync::SyncEngine;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Form, Router};
use jsonwebtoken::{decode, decode_header, Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::sync::Arc;

pub const LOGIN_SCOPE: &str = "openid email profile https://www.googleapis.com/auth/calendar.app.created";
const GOOGLE_CERTS: &str = "https://www.googleapis.com/oauth2/v3/certs";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
const OIDC_COOKIE: &str = "phenikaa_oidc";

#[derive(Clone)]
pub struct WebState {
    pub config: crate::config::ServerConfig,
    pub database: Database,
    pub sync_engine: Arc<SyncEngine>,
    pub google: Option<GoogleCalendarService>,
    pub google_config: Option<GoogleOAuthConfig>,
    pub sessions: SignedSessions,
    pub vault: TokenVault,
    pub http: reqwest::Client,
    pub broker: crate::portal_login::LoginBroker,
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        let part = part.trim();
        if let Some(value) = part.strip_prefix(name) {
            if let Some(value) = value.strip_prefix('=') {
                return Some(value.to_string());
            }
        }
    }
    None
}

fn set_cookie(name: &str, value: &str, max_age: i64) -> String {
    format!("{name}={value}; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age={max_age}")
}

fn clear_cookie(name: &str) -> String {
    format!("{name}=; HttpOnly; Secure; SameSite=Lax; Path=/; Max-Age=0")
}

fn redirect(location: &str, cookies: &[String]) -> Response {
    let mut builder = Response::builder().status(StatusCode::SEE_OTHER).header(header::LOCATION, location);
    for cookie in cookies {
        builder = builder.header(header::SET_COOKIE, cookie);
    }
    builder.body(axum::body::Body::empty()).unwrap()
}

fn html_page(status: StatusCode, body: String) -> Response {
    (status, Html(body)).into_response()
}

fn esc(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

async fn identity(state: &WebState, headers: &HeaderMap) -> Option<Map<String, Value>> {
    let token = cookie_value(headers, APP_COOKIE)?;
    let claims = state.sessions.verify(&token)?;
    let mode = claims.get("auth_mode").and_then(|v| v.as_str()).unwrap_or("");
    let sub = claims.get("sub").and_then(|v| v.as_str())?;
    let user = state.database.find_user(sub).await.ok()??;
    if mode == "google" {
        let grant = state.database.get_google_user_grant(user.id).await.ok()??;
        let google_sub = claims.get("google_sub").and_then(|v| v.as_str())?;
        if grant.google_sub != google_sub {
            return None;
        }
        return Some(claims);
    }
    if mode == "oidc" {
        return Some(claims);
    }
    None
}

fn login_url(config: &GoogleOAuthConfig, state: &str, nonce: &str, challenge: &str) -> String {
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

pub async fn start_google_login(State(state): State<WebState>) -> Response {
    if state.config.auth_mode != "google" {
        return start_oidc_login(&state).await;
    }
    let Some(config) = &state.google_config else {
        return html_page(StatusCode::SERVICE_UNAVAILABLE, "Google login is not configured".into());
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
    redirect(
        &login_url(config, &oauth_state, &nonce, &challenge),
        &[set_cookie(GOOGLE_OAUTH_COOKIE, &transaction, 600)],
    )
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

async fn start_oidc_login(state: &WebState) -> Response {
    if state.config.oidc_issuer.is_empty()
        || state.config.oidc_client_id.is_empty()
        || state.config.oidc_redirect_uri.is_empty()
    {
        return html_page(StatusCode::SERVICE_UNAVAILABLE, "OIDC login is not configured".into());
    }
    let meta = match oidc_discovery(&state.http, &state.config.oidc_issuer).await {
        Ok(m) => m,
        Err(e) => return html_page(StatusCode::BAD_GATEWAY, esc(&e)),
    };
    let Some(auth_endpoint) = meta["authorization_endpoint"].as_str() else {
        return html_page(StatusCode::BAD_GATEWAY, "OIDC missing authorization_endpoint".into());
    };
    let oauth_state = random_token(24);
    let nonce = random_token(24);
    let verifier = random_token(48);
    let challenge = pkce_challenge(&verifier);
    let Ok(mut url) = reqwest::Url::parse(auth_endpoint) else {
        return html_page(StatusCode::BAD_GATEWAY, "invalid OIDC authorization_endpoint".into());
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
    redirect(url.as_str(), &[set_cookie(OIDC_COOKIE, &transaction, 600)])
}

pub async fn finish_oidc_login(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let Some(tx) = cookie_value(&headers, OIDC_COOKIE).and_then(|c| state.sessions.verify(&c)) else {
        return html_page(StatusCode::BAD_REQUEST, "invalid OIDC login callback".into());
    };
    if tx.get("purpose").and_then(|v| v.as_str()) != Some("oidc_login") {
        return html_page(StatusCode::BAD_REQUEST, "invalid OIDC login callback".into());
    }
    let expected_state = tx.get("state").and_then(|v| v.as_str()).unwrap_or("");
    if expected_state != query.state.as_deref().unwrap_or("") || query.error.is_some() {
        return redirect("/", &[clear_cookie(OIDC_COOKIE)]);
    }
    let Some(code) = query.code.as_deref() else {
        return redirect("/", &[clear_cookie(OIDC_COOKIE)]);
    };
    let verifier = tx.get("verifier").and_then(|v| v.as_str()).unwrap_or("");
    let nonce = tx.get("nonce").and_then(|v| v.as_str()).unwrap_or("");
    let meta = match oidc_discovery(&state.http, &state.config.oidc_issuer).await {
        Ok(m) => m,
        Err(e) => return html_page(StatusCode::BAD_GATEWAY, esc(&e)),
    };
    let token_endpoint = meta["token_endpoint"].as_str().unwrap_or("");
    let jwks_uri = meta["jwks_uri"].as_str().unwrap_or("");
    let res = state
        .http
        .post(token_endpoint)
        .basic_auth(&state.config.oidc_client_id, Some(&state.config.oidc_client_secret))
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
            Err(e) => return html_page(StatusCode::BAD_GATEWAY, esc(&e.to_string())),
        },
        Ok(r) => {
            let body = r.text().await.unwrap_or_default();
            return html_page(StatusCode::BAD_GATEWAY, esc(&format!("OIDC token exchange failed: {body}")));
        }
        Err(e) => return html_page(StatusCode::BAD_GATEWAY, esc(&e.to_string())),
    };
    let id_token = token["id_token"].as_str().unwrap_or("");
    let header = match decode_header(id_token) {
        Ok(h) => h,
        Err(e) => return html_page(StatusCode::BAD_GATEWAY, esc(&e.to_string())),
    };
    let Some(kid) = header.kid else {
        return html_page(StatusCode::BAD_GATEWAY, "OIDC id_token missing kid".into());
    };
    let jwks: Value = match state.http.get(jwks_uri).send().await {
        Ok(r) => r.json().await.unwrap_or(json!({})),
        Err(e) => return html_page(StatusCode::BAD_GATEWAY, esc(&e.to_string())),
    };
    let Some(jwk) = jwks["keys"]
        .as_array()
        .and_then(|arr| arr.iter().find(|k| k["kid"].as_str() == Some(kid.as_str())))
    else {
        return html_page(StatusCode::BAD_GATEWAY, "OIDC signing key not found".into());
    };
    let (Some(n), Some(e)) = (jwk["n"].as_str(), jwk["e"].as_str()) else {
        return html_page(StatusCode::BAD_GATEWAY, "OIDC jwk missing n/e".into());
    };
    let Ok(key) = DecodingKey::from_rsa_components(n, e) else {
        return html_page(StatusCode::BAD_GATEWAY, "OIDC invalid rsa key".into());
    };
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_audience(&[&state.config.oidc_client_id]);
    validation.set_issuer(&[state.config.oidc_issuer.trim_end_matches('/')]);
    let data = match decode::<Map<String, Value>>(id_token, &key, &validation) {
        Ok(d) => d,
        Err(e) => return html_page(StatusCode::BAD_GATEWAY, esc(&e.to_string())),
    };
    if data.claims.get("nonce").and_then(|v| v.as_str()).unwrap_or("") != nonce {
        return html_page(StatusCode::BAD_GATEWAY, "OIDC nonce did not match".into());
    }
    let subject = data.claims.get("sub").and_then(|v| v.as_str()).unwrap_or("");
    if subject.is_empty() {
        return html_page(StatusCode::BAD_GATEWAY, "OIDC id_token missing sub".into());
    }
    let name = data
        .claims
        .get("name")
        .and_then(|v| v.as_str())
        .or_else(|| data.claims.get("email").and_then(|v| v.as_str()))
        .unwrap_or(subject);
    let Ok(user) = state.database.get_or_create_user(subject, name).await else {
        return html_page(StatusCode::INTERNAL_SERVER_ERROR, "failed to create user".into());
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
            set_cookie(APP_COOKIE, &app_session, 8 * 60 * 60),
            clear_cookie(OIDC_COOKIE),
        ],
    )
}

#[derive(Deserialize)]
pub struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

pub async fn finish_google_login(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let Some(config) = &state.google_config else {
        return html_page(StatusCode::SERVICE_UNAVAILABLE, "Google login is not configured".into());
    };
    let Some(transaction) = cookie_value(&headers, GOOGLE_OAUTH_COOKIE)
        .and_then(|c| state.sessions.verify(&c))
    else {
        return html_page(StatusCode::BAD_REQUEST, "invalid Google login callback".into());
    };
    if transaction.get("purpose").and_then(|v| v.as_str()) != Some("google_login") {
        return html_page(StatusCode::BAD_REQUEST, "invalid Google login callback".into());
    }
    let expected_state = transaction.get("state").and_then(|v| v.as_str()).unwrap_or("");
    let got_state = query.state.as_deref().unwrap_or("");
    if expected_state != got_state || query.error.is_some() {
        return redirect("/", &[clear_cookie(GOOGLE_OAUTH_COOKIE)]);
    }
    let Some(code) = query.code.as_deref() else {
        return redirect("/", &[clear_cookie(GOOGLE_OAUTH_COOKIE)]);
    };
    let verifier = transaction.get("verifier").and_then(|v| v.as_str()).unwrap_or("");
    let nonce = transaction.get("nonce").and_then(|v| v.as_str()).unwrap_or("");
    let token = match exchange_login_code(&state.http, config, code, verifier).await {
        Ok(token) => token,
        Err(err) => return html_page(StatusCode::BAD_GATEWAY, esc(&err)),
    };
    let id_token = token.get("id_token").and_then(|v| v.as_str()).unwrap_or("");
    let claims = match verify_google_id_token(&state.http, id_token, &config.client_id, nonce).await {
        Ok(claims) => claims,
        Err(err) => return html_page(StatusCode::BAD_GATEWAY, esc(&err)),
    };
    let subject = claims.get("sub").and_then(|v| v.as_str()).unwrap_or("");
    if subject.is_empty() {
        return html_page(StatusCode::BAD_GATEWAY, "Google sign-in failed".into());
    }
    let email = claims.get("email").and_then(|v| v.as_str()).unwrap_or("");
    let name = claims
        .get("name")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(if email.is_empty() { subject } else { email });
    let access = token.get("access_token").and_then(|v| v.as_str()).unwrap_or("");
    if access.is_empty() {
        return html_page(StatusCode::BAD_GATEWAY, "Google did not return an access token".into());
    }
    let refresh = token.get("refresh_token").and_then(|v| v.as_str()).unwrap_or("");
    let scope = token.get("scope").and_then(|v| v.as_str()).unwrap_or("");
    let expires_in = token.get("expires_in").and_then(|v| v.as_i64()).unwrap_or(3600);
    let expires_at = (chrono::Utc::now() + chrono::Duration::seconds(expires_in)).to_rfc3339();
    let stored = json!({
        "access_token_encrypted": state.vault.encrypt(access),
        "refresh_token_encrypted": state.vault.encrypt(refresh),
        "has_refresh": !refresh.is_empty(),
        "scope": scope,
        "expires_at": expires_at,
    });
    let oidc_sub = format!("google:{subject}");
    let user = match state.database.get_or_create_user(&oidc_sub, name).await {
        Ok(user) => user,
        Err(err) => return html_page(StatusCode::INTERNAL_SERVER_ERROR, esc(&err.to_string())),
    };
    if let Err(err) = state
        .database
        .save_google_user_grant(user.id, subject, email, &state.vault.encrypt(&stored.to_string()))
        .await
    {
        return html_page(StatusCode::INTERNAL_SERVER_ERROR, esc(&err.to_string()));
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
            set_cookie(APP_COOKIE, &app_session, 8 * 60 * 60),
            clear_cookie(GOOGLE_OAUTH_COOKIE),
        ],
    )
}

async fn exchange_login_code(
    http: &reqwest::Client,
    config: &GoogleOAuthConfig,
    code: &str,
    verifier: &str,
) -> Result<Value, String> {
    let res = http
        .post(TOKEN_URL)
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
    let keys = certs["keys"].as_array().ok_or_else(|| "certs missing keys".to_string())?;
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
    let data = decode::<Map<String, Value>>(id_token, &key, &validation).map_err(|err| err.to_string())?;
    let got = data.claims.get("nonce").and_then(|v| v.as_str()).unwrap_or("");
    if got != nonce {
        return Err("Google nonce did not match".into());
    }
    Ok(data.claims)
}

pub async fn logout() -> Response {
    redirect("/", &[clear_cookie(APP_COOKIE)])
}

pub async fn dashboard(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some(claims) = identity(&state, &headers).await else {
        return Redirect::temporary("/auth/login").into_response();
    };
    let sub = claims.get("sub").and_then(|v| v.as_str()).unwrap_or("");
    let name = esc(claims.get("name").and_then(|v| v.as_str()).unwrap_or(sub));
    let csrf = esc(claims.get("csrf").and_then(|v| v.as_str()).unwrap_or(""));
    let user = match state.database.find_user(sub).await {
        Ok(Some(user)) => user,
        _ => return Redirect::temporary("/auth/login").into_response(),
    };
    let grant = state.database.get_google_user_grant(user.id).await.ok().flatten();
    let email = esc(grant.as_ref().map(|g| g.email.as_str()).unwrap_or(""));
    let session = state.database.get_session_by_owner(user.id).await.ok().flatten();
    let google_block = match &session {
        Some(session) => {
            let connected = state
                .database
                .get_google_connection(&session.id)
                .await
                .ok()
                .flatten()
                .is_some();
            let status = if connected { "Connected" } else { "Not connected" };
            let sid = esc(&session.id);
            format!(
                r#"<div class="session-section"><h3>Google Calendar</h3><p>{status}</p><div class="action-row"><a class="button button--primary" href="/auth/google/authorize?session_id={sid}">Connect Google Calendar</a><form method="post" action="/sessions/{sid}/sync"><input type="hidden" name="csrf" value="{csrf}"><button class="button button--quiet" type="submit">Sync now</button></form></div></div>"#
            )
        }
        None => String::new(),
    };
    let session_block = match &session {
        Some(session) => {
            let sid = esc(&session.id);
            let label = esc(&session.label);
            let status = esc(&session.status);
            let err = esc(session.last_sync_error.as_deref().unwrap_or(""));
            let last = esc(session.last_sync_at.as_deref().unwrap_or("never"));
            let console_link = if session.status == crate::db::STATUS_PENDING_LOGIN {
                format!(r#"<p><a class="button button--primary" href="/sessions/{sid}/login">Open sign-in console</a></p>"#)
            } else {
                String::new()
            };
            format!(
                r#"<article class="session-card"><div class="session-card__head"><h2>{label}</h2><span class="status">{status}</span></div><p>Last sync: {last}</p><p class="session-card__error">{err}</p>{console_link}{google_block}</article>"#
            )
        }
        None => format!(
            r#"<section class="setup-card"><h2>New session</h2><p>Paste the Phenikaa user id and token, or start the portal login. The login opens the student portal and stores the captured token. It needs the login script and a browser on this host.</p><form method="post" action="/sessions"><input type="hidden" name="csrf" value="{csrf}"><label>Name <input name="label" value="Phenikaa account"></label><label>User ID <input name="user_id" autocomplete="off"></label><label>Token JWT <input type="password" name="token" autocomplete="off"></label><button class="button button--primary" type="submit">Save session</button></form><form method="post" action="/sessions/portal-login"><input type="hidden" name="csrf" value="{csrf}"><button class="button button--quiet" type="submit">Sign in on the portal</button></form></section>"#
        ),
    };
    let body = format!(
        r#"<main><section class="page-heading"><h1>Dashboard</h1><p class="page-description">Signed in as {name}. Google account {email}.</p><form method="post" action="/auth/logout"><button class="button button--quiet" type="submit">Sign out</button></form></section>{session_block}</main>"#
    );
    let lang = crate::web::lang_from_headers(&headers);
    html_page(StatusCode::OK, pages::layout_lang("Dashboard", "dashboard", &body, lang))
}

#[derive(Deserialize)]
pub struct NewSessionForm {
    csrf: String,
    label: String,
    user_id: String,
    token: String,
}

pub async fn create_phenikaa_session(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(form): Form<NewSessionForm>,
) -> Response {
    let Some(claims) = identity(&state, &headers).await else {
        return Redirect::temporary("/auth/login").into_response();
    };
    let csrf = claims.get("csrf").and_then(|v| v.as_str()).unwrap_or("");
    if csrf.is_empty() || csrf != form.csrf {
        return html_page(StatusCode::FORBIDDEN, "invalid csrf".into());
    }
    let sub = claims.get("sub").and_then(|v| v.as_str()).unwrap_or("");
    let Some(user) = state.database.find_user(sub).await.ok().flatten() else {
        return Redirect::temporary("/auth/login").into_response();
    };
    let id = uuid::Uuid::new_v4().to_string();
    let (start, end) = crate::config::academic_year_range(None);
    if let Err(err) = state
        .database
        .create_session(
            &id,
            user.id,
            &form.label,
            Some(&start.to_string()),
            Some(&end.to_string()),
            24.0,
        )
        .await
    {
        return html_page(StatusCode::CONFLICT, esc(&err.to_string()));
    }
    let fingerprint = crate::crypto::token_fingerprint(Some(&form.token)).unwrap_or_default();
    if let Err(err) = state
        .database
        .update_session_credentials(&id, &form.user_id, &state.vault.encrypt(&form.token), &fingerprint)
        .await
    {
        return html_page(StatusCode::INTERNAL_SERVER_ERROR, esc(&err.to_string()));
    }
    Redirect::to("/dashboard").into_response()
}

#[derive(Deserialize)]
pub struct SyncForm {
    csrf: String,
}

pub async fn sync_now(
    State(state): State<WebState>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    Form(form): Form<SyncForm>,
) -> Response {
    let Some(claims) = identity(&state, &headers).await else {
        return Redirect::temporary("/auth/login").into_response();
    };
    let csrf = claims.get("csrf").and_then(|v| v.as_str()).unwrap_or("");
    if csrf != form.csrf {
        return html_page(StatusCode::FORBIDDEN, "invalid csrf".into());
    }
    state.sync_engine.request_sync(&session_id).await;
    Redirect::to("/dashboard").into_response()
}

#[derive(Deserialize)]
pub struct AuthorizeQuery {
    session_id: String,
}

pub async fn start_calendar_oauth(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(query): Query<AuthorizeQuery>,
) -> Response {
    let Some(claims) = identity(&state, &headers).await else {
        return Redirect::temporary("/auth/login").into_response();
    };
    let Some(config) = &state.google_config else {
        return html_page(StatusCode::SERVICE_UNAVAILABLE, "Google Calendar is not configured".into());
    };
    let sub = claims.get("sub").and_then(|v| v.as_str()).unwrap_or("");
    let Some(user) = state.database.find_user(sub).await.ok().flatten() else {
        return Redirect::temporary("/auth/login").into_response();
    };
    let Some(session) = state.database.get_session_by_id(&query.session_id).await.ok().flatten() else {
        return html_page(StatusCode::NOT_FOUND, "session not found".into());
    };
    if session.owner_user_id != user.id {
        return html_page(StatusCode::NOT_FOUND, "session not found".into());
    }
    let oauth_state = random_token(32);
    let mut tx = Map::new();
    tx.insert("purpose".into(), json!("google_calendar"));
    tx.insert("state".into(), json!(oauth_state));
    tx.insert("session_id".into(), json!(session.id));
    let transaction = state.sessions.create(&tx, Some(600));
    let url = authorization_url(config, &oauth_state);
    let _ = APP_CREATED_SCOPE;
    redirect(&url, &[set_cookie(GOOGLE_OAUTH_COOKIE, &transaction, 600)])
}

#[derive(Deserialize)]
pub struct PortalLoginForm {
    csrf: String,
}

pub async fn start_portal_login(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(form): Form<PortalLoginForm>,
) -> Response {
    let Some(claims) = identity(&state, &headers).await else {
        return Redirect::temporary("/auth/login").into_response();
    };
    let csrf = claims.get("csrf").and_then(|v| v.as_str()).unwrap_or("");
    if csrf.is_empty() || csrf != form.csrf {
        return html_page(StatusCode::FORBIDDEN, "invalid csrf".into());
    }
    let sub = claims.get("sub").and_then(|v| v.as_str()).unwrap_or("");
    let Some(user) = state.database.find_user(sub).await.ok().flatten() else {
        return Redirect::temporary("/auth/login").into_response();
    };
    if let Some(existing) = state.database.get_session_by_owner(user.id).await.ok().flatten() {
        return Redirect::to(&format!("/sessions/{}/login", existing.id)).into_response();
    }
    let id = uuid::Uuid::new_v4().to_string();
    let (start, end) = crate::config::academic_year_range(None);
    if let Err(err) = state
        .database
        .create_session(&id, user.id, "Phenikaa account", Some(&start.to_string()), Some(&end.to_string()), 24.0)
        .await
    {
        return html_page(StatusCode::CONFLICT, esc(&err.to_string()));
    }
    Redirect::to(&format!("/sessions/{id}/login")).into_response()
}

pub async fn login_console_page(
    State(state): State<WebState>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
) -> Response {
    let Some(claims) = identity(&state, &headers).await else {
        return Redirect::temporary("/auth/login").into_response();
    };
    let Some((sub, csrf)) = signed_in(&claims) else {
        return Redirect::temporary("/auth/login").into_response();
    };
    let Some(user) = state.database.find_user(sub).await.ok().flatten() else {
        return Redirect::temporary("/auth/login").into_response();
    };
    let Ok(Some(session)) = state.database.get_session_by_id(&session_id).await else {
        return html_page(StatusCode::NOT_FOUND, "session not found".into());
    };
    if session.owner_user_id != user.id {
        return html_page(StatusCode::NOT_FOUND, "session not found".into());
    }
    let profile = state.config.state_dir.join("profiles").join(&session.id);
    state.broker.start_stream(
        session.id.clone(),
        profile,
        state.database.clone(),
        state.vault.clone(),
        state.sync_engine.clone(),
    );
    let sid = esc(&session.id);
    let csrf_json = serde_json::to_string(csrf).unwrap_or_else(|_| "\"\"".into());
    let lang = crate::web::lang_from_headers(&headers);
    let body = format!(
        r#"<main class="signin-shell">
<section class="signin-console" aria-label="Phenikaa streamed sign-in">
<div class="signin-console__top"><span><span class="signin-kicker__dot"></span>Secure browser relay</span><span class="signin-console__lock">Private relay</span></div>
<div class="signin-frame"><img id="frame" src="/sessions/{sid}/stream" tabindex="0" alt="Phenikaa portal"></div>
<div class="signin-mobile-bar">
  <input type="text" id="mobile-input" class="signin-mobile-input" placeholder="Type username or password..." autocomplete="off">
  <button type="button" id="mobile-send" class="signin-mobile-btn signin-mobile-btn--primary">Send</button>
  <button type="button" id="mobile-tab" class="signin-mobile-btn">Tab</button>
  <button type="button" id="mobile-enter" class="signin-mobile-btn">Enter</button>
</div>
<div class="signin-console__bottom"><span id="status">Waiting for sign-in...</span></div>
</section>
</main>
<script>
const csrf={csrf_json},img=document.getElementById('frame');
function send(ev){{fetch('/sessions/{sid}/event',{{method:'POST',headers:{{'Content-Type':'application/json','X-CSRF-Token':csrf}},body:JSON.stringify(ev)}})}}
function sendClick(cx,cy){{const r=img.getBoundingClientRect();if(!r.width||!r.height)return;send({{type:'click',x:(cx-r.left)*img.naturalWidth/r.width,y:(cy-r.top)*img.naturalHeight/r.height}});img.focus();}}
img.onclick=e=>sendClick(e.clientX,e.clientY);
const mobileInput=document.getElementById('mobile-input');
const submitMobile=()=>{{if(mobileInput.value){{send({{type:'insert',text:mobileInput.value}});mobileInput.value='';}}}};
document.getElementById('mobile-send').onclick=submitMobile;
mobileInput.onkeydown=e=>{{if(e.key==='Enter'){{e.preventDefault();submitMobile();}}}};
document.getElementById('mobile-tab').onclick=()=>send({{type:'special',key:'Tab'}});
document.getElementById('mobile-enter').onclick=()=>send({{type:'special',key:'Enter'}});
document.onkeydown=e=>{{if(document.activeElement===mobileInput)return;if(['Shift','Control','Alt','Meta','CapsLock'].includes(e.key))return;e.preventDefault();send(e.key.length===1?{{type:'char',key:e.key}}:{{type:'special',key:e.key}});}};
document.onpaste=e=>{{const t=e.clipboardData.getData('text');if(t)send({{type:'insert',text:t}});}};
setInterval(async()=>{{const r=await fetch('/sessions/{sid}/status.json');if(!r.ok)return;const s=await r.json();document.getElementById('status').textContent=s.status;if(s.status==='active')location='/dashboard';}},1500);
</script>"#
    );
    html_page(StatusCode::OK, pages::layout_lang("Phenikaa sign-in", "dashboard", &body, lang))
}

pub async fn stream_mjpeg(
    State(state): State<WebState>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
) -> Response {
    let Some(claims) = identity(&state, &headers).await else {
        return html_page(StatusCode::UNAUTHORIZED, "authentication required".into());
    };
    let sub = claims.get("sub").and_then(|v| v.as_str()).unwrap_or("");
    let Some(user) = state.database.find_user(sub).await.ok().flatten() else {
        return html_page(StatusCode::UNAUTHORIZED, "authentication required".into());
    };
    let Ok(Some(session)) = state.database.get_session_by_id(&session_id).await else {
        return html_page(StatusCode::NOT_FOUND, "session not found".into());
    };
    if session.owner_user_id != user.id {
        return html_page(StatusCode::NOT_FOUND, "session not found".into());
    }
    let Some(attempt) = state.broker.get_attempt(&session_id) else {
        return html_page(StatusCode::NOT_FOUND, "no active login".into());
    };
    let mut rx = attempt.subscribe_frames();
    let mut fin = attempt.subscribe_finished();

    let (tx, body_rx) = tokio::sync::mpsc::channel::<Result<axum::body::Bytes, std::io::Error>>(8);
    tokio::spawn(async move {
        let mut last_seq = 0u64;
        loop {
            if *fin.borrow() {
                break;
            }
            let frame = rx.borrow().clone();
            if let Some((seq, jpeg)) = frame {
                if seq != last_seq {
                    last_seq = seq;
                    let header = format!(
                        "--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                        jpeg.len()
                    );
                    let mut chunk = Vec::with_capacity(header.len() + jpeg.len() + 2);
                    chunk.extend_from_slice(header.as_bytes());
                    chunk.extend_from_slice(&jpeg);
                    chunk.extend_from_slice(b"\r\n");
                    if tx.send(Ok(axum::body::Bytes::from(chunk))).await.is_err() {
                        break;
                    }
                }
            }
            tokio::select! {
                res = rx.changed() => { if res.is_err() { break; } }
                _ = fin.changed() => { if *fin.borrow() { break; } }
                _ = tokio::time::sleep(std::time::Duration::from_secs(15)) => {}
            }
        }
    });
    let body = axum::body::Body::from_stream(StreamFromChannel(body_rx));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "multipart/x-mixed-replace; boundary=frame")
        .header(header::CACHE_CONTROL, "no-store, no-cache, must-revalidate, max-age=0")
        .header("X-Accel-Buffering", "no")
        .body(body)
        .unwrap()
}

struct StreamFromChannel(tokio::sync::mpsc::Receiver<Result<axum::body::Bytes, std::io::Error>>);

impl futures_util::Stream for StreamFromChannel {
    type Item = Result<axum::body::Bytes, std::io::Error>;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

pub async fn push_stream_event(
    State(state): State<WebState>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    let Some(claims) = identity(&state, &headers).await else {
        return html_page(StatusCode::UNAUTHORIZED, "authentication required".into());
    };
    let csrf = claims.get("csrf").and_then(|v| v.as_str()).unwrap_or("");
    let got_csrf = headers.get("x-csrf-token").and_then(|v| v.to_str().ok()).unwrap_or("");
    if csrf.is_empty() || csrf != got_csrf {
        return html_page(StatusCode::FORBIDDEN, "invalid csrf".into());
    }
    let Some(attempt) = state.broker.get_attempt(&session_id) else {
        return html_page(StatusCode::NOT_FOUND, "no active login".into());
    };
    if attempt.push_event(&body) {
        (StatusCode::OK, axum::Json(json!({ "ok": true }))).into_response()
    } else {
        html_page(StatusCode::BAD_REQUEST, "invalid event".into())
    }
}

pub async fn session_status_json(
    State(state): State<WebState>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
) -> Response {
    let Some(claims) = identity(&state, &headers).await else {
        return html_page(StatusCode::UNAUTHORIZED, "authentication required".into());
    };
    let sub = claims.get("sub").and_then(|v| v.as_str()).unwrap_or("");
    let Some(user) = state.database.find_user(sub).await.ok().flatten() else {
        return html_page(StatusCode::UNAUTHORIZED, "authentication required".into());
    };
    let Ok(Some(session)) = state.database.get_session_by_id(&session_id).await else {
        return html_page(StatusCode::NOT_FOUND, "session not found".into());
    };
    if session.owner_user_id != user.id {
        return html_page(StatusCode::NOT_FOUND, "session not found".into());
    }
    (
        StatusCode::OK,
        axum::Json(json!({
            "id": session.id,
            "status": session.status,
            "last_sync_at": session.last_sync_at,
            "last_sync_status": session.last_sync_status,
            "token_fingerprint": session.token_fingerprint,
        })),
    )
        .into_response()
}

fn signed_in<'a>(claims: &'a Map<String, Value>) -> Option<(&'a str, &'a str)> {
    let csrf = claims.get("csrf").and_then(|v| v.as_str()).unwrap_or("");
    let sub = claims.get("sub").and_then(|v| v.as_str()).unwrap_or("");
    if csrf.is_empty() || sub.is_empty() {
        None
    } else {
        Some((sub, csrf))
    }
}

pub async fn settings_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some(claims) = identity(&state, &headers).await else {
        return Redirect::temporary("/auth/login").into_response();
    };
    let Some((sub, csrf)) = signed_in(&claims) else {
        return Redirect::temporary("/auth/login").into_response();
    };
    let csrf = esc(csrf);
    let Some(user) = state.database.find_user(sub).await.ok().flatten() else {
        return Redirect::temporary("/auth/login").into_response();
    };
    let grant = state.database.get_google_user_grant(user.id).await.ok().flatten();
    let sync_on = grant.as_ref().map(|g| g.sync_enabled != 0).unwrap_or(false);
    let sync_form = if sync_on {
        format!(r#"<form method="post" action="/account/google/pause"><input type="hidden" name="csrf" value="{csrf}"><button class="button button--quiet" type="submit">Pause Google sync</button></form>"#)
    } else {
        format!(r#"<form method="post" action="/account/google/resume"><input type="hidden" name="csrf" value="{csrf}"><button class="button button--primary" type="submit">Resume Google sync</button></form>"#)
    };
    let session = state.database.get_session_by_owner(user.id).await.ok().flatten();
    let session_block = match &session {
        Some(session) => {
            let sid = esc(&session.id);
            let label = esc(&session.label);
            let range_start = esc(session.range_start.as_deref().unwrap_or(""));
            let range_end = esc(session.range_end.as_deref().unwrap_or(""));
            let interval = session.sync_interval_hours.unwrap_or(24.0);
            format!(
                r#"<section class="settings-card"><h2>Phenikaa session</h2><p>{label}</p><form method="post" action="/sessions/{sid}/range" class="export-form"><input type="hidden" name="csrf" value="{csrf}"><label>Label <input name="label" value="{label}"></label><div class="date-row"><label>From <input type="date" name="range_start" value="{range_start}"></label><label>To <input type="date" name="range_end" value="{range_end}"></label></div><label>Sync interval (hours) <input type="number" step="0.5" min="1" name="sync_interval_hours" value="{interval}"></label><button class="button button--primary" type="submit">Save range</button></form><form method="post" action="/sessions/{sid}/google/disconnect"><input type="hidden" name="csrf" value="{csrf}"><button class="button button--quiet" type="submit">Disconnect Google Calendar</button></form></section>"#
            )
        }
        None => r#"<section class="settings-card"><h2>Phenikaa session</h2><p>No session connected.</p></section>"#.to_string(),
    };
    let body = format!(
        r#"<main><section class="page-heading"><h1>Settings</h1></section>{session_block}<section class="settings-card"><h2>Google sync</h2><p>Pause stops scheduled sync. It does not revoke Google access and it does not change the calendar in Google.</p>{sync_form}</section><section class="settings-card"><h2>Delete account</h2><p>Deletes this app account, the Phenikaa session, and revokes the stored Google connection. Type DELETE to confirm.</p><form method="post" action="/account/delete" class="export-form"><input type="hidden" name="csrf" value="{csrf}"><label>Phenikaa Learning Calendar in Google <select name="calendar_action"><option value="keep">Keep calendar and events</option><option value="hide">Hide from calendar list</option><option value="delete">Permanently delete calendar</option></select></label><label>Type DELETE <input name="confirmation" autocomplete="off" required></label><button class="button button--danger" type="submit">Delete account</button></form></section></main>"#
    );
    let lang = crate::web::lang_from_headers(&headers);
    html_page(StatusCode::OK, pages::layout_lang("Settings", "settings", &body, lang))
}

#[derive(Deserialize)]
pub struct CsrfForm {
    csrf: String,
}

async fn require_csrf(state: &WebState, headers: &HeaderMap, csrf: &str) -> Result<crate::db::User, Response> {
    let Some(claims) = identity(state, headers).await else {
        return Err(Redirect::temporary("/auth/login").into_response());
    };
    let expected = claims.get("csrf").and_then(|v| v.as_str()).unwrap_or("");
    if expected.is_empty() || expected != csrf {
        return Err(html_page(StatusCode::FORBIDDEN, "invalid csrf".into()));
    }
    let sub = claims.get("sub").and_then(|v| v.as_str()).unwrap_or("");
    match state.database.find_user(sub).await.ok().flatten() {
        Some(user) => Ok(user),
        None => Err(Redirect::temporary("/auth/login").into_response()),
    }
}

pub async fn pause_google(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(form): Form<CsrfForm>,
) -> Response {
    let user = match require_csrf(&state, &headers, &form.csrf).await {
        Ok(user) => user,
        Err(resp) => return resp,
    };
    let _ = state.database.set_google_user_sync(user.id, false).await;
    Redirect::to("/settings").into_response()
}

pub async fn resume_google(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(form): Form<CsrfForm>,
) -> Response {
    let user = match require_csrf(&state, &headers, &form.csrf).await {
        Ok(user) => user,
        Err(resp) => return resp,
    };
    let _ = state.database.set_google_user_sync(user.id, true).await;
    if let Ok(Some(session)) = state.database.get_session_by_owner(user.id).await {
        if session.status == crate::db::STATUS_ACTIVE {
            state.sync_engine.request_sync(&session.id).await;
        }
    }
    Redirect::to("/settings").into_response()
}

pub async fn disconnect_google(
    State(state): State<WebState>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    Form(form): Form<CsrfForm>,
) -> Response {
    let user = match require_csrf(&state, &headers, &form.csrf).await {
        Ok(user) => user,
        Err(resp) => return resp,
    };
    let Ok(Some(session)) = state.database.get_session_by_id(&session_id).await else {
        return html_page(StatusCode::NOT_FOUND, "session not found".into());
    };
    if session.owner_user_id != user.id {
        return html_page(StatusCode::NOT_FOUND, "session not found".into());
    }
    if let Ok(Some(conn)) = state.database.get_google_connection(&session_id).await {
        let tok = state
            .vault
            .decrypt(&conn.refresh_token_encrypted)
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| state.vault.decrypt(&conn.access_token_encrypted).ok());
        if let Some(t) = tok {
            let _ = state.http.post(REVOKE_URL).form(&[("token", t.as_str())]).send().await;
        }
    }
    let _ = state.database.delete_google_connection(&session_id).await;
    Redirect::to("/settings").into_response()
}

#[derive(Deserialize)]
pub struct DeleteAccountForm {
    csrf: String,
    confirmation: String,
    #[serde(default)]
    calendar_action: String,
}

async fn remove_account_calendar(state: &WebState, session_id: &str, action: &str) {
    let Some(gsync) = &state.google else { return; };
    let Ok(Some(conn)) = state.database.get_google_connection(session_id).await else { return; };
    let Some(cal_id) = conn.calendar_id.as_deref().filter(|s| !s.is_empty() && *s != "primary") else {
        return;
    };
    let Ok(access_token) = gsync.get_valid_access_token(session_id, &conn).await else { return; };
    let url = if action == "hide" {
        format!("https://www.googleapis.com/calendar/v3/users/me/calendarList/{cal_id}")
    } else {
        format!("https://www.googleapis.com/calendar/v3/calendars/{cal_id}")
    };
    let _ = state.http.delete(&url).bearer_auth(&access_token).send().await;
}

pub async fn delete_account(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(form): Form<DeleteAccountForm>,
) -> Response {
    let user = match require_csrf(&state, &headers, &form.csrf).await {
        Ok(user) => user,
        Err(resp) => return resp,
    };
    if form.confirmation != "DELETE" {
        return html_page(StatusCode::BAD_REQUEST, "type DELETE to confirm account deletion".into());
    }
    let action = if form.calendar_action.is_empty() { "keep" } else { form.calendar_action.as_str() };
    if !matches!(action, "keep" | "hide" | "delete") {
        return html_page(StatusCode::BAD_REQUEST, "unknown calendar action".into());
    }
    if let Ok(Some(session)) = state.database.get_session_by_owner(user.id).await {
        if action == "hide" || action == "delete" {
            remove_account_calendar(&state, &session.id, action).await;
        }
        let _ = state.database.delete_google_connection(&session.id).await;
        let _ = state.database.delete_session(&session.id, user.id).await;
        let _ = std::fs::remove_dir_all(state.config.exports_dir().join(&session.id));
        let _ = std::fs::remove_dir_all(state.config.state_dir.join("profiles").join(&session.id));
    }
    if let Ok(Some(grant)) = state.database.get_google_user_grant(user.id).await {
        if let Ok(raw) = state.vault.decrypt(&grant.credentials_encrypted) {
            if let Ok(creds) = serde_json::from_str::<Value>(&raw) {
                let enc = if creds["has_refresh"].as_bool() == Some(true) {
                    creds["refresh_token_encrypted"].as_str()
                } else {
                    creds["access_token_encrypted"].as_str()
                };
                if let Some(tok) = enc.and_then(|e| state.vault.decrypt(e).ok()) {
                    let _ = state.http.post(REVOKE_URL).form(&[("token", tok.as_str())]).send().await;
                }
            }
        }
    }
    let _ = state.database.delete_user(user.id).await;
    redirect("/", &[clear_cookie(APP_COOKIE)])
}

pub async fn developers_page(State(state): State<WebState>, headers: HeaderMap) -> Response {
    let Some(claims) = identity(&state, &headers).await else {
        return Redirect::temporary("/auth/login").into_response();
    };
    let Some((sub, csrf)) = signed_in(&claims) else {
        return Redirect::temporary("/auth/login").into_response();
    };
    let csrf = esc(csrf);
    let Some(user) = state.database.find_user(sub).await.ok().flatten() else {
        return Redirect::temporary("/auth/login").into_response();
    };
    let tokens = state.database.list_api_tokens(user.id).await.unwrap_or_default();
    let rows = if tokens.is_empty() {
        "<p>No API tokens yet.</p>".to_string()
    } else {
        tokens
            .iter()
            .map(|token| {
                let name = esc(token["name"].as_str().unwrap_or(""));
                let prefix = esc(token["prefix"].as_str().unwrap_or(""));
                let id = esc(token["id"].as_str().unwrap_or(""));
                format!(r#"<li><strong>{name}</strong> <code>{prefix}</code> <form method="post" action="/developers/tokens/{id}/revoke"><input type="hidden" name="csrf" value="{csrf}"><button class="button button--quiet" type="submit">Revoke</button></form></li>"#)
            })
            .collect::<Vec<_>>()
            .join("")
    };
    let body = format!(
        r#"<main><section class="page-heading"><h1>Developers</h1><p class="page-description">API tokens for programmatic access.</p></section><section class="settings-card"><h2>Create token</h2><form method="post" action="/developers/tokens" class="export-form"><input type="hidden" name="csrf" value="{csrf}"><label>Name <input name="name" placeholder="My script" maxlength="100" required></label><label>Scopes (space-separated) <input name="scopes" value="me:read sessions:read events:read"></label><button class="button button--primary" type="submit">Create token</button></form></section><section class="settings-card"><h2>Tokens</h2><ul>{rows}</ul><p><a href="/api/v1/openapi.json">OpenAPI</a></p></section></main>"#
    );
    let lang = crate::web::lang_from_headers(&headers);
    html_page(StatusCode::OK, pages::layout_lang("Developers", "developers", &body, lang))
}

#[derive(Deserialize)]
pub struct CreateTokenForm {
    csrf: String,
    name: String,
    #[serde(default)]
    scopes: String,
}

pub async fn create_token_form(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(form): Form<CreateTokenForm>,
) -> Response {
    let user = match require_csrf(&state, &headers, &form.csrf).await {
        Ok(user) => user,
        Err(resp) => return resp,
    };
    let name = form.name.trim();
    if name.len() > 100 {
        return html_page(StatusCode::BAD_REQUEST, "Token name must be at most 100 characters.".into());
    }
    let allowed = [
        "me:read",
        "tokens:read",
        "tokens:write",
        "sessions:read",
        "sessions:write",
        "events:read",
        "sync:write",
    ];
    let mut scopes: Vec<String> = form
        .scopes
        .split_whitespace()
        .map(|s| s.to_string())
        .collect();
    if scopes.is_empty() {
        scopes.push("me:read".into());
    }
    if scopes.iter().any(|s| !allowed.contains(&s.as_str())) {
        return html_page(StatusCode::BAD_REQUEST, "Unsupported scope requested.".into());
    }
    scopes.sort();
    scopes.dedup();
    let secret = format!("phk_{}", random_token(32));
    let token_id = random_token(12);
    use sha2::{Digest, Sha256};
    let hash = format!("{:x}", Sha256::digest(secret.as_bytes()));
    let scope_str = scopes.join(" ");
    if let Err(err) = state
        .database
        .create_api_token(&token_id, user.id, &hash, &secret[..12], name, &scope_str)
        .await
    {
        return html_page(StatusCode::INTERNAL_SERVER_ERROR, esc(&err.to_string()));
    }
    let lang = crate::web::lang_from_headers(&headers);
    let body = format!(
        r#"<main><section class="page-heading"><h1>Token created</h1><p class="page-description">Copy this secret now. It will not be shown again.</p></section><section class="settings-card"><p><code>{}</code></p><p><a class="button button--primary" href="/developers">Back to Developers</a></p></section></main>"#,
        esc(&secret)
    );
    html_page(StatusCode::OK, pages::layout_lang("Developers", "developers", &body, lang))
}

#[derive(Deserialize)]
pub struct UpdateRangeForm {
    csrf: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    range_start: String,
    #[serde(default)]
    range_end: String,
    #[serde(default)]
    sync_interval_hours: Option<f64>,
}

pub async fn update_session_range_form(
    State(state): State<WebState>,
    headers: HeaderMap,
    axum::extract::Path(session_id): axum::extract::Path<String>,
    Form(form): Form<UpdateRangeForm>,
) -> Response {
    let user = match require_csrf(&state, &headers, &form.csrf).await {
        Ok(user) => user,
        Err(resp) => return resp,
    };
    let label = if form.label.trim().is_empty() { None } else { Some(form.label.trim()) };
    let start = if form.range_start.trim().is_empty() { None } else { Some(form.range_start.trim()) };
    let end = if form.range_end.trim().is_empty() { None } else { Some(form.range_end.trim()) };
    if let (Some(s), Some(e)) = (start, end) {
        let Ok(sd) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") else {
            return html_page(StatusCode::BAD_REQUEST, "Invalid range_start date".into());
        };
        let Ok(ed) = chrono::NaiveDate::parse_from_str(e, "%Y-%m-%d") else {
            return html_page(StatusCode::BAD_REQUEST, "Invalid range_end date".into());
        };
        if sd > ed {
            return html_page(StatusCode::BAD_REQUEST, "Start date must not be after end date".into());
        }
    }
    let _ = state
        .database
        .update_session_range(&session_id, user.id, start, end, form.sync_interval_hours, label)
        .await;
    Redirect::to("/settings").into_response()
}

#[derive(Deserialize)]
pub struct LanguageQuery {
    lang: String,
    #[serde(rename = "return")]
    return_to: Option<String>,
}

pub async fn set_language(Query(query): Query<LanguageQuery>) -> Response {
    if query.lang != "en" && query.lang != "vi" {
        return html_page(StatusCode::BAD_REQUEST, "unsupported language".into());
    }
    let target = match query.return_to.as_deref() {
        Some(t @ ("/" | "/dashboard" | "/about" | "/settings" | "/developers" | "/privacy" | "/terms")) => t,
        _ => "/",
    };
    let cookie = format!(
        "phenikaa_lang={}; HttpOnly; SameSite=Lax; Path=/; Max-Age=31536000",
        query.lang
    );
    redirect(target, &[cookie])
}

#[derive(Deserialize, Default)]
pub struct QuickExportForm {
    #[serde(default)]
    user_id: String,
    #[serde(default)]
    token_jwt: String,
    #[serde(default)]
    range_start: String,
    #[serde(default)]
    range_end: String,
    #[serde(default)]
    format: String,
    #[serde(default)]
    html_content: String,
}

fn build_zip_bundle(dir: &std::path::Path) -> Result<Vec<u8>, std::io::Error> {
    use std::io::Write;
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for name in ["calendar.ics", "calendar.xlsx", "calendar.json"] {
            let p = dir.join(name);
            if p.is_file() {
                let data = std::fs::read(&p)?;
                zip.start_file(name, opts).map_err(std::io::Error::other)?;
                zip.write_all(&data)?;
            }
        }
        zip.finish().map_err(std::io::Error::other)?;
    }
    Ok(buf.into_inner())
}

pub async fn quick_export(req: axum::extract::Request) -> Response {
    use axum::extract::FromRequest;
    let ct = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let mut form = QuickExportForm::default();
    if ct.starts_with("multipart/form-data") {
        let Ok(mut mp) = axum::extract::Multipart::from_request(req, &()).await else {
            return html_page(StatusCode::BAD_REQUEST, "invalid multipart form".into());
        };
        while let Ok(Some(field)) = mp.next_field().await {
            let name = field.name().unwrap_or("").to_string();
            let Ok(bytes) = field.bytes().await else { continue; };
            let text = String::from_utf8_lossy(&bytes).to_string();
            match name.as_str() {
                "user_id" => form.user_id = text,
                "token_jwt" => form.token_jwt = text,
                "range_start" => form.range_start = text,
                "range_end" => form.range_end = text,
                "format" => form.format = text,
                "html_file" => {
                    if !text.trim().is_empty() {
                        form.html_content = text;
                    }
                }
                _ => {}
            }
        }
    } else {
        let Ok(Form(parsed)) = Form::<QuickExportForm>::from_request(req, &()).await else {
            return html_page(StatusCode::BAD_REQUEST, "invalid export form".into());
        };
        form = parsed;
    }

    let session = if !form.html_content.trim().is_empty() {
        match phenikaa_core::crypto::parse_bootstrap_html(&form.html_content) {
            Ok(s) => s,
            Err(e) => {
                return html_page(
                    StatusCode::BAD_REQUEST,
                    format!("saved HTML does not contain valid Phenikaa session data: {}", esc(&e.to_string())),
                )
            }
        }
    } else {
        if form.user_id.trim().is_empty() || form.token_jwt.trim().is_empty() {
            return html_page(
                StatusCode::BAD_REQUEST,
                "provide either saved HTML or user_id and token_jwt".into(),
            );
        }
        phenikaa_core::crypto::BootstrapSession {
            user_id: form.user_id.trim().to_string(),
            token_jwt: form.token_jwt.trim().to_string(),
            root_path: None,
            extra: std::collections::HashMap::new(),
        }
    };

    let (default_start, default_end) = crate::config::academic_year_range(None);
    let start = chrono::NaiveDate::parse_from_str(form.range_start.trim(), "%Y-%m-%d").unwrap_or(default_start);
    let end = chrono::NaiveDate::parse_from_str(form.range_end.trim(), "%Y-%m-%d").unwrap_or(default_end);
    if start > end {
        return html_page(StatusCode::BAD_REQUEST, "Start date must not be after end date".into());
    }
    let ext = match form.format.as_str() {
        "json" => "json",
        "xlsx" => "xlsx",
        "zip" => "zip",
        _ => "ics",
    };
    let dir = std::env::temp_dir().join(format!("phenikaa-webexport-{}", uuid::Uuid::new_v4()));
    let res = phenikaa_core::client::export_calendar_files(&session, start, end, &dir, "calendar", "Phenikaa", None).await;
    let response = match res {
        Ok(_) => {
            let bytes_res = if ext == "zip" {
                build_zip_bundle(&dir)
            } else {
                std::fs::read(dir.join(format!("calendar.{ext}")))
            };
            match bytes_res {
                Ok(bytes) => {
                    let (mime, fname) = match ext {
                        "zip" => ("application/zip", "phenikaa-calendar.zip"),
                        "json" => ("application/json; charset=utf-8", "calendar.json"),
                        "xlsx" => ("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", "calendar.xlsx"),
                        _ => ("text/calendar; charset=utf-8", "calendar.ics"),
                    };
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, mime)
                        .header(header::CONTENT_DISPOSITION, format!(r#"attachment; filename="{fname}""#))
                        .header(header::CACHE_CONTROL, "no-store")
                        .body(axum::body::Body::from(bytes))
                        .unwrap()
                }
                Err(e) => html_page(StatusCode::INTERNAL_SERVER_ERROR, esc(&e.to_string())),
            }
        }
        Err(e) => html_page(StatusCode::BAD_GATEWAY, esc(&e.to_string())),
    };
    let _ = std::fs::remove_dir_all(&dir);
    response
}

pub async fn revoke_token_form(
    State(state): State<WebState>,
    headers: HeaderMap,
    axum::extract::Path(token_id): axum::extract::Path<String>,
    Form(form): Form<CsrfForm>,
) -> Response {
    let user = match require_csrf(&state, &headers, &form.csrf).await {
        Ok(user) => user,
        Err(resp) => return resp,
    };
    let _ = state.database.revoke_api_token(user.id, &token_id).await;
    Redirect::to("/developers").into_response()
}

pub fn ui_router(state: WebState) -> Router {
    Router::new()
        .route("/auth/login", get(start_google_login))
        .route("/auth/callback", get(finish_oidc_login))
        .route("/auth/google/callback", get(finish_google_login))
        .route("/auth/logout", post(logout))
        .route("/auth/google/authorize", get(start_calendar_oauth))
        .route("/language", get(set_language))
        .route("/export", post(quick_export))
        .route("/dashboard", get(dashboard))
        .route("/settings", get(settings_page))
        .route("/developers", get(developers_page))
        .route("/developers/tokens", post(create_token_form))
        .route("/developers/tokens/{id}/revoke", post(revoke_token_form))
        .route("/account/google/pause", post(pause_google))
        .route("/account/google/resume", post(resume_google))
        .route("/account/delete", post(delete_account))
        .route("/sessions/{id}/range", post(update_session_range_form))
        .route("/sessions/{id}/google/disconnect", post(disconnect_google))
        .route("/sessions/{id}/login", get(login_console_page))
        .route("/sessions/{id}/stream", get(stream_mjpeg))
        .route("/sessions/{id}/event", post(push_stream_event))
        .route("/sessions/{id}/status.json", get(session_status_json))
        .route("/sessions", post(create_phenikaa_session))
        .route("/sessions/portal-login", post(start_portal_login))
        .route("/sessions/{id}/sync", post(sync_now))
        .with_state(state)
}
