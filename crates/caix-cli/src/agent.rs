//! Per-user schedule for the friend kit.
#[cfg(any(test, windows, target_os = "macos", target_os = "linux"))]
use caix_cli::checked;
#[cfg(any(test, target_os = "macos"))]
use caix_cli::xml;
#[cfg(target_os = "macos")]
use caix_cli::{mac_job, unload};
use caix_core::platform::PlatformConfig;
use caix_pilot::Result;
use std::path::Path;

#[cfg(any(test, windows, target_os = "macos", target_os = "linux"))]
const INTERVAL: u32 = 300;
#[cfg(any(test, windows, target_os = "macos", target_os = "linux"))]
fn job_name(base: &str, data_dir: Option<&Path>) -> String {
    match data_dir {
        Some(dir) => {
            let hash = caix_core::sha256::sha256_hex(dir.as_os_str().as_encoded_bytes());
            format!("{base}.{}", &hash[..8])
        }
        None => base.to_owned(),
    }
}

#[cfg(any(test, target_os = "macos"))]
fn launchd_label(data_dir: Option<&Path>, watch: bool) -> String {
    job_name(if watch { "tech.allowanceindex.caix-watch" } else { "tech.allowanceindex.caix" }, data_dir)
}

#[cfg(any(test, target_os = "linux"))]
fn unit_names(data_dir: Option<&Path>) -> (String, String) {
    let base = job_name("caix-tick", data_dir);
    (format!("{base}.service"), format!("{base}.timer"))
}

#[cfg(any(test, windows, target_os = "macos", target_os = "linux"))]
fn data_arg(dir: Option<&Path>) -> Result<Option<&str>> {
    dir.map(|path| checked(path.to_str().ok_or("agent data directory must be UTF-8")?)).transpose()
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn environment(config: &PlatformConfig) -> Result<Vec<(&'static str, &str)>> {
    ["PATH", "XDG_DATA_HOME", "ALLOWANCE_INDEX_HOME", "CLAUDE_CONFIG_DIR", "CODEX_HOME",
        "ALLOWANCE_INDEX_CLAUDE_PLAN", "ALLOWANCE_INDEX_ANTIGRAVITY_PLAN"]
        .into_iter().filter_map(|name| config.env.get(name).map(|value| {
            Ok((name, value.to_str().ok_or("agent environment must be UTF-8")?))
        })).collect()
}

#[cfg(any(test, target_os = "macos"))]
fn plist(executable: &str, env: &[(&str, &str)], dir: Option<&Path>, watch: bool) -> Result<String> {
    let executable = xml(executable)?;
    let label = launchd_label(dir, watch);
    let (command, schedule) = if watch {
        ("watch", "<key>KeepAlive</key><true/>".to_owned())
    } else {
        ("tick", format!("<key>StartInterval</key><integer>{INTERVAL}</integer>"))
    };
    let data = data_arg(dir)?.map(|dir| xml(dir).map(|dir| format!("<string>--data-dir</string><string>{dir}</string>")))
        .transpose()?.unwrap_or_default();
    let mut environment = String::new();
    for (name, value) in env {
        environment.push_str(&format!("<key>{name}</key><string>{}</string>\n", xml(value)?));
    }
    Ok(format!(r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{label}</string>
<key>ProgramArguments</key><array><string>{executable}</string>{data}<string>{command}</string></array>
{schedule}
<key>EnvironmentVariables</key><dict>
{environment}</dict>
</dict></plist>
"#))
}

#[cfg(any(test, target_os = "linux"))]
fn units(executable: &str, env: &[(&str, &str)], dir: Option<&Path>) -> Result<(String, String, String)> {
    fn quoted(raw: &str) -> Result<String> {
        Ok(checked(raw)?.replace('\\', "\\\\").replace('"', "\\\"").replace('%', "%%"))
    }
    let executable = quoted(executable)?;
    let data = data_arg(dir)?.map(|dir| quoted(dir).map(|dir| format!(" --data-dir \"{dir}\"")))
        .transpose()?.unwrap_or_default();
    let mut environment = String::new();
    for (name, value) in env {
        environment.push_str(&format!("Environment=\"{name}={}\"\n", quoted(value)?));
    }
    let service = format!("[Unit]\nDescription=Collect Allowance Index readings\n\n[Service]\nType=oneshot\nExecStart=:\"{executable}\"{data} tick\n{environment}");
    let timer = format!("[Unit]\nDescription=Run Allowance Index every five minutes\n\n[Timer]\nOnActiveSec={INTERVAL}s\nOnUnitActiveSec={INTERVAL}s\nAccuracySec=1s\n\n[Install]\nWantedBy=timers.target\n");
    let watcher = format!("[Unit]\nDescription=Watch Allowance Index meters\n\n[Service]\nExecStart=:\"{executable}\"{data} watch\nRestart=always\nRestartSec=2s\n{environment}\n[Install]\nWantedBy=default.target\n");
    Ok((service, timer, watcher))
}

#[cfg(target_os = "linux")]
fn unit_dir(config: &PlatformConfig) -> std::path::PathBuf {
    config.env.get("XDG_CONFIG_HOME").filter(|dir| Path::new(dir).is_absolute())
        .map_or_else(|| config.home.join(".config"), std::path::PathBuf::from).join("systemd/user")
}

#[cfg(target_os = "linux")]
fn systemctl(args: &[&str]) -> Result<()> {
    if !std::process::Command::new("systemctl").arg("--user").args(args).status()?.success() {
        return Err(format!("systemctl --user {} failed", args.join(" ")).into());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn install(config: &PlatformConfig, executable: &Path) -> Result<()> {
    let executable = executable.to_str().ok_or("agent path must be UTF-8")?;
    let env = environment(config)?;
    let dir = config.data_dir.as_deref();
    for watch in [false, true] {
        let rendered = plist(executable, &env, dir, watch)?;
        let label = launchd_label(dir, watch);
        let (domain, path) = mac_job(config, &label)?;
        unload(&domain, &label)?;
        caix_pilot::write_private_file(&path, rendered.as_bytes())?;
        if !std::process::Command::new("launchctl").args(["bootstrap", &domain]).arg(path).status()?.success() {
            return Err("launchctl could not load the CAIX agent".into());
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn install(config: &PlatformConfig, executable: &Path) -> Result<()> {
    let (service, timer, watcher) = units(executable.to_str().ok_or("agent path must be UTF-8")?, &environment(config)?, config.data_dir.as_deref())?;
    let dir = unit_dir(config);
    let (service_name, timer_name) = unit_names(config.data_dir.as_deref());
    caix_pilot::write_private_file(&dir.join(&service_name), service.as_bytes())?;
    caix_pilot::write_private_file(&dir.join(&timer_name), timer.as_bytes())?;
    let watch_name = format!("{}.service", job_name("caix-watch", config.data_dir.as_deref()));
    caix_pilot::write_private_file(&dir.join(&watch_name), watcher.as_bytes())?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "--now", &timer_name])?;
    systemctl(&["enable", &watch_name])?;
    systemctl(&["restart", &watch_name])
}

#[cfg(target_os = "macos")]
pub fn remove(config: &PlatformConfig) -> Result<()> {
    for watch in [true, false] {
        let label = launchd_label(config.data_dir.as_deref(), watch);
        let (domain, path) = mac_job(config, &label)?;
        unload(&domain, &label)?;
        remove_file(&path)?;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn remove(config: &PlatformConfig) -> Result<()> {
    let dir = unit_dir(config);
    let (service_name, timer_name) = unit_names(config.data_dir.as_deref());
    let watch_name = format!("{}.service", job_name("caix-watch", config.data_dir.as_deref()));
    let watcher = dir.join(&watch_name);
    if watcher.is_file() {
        systemctl(&["disable", "--now", &watch_name])?;
        remove_file(&watcher)?;
        systemctl(&["daemon-reload"])?;
    }
    if dir.join(&timer_name).is_file() || dir.join(&service_name).is_file() {
        if dir.join(&timer_name).is_file() {
            systemctl(&["disable", "--now", &timer_name])?;
        }
        systemctl(&["stop", &service_name])?;
        remove_file(&dir.join(&timer_name))?;
        remove_file(&dir.join(&service_name))?;
        systemctl(&["daemon-reload"])?;
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn remove_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.into()),
    }
}

#[cfg(any(test, windows))]
fn windows_task_xml(launcher: &str, dir: Option<&Path>, watch: bool) -> Result<String> {
    let xml = |raw: &str| raw.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    let launcher = xml(checked(launcher)?);
    let data = match data_arg(dir)? {
        Some(dir) if dir.contains('"') => return Err("Windows data directory cannot contain a quote".into()),
        Some(dir) => {
            // Double trailing backslashes before the closing Windows argument quote.
            let trailing = dir.len() - dir.trim_end_matches('\\').len();
            format!(r#"--data-dir "{}{}""#, xml(dir), "\\".repeat(trailing))
        }
        None => String::new(),
    };
    let (arguments, triggers, options, limit) = if watch {
        let args = if data.is_empty() { "watch".to_owned() } else { format!("{data} watch") };
        (args, "<LogonTrigger><Enabled>true</Enabled><UserId>CAIX_USER_SID</UserId></LogonTrigger>".to_owned(),
            "<Hidden>true</Hidden><RestartOnFailure><Interval>PT1M</Interval><Count>3</Count></RestartOnFailure>", "PT0S")
    } else {
        (data, format!("<TimeTrigger><Repetition><Interval>PT{}M</Interval></Repetition><StartBoundary>CAIX_START_TIME</StartBoundary><Enabled>true</Enabled></TimeTrigger>", INTERVAL / 60),
            "", "PT4M")
    };
    let arguments = if arguments.is_empty() { arguments } else { format!("<Arguments>{arguments}</Arguments>") };
    Ok(format!(r#"<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers>{triggers}</Triggers>
  <Principals><Principal id="User">
    <UserId>CAIX_USER_SID</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel>
  </Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <ExecutionTimeLimit>{limit}</ExecutionTimeLimit>{options}
  </Settings>
  <Actions Context="User"><Exec><Command>{launcher}</Command>{arguments}</Exec></Actions>
</Task>"#))
}

#[cfg(any(test, windows))]
fn windows_watch_needs_start(state: &str) -> bool {
    matches!(state.trim(), "Ready" | "Queued" | "Disabled" | "Unknown")
}

#[cfg(windows)]
fn windows_agent_command(config: &PlatformConfig) -> std::process::Command {
    use std::os::windows::process::CommandExt;
    use base64ct::{Base64, Encoding};
    let script = include_str!("../../../install/windows-agent.ps1");
    let utf16: Vec<_> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut encoded = vec![0; Base64::encoded_len(&utf16)];
    let script = Base64::encode(&utf16, &mut encoded).expect("sized PowerShell command buffer");
    let mut command = std::process::Command::new("powershell.exe");
    command.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-EncodedCommand", script])
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .env_remove("CAIX_WATCH_MODE")
        .env_remove("CAIX_TASK_XML")
        .env_remove("CAIX_WATCH_XML")
        .env_remove("CAIX_TASK_SUFFIX");
    if let Some(dir) = &config.data_dir {
        command.env("CAIX_TASK_SUFFIX", job_name("", Some(dir)));
    }
    command
}

#[cfg(windows)]
pub fn ensure_windows_watch(config: &PlatformConfig) -> Result<()> {
    let mut command = windows_agent_command(config);
    let output = command.env("CAIX_WATCH_MODE", "state").output()?;
    if !output.status.success() {
        return Err("PowerShell could not check the CAIX watch task".into());
    }
    if windows_watch_needs_start(std::str::from_utf8(&output.stdout)?)
        && !command.env("CAIX_WATCH_MODE", "start").output()?.status.success()
    {
        return Err("PowerShell could not start the CAIX watch task".into());
    }
    Ok(())
}

#[cfg(windows)]
fn windows_agent(config: &PlatformConfig, directory: &Path, xml: Option<(&str, &str)>) -> Result<()> {
    if config.data_dir.is_none() && directory.as_os_str().as_encoded_bytes().contains(&b';') {
        return Err("The CAIX installation path cannot contain a semicolon".into());
    }
    let mut command = windows_agent_command(config);
    command.env("CAIX_INSTALL_DIRECTORY", directory);
    if let Some((tick, watch)) = xml {
        command.env("CAIX_TASK_XML", tick).env("CAIX_WATCH_XML", watch);
    }
    if !command.status()?.success() {
        return Err("PowerShell could not configure the CAIX task or user PATH".into());
    }
    Ok(())
}

#[cfg(windows)]
pub fn install(config: &PlatformConfig, executable: &Path) -> Result<()> {
    let launcher = executable.with_file_name("caix-tick.exe");
    if !launcher.is_file() {
        return Err("Expected caix-tick.exe next to caix.exe".into());
    }
    let launcher = launcher.to_str().ok_or("agent path must be UTF-8")?;
    let dir = config.data_dir.as_deref();
    let tick = windows_task_xml(launcher, dir, false)?;
    let watch = windows_task_xml(launcher, dir, true)?;
    windows_agent(config, executable.parent().ok_or("invalid executable location")?, Some((&tick, &watch)))
}

#[cfg(windows)]
pub fn remove(config: &PlatformConfig) -> Result<()> {
    windows_agent(config, &config.windows_install_dir(), None)
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn install(_: &PlatformConfig, _: &Path) -> Result<()> {
    Err("agent installation is supported on macOS and Linux".into())
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub fn remove(_: &PlatformConfig) -> Result<()> {
    Err("agent removal is supported on macOS and Linux".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_watch_starts_only_for_registered_nonrunning_tasks() {
        assert!(windows_watch_needs_start("Ready\r\n"));
        assert!(windows_watch_needs_start("Queued"));
        assert!(!windows_watch_needs_start("Running"));
        assert!(!windows_watch_needs_start(""));
    }

    #[test]
    fn custom_jobs_have_distinct_names_and_data_arguments() {
        let first = Path::new("/tmp/CAIX & One %");
        let second = Path::new("/tmp/CAIX Two");
        let label = launchd_label(Some(first), false);
        assert_ne!(label, launchd_label(Some(second), false));
        let hash = caix_core::sha256::sha256_hex(first.as_os_str().as_encoded_bytes());
        assert_eq!(label, format!("tech.allowanceindex.caix.{}", &hash[..8]));
        assert_eq!(launchd_label(None, false), "tech.allowanceindex.caix");
        let (service_name, timer_name) = unit_names(Some(first));
        assert_ne!((service_name.clone(), timer_name.clone()), unit_names(Some(second)));
        assert_eq!(unit_names(None), ("caix-tick.service".into(), "caix-tick.timer".into()));
        assert_eq!(service_name, format!("caix-tick.{}.service", &hash[..8]));
        assert_eq!(timer_name, format!("caix-tick.{}.timer", &hash[..8]));

        let mac = plist("/usr/bin/caix", &[], Some(first), false).unwrap();
        assert!(mac.contains(&format!("<key>Label</key><string>{label}</string>")));
        assert!(mac.contains("<string>--data-dir</string><string>/tmp/CAIX &amp; One %</string><string>tick</string>"));
        let (linux, _, _) = units("/usr/bin/caix", &[], Some(first)).unwrap();
        assert!(linux.contains(r#"ExecStart=:"/usr/bin/caix" --data-dir "/tmp/CAIX & One %%" tick"#));
        let windows = windows_task_xml(r"C:\bin\caix-tick.exe", Some(Path::new(r"C:\CAIX & One")), false).unwrap();
        assert!(windows.contains(r#"<Arguments>--data-dir "C:\CAIX &amp; One"</Arguments>"#));
        let task = "Allowance Index CAIX S-1-test";
        assert_eq!(job_name(task, None), task);
        assert_ne!(job_name(task, Some(first)), job_name(task, Some(second)));
        assert_eq!(job_name(task, Some(first)), format!("{task}.{}", &hash[..8]));
    }

    #[test]
    fn watch_jobs_are_resident_and_scoped_on_all_platforms() {
        let dir = Path::new("/tmp/CAIX & One");
        let mac = plist("/usr/bin/caix", &[], Some(dir), true).unwrap();
        assert!(mac.contains(&launchd_label(Some(dir), true)));
        assert!(mac.contains("<string>/tmp/CAIX &amp; One</string><string>watch</string>"));
        assert!(mac.contains("<key>KeepAlive</key><true/>"));
        assert!(!mac.contains("StartInterval"));
        let (_, _, linux) = units("/usr/bin/caix", &[], Some(dir)).unwrap();
        assert!(linux.contains(r#"ExecStart=:"/usr/bin/caix" --data-dir "/tmp/CAIX & One" watch"#));
        assert!(linux.contains("Restart=always"));
        assert!(linux.contains("WantedBy=default.target"));
        let windows = windows_task_xml(r"C:\bin\caix-tick.exe", Some(dir), true).unwrap();
        assert!(windows.contains("<LogonTrigger>"));
        assert!(windows.contains("<Hidden>true</Hidden>"));
        assert!(windows.contains("<ExecutionTimeLimit>PT0S</ExecutionTimeLimit>"));
        assert!(windows.contains(r#"<Arguments>--data-dir "/tmp/CAIX &amp; One" watch</Arguments>"#));
    }

    #[test]
    fn windows_task_uses_gui_launcher_and_interactive_user() {
        let xml = windows_task_xml(r"C:\Users\A & B\Programs\caix\caix-tick.exe", None, false).unwrap();
        assert!(xml.contains(r"<Command>C:\Users\A &amp; B\Programs\caix\caix-tick.exe</Command>"));
        assert!(xml.contains("<Repetition><Interval>PT5M</Interval></Repetition>"));
        assert!(xml.contains("<LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel>"));
        assert!(windows_task_xml("line\nbreak", None, false).is_err());
    }

    #[test]
    fn launchd_arguments_and_interval() {
        let job = plist("/tmp/space & <value>/caix", &[("PATH", "/tmp/a&b")], None, false).unwrap();
        assert!(job.contains("<string>/tmp/space &amp; &lt;value&gt;/caix</string><string>tick</string>"));
        assert!(job.contains("<key>StartInterval</key><integer>300</integer>"));
        assert!(job.contains("<key>PATH</key><string>/tmp/a&amp;b</string>"));
    }

    #[test]
    fn systemd_arguments_and_interval() {
        let (service, timer, _) = units("/tmp/a % \"$b/caix", &[("PATH", "/tmp/a\\b")], None).unwrap();
        assert!(service.contains("ExecStart=:\"/tmp/a %% \\\"$b/caix\" tick\n"));
        assert!(service.contains("Environment=\"PATH=/tmp/a\\\\b\""));
        assert!(timer.contains("OnActiveSec=300s\nOnUnitActiveSec=300s\n"));
        assert!(units("/tmp/line\nbreak", &[], None).is_err());
    }
}
