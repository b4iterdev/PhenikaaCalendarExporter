use crate::config::{rolling_window_range, ServerConfig};
use crate::db::{ApiToken, GoogleConnection, Session, SyncRun, STATUS_ACTIVE, STATUS_NEEDS_HUMAN};
use crate::web::{escape_html, render_layout, Lang};
use std::path::Path;

pub struct DashboardSessionView {
    pub session: Session,
    pub google: Option<GoogleConnection>,
    pub runs: Vec<SyncRun>,
    pub has_ics: bool,
    pub has_xlsx: bool,
    pub has_json: bool,
}

impl DashboardSessionView {
    pub fn from_parts(
        session: Session,
        google: Option<GoogleConnection>,
        runs: Vec<SyncRun>,
        exports_dir: &Path,
    ) -> Self {
        let dir = exports_dir.join(&session.id);
        let has_ics = dir.join("calendar.ics").is_file();
        let has_xlsx = dir.join("calendar.xlsx").is_file();
        let has_json = dir.join("calendar.json").is_file();
        Self {
            session,
            google,
            runs,
            has_ics,
            has_xlsx,
            has_json,
        }
    }
}

fn short_ts(raw: Option<&str>) -> String {
    match raw {
        Some(s) if s.len() >= 16 => s[..16].replace('T', " "),
        Some(s) if !s.is_empty() => s.to_string(),
        _ => "—".to_string(),
    }
}

pub fn render_dashboard_page(
    lang: Lang,
    views: &[DashboardSessionView],
    google_oauth_configured: bool,
    default_sync_hours: f64,
    is_authenticated: bool,
) -> String {
    let vi = lang.is_vi();
    let (def_start, def_end) = rolling_window_range(None);
    let def_start_s = def_start.format("%Y-%m-%d").to_string();
    let def_end_s = def_end.format("%Y-%m-%d").to_string();

    let title = if vi { "Bảng điều khiển" } else { "Dashboard" };
    let subtitle = if vi {
        "Quản lý phiên lịch EduOne, tự động đồng bộ và kết nối Google Calendar"
    } else {
        "Manage retained EduOne sessions, scheduled sync, and Google Calendar links"
    };

    let total_sessions = views.len();
    let active_sessions = views
        .iter()
        .filter(|v| v.session.status == STATUS_ACTIVE)
        .count();
    let google_connected = views.iter().filter(|v| v.google.is_some()).count();
    let last_sync = views
        .iter()
        .filter_map(|v| v.session.last_sync_at.as_deref())
        .max()
        .map(|s| short_ts(Some(s)))
        .unwrap_or_else(|| "—".to_string());

    let m_sessions = if vi { "Phiên lịch" } else { "Sessions" };
    let m_active = if vi { "Đang hoạt động" } else { "Active" };
    let m_google = "Google Calendar";
    let m_last = if vi { "Đồng bộ gần nhất" } else { "Last sync" };

    let create_title = if vi { "Tạo phiên đồng bộ mới" } else { "Create a sync session" };
    let create_desc = if vi {
        "Giữ phiên token EduOne đã mã hóa để tự động xuất lịch và đồng bộ sang Google Calendar."
    } else {
        "Keep an encrypted EduOne token session for scheduled exports and one-way Google Calendar sync."
    };
    let lbl_label = if vi { "Tên phiên" } else { "Session label" };
    let ph_label = if vi { "Học kỳ 1 · 2026–2027" } else { "Semester 1 · 2026–2027" };
    let lbl_from = if vi { "Từ ngày" } else { "From" };
    let lbl_to = if vi { "Đến ngày" } else { "To" };
    let schedule_note = if vi {
        "Tự động đồng bộ lúc 22:00 ICT mỗi ngày"
    } else {
        "Auto-syncs daily at 22:00 ICT"
    };
    let rolling_create_note = if vi {
        format!("Mặc định tự động trượt 5 tháng tới ({def_start_s} → {def_end_s}), tự dịch +1 ngày mỗi ngày mà không xóa lịch cũ. Để trống để dùng chế độ tự động.")
    } else {
        format!("Defaults to a rolling 5-month forward window ({def_start_s} → {def_end_s}) that advances daily without deleting past events. Leave dates blank for auto-rolling.")
    };
    let lbl_notify_err = if vi {
        "Cảnh báo trên lịch khi đồng bộ lỗi"
    } else {
        "Nightly calendar alert on sync error"
    };
    let desc_notify_err = if vi {
        "Nếu đồng bộ tự động gặp lỗi, thêm lịch nhắc buổi tối (19:00–23:00 cùng ngày hoặc hôm sau) để bạn đăng nhập xử lý."
    } else {
        "If regular sync fails, add a 19:00–23:00 calendar entry on the same or next night reminding you to sign in and resolve the issue."
    };
    let btn_create = if vi { "Tạo phiên" } else { "Create session" };

    let mut sessions_html = String::new();
    if views.is_empty() {
        sessions_html.push_str(&format!(
            r#"<section class="rounded-2xl bg-card p-6 hairline-border sm:p-8 space-y-5">
  <div class="space-y-1.5">
    <h2 class="text-xl font-medium text-foreground">{create_title}</h2>
    <p class="max-w-2xl text-sm leading-6 text-secondary">{create_desc}</p>
  </div>
  <form method="post" action="/dashboard/sessions" class="grid gap-4 sm:grid-cols-3 items-end">
    <label class="block space-y-1.5">
      <span class="block text-[13px] font-medium text-foreground">{lbl_label}</span>
      <input type="text" name="label" placeholder="{ph_label}" required class="field-input">
    </label>
    <label class="block space-y-1.5">
      <span class="block text-[13px] font-medium text-foreground">{lbl_from}</span>
      <input type="date" name="range_start" class="field-input font-mono tabular-nums">
    </label>
    <label class="block space-y-1.5">
      <span class="block text-[13px] font-medium text-foreground">{lbl_to}</span>
      <input type="date" name="range_end" class="field-input font-mono tabular-nums">
    </label>
    <p class="text-xs leading-5 text-muted-foreground sm:col-span-3">{rolling_create_note}</p>
    <div class="sm:col-span-3 rounded-xl bg-background px-4 py-3 hairline-border">
      <input type="hidden" name="notify_on_sync_error_submitted" value="1">
      <label class="flex items-start gap-2.5 cursor-pointer">
        <input type="checkbox" name="notify_on_sync_error" value="1" checked class="mt-0.5 h-4 w-4 rounded accent-primary">
        <span class="space-y-0.5">
          <span class="block text-[13px] font-medium text-foreground">{lbl_notify_err}</span>
          <span class="block text-xs leading-5 text-muted-foreground">{desc_notify_err}</span>
        </span>
      </label>
    </div>
    <div class="flex flex-wrap items-center justify-between gap-3 sm:col-span-3">
      <button type="submit" class="btn-primary">{btn_create}</button>
      <span class="font-mono text-xs text-muted-foreground">{schedule_note}</span>
    </div>
  </form>
</section>"#
        ));
    } else {
        for v in views {
            let s = &v.session;
            let sid = escape_html(&s.id);
            let label = escape_html(if s.label.is_empty() { "Phenikaa Session" } else { &s.label });
            let (st_dot, st_bg, st_text, st_label) = match s.status.as_str() {
                STATUS_ACTIVE => (
                    "bg-[#16A34A]",
                    "bg-[#F0FDF4]",
                    "text-[#16A34A]",
                    if vi { "Hoạt động" } else { "Active" },
                ),
                STATUS_NEEDS_HUMAN => (
                    "bg-[#DC2626]",
                    "bg-[#FEF2F2]",
                    "text-[#DC2626]",
                    if vi { "Cần cập nhật token" } else { "Needs token refresh" },
                ),
                _ => (
                    "bg-[#B45309]",
                    "bg-[#FFFBEB]",
                    "text-[#B45309]",
                    if vi { "Chờ kết nối" } else { "Pending token" },
                ),
            };

            let sync_btn_label = if vi { "Đồng bộ ngay" } else { "Sync now" };
            let token_section_title = if vi { "Kết nối tài khoản EduOne" } else { "Connect EduOne account" };
            let token_connected_text = match s.token_fingerprint.as_deref() {
                Some(fp) if !fp.is_empty() => {
                    let short_fp = escape_html(&fp[..fp.len().min(12)]);
                    if vi {
                        format!(r#"Đã kết nối · token mã hóa <span class="font-mono">{short_fp}</span>"#)
                    } else {
                        format!(r#"Connected · encrypted token <span class="font-mono">{short_fp}</span>"#)
                    }
                }
                _ => {
                    if vi {
                        "Chưa kết nối tài khoản EduOne".to_string()
                    } else {
                        "Not connected to EduOne yet".to_string()
                    }
                }
            };
            let tab_creds_lbl = if vi { "Email & Mật khẩu" } else { "Email & Password" };
            let tab_bm_lbl = "Bookmarklet (1-click)";
            let tab_tok_lbl = "Token / .auth.json";
            let lbl_email = if vi { "Email sinh viên EduOne" } else { "EduOne student email" };
            let lbl_pass = if vi { "Mật khẩu EduOne" } else { "EduOne password" };
            let btn_connect_creds = if vi { "Đăng nhập & đồng bộ" } else { "Sign in & sync" };
            let creds_trust = if vi {
                "Mật khẩu gửi một lần tới EduOne để lấy token phiên, không bao giờ lưu trên máy chủ."
            } else {
                "Password is sent once to EduOne to exchange for session tokens and is never stored."
            };
            let bm_drag_lbl = if vi {
                "Đồng bộ EduOne → Phenikaa Calendar"
            } else {
                "Sync EduOne → Phenikaa Calendar"
            };
            let bm_steps = if vi {
                r#"<ol class="list-decimal space-y-1 pl-4 text-xs leading-5 text-secondary">
  <li>Kéo nút xanh bên dưới lên thanh dấu trang (Bookmarks bar) của trình duyệt.</li>
  <li>Mở <a href="https://student.eduone.edu.vn" target="_blank" rel="noopener noreferrer" class="text-primary-hover underline">student.eduone.edu.vn</a> và đăng nhập bình thường (Google hoặc mật khẩu).</li>
  <li>Bấm dấu trang vừa kéo — trang sẽ tự quay lại đây và bắt đầu đồng bộ.</li>
</ol>"#
            } else {
                r#"<ol class="list-decimal space-y-1 pl-4 text-xs leading-5 text-secondary">
  <li>Drag the blue button below onto your browser's Bookmarks bar.</li>
  <li>Open <a href="https://student.eduone.edu.vn" target="_blank" rel="noopener noreferrer" class="text-primary-hover underline">student.eduone.edu.vn</a> and sign in normally (Google Sign-In or password).</li>
  <li>Click the bookmark — it returns here automatically and starts syncing.</li>
</ol>"#
            };
            let btn_save_token = if vi { "Cập nhật token" } else { "Save token" };
            let range_title = if vi { "Khoảng thời gian lịch" } else { "Calendar date range" };
            let btn_save_range = if vi { "Lưu cài đặt" } else { "Save settings" };
            let btn_reset_rolling = if vi {
                "Dùng tự động 5 tháng tới"
            } else {
                "Use auto-rolling (5 months)"
            };
            let is_rolling = s.range_start.is_none() && s.range_end.is_none();
            let range_mode_note = if is_rolling {
                if vi {
                    format!("Đang tự động trượt 5 tháng tới ({def_start_s} → {def_end_s}). Mỗi ngày tự dịch +1 ngày và giữ nguyên lịch đã qua.")
                } else {
                    format!("Auto-rolling 5 months forward ({def_start_s} → {def_end_s}). Advances daily without deleting past events.")
                }
            } else if vi {
                "Đang dùng khoảng ngày cố định. Các sự kiện trước ngày bắt đầu vẫn được giữ nguyên.".to_string()
            } else {
                "Using a custom fixed range. Past events before the start date are preserved.".to_string()
            };
            let reset_rolling_btn = if is_rolling {
                String::new()
            } else {
                format!(
                    r#"<button type="submit" name="reset_rolling" value="1" formnovalidate class="btn-quiet">{btn_reset_rolling}</button>"#
                )
            };
            let notify_checked = if s.notify_on_sync_error { "checked" } else { "" };
            let exports_title = if vi { "Tệp đã xuất" } else { "Generated exports" };
            let no_exports_note = if vi {
                "Chưa có tệp xuất nào. Đăng nhập cổng EduOne và nhấn Đồng bộ ngay."
            } else {
                "No exported files yet. Sign in via EduOne Portal and click Sync now."
            };

            let r_start = escape_html(s.range_start.as_deref().unwrap_or(&def_start_s));
            let r_end = escape_html(s.range_end.as_deref().unwrap_or(&def_end_s));
            let _ = default_sync_hours;

            let error_banner = match s.last_sync_error.as_deref() {
                Some(err) if !err.trim().is_empty() => format!(
                    r#"<div class="rounded-lg bg-[#FEF2F2] px-4 py-3 text-[13px] text-[#DC2626]">{err_esc}</div>"#,
                    err_esc = escape_html(err)
                ),
                _ => String::new(),
            };

            let exports_markup = if v.has_ics || v.has_xlsx || v.has_json {
                let mut links = String::new();
                if v.has_ics {
                    links.push_str(&format!(r#"<a href="/exports/{sid}/calendar.ics" class="btn-quiet font-mono text-xs">.ics</a>"#));
                }
                if v.has_xlsx {
                    links.push_str(&format!(r#"<a href="/exports/{sid}/calendar.xlsx" class="btn-quiet font-mono text-xs">.xlsx</a>"#));
                }
                if v.has_json {
                    links.push_str(&format!(r#"<a href="/exports/{sid}/calendar.json" class="btn-quiet font-mono text-xs">.json</a>"#));
                }
                format!(r#"<div class="flex flex-wrap items-center gap-2">{links}</div>"#)
            } else {
                format!(r#"<p class="text-[13px] text-muted-foreground">{no_exports_note}</p>"#)
            };

            let google_trust = if vi {
                "Chỉ đồng bộ một chiều vào lịch riêng Phenikaa Learning Calendar, không chạm vào lịch chính."
            } else {
                "One-way sync into a dedicated Phenikaa Learning Calendar only — your primary calendar is never modified."
            };
            let google_markup = if let Some(gc) = &v.google {
                let connected_at = short_ts(Some(&gc.connected_at));
                let g_ok = if vi { "Đã kết nối Google Calendar" } else { "Google Calendar connected" };
                let g_disc = if vi { "Ngắt kết nối" } else { "Disconnect" };
                format!(
                    r#"<div class="flex flex-wrap items-center justify-between gap-3">
  <span class="inline-flex items-center gap-2 text-[13px] font-medium text-[#16A34A]">
    <span class="h-2 w-2 rounded-full bg-[#16A34A]"></span>
    <span>{g_ok}</span>
  </span>
  <div class="flex items-center gap-3">
    <span class="font-mono text-xs text-muted-foreground tabular-nums">{connected_at}</span>
    <button type="button" class="rounded-lg border border-[#DC2626]/25 px-3 py-1.5 text-xs font-medium text-[#DC2626] hover:bg-[#FEF2F2] transition-colors duration-150 js-google-disconnect" data-session-id="{sid}">{g_disc}</button>
  </div>
</div>"#
                )
            } else if google_oauth_configured {
                let g_btn = if vi { "Kết nối Google Calendar" } else { "Connect Google Calendar" };
                format!(
                    r#"<button type="button" class="btn-quiet js-google-connect" data-session-id="{sid}">{g_btn}</button>"#
                )
            } else {
                let g_unconf = if vi {
                    "Google OAuth chưa được cấu hình trên máy chủ này."
                } else {
                    "Google OAuth is not configured on this server."
                };
                format!(r#"<p class="text-[13px] text-muted-foreground">{g_unconf}</p>"#)
            };

            let runs_title = if vi { "Lịch sử đồng bộ gần đây" } else { "Recent sync runs" };
            let mut runs_rows = String::new();
            if v.runs.is_empty() {
                let no_runs = if vi { "Chưa có lượt đồng bộ nào." } else { "No sync runs recorded yet." };
                runs_rows.push_str(&format!(
                    r#"<tr><td colspan="4" class="px-4 py-4 text-[13px] text-muted-foreground">{no_runs}</td></tr>"#
                ));
            } else {
                for r in v.runs.iter().take(5) {
                    let started = escape_html(&short_ts(Some(&r.started_at)));
                    let ev_count = r
                        .events
                        .map(|n| n.to_string())
                        .unwrap_or_else(|| "—".to_string());
                    let detail = escape_html(r.detail.as_deref().unwrap_or("—"));
                    let (rdot, rcol, rlbl) = if r.ok != 0 {
                        ("bg-[#16A34A]", "text-[#16A34A]", if vi { "Thành công" } else { "Success" })
                    } else {
                        ("bg-[#DC2626]", "text-[#DC2626]", if vi { "Lỗi" } else { "Failed" })
                    };
                    runs_rows.push_str(&format!(
                        r#"<tr class="border-t">
  <td class="px-4 py-2.5 font-mono text-xs text-secondary tabular-nums whitespace-nowrap">{started}</td>
  <td class="px-4 py-2.5 whitespace-nowrap"><span class="inline-flex items-center gap-1.5 text-xs font-medium {rcol}"><span class="h-1.5 w-1.5 rounded-full {rdot}"></span>{rlbl}</span></td>
  <td class="px-4 py-2.5 text-right font-mono text-xs text-foreground tabular-nums">{ev_count}</td>
  <td class="px-4 py-2.5 text-xs text-muted-foreground truncate max-w-[260px]">{detail}</td>
</tr>"#
                    ));
                }
            }

            let th_time = if vi { "Thời điểm" } else { "Started" };
            let th_status = if vi { "Trạng thái" } else { "Status" };
            let th_events = if vi { "Sự kiện" } else { "Events" };
            let th_detail = if vi { "Chi tiết" } else { "Detail" };

            let delete_btn_label = if vi { "Xóa phiên" } else { "Delete session" };
            let upload_json_label = if vi { "Hoặc nạp từ file .auth.json" } else { "Or load from .auth.json" };
            let portal_signin_label = if s.status == STATUS_ACTIVE {
                if vi { "Kết nối lại EduOne" } else { "Reconnect EduOne" }
            } else if vi {
                "Đăng nhập cổng EduOne"
            } else {
                "Sign in to EduOne"
            };

            sessions_html.push_str(&format!(
                r#"<article class="rounded-2xl bg-card p-6 hairline-border space-y-6">
  <div class="flex flex-wrap items-center justify-between gap-4 border-b pb-5">
    <div class="space-y-1">
      <div class="flex flex-wrap items-center gap-2.5">
        <h2 class="text-xl font-medium text-foreground">{label}</h2>
        <span class="inline-flex items-center gap-1.5 rounded-md px-2.5 py-1 text-xs font-medium {st_bg} {st_text}">
          <span class="h-1.5 w-1.5 rounded-full {st_dot}"></span>
          <span>{st_label}</span>
        </span>
      </div>
      <p class="font-mono text-xs text-muted-foreground">ID: {sid} · {schedule_note}</p>
    </div>
    <div class="flex flex-wrap items-center gap-2">
      <a href="/sessions/{sid}/login" class="btn-primary">{portal_signin_label}</a>
      <button type="button" class="btn-quiet h-11 js-sync-btn" data-session-id="{sid}">{sync_btn_label}</button>
      <button type="button" class="inline-flex h-11 items-center justify-center rounded-lg border border-[#DC2626]/25 bg-card px-4 text-sm font-medium text-[#DC2626] hover:bg-[#FEF2F2] transition-colors duration-150 js-delete-session" data-session-id="{sid}">{delete_btn_label}</button>
    </div>
  </div>

  {error_banner}
  <div class="hidden rounded-lg px-3.5 py-2.5 text-[13px] js-session-feedback" data-session-id="{sid}" role="status" aria-live="polite"></div>

  <div class="grid gap-6 lg:grid-cols-2">
    <!-- Left: EduOne token & Range settings -->
    <div class="space-y-6">
      <div class="rounded-xl bg-background p-5 hairline-border space-y-4 js-connect-box" data-session-id="{sid}">
        <div class="space-y-1">
          <h3 class="text-[15px] font-medium text-foreground">{token_section_title}</h3>
          <p class="text-xs text-muted-foreground">{token_connected_text}</p>
        </div>

        <div class="grid grid-cols-3 gap-1 rounded-[10px] bg-muted p-1" role="tablist">
          <button type="button" role="tab" aria-selected="true" data-tab="creds" class="seg-tab js-connect-tab text-xs">{tab_creds_lbl}</button>
          <button type="button" role="tab" aria-selected="false" data-tab="bookmarklet" class="seg-tab js-connect-tab text-xs">{tab_bm_lbl}</button>
          <button type="button" role="tab" aria-selected="false" data-tab="token" class="seg-tab js-connect-tab text-xs">{tab_tok_lbl}</button>
        </div>

        <!-- Tab 1: Direct EduOne Email + Password -->
        <form class="space-y-3 js-creds-form" data-pane="creds" data-session-id="{sid}">
          <label class="block space-y-1">
            <span class="block text-xs font-medium text-secondary">{lbl_email}</span>
            <input type="email" name="email" autocomplete="username" placeholder="22010xxx@st.phenikaa-uni.edu.vn" required class="field-input bg-card text-sm">
          </label>
          <label class="block space-y-1">
            <span class="block text-xs font-medium text-secondary">{lbl_pass}</span>
            <input type="password" name="password" autocomplete="current-password" placeholder="••••••••••••" required class="field-input bg-card text-sm">
          </label>
          <button type="submit" class="btn-primary w-full">{btn_connect_creds}</button>
          <p class="text-[11px] leading-4 text-muted-foreground">{creds_trust}</p>
        </form>

        <!-- Tab 2: 1-click Bookmarklet (works with Google Sign-In) -->
        <div class="hidden space-y-3" data-pane="bookmarklet">
          {bm_steps}
          <a href="javascript:void(0)" draggable="true" class="btn-primary w-full cursor-grab active:cursor-grabbing js-bookmarklet-link" data-session-id="{sid}">{bm_drag_lbl}</a>
        </div>

        <!-- Tab 3: Manual Token / .auth.json -->
        <form class="hidden space-y-3 js-token-form" data-pane="token" data-session-id="{sid}">
          <label class="flex cursor-pointer items-center justify-between gap-2 rounded-lg border border-dashed border-foreground/15 bg-card px-3 py-2 text-xs text-secondary hover:border-primary/40 transition-colors duration-150">
            <span>{upload_json_label}</span>
            <span class="font-mono text-[11px] text-muted-foreground js-auth-file-name">.auth.json</span>
            <input type="file" accept=".json,application/json" class="sr-only js-auth-file">
          </label>
          <input type="password" name="accessToken" placeholder="Access Token (eyJhbGciOi...)" required class="field-input bg-card font-mono text-xs">
          <input type="password" name="refreshToken" placeholder="Refresh Token (optional)" class="field-input bg-card font-mono text-xs">
          <button type="submit" class="btn-quiet">{btn_save_token}</button>
        </form>
      </div>

      <div class="rounded-xl bg-background p-5 hairline-border space-y-4">
        <div class="flex flex-wrap items-center justify-between gap-2">
          <h3 class="text-[15px] font-medium text-foreground">{range_title}</h3>
          <span class="font-mono text-[11px] text-muted-foreground">{schedule_note}</span>
        </div>
        <p class="text-xs leading-5 text-muted-foreground">{range_mode_note}</p>
        <form method="post" action="/dashboard/sessions/{sid}/settings" class="grid gap-3 sm:grid-cols-2 items-end">
          <label class="block space-y-1">
            <span class="block text-xs font-medium text-secondary">{lbl_from}</span>
            <input type="date" name="range_start" value="{r_start}" required class="field-input bg-card font-mono text-xs tabular-nums">
          </label>
          <label class="block space-y-1">
            <span class="block text-xs font-medium text-secondary">{lbl_to}</span>
            <input type="date" name="range_end" value="{r_end}" required class="field-input bg-card font-mono text-xs tabular-nums">
          </label>
          <div class="sm:col-span-2 rounded-lg bg-card px-3.5 py-3 hairline-border">
            <input type="hidden" name="notify_on_sync_error_submitted" value="1">
            <label class="flex items-start gap-2.5 cursor-pointer">
              <input type="checkbox" name="notify_on_sync_error" value="1" {notify_checked} class="mt-0.5 h-4 w-4 rounded accent-primary">
              <span class="space-y-0.5">
                <span class="block text-xs font-medium text-foreground">{lbl_notify_err}</span>
                <span class="block text-[11px] leading-4 text-muted-foreground">{desc_notify_err}</span>
              </span>
            </label>
          </div>
          <div class="flex flex-wrap gap-2 sm:col-span-2">
            <button type="submit" class="btn-quiet">{btn_save_range}</button>
            {reset_rolling_btn}
          </div>
        </form>
      </div>
    </div>

    <!-- Right: Exports & Google Calendar -->
    <div class="space-y-6">
      <div class="rounded-xl bg-background p-5 hairline-border space-y-3">
        <h3 class="text-[15px] font-medium text-foreground">{exports_title}</h3>
        {exports_markup}
      </div>

      <div class="rounded-xl bg-background p-5 hairline-border space-y-3">
        <h3 class="text-[15px] font-medium text-foreground">Google Calendar</h3>
        {google_markup}
        <p class="text-xs leading-5 text-muted-foreground">{google_trust}</p>
      </div>
    </div>
  </div>

  <!-- Sync Runs Table -->
  <div class="space-y-2.5">
    <h3 class="text-[15px] font-medium text-foreground">{runs_title}</h3>
    <div class="overflow-x-auto rounded-xl hairline-border">
      <table class="w-full text-left border-collapse">
        <thead class="bg-background text-xs font-medium text-muted-foreground">
          <tr>
            <th class="px-4 py-2.5 font-medium">{th_time}</th>
            <th class="px-4 py-2.5 font-medium">{th_status}</th>
            <th class="px-4 py-2.5 text-right font-medium">{th_events}</th>
            <th class="px-4 py-2.5 font-medium">{th_detail}</th>
          </tr>
        </thead>
        <tbody class="bg-card">{runs_rows}</tbody>
      </table>
    </div>
  </div>
</article>"#
            ));
        }
    }

    let msg_sync_queued = if vi { "Đã yêu cầu đồng bộ lịch. Tải lại trang sau vài giây để xem kết quả." } else { "Sync requested. Refresh in a few seconds to view updated runs." };
    let msg_token_saved = if vi { "Đã lưu token mã hóa và kích hoạt đồng bộ." } else { "Encrypted token saved and sync requested." };
    let msg_err_generic = if vi { "Yêu cầu thất bại. Vui lòng thử lại." } else { "Request failed. Try again." };

    let main_html = format!(
        r#"<div class="container-shell py-10 sm:py-14 space-y-8">
  <div class="space-y-2">
    <h1 class="text-3xl font-medium tracking-[-0.02em] text-foreground sm:text-4xl">{title}</h1>
    <p class="text-[15px] text-secondary">{subtitle}</p>
  </div>

  <!-- Compact Metrics Row (numbers only, tabular-nums) -->
  <section class="grid grid-cols-2 gap-4 lg:grid-cols-4" aria-label="Workspace metrics">
    <div class="rounded-xl bg-card p-5 hairline-border space-y-1">
      <p class="text-xs text-muted-foreground">{m_sessions}</p>
      <p class="font-mono text-2xl font-medium text-foreground tabular-nums">{total_sessions}</p>
    </div>
    <div class="rounded-xl bg-card p-5 hairline-border space-y-1">
      <p class="text-xs text-muted-foreground">{m_active}</p>
      <p class="font-mono text-2xl font-medium text-foreground tabular-nums">{active_sessions}</p>
    </div>
    <div class="rounded-xl bg-card p-5 hairline-border space-y-1">
      <p class="text-xs text-muted-foreground">{m_google}</p>
      <p class="font-mono text-2xl font-medium text-foreground tabular-nums">{google_connected}</p>
    </div>
    <div class="rounded-xl bg-card p-5 hairline-border space-y-1">
      <p class="text-xs text-muted-foreground">{m_last}</p>
      <p class="font-mono text-base font-medium text-foreground tabular-nums pt-1">{last_sync}</p>
    </div>
  </section>

  <div class="space-y-6">
    {sessions_html}
  </div>
</div>

<script>
(() => {{
  const MSG_SYNC = {msg_sync_js};
  const MSG_TOKEN = {msg_token_js};
  const MSG_ERR = {msg_err_js};

  const showMsg = (sid, kind, text) => {{
    const box = document.querySelector(`.js-session-feedback[data-session-id="${{sid}}"]`);
    if (!box) return;
    box.classList.remove('hidden', 'bg-[#FEF2F2]', 'text-[#DC2626]', 'bg-[#F0FDF4]', 'text-[#16A34A]');
    box.classList.add(kind === 'error' ? 'bg-[#FEF2F2]' : 'bg-[#F0FDF4]', kind === 'error' ? 'text-[#DC2626]' : 'text-[#16A34A]');
    box.textContent = text;
  }};

  document.querySelectorAll('.js-sync-btn').forEach((btn) => {{
    btn.addEventListener('click', async () => {{
      const sid = btn.dataset.sessionId;
      btn.disabled = true;
      try {{
        const res = await fetch(`/api/v1/sessions/${{encodeURIComponent(sid)}}/sync`, {{ method: 'POST' }});
        if (res.ok) showMsg(sid, 'ok', MSG_SYNC);
        else showMsg(sid, 'error', MSG_ERR);
      }} catch (_) {{
        showMsg(sid, 'error', MSG_ERR);
      }} finally {{
        btn.disabled = false;
      }}
    }});
  }});

  // Connect method tabs per session card
  document.querySelectorAll('.js-connect-box').forEach((box) => {{
    const tabs = box.querySelectorAll('.js-connect-tab');
    const panes = box.querySelectorAll('[data-pane]');
    tabs.forEach((tab) => {{
      tab.addEventListener('click', () => {{
        const target = tab.dataset.tab;
        tabs.forEach((t) => t.setAttribute('aria-selected', String(t.dataset.tab === target)));
        panes.forEach((p) => p.classList.toggle('hidden', p.dataset.pane !== target));
      }});
    }});
  }});

  // Build 1-click Bookmarklet href dynamically using current origin
  document.querySelectorAll('.js-bookmarklet-link').forEach((link) => {{
    const sid = link.dataset.sessionId;
    const origin = window.location.origin;
    const code = `(() => {{` +
      `if (!location.hostname.includes('eduone.edu.vn')) {{ alert('Open student.eduone.edu.vn and sign in first, then click this bookmark.'); return; }}` +
      `const c = (k) => {{ const m = document.cookie.match(new RegExp('(?:^|; )' + k + '=([^;]*)')); return m ? decodeURIComponent(m[1]) : ''; }};` +
      `const a = sessionStorage.getItem('active_access_token') || c('active_student_access_token') || c('access_token') || '';` +
      `const r = sessionStorage.getItem('active_refresh_token') || c('active_student_refresh_token') || c('refresh_token') || '';` +
      `if (!a) {{ alert('Sign in to EduOne first, then click this bookmark again.'); return; }}` +
      `const payload = btoa(unescape(encodeURIComponent(JSON.stringify({{ sid: ${{JSON.stringify(sid)}}, accessToken: a, refreshToken: r || undefined }}))));` +
      `location.href = ${{JSON.stringify(origin)}} + '/dashboard#eduone-connect=' + encodeURIComponent(payload);` +
      `}})();`;
    link.setAttribute('href', 'javascript:' + code);
    link.addEventListener('click', (e) => {{
      e.preventDefault();
      showMsg(sid, 'ok', 'Drag this button to your browser Bookmarks bar, then click it while signed in on student.eduone.edu.vn.');
    }});
  }});

  // Handle incoming #eduone-connect=<base64> from bookmarklet
  if (window.location.hash.startsWith('#eduone-connect=')) {{
    const raw = window.location.hash.slice('#eduone-connect='.length);
    window.history.replaceState(null, '', '/dashboard');
    try {{
      const decoded = JSON.parse(decodeURIComponent(escape(atob(decodeURIComponent(raw)))));
      if (decoded && decoded.sid && decoded.accessToken) {{
        fetch(`/api/v1/sessions/${{encodeURIComponent(decoded.sid)}}/credentials`, {{
          method: 'POST',
          headers: {{ 'Content-Type': 'application/json' }},
          body: JSON.stringify({{ accessToken: decoded.accessToken, refreshToken: decoded.refreshToken }}),
        }}).then(async (res) => {{
          if (res.ok) {{
            showMsg(decoded.sid, 'ok', MSG_TOKEN);
            setTimeout(() => window.location.reload(), 900);
          }} else {{
            const d = await res.json().catch(() => null);
            showMsg(decoded.sid, 'error', d?.error?.message || MSG_ERR);
          }}
        }}).catch(() => showMsg(decoded.sid, 'error', MSG_ERR));
      }}
    }} catch (_) {{}}
  }}

  // Direct Email + Password form (exchanged once with EduOne, never stored)
  document.querySelectorAll('.js-creds-form').forEach((form) => {{
    form.addEventListener('submit', async (e) => {{
      e.preventDefault();
      const sid = form.dataset.sessionId;
      const email = form.querySelector('[name="email"]').value.trim();
      const password = form.querySelector('[name="password"]').value;
      if (!email || !password) return;
      const btn = form.querySelector('button[type="submit"]');
      if (btn) btn.disabled = true;
      try {{
        const res = await fetch(`/api/v1/sessions/${{encodeURIComponent(sid)}}/credentials`, {{
          method: 'POST',
          headers: {{ 'Content-Type': 'application/json' }},
          body: JSON.stringify({{ email, password }}),
        }});
        if (res.ok) {{
          showMsg(sid, 'ok', MSG_TOKEN);
          setTimeout(() => window.location.reload(), 900);
        }} else {{
          const data = await res.json().catch(() => null);
          showMsg(sid, 'error', data?.error?.message || MSG_ERR);
        }}
      }} catch (_) {{
        showMsg(sid, 'error', MSG_ERR);
      }} finally {{
        if (btn) btn.disabled = false;
      }}
    }});
  }});

  document.querySelectorAll('.js-token-form').forEach((form) => {{
    const fileInput = form.querySelector('.js-auth-file');
    const fileName = form.querySelector('.js-auth-file-name');
    if (fileInput) {{
      fileInput.addEventListener('change', async () => {{
        const file = fileInput.files[0];
        if (!file) return;
        if (fileName) fileName.textContent = file.name;
        try {{
          const parsed = JSON.parse(await file.text());
          const acc = (parsed.access_token || parsed.accessToken || '').trim();
          const ref = (parsed.refresh_token || parsed.refreshToken || '').trim();
          if (acc) form.querySelector('[name="accessToken"]').value = acc;
          if (ref) form.querySelector('[name="refreshToken"]').value = ref;
        }} catch (_) {{
          showMsg(form.dataset.sessionId, 'error', MSG_ERR);
        }}
      }});
    }}

    form.addEventListener('submit', async (e) => {{
      e.preventDefault();
      const sid = form.dataset.sessionId;
      const accessToken = form.querySelector('[name="accessToken"]').value.trim();
      const refreshToken = form.querySelector('[name="refreshToken"]').value.trim();
      if (!accessToken) return;
      const body = {{ accessToken }};
      if (refreshToken) body.refreshToken = refreshToken;
      try {{
        const res = await fetch(`/api/v1/sessions/${{encodeURIComponent(sid)}}/credentials`, {{
          method: 'POST',
          headers: {{ 'Content-Type': 'application/json' }},
          body: JSON.stringify(body),
        }});
        if (res.ok) {{
          showMsg(sid, 'ok', MSG_TOKEN);
          setTimeout(() => window.location.reload(), 900);
        }} else {{
          const data = await res.json().catch(() => null);
          showMsg(sid, 'error', data?.error?.message || MSG_ERR);
        }}
      }} catch (_) {{
        showMsg(sid, 'error', MSG_ERR);
      }}
    }});
  }});

  document.querySelectorAll('.js-delete-session').forEach((btn) => {{
    btn.addEventListener('click', async () => {{
      const sid = btn.dataset.sessionId;
      if (!window.confirm('Delete this session and its exported files?')) return;
      btn.disabled = true;
      try {{
        const res = await fetch(`/api/v1/sessions/${{encodeURIComponent(sid)}}`, {{ method: 'DELETE' }});
        if (res.ok) window.location.reload();
        else showMsg(sid, 'error', MSG_ERR);
      }} catch (_) {{
        showMsg(sid, 'error', MSG_ERR);
      }} finally {{
        btn.disabled = false;
      }}
    }});
  }});

  document.querySelectorAll('.js-google-disconnect').forEach((btn) => {{
    btn.addEventListener('click', async () => {{
      const sid = btn.dataset.sessionId;
      btn.disabled = true;
      try {{
        const res = await fetch('/api/v1/google/disconnect', {{
          method: 'POST',
          headers: {{ 'Content-Type': 'application/json' }},
          body: JSON.stringify({{ session_id: sid }}),
        }});
        if (res.ok) window.location.reload();
        else showMsg(sid, 'error', MSG_ERR);
      }} catch (_) {{
        showMsg(sid, 'error', MSG_ERR);
      }} finally {{
        btn.disabled = false;
      }}
    }});
  }});

  document.querySelectorAll('.js-google-connect').forEach((btn) => {{
    btn.addEventListener('click', async () => {{
      const sid = btn.dataset.sessionId;
      try {{
        const res = await fetch(`/api/v1/google/auth_url?session_id=${{encodeURIComponent(sid)}}`);
        const data = await res.json();
        if (res.ok && data?.data?.url) {{
          window.location.href = data.data.url;
        }} else {{
          showMsg(sid, 'error', data?.error?.message || MSG_ERR);
        }}
      }} catch (_) {{
        showMsg(sid, 'error', MSG_ERR);
      }}
    }});
  }});
}})();
</script>"#,
        msg_sync_js = serde_json::to_string(msg_sync_queued).unwrap(),
        msg_token_js = serde_json::to_string(msg_token_saved).unwrap(),
        msg_err_js = serde_json::to_string(msg_err_generic).unwrap(),
    );

    render_layout(title, "dashboard", lang, "/dashboard", is_authenticated, &main_html)
}

pub fn render_developers_page(
    lang: Lang,
    tokens: &[ApiToken],
    sample_session_id: Option<&str>,
    is_authenticated: bool,
) -> String {
    let vi = lang.is_vi();
    let title = if vi { "Cổng nhà phát triển" } else { "Developer Portal" };
    let subtitle = if vi {
        "Tạo khóa API cá nhân và thử nghiệm trực tiếp các endpoint của Phenikaa Calendar API v1"
    } else {
        "Create personal API tokens and test Phenikaa Calendar API v1 endpoints live"
    };

    let tok_section_title = if vi { "Quản lý API Token" } else { "API Token Management" };
    let tok_create_title = if vi { "Tạo Token mới" } else { "Create New Token" };
    let tok_name_lbl = if vi { "Tên gợi nhớ" } else { "Token name" };
    let tok_name_ph = if vi { "VD: CLI Sync, iOS Shortcut, Script tự động" } else { "e.g. CLI Sync, iOS Shortcut, Automation" };
    let tok_scopes_lbl = if vi { "Phân quyền (Scopes)" } else { "Permissions (Scopes)" };
    let tok_create_btn = if vi { "Tạo Token" } else { "Generate token" };
    let tok_empty = if vi {
        "Chưa có API token nào. Tạo token đầu tiên ở bên dưới."
    } else {
        "No API tokens yet. Create your first token below."
    };
    let tok_banner_title = if vi { "Đã tạo API Token" } else { "API Token Created" };
    let tok_banner_warn = if vi {
        "Sao chép và lưu khóa này ngay bây giờ. Bạn sẽ không thể xem lại sau khi đóng trang."
    } else {
        "Copy and save this secret now. You will not be able to view it again after leaving this page."
    };
    let tok_copy_btn = if vi { "Sao chép" } else { "Copy" };
    let tok_use_btn = if vi { "Dùng trong Console" } else { "Use in console" };
    let tok_revoke_btn = if vi { "Thu hồi" } else { "Revoke" };
    let tok_active_lbl = if vi { "Hoạt động" } else { "Active" };
    let tok_revoked_lbl = if vi { "Đã thu hồi" } else { "Revoked" };

    let mut token_rows_html = String::new();
    for t in tokens {
        let tid = escape_html(&t.id);
        let tname = escape_html(if t.name.is_empty() { "Unnamed token" } else { &t.name });
        let tprefix = escape_html(&t.token_prefix);
        let created = escape_html(&short_ts(Some(&t.created_at)));
        let used = escape_html(&short_ts(t.last_used_at.as_deref()));
        let is_revoked = t.revoked_at.is_some();

        let (dot_cls, bg_cls, txt_cls, st_lbl) = if is_revoked {
            ("bg-[#6B7487]", "bg-muted", "text-muted-foreground", tok_revoked_lbl)
        } else {
            ("bg-[#16A34A]", "bg-[#F0FDF4]", "text-[#16A34A]", tok_active_lbl)
        };

        let mut scope_chips = String::new();
        for sc in t.scopes.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            scope_chips.push_str(&format!(
                r#"<span class="mono-tag text-[11px]">{}</span>"#,
                escape_html(sc)
            ));
        }

        let revoke_markup = if is_revoked {
            String::new()
        } else {
            format!(
                r#"<button type="button" class="rounded-lg border border-[#DC2626]/25 px-3 py-1.5 text-xs font-medium text-[#DC2626] hover:bg-[#FEF2F2] transition-colors duration-150 js-revoke-token" data-token-id="{tid}">{tok_revoke_btn}</button>"#
            )
        };

        token_rows_html.push_str(&format!(
            r#"<div class="flex flex-wrap items-start justify-between gap-4 px-5 py-4" data-token-row="{tid}">
  <div class="min-w-0 flex-1 space-y-1.5">
    <div class="flex flex-wrap items-center gap-2">
      <span class="text-sm font-medium text-foreground">{tname}</span>
      <span class="inline-flex items-center gap-1.5 rounded-md px-2 py-0.5 text-[11px] font-medium {bg_cls} {txt_cls}">
        <span class="h-1.5 w-1.5 rounded-full {dot_cls}"></span>
        <span>{st_lbl}</span>
      </span>
    </div>
    <p class="font-mono text-xs text-muted-foreground tabular-nums">{tprefix}... · {created} · last used: {used}</p>
    <div class="flex flex-wrap items-center gap-1.5 pt-0.5">{scope_chips}</div>
  </div>
  <div>{revoke_markup}</div>
</div>"#
        ));
    }

    let scope_defs = [
        ("me:read", true, if vi { "Hồ sơ token" } else { "Token profile" }),
        ("sessions:read", true, if vi { "Xem phiên" } else { "Read sessions" }),
        ("sessions:write", false, if vi { "Tạo/sửa/xóa phiên" } else { "Modify sessions" }),
        ("events:read", true, if vi { "Đọc lịch & tệp xuất" } else { "Events & exports" }),
        ("sync:write", true, if vi { "Kích hoạt đồng bộ" } else { "Trigger sync" }),
        ("tokens:read", false, if vi { "Xem danh sách token" } else { "List tokens" }),
        ("tokens:write", false, if vi { "Tạo & thu hồi token" } else { "Manage tokens" }),
    ];
    let mut scope_boxes = String::new();
    for (val, checked, desc) in scope_defs {
        let chk = if checked { " checked" } else { "" };
        scope_boxes.push_str(&format!(
            r#"<label class="flex items-center gap-2 rounded-lg bg-background px-3 py-2 text-xs hairline-border cursor-pointer hover:bg-muted/60 transition-colors duration-150">
  <input type="checkbox" name="scope" value="{val}"{chk} class="h-4 w-4 rounded border-foreground/20 text-primary">
  <span class="font-mono font-medium text-foreground">{val}</span>
  <span class="text-muted-foreground">{desc}</span>
</label>"#
        ));
    }

    let ref_title = if vi { "Danh sách endpoint" } else { "Endpoints" };
    let console_title = if vi { "Chạy thử API trực tiếp" } else { "Live API Console" };
    let lbl_endpoint = "Endpoint";
    let lbl_bearer = if vi { "Bearer Token (tùy chọn)" } else { "Authorization Bearer Token (optional)" };
    let lbl_session = if vi { "Session ID (tham số {id})" } else { "Session ID ({id} path param)" };
    let lbl_body = if vi { "Nội dung JSON (Request body)" } else { "JSON Request Body" };
    let btn_send = if vi { "Gửi yêu cầu" } else { "Send request" };
    let btn_curl = if vi { "Sao chép cURL" } else { "Copy cURL" };
    let copied_label = if vi { "Đã sao chép" } else { "Copied" };
    let resp_title = if vi { "Phản hồi" } else { "Response" };
    let resp_empty = if vi {
        "Chọn một endpoint và nhấn Gửi yêu cầu để xem phản hồi thực tế."
    } else {
        "Select an endpoint and click Send request to inspect a live response."
    };

    let endpoints = [
        ("GET", "/api/v1/health", if vi { "Kiểm tra tình trạng máy chủ" } else { "Server health & portal info" }),
        ("GET", "/api/v1/status", if vi { "Trạng thái dịch vụ" } else { "Service status" }),
        ("GET", "/api/v1/me", if vi { "Hồ sơ API token hiện tại" } else { "Inspect Bearer token profile" }),
        ("GET", "/api/v1/tokens", if vi { "Danh sách API token" } else { "List API tokens" }),
        ("GET", "/api/v1/sessions", if vi { "Danh sách phiên đang hoạt động" } else { "List active sessions" }),
        ("POST", "/api/v1/sessions", if vi { "Tạo phiên đồng bộ mới" } else { "Create a sync session" }),
        ("GET", "/api/v1/sessions/{id}", if vi { "Chi tiết một phiên" } else { "Get session by ID" }),
        ("GET", "/api/v1/sessions/{id}/events", if vi { "Danh sách sự kiện đã xuất" } else { "Get exported session events" }),
        ("GET", "/api/v1/sessions/{id}/exports", if vi { "Danh sách tệp đã xuất" } else { "List session export files" }),
        ("POST", "/api/v1/sessions/{id}/sync", if vi { "Kích hoạt đồng bộ thủ công" } else { "Trigger manual sync" }),
        ("GET", "/api/v1/sessions/{id}/sync_runs", if vi { "Lịch sử các lượt đồng bộ" } else { "List sync runs for a session" }),
        ("POST", "/api/v1/export/one-shot", if vi { "Xuất lịch một lần trả về JSON" } else { "One-shot timetable export (JSON)" }),
    ];

    let mut rows_html = String::new();
    let mut options_html = String::new();
    for (idx, (method, path, desc)) in endpoints.iter().enumerate() {
        let badge_cls = if *method == "GET" {
            "bg-[#F0FDF4] text-[#16A34A]"
        } else {
            "bg-primary-tint text-primary-hover"
        };
        rows_html.push_str(&format!(
            r#"<button type="button" class="js-ep-pick flex w-full items-start gap-3 px-4 py-3 text-left transition-colors duration-150 hover:bg-background" data-idx="{idx}">
  <span class="w-12 shrink-0 rounded px-1.5 py-0.5 text-center font-mono text-[11px] font-medium {badge_cls}">{method}</span>
  <span class="min-w-0 flex-1 space-y-0.5">
    <span class="block truncate font-mono text-[13px] font-medium text-foreground">{path}</span>
    <span class="block text-xs text-muted-foreground">{desc}</span>
  </span>
</button>"#
        ));
        options_html.push_str(&format!(
            r#"<option value="{idx}">{method} {path}</option>"#
        ));
    }

    let sample_sid = escape_html(sample_session_id.unwrap_or("session-1"));
    let empty_tokens_block = if tokens.is_empty() {
        format!(r#"<p id="no-tokens-msg" class="px-5 py-5 text-[13px] text-muted-foreground">{tok_empty}</p>"#)
    } else {
        String::new()
    };

    let main_html = format!(
        r#"<div class="container-shell py-10 sm:py-14 space-y-8">
  <div class="flex flex-wrap items-end justify-between gap-4">
    <div class="space-y-2">
      <h1 class="text-3xl font-medium tracking-[-0.02em] text-foreground sm:text-4xl">{title}</h1>
      <p class="text-[15px] text-secondary">{subtitle}</p>
    </div>
    <span class="mono-tag">/api/v1</span>
  </div>

  <!-- One-time Secret Reveal Alert (stays in DOM without reload) -->
  <div id="new-token-alert" class="hidden rounded-2xl border border-[#16A34A]/25 bg-[#F0FDF4] p-5 space-y-3" role="status" aria-live="polite">
    <div class="flex items-start justify-between gap-4">
      <div class="space-y-1">
        <p class="text-sm font-medium text-[#16A34A]">{tok_banner_title}</p>
        <p class="text-xs text-secondary">{tok_banner_warn}</p>
      </div>
      <button type="button" id="close-token-alert" class="text-sm text-muted-foreground hover:text-foreground">&times;</button>
    </div>
    <div class="flex flex-wrap items-center gap-2">
      <input type="text" id="new-token-value" readonly class="field-input flex-1 bg-card font-mono text-xs min-w-[240px]">
      <button type="button" id="btn-copy-token" class="btn-primary h-11">{tok_copy_btn}</button>
      <button type="button" id="btn-use-token" class="btn-quiet h-11">{tok_use_btn}</button>
    </div>
  </div>

  <!-- Section: Personal API Token Manager -->
  <section class="rounded-2xl bg-card hairline-border overflow-hidden">
    <div class="border-b px-5 py-4">
      <h2 class="text-lg font-medium text-foreground">{tok_section_title}</h2>
    </div>
    <div id="tokens-list" class="divide-y">
      {token_rows_html}
      {empty_tokens_block}
    </div>
    <div class="border-t bg-background/50 p-5 sm:p-6 space-y-4">
      <h3 class="text-[15px] font-medium text-foreground">{tok_create_title}</h3>
      <form id="create-token-form" class="space-y-4">
        <label class="block max-w-md space-y-1.5">
          <span class="block text-[13px] font-medium text-foreground">{tok_name_lbl}</span>
          <input type="text" id="token-name" maxlength="100" required placeholder="{tok_name_ph}" class="field-input bg-card">
        </label>
        <div class="space-y-2">
          <span class="block text-[13px] font-medium text-foreground">{tok_scopes_lbl}</span>
          <div class="grid gap-2 sm:grid-cols-2 lg:grid-cols-3">
            {scope_boxes}
          </div>
        </div>
        <div id="token-form-error" class="hidden rounded-lg bg-[#FEF2F2] px-3.5 py-2 text-xs text-[#DC2626]"></div>
        <button type="submit" id="btn-create-token" class="btn-primary">{tok_create_btn}</button>
      </form>
    </div>
  </section>

  <!-- Section: Endpoints + Live API Console -->
  <div class="grid items-start gap-6 lg:grid-cols-[minmax(0,0.92fr)_minmax(0,1.08fr)]">
    <section class="overflow-hidden rounded-2xl bg-card hairline-border">
      <div class="border-b px-4 py-3.5">
        <h2 class="text-[15px] font-medium text-foreground">{ref_title}</h2>
      </div>
      <div class="divide-y">
        {rows_html}
      </div>
    </section>

    <section class="rounded-2xl bg-card p-6 hairline-border space-y-5">
      <h2 class="text-lg font-medium text-foreground">{console_title}</h2>

      <div class="space-y-4">
        <label class="block space-y-1.5">
          <span class="block text-[13px] font-medium text-foreground">{lbl_endpoint}</span>
          <select id="dev-endpoint" class="field-input font-mono text-[13px]">
            {options_html}
          </select>
        </label>

        <label class="block space-y-1.5">
          <span class="block text-[13px] font-medium text-foreground">{lbl_bearer}</span>
          <input type="text" id="dev-bearer" placeholder="phk_..." class="field-input font-mono text-xs">
        </label>

        <div id="dev-sid-wrap" class="hidden">
          <label class="block space-y-1.5">
            <span class="block text-[13px] font-medium text-foreground">{lbl_session}</span>
            <input type="text" id="dev-sid" value="{sample_sid}" class="field-input font-mono text-[13px]">
          </label>
        </div>

        <div id="dev-body-wrap" class="hidden">
          <label class="block space-y-1.5">
            <span class="block text-[13px] font-medium text-foreground">{lbl_body}</span>
            <textarea id="dev-body" rows="6" class="w-full rounded-lg bg-background p-3 font-mono text-xs text-foreground hairline-strong focus:bg-card focus:outline-none focus:ring-2 focus:ring-primary/25"></textarea>
          </label>
        </div>

        <div class="flex flex-wrap items-center gap-2.5">
          <button type="button" id="dev-send" class="btn-primary">{btn_send}</button>
          <button type="button" id="dev-curl" class="btn-quiet">{btn_curl}</button>
        </div>
      </div>

      <div class="space-y-2 border-t pt-5">
        <div class="flex items-center justify-between gap-2">
          <span class="text-[13px] font-medium text-foreground">{resp_title}</span>
          <div class="flex items-center gap-2">
            <span id="dev-status" class="hidden rounded px-2 py-0.5 font-mono text-xs font-medium tabular-nums"></span>
            <span id="dev-latency" class="hidden font-mono text-xs text-muted-foreground tabular-nums"></span>
          </div>
        </div>
        <pre id="dev-output" class="max-h-96 overflow-auto rounded-xl bg-background p-4 font-mono text-xs leading-5 text-secondary hairline-border">{resp_empty}</pre>
      </div>
    </section>
  </div>
</div>

<script>
(() => {{
  const ENDPOINTS = [
    {{ method: 'GET',  path: '/api/v1/health', hasId: false, body: '' }},
    {{ method: 'GET',  path: '/api/v1/status', hasId: false, body: '' }},
    {{ method: 'GET',  path: '/api/v1/me', hasId: false, body: '' }},
    {{ method: 'GET',  path: '/api/v1/tokens', hasId: false, body: '' }},
    {{ method: 'GET',  path: '/api/v1/sessions', hasId: false, body: '' }},
    {{ method: 'POST', path: '/api/v1/sessions', hasId: false, body: JSON.stringify({{ id: 'session-1', owner_id: 1, label: 'Semester 1', range_start: '2026-08-01', range_end: '2027-07-31', sync_interval_hours: 24 }}, null, 2) }},
    {{ method: 'GET',  path: '/api/v1/sessions/{{id}}', hasId: true, body: '' }},
    {{ method: 'GET',  path: '/api/v1/sessions/{{id}}/events', hasId: true, body: '' }},
    {{ method: 'GET',  path: '/api/v1/sessions/{{id}}/exports', hasId: true, body: '' }},
    {{ method: 'POST', path: '/api/v1/sessions/{{id}}/sync', hasId: true, body: '' }},
    {{ method: 'GET',  path: '/api/v1/sessions/{{id}}/sync_runs', hasId: true, body: '' }},
    {{ method: 'POST', path: '/api/v1/export/one-shot', hasId: false, body: JSON.stringify({{ start: '2026-08-01', end: '2027-07-31', accessToken: 'YOUR_EDUONE_ACCESS_TOKEN' }}, null, 2) }},
  ];

  const BTN_CURL = {btn_curl_js};
  const BTN_COPY = {tok_copy_js};
  const COPIED = {copied_js};
  const ACTIVE_LBL = {active_lbl_js};
  const REVOKE_LBL = {revoke_lbl_js};

  // ---- Token Manager ----
  const createForm = document.getElementById('create-token-form');
  const tokenAlert = document.getElementById('new-token-alert');
  const tokenValueEl = document.getElementById('new-token-value');
  const tokenErrEl = document.getElementById('token-form-error');
  const tokensList = document.getElementById('tokens-list');
  const bearerInput = document.getElementById('dev-bearer');

  document.getElementById('close-token-alert')?.addEventListener('click', () => {{
    tokenAlert.classList.add('hidden');
  }});

  document.getElementById('btn-copy-token')?.addEventListener('click', async (e) => {{
    try {{
      await navigator.clipboard.writeText(tokenValueEl.value);
      e.target.textContent = COPIED;
      setTimeout(() => {{ e.target.textContent = BTN_COPY; }}, 1400);
    }} catch (_) {{}}
  }});

  document.getElementById('btn-use-token')?.addEventListener('click', () => {{
    if (bearerInput && tokenValueEl.value) {{
      bearerInput.value = tokenValueEl.value;
      bearerInput.focus();
    }}
  }});

  const bindRevoke = (btn) => {{
    btn.addEventListener('click', async () => {{
      const tid = btn.dataset.tokenId;
      btn.disabled = true;
      try {{
        const res = await fetch(`/api/v1/tokens/${{encodeURIComponent(tid)}}`, {{ method: 'DELETE' }});
        if (res.ok) window.location.reload();
      }} finally {{
        btn.disabled = false;
      }}
    }});
  }};
  document.querySelectorAll('.js-revoke-token').forEach(bindRevoke);

  createForm?.addEventListener('submit', async (e) => {{
    e.preventDefault();
    tokenErrEl.classList.add('hidden');
    const name = document.getElementById('token-name').value.trim();
    const scopes = Array.from(createForm.querySelectorAll('input[name="scope"]:checked')).map((el) => el.value);
    try {{
      const res = await fetch('/api/v1/tokens', {{
        method: 'POST',
        headers: {{ 'Content-Type': 'application/json' }},
        body: JSON.stringify({{ name, scopes }}),
      }});
      const data = await res.json();
      if (!res.ok) {{
        tokenErrEl.textContent = data?.error?.message || 'Failed to create token';
        tokenErrEl.classList.remove('hidden');
        return;
      }}
      const t = data.data;
      tokenValueEl.value = t.token;
      tokenAlert.classList.remove('hidden');
      document.getElementById('no-tokens-msg')?.remove();

      // Append safe DOM row (textContent only, no XSS)
      const row = document.createElement('div');
      row.className = 'flex flex-wrap items-start justify-between gap-4 px-5 py-4';
      const left = document.createElement('div');
      left.className = 'min-w-0 flex-1 space-y-1.5';
      const head = document.createElement('div');
      head.className = 'flex flex-wrap items-center gap-2';
      const nm = document.createElement('span');
      nm.className = 'text-sm font-medium text-foreground';
      nm.textContent = t.name;
      const badge = document.createElement('span');
      badge.className = 'inline-flex items-center gap-1.5 rounded-md bg-[#F0FDF4] px-2 py-0.5 text-[11px] font-medium text-[#16A34A]';
      badge.textContent = ACTIVE_LBL;
      head.append(nm, badge);
      const meta = document.createElement('p');
      meta.className = 'font-mono text-xs text-muted-foreground tabular-nums';
      meta.textContent = `${{t.token_prefix}}... · just now`;
      left.append(head, meta);

      const rev = document.createElement('button');
      rev.type = 'button';
      rev.className = 'rounded-lg border border-[#DC2626]/25 px-3 py-1.5 text-xs font-medium text-[#DC2626] hover:bg-[#FEF2F2]';
      rev.dataset.tokenId = t.id;
      rev.textContent = REVOKE_LBL;
      bindRevoke(rev);

      row.append(left, rev);
      tokensList.prepend(row);
      createForm.reset();
    }} catch (_) {{
      tokenErrEl.textContent = 'Network error';
      tokenErrEl.classList.remove('hidden');
    }}
  }});

  // ---- Live API Console ----
  const sel = document.getElementById('dev-endpoint');
  const sidWrap = document.getElementById('dev-sid-wrap');
  const sidInput = document.getElementById('dev-sid');
  const bodyWrap = document.getElementById('dev-body-wrap');
  const bodyInput = document.getElementById('dev-body');
  const sendBtn = document.getElementById('dev-send');
  const curlBtn = document.getElementById('dev-curl');
  const statusEl = document.getElementById('dev-status');
  const latencyEl = document.getElementById('dev-latency');
  const outEl = document.getElementById('dev-output');

  const syncForm = () => {{
    const ep = ENDPOINTS[Number(sel.value) || 0];
    sidWrap.classList.toggle('hidden', !ep.hasId);
    bodyWrap.classList.toggle('hidden', ep.method === 'GET' || !ep.body);
    if (ep.body) bodyInput.value = ep.body;
  }};

  sel.addEventListener('change', syncForm);
  document.querySelectorAll('.js-ep-pick').forEach((btn) => {{
    btn.addEventListener('click', () => {{
      sel.value = btn.dataset.idx;
      syncForm();
    }});
  }});
  syncForm();

  const resolveUrl = (ep) => {{
    const sid = encodeURIComponent(sidInput.value.trim() || 'session-1');
    return ep.path.replace('{{id}}', sid);
  }};

  curlBtn.addEventListener('click', async () => {{
    const ep = ENDPOINTS[Number(sel.value) || 0];
    const url = `${{window.location.origin}}${{resolveUrl(ep)}}`;
    const bearer = bearerInput.value.trim();
    let cmd = `curl -X ${{ep.method}} "${{url}}"`;
    if (bearer) cmd += ` -H "Authorization: Bearer ${{bearer}}"`;
    if (ep.method === 'POST' && !bodyWrap.classList.contains('hidden')) {{
      const compact = bodyInput.value.replace(/\s+/g, ' ').trim();
      cmd += ` -H "Content-Type: application/json" -d '${{compact}}'`;
    }}
    try {{
      await navigator.clipboard.writeText(cmd);
      curlBtn.textContent = COPIED;
      setTimeout(() => {{ curlBtn.textContent = BTN_CURL; }}, 1400);
    }} catch (_) {{}}
  }});

  sendBtn.addEventListener('click', async () => {{
    const ep = ENDPOINTS[Number(sel.value) || 0];
    const url = resolveUrl(ep);
    const opts = {{ method: ep.method, headers: {{}} }};
    const bearer = bearerInput.value.trim();
    if (bearer) opts.headers['Authorization'] = `Bearer ${{bearer}}`;
    if (ep.method === 'POST' && !bodyWrap.classList.contains('hidden')) {{
      opts.headers['Content-Type'] = 'application/json';
      opts.body = bodyInput.value;
    }}
    sendBtn.disabled = true;
    const t0 = performance.now();
    try {{
      const res = await fetch(url, opts);
      const ms = Math.round(performance.now() - t0);
      const raw = await res.text();
      let formatted = raw;
      try {{ formatted = JSON.stringify(JSON.parse(raw), null, 2); }} catch (_) {{}}

      statusEl.classList.remove('hidden', 'bg-[#F0FDF4]', 'text-[#16A34A]', 'bg-[#FEF2F2]', 'text-[#DC2626]');
      if (res.ok) {{
        statusEl.classList.add('bg-[#F0FDF4]', 'text-[#16A34A]');
      }} else {{
        statusEl.classList.add('bg-[#FEF2F2]', 'text-[#DC2626]');
      }}
      statusEl.textContent = `${{res.status}} ${{res.statusText}}`;
      latencyEl.classList.remove('hidden');
      latencyEl.textContent = `${{ms}} ms`;
      outEl.textContent = formatted;
    }} catch (err) {{
      statusEl.classList.remove('hidden');
      statusEl.textContent = 'Network error';
      outEl.textContent = String(err);
    }} finally {{
      sendBtn.disabled = false;
    }}
  }});
}})();
</script>"#,
        btn_curl_js = serde_json::to_string(btn_curl).unwrap(),
        tok_copy_js = serde_json::to_string(tok_copy_btn).unwrap(),
        copied_js = serde_json::to_string(copied_label).unwrap(),
        active_lbl_js = serde_json::to_string(tok_active_lbl).unwrap(),
        revoke_lbl_js = serde_json::to_string(tok_revoke_btn).unwrap(),
    );

    render_layout(title, "developers", lang, "/developers", is_authenticated, &main_html)
}

pub fn render_settings_page(
    lang: Lang,
    config: &ServerConfig,
    sessions: &[Session],
    has_google_calendar: bool,
    is_authenticated: bool,
) -> String {
    let vi = lang.is_vi();
    let title = if vi { "Cài đặt" } else { "Settings" };
    let subtitle = if vi {
        "Ngôn ngữ giao diện, phiên Phenikaa và quản lý dữ liệu tài khoản"
    } else {
        "Interface language, Phenikaa sessions, and account data management"
    };

    let lang_title = if vi { "Ngôn ngữ hiển thị" } else { "Display language" };
    let lang_desc = if vi {
        "Áp dụng cho toàn bộ trang web và lưu trong cookie trình duyệt của bạn."
    } else {
        "Applies across all pages and is stored in a browser cookie."
    };

    let vi_card_cls = if vi {
        "flex items-center justify-between rounded-xl bg-primary-tint px-4 py-3.5 border-[1.5px] border-primary text-primary-hover"
    } else {
        "flex items-center justify-between rounded-xl bg-background px-4 py-3.5 hairline-border text-foreground hover:bg-muted transition-colors duration-150"
    };
    let en_card_cls = if !vi {
        "flex items-center justify-between rounded-xl bg-primary-tint px-4 py-3.5 border-[1.5px] border-primary text-primary-hover"
    } else {
        "flex items-center justify-between rounded-xl bg-background px-4 py-3.5 hairline-border text-foreground hover:bg-muted transition-colors duration-150"
    };

    let env_title = if vi { "Cấu hình máy chủ" } else { "Server configuration" };
    let lbl_portal = if vi { "Cổng sinh viên" } else { "Student portal" };
    let lbl_auth = if vi { "Chế độ xác thực" } else { "Auth mode" };
    let lbl_interval = if vi { "Lịch đồng bộ tự động" } else { "Automatic sync schedule" };
    let lbl_google = "Google Calendar OAuth";
    let lbl_tz = if vi { "Múi giờ" } else { "Timezone" };

    let auth_mode = escape_html(&config.auth_mode);
    let interval_str = if vi {
        "22:00 ICT mỗi ngày"
    } else {
        "Daily at 22:00 ICT"
    };
    let google_status = if config.google_oauth_configured() {
        if vi { "Đã cấu hình" } else { "Configured" }
    } else if vi {
        "Chưa cấu hình"
    } else {
        "Not configured"
    };

    // Managed Phenikaa sessions
    let sess_title = if vi { "Các phiên Phenikaa" } else { "Phenikaa sessions" };
    let sess_empty = if vi {
        "Chưa có phiên nào được kết nối."
    } else {
        "No sessions connected."
    };
    let btn_del_sess = if vi { "Xóa phiên" } else { "Delete session" };
    let mut sess_rows = String::new();
    if sessions.is_empty() {
        sess_rows.push_str(&format!(
            r#"<p class="px-6 py-5 text-sm text-muted-foreground">{sess_empty}</p>"#
        ));
    } else {
        for s in sessions {
            let sid = escape_html(&s.id);
            let slabel = escape_html(if s.label.is_empty() { "Phenikaa Session" } else { &s.label });
            let status_txt = match s.status.as_str() {
                STATUS_ACTIVE => if vi { "Hoạt động" } else { "Active" },
                STATUS_NEEDS_HUMAN => if vi { "Cần cập nhật token" } else { "Needs token refresh" },
                _ => if vi { "Chờ kết nối" } else { "Pending token" },
            };
            sess_rows.push_str(&format!(
                r#"<div class="flex flex-wrap items-center justify-between gap-4 px-6 py-4">
  <div class="space-y-0.5">
    <p class="text-sm font-medium text-foreground">{slabel}</p>
    <p class="font-mono text-xs text-muted-foreground">{status_txt} · {sid}</p>
  </div>
  <button type="button" class="rounded-lg border border-[#DC2626]/25 px-3 py-1.5 text-xs font-medium text-[#DC2626] hover:bg-[#FEF2F2] transition-colors duration-150 js-settings-del-session" data-session-id="{sid}">{btn_del_sess}</button>
</div>"#
            ));
        }
    }

    // Danger zone: Delete account
    let del_title = if vi { "Xóa tài khoản & dữ liệu" } else { "Delete account & data" };
    let del_copy = if vi {
        "Xóa toàn bộ phiên Phenikaa, API token, tệp đã xuất và kết nối Google của bạn. Hành động này không thể hoàn tác."
    } else {
        "Delete all Phenikaa sessions, API tokens, exported files, and Google connections. This cannot be undone."
    };
    let del_confirm_lbl = if vi { "Nhập DELETE để xác nhận" } else { "Type DELETE to confirm" };
    let del_btn = if vi { "Xóa tài khoản" } else { "Delete account" };

    let calendar_choice = if has_google_calendar {
        if vi {
            r#"<fieldset class="space-y-2 rounded-xl bg-background p-4 hairline-border">
  <legend class="px-1 text-xs font-medium text-foreground">Lịch Google “Phenikaa Learning Calendar”</legend>
  <label class="flex items-start gap-2.5 text-sm text-foreground cursor-pointer">
    <input type="radio" name="calendar_action" value="keep" checked class="mt-1">
    <span><span class="font-medium">Giữ lịch Google</span><span class="block text-xs text-muted-foreground">Không thay đổi gì trong Google Calendar.</span></span>
  </label>
  <label class="flex items-start gap-2.5 text-sm text-foreground cursor-pointer">
    <input type="radio" name="calendar_action" value="hide" class="mt-1">
    <span><span class="font-medium">Ẩn khỏi danh sách</span><span class="block text-xs text-muted-foreground">Xóa khỏi danh sách lịch, có thể thêm lại sau.</span></span>
  </label>
  <label class="flex items-start gap-2.5 text-sm text-foreground cursor-pointer">
    <input type="radio" name="calendar_action" value="delete" class="mt-1">
    <span><span class="font-medium">Xóa vĩnh viễn</span><span class="block text-xs text-muted-foreground">Xóa lịch và toàn bộ sự kiện, không thể hoàn tác.</span></span>
  </label>
</fieldset>"#
        } else {
            r#"<fieldset class="space-y-2 rounded-xl bg-background p-4 hairline-border">
  <legend class="px-1 text-xs font-medium text-foreground">Google “Phenikaa Learning Calendar”</legend>
  <label class="flex items-start gap-2.5 text-sm text-foreground cursor-pointer">
    <input type="radio" name="calendar_action" value="keep" checked class="mt-1">
    <span><span class="font-medium">Keep my Google calendar</span><span class="block text-xs text-muted-foreground">Leave Google Calendar untouched.</span></span>
  </label>
  <label class="flex items-start gap-2.5 text-sm text-foreground cursor-pointer">
    <input type="radio" name="calendar_action" value="hide" class="mt-1">
    <span><span class="font-medium">Hide from list</span><span class="block text-xs text-muted-foreground">Remove from your calendar list; you can re-add it later.</span></span>
  </label>
  <label class="flex items-start gap-2.5 text-sm text-foreground cursor-pointer">
    <input type="radio" name="calendar_action" value="delete" class="mt-1">
    <span><span class="font-medium">Delete permanently</span><span class="block text-xs text-muted-foreground">Permanently delete the calendar and all its events. Cannot be undone.</span></span>
  </label>
</fieldset>"#
        }
    } else {
        ""
    };

    let logout_section = if is_authenticated {
        let signout_title = if vi { "Phiên đăng nhập" } else { "Sign-in session" };
        let signout_copy = if vi {
            "Đăng xuất khỏi trình duyệt này. Phiên đồng bộ tự động và lịch Google của bạn vẫn tiếp tục hoạt động bình thường."
        } else {
            "Sign out from this browser. Your scheduled sync sessions and Google Calendar connection will keep running."
        };
        let signout_btn = if vi { "Đăng xuất" } else { "Log out" };
        format!(
            r#"  <!-- Sign-in Session -->
  <section class="rounded-2xl bg-card p-6 hairline-border flex flex-wrap items-center justify-between gap-4">
    <div class="space-y-1">
      <h2 class="text-lg font-medium text-foreground">{signout_title}</h2>
      <p class="max-w-2xl text-sm leading-6 text-secondary">{signout_copy}</p>
    </div>
    <form method="post" action="/auth/logout">
      <button type="submit" class="btn-quiet">{signout_btn}</button>
    </form>
  </section>
"#
        )
    } else {
        String::new()
    };

    let main_html = format!(
        r#"<div class="container-shell py-10 sm:py-14 space-y-8">
  <div class="space-y-2">
    <h1 class="text-3xl font-medium tracking-[-0.02em] text-foreground sm:text-4xl">{title}</h1>
    <p class="text-[15px] text-secondary">{subtitle}</p>
  </div>

  <div class="grid gap-6 lg:grid-cols-2 items-start">
    <section class="rounded-2xl bg-card p-6 hairline-border space-y-4">
      <div class="space-y-1">
        <h2 class="text-lg font-medium text-foreground">{lang_title}</h2>
        <p class="text-[13px] text-muted-foreground">{lang_desc}</p>
      </div>
      <div class="grid gap-3 sm:grid-cols-2">
        <a href="/language?lang=vi&amp;next=/settings" class="{vi_card_cls}">
          <span class="text-sm font-medium">Tiếng Việt</span>
          <span class="font-mono text-xs">VI</span>
        </a>
        <a href="/language?lang=en&amp;next=/settings" class="{en_card_cls}">
          <span class="text-sm font-medium">English</span>
          <span class="font-mono text-xs">EN</span>
        </a>
      </div>
    </section>

    <section class="overflow-hidden rounded-2xl bg-card hairline-border">
      <div class="border-b px-6 py-4">
        <h2 class="text-lg font-medium text-foreground">{env_title}</h2>
      </div>
      <dl class="divide-y text-sm">
        <div class="flex items-center justify-between gap-4 px-6 py-3.5">
          <dt class="text-secondary">{lbl_portal}</dt>
          <dd class="font-mono text-xs text-foreground">student.eduone.edu.vn</dd>
        </div>
        <div class="flex items-center justify-between gap-4 px-6 py-3.5">
          <dt class="text-secondary">{lbl_auth}</dt>
          <dd class="font-mono text-xs text-foreground">{auth_mode}</dd>
        </div>
        <div class="flex items-center justify-between gap-4 px-6 py-3.5">
          <dt class="text-secondary">{lbl_interval}</dt>
          <dd class="font-mono text-xs text-foreground tabular-nums">{interval_str}</dd>
        </div>
        <div class="flex items-center justify-between gap-4 px-6 py-3.5">
          <dt class="text-secondary">{lbl_google}</dt>
          <dd class="text-xs font-medium text-foreground">{google_status}</dd>
        </div>
        <div class="flex items-center justify-between gap-4 px-6 py-3.5">
          <dt class="text-secondary">{lbl_tz}</dt>
          <dd class="font-mono text-xs text-foreground">Asia/Ho_Chi_Minh</dd>
        </div>
      </dl>
    </section>
  </div>

  <!-- Managed Sessions -->
  <section class="overflow-hidden rounded-2xl bg-card hairline-border">
    <div class="border-b px-6 py-4">
      <h2 class="text-lg font-medium text-foreground">{sess_title}</h2>
    </div>
    <div class="divide-y">
      {sess_rows}
    </div>
  </section>

  {logout_section}
  <!-- Danger Zone -->
  <section class="rounded-2xl border border-[#DC2626]/25 bg-card p-6 space-y-5">
    <div class="space-y-1.5">
      <h2 class="text-lg font-medium text-[#DC2626]">{del_title}</h2>
      <p class="max-w-2xl text-sm leading-6 text-secondary">{del_copy}</p>
    </div>
    <form method="post" action="/account/delete" class="max-w-lg space-y-4">
      {calendar_choice}
      <label class="block space-y-1.5">
        <span class="block text-[13px] font-medium text-foreground">{del_confirm_lbl}</span>
        <input type="text" name="confirmation" autocomplete="off" placeholder="DELETE" required class="field-input font-mono text-sm">
      </label>
      <button type="submit" class="inline-flex h-11 items-center justify-center rounded-lg bg-[#DC2626] px-5 text-sm font-medium text-white hover:bg-[#B91C1C] transition-colors duration-150">{del_btn}</button>
    </form>
  </section>
</div>

<script>
(() => {{
  document.querySelectorAll('.js-settings-del-session').forEach((btn) => {{
    btn.addEventListener('click', async () => {{
      const sid = btn.dataset.sessionId;
      if (!window.confirm('Delete this session and its exported files?')) return;
      btn.disabled = true;
      try {{
        const res = await fetch(`/api/v1/sessions/${{encodeURIComponent(sid)}}`, {{ method: 'DELETE' }});
        if (res.ok) window.location.reload();
      }} finally {{
        btn.disabled = false;
      }}
    }});
  }});
}})();
</script>"#
    );

    render_layout(title, "settings", lang, "/settings", is_authenticated, &main_html)
}

pub fn render_login_portal_page(
    lang: Lang,
    session_id: &str,
    session_label: &str,
    is_authenticated: bool,
) -> String {
    let vi = lang.is_vi();
    let sid = escape_html(session_id);
    let slabel = escape_html(session_label);
    let title = if vi { "Đăng nhập cổng EduOne" } else { "EduOne Sign-in Portal" };
    let back_label = if vi { "Quay lại Bảng điều khiển" } else { "Back to Dashboard" };
    let relay_label = if vi { "Cổng trình duyệt riêng tư" } else { "Private browser relay" };
    let guide_btn = if vi { "Hướng dẫn" } else { "Tips" };
    let status_wait = if vi {
        "Đang khởi tạo cổng EduOne..."
    } else {
        "Starting EduOne sign-in portal..."
    };
    let status_streaming = if vi {
        "Hãy đăng nhập vào EduOne bên trên. Hệ thống sẽ tự đồng bộ sau khi hoàn tất."
    } else {
        "Sign in to EduOne above. Sync starts automatically once authenticated."
    };
    let status_done = if vi {
        "Đăng nhập thành công. Đang chuyển về Bảng điều khiển..."
    } else {
        "Signed in. Redirecting to Dashboard..."
    };
    let mobile_ph = if vi {
        "Nhập email hoặc mật khẩu (hữu ích trên điện thoại)..."
    } else {
        "Type email or password (helpful on mobile)..."
    };
    let mobile_send = if vi { "Gửi" } else { "Send" };

    let modal_title = if vi {
        "Lưu ý khi dùng cổng đăng nhập trực tiếp"
    } else {
        "Streamed Sign-in Tips"
    };
    let tip1 = if vi {
        "1. Click trực tiếp vào ô nhập liệu trong khung hình trước khi gõ."
    } else {
        "1. Click directly inside an input box in the portal frame before typing."
    };
    let tip2 = if vi {
        "2. Nếu dùng Unikey / EVKey, chuyển sang chế độ tiếng Anh (ENG) để tránh lỗi mật khẩu."
    } else {
        "2. Switch Vietnamese IME (Unikey / EVKey) to English mode so password characters are not dropped."
    };
    let tip3 = if vi {
        "3. Hỗ trợ cả đăng nhập tài khoản EduOne lẫn Google / Microsoft SSO. Mật khẩu không bao giờ được lưu."
    } else {
        "3. Supports both EduOne credentials and Google / Microsoft SSO. Your password is never stored."
    };
    let close_lbl = if vi { "Đã hiểu" } else { "Got it" };

    let main_html = format!(
        r#"<div class="container-shell py-8 sm:py-10 space-y-5">
  <div class="flex flex-wrap items-center justify-between gap-3">
    <div class="space-y-1">
      <a href="/dashboard" class="text-xs font-medium text-primary-hover hover:underline">&larr; {back_label}</a>
      <h1 class="text-2xl font-medium tracking-[-0.02em] text-foreground">{title} · {slabel}</h1>
    </div>
    <button type="button" id="guide-open" class="btn-quiet text-xs">{guide_btn}</button>
  </div>

  <section class="overflow-hidden rounded-2xl bg-card hairline-border shadow-panel">
    <div class="flex items-center justify-between gap-3 border-b bg-background px-4 py-3 text-xs text-secondary">
      <span class="inline-flex items-center gap-2 font-medium text-foreground">
        <span id="portal-dot" class="h-2 w-2 rounded-full bg-[#B45309]"></span>
        <span>{relay_label}</span>
      </span>
      <span class="font-mono text-[11px] text-muted-foreground">student.eduone.edu.vn</span>
    </div>

    <div class="relative bg-[#111827] flex items-center justify-center min-h-[420px] sm:min-h-[560px]">
      <img id="portal-frame" src="/sessions/{sid}/stream" tabindex="0" alt="EduOne sign-in portal" class="block w-full max-w-[1280px] cursor-pointer select-none outline-none">
    </div>

    <div class="flex flex-wrap items-center gap-2 border-t bg-background px-4 py-3">
      <input type="text" id="mobile-input" placeholder="{mobile_ph}" autocomplete="off" autocapitalize="off" spellcheck="false" class="field-input h-10 flex-1 bg-card min-w-[200px]">
      <button type="button" id="mobile-send" class="btn-primary h-10 px-4">{mobile_send}</button>
      <button type="button" id="mobile-tab" class="btn-quiet h-10 px-3 font-mono text-xs">Tab</button>
      <button type="button" id="mobile-enter" class="btn-quiet h-10 px-3 font-mono text-xs">Enter</button>
    </div>

    <div class="border-t px-4 py-3">
      <p id="portal-status" class="text-[13px] text-secondary" role="status" aria-live="polite">{status_wait}</p>
    </div>
  </section>
</div>

<div id="guide-modal" class="fixed inset-0 z-50 hidden items-center justify-center bg-foreground/40 p-4" role="dialog" aria-modal="true" aria-labelledby="guide-title">
  <div class="w-full max-w-md rounded-2xl bg-card p-6 hairline-border shadow-panel space-y-4">
    <h2 id="guide-title" class="text-lg font-medium text-foreground">{modal_title}</h2>
    <div class="space-y-2.5 text-sm leading-6 text-secondary">
      <p>{tip1}</p>
      <p>{tip2}</p>
      <p>{tip3}</p>
    </div>
    <div class="flex justify-end pt-2">
      <button type="button" id="guide-close" class="btn-primary h-10">{close_lbl}</button>
    </div>
  </div>
</div>

<script>
(() => {{
  const SID = {sid_js};
  const STATUS_STREAMING = {status_streaming_js};
  const STATUS_DONE = {status_done_js};

  const img = document.getElementById('portal-frame');
  const statusEl = document.getElementById('portal-status');
  const dotEl = document.getElementById('portal-dot');
  const mobileInput = document.getElementById('mobile-input');

  const sendEvent = (payload) => {{
    fetch(`/sessions/${{encodeURIComponent(SID)}}/event`, {{
      method: 'POST',
      headers: {{ 'Content-Type': 'application/json' }},
      body: JSON.stringify(payload),
    }}).catch(() => {{}});
  }};

  img.addEventListener('click', (e) => {{
    img.focus();
    const rect = img.getBoundingClientRect();
    if (!rect.width || !rect.height) return;
    const scaleX = (img.naturalWidth || 1280) / rect.width;
    const scaleY = (img.naturalHeight || 800) / rect.height;
    sendEvent({{
      type: 'click',
      x: (e.clientX - rect.left) * scaleX,
      y: (e.clientY - rect.top) * scaleY,
    }});
  }});

  const SPECIAL = new Set(['Enter','Tab','Backspace','Delete','Escape','ArrowLeft','ArrowUp','ArrowRight','ArrowDown','Home','End','PageUp','PageDown']);
  img.addEventListener('keydown', (e) => {{
    if (e.ctrlKey || e.metaKey || e.altKey) return;
    if (SPECIAL.has(e.key)) {{
      e.preventDefault();
      sendEvent({{ type: 'special', key: e.key }});
    }} else if (e.key.length === 1) {{
      e.preventDefault();
      sendEvent({{ type: 'char', key: e.key }});
    }}
  }});

  document.getElementById('mobile-send')?.addEventListener('click', () => {{
    const text = mobileInput.value;
    if (!text) return;
    sendEvent({{ type: 'insert', text }});
    mobileInput.value = '';
  }});
  document.getElementById('mobile-tab')?.addEventListener('click', () => sendEvent({{ type: 'special', key: 'Tab' }}));
  document.getElementById('mobile-enter')?.addEventListener('click', () => sendEvent({{ type: 'special', key: 'Enter' }}));

  const modal = document.getElementById('guide-modal');
  document.getElementById('guide-open')?.addEventListener('click', () => {{
    modal.classList.remove('hidden');
    modal.classList.add('flex');
  }});
  document.getElementById('guide-close')?.addEventListener('click', () => {{
    modal.classList.add('hidden');
    modal.classList.remove('flex');
  }});

  const poll = async () => {{
    try {{
      const res = await fetch(`/sessions/${{encodeURIComponent(SID)}}/status`);
      if (!res.ok) return;
      const data = await res.json();
      if (data.state === 'streaming') {{
        dotEl.className = 'h-2 w-2 rounded-full bg-[#16A34A]';
        statusEl.textContent = STATUS_STREAMING;
      }} else if (data.state === 'completed') {{
        dotEl.className = 'h-2 w-2 rounded-full bg-[#16A34A]';
        statusEl.textContent = STATUS_DONE;
        setTimeout(() => {{ window.location.href = '/dashboard'; }}, 600);
        return;
      }} else if (data.state === 'failed') {{
        dotEl.className = 'h-2 w-2 rounded-full bg-[#DC2626]';
        statusEl.className = 'text-[13px] text-[#DC2626]';
        statusEl.textContent = data.error || 'Sign-in failed.';
        return;
      }}
    }} catch (_) {{}}
    setTimeout(poll, 1000);
  }};
  poll();
}})();
</script>"#,
        sid_js = serde_json::to_string(session_id)
            .unwrap()
            .replace('<', "\\u003c")
            .replace('>', "\\u003e"),
        status_streaming_js = serde_json::to_string(status_streaming).unwrap(),
        status_done_js = serde_json::to_string(status_done).unwrap(),
    );

    render_layout(
        title,
        "dashboard",
        lang,
        &format!("/sessions/{sid}/login"),
        is_authenticated,
        &main_html,
    )
}
