#![windows_subsystem = "windows"]
#![forbid(unsafe_code)]

#[cfg(windows)]
fn main() -> std::io::Result<std::process::ExitCode> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, ExitCode, Stdio};

    let caix = std::env::current_exe()?.with_file_name("caix.exe");
    // Existing registered tick tasks pass only an optional data directory.
    let mut args = std::env::args_os().skip(1).peekable();
    let mut command = Command::new(caix);
    if args.next_if(|arg| arg == "--data-dir").is_some() {
        let path = args.next().ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "missing data directory"))?;
        command.arg("--data-dir").arg(path);
    }
    let mode = if args.next().is_some_and(|arg| arg == "watch") { "watch" } else { "tick" };
    let status = command.arg(mode)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .status()?;
    Ok(if status.success() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

#[cfg(not(windows))]
fn main() {}
