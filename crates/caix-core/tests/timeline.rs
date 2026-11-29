//! End-to-end Codex pairing: rollouts on disk, through the file walk.
use caix_core::ScanOptions;
use caix_core::increments::{CodexPairing, codex_timeline, scan_increments, scan_increments_with};
use caix_core::platform::{OsFamily, PlatformConfig};
use caix_core::time::iso;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

const SECRET: &str = "fixture-secret-text";
const BASE: f64 = 1_800_000_000.0;
const RESET: f64 = 1_800_600_000.0;

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!("caix-timeline-test-{}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path { &self.0 }

    fn write(&self, relative: &str, text: &str) {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
}

impl Drop for Temp {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); }
}

fn line(at: f64, kind: &str, payload: &str) -> String {
    format!("{{\"timestamp\":\"{}\",\"type\":\"{kind}\",\"payload\":{payload}}}\n", iso(BASE + at))
}

fn usage([input, output]: [u64; 2]) -> String {
    format!(r#"{{"input_tokens":{input},"cached_input_tokens":0,"output_tokens":{output},"reasoning_output_tokens":0}}"#)
}

fn count(totals: [u64; 2], last: [u64; 2], pct: u32) -> String {
    format!(concat!(r#"{{"type":"token_count","info":{{"total_token_usage":{},"last_token_usage":{}}},"#,
        r#""rate_limits":{{"limit_id":"codex","plan_type":"prolite","primary":{{"used_percent":{},"window_minutes":10080,"resets_at":{}}}}}}}"#),
        usage(totals), usage(last), pct, RESET)
}

/// A call: an input-side line at `start`, output lines, then its usage record and token count.
fn call(out: &mut String, start: f64, end: f64, first: bool, totals: [u64; 2], last: [u64; 2], pct: u32) {
    let input = if first {
        format!(r#"{{"type":"message","role":"user","content":[{{"type":"input_text","text":"{SECRET}"}}]}}"#)
    } else {
        format!(r#"{{"type":"custom_tool_call_output","call_id":"x","output":"{SECRET}"}}"#)
    };
    if first {
        out.push_str(&line(start - 0.5, "turn_context", r#"{"model":"gpt-6.2-sol","effort":"xhigh"}"#));
    }
    out.push_str(&line(start, "response_item", &input));
    out.push_str(&line((start + end) / 2.0, "response_item", &format!(r#"{{"type":"reasoning","summary":[{{"text":"{SECRET}"}}]}}"#)));
    out.push_str(&line(end, "token_usage_record", &format!(r#"{{"usage":{}}}"#, usage(last))));
    out.push_str(&line(end + 0.002, "event_msg", &count(totals, last, pct)));
}

fn fixture(temp: &Temp) {
    // Rollout A: one long call [10, 40]. Rollout B: [15, 20], then [25, 32]. Each reading is the
    // account meter at its call's start: 3 until B's first call completes, then 4.
    let mut a = line(0.0, "session_meta", r#"{"id":"a"}"#);
    call(&mut a, 10.0, 40.0, true, [100_000, 1000], [100_000, 1000], 3);
    let mut b = line(0.0, "session_meta", r#"{"id":"b"}"#);
    call(&mut b, 15.0, 20.0, true, [50_000, 500], [50_000, 500], 3);
    call(&mut b, 25.0, 32.0, false, [60_000, 1500], [10_000, 1000], 4);
    temp.write(".codex/sessions/2027/01/15/rollout-a.jsonl", &a);
    temp.write(".codex/sessions/2027/01/15/rollout-b.jsonl", &b);
    // An archived copy of A must not be counted twice.
    temp.write(".codex/archived_sessions/rollout-a.jsonl", &a);
}

#[test]
fn scan_pairs_codex_readings_on_the_account_timeline_and_keeps_the_legacy_pairing() {
    let temp = Temp::new();
    fixture(&temp);
    let config = PlatformConfig::new(OsFamily::Linux, temp.path().into());
    let options = ScanOptions { use_cache: false, include_warden: false, ..Default::default() };

    let timeline = codex_timeline(&config, None);
    assert_eq!((timeline.calls.len(), timeline.readings.len()), (3, 3));
    assert_eq!((timeline.start_fallbacks, timeline.unreadable_files), (0, 0));
    let starts: Vec<_> = timeline.readings.iter().map(|r| ((r.snapshot - BASE) * 1e3).round() / 1e3).collect();
    assert_eq!(starts, [10.0, 15.0, 25.0]);

    let a9 = scan_increments(&config, &options, "local");
    assert_eq!(a9.codex_pairing, CodexPairing::CallStart);
    assert_eq!(a9.codex_pairing.label(), "account timeline at call start (A9.1)");
    assert!(a9.admission_charging_undetermined && a9.claude_pairing_unverified);
    assert_eq!(a9.decreasing_intervals, 0);
    let rows: Vec<_> = a9.increments.iter().filter(|i| i.cell == "Codex/prolite/7d").collect();
    assert_eq!(rows.len(), 2);
    // (10, 15]: nothing completed. (15, 25]: B's first call completed at 20, and the meter rose.
    assert_eq!((rows[0].delta_reading, rows[0].work_by_model.len()), (0, 0));
    assert_eq!(rows[1].delta_reading, 1);
    assert_eq!(rows[1].work_by_model, [("gpt-6.2-sol".to_owned(), (50_000.0 * 2.0 + 500.0 * 10.0) / 1e6)]);
    assert_eq!(a9.codex_admission_sensitivity.len(), 2);

    let legacy = scan_increments_with(&config, &options, "local", CodexPairing::Legacy);
    assert_eq!(legacy.codex_pairing.label(), "legacy pairing");
    assert!(!legacy.admission_charging_undetermined && legacy.codex_admission_sensitivity.is_empty());
    // At event time, A's late token count (meter 3) follows B's (meter 4): the cumulative meter falls.
    assert_eq!(legacy.decreasing_intervals, 1);
    let first = &legacy.increments[0];
    assert_eq!(first.delta_reading, 1);
    // The legacy pairing credits the reading's own call, which the reading does not contain.
    assert_eq!(first.work_by_model, [("gpt-6.2-sol".to_owned(), (10_000.0 * 2.0 + 1000.0 * 10.0) / 1e6)]);

    let shown = format!("{timeline:?}{a9:?}{legacy:?}");
    assert!(!shown.contains(SECRET), "rollout text reached the output");
}
