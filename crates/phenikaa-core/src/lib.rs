pub mod client;
pub mod crypto;
pub mod ics;
pub mod models;
pub mod xlsx;

pub use client::{
    configure_outbound_pacing, convert_eduone_events, ensure_student_token, export_calendar_files,
    fetch_calendar, fetch_student_profile, generate_student_token, login_with_credentials,
    refresh_eduone_session, wait_for_outbound_slot, ClientError, RawEduOneEvent,
};
pub use crypto::{
    CryptoError, EduOneSession, API_BASE_URL, API_VERSION_PATH, CALENDAR_EVENTS_PATH,
    CHECK_AUTH_API_PATH, CLIENT_DOMAIN, GENERATE_STUDENT_TOKEN_API_PATH, LOGIN_API_PATH,
    PORTAL_BASE_URL, PROFILE_INFOS_API_PATH, PROFILE_TYPE, STUDY_MERGE_GAP_MINUTES, TIMEZONE,
    USERS_ME_API_PATH,
};
pub use ics::{generate_ics, generate_ics_with_alerts, write_ics, IcsAlertEvent};
pub use models::{clean_html_breaks, normalize_events, CalendarEvent, ExportSummary};
pub use xlsx::{generate_xlsx_bytes, write_xlsx};
