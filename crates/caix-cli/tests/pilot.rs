#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Home(PathBuf);

impl Home {
    fn create() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let serial = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("caix-cli-test-{}-{serial}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => {
                    fs::create_dir(path.join("claude-config")).unwrap();
                    return Self(path);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => panic!("{err}"),
            }
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_caix"));
        command.current_dir(&self.0)
            .env("HOME", &self.0)
            .env("USERPROFILE", &self.0)
            .env("ALLOWANCE_INDEX_HOME", self.0.join("data"))
            .env("CLAUDE_CONFIG_DIR", self.0.join("claude-config"))
            .env("CODEX_HOME", self.0.join("codex"))
            .env("WARDEN_SUPPORT_DIR", self.0.join("warden"))
            .env("TMPDIR", &self.0)
            .env("TEMP", &self.0)
            .env("TMP", &self.0)
            .env_remove("ALLOWANCE_INDEX_CLAUDE_PLAN")
            .env_remove("ALLOWANCE_INDEX_ANTIGRAVITY_PLAN");
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn settings(&self) -> PathBuf {
        self.0.join("claude-config/settings.json")
    }

    fn backup(&self) -> PathBuf {
        self.settings().with_file_name("settings.allowance-index-backup.json")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

fn success(output: Output) -> String {
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

fn refusal(output: Output, expected: &str) {
    assert_eq!(output.status.code(), Some(2));
    let stderr = std::str::from_utf8(&output.stderr).unwrap();
    assert!(stderr.contains(expected), "{stderr}");
}

fn canonical(path: &Path) -> String {
    caix_pilot::canonical_json(&fs::read(path).unwrap()).unwrap()
}

impl Home {
    fn antigravity_dir(&self) -> PathBuf {
        self.0.join(".gemini/antigravity-cli")
    }
}

#[test]
fn antigravity_keeps_its_built_in_line_and_restores_settings() {
    let home = Home::create();
    let dir = home.antigravity_dir();
    fs::create_dir_all(&dir).unwrap();
    let (settings, backup) = (dir.join("settings.json"), dir.join("settings.allowance-index-backup.json"));
    let original = br#"{"theme":"dark","model":"auto"}"#;
    fs::write(&settings, original).unwrap();
    assert!(success(home.run(&["connect-antigravity"])).contains("Connected Antigravity status line"));
    let wired = canonical(&settings);
    assert!(wired.contains("hook agy-status") && wired.contains(r#""stack_with_default":true"#), "{wired}");
    assert!(wired.contains(r#""theme":"dark""#), "{wired}");
    assert_eq!(fs::read(&backup).unwrap(), original);
    refusal(home.run(&["connect-antigravity"]), "Antigravity status-line backup already exists");
    // The Claude Code settings are untouched.
    assert!(!home.settings().exists());
    success(home.run(&["disconnect-antigravity"]));
    assert_eq!(canonical(&settings), caix_pilot::canonical_json(original).unwrap());
    assert!(!backup.exists());
    refusal(home.run(&["disconnect-antigravity"]), "No Antigravity status-line backup");
}

#[test]
fn antigravity_leaves_wardens_status_line_alone() {
    let home = Home::create();
    let dir = home.antigravity_dir();
    fs::create_dir_all(&dir).unwrap();
    let settings = dir.join("settings.json");
    let original = br#"{"statusLine":{"type":"command","command":"'/Applications/Warden.app/Contents/Helpers/WardenBridge' agy-status"}}"#;
    fs::write(&settings, original).unwrap();
    assert!(success(home.run(&["connect-antigravity"])).contains("Warden"));
    assert_eq!(fs::read(&settings).unwrap(), original);
    assert!(!dir.join("settings.allowance-index-backup.json").exists());
}

#[cfg(unix)]
#[test]
fn antigravity_chains_a_home_relative_command() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::create();
    let script = home.0.join("bin/myline");
    fs::create_dir_all(script.parent().unwrap()).unwrap();
    fs::write(&script, "#!/bin/sh\nprintf 'mine'\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    let dir = home.antigravity_dir();
    fs::create_dir_all(&dir).unwrap();
    let settings = dir.join("settings.json");
    // Antigravity expands a leading ~ itself and defaults `type` to "command".
    let original = br#"{"statusLine":{"command":"~/bin/myline","padding":1}}"#;
    fs::write(&settings, original).unwrap();
    success(home.run(&["connect-antigravity"]));
    let wired = canonical(&settings);
    assert!(wired.contains("hook agy-status --chain") && wired.contains(r#""padding":1"#), "{wired}");
    assert!(!wired.contains("stack_with_default"), "{wired}");
    let line = home.command().args(["hook", "agy-status", "--chain", "~/bin/myline"])
        .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).spawn().unwrap();
    let output = {
        use std::io::Write;
        let mut line = line;
        line.stdin.take().unwrap().write_all(br#"{"quota":{"gemini-weekly":{"remaining_fraction":0.9,"reset_time":"2026-12-03T09:00:00Z"}}}"#).unwrap();
        line.wait_with_output().unwrap()
    };
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(output.stdout, b"mine");
    success(home.run(&["disconnect-antigravity"]));
    assert_eq!(canonical(&settings), caix_pilot::canonical_json(original).unwrap());
}

#[test]
fn connect_missing_settings_and_restore_absent_or_null_status_line() {
    let home = Home::create();
    for original in [None, Some(b"{\"statusLine\":null,\"scalar\":1.0}".as_slice())] {
        if let Some(raw) = original {
            fs::write(home.settings(), raw).unwrap();
        }
        success(home.run(&["connect-claude"]));
        assert_eq!(fs::read(home.backup()).unwrap(), original.unwrap_or(b"{}"));
        assert!(canonical(&home.settings()).contains("hook claude-status"));
        assert!(!home.0.join(".claude/settings.json").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for path in [home.settings(), home.backup()] {
                assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
            }
        }
        success(home.run(&["disconnect-claude"]));
        assert_eq!(canonical(&home.settings()), caix_pilot::canonical_json(original.unwrap_or(b"{}")).unwrap());
        assert!(!home.backup().exists());
    }
    refusal(home.run(&["disconnect-claude"]), "No Claude status-line backup");
}

#[cfg(unix)]
#[test]
fn chained_direct_command_and_restore_preserve_later_edits() {
    use std::io::Write;
    use std::process::Stdio;

    let home = Home::create();
    let before = br#"{
        "statusLine":{"type":"command","command":"/bin/cat -u","padding":1},
        "other":["existing"]
    }"#;
    fs::write(home.settings(), before).unwrap();
    success(home.run(&["connect-claude"]));
    assert_eq!(fs::read(home.backup()).unwrap(), before);
    let connected = canonical(&home.settings());
    assert!(connected.contains("hook claude-status --chain '/bin/cat -u'"));
    assert!(connected.contains("\"padding\":1"));
    let mut hook = home.command().args(["hook", "claude-status", "--chain", "/bin/cat -u"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let stdin = br#"{"rate_limits":{"five_hour":{"used_percentage":13}}}"#;
    hook.stdin.take().unwrap().write_all(stdin).unwrap();
    let output = hook.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, stdin);
    let journal = home.0.join("data/usage-readings.jsonl");
    assert!(fs::read_to_string(journal).unwrap().contains("\"usedPercent\":13"));

    fs::write(home.settings(), connected.replace("\"existing\"", "\"existing\",\"later\"")).unwrap();
    success(home.run(&["disconnect-claude"]));
    assert_eq!(canonical(&home.settings()), r#"{"other":["existing","later"],"statusLine":{"command":"/bin/cat -u","padding":1,"type":"command"}}"#);
    assert!(!home.backup().exists());
}

#[test]
fn refuses_backup_overwrite_and_restore_after_changes_to_status_line() {
    let home = Home::create();
    fs::write(home.settings(), b"{}").unwrap();
    fs::write(home.backup(), b"original backup").unwrap();
    refusal(home.run(&["connect-claude"]), "backup already exists");
    assert_eq!(fs::read(home.backup()).unwrap(), b"original backup");
    assert_eq!(fs::read(home.settings()).unwrap(), b"{}");

    fs::remove_file(home.backup()).unwrap();
    success(home.run(&["connect-claude"]));
    let wired = canonical(&home.settings());
    for edited in [
        wired.replace("hook claude-status", "hook claude-status --chain /bin/true"),
        wired.replacen("\"type\":", "\"padding\":1,\"type\":", 1),
        wired.replace("claude-status", "agy-status"),
        "{}".to_owned(),
    ] {
        fs::write(home.settings(), &edited).unwrap();
        refusal(home.run(&["disconnect-claude"]), "statusLine changed");
        assert_eq!(fs::read_to_string(home.settings()).unwrap(), edited);
        assert_eq!(fs::read(home.backup()).unwrap(), b"{}");
    }
    fs::write(home.settings(), wired).unwrap();
    success(home.run(&["disconnect-claude"]));
}

#[test]
fn rejects_malformed_settings_and_unsafe_chains_without_writes() {
    let home = Home::create();
    for settings in ["[]", "{", r#"{"statusLine":{"type":"url","command":"anything"}}"#] {
        fs::write(home.settings(), settings).unwrap();
        assert_eq!(home.run(&["connect-claude"]).status.code(), Some(2));
        assert_eq!(fs::read_to_string(home.settings()).unwrap(), settings);
        assert!(!home.backup().exists());
    }
    for chain in ["claude --version", "codex exec", "agy", "env cat", "sudo cat",
        "/bin/sh -c 'agy'", "cat | cat", "cat hi;bye", "some-executable-that-does-not-exist"] {
        let settings = format!(r#"{{"statusLine":{{"type":"command","command":"{chain}"}}}}"#);
        fs::write(home.settings(), &settings).unwrap();
        assert_eq!(home.run(&["connect-claude"]).status.code(), Some(2), "{chain}");
        assert_eq!(fs::read_to_string(home.settings()).unwrap(), settings);
        assert!(!home.backup().exists());
    }
}

#[test]
fn pilot_commands_use_isolated_data_and_require_consent() {
    let home = Home::create();
    refusal(home.run(&["export", "--no-warden"]), "consent");
    assert!(!home.0.join("data/keys").exists());
    let id = success(home.run(&["identity"]));
    let id = id.trim();
    assert_eq!(id.len(), 64);
    // The real collector only sees synthetic journal rows on either side of
    // the requested horizon. Changing --since changes which row is exported.
    let journal = home.0.join("data/usage-readings.jsonl");
    fs::write(&journal, concat!(
        "{\"v\":1,\"id\":\"Claude-five_hour\",\"provider\":\"Claude\",\"at\":\"2026-11-02T01:00:00Z\",\"usedPercent\":2,\"resetsAt\":\"2026-11-02T05:00:00Z\",\"source\":\"statusLine\"}\n",
        "{\"v\":1,\"id\":\"Claude-five_hour\",\"provider\":\"Claude\",\"at\":\"2026-11-02T04:00:00Z\",\"usedPercent\":10,\"resetsAt\":\"2026-11-02T05:00:00Z\",\"source\":\"statusLine\"}\n",
        "{\"v\":1,\"id\":\"Claude-five_hour\",\"provider\":\"Claude\",\"at\":\"2026-11-30T01:00:00Z\",\"usedPercent\":2,\"resetsAt\":\"2026-11-30T05:00:00Z\",\"source\":\"statusLine\"}\n",
        "{\"v\":1,\"id\":\"Claude-five_hour\",\"provider\":\"Claude\",\"at\":\"2026-11-30T04:00:00Z\",\"usedPercent\":10,\"resetsAt\":\"2026-11-30T05:00:00Z\",\"source\":\"statusLine\"}\n",
    )).unwrap();
    success(home.run(&["export", "--i-consent-pilot-v1", "--since", "2026-11-01", "--no-warden", "--out", "pool/snapshot.json"]));
    let path = home.0.join("pool/snapshot.json");
    let snapshot = caix_pilot::load_export(&path).unwrap();
    assert_eq!(snapshot.windows.len(), 1);
    assert_eq!(snapshot.windows[0].day_utc, "2026-11-02");
    assert_eq!(snapshot.install_id, id);
}

#[test]
fn export_works_without_external_crypto_tools() {
    let home = Home::create();
    success(home.command().env("PATH", &home.0)
        .args(["export", "--consent", "--no-warden", "--out", "fixture.export.json"]).output().unwrap());
    assert!(home.0.join("fixture.export.json").exists());
    assert!(home.0.join("data/keys/ed25519.pem").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn scoped_uninstall_removes_only_its_job_and_data() {
    use std::os::unix::fs::PermissionsExt;

    let home = Home::create();
    let bin = home.0.join("bin");
    fs::create_dir(&bin).unwrap();
    let log = home.0.join("launchctl.log");
    let launchctl = bin.join("launchctl");
    fs::write(&launchctl, "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$CAIX_TEST_JOB_LOG\"\n").unwrap();
    fs::set_permissions(&launchctl, fs::Permissions::from_mode(0o700)).unwrap();
    let jobs = home.0.join("Library/LaunchAgents");
    let first = home.0.join("first");
    let second = home.0.join("second with spaces");
    let run = |dir: &Path, command: &str| {
        home.command().arg("--data-dir").arg(dir).arg(command)
            .env("PATH", std::env::join_paths([&bin, Path::new("/usr/bin")]).unwrap())
            .env("CAIX_TEST_JOB_LOG", &log)
            .output().unwrap()
    };

    for dir in [&first, &second] {
        success(run(dir, "selftest"));
        let identity = success(run(dir, "identity"));
        assert!(!identity.trim().is_empty());
        fs::create_dir(dir.join("inbox")).unwrap();
        fs::write(dir.join("inbox/enrolled"), format!(
            "https://example.test\n0\n{}\ncodex\n\n{}\n\n",
            "00".repeat(32), home.0.join("codex").display(),
        )).unwrap();
        success(run(dir, "install-agent"));
    }
    fs::write(home.settings(), b"{\"statusLine\":null}").unwrap();
    fs::write(home.backup(), b"owner backup").unwrap();
    let denied = run(&second, "connect-claude");
    assert!(!denied.status.success());
    assert!(String::from_utf8_lossy(&denied.stderr).contains("provider scope"));
    let filename = |dir: &Path| {
        let canonical = dir.canonicalize().unwrap();
        let hash = caix_core::sha256::sha256_hex(canonical.as_os_str().as_encoded_bytes());
        format!("tech.allowanceindex.caix.{}.plist", &hash[..8])
    };
    let first_job = jobs.join(filename(&first));
    let second_job = jobs.join(filename(&second));
    assert!(first_job.is_file() && second_job.is_file());
    let first_watch = jobs.join(filename(&first).replace("caix.", "caix-watch."));
    let second_watch = jobs.join(filename(&second).replace("caix.", "caix-watch."));
    assert!(first_watch.is_file() && second_watch.is_file());
    let default_job = jobs.join("tech.allowanceindex.caix.plist");
    fs::write(&default_job, "default job").unwrap();

    fs::write(&log, "").unwrap();
    success(run(&second, "uninstall"));
    let log = fs::read_to_string(log).unwrap();
    let label = second_job.file_stem().unwrap().to_str().unwrap();
    assert!(log.lines().any(|line| line.starts_with("bootout gui/") && line.ends_with(label)));
    let watch_label = second_watch.file_stem().unwrap().to_str().unwrap();
    assert!(log.lines().any(|line| line.starts_with("bootout gui/") && line.ends_with(watch_label)));
    assert!(log.lines().all(|line| line.ends_with(label) || line.ends_with(watch_label)));
    assert!(!second_job.exists() && !second_watch.exists());
    assert!(first_watch.is_file());
    assert!(first_job.is_file() && default_job.is_file());
    assert!(!second.join("keys").exists());
    assert!(!second.join("inbox/enrolled").exists());
    assert!(first.join("keys/ed25519.pem").is_file());
    assert!(first.join("inbox/enrolled").is_file());
    assert_eq!(fs::read(home.settings()).unwrap(), b"{\"statusLine\":null}");
    assert_eq!(fs::read(home.backup()).unwrap(), b"owner backup");
}

#[cfg(unix)]
#[test]
fn claude_push_trigger_preserves_stdout_and_the_chained_input_bytes() {
    use std::io::Write as _;
    use std::process::Stdio;

    let home = Home::create();
    let inbox = home.0.join("data/inbox");
    fs::create_dir_all(&inbox).unwrap();
    let input = b" { \"rate_limits\": { \"five_hour\": { \"used_percentage\": 13 } } }\n";
    let run = |chained: bool| {
        let mut command = home.command();
        command.args(["hook", "claude-status"]);
        if chained {
            command.args(["--chain", "/bin/cat"]);
        }
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped())
            .stderr(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        output.stdout
    };
    let plain = run(false);
    assert_eq!(run(true), input);
    assert!(!inbox.join("push-trigger-at").is_file());
    fs::write(inbox.join("enrolled"), format!("https://example.test\n0\n{}\ncodex\n\n\n\n", "00".repeat(32))).unwrap();
    assert_eq!(run(false), plain);
    assert!(!inbox.join("push-trigger-at").is_file());
    fs::write(inbox.join("enrolled"), format!("https://example.test\n0\n{}\nclaude\n\n\n\n", "00".repeat(32))).unwrap();
    fs::remove_file(home.0.join("data/usage-readings.jsonl")).unwrap();
    assert_eq!(run(false), plain);
    assert!(inbox.join("push-trigger-at").is_file());
    let until = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while !inbox.join("push-cursor").is_file() && std::time::Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(inbox.join("push-cursor").is_file());
    assert_eq!(run(true), input);
}
