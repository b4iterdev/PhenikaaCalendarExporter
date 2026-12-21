use hmac::{Hmac, Mac};
use serde_json::{Map, Value};
use sha2::Sha256;
use std::time::{SystemTime, UNIX_EPOCH};

type HmacSha256 = Hmac<Sha256>;

pub const APP_COOKIE: &str = "phenikaa_session";
pub const GOOGLE_OAUTH_COOKIE: &str = "phenikaa_google_oauth";
pub const DEFAULT_LIFETIME_SECS: u64 = 8 * 60 * 60;

fn b64url(data: &[u8]) -> String {
    base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, data)
}

fn b64url_decode(value: &str) -> Option<Vec<u8>> {
    base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, value).ok()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// HMAC-SHA256 cookie, same shape as Python `SignedSessions`:
/// base64url(json) + "." + base64url(hmac).
#[derive(Clone)]
pub struct SignedSessions {
    secret: Vec<u8>,
    lifetime: u64,
}

impl SignedSessions {
    pub fn new(secret: impl AsRef<[u8]>) -> Self {
        Self {
            secret: secret.as_ref().to_vec(),
            lifetime: DEFAULT_LIFETIME_SECS,
        }
    }

    pub fn create(&self, claims: &Map<String, Value>, lifetime: Option<u64>) -> String {
        let mut payload = claims.clone();
        let exp = now_secs() + lifetime.unwrap_or(self.lifetime);
        payload.insert("exp".into(), Value::from(exp));
        let encoded = b64url(
            serde_json::to_vec(&Value::Object(payload))
                .unwrap_or_default()
                .as_slice(),
        );
        let mut mac = HmacSha256::new_from_slice(&self.secret).expect("hmac key");
        mac.update(encoded.as_bytes());
        let signature = b64url(&mac.finalize().into_bytes());
        format!("{encoded}.{signature}")
    }

    pub fn verify(&self, value: &str) -> Option<Map<String, Value>> {
        let (encoded, supplied) = value.split_once('.')?;
        let mut mac = HmacSha256::new_from_slice(&self.secret).ok()?;
        mac.update(encoded.as_bytes());
        let expected = b64url(&mac.finalize().into_bytes());
        if supplied.len() != expected.len()
            || supplied.bytes().zip(expected.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) != 0
        {
            return None;
        }
        let raw = b64url_decode(encoded)?;
        let value: Value = serde_json::from_slice(&raw).ok()?;
        let obj = value.as_object()?.clone();
        let exp = obj.get("exp")?.as_u64().or_else(|| obj.get("exp")?.as_i64().map(|n| n as u64))?;
        if exp <= now_secs() {
            return None;
        }
        Some(obj)
    }
}

pub fn random_token(bytes: usize) -> String {
    use rand::RngCore;
    let mut buf = vec![0u8; bytes];
    rand::rngs::OsRng.fill_bytes(&mut buf);
    b64url(&buf)
}

pub fn pkce_challenge(verifier: &str) -> String {
    use sha2::Digest;
    let digest = Sha256::digest(verifier.as_bytes());
    b64url(&digest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round_trip_and_reject_tamper() {
        let sessions = SignedSessions::new(b"test-secret");
        let mut claims = Map::new();
        claims.insert("sub".into(), json!("google:abc"));
        claims.insert("auth_mode".into(), json!("google"));
        let token = sessions.create(&claims, Some(60));
        let back = sessions.verify(&token).unwrap();
        assert_eq!(back["sub"], "google:abc");
        let mut tampered = token.clone();
        let last = tampered.pop().unwrap();
        tampered.push(if last == 'A' { 'B' } else { 'A' });
        assert!(sessions.verify(&tampered).is_none());
    }
}
