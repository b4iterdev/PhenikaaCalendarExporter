use crate::crypto::{
    EduOneSession, API_BASE_URL, CALENDAR_EVENTS_PATH, CHECK_AUTH_API_PATH, CLIENT_DOMAIN,
    GENERATE_STUDENT_TOKEN_API_PATH, LOGIN_API_PATH, PORTAL_BASE_URL, PROFILE_INFOS_API_PATH,
    PROFILE_TYPE, STUDY_MERGE_GAP_MINUTES, USERS_ME_API_PATH,
};
use crate::ics::write_ics;
use crate::models::{clean_html_breaks, normalize_events, CalendarEvent, ExportSummary};
use crate::xlsx::write_xlsx;
use chrono::{DateTime, Datelike, FixedOffset, NaiveDate, NaiveDateTime, Timelike};
use regex::Regex;
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, CONNECTION, CONTENT_TYPE, ORIGIN,
    REFERER, USER_AGENT,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use std::time::Duration;
use thiserror::Error;
use tokio::sync::Mutex;

static RATE_LIMIT_MUTEX: Mutex<Option<tokio::time::Instant>> = Mutex::const_new(None);
static OUTBOUND_MIN_INTERVAL_MS: AtomicU64 = AtomicU64::new(2000);
static OUTBOUND_JITTER_MS: AtomicU64 = AtomicU64::new(500);
static JITTER_COUNTER: AtomicU64 = AtomicU64::new(1);
const DEFAULT_EVENT_TYPES: [&str; 3] = ["study", "exam", "experience"];
/// EduOne rejects calendar requests wider than 366 days (`STUDENT_CALENDAR.DATE_RANGE_TOO_WIDE`).
/// An inclusive span of `from_date + 365 days` covers at most 366 calendar days.
const MAX_CALENDAR_CHUNK_SPAN_DAYS: u64 = 365;

static PERIOD_NUM_REGEX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+)").unwrap());

#[derive(Error, Debug)]
pub enum ClientError {
    #[error("start date must not be after end date")]
    InvalidDateRange,
    #[error("session requires access_token")]
    MissingCredentials,
    #[error("crypto error: {0}")]
    Crypto(#[from] crate::crypto::CryptoError),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("http request failed: {0}")]
    Http(#[from] reqwest::Error),
    #[error("EduOne session expired; sign in again and refresh your tokens")]
    SessionExpired,
    #[error("EduOne rate-limited or blocked request (HTTP {status}): {body}")]
    RateLimited {
        status: u16,
        retry_after_secs: Option<u64>,
        body: String,
    },
    #[error("EduOne API returned HTTP {0}: {1}")]
    HttpStatus(u16, String),
    #[error("EduOne API error: {0}")]
    ApiError(String),
    #[error("no calendar events found")]
    NoEventsFound,
    #[error("xlsx error: {0}")]
    Xlsx(#[from] crate::xlsx::XlsxExportError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub fn configure_outbound_pacing(min_interval_ms: u64, jitter_ms: u64) {
    OUTBOUND_MIN_INTERVAL_MS.store(min_interval_ms, Ordering::SeqCst);
    OUTBOUND_JITTER_MS.store(jitter_ms, Ordering::SeqCst);
}

fn compute_jitter_ms(max_jitter_ms: u64) -> u64 {
    if max_jitter_ms == 0 {
        return 0;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    let seq = JITTER_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mixed = nanos ^ seq.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    if max_jitter_ms == u64::MAX {
        mixed
    } else {
        mixed % (max_jitter_ms + 1)
    }
}

fn parse_retry_after(headers: &HeaderMap) -> Option<u64> {
    headers
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .and_then(|s| s.parse::<u64>().ok())
}

pub async fn wait_for_outbound_slot() {
    let mut last_guard = RATE_LIMIT_MUTEX.lock().await;
    let min_interval_ms = OUTBOUND_MIN_INTERVAL_MS.load(Ordering::SeqCst);
    let jitter_ms = OUTBOUND_JITTER_MS.load(Ordering::SeqCst);
    let required_gap = Duration::from_millis(min_interval_ms.saturating_add(compute_jitter_ms(jitter_ms)));

    if !required_gap.is_zero() {
        if let Some(last) = *last_guard {
            let elapsed = last.elapsed();
            if elapsed < required_gap {
                tokio::time::sleep(required_gap - elapsed).await;
            }
        }
    }
    *last_guard = Some(tokio::time::Instant::now());
}

fn eduone_headers(session: Option<&EduOneSession>) -> Result<HeaderMap, ClientError> {
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        ACCEPT_LANGUAGE,
        HeaderValue::from_static("vi-VN,vi;q=0.9,en-US;q=0.8,en;q=0.7"),
    );
    headers.insert(CONNECTION, HeaderValue::from_static("keep-alive"));
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36",
        ),
    );
    headers.insert(ORIGIN, HeaderValue::from_static(PORTAL_BASE_URL));
    headers.insert(
        REFERER,
        HeaderValue::from_static("https://student.eduone.edu.vn/"),
    );
    headers.insert(
        HeaderName::from_static("x-client-domain"),
        HeaderValue::from_static(CLIENT_DOMAIN),
    );
    headers.insert(
        HeaderName::from_static("x-profile-type"),
        HeaderValue::from_static(PROFILE_TYPE),
    );

    if let Some(sess) = session {
        let access = sess.access_token.trim();
        if !access.is_empty() {
            headers.insert(
                HeaderName::from_static("x-access-token"),
                HeaderValue::from_str(access).map_err(|_| ClientError::MissingCredentials)?,
            );
        }
        if let Some(ref refresh) = sess.refresh_token {
            let trimmed = refresh.trim();
            if !trimmed.is_empty() {
                if let Ok(val) = HeaderValue::from_str(trimmed) {
                    headers.insert(HeaderName::from_static("x-refresh-token"), val);
                }
            }
        }
    }
    Ok(headers)
}

fn apply_rotated_tokens(headers: &HeaderMap, session: &mut EduOneSession) -> bool {
    let mut rotated = false;
    if let Some(new_access) = headers
        .get("x-access-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if new_access != session.access_token {
            session.access_token = new_access.to_string();
            rotated = true;
        }
    }
    if let Some(new_refresh) = headers
        .get("x-refresh-token")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if session.refresh_token.as_deref() != Some(new_refresh) {
            session.refresh_token = Some(new_refresh.to_string());
            rotated = true;
        }
    }
    rotated
}

#[derive(Deserialize)]
struct EduOneEnvelope {
    success: Option<bool>,
    message: Option<String>,
    error: Option<serde_json::Value>,
    data: Option<serde_json::Value>,
}

#[derive(Serialize)]
struct LoginRequest<'a> {
    username: &'a str,
    password: &'a str,
}

#[derive(Serialize)]
struct GenerateStudentTokenRequest<'a> {
    student_profile_info_id: &'a str,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawEduOneEvent {
    #[serde(rename = "type", default)]
    pub event_type: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub start_at: Option<String>,
    #[serde(default)]
    pub end_at: Option<String>,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub course_code: Option<String>,
    #[serde(default)]
    pub profile: Option<RawProfile>,
    #[serde(default)]
    pub study: Option<RawStudy>,
    #[serde(default)]
    pub exam: Option<RawExam>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawProfile {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub academic_program_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawCourse {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawSectionClass {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawStudy {
    #[serde(default)]
    pub course: Option<RawCourse>,
    #[serde(default)]
    pub course_code: Option<String>,
    #[serde(default)]
    pub section_class: Option<RawSectionClass>,
    #[serde(default)]
    pub section_class_id: Option<String>,
    #[serde(default)]
    pub section_class_code: Option<String>,
    #[serde(default)]
    pub section_class_name: Option<String>,
    #[serde(default)]
    pub session_type: Option<String>,
    #[serde(default)]
    pub period_session_name: Option<String>,
    #[serde(default)]
    pub lecturers: Vec<serde_json::Value>,
    #[serde(default)]
    pub replacement_reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct RawExam {
    #[serde(default)]
    pub course: Option<RawCourse>,
    #[serde(default)]
    pub component_title: Option<String>,
    #[serde(default)]
    pub exam_session_name: Option<String>,
    #[serde(default)]
    pub exam_session_code: Option<String>,
    #[serde(default)]
    pub exam_session: Option<String>,
    #[serde(default)]
    pub exam_format_name: Option<String>,
    #[serde(default)]
    pub exam_format: Option<String>,
    #[serde(default)]
    pub candidate_number: Option<String>,
    #[serde(default)]
    pub exam_number: Option<String>,
    #[serde(default)]
    pub classroom_name: Option<String>,
}

fn parse_iso_local(value: &str) -> Option<NaiveDateTime> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let vn_offset = FixedOffset::east_opt(7 * 3600)?;
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&vn_offset).naive_local());
    }
    NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S").ok()
}

fn parse_period_number(period_name: Option<&str>) -> Option<i64> {
    let text = period_name?.trim();
    if text.is_empty() || text.to_lowercase().contains("không xác định") {
        return None;
    }
    PERIOD_NUM_REGEX
        .captures(text)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<i64>().ok())
}

fn extract_lecturers(values: &[serde_json::Value]) -> Vec<String> {
    let mut names = Vec::new();
    for item in values {
        let name = if let Some(s) = item.as_str() {
            s.trim().to_string()
        } else if let Some(obj) = item.as_object() {
            obj.get("name")
                .or_else(|| obj.get("full_name"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("")
                .to_string()
        } else {
            String::new()
        };
        if !name.is_empty() && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

fn session_period_label(dt: NaiveDateTime) -> &'static str {
    if dt.hour() < 12 {
        "Sáng"
    } else if dt.hour() < 18 {
        "Chiều"
    } else {
        "Tối"
    }
}

fn stable_event_id(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    let joined = parts
        .iter()
        .map(|s| s.trim())
        .collect::<Vec<_>>()
        .join("|");
    hasher.update(joined.as_bytes());
    let hex = format!("{:x}", hasher.finalize());
    format!("eduone-{}", &hex[..24])
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct StudyMergeKey {
    profile_id: String,
    local_date: String,
    section_key: String,
    location: String,
    sorted_lecturers: Vec<String>,
    session_type: String,
}

struct StudyBlock {
    merge_key: StudyMergeKey,
    profile_id: String,
    course_name: String,
    course_code: String,
    section_id: String,
    section_code: String,
    section_name: String,
    location: String,
    lecturers: Vec<String>,
    periods: Vec<i64>,
    replacement_reason: String,
    start_dt: NaiveDateTime,
    end_dt: NaiveDateTime,
}

pub fn convert_eduone_events(raw_events: Vec<RawEduOneEvent>) -> Vec<CalendarEvent> {
    let mut study_items: Vec<StudyBlock> = Vec::new();
    let mut converted: Vec<CalendarEvent> = Vec::new();

    for raw in raw_events {
        let Some(start_str) = raw.start_at.as_deref() else {
            continue;
        };
        let Some(end_str) = raw.end_at.as_deref() else {
            continue;
        };
        let (Some(start_dt), Some(end_dt)) = (parse_iso_local(start_str), parse_iso_local(end_str))
        else {
            continue;
        };

        let event_type = raw
            .event_type
            .as_deref()
            .unwrap_or("study")
            .trim()
            .to_lowercase();
        let profile = raw.profile.unwrap_or_default();
        let profile_id = profile.id.unwrap_or_default().trim().to_string();
        let program_name = clean_html_breaks(profile.academic_program_name.as_deref());
        let title = clean_html_breaks(raw.title.as_deref());
        let location = clean_html_breaks(raw.location.as_deref());

        if event_type == "study" {
            let study = raw.study.unwrap_or_default();
            let course = study.course.unwrap_or_default();
            let section_class = study.section_class.unwrap_or_default();
            let course_name = if !title.is_empty() {
                title
            } else {
                clean_html_breaks(course.name.as_deref())
            };
            let course_code = clean_html_breaks(
                course
                    .code
                    .as_deref()
                    .or(study.course_code.as_deref())
                    .or(raw.course_code.as_deref()),
            );
            let section_id = clean_html_breaks(study.section_class_id.as_deref());
            let section_code = clean_html_breaks(
                study
                    .section_class_code
                    .as_deref()
                    .or(section_class.code.as_deref()),
            );
            let section_name = clean_html_breaks(
                study
                    .section_class_name
                    .as_deref()
                    .or(section_class.name.as_deref())
                    .or(if section_code.is_empty() {
                        None
                    } else {
                        Some(section_code.as_str())
                    }),
            );
            let lecturers = extract_lecturers(&study.lecturers);
            let mut sorted_lecturers = lecturers.clone();
            sorted_lecturers.sort();
            let session_type = clean_html_breaks(study.session_type.as_deref());
            let period = parse_period_number(study.period_session_name.as_deref());
            let replacement_reason = clean_html_breaks(study.replacement_reason.as_deref());

            let section_key = if !section_id.is_empty() {
                section_id.clone()
            } else if !section_code.is_empty() {
                section_code.clone()
            } else {
                course_name.clone()
            };

            let merge_key = StudyMergeKey {
                profile_id: profile_id.clone(),
                local_date: format!(
                    "{:04}-{:02}-{:02}",
                    start_dt.year(),
                    start_dt.month(),
                    start_dt.day()
                ),
                section_key,
                location: location.clone(),
                sorted_lecturers,
                session_type,
            };

            study_items.push(StudyBlock {
                merge_key,
                profile_id,
                course_name,
                course_code,
                section_id,
                section_code,
                section_name,
                location,
                lecturers,
                periods: period.into_iter().collect(),
                replacement_reason,
                start_dt,
                end_dt,
            });
        } else if event_type == "exam" {
            let exam = raw.exam.unwrap_or_default();
            let course = exam.course.unwrap_or_default();
            let course_name = if !title.is_empty() {
                title
            } else {
                clean_html_breaks(course.name.as_deref())
            };
            let course_code =
                clean_html_breaks(course.code.as_deref().or(raw.course_code.as_deref()));
            let component = clean_html_breaks(exam.component_title.as_deref());
            let session_name = clean_html_breaks(
                exam.exam_session_name
                    .as_deref()
                    .or(exam.exam_session.as_deref()),
            );
            let session_code = clean_html_breaks(exam.exam_session_code.as_deref());
            let exam_format = clean_html_breaks(
                exam.exam_format_name
                    .as_deref()
                    .or(exam.exam_format.as_deref()),
            );
            let candidate_number = clean_html_breaks(
                exam.candidate_number
                    .as_deref()
                    .or(exam.exam_number.as_deref()),
            );
            let room = if !location.is_empty() {
                location
            } else {
                clean_html_breaks(exam.classroom_name.as_deref())
            };

            let section_label = [component, session_name.clone(), exam_format]
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            let note = if !candidate_number.is_empty() {
                format!("SBD: {candidate_number}")
            } else {
                String::new()
            };

            let id_course = if !course_code.is_empty() {
                course_code.as_str()
            } else {
                course_name.as_str()
            };
            let id_sess = if !session_code.is_empty() {
                session_code.as_str()
            } else {
                session_name.as_str()
            };
            let iso = start_dt.format("%Y-%m-%dT%H:%M:%S").to_string();
            let event_id = stable_event_id(&["exam", &profile_id, id_course, id_sess, &iso]);

            let mut extra = HashMap::new();
            extra.insert(
                "EDUONE_TYPE".to_string(),
                serde_json::Value::String("exam".to_string()),
            );
            if !course_code.is_empty() {
                extra.insert(
                    "COURSE_CODE".to_string(),
                    serde_json::Value::String(course_code),
                );
            }

            converted.push(CalendarEvent {
                id: Some(event_id),
                ten_hoc_phan: Some(course_name),
                ten_lop_hoc_phan: Some(section_label),
                dang_ky_lop_hoc_phan_ten: None,
                ngay_hoc: start_dt.format("%d/%m/%Y").to_string(),
                gio_bat_dau: Some(start_dt.hour() as f64),
                phut_bat_dau: Some(start_dt.minute() as f64),
                gio_ket_thuc: Some(end_dt.hour() as f64),
                phut_ket_thuc: Some(end_dt.minute() as f64),
                tiet_bat_dau: None,
                tiet_ket_thuc: None,
                ten_phong_hoc: Some(room),
                phong_hoc_ten: None,
                giang_vien: Some(String::new()),
                phan_loai: Some("LICHTHI".to_string()),
                buoi_hoc: Some(session_period_label(start_dt).to_string()),
                thong_tin_chuyen_can: Some(note),
                extra,
            });
        } else {
            let iso = start_dt.format("%Y-%m-%dT%H:%M:%S").to_string();
            let event_id = stable_event_id(&[&event_type, &profile_id, &title, &location, &iso]);
            let mut extra = HashMap::new();
            extra.insert(
                "EDUONE_TYPE".to_string(),
                serde_json::Value::String(event_type),
            );
            converted.push(CalendarEvent {
                id: Some(event_id),
                ten_hoc_phan: Some(title),
                ten_lop_hoc_phan: Some(program_name),
                dang_ky_lop_hoc_phan_ten: None,
                ngay_hoc: start_dt.format("%d/%m/%Y").to_string(),
                gio_bat_dau: Some(start_dt.hour() as f64),
                phut_bat_dau: Some(start_dt.minute() as f64),
                gio_ket_thuc: Some(end_dt.hour() as f64),
                phut_ket_thuc: Some(end_dt.minute() as f64),
                tiet_bat_dau: None,
                tiet_ket_thuc: None,
                ten_phong_hoc: Some(location),
                phong_hoc_ten: None,
                giang_vien: Some(String::new()),
                phan_loai: Some("LICHHOC".to_string()),
                buoi_hoc: Some(session_period_label(start_dt).to_string()),
                thong_tin_chuyen_can: Some(String::new()),
                extra,
            });
        }
    }

    study_items.sort_by(|a, b| {
        a.merge_key
            .cmp(&b.merge_key)
            .then_with(|| a.start_dt.cmp(&b.start_dt))
            .then_with(|| a.end_dt.cmp(&b.end_dt))
    });

    let max_gap = chrono::Duration::minutes(STUDY_MERGE_GAP_MINUTES);
    let mut merged: Vec<StudyBlock> = Vec::new();
    for item in study_items {
        let should_merge = merged.last().is_some_and(|prev| {
            prev.merge_key == item.merge_key
                && item.start_dt >= prev.start_dt
                && item.start_dt.signed_duration_since(prev.end_dt) <= max_gap
        });
        if should_merge {
            let prev = merged.last_mut().unwrap();
            if item.end_dt > prev.end_dt {
                prev.end_dt = item.end_dt;
            }
            prev.periods.extend(item.periods);
            if prev.replacement_reason.is_empty() && !item.replacement_reason.is_empty() {
                prev.replacement_reason = item.replacement_reason;
            }
        } else {
            merged.push(item);
        }
    }

    for mut block in merged {
        block.periods.sort_unstable();
        block.periods.dedup();
        let tiet_start = block.periods.first().map(|&p| p as f64);
        let tiet_end = block.periods.last().map(|&p| p as f64);
        let section_id_or_name = if !block.section_id.is_empty() {
            block.section_id.as_str()
        } else if !block.section_code.is_empty() {
            block.section_code.as_str()
        } else {
            block.course_name.as_str()
        };
        let iso = block.start_dt.format("%Y-%m-%dT%H:%M:%S").to_string();
        let event_id =
            stable_event_id(&["study", &block.profile_id, section_id_or_name, &iso]);

        let mut extra = HashMap::new();
        extra.insert(
            "EDUONE_TYPE".to_string(),
            serde_json::Value::String("study".to_string()),
        );
        if !block.course_code.is_empty() {
            extra.insert(
                "COURSE_CODE".to_string(),
                serde_json::Value::String(block.course_code),
            );
        }
        if !block.section_code.is_empty() {
            extra.insert(
                "SECTION_CLASS_CODE".to_string(),
                serde_json::Value::String(block.section_code),
            );
        }

        converted.push(CalendarEvent {
            id: Some(event_id),
            ten_hoc_phan: Some(block.course_name),
            ten_lop_hoc_phan: Some(block.section_name),
            dang_ky_lop_hoc_phan_ten: None,
            ngay_hoc: block.start_dt.format("%d/%m/%Y").to_string(),
            gio_bat_dau: Some(block.start_dt.hour() as f64),
            phut_bat_dau: Some(block.start_dt.minute() as f64),
            gio_ket_thuc: Some(block.end_dt.hour() as f64),
            phut_ket_thuc: Some(block.end_dt.minute() as f64),
            tiet_bat_dau: tiet_start,
            tiet_ket_thuc: tiet_end,
            ten_phong_hoc: Some(block.location),
            phong_hoc_ten: None,
            giang_vien: Some(block.lecturers.join(", ")),
            phan_loai: Some("LICHHOC".to_string()),
            buoi_hoc: Some(session_period_label(block.start_dt).to_string()),
            thong_tin_chuyen_can: Some(block.replacement_reason),
            extra,
        });
    }

    normalize_events(converted)
}

fn extract_student_profile_id(val: &serde_json::Value) -> Option<String> {
    let arr = val
        .pointer("/data/data")
        .and_then(|v| v.as_array())
        .or_else(|| val.pointer("/data").and_then(|v| v.as_array()))?;
    let active = arr.iter().find(|item| {
        item.get("status")
            .and_then(|s| s.as_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("active"))
    });
    active
        .or_else(|| arr.first())?
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

async fn fetch_student_profile_info_id(
    session: &mut EduOneSession,
    base_url: Option<&str>,
    timeout: Option<Duration>,
) -> Result<Option<String>, ClientError> {
    if session.access_token.trim().is_empty() {
        return Err(ClientError::MissingCredentials);
    }
    let base = base_url.unwrap_or(API_BASE_URL).trim_end_matches('/');
    let headers = eduone_headers(Some(session))?;
    let client = reqwest::Client::builder()
        .timeout(timeout.unwrap_or(Duration::from_secs(30)))
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .build()?;

    let profile_url = format!("{base}{PROFILE_INFOS_API_PATH}");
    wait_for_outbound_slot().await;
    if let Ok(resp) = client.get(&profile_url).send().await {
        let status = resp.status();
        if matches!(status.as_u16(), 403 | 429 | 503) {
            let retry_after_secs = parse_retry_after(resp.headers());
            let body = resp.text().await.unwrap_or_default();
            return Err(ClientError::RateLimited {
                status: status.as_u16(),
                retry_after_secs,
                body,
            });
        }
        if status.is_success() {
            apply_rotated_tokens(resp.headers(), session);
            if let Ok(val) = resp.json::<serde_json::Value>().await {
                if let Some(id) = extract_student_profile_id(&val) {
                    session.profile_id = Some(id.clone());
                    return Ok(Some(id));
                }
            }
        }
    }
    Ok(None)
}

async fn fetch_users_me_id(
    session: &mut EduOneSession,
    base_url: Option<&str>,
    timeout: Option<Duration>,
) -> Result<Option<String>, ClientError> {
    if session.access_token.trim().is_empty() {
        return Err(ClientError::MissingCredentials);
    }
    let base = base_url.unwrap_or(API_BASE_URL).trim_end_matches('/');
    let headers = eduone_headers(Some(session))?;
    let client = reqwest::Client::builder()
        .timeout(timeout.unwrap_or(Duration::from_secs(30)))
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .build()?;

    let me_url = format!("{base}{USERS_ME_API_PATH}");
    wait_for_outbound_slot().await;
    if let Ok(resp) = client.get(&me_url).send().await {
        let status = resp.status();
        if matches!(status.as_u16(), 403 | 429 | 503) {
            let retry_after_secs = parse_retry_after(resp.headers());
            let body = resp.text().await.unwrap_or_default();
            return Err(ClientError::RateLimited {
                status: status.as_u16(),
                retry_after_secs,
                body,
            });
        }
        if status.is_success() {
            apply_rotated_tokens(resp.headers(), session);
            if let Ok(val) = resp.json::<serde_json::Value>().await {
                if let Some(id) = val
                    .pointer("/data/id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    session.profile_id = Some(id.to_string());
                    return Ok(Some(id.to_string()));
                }
            }
        }
    }
    Ok(None)
}

pub async fn fetch_student_profile(
    session: &mut EduOneSession,
    base_url: Option<&str>,
    timeout: Option<Duration>,
) -> Result<Option<String>, ClientError> {
    if let Some(id) = fetch_student_profile_info_id(session, base_url, timeout).await? {
        return Ok(Some(id));
    }
    if let Some(id) = fetch_users_me_id(session, base_url, timeout).await? {
        return Ok(Some(id));
    }
    Ok(session.profile_id.clone())
}

pub async fn ensure_student_token(
    session: &mut EduOneSession,
    base_url: Option<&str>,
    timeout: Option<Duration>,
) -> Result<bool, ClientError> {
    if let Some(profile_id) = fetch_student_profile_info_id(session, base_url, timeout).await? {
        return generate_student_token(session, &profile_id, base_url, timeout).await;
    }
    let _ = fetch_users_me_id(session, base_url, timeout).await?;
    Ok(false)
}

pub async fn generate_student_token(
    session: &mut EduOneSession,
    student_profile_info_id: &str,
    base_url: Option<&str>,
    timeout: Option<Duration>,
) -> Result<bool, ClientError> {
    if session.access_token.trim().is_empty() {
        return Err(ClientError::MissingCredentials);
    }
    let profile_id = student_profile_info_id.trim();
    if profile_id.is_empty() {
        return Ok(false);
    }

    let base = base_url.unwrap_or(API_BASE_URL).trim_end_matches('/');
    let url = format!("{base}{GENERATE_STUDENT_TOKEN_API_PATH}");
    let headers = eduone_headers(Some(session))?;
    let client = reqwest::Client::builder()
        .timeout(timeout.unwrap_or(Duration::from_secs(30)))
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .build()?;

    wait_for_outbound_slot().await;
    let resp = client
        .post(&url)
        .json(&GenerateStudentTokenRequest {
            student_profile_info_id: profile_id,
        })
        .send()
        .await?;
    let status = resp.status();
    if status.as_u16() == 401 {
        return Err(ClientError::SessionExpired);
    }
    if matches!(status.as_u16(), 403 | 429 | 503) {
        let retry_after_secs = parse_retry_after(resp.headers());
        let body = resp.text().await.unwrap_or_default();
        return Err(ClientError::RateLimited {
            status: status.as_u16(),
            retry_after_secs,
            body,
        });
    }
    if !status.is_success() {
        return Ok(false);
    }

    apply_rotated_tokens(resp.headers(), session);
    let Ok(envelope) = resp.json::<EduOneEnvelope>().await else {
        return Ok(false);
    };
    if envelope.success == Some(false) {
        return Ok(false);
    }
    let Some(data) = envelope.data else {
        return Ok(false);
    };
    let inner = data.get("data").unwrap_or(&data);
    let Some(access_token) = inner
        .get("access_token")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(false);
    };
    session.access_token = access_token.to_string();
    if let Some(refresh_token) = inner
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        session.refresh_token = Some(refresh_token.to_string());
    }
    session.profile_id = Some(profile_id.to_string());
    Ok(true)
}

pub async fn login_with_credentials(
    username: &str,
    password: &str,
    base_url: Option<&str>,
    timeout: Option<Duration>,
) -> Result<EduOneSession, ClientError> {
    let clean_user = username.trim();
    if clean_user.is_empty() || password.is_empty() {
        return Err(ClientError::MissingCredentials);
    }

    let base = base_url.unwrap_or(API_BASE_URL).trim_end_matches('/');
    let url = format!("{base}{LOGIN_API_PATH}");
    let headers = eduone_headers(None)?;

    wait_for_outbound_slot().await;

    let client = reqwest::Client::builder()
        .timeout(timeout.unwrap_or(Duration::from_secs(30)))
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .build()?;

    let response = client
        .post(&url)
        .json(&LoginRequest {
            username: clean_user,
            password,
        })
        .send()
        .await?;

    let status = response.status();
    if status.as_u16() == 401 {
        return Err(ClientError::SessionExpired);
    }
    if matches!(status.as_u16(), 403 | 429 | 503) {
        let retry_after_secs = parse_retry_after(response.headers());
        let body = response.text().await.unwrap_or_default();
        return Err(ClientError::RateLimited {
            status: status.as_u16(),
            retry_after_secs,
            body,
        });
    }
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        return Err(ClientError::HttpStatus(status.as_u16(), text));
    }

    let envelope: EduOneEnvelope = response.json().await?;
    if envelope.success == Some(false) {
        let msg = envelope
            .message
            .or_else(|| envelope.error.map(|e| e.to_string()))
            .unwrap_or_else(|| "login failed".into());
        return Err(ClientError::ApiError(msg));
    }

    let data = envelope
        .data
        .ok_or_else(|| ClientError::ApiError("EduOne login returned empty data".into()))?;
    let inner = data.get("data").unwrap_or(&data);
    let access_token = inner
        .get("access_token")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ClientError::ApiError("EduOne login did not return access_token".into()))?
        .to_string();
    let refresh_token = inner
        .get("refresh_token")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let mut session = EduOneSession {
        access_token,
        refresh_token,
        ..Default::default()
    };
    match ensure_student_token(&mut session, base_url, timeout).await {
        Ok(_) => {}
        Err(err @ ClientError::RateLimited { .. })
        | Err(err @ ClientError::SessionExpired) => return Err(err),
        Err(_) => {}
    }
    Ok(session)
}

pub async fn refresh_eduone_session(
    session: &mut EduOneSession,
    base_url: Option<&str>,
    timeout: Option<Duration>,
) -> Result<bool, ClientError> {
    if session.access_token.trim().is_empty() {
        return Err(ClientError::MissingCredentials);
    }
    if session
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_none()
    {
        return Ok(false);
    }

    let base = base_url.unwrap_or(API_BASE_URL).trim_end_matches('/');
    let url = format!("{base}{CHECK_AUTH_API_PATH}");
    let headers = eduone_headers(Some(session))?;
    let client = reqwest::Client::builder()
        .timeout(timeout.unwrap_or(Duration::from_secs(30)))
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .build()?;

    wait_for_outbound_slot().await;
    let resp = client.get(&url).send().await?;
    let status = resp.status();
    if matches!(status.as_u16(), 403 | 429 | 503) {
        let retry_after_secs = parse_retry_after(resp.headers());
        let body = resp.text().await.unwrap_or_default();
        return Err(ClientError::RateLimited {
            status: status.as_u16(),
            retry_after_secs,
            body,
        });
    }

    let rotated = apply_rotated_tokens(resp.headers(), session);
    if status.as_u16() == 401 && !rotated {
        return Ok(false);
    }
    Ok(rotated)
}

fn calendar_date_chunks(start: NaiveDate, end: NaiveDate) -> Vec<(NaiveDate, NaiveDate)> {
    let mut chunks = Vec::new();
    let mut cursor = start;
    while cursor <= end {
        let chunk_end = cursor
            .checked_add_days(chrono::Days::new(MAX_CALENDAR_CHUNK_SPAN_DAYS))
            .map_or(end, |d| d.min(end));
        chunks.push((cursor, chunk_end));
        match chunk_end.succ_opt() {
            Some(next) if next <= end => cursor = next,
            _ => break,
        }
    }
    chunks
}

async fn fetch_calendar_chunk(
    session: &mut EduOneSession,
    start: NaiveDate,
    end: NaiveDate,
    target_url: &str,
    base_url: Option<&str>,
    timeout: Option<Duration>,
) -> Result<(Vec<RawEduOneEvent>, bool), ClientError> {
    let mut query: Vec<(&str, String)> = vec![
        ("from_date", start.format("%Y-%m-%d").to_string()),
        ("to_date", end.format("%Y-%m-%d").to_string()),
    ];
    for event_type in DEFAULT_EVENT_TYPES {
        query.push(("types", event_type.to_string()));
    }
    for pid in &session.student_profile_info_ids {
        let trimmed = pid.trim();
        if !trimmed.is_empty() {
            query.push(("student_profile_info_ids", trimmed.to_string()));
        }
    }

    let mut rotated_any = false;
    let mut tried_refresh = false;

    let response = loop {
        let headers = eduone_headers(Some(session))?;
        wait_for_outbound_slot().await;

        let client = reqwest::Client::builder()
            .timeout(timeout.unwrap_or(Duration::from_secs(120)))
            .redirect(reqwest::redirect::Policy::none())
            .default_headers(headers)
            .build()?;

        let response = client.get(target_url).query(&query).send().await?;
        let status = response.status();

        if status.as_u16() == 401 {
            if !tried_refresh {
                tried_refresh = true;
                let rotated_on_401 = apply_rotated_tokens(response.headers(), session);
                if rotated_on_401 {
                    rotated_any = true;
                    continue;
                }
                if refresh_eduone_session(session, base_url, timeout).await? {
                    rotated_any = true;
                    continue;
                }
            }
            return Err(ClientError::SessionExpired);
        }
        if matches!(status.as_u16(), 403 | 429 | 503) {
            let retry_after_secs = parse_retry_after(response.headers());
            let body = response.text().await.unwrap_or_default();
            return Err(ClientError::RateLimited {
                status: status.as_u16(),
                retry_after_secs,
                body,
            });
        }
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(ClientError::HttpStatus(status.as_u16(), text));
        }

        break response;
    };

    let rotated = apply_rotated_tokens(response.headers(), session) || rotated_any;
    let body_text = response.text().await?;
    let api_res: EduOneEnvelope = serde_json::from_str(&body_text)?;

    if api_res.success == Some(false) {
        let msg = api_res
            .message
            .or_else(|| api_res.error.map(|e| e.to_string()))
            .unwrap_or_else(|| "unknown error".into());
        return Err(ClientError::ApiError(msg));
    }

    let data_val = api_res.data.ok_or_else(|| {
        ClientError::ApiError("EduOne API returned an unexpected calendar payload".into())
    })?;

    let raw_events: Vec<RawEduOneEvent> = if let Some(arr) = data_val.get("data") {
        serde_json::from_value(arr.clone())?
    } else if data_val.is_array() {
        serde_json::from_value(data_val)?
    } else {
        return Err(ClientError::ApiError(
            "EduOne API returned an unexpected calendar payload".into(),
        ));
    };

    Ok((raw_events, rotated))
}

pub async fn fetch_calendar(
    session: &mut EduOneSession,
    start: NaiveDate,
    end: NaiveDate,
    base_url: Option<&str>,
    timeout: Option<Duration>,
) -> Result<(Vec<CalendarEvent>, bool), ClientError> {
    if start > end {
        return Err(ClientError::InvalidDateRange);
    }
    if session.access_token.trim().is_empty() {
        return Err(ClientError::MissingCredentials);
    }

    let base = base_url.unwrap_or(API_BASE_URL).trim_end_matches('/');
    let target_url = format!("{base}{CALENDAR_EVENTS_PATH}");

    let mut all_raw_events = Vec::new();
    let mut rotated_any = false;

    for (chunk_start, chunk_end) in calendar_date_chunks(start, end) {
        let (chunk_events, rotated) =
            fetch_calendar_chunk(session, chunk_start, chunk_end, &target_url, base_url, timeout)
                .await?;
        rotated_any |= rotated;
        all_raw_events.extend(chunk_events);
    }

    Ok((convert_eduone_events(all_raw_events), rotated_any))
}

pub async fn export_calendar_files(
    session: &mut EduOneSession,
    start: NaiveDate,
    end: NaiveDate,
    out_dir: &Path,
    prefix: &str,
    calendar_name: &str,
    base_url: Option<&str>,
) -> Result<ExportSummary, ClientError> {
    let (events, _rotated) = fetch_calendar(session, start, end, base_url, None).await?;
    if events.is_empty() {
        return Err(ClientError::NoEventsFound);
    }

    std::fs::create_dir_all(out_dir)?;

    let json_path = out_dir.join(format!("{prefix}.json"));
    let xlsx_path = out_dir.join(format!("{prefix}.xlsx"));
    let ics_path = out_dir.join(format!("{prefix}.ics"));

    let json_content = serde_json::to_string_pretty(&events)?;
    std::fs::write(&json_path, json_content.as_bytes())?;

    write_xlsx(&xlsx_path, &events)?;
    write_ics(&ics_path, &events, calendar_name)?;

    let total = events.len();
    let classes = events.iter().filter(|e| !e.is_exam()).count();
    let exams = events.iter().filter(|e| e.is_exam()).count();

    let d_start = events
        .first()
        .and_then(|e| e.start_datetime())
        .map(|dt| dt.date().format("%Y-%m-%d").to_string());
    let d_end = events
        .last()
        .and_then(|e| e.start_datetime())
        .map(|dt| dt.date().format("%Y-%m-%d").to_string());

    Ok(ExportSummary {
        events: total,
        classes,
        exams,
        date_start: d_start,
        date_end: d_end,
        json: Some(json_path.to_string_lossy().to_string()),
        xlsx: Some(xlsx_path.to_string_lossy().to_string()),
        ics: Some(ics_path.to_string_lossy().to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_compute_jitter_ms_handles_zero_and_u64_max() {
        assert_eq!(compute_jitter_ms(0), 0);
        let _ = compute_jitter_ms(u64::MAX);
        assert!(compute_jitter_ms(500) <= 500);
    }

    #[test]
    fn test_calendar_date_chunks_respects_366_day_limit() {
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();

        // Single day
        assert_eq!(
            calendar_date_chunks(d(2026, 8, 1), d(2026, 8, 1)),
            vec![(d(2026, 8, 1), d(2026, 8, 1))]
        );

        // Normal academic year (365 inclusive days) stays a single request
        assert_eq!(
            calendar_date_chunks(d(2026, 8, 1), d(2027, 7, 31)),
            vec![(d(2026, 8, 1), d(2027, 7, 31))]
        );

        // Leap academic year (366 inclusive days) stays a single request
        assert_eq!(
            calendar_date_chunks(d(2027, 8, 1), d(2028, 7, 31)),
            vec![(d(2027, 8, 1), d(2028, 7, 31))]
        );

        // 367 inclusive days splits cleanly into 366 + 1
        assert_eq!(
            calendar_date_chunks(d(2026, 1, 1), d(2027, 1, 2)),
            vec![
                (d(2026, 1, 1), d(2027, 1, 1)),
                (d(2027, 1, 2), d(2027, 1, 2)),
            ]
        );

        // Multi-year range splits into contiguous non-overlapping <= 366-day chunks
        let multi = calendar_date_chunks(d(2025, 1, 1), d(2027, 12, 31));
        assert_eq!(multi.len(), 3);
        assert_eq!(multi.first().unwrap().0, d(2025, 1, 1));
        assert_eq!(multi.last().unwrap().1, d(2027, 12, 31));
        for pair in &multi {
            assert!((pair.1 - pair.0).num_days() <= 365);
        }
        for w in multi.windows(2) {
            assert_eq!(w[0].1.succ_opt(), Some(w[1].0));
        }
    }
}
