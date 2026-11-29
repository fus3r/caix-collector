use caix_core::contracts::{Provider, ReadingJournalRecord, ReadingSource, WindowKind};
use caix_core::platform::{OsFamily, PlatformConfig};
use caix_core::{CACHE_FILE, ScanOptions, default_journal, doctor, journal, scan, status, time};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, UNIX_EPOCH};

const SECRET_ID: &str = "deadbeef-1717-ffe1-9e65-34db18342129";
const SECRET_PATH: &str = "secret-customer-project";
const SECRET_EMAIL: &str = "fixture@example.org";
const SECRET_TEXT: &str = "fixture tool output hidden";

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("caix-core-test-{}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path { &self.0 }

    fn write(&self, relative: &str, text: impl AsRef<[u8]>) -> PathBuf {
        let path = self.path().join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }
}

impl Drop for Temp {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

fn at(raw: &str) -> f64 { time::parse_iso(raw.as_bytes()).unwrap() }

fn claude(timestamp: f64, id: &str, model: &str, output: u64, content: &str) -> String {
    format!(concat!(r#"{{"timestamp":{},"type":"assistant","cwd":"{}","sessionId":"{}","email":"{}", "#,
        r#""message":{{"model":"{}","id":"{}","usage":{{"output_tokens":{}}},"content":[{{"text":"{}"}}]}}}}"#,
        "\n"), timestamp, SECRET_PATH, SECRET_ID, SECRET_EMAIL, model, id, output, content)
}

fn rollout(base: f64, reset: f64) -> String {
    let mut body = format!(r#"{{"type":"session_meta","timestamp":{base},"payload":{{"id":"{SECRET_ID}","model":"gpt-6.2-sol"}}}}"#);
    body.push('\n');
    for i in 0..=5 {
        let at = base + i as f64 + 1.0;
        let output = i * 200000;
        body.push_str(&format!(concat!(r#"{{"type":"event_msg","timestamp":{},"payload":{{"type":"token_count","info":{{"total_token_usage":{{"output_tokens":{}}}}},"#,
            r#""rate_limits":{{"primary":{{"used_percent":{},"resets_at":{},"window_minutes":10080}},"plan_type":"plus"}}}}}}"#,"\n"), at, output, i, reset));
    }
    body
}

fn private_output(text: &str) {
    for secret in [SECRET_ID, SECRET_PATH, SECRET_EMAIL, SECRET_TEXT, "unknown-private-model"] {
        assert!(!text.contains(secret), "private string in output");
    }
}

#[test]
fn simulated_native_and_wsl_cli_desktop_and_journal_workflows() {
    use OsFamily::*;
    for (family, native, claude_app, codex_app) in [
        (Macos, "Library/Application Support/allowance-index", "Library/Application Support/Claude", "Applications/Codex.app"),
        (Linux, ".local/share/allowance-index", ".config/Claude", ".config/Codex"),
        (Windows, "AppData/Local/allowance-index", "AppData/Roaming/Claude", "AppData/Local/Programs/codex"),
        (Wsl2, ".local/share/allowance-index", "mnt/Users/Runner/AppData/Roaming/Claude", "mnt/Users/Runner/AppData/Roaming/Codex"),
    ] {
        let temp = Temp::new();
        let mut config = PlatformConfig::new(family, temp.path().into());
        let expected_warden = match family {
            Macos => "Library/Application Support/Warden",
            Windows => "AppData/Local/Warden",
            Linux | Wsl2 => ".local/share/warden",
        };
        if family == Wsl2 { config.wsl_users_dir = Some(temp.path().join("mnt/Users")); }
        assert_eq!(config.native_data_dir(), temp.path().join(native));
        assert_eq!(config.warden_support_dir(), temp.path().join(expected_warden));
        assert_eq!(config.antigravity_dir(), temp.path().join(".gemini/antigravity-cli"));

        let base = at("2026-11-26T10:00:00Z");
        let reset = base + 2700.0;
        let options = ScanOptions { use_cache: false, include_warden: true, now: base, ..Default::default() };
        let first = scan(&config, &options);
        assert!(first.surfaces.iter().all(|surface| !surface.detected));
        fs::create_dir_all(temp.path().join(claude_app)).unwrap();
        fs::create_dir_all(temp.path().join(codex_app)).unwrap();

        let path = default_journal(&config);
        let manual = ReadingJournalRecord::new(Provider::Claude, WindowKind::FiveHour, base, 17.3, Some(reset),
            ReadingSource::Provider).unwrap();
        journal::append(&path, &[manual]).unwrap();
        let import = format!(r#"{{"rate_limits":{{"five_hour":{{"utilization":0.25,"resets_at":{reset}}}}},"account":"{SECRET_EMAIL}"}}"#);
        let imported = status::parse_import(import.as_bytes(), Some(Provider::Claude), base + 30.0);
        assert_eq!(journal::append(&path, &imported).unwrap(), 1);
        let desktop = scan(&config, &options);
        assert_eq!(desktop.readings.len(), 2);
        assert_eq!(desktop.windows.len(), 1);
        assert!((desktop.windows[0].points_used - 7.7).abs() < 1e-12);
        assert_eq!(doctor(&config, false).journal_count, 2);
        let surface = |id| desktop.surfaces.iter().find(|diag| diag.id == id).unwrap();
        assert!(surface("claude-desktop").detected);
        assert_eq!(surface("claude-desktop").meter_mode, "manual_or_import");
        assert!(surface("codex-desktop").detected);
        assert!(!surface("claude-cli").detected);
        assert!(!surface("codex-cli").detected);
        private_output(&desktop.to_json());

        fs::remove_dir_all(temp.path().join(claude_app)).unwrap();
        fs::remove_dir_all(temp.path().join(codex_app)).unwrap();
        fs::remove_file(path).unwrap();
        let prefix = if family == Wsl2 { "mnt/Users/Runner/" } else { "" };
        temp.write(&format!("{prefix}.claude/projects/{SECRET_PATH}/log.jsonl"),
            claude(base, SECRET_ID, "claude-opus-5-5", 500_000, SECRET_TEXT));
        temp.write(&format!("{prefix}.codex/sessions/2026/11/rollout-one.jsonl"), rollout(base, reset));
        if family == Wsl2 {
            temp.write(".claude/projects/native/session.jsonl",
                claude(base, "second-id", "claude-opus-5-5", 500_000, SECRET_TEXT));
            temp.write("mnt/Users/Public/.claude/projects/ignored/session.jsonl",
                claude(base, "ignored-id", "claude-opus-5-5", 500_000, SECRET_TEXT));
        }
        let cli = scan(&config, &options);
        let detected = |id| cli.surfaces.iter().find(|diag| diag.id == id).unwrap().detected;
        assert!(detected("claude-cli") && detected("codex-cli"));
        assert!(!detected("warden") && !detected("claude-desktop"));
        assert_eq!(cli.claude_calls, if family == Wsl2 { 2 } else { 1 });
        assert_eq!(cli.windows.len(), 7);
        private_output(&cli.to_json());
    }
}

#[test]
fn antigravity_transcripts_price_and_pair_with_warden_journal() {
    let temp = Temp::new();
    let mut config = PlatformConfig::new(OsFamily::Macos, temp.path().into());
    config.antigravity_dir = Some(temp.path().join(SECRET_PATH));
    config.warden_dir = Some(temp.path().join("warden"));
    let logs = format!("{SECRET_PATH}/brain/{SECRET_ID}/.system_generated/logs");
    let row = |stamp, step, model, [input, output, cache]: [u64; 3]| format!(concat!(
        r#"{{"created_at":"{}","step_index":{},"model":"{}","input_tokens":{},"output_tokens":{},"cache_read_tokens":{},"#,
        r#""content":"{}","thinking":"private \uD800 thinking","tool_calls":[{{"text":"private tool call"}}]}}"#, "\n"),
        stamp, step, model, input, output, cache, SECRET_TEXT);
    let high = row("2026-11-26T10:10:00.123456Z", 7, "gemini-4-carbon-high", [1_000_000, 2_000_000, 3_000_000]);
    let unknown = row("2026-11-26T10:17:00Z", 8, "unknown-private-model-max", [7, 11, 13]);
    let after = row("2026-11-26T10:40:00Z", 9, "gemini-4-carbon-low", [0, 1_000_000, 0]);
    let checkpoint = concat!(
        r#"{"type":"CHECKPOINT","status":"DONE","step_index":12,"created_at":"2026-11-26T10:28:00Z","#,
        r#""input_tokens":1000000,"output_tokens":2000000,"cache_read_tokens":3000000,"content":"private checkpoint"}"#,
        "\n");
    let full = [after.as_str(), &high, &high, &unknown, checkpoint].concat();
    temp.write(&format!("{logs}/transcript_full.jsonl"), &full);
    temp.write(&format!("{logs}/transcript.jsonl"), full.clone() + &row(
        "2026-11-26T10:12:00Z", 10, "gemini-4-carbon-low", [0, 1_000_000, 0]));
    temp.write(&format!("{logs}/chunks/partial.jsonl"), row(
        "2026-11-26T10:12:00Z", 11, "gemini-4-carbon-low", [0, 1_000_000, 0]));
    temp.write(&format!("{SECRET_PATH}/brain/other-session/.system_generated/logs/transcript.jsonl"), row(
        "2026-11-26T10:20:00Z", 7, "gemini-4-carbon-xhigh", [0, 0, 1_000_000]));
    let diagnostic = |result: caix_core::DoctorResult| result.surfaces.into_iter().find(|row| row.id == "antigravity").unwrap();
    let without_meter = diagnostic(doctor(&config, false));
    assert!(without_meter.detected);
    assert_eq!(without_meter.meter_mode, "unconfigured");
    assert_eq!(without_meter.paired_windows, 0);

    let mut readings = String::new();
    for (kind, reset) in [("gemini-5h", "2026-11-26T14:00:00Z"), ("gemini-weekly", "2026-11-30T11:00:00Z")] {
        for (minute, percent) in [(0, 4), (30, 24)] {
            readings.push_str(&format!(concat!(
                r#"{{"v":1,"id":"Antigravity-{kind}","provider":"Antigravity","at":"2026-11-26T10:{minute:02}:00Z","#,
                r#""usedPercent":{percent},"resetsAt":"{reset}","source":"statusLine"}}"#, "\n"),
                kind = kind, minute = minute, percent = percent, reset = reset));
        }
    }
    temp.write("warden/usage-readings.jsonl", readings);
    temp.write("warden/quota-ledger.json", br#"{"finished":[
        {"window":"Antigravity-gemini-5h","resetsAt":"2026-11-26T14:00:00Z","percent":24}
    ]}"#);

    let result = scan(&config, &ScanOptions::default());
    assert_eq!(result.antigravity_priced_calls, 3);
    assert_eq!(result.windows.len(), 2);
    for kind in [WindowKind::GeminiFiveHour, WindowKind::GeminiWeek] {
        let window = result.windows.iter().find(|row| row.kind == kind).unwrap();
        assert_eq!(window.provider, Provider::Antigravity);
        assert_eq!(window.source, "status-hook");
        assert!(window.coverage_ok);
        assert_eq!(window.points_used, 20.0);
        assert!((window.priced_list_usd - 22.8).abs() < 1e-12);
        assert_eq!(window.unpriced_tokens, 31);
        let work = &window.work_by_model["gemini-4-carbon"];
        assert_eq!(work.calls, 2);
        assert_eq!(work.effort_shares, BTreeMap::from([("high", 0.5), ("xhigh", 0.5)]));
    }
    let doctor_result = doctor(&config, true);
    for json in [result.to_json(), doctor_result.to_json()] {
        private_output(&json);
        for secret in ["private tool call", "private checkpoint", "thinking", "transcript_full.jsonl", "other-session"] {
            assert!(!json.contains(secret));
        }
        assert!(!json.contains(temp.path().to_str().unwrap()));
    }
    let with_meter = diagnostic(doctor_result);
    assert_eq!(with_meter.meter_mode, "status_hook");
    assert_eq!(with_meter.paired_windows, 2);
}

#[test]
fn platform_overrides_and_wsl_detection() {
    let temp = Temp::new();
    assert_eq!(OsFamily::detect("linux", &BTreeMap::new(), b"Linux Microsoft x86"), OsFamily::Wsl2);
    let env = BTreeMap::from([("WSL_DISTRO_NAME".into(), OsString::from("Ubuntu"))]);
    assert_eq!(OsFamily::detect("linux", &env, b""), OsFamily::Wsl2);
    assert_eq!(OsFamily::detect("windows", &env, b"Microsoft"), OsFamily::Windows);
    let mut config = PlatformConfig::new(OsFamily::Windows, temp.path().into());
    let local = temp.path().join("local-env");
    let xdg = temp.path().join("xdg");
    config.env.insert("LOCALAPPDATA".into(), local.clone().into());
    assert_eq!(config.windows_install_dir(), local.join("Programs").join("caix"));
    assert_eq!(config.native_data_dir(), local.join("allowance-index"));
    config.env.insert("XDG_DATA_HOME".into(), xdg.clone().into());
    assert_eq!(config.native_data_dir(), xdg.join("allowance-index"));
    config.env.insert("ALLOWANCE_INDEX_HOME".into(), local.clone().into());
    assert_eq!(config.native_data_dir(), local);
    config.data_dir = Some(xdg.clone());
    assert_eq!(config.native_data_dir(), xdg);
}

#[test]
fn open_rollout_is_selected_after_cutoff_and_invalidates_live_cache() {
    let temp = Temp::new();
    let mut config = PlatformConfig::new(OsFamily::Linux, temp.path().into());
    config.provider_scope = caix_core::platform::ProviderScope::parse("codex").unwrap();
    let path = temp.write(".codex/sessions/rollout-open.jsonl", "");
    let start = 1_700_000_000.0;
    let old = UNIX_EPOCH + Duration::from_secs(start as u64 - 60);
    let freeze = || {
        File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
        assert_eq!(File::open(&path).unwrap().metadata().unwrap().modified().unwrap(), old);
    };
    let mut writer = File::options().append(true).open(&path).unwrap();
    let call = |at: f64, input: u64| format!(concat!(
        "{{\"type\":\"turn_context\",\"timestamp\":{},\"payload\":{{\"model\":\"gpt-6.2-sol\"}}}}\n",
        "{{\"type\":\"event_msg\",\"timestamp\":{},\"payload\":{{\"type\":\"token_count\",",
        "\"info\":{{\"last_token_usage\":{{\"input_tokens\":{}}}}}}}}}\n"
    ), at, at + 0.5, input);
    writer.write_all(call(start - 2.0, 1000).as_bytes()).unwrap();
    freeze();
    let before = caix_core::recent_rollouts(&config);
    let cached = caix_core::health::push_codex(&before, b"", start - 10.0);
    assert_eq!(cached.calls.len(), 1);

    use caix_core::health::{LogSizes, indexed_snapshot};
    let collect = |cutoff, sizes: &mut LogSizes| {
        indexed_snapshot(&config, cutoff, start + 10.0, &Default::default(), &mut LogSizes::default(), sizes).2
    };
    let mut first_sizes = LogSizes::default();
    assert_eq!(collect(start - 10.0, &mut first_sizes).len(), 1);
    let baseline = first_sizes.encode();
    let mut sizes = LogSizes::decode(baseline.as_bytes());
    assert!(collect(start - 10.0, &mut sizes).is_empty(), "skip an unchanged file before the cutoff");
    assert_eq!(sizes.encode(), baseline);

    writer.write_all(call(start + 1.0, 2000).as_bytes()).unwrap();
    writer.flush().unwrap();
    freeze();
    let calls = collect(start, &mut sizes);
    assert_eq!(calls.len(), 1, "only the new call should pass the timestamp cutoff");
    assert_eq!(calls[0].counts[0], 2000);
    assert_ne!(sizes.encode(), baseline);

    let (report, _) = caix_core::health::collect(
        &config, start, start + 10.0, &Default::default(), false,
    );
    assert_eq!(report.calls, 1, "manual health should find recent open rollouts without an index");
    let after = caix_core::recent_rollouts(&config);
    assert_eq!(before[0].2, after[0].2);
    assert!(after[0].1 > before[0].1);
    assert_ne!(caix_core::rollout_stamp(&before), caix_core::rollout_stamp(&after));
    let live = caix_core::health::push_codex(&after, cached.cache.as_bytes(), start - 10.0);
    assert_eq!(live.calls.len(), 2);
    drop(writer);
}

#[test]
fn manual_collection_looks_back_seven_days_without_an_index() {
    let temp = Temp::new();
    let config = PlatformConfig::new(OsFamily::Linux, temp.path().into());
    let since = 1_700_000_000.0;
    for (days, offset) in [(7, 0.0), (8, 100.0)] {
        let path = temp.write(&format!(".codex/sessions/rollout-{days}.jsonl"),
            rollout(since + offset, since + 600.0));
        let file = File::options().write(true).open(path).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs(since as u64 - days * 86_400)).unwrap();
    }
    let (report, _) = caix_core::health::collect(&config, since, since + 200.0, &Default::default(), false);
    assert!(report.calls > 0);
    let result = scan(&config, &ScanOptions { since: Some(since), ..Default::default() });
    assert!(!result.readings.is_empty());
    assert!(result.readings.iter().all(|row| row.at < since + 100.0));
    let (_, _, calls, _) = caix_core::health::snapshot(&config, since, since + 200.0, &Default::default(), false);
    assert!(calls.iter().all(|call| call.end < since + 100.0));
}

#[test]
fn incremental_cache_reuses_only_unchanged_files_and_stores_no_identifiers() {
    let temp = Temp::new();
    let config = PlatformConfig::new(OsFamily::Linux, temp.path().into());
    let base = at("2026-11-26T10:00:00Z");
    let padding = SECRET_TEXT.repeat(4_096);
    for n in 0..24 {
        temp.write(&format!(".claude/projects/{SECRET_PATH}/transcript-{n}.jsonl"),
            claude(base + n as f64, &format!("{SECRET_ID}-{n}"), "claude-haiku-5-5[fast]", 20000, &padding));
    }
    let session = temp.write(".codex/sessions/rollout-one.jsonl", rollout(base, base + 600.0));
    let before = scan(&config, &ScanOptions::default());
    let warm = scan(&config, &ScanOptions::default());
    assert_eq!(before.cache_hits, 0);
    assert_eq!(warm.cache_hits, 25);
    assert_eq!(warm.claude_calls, 24);
    assert_eq!(before.windows, warm.windows);
    assert_eq!(before.readings, warm.readings);
    assert_eq!(before.claude_priced_usd, warm.claude_priced_usd);
    eprintln!("cache fixture cold {:.2} ms and warm {:.2} ms", before.elapsed_ms, warm.elapsed_ms);
    let cache = config.native_data_dir().join(CACHE_FILE);
    let first_cache = fs::read_to_string(&cache).unwrap();
    private_output(&first_cache);
    assert!(!first_cache.contains('"'));
    let mtime = session.metadata().unwrap().modified().unwrap();
    File::options().write(true).open(&session).unwrap().set_modified(mtime + Duration::from_secs(1)).unwrap();
    assert_eq!(scan(&config, &ScanOptions::default()).cache_hits, 24);
    fs::write(&session, rollout(base + 10.0, base + 6000.0)).unwrap();
    let changed = scan(&config, &ScanOptions::default());
    assert_eq!(changed.cache_hits, 24);
    assert_ne!(changed.readings, before.readings);
    let saved = fs::read(&cache).unwrap();
    let disabled = scan(&config, &ScanOptions { use_cache: false, ..Default::default() });
    assert_eq!(disabled.cache_hits, 0);
    assert_eq!(disabled.windows, changed.windows);
    assert_eq!(saved, fs::read(&cache).unwrap());

    for entry in fs::read_dir(temp.path().join(format!(".claude/projects/{SECRET_PATH}"))).unwrap() {
        let file = File::options().write(true).open(entry.unwrap().path()).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_secs((base - 8.0 * 86400.0) as u64)).unwrap();
    }
    let cutoff = time::date(b"2026-11-26").unwrap();
    assert_eq!(scan(&config, &ScanOptions { since: Some(cutoff), ..Default::default() }).claude_calls, 0);
}

#[test]
fn zstd_streaming_and_cache() {
    let temp = Temp::new();
    let config = PlatformConfig::new(OsFamily::Linux, temp.path().into());
    let base = at("2026-11-26T10:00:00Z");
    let file = temp.write(".codex/archived_sessions/rollout-one.jsonl", rollout(base, base + 600.0));
    let opts = ScanOptions { use_cache: false, ..Default::default() };
    let plain = scan(&config, &opts);
    let data = fs::read(&file).unwrap();
    let mut zipped = b"\x28\xb5\x2f\xfd\xa0".to_vec();
    zipped.extend((data.len() as u32).to_le_bytes());
    zipped.extend_from_slice(&((data.len() as u32) << 3 | 1).to_le_bytes()[..3]);
    zipped.extend(data);
    temp.write(".codex/archived_sessions/rollout-one.jsonl.zst", zipped);
    fs::remove_file(&file).unwrap();
    let compressed = scan(&config, &ScanOptions::default());
    let cached = scan(&config, &ScanOptions::default());
    assert_eq!(compressed.windows, plain.windows);
    assert_eq!(cached.windows, compressed.windows);
    assert_eq!(cached.cache_hits, 1);
}

#[test]
fn warden_tracker_replay_dedup_and_optional_bypass() {
    let temp = Temp::new();
    let mut config = PlatformConfig::new(OsFamily::Macos, temp.path().into());
    config.warden_dir = Some(temp.path().join("warden"));
    let reset = at("2026-11-27T08:00:00Z");
    let apple_reset = reset - 978_307_200.0;
    let observed = apple_reset - 3600.0;
    let claude = claude(reset - 86400.0, SECRET_ID, "claude-fable-5-2", 500_000, SECRET_TEXT) +
        &claude(reset - 86300.0, "another", "unknown-private-model", 1000, SECRET_TEXT);
    temp.write(".claude/projects/private/transcript.jsonl", claude);
    temp.write(".codex/sessions/rollout-one.jsonl", rollout(reset - 3601.0, reset));
    temp.write("warden/quota-ledger.json", format!(r#"{{
        "version":1,"finished":[
            {{"window":"Claude-seven_day","percent":69,"resetsAt":{apple_reset},"projects":{{"{SECRET_PATH}":69}},"pricedPoints":41.5,"dollars":502}},
            {{"window":"Codex-primary","percent":5,"resetsAt":{apple_reset},"pricedPoints":5,"dollars":50}}
        ],
        "trackers":{{"{SECRET_ID}":{{"window":{{"observedAt":{observed},"email":"{SECRET_EMAIL}"}},"period":{{
            "window":"Claude-seven_day","percent":81,"resetsAt":{apple_reset},"projects":{{"C:\\private\\{SECRET_PATH}":81}},"pricedPoints":65.8,"dollars":820
        }}}}}}
    }}"#));
    let manual_at = reset - 7200.0;
    let native = config.legacy_data_dir().join("usage-readings.jsonl");
    let manual = ReadingJournalRecord::new(Provider::Claude, WindowKind::SevenDay, manual_at, 15.0, Some(reset), ReadingSource::StatusLine).unwrap();
    journal::append(&native, &[manual]).unwrap();
    temp.write("warden/usage.json", format!(r#"[{{"id":"Claude-seven_day","provider":"Claude","observedAt":"{}","usedPercent":22,"resetsAt":"{}","source":"accountPoll","email":"{SECRET_EMAIL}"}}]"#,
        time::iso(manual_at + 100.0), time::iso(reset)));
    let options = ScanOptions { use_cache: false, now: reset - 1800.0, ..Default::default() };
    let result = scan(&config, &options);
    let claude = result.windows.iter().find(|row| row.provider == Provider::Claude).unwrap();
    assert_eq!(claude.at, reset - 3600.0);
    assert_eq!(claude.points_used, 150.0);
    assert_eq!(claude.unpriced_tokens, 1000);
    assert!(claude.mid_window_reset && claude.coverage_ok);
    assert_eq!(claude.source, "warden-ledger");
    assert_eq!(result.windows.iter().filter(|row| row.provider == Provider::Claude).count(), 1);
    assert_eq!(result.windows.iter().filter(|row| row.kind == WindowKind::SevenDay && row.provider == Provider::Codex).count(), 1);
    assert_eq!(result.replay_windows.len(), 1);
    assert_eq!(result.replay_windows[0].priced_list_usd, 502.0);
    assert_eq!(result.replay_windows[0].points_used, 41.5);
    private_output(&result.to_json());

    let without = scan(&config, &ScanOptions { include_warden: false, ..options });
    assert!(without.replay_windows.is_empty());
    assert!(without.windows.iter().all(|row| row.source == "codex-rollout"));
    assert_eq!(without.readings.iter().filter(|r| r.provider == Provider::Claude).count(), 1);
    assert!(result.surfaces.iter().any(|row| row.id == "warden" && row.detected));
    assert!(!without.surfaces.iter().any(|row| row.id == "warden" && row.detected));
}
