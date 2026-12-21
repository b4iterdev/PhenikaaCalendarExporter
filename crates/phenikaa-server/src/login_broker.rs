use crate::config::ServerConfig;
use crate::crypto::{token_fingerprint, TokenVault};
use crate::db::Database;
use crate::sync::{encode_eduone_credentials, SyncEngine};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use phenikaa_core::EduOneSession;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, watch, Mutex};
use tokio_tungstenite::tungstenite::Message;

pub const EDUONE_PORTAL_CALENDAR_URL: &str =
    "https://student.eduone.edu.vn/feat/student/trainings/student-calendar";
const LOGIN_TIMEOUT_SECS: u64 = 300;
const MAX_INSERT_CHARS: usize = 1024;
const MAX_CONCURRENT_LOGINS: usize = 3;

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LoginState {
    Idle,
    Starting,
    Streaming,
    Completed,
    Failed { error: String },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RawBrokerEvent {
    Click { x: f64, y: f64 },
    Char { key: String },
    Special { key: String },
    Insert { text: String },
}

#[derive(Clone, Debug, PartialEq)]
pub enum ValidatedEvent {
    Click { x: f64, y: f64 },
    Char(String),
    Special { key: String, code: u32 },
    Insert(String),
}

pub fn special_key_code(key: &str) -> Option<u32> {
    match key {
        "Enter" => Some(13),
        "Tab" => Some(9),
        "Backspace" => Some(8),
        "Delete" => Some(46),
        "Escape" => Some(27),
        "ArrowLeft" => Some(37),
        "ArrowUp" => Some(38),
        "ArrowRight" => Some(39),
        "ArrowDown" => Some(40),
        "Home" => Some(36),
        "End" => Some(35),
        "PageUp" => Some(33),
        "PageDown" => Some(34),
        _ => None,
    }
}

pub fn validate_event(ev: RawBrokerEvent) -> Option<ValidatedEvent> {
    match ev {
        RawBrokerEvent::Click { x, y } if x.is_finite() && y.is_finite() => {
            Some(ValidatedEvent::Click {
                x: x.clamp(0.0, 10000.0),
                y: y.clamp(0.0, 10000.0),
            })
        }
        RawBrokerEvent::Char { key } if key.chars().count() == 1 => {
            Some(ValidatedEvent::Char(key))
        }
        RawBrokerEvent::Special { key } => {
            special_key_code(&key).map(|code| ValidatedEvent::Special { key, code })
        }
        RawBrokerEvent::Insert { text }
            if !text.is_empty() && text.chars().count() <= MAX_INSERT_CHARS =>
        {
            Some(ValidatedEvent::Insert(text))
        }
        _ => None,
    }
}

fn find_chromium_binary() -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("PHENIKAA_CHROMIUM_BIN") {
        let p = PathBuf::from(custom.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let candidates = [
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "/snap/bin/chromium",
    ];
    for c in candidates {
        let p = PathBuf::from(c);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            for bin in ["chromium", "chromium-browser", "google-chrome", "google-chrome-stable"] {
                let p = dir.join(bin);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let pw_root = PathBuf::from(home).join(".cache/ms-playwright");
        if let Ok(entries) = std::fs::read_dir(pw_root) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with("chromium-") {
                    let chrome = entry.path().join("chrome-linux/chrome");
                    if chrome.is_file() {
                        return Some(chrome);
                    }
                }
            }
        }
    }
    None
}

struct ActiveLogin {
    state_rx: watch::Receiver<LoginState>,
    frame_rx: watch::Receiver<Option<Vec<u8>>>,
    event_tx: mpsc::Sender<ValidatedEvent>,
    cancel_tx: watch::Sender<bool>,
}

#[derive(Clone)]
pub struct LoginBroker {
    config: ServerConfig,
    database: Database,
    vault: TokenVault,
    sync_engine: Arc<SyncEngine>,
    active: Arc<Mutex<HashMap<String, ActiveLogin>>>,
}

impl LoginBroker {
    pub fn new(
        config: ServerConfig,
        database: Database,
        vault: TokenVault,
        sync_engine: Arc<SyncEngine>,
    ) -> Self {
        Self {
            config,
            database,
            vault,
            sync_engine,
            active: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn start_login(&self, session_id: &str) {
        let mut map = self.active.lock().await;
        if let Some(existing) = map.get(session_id) {
            let st = existing.state_rx.borrow().clone();
            if matches!(st, LoginState::Starting | LoginState::Streaming) {
                return;
            }
            let _ = existing.cancel_tx.send(true);
        }

        let active_count = map
            .iter()
            .filter(|(k, v)| {
                k.as_str() != session_id
                    && matches!(
                        *v.state_rx.borrow(),
                        LoginState::Starting | LoginState::Streaming
                    )
            })
            .count();
        if active_count >= MAX_CONCURRENT_LOGINS {
            let (state_tx, state_rx) = watch::channel(LoginState::Failed {
                error: "Too many active login browsers; please try again shortly.".to_string(),
            });
            let (_frame_tx, frame_rx) = watch::channel::<Option<Vec<u8>>>(None);
            let (event_tx, _event_rx) = mpsc::channel::<ValidatedEvent>(1);
            let (cancel_tx, _cancel_rx) = watch::channel(true);
            drop(state_tx);
            map.insert(
                session_id.to_string(),
                ActiveLogin {
                    state_rx,
                    frame_rx,
                    event_tx,
                    cancel_tx,
                },
            );
            return;
        }

        let (state_tx, state_rx) = watch::channel(LoginState::Starting);
        let (frame_tx, frame_rx) = watch::channel::<Option<Vec<u8>>>(None);
        let (event_tx, event_rx) = mpsc::channel::<ValidatedEvent>(128);
        let (cancel_tx, cancel_rx) = watch::channel(false);

        map.insert(
            session_id.to_string(),
            ActiveLogin {
                state_rx,
                frame_rx,
                event_tx,
                cancel_tx,
            },
        );
        drop(map);

        let sid = session_id.to_string();
        let config = self.config.clone();
        let database = self.database.clone();
        let vault = self.vault.clone();
        let sync_engine = self.sync_engine.clone();

        tokio::spawn(async move {
            let res = run_cdp_login_session(
                &sid,
                &config,
                state_tx.clone(),
                frame_tx,
                event_rx,
                cancel_rx,
            )
            .await;

            match res {
                Ok(mut captured) => {
                    let _ = phenikaa_core::ensure_student_token(&mut captured, None, None).await;
                    match encode_eduone_credentials(&captured) {
                        Ok(stored) => {
                            let encrypted = vault.encrypt(&stored);
                            let fp = token_fingerprint(Some(&captured.access_token)).unwrap_or_default();
                            let profile_id = captured.profile_id.as_deref().unwrap_or("student");
                            if let Err(e) = database
                                .update_session_credentials(&sid, profile_id, &encrypted, &fp)
                                .await
                            {
                                let _ = state_tx.send(LoginState::Failed {
                                    error: format!("Failed to save session credentials: {e}"),
                                });
                                return;
                            }
                            let _ = sync_engine
                                .request_sync_with_reason(&sid, crate::sync::SyncReason::Login)
                                .await;
                            let _ = state_tx.send(LoginState::Completed);
                        }
                        Err(e) => {
                            let _ = state_tx.send(LoginState::Failed {
                                error: format!("Credential encoding failed: {e}"),
                            });
                        }
                    }
                }
                Err(err_msg) => {
                    let _ = state_tx.send(LoginState::Failed { error: err_msg });
                }
            }
        });
    }

    pub async fn get_state(&self, session_id: &str) -> LoginState {
        let map = self.active.lock().await;
        map.get(session_id)
            .map(|a| a.state_rx.borrow().clone())
            .unwrap_or(LoginState::Idle)
    }

    pub async fn subscribe_frames(
        &self,
        session_id: &str,
    ) -> Option<watch::Receiver<Option<Vec<u8>>>> {
        let map = self.active.lock().await;
        map.get(session_id).map(|a| a.frame_rx.clone())
    }

    pub async fn send_event(&self, session_id: &str, ev: ValidatedEvent) -> bool {
        let tx = {
            let map = self.active.lock().await;
            map.get(session_id).map(|a| a.event_tx.clone())
        };
        if let Some(tx) = tx {
            tx.try_send(ev).is_ok()
        } else {
            false
        }
    }
}

async fn run_cdp_login_session(
    session_id: &str,
    config: &ServerConfig,
    state_tx: watch::Sender<LoginState>,
    frame_tx: watch::Sender<Option<Vec<u8>>>,
    mut event_rx: mpsc::Receiver<ValidatedEvent>,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<EduOneSession, String> {
    let chrome_bin = find_chromium_binary().ok_or_else(|| {
        "Chromium is not installed on this server. Install chromium or set PHENIKAA_CHROMIUM_BIN."
            .to_string()
    })?;

    let attempt_id = uuid::Uuid::new_v4().simple().to_string();
    let profile_dir = config
        .state_dir
        .join("browser-profiles")
        .join(format!("{session_id}-{attempt_id}"));
    std::fs::create_dir_all(&profile_dir).map_err(|e| format!("profile dir error: {e}"))?;

    struct ProfileDirGuard(PathBuf);
    impl Drop for ProfileDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _profile_guard = ProfileDirGuard(profile_dir.clone());

    let mut child = Command::new(&chrome_bin)
        .arg("--headless=new")
        .arg("--no-sandbox")
        .arg("--disable-gpu")
        .arg("--disable-dev-shm-usage")
        .arg("--disable-blink-features=AutomationControlled")
        .arg("--window-size=1280,800")
        .arg("--remote-debugging-port=0")
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg(EDUONE_PORTAL_CALENDAR_URL)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("failed to launch Chromium ({}): {e}", chrome_bin.display()))?;

    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "Chromium stderr unavailable".to_string())?;
    let mut reader = BufReader::new(stderr).lines();

    // Wait up to 15s for DevTools listening URL
    let devtools_ws = tokio::time::timeout(Duration::from_secs(15), async {
        while let Ok(Some(line)) = reader.next_line().await {
            if let Some(idx) = line.find("ws://") {
                return Some(line[idx..].trim().to_string());
            }
        }
        None
    })
    .await
    .map_err(|_| "Timed out waiting for Chromium DevTools endpoint".to_string())?
    .ok_or_else(|| "Chromium exited before exposing DevTools".to_string())?;

    // Extract host:port to query /json/list for the page target WebSocket URL
    let port_part = devtools_ws
        .trim_start_matches("ws://")
        .split('/')
        .next()
        .ok_or_else(|| "Invalid DevTools URL".to_string())?;
    let list_url = format!("http://{port_part}/json/list");

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;

    let mut page_ws_url = None;
    for _ in 0..20 {
        if let Ok(resp) = http.get(&list_url).send().await {
            if let Ok(targets) = resp.json::<Vec<serde_json::Value>>().await {
                for t in targets {
                    if t["type"].as_str() == Some("page") {
                        if let Some(ws) = t["webSocketDebuggerUrl"].as_str() {
                            page_ws_url = Some(ws.to_string());
                            break;
                        }
                    }
                }
            }
        }
        if page_ws_url.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    let page_ws_url = page_ws_url.ok_or_else(|| "No Chromium page target found".to_string())?;
    let (ws_stream, _) = tokio_tungstenite::connect_async(&page_ws_url)
        .await
        .map_err(|e| format!("CDP WebSocket connect failed: {e}"))?;
    let (mut ws_tx, mut ws_rx) = ws_stream.split();

    let mut next_id: u64 = 1;

    async fn send_cdp<S>(
        tx: &mut S,
        id: &mut u64,
        method: &str,
        params: serde_json::Value,
    ) -> Result<u64, String>
    where
        S: futures_util::Sink<Message> + Unpin,
        S::Error: std::fmt::Display,
    {
        let cur = *id;
        *id += 1;
        let payload = serde_json::json!({ "id": cur, "method": method, "params": params });
        tx.send(Message::Text(payload.to_string().into()))
            .await
            .map_err(|e| format!("CDP send error: {e}"))?;
        Ok(cur)
    }

    send_cdp(&mut ws_tx, &mut next_id, "Page.enable", serde_json::json!({})).await?;
    send_cdp(&mut ws_tx, &mut next_id, "Network.enable", serde_json::json!({})).await?;
    send_cdp(&mut ws_tx, &mut next_id, "Runtime.enable", serde_json::json!({})).await?;
    send_cdp(
        &mut ws_tx,
        &mut next_id,
        "Emulation.setDeviceMetricsOverride",
        serde_json::json!({
            "width": 1280,
            "height": 800,
            "deviceScaleFactor": 1,
            "mobile": false
        }),
    )
    .await?;
    send_cdp(
        &mut ws_tx,
        &mut next_id,
        "Page.startScreencast",
        serde_json::json!({
            "format": "jpeg",
            "quality": 75,
            "maxWidth": 1280,
            "maxHeight": 800
        }),
    )
    .await?;

    let _ = state_tx.send(LoginState::Streaming);

    let deadline = Instant::now() + Duration::from_secs(LOGIN_TIMEOUT_SECS);
    let mut poll_tick = tokio::time::interval(Duration::from_millis(900));
    let mut eval_req_id: Option<u64> = None;
    let mut captured_access: Option<String> = None;
    let mut captured_refresh: Option<String> = None;
    let mut access_captured_at: Option<Instant> = None;
    const REFRESH_TOKEN_GRACE: Duration = Duration::from_secs(5);

    loop {
        if let Some(ref acc) = captured_access {
            if captured_refresh.is_some()
                || access_captured_at.is_some_and(|t| t.elapsed() >= REFRESH_TOKEN_GRACE)
            {
                let _ = child.kill().await;
                return Ok(EduOneSession {
                    access_token: acc.clone(),
                    refresh_token: captured_refresh,
                    profile_id: None,
                    student_profile_info_ids: Vec::new(),
                    extra: Default::default(),
                });
            }
        }
        if Instant::now() >= deadline {
            let _ = child.kill().await;
            return Err("Sign-in timed out after 5 minutes. Try again.".to_string());
        }

        tokio::select! {
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    let _ = child.kill().await;
                    return Err("Login session cancelled".to_string());
                }
            }
            _ = poll_tick.tick() => {
                let expr = r#"(() => {
                    const getCookie = (name) => {
                        const m = document.cookie.match(new RegExp('(?:^|; )' + name + '=([^;]*)'));
                        return m ? decodeURIComponent(m[1]) : '';
                    };
                    const acc = sessionStorage.getItem('active_access_token')
                        || getCookie('active_student_access_token')
                        || getCookie('access_token')
                        || localStorage.getItem('active_access_token')
                        || '';
                    const ref = sessionStorage.getItem('active_refresh_token')
                        || getCookie('active_student_refresh_token')
                        || getCookie('refresh_token')
                        || localStorage.getItem('active_refresh_token')
                        || '';
                    return JSON.stringify({ access_token: acc, refresh_token: ref });
                })()"#;
                if let Ok(id) = send_cdp(
                    &mut ws_tx,
                    &mut next_id,
                    "Runtime.evaluate",
                    serde_json::json!({ "expression": expr, "returnByValue": true }),
                ).await {
                    eval_req_id = Some(id);
                }
            }
            maybe_ev = event_rx.recv() => {
                if let Some(ev) = maybe_ev {
                    match ev {
                        ValidatedEvent::Click { x, y } => {
                            let _ = send_cdp(&mut ws_tx, &mut next_id, "Input.dispatchMouseEvent", serde_json::json!({
                                "type": "mousePressed", "x": x, "y": y, "button": "left", "clickCount": 1
                            })).await;
                            let _ = send_cdp(&mut ws_tx, &mut next_id, "Input.dispatchMouseEvent", serde_json::json!({
                                "type": "mouseReleased", "x": x, "y": y, "button": "left", "clickCount": 1
                            })).await;
                        }
                        ValidatedEvent::Char(ch) => {
                            let _ = send_cdp(&mut ws_tx, &mut next_id, "Input.dispatchKeyEvent", serde_json::json!({
                                "type": "keyDown", "text": ch
                            })).await;
                            let _ = send_cdp(&mut ws_tx, &mut next_id, "Input.dispatchKeyEvent", serde_json::json!({
                                "type": "keyUp", "text": ch
                            })).await;
                        }
                        ValidatedEvent::Special { key, code } => {
                            let _ = send_cdp(&mut ws_tx, &mut next_id, "Input.dispatchKeyEvent", serde_json::json!({
                                "type": "keyDown", "key": key, "code": key, "windowsVirtualKeyCode": code, "nativeVirtualKeyCode": code
                            })).await;
                            let _ = send_cdp(&mut ws_tx, &mut next_id, "Input.dispatchKeyEvent", serde_json::json!({
                                "type": "keyUp", "key": key, "code": key, "windowsVirtualKeyCode": code, "nativeVirtualKeyCode": code
                            })).await;
                        }
                        ValidatedEvent::Insert(text) => {
                            let _ = send_cdp(&mut ws_tx, &mut next_id, "Input.insertText", serde_json::json!({
                                "text": text
                            })).await;
                        }
                    }
                }
            }
            maybe_msg = ws_rx.next() => {
                let Some(Ok(msg)) = maybe_msg else {
                    let _ = child.kill().await;
                    return Err("Browser connection closed before sign-in completed".to_string());
                };
                if let Message::Text(txt) = msg {
                    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
                        // Screencast frame
                        if v["method"].as_str() == Some("Page.screencastFrame") {
                            if let Some(b64) = v["params"]["data"].as_str() {
                                if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                                    let _ = frame_tx.send(Some(bytes));
                                }
                            }
                            if let Some(sf_id) = v["params"]["sessionId"].as_i64() {
                                let _ = send_cdp(
                                    &mut ws_tx,
                                    &mut next_id,
                                    "Page.screencastFrameAck",
                                    serde_json::json!({ "sessionId": sf_id }),
                                ).await;
                            }
                        }

                        // Passive capture from EduOne API request or response headers
                        let net_headers = match v["method"].as_str() {
                            Some("Network.requestWillBeSent") => {
                                let url = v["params"]["request"]["url"].as_str().unwrap_or("");
                                let is_eduone_api = reqwest::Url::parse(url).ok().is_some_and(|u| {
                                    u.scheme() == "https"
                                        && u.host_str() == Some("eduone.edu.vn")
                                        && u.path().starts_with("/api/")
                                });
                                if is_eduone_api {
                                    v["params"]["request"]["headers"].as_object()
                                } else {
                                    None
                                }
                            }
                            Some("Network.responseReceived") => {
                                let url = v["params"]["response"]["url"].as_str().unwrap_or("");
                                let is_eduone_api = reqwest::Url::parse(url).ok().is_some_and(|u| {
                                    u.scheme() == "https"
                                        && u.host_str() == Some("eduone.edu.vn")
                                        && u.path().starts_with("/api/")
                                });
                                if is_eduone_api {
                                    v["params"]["response"]["headers"].as_object()
                                } else {
                                    None
                                }
                            }
                            _ => None,
                        };
                        if let Some(hdrs) = net_headers {
                            for (k, val) in hdrs {
                                if k.eq_ignore_ascii_case("x-access-token") {
                                    if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                                        captured_access = Some(s.to_string());
                                        access_captured_at.get_or_insert_with(Instant::now);
                                    }
                                }
                                if k.eq_ignore_ascii_case("x-refresh-token") {
                                    if let Some(s) = val.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                                        captured_refresh = Some(s.to_string());
                                    }
                                }
                            }
                        }

                        // Passive capture from sessionStorage / cookie poll
                        if eval_req_id.is_some() && v["id"].as_u64() == eval_req_id {
                            if let Some(raw_json) = v["result"]["result"]["value"].as_str() {
                                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw_json) {
                                    let acc = parsed["access_token"].as_str().unwrap_or("").trim();
                                    let refr = parsed["refresh_token"].as_str().unwrap_or("").trim();
                                    if !acc.is_empty() {
                                        captured_access = Some(acc.to_string());
                                        access_captured_at.get_or_insert_with(Instant::now);
                                    }
                                    if !refr.is_empty() {
                                        captured_refresh = Some(refr.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_event_bounds_and_keys() {
        assert_eq!(
            validate_event(RawBrokerEvent::Click { x: -10.0, y: 20000.0 }),
            Some(ValidatedEvent::Click { x: 0.0, y: 10000.0 })
        );
        assert_eq!(
            validate_event(RawBrokerEvent::Char { key: "a".into() }),
            Some(ValidatedEvent::Char("a".into()))
        );
        assert_eq!(validate_event(RawBrokerEvent::Char { key: "ab".into() }), None);
        assert_eq!(
            validate_event(RawBrokerEvent::Special { key: "Enter".into() }),
            Some(ValidatedEvent::Special { key: "Enter".into(), code: 13 })
        );
        assert_eq!(validate_event(RawBrokerEvent::Special { key: "F12".into() }), None);
        assert_eq!(validate_event(RawBrokerEvent::Insert { text: "".into() }), None);
    }
}
