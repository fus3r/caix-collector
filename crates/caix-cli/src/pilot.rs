use crate::{Args, Chain, membership, print, text, value};
use caix_cli::end;
use caix_core::contracts::Provider;
use caix_core::platform::{PlatformConfig, ProviderScope};
use caix_core::{ScanOptions, scan, time};
use caix_pilot::{self as pilot, ExportOptions, Result};
use std::path::PathBuf;

fn export(config: &PlatformConfig, args: &mut Args) -> Result<()> {
    if pilot::inbox::enrolled_config(config)?.provider_scope != ProviderScope::default() {
        return Err("manual export is unavailable for a provider-scoped friend installation".into());
    }
    let mut scan_options = ScanOptions::default();
    let (mut consent, mut since, mut correction) = (false, None, false);
    let mut out = None;
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--consent" | "--i-consent-pilot-v1") => consent = true,
            Some("--since") => {
                since = Some(time::date(text(args)?.as_bytes()).ok_or("Expected --since YYYY-MM-DD")?);
            }
            Some("--out") => out = Some(PathBuf::from(value(args)?)),
            Some("--correction") => correction = true,
            Some("--no-warden") => scan_options.include_warden = false,
            _ => return Err("Unrecognized export option".into()),
        }
    }
    let key_dir = pilot::key_dir(config);
    let export_options = ExportOptions { consent, key_dir: &key_dir, since, now: scan_options.now };
    scan_options.since = Some(export_options.start()?);
    for (provider, var) in [
        (Provider::Claude, "ALLOWANCE_INDEX_CLAUDE_PLAN"),
        (Provider::Antigravity, "ALLOWANCE_INDEX_ANTIGRAVITY_PLAN"),
    ] {
        if let Some(plan) = config.env_text(var) {
            scan_options.plans.set(provider, plan).ok_or("Unknown plan tier for this provider")?;
        }
    }
    let result = scan(config, &scan_options);
    if result.skipped_compressed != 0 {
        eprintln!("caix: {} compressed rollout(s) could not be decoded", result.skipped_compressed);
    }
    let out = out.unwrap_or_else(|| {
        let now = time::iso(scan_options.now).replace(':', "");
        PathBuf::from(format!("allowance-{now}.export.json"))
    });
    let document = pilot::write_export_v03(&out, &result.windows, &export_options, correction)?;
    print(&format!("Wrote {} signed windows to {}", document.windows.len(), out.display()))?;
    Ok(())
}

pub(crate) fn claude_settings(config: &PlatformConfig) -> PathBuf {
    config.claude_dirs().remove(0).join("settings.json")
}

pub(crate) fn antigravity_settings(config: &PlatformConfig) -> PathBuf {
    config.home.join(".gemini").join("antigravity-cli").join("settings.json")
}

pub(crate) fn run(command: &str, config: &PlatformConfig, args: &mut Args) -> Result<()> {
    use pilot::inbox;
    match command {
        "install-state" => {
            end(args)?;
            print(if inbox::is_enrolled(config)? { "enrolled" } else { "local-only" })?;
            Ok(())
        }
        "store-invite" => {
            if args.next_if(|arg| arg == "--invite").is_none() {
                return Err("--invite is required".into());
            }
            let invite = text(args)?;
            end(args)?;
            inbox::store_invite(config, &invite)
        }
        "enroll" => {
            let (mut server, mut invite, mut providers) = (None, None, None);
            let mut yes = false;
            let mut config = config.clone();
            while let Some(flag) = args.next() {
                match flag.to_str() {
                    Some("--yes") => yes = true,
                    Some("--server") if server.is_none() => server = Some(text(args)?),
                    Some("--invite") if invite.is_none() => invite = Some(text(args)?),
                    Some("--providers") if providers.is_none() => {
                        providers = Some(ProviderScope::parse(&text(args)?).ok_or("expected a comma-separated provider list")?);
                    }
                    Some("--claude-dir") if config.claude_dir.is_none() => config.claude_dir = Some(value(args)?.into()),
                    Some("--codex-dir") if config.codex_dir.is_none() => config.codex_dir = Some(value(args)?.into()),
                    Some("--antigravity-dir") if config.antigravity_dir.is_none() => config.antigravity_dir = Some(value(args)?.into()),
                    _ => return Err("Unrecognized enrollment option".into()),
                }
            }
            config.provider_scope = providers.unwrap_or_default();
            for (provider, path) in [(Provider::Claude, &config.claude_dir), (Provider::Codex, &config.codex_dir),
                (Provider::Antigravity, &config.antigravity_dir)]
            {
                if path.is_some() && !config.provider_scope.includes(provider) {
                    return Err("provider directories must belong to the enrolled scope".into());
                }
            }
            let server = server.ok_or("--server is required")?;
            let invite = invite.ok_or("--invite is required")?;
            if !yes && !membership::confirm_join(&config)? {
                return Err("Enrollment needs confirmation. Use a terminal or pass --yes after reviewing the sharing preview.".into());
            }
            inbox::enroll(&config, &server, &invite)?;
            print("Enrolled.")?;
            Ok(())
        }
        "upload" => {
            end(args)?;
            let sent = inbox::upload(config)?;
            print(&format!("Uploaded {sent} envelope(s)."))?;
            Ok(())
        }
        "health" => {
            let out = if args.next_if(|arg| arg == "--out").is_some() { Some(PathBuf::from(value(args)?)) } else { None };
            end(args)?;
            let path = inbox::health(config, out.as_deref())?;
            print(&format!("Wrote {}", path.display()))?;
            Ok(())
        }
        "selftest" => {
            end(args)?;
            let hash = match &config.data_dir {
                Some(dir) => inbox::selftest_in(dir)?,
                None => inbox::selftest()?,
            };
            print(&hash)?;
            Ok(())
        }
        "export" => export(config, args),
        "identity" => {
            end(args)?;
            print(&pilot::install_identity(&pilot::key_dir(config))?)?;
            Ok(())
        }
        "connect-claude" | "disconnect-claude" | "connect-antigravity" | "disconnect-antigravity" => {
            use pilot::status_line::{self, ANTIGRAVITY, CLAUDE};
            end(args)?;
            let config = inbox::enrolled_config(config)?;
            let (provider, tool, settings) = if command.ends_with("-claude") {
                (Provider::Claude, &CLAUDE, claude_settings(&config))
            } else {
                (Provider::Antigravity, &ANTIGRAVITY, antigravity_settings(&config))
            };
            if !config.provider_scope.includes(provider) {
                return Err(format!("{} is outside this installation's provider scope", tool.name).into());
            }
            let executable = std::env::current_exe()?;
            if command.starts_with("connect-") {
                // Warden already relays Antigravity readings; wrapping its command would make the two
                // tools take turns rewriting the same setting.
                if provider == Provider::Antigravity
                    && status_line::existing_command(&settings).is_some_and(|command| command.contains("WardenBridge"))
                {
                    print("Antigravity readings already come from Warden; its status line is unchanged.")?;
                    return Ok(());
                }
                status_line::connect(tool, &settings, &executable, config.data_dir.as_deref(), |command| {
                    Chain::parse(command)?;
                    Ok(())
                })?;
                inbox::enable_status_hook(&config)?;
                print(&format!("Connected {} status line and saved a backup.", tool.name))?;
            } else {
                status_line::disconnect(tool, &settings, &executable, config.data_dir.as_deref())?;
                print(&format!("Restored the previous {} status line.", tool.name))?;
            }
            Ok(())
        }
        _ => unreachable!(),
    }
}
