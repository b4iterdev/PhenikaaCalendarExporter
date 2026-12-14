fn esc(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn policy_contact() -> String {
    std::env::var("PHENIKAA_POLICY_CONTACT").unwrap_or_else(|_| "the server operator".into())
}

pub fn layout(title: &str, active: &str, body: &str) -> String {
    layout_lang(title, active, body, "en")
}

pub fn layout_lang(title: &str, active: &str, body: &str, lang: &str) -> String {
    let lang = if lang == "vi" { "vi" } else { "en" };
    format!(
        r#"<!doctype html><html lang="{lang}"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{title}</title><link rel="stylesheet" href="/static/styles.css"></head><body>{nav}{body}<footer><p><a href="/privacy">Privacy Policy</a> · <a href="/terms">Terms of Service</a></p></footer></body></html>"#,
        title = esc(title),
        nav = nav(active, lang),
    )
}

fn nav(active: &str, lang: &str) -> String {
    let item = |href: &str, key: &str, label: &str| {
        let class = if active == key {
            "nav-link nav-link--active"
        } else {
            "nav-link"
        };
        format!(r#"<a class="{class}" href="{href}">{label}</a>"#)
    };
    let (export, about, dashboard, settings, developers) = if lang == "vi" {
        ("Xuất nhanh", "Giới thiệu", "Bảng điều khiển", "Cài đặt", "Nhà phát triển")
    } else {
        ("Quick export", "About", "Dashboard", "Settings", "Developers")
    };
    let here = match active {
        "home" => "/",
        "about" => "/about",
        "dashboard" => "/dashboard",
        "settings" => "/settings",
        "developers" => "/developers",
        _ => "/",
    };
    let vi = if lang == "vi" { "nav-link nav-link--active" } else { "nav-link" };
    let en = if lang == "vi" { "nav-link" } else { "nav-link nav-link--active" };
    format!(
        r#"<header class="site-header"><a class="brand" href="/"><span class="brand-mark">P</span><span>PHENIKAA <b>CALENDAR</b></span></a><nav class="app-nav">{export}{about}{dashboard}{settings}{developers}</nav><div class="header-meta"><a class="{vi}" href="/language?lang=vi&return={here}">VI</a><a class="{en}" href="/language?lang=en&return={here}">EN</a></div></header>"#,
        export = item("/", "home", export),
        about = item("/about", "about", about),
        dashboard = item("/dashboard", "dashboard", dashboard),
        settings = item("/settings", "settings", settings),
        developers = item("/developers", "developers", developers),
    )
}

pub fn home_page() -> String {
    home_page_lang("en")
}

pub fn home_page_lang(lang: &str) -> String {
    let (start, end) = crate::config::academic_year_range(None);
    let start = start.to_string();
    let end = end.to_string();
    if lang == "vi" {
        return layout_lang(
            "Phenikaa Calendar Exporter",
            "home",
            &format!(
                r#"<main>
<section class="export-shell">
<div class="export-copy">
<h1>Lịch học Phenikaa,<br><em>trên mọi ứng dụng lịch</em></h1>
<p class="hero-lede">Xuất lịch học và lịch thi thành .ics, .xlsx và .json. Đồng bộ Google Calendar là tùy chọn. Mật khẩu không được lưu.</p>
<div class="action-row"><a class="button button--primary" href="/dashboard">Bảng điều khiển</a><a class="button button--quiet" href="/about">Cách hoạt động</a></div>
</div>
<section class="setup-card" aria-label="Xuất nhanh">
<h2>Xuất nhanh</h2>
<form method="post" action="/export" enctype="multipart/form-data" class="export-form">
<label>Tệp HTML index.aspx (tùy chọn) <input type="file" name="html_file" accept=".html,.htm,text/html"></label>
<label>User ID <input name="user_id" autocomplete="off"></label>
<label>Token JWT <input type="password" name="token_jwt" autocomplete="off"></label>
<div class="date-row"><label>Từ ngày <input required type="date" name="range_start" value="{start}"></label><label>Đến ngày <input required type="date" name="range_end" value="{end}"></label></div>
<label>Định dạng <select name="format"><option value="zip">.zip (ICS + XLSX + JSON)</option><option value="ics">.ics (Lịch)</option><option value="xlsx">.xlsx (Excel)</option><option value="json">.json (JSON)</option></select></label>
<button class="button button--primary" type="submit">Tải xuống</button>
</form>
</section>
</section>
<section class="feature-grid" aria-label="Cách hoạt động">
<article><span class="step">01</span><h2>Dùng phiên hiện tại</h2><p>Nhập userId và tokenJWT từ cổng sinh viên. Mật khẩu không được yêu cầu hay lưu trữ.</p></article>
<article><span class="step">02</span><h2>Chọn khoảng ngày</h2><p>Chọn từ một tuần đến cả năm học.</p></article>
<article><span class="step">03</span><h2>Tải tệp lịch</h2><p>Tải trực tiếp .ics, .xlsx hoặc .json mà không cần đăng nhập hay kết nối Google.</p></article>
</section>
</main>"#
            ),
            "vi",
        );
    }
    layout_lang(
        "Phenikaa Calendar Exporter",
        "home",
        &format!(
            r#"<main>
<section class="export-shell">
<div class="export-copy">
<h1>Your Phenikaa timetable,<br><em>in every calendar app</em></h1>
<p class="hero-lede">Export classes and exams as .ics, .xlsx and .json. Google Calendar sync is optional. Your password is never stored.</p>
<div class="action-row"><a class="button button--primary" href="/dashboard">Dashboard</a><a class="button button--quiet" href="/about">How it works</a><a class="button button--quiet" href="/api/v1/health">API health</a></div>
</div>
<section class="setup-card" aria-label="Quick export">
<h2>Quick export</h2>
<form method="post" action="/export" enctype="multipart/form-data" class="export-form">
<label>Saved index.aspx HTML (optional) <input type="file" name="html_file" accept=".html,.htm,text/html"></label>
<label>User ID <input name="user_id" autocomplete="off"></label>
<label>Token JWT <input type="password" name="token_jwt" autocomplete="off"></label>
<div class="date-row"><label>From <input required type="date" name="range_start" value="{start}"></label><label>To <input required type="date" name="range_end" value="{end}"></label></div>
<label>Format <select name="format"><option value="zip">.zip (ICS + XLSX + JSON)</option><option value="ics">.ics (Calendar)</option><option value="xlsx">.xlsx (Excel)</option><option value="json">.json (JSON)</option></select></label>
<button class="button button--primary" type="submit">Download</button>
</form>
</section>
</section>
<section class="feature-grid" aria-label="How it works">
<article><span class="step">01</span><h2>Use your session</h2><p>Provide your current portal userId and tokenJWT. Your password is never requested or stored.</p></article>
<article><span class="step">02</span><h2>Choose your range</h2><p>Select the dates you need, from a single week to the full academic year.</p></article>
<article><span class="step">03</span><h2>Keep the files</h2><p>Download ICS, XLSX, or JSON directly. The one-shot export does not connect to Google or start synchronization.</p></article>
</section>
</main>"#
        ),
        "en",
    )
}

pub fn about_page() -> String {
    about_page_lang("en")
}

pub fn about_page_lang(lang: &str) -> String {
    if lang == "vi" {
        return layout_lang(
            "Giới thiệu",
            "about",
            r#"<main>
<section class="landing-hero"><div><h1>Lịch học của bạn, dễ mang theo.</h1><p class="hero-lede">Phenikaa Calendar Exporter chuyển lịch học và lịch thi thành các file ICS, XLSX và JSON để bạn dùng ở nơi mình muốn.</p></div></section>
<section class="feature-grid" aria-label="Về công cụ">
<article><h2>Xuất nhanh</h2><p>Không cần tài khoản. Dùng userId và tokenJWT. Thông tin không được lưu.</p></article>
<article><h2>Bảng điều khiển</h2><p>Đăng nhập để giữ phiên Phenikaa, tự động đồng bộ và kết nối Google Calendar.</p></article>
<article><h2>Riêng tư</h2><p><a href="/privacy">Privacy Policy</a> · <a href="/terms">Terms of Service</a></p></article>
</section>
</main>"#,
            "vi",
        );
    }
    layout_lang(
        "About",
        "about",
        r#"<main>
<section class="landing-hero"><div><h1>Your timetable, made portable.</h1><p class="hero-lede">Phenikaa Calendar Exporter turns your classes and exams into ICS, XLSX, and JSON files you can use wherever you work.</p></div></section>
<section class="feature-grid" aria-label="About the exporter">
<article><h2>Quick export</h2><p>No account required. Use a saved authenticated HTML page or userId and tokenJWT. Nothing is stored.</p></article>
<article><h2>Dashboard</h2><p>Sign in to keep a Phenikaa session, sync automatically, and connect Google Calendar.</p></article>
<article><h2>Privacy</h2><p><a href="/privacy">Privacy Policy</a> · <a href="/terms">Terms of Service</a></p></article>
</section>
</main>"#,
        "en",
    )
}

pub fn privacy_page() -> String {
    privacy_page_lang("en")
}

pub fn privacy_page_lang(lang: &str) -> String {
    let contact = esc(&policy_contact());
    let body = PRIVACY_BODY.replace("CONTACT_PLACEHOLDER", &contact);
    layout_lang("Privacy Policy", "", &body, lang)
}

pub fn terms_page() -> String {
    terms_page_lang("en")
}

pub fn terms_page_lang(lang: &str) -> String {
    let contact = esc(&policy_contact());
    let body = TERMS_BODY.replace("CONTACT_PLACEHOLDER", &contact);
    layout_lang("Terms of Service", "", &body, lang)
}

const PRIVACY_BODY: &str = r#"<main><section>
<header><h1>Privacy Policy</h1><p>Phenikaa Calendar Server</p></header>
<p>This service helps signed-in Phenikaa users export their academic calendar and, if they choose, sync it one way into Google Calendar.</p>
<h2>Information the server uses</h2>
<ul>
<li>Sign-in information from the configured OIDC provider or Google, including the subject identifier and display name used to create the local account and browser session. Google login mode also retains the Google email address to display your calendar destination.</li>
<li>Phenikaa session information captured after you sign in through the streamed browser: your Phenikaa <code>userId</code>, an encrypted <code>tokenJWT</code>, and retained browser cookies in the per-user session browser profile so the server can refresh the session without storing your password.</li>
<li>For a one-shot export, a saved authenticated Phenikaa page or manually entered <code>userId</code> and <code>tokenJWT</code>. These values are used only for that request and are not added to a retained server session.</li>
<li>Academic calendar records returned by Phenikaa for the selected date range, including course, exam, time, room, lecturer, section, and attendance details present in the source data.</li>
<li>Generated JSON and ICS calendar exports for each retained session, or temporary JSON, XLSX, and ICS files returned together for a one-shot export.</li>
<li>If you connect Google Calendar, encrypted Google access and refresh tokens, token metadata, sync status, and links between Phenikaa source events and Google event IDs.</li>
</ul>
<h2>How information is used</h2>
<p>In Google login mode, Google authenticates your app account and the same Google account is the calendar destination. The authorization requests openid, email, and profile in addition to the app-created Calendar scope. Calendar sync requires your permission; declining Calendar access does not prevent app login.</p>
<p>The server uses OIDC data to authenticate you, Phenikaa session data to fetch your academic calendar, retained browser cookies to refresh retained Phenikaa access, and calendar records to create exports and dashboard status. One-shot export credentials and generated files are kept only while that request is processed. Google tokens are used only to perform the optional Google Calendar sync that you start by connecting Google.</p>
<p>Fresh Google connections request only <code>https://www.googleapis.com/auth/calendar.app.created</code>. Sessions upgraded from the earlier primary-calendar sync request temporary <code>https://www.googleapis.com/auth/calendar.events</code> only while primary cleanup is pending. Sync is one way from Phenikaa to a dedicated Google calendar created by this app. The server creates new linked Google events, updates previously linked Google events, and deletes stale Google events only when they were previously linked by this app and disappeared from the selected Phenikaa range. Upgraded legacy cleanup GET-verifies each stored primary event still has the matching app private marker before deleting it, removes absent 404/410 links locally, then revokes the broad legacy token after dedicated-calendar reconcile. The service does not modify or delete unrelated Google Calendar events.</p>
<h2>Sharing and outbound services</h2>
<p>The server does not sell personal data, use advertising, or add analytics. It makes outbound calls only as needed to the configured OIDC provider, Phenikaa services, and Google OAuth/Calendar APIs. Calendar data is not intentionally shared with other services.</p>
<h2>Retention and deletion</h2>
<p>In Google login mode, encrypted Google authorization is retained at app-account level, including before you connect Phenikaa. Deleting a Phenikaa session does not delete this user-level grant. Pause calendar sync stops Google sync without revoking authorization, and signing out does not stop scheduled sync. Deleting the application account revokes Google access and removes the local grant, even if no Phenikaa session exists. When deleting the application account you choose what happens to the “Phenikaa Learning Calendar” in Google: keeping it leaves calendars and events untouched, hiding removes it from your calendar list, and permanent deletion removes the calendar and its events.</p>
<p>Server state is retained while your account and session remain configured, including the SQLite database, generated exports, and browser profile. One-shot export credentials are not persisted, and its temporary files are removed after the ZIP response is prepared. Deleting a Phenikaa session from the dashboard removes that session's database row, generated exports, Google connection rows and event links through database cascading, and its retained browser profile. Disconnecting Google revokes the Google token when Google accepts the revocation request and removes the local Google connection. Logging out clears only the application session cookie in your browser.</p>
<h2>Google API Limited Use</h2>
<p>This app's use and transfer of information received from Google APIs adheres to the Google API Services User Data Policy, including the Limited Use requirements. Google Calendar data and tokens are used only to provide or improve the user-facing calendar sync described above, are not used for advertising, and are not sold.</p>
<h2>Contact</h2>
<p>Contact: CONTACT_PLACEHOLDER</p>
</section></main>"#;

const TERMS_BODY: &str = r#"<main><section>
<header><h1>Terms of Service</h1><p>Phenikaa Calendar Server</p></header>
<p>By using this server, you agree to use it only for your own Phenikaa academic calendar data or data you are authorized to access. This is an unofficial service and is not affiliated with or endorsed by Phenikaa University or Google.</p>
<h2>What the service does</h2>
<p>Operators may instead enable Google login. In that mode, Google is both the app identity provider and the calendar destination; users separately connect Phenikaa. Identity scopes (openid, email, profile) are requested alongside app-created Calendar access. Calendar permission remains optional, and paused sync can be resumed without changing the login account.</p>
<p>The service authenticates users through the configured OIDC provider. A user may create one retained Phenikaa calendar session, which captures the Phenikaa <code>userId</code> and <code>tokenJWT</code> after sign-in, stores the token encrypted, keeps browser cookies in a per-user session browser profile, and writes JSON and ICS exports. Alternatively, a user may provide saved authenticated page data or manual session values for a one-shot JSON, XLSX, and ICS export; those credentials are not retained and that flow does not start synchronization.</p>
<p>Google Calendar integration is optional. Fresh connections request only <code>https://www.googleapis.com/auth/calendar.app.created</code> and perform one-way sync from Phenikaa to a dedicated Google calendar created by this app. Upgraded legacy sessions request temporary <code>https://www.googleapis.com/auth/calendar.events</code> only while verified primary cleanup is pending, then revoke that broad token and reconnect app-only. It creates, updates, and deletes only Google events linked by this app; upgraded legacy cleanup verifies the matching app private marker before deleting stored primary event IDs. It does not provide two-way sync and does not manage unrelated Google events.</p>
<h2>Your responsibilities</h2>
<ul>
<li>Use an account and Google Calendar that you control or are authorized to connect.</li>
<li>Keep access to this server and its state directory restricted to trusted operators.</li>
<li>Check critical dates, exam times, rooms, and attendance requirements against official Phenikaa records before relying on them.</li>
<li>Disconnect Google or delete a session when you no longer want the service to retain or sync that session.</li>
</ul>
<h2>Limitations</h2>
<p>The service depends on the configured identity provider, Phenikaa portal/API behavior, retained browser cookies, Google OAuth, and Google Calendar APIs. Those services can change, be unavailable, or reject requests. The service is provided as-is, without warranties, for convenience only and does not replace official Phenikaa records.</p>
<h2>Data practices</h2>
<p>The service does not sell data, show advertising, or include analytics. It makes outbound requests only to the configured OIDC provider, Phenikaa services, and Google OAuth/Calendar APIs needed for authentication, calendar export, token refresh, revocation, and optional sync. Its use of Google API information adheres to the Google API Services User Data Policy, including the Limited Use requirements.</p>
<h2>Changes and contact</h2>
<p>The operator may update these terms when the deployed service changes. Contact: CONTACT_PLACEHOLDER</p>
</section></main>"#;
