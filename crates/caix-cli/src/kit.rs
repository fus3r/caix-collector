use crate::{Args, agent, pilot, print};
use caix_core::platform::PlatformConfig;
use caix_pilot::{Result, inbox, release};

const RELEASE_KEY: &[u8] = include_bytes!("../release-key.pub");

fn update(announce: bool) -> Result<()> {
    if let Some(previous) = release::update(&std::env::current_exe()?, env!("CARGO_PKG_VERSION"), RELEASE_KEY)? && announce {
        let name = previous.file_name().expect("backup has a file name").to_string_lossy();
        print(&format!("Installed a signed CAIX update. The previous binary is available as {name}."))?;
    }
    Ok(())
}

fn tick_message(report: &inbox::TickReport) -> String {
    use caix_core::contracts::Provider;
    if report.activity.is_empty() {
        return "CAIX is running, but found no Claude Code or Codex activity yet. It will pick it up when you use them.".into();
    }
    let activity = report.activity.iter().map(|(provider, count)| {
        let name = match provider {
            Provider::Claude => "Claude Code",
            Provider::Codex => "Codex",
            Provider::Antigravity => "Antigravity",
        };
        let unit = if *count == 1 { "reading" } else { "readings" };
        format!("{name} ({count} meter {unit})")
    }).collect::<Vec<_>>().join(", ");
    let sent = if report.health_sent { " Your first report was sent." } else { "" };
    format!("CAIX is running. Found {activity}.{sent}")
}

pub(crate) fn tick(config: &PlatformConfig, show_report: bool) -> Result<()> {
    let result = inbox::tick(config, || update(false));
    #[cfg(windows)]
    if inbox::is_enrolled(config).unwrap_or(false) && let Err(err) = agent::ensure_windows_watch(config) {
        eprintln!("caix: {err}");
    }
    if let Some(report) = result? && show_report {
        print(&tick_message(&report))?;
    }
    Ok(())
}

/// Restore every status line this installation connected. Both are tried even if one fails.
pub(crate) fn restore_status_lines(config: &PlatformConfig, args: &mut Args) -> Result<()> {
    use caix_core::contracts::Provider;
    let collection = inbox::enrolled_config(config)?;
    let mut restore = |provider, settings: std::path::PathBuf, command| {
        if collection.provider_scope.includes(provider)
            && caix_pilot::status_line::has_backup(&settings, config.data_dir.as_deref())
        {
            pilot::run(command, config, args)
        } else {
            Ok(())
        }
    };
    let claude = restore(Provider::Claude, pilot::claude_settings(&collection), "disconnect-claude");
    let antigravity = restore(Provider::Antigravity, pilot::antigravity_settings(&collection), "disconnect-antigravity");
    claude.and(antigravity)
}

pub fn run(command: &str, config: &PlatformConfig, args: &mut Args) -> Result<()> {
    if command == "tick" {
        let show_report = match args.next() {
            None => false,
            Some(flag) if flag == "--report" && args.next().is_none() => true,
            _ => return Err("Unexpected tick argument".into()),
        };
        return tick(config, show_report);
    }
    if args.next().is_some() {
        return Err("Unexpected argument".into());
    }
    match command {
        "push" => inbox::push(config),
        "watch" => inbox::watch(config),
        "install-agent" => {
            if !inbox::is_enrolled(config)? {
                return Err("Join the panel before installing background jobs.".into());
            }
            agent::install(config, &std::env::current_exe()?)
        }
        "uninstall" => {
            let enrolled = inbox::is_enrolled(config)?;
            let deferred = !enrolled && inbox::saved_invite(config).is_ok();
            agent::remove(config)?;
            restore_status_lines(config, args)?;
            let fingerprint = inbox::stop(config)?;
            if config.data_dir.is_some() || deferred {
                print("Local enrollment or invitation, pending uploads, numeric history and signing key removed.")?;
            } else {
                print("Local inbox enrollment and pending uploads removed. Numeric history and the signing key remain on this device.")?;
            }
            if let Some(fingerprint) = fingerprint {
                print("Uninstall clears local state only. Ask the maintainer to delete copies held by the inbox and owner.")?;
                print(&format!("Installation fingerprint {fingerprint}"))?;
            }
            Ok(())
        }
        "update" => inbox::update_installation(config, || update(true)),
        _ => unreachable!(),
    }
}


pub fn trigger_claude(config: &PlatformConfig) {
    use std::process::{Command, Stdio};
    let _ = inbox::trigger_claude(config, || {
        let mut command = Command::new(std::env::current_exe()?);
        if let Some(dir) = &config.data_dir {
            command.arg("--data-dir").arg(dir);
        }
        command.arg("push").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        command.spawn().map(|_| ())
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use caix_core::contracts::Provider;

    #[test]
    fn installer_message_uses_only_provider_names_counts_and_send_status() {
        let mut report = inbox::TickReport::default();
        assert_eq!(tick_message(&report), "CAIX is running, but found no Claude Code or Codex activity yet. It will pick it up when you use them.");
        report.activity.insert(Provider::Codex, 25);
        assert_eq!(tick_message(&report), "CAIX is running. Found Codex (25 meter readings).");
        report.health_sent = true;
        assert_eq!(tick_message(&report), "CAIX is running. Found Codex (25 meter readings). Your first report was sent.");
    }
}
