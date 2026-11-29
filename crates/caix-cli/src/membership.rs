use crate::{Args, agent, chain, kit, pilot, print, text};
use caix_core::platform::PlatformConfig;
use caix_pilot::{Result, inbox};
use std::io::{self, IsTerminal, Write};
use std::path::Path;

const SERVER: &str = "https://inbox.allowanceindex.tech";
const JOIN_PROMPT: &str = "Join the Allowance Index panel and share these numbers? [y/N]";

fn confirm(prompt: &str) -> Result<bool> {
    if ["AI_AGENT", "CODEX_THREAD_ID", "CLAUDECODE", "CI"].iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
        || !io::stdin().is_terminal() || !io::stdout().is_terminal()
    {
        return Ok(false);
    }
    let mut output = io::stdout().lock();
    write!(output, "{prompt} ")?;
    output.flush()?;
    drop(output);
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    Ok(answer.trim().eq_ignore_ascii_case("y"))
}

pub(crate) fn confirm_join(config: &PlatformConfig) -> Result<bool> {
    print(inbox::preview(config)?.render(true)?.trim_end())?;
    confirm(JOIN_PROMPT)
}

/// The Antigravity CLI keeps its settings here; the status line only runs in the CLI.
fn antigravity_available(config: &PlatformConfig) -> bool {
    pilot::antigravity_settings(config).parent().is_some_and(Path::is_dir)
}

fn claude_available(config: &PlatformConfig) -> bool {
    let names: &[&str] = if cfg!(windows) { &["claude.exe", "claude.cmd", "claude.bat", "claude.ps1"] } else { &["claude"] };
    names.iter().any(|name| chain::resolve(Path::new(name)).is_some()
        || chain::resolve(&config.home.join(".local/bin").join(name)).is_some())
}

pub(crate) fn join(config: &PlatformConfig, args: &mut Args) -> Result<()> {
    let (mut invite, mut yes) = (None, false);
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--invite") if invite.is_none() => invite = Some(text(args)?),
            Some("--yes") => yes = true,
            _ => return Err("Unrecognized join option".into()),
        }
    }
    if !inbox::is_enrolled(config)? {
        let invite = match invite {
            Some(invite) => invite,
            None => inbox::saved_invite(config)?,
        };
        if !yes && !confirm_join(config)? {
            print("CAIX is still local-only. Run caix join from your terminal to join later.")?;
            return Ok(());
        }
        inbox::begin_join(config)?;
        inbox::enroll(config, SERVER, &invite)?;
        print("Enrolled.")?;
    } else if !inbox::join_pending(config)? {
        print("CAIX is already enrolled.")?;
        return Ok(());
    }
    if claude_available(config) && let Err(err) = pilot::run("connect-claude", config, args) {
        eprintln!("caix: could not connect the Claude Code status line: {err}");
    }
    if antigravity_available(config) && let Err(err) = pilot::run("connect-antigravity", config, args) {
        eprintln!("caix: could not connect the Antigravity status line: {err}");
    }
    agent::install(config, &std::env::current_exe()?)?;
    inbox::finish_join(config)?;
    kit::tick(config, true)
}

pub(crate) fn leave(config: &PlatformConfig, args: &mut Args) -> Result<()> {
    let yes = args.next_if(|arg| arg == "--yes").is_some();
    caix_cli::end(args)?;
    if !inbox::is_enrolled(config)? {
        print("This installation has no enrollment. Run caix uninstall to remove local setup.")?;
        return Ok(());
    }
    if !yes && !confirm("Leave the panel and delete this installation's data? [y/N]")? {
        print("Leave cancelled.")?;
        return Ok(());
    }
    let deleted = inbox::leave(config)?;
    let jobs = agent::remove(config);
    if let Err(err) = kit::restore_status_lines(config, args) {
        eprintln!("caix: could not restore a status line: {err}");
    }
    let erasure = inbox::erase_local(config);
    print(&format!("The inbox revoked this installation's key and deleted {deleted} envelope copies."))?;
    print("The next owner pull removes its local copies. Published aggregates stay.")?;
    erasure.map_err(|err| {
        caix_pilot::invalid(format!("Local cleanup could not finish ({err}). Run caix leave to retry."))
    })?;
    print("Removed enrollment, pending uploads, numeric history, local readings, cache and signing key. The CAIX executable and provider logs stay on this device.")?;
    jobs.map_err(|err| caix_pilot::invalid(format!("Could not remove background jobs ({err}). Run caix uninstall to retry.")))?;
    print("Removed background jobs.")?;
    Ok(())
}
