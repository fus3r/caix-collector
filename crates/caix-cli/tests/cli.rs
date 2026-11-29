#[path = "fixtures/antigravity.rs"]
mod antigravity;

use caix_core::{journal, contracts::{Provider, ReadingSource, WindowKind}};
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!("caix-cli-test-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_caix"));
        command.current_dir(&self.0).env("HOME", &self.0).env("USERPROFILE", &self.0)
            .env("APPDATA", self.0.join("roaming")).env("LOCALAPPDATA", self.0.join("local"))
            .env("ALLOWANCE_INDEX_HOME", self.0.join("data")).env("WARDEN_SUPPORT_DIR", self.0.join("warden"))
            .env("CLAUDE_CONFIG_DIR", self.0.join(".claude")).env("CODEX_HOME", self.0.join(".codex"))
            .env_remove("ALLOWANCE_INDEX_CLAUDE_PLAN").env_remove("ALLOWANCE_INDEX_ANTIGRAVITY_PLAN");
        command
    }

    fn journal(&self) -> PathBuf { self.0.join("data/usage-readings.jsonl") }

    fn start(&self, args: &[&str], stdin: &[u8]) -> Child {
        let mut child = self.command().args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        if let Err(err) = child.stdin.take().unwrap().write_all(stdin) {
            assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
        }
        child
    }

    fn run(&self, args: &[&str], stdin: &[u8]) -> Output { self.start(args, stdin).wait_with_output().unwrap() }

    fn success(&self, args: &[&str], stdin: &[u8]) -> String {
        let result = self.run(args, stdin);
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        assert!(result.stderr.is_empty());
        String::from_utf8(result.stdout).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

const HOOK: &[u8] = br#"{"email":"no-leak@example.org","cwd":"C:\\my project","session_id":"do-not-store-me","rate_limits":{"five_hour":{"used_percentage":17.3,"resets_at":"2026-11-27T08:00:00Z"}},"content":[{"text":"secret conversation"}]}"#;

#[test]
fn concurrent_hook_preserves_samples_and_rejects_chains() {
    let f = Fixture::new();
    let args = ["hook", "claude-status"];
    let children: Vec<_> = (0..8).map(|_| f.start(&args, HOOK)).collect();
    for child in children {
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(String::from_utf8(output.stdout).unwrap().trim(), "Claude 5h 17.3%");
    }
    let path = f.journal();
    let data = fs::read_to_string(&path).unwrap();
    assert!((1..=8).contains(&data.lines().count()));
    assert_eq!(journal::read(&path).len(), data.lines().count());
    for private in ["no-leak", "my project", "do-not-store-me", "secret conversation"] {
        assert!(!data.contains(private));
    }
    for command in ["bash -lc foo", "C:\\Windows\\cmd.exe /c dir", "cat $(echo hi)", "echo x>out",
        "codex", "agy", "claude", "echo agy", "sh.exe"] {
        let output = f.run(&["hook", "claude-status", "--chain", command], HOOK);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
    }
    assert_eq!(fs::read_to_string(path).unwrap(), data);
}


#[test]
fn hook_preserves_unchanged_readings() {
    let fixture = Fixture::new();
    let input = br#"{"rate_limits":{"five_hour":{"used_percentage":17.3,"resets_at":1795766400.12345678}}}"#;
    fixture.success(&["hook", "claude-status"], input);
    fixture.success(&["hook", "claude-status"], input);
    assert_eq!(journal::read(&fixture.journal()).len(), 2);
    assert!(fs::read_to_string(fixture.journal()).unwrap().contains("last_seen_at"));
}

#[cfg(unix)]
#[test]
fn chain_receives_original_bytes_and_checks_resolved_name() {
    use std::os::unix::fs::symlink;
    use std::path::Path;
    let f = Fixture::new();
    let cat = ["/bin/cat", "/usr/bin/cat"].into_iter().find(|path| Path::new(path).is_file()).unwrap();
    assert_eq!(f.success(&["hook", "claude-status", "--chain", cat], HOOK).as_bytes(), HOOK);
    let fake = f.0.join("codex");
    fs::copy(cat, &fake).unwrap(); // Never execute this fixture under the blocked name.
    let alias = f.0.join("status");
    symlink(fake, &alias).unwrap();
    let rejected = f.command().args(["hook", "claude-status", "--chain"]).arg(alias).output().unwrap();
    assert_eq!(rejected.status.code(), Some(2));
}

#[test]
fn record_import_doctor_and_scan_with_explicit_roots() {
    let f = Fixture::new();
    assert_eq!(f.success(&["record", "claude", "--window", "7d", "--used", "21", "--resets-at", "1795766400"], b""),
        "Recorded 1 reading(s)\n");
    let import = br#"{"five_hour":{"used_percent":32},"primary":{"utilization":0.89},"gemini-7d":{"remaining_fraction":0.86,"reset_time":"2026-11-28T08:00:00+01:00"},"email":"no-leak@example.org"}"#;
    assert_eq!(f.success(&["import-usage", "-"], import), "Imported 3 reading(s)\n");
    let antigravity = br#"{"quota":{"gemini-weekly":{"used_percentage":24},"gemini-5h":{"used_percentage":0}}}"#;
    assert_eq!(f.success(&["hook", "agy-status"], antigravity), "Antigravity gemini-7d 24.0%\n");

    let saved = f.0.join("saved-usage.json");
    fs::write(&saved, br#"{"rate_limit":{"primary":{"used_percentage":91},"secondary":{"used_percentage":55}},"requests":["no-leak@example.org"]}"#).unwrap();
    let imported = f.command().arg("import-usage").arg(saved).args(["--provider", "codex"]).output().unwrap();
    assert!(imported.status.success());
    assert_eq!(imported.stdout, b"Imported 1 reading(s)\n");
    let readings = journal::read(&f.journal());
    assert_eq!(readings.len(), 6);
    assert!(readings.iter().any(|r| r.provider == Provider::Claude && r.kind == WindowKind::SevenDay && r.used_percent == 21.0 && r.reset == Some(1795766400.0)));
    assert!(readings.iter().any(|r| r.provider == Provider::Codex && r.used_percent == 91.0));
    assert!(readings.iter().any(|r| r.provider == Provider::Antigravity && r.source == ReadingSource::StatusLine));
    let doctor = f.success(&["doctor", "--no-warden", "--json"], b"");
    assert!(doctor.contains(r#""journal_count":6"#));
    assert!(doctor.contains(r#""journal_counts":{"Claude":2,"Codex":2,"Antigravity":2}"#));
    assert!(f.success(&["doctor", "--no-warden"], b"").contains("Meter mode"));

    let output = f.command().args(["scan", "--json", "--no-warden", "--no-cache", "--since", "2026-01-01", "--claude-dir"])
        .arg(f.0.join("claude-override"))
        .arg("--codex-dir").arg(f.0.join("codex-override"))
        .arg("--data-dir").arg(f.0.join("data"))
        .arg("--warden-dir").arg(f.0.join("ignored-warden"))
        .args(["--claude-plan", "max20", "--antigravity-plan", "ai-pro"])
        .output().unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let payload = String::from_utf8(output.stdout).unwrap();
    assert!(payload.contains(r#""schema":"caix-scan.v1","backend":"rust-caix""#));
    assert!(payload.contains(r#""claude_calls":0"#));
    assert!(!payload.contains("no-leak"));
    assert!(!f.0.join("data/scan-cache.v1.json").exists());

    let bad = f.run(&["record", "claude", "--window", "5h", "--used", "NaN"], b"");
    assert!(!bad.status.success());
    assert_eq!(journal::read(&f.journal()).len(), 6);
}

#[test]
fn scan_uses_antigravity_directory_override() {
    let f = Fixture::new();
    let root = antigravity::write_fixture(&f.0, &f.journal());

    let scan = f.success(&["scan", "--json", "--no-warden", "--antigravity-dir", root.to_str().unwrap()], b"");
    assert!(scan.contains(r#""antigravity_priced_calls":3"#));
    assert!(scan.contains(r#""priced_list_usd":12.4"#));
    assert!(scan.contains(r#""coverage_ok":true"#));
    for private in ["private-antigravity-root", "private-antigravity-session", "private Antigravity transcript",
            "private Antigravity thought", "private Antigravity tool"] {
        assert!(!scan.contains(private));
    }
}

#[test]
fn health_writes_report_from_local_readings() {
    let f = Fixture::new();
    f.success(&["record", "claude", "--window", "5h", "--used", "25"], b"");
    assert_eq!(f.success(&["health", "--out", "health.json"], b""), "Wrote health.json\n");
    let report = fs::read_to_string(f.0.join("health.json")).unwrap();
    assert!(report.contains(r#""readings":1,"calls":0"#), "{report}");
}

#[test]
fn help_and_dispatch_are_contributor_only() {
    let f = Fixture::new();
    let help = f.success(&["--help"], b"");
    assert!(!help.contains("Proprietary software"));
    assert!(!help.contains("caix-owner"));
    for command in ["enroll", "upload", "push", "watch", "tick", "health", "selftest",
        "install-agent", "uninstall", "update", "identity", "export", "connect-claude",
        "disconnect-claude", "connect-antigravity", "disconnect-antigravity", "scan", "doctor", "hook", "record",
        "import-usage"] {
        assert!(help.lines().any(|line| line.split_whitespace().nth(1) == Some(command)), "{command}");
    }
    for command in ["build", "status", "pool", "verify", "purge", "owner-dashboard", "owner-sync",
        "pull", "inbox-key", "health-check", "release-public-key", "release-manifest"] {
        assert!(!help.lines().any(|line| line.split_whitespace().nth(1) == Some(command)), "{command}");
        for args in [&[command][..], &[command, "--help"][..]] {
            let output = f.run(args, b"");
            assert_eq!(output.status.code(), Some(2), "{args:?}");
            assert!(output.stdout.is_empty(), "{args:?}");
            assert_eq!(output.stderr, b"caix: Unknown subcommand. See caix --help\n", "{args:?}");
        }
    }
}

#[test]
fn local_report_handles_no_meter_data_and_preserves_provider_order() {
    let f = Fixture::new();
    assert!(f.success(&["report", "--no-warden"], b"").to_lowercase().contains("no meter data yet."));
    for dir in [".claude/projects", ".codex/sessions", ".gemini/antigravity-cli"] {
        fs::create_dir_all(f.0.join(dir)).unwrap();
    }
    let json = f.success(&["report", "--no-warden", "--json"], b"");
    assert!(json.contains(r#""scope":"local_history""#));
    let order = ["Codex", "Claude", "Antigravity"].map(|provider| json.find(provider).unwrap());
    assert!(order[0] < order[1] && order[1] < order[2]);
    assert_eq!(json.matches(r#""windows":[]"#).count(), 3);
}

fn write_report_rollout(home: &std::path::Path, plan: &str) {
    let sessions = home.join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    let start = caix_core::inbox::now() - 10_000;
    let reset = start + 60_000;
    let mut rollout = String::new();
    for (i, points) in [0, 1, 2].into_iter().enumerate() {
        let at = start + i as u64 * 1200;
        rollout.push_str(&format!(concat!(
            "{{\"type\":\"turn_context\",\"timestamp\":{at},\"payload\":{{\"model\":\"gpt-6.2-sol\"}}}}\n",
            "{{\"type\":\"event_msg\",\"timestamp\":{at},\"payload\":{{\"type\":\"token_count\",",
            "\"info\":{{\"last_token_usage\":{{\"input_tokens\":1000000}}}},",
            "\"rate_limits\":{{\"plan_type\":\"{plan}\",\"secondary\":{{\"window_minutes\":10080,\"used_percent\":{points},\"resets_at\":{reset}}}}}}}}}\n"
        ), at=at, plan=plan, points=points, reset=reset));
    }
    fs::write(sessions.join("rollout-report.jsonl"), rollout).unwrap();
}

#[test]
fn local_report_reads_a_codex_plus_rollout_and_values_it_once() {
    let f = Fixture::new();
    write_report_rollout(&f.0.join(".codex"), "plus");
    let out = f.success(&["report", "--no-warden"], b"");
    assert!(out.contains("Your Codex Plus plan covered about $"), "{out}");
    assert!(out.contains("of work at API list prices in the last 30 days"), "{out}");
    assert!(out.contains("gpt-6.2-sol (100.0%)"), "{out}");
    assert!(out.contains("3.00 points/hour"), "{out}");
    let json = f.success(&["report", "--no-warden", "--json"], b"");
    let canonical = caix_pilot::canonical_json(json.as_bytes()).unwrap();
    assert!(canonical.contains(r#""headline_window_type":"7d""#));
    assert!(canonical.contains(r#""plan":"plus""#));
}

#[test]
fn report_and_preview_use_the_saved_provider_home() {
    let f = Fixture::new();
    let scoped = f.0.join("second installation");
    let plus = f.0.join("codex plus");
    write_report_rollout(&f.0.join(".codex"), "pro");
    write_report_rollout(&plus, "plus");
    fs::create_dir_all(f.0.join(".claude/projects")).unwrap();
    fs::create_dir_all(scoped.join("inbox")).unwrap();
    fs::write(scoped.join("inbox/enrolled"), format!(
        "https://fixture.invalid\n0\n{}\ncodex\n\n{}\n\n", "ab".repeat(32), plus.display(),
    )).unwrap();
    let dir = scoped.to_str().unwrap();

    let report = f.success(&["--data-dir", dir, "report", "--json"], b"");
    assert!(report.contains(r#""provider":"Codex","plan":"plus""#), "{report}");
    assert!(!report.contains(r#""provider":"Claude""#), "{report}");
    let preview = f.success(&["--data-dir", dir, "preview"], b"");
    assert!(preview.contains(r#""plan": "plus""#), "{preview}");
}

#[test]
fn local_only_has_no_jobs_or_update_check_and_keeps_a_private_invite() {
    let f = Fixture::new();
    let invite = "ab".repeat(32);
    assert_eq!(f.success(&["install-state"], b""), "local-only\n");
    f.success(&["store-invite", "--invite", &invite], b"");
    let path = f.0.join("data/inbox/invite");
    assert_eq!(fs::read_to_string(&path).unwrap(), invite);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
    }
    for command in ["update", "install-agent"] {
        let result = f.run(&[command], b"");
        assert_eq!(result.status.code(), Some(2));
    }
    assert!(f.success(&["tick", "--report"], b"").is_empty());
    assert!(!f.0.join("data/inbox/update-at").exists());
    assert!(!f.0.join("data/inbox/enrolled").exists());
}

#[cfg(windows)]
fn run_powershell_installer(f: &Fixture, invite: &str, answer: Option<&str>) -> Output {
    use base64ct::{Base64, Encoding};
    let exe = PathBuf::from(env!("CARGO_BIN_EXE_caix"));
    let tick = PathBuf::from(env!("CARGO_BIN_EXE_caix-tick"));
    let hash = |path: &PathBuf| caix_core::sha256::sha256_hex(&fs::read(path).unwrap());
    let pins = format!(
        "$BinaryUrl = 'https://fixture.invalid/caix.exe'\n$BinaryHash = '{}'\n$LauncherUrl = 'https://fixture.invalid/caix-tick.exe'\n$LauncherHash = '{}'",
        hash(&exe), hash(&tick)
    );
    let mut text = include_str!("../../../install/install.ps1")
        .replace("CAIX_VERSION_PLACEHOLDER", env!("CARGO_PKG_VERSION"))
        .replace("# CAIX_ARTIFACTS_PLACEHOLDER", &pins);
    if answer.is_some() {
        // Simulate an interactive host. Capture join before it can contact the inbox or register tasks.
        let start = text.find("                if ([Environment]::UserInteractive").unwrap();
        let end = start + text[start..].find("                    $Answer = Read-Host").unwrap();
        text.replace_range(start..end, "                if ($true) {\n");
        let invoke = "            & $Caix @args";
        assert_eq!(text.matches(invoke).count(), 1);
        text = text.replace(invoke, r#"
            if ($args[0] -eq 'join') {
                [IO.File]::WriteAllText((Join-Path $env:USERPROFILE 'join-command'), ($args -join ' '))
                return
            }
            & $Caix @args"#);
    }
    let script = f.0.join("install.ps1");
    fs::write(&script, text).unwrap();
    let installer = r#"
        function Invoke-WebRequest {
            param($Uri, $OutFile, [switch]$UseBasicParsing, $MaximumRedirection, $TimeoutSec)
            $Source = switch ($Uri) {
                'https://fixture.invalid/caix.exe' { $env:CAIX_TEST_EXE }
                'https://fixture.invalid/caix-tick.exe' { $env:CAIX_TEST_TICK }
                default { throw 'Unexpected download.' }
            }
            Copy-Item -LiteralPath $Source -Destination $OutFile
        }
        function Read-Host {
            param($Prompt)
            if (!$env:CAIX_TEST_INTERACTIVE) { throw 'Installer tried to prompt with redirected input.' }
            [Console]::WriteLine($Prompt)
            return $env:CAIX_TEST_ANSWER
        }
        & ([scriptblock]::Create([IO.File]::ReadAllText($env:CAIX_TEST_SCRIPT))) $env:CAIX_TEST_INVITE
    "#;
    let bytes: Vec<_> = installer.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let mut encoded = vec![0; Base64::encoded_len(&bytes)];
    let command = Base64::encode(&bytes, &mut encoded).unwrap();
    Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", command])
        .envs(f.command().get_envs().filter_map(|(key, val)| val.map(|value| (key, value))))
        .env("CAIX_TEST_SCRIPT", script).env("CAIX_TEST_EXE", exe).env("CAIX_TEST_TICK", tick)
        .env("CAIX_TEST_INVITE", invite)
        .env("CAIX_TEST_INTERACTIVE", if answer.is_some() { "1" } else { "" })
        .env("CAIX_TEST_ANSWER", answer.unwrap_or_default())
        .stdin(Stdio::null()).output().unwrap()
}

#[cfg(windows)]
#[test]
fn powershell_installer_with_redirected_input_stays_local_only() {
    let f = Fixture::new();
    let invite = "ab".repeat(32);
    let result = run_powershell_installer(&f, &invite, None);
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    let output = String::from_utf8(result.stdout).unwrap();
    assert!(output.contains("Installed for local use"));
    assert!(!output.contains("[y/N]"));
    assert_eq!(fs::read_to_string(f.0.join("data/inbox/invite")).unwrap(), invite);
    assert!(!f.0.join("data/inbox/enrolled").exists());
}

#[test]
fn join_with_redirected_input_shows_preview_and_does_not_enroll() {
    let f = Fixture::new();
    let invite = "01".repeat(32);
    let out = f.success(&["join", "--invite", &invite], b"y\n");
    assert!(out.contains("Sharing preview"));
    assert!(out.contains("still local-only"));
    assert!(!f.0.join("data/inbox/enrolled").exists());
}

#[test]
fn enroll_with_redirected_input_requires_explicit_consent() {
    let f = Fixture::new();
    let invite = "01".repeat(32);
    // An invalid origin also prevents real requests if the confirmation gate regresses.
    let args = ["enroll", "--server", "http://example.invalid", "--invite", &invite];
    let result = f.run(&args, b"y\n");
    assert_eq!(result.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&result.stdout).contains("Sharing preview"));
    assert!(String::from_utf8_lossy(&result.stderr).contains("Enrollment needs confirmation"));
    assert!(!f.0.join("data/inbox/enrolled").exists());

    let yes = f.command().args(args).arg("--yes").output().unwrap();
    assert_eq!(yes.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&yes.stderr).contains("expected an HTTPS server origin"));
}

#[cfg(windows)]
#[test]
fn powershell_installer_without_an_invite_stays_local_only() {
    let f = Fixture::new();
    let result = run_powershell_installer(&f, "", None);
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    let output = String::from_utf8_lossy(&result.stdout);
    assert!(output.contains("Sharing preview"));
    assert!(output.contains("Installed for local use. Joining the pilot needs an invite."));
    assert!(output.contains("https://allowanceindex.tech/join/"));
    assert!(f.0.join("local/Programs/caix/caix.exe").is_file());
    assert!(!f.0.join("data/inbox/invite").exists());
    assert_eq!(f.success(&["install-state"], b""), "local-only\n");
}

#[cfg(windows)]
#[test]
fn powershell_installer_prompts_before_deciding_whether_to_join() {
    let invite = "ab".repeat(32);
    for answer in ["y", "n", ""] {
        let f = Fixture::new();
        let result = run_powershell_installer(&f, &invite, Some(answer));
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        let output = String::from_utf8_lossy(&result.stdout);
        assert!(output.find("Sharing preview").unwrap() < output.find("[y/N]").unwrap());
        let command = f.0.join("join-command");
        let saved_invite = f.0.join("data/inbox/invite");
        if answer == "y" {
            assert_eq!(fs::read_to_string(command).unwrap(), format!("join --yes --invite {invite}"));
            assert!(!saved_invite.exists());
        } else {
            assert!(!command.exists());
            assert_eq!(fs::read_to_string(saved_invite).unwrap(), invite);
        }
    }
}

#[cfg(windows)]
#[test]
fn powershell_rerun_skips_held_binaries_and_backs_up_changed_files() {
    use std::os::windows::fs::OpenOptionsExt;

    let f = Fixture::new();
    let bin = f.0.join("local/Programs/caix");
    fs::create_dir_all(&bin).unwrap();
    fs::create_dir_all(f.0.join("data/inbox")).unwrap();
    let state = f.0.join("data/inbox/enrolled");
    let enrollment = b"https://fixture.invalid\n0\nsynthetic-key\n";
    fs::write(&state, enrollment).unwrap();
    let binaries = [
        ("caix", fs::read(env!("CARGO_BIN_EXE_caix")).unwrap()),
        ("caix-tick", fs::read(env!("CARGO_BIN_EXE_caix-tick")).unwrap()),
    ];
    // FILE_SHARE_READ lets the installer run and hash the executable, but prevents renaming it.
    let hold = |path| fs::OpenOptions::new().read(true).share_mode(1).open(path).unwrap();
    let held: Vec<_> = binaries.iter().map(|(name, bytes)| {
        let path = bin.join(format!("{name}.exe"));
        fs::write(&path, bytes).unwrap();
        hold(path)
    }).collect();
    let rerun = || {
        let result = run_powershell_installer(&f, "", None);
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
        assert!(String::from_utf8_lossy(&result.stdout).contains("already enrolled"));
    };
    rerun();
    assert_eq!(fs::read_dir(&bin).unwrap().count(), 3); // Two binaries and the update lock.
    drop(held);

    let held: Vec<_> = binaries.iter().map(|(name, _)| {
        let path = bin.join(format!("{name}.exe"));
        fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"old build").unwrap();
        let previous = bin.join(format!("{name}.previous.exe"));
        fs::write(&previous, b"held backup").unwrap();
        hold(previous)
    }).collect();
    rerun();
    for (name, expected) in &binaries {
        assert_eq!(fs::read(bin.join(format!("{name}.exe"))).unwrap(), *expected);
        assert_eq!(fs::read(bin.join(format!("{name}.previous.exe"))).unwrap(), b"held backup");
        let backup = fs::read_dir(&bin).unwrap().map(Result::unwrap)
            .find(|entry| entry.file_name().to_string_lossy().starts_with(&format!("{name}.previous-"))).unwrap();
        assert_eq!(fs::read(backup.path()).unwrap(), [expected.as_slice(), b"old build"].concat());
        if *name == "caix" {
            let recorded = fs::read_to_string(bin.join("caix.rollback")).unwrap();
            assert_eq!(bin.join(recorded.trim_end()), backup.path());
        }
    }
    assert_eq!(fs::read(state).unwrap(), enrollment);
    drop(held);

    // A denied replacement keeps the working name and its last successful rollback record.
    let path = bin.join("caix.exe");
    fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"held build").unwrap();
    let before = fs::read(&path).unwrap();
    let record = fs::read(bin.join("caix.rollback")).unwrap();
    let held = hold(path.clone());
    assert!(!run_powershell_installer(&f, "", None).status.success());
    assert_eq!(fs::read(path).unwrap(), before);
    assert_eq!(fs::read(bin.join("caix.rollback")).unwrap(), record);
    drop(held);
}

#[cfg(target_os = "macos")]
#[test]
fn both_mac_installations_register_jobs_on_the_same_executable() {
    use std::os::unix::fs::PermissionsExt;

    let f = Fixture::new();
    let launchctl = f.0.join("launchctl");
    fs::write(&launchctl, "#!/bin/sh\n[ \"$1\" = bootstrap ]\n").unwrap();
    fs::set_permissions(&launchctl, fs::Permissions::from_mode(0o700)).unwrap();
    let path = std::env::join_paths([f.0.as_path(), "/usr/bin".as_ref(), "/bin".as_ref()]).unwrap();
    let second = f.0.join("second account");
    for dir in [f.0.join("data"), second.clone()] {
        let root = dir.join("inbox");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("enrolled"), format!("https://fixture.invalid\n0\n{}\n", "ab".repeat(32))).unwrap();
        let mut command = f.command();
        if dir == second {
            command.arg("--data-dir").arg(&dir);
        }
        let result = command.arg("install-agent").env("PATH", &path).output().unwrap();
        assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    }
    let expected_exe = format!("<string>{}</string>", caix_cli::xml(env!("CARGO_BIN_EXE_caix")).unwrap());
    let expected_data = format!("<string>--data-dir</string><string>{}</string>",
        caix_cli::xml(second.canonicalize().unwrap().to_str().unwrap()).unwrap());
    let mut jobs = Vec::new();
    for entry in fs::read_dir(f.0.join("Library/LaunchAgents")).unwrap() {
        let plist = fs::read_to_string(entry.unwrap().path()).unwrap();
        assert!(plist.contains(&expected_exe), "{plist}");
        jobs.push((plist.contains(&expected_data), plist.contains("<string>watch</string>")));
    }
    jobs.sort_unstable();
    assert_eq!(jobs, [(false, false), (false, true), (true, false), (true, true)]);
}

#[cfg(target_os = "macos")]
#[test]
fn join_uses_the_saved_invite_and_retry_finishes_without_reenrolling() {
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let invite = "ad".repeat(32);
    f.success(&["store-invite", "--invite", &invite], b"");
    let curl = f.0.join("curl");
    fs::write(&curl, br#"#!/bin/sh
for arg do route=$arg; done
case $route in
    */v1/enroll) cat > "$CAIX_TEST_JOIN_DIR/enrolled-request"; printf true ;;
    */v1/upload) cat >/dev/null; printf true ;;
    *) exit 7 ;;
esac
"#).unwrap();
    let launchctl = f.0.join("launchctl");
    fs::write(&launchctl, b"#!/bin/sh\n[ -f \"$CAIX_TEST_JOIN_DIR/allow-agent\" ]\n").unwrap();
    for path in [&curl, &launchctl] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let run = || {
        f.command().args(["join", "--yes"]).env("CAIX_TEST_JOIN_DIR", &f.0)
            .env("PATH", std::env::join_paths([f.0.as_path(), std::path::Path::new("/usr/bin"), std::path::Path::new("/bin")]).unwrap())
            .output().unwrap()
    };
    assert!(!run().status.success());
    let request = f.0.join("enrolled-request");
    assert!(fs::read_to_string(&request).unwrap().starts_with(&format!("\"{invite}")));
    fs::remove_file(&request).unwrap();
    fs::write(f.0.join("allow-agent"), "").unwrap();
    let joined = run();
    assert!(joined.status.success(), "{}", String::from_utf8_lossy(&joined.stderr));
    assert!(!request.exists());
    assert!(!f.0.join("data/inbox/invite").exists());
    let again = run();
    assert!(again.status.success());
    assert_eq!(String::from_utf8(again.stdout).unwrap(), "CAIX is already enrolled.\n");
}

#[cfg(target_os = "macos")]
#[test]
fn leave_leaves_local_state_on_failure_and_erases_it_on_confirmation() {
    use caix_core::inbox as wire;
    use std::os::unix::fs::PermissionsExt;
    let f = Fixture::new();
    let data = f.0.join("data");
    let root = data.join("inbox");
    let identity = caix_pilot::inbox::Identity::open(&data.join("keys")).unwrap();
    fs::create_dir_all(root.join("queue")).unwrap();
    fs::create_dir_all(data.join("history-v1")).unwrap();
    let enrollment = format!("http://127.0.0.1:1\n0\n{}\n", wire::hex(&identity.key));
    fs::write(root.join("enrolled"), &enrollment).unwrap();
    fs::write(root.join("queue/example.box"), b"example").unwrap();
    fs::write(data.join(caix_core::CACHE_FILE), b"fixture").unwrap();
    fs::write(f.journal(), b"synthetic readings").unwrap();
    f.success(&["connect-claude"], b"");
    let settings = f.0.join(".claude/settings.json");
    let edited = fs::read_to_string(&settings).unwrap()
        .replace("hook claude-status", "hook claude-status --journal stale-hook.jsonl");
    assert!(edited.contains("--journal stale-hook.jsonl"));
    fs::write(&settings, &edited).unwrap();

    let curl = f.0.join("curl");
    fs::write(&curl, br#"#!/bin/sh
for arg do route=$arg; done
[ "$route" = http://127.0.0.1:1/v1/leave ] || exit 1
[ -f "$CAIX_TEST_LEAVE_DIR/reachable" ] || exit 7
cat > "$CAIX_TEST_LEAVE_DIR/leave-request"
printf '{"deleted":2}'
"#).unwrap();
    let launchctl = f.0.join("launchctl");
    fs::write(&launchctl, b"#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$CAIX_TEST_LEAVE_DIR/jobs\"\n").unwrap();
    for path in [&curl, &launchctl] {
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let run = |args: &[&str]| {
        f.command().args(args).env("CAIX_TEST_LEAVE_DIR", &f.0)
            .env("PATH", std::env::join_paths([f.0.as_path(), std::path::Path::new("/usr/bin"), std::path::Path::new("/bin")]).unwrap())
            .stdin(Stdio::null()).output().unwrap()
    };
    assert!(String::from_utf8(run(&["leave"]).stdout).unwrap().contains("cancelled"));
    let offline = run(&["leave", "--yes"]);
    assert!(!offline.status.success());
    let error = String::from_utf8(offline.stderr).unwrap();
    assert!(error.contains("inbox unreachable") && error.contains("Run caix leave to retry."));
    assert_eq!(fs::read_to_string(root.join("enrolled")).unwrap(), enrollment);
    assert!(root.join("queue/example.box").is_file());
    assert!(!f.0.join("jobs").exists());
    assert!(data.join("keys/ed25519.pem").is_file());

    fs::write(f.0.join("reachable"), b"").unwrap();
    let success = run(&["leave", "--yes"]);
    assert!(success.status.success(), "{}", String::from_utf8_lossy(&success.stderr));
    let stderr = String::from_utf8_lossy(&success.stderr);
    assert!(stderr.contains("could not restore a status line") && stderr.contains("Claude statusLine changed"), "{stderr}");
    assert_eq!(fs::read_to_string(settings).unwrap(), edited);
    assert!(String::from_utf8(success.stdout).unwrap().contains("Published aggregates stay"));
    let request = wire::unwrap_wire(&fs::read(f.0.join("leave-request")).unwrap()).unwrap();
    let signed = caix_pilot::inbox::verified(&request).unwrap();
    assert_eq!(signed.envelope.key, identity.key);
    assert_eq!(signed.envelope.kind, wire::Kind::Leave);
    assert_eq!(signed.envelope.payload, wire::LEAVE_PAYLOAD);
    assert!(fs::read_to_string(f.0.join("jobs")).unwrap().contains("bootout"));
    for path in ["inbox/enrolled", "inbox/queue", "history-v1", "usage-readings.jsonl", "keys", caix_core::CACHE_FILE] {
        assert!(!data.join(path).exists(), "{path}");
    }
    assert!(f.success(&["hook", "claude-status"], HOOK).is_empty());
    assert!(f.success(&["hook", "claude-status", "--journal", "stale-hook.jsonl"], HOOK).is_empty());
    assert!(!f.journal().exists());
    assert!(!f.0.join("stale-hook.jsonl").exists());
}
