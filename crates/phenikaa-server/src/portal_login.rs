use crate::crypto::TokenVault;
use crate::db::Database;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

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
            Self::ScriptMissing(path) => write!(f, "phenikaa_login.py not found at {}", path.display()),
            Self::Spawn(err) => write!(f, "could not start the login browser: {err}"),
            Self::Failed { status, stderr } => {
                write!(f, "login browser exited {status:?}: {}", stderr.chars().take(400).collect::<String>())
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

/// Run the restored Python login script and store userId + tokenJWT on the session.
/// The script opens a browser. A container without Playwright returns `Failed`.
pub async fn capture_and_store(
    database: &Database,
    vault: &TokenVault,
    session_id: &str,
    profile_dir: &Path,
    timeout: Duration,
) -> Result<(), LoginRunError> {
    let script = script_path().ok_or_else(|| LoginRunError::ScriptMissing(PathBuf::from("phenikaa_login.py")))?;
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
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(|e| LoginRunError::BadOutput(e.to_string()))?;
    let user_id = value["userId"].as_str().unwrap_or("");
    let token = value["tokenJWT"].as_str().unwrap_or("");
    if user_id.is_empty() || token.is_empty() {
        return Err(LoginRunError::BadOutput("missing userId or tokenJWT".into()));
    }
    let fingerprint = crate::crypto::token_fingerprint(Some(token)).unwrap_or_default();
    database
        .update_session_credentials(session_id, user_id, &vault.encrypt(token), &fingerprint)
        .await
        .map_err(|e| LoginRunError::BadOutput(e.to_string()))?;
    let _ = std::fs::remove_file(&out);
    Ok(())
}
