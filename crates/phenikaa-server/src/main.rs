use chrono::{Datelike, NaiveDate, Weekday};
use phenikaa_server::config::ServerConfig;
use phenikaa_server::crypto::{load_or_create_key, TokenVault};
use phenikaa_server::db::Database;
use phenikaa_server::google::{
    migration_notice_description, validate_notice_site_url, MIGRATION_NOTICE_SUMMARY,
    TEST_EVENT_DESCRIPTION, TEST_EVENT_SUMMARY,
};
use phenikaa_server::sync::SyncEngine;
use phenikaa_server::web::create_app;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

struct NoticeArgs {
    friday: NaiveDate,
    site_url: Option<String>,
    cutoff: Option<String>,
    dry_run: bool,
    delay_ms: u64,
}

fn parse_notice_args(args: &[String]) -> Result<NoticeArgs, String> {
    let mut friday: Option<NaiveDate> = None;
    let mut site_url: Option<String> = None;
    let mut cutoff: Option<String> = None;
    let mut dry_run = false;
    let mut delay_ms: u64 = 300;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--friday" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--friday requires YYYY-MM-DD".to_string())?;
                let parsed = NaiveDate::parse_from_str(val, "%Y-%m-%d")
                    .map_err(|_| format!("invalid --friday date '{val}', expected YYYY-MM-DD"))?;
                if parsed.weekday() != Weekday::Fri {
                    return Err(format!(
                        "--friday date '{val}' is a {:?}, not a Friday",
                        parsed.weekday()
                    ));
                }
                friday = Some(parsed);
                i += 2;
            }
            "--site-url" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--site-url requires a URL".to_string())?;
                site_url = Some(val.clone());
                i += 2;
            }
            "--cutoff" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--cutoff requires an RFC3339 timestamp".to_string())?;
                chrono::DateTime::parse_from_rfc3339(val).map_err(|_| {
                    format!("invalid --cutoff timestamp '{val}', expected RFC3339 (e.g. 2026-12-12T00:00:00Z)")
                })?;
                cutoff = Some(val.clone());
                i += 2;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--delay-ms" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--delay-ms requires an integer".to_string())?;
                delay_ms = val
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --delay-ms '{val}'"))?;
                i += 2;
            }
            "--help" | "-h" => {
                return Err(
                    "Usage: phenikaa-server send-migration-notice --friday YYYY-MM-DD [--site-url URL] [--cutoff RFC3339] [--delay-ms 300] [--dry-run]".to_string(),
                );
            }
            other => {
                return Err(format!("unknown argument '{other}'"));
            }
        }
    }

    let friday = friday.ok_or_else(|| "--friday YYYY-MM-DD is required".to_string())?;
    Ok(NoticeArgs {
        friday,
        site_url,
        cutoff,
        dry_run,
        delay_ms,
    })
}

async fn run_send_migration_notice(
    config: &ServerConfig,
    database: &Database,
    google_service: Option<&phenikaa_server::GoogleCalendarService>,
    raw_args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_notice_args(raw_args).map_err(std::io::Error::other)?;
    let url_raw = args.site_url.as_deref().unwrap_or(&config.base_url);
    let site_url = validate_notice_site_url(url_raw).map_err(|e| {
        std::io::Error::other(format!(
            "{e} (set --site-url or PHENIKAA_SERVER_BASE_URL)"
        ))
    })?;

    let targets = database
        .list_unmigrated_google_sessions(args.cutoff.as_deref())
        .await?;

    let sat = args.friday + chrono::Duration::days(1);
    let sun = args.friday + chrono::Duration::days(2);
    tracing::info!(
        "Migration notice targets: {} unmigrated Google-connected session(s) for Fri {}, Sat {}, Sun {} at 22:00 ICT (dry_run={})",
        targets.len(),
        args.friday,
        sat,
        sun,
        args.dry_run
    );

    if args.dry_run {
        println!("Summary: {MIGRATION_NOTICE_SUMMARY}");
        println!("Dates: {} (Fri), {} (Sat), {} (Sun) at 22:00-22:30 Asia/Ho_Chi_Minh", args.friday, sat, sun);
        println!("--- Description ---\n{}\n-------------------", migration_notice_description(&site_url));
        println!("Matched sessions ({}):", targets.len());
        for (sess, conn) in &targets {
            println!(
                "  session_id={} owner_user_id={} status={} last_sync_status={:?} last_sync_at={:?} calendar_id={:?}",
                sess.id,
                sess.owner_user_id,
                sess.status,
                sess.last_sync_status,
                sess.last_sync_at,
                conn.calendar_id
            );
        }
        return Ok(());
    }

    let gsync = google_service.ok_or_else(|| {
        std::io::Error::other(
            "Google OAuth is not configured (set PHENIKAA_GOOGLE_CLIENT_ID/SECRET/REDIRECT_URI)",
        )
    })?;

    let mut sent = 0usize;
    let mut failed = 0usize;
    for (idx, (sess, _conn)) in targets.iter().enumerate() {
        match gsync
            .upsert_migration_notice_events(&sess.id, args.friday, &site_url)
            .await
        {
            Ok(res) => {
                sent += 1;
                tracing::info!("session {}: {}", sess.id, res.detail);
            }
            Err(err) => {
                failed += 1;
                tracing::error!("session {} failed: {}", sess.id, err);
            }
        }
        if args.delay_ms > 0 && idx + 1 < targets.len() {
            tokio::time::sleep(Duration::from_millis(args.delay_ms)).await;
        }
    }

    tracing::info!(
        "Migration notice finished: targeted={}, sent={}, failed={}",
        targets.len(),
        sent,
        failed
    );
    Ok(())
}

struct TestEventArgs {
    date: NaiveDate,
    dry_run: bool,
    delay_ms: u64,
}

fn parse_test_event_args(args: &[String]) -> Result<TestEventArgs, String> {
    let mut date = NaiveDate::from_ymd_opt(2026, 12, 1).expect("valid 2026-12-01");
    let mut dry_run = false;
    let mut delay_ms: u64 = 300;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--date" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--date requires YYYY-MM-DD".to_string())?;
                date = NaiveDate::parse_from_str(val, "%Y-%m-%d")
                    .map_err(|_| format!("invalid --date '{val}', expected YYYY-MM-DD"))?;
                i += 2;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--delay-ms" => {
                let val = args
                    .get(i + 1)
                    .ok_or_else(|| "--delay-ms requires an integer".to_string())?;
                delay_ms = val
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --delay-ms '{val}'"))?;
                i += 2;
            }
            "--help" | "-h" => {
                return Err(
                    "Usage: phenikaa-server send-test-event [--date 2026-12-01] [--delay-ms 300] [--dry-run]".to_string(),
                );
            }
            other => {
                return Err(format!("unknown argument '{other}'"));
            }
        }
    }

    Ok(TestEventArgs {
        date,
        dry_run,
        delay_ms,
    })
}

async fn run_send_test_event(
    database: &Database,
    google_service: Option<&phenikaa_server::GoogleCalendarService>,
    raw_args: &[String],
) -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_test_event_args(raw_args).map_err(std::io::Error::other)?;
    let targets = database.list_all_google_sessions().await?;

    tracing::info!(
        "Test event targets: {} Google-connected session(s) for {} 00:00-00:30 ICT (dry_run={})",
        targets.len(),
        args.date,
        args.dry_run
    );

    if args.dry_run {
        println!("Summary: {TEST_EVENT_SUMMARY}");
        println!("Date: {} 00:00-00:30 Asia/Ho_Chi_Minh", args.date);
        println!("Description: {TEST_EVENT_DESCRIPTION}");
        println!("Matched sessions ({}):", targets.len());
        for (sess, conn) in &targets {
            println!(
                "  session_id={} owner_user_id={} status={} calendar_id={:?}",
                sess.id, sess.owner_user_id, sess.status, conn.calendar_id
            );
        }
        return Ok(());
    }

    let gsync = google_service.ok_or_else(|| {
        std::io::Error::other(
            "Google OAuth is not configured (set PHENIKAA_GOOGLE_CLIENT_ID/SECRET/REDIRECT_URI)",
        )
    })?;

    let mut sent = 0usize;
    let mut failed = 0usize;
    for (idx, (sess, _conn)) in targets.iter().enumerate() {
        match gsync.upsert_test_event(&sess.id, args.date).await {
            Ok(res) => {
                sent += 1;
                tracing::info!("session {}: {}", sess.id, res.detail);
            }
            Err(err) => {
                failed += 1;
                tracing::error!("session {} failed: {}", sess.id, err);
            }
        }
        if args.delay_ms > 0 && idx + 1 < targets.len() {
            tokio::time::sleep(Duration::from_millis(args.delay_ms)).await;
        }
    }

    tracing::info!(
        "Test event finished: targeted={}, sent={}, failed={}",
        targets.len(),
        sent,
        failed
    );
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,phenikaa_server=debug".into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    let config = ServerConfig::from_env();
    phenikaa_core::configure_outbound_pacing(config.sync_min_delay_ms, config.sync_jitter_ms);
    config.ensure_dirs()?;

    let key = if !config.encryption_key.is_empty() {
        config.encryption_key.clone()
    } else {
        load_or_create_key(config.key_path())?
    };

    let vault = TokenVault::new(&key)?;
    let database = Database::connect(config.db_path()).await?;

    let google_service = if config.google_oauth_configured() {
        Some(phenikaa_server::GoogleCalendarService::new(
            phenikaa_server::GoogleOAuthConfig {
                client_id: config.google_client_id.clone(),
                client_secret: config.google_client_secret.clone(),
                redirect_uri: config.google_redirect_uri.clone(),
            },
            database.clone(),
            vault.clone(),
        ))
    } else {
        None
    };

    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("send-migration-notice") {
        return run_send_migration_notice(
            &config,
            &database,
            google_service.as_ref(),
            &args[2..],
        )
        .await;
    }
    if args.get(1).map(String::as_str) == Some("send-test-event") {
        return run_send_test_event(&database, google_service.as_ref(), &args[2..]).await;
    }

    match phenikaa_server::google::backfill_google_connections_from_grants(&database, &vault).await {
        Ok(n) if n > 0 => tracing::info!(
            "Backfilled {n} Google Calendar connection(s) from existing Google sign-in grants"
        ),
        Ok(_) => {}
        Err(err) => tracing::warn!(
            "Failed to backfill Google Calendar connections from grants: {err}"
        ),
    }

    let sync_engine = Arc::new(SyncEngine::new(
        config.clone(),
        database.clone(),
        vault,
        google_service.clone(),
    ));

    sync_engine.clone().start_worker();

    let app = create_app(config.clone(), database, sync_engine, google_service);

    let addr: SocketAddr = format!("{}:{}", config.host, config.port).parse()?;
    tracing::info!("Phenikaa calendar server listening on http://{}", addr);

    let listener = tokio::net::TcpListener::bind(&addr).await?;
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal())
    .await?;

    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!("Shutdown signal received, stopping server");
}
