use crate::crypto::TokenVault;
use crate::db::Database;
use crate::sync::SyncEngine;
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command as TokioCommand;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;

const VIEWPORT_WIDTH: u32 = 1280;
const VIEWPORT_HEIGHT: u32 = 860;
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
const CDP_CALL_TIMEOUT: Duration = Duration::from_secs(15);

pub fn portal_calendar_url() -> String {
    format!("{}/congsinhvien/index.aspx#lichhoc", phenikaa_core::PORTAL_BASE_URL)
}

fn find_in_path(binary: &Path) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(binary);
        if full.is_file() {
            return Some(full);
        }
    }
    None
}

pub fn chromium_binary() -> Option<PathBuf> {
    for env_key in ["PHENIKAA_CHROMIUM_BIN", "CHROMIUM_BIN"] {
        if let Some(val) = std::env::var_os(env_key) {
            let path = PathBuf::from(&val);
            if path.is_file() {
                return Some(path);
            }
            if let Some(found) = find_in_path(&path) {
                return Some(found);
            }
        }
    }
    for candidate in [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "/usr/bin/chromium",
        "/usr/bin/chromium-browser",
        "/usr/bin/google-chrome",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ] {
        let path = PathBuf::from(candidate);
        if path.is_absolute() {
            if path.is_file() {
                return Some(path);
            }
        } else if let Some(found) = find_in_path(&path) {
            return Some(found);
        }
    }
    None
}

pub fn extract_devtools_port(line: &str) -> Option<u16> {
    let marker = "DevTools listening on ws://";
    let rest = line.split_once(marker)?.1;
    let host_port = rest.split('/').next()?;
    let port_str = host_port.rsplit_once(':')?.1;
    port_str.trim().parse::<u16>().ok()
}

pub fn token_from_authorization(value: Option<&str>) -> Option<String> {
    let raw = value?;
    let stripped = raw.strip_prefix("Bearer ")?;
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

pub fn special_key_code(key: &str) -> Option<u32> {
    match key {
        "Backspace" => Some(8),
        "Tab" => Some(9),
        "Enter" => Some(13),
        "Escape" => Some(27),
        "Delete" => Some(46),
        "ArrowLeft" => Some(37),
        "ArrowUp" => Some(38),
        "ArrowRight" => Some(39),
        "ArrowDown" => Some(40),
        _ => None,
    }
}

pub fn validate_event(event: &Value) -> Option<Value> {
    let obj = event.as_object()?;
    let kind = obj.get("type")?.as_str()?;
    match kind {
        "click" => {
            let x = obj.get("x")?.as_f64()?;
            let y = obj.get("y")?.as_f64()?;
            if !x.is_finite() || !y.is_finite() {
                return None;
            }
            Some(json!({
                "type": "click",
                "x": x.clamp(0.0, 10000.0),
                "y": y.clamp(0.0, 10000.0),
            }))
        }
        "char" => {
            let key = obj.get("key")?.as_str()?;
            if key.chars().count() == 1 {
                Some(json!({ "type": "char", "key": key }))
            } else {
                None
            }
        }
        "special" => {
            let key = obj.get("key")?.as_str()?;
            if special_key_code(key).is_some() {
                Some(json!({ "type": "special", "key": key }))
            } else {
                None
            }
        }
        "insert" => {
            let text = obj.get("text")?.as_str()?;
            if !text.is_empty() && text.len() <= 512 {
                Some(json!({ "type": "insert", "text": text }))
            } else {
                None
            }
        }
        _ => None,
    }
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

#[derive(Clone)]
struct CdpClient {
    next_id: Arc<AtomicU64>,
    tx: mpsc::UnboundedSender<String>,
    pending: PendingMap,
}

impl CdpClient {
    async fn connect(ws_url: &str) -> Result<(Self, mpsc::UnboundedReceiver<(String, Value)>), String> {
        let (ws_stream, _) = tokio_tungstenite::connect_async(ws_url)
            .await
            .map_err(|e| format!("websocket connect failed: {e}"))?;
        let (mut ws_write, mut ws_read) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let (event_tx, event_rx) = mpsc::unbounded_channel::<(String, Value)>();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));

        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if ws_write.send(Message::Text(msg.into())).await.is_err() {
                    break;
                }
            }
        });

        let pending_reader = pending.clone();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = ws_read.next().await {
                let Message::Text(text) = msg else {
                    continue;
                };
                let Ok(val) = serde_json::from_str::<Value>(text.as_str()) else {
                    continue;
                };
                if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                    if let Some(sender) = pending_reader.lock().unwrap().remove(&id) {
                        if let Some(err) = val.get("error") {
                            let _ = sender.send(Err(err.to_string()));
                        } else {
                            let _ = sender.send(Ok(val.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                } else if let Some(method) = val.get("method").and_then(|v| v.as_str()) {
                    let params = val.get("params").cloned().unwrap_or(Value::Null);
                    if event_tx.send((method.to_string(), params)).is_err() {
                        break;
                    }
                }
            }
        });

        Ok((
            Self {
                next_id: Arc::new(AtomicU64::new(1)),
                tx,
                pending,
            },
            event_rx,
        ))
    }

    fn fire(&self, method: &str, params: Value) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(payload) = serde_json::to_string(&json!({
            "id": id,
            "method": method,
            "params": params,
        })) {
            let _ = self.tx.send(payload);
        }
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (res_tx, res_rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, res_tx);
        let payload = serde_json::to_string(&json!({
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|e| e.to_string())?;
        if self.tx.send(payload).is_err() {
            self.pending.lock().unwrap().remove(&id);
            return Err("cdp channel closed".into());
        }
        match tokio::time::timeout(CDP_CALL_TIMEOUT, res_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err("cdp response dropped".into()),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(format!("cdp call {method} timed out"))
            }
        }
    }
}

fn dispatch_cdp_event(cdp: &CdpClient, event: &Value) {
    let Some(kind) = event.get("type").and_then(|v| v.as_str()) else {
        return;
    };
    match kind {
        "click" => {
            let x = event["x"].as_f64().unwrap_or(0.0).clamp(0.0, 10000.0);
            let y = event["y"].as_f64().unwrap_or(0.0).clamp(0.0, 10000.0);
            for action in ["mousePressed", "mouseReleased"] {
                cdp.fire(
                    "Input.dispatchMouseEvent",
                    json!({
                        "type": action,
                        "x": x,
                        "y": y,
                        "button": "left",
                        "clickCount": 1,
                    }),
                );
            }
        }
        "char" => {
            if let Some(key) = event.get("key").and_then(|v| v.as_str()) {
                if key.chars().count() == 1 {
                    cdp.fire("Input.dispatchKeyEvent", json!({ "type": "keyDown", "text": key }));
                    cdp.fire("Input.dispatchKeyEvent", json!({ "type": "keyUp", "key": key }));
                }
            }
        }
        "special" => {
            if let Some(key) = event.get("key").and_then(|v| v.as_str()) {
                if let Some(code) = special_key_code(key) {
                    for action in ["keyDown", "keyUp"] {
                        let mut payload = json!({
                            "type": action,
                            "key": key,
                            "code": key,
                            "windowsVirtualKeyCode": code,
                            "nativeVirtualKeyCode": code,
                        });
                        if key == "Enter" && action == "keyDown" {
                            payload["text"] = json!("\r");
                            payload["unmodifiedText"] = json!("\r");
                        }
                        cdp.fire("Input.dispatchKeyEvent", payload);
                    }
                }
            }
        }
        "insert" => {
            if let Some(text) = event.get("text").and_then(|v| v.as_str()) {
                let trimmed: String = text.chars().take(512).collect();
                if !trimmed.is_empty() {
                    cdp.fire("Input.insertText", json!({ "text": trimmed }));
                }
            }
        }
        _ => {}
    }
}

async fn find_page_ws_url(port: u16) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .map_err(|e| e.to_string())?;
    let list_url = format!("http://127.0.0.1:{port}/json/list");
    for _ in 0..40 {
        if let Ok(resp) = client.get(&list_url).send().await {
            if let Ok(targets) = resp.json::<Vec<Value>>().await {
                if let Some(ws) = targets.iter().find_map(|t| {
                    (t.get("type").and_then(|v| v.as_str()) == Some("page"))
                        .then(|| t.get("webSocketDebuggerUrl").and_then(|v| v.as_str()))
                        .flatten()
                        .map(str::to_string)
                }) {
                    return Ok(ws);
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err("timed out waiting for Chromium page target".into())
}

pub struct LoginAttempt {
    frame_rx: watch::Receiver<Option<(u64, Vec<u8>)>>,
    input_tx: mpsc::UnboundedSender<Value>,
    finished: watch::Receiver<bool>,
}

impl LoginAttempt {
    pub fn subscribe_frames(&self) -> watch::Receiver<Option<(u64, Vec<u8>)>> {
        self.frame_rx.clone()
    }

    pub fn subscribe_finished(&self) -> watch::Receiver<bool> {
        self.finished.clone()
    }

    pub fn push_event(&self, ev: &Value) -> bool {
        let Some(clean) = validate_event(ev) else {
            return false;
        };
        self.input_tx.send(clean).is_ok()
    }
}

#[derive(Clone, Default)]
pub struct LoginBroker {
    attempts: Arc<Mutex<HashMap<String, Arc<LoginAttempt>>>>,
}

impl LoginBroker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get_attempt(&self, session_id: &str) -> Option<Arc<LoginAttempt>> {
        self.attempts.lock().unwrap().get(session_id).cloned()
    }

    pub fn start_stream(
        &self,
        session_id: String,
        profile_dir: PathBuf,
        database: Database,
        vault: TokenVault,
        sync_engine: Arc<SyncEngine>,
    ) -> Arc<LoginAttempt> {
        if let Some(existing) = self.get_attempt(&session_id) {
            if !*existing.finished.borrow() {
                return existing;
            }
        }
        let (frame_tx, frame_rx) = watch::channel(None);
        let (input_tx, input_rx) = mpsc::unbounded_channel::<Value>();
        let (fin_tx, fin_rx) = watch::channel(false);

        let attempt = Arc::new(LoginAttempt {
            frame_rx,
            input_tx,
            finished: fin_rx,
        });
        self.attempts
            .lock()
            .unwrap()
            .insert(session_id.clone(), attempt.clone());

        let broker = self.clone();
        tokio::spawn(async move {
            run_cdp_login(
                &session_id,
                &profile_dir,
                &database,
                &vault,
                &sync_engine,
                frame_tx,
                input_rx,
            )
            .await;
            let _ = fin_tx.send(true);
            broker.attempts.lock().unwrap().remove(&session_id);
        });

        attempt
    }
}

async fn run_cdp_login(
    session_id: &str,
    profile_dir: &Path,
    database: &Database,
    vault: &TokenVault,
    sync_engine: &Arc<SyncEngine>,
    frame_tx: watch::Sender<Option<(u64, Vec<u8>)>>,
    mut input_rx: mpsc::UnboundedReceiver<Value>,
) {
    let Some(chromium) = chromium_binary() else {
        tracing::warn!(%session_id, "chromium binary not found for streamed login");
        return;
    };
    let _ = std::fs::create_dir_all(profile_dir);
    let _ = std::fs::remove_file(profile_dir.join("DevToolsActivePort"));

    let mut cmd = TokioCommand::new(&chromium);
    cmd.arg("--headless=new")
        .arg("--remote-debugging-port=0")
        .arg("--remote-debugging-address=127.0.0.1")
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg(format!("--window-size={VIEWPORT_WIDTH},{VIEWPORT_HEIGHT}"))
        .arg("--no-sandbox")
        .arg("--disable-gpu")
        .arg("--disable-dev-shm-usage")
        .arg("--disable-blink-features=AutomationControlled")
        .arg("--disable-infobars")
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("about:blank")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);

    let Ok(mut child) = cmd.spawn() else {
        tracing::warn!(%session_id, bin = %chromium.display(), "failed to spawn chromium");
        return;
    };

    let Some(stderr) = child.stderr.take() else {
        let _ = child.kill().await;
        return;
    };
    let mut stderr_lines = BufReader::new(stderr).lines();
    let port = tokio::time::timeout(Duration::from_secs(15), async {
        while let Ok(Some(line)) = stderr_lines.next_line().await {
            if let Some(p) = extract_devtools_port(&line) {
                return Some(p);
            }
        }
        None
    })
    .await
    .ok()
    .flatten();

    tokio::spawn(async move {
        while let Ok(Some(_)) = stderr_lines.next_line().await {}
    });

    let Some(port) = port else {
        tracing::warn!(%session_id, "chromium did not report DevTools port");
        let _ = child.kill().await;
        return;
    };

    let ws_url = match find_page_ws_url(port).await {
        Ok(url) => url,
        Err(err) => {
            tracing::warn!(%session_id, %err, "failed to discover chromium page target");
            let _ = child.kill().await;
            return;
        }
    };

    let (cdp, mut event_rx) = match CdpClient::connect(&ws_url).await {
        Ok(pair) => pair,
        Err(err) => {
            tracing::warn!(%session_id, %err, "failed to connect CDP websocket");
            let _ = child.kill().await;
            return;
        }
    };

    let _ = cdp.call("Page.enable", json!({})).await;
    let _ = cdp.call("Network.enable", json!({})).await;
    let _ = cdp.call("Runtime.enable", json!({})).await;
    let _ = cdp
        .call(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": VIEWPORT_WIDTH,
                "height": VIEWPORT_HEIGHT,
                "deviceScaleFactor": 1,
                "mobile": false,
            }),
        )
        .await;
    let _ = cdp
        .call(
            "Page.startScreencast",
            json!({
                "format": "jpeg",
                "quality": 70,
                "maxWidth": VIEWPORT_WIDTH,
                "maxHeight": VIEWPORT_HEIGHT,
                "everyNthFrame": 1,
            }),
        )
        .await;
    let _ = cdp
        .call("Page.navigate", json!({ "url": portal_calendar_url() }))
        .await;

    let (cred_tx, mut cred_rx) = mpsc::unbounded_channel::<(Option<String>, Option<String>)>();
    let mut user_id: Option<String> = None;
    let mut token_jwt: Option<String> = None;
    let mut seq: u64 = 0;
    let deadline = tokio::time::Instant::now() + LOGIN_TIMEOUT;
    let mut poll = tokio::time::interval(Duration::from_millis(500));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        if let (Some(uid), Some(tok)) = (&user_id, &token_jwt) {
            let fp = crate::crypto::token_fingerprint(Some(tok)).unwrap_or_default();
            if database
                .update_session_credentials(session_id, uid, &vault.encrypt(tok), &fp)
                .await
                .is_ok()
            {
                sync_engine.request_sync(session_id).await;
            }
            break;
        }

        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                tracing::info!(%session_id, "streamed login timed out");
                break;
            }
            Some((method, params)) = event_rx.recv() => {
                match method.as_str() {
                    "Page.screencastFrame" => {
                        if let Some(sid) = params.get("sessionId").and_then(|v| v.as_i64()) {
                            cdp.fire("Page.screencastFrameAck", json!({ "sessionId": sid }));
                        }
                        if let Some(b64) = params.get("data").and_then(|v| v.as_str()) {
                            if let Ok(jpeg) = base64::engine::general_purpose::STANDARD.decode(b64) {
                                seq += 1;
                                let _ = frame_tx.send(Some((seq, jpeg)));
                            }
                        }
                    }
                    "Network.requestWillBeSent" => {
                        let url = params["request"]["url"].as_str().unwrap_or("");
                        if url.contains("/sinhvienapi3/") {
                            if let Some(headers) = params["request"]["headers"].as_object() {
                                for (k, v) in headers {
                                    if k.eq_ignore_ascii_case("authorization") {
                                        if let Some(tok) = token_from_authorization(v.as_str()) {
                                            token_jwt = Some(tok);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    "Network.responseReceived" => {
                        let url = params["response"]["url"].as_str().unwrap_or("");
                        let mime = params["response"]["mimeType"].as_str().unwrap_or("");
                        if url.contains("AXYZCLRVN") || mime.contains("html") {
                            if let Some(req_id) = params.get("requestId").and_then(|v| v.as_str()) {
                                let cdp_clone = cdp.clone();
                                let req_id = req_id.to_string();
                                let cred_tx = cred_tx.clone();
                                tokio::spawn(async move {
                                    if let Ok(body_val) = cdp_clone
                                        .call("Network.getResponseBody", json!({ "requestId": req_id }))
                                        .await
                                    {
                                        let raw = body_val.get("body").and_then(|v| v.as_str()).unwrap_or("");
                                        let is_b64 = body_val.get("base64Encoded").and_then(|v| v.as_bool()).unwrap_or(false);
                                        let html = if is_b64 {
                                            base64::engine::general_purpose::STANDARD
                                                .decode(raw)
                                                .ok()
                                                .and_then(|b| String::from_utf8(b).ok())
                                                .unwrap_or_default()
                                        } else {
                                            raw.to_string()
                                        };
                                        if html.contains("AXYZCLRVN") {
                                            if let Ok(sess) = phenikaa_core::parse_bootstrap_html(&html) {
                                                let _ = cred_tx.send((Some(sess.user_id), Some(sess.token_jwt)));
                                            }
                                        }
                                    }
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
            Some(ev) = input_rx.recv() => {
                dispatch_cdp_event(&cdp, &ev);
            }
            Some((uid, tok)) = cred_rx.recv() => {
                if let Some(u) = uid.filter(|s| !s.is_empty()) {
                    user_id = Some(u);
                }
                if let Some(t) = tok.filter(|s| !s.is_empty()) {
                    token_jwt = Some(t);
                }
            }
            _ = poll.tick() => {
                if user_id.is_none() {
                    let cdp_clone = cdp.clone();
                    let cred_tx = cred_tx.clone();
                    tokio::spawn(async move {
                        if let Ok(res) = cdp_clone
                            .call(
                                "Runtime.evaluate",
                                json!({
                                    "expression": "window.edu?.system?.userId || null",
                                    "returnByValue": true,
                                }),
                            )
                            .await
                        {
                            if let Some(uid) = res["result"]["value"].as_str().filter(|s| !s.is_empty()) {
                                let _ = cred_tx.send((Some(uid.to_string()), None));
                            }
                        }
                    });
                }
            }
        }
    }

    let _ = cdp.call("Browser.close", json!({})).await;
    let _ = child.kill().await;
    let _ = child.wait().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_devtools_port() {
        let line = "DevTools listening on ws://127.0.0.1:41234/devtools/browser/abc-123";
        assert_eq!(extract_devtools_port(line), Some(41234));
        assert_eq!(extract_devtools_port("unrelated stderr"), None);
    }

    #[test]
    fn extracts_bearer_token() {
        assert_eq!(
            token_from_authorization(Some("Bearer abc.def.ghi")),
            Some("abc.def.ghi".into())
        );
        assert_eq!(token_from_authorization(Some("Bearer   ")), None);
        assert_eq!(token_from_authorization(Some("Basic 123")), None);
        assert_eq!(token_from_authorization(None), None);
    }

    #[test]
    fn validates_ui_events() {
        let click = validate_event(&json!({"type": "click", "x": -5.0, "y": 20000.0})).unwrap();
        assert_eq!(click["x"], 0.0);
        assert_eq!(click["y"], 10000.0);
        assert!(validate_event(&json!({"type": "char", "key": "a"})).is_some());
        assert!(validate_event(&json!({"type": "char", "key": "ab"})).is_none());
        assert!(validate_event(&json!({"type": "special", "key": "Enter"})).is_some());
        assert!(validate_event(&json!({"type": "special", "key": "F12"})).is_none());
        assert!(validate_event(&json!({"type": "insert", "text": "hello"})).is_some());
        assert!(validate_event(&json!({"type": "insert", "text": ""})).is_none());
    }
}
