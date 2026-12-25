use crate::api_v1::{api_router, AppState};
use crate::config::{rolling_window_range, ServerConfig};
use crate::db::Database;
use crate::login_broker::{validate_event, LoginBroker, RawBrokerEvent};
use crate::pages::{
    render_dashboard_page, render_developers_page, render_login_portal_page, render_settings_page,
    DashboardSessionView,
};
use crate::sync::SyncEngine;
use axum::{
    body::Body,
    extract::{Form, Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::{NaiveDate, Utc};
use phenikaa_core::{
    fetch_calendar, generate_ics, generate_xlsx_bytes, login_with_credentials, EduOneSession,
    PORTAL_BASE_URL,
};
use serde::Deserialize;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tower_http::services::ServeDir;

#[derive(Clone)]
struct WebState {
    config: ServerConfig,
    database: Database,
    vault: crate::crypto::TokenVault,
    broker: LoginBroker,
    google_service: Option<crate::google::GoogleCalendarService>,
    oneshot_limiter: Arc<crate::rate_limit::IpRateLimiter>,
    sessions: crate::session::SignedSessions,
}

#[derive(Copy, Clone, PartialEq, Eq)]
pub(crate) enum Lang {
    Vi,
    En,
}

impl Lang {
    fn from_request(headers: &HeaderMap, query_lang: Option<&str>) -> Self {
        if let Some(q) = query_lang {
            if q.eq_ignore_ascii_case("en") {
                return Lang::En;
            }
            if q.eq_ignore_ascii_case("vi") {
                return Lang::Vi;
            }
        }
        if let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
            for part in cookie_hdr.split(';') {
                let kv = part.trim();
                if let Some(val) = kv.strip_prefix("phenikaa_lang=") {
                    if val.eq_ignore_ascii_case("en") {
                        return Lang::En;
                    }
                    if val.eq_ignore_ascii_case("vi") {
                        return Lang::Vi;
                    }
                }
            }
        }
        Lang::Vi
    }

    fn code(self) -> &'static str {
        match self {
            Lang::Vi => "vi",
            Lang::En => "en",
        }
    }

    pub(crate) fn is_vi(self) -> bool {
        self == Lang::Vi
    }
}

#[derive(Deserialize, Default)]
struct PageQuery {
    lang: Option<String>,
}

#[derive(Deserialize)]
struct LangSwitchQuery {
    lang: Option<String>,
    next: Option<String>,
}

#[derive(Deserialize)]
struct DownloadExportRequest {
    start: String,
    end: String,
    #[serde(default = "default_format")]
    format: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    password: Option<String>,
    #[serde(default, alias = "accessToken")]
    access_token: Option<String>,
    #[serde(default, alias = "refreshToken")]
    refresh_token: Option<String>,
}

fn default_format() -> String {
    "ics".to_string()
}

pub(crate) fn escape_html(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn sanitize_next_path(next: Option<&str>) -> String {
    match next {
        Some(p)
            if p.starts_with('/')
                && !p.starts_with("//")
                && !p.contains('\\')
                && !p.chars().any(|c| c.is_control()) =>
        {
            p.to_string()
        }
        _ => "/".to_string(),
    }
}

fn sanitize_web_interval(val: Option<f64>, fallback: f64) -> f64 {
    let v = val.unwrap_or(fallback);
    let safe = if v.is_finite() { v } else { fallback };
    let safe = if safe.is_finite() { safe } else { 24.0 };
    safe.clamp(1.0, 168.0)
}

fn normalize_url_host(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let u = reqwest::Url::parse(trimmed).ok()?;
    let h = u.host_str()?;
    Some(match u.port() {
        Some(80) | Some(443) | None => h.to_string(),
        Some(p) => format!("{h}:{p}"),
    })
}

fn normalize_host_header(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    normalize_url_host(&format!("http://{trimmed}"))
}

pub(crate) fn check_same_origin(headers: &HeaderMap, config: &ServerConfig) -> Result<(), Response> {
    let sfs = headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .map(str::trim);
    if let Some(sfs) = sfs {
        if sfs.eq_ignore_ascii_case("cross-site") {
            return Err((StatusCode::FORBIDDEN, "Cross-site request blocked").into_response());
        }
    }
    let is_sec_fetch_same_origin = sfs.is_some_and(|v| v.eq_ignore_ascii_case("same-origin"));

    let mut expected_hosts = Vec::new();
    if let Some(h) = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(normalize_host_header)
    {
        expected_hosts.push(h);
    }
    if let Some(h) = normalize_url_host(&config.base_url) {
        if !expected_hosts.iter().any(|e| e.eq_ignore_ascii_case(&h)) {
            expected_hosts.push(h);
        }
    }

    let origin_raw = headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let origin_is_null = origin_raw.is_some_and(|s| s.eq_ignore_ascii_case("null"));

    let candidate = if origin_is_null {
        headers
            .get(header::REFERER)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    } else {
        origin_raw.or_else(|| {
            headers
                .get(header::REFERER)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
    };

    if let Some(raw) = candidate {
        let Some(ch) = normalize_url_host(raw) else {
            return Err((StatusCode::FORBIDDEN, "Invalid Origin or Referer header").into_response());
        };
        if !expected_hosts.is_empty() {
            if expected_hosts.iter().any(|eh| eh.eq_ignore_ascii_case(&ch)) {
                return Ok(());
            }
            return Err((StatusCode::FORBIDDEN, "Cross-origin request blocked").into_response());
        }
        if is_sec_fetch_same_origin {
            return Ok(());
        }
        return Err((StatusCode::FORBIDDEN, "Invalid Origin or Referer header").into_response());
    }

    if origin_is_null {
        if is_sec_fetch_same_origin {
            return Ok(());
        }
        return Err((StatusCode::FORBIDDEN, "Invalid Origin or Referer header").into_response());
    }

    if matches!(sfs, Some(v) if v.eq_ignore_ascii_case("same-origin") || v.eq_ignore_ascii_case("same-site") || v.eq_ignore_ascii_case("none")) {
        return Ok(());
    }
    if config.auth_mode.eq_ignore_ascii_case("disabled") {
        return Ok(());
    }
    Err((StatusCode::FORBIDDEN, "Missing Origin or Referer header").into_response())
}

async fn require_web_auth(state: &WebState, headers: &HeaderMap) -> Result<i64, Response> {
    if let Some(auth_hdr) = headers.get(header::AUTHORIZATION) {
        let auth = auth_hdr.to_str().unwrap_or("");
        if let Some(secret) = auth.strip_prefix("Bearer ").map(str::trim) {
            if !secret.is_empty() {
                let mut hasher = sha2::Sha256::new();
                use sha2::Digest;
                hasher.update(secret.as_bytes());
                let hash = hex::encode(hasher.finalize());
                if let Ok(Some(tok)) = state.database.get_active_api_token_by_hash(&hash).await {
                    let _ = state.database.touch_api_token_last_used(&tok.id).await;
                    return Ok(tok.owner_user_id);
                }
            }
        }
        return Err((StatusCode::UNAUTHORIZED, "Invalid authentication credentials").into_response());
    }

    if let Some(uid) =
        crate::auth::resolve_session_cookie_user(&state.sessions, &state.database, headers).await
    {
        return Ok(uid);
    }

    if state.config.auth_mode.eq_ignore_ascii_case("disabled") {
        let user = state
            .database
            .get_or_create_user("local-workspace", "Phenikaa Student")
            .await
            .map_err(|_| {
                (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response()
            })?;
        return Ok(user.id);
    }

    Err((StatusCode::UNAUTHORIZED, "Authentication required").into_response())
}

async fn require_web_page_auth(state: &WebState, headers: &HeaderMap) -> Result<i64, Response> {
    match require_web_auth(state, headers).await {
        Ok(uid) => Ok(uid),
        Err(resp) => {
            let wants_html = headers
                .get(header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|a| a.contains("text/html"));
            if wants_html && resp.status() == StatusCode::UNAUTHORIZED {
                Err(Redirect::to("/auth/login").into_response())
            } else {
                Err(resp)
            }
        }
    }
}

async fn is_cookie_authenticated(state: &WebState, headers: &HeaderMap) -> bool {
    if state.config.auth_mode.eq_ignore_ascii_case("disabled") {
        return false;
    }
    crate::auth::resolve_session_cookie_user(&state.sessions, &state.database, headers)
        .await
        .is_some()
}

fn html_response(html: String) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, HeaderValue::from_static("text/html; charset=utf-8"))
        .header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))
        .body(Body::from(html))
        .unwrap()
}

const ICON_CALENDAR: &str = r#"<svg class="h-4 w-4 shrink-0" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><rect x="3" y="4" width="18" height="18" rx="2"/><path d="M16 2v4M8 2v4M3 10h18"/></svg>"#;
const ICON_DOWNLOAD: &str = r#"<svg class="h-4 w-4 shrink-0" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4M7 10l5 5 5-5M12 15V3"/></svg>"#;
const ICON_SHIELD: &str = r#"<svg class="mt-0.5 h-4 w-4 shrink-0 text-muted-foreground" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M12 22s8-4 8-10V5l-8-3-8 3v7c0 6 8 10 8 10z"/></svg>"#;
const ICON_UPLOAD: &str = r#"<svg class="h-5 w-5 shrink-0 text-muted-foreground" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4M17 8l-5-5-5 5M12 3v12"/></svg>"#;
const ICON_MENU: &str = r#"<svg class="h-[18px] w-[18px]" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" aria-hidden="true"><path d="M4 7h16M4 12h16M4 17h16"/></svg>"#;

fn render_header(active: &str, lang: Lang, current_path: &str, is_authenticated: bool) -> String {
    let vi = lang.is_vi();
    let nav_items = [
        ("export", "/", if vi { "Xuất lịch" } else { "Export" }),
        ("dashboard", "/dashboard", if vi { "Bảng điều khiển" } else { "Dashboard" }),
        ("developers", "/developers", if vi { "API" } else { "Developers" }),
        ("status", "/status", if vi { "Trạng thái" } else { "Status" }),
        ("settings", "/settings", if vi { "Cài đặt" } else { "Settings" }),
    ];

    let mut desktop_links = String::new();
    let mut mobile_links = String::new();
    for (key, href, label) in nav_items {
        let is_active = key == active;
        let cls = if is_active {
            "rounded-lg bg-muted px-3 py-2 text-sm font-medium text-foreground transition-colors duration-150"
        } else {
            "rounded-lg px-3 py-2 text-sm font-normal text-secondary transition-colors duration-150 hover:bg-muted hover:text-foreground"
        };
        desktop_links.push_str(&format!(
            r#"<a href="{href}" class="{cls}"{aria}>{label}</a>"#,
            aria = if is_active { r#" aria-current="page""# } else { "" }
        ));
        mobile_links.push_str(&format!(
            r#"<a href="{href}" class="block {cls}"{aria}>{label}</a>"#,
            aria = if is_active { r#" aria-current="page""# } else { "" }
        ));
    }

    let next_escaped = escape_html(current_path);
    let vi_cls = if vi {
        "rounded-[5px] bg-card px-2.5 py-1 text-xs font-medium text-foreground shadow-subtle"
    } else {
        "rounded-[5px] px-2.5 py-1 text-xs font-normal text-muted-foreground hover:text-foreground transition-colors duration-150"
    };
    let en_cls = if !vi {
        "rounded-[5px] bg-card px-2.5 py-1 text-xs font-medium text-foreground shadow-subtle"
    } else {
        "rounded-[5px] px-2.5 py-1 text-xs font-normal text-muted-foreground hover:text-foreground transition-colors duration-150"
    };
    let menu_label = if vi { "Mở điều hướng" } else { "Toggle navigation" };
    let logout_label = if vi { "Đăng xuất" } else { "Log out" };
    let desktop_logout = if is_authenticated {
        format!(
            r#"<form method="post" action="/auth/logout" class="hidden sm:inline-flex">
        <button type="submit" class="rounded-lg hairline-border px-3 py-1.5 text-xs font-medium text-secondary hover:bg-muted hover:text-foreground transition-colors duration-150">{logout_label}</button>
      </form>"#
        )
    } else {
        String::new()
    };
    let mobile_logout = if is_authenticated {
        format!(
            r#"<form method="post" action="/auth/logout" class="border-t pt-2 mt-2">
      <button type="submit" class="block w-full rounded-lg px-3 py-2 text-left text-sm font-medium text-[#DC2626] hover:bg-[#FEF2F2] transition-colors duration-150">{logout_label}</button>
    </form>"#
        )
    } else {
        String::new()
    };

    format!(
        r#"<header class="sticky top-0 z-20 border-b bg-card/95 backdrop-blur-sm">
  <div class="container-shell flex h-16 items-center justify-between gap-4">
    <a href="/" class="flex items-center gap-2.5 text-[15px] font-semibold tracking-[-0.01em] text-foreground no-underline">
      <span class="grid h-8 w-8 place-items-center rounded-lg bg-primary text-primary-foreground">{ICON_CALENDAR}</span>
      <span>Phenikaa Calendar</span>
    </a>
    <nav class="hidden items-center gap-1 sm:flex" aria-label="Main navigation">
      {desktop_links}
    </nav>
    <div class="flex items-center gap-2">
      <div class="inline-flex items-center gap-0.5 rounded-lg bg-muted p-[3px]" role="group" aria-label="Language">
        <a href="/language?lang=vi&amp;next={next_escaped}" class="{vi_cls}">VI</a>
        <a href="/language?lang=en&amp;next={next_escaped}" class="{en_cls}">EN</a>
      </div>
      {desktop_logout}
      <button type="button" id="mobile-menu-btn" aria-expanded="false" aria-controls="mobile-nav" aria-label="{menu_label}" class="inline-flex h-9 w-9 items-center justify-center rounded-lg hairline-border text-foreground hover:bg-muted transition-colors duration-150 sm:hidden">
        {ICON_MENU}
      </button>
    </div>
  </div>
  <nav id="mobile-nav" class="hidden border-t bg-card px-4 py-3 space-y-1 sm:hidden" aria-label="Mobile navigation">
    {mobile_links}
    {mobile_logout}
  </nav>
</header>"#
    )
}

fn render_footer(lang: Lang) -> String {
    let vi = lang.is_vi();
    let about = if vi { "Giới thiệu" } else { "About" };
    let status = if vi { "Trạng thái" } else { "Status" };
    let privacy = if vi { "Quyền riêng tư" } else { "Privacy" };
    let terms = if vi { "Điều khoản" } else { "Terms" };

    format!(
        r#"<footer class="mt-auto border-t bg-background">
  <div class="container-shell flex flex-col gap-3 py-6 text-[13px] text-muted-foreground sm:flex-row sm:items-center sm:justify-between">
    <p>Phenikaa Calendar Exporter · <span class="font-mono text-xs">student.eduone.edu.vn</span></p>
    <nav class="flex flex-wrap items-center gap-4 text-secondary" aria-label="Footer links">
      <a href="/about" class="hover:text-foreground transition-colors duration-150">{about}</a>
      <a href="/status" class="hover:text-foreground transition-colors duration-150">{status}</a>
      <a href="/privacy" class="hover:text-foreground transition-colors duration-150">{privacy}</a>
      <a href="/terms" class="hover:text-foreground transition-colors duration-150">{terms}</a>
    </nav>
  </div>
</footer>"#
    )
}

pub(crate) fn render_layout(
    title: &str,
    active: &str,
    lang: Lang,
    current_path: &str,
    is_authenticated: bool,
    main_html: &str,
) -> String {
    let header = render_header(active, lang, current_path, is_authenticated);
    let footer = render_footer(lang);
    let page_title = escape_html(title);

    format!(
        r#"<!DOCTYPE html>
<html lang="{lang_code}">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>{page_title} · Phenikaa Calendar Exporter</title>
  <link rel="preconnect" href="https://fonts.googleapis.com">
  <link rel="preconnect" href="https://fonts.gstatic.com" crossorigin>
  <link href="https://fonts.googleapis.com/css2?family=IBM+Plex+Sans:wght@400;500;600&family=JetBrains+Mono:wght@400;500&display=swap" rel="stylesheet">
  <link rel="stylesheet" href="/static/styles.css">
</head>
<body class="flex min-h-screen flex-col bg-background text-foreground">
  {header}
  <main class="flex-1">
    {main_html}
  </main>
  {footer}
  <script>
    (() => {{
      const btn = document.getElementById('mobile-menu-btn');
      const nav = document.getElementById('mobile-nav');
      if (btn && nav) {{
        btn.addEventListener('click', () => {{
          const open = !nav.classList.contains('hidden');
          nav.classList.toggle('hidden', open);
          btn.setAttribute('aria-expanded', String(!open));
        }});
      }}
    }})();
  </script>
</body>
</html>"#,
        lang_code = lang.code()
    )
}

fn render_quick_export_page(lang: Lang, is_authenticated: bool) -> String {
    let vi = lang.is_vi();
    let (default_start, default_end) = rolling_window_range(None);
    let start_str = default_start.format("%Y-%m-%d").to_string();
    let end_str = default_end.format("%Y-%m-%d").to_string();

    let h1 = if vi {
        "Lịch học EduOne, sẵn sàng trong lịch của bạn"
    } else {
        "Your EduOne timetable, ready in any calendar"
    };
    let lede = if vi {
        "Xuất lịch học và lịch thi từ student.eduone.edu.vn sang Google Calendar, Apple Calendar hoặc Excel chỉ trong một bước. Không cần tạo tài khoản, không lưu mật khẩu."
    } else {
        "Export classes and exams from student.eduone.edu.vn to Google Calendar, Apple Calendar, or Excel in one step. No account required and passwords are never stored."
    };

    let preview_week = if vi { "Tuần 12 · 04/11 – 10/11" } else { "Week 12 · Nov 04 – Nov 10" };
    let preview_meta = if vi { "14 buổi · 2 lịch thi" } else { "14 classes · 2 exams" };
    let ev1_title = if vi { "Cấu trúc dữ liệu & Giải thuật" } else { "Data Structures & Algorithms" };
    let ev1_time = if vi { "T2 · 07:00–09:30" } else { "Mon · 07:00–09:30" };
    let ev2_title = if vi { "Cơ sở dữ liệu" } else { "Database Systems" };
    let ev2_time = if vi { "T4 · 13:00–15:30" } else { "Wed · 13:00–15:30" };
    let ev3_title = if vi { "Thi cuối kỳ · Lập trình hướng đối tượng" } else { "Final Exam · Object-Oriented Programming" };
    let ev3_time = if vi { "T6 · 08:00–09:30" } else { "Fri · 08:00–09:30" };
    let preview_footer = if vi { "Xuất cùng dữ liệu sang" } else { "Export the same schedule to" };

    let panel_title = if vi { "Xuất lịch nhanh" } else { "Quick export" };
    let panel_sub = if vi {
        "Chọn khoảng thời gian và cung cấp token phiên EduOne của bạn"
    } else {
        "Choose a date range and provide your EduOne session token"
    };
    let lbl_from = if vi { "Từ ngày" } else { "From" };
    let lbl_to = if vi { "Đến ngày" } else { "To" };
    let lbl_auth = if vi { "Phương thức xác thực" } else { "Authentication method" };
    let tab_creds = if vi { "Tài khoản EduOne" } else { "EduOne login" };
    let tab_file = ".auth.json";
    let tab_token = "Token";
    let lbl_email = if vi { "Email sinh viên" } else { "Student email" };
    let lbl_pass = if vi { "Mật khẩu EduOne" } else { "EduOne password" };
    let err_missing_creds = if vi {
        "Vui lòng nhập đầy đủ email sinh viên và mật khẩu EduOne."
    } else {
        "Enter both your student email and EduOne password."
    };
    let drop_prompt = if vi {
        "Chọn hoặc kéo thả file .auth.json"
    } else {
        "Choose or drop your .auth.json file"
    };
    let drop_empty = if vi { "Chưa chọn file" } else { "No file selected" };
    let drop_hint = if vi {
        "File JSON chứa access_token (và refresh_token nếu có). Chỉ đọc trong trình duyệt."
    } else {
        "JSON file containing access_token (and optional refresh_token). Read locally in your browser."
    };
    let lbl_token = "Access Token";
    let lbl_refresh = if vi { "Refresh Token (tùy chọn)" } else { "Refresh Token (optional)" };
    let token_hint = if vi {
        "Lấy từ sessionStorage (active_access_token) hoặc header X-Access-Token trên student.eduone.edu.vn."
    } else {
        "Copy active_access_token from sessionStorage or X-Access-Token in DevTools on student.eduone.edu.vn."
    };
    let lbl_fmt = if vi { "Định dạng file tải về" } else { "Export format" };
    let sub_ics = if vi { "Lịch chuẩn" } else { "Calendar" };
    let sub_xlsx = "Excel";
    let sub_json = if vi { "Dữ liệu" } else { "JSON data" };
    let cta_prefix = if vi { "Xuất và tải file" } else { "Export and download" };
    let loading_text = if vi { "Đang lấy lịch từ EduOne..." } else { "Fetching schedule from EduOne..." };
    let trust_note = if vi {
        "Không yêu cầu mật khẩu EduOne. Token chỉ dùng cho lần xuất này và không được lưu trên máy chủ."
    } else {
        "No EduOne password required. Tokens are used for this export only and are never saved on the server."
    };

    let c1_title = "Apple, Google & Outlook";
    let c1_desc = if vi {
        "File lịch chuẩn múi giờ Asia/Ho_Chi_Minh, tự động tách rõ giờ học và lịch thi cuối kỳ."
    } else {
        "Timezone-aware Asia/Ho_Chi_Minh calendar file with classes and final exams clearly separated."
    };
    let c2_title = if vi { "Bảng tính theo tuần" } else { "Formatted workbook" };
    let c2_desc = if vi {
        "Tạo file Excel định dạng sẵn thời khóa biểu cùng trang tổng hợp danh sách môn học."
    } else {
        "Generates a formatted Excel timetable sheet alongside a course and meeting summary tab."
    };
    let c3_tag = if vi { "Riêng tư" } else { "Private" };
    let c3_title = if vi { "Không cần mật khẩu" } else { "No passwords ever" };
    let c3_desc = if vi {
        "Chỉ dùng token phiên từ trình duyệt của bạn, xử lý trong bộ nhớ và xóa ngay sau khi tải xong."
    } else {
        "Uses only your browser session token in memory and discards it immediately after download."
    };

    let err_missing_file = if vi {
        "Vui lòng chọn file .auth.json hợp lệ có chứa access_token."
    } else {
        "Choose a valid .auth.json file containing access_token."
    };
    let err_invalid_json = if vi {
        "File JSON không hợp lệ hoặc thiếu trường access_token."
    } else {
        "Invalid JSON file or missing access_token field."
    };
    let err_missing_token = if vi {
        "Vui lòng nhập Access Token EduOne."
    } else {
        "Enter your EduOne access token."
    };
    let err_network = if vi {
        "Không thể kết nối tới máy chủ. Vui lòng thử lại."
    } else {
        "Could not reach the server. Try again."
    };
    let ok_prefix = if vi { "Đã tải xuống" } else { "Downloaded" };
    let ok_events = if vi { "sự kiện" } else { "events" };

    let main_html = format!(
        r#"<div class="container-shell py-8 sm:py-14">
  <section class="grid items-center gap-8 lg:grid-cols-[minmax(0,1.12fr)_minmax(360px,0.88fr)] lg:gap-12">
    <!-- Left column: copy + timetable visual moment -->
    <div class="order-1 flex flex-col gap-7">
      <div class="space-y-4">
        <h1 class="text-[32px] font-medium leading-[1.16] tracking-[-0.024em] text-foreground sm:text-[44px] sm:leading-[1.12]">{h1}</h1>
        <p class="max-w-[56ch] text-[15px] leading-6 text-secondary sm:text-base sm:leading-7">{lede}</p>
      </div>

      <!-- Timetable Preview Card (hidden on mobile above form, shown below form on mobile) -->
      <div class="hidden rounded-2xl bg-card p-5 hairline-border lg:block" aria-label="Sample timetable preview">
        <div class="mb-4 flex items-center justify-between gap-2">
          <span class="text-[13px] font-medium text-foreground">{preview_week}</span>
          <span class="font-mono text-xs text-muted-foreground tabular-nums">{preview_meta}</span>
        </div>
        <div class="space-y-2">
          <div class="flex items-center gap-3 rounded-lg bg-background px-3 py-2.5">
            <span class="h-8 w-[3px] shrink-0 rounded-full bg-primary"></span>
            <div class="min-w-0 flex-1">
              <p class="truncate text-[13px] font-medium text-foreground">{ev1_title}</p>
              <p class="font-mono text-xs text-muted-foreground tabular-nums">{ev1_time}</p>
            </div>
            <span class="shrink-0 rounded-md bg-card px-2 py-1 font-mono text-xs font-medium text-secondary hairline-border tabular-nums">A9-302</span>
          </div>
          <div class="flex items-center gap-3 rounded-lg bg-background px-3 py-2.5">
            <span class="h-8 w-[3px] shrink-0 rounded-full bg-primary"></span>
            <div class="min-w-0 flex-1">
              <p class="truncate text-[13px] font-medium text-foreground">{ev2_title}</p>
              <p class="font-mono text-xs text-muted-foreground tabular-nums">{ev2_time}</p>
            </div>
            <span class="shrink-0 rounded-md bg-card px-2 py-1 font-mono text-xs font-medium text-secondary hairline-border tabular-nums">A10-405</span>
          </div>
          <div class="flex items-center gap-3 rounded-lg bg-[#FFFBEB] px-3 py-2.5">
            <span class="h-8 w-[3px] shrink-0 rounded-full bg-[#B45309]"></span>
            <div class="min-w-0 flex-1">
              <p class="truncate text-[13px] font-medium text-foreground">{ev3_title}</p>
              <p class="font-mono text-xs text-[#B45309] tabular-nums">{ev3_time}</p>
            </div>
            <span class="shrink-0 rounded-md bg-card px-2 py-1 font-mono text-xs font-medium text-secondary hairline-border tabular-nums">A2-201</span>
          </div>
        </div>
        <div class="mt-4 flex items-center justify-between gap-3 border-t pt-4">
          <span class="text-xs text-muted-foreground">{preview_footer}</span>
          <div class="flex items-center gap-1.5">
            <span class="mono-tag">.ics</span>
            <span class="mono-tag">.xlsx</span>
            <span class="mono-tag">.json</span>
          </div>
        </div>
      </div>
    </div>

    <!-- Right column: Working Quick Export Panel -->
    <div class="order-2 rounded-2xl bg-card p-6 hairline-border shadow-panel">
      <div class="mb-5 space-y-1">
        <h2 class="text-xl font-medium tracking-[-0.015em] text-foreground">{panel_title}</h2>
        <p class="text-[13px] text-muted-foreground">{panel_sub}</p>
      </div>

      <form id="quick-export-form" class="space-y-4" novalidate>
        <div class="grid grid-cols-1 gap-3 sm:grid-cols-2">
          <label class="block space-y-1.5">
            <span class="block text-[13px] font-medium text-foreground">{lbl_from}</span>
            <input type="date" name="start" id="input-start" value="{start_str}" required class="field-input font-mono tabular-nums">
          </label>
          <label class="block space-y-1.5">
            <span class="block text-[13px] font-medium text-foreground">{lbl_to}</span>
            <input type="date" name="end" id="input-end" value="{end_str}" required class="field-input font-mono tabular-nums">
          </label>
        </div>

        <div class="space-y-1.5">
          <span class="block text-[13px] font-medium text-foreground">{lbl_auth}</span>
          <div class="grid grid-cols-3 gap-1 rounded-[10px] bg-muted p-1" role="tablist" aria-label="{lbl_auth}">
            <button type="button" role="tab" id="tab-creds" aria-selected="true" class="seg-tab">{tab_creds}</button>
            <button type="button" role="tab" id="tab-file" aria-selected="false" class="seg-tab">{tab_file}</button>
            <button type="button" role="tab" id="tab-token" aria-selected="false" class="seg-tab">{tab_token}</button>
          </div>
        </div>

        <div id="fields-creds" class="space-y-3">
          <label class="block space-y-1.5">
            <span class="block text-[13px] font-medium text-foreground">{lbl_email}</span>
            <input type="email" name="email" id="input-email" autocomplete="username" placeholder="22010xxx@st.phenikaa-uni.edu.vn" class="field-input">
          </label>
          <label class="block space-y-1.5">
            <span class="block text-[13px] font-medium text-foreground">{lbl_pass}</span>
            <input type="password" name="password" id="input-password" autocomplete="current-password" placeholder="••••••••••••" class="field-input">
          </label>
        </div>

        <div id="fields-file" class="hidden space-y-2">
          <label id="auth-dropzone" for="input-auth-file" class="flex cursor-pointer flex-col items-center justify-center gap-1.5 rounded-xl border-2 border-dashed border-foreground/15 bg-background px-4 py-6 text-center transition-colors duration-150 hover:border-primary/40 hover:bg-primary-tint/40">
            {ICON_UPLOAD}
            <span class="text-[13px] font-medium text-foreground">{drop_prompt}</span>
            <span id="auth-file-name" class="font-mono text-xs text-muted-foreground" aria-live="polite">{drop_empty}</span>
            <input type="file" id="input-auth-file" accept=".json,application/json" class="sr-only">
          </label>
          <p class="text-xs leading-[18px] text-muted-foreground">{drop_hint}</p>
        </div>

        <div id="fields-token" class="hidden space-y-3">
          <label class="block space-y-1.5">
            <span class="block text-[13px] font-medium text-foreground">{lbl_token}</span>
            <input type="password" name="accessToken" id="input-token" autocomplete="off" placeholder="eyJhbGciOi..." class="field-input font-mono text-xs">
          </label>
          <label class="block space-y-1.5">
            <span class="block text-[13px] font-medium text-foreground">{lbl_refresh}</span>
            <input type="password" name="refreshToken" id="input-refresh" autocomplete="off" placeholder="eyJhbGciOi..." class="field-input font-mono text-xs">
          </label>
          <p class="text-xs leading-[18px] text-muted-foreground">{token_hint}</p>
        </div>

        <div class="space-y-1.5">
          <span class="block text-[13px] font-medium text-foreground">{lbl_fmt}</span>
          <input type="hidden" name="format" id="input-format" value="ics">
          <div class="grid grid-cols-3 gap-2" role="radiogroup" aria-label="{lbl_fmt}">
            <button type="button" class="fmt-option" data-format="ics" data-selected="true" aria-checked="true" role="radio">
              <span class="fmt-ext font-mono text-[13px] font-medium text-foreground">.ics</span>
              <span class="fmt-sub text-xs text-muted-foreground">{sub_ics}</span>
            </button>
            <button type="button" class="fmt-option" data-format="xlsx" data-selected="false" aria-checked="false" role="radio">
              <span class="fmt-ext font-mono text-[13px] font-medium text-foreground">.xlsx</span>
              <span class="fmt-sub text-xs text-muted-foreground">{sub_xlsx}</span>
            </button>
            <button type="button" class="fmt-option" data-format="json" data-selected="false" aria-checked="false" role="radio">
              <span class="fmt-ext font-mono text-[13px] font-medium text-foreground">.json</span>
              <span class="fmt-sub text-xs text-muted-foreground">{sub_json}</span>
            </button>
          </div>
        </div>

        <div id="export-feedback" class="hidden rounded-lg px-3.5 py-2.5 text-[13px] leading-5" role="status" aria-live="polite"></div>

        <button type="submit" id="export-submit" class="btn-primary w-full">
          {ICON_DOWNLOAD}
          <span id="export-submit-label">{cta_prefix} .ics</span>
        </button>

        <div class="flex items-start gap-2 pt-0.5 text-xs leading-[18px] text-muted-foreground">
          {ICON_SHIELD}
          <p>{trust_note}</p>
        </div>
      </form>
    </div>

    <!-- Mobile timetable preview below form -->
    <div class="order-3 rounded-2xl bg-card p-5 hairline-border lg:hidden" aria-label="Sample timetable preview">
      <div class="mb-4 flex items-center justify-between gap-2">
        <span class="text-[13px] font-medium text-foreground">{preview_week}</span>
        <span class="font-mono text-xs text-muted-foreground tabular-nums">{preview_meta}</span>
      </div>
      <div class="space-y-2">
        <div class="flex items-center gap-3 rounded-lg bg-background px-3 py-2.5">
          <span class="h-8 w-[3px] shrink-0 rounded-full bg-primary"></span>
          <div class="min-w-0 flex-1">
            <p class="text-[13px] font-medium leading-snug text-foreground">{ev1_title}</p>
            <p class="font-mono text-xs text-muted-foreground tabular-nums">{ev1_time}</p>
          </div>
          <span class="shrink-0 rounded-md bg-card px-2 py-1 font-mono text-xs font-medium text-secondary hairline-border tabular-nums">A9-302</span>
        </div>
        <div class="flex items-center gap-3 rounded-lg bg-background px-3 py-2.5">
          <span class="h-8 w-[3px] shrink-0 rounded-full bg-primary"></span>
          <div class="min-w-0 flex-1">
            <p class="text-[13px] font-medium leading-snug text-foreground">{ev2_title}</p>
            <p class="font-mono text-xs text-muted-foreground tabular-nums">{ev2_time}</p>
          </div>
          <span class="shrink-0 rounded-md bg-card px-2 py-1 font-mono text-xs font-medium text-secondary hairline-border tabular-nums">A10-405</span>
        </div>
        <div class="flex items-center gap-3 rounded-lg bg-[#FFFBEB] px-3 py-2.5">
          <span class="h-8 w-[3px] shrink-0 rounded-full bg-[#B45309]"></span>
          <div class="min-w-0 flex-1">
            <p class="text-[13px] font-medium leading-snug text-foreground">{ev3_title}</p>
            <p class="font-mono text-xs text-[#B45309] tabular-nums">{ev3_time}</p>
          </div>
          <span class="shrink-0 rounded-md bg-card px-2 py-1 font-mono text-xs font-medium text-secondary hairline-border tabular-nums">A2-201</span>
        </div>
      </div>
      <div class="mt-4 flex items-center justify-between gap-3 border-t pt-4">
        <span class="text-xs text-muted-foreground">{preview_footer}</span>
        <div class="flex items-center gap-1.5">
          <span class="mono-tag">.ics</span>
          <span class="mono-tag">.xlsx</span>
          <span class="mono-tag">.json</span>
        </div>
      </div>
    </div>
  </section>

  <!-- Below the fold: 3-column Format & Trust strip -->
  <section class="mt-14 grid gap-5 sm:grid-cols-3" aria-label="Export formats and privacy">
    <article class="rounded-xl bg-card p-6 hairline-border">
      <span class="mono-tag">.ics</span>
      <h2 class="mt-3 text-base font-medium text-foreground">{c1_title}</h2>
      <p class="mt-2 text-sm leading-6 text-secondary">{c1_desc}</p>
    </article>
    <article class="rounded-xl bg-card p-6 hairline-border">
      <span class="mono-tag">.xlsx</span>
      <h2 class="mt-3 text-base font-medium text-foreground">{c2_title}</h2>
      <p class="mt-2 text-sm leading-6 text-secondary">{c2_desc}</p>
    </article>
    <article class="rounded-xl bg-card p-6 hairline-border">
      <span class="inline-flex items-center rounded-md bg-muted px-2 py-1 text-xs font-medium text-foreground">{c3_tag}</span>
      <h2 class="mt-3 text-base font-medium text-foreground">{c3_title}</h2>
      <p class="mt-2 text-sm leading-6 text-secondary">{c3_desc}</p>
    </article>
  </section>
</div>

<script>
(() => {{
  const form = document.getElementById('quick-export-form');
  if (!form) return;

  const tabCreds = document.getElementById('tab-creds');
  const tabFile = document.getElementById('tab-file');
  const tabToken = document.getElementById('tab-token');
  const fieldsCreds = document.getElementById('fields-creds');
  const fieldsFile = document.getElementById('fields-file');
  const fieldsToken = document.getElementById('fields-token');
  const dropzone = document.getElementById('auth-dropzone');
  const fileInput = document.getElementById('input-auth-file');
  const fileNameEl = document.getElementById('auth-file-name');
  const fmtInput = document.getElementById('input-format');
  const fmtBtns = document.querySelectorAll('.fmt-option');
  const submitBtn = document.getElementById('export-submit');
  const submitLabel = document.getElementById('export-submit-label');
  const feedback = document.getElementById('export-feedback');

  const CTA_PREFIX = {cta_prefix_js};
  const LOADING_TEXT = {loading_text_js};
  const DROP_EMPTY = {drop_empty_js};
  const ERR_MISSING_CREDS = {err_missing_creds_js};
  const ERR_MISSING_FILE = {err_missing_file_js};
  const ERR_INVALID_JSON = {err_invalid_json_js};
  const ERR_MISSING_TOKEN = {err_missing_token_js};
  const ERR_NETWORK = {err_network_js};
  const OK_PREFIX = {ok_prefix_js};
  const OK_EVENTS = {ok_events_js};

  let authMode = 'creds';
  let fileTokens = null;

  const setAuthMode = (mode) => {{
    authMode = mode;
    tabCreds.setAttribute('aria-selected', String(mode === 'creds'));
    tabFile.setAttribute('aria-selected', String(mode === 'file'));
    tabToken.setAttribute('aria-selected', String(mode === 'token'));
    fieldsCreds.classList.toggle('hidden', mode !== 'creds');
    fieldsFile.classList.toggle('hidden', mode !== 'file');
    fieldsToken.classList.toggle('hidden', mode !== 'token');
  }};

  tabCreds.addEventListener('click', () => setAuthMode('creds'));
  tabFile.addEventListener('click', () => setAuthMode('file'));
  tabToken.addEventListener('click', () => setAuthMode('token'));

  const showFeedback = (kind, msg) => {{
    feedback.classList.remove('hidden', 'bg-[#FEF2F2]', 'text-[#DC2626]', 'bg-[#F0FDF4]', 'text-[#16A34A]');
    if (kind === 'error') {{
      feedback.classList.add('bg-[#FEF2F2]', 'text-[#DC2626]');
    }} else {{
      feedback.classList.add('bg-[#F0FDF4]', 'text-[#16A34A]');
    }}
    feedback.textContent = msg;
  }};

  const loadAuthFile = async (file) => {{
    fileTokens = null;
    if (!file) {{
      fileNameEl.textContent = DROP_EMPTY;
      return;
    }}
    fileNameEl.textContent = file.name;
    try {{
      const parsed = JSON.parse(await file.text());
      const accessToken = (parsed.access_token || parsed.accessToken || '').trim();
      const refreshToken = (parsed.refresh_token || parsed.refreshToken || '').trim();
      if (!accessToken) {{
        showFeedback('error', ERR_INVALID_JSON);
        return;
      }}
      feedback.classList.add('hidden');
      fileTokens = {{ accessToken, refreshToken: refreshToken || undefined }};
    }} catch (_) {{
      showFeedback('error', ERR_INVALID_JSON);
    }}
  }};

  fileInput.addEventListener('change', () => loadAuthFile(fileInput.files[0]));
  ['dragenter', 'dragover'].forEach((ev) =>
    dropzone.addEventListener(ev, (e) => {{
      e.preventDefault();
      dropzone.classList.add('border-primary', 'bg-primary-tint/60');
    }})
  );
  ['dragleave', 'drop'].forEach((ev) =>
    dropzone.addEventListener(ev, (e) => {{
      e.preventDefault();
      dropzone.classList.remove('border-primary', 'bg-primary-tint/60');
    }})
  );
  dropzone.addEventListener('drop', (e) => {{
    if (e.dataTransfer.files && e.dataTransfer.files.length) {{
      loadAuthFile(e.dataTransfer.files[0]);
    }}
  }});

  const setFormat = (fmt) => {{
    fmtInput.value = fmt;
    fmtBtns.forEach((btn) => {{
      const active = btn.dataset.format === fmt;
      btn.dataset.selected = String(active);
      btn.setAttribute('aria-checked', String(active));
    }});
    submitLabel.textContent = `${{CTA_PREFIX}} .${{fmt}}`;
  }};

  fmtBtns.forEach((btn) => btn.addEventListener('click', () => setFormat(btn.dataset.format)));

  form.addEventListener('submit', async (e) => {{
    e.preventDefault();
    feedback.classList.add('hidden');

    const start = document.getElementById('input-start').value.trim();
    const end = document.getElementById('input-end').value.trim();
    const format = fmtInput.value || 'ics';

    const payload = {{ start, end, format }};
    if (authMode === 'creds') {{
      const email = document.getElementById('input-email').value.trim();
      const password = document.getElementById('input-password').value;
      if (!email || !password) {{
        showFeedback('error', ERR_MISSING_CREDS);
        return;
      }}
      payload.email = email;
      payload.password = password;
    }} else if (authMode === 'file') {{
      if (!fileTokens || !fileTokens.accessToken) {{
        showFeedback('error', ERR_MISSING_FILE);
        return;
      }}
      payload.accessToken = fileTokens.accessToken;
      if (fileTokens.refreshToken) payload.refreshToken = fileTokens.refreshToken;
    }} else {{
      const accessToken = document.getElementById('input-token').value.trim();
      const refreshToken = document.getElementById('input-refresh').value.trim();
      if (!accessToken) {{
        showFeedback('error', ERR_MISSING_TOKEN);
        return;
      }}
      payload.accessToken = accessToken;
      if (refreshToken) payload.refreshToken = refreshToken;
    }}

    submitBtn.disabled = true;
    submitLabel.textContent = LOADING_TEXT;

    try {{
      const resp = await fetch('/export/download', {{
        method: 'POST',
        headers: {{ 'Content-Type': 'application/json' }},
        body: JSON.stringify(payload),
      }});

      if (!resp.ok) {{
        let errMsg = ERR_NETWORK;
        try {{
          const data = await resp.json();
          if (data && data.error && data.error.message) errMsg = data.error.message;
        }} catch (_) {{}}
        showFeedback('error', errMsg);
        return;
      }}

      const blob = await resp.blob();
      const count = resp.headers.get('X-Phenikaa-Event-Count');
      const filename = `phenikaa-calendar.${{format}}`;
      const url = URL.createObjectURL(blob);
      const a = document.createElement('a');
      a.href = url;
      a.download = filename;
      document.body.appendChild(a);
      a.click();
      a.remove();
      setTimeout(() => URL.revokeObjectURL(url), 1000);

      const suffix = count ? ` (${{count}} ${{OK_EVENTS}})` : '';
      showFeedback('ok', `${{OK_PREFIX}} ${{filename}}${{suffix}}`);
    }} catch (_) {{
      showFeedback('error', ERR_NETWORK);
    }} finally {{
      submitBtn.disabled = false;
      submitLabel.textContent = `${{CTA_PREFIX}} .${{format}}`;
    }}
  }});
}})();
</script>"#,
        cta_prefix_js = serde_json::to_string(cta_prefix).unwrap(),
        loading_text_js = serde_json::to_string(loading_text).unwrap(),
        drop_empty_js = serde_json::to_string(drop_empty).unwrap(),
        err_missing_creds_js = serde_json::to_string(err_missing_creds).unwrap(),
        err_missing_file_js = serde_json::to_string(err_missing_file).unwrap(),
        err_invalid_json_js = serde_json::to_string(err_invalid_json).unwrap(),
        err_missing_token_js = serde_json::to_string(err_missing_token).unwrap(),
        err_network_js = serde_json::to_string(err_network).unwrap(),
        ok_prefix_js = serde_json::to_string(ok_prefix).unwrap(),
        ok_events_js = serde_json::to_string(ok_events).unwrap(),
    );

    render_layout(panel_title, "export", lang, "/", is_authenticated, &main_html)
}

fn render_about_page(lang: Lang, is_authenticated: bool) -> String {
    let vi = lang.is_vi();
    let title = if vi { "Giới thiệu" } else { "About" };
    let h1 = if vi {
        "Lịch học của bạn, dễ mang theo"
    } else {
        "Your timetable, made portable"
    };
    let lede = if vi {
        "Phenikaa Calendar Exporter kết nối với cổng sinh viên EduOne (student.eduone.edu.vn) để chuyển đổi lịch học và lịch thi thành các định dạng chuẩn mà bạn có thể dùng trên mọi thiết bị."
    } else {
        "Phenikaa Calendar Exporter connects to the Phenikaa EduOne student portal (student.eduone.edu.vn) and turns classes and exams into standard calendar files you can use anywhere."
    };

    let steps = if vi {
        [
            ("01", "Xác thực bằng token phiên", "Tải lên file .auth.json hoặc dán Access Token từ phiên EduOne của bạn. Không bao giờ yêu cầu mật khẩu."),
            ("02", "Chuẩn hóa tự động", "Loại bỏ trùng lặp, giữ nguyên mã phòng, giảng viên, và phân biệt rõ lịch học với lịch thi."),
            ("03", "Xuất đa định dạng", "Tải về .ics cho Apple/Google/Outlook Calendar, .xlsx cho bảng tính Excel, hoặc .json cho lập trình."),
        ]
    } else {
        [
            ("01", "Session-token only", "Upload .auth.json or paste your EduOne access token for a single export. Passwords are never requested."),
            ("02", "Automatic normalization", "Deduplicates entries, preserves rooms and lecturers, and separates classes from final exams."),
            ("03", "Portable formats", "Download .ics for Apple, Google, or Outlook Calendar, .xlsx for spreadsheets, or .json for tooling."),
        ]
    };

    let mut cards_html = String::new();
    for (num, heading, body) in steps {
        cards_html.push_str(&format!(
            r#"<article class="rounded-xl bg-card p-6 hairline-border">
      <span class="font-mono text-[13px] font-medium text-primary-hover tabular-nums">{num}</span>
      <h2 class="mt-3 text-lg font-medium text-foreground">{heading}</h2>
      <p class="mt-2 text-sm leading-6 text-secondary">{body}</p>
    </article>"#
        ));
    }

    let trust_title = if vi { "Cam kết quyền riêng tư" } else { "Privacy commitment" };
    let trust_body = if vi {
        "Công cụ này là dự án mã nguồn mở độc lập dành cho sinh viên Đại học Phenikaa. Mọi dữ liệu lịch chỉ được xử lý tạm thời để tạo file tải xuống."
    } else {
        "This tool is an independent open-source utility for Phenikaa University students. Schedule data is processed in memory solely to generate your download."
    };
    let privacy_link = if vi { "Chính sách quyền riêng tư" } else { "Privacy Policy" };
    let terms_link = if vi { "Điều khoản sử dụng" } else { "Terms of Service" };

    let main_html = format!(
        r#"<div class="container-shell py-10 sm:py-14 space-y-10">
  <section class="max-w-2xl space-y-4">
    <h1 class="text-3xl font-medium tracking-[-0.02em] text-foreground sm:text-4xl">{h1}</h1>
    <p class="text-base leading-7 text-secondary">{lede}</p>
  </section>

  <section class="grid gap-5 sm:grid-cols-3" aria-label="How it works">
    {cards_html}
  </section>

  <section class="rounded-2xl bg-card p-6 hairline-border sm:p-8 space-y-3">
    <h2 class="text-lg font-medium text-foreground">{trust_title}</h2>
    <p class="max-w-3xl text-sm leading-6 text-secondary">{trust_body}</p>
    <div class="flex flex-wrap items-center gap-4 pt-1 text-sm font-medium">
      <a href="/privacy" class="text-primary-hover hover:underline">{privacy_link}</a>
      <a href="/terms" class="text-primary-hover hover:underline">{terms_link}</a>
    </div>
  </section>
</div>"#
    );

    render_layout(title, "about", lang, "/about", is_authenticated, &main_html)
}

static EDUONE_PROBE_CACHE: tokio::sync::Mutex<Option<(Instant, bool, Option<u128>)>> =
    tokio::sync::Mutex::const_new(None);
const EDUONE_PROBE_CACHE_TTL: Duration = Duration::from_secs(30);

async fn probe_eduone_cached(
    cache: &tokio::sync::Mutex<Option<(Instant, bool, Option<u128>)>>,
    url: &str,
    ttl: Duration,
) -> (bool, Option<u128>) {
    let mut guard = cache.lock().await;
    if let Some((checked_at, ok, ms)) = *guard {
        if checked_at.elapsed() < ttl {
            return (ok, ms);
        }
    }

    let result = match reqwest::Client::builder()
        .timeout(Duration::from_secs(4))
        .build()
    {
        Ok(client) => {
            let start = Instant::now();
            match client.get(url).send().await {
                Ok(resp) => {
                    let ms = start.elapsed().as_millis();
                    (resp.status().as_u16() < 500, Some(ms))
                }
                Err(_) => (false, None),
            }
        }
        Err(_) => (false, None),
    };

    *guard = Some((Instant::now(), result.0, result.1));
    result
}

async fn probe_eduone() -> (bool, Option<u128>) {
    probe_eduone_cached(&EDUONE_PROBE_CACHE, PORTAL_BASE_URL, EDUONE_PROBE_CACHE_TTL).await
}

fn render_status_page(
    lang: Lang,
    eduone_ok: bool,
    eduone_ms: Option<u128>,
    google_configured: bool,
    is_authenticated: bool,
) -> String {
    let vi = lang.is_vi();
    let title = if vi { "Trạng thái hệ thống" } else { "System status" };
    let subtitle = if vi {
        "Theo dõi kết nối EduOne và dịch vụ xuất lịch theo thời gian thực"
    } else {
        "Live status for EduOne portal connectivity and the export service"
    };
    let refresh_label = if vi { "Kiểm tra lại" } else { "Refresh" };

    let now_ict = (Utc::now() + chrono::Duration::hours(7))
        .format("%H:%M:%S ICT")
        .to_string();
    let updated_label = if vi {
        format!("Cập nhật {now_ict}")
    } else {
        format!("Updated {now_ict}")
    };

    let (banner_bg, banner_border, banner_dot, banner_text, banner_msg) = if eduone_ok {
        (
            "bg-[#F0FDF4]",
            "border-[#16A34A]/20",
            "bg-[#16A34A]",
            "text-[#16A34A]",
            if vi {
                "Tất cả dịch vụ đang hoạt động bình thường"
            } else {
                "All systems operational"
            },
        )
    } else {
        (
            "bg-[#FFFBEB]",
            "border-[#B45309]/25",
            "bg-[#B45309]",
            "text-[#B45309]",
            if vi {
                "Cổng EduOne phản hồi chậm hoặc tạm gián đoạn"
            } else {
                "EduOne portal is unreachable or degraded"
            },
        )
    };

    let op_label = if vi { "Hoạt động" } else { "Operational" };
    let degraded_label = if vi { "Gián đoạn" } else { "Degraded" };
    let unconf_label = if vi { "Chưa cấu hình" } else { "Not configured" };
    let ready_label = if vi { "Sẵn sàng" } else { "Configured" };

    let eduone_ms_str = eduone_ms
        .map(|m| format!("{m} ms"))
        .unwrap_or_else(|| "—".to_string());
    let (eduone_dot, eduone_color, eduone_st) = if eduone_ok {
        ("bg-[#16A34A]", "text-[#16A34A]", op_label)
    } else {
        ("bg-[#B45309]", "text-[#B45309]", degraded_label)
    };

    let (g_dot, g_color, g_st) = if google_configured {
        ("bg-[#16A34A]", "text-[#16A34A]", ready_label)
    } else {
        ("bg-[#6B7487]", "text-muted-foreground", unconf_label)
    };

    let main_html = format!(
        r#"<div class="container-shell py-10 sm:py-14 space-y-8">
  <div class="flex flex-wrap items-end justify-between gap-4">
    <div class="space-y-2">
      <h1 class="text-3xl font-medium tracking-[-0.02em] text-foreground sm:text-4xl">{title}</h1>
      <p class="text-[15px] text-secondary">{subtitle}</p>
    </div>
    <a href="/status" class="btn-quiet">{refresh_label}</a>
  </div>

  <div class="flex flex-wrap items-center justify-between gap-3 rounded-xl border {banner_border} {banner_bg} px-5 py-4">
    <div class="flex items-center gap-2.5">
      <span class="h-2.5 w-2.5 rounded-full {banner_dot}"></span>
      <span class="text-[15px] font-medium {banner_text}">{banner_msg}</span>
    </div>
    <span class="font-mono text-xs {banner_text} tabular-nums">{updated_label}</span>
  </div>

  <section class="overflow-hidden rounded-2xl bg-card hairline-border divide-y" aria-label="Service health">
    <div class="flex flex-wrap items-center justify-between gap-4 px-6 py-5">
      <div class="space-y-1">
        <h2 class="text-[15px] font-medium text-foreground">Rust Export Server</h2>
        <p class="font-mono text-xs text-muted-foreground">phenikaa-server v1.0.0 · /api/v1/health</p>
      </div>
      <div class="flex items-center gap-6">
        <span class="w-16 text-right font-mono text-[13px] text-muted-foreground tabular-nums">&lt; 5 ms</span>
        <span class="flex w-36 items-center gap-2 text-[13px] font-medium text-[#16A34A]">
          <span class="h-2 w-2 shrink-0 rounded-full bg-[#16A34A]"></span>
          <span>{op_label}</span>
        </span>
      </div>
    </div>

    <div class="flex flex-wrap items-center justify-between gap-4 px-6 py-5">
      <div class="space-y-1">
        <h2 class="text-[15px] font-medium text-foreground">Phenikaa EduOne Portal</h2>
        <p class="font-mono text-xs text-muted-foreground">student.eduone.edu.vn</p>
      </div>
      <div class="flex items-center gap-6">
        <span class="w-16 text-right font-mono text-[13px] text-muted-foreground tabular-nums">{eduone_ms_str}</span>
        <span class="flex w-36 items-center gap-2 text-[13px] font-medium {eduone_color}">
          <span class="h-2 w-2 shrink-0 rounded-full {eduone_dot}"></span>
          <span>{eduone_st}</span>
        </span>
      </div>
    </div>

    <div class="flex flex-wrap items-center justify-between gap-4 px-6 py-5">
      <div class="space-y-1">
        <h2 class="text-[15px] font-medium text-foreground">Google Calendar OAuth</h2>
        <p class="font-mono text-xs text-muted-foreground">googleapis.com/calendar/v3</p>
      </div>
      <div class="flex items-center gap-6">
        <span class="w-16 text-right font-mono text-[13px] text-muted-foreground tabular-nums">—</span>
        <span class="flex w-36 items-center gap-2 text-[13px] font-medium {g_color}">
          <span class="h-2 w-2 shrink-0 rounded-full {g_dot}"></span>
          <span>{g_st}</span>
        </span>
      </div>
    </div>
  </section>
</div>"#
    );

    render_layout(title, "status", lang, "/status", is_authenticated, &main_html)
}

fn render_legal_page(lang: Lang, is_privacy: bool, is_authenticated: bool) -> String {
    let vi = lang.is_vi();
    let privacy_tab = if vi { "Chính sách quyền riêng tư" } else { "Privacy Policy" };
    let terms_tab = if vi { "Điều khoản sử dụng" } else { "Terms of Service" };

    let title = if is_privacy { privacy_tab } else { terms_tab };
    let path = if is_privacy { "/privacy" } else { "/terms" };

    let p_cls = if is_privacy {
        "rounded-lg bg-muted px-3 py-1.5 text-[13px] font-medium text-foreground"
    } else {
        "rounded-lg px-3 py-1.5 text-[13px] text-muted-foreground hover:text-foreground transition-colors duration-150"
    };
    let t_cls = if !is_privacy {
        "rounded-lg bg-muted px-3 py-1.5 text-[13px] font-medium text-foreground"
    } else {
        "rounded-lg px-3 py-1.5 text-[13px] text-muted-foreground hover:text-foreground transition-colors duration-150"
    };

    let sections: Vec<(&str, &str)> = if is_privacy {
        if vi {
            vec![
                ("Dữ liệu chúng tôi xử lý", "Khi bạn dùng tính năng xuất lịch nhanh, hệ thống chỉ nhận Access Token (và Refresh Token tùy chọn) từ phiên EduOne cùng khoảng thời gian bạn chọn để truy vấn lịch học và lịch thi từ student.eduone.edu.vn."),
                ("Không yêu cầu hay lưu trữ mật khẩu", "Trang xuất lịch nhanh không bao giờ hỏi mật khẩu EduOne. Token chỉ tồn tại trong bộ nhớ trong suốt yêu cầu xuất hiện tại và không được ghi vào cơ sở dữ liệu hay nhật ký máy chủ."),
                ("Dữ liệu lịch cá nhân", "File lịch tải về chỉ gửi trực tiếp tới trình duyệt của bạn với tiêu đề Cache-Control: no-store. Hãy bảo quản file đã tải vì chúng chứa thông tin môn học và phòng thi của bạn."),
            ]
        } else {
            vec![
                ("Data we process", "When you run a quick export, the server accepts only your EduOne session access token (and optional refresh token) plus your selected date range to fetch your timetable from student.eduone.edu.vn."),
                ("No passwords or token storage", "Quick export never asks for your EduOne password. Tokens remain in memory only for the duration of the export request and are never written to disk, database, or logs."),
                ("Personal schedule files", "Exported files are streamed directly to your browser with Cache-Control: no-store. Keep downloaded files private since they contain your personal class and exam schedule."),
            ]
        }
    } else if vi {
        vec![
            ("Phạm vi sử dụng", "Phenikaa Calendar Exporter là công cụ độc lập giúp sinh viên Đại học Phenikaa xuất thời khóa biểu cá nhân sang các định dạng lịch chuẩn. Bạn chỉ được sử dụng công cụ này cho tài khoản sinh viên của chính mình."),
            ("Tính ổn định của API EduOne", "Cổng sinh viên EduOne là hệ thống bên ngoài và có thể thay đổi cấu trúc mà không báo trước. Hãy luôn đối chiếu lại lịch thi quan trọng trực tiếp trên student.eduone.edu.vn."),
            ("Miễn trừ trách nhiệm", "Phần mềm được cung cấp theo nguyên trạng mà không có bảo đảm tuyệt đối về tính liên tục. Dự án không trực thuộc chính thức Trường Đại học Phenikaa."),
        ]
    } else {
        vec![
            ("Intended use", "Phenikaa Calendar Exporter is an independent utility helping Phenikaa University students export their personal timetable to standard calendar formats. Use it only with your own student account."),
            ("Upstream EduOne availability", "The EduOne student portal is an external service whose API may change without notice. Always double-check critical exam dates directly on student.eduone.edu.vn."),
            ("Disclaimer", "This software is provided as-is without warranty of uninterrupted availability and is not officially affiliated with Phenikaa University."),
        ]
    };

    let mut sec_html = String::new();
    for (h, p) in sections {
        sec_html.push_str(&format!(
            r#"<div class="space-y-2">
      <h2 class="text-base font-medium text-foreground">{h}</h2>
      <p class="text-sm leading-6 text-secondary">{p}</p>
    </div>"#
        ));
    }

    let main_html = format!(
        r#"<div class="container-shell py-10 sm:py-14">
  <article class="max-w-[760px] rounded-2xl bg-card p-6 hairline-border sm:p-8 space-y-6">
    <nav class="flex flex-wrap items-center gap-2" aria-label="Legal pages">
      <a href="/privacy" class="{p_cls}">{privacy_tab}</a>
      <a href="/terms" class="{t_cls}">{terms_tab}</a>
    </nav>
    <h1 class="text-[28px] font-medium tracking-[-0.02em] text-foreground">{title}</h1>
    <div class="space-y-6">
      {sec_html}
    </div>
  </article>
</div>"#
    );

    render_layout(title, "", lang, path, is_authenticated, &main_html)
}

async fn root_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(q): Query<PageQuery>,
) -> Response {
    let lang = Lang::from_request(&headers, q.lang.as_deref());
    let is_authenticated = is_cookie_authenticated(&state, &headers).await;
    html_response(render_quick_export_page(lang, is_authenticated))
}

fn parse_form_bool(raw: Option<&str>, fallback: bool) -> bool {
    match raw.map(str::trim) {
        Some(v) if v.eq_ignore_ascii_case("true") || v == "1" || v.eq_ignore_ascii_case("on") => {
            true
        }
        Some(v)
            if v.eq_ignore_ascii_case("false") || v == "0" || v.eq_ignore_ascii_case("off") =>
        {
            false
        }
        Some(_) => true,
        None => fallback,
    }
}

#[derive(Deserialize)]
struct CreateDashboardSessionForm {
    label: String,
    range_start: Option<String>,
    range_end: Option<String>,
    sync_interval_hours: Option<f64>,
    #[serde(default)]
    notify_on_sync_error: Option<String>,
    #[serde(default)]
    notify_on_sync_error_submitted: Option<String>,
}

#[derive(Deserialize)]
struct UpdateSessionSettingsForm {
    range_start: Option<String>,
    range_end: Option<String>,
    sync_interval_hours: Option<f64>,
    #[serde(default)]
    reset_rolling: Option<String>,
    #[serde(default)]
    notify_on_sync_error: Option<String>,
    #[serde(default)]
    notify_on_sync_error_submitted: Option<String>,
}

async fn dashboard_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(q): Query<PageQuery>,
) -> Response {
    let owner_id = match require_web_page_auth(&state, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let lang = Lang::from_request(&headers, q.lang.as_deref());
    let sessions = state
        .database
        .list_sessions_by_owner(owner_id)
        .await
        .unwrap_or_default();
    let exports_dir = state.config.exports_dir();
    let mut views = Vec::with_capacity(sessions.len());
    for s in sessions {
        let google = state
            .database
            .get_google_connection(&s.id)
            .await
            .ok()
            .flatten();
        let runs = state
            .database
            .get_sync_runs(&s.id, 5)
            .await
            .unwrap_or_default();
        views.push(DashboardSessionView::from_parts(s, google, runs, &exports_dir));
    }
    let is_authenticated = is_cookie_authenticated(&state, &headers).await;
    html_response(render_dashboard_page(
        lang,
        &views,
        state.config.google_oauth_configured(),
        state.config.sync_interval_hours,
        is_authenticated,
    ))
}

async fn create_dashboard_session_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(form): Form<CreateDashboardSessionForm>,
) -> Response {
    if let Err(resp) = check_same_origin(&headers, &state.config) {
        return resp;
    }
    let owner_id = match require_web_auth(&state, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let sid = uuid::Uuid::new_v4().to_string();
    let label = form.label.trim();
    let label = if label.is_empty() {
        "Phenikaa Session"
    } else {
        label
    };
    let interval = sanitize_web_interval(form.sync_interval_hours, state.config.sync_interval_hours);
    let r_start = form
        .range_start
        .as_deref()
        .and_then(parse_flexible_date);
    let r_end = form
        .range_end
        .as_deref()
        .and_then(parse_flexible_date);
    if let (Some(s), Some(e)) = (r_start, r_end) {
        if s > e {
            return (StatusCode::BAD_REQUEST, "Start date must not be after end date").into_response();
        }
    }
    let notify_on_sync_error = if form.notify_on_sync_error_submitted.is_some() {
        parse_form_bool(form.notify_on_sync_error.as_deref(), false)
    } else {
        parse_form_bool(form.notify_on_sync_error.as_deref(), true)
    };
    if state
        .database
        .create_session_with_options(
            &sid,
            owner_id,
            label,
            r_start.map(|d| d.format("%Y-%m-%d").to_string()).as_deref(),
            r_end.map(|d| d.format("%Y-%m-%d").to_string()).as_deref(),
            interval,
            notify_on_sync_error,
        )
        .await
        .is_ok()
    {
        if let Err(err) = crate::google::link_google_grant_to_session(
            &state.database,
            &state.vault,
            owner_id,
            &sid,
        )
        .await
        {
            tracing::warn!(
                "failed to auto-link Google Calendar for dashboard session {sid}: {err}"
            );
        }
    }
    Redirect::to("/dashboard").into_response()
}

async fn update_dashboard_session_settings_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<UpdateSessionSettingsForm>,
) -> Response {
    if let Err(resp) = check_same_origin(&headers, &state.config) {
        return resp;
    }
    let owner_id = match require_web_auth(&state, &headers).await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    let Ok(Some(existing)) = state.database.get_session_by_id(&id).await else {
        return Redirect::to("/dashboard").into_response();
    };
    if existing.owner_user_id != owner_id {
        return (StatusCode::FORBIDDEN, "Forbidden").into_response();
    }
    let reset_rolling = form
        .reset_rolling
        .as_deref()
        .map(str::trim)
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let (r_start, r_end) = if reset_rolling {
        (None, None)
    } else {
        let s = form.range_start.as_deref().and_then(parse_flexible_date);
        let e = form.range_end.as_deref().and_then(parse_flexible_date);
        if let (Some(sv), Some(ev)) = (s, e) {
            if sv > ev {
                return (StatusCode::BAD_REQUEST, "Start date must not be after end date")
                    .into_response();
            }
        }
        (s, e)
    };
    let interval = sanitize_web_interval(form.sync_interval_hours, state.config.sync_interval_hours);
    let notify_on_sync_error = if form.notify_on_sync_error_submitted.is_some() {
        parse_form_bool(form.notify_on_sync_error.as_deref(), false)
    } else {
        parse_form_bool(
            form.notify_on_sync_error.as_deref(),
            existing.notify_on_sync_error,
        )
    };
    let _ = state
        .database
        .update_session_settings(
            &id,
            r_start.map(|d| d.format("%Y-%m-%d").to_string()).as_deref(),
            r_end.map(|d| d.format("%Y-%m-%d").to_string()).as_deref(),
            interval,
            notify_on_sync_error,
        )
        .await;
    if existing.notify_on_sync_error && !notify_on_sync_error {
        let session_export_dir = state.config.exports_dir().join(&id);
        let json_target = session_export_dir.join("calendar.json");
        if json_target.is_file() {
            if let Ok(raw) = tokio::fs::read_to_string(&json_target).await {
                if let Ok(existing_events) =
                    serde_json::from_str::<Vec<phenikaa_core::CalendarEvent>>(&raw)
                {
                    let ics_content =
                        phenikaa_core::generate_ics(&existing_events, "Phenikaa Learning Calendar");
                    let ics_tmp = session_export_dir.join("calendar.ics.tmp");
                    let ics_target = session_export_dir.join("calendar.ics");
                    if tokio::fs::write(&ics_tmp, ics_content.as_bytes()).await.is_ok() {
                        let _ = tokio::fs::rename(&ics_tmp, &ics_target).await;
                    }
                }
            }
        }
        if let Some(ref gs) = state.google_service {
            let _ = gs.clear_sync_error_alert(&id).await;
        }
    }
    Redirect::to("/dashboard").into_response()
}

async fn developers_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(q): Query<PageQuery>,
) -> Response {
    let owner_id = match require_web_page_auth(&state, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let lang = Lang::from_request(&headers, q.lang.as_deref());
    let first_id = state
        .database
        .list_sessions_by_owner(owner_id)
        .await
        .ok()
        .and_then(|v| v.into_iter().next().map(|s| s.id));
    let tokens = state
        .database
        .list_api_tokens(owner_id)
        .await
        .unwrap_or_default();
    let is_authenticated = is_cookie_authenticated(&state, &headers).await;
    html_response(render_developers_page(
        lang,
        &tokens,
        first_id.as_deref(),
        is_authenticated,
    ))
}

#[derive(Deserialize)]
struct DeleteAccountForm {
    confirmation: String,
    #[serde(default)]
    #[allow(dead_code)]
    calendar_action: Option<String>,
}

async fn settings_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(q): Query<PageQuery>,
) -> Response {
    let owner_id = match require_web_page_auth(&state, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    let lang = Lang::from_request(&headers, q.lang.as_deref());
    let sessions = state
        .database
        .list_sessions_by_owner(owner_id)
        .await
        .unwrap_or_default();
    let mut has_google_calendar = false;
    for s in &sessions {
        if let Ok(Some(gc)) = state.database.get_google_connection(&s.id).await {
            if gc.calendar_id.as_deref().is_some_and(|c| !c.trim().is_empty())
                || !gc.connected_at.is_empty()
            {
                has_google_calendar = true;
                break;
            }
        }
    }
    let is_authenticated = is_cookie_authenticated(&state, &headers).await;
    html_response(render_settings_page(
        lang,
        &state.config,
        &sessions,
        has_google_calendar,
        is_authenticated,
    ))
}

async fn delete_account_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
    Form(form): Form<DeleteAccountForm>,
) -> Response {
    if let Err(resp) = check_same_origin(&headers, &state.config) {
        return resp;
    }
    let owner_id = match require_web_auth(&state, &headers).await {
        Ok(id) => id,
        Err(resp) => return resp,
    };
    if form.confirmation.trim() != "DELETE" {
        return (StatusCode::BAD_REQUEST, "Type DELETE to confirm account deletion").into_response();
    }
    let cal_action = form
        .calendar_action
        .as_deref()
        .unwrap_or("keep")
        .trim()
        .to_ascii_lowercase();
    let sessions = state
        .database
        .list_sessions_by_owner(owner_id)
        .await
        .unwrap_or_default();
    for s in &sessions {
        if let Some(gs) = &state.google_service {
            if cal_action == "delete" || cal_action == "hide" {
                let _ = gs
                    .hide_or_delete_calendar(&s.id, cal_action == "delete")
                    .await;
            }
            let _ = gs.revoke_and_disconnect(&s.id).await;
        }
        if !s.id.contains('/') && !s.id.contains('\\') && !s.id.contains("..") {
            let dir = state.config.exports_dir().join(&s.id);
            if dir.exists() {
                let _ = tokio::fs::remove_dir_all(&dir).await;
            }
            let prof_dir = state.config.state_dir.join("browser-profiles").join(&s.id);
            if prof_dir.exists() {
                let _ = tokio::fs::remove_dir_all(&prof_dir).await;
            }
        }
    }
    if let Some(gs) = &state.google_service {
        let _ = gs.revoke_user_grant(owner_id).await;
    }
    let _ = state.database.delete_user(owner_id).await;
    let target = if state.config.auth_mode.eq_ignore_ascii_case("disabled") {
        "/settings"
    } else {
        "/"
    };
    let mut resp = Redirect::to(target).into_response();
    if !state.config.auth_mode.eq_ignore_ascii_case("disabled") {
        let cleared = crate::auth::clear_cookie(&state.config, crate::session::APP_COOKIE);
        if let Ok(val) = HeaderValue::from_str(&cleared) {
            resp.headers_mut().append(header::SET_COOKIE, val);
        }
    }
    resp
}

async fn session_login_portal_handler(
    State(state): State<WebState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(q): Query<PageQuery>,
) -> Response {
    let owner_id = match require_web_auth(&state, &headers).await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    let lang = Lang::from_request(&headers, q.lang.as_deref());
    let session = match state.database.get_session_by_id(&id).await {
        Ok(Some(s)) if s.owner_user_id == owner_id => s,
        Ok(Some(_)) | Ok(None) => return Redirect::to("/dashboard").into_response(),
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Internal server error").into_response(),
    };
    state.broker.start_login(&session.id).await;
    let label = if session.label.is_empty() {
        "Phenikaa Session"
    } else {
        &session.label
    };
    let is_authenticated = is_cookie_authenticated(&state, &headers).await;
    html_response(render_login_portal_page(
        lang,
        &session.id,
        label,
        is_authenticated,
    ))
}

async fn session_login_status_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let owner_id = match require_web_auth(&state, &headers).await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    match state.database.get_session_by_id(&id).await {
        Ok(Some(s)) if s.owner_user_id == owner_id => {}
        _ => return (StatusCode::NOT_FOUND, "session not found").into_response(),
    }
    let st = state.broker.get_state(&id).await;
    (StatusCode::OK, Json(st)).into_response()
}

async fn session_login_event_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(raw): Json<RawBrokerEvent>,
) -> Response {
    if let Err(resp) = check_same_origin(&headers, &state.config) {
        return resp;
    }
    let owner_id = match require_web_auth(&state, &headers).await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    match state.database.get_session_by_id(&id).await {
        Ok(Some(s)) if s.owner_user_id == owner_id => {}
        _ => return (StatusCode::NOT_FOUND, "session not found").into_response(),
    }
    let Some(ev) = validate_event(raw) else {
        return (StatusCode::BAD_REQUEST, "invalid event").into_response();
    };
    let ok = state.broker.send_event(&id, ev).await;
    if ok {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::CONFLICT.into_response()
    }
}

async fn session_login_stream_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    let owner_id = match require_web_auth(&state, &headers).await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    match state.database.get_session_by_id(&id).await {
        Ok(Some(s)) if s.owner_user_id == owner_id => {}
        _ => return (StatusCode::NOT_FOUND, "session not found").into_response(),
    }
    let Some(rx) = state.broker.subscribe_frames(&id).await else {
        return (StatusCode::NOT_FOUND, "no active login stream").into_response();
    };

    let (tx, rx_body) = tokio::sync::mpsc::channel::<Result<Vec<u8>, std::io::Error>>(4);
    tokio::spawn(async move {
        let mut frame_rx = rx;
        loop {
            let maybe_frame = frame_rx.borrow_and_update().clone();
            if let Some(jpeg) = maybe_frame {
                let mut part = format!(
                    "--frame\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
                    jpeg.len()
                )
                .into_bytes();
                part.extend_from_slice(&jpeg);
                part.extend_from_slice(b"\r\n");
                if tx.send(Ok(part)).await.is_err() {
                    break;
                }
            }
            if frame_rx.changed().await.is_err() {
                break;
            }
        }
    });

    let body_stream = futures_util::stream::unfold(rx_body, |mut r| async move {
        r.recv().await.map(|item| (item, r))
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            HeaderValue::from_static("multipart/x-mixed-replace; boundary=frame"),
        )
        .header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))
        .body(Body::from_stream(body_stream))
        .unwrap()
}

async fn about_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(q): Query<PageQuery>,
) -> Response {
    let lang = Lang::from_request(&headers, q.lang.as_deref());
    let is_authenticated = is_cookie_authenticated(&state, &headers).await;
    html_response(render_about_page(lang, is_authenticated))
}

async fn status_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(q): Query<PageQuery>,
) -> Response {
    let lang = Lang::from_request(&headers, q.lang.as_deref());
    let is_authenticated = is_cookie_authenticated(&state, &headers).await;
    let (eduone_ok, eduone_ms) = probe_eduone().await;
    html_response(render_status_page(
        lang,
        eduone_ok,
        eduone_ms,
        state.config.google_oauth_configured(),
        is_authenticated,
    ))
}

async fn privacy_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(q): Query<PageQuery>,
) -> Response {
    let lang = Lang::from_request(&headers, q.lang.as_deref());
    let is_authenticated = is_cookie_authenticated(&state, &headers).await;
    html_response(render_legal_page(lang, true, is_authenticated))
}

async fn terms_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
    Query(q): Query<PageQuery>,
) -> Response {
    let lang = Lang::from_request(&headers, q.lang.as_deref());
    let is_authenticated = is_cookie_authenticated(&state, &headers).await;
    html_response(render_legal_page(lang, false, is_authenticated))
}

async fn language_handler(Query(q): Query<LangSwitchQuery>) -> Response {
    let code = if q.lang.as_deref().is_some_and(|v| v.eq_ignore_ascii_case("en")) {
        "en"
    } else {
        "vi"
    };
    let next = sanitize_next_path(q.next.as_deref());
    let mut resp = Redirect::to(&next).into_response();
    let cookie = format!("phenikaa_lang={code}; Path=/; Max-Age=31536000; SameSite=Lax");
    if let Ok(val) = HeaderValue::from_str(&cookie) {
        resp.headers_mut().insert(header::SET_COOKIE, val);
    }
    resp
}

fn parse_flexible_date(input: &str) -> Option<NaiveDate> {
    let s = input.trim();
    NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .or_else(|_| NaiveDate::parse_from_str(s, "%d/%m/%Y"))
        .ok()
}

fn json_err(status: StatusCode, code: &str, message: &str) -> Response {
    let body = serde_json::json!({
        "ok": false,
        "error": { "code": code, "message": message }
    });
    (status, Json(body)).into_response()
}

async fn one_shot_download_handler(
    State(state): State<WebState>,
    connect_info: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    headers: HeaderMap,
    Json(payload): Json<DownloadExportRequest>,
) -> Response {
    let client_ip = crate::rate_limit::extract_client_ip(
        &headers,
        connect_info.map(|c| c.0 .0.ip()),
        &state.config.trusted_proxies,
    );
    if let Err(retry_after) = state.oneshot_limiter.check(&client_ip) {
        let mut resp = json_err(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            "Too many one-shot export requests. Please wait a moment and try again.",
        );
        if let Ok(val) = HeaderValue::from_str(&retry_after.to_string()) {
            resp.headers_mut().insert(header::RETRY_AFTER, val);
        }
        return resp;
    }
    let (Some(start), Some(end)) = (
        parse_flexible_date(&payload.start),
        parse_flexible_date(&payload.end),
    ) else {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid_range",
            "Provide valid start and end dates (YYYY-MM-DD).",
        );
    };
    if start > end {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid_range",
            "Start date must not be after end date.",
        );
    }

    let fmt = payload.format.trim().to_ascii_lowercase();
    if !matches!(fmt.as_str(), "ics" | "xlsx" | "json" | "zip") {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid_format",
            "Format must be one of: ics, xlsx, json, zip.",
        );
    }

    let has_creds = payload.email.as_deref().is_some_and(|s| !s.trim().is_empty())
        || payload.password.as_deref().is_some_and(|s| !s.is_empty());
    let has_tokens = payload
        .access_token
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());

    if has_creds == has_tokens {
        return json_err(
            StatusCode::BAD_REQUEST,
            "invalid_auth",
            "Provide either EduOne email and password, or an accessToken.",
        );
    }

    let mut eduone = if has_creds {
        let email = payload.email.as_deref().map(str::trim).unwrap_or("");
        let pass = payload.password.as_deref().unwrap_or("");
        if email.is_empty() || pass.is_empty() {
            return json_err(
                StatusCode::BAD_REQUEST,
                "invalid_auth",
                "Both email and password are required.",
            );
        }
        match login_with_credentials(email, pass, None, None).await {
            Ok(sess) => sess,
            Err(phenikaa_core::ClientError::SessionExpired) => {
                return json_err(
                    StatusCode::UNAUTHORIZED,
                    "auth_expired",
                    "EduOne rejected the email or password.",
                );
            }
            Err(phenikaa_core::ClientError::RateLimited { .. }) => {
                return json_err(
                    StatusCode::TOO_MANY_REQUESTS,
                    "upstream_rate_limited",
                    "EduOne is temporarily rate-limiting requests. Try again shortly.",
                );
            }
            Err(_) => {
                return json_err(
                    StatusCode::BAD_GATEWAY,
                    "upstream_failed",
                    "EduOne sign-in failed. Try again shortly.",
                );
            }
        }
    } else {
        EduOneSession {
            access_token: payload.access_token.unwrap_or_default().trim().to_string(),
            refresh_token: payload
                .refresh_token
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            profile_id: None,
            student_profile_info_ids: Vec::new(),
            extra: Default::default(),
        }
    };

    let (events, _) = match fetch_calendar(&mut eduone, start, end, None, None).await {
        Ok(res) => res,
        Err(phenikaa_core::ClientError::SessionExpired) => {
            return json_err(
                StatusCode::UNAUTHORIZED,
                "auth_expired",
                "EduOne authentication expired; check your credentials or token.",
            );
        }
        Err(phenikaa_core::ClientError::RateLimited { .. }) => {
            return json_err(
                StatusCode::TOO_MANY_REQUESTS,
                "upstream_rate_limited",
                "EduOne is temporarily rate-limiting requests. Try again shortly.",
            );
        }
        Err(e) => {
            tracing::error!("one_shot_download upstream error: {e}");
            return json_err(
                StatusCode::BAD_GATEWAY,
                "export_failed",
                "Failed to fetch calendar from EduOne.",
            );
        }
    };

    let count_str = events.len().to_string();
    let (bytes, mime, filename): (Vec<u8>, &'static str, &'static str) = match fmt.as_str() {
        "ics" => {
            let ics = generate_ics(&events, "Phenikaa Learning Calendar");
            (
                ics.into_bytes(),
                "text/calendar; charset=utf-8",
                "phenikaa-calendar.ics",
            )
        }
        "xlsx" => match generate_xlsx_bytes(&events) {
            Ok(buf) => (
                buf,
                "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
                "phenikaa-calendar.xlsx",
            ),
            Err(phenikaa_core::xlsx::XlsxExportError::EmptyEvents) => {
                return json_err(
                    StatusCode::NOT_FOUND,
                    "empty_schedule",
                    "No classes or exams found in the selected date range.",
                );
            }
            Err(e) => {
                return json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "xlsx_failed",
                    &e.to_string(),
                );
            }
        },
        "zip" => {
            let mut cursor = std::io::Cursor::new(Vec::new());
            {
                use std::io::Write;
                let mut writer = zip::ZipWriter::new(&mut cursor);
                let opts = zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated);
                let ics = generate_ics(&events, "Phenikaa Learning Calendar");
                if writer.start_file("phenikaa-calendar.ics", opts).is_err()
                    || writer.write_all(ics.as_bytes()).is_err()
                {
                    return json_err(StatusCode::INTERNAL_SERVER_ERROR, "zip_failed", "Failed to write ICS to zip");
                }
                if let Ok(json_bytes) = serde_json::to_vec_pretty(&events) {
                    if writer.start_file("phenikaa-calendar.json", opts).is_err()
                        || writer.write_all(&json_bytes).is_err()
                    {
                        return json_err(StatusCode::INTERNAL_SERVER_ERROR, "zip_failed", "Failed to write JSON to zip");
                    }
                }
                if let Ok(xlsx_bytes) = generate_xlsx_bytes(&events) {
                    if writer.start_file("phenikaa-calendar.xlsx", opts).is_err()
                        || writer.write_all(&xlsx_bytes).is_err()
                    {
                        return json_err(StatusCode::INTERNAL_SERVER_ERROR, "zip_failed", "Failed to write XLSX to zip");
                    }
                }
                if writer.finish().is_err() {
                    return json_err(StatusCode::INTERNAL_SERVER_ERROR, "zip_failed", "Failed to finalize zip");
                }
            }
            (cursor.into_inner(), "application/zip", "phenikaa-calendar.zip")
        }
        _ => match serde_json::to_vec_pretty(&events) {
            Ok(buf) => (buf, "application/json; charset=utf-8", "phenikaa-calendar.json"),
            Err(e) => {
                return json_err(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "json_failed",
                    &e.to_string(),
                );
            }
        },
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, HeaderValue::from_static(mime))
        .header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))
        .header(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")).unwrap(),
        )
        .header(
            "X-Phenikaa-Event-Count",
            HeaderValue::from_str(&count_str).unwrap(),
        )
        .body(Body::from(bytes))
        .unwrap()
}

async fn download_export_handler(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path((session_id, filename)): Path<(String, String)>,
) -> Response {
    let owner_id = match require_web_auth(&state, &headers).await {
        Ok(uid) => uid,
        Err(resp) => return resp,
    };
    if session_id.is_empty()
        || session_id.contains('/')
        || session_id.contains('\\')
        || session_id.contains("..")
    {
        return (StatusCode::BAD_REQUEST, "Invalid session id").into_response();
    }
    match state.database.get_session_by_id(&session_id).await {
        Ok(Some(s)) if s.owner_user_id == owner_id => {}
        _ => return (StatusCode::NOT_FOUND, "Export file not found").into_response(),
    }

    let allowed = ["calendar.ics", "calendar.json", "calendar.xlsx"];
    if !allowed.contains(&filename.as_str()) {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    }

    let file_path = state.config.exports_dir().join(&session_id).join(&filename);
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
                .header(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))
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
) -> Router {
    let oneshot_limiter = Arc::new(crate::rate_limit::IpRateLimiter::new(
        config.oneshot_rate_limit_max,
        config.oneshot_rate_limit_window_secs,
    ));

    let cookie_secret = crate::auth::load_or_create_cookie_secret(&config.state_dir);
    let signed_sessions = crate::session::SignedSessions::new(cookie_secret);

    let app_state = AppState {
        config: config.clone(),
        database,
        sync_engine,
        google_service: google_service.clone(),
        oneshot_limiter: oneshot_limiter.clone(),
        token_limiter: crate::api_v1::TokenRateLimiter::new(60, 60),
        sessions: signed_sessions.clone(),
    };

    let broker = LoginBroker::new(
        config.clone(),
        app_state.database.clone(),
        app_state.sync_engine.vault().clone(),
        app_state.sync_engine.clone(),
    );

    let web_state = WebState {
        config: config.clone(),
        database: app_state.database.clone(),
        vault: app_state.sync_engine.vault().clone(),
        broker,
        google_service,
        oneshot_limiter,
        sessions: signed_sessions.clone(),
    };

    let auth_state = crate::auth::AuthState {
        config: config.clone(),
        database: app_state.database.clone(),
        sessions: signed_sessions,
        vault: app_state.sync_engine.vault().clone(),
        google_config: if config.google_oauth_configured() {
            Some(crate::google::GoogleOAuthConfig {
                client_id: config.google_client_id.clone(),
                client_secret: config.google_client_secret.clone(),
                redirect_uri: config.google_redirect_uri.clone(),
            })
        } else {
            None
        },
        google_service: app_state.google_service.clone(),
        sync_engine: app_state.sync_engine.clone(),
        http: reqwest::Client::new(),
    };

    let static_dir = std::env::var_os("PHENIKAA_STATIC_DIR")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::env::current_dir()
                .map(|p| p.join("server/static"))
                .unwrap_or_else(|_| "server/static".into())
        });

    let web_state_routes = Router::new()
        .route("/dashboard", get(dashboard_handler))
        .route("/dashboard/sessions", post(create_dashboard_session_handler))
        .route(
            "/dashboard/sessions/{id}/settings",
            post(update_dashboard_session_settings_handler),
        )
        .route("/sessions/{id}/login", get(session_login_portal_handler))
        .route("/sessions/{id}/stream", get(session_login_stream_handler))
        .route("/sessions/{id}/event", post(session_login_event_handler))
        .route("/sessions/{id}/status", get(session_login_status_handler))
        .route("/", get(root_handler))
        .route("/about", get(about_handler))
        .route("/privacy", get(privacy_handler))
        .route("/terms", get(terms_handler))
        .route("/developers", get(developers_handler))
        .route("/status", get(status_handler))
        .route("/settings", get(settings_handler))
        .route("/account/delete", post(delete_account_handler))
        .route("/exports/{session_id}/{filename}", get(download_export_handler))
        .route("/export/download", post(one_shot_download_handler))
        .with_state(web_state);

    let auth_routes = Router::new()
        .route("/auth/login", get(crate::auth::start_login_handler))
        .route("/auth/callback", get(crate::auth::finish_oidc_login_handler))
        .route(
            "/auth/google/callback",
            get(crate::auth::finish_google_login_handler),
        )
        .route("/auth/logout", post(crate::auth::logout_handler))
        .route(
            "/auth/google/authorize",
            get(crate::auth::start_calendar_oauth_handler),
        )
        .with_state(auth_state);

    Router::new()
        .route("/healthz", get(|| async { Json(serde_json::json!({ "ok": true })) }))
        .route("/language", get(language_handler))
        .merge(auth_routes)
        .merge(web_state_routes)
        .nest("/api/v1", api_router(app_state))
        .nest_service("/static", ServeDir::new(static_dir))
        .layer(
            tower_http::set_header::SetResponseHeaderLayer::overriding(
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static(
                    "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; font-src 'self' https://fonts.gstatic.com; img-src 'self' data:; connect-src 'self';",
                ),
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
        .layer(
            tower_http::set_header::SetResponseHeaderLayer::overriding(
                header::REFERRER_POLICY,
                HeaderValue::from_static("same-origin"),
            ),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_probe_eduone_cached_coalesces_within_ttl() {
        let server = httpmock::MockServer::start();
        let mock = server.mock(|when, then| {
            when.method(httpmock::Method::GET).path("/");
            then.status(200).body("ok");
        });
        let cache = tokio::sync::Mutex::new(None);
        let (ok1, ms1) =
            probe_eduone_cached(&cache, &server.base_url(), Duration::from_secs(30)).await;
        let (ok2, ms2) =
            probe_eduone_cached(&cache, &server.base_url(), Duration::from_secs(30)).await;
        assert!(ok1 && ok2);
        assert_eq!(ms1, ms2);
        assert_eq!(mock.hits(), 1);
    }
}
