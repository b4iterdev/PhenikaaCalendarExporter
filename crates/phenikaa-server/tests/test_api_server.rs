use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use phenikaa_server::{
    create_app, Database, ServerConfig, SyncEngine, TokenVault,
};
use std::sync::Arc;
use tempfile::tempdir;
use tower::ServiceExt;

#[tokio::test]
async fn test_health_and_session_routes() {
    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.auth_mode = "disabled".to_string();
    config.state_dir = temp.path().to_path_buf();
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let sync_engine = Arc::new(SyncEngine::new(config.clone(), database.clone(), vault, None));

    let app = create_app(config, database, sync_engine, None);

    // 1. Health check & security headers
    let req = Request::builder()
        .uri("/api/v1/health")
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers().get("x-frame-options").unwrap(), "DENY");
    assert_eq!(res.headers().get("x-content-type-options").unwrap(), "nosniff");
    assert!(res.headers().get("content-security-policy").is_some());

    let body = res.into_body().collect().await.unwrap().to_bytes();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["ok"], true);
    assert_eq!(json["data"]["status"], "ok");

    // 2. Landing page (VI default + EN query)
    let req = Request::builder().uri("/").body(Body::empty()).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers().get("cache-control").unwrap(), "no-store");
    let body = String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(body.contains("Xuất lịch nhanh"));
    assert!(body.contains("student.eduone.edu.vn"));
    assert!(body.contains(".auth.json"));
    assert!(body.contains("name=\"email\""));
    assert!(body.contains("name=\"password\""));

    let req = Request::builder().uri("/?lang=en").body(Body::empty()).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(body.contains("Quick export"));

    // 3. Public & workspace pages (/about, /dashboard, /developers, /settings, /privacy, /terms)
    for path in ["/about", "/dashboard", "/developers", "/settings", "/privacy", "/terms"] {
        let req = Request::builder().uri(path).body(Body::empty()).unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::OK, "expected 200 for {path}");
        assert_eq!(res.headers().get("cache-control").unwrap(), "no-store");
    }

    // 3b. Dashboard create session flow
    let req = Request::builder()
        .method("POST")
        .uri("/dashboard/sessions")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("label=HK1+2026&range_start=2026-08-01&range_end=2027-07-31&sync_interval_hours=24"))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers().get("location").unwrap(), "/dashboard");

    let req = Request::builder().uri("/dashboard").body(Body::empty()).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let dash_body = String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(dash_body.contains("HK1 2026"));
    assert!(dash_body.contains("js-delete-session"));
    assert!(dash_body.contains("js-auth-file"));
    assert!(dash_body.contains("/login"));
    assert!(!dash_body.contains("name=\"sync_interval_hours\""));
    assert!(dash_body.contains("js-creds-form"));
    assert!(dash_body.contains("js-bookmarklet-link"));
    assert!(dash_body.contains("#eduone-connect="));

    // 3c. Developers page renders Token Manager and escapes XSS in token names
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/tokens")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"name":"<script>alert(1)</script>","scopes":["me:read"]}"#))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);

    let req = Request::builder().uri("/developers").body(Body::empty()).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let dev_body = String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(dev_body.contains("create-token-form"));
    assert!(dev_body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(!dev_body.contains("<script>alert(1)</script>"));

    // 3d. Settings danger zone: wrong confirmation rejected, DELETE clears workspace
    let req = Request::builder()
        .method("POST")
        .uri("/account/delete")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("confirmation=nope"))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let req = Request::builder()
        .method("POST")
        .uri("/account/delete")
        .header("content-type", "application/x-www-form-urlencoded")
        .body(Body::from("confirmation=DELETE"))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers().get("location").unwrap(), "/settings");

    // 4. Language switch cookie & open-redirect guard
    let req = Request::builder()
        .uri("/language?lang=en&next=//evil.example")
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers().get("location").unwrap(), "/");
    assert!(res
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .contains("phenikaa_lang=en"));

    // 5. One-shot download validation
    let req = Request::builder()
        .method("POST")
        .uri("/export/download")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"start":"2026-09-01","end":"2026-08-01","format":"ics","accessToken":"tok"}"#))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    // 6. Path traversal rejection
    let req = Request::builder()
        .uri("/exports/..%2F..%2Fetc/calendar.json")
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert!(res.status() == StatusCode::BAD_REQUEST || res.status() == StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_api_token_crud_and_revocation() {
    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.auth_mode = "disabled".to_string();
    config.state_dir = temp.path().to_path_buf();
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let sync_engine = Arc::new(SyncEngine::new(config.clone(), database.clone(), vault, None));
    let app = create_app(config, database, sync_engine, None);

    // Invalid scope rejected
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/tokens")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"name":"Bad","scopes":["root:all"]}"#))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    // Create valid token
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/tokens")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"name":"CLI Sync","scopes":["me:read","sessions:read"]}"#))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let created: serde_json::Value =
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let secret = created["data"]["token"].as_str().unwrap().to_string();
    let tok_id = created["data"]["id"].as_str().unwrap().to_string();
    assert!(secret.starts_with("phk_"));

    // /api/v1/me accepts bearer token
    let req = Request::builder()
        .uri("/api/v1/me")
        .header("authorization", format!("Bearer {secret}"))
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let me: serde_json::Value =
        serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(me["data"]["name"], "CLI Sync");

    // List tokens omits token_hash
    let req = Request::builder().uri("/api/v1/tokens").body(Body::empty()).unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let list_bytes = res.into_body().collect().await.unwrap().to_bytes();
    let list_str = String::from_utf8(list_bytes.to_vec()).unwrap();
    assert!(!list_str.contains("token_hash"));
    assert!(list_str.contains("CLI Sync"));

    // Revoke token
    let req = Request::builder()
        .method("DELETE")
        .uri(format!("/api/v1/tokens/{tok_id}"))
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Revoked token rejected on /api/v1/me
    let req = Request::builder()
        .uri("/api/v1/me")
        .header("authorization", format!("Bearer {secret}"))
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn test_session_patch_delete_events_status_healthz() {
    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.auth_mode = "disabled".to_string();
    config.state_dir = temp.path().to_path_buf();
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let user = database.get_or_create_user("local-workspace", "Student").await.unwrap();
    let sync_engine = Arc::new(SyncEngine::new(config.clone(), database.clone(), vault, None));
    let app = create_app(config, database, sync_engine, None);

    // /healthz, /api/v1/status, and /api/v1/openapi.json
    let res = app.clone().oneshot(Request::builder().uri("/healthz").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let healthz: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(healthz["ok"], true);

    let res = app.clone().oneshot(Request::builder().uri("/api/v1/openapi.json").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let spec = String::from_utf8(body.to_vec()).unwrap();
    assert!(spec.contains("/api/v1/sessions/{id}/events"));

    let res = app.clone().oneshot(Request::builder().uri("/api/v1/status").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Create session
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/sessions")
        .header("content-type", "application/json")
        .body(Body::from(format!(
            r#"{{"id":"s-test","owner_id":{},"label":"Sem 1","range_start":"2026-08-01","range_end":"2027-01-31","sync_interval_hours":24}}"#,
            user.id
        )))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Events before sync returns 200 with empty array
    let res = app.clone().oneshot(Request::builder().uri("/api/v1/sessions/s-test/events").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let ev: serde_json::Value = serde_json::from_slice(&res.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(ev["data"]["events"].as_array().unwrap().len(), 0);

    // Patch session
    let req = Request::builder()
        .method("PATCH")
        .uri("/api/v1/sessions/s-test")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"range_start":"2026-09-01","range_end":"2027-02-01","sync_interval_hours":12}"#))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // Delete session
    let req = Request::builder()
        .method("DELETE")
        .uri("/api/v1/sessions/s-test")
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let res = app.clone().oneshot(Request::builder().uri("/api/v1/sessions/s-test").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_auth_enforcement_scopes_idor_and_no_ciphertext_leak() {
    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.auth_mode = "oidc".to_string();
    config.state_dir = temp.path().to_path_buf();
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let user_a = database.get_or_create_user("sub-a", "Alice").await.unwrap();
    let user_b = database.get_or_create_user("sub-b", "Bob").await.unwrap();

    // Seed tokens for Alice (read-only) and Bob (full sessions)
    let hash = |s: &str| {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        h.update(s.as_bytes());
        hex::encode(h.finalize())
    };
    let tok_a = "phk_alice_readonly_token";
    let tok_b = "phk_bob_full_token";
    database
        .create_api_token("t-a", user_a.id, &hash(tok_a), "phk_alice_re", "Alice RO", "sessions:read")
        .await
        .unwrap();
    database
        .create_api_token("t-b", user_b.id, &hash(tok_b), "phk_bob_full", "Bob Full", "sessions:read,sessions:write")
        .await
        .unwrap();

    // Create a session for Bob with encrypted credentials
    database
        .create_session("bob-sess", user_b.id, "Bob Sem", None, None, 24.0)
        .await
        .unwrap();
    let enc = vault.encrypt("super-secret-jwt");
    database
        .update_session_credentials("bob-sess", "bob-prof", &enc, "fp1234567890")
        .await
        .unwrap();

    let sync_engine = Arc::new(SyncEngine::new(config.clone(), database.clone(), vault, None));
    let app = create_app(config, database, sync_engine, None);

    // 1. Unauthenticated requests rejected in oidc mode
    for uri in ["/dashboard", "/api/v1/sessions", "/api/v1/tokens", "/exports/bob-sess/calendar.ics"] {
        let res = app.clone().oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(res.status(), StatusCode::UNAUTHORIZED, "expected 401 for {uri}");
        assert!(res.headers().get("access-control-allow-origin").is_none());
    }

    // 2. Scope enforcement: Alice (sessions:read only) cannot create a session
    let req = Request::builder()
        .method("POST")
        .uri("/api/v1/sessions")
        .header("authorization", format!("Bearer {tok_a}"))
        .header("content-type", "application/json")
        .body(Body::from(r#"{"id":"alice-sess","label":"A"}"#))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // 3. IDOR protection: Alice cannot read Bob's session
    let req = Request::builder()
        .uri("/api/v1/sessions/bob-sess")
        .header("authorization", format!("Bearer {tok_a}"))
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    // 4. Bob can read his own session, and token_encrypted is NEVER serialized
    let req = Request::builder()
        .uri("/api/v1/sessions/bob-sess")
        .header("authorization", format!("Bearer {tok_b}"))
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = String::from_utf8(res.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(!body.contains("token_encrypted"));
    assert!(!body.contains(&enc));
}

#[tokio::test]
async fn test_csrf_open_redirect_and_oauth_state_security() {
    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.auth_mode = "disabled".to_string();
    config.state_dir = temp.path().to_path_buf();
    config.google_client_id = "cid".to_string();
    config.google_client_secret = "csec".to_string();
    config.google_redirect_uri = "http://localhost:8416/api/v1/google/callback".to_string();
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let google = phenikaa_server::GoogleCalendarService::new(
        phenikaa_server::GoogleOAuthConfig {
            client_id: config.google_client_id.clone(),
            client_secret: config.google_client_secret.clone(),
            redirect_uri: config.google_redirect_uri.clone(),
        },
        database.clone(),
        vault.clone(),
    );
    let sync_engine = Arc::new(SyncEngine::new(
        config.clone(),
        database.clone(),
        vault,
        Some(google.clone()),
    ));
    let app = create_app(config, database, sync_engine, Some(google));

    // 1. Backslash open redirect blocked
    let req = Request::builder()
        .uri("/language?lang=en&next=/%5Cevil.example")
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers().get("location").unwrap(), "/");

    // 2. Cross-site POST blocked by CSRF guard
    let req = Request::builder()
        .method("POST")
        .uri("/account/delete")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("sec-fetch-site", "cross-site")
        .body(Body::from("confirmation=DELETE"))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // 3. Forged Google OAuth callback state rejected
    let req = Request::builder()
        .uri("/api/v1/google/callback?code=fake&state=forged-session-id")
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    // 4. Forged /auth/google/callback state rejected
    let req = Request::builder()
        .uri("/auth/google/callback?code=fake&state=forged-state")
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_auth_google_callback_handles_calendar_oauth_state() {
    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.auth_mode = "disabled".to_string();
    config.state_dir = temp.path().to_path_buf();
    config.google_client_id = "cid".to_string();
    config.google_client_secret = "csec".to_string();
    config.google_redirect_uri = "http://localhost:8416/auth/google/callback".to_string();
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let user = database
        .get_or_create_user("local-workspace", "Phenikaa Student")
        .await
        .unwrap();
    let sess = database
        .create_session("cal-sess", user.id, "Calendar", None, None, 24.0)
        .await
        .unwrap();
    let google = phenikaa_server::GoogleCalendarService::new(
        phenikaa_server::GoogleOAuthConfig {
            client_id: config.google_client_id.clone(),
            client_secret: config.google_client_secret.clone(),
            redirect_uri: config.google_redirect_uri.clone(),
        },
        database.clone(),
        vault.clone(),
    );
    let sync_engine = Arc::new(SyncEngine::new(
        config.clone(),
        database.clone(),
        vault,
        Some(google.clone()),
    ));
    let app = create_app(config, database.clone(), sync_engine, Some(google));

    // Create a valid calendar OAuth state (as /api/v1/google/auth_url or /auth/google/authorize does)
    let oauth_state = "valid-calendar-oauth-state-token";
    let expires_at = (chrono::Utc::now() + chrono::Duration::minutes(10)).to_rfc3339();
    database
        .create_oauth_state(oauth_state, &sess.id, user.id, &expires_at)
        .await
        .unwrap();

    // User cancels consent on Google -> should redirect cleanly to /dashboard (not 400 "invalid Google login callback")
    let req = Request::builder()
        .uri(format!(
            "/auth/google/callback?state={oauth_state}&error=access_denied"
        ))
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers().get("location").unwrap(), "/dashboard");

    // State was single-use: replaying it must fail with 400
    let req = Request::builder()
        .uri(format!(
            "/auth/google/callback?state={oauth_state}&error=access_denied"
        ))
        .body(Body::empty())
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_same_origin_allows_null_origin_with_sec_fetch_same_origin_and_proxy_hosts() {
    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.auth_mode = "disabled".to_string();
    config.base_url = "https://calendar.example.edu".to_string();
    config.state_dir = temp.path().to_path_buf();
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let user = database
        .get_or_create_user("local-workspace", "Phenikaa Student")
        .await
        .unwrap();
    let session = database
        .create_session("s-csrf", user.id, "CSRF Test", None, None, 24.0)
        .await
        .unwrap();

    let sync_engine = Arc::new(SyncEngine::new(config.clone(), database.clone(), vault, None));
    let app = create_app(config, database.clone(), sync_engine, None);

    // 1. Response Referrer-Policy must be `same-origin` (not `no-referrer`, which causes browsers to send `Origin: null` on POST)
    let res = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(
        res.headers()
            .get("referrer-policy")
            .and_then(|v| v.to_str().ok()),
        Some("same-origin")
    );

    // 2. Same-origin POST with `Origin: null` + `Sec-Fetch-Site: same-origin` (e.g., privacy mode / cached no-referrer) succeeds
    let req = Request::builder()
        .method("POST")
        .uri(format!("/dashboard/sessions/{}/settings", session.id))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("host", "calendar.example.edu")
        .header("origin", "null")
        .header("sec-fetch-site", "same-origin")
        .body(Body::from("range_start=2026-08-01&range_end=2027-07-31"))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);

    // 3. Reverse proxy case: internal Host differs from configured base_url, Origin matches base_url
    let req = Request::builder()
        .method("POST")
        .uri(format!("/dashboard/sessions/{}/settings", session.id))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("host", "127.0.0.1:8416")
        .header("origin", "https://calendar.example.edu")
        .header("sec-fetch-site", "same-origin")
        .body(Body::from("range_start=2026-09-01&range_end=2027-06-30"))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);

    // 4. `Origin: null` WITHOUT `Sec-Fetch-Site: same-origin` must still be rejected
    let req = Request::builder()
        .method("POST")
        .uri(format!("/dashboard/sessions/{}/settings", session.id))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("host", "calendar.example.edu")
        .header("origin", "null")
        .body(Body::from("range_start=2026-08-01&range_end=2027-07-31"))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // 5. Cross-origin POST must still be rejected
    let req = Request::builder()
        .method("POST")
        .uri(format!("/dashboard/sessions/{}/settings", session.id))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("host", "calendar.example.edu")
        .header("origin", "https://evil.example")
        .body(Body::from("range_start=2026-08-01&range_end=2027-07-31"))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::FORBIDDEN);

    // 6. Resetting back to auto-rolling clears range_start and range_end to None
    let req = Request::builder()
        .method("POST")
        .uri(format!("/dashboard/sessions/{}/settings", session.id))
        .header("content-type", "application/x-www-form-urlencoded")
        .header("host", "calendar.example.edu")
        .header("origin", "https://calendar.example.edu")
        .header("sec-fetch-site", "same-origin")
        .body(Body::from(
            "range_start=2026-09-01&range_end=2027-06-30&reset_rolling=1",
        ))
        .unwrap();
    let res = app.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    let updated = database
        .get_session_by_id(&session.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.range_start, None);
    assert_eq!(updated.range_end, None);
}

#[tokio::test]
async fn test_sync_updates_last_sync_at_and_single_sync_run_row() {
    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.state_dir = temp.path().to_path_buf();
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let user = database.get_or_create_user("sync-user", "Sync").await.unwrap();
    let session = database
        .create_session("sync-sess", user.id, "Sync", None, None, 24.0)
        .await
        .unwrap();

    let sync_engine = Arc::new(SyncEngine::new(config, database.clone(), vault, None));
    let res = sync_engine.sync_session(&session).await;
    assert!(!res.ok);

    // Single sync_run row updated in place (not duplicated)
    let runs = database.get_sync_runs("sync-sess", 10).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert!(runs[0].finished_at.is_some());

    // Session last_sync_at, last_sync_status, last_sync_error, and needs_human status updated
    let updated = database.get_session_by_id("sync-sess").await.unwrap().unwrap();
    assert!(updated.last_sync_at.is_some());
    assert_eq!(updated.last_sync_status.as_deref(), Some("error"));
    assert!(updated.last_sync_error.is_some());
    assert_eq!(updated.status, "needs_human");
}

#[tokio::test]
async fn test_sync_queue_serializes_multiple_sessions_fifo() {
    phenikaa_core::configure_outbound_pacing(0, 0);
    let server = httpmock::MockServer::start();
    let _cal = server.mock(|when, then| {
        when.method(httpmock::Method::GET)
            .path("/api/v1/student-academics/timetables/calendar-events");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"success":true,"data":{"data":[]}}"#);
    });

    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.state_dir = temp.path().to_path_buf();
    config.sync_min_delay_ms = 0;
    config.sync_jitter_ms = 0;
    config.sync_cooldown_secs = 0;
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();

    for idx in 1..=3 {
        let user = database
            .get_or_create_user(&format!("u-{idx}"), &format!("User {idx}"))
            .await
            .unwrap();
        let sid = format!("s-{idx}");
        database
            .create_session(&sid, user.id, "Sem", None, None, 24.0)
            .await
            .unwrap();
        let enc = vault.encrypt(&format!("tok-{idx}"));
        database
            .update_session_credentials(&sid, &format!("p-{idx}"), &enc, &format!("fp-{idx}"))
            .await
            .unwrap();
    }

    let engine = Arc::new(
        SyncEngine::new(config, database.clone(), vault, None)
            .with_eduone_base_url(Some(server.base_url())),
    );

    let enqueued = engine.enqueue_due_sessions().await;
    assert_eq!(enqueued, 3);
    assert_eq!(engine.queue_snapshot().await.depth, 3);

    // Drain one job at a time (strictly serialized FIFO)
    for expected_remaining in [2, 1, 0] {
        let res = engine.process_next_queued().await.expect("expected job");
        assert!(res.ok);
        assert_eq!(engine.queue_snapshot().await.depth, expected_remaining);
    }
    assert!(engine.process_next_queued().await.is_none());
}

#[tokio::test]
async fn test_sync_queue_deduplicates_queued_and_in_flight_sessions() {
    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.state_dir = temp.path().to_path_buf();
    config.sync_cooldown_secs = 0;
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let engine = Arc::new(SyncEngine::new(config, database, vault, None));

    assert_eq!(
        engine.request_sync("sess-a").await,
        phenikaa_server::sync::EnqueueOutcome::Queued { position: 1 }
    );
    assert_eq!(
        engine.request_sync("sess-a").await,
        phenikaa_server::sync::EnqueueOutcome::AlreadyQueued { position: 1 }
    );
    assert_eq!(
        engine.request_sync("sess-b").await,
        phenikaa_server::sync::EnqueueOutcome::Queued { position: 2 }
    );
    assert_eq!(engine.queue_snapshot().await.depth, 2);
}

#[tokio::test]
async fn test_sync_queue_enforces_cooldown_and_max_size() {
    phenikaa_core::configure_outbound_pacing(0, 0);
    let server = httpmock::MockServer::start();
    let _cal = server.mock(|when, then| {
        when.method(httpmock::Method::GET)
            .path("/api/v1/student-academics/timetables/calendar-events");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"success":true,"data":{"data":[]}}"#);
    });

    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.state_dir = temp.path().to_path_buf();
    config.sync_min_delay_ms = 0;
    config.sync_jitter_ms = 0;
    config.sync_cooldown_secs = 120;
    config.sync_max_queue_size = 2;
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let user = database.get_or_create_user("cd-user", "CD").await.unwrap();
    database
        .create_session("cd-1", user.id, "CD", None, None, 24.0)
        .await
        .unwrap();
    let enc = vault.encrypt("tok-cd");
    database
        .update_session_credentials("cd-1", "p-cd", &enc, "fp-cd")
        .await
        .unwrap();

    let engine = Arc::new(
        SyncEngine::new(config, database, vault, None)
            .with_eduone_base_url(Some(server.base_url())),
    );

    assert_eq!(
        engine.request_sync("cd-1").await,
        phenikaa_server::sync::EnqueueOutcome::Queued { position: 1 }
    );
    let res = engine.process_next_queued().await.unwrap();
    assert!(res.ok);

    // Immediate manual re-trigger hits cooldown
    assert!(matches!(
        engine.request_sync("cd-1").await,
        phenikaa_server::sync::EnqueueOutcome::Cooldown { retry_after_secs } if retry_after_secs > 0
    ));

    // Max queue size = 2 enforced
    assert_eq!(
        engine.request_sync("other-1").await,
        phenikaa_server::sync::EnqueueOutcome::Queued { position: 1 }
    );
    assert_eq!(
        engine.request_sync("other-2").await,
        phenikaa_server::sync::EnqueueOutcome::Queued { position: 2 }
    );
    assert_eq!(
        engine.request_sync("other-3").await,
        phenikaa_server::sync::EnqueueOutcome::QueueFull
    );
}

#[tokio::test]
async fn test_sync_queue_backs_off_and_pauses_on_rate_limit() {
    phenikaa_core::configure_outbound_pacing(0, 0);
    let server = httpmock::MockServer::start();
    let _m429 = server.mock(|when, then| {
        when.method(httpmock::Method::GET)
            .path("/api/v1/student-academics/timetables/calendar-events");
        then.status(429)
            .header("Retry-After", "30")
            .body("Rate limit exceeded");
    });

    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.state_dir = temp.path().to_path_buf();
    config.sync_min_delay_ms = 0;
    config.sync_jitter_ms = 0;
    config.sync_cooldown_secs = 0;
    config.sync_backoff_base_secs = 20;
    config.sync_backoff_max_secs = 120;
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();

    for idx in 1..=2 {
        let user = database
            .get_or_create_user(&format!("rl-u-{idx}"), "RL")
            .await
            .unwrap();
        let sid = format!("rl-s-{idx}");
        database
            .create_session(&sid, user.id, "RL", None, None, 24.0)
            .await
            .unwrap();
        let enc = vault.encrypt(&format!("tok-{idx}"));
        database
            .update_session_credentials(&sid, &format!("p-{idx}"), &enc, &format!("fp-{idx}"))
            .await
            .unwrap();
    }

    let engine = Arc::new(
        SyncEngine::new(config, database.clone(), vault, None)
            .with_eduone_base_url(Some(server.base_url())),
    );
    engine.request_sync("rl-s-1").await;
    engine.request_sync("rl-s-2").await;

    // First job hits 429 -> triggers global backoff and re-enqueues rl-s-1
    let res = engine.process_next_queued().await.unwrap();
    assert!(!res.ok);
    assert!(res.rate_limited);

    // Session must NOT be marked needs_human
    let sess1 = database.get_session_by_id("rl-s-1").await.unwrap().unwrap();
    assert_eq!(sess1.status, "active");

    // Queue is paused (Retry-After=30 > base=20) and both sessions remain queued
    let snap = engine.queue_snapshot().await;
    assert_eq!(snap.depth, 2);
    assert!(snap.paused_for_secs.unwrap_or(0) >= 25);

    // Calling process_next_queued while paused must NOT fire rl-s-2
    assert!(engine.process_next_queued().await.is_none());
    assert_eq!(_m429.hits(), 1);
}

#[tokio::test]
async fn test_trigger_sync_api_returns_queue_status_and_cooldown_429() {
    phenikaa_core::configure_outbound_pacing(0, 0);
    let server = httpmock::MockServer::start();
    let _cal = server.mock(|when, then| {
        when.method(httpmock::Method::GET)
            .path("/api/v1/student-academics/timetables/calendar-events");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"success":true,"data":{"data":[]}}"#);
    });

    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.state_dir = temp.path().to_path_buf();
    config.auth_mode = "disabled".to_string();
    config.sync_min_delay_ms = 0;
    config.sync_jitter_ms = 0;
    config.sync_cooldown_secs = 120;
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let user = database
        .get_or_create_user("local-workspace", "Phenikaa Student")
        .await
        .unwrap();
    database
        .create_session("api-q-1", user.id, "Q", None, None, 24.0)
        .await
        .unwrap();
    let enc = vault.encrypt("tok-q");
    database
        .update_session_credentials("api-q-1", "p-q", &enc, "fp-q")
        .await
        .unwrap();

    let engine = Arc::new(
        SyncEngine::new(config.clone(), database.clone(), vault, None)
            .with_eduone_base_url(Some(server.base_url())),
    );
    let app = create_app(config, database, engine.clone(), None);

    // 1. First trigger -> 200 queued at position 1
    let req1 = Request::builder()
        .method("POST")
        .uri("/api/v1/sessions/api-q-1/sync")
        .body(Body::empty())
        .unwrap();
    let res1 = app.clone().oneshot(req1).await.unwrap();
    assert_eq!(res1.status(), StatusCode::OK);
    let body1: serde_json::Value =
        serde_json::from_slice(&res1.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body1["data"]["queue_status"], "queued");
    assert_eq!(body1["data"]["position"], 1);

    // 2. Second trigger before processing -> 200 already_queued
    let req2 = Request::builder()
        .method("POST")
        .uri("/api/v1/sessions/api-q-1/sync")
        .body(Body::empty())
        .unwrap();
    let res2 = app.clone().oneshot(req2).await.unwrap();
    assert_eq!(res2.status(), StatusCode::OK);
    let body2: serde_json::Value =
        serde_json::from_slice(&res2.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body2["data"]["queue_status"], "already_queued");

    // 3. Process job, then trigger again -> 429 Too Many Requests with Retry-After
    assert!(engine.process_next_queued().await.unwrap().ok);
    let req3 = Request::builder()
        .method("POST")
        .uri("/api/v1/sessions/api-q-1/sync")
        .body(Body::empty())
        .unwrap();
    let res3 = app.clone().oneshot(req3).await.unwrap();
    assert_eq!(res3.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(res3.headers().contains_key("retry-after"));
}

#[tokio::test]
async fn test_retry_after_overflow_is_capped_and_retries_bounded() {
    phenikaa_core::configure_outbound_pacing(0, 0);
    let server = httpmock::MockServer::start();
    let _m429 = server.mock(|when, then| {
        when.method(httpmock::Method::GET)
            .path("/api/v1/student-academics/timetables/calendar-events");
        then.status(429)
            .header("Retry-After", "18446744073709551615")
            .body("Rate limit exceeded");
    });

    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.state_dir = temp.path().to_path_buf();
    config.sync_min_delay_ms = 0;
    config.sync_jitter_ms = 0;
    config.sync_cooldown_secs = 0;
    config.sync_backoff_base_secs = 1;
    config.sync_backoff_max_secs = 5;
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let user = database.get_or_create_user("cap-u", "Cap").await.unwrap();
    database
        .create_session("cap-s", user.id, "Cap", None, None, 24.0)
        .await
        .unwrap();
    let enc = vault.encrypt("tok-cap");
    database
        .update_session_credentials("cap-s", "p-cap", &enc, "fp-cap")
        .await
        .unwrap();

    let engine = Arc::new(
        SyncEngine::new(config, database, vault, None)
            .with_eduone_base_url(Some(server.base_url())),
    );
    engine.request_sync("cap-s").await;

    // Must not panic on u64::MAX Retry-After, and must cap pause to sync_backoff_max_secs (5s)
    let res = engine.process_next_queued().await.unwrap();
    assert!(res.rate_limited);
    let snap = engine.queue_snapshot().await;
    assert!(snap.paused_for_secs.unwrap_or(0) <= 5);
}

#[tokio::test]
async fn test_in_flight_dedup_login_followup_and_cancel_drop_safety() {
    phenikaa_core::configure_outbound_pacing(0, 0);
    let server = httpmock::MockServer::start();
    let _slow = server.mock(|when, then| {
        when.method(httpmock::Method::GET)
            .path("/api/v1/student-academics/timetables/calendar-events");
        then.status(200)
            .delay(std::time::Duration::from_millis(250))
            .header("content-type", "application/json")
            .body(r#"{"success":true,"data":{"data":[]}}"#);
    });

    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.state_dir = temp.path().to_path_buf();
    config.sync_min_delay_ms = 0;
    config.sync_jitter_ms = 0;
    config.sync_cooldown_secs = 0;
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let user = database.get_or_create_user("if-u", "IF").await.unwrap();
    database
        .create_session("if-s", user.id, "IF", None, None, 24.0)
        .await
        .unwrap();
    let enc = vault.encrypt("tok-if");
    database
        .update_session_credentials("if-s", "p-if", &enc, "fp-if")
        .await
        .unwrap();

    let engine = Arc::new(
        SyncEngine::new(config, database, vault, None)
            .with_eduone_base_url(Some(server.base_url())),
    );
    engine.request_sync("if-s").await;

    // Start processing in a spawned task and cancel it mid-flight to verify Drop guard
    let eng_clone = engine.clone();
    let handle = tokio::spawn(async move { eng_clone.process_next_queued().await });
    tokio::time::sleep(std::time::Duration::from_millis(40)).await;

    // While in_flight: Manual returns AlreadyRunning, Login queues a follow-up!
    assert_eq!(
        engine.request_sync("if-s").await,
        phenikaa_server::sync::EnqueueOutcome::AlreadyRunning
    );
    assert_eq!(
        engine
            .request_sync_with_reason("if-s", phenikaa_server::sync::SyncReason::Login)
            .await,
        phenikaa_server::sync::EnqueueOutcome::Queued { position: 1 }
    );

    // Abort mid-flight task -> Drop guard must clear in_flight
    handle.abort();
    let _ = handle.await;
    assert_eq!(engine.queue_snapshot().await.in_flight, None);

    // Follow-up job can now be processed cleanly
    let res = engine.process_next_queued().await.unwrap();
    assert!(res.ok);
}

#[tokio::test]
async fn test_single_account_403_does_not_pause_other_sessions_but_two_403s_do() {
    phenikaa_core::configure_outbound_pacing(0, 0);
    let server = httpmock::MockServer::start();

    let _s1_403 = server.mock(|when, then| {
        when.method(httpmock::Method::GET)
            .path("/api/v1/student-academics/timetables/calendar-events")
            .header("x-access-token", "tok-bad-1");
        then.status(403).body("Forbidden");
    });
    let _s2_ok = server.mock(|when, then| {
        when.method(httpmock::Method::GET)
            .path("/api/v1/student-academics/timetables/calendar-events")
            .header("x-access-token", "tok-good");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"success":true,"data":{"data":[]}}"#);
    });
    let _s3_403 = server.mock(|when, then| {
        when.method(httpmock::Method::GET)
            .path("/api/v1/student-academics/timetables/calendar-events")
            .header("x-access-token", "tok-bad-2");
        then.status(403).body("WAF Forbidden");
    });

    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.state_dir = temp.path().to_path_buf();
    config.sync_min_delay_ms = 0;
    config.sync_jitter_ms = 0;
    config.sync_cooldown_secs = 0;
    config.sync_backoff_base_secs = 30;
    config.sync_backoff_max_secs = 60;
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();

    for (uid, sid, tok) in [
        ("u403-1", "s403-1", "tok-bad-1"),
        ("u403-2", "s403-2", "tok-good"),
        ("u403-3", "s403-3", "tok-bad-2"),
    ] {
        let user = database.get_or_create_user(uid, uid).await.unwrap();
        database
            .create_session(sid, user.id, sid, None, None, 24.0)
            .await
            .unwrap();
        let enc = vault.encrypt(tok);
        database
            .update_session_credentials(sid, sid, &enc, sid)
            .await
            .unwrap();
    }

    let engine = Arc::new(
        SyncEngine::new(config, database, vault, None)
            .with_eduone_base_url(Some(server.base_url())),
    );

    // 1. Single account 403 -> does NOT pause queue; s403-2 succeeds immediately
    engine.request_sync("s403-1").await;
    engine.request_sync("s403-2").await;
    let r1 = engine.process_next_queued().await.unwrap();
    assert!(!r1.ok);
    assert!(engine.queue_snapshot().await.paused_for_secs.is_none());

    let r2 = engine.process_next_queued().await.unwrap();
    assert!(r2.ok);

    // 2. Two distinct sessions hitting 403 consecutively -> triggers global backoff
    engine.request_sync("s403-1").await;
    engine.request_sync("s403-3").await;
    let _ = engine.process_next_queued().await.unwrap();
    assert!(engine.queue_snapshot().await.paused_for_secs.is_none());
    let _ = engine.process_next_queued().await.unwrap();
    assert!(engine.queue_snapshot().await.paused_for_secs.unwrap_or(0) >= 25);
}

#[tokio::test]
async fn test_oneshot_endpoints_enforce_per_ip_rate_limit() {
    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.state_dir = temp.path().to_path_buf();
    config.auth_mode = "disabled".to_string();
    config.oneshot_rate_limit_max = 2;
    config.oneshot_rate_limit_window_secs = 60;
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let engine = Arc::new(SyncEngine::new(config.clone(), database.clone(), vault, None));
    let app = create_app(config, database, engine, None);

    // Hit /api/v1/export/one-shot twice (invalid range -> 400, still consumes per-IP budget)
    for _ in 0..2 {
        let req = Request::builder()
            .method("POST")
            .uri("/api/v1/export/one-shot")
            .header("content-type", "application/json")
            .header("x-real-ip", "198.51.100.10")
            .body(Body::from(r#"{"start":"bad","end":"bad"}"#))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    }

    // 3rd request from same IP on /export/download shares the budget -> 429 + Retry-After
    let req3 = Request::builder()
        .method("POST")
        .uri("/export/download")
        .header("content-type", "application/json")
        .header("x-real-ip", "198.51.100.10")
        .body(Body::from(r#"{"start":"bad","end":"bad"}"#))
        .unwrap();
    let res3 = app.clone().oneshot(req3).await.unwrap();
    assert_eq!(res3.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(res3.headers().contains_key("retry-after"));

    // Different IP is unaffected (gets 400, not 429)
    let req4 = Request::builder()
        .method("POST")
        .uri("/api/v1/export/one-shot")
        .header("content-type", "application/json")
        .header("x-real-ip", "198.51.100.20")
        .body(Body::from(r#"{"start":"bad","end":"bad"}"#))
        .unwrap();
    let res4 = app.clone().oneshot(req4).await.unwrap();
    assert_eq!(res4.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn test_browser_cookie_auth_logout_export_download_and_token_revoke_alias() {
    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.state_dir = temp.path().to_path_buf();
    config.auth_mode = "oidc".to_string();
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let user = database
        .get_or_create_user("oidc:alice", "Alice Student")
        .await
        .unwrap();
    database
        .create_session("alice-sess", user.id, "Alice", None, None, 24.0)
        .await
        .unwrap();

    let export_dir = config.exports_dir().join("alice-sess");
    std::fs::create_dir_all(&export_dir).unwrap();
    std::fs::write(export_dir.join("calendar.ics"), "BEGIN:VCALENDAR\r\nEND:VCALENDAR\r\n")
        .unwrap();

    let engine = Arc::new(SyncEngine::new(config.clone(), database.clone(), vault, None));
    let app = create_app(config.clone(), database.clone(), engine, None);

    // 1. Unauthenticated browser HTML request to /dashboard redirects to /auth/login
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dashboard")
                .header("accept", "text/html,application/xhtml+xml")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers().get("location").unwrap(), "/auth/login");

    // 2. Mint a signed phenikaa_session cookie using the persisted cookie.secret
    let secret = phenikaa_server::auth::load_or_create_cookie_secret(&config.state_dir);
    let signer = phenikaa_server::session::SignedSessions::new(secret);
    let mut claims = serde_json::Map::new();
    claims.insert("sub".into(), serde_json::json!(user.oidc_sub));
    claims.insert("name".into(), serde_json::json!(user.display_name));
    claims.insert("auth_mode".into(), serde_json::json!("oidc"));
    let cookie_val = signer.create(&claims, Some(3600));
    let cookie_hdr = format!("phenikaa_session={cookie_val}");

    // 3. Authenticated /dashboard returns 200 OK
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dashboard")
                .header("cookie", &cookie_hdr)
                .header("accept", "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // 4. API v1 export download works with cookie auth and blocks disallowed filenames
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/sessions/alice-sess/exports/calendar.ics")
                .header("cookie", &cookie_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = String::from_utf8(
        res.into_body().collect().await.unwrap().to_bytes().to_vec(),
    )
    .unwrap();
    assert!(body.contains("BEGIN:VCALENDAR"));

    let bad = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/sessions/alice-sess/exports/secret.txt")
                .header("cookie", &cookie_hdr)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    // 5. Create token via cookie auth, then revoke via POST /api/v1/tokens/{id}/revoke alias
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/tokens")
                .header("cookie", &cookie_hdr)
                .header("host", "localhost")
                .header("origin", "http://localhost")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"cli","scopes":["sessions:read"]}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    let created: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let token_id = created["data"]["id"].as_str().unwrap().to_string();

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/tokens/{token_id}/revoke"))
                .header("cookie", &cookie_hdr)
                .header("host", "localhost")
                .header("origin", "http://localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    // 5b. Authenticated HTML pages show logout button and 22:00 ICT schedule; unauthenticated / does not
    let dash_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dashboard")
                .header("cookie", &cookie_hdr)
                .header("accept", "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dash_res.status(), StatusCode::OK);
    let dash_html = String::from_utf8(
        dash_res.into_body().collect().await.unwrap().to_bytes().to_vec(),
    )
    .unwrap();
    assert!(dash_html.contains(r#"action="/auth/logout""#));
    assert!(!dash_html.contains("05:00 ICT"));

    let settings_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/settings")
                .header("cookie", &cookie_hdr)
                .header("accept", "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(settings_res.status(), StatusCode::OK);
    let settings_html = String::from_utf8(
        settings_res
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(settings_html.contains(r#"action="/auth/logout""#));
    assert!(settings_html.contains("22:00 ICT"));
    assert!(!settings_html.contains("05:00 ICT"));

    let anon_root = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/")
                .header("accept", "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(anon_root.status(), StatusCode::OK);
    let anon_html = String::from_utf8(
        anon_root.into_body().collect().await.unwrap().to_bytes().to_vec(),
    )
    .unwrap();
    assert!(!anon_html.contains(r#"action="/auth/logout""#));

    // Cross-origin POST /auth/logout must be rejected
    let cross_logout = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/logout")
                .header("cookie", &cookie_hdr)
                .header("host", "localhost")
                .header("origin", "https://evil.example")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cross_logout.status(), StatusCode::FORBIDDEN);

    // 6. POST /auth/logout clears the cookie and redirects to /
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/auth/logout")
                .header("cookie", &cookie_hdr)
                .header("host", "localhost")
                .header("origin", "http://localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers().get("location").unwrap(), "/");
    let set_cookie = res
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(set_cookie.contains("phenikaa_session="));
    assert!(set_cookie.contains("Max-Age=0"));
}

#[tokio::test]
async fn test_static_dir_env_override() {
    let temp = tempdir().unwrap();
    let static_dir = temp.path().join("custom_static");
    std::fs::create_dir_all(&static_dir).unwrap();
    std::fs::write(static_dir.join("styles.css"), b"body{color:#2563eb}").unwrap();

    let mut config = ServerConfig::default();
    config.auth_mode = "disabled".to_string();
    config.state_dir = temp.path().to_path_buf();
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let sync_engine = Arc::new(SyncEngine::new(config.clone(), database.clone(), vault, None));

    let prev = std::env::var_os("PHENIKAA_STATIC_DIR");
    unsafe { std::env::set_var("PHENIKAA_STATIC_DIR", &static_dir); }
    let app = create_app(config, database, sync_engine, None);
    unsafe {
        match prev {
            Some(v) => std::env::set_var("PHENIKAA_STATIC_DIR", v),
            None => std::env::remove_var("PHENIKAA_STATIC_DIR"),
        }
    }

    let res = app
        .oneshot(
            Request::builder()
                .uri("/static/styles.css")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = res.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"body{color:#2563eb}");
}

fn mint_google_session_cookie(
    state_dir: &std::path::Path,
    oidc_sub: &str,
    google_sub: &str,
    name: &str,
) -> String {
    let secret = phenikaa_server::auth::load_or_create_cookie_secret(state_dir);
    let signer = phenikaa_server::session::SignedSessions::new(secret);
    let mut claims = serde_json::Map::new();
    claims.insert("sub".into(), serde_json::json!(oidc_sub));
    claims.insert("google_sub".into(), serde_json::json!(google_sub));
    claims.insert("name".into(), serde_json::json!(name));
    claims.insert("auth_mode".into(), serde_json::json!("google"));
    let cookie_val = signer.create(&claims, Some(3600));
    format!("phenikaa_session={cookie_val}")
}

async fn seed_google_user(
    database: &Database,
    vault: &TokenVault,
    google_sub: &str,
    email: &str,
    name: &str,
    scope: &str,
) -> phenikaa_server::db::User {
    let oidc_sub = format!("google:{google_sub}");
    let user = database.get_or_create_user(&oidc_sub, name).await.unwrap();
    let creds = serde_json::json!({
        "access_token_encrypted": vault.encrypt("google-login-at"),
        "refresh_token_encrypted": vault.encrypt("google-login-rt"),
        "has_refresh": true,
        "scope": scope,
        "expires_at": "2099-01-01T00:00:00Z",
    });
    database
        .save_google_user_grant(user.id, google_sub, email, &vault.encrypt(&creds.to_string()))
        .await
        .unwrap();
    user
}

#[tokio::test]
async fn test_google_login_user_dashboard_session_auto_connects_calendar() {
    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.auth_mode = "google".to_string();
    config.google_client_id = "cid".to_string();
    config.google_client_secret = "csec".to_string();
    config.google_redirect_uri = "http://localhost/auth/google/callback".to_string();
    config.state_dir = temp.path().to_path_buf();
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let sync_engine = Arc::new(SyncEngine::new(
        config.clone(),
        database.clone(),
        vault.clone(),
        None,
    ));
    let app = create_app(config.clone(), database.clone(), sync_engine, None);

    let user = seed_google_user(
        &database,
        &vault,
        "gsub-dash-1",
        "student@st.phenikaa-uni.edu.vn",
        "Student One",
        phenikaa_server::auth::LOGIN_SCOPE,
    )
    .await;
    let cookie_hdr = mint_google_session_cookie(
        &config.state_dir,
        &user.oidc_sub,
        "gsub-dash-1",
        &user.display_name,
    );

    // Create a session via /dashboard/sessions
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/dashboard/sessions")
                .header("cookie", &cookie_hdr)
                .header("host", "localhost")
                .header("origin", "http://localhost")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("label=HK1+2026"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);

    // Verify DB google_connections was auto-populated from google_user_grants
    let sessions = database.list_sessions_by_owner(user.id).await.unwrap();
    assert_eq!(sessions.len(), 1);
    let conn = database
        .get_google_connection(&sessions[0].id)
        .await
        .unwrap()
        .expect("Google Calendar should be auto-connected from sign-in grant");
    assert_eq!(
        vault.decrypt(&conn.access_token_encrypted).unwrap(),
        "google-login-at"
    );
    assert_eq!(
        vault.decrypt(&conn.refresh_token_encrypted).unwrap(),
        "google-login-rt"
    );

    // Dashboard immediately renders Google Calendar as connected without a second OAuth step
    let dash = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dashboard")
                .header("cookie", &cookie_hdr)
                .header("accept", "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dash.status(), StatusCode::OK);
    let html = String::from_utf8(dash.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(html.contains("Đã kết nối Google Calendar"));
    assert!(html.contains("js-google-disconnect"));
    assert!(!html.contains("Kết nối Google Calendar"));
}

#[tokio::test]
async fn test_google_login_user_api_session_auto_connects_calendar_and_isolates_users() {
    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.auth_mode = "google".to_string();
    config.google_client_id = "cid".to_string();
    config.google_client_secret = "csec".to_string();
    config.google_redirect_uri = "http://localhost/auth/google/callback".to_string();
    config.state_dir = temp.path().to_path_buf();
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let sync_engine = Arc::new(SyncEngine::new(
        config.clone(),
        database.clone(),
        vault.clone(),
        None,
    ));
    let app = create_app(config.clone(), database.clone(), sync_engine, None);

    // User A: granted calendar scope
    let user_a = seed_google_user(
        &database,
        &vault,
        "gsub-api-a",
        "a@example.com",
        "User A",
        phenikaa_server::auth::LOGIN_SCOPE,
    )
    .await;
    let cookie_a = mint_google_session_cookie(
        &config.state_dir,
        &user_a.oidc_sub,
        "gsub-api-a",
        &user_a.display_name,
    );

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/sessions")
                .header("cookie", &cookie_a)
                .header("host", "localhost")
                .header("origin", "http://localhost")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"id":"api-sess-a","label":"API A"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(database.get_google_connection("api-sess-a").await.unwrap().is_some());

    // User B: opted out of calendar scope during Google Sign-In
    let user_b = seed_google_user(
        &database,
        &vault,
        "gsub-api-b",
        "b@example.com",
        "User B",
        "openid email profile",
    )
    .await;
    let cookie_b = mint_google_session_cookie(
        &config.state_dir,
        &user_b.oidc_sub,
        "gsub-api-b",
        &user_b.display_name,
    );

    let res_b = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/sessions")
                .header("cookie", &cookie_b)
                .header("host", "localhost")
                .header("origin", "http://localhost")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"id":"api-sess-b","label":"API B"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_b.status(), StatusCode::OK);
    // User B must NOT inherit User A's grant nor auto-connect without calendar scope
    assert!(database.get_google_connection("api-sess-b").await.unwrap().is_none());
}

#[tokio::test]
async fn test_google_disconnect_keeps_login_and_prevents_relink_on_new_session() {
    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.auth_mode = "google".to_string();
    config.google_client_id = "cid".to_string();
    config.google_client_secret = "csec".to_string();
    config.google_redirect_uri = "http://localhost/auth/google/callback".to_string();
    config.state_dir = temp.path().to_path_buf();
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let sync_engine = Arc::new(SyncEngine::new(
        config.clone(),
        database.clone(),
        vault.clone(),
        None,
    ));
    let app = create_app(config.clone(), database.clone(), sync_engine, None);

    let user = seed_google_user(
        &database,
        &vault,
        "gsub-disc-1",
        "disc@example.com",
        "Disc User",
        phenikaa_server::auth::LOGIN_SCOPE,
    )
    .await;
    let cookie_hdr = mint_google_session_cookie(
        &config.state_dir,
        &user.oidc_sub,
        "gsub-disc-1",
        &user.display_name,
    );

    // 1. Create session -> auto-connected
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/sessions")
                .header("cookie", &cookie_hdr)
                .header("host", "localhost")
                .header("origin", "http://localhost")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"id":"disc-sess-1","label":"Disc 1"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(database.get_google_connection("disc-sess-1").await.unwrap().is_some());

    // 2. Disconnect Google Calendar
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/google/disconnect")
                .header("cookie", &cookie_hdr)
                .header("host", "localhost")
                .header("origin", "http://localhost")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"session_id":"disc-sess-1"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(database.get_google_connection("disc-sess-1").await.unwrap().is_none());

    // 3. User remains logged in on /dashboard and sees "Connect Google Calendar"
    let dash = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/dashboard")
                .header("cookie", &cookie_hdr)
                .header("accept", "text/html")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dash.status(), StatusCode::OK);
    let html = String::from_utf8(dash.into_body().collect().await.unwrap().to_bytes().to_vec()).unwrap();
    assert!(html.contains("Kết nối Google Calendar"));

    let grant = database.get_google_user_grant(user.id).await.unwrap().unwrap();
    assert_eq!(grant.sync_enabled, 0);

    // 4. Delete session and create a new session -> revoked grant must NOT auto-relink
    let del = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/v1/sessions/disc-sess-1")
                .header("cookie", &cookie_hdr)
                .header("host", "localhost")
                .header("origin", "http://localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del.status(), StatusCode::OK);

    let res2 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/sessions")
                .header("cookie", &cookie_hdr)
                .header("host", "localhost")
                .header("origin", "http://localhost")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"id":"disc-sess-2","label":"Disc 2"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res2.status(), StatusCode::OK);
    assert!(
        database.get_google_connection("disc-sess-2").await.unwrap().is_none(),
        "revoked grant must not auto-relink after disconnect"
    );
}

#[tokio::test]
async fn test_delete_account_with_zero_sessions_cleans_up_google_grant() {
    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.auth_mode = "google".to_string();
    config.google_client_id = "cid".to_string();
    config.google_client_secret = "csec".to_string();
    config.google_redirect_uri = "http://localhost/auth/google/callback".to_string();
    config.state_dir = temp.path().to_path_buf();
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let sync_engine = Arc::new(SyncEngine::new(
        config.clone(),
        database.clone(),
        vault.clone(),
        None,
    ));
    let app = create_app(config.clone(), database.clone(), sync_engine, None);

    let user = seed_google_user(
        &database,
        &vault,
        "gsub-del-0",
        "del0@example.com",
        "Zero Session User",
        phenikaa_server::auth::LOGIN_SCOPE,
    )
    .await;
    let cookie_hdr = mint_google_session_cookie(
        &config.state_dir,
        &user.oidc_sub,
        "gsub-del-0",
        &user.display_name,
    );

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/account/delete")
                .header("cookie", &cookie_hdr)
                .header("host", "localhost")
                .header("origin", "http://localhost")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("confirmation=DELETE"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(res.headers().get("location").unwrap(), "/");
    assert!(database.find_user(&user.oidc_sub).await.unwrap().is_none());
    assert!(database.get_google_user_grant(user.id).await.unwrap().is_none());
}

#[tokio::test]
async fn test_delete_account_revokes_user_grant_even_when_session_has_no_google_connection() {
    let server = httpmock::MockServer::start();
    let revoke_mock = server.mock(|when, then| {
        when.method(httpmock::Method::POST)
            .path("/revoke")
            .body_contains("token=google-login-rt");
        then.status(200);
    });

    let temp = tempdir().unwrap();
    let mut config = ServerConfig::default();
    config.auth_mode = "google".to_string();
    config.google_client_id = "cid".to_string();
    config.google_client_secret = "csec".to_string();
    config.google_redirect_uri = "http://localhost/auth/google/callback".to_string();
    config.state_dir = temp.path().to_path_buf();
    config.ensure_dirs().unwrap();

    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let database = Database::connect(config.db_path()).await.unwrap();
    let gcfg = phenikaa_server::GoogleOAuthConfig {
        client_id: "cid".into(),
        client_secret: "csec".into(),
        redirect_uri: "http://localhost/auth/google/callback".into(),
    };
    let gservice = phenikaa_server::GoogleCalendarService::new(gcfg, database.clone(), vault.clone())
        .with_revoke_url(format!("{}/revoke", server.base_url()));
    let sync_engine = Arc::new(SyncEngine::new(
        config.clone(),
        database.clone(),
        vault.clone(),
        Some(gservice.clone()),
    ));
    let app = create_app(config.clone(), database.clone(), sync_engine, Some(gservice));

    // User signed in with Google (opted out of calendar scope -> has grant, no google_connection)
    let user = seed_google_user(
        &database,
        &vault,
        "gsub-del-sess",
        "delsess@example.com",
        "Session No Conn",
        "openid email profile",
    )
    .await;
    database
        .create_session("sess-no-gconn", user.id, "HK1", None, None, 24.0)
        .await
        .unwrap();
    let cookie_hdr = mint_google_session_cookie(
        &config.state_dir,
        &user.oidc_sub,
        "gsub-del-sess",
        &user.display_name,
    );

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/account/delete")
                .header("cookie", &cookie_hdr)
                .header("host", "localhost")
                .header("origin", "http://localhost")
                .header("content-type", "application/x-www-form-urlencoded")
                .body(Body::from("confirmation=DELETE"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    revoke_mock.assert_hits(1);
    assert!(database.find_user(&user.oidc_sub).await.unwrap().is_none());
}
