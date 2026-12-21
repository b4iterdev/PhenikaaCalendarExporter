use chrono::{Datelike, FixedOffset, Months, NaiveDate, Utc};
use std::collections::HashSet;
use std::env;
use std::path::PathBuf;

pub const DEFAULT_STATE_DIR: &str = "server-state";
pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 8416;
pub const DEFAULT_SYNC_INTERVAL_HOURS: f64 = 24.0;
pub const DEFAULT_SYNC_MIN_DELAY_MS: u64 = 3_000;
pub const DEFAULT_SYNC_JITTER_MS: u64 = 2_000;
pub const DEFAULT_SYNC_COOLDOWN_SECS: u64 = 60;
pub const DEFAULT_SYNC_MAX_QUEUE_SIZE: usize = 500;
pub const DEFAULT_SYNC_BACKOFF_BASE_SECS: u64 = 60;
pub const DEFAULT_SYNC_BACKOFF_MAX_SECS: u64 = 900;
pub const DEFAULT_ONESHOT_RATE_LIMIT_MAX: usize = 10;
pub const DEFAULT_ONESHOT_RATE_LIMIT_WINDOW_SECS: u64 = 60;
pub const DEFAULT_RANGE_START_MONTH: u32 = 8;
pub const DEFAULT_RANGE_START_DAY: u32 = 1;
pub const DEFAULT_ROLLING_MONTHS_FORWARD: u32 = 5;

pub fn rolling_window_range(today: Option<NaiveDate>) -> (NaiveDate, NaiveDate) {
    let start = today.unwrap_or_else(|| {
        let ict = FixedOffset::east_opt(7 * 3600).expect("valid +07:00 offset");
        Utc::now().with_timezone(&ict).date_naive()
    });
    let end = start
        .checked_add_months(Months::new(DEFAULT_ROLLING_MONTHS_FORWARD))
        .unwrap_or(start);
    (start, end)
}

pub fn academic_year_range(today: Option<NaiveDate>) -> (NaiveDate, NaiveDate) {
    let now = today.unwrap_or_else(|| {
        let ict = FixedOffset::east_opt(7 * 3600).expect("valid +07:00 offset");
        Utc::now().with_timezone(&ict).date_naive()
    });
    let mut start = NaiveDate::from_ymd_opt(now.year(), DEFAULT_RANGE_START_MONTH, DEFAULT_RANGE_START_DAY).unwrap();
    if now < start {
        start = NaiveDate::from_ymd_opt(now.year() - 1, DEFAULT_RANGE_START_MONTH, DEFAULT_RANGE_START_DAY).unwrap();
    }
    let end = NaiveDate::from_ymd_opt(start.year() + 1, 7, 31).unwrap();
    (start, end)
}

#[derive(Clone)]
pub struct ServerConfig {
    pub state_dir: PathBuf,
    pub host: String,
    pub port: u16,
    pub base_url: String,
    pub sync_interval_hours: f64,
    pub sync_min_delay_ms: u64,
    pub sync_jitter_ms: u64,
    pub sync_cooldown_secs: u64,
    pub sync_max_queue_size: usize,
    pub sync_backoff_base_secs: u64,
    pub sync_backoff_max_secs: u64,
    pub oneshot_rate_limit_max: usize,
    pub oneshot_rate_limit_window_secs: u64,
    pub encryption_key: String,
    pub auth_mode: String,
    pub oidc_issuer: String,
    pub oidc_client_id: String,
    pub oidc_client_secret: String,
    pub oidc_redirect_uri: String,
    pub google_client_id: String,
    pub google_client_secret: String,
    pub google_redirect_uri: String,
    pub trusted_proxies: HashSet<String>,
}

impl std::fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServerConfig")
            .field("state_dir", &self.state_dir)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("base_url", &self.base_url)
            .field("sync_interval_hours", &self.sync_interval_hours)
            .field("sync_min_delay_ms", &self.sync_min_delay_ms)
            .field("sync_jitter_ms", &self.sync_jitter_ms)
            .field("sync_cooldown_secs", &self.sync_cooldown_secs)
            .field("sync_max_queue_size", &self.sync_max_queue_size)
            .field("sync_backoff_base_secs", &self.sync_backoff_base_secs)
            .field("sync_backoff_max_secs", &self.sync_backoff_max_secs)
            .field("oneshot_rate_limit_max", &self.oneshot_rate_limit_max)
            .field(
                "oneshot_rate_limit_window_secs",
                &self.oneshot_rate_limit_window_secs,
            )
            .field(
                "encryption_key",
                if self.encryption_key.is_empty() { &"" } else { &"[REDACTED]" },
            )
            .field("auth_mode", &self.auth_mode)
            .field("oidc_issuer", &self.oidc_issuer)
            .field("oidc_client_id", &self.oidc_client_id)
            .field(
                "oidc_client_secret",
                if self.oidc_client_secret.is_empty() { &"" } else { &"[REDACTED]" },
            )
            .field("oidc_redirect_uri", &self.oidc_redirect_uri)
            .field("google_client_id", &self.google_client_id)
            .field(
                "google_client_secret",
                if self.google_client_secret.is_empty() { &"" } else { &"[REDACTED]" },
            )
            .field("google_redirect_uri", &self.google_redirect_uri)
            .field("trusted_proxies", &self.trusted_proxies)
            .finish()
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self::from_env()
    }
}

impl ServerConfig {
    pub fn from_env() -> Self {
        let state_dir = PathBuf::from(
            env::var("PHENIKAA_SERVER_STATE").unwrap_or_else(|_| DEFAULT_STATE_DIR.to_string()),
        );
        let host = env::var("PHENIKAA_SERVER_HOST").unwrap_or_else(|_| DEFAULT_HOST.to_string());
        let port = env::var("PHENIKAA_SERVER_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(DEFAULT_PORT);
        let base_url = env::var("PHENIKAA_SERVER_BASE_URL").unwrap_or_default();
        let sync_interval_hours = env::var("PHENIKAA_SERVER_SYNC_INTERVAL_HOURS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(DEFAULT_SYNC_INTERVAL_HOURS);
        let sync_min_delay_ms = env::var("PHENIKAA_SYNC_MIN_DELAY_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(DEFAULT_SYNC_MIN_DELAY_MS);
        let sync_jitter_ms = env::var("PHENIKAA_SYNC_JITTER_MS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(DEFAULT_SYNC_JITTER_MS);
        let sync_cooldown_secs = env::var("PHENIKAA_SYNC_COOLDOWN_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(DEFAULT_SYNC_COOLDOWN_SECS);
        let sync_max_queue_size = env::var("PHENIKAA_SYNC_MAX_QUEUE_SIZE")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(DEFAULT_SYNC_MAX_QUEUE_SIZE)
            .max(1);
        let sync_backoff_base_secs = env::var("PHENIKAA_SYNC_BACKOFF_BASE_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(DEFAULT_SYNC_BACKOFF_BASE_SECS);
        let sync_backoff_max_secs = env::var("PHENIKAA_SYNC_BACKOFF_MAX_SECS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(DEFAULT_SYNC_BACKOFF_MAX_SECS)
            .max(sync_backoff_base_secs);
        let oneshot_rate_limit_max = env::var("PHENIKAA_ONESHOT_RATE_LIMIT_MAX")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(DEFAULT_ONESHOT_RATE_LIMIT_MAX)
            .max(1);
        let oneshot_rate_limit_window_secs = env::var("PHENIKAA_ONESHOT_RATE_LIMIT_WINDOW_SECS")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(DEFAULT_ONESHOT_RATE_LIMIT_WINDOW_SECS)
            .max(1);
        let encryption_key = env::var("PHENIKAA_SERVER_KEY").unwrap_or_default();
        let auth_mode = env::var("PHENIKAA_SERVER_AUTH").unwrap_or_else(|_| "oidc".to_string());
        let oidc_issuer = env::var("PHENIKAA_OIDC_ISSUER").unwrap_or_default();
        let oidc_client_id = env::var("PHENIKAA_OIDC_CLIENT_ID").unwrap_or_default();
        let oidc_client_secret = env::var("PHENIKAA_OIDC_CLIENT_SECRET").unwrap_or_default();
        let oidc_redirect_uri = env::var("PHENIKAA_OIDC_REDIRECT_URI").unwrap_or_default();
        let google_client_id = env::var("PHENIKAA_GOOGLE_CLIENT_ID").unwrap_or_default();
        let google_client_secret = env::var("PHENIKAA_GOOGLE_CLIENT_SECRET").unwrap_or_default();
        let google_redirect_uri = env::var("PHENIKAA_GOOGLE_REDIRECT_URI").unwrap_or_default();

        let proxies_raw = env::var("PHENIKAA_SERVER_TRUSTED_PROXIES")
            .unwrap_or_else(|_| "127.0.0.1,::1".to_string());
        let trusted_proxies = proxies_raw
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        Self {
            state_dir,
            host,
            port,
            base_url,
            sync_interval_hours,
            sync_min_delay_ms,
            sync_jitter_ms,
            sync_cooldown_secs,
            sync_max_queue_size,
            sync_backoff_base_secs,
            sync_backoff_max_secs,
            oneshot_rate_limit_max,
            oneshot_rate_limit_window_secs,
            encryption_key,
            auth_mode,
            oidc_issuer,
            oidc_client_id,
            oidc_client_secret,
            oidc_redirect_uri,
            google_client_id,
            google_client_secret,
            google_redirect_uri,
            trusted_proxies,
        }
    }

    pub fn db_path(&self) -> PathBuf {
        self.state_dir.join("server.db")
    }

    pub fn key_path(&self) -> PathBuf {
        self.state_dir.join("secret.key")
    }

    pub fn exports_dir(&self) -> PathBuf {
        self.state_dir.join("exports")
    }

    pub fn ensure_dirs(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.state_dir)?;
        std::fs::create_dir_all(self.exports_dir())?;
        Ok(())
    }

    pub fn google_oauth_configured(&self) -> bool {
        !self.google_client_id.is_empty()
            && !self.google_client_secret.is_empty()
            && !self.google_redirect_uri.is_empty()
    }

    pub fn public_dashboard_url(&self) -> Option<String> {
        let base = self.base_url.trim().trim_end_matches('/');
        if !base.is_empty() {
            return Some(format!("{base}/dashboard"));
        }
        for candidate in [&self.oidc_redirect_uri, &self.google_redirect_uri] {
            let trimmed = candidate.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(parsed) = reqwest::Url::parse(trimmed) {
                if matches!(parsed.scheme(), "http" | "https") {
                    if let Some(host) = parsed.host_str() {
                        let origin = match parsed.port() {
                            Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                            None => format!("{}://{host}", parsed.scheme()),
                        };
                        return Some(format!("{origin}/dashboard"));
                    }
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_queue_pacing_config() {
        let cfg = ServerConfig::from_env();
        assert_eq!(cfg.sync_min_delay_ms, DEFAULT_SYNC_MIN_DELAY_MS);
        assert_eq!(cfg.sync_jitter_ms, DEFAULT_SYNC_JITTER_MS);
        assert_eq!(cfg.sync_cooldown_secs, DEFAULT_SYNC_COOLDOWN_SECS);
        assert_eq!(cfg.sync_max_queue_size, DEFAULT_SYNC_MAX_QUEUE_SIZE);
        assert_eq!(cfg.sync_backoff_base_secs, DEFAULT_SYNC_BACKOFF_BASE_SECS);
        assert_eq!(cfg.sync_backoff_max_secs, DEFAULT_SYNC_BACKOFF_MAX_SECS);
    }

    #[test]
    fn test_rolling_window_range_handles_month_ends_and_leap_years() {
        let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();

        assert_eq!(
            rolling_window_range(Some(d(2026, 12, 21))),
            (d(2026, 12, 21), d(2027, 5, 21))
        );
        // Jan 31 + 5 months -> Jun 30 (clamped)
        assert_eq!(
            rolling_window_range(Some(d(2026, 1, 31))),
            (d(2026, 1, 31), d(2026, 6, 30))
        );
        // Sep 30 + 5 months -> Feb 28 (non-leap) and Feb 29 (leap)
        assert_eq!(
            rolling_window_range(Some(d(2026, 9, 30))),
            (d(2026, 9, 30), d(2027, 2, 28))
        );
        assert_eq!(
            rolling_window_range(Some(d(2027, 9, 30))),
            (d(2027, 9, 30), d(2028, 2, 29))
        );
    }
}
