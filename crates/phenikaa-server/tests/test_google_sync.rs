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

#[tokio::test]
async fn test_list_unmigrated_google_sessions_targets_legacy_qldt_only() {
    let temp = tempdir().unwrap();
    let db = Database::connect(temp.path().join("notice_targets.db"))
        .await
        .unwrap();
    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let enc_acc = vault.encrypt("acc");
    let enc_ref = vault.encrypt("ref");

    let add_gconn = |sid: &'static str| {
        let db = db.clone();
        let enc_acc = enc_acc.clone();
        let enc_ref = enc_ref.clone();
        async move {
            db.upsert_google_connection(
                sid,
                &enc_acc,
                &enc_ref,
                "Bearer",
                "https://www.googleapis.com/auth/calendar.app.created",
                "2099-01-01T00:00:00Z",
            )
            .await
            .unwrap();
        }
    };

    // 1. Migrated active EduOne user (should be excluded)
    let u1 = db.get_or_create_user("u1", "Migrated").await.unwrap();
    db.create_session("sess-migrated", u1.id, "EduOne", None, None, 24.0)
        .await
        .unwrap();
    db.update_session_credentials("sess-migrated", "p1", "tok1", "fp1")
        .await
        .unwrap();
    db.update_session_sync_result(
        "sess-migrated",
        "2026-12-20T15:00:00Z",
        "ok",
        None,
        Some(phenikaa_server::db::STATUS_ACTIVE),
    )
    .await
    .unwrap();
    db.record_sync_run(&phenikaa_server::db::NewSyncRun {
        session_id: "sess-migrated",
        started_at: "2026-12-20T15:00:00Z",
        finished_at: Some("2026-12-20T15:00:05Z"),
        ok: true,
        refreshed_token: false,
        events: Some(12),
        detail: Some("saved 12 events"),
    })
    .await
    .unwrap();
    add_gconn("sess-migrated").await;

    // 2. Legacy QLDT user whose sync failed -> needs_human (included)
    let u2 = db.get_or_create_user("u2", "Stuck").await.unwrap();
    db.create_session("sess-needs-human", u2.id, "QLDT", None, None, 24.0)
        .await
        .unwrap();
    db.update_session_sync_result(
        "sess-needs-human",
        "2026-12-15T15:00:00Z",
        "error",
        Some("session expired"),
        Some(phenikaa_server::db::STATUS_NEEDS_HUMAN),
    )
    .await
    .unwrap();
    add_gconn("sess-needs-human").await;

    // 3. Pending login user with Google connected (included)
    let u3 = db.get_or_create_user("u3", "Pending").await.unwrap();
    db.create_session("sess-pending", u3.id, "Pending", None, None, 24.0)
        .await
        .unwrap();
    add_gconn("sess-pending").await;

    // 4. Old QLDT session still marked active/ok from before EduOne cutoff
    let u4 = db.get_or_create_user("u4", "OldQLDT").await.unwrap();
    db.create_session("sess-old-qldt", u4.id, "Old", None, None, 24.0)
        .await
        .unwrap();
    db.update_session_credentials("sess-old-qldt", "p4", "tok4", "fp4")
        .await
        .unwrap();
    db.update_session_sync_result(
        "sess-old-qldt",
        "2026-12-01T15:00:00Z",
        "ok",
        None,
        Some(phenikaa_server::db::STATUS_ACTIVE),
    )
    .await
    .unwrap();
    add_gconn("sess-old-qldt").await;

    // 5. Needs-human user WITHOUT Google connection (excluded)
    let u5 = db.get_or_create_user("u5", "NoGoogle").await.unwrap();
    db.create_session("sess-no-google", u5.id, "NoG", None, None, 24.0)
        .await
        .unwrap();

    // Without cutoff: targets needs-human + pending
    let no_cutoff = db.list_unmigrated_google_sessions(None).await.unwrap();
    let ids_no_cutoff: Vec<&str> = no_cutoff.iter().map(|(s, _)| s.id.as_str()).collect();
    assert_eq!(ids_no_cutoff, vec!["sess-needs-human", "sess-pending"]);

    // With EduOne cutoff (using +07:00 offset to verify timezone-aware RFC3339 comparison)
    let with_cutoff = db
        .list_unmigrated_google_sessions(Some("2026-12-12T07:00:00+07:00"))
        .await
        .unwrap();
    let ids_with_cutoff: Vec<&str> = with_cutoff.iter().map(|(s, _)| s.id.as_str()).collect();
    assert_eq!(
        ids_with_cutoff,
        vec!["sess-needs-human", "sess-pending", "sess-old-qldt"]
    );
}

#[tokio::test]
async fn test_upsert_migration_notice_events_creates_three_slots_idempotently() {
    let server = MockServer::start();

    let _mock_cal_check = server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/calendars/app-cal");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"id": "app-cal"}"#);
    });

    let mock_fri = server.mock(|when, then| {
        when.method(POST)
            .path("/calendars/app-cal/events")
            .body_contains("2026-12-25T22:00:00")
            .body_contains("2026-12-25T22:30:00")
            .body_contains("Asia/Ho_Chi_Minh")
            .body_contains("https://calendar.example.edu")
            .body_contains("Kết nối tài khoản EduOne")
            .body_contains("Thịnh hoặc Thái");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"id": "notice-fri"}"#);
    });
    let mock_sat = server.mock(|when, then| {
        when.method(POST)
            .path("/calendars/app-cal/events")
            .body_contains("2026-12-26T22:00:00");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"id": "notice-sat"}"#);
    });
    let mock_sun = server.mock(|when, then| {
        when.method(POST)
            .path("/calendars/app-cal/events")
            .body_contains("2026-12-27T22:00:00");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"id": "notice-sun"}"#);
    });

    let mock_put_fri = server.mock(|when, then| {
        when.method(PUT).path("/calendars/app-cal/events/notice-fri");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"id": "notice-fri"}"#);
    });
    let mock_put_sat = server.mock(|when, then| {
        when.method(PUT).path("/calendars/app-cal/events/notice-sat");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"id": "notice-sat"}"#);
    });
    let mock_put_sun = server.mock(|when, then| {
        when.method(PUT).path("/calendars/app-cal/events/notice-sun");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"id": "notice-sun"}"#);
    });

    let temp = tempdir().unwrap();
    let db = Database::connect(temp.path().join("notice_upsert.db"))
        .await
        .unwrap();
    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();
    let user = db.get_or_create_user("sub-notice", "Notice User").await.unwrap();
    let sid = "sess-notice";
    db.create_session(sid, user.id, "Legacy", None, None, 24.0)
        .await
        .unwrap();
    db.upsert_google_connection(
        sid,
        &vault.encrypt("valid-access-token"),
        &vault.encrypt("valid-refresh-token"),
        "Bearer",
        "https://www.googleapis.com/auth/calendar.app.created",
        "2099-01-01T00:00:00Z",
    )
    .await
    .unwrap();
    db.set_google_calendar_id(sid, "app-cal").await.unwrap();

    // Seed an existing schedule link to verify notice upsert never deletes user schedule events
    db.upsert_google_event_link(sid, "existing-class", "g-class-1", "app-cal", Some("2026-12-26"))
        .await
        .unwrap();

    let cfg = GoogleOAuthConfig {
        client_id: "cid".into(),
        client_secret: "csec".into(),
        redirect_uri: "http://localhost/cb".into(),
    };
    let google = GoogleCalendarService::new(cfg, db.clone(), vault)
        .with_calendars_url(format!("{}/calendars", server.base_url()));

    // Non-Friday rejected
    let thursday = chrono::NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
    assert!(google
        .upsert_migration_notice_events(sid, thursday, "https://calendar.example.edu")
        .await
        .is_err());

    // Unsafe URL rejected
    let friday = chrono::NaiveDate::from_ymd_opt(2026, 12, 25).unwrap();
    assert!(google
        .upsert_migration_notice_events(sid, friday, "javascript:alert(1)")
        .await
        .is_err());

    // First run creates 3 events (Fri/Sat/Sun at 22:00 ICT)
    let first = google
        .upsert_migration_notice_events(sid, friday, "https://calendar.example.edu/")
        .await
        .unwrap();
    assert!(first.ok);
    assert_eq!(first.created, 3);
    assert_eq!(first.updated, 0);
    assert_eq!(first.deleted, 0);
    mock_fri.assert_hits(1);
    mock_sat.assert_hits(1);
    mock_sun.assert_hits(1);

    // Second run updates the same 3 events idempotently (no duplicates)
    let second = google
        .upsert_migration_notice_events(sid, friday, "https://calendar.example.edu")
        .await
        .unwrap();
    assert!(second.ok);
    assert_eq!(second.created, 0);
    assert_eq!(second.updated, 3);
    mock_put_fri.assert_hits(1);
    mock_put_sat.assert_hits(1);
    mock_put_sun.assert_hits(1);

    // Pre-existing class link is preserved alongside the 3 notice links
    let links = db.list_google_event_links(sid, "app-cal").await.unwrap();
    assert_eq!(links.len(), 4);
    assert!(links.iter().any(|l| l.google_event_id == "g-class-1"));
}

#[tokio::test]
async fn test_upsert_test_event_dec_1_midnight_to_everyone_idempotently() {
    let server = MockServer::start();

    let _mock_cal_check = server.mock(|when, then| {
        when.method(httpmock::Method::GET).path("/calendars/app-cal");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"id": "app-cal"}"#);
    });

    let mock_post = server.mock(|when, then| {
        when.method(POST)
            .path("/calendars/app-cal/events")
            .body_contains("2026-12-01T00:00:00")
            .body_contains("2026-12-01T00:30:00")
            .body_contains("Asia/Ho_Chi_Minh");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"id": "test-evt-dec1"}"#);
    });

    let mock_put = server.mock(|when, then| {
        when.method(PUT)
            .path("/calendars/app-cal/events/test-evt-dec1");
        then.status(200)
            .header("content-type", "application/json")
            .body(r#"{"id": "test-evt-dec1"}"#);
    });

    let temp = tempdir().unwrap();
    let db = Database::connect(temp.path().join("test_evt.db"))
        .await
        .unwrap();
    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();

    // Two users: one migrated active, one pending, plus one without Google
    let u1 = db.get_or_create_user("u-all-1", "Active").await.unwrap();
    db.create_session("s1", u1.id, "S1", None, None, 24.0)
        .await
        .unwrap();
    db.update_session_credentials("s1", "p1", "tok1", "fp1")
        .await
        .unwrap();
    db.upsert_google_connection(
        "s1",
        &vault.encrypt("valid-access"),
        &vault.encrypt("valid-refresh"),
        "Bearer",
        "https://www.googleapis.com/auth/calendar.app.created",
        "2099-01-01T00:00:00Z",
    )
    .await
    .unwrap();
    db.set_google_calendar_id("s1", "app-cal").await.unwrap();

    let u2 = db.get_or_create_user("u-all-2", "Pending").await.unwrap();
    db.create_session("s2", u2.id, "S2", None, None, 24.0)
        .await
        .unwrap();
    db.upsert_google_connection(
        "s2",
        &vault.encrypt("valid-access"),
        &vault.encrypt("valid-refresh"),
        "Bearer",
        "https://www.googleapis.com/auth/calendar.app.created",
        "2099-01-01T00:00:00Z",
    )
    .await
    .unwrap();

    let u3 = db.get_or_create_user("u-all-3", "NoGoogle").await.unwrap();
    db.create_session("s3", u3.id, "S3", None, None, 24.0)
        .await
        .unwrap();

    let all_google = db.list_all_google_sessions().await.unwrap();
    let ids: Vec<&str> = all_google.iter().map(|(s, _)| s.id.as_str()).collect();
    assert_eq!(ids, vec!["s1", "s2"]);

    let cfg = GoogleOAuthConfig {
        client_id: "cid".into(),
        client_secret: "csec".into(),
        redirect_uri: "http://localhost/cb".into(),
    };
    let google = GoogleCalendarService::new(cfg, db.clone(), vault)
        .with_calendars_url(format!("{}/calendars", server.base_url()));

    let dec1 = chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
    let first = google.upsert_test_event("s1", dec1).await.unwrap();
    assert!(first.ok);
    assert_eq!(first.created, 1);
    assert_eq!(first.updated, 0);
    mock_post.assert_hits(1);

    let second = google.upsert_test_event("s1", dec1).await.unwrap();
    assert!(second.ok);
    assert_eq!(second.created, 0);
    assert_eq!(second.updated, 1);
    mock_put.assert_hits(1);
}

#[test]
fn test_has_calendar_scope_exact_token_match() {
    use phenikaa_server::google::{has_calendar_scope, APP_CREATED_SCOPE};
    assert!(has_calendar_scope(APP_CREATED_SCOPE));
    assert!(has_calendar_scope(&format!("openid email profile {APP_CREATED_SCOPE}")));
    assert!(!has_calendar_scope("openid email profile"));
    assert!(!has_calendar_scope(""));
    assert!(!has_calendar_scope(&format!("{APP_CREATED_SCOPE}.evil")));
    assert!(!has_calendar_scope(&format!("prefix.{APP_CREATED_SCOPE}")));
}

#[tokio::test]
async fn test_link_google_grant_to_session_links_when_enabled_and_scoped() {
    use phenikaa_server::google::{link_google_grant_to_session, APP_CREATED_SCOPE};

    let temp = tempdir().unwrap();
    let db = Database::connect(temp.path().join("grant_link.db")).await.unwrap();
    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();

    let user = db.get_or_create_user("google:sub-1", "Student").await.unwrap();
    db.create_session("sess-link-1", user.id, "HK1", None, None, 24.0)
        .await
        .unwrap();

    let creds = serde_json::json!({
        "access_token_encrypted": vault.encrypt("grant-access-1"),
        "refresh_token_encrypted": vault.encrypt("grant-refresh-1"),
        "has_refresh": true,
        "scope": format!("openid email profile {APP_CREATED_SCOPE}"),
        "expires_at": "2099-01-01T00:00:00Z",
    });
    db.save_google_user_grant(user.id, "sub-1", "student@example.com", &vault.encrypt(&creds.to_string()))
        .await
        .unwrap();

    let linked = link_google_grant_to_session(&db, &vault, user.id, "sess-link-1")
        .await
        .unwrap();
    assert!(linked);

    let conn = db.get_google_connection("sess-link-1").await.unwrap().expect("linked connection");
    assert_eq!(vault.decrypt(&conn.access_token_encrypted).unwrap(), "grant-access-1");
    assert_eq!(vault.decrypt(&conn.refresh_token_encrypted).unwrap(), "grant-refresh-1");
    assert_eq!(conn.last_error, None);
}

#[tokio::test]
async fn test_link_google_grant_to_session_skips_when_disabled_or_missing_scope() {
    use phenikaa_server::google::{link_google_grant_to_session, APP_CREATED_SCOPE};

    let temp = tempdir().unwrap();
    let db = Database::connect(temp.path().join("grant_skip.db")).await.unwrap();
    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();

    // Case 1: sync_enabled = 0
    let u1 = db.get_or_create_user("google:sub-dis", "Disabled").await.unwrap();
    db.create_session("sess-dis", u1.id, "HK1", None, None, 24.0).await.unwrap();
    let creds1 = serde_json::json!({
        "access_token_encrypted": vault.encrypt("at-1"),
        "refresh_token_encrypted": vault.encrypt("rt-1"),
        "scope": format!("openid email {APP_CREATED_SCOPE}"),
        "expires_at": "2099-01-01T00:00:00Z",
    });
    db.save_google_user_grant(u1.id, "sub-dis", "a@example.com", &vault.encrypt(&creds1.to_string()))
        .await
        .unwrap();
    db.set_google_user_sync(u1.id, false).await.unwrap();

    assert!(!link_google_grant_to_session(&db, &vault, u1.id, "sess-dis").await.unwrap());
    assert!(db.get_google_connection("sess-dis").await.unwrap().is_none());

    // Case 2: missing calendar scope
    let u2 = db.get_or_create_user("google:sub-noscope", "NoScope").await.unwrap();
    db.create_session("sess-noscope", u2.id, "HK1", None, None, 24.0).await.unwrap();
    let creds2 = serde_json::json!({
        "access_token_encrypted": vault.encrypt("at-2"),
        "refresh_token_encrypted": vault.encrypt("rt-2"),
        "scope": "openid email profile",
        "expires_at": "2099-01-01T00:00:00Z",
    });
    db.save_google_user_grant(u2.id, "sub-noscope", "b@example.com", &vault.encrypt(&creds2.to_string()))
        .await
        .unwrap();

    assert!(!link_google_grant_to_session(&db, &vault, u2.id, "sess-noscope").await.unwrap());
    assert!(db.get_google_connection("sess-noscope").await.unwrap().is_none());
}

#[tokio::test]
async fn test_upsert_google_connection_clears_last_error_and_preserves_calendar_id() {
    let temp = tempdir().unwrap();
    let db = Database::connect(temp.path().join("upsert_clear.db")).await.unwrap();
    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();

    let u = db.get_or_create_user("google:sub-err", "Err").await.unwrap();
    db.create_session("sess-err", u.id, "HK1", None, None, 24.0).await.unwrap();
    db.upsert_google_connection(
        "sess-err",
        &vault.encrypt("at-old"),
        &vault.encrypt("rt-old"),
        "Bearer",
        "https://www.googleapis.com/auth/calendar.app.created",
        "2099-01-01T00:00:00Z",
    )
    .await
    .unwrap();
    db.set_google_calendar_id("sess-err", "cal-existing-123").await.unwrap();
    db.set_google_connection_error("sess-err", Some("token expired")).await.unwrap();

    db.upsert_google_connection(
        "sess-err",
        &vault.encrypt("at-new"),
        &vault.encrypt("rt-new"),
        "Bearer",
        "https://www.googleapis.com/auth/calendar.app.created",
        "2099-02-01T00:00:00Z",
    )
    .await
    .unwrap();

    let conn = db.get_google_connection("sess-err").await.unwrap().unwrap();
    assert_eq!(conn.calendar_id.as_deref(), Some("cal-existing-123"));
    assert_eq!(conn.last_error, None);
    assert_eq!(vault.decrypt(&conn.access_token_encrypted).unwrap(), "at-new");
}

#[tokio::test]
async fn test_get_valid_access_token_rejects_empty_refresh_token() {
    let temp = tempdir().unwrap();
    let db = Database::connect(temp.path().join("empty_rt.db")).await.unwrap();
    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();

    let u = db.get_or_create_user("google:sub-rt", "RT").await.unwrap();
    db.create_session("sess-rt", u.id, "HK1", None, None, 24.0).await.unwrap();
    db.upsert_google_connection(
        "sess-rt",
        &vault.encrypt("at-expired"),
        &vault.encrypt(""),
        "Bearer",
        "https://www.googleapis.com/auth/calendar.app.created",
        "2000-01-01T00:00:00Z",
    )
    .await
    .unwrap();
    let conn = db.get_google_connection("sess-rt").await.unwrap().unwrap();

    let cfg = GoogleOAuthConfig {
        client_id: "cid".into(),
        client_secret: "csec".into(),
        redirect_uri: "http://localhost/cb".into(),
    };
    let google = GoogleCalendarService::new(cfg, db, vault);
    let err = google.get_valid_access_token("sess-rt", &conn).await.unwrap_err();
    assert!(
        err.to_string().to_lowercase().contains("refresh token"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn test_update_google_access_token_if_matching_does_not_resurrect_disconnected_session() {
    let temp = tempdir().unwrap();
    let db = Database::connect(temp.path().join("no_resurrect.db")).await.unwrap();
    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();

    let u = db.get_or_create_user("google:sub-race", "Race").await.unwrap();
    db.create_session("sess-race", u.id, "HK1", None, None, 24.0).await.unwrap();
    let rt_enc = vault.encrypt("rt-race-1");
    db.upsert_google_connection(
        "sess-race",
        &vault.encrypt("at-old"),
        &rt_enc,
        "Bearer",
        "https://www.googleapis.com/auth/calendar.app.created",
        "2000-01-01T00:00:00Z",
    )
    .await
    .unwrap();

    // Disconnect deletes the row while a refresh is in flight
    db.delete_google_connection("sess-race").await.unwrap();

    let updated = db
        .update_google_access_token_if_matching(
            "sess-race",
            &rt_enc,
            &vault.encrypt("at-refreshed"),
            "2099-01-01T00:00:00Z",
        )
        .await
        .unwrap();
    assert!(!updated);
    assert!(db.get_google_connection("sess-race").await.unwrap().is_none());
}

#[tokio::test]
async fn test_backfill_google_connections_from_grants_copies_legacy_calendar_id_and_is_idempotent() {
    use phenikaa_server::google::{backfill_google_connections_from_grants, APP_CREATED_SCOPE};

    let temp = tempdir().unwrap();
    let db = Database::connect(temp.path().join("backfill.db")).await.unwrap();
    let vault = TokenVault::new(&fernet::Fernet::generate_key()).unwrap();

    // User 1: legacy Google-login user with google_user_grants + google_calendar_state, no google_connections
    let u1 = db.get_or_create_user("google:legacy-1", "Legacy One").await.unwrap();
    db.create_session("sess-bf-1", u1.id, "Old QLDT", None, None, 24.0)
        .await
        .unwrap();
    let creds1 = serde_json::json!({
        "access_token_encrypted": vault.encrypt("bf-at-1"),
        "refresh_token_encrypted": vault.encrypt("bf-rt-1"),
        "has_refresh": true,
        "scope": format!("openid email profile {APP_CREATED_SCOPE}"),
        "expires_at": "2099-01-01T00:00:00Z",
    });
    db.save_google_user_grant(u1.id, "legacy-1", "u1@example.com", &vault.encrypt(&creds1.to_string()))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO google_calendar_state (session_id, calendar_id, migration_state, updated_at) VALUES (?, ?, 'app_calendar_ready', '2026-10-01T00:00:00Z')",
    )
    .bind("sess-bf-1")
    .bind("legacy-cal-123@group.calendar.google.com")
    .execute(db.pool())
    .await
    .unwrap();

    // User 2: disconnected (sync_enabled = 0) -> must be skipped
    let u2 = db.get_or_create_user("google:legacy-2", "Disconnected").await.unwrap();
    db.create_session("sess-bf-2", u2.id, "Disc", None, None, 24.0).await.unwrap();
    db.save_google_user_grant_with_sync(
        u2.id,
        "legacy-2",
        "u2@example.com",
        &vault.encrypt(&creds1.to_string()),
        false,
    )
    .await
    .unwrap();

    // User 3: granular opt-out (missing calendar scope) -> must be skipped
    let u3 = db.get_or_create_user("google:legacy-3", "NoScope").await.unwrap();
    db.create_session("sess-bf-3", u3.id, "NoScope", None, None, 24.0).await.unwrap();
    let creds3 = serde_json::json!({
        "access_token_encrypted": vault.encrypt("bf-at-3"),
        "refresh_token_encrypted": vault.encrypt("bf-rt-3"),
        "has_refresh": true,
        "scope": "openid email profile",
        "expires_at": "2099-01-01T00:00:00Z",
    });
    db.save_google_user_grant(u3.id, "legacy-3", "u3@example.com", &vault.encrypt(&creds3.to_string()))
        .await
        .unwrap();

    // User 4: already has google_connections -> must not be overwritten
    let u4 = db.get_or_create_user("google:legacy-4", "Existing").await.unwrap();
    db.create_session("sess-bf-4", u4.id, "Existing", None, None, 24.0).await.unwrap();
    db.save_google_user_grant(u4.id, "legacy-4", "u4@example.com", &vault.encrypt(&creds1.to_string()))
        .await
        .unwrap();
    db.upsert_google_connection(
        "sess-bf-4",
        &vault.encrypt("existing-at"),
        &vault.encrypt("existing-rt"),
        "Bearer",
        APP_CREATED_SCOPE,
        "2099-01-01T00:00:00Z",
    )
    .await
    .unwrap();
    db.set_google_calendar_id("sess-bf-4", "existing-cal-456").await.unwrap();

    // First backfill links only User 1 and copies legacy calendar_id
    let count = backfill_google_connections_from_grants(&db, &vault).await.unwrap();
    assert_eq!(count, 1);

    let conn1 = db.get_google_connection("sess-bf-1").await.unwrap().expect("backfilled");
    assert_eq!(vault.decrypt(&conn1.access_token_encrypted).unwrap(), "bf-at-1");
    assert_eq!(vault.decrypt(&conn1.refresh_token_encrypted).unwrap(), "bf-rt-1");
    assert_eq!(
        conn1.calendar_id.as_deref(),
        Some("legacy-cal-123@group.calendar.google.com")
    );

    assert!(db.get_google_connection("sess-bf-2").await.unwrap().is_none());
    assert!(db.get_google_connection("sess-bf-3").await.unwrap().is_none());

    let conn4 = db.get_google_connection("sess-bf-4").await.unwrap().unwrap();
    assert_eq!(conn4.calendar_id.as_deref(), Some("existing-cal-456"));
    assert_eq!(vault.decrypt(&conn4.refresh_token_encrypted).unwrap(), "existing-rt");

    // User 1 is now targeted by list_unmigrated_google_sessions
    let targets = db.list_unmigrated_google_sessions(None).await.unwrap();
    assert!(targets.iter().any(|(s, _)| s.id == "sess-bf-1"));

    // Second backfill is a no-op (idempotent)
    let second = backfill_google_connections_from_grants(&db, &vault).await.unwrap();
    assert_eq!(second, 0);
}
