use chrono::NaiveDate;
use httpmock::prelude::*;
use phenikaa_core::{
    export_calendar_files, fetch_calendar, login_with_credentials, write_xlsx, CalendarEvent,
    EduOneSession, CALENDAR_EVENTS_PATH, CLIENT_DOMAIN, LOGIN_API_PATH, PROFILE_INFOS_API_PATH,
};
use tempfile::tempdir;

const SAMPLE_RAW_EDUONE: &str = r#"{
    "success": true,
    "data": {
        "data": [
            {
                "type": "study",
                "title": "Lý thuyết trò chơi",
                "start_at": "2026-12-07T02:30:00Z",
                "end_at": "2026-12-07T03:20:00Z",
                "location": "A4-303 - Tầng 3 - Tòa A4",
                "profile": {
                    "id": "profile-uuid-1",
                    "code": "24010001",
                    "academic_program_name": "Khoa học máy tính"
                },
                "study": {
                    "course": {"id": "c-1", "code": "CSE703082", "name": "Lý thuyết trò chơi"},
                    "section_class_id": "sec-1",
                    "section_class_code": "CSE703082-2-2-26(N01)",
                    "section_class_name": "Lý thuyết trò chơi-2-2-26(N01)",
                    "session_type": "base",
                    "period_session_name": "Tiết 4",
                    "lecturers": ["Dương Thị Kim Huyền", "Phạm Văn Cảnh"],
                    "replacement_reason": null
                },
                "exam": null,
                "experience": null
            },
            {
                "type": "study",
                "title": "Lý thuyết trò chơi",
                "start_at": "2026-12-07T03:25:00Z",
                "end_at": "2026-12-07T04:15:00Z",
                "location": "A4-303 - Tầng 3 - Tòa A4",
                "profile": {
                    "id": "profile-uuid-1",
                    "code": "24010001",
                    "academic_program_name": "Khoa học máy tính"
                },
                "study": {
                    "course": {"id": "c-1", "code": "CSE703082", "name": "Lý thuyết trò chơi"},
                    "section_class_id": "sec-1",
                    "section_class_code": "CSE703082-2-2-26(N01)",
                    "section_class_name": "Lý thuyết trò chơi-2-2-26(N01)",
                    "session_type": "base",
                    "period_session_name": "Tiết 5",
                    "lecturers": ["Phạm Văn Cảnh", "Dương Thị Kim Huyền"],
                    "replacement_reason": null
                },
                "exam": null,
                "experience": null
            },
            {
                "type": "exam",
                "title": "Kỹ năng viết và thuyết trình bằng Tiếng Anh",
                "start_at": "2026-11-19T09:30:00Z",
                "end_at": "2026-11-19T10:30:00Z",
                "location": "A4-401.402 - Tầng 4 - Tòa A4",
                "profile": {
                    "id": "profile-uuid-1",
                    "code": "24010001",
                    "academic_program_name": "Khoa học máy tính"
                },
                "study": null,
                "exam": {
                    "course": {"id": "c-2", "code": "ENG101", "name": "Kỹ năng viết và thuyết trình bằng Tiếng Anh"},
                    "component_title": "THI1",
                    "exam_session_name": "Ca 6",
                    "exam_session_code": "CA6",
                    "exam_format_name": "Tự luận 60p",
                    "candidate_number": "SBD042",
                    "classroom_name": "A4-401.402"
                },
                "experience": null
            }
        ]
    }
}"#;

const SAMPLE_CANONICAL_JSON: &str = r#"[
    {
        "ID": "class-1",
        "TENHOCPHAN": "Học máy nâng cao",
        "TENLOPHOCPHAN": "Học máy nâng cao(N01)<br><br>",
        "NGAYHOC": "24/08/2026",
        "GIOBATDAU": 6.0,
        "PHUTBATDAU": 45.0,
        "GIOKETTHUC": 9.0,
        "PHUTKETTHUC": 25.0,
        "TIETBATDAU": 1.0,
        "TIETKETTHUC": 3.0,
        "TENPHONGHOC": "A1-601",
        "GIANGVIEN": "Phạm Tiến Lâm",
        "PHANLOAI": "LICHHOC"
    },
    {
        "ID": "exam-1",
        "TENHOCPHAN": "Kiến trúc máy tính",
        "DANGKY_LOPHOCPHAN_TEN": "Thi cuối kỳ",
        "NGAYHOC": "28/10/2026",
        "GIOBATDAU": 9.0,
        "PHUTBATDAU": 0.0,
        "GIOKETTHUC": 10.0,
        "PHUTKETTHUC": 0.0,
        "PHONGHOC_TEN": "A2-402",
        "PHANLOAI": "LICHTHI"
    }
]"#;

#[tokio::test]
async fn test_fetch_merges_periods_rotates_tokens_and_exports() {
    let server = MockServer::start();

    let mock = server.mock(|when, then| {
        when.method(GET)
            .path(CALENDAR_EVENTS_PATH)
            .query_param("from_date", "2026-08-01")
            .query_param("to_date", "2027-01-31")
            .header("x-access-token", "initial-access")
            .header("x-refresh-token", "initial-refresh")
            .header("x-client-domain", CLIENT_DOMAIN)
            .header("x-profile-type", "student");
        then.status(200)
            .header("Content-Type", "application/json")
            .header("X-Access-Token", "rotated-access")
            .header("X-Refresh-Token", "rotated-refresh")
            .body(SAMPLE_RAW_EDUONE);
    });

    let mut session = EduOneSession {
        access_token: "initial-access".into(),
        refresh_token: Some("initial-refresh".into()),
        profile_id: None,
        student_profile_info_ids: vec![],
        extra: Default::default(),
    };

    let start = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
    let end = NaiveDate::from_ymd_opt(2027, 1, 31).unwrap();

    let (events, rotated) = fetch_calendar(&mut session, start, end, Some(&server.base_url()), None)
        .await
        .unwrap();

    mock.assert();
    assert!(rotated);
    assert_eq!(session.access_token, "rotated-access");
    assert_eq!(session.refresh_token.as_deref(), Some("rotated-refresh"));

    // 2 consecutive study periods merged into 1 + 1 exam = 2 events
    assert_eq!(events.len(), 2);
    assert!(events[0].is_exam());
    assert_eq!(events[0].ngay_hoc, "19/11/2026");
    assert_eq!(events[0].gio_bat_dau, Some(16.0));
    assert_eq!(events[0].phut_bat_dau, Some(30.0));
    assert!(events[0].attendance().contains("SBD: SBD042"));

    assert!(!events[1].is_exam());
    assert_eq!(events[1].ngay_hoc, "07/12/2026");
    assert_eq!(events[1].gio_bat_dau, Some(9.0));
    assert_eq!(events[1].phut_bat_dau, Some(30.0));
    assert_eq!(events[1].gio_ket_thuc, Some(11.0));
    assert_eq!(events[1].phut_ket_thuc, Some(15.0));
    assert_eq!(events[1].tiet_bat_dau, Some(4.0));
    assert_eq!(events[1].tiet_ket_thuc, Some(5.0));

    // Export using rotated tokens
    let mock2 = server.mock(|when, then| {
        when.method(GET)
            .path(CALENDAR_EVENTS_PATH)
            .header("x-access-token", "rotated-access");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(SAMPLE_RAW_EDUONE);
    });

    let out = tempdir().unwrap();
    let summary = export_calendar_files(
        &mut session,
        start,
        end,
        out.path(),
        "semester",
        "Semester Calendar",
        Some(&server.base_url()),
    )
    .await
    .unwrap();

    mock2.assert();
    assert_eq!(summary.events, 2);
    assert_eq!(summary.classes, 1);
    assert_eq!(summary.exams, 1);
    assert_eq!(summary.date_start.as_deref(), Some("2026-11-19"));
    assert_eq!(summary.date_end.as_deref(), Some("2026-12-07"));
    assert!(out.path().join("semester.json").exists());
    assert!(out.path().join("semester.xlsx").exists());
    assert!(out.path().join("semester.ics").exists());
}

#[tokio::test]
async fn test_login_with_credentials_exchanges_for_student_token() {
    phenikaa_core::configure_outbound_pacing(0, 0);
    let server = MockServer::start();

    let login_mock = server.mock(|when, then| {
        when.method(POST)
            .path(LOGIN_API_PATH)
            .header("x-client-domain", CLIENT_DOMAIN);
        then.status(200)
            .header("Content-Type", "application/json")
            .json_body(serde_json::json!({
                "success": true,
                "data": {
                    "access_token": "user-tok-1",
                    "refresh_token": "user-ref-1"
                }
            }));
    });

    let profile_mock = server.mock(|when, then| {
        when.method(GET)
            .path(PROFILE_INFOS_API_PATH)
            .header("x-access-token", "user-tok-1");
        then.status(200)
            .header("Content-Type", "application/json")
            .json_body(serde_json::json!({
                "success": true,
                "data": {
                    "data": [
                        { "id": "inactive-prof", "status": "inactive" },
                        { "id": "active-prof-uuid", "status": "active" }
                    ]
                }
            }));
    });

    let student_token_mock = server.mock(|when, then| {
        when.method(POST)
            .path(phenikaa_core::GENERATE_STUDENT_TOKEN_API_PATH)
            .header("x-access-token", "user-tok-1")
            .header("x-refresh-token", "user-ref-1")
            .json_body(serde_json::json!({
                "student_profile_info_id": "active-prof-uuid"
            }));
        then.status(200)
            .header("Content-Type", "application/json")
            .json_body(serde_json::json!({
                "success": true,
                "data": {
                    "access_token": "student-tok-1",
                    "refresh_token": "student-ref-1"
                }
            }));
    });

    let session = login_with_credentials(
        "student@phenikaa-uni.edu.vn",
        "secret",
        Some(&server.base_url()),
        None,
    )
    .await
    .unwrap();

    login_mock.assert_hits(1);
    profile_mock.assert_hits(1);
    student_token_mock.assert_hits(1);
    assert_eq!(session.access_token, "student-tok-1");
    assert_eq!(session.refresh_token.as_deref(), Some("student-ref-1"));
    assert_eq!(session.profile_id.as_deref(), Some("active-prof-uuid"));
}

#[tokio::test]
async fn test_login_with_credentials_fetches_tokens_and_profile() {
    let server = MockServer::start();

    let login_mock = server.mock(|when, then| {
        when.method(POST)
            .path(LOGIN_API_PATH)
            .header("x-client-domain", CLIENT_DOMAIN);
        then.status(200)
            .header("Content-Type", "application/json")
            .json_body(serde_json::json!({
                "success": true,
                "data": {
                    "access_token": "tok-1",
                    "refresh_token": "ref-1"
                }
            }));
    });

    let profile_mock = server.mock(|when, then| {
        when.method(GET)
            .path(PROFILE_INFOS_API_PATH)
            .header("x-access-token", "tok-1");
        then.status(200)
            .header("Content-Type", "application/json")
            .json_body(serde_json::json!({
                "success": true,
                "data": {
                    "data": [{ "id": "prof-uuid-1" }]
                }
            }));
    });

    let session = login_with_credentials(
        "student@phenikaa-uni.edu.vn",
        "secret",
        Some(&server.base_url()),
        None,
    )
    .await
    .unwrap();

    login_mock.assert();
    profile_mock.assert();
    assert_eq!(session.access_token, "tok-1");
    assert_eq!(session.refresh_token.as_deref(), Some("ref-1"));
    assert_eq!(session.profile_id.as_deref(), Some("prof-uuid-1"));
}

#[test]
fn test_xlsx_export() {
    let events: Vec<CalendarEvent> = serde_json::from_str(SAMPLE_CANONICAL_JSON).unwrap();
    let out = tempdir().unwrap();
    let xlsx_file = out.path().join("calendar.xlsx");

    write_xlsx(&xlsx_file, &events).unwrap();
    assert!(xlsx_file.exists());
    assert!(xlsx_file.metadata().unwrap().len() > 1000);
}

#[tokio::test]
async fn test_fetch_calendar_returns_rate_limited_with_retry_after() {
    phenikaa_core::configure_outbound_pacing(0, 0);
    let server = MockServer::start();

    let _m429 = server.mock(|when, then| {
        when.method(GET)
            .path("/api/v1/student-academics/timetables/calendar-events");
        then.status(429)
            .header("Retry-After", "45")
            .body("Too Many Requests");
    });

    let mut session = EduOneSession::new("tok-1");
    let start = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
    let end = NaiveDate::from_ymd_opt(2026, 8, 31).unwrap();
    let err = fetch_calendar(&mut session, start, end, Some(&server.base_url()), None)
        .await
        .unwrap_err();

    match err {
        phenikaa_core::ClientError::RateLimited {
            status,
            retry_after_secs,
            ..
        } => {
            assert_eq!(status, 429);
            assert_eq!(retry_after_secs, Some(45));
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
}

#[tokio::test]
async fn test_fetch_calendar_treats_403_waf_block_as_rate_limited() {
    phenikaa_core::configure_outbound_pacing(0, 0);
    let server = MockServer::start();

    let _m403 = server.mock(|when, then| {
        when.method(GET)
            .path("/api/v1/student-academics/timetables/calendar-events");
        then.status(403).body("Access denied by firewall");
    });

    let mut session = EduOneSession::new("tok-1");
    let start = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
    let end = NaiveDate::from_ymd_opt(2026, 8, 31).unwrap();
    let err = fetch_calendar(&mut session, start, end, Some(&server.base_url()), None)
        .await
        .unwrap_err();

    assert!(matches!(
        err,
        phenikaa_core::ClientError::RateLimited { status: 403, .. }
    ));
}

#[tokio::test]
async fn test_fetch_student_profile_fails_fast_on_429() {
    phenikaa_core::configure_outbound_pacing(0, 0);
    let server = MockServer::start();

    let profile_429 = server.mock(|when, then| {
        when.method(GET).path(PROFILE_INFOS_API_PATH);
        then.status(429)
            .header("Retry-After", "15")
            .body("Too Many Requests");
    });
    let users_me = server.mock(|when, then| {
        when.method(GET).path(phenikaa_core::USERS_ME_API_PATH);
        then.status(200).body(r#"{"success":true,"data":{"id":"u1"}}"#);
    });

    let mut session = EduOneSession::new("tok-1");
    let err = phenikaa_core::fetch_student_profile(&mut session, Some(&server.base_url()), None)
        .await
        .unwrap_err();

    assert!(matches!(
        err,
        phenikaa_core::ClientError::RateLimited {
            status: 429,
            retry_after_secs: Some(15),
            ..
        }
    ));
    assert_eq!(profile_429.hits(), 1);
    assert_eq!(users_me.hits(), 0);
}

#[tokio::test]
async fn test_fetch_calendar_refreshes_via_check_auth_on_401_and_retries() {
    phenikaa_core::configure_outbound_pacing(0, 0);
    let server = MockServer::start();

    let expired_cal = server.mock(|when, then| {
        when.method(GET)
            .path(CALENDAR_EVENTS_PATH)
            .header("x-access-token", "expired-access")
            .header("x-refresh-token", "valid-refresh");
        then.status(401).body(r#"{"success":false,"message":"Unauthorized"}"#);
    });

    let check_auth = server.mock(|when, then| {
        when.method(GET)
            .path(phenikaa_core::CHECK_AUTH_API_PATH)
            .header("x-access-token", "expired-access")
            .header("x-refresh-token", "valid-refresh");
        then.status(200)
            .header("X-Access-Token", "fresh-access")
            .header("X-Refresh-Token", "fresh-refresh")
            .body(r#"{"success":true,"data":{"authenticated":true}}"#);
    });

    let fresh_cal = server.mock(|when, then| {
        when.method(GET)
            .path(CALENDAR_EVENTS_PATH)
            .header("x-access-token", "fresh-access")
            .header("x-refresh-token", "fresh-refresh");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(SAMPLE_RAW_EDUONE);
    });

    let mut session = EduOneSession {
        access_token: "expired-access".into(),
        refresh_token: Some("valid-refresh".into()),
        profile_id: None,
        student_profile_info_ids: vec![],
        extra: Default::default(),
    };

    let start = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
    let end = NaiveDate::from_ymd_opt(2027, 1, 31).unwrap();

    let (events, rotated) = fetch_calendar(&mut session, start, end, Some(&server.base_url()), None)
        .await
        .unwrap();

    expired_cal.assert_hits(1);
    check_auth.assert_hits(1);
    fresh_cal.assert_hits(1);
    assert!(rotated);
    assert_eq!(session.access_token, "fresh-access");
    assert_eq!(session.refresh_token.as_deref(), Some("fresh-refresh"));
    assert_eq!(events.len(), 2);
}

#[tokio::test]
async fn test_fetch_calendar_401_without_refresh_token_skips_check_auth() {
    phenikaa_core::configure_outbound_pacing(0, 0);
    let server = MockServer::start();

    let expired_cal = server.mock(|when, then| {
        when.method(GET)
            .path(CALENDAR_EVENTS_PATH)
            .header("x-access-token", "expired-only");
        then.status(401).body("Unauthorized");
    });

    let check_auth = server.mock(|when, then| {
        when.method(GET).path(phenikaa_core::CHECK_AUTH_API_PATH);
        then.status(200).body(r#"{"success":true}"#);
    });

    let mut session = EduOneSession::new("expired-only");
    let start = NaiveDate::from_ymd_opt(2026, 8, 1).unwrap();
    let end = NaiveDate::from_ymd_opt(2026, 8, 31).unwrap();

    let err = fetch_calendar(&mut session, start, end, Some(&server.base_url()), None)
        .await
        .unwrap_err();

    assert!(matches!(err, phenikaa_core::ClientError::SessionExpired));
    expired_cal.assert_hits(1);
    check_auth.assert_hits(0);
}

#[tokio::test]
async fn test_fetch_calendar_chunks_ranges_exceeding_366_days() {
    phenikaa_core::configure_outbound_pacing(0, 0);
    let server = MockServer::start();

    let chunk1_body = r#"{
        "success": true,
        "data": {
            "data": [
                {
                    "type": "exam",
                    "title": "Midterm 2025",
                    "start_at": "2025-11-19T09:30:00Z",
                    "end_at": "2025-11-19T11:00:00Z",
                    "location": "A1-101",
                    "profile": { "id": "profile-uuid-1" },
                    "exam": {
                        "course": { "code": "CSE101", "name": "Intro CS" },
                        "component_title": "Midterm",
                        "exam_session_code": "CA1"
                    }
                }
            ]
        }
    }"#;

    let chunk2_body = r#"{
        "success": true,
        "data": {
            "data": [
                {
                    "type": "exam",
                    "title": "Final 2027",
                    "start_at": "2027-01-15T09:30:00Z",
                    "end_at": "2027-01-15T11:00:00Z",
                    "location": "A2-202",
                    "profile": { "id": "profile-uuid-1" },
                    "exam": {
                        "course": { "code": "CSE202", "name": "Algorithms" },
                        "component_title": "Final",
                        "exam_session_code": "CA2"
                    }
                }
            ]
        }
    }"#;

    let chunk1 = server.mock(|when, then| {
        when.method(GET)
            .path(CALENDAR_EVENTS_PATH)
            .query_param("from_date", "2025-08-01")
            .query_param("to_date", "2026-08-01")
            .header("x-access-token", "tok-1");
        then.status(200)
            .header("Content-Type", "application/json")
            .header("X-Access-Token", "tok-2")
            .body(chunk1_body);
    });

    let chunk2 = server.mock(|when, then| {
        when.method(GET)
            .path(CALENDAR_EVENTS_PATH)
            .query_param("from_date", "2026-08-02")
            .query_param("to_date", "2027-07-31")
            .header("x-access-token", "tok-2");
        then.status(200)
            .header("Content-Type", "application/json")
            .body(chunk2_body);
    });

    let mut session = EduOneSession::new("tok-1");
    let start = NaiveDate::from_ymd_opt(2025, 8, 1).unwrap();
    let end = NaiveDate::from_ymd_opt(2027, 7, 31).unwrap();

    let (events, rotated) = fetch_calendar(&mut session, start, end, Some(&server.base_url()), None)
        .await
        .unwrap();

    chunk1.assert_hits(1);
    chunk2.assert_hits(1);
    assert!(rotated);
    assert_eq!(session.access_token, "tok-2");
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].ngay_hoc, "19/11/2025");
    assert_eq!(events[1].ngay_hoc, "15/01/2027");
}
