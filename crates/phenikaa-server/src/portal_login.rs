use crate::crypto::TokenVault;
use crate::db::Database;
use crate::sync::SyncEngine;
use base64::Engine as _;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command as TokioCommand;
use tokio::sync::{mpsc, watch};

#[derive(Debug)]
pub enum LoginRunError {
    ScriptMissing(PathBuf),
    Spawn(std::io::Error),
    Failed { status: Option<i32>, stderr: String },
    BadOutput(String),
}

impl std::fmt::Display for LoginRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ScriptMissing(path) => {
                write!(f, "phenikaa_login.py not found at {}", path.display())
            }
            Self::Spawn(err) => write!(f, "could not start the login browser: {err}"),
            Self::Failed { status, stderr } => {
                write!(
                    f,
                    "login browser exited {status:?}: {}",
                    stderr.chars().take(400).collect::<String>()
                )
            }
            Self::BadOutput(body) => write!(f, "login browser wrote no credentials: {body}"),
        }
    }
}

pub fn script_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PHENIKAA_LOGIN_SCRIPT") {
        let path = PathBuf::from(path);
        if path.is_file() {
            return Some(path);
        }
    }
    for candidate in [
        PathBuf::from("/usr/local/share/phenikaa/phenikaa_login.py"),
        PathBuf::from("phenikaa_login.py"),
    ] {
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub async fn capture_and_store(
    database: &Database,
    vault: &TokenVault,
    session_id: &str,
    profile_dir: &Path,
    timeout: Duration,
) -> Result<(), LoginRunError> {
    let script = script_path()
        .ok_or_else(|| LoginRunError::ScriptMissing(PathBuf::from("phenikaa_login.py")))?;
    let out = profile_dir.join("auth.json");
    let mut child = Command::new("python3")
        .arg(&script)
        .arg("--profile")
        .arg(profile_dir)
        .arg("--out")
        .arg(&out)
        .arg("--timeout")
        .arg(timeout.as_secs().to_string())
        .spawn()
        .map_err(LoginRunError::Spawn)?;
    let finished = tokio::task::spawn_blocking(move || child.wait())
        .await
        .map_err(|e| LoginRunError::Spawn(std::io::Error::other(e.to_string())))?
        .map_err(LoginRunError::Spawn)?;
    if !finished.success() {
        return Err(LoginRunError::Failed {
            status: finished.code(),
            stderr: String::new(),
        });
    }
    let raw = std::fs::read_to_string(&out).map_err(|e| LoginRunError::BadOutput(e.to_string()))?;
    let value: serde_json::Value =
        serde_json::from_str(&raw).map_err(|e| LoginRunError::BadOutput(e.to_string()))?;
    let user_id = value["userId"].as_str().unwrap_or("");
    let token = value["tokenJWT"].as_str().unwrap_or("");
    if user_id.is_empty() || token.is_empty() {
        return Err(LoginRunError::BadOutput(
            "missing userId or tokenJWT".into(),
        ));
    }
    let fingerprint = crate::crypto::token_fingerprint(Some(token)).unwrap_or_default();
    database
        .update_session_credentials(session_id, user_id, &vault.encrypt(token), &fingerprint)
        .await
        .map_err(|e| LoginRunError::BadOutput(e.to_string()))?;
    let _ = std::fs::remove_file(&out);
    Ok(())
}

pub fn validate_event(event: &serde_json::Value) -> Option<serde_json::Value> {
    let obj = event.as_object()?;
    let kind = obj.get("type")?.as_str()?;
    match kind {
        "click" => {
            let x = obj.get("x")?.as_f64()?;
            let y = obj.get("y")?.as_f64()?;
            Some(serde_json::json!({
                "type": "click",
                "x": x.clamp(0.0, 10000.0),
                "y": y.clamp(0.0, 10000.0),
            }))
        }
        "char" => {
            let key = obj.get("key")?.as_str()?;
            if key.chars().count() == 1 {
                Some(serde_json::json!({ "type": "char", "key": key }))
            } else {
                None
            }
        }
        "special" => {
            let key = obj.get("key")?.as_str()?;
            let allowed = [
                "Backspace",
                "Tab",
                "Enter",
                "Escape",
                "Delete",
                "ArrowLeft",
                "ArrowUp",
                "ArrowRight",
                "ArrowDown",
            ];
            if allowed.contains(&key) {
                Some(serde_json::json!({ "type": "special", "key": key }))
            } else {
                None
            }
        }
        "insert" => {
            let text = obj.get("text")?.as_str()?;
            if !text.is_empty() && text.len() <= 512 {
                Some(serde_json::json!({ "type": "insert", "text": text }))
            } else {
                None
            }
        }
        _ => None,
    }
}

pub struct LoginAttempt {
    frame_rx: watch::Receiver<Option<(u64, Vec<u8>)>>,
    input_tx: mpsc::UnboundedSender<String>,
    finished: watch::Receiver<bool>,
}

impl LoginAttempt {
    pub fn subscribe_frames(&self) -> watch::Receiver<Option<(u64, Vec<u8>)>> {
        self.frame_rx.clone()
    }

    pub fn subscribe_finished(&self) -> watch::Receiver<bool> {
        self.finished.clone()
    }

    pub fn push_event(&self, ev: &serde_json::Value) -> bool {
        let Some(clean) = validate_event(ev) else {
            return false;
        };
        let Ok(line) = serde_json::to_string(&clean) else {
            return false;
        };
        self.input_tx.send(line).is_ok()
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
        let (input_tx, mut input_rx) = mpsc::unbounded_channel::<String>();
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
            let Some(script) = script_path() else {
                tracing::warn!(%session_id, "phenikaa_login.py missing for streamed login");
                let _ = fin_tx.send(true);
                return;
            };
            let _ = std::fs::create_dir_all(&profile_dir);
            let out = profile_dir.join("auth.json");
            let mut cmd = TokioCommand::new("python3");
            cmd.arg(&script)
                .arg("--stream-stdio")
                .arg("--profile")
                .arg(&profile_dir)
                .arg("--out")
                .arg(&out)
                .arg("--timeout")
                .arg("300")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());

            let Ok(mut child) = cmd.spawn() else {
                tracing::warn!(%session_id, "failed to spawn python3 for streamed login");
                let _ = fin_tx.send(true);
                return;
            };

            if let Some(mut stdin) = child.stdin.take() {
                tokio::spawn(async move {
                    while let Some(line) = input_rx.recv().await {
                        if stdin.write_all(line.as_bytes()).await.is_err() {
                            break;
                        }
                        if stdin.write_all(b"\n").await.is_err() {
                            break;
                        }
                        let _ = stdin.flush().await;
                    }
                });
            }

            let mut seq: u64 = 0;
            if let Some(stdout) = child.stdout.take() {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) else {
                        continue;
                    };
                    if let Some(b64) = val.get("frame").and_then(|v| v.as_str()) {
                        if let Ok(jpeg) = base64::engine::general_purpose::STANDARD.decode(b64) {
                            seq += 1;
                            let _ = frame_tx.send(Some((seq, jpeg)));
                        }
                    } else if let Some(cap) = val.get("captured") {
                        let uid = cap["userId"].as_str().unwrap_or("");
                        let tok = cap["tokenJWT"].as_str().unwrap_or("");
                        if !uid.is_empty() && !tok.is_empty() {
                            let fp = crate::crypto::token_fingerprint(Some(tok)).unwrap_or_default();
                            if database
                                .update_session_credentials(&session_id, uid, &vault.encrypt(tok), &fp)
                                .await
                                .is_ok()
                            {
                                sync_engine.request_sync(&session_id).await;
                            }
                        }
                    }
                }
            }

            let _ = child.wait().await;
            let _ = std::fs::remove_file(&out);
            let _ = fin_tx.send(true);
            broker.attempts.lock().unwrap().remove(&session_id);
        });

        attempt
    }
}
