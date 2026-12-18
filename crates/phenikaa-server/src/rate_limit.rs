use axum::http::HeaderMap;
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_TRACKED_KEYS: usize = 10_000;

/// Sliding-window per-IP rate limiter with bounded memory.
pub struct IpRateLimiter {
    max_requests: usize,
    window: Duration,
    buckets: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl IpRateLimiter {
    pub fn new(max_requests: usize, window_secs: u64) -> Self {
        Self {
            max_requests: max_requests.max(1),
            window: Duration::from_secs(window_secs.max(1)),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Checks and records a request for `key`. Returns `Err(retry_after_secs)` when limited.
    pub fn check(&self, key: &str) -> Result<(), u64> {
        let now = Instant::now();
        let mut buckets = self.buckets.lock().unwrap_or_else(|e| e.into_inner());

        // Opportunistically prune expired keys if the map grows large
        if buckets.len() >= MAX_TRACKED_KEYS {
            buckets.retain(|_, q| {
                while q.front().is_some_and(|ts| now.duration_since(*ts) >= self.window) {
                    q.pop_front();
                }
                !q.is_empty()
            });
            // If still at capacity under an IP-spoofing flood, reject new unknown keys
            if buckets.len() >= MAX_TRACKED_KEYS && !buckets.contains_key(key) {
                return Err(self.window.as_secs().max(1));
            }
        }

        let entry = buckets.entry(key.to_string()).or_default();
        while entry
            .front()
            .is_some_and(|ts| now.duration_since(*ts) >= self.window)
        {
            entry.pop_front();
        }

        if entry.len() >= self.max_requests {
            let retry_after = entry
                .front()
                .map(|oldest| {
                    let elapsed = now.duration_since(*oldest);
                    self.window.saturating_sub(elapsed).as_secs().max(1)
                })
                .unwrap_or_else(|| self.window.as_secs().max(1));
            return Err(retry_after);
        }

        entry.push_back(now);
        Ok(())
    }
}

/// Extracts client IP safely: trusts `X-Forwarded-For` / `X-Real-Ip` only when `peer_ip` is in
/// `trusted_proxies` (or when `peer_ip` is absent in in-process `oneshot` tests).
pub fn extract_client_ip(
    headers: &HeaderMap,
    peer_ip: Option<IpAddr>,
    trusted_proxies: &HashSet<String>,
) -> String {
    let trust_forwarded = match peer_ip {
        Some(ip) => trusted_proxies.contains(&ip.to_string()),
        None => true,
    };

    if trust_forwarded {
        if let Some(xff) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            if let Some(first) = xff.split(',').next().map(str::trim).filter(|s| !s.is_empty()) {
                return first.to_string();
            }
        }
        if let Some(real_ip) = headers
            .get("x-real-ip")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return real_ip.to_string();
        }
    }

    peer_ip
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "local".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn test_ip_rate_limiter_enforces_limit_per_key() {
        let limiter = IpRateLimiter::new(2, 60);
        assert!(limiter.check("1.2.3.4").is_ok());
        assert!(limiter.check("1.2.3.4").is_ok());
        assert!(limiter.check("1.2.3.4").is_err());
        // Different IP has its own bucket
        assert!(limiter.check("5.6.7.8").is_ok());
    }

    #[test]
    fn test_extract_client_ip_ignores_spoofed_xff_from_untrusted_peer() {
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("9.9.9.9"));
        let mut trusted = HashSet::new();
        trusted.insert("127.0.0.1".to_string());

        let untrusted_peer: IpAddr = "203.0.113.5".parse().unwrap();
        assert_eq!(
            extract_client_ip(&headers, Some(untrusted_peer), &trusted),
            "203.0.113.5"
        );

        let trusted_peer: IpAddr = "127.0.0.1".parse().unwrap();
        assert_eq!(
            extract_client_ip(&headers, Some(trusted_peer), &trusted),
            "9.9.9.9"
        );
    }
}
