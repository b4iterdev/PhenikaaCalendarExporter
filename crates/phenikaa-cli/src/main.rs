use chrono::NaiveDate;
use clap::Parser;
use phenikaa_core::{
    export_calendar_files, login_with_credentials, EduOneSession, API_BASE_URL,
};
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser, Debug)]
#[command(
    name = "phenikaa-calendar",
    about = "Export an authenticated Phenikaa EduOne learning calendar to XLSX, ICS, and JSON"
)]
struct Args {
    /// Inclusive start date, YYYY-MM-DD
    #[arg(long, value_parser = parse_date)]
    start: NaiveDate,

    /// Inclusive end date, YYYY-MM-DD
    #[arg(long, value_parser = parse_date)]
    end: NaiveDate,

    /// Private JSON containing EduOne access_token (and optional refresh_token)
    #[arg(long, conflicts_with = "email")]
    auth_json: Option<PathBuf>,

    /// EduOne email/username (reads PHENIKAA_EDUONE_PASSWORD or prompts; never stored)
    #[arg(long, conflicts_with = "auth_json")]
    email: Option<String>,

    /// Optional path to save captured tokens (mode 0600 on Unix) when using --email
    #[arg(long)]
    save_auth: Option<PathBuf>,

    /// Output directory
    #[arg(long, default_value = "exports")]
    out_dir: PathBuf,

    /// Output filename prefix
    #[arg(long, default_value = "phenikaa_calendar")]
    prefix: String,

    /// ICS calendar display name
    #[arg(long, default_value = "Phenikaa Learning Calendar")]
    calendar_name: String,

    /// EduOne API base URL
    #[arg(long, default_value = API_BASE_URL)]
    base_url: String,
}

fn parse_date(s: &str) -> Result<NaiveDate, String> {
    NaiveDate::parse_from_str(s, "%Y-%m-%d").map_err(|e| format!("dates must use YYYY-MM-DD: {e}"))
}

fn save_session_json(path: &PathBuf, session: &EduOneSession) -> Result<(), io::Error> {
    let payload = serde_json::to_string_pretty(session).unwrap_or_default() + "\n";
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(payload.as_bytes())?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        fs::write(path, payload)?;
    }
    Ok(())
}

async fn load_session(args: &Args) -> Result<EduOneSession, Box<dyn std::error::Error>> {
    if let Some(ref path) = args.auth_json {
        let content = fs::read_to_string(path)?;
        let session: EduOneSession = serde_json::from_str(&content)?;
        session.validate()?;
        return Ok(session);
    }

    if let Some(ref email) = args.email {
        let password = match std::env::var("PHENIKAA_EDUONE_PASSWORD") {
            Ok(pw) if !pw.is_empty() => pw,
            _ => {
                eprint!("EduOne password for {email}: ");
                io::stderr().flush()?;
                let mut line = String::new();
                io::stdin().read_line(&mut line)?;
                line.trim_end_matches(&['\r', '\n'][..]).to_string()
            }
        };
        let session = login_with_credentials(email, &password, Some(&args.base_url), None).await?;
        if let Some(ref save_path) = args.save_auth {
            save_session_json(save_path, &session)?;
            eprintln!("Tokens saved to {} (mode 0600).", save_path.display());
        }
        return Ok(session);
    }

    Err("no credentials provided. Provide --auth-json or --email".into())
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse();

    if args.start > args.end {
        eprintln!("Error: start date must not be after end date");
        return ExitCode::from(1);
    }

    let mut session = match load_session(&args).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Error loading credentials: {e}");
            return ExitCode::from(1);
        }
    };

    match export_calendar_files(
        &mut session,
        args.start,
        args.end,
        &args.out_dir,
        &args.prefix,
        &args.calendar_name,
        Some(&args.base_url),
    )
    .await
    {
        Ok(summary) => {
            let json = serde_json::to_string_pretty(&summary).unwrap();
            println!("{json}");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("Export error: {e}");
            ExitCode::from(1)
        }
    }
}
