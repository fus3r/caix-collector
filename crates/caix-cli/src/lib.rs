#![forbid(unsafe_code)]
//! Command-line and launch agent helpers shared by the two CAIX binaries.

use caix_core::platform::PlatformConfig;
use std::ffi::OsString;
use std::io::{self, Write};
use std::path::PathBuf;

pub type Args = std::iter::Peekable<std::iter::Skip<std::env::ArgsOs>>;
pub type Result<T> = std::result::Result<T, &'static str>;

pub fn value(args: &mut Args) -> Result<OsString> {
    args.next_if(|value| !value.as_encoded_bytes().starts_with(b"--")).ok_or("Missing option value")
}

pub fn text(args: &mut Args) -> Result<String> {
    value(args)?.into_string().map_err(|_| "Expected a UTF-8 argument")
}

pub fn print(output: &str) -> Result<()> {
    let mut stdout = io::stdout().lock();
    match writeln!(stdout, "{output}") {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(_) => Err("Could not write stdout"),
    }
}

pub fn end(args: &mut Args) -> caix_pilot::Result<()> {
    if args.next().is_some() {
        return Err("Unexpected argument".into());
    }
    Ok(())
}

pub fn host_args() -> caix_pilot::Result<(PlatformConfig, Args)> {
    let mut args = std::env::args_os().skip(1).peekable();
    let mut config = PlatformConfig::host();
    if args.next_if(|arg| arg == "--data-dir").is_some() {
        let dir = canonical_data_dir(value(&mut args)?.into())?;
        if dir != canonical_data_dir(config.native_data_dir())? {
            if dir == canonical_data_dir(config.legacy_data_dir())? {
                return Err("the legacy CAIX directory is reserved for the default installation".into());
            }
            config.data_dir = Some(dir);
        }
    }
    Ok((config, args))
}

// Resolve existing ancestors as well, so creating or removing the data
// directory does not change the job name when a parent is a symlink.
fn canonical_data_dir(path: PathBuf) -> io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    for ancestor in path.ancestors() {
        match ancestor.canonicalize() {
            Ok(resolved) => {
                let remaining = path.strip_prefix(ancestor).expect("ancestor is a prefix");
                if remaining.components().any(|part| part == std::path::Component::ParentDir) {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "data directory has an unresolved parent component"));
                }
                return Ok(if remaining.as_os_str().is_empty() { resolved } else { resolved.join(remaining) });
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => return Err(err),
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound, "could not resolve data directory"))
}

pub fn checked(raw: &str) -> caix_pilot::Result<&str> {
    if raw.chars().any(char::is_control) {
        return Err("agent paths and environment must be free of control characters".into());
    }
    Ok(raw)
}

pub fn xml(raw: &str) -> caix_pilot::Result<String> {
    Ok(checked(raw)?.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;"))
}

#[cfg(target_os = "macos")]
pub fn mac_job(config: &PlatformConfig, label: &str) -> caix_pilot::Result<(String, std::path::PathBuf)> {
    let uid = std::process::Command::new("id").arg("-u").output()?;
    let uid = std::str::from_utf8(&uid.stdout)?.trim();
    if uid.parse::<u32>().is_err() {
        return Err("could not identify the launchd user".into());
    }
    Ok((format!("gui/{uid}"), config.home.join("Library/LaunchAgents").join(format!("{label}.plist"))))
}

#[cfg(target_os = "macos")]
pub fn unload(domain: &str, label: &str) -> caix_pilot::Result<()> {
    use std::process::{Command, Stdio};
    let target = format!("{domain}/{label}");
    if Command::new("launchctl").args(["print", &target]).stdout(Stdio::null())
        .stderr(Stdio::null()).status()?.success()
        && !Command::new("launchctl").args(["bootout", &target]).status()?.success()
    {
        return Err("launchctl could not stop the CAIX agent".into());
    }
    Ok(())
}
