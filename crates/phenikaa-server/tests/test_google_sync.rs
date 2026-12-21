use httpmock::prelude::*;
use phenikaa_core::models::CalendarEvent;
use phenikaa_server::crypto::TokenVault;
use phenikaa_server::db::Database;
use phenikaa_server::google::{
    GoogleCalendarService, GoogleOAuthConfig, APP_CALENDAR_SUMMARY,
};
use tempfile::tempdir;

#[tokio::test]
async fn test_google_sync_creates_events_and_links() {
    let mock_server = MockServer::start();

    // 1. Mock create calendar
    let mock_cal = mock_server.mock(|when, then| {
        when.method(POST)
            .path("/calendars")
            .header("Authorization", "Bearer valid-access-tok");
        then.status(200)
            .header("Content-Type", "application/json")
            .json_body(serde_json::json!({
                "id": "new-cal-id",
                "summary": APP_CALENDAR_SUMMARY
            }));
    });

    // 2. Mock create event
    let mock_evt = mock_server.mock(|when, then| {
        when.method(POST)
            .path("/calendars/new-cal-id/events")
            .header("Authorization", "Bearer valid-access-tok");
        then.status(200)
            .header("Content-Type", "application/json")
            .json_body(serde_json::json!({
                "id": "g-event-123"
            }));
    });

    let temp = tempdir().unwrap();
    let db = Database::connect(temp.path().join("test.db")).await.unwrap();
    let key = fernet::Fernet::generate_key();
    let vault = TokenVault::new(&key).unwrap();

    let user = db.get_or_create_user("sub-1", "Test User").await.unwrap();
    let _session = db
        .create_session("test-session", user.id, "My Calendar", None, None, 24.0)
        .await
        .unwrap();

    let session_id = "test-session";
    let expires_at = (chrono::Utc::now() + chrono::Duration::hours(2)).to_rfc3339();

    db.upsert_google_connection(
        session_id,
        &vault.encrypt("valid-access-tok"),
        &vault.encrypt("refresh-tok"),
        "Bearer",
        "https://www.googleapis.com/auth/calendar.app.created",
        &expires_at,
    )
    .await
    .unwrap();

    let config = GoogleOAuthConfig {
        client_id: "test-client".into(),
        client_secret: "test-secret".into(),
        redirect_uri: "http://localhost/callback".into(),
    };

    let google = GoogleCalendarService::new(config, db.clone(), vault)
        .with_calendars_url(format!("{}/calendars", mock_server.base_url()));

    let sample_raw = r#"[
        {
            "ID": "class-1",
            "TENHOCPHAN": "Học máy nâng cao",
            "TENLOPHOCPHAN": "Học máy nâng cao(N01)",
            "NGAYHOC": "24/08/2026",
            "GIOBATDAU": 6.0,
            "PHUTBATDAU": 45.0,
            "GIOKETTHUC": 9.0,
            "PHUTKETTHUC": 25.0
        }
    ]"#;
    let events: Vec<CalendarEvent> = serde_json::from_str(sample_raw).unwrap();

    let res = google.sync_events(session_id, &events, None).await.unwrap();
    assert!(res.attempted);
    assert!(res.ok);
    assert_eq!(res.created, 1);
    assert_eq!(res.updated, 0);

    mock_cal.assert();
    mock_evt.assert();

    let links = db.list_google_event_links(session_id, "new-cal-id").await.unwrap();
    assert_eq!(links.len(), 1);
    assert_eq!(links[0].google_event_id, "g-event-123");
    assert_eq!(links[0].event_date.as_deref(), Some("2026-08-24"));
}

#[tokio::test]
async fn test_google_sync_window_preserves_past_and_legacy_events_but_deletes_cancelled() {
    let server = MockServer::start();

    let _mock_cal_check = server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/calendars/app-cal");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"id": "app-cal"}"#);
    });

    let mock_insert = server.mock(|when, then| {
        when.method(POST).path("/calendars/app-cal/events");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"id": "g-active-new"}"#);
    });
    let mock_delete_cancelled = server.mock(|when, then| {
        when.method(httpmock::Method::DELETE)
            .path("/calendars/app-cal/events/g-cancelled-in-window");
        then.status(204);
    });
    let mock_delete_past = server.mock(|when, then| {
        when.method(httpmock::Method::DELETE)
            .path("/calendars/app-cal/events/g-past");
        then.status(204);
    });
    let mock_delete_legacy = server.mock(|when, then| {
        when.method(httpmock::Method::DELETE)
            .path("/calendars/app-cal/events/g-legacy");
        then.status(204);
    });

    let temp = tempdir().unwrap();
    let db = Database::connect(temp.path().join("g2.db")).await.unwrap();
    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();

    let user = db.get_or_create_user("sub-g2", "Google User 2").await.unwrap();
    let session_id = "test-session-window";
    db.create_session(session_id, user.id, "Rolling Calendar", None, None, 24.0)
        .await
        .unwrap();

    let enc_access = vault.encrypt("valid-access-token");
    let enc_refresh = vault.encrypt("valid-refresh-token");
    db.upsert_google_connection(
        session_id,
        &enc_access,
        &enc_refresh,
        "Bearer",
        "https://www.googleapis.com/auth/calendar.app.created",
        "2099-01-01T00:00:00Z",
    )
    .await
    .unwrap();
    db.set_google_calendar_id(session_id, "app-cal").await.unwrap();

    // Seed: 1 past event, 1 legacy (NULL date) event, 1 cancelled in-window event
    db.upsert_google_event_link(session_id, "key-past", "g-past", "app-cal", Some("2026-08-10"))
        .await
        .unwrap();
    db.upsert_google_event_link(session_id, "key-legacy", "g-legacy", "app-cal", None)
        .await
        .unwrap();
    db.upsert_google_event_link(
        session_id,
        "key-cancelled",
        "g-cancelled-in-window",
        "app-cal",
        Some("2026-08-25"),
    )
    .await
    .unwrap();

    let cfg = GoogleOAuthConfig {
        client_id: "cid".into(),
        client_secret: "csec".into(),
        redirect_uri: "http://localhost/cb".into(),
    };
    let google = GoogleCalendarService::new(cfg, db.clone(), vault)
        .with_calendars_url(format!("{}/calendars", server.base_url()));

    let active_events: Vec<CalendarEvent> = serde_json::from_str(
        r#"[
            {
                "ID": "active-1",
                "TENHOCPHAN": "Compilers",
                "TENLOPHOCPHAN": "Compilers(N01)",
                "NGAYHOC": "01/09/2026",
                "GIOBATDAU": 8.0,
                "PHUTBATDAU": 0.0,
                "GIOKETTHUC": 10.0,
                "PHUTKETTHUC": 0.0
            }
        ]"#,
    )
    .unwrap();

    let win_start = chrono::NaiveDate::from_ymd_opt(2026, 8, 20).unwrap();
    let win_end = chrono::NaiveDate::from_ymd_opt(2027, 1, 20).unwrap();
    let res = google
        .sync_events(session_id, &active_events, Some((win_start, win_end)))
        .await
        .unwrap();

    assert!(res.ok);
    assert_eq!(res.created, 1);
    assert_eq!(res.deleted, 1);
    mock_insert.assert_hits(1);
    mock_delete_cancelled.assert_hits(1);
    mock_delete_past.assert_hits(0);
    mock_delete_legacy.assert_hits(0);

    let remaining = db.list_google_event_links(session_id, "app-cal").await.unwrap();
    let remaining_ids: Vec<&str> = remaining.iter().map(|l| l.google_event_id.as_str()).collect();
    assert!(remaining_ids.contains(&"g-past"));
    assert!(remaining_ids.contains(&"g-legacy"));
    assert!(remaining_ids.contains(&"g-active-new"));
    assert!(!remaining_ids.contains(&"g-cancelled-in-window"));
}
