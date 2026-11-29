#![forbid(unsafe_code)]
mod agent;
mod chain;
mod kit;
mod membership;
mod pilot;
mod report;

use caix_cli::{Args, Result, host_args, print, text, value};
use caix_core::contracts::{Provider, ReadingJournalRecord, ReadingSource, WindowKind};
use caix_core::platform::PlatformConfig;
use caix_core::{ScanOptions, default_journal, doctor, journal, scan, status, time};
use chain::Chain;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const HELP: &str = "\
caix scan [--since YYYY-MM-DD] [--no-warden] [--no-cache] [--claude-dir P] [--codex-dir P] [--antigravity-dir P] [--warden-dir P] [--data-dir P] [--claude-plan T] [--antigravity-plan T] [--json]
caix report [--since YYYY-MM-DD] [--no-warden] [--json]
caix preview [--summary]
caix join [--invite TOKEN] [--yes]
caix leave [--yes]
caix doctor [--no-warden] [--json]
caix hook <claude-status|agy-status> [--chain <cmd>] [--journal <path>]
caix record <claude|codex|antigravity> --window <5h|7d|fable-7d|gemini-5h|gemini-7d> --used <pct> [--resets-at <iso-or-epoch>] [--journal <path>]
caix import-usage <file-or--> [--provider <claude|codex|antigravity>] [--journal <path>]
caix identity
caix [--data-dir DIR] <enroll|push|watch|tick|health|upload|install-agent|uninstall|update|selftest>
caix enroll --server URL --invite TOKEN [--yes] [--providers LIST] [--claude-dir DIR] [--codex-dir DIR] [--antigravity-dir DIR]
  Review the sharing preview and confirm in a terminal, or pass --yes to confirm in a script.
caix upload
caix push
caix watch
caix tick
caix install-agent
caix uninstall
caix update
caix health [--out FILE]
caix [--data-dir DIR] tick [--report]
caix selftest
caix export --consent [--since YYYY-MM-DD] [--out FILE] [--no-warden] [--correction]
caix connect-claude
caix disconnect-claude
caix connect-antigravity
caix disconnect-antigravity";

fn provider(raw: &str) -> Result<Provider> {
    Provider::parse(raw).ok_or("Choose claude, codex or antigravity")
}

fn stdin() -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    io::stdin().lock().read_to_end(&mut bytes).map_err(|_| "Could not read stdin")?;
    Ok(bytes)
}

fn scan_command(mut config: PlatformConfig, args: &mut Args) -> Result<()> {
    let mut options = ScanOptions::default();
    let (mut claude_plan, mut antigravity_plan) = (None, None);
    let mut json = false;
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--since") => options.since = Some(time::date(text(args)?.as_bytes()).ok_or("Expected --since YYYY-MM-DD")?),
            Some("--no-warden") => options.include_warden = false,
            Some("--no-cache") => options.use_cache = false,
            Some("--claude-dir") => config.claude_dir = Some(value(args)?.into()),
            Some("--codex-dir") => config.codex_dir = Some(value(args)?.into()),
            Some("--antigravity-dir") => config.antigravity_dir = Some(value(args)?.into()),
            Some("--warden-dir") => config.warden_dir = Some(value(args)?.into()),
            Some("--data-dir") => config.data_dir = Some(value(args)?.into()),
            Some("--claude-plan") => claude_plan = Some(text(args)?),
            Some("--antigravity-plan") => antigravity_plan = Some(text(args)?),
            Some("--json") => json = true,
            _ => return Err("Unrecognized scan option"),
        }
    }
    for (provider, plan, var) in [
        (Provider::Claude, claude_plan.as_deref(), "ALLOWANCE_INDEX_CLAUDE_PLAN"),
        (Provider::Antigravity, antigravity_plan.as_deref(), "ALLOWANCE_INDEX_ANTIGRAVITY_PLAN"),
    ] {
        if let Some(plan) = plan.or_else(|| config.env_text(var)) {
            options.plans.set(provider, plan).ok_or("Unknown plan tier for this provider")?;
        }
    }
    let result = scan(&config, &options);
    if result.skipped_compressed != 0 {
        eprintln!("caix: {} compressed rollout(s) could not be decoded", result.skipped_compressed);
    }
    if json {
        print(&result.to_json())
    } else {
        print(&format!("{} | {} windows | {} replay windows | {} readings | {} Claude calls | USD {:.4} Claude list-price work | {} Antigravity priced calls | {:.1} ms",
            result.os_family, result.windows.len(), result.replay_windows.len(), result.readings.len(),
            result.claude_calls, result.claude_priced_usd, result.antigravity_priced_calls, result.elapsed_ms))
    }
}

fn doctor_command(config: &PlatformConfig, args: &mut Args) -> Result<()> {
    let (mut warden, mut json) = (true, false);
    for flag in args {
        match flag.to_str() {
            Some("--no-warden") => warden = false,
            Some("--json") => json = true,
            _ => return Err("Unrecognized doctor option"),
        }
    }
    let result = doctor(config, warden);
    if json {
        return print(&result.to_json());
    }
    use std::fmt::Write as _;
    let mut out = format!("OS  {}\nJournal readings  {}", result.os_family, result.journal_count);
    for (provider, count) in result.journal_counts {
        write!(out, "  {} {count}", provider.name()).unwrap();
    }
    write!(out, "\n\n{:<17} {:<9} {:<18} {:>14}  Setup", "Surface", "Detected", "Meter mode", "Paired windows").unwrap();
    for row in result.surfaces {
        let paired = if row.id == "antigravity" { row.paired_windows.to_string() } else { "—".into() };
        write!(out, "\n{:<17} {:<9} {:<18} {:>14}  {}", row.id, if row.detected { "yes" } else { "no" },
            row.meter_mode, paired, row.setup_hint).unwrap();
    }
    print(&out)
}

fn journal_path(config: &PlatformConfig, path: Option<PathBuf>) -> PathBuf {
    path.unwrap_or_else(|| default_journal(config))
}

fn append(path: &Path, rows: &[ReadingJournalRecord]) -> Result<usize> {
    journal::append_v03(path, rows).map_err(|_| "Could not update the reading journal")
}

fn hook(config: &PlatformConfig, args: &mut Args) -> caix_pilot::Result<u8> {
    let provider = match text(args)?.as_str() {
        "claude-status" => Provider::Claude,
        "agy-status" => Provider::Antigravity,
        _ => return Err("Choose claude-status or agy-status".into()),
    };
    if caix_pilot::inbox::status_hook_disabled(config)? {
        return Ok(0);
    }
    let (mut command, mut path) = (None, None);
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--chain") => command = Some(Chain::parse(&text(args)?)?),
            #[cfg(windows)]
            Some("--chain-base64") => {
                use base64ct::{Base64, Encoding};
                let encoded = text(args)?;
                let mut buffer = vec![0; encoded.len()];
                let decoded = Base64::decode(encoded, &mut buffer).map_err(|_| "Invalid chained command encoding")?;
                let decoded = std::str::from_utf8(decoded).map_err(|_| "Invalid chained command text")?;
                command = Some(Chain::parse(decoded)?);
            }
            Some("--journal") => path = Some(value(args)?.into()),
            _ => return Err("Unrecognized hook option".into()),
        }
    }
    let raw = stdin()?;
    let records = status::parse_hook(&raw, provider, time::now());
    let path = journal_path(config, path);
    let Some(appended) = caix_pilot::inbox::append_status_hook(config, &path, &records)
        .map_err(|_| "Could not update the reading journal")? else { return Ok(0); };
    if provider == Provider::Claude && appended != 0 && path == default_journal(config) {
        kit::trigger_claude(config);
    }
    if let Some(command) = command {
        return Ok(command.run(raw)?);
    }
    if records.is_empty() {
        print("Quota readings unavailable")?;
    } else {
        let readings = records.iter().map(|row| format!("{} {} {:.1}%", row.provider.name(), row.kind.name(), row.used_percent))
            .collect::<Vec<_>>();
        print(&readings.join(" | "))?;
    }
    Ok(0)
}

fn record(config: &PlatformConfig, args: &mut Args) -> Result<()> {
    let provider = provider(&text(args)?)?;
    let (mut window, mut used, mut reset, mut path) = (None, None, None, None);
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--window") => window = Some(WindowKind::parse(&text(args)?).ok_or("Unknown window")?),
            Some("--used") => used = Some(text(args)?.parse::<f64>().map_err(|_| "Expected a numeric percentage")?),
            Some("--resets-at") => reset = Some(time::parse_reset(&text(args)?).ok_or("Expected an ISO-8601 timestamp with timezone or Unix epoch")?),
            Some("--journal") => path = Some(value(args)?.into()),
            _ => return Err("Unrecognized record option"),
        }
    }
    let row = ReadingJournalRecord::new(provider, window.ok_or("--window is required")?, time::now(),
        used.ok_or("--used is required")?, reset, ReadingSource::Provider)
        .ok_or("Choose a window supported by this provider and a percentage between 0 and 100")?;
    let written = append(&journal_path(config, path), &[row])?;
    print(&format!("Recorded {written} reading(s)"))
}

fn import(config: &PlatformConfig, args: &mut Args) -> Result<()> {
    let input = value(args)?;
    let (mut hint, mut path) = (None, None);
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--provider") => hint = Some(provider(&text(args)?)?),
            Some("--journal") => path = Some(value(args)?.into()),
            _ => return Err("Unrecognized import-usage option"),
        }
    }
    let raw = if input == "-" { stdin()? } else {
        std::fs::read(input).map_err(|_| "Could not read the usage file")?
    };
    let rows = status::parse_import(&raw, hint, time::now());
    if rows.is_empty() {
        return Err("No valid usage buckets found");
    }
    let written = append(&journal_path(config, path), &rows)?;
    print(&format!("Imported {written} reading(s)"))
}

fn run() -> caix_pilot::Result<u8> {
    let (config, mut args) = host_args()?;
    let command = args.next().ok_or("A subcommand is required. See caix --help")?;
    let help_requested = args.peek().is_some_and(|arg| arg == "--help" || arg == "-h");
    if matches!(command.to_str(), Some("--help" | "-h" | "help")) || (help_requested && matches!(
        command.to_str(),
        Some("--version" | "scan" | "doctor" | "hook" | "record" | "import-usage" | "identity"
            | "report" | "preview" | "join" | "leave" | "export" | "connect-claude" | "disconnect-claude" | "connect-antigravity" | "disconnect-antigravity" | "enroll" | "upload" | "health"
            | "selftest" | "push" | "watch" | "tick" | "install-agent" | "uninstall" | "update")
    )) {
        print(HELP)?;
        return Ok(0);
    }
    if command == "--version" {
        print(concat!("caix ", env!("CARGO_PKG_VERSION")))?;
        return Ok(0);
    }
    match command.to_str() {
        Some("scan") => scan_command(config, &mut args)?,
        Some(name @ ("push" | "watch" | "tick" | "install-agent" | "uninstall" | "update")) => {
            kit::run(name, &config, &mut args)?;
        }
        Some("report") => report::run(&config, &mut args)?,
        #[cfg(unix)]
        Some("install-staged") => {
            let executable = PathBuf::from(value(&mut args)?);
            caix_cli::end(&mut args)?;
            caix_pilot::release::install_staged(&executable)?;
        }
        Some("preview") => {
            let summary = args.next_if(|arg| arg == "--summary").is_some();
            caix_cli::end(&mut args)?;
            print(caix_pilot::inbox::preview(&config)?.render(summary)?.trim_end())?;
        }
        Some("join") => membership::join(&config, &mut args)?,
        Some("leave") => membership::leave(&config, &mut args)?,
        Some("doctor") => doctor_command(&config, &mut args)?,
        Some("hook") => return Ok(hook(&config, &mut args)?),
        Some("record") => record(&config, &mut args)?,
        Some("import-usage") => import(&config, &mut args)?,
        Some(name @ ("identity" | "export" | "connect-claude" | "disconnect-claude" | "connect-antigravity" | "disconnect-antigravity"
            | "install-state" | "store-invite"
            | "enroll" | "upload" | "health" | "selftest")) => {
            pilot::run(name, &config, &mut args)?;
        }
        _ => return Err("Unknown subcommand. See caix --help".into()),
    }
    Ok(0)
}

fn main() -> ExitCode {
    match run() {
        Ok(status) => ExitCode::from(status),
        Err(message) => {
            eprintln!("caix: {message}");
            ExitCode::from(2)
        }
    }
}
