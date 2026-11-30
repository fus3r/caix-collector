//! Local diagnostics. Only aggregate counters leave this module.
use crate::contracts::{Call, Plans, Provider, ReadingJournalRecord, ReadingSource, WindowKind};
use crate::increments::{self, CodexPairing, Increment, IncrementWork};
use crate::json::Value;
use crate::pricing::Model;
use crate::platform::{PlatformConfig, ProviderScope};
use crate::{antigravity, claude, codex_timeline, disk, journal, segments, status, time};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::Path;
pub use crate::disk::LogSizes;

pub const CHECKS: [&str; 9] = [
    "meter_monotonic", "reset_cadence", "mapped_models", "unique_calls", "claude_status_coverage",
    "call_start_order", "parse_json", "parse_fields", "read_files",
];

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Report {
    pub providers: ProviderScope,
    pub faults: [u64; CHECKS.len()],
    pub readings: u64,
    pub calls: u64,
    pub upload_latency_seconds: Option<[u64; 2]>,
}

impl Report {
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes: Vec<_> = self.faults.into_iter().chain([self.readings, self.calls]).flat_map(u64::to_be_bytes).collect();
        if self.providers != ProviderScope::default() || self.upload_latency_seconds.is_some() {
            bytes.push(self.providers.bits());
        }
        if let Some(latency) = self.upload_latency_seconds {
            bytes.extend(latency.into_iter().flat_map(u64::to_be_bytes));
        }
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        const COUNTER_BYTES: usize = (CHECKS.len() + 2) * 8;
        let (providers, upload_latency_seconds) = match bytes.get(COUNTER_BYTES..)? {
            [] => (ProviderScope::default(), None),
            [bits] => (ProviderScope::from_bits(*bits)?, None),
            [bits, latency @ ..] if latency.len() == 16 => (ProviderScope::from_bits(*bits)?, Some([
                u64::from_be_bytes(latency[..8].try_into().ok()?),
                u64::from_be_bytes(latency[8..].try_into().ok()?),
            ])),
            _ => return None,
        };
        let read = |i| u64::from_be_bytes(bytes[i * 8..(i + 1) * 8].try_into().unwrap());
        Some(Self { providers, faults: std::array::from_fn(read), readings: read(CHECKS.len()), calls: read(CHECKS.len() + 1), upload_latency_seconds })
    }

    pub fn json(&self) -> String {
        let counters = CHECKS.iter().zip(self.faults).map(|(key, n)| format!("\"{key}\":{n}")).collect::<Vec<_>>();
        let latency = self.upload_latency_seconds.map_or_else(String::new, |[median, p95]| {
            format!(r#","upload_latency_median_seconds":{median},"upload_latency_p95_seconds":{p95}"#)
        });
        format!("{{\"providers\":\"{}\",{},\"readings\":{},\"calls\":{}{latency}}}", self.providers.names(), counters.join(","), self.readings, self.calls)
    }
}

const RESET_TOLERANCE: f64 = 120.0;
const WEEKLY_CADENCE_TOLERANCE: f64 = 7200.0;
// A status line is emitted per turn, so several API calls can share one update.
const CLAUDE_STATUS_GRACE: f64 = 300.0;

/// Earlier readings that set where each meter stands at the start of a window: a weekly period plus a day.
const SEGMENT_CONTEXT_SECONDS: f64 = 8.0 * 86_400.0;

impl Report {
    /// `context` holds the readings before the window, which only place the meters (`segments::decreases`).
    fn meters(&mut self, rows: &[ReadingJournalRecord], context: &[ReadingJournalRecord]) {
        self.readings = rows.len() as u64;
        let mut latest = BTreeMap::new();
        let mut rows = rows.to_vec();
        rows.sort_by(|a, b| a.at.total_cmp(&b.at));
        self.faults[0] += segments::decreases(&rows, context);
        for row in rows {
            let previous = latest.insert((row.provider, row.kind), row);
            let duration = row.kind.minutes().map(|minutes| f64::from(minutes) * 60.0);
            if let Some((reset, duration)) = row.reset.zip(duration) {
                if reset < row.at - RESET_TOLERANCE || reset > row.at + duration + RESET_TOLERANCE {
                    self.faults[1] += 1;
                }
            }
            if let Some(old) = previous {
                let change = old.reset.zip(row.reset).map(|(a, b)| b - a);
                if let Some((delta, duration)) = change.zip(duration)
                    && delta.abs() > RESET_TOLERANCE
                {
                    let min_advance = delta >= duration - RESET_TOLERANCE;
                    let valid_advance = if matches!(row.kind, WindowKind::SevenDay | WindowKind::FableWeek | WindowKind::GeminiWeek) {
                        // Weekly clock changes and skipped periods are allowed.
                        let cycles = (delta / duration).round();
                        cycles >= 1.0 && (delta - cycles * duration).abs() <= WEEKLY_CADENCE_TOLERANCE
                    } else {
                        // A new short window can start after an idle gap.
                        min_advance
                    };
                    if !valid_advance || old.reset.is_some_and(|reset| row.at < reset - RESET_TOLERANCE) {
                        self.faults[1] += 1;
                    }
                }
            }
        }
    }

    fn call(&mut self, call: &Call, duplicate: bool, inverted: bool) {
        self.calls += 1;
        self.faults[2] += u64::from(call.model.name() == "unknown");
        self.faults[3] += u64::from(duplicate);
        self.faults[5] += u64::from(inverted);
    }

    fn coverage(&mut self, rows: &[ReadingJournalRecord], calls: &[Call], now: f64) {
        let mut status: Vec<_> = rows.iter().filter(|r| r.provider == Provider::Claude && r.source == ReadingSource::StatusLine)
            .map(|r| r.at).collect();
        status.sort_by(f64::total_cmp);
        for call in calls {
            if now - call.at < CLAUDE_STATUS_GRACE {
                continue;
            }
            let next = status.partition_point(|&at| at < call.at - CLAUDE_STATUS_GRACE);
            if status.get(next).is_none_or(|&at| at > call.at + CLAUDE_STATUS_GRACE) {
                self.faults[4] += 1;
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct LocalCall {
    pub provider: Provider,
    pub start: f64,
    pub end: f64,
    pub model: &'static str,
    pub counts: [u64; 5],
    pub reasoning: u64,
    pub effort: u8,
    pub error: u8,
}

impl LocalCall {
    fn new(provider: Provider, start: f64, call: Call, error: u8) -> Self {
        Self { provider, start, end: call.at, model: call.model.name(), counts: call.counts,
            reasoning: call.reasoning, effort: call.effort, error }
    }
}

/// Claude Code draws its status line only in an interactive terminal session, whose lines carry the entrypoint
/// `cli`. Print mode (`claude -p`), the SDKs and the desktop app record other entrypoints and never run the
/// status-line hook. Lines without an entrypoint come from older versions and stay in the coverage check.
fn shows_status_line(entrypoint: Value) -> bool {
    entrypoint.bytes().is_none_or(|name| name == b"cli")
}

/// Pushes one flag to `status_line` per revision pushed to `output`: whether that call's client shows the status line.
fn claude_rows(reader: impl io::BufRead, since: f64, report: &mut Report, output: &mut Vec<claude::Revision>,
    status_line: &mut Vec<bool>, errors: &mut Vec<LocalCall>) -> io::Result<()>
{
    disk::for_lines(reader, |line| {
        if line.trim_ascii().is_empty() {
            return;
        }
        let Some(row) = Value::parse(line) else {
            report.faults[6] += 1;
            return;
        };
        let Some([kind, at, message, error, entrypoint]) =
            row.fields([b"type", b"timestamp", b"message", b"isApiErrorMessage", b"entrypoint"]) else {
            report.faults[7] += 1;
            return;
        };
        if kind.bytes() != Some(b"assistant") {
            return;
        }
        let Some(at) = time::timestamp(at, 0.0) else {
            report.faults[7] += 1;
            return;
        };
        if at < since {
            return;
        }
        if error.boolean() == Some(true) {
            let model = message.fields([b"model"]).and_then(|[model]| model.bytes()).unwrap_or_default();
            errors.push(LocalCall::new(Provider::Claude, at, Call::price(at, Model::of(model), [0; 5], false, false, 0), 1));
            return;
        }
        let valid = message.fields([b"model", b"usage"]).is_some_and(|[model, usage]| {
            model.bytes().is_some() && usage.nonempty_object()
        });
        if let Some(revision) = claude::parse(line) {
            output.push(revision);
            status_line.push(shows_status_line(entrypoint));
        } else if !valid {
            report.faults[7] += 1;
        }
    })
}

/// Journal readings from `since`, and those of the preceding `SEGMENT_CONTEXT_SECONDS` as context.
fn readings(path: &Path, since: f64, report: &mut Report, rows: &mut Vec<ReadingJournalRecord>, context: &mut Vec<ReadingJournalRecord>) {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return,
        Err(_) => {
            report.faults[8] += 1;
            return;
        }
    };
    if disk::for_lines(BufReader::new(file), |raw| {
        if raw.trim_ascii().is_empty() {
            return;
        }
        match Value::parse(raw) {
            None => report.faults[6] += 1,
            Some(row) => match journal::read_record(row, false) {
                Some(row) if !report.providers.includes(row.provider) => (),
                Some(row) if row.at >= since => rows.push(row),
                Some(row) if row.at >= since - SEGMENT_CONTEXT_SECONDS => context.push(row),
                Some(_) => (),
                None => report.faults[7] += 1,
            },
        }
    }).is_err() {
        report.faults[8] += 1;
    }
}

pub fn collect(config: &PlatformConfig, since: f64, now: f64, plans: &Plans, events: bool) -> (Report, Vec<Increment>) {
    let (report, events, _, _) = snapshot(config, since, now, plans, events);
    (report, events)
}

pub fn snapshot(config: &PlatformConfig, since: f64, now: f64, plans: &Plans, events: bool)
    -> (Report, Vec<Increment>, Vec<LocalCall>, Vec<ReadingJournalRecord>)
{
    snapshot_sources(config, since, now, plans, events, None, None)
}

pub fn indexed_snapshot(config: &PlatformConfig, since: f64, now: f64, plans: &Plans,
    claude_sizes: &mut LogSizes, codex_sizes: &mut LogSizes)
    -> (Report, Vec<Increment>, Vec<LocalCall>, Vec<ReadingJournalRecord>)
{
    snapshot_sources(config, since, now, plans, true, None, Some((claude_sizes, codex_sizes)))
}

pub fn push_snapshot(config: &PlatformConfig, since: f64, now: f64, plans: &Plans,
    journal: Vec<ReadingJournalRecord>) -> (Vec<Increment>, Vec<LocalCall>)
{
    let (_, events, calls, _) = snapshot_sources(config, since, now, plans, true, Some(journal), None);
    (events, calls)
}

pub struct CodexPush {
    pub events: Vec<Increment>,
    pub calls: Vec<LocalCall>,
    pub readings: Vec<ReadingJournalRecord>,
    pub cache: String,
    pub complete: bool,
}

pub fn push_codex(rollouts: &[crate::Rollout], cache: &[u8], since: f64) -> CodexPush {
    let (codex, cache, complete) = codex_timeline::recent_timeline(rollouts, cache, since);
    let timeline = increments::timeline_from(&codex, 0);
    let events = increments::codex_timeline_increments("", &timeline, CodexPairing::CallStart).increments;
    let calls = codex.calls.into_iter().map(|(call, timing)| LocalCall::new(Provider::Codex, timing.start, call, 0)).collect();
    let readings = journal::dedup(codex_readings(&codex.meters).collect());
    CodexPush { events, calls, readings, cache, complete }
}

fn codex_readings(meters: &[crate::codex::TimedMeter]) -> impl Iterator<Item = ReadingJournalRecord> + '_ {
    meters.iter().filter_map(|row| ReadingJournalRecord::new(
        Provider::Codex, WindowKind::SevenDay, row.meter.at, row.meter.pct, row.meter.reset, ReadingSource::LocalLog
    ))
}

fn snapshot_sources(config: &PlatformConfig, since: f64, now: f64, plans: &Plans, events: bool,
    journal_rows: Option<Vec<ReadingJournalRecord>>, sizes: Option<(&mut LogSizes, &mut LogSizes)>)
    -> (Report, Vec<Increment>, Vec<LocalCall>, Vec<ReadingJournalRecord>)
{
    let (mut claude_sizes, codex_sizes) = match sizes {
        Some((claude, codex)) => (Some(claude), Some(codex)),
        None => (None, None),
    };
    let mut report = Report { providers: config.provider_scope, ..Report::default() };
    let includes = |provider| config.provider_scope.includes(provider);
    let mut calls = Vec::new();
    let mut revisions = Vec::new();
    let mut status_line = Vec::new();
    // Message ids logged by background subagents, whose transcripts Claude Code keeps in a `subagents` folder.
    let mut background = HashSet::new();
    let mut dirs = if includes(Provider::Claude) { config.claude_dirs() } else { Vec::new() };
    dirs.sort_unstable();
    dirs.dedup();
    for dir in dirs {
        disk::walk(&dir.join("projects"), &mut |entry| {
            let name = entry.file_name();
            let name = name.as_encoded_bytes();
            if !name.ends_with(b".jsonl") || name.windows(7).any(|part| part == b".local.") {
                return;
            }
            let path = entry.path();
            if let Ok(meta) = disk::log_metadata(&path) {
                // Keep the frequent status-line push bounded to its pairing window.
                let selected = if journal_rows.is_some() {
                    disk::modified_seconds(&meta).is_none_or(|at| at >= since)
                } else {
                    disk::select_log(&path, &meta, since, claude_sizes.as_deref_mut())
                };
                if !selected {
                    return;
                }
            }
            let first = revisions.len();
            let subagent = path.components().any(|part| part.as_os_str() == "subagents");
            if File::open(path).and_then(|file| {
                claude_rows(BufReader::new(file), since, &mut report, &mut revisions, &mut status_line, &mut calls)
            }).is_err() {
                report.faults[8] += 1;
            }
            if subagent {
                background.extend(revisions[first..].iter().filter_map(|row| row.id));
            }
        });
    }
    // Only the main session renders Claude Code's status line, so a background subagent's calls can run for minutes
    // with no reading near them. The coverage check looks for a missing or broken status-line hook, which shows in
    // main-session calls of clients that draw the status line, so it counts those only.
    let foreground = claude::merge(revisions.iter().zip(&status_line)
        .filter(|&(row, &shown)| shown && row.id.is_none_or(|id| !background.contains(&id)))
        .map(|(row, _)| *row), Some(since));
    // The merge keeps one revision per message, so a call copied into several transcripts (a resumed or forked
    // session, or subagents that inherit history) counts once. A duplicate is a call the merge still counts twice.
    let claude = claude::merge(revisions, Some(since));
    let mut unique = HashSet::new();
    for call in &claude {
        report.call(call, !unique.insert((call.identity(), call.counts)), false);
        calls.push(LocalCall::new(Provider::Claude, call.at, *call, 0));
    }
    let (codex, unreadable) = if journal_rows.is_none() && includes(Provider::Codex) {
        codex_timeline::from_files(&codex_timeline::rollout_files(config, Some(since), codex_sizes), Some(since))
    } else {
        (Default::default(), 0)
    };
    report.faults[6] += codex.parse_errors[0];
    report.faults[7] += codex.parse_errors[1];
    report.faults[8] += unreadable as u64;
    let mut unique = HashSet::new();
    for (call, timing) in &codex.calls {
        report.call(call, !unique.insert(call.identity()), timing.inverted);
        calls.push(LocalCall::new(Provider::Codex, timing.start, *call, 0));
    }
    let (antigravity, faults) = if includes(Provider::Antigravity) {
        antigravity::collect_diagnostics(&config.antigravity_dir(), Some(since))
    } else {
        (Vec::new(), Default::default())
    };
    report.faults[3] += faults.duplicates;
    report.faults[6] += faults.json;
    report.faults[7] += faults.fields;
    report.faults[8] += faults.unreadable;
    for call in &antigravity {
        report.call(call, false, false);
        calls.push(LocalCall::new(Provider::Antigravity, call.at, *call, 0));
    }
    // The incremental push passes the last paired reading of each meter as its context instead.
    let (mut rows, context) = journal_rows.map_or_else(|| {
        let (mut rows, mut context) = (Vec::new(), Vec::new());
        let native = crate::default_journal(config);
        let legacy = config.legacy_data_dir().join("usage-readings.jsonl");
        readings(&native, since, &mut report, &mut rows, &mut context);
        if config.data_dir.is_none() && config.provider_scope == ProviderScope::default() && legacy != native {
            readings(&legacy, since, &mut report, &mut rows, &mut context);
        }
        (rows, journal::dedup(context))
    }, |rows| (rows, Vec::new()));
    report.coverage(&rows, &foreground, now);
    rows = journal::dedup(rows);
    let mut meters = rows.clone();
    meters.extend(codex.meters.iter().filter(|row| row.own_call).filter_map(|row| {
        ReadingJournalRecord::new(Provider::Codex, WindowKind::SevenDay, row.start, row.meter.pct, row.meter.reset, ReadingSource::LocalLog)
    }));
    report.meters(&meters, &context);

    let mut projected = Vec::new();
    if events {
        // Pair only readings of a monotone segment. The earlier readings place each segment, so a window cannot
        // start from a stale reading either.
        let paired: Vec<_> = segments::current(&[context.as_slice(), &rows].concat()).into_iter()
            .filter(|row| row.at >= since).collect();
        let work = claude.iter().map(IncrementWork::from).collect::<Vec<_>>();
        projected.extend(increments::claude_increments("", &paired, &work, plans).increments);
        let timeline = increments::timeline_from(&codex, unreadable);
        projected.extend(increments::codex_timeline_increments("", &timeline, CodexPairing::CallStart).increments);
        projected.extend(increments::antigravity_increments(&paired, &antigravity, plans).increments);
    }
    rows.extend(codex_readings(&codex.meters));
    (report, projected, calls, journal::dedup(rows))
}

pub fn fixture(directory: &Path) -> io::Result<(Vec<u8>, Vec<Increment>)> {
    let log = directory.join("assistant.jsonl");
    let journal_path = directory.join("usage-readings.jsonl");
    fs::write(&log, br#"{"type":"assistant","timestamp":1700000002,"message":{"id":"synthetic","model":"claude-opus-4-6","usage":{"input_tokens":5000,"output_tokens":200}}}
"#)?;
    let mut report = Report::default();
    let mut calls = Vec::new();
    claude_rows(BufReader::new(File::open(log)?), 0.0, &mut report, &mut calls, &mut Vec::new(), &mut Vec::new())?;
    let calls = claude::merge(calls, None);
    let rows: Vec<_> = [1, 2].into_iter().enumerate().flat_map(|(i, pct)| {
        status::parse_hook(format!(r#"{{"rate_limits":{{"five_hour":{{"used_percentage":{pct},"resets_at":1700000300}}}}}}"#).as_bytes(),
            Provider::Claude, 1_700_000_001.0 + i as f64 * 2.0)
    }).collect();
    let work: Vec<_> = calls.iter().map(IncrementWork::from).collect();
    let first = increments::claude_increments("", &rows, &work, &Plans::default());
    journal::append_v03(&journal_path, &rows)?;
    let second = increments::claude_increments("", &journal::read(&journal_path), &work, &Plans::default());
    if first != second || first.increments.len() != 1 || first.increments[0].work_by_model.is_empty() {
        return Err(io::Error::other("synthetic pairing failed"));
    }
    Ok((fs::read(journal_path)?, second.increments))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::OsFamily;

    fn monotonic_faults(samples: &[(f64, f64, f64)]) -> u64 {
        let rows: Vec<_> = samples.iter().map(|&(at, pct, reset)| {
            ReadingJournalRecord::new(Provider::Claude, WindowKind::FiveHour,
                at, pct, Some(reset), ReadingSource::StatusLine).unwrap()
        }).collect();
        let mut report = Report::default();
        report.meters(&rows, &[]);
        report.faults[0]
    }

    #[test]
    fn stale_snapshots_repeat_earlier_values_and_do_not_count() {
        for stale in [19.0, 14.0] {
            assert_eq!(monotonic_faults(&[(0.0, stale, 2000.0), (1.0, 20.0, 2000.0), (2.0, stale, 2000.0),
                (602.0, 19.0, 2000.0)]), 0);
            // Nor does a gap before the next reading.
            assert_eq!(monotonic_faults(&[(0.0, stale, 2000.0), (1.0, 20.0, 2000.0), (2.0, stale, 2000.0),
                (1900.0, 20.0, 2000.0)]), 0);
        }
    }

    #[test]
    fn readings_out_of_time_order_are_judged_in_time_order() {
        // A later poll listed before earlier status-line readings is not a drop.
        assert_eq!(monotonic_faults(&[(900.0, 30.0, 2000.0), (1.0, 20.0, 2000.0),
            (2.0, 21.0, 2000.0), (3.0, 22.0, 2000.0)]), 0);
        // The same drop is found whatever order the rows arrive in.
        assert_eq!(monotonic_faults(&[(603.0, 20.0, 2000.0), (602.0, 13.0, 2000.0),
            (2.0, 12.0, 2000.0), (1.0, 20.0, 2000.0)]), 1);
    }

    #[test]
    fn a_drop_counts_once() {
        assert_eq!(monotonic_faults(&[(1.0, 20.0, 2000.0), (2.0, 12.0, 2000.0),
            (602.0, 13.0, 2000.0), (603.0, 20.0, 2000.0)]), 1);
        // A drop to a value the meter held counts once readings stay below for ten minutes.
        let replay = [(0.0, 12.0, 2000.0), (1.0, 20.0, 2000.0), (2.0, 12.0, 2000.0)];
        assert_eq!(monotonic_faults(&replay), 0);
        assert_eq!(monotonic_faults(&[replay.as_slice(), &[(601.0, 12.0, 2000.0)]].concat()), 0);
        assert_eq!(monotonic_faults(&[replay.as_slice(), &[(602.0, 12.0, 2000.0)]].concat()), 1);
    }

    #[test]
    fn interleaved_accounts_on_one_reset_count_each_time_the_other_appears() {
        assert_eq!(monotonic_faults(&[(0.0, 0.0, 3000.0), (1.0, 40.0, 3000.0), (2.0, 10.0, 3000.0),
            (603.0, 41.0, 3000.0), (604.0, 11.0, 3000.0), (1205.0, 42.0, 3000.0)]), 2);
    }

    #[test]
    fn meter_drop_across_reset_epochs_is_expected() {
        assert_eq!(monotonic_faults(&[(1.0, 20.0, 100.0), (101.0, 1.0, 18100.0)]), 0);
    }

    #[test]
    fn a_stale_status_line_adds_no_usage() {
        // An idle session redraws an older weekly 40% between current 65% readings, and later 65% after 66%.
        const BASE: u64 = 1_700_000_000;
        let root = std::env::temp_dir().join(format!("caix-health-stale-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let mut config = PlatformConfig::new(OsFamily::Linux, root.clone());
        config.claude_dir = Some(root.join("claude"));
        config.codex_dir = Some(root.join("codex"));
        fs::create_dir_all(root.join("claude").join("projects")).unwrap();
        fs::create_dir_all(root.join("codex").join("sessions")).unwrap();
        let reset = BASE + 400_000;
        let mut rows = Vec::new();
        for (at, pct) in [(0, 40), (3_000, 65), (90_000, 65), (90_001, 40), (90_002, 40), (90_005, 65), (90_100, 66),
            (93_000, 65), (96_000, 66)]
        {
            let raw = format!(r#"{{"rate_limits":{{"seven_day":{{"used_percentage":{pct},"resets_at":{reset}}}}}}}"#);
            rows.extend(status::parse_hook(raw.as_bytes(), Provider::Claude, (BASE + at) as f64));
        }
        journal::append_v03(&crate::default_journal(&config), &rows).unwrap();
        // The second window starts on the stale reading, so only the earlier readings show it is stale.
        for since in [BASE + 50_000, BASE + 90_001] {
            let (report, events) = collect(&config, since as f64, (BASE + 100_000) as f64, &Plans::default(), true);
            assert_eq!(report.faults[0], 0, "{report:?}");
            let rise: i32 = events.iter().filter(|event| event.cell.ends_with("/7d")).map(|event| event.delta_reading).sum();
            assert_eq!(rise, 1, "only 65% to 66% is usage: {events:?}");
            assert!(events.iter().all(|event| event.delta_reading <= 1), "{events:?}");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn planted_log_faults_flip_only_their_check() {
        const BASE: u64 = 1_700_000_000;
        let root = std::env::temp_dir().join(format!("caix-health-fixture-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let mut config = PlatformConfig::new(OsFamily::Linux, root.clone());
        let claude = root.join("claude");
        let codex = root.join("codex");
        config.claude_dir = Some(claude.clone());
        config.codex_dir = Some(codex.clone());
        fs::create_dir_all(claude.join("projects")).unwrap();
        fs::create_dir_all(codex.join("sessions")).unwrap();
        let journal = crate::default_journal(&config);
        let transcript = claude.join("projects").join("test.jsonl");
        let rollout = codex.join("sessions").join("rollout-test.jsonl");

        for planted in std::iter::once(None).chain((0..CHECKS.len()).map(Some)) {
            let mut rows = Vec::new();
            for (at, pct, reset) in [
                // A fall of more than a point to a value the meter never held while observed.
                (BASE, 1, BASE + 600),
                (BASE + 1, if planted == Some(0) { 6 } else { 1 }, BASE + 600),
                (BASE + 3, 2, BASE + 600),
                (BASE + 602, 0, BASE + 600 + if planted == Some(1) { 7500 } else { 18_000 }),
            ] {
                let raw = format!(r#"{{"rate_limits":{{"five_hour":{{"used_percentage":{pct},"resets_at":{reset}}}}}}}"#);
                rows.extend(status::parse_hook(raw.as_bytes(), Provider::Claude, at as f64));
            }
            if planted == Some(4) {
                for row in &mut rows {
                    row.source = ReadingSource::Provider;
                }
            }
            if journal.exists() {
                fs::remove_file(&journal).unwrap();
            }
            journal::append_v03(&journal, &rows).unwrap();

            let model = if planted == Some(2) { "unmapped-synthetic" } else { "claude-opus-4-6" };
            let mut content = format!("{{\"type\":\"assistant\",\"timestamp\":{},\"message\":{{\"id\":\"synthetic\",\"model\":\"{model}\",\"usage\":{{\"input_tokens\":5000,\"output_tokens\":200}}}}}}\n", BASE + 2);
            match planted {
                // The same call under another message id survives the merge and would count twice.
                Some(3) => content = content.clone() + &content.replace("\"synthetic\"", "\"synthetic-copy\""),
                Some(6) => content.push_str("{broken\n"),
                Some(7) => content.push_str("{\"type\":\"assistant\"}\n"),
                _ => (),
            }
            fs::write(&transcript, content).unwrap();
            let at = BASE + if planted == Some(5) { 200 } else { 100 };
            let content = format!(concat!(
                "{{\"type\":\"turn_context\",\"timestamp\":{},\"payload\":{{\"model\":\"gpt-6.2-sol\"}}}}\n",
                "{{\"type\":\"event_msg\",\"timestamp\":{},\"payload\":{{\"type\":\"token_count\",\"info\":{{\"last_token_usage\":{{\"input_tokens\":1000}}}}}}}}\n"
            ), at, BASE + 101);
            if planted == Some(8) {
                fs::remove_file(&rollout).unwrap();
                fs::write(rollout.with_extension("jsonl.zst"), b"not compressed").unwrap();
            } else {
                fs::write(&rollout, content).unwrap();
            }
            let (report, _) = collect(&config, BASE as f64, (BASE + 1000) as f64, &Plans::default(), false);
            assert_eq!(report.readings, 4, "fixture should have four readings");
            let failed: Vec<_> = report.faults.iter().enumerate().filter_map(|(i, &count)| (count != 0).then_some(i)).collect();
            assert_eq!(failed, planted.into_iter().collect::<Vec<_>>(), "{report:?}");
            assert_eq!(Report::decode(&report.encode()).unwrap(), report);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn background_subagent_calls_are_outside_status_coverage() {
        const BASE: u64 = 1_700_000_000;
        let root = std::env::temp_dir().join(format!("caix-health-subagent-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let mut config = PlatformConfig::new(OsFamily::Linux, root.clone());
        let claude = root.join("claude");
        config.claude_dir = Some(claude.clone());
        config.codex_dir = Some(root.join("codex"));
        let project = claude.join("projects").join("project");
        let subagents = project.join("session").join("subagents");
        fs::create_dir_all(&subagents).unwrap();
        let raw = format!(r#"{{"rate_limits":{{"five_hour":{{"used_percentage":1,"resets_at":{}}}}}}}"#, BASE + 18_000);
        let rows: Vec<_> = status::parse_hook(raw.as_bytes(), Provider::Claude, BASE as f64).into_iter().collect();
        journal::append_v03(&crate::default_journal(&config), &rows).unwrap();
        let call = |id: &str, at: u64| format!(concat!("{{\"type\":\"assistant\",\"timestamp\":{},\"message\":{{\"id\":\"{}\",",
            "\"model\":\"claude-opus-4-6\",\"usage\":{{\"input_tokens\":5000,\"output_tokens\":200}}}}}}\n"), at, id);
        // The main session's call is next to the status reading. The subagent's runs 2,000 s later, with no reading near.
        fs::write(project.join("session.jsonl"), call("main", BASE + 2)).unwrap();
        fs::write(subagents.join("agent-a.jsonl"), call("background", BASE + 2000)).unwrap();
        let (report, _) = collect(&config, BASE as f64, (BASE + 5000) as f64, &Plans::default(), false);
        assert_eq!(report.calls, 2);
        assert_eq!(report.faults[4], 0, "{report:?}");
        // The same uncovered call in the main session is a coverage fault.
        fs::write(project.join("session.jsonl"), call("main", BASE + 2) + &call("late", BASE + 2000)).unwrap();
        let (report, _) = collect(&config, BASE as f64, (BASE + 5000) as f64, &Plans::default(), false);
        assert_eq!(report.calls, 3);
        assert_eq!(report.faults[4], 1, "{report:?}");
        fs::remove_dir_all(root).unwrap();
    }

    /// A Claude project with one status-line reading at `base`, under a fresh temporary home.
    fn claude_project(name: &str, base: u64) -> (std::path::PathBuf, PlatformConfig, std::path::PathBuf) {
        let root = std::env::temp_dir().join(format!("caix-health-{name}-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let mut config = PlatformConfig::new(OsFamily::Linux, root.clone());
        let claude = root.join("claude");
        config.claude_dir = Some(claude.clone());
        config.codex_dir = Some(root.join("codex"));
        let project = claude.join("projects").join("project");
        fs::create_dir_all(project.join("session").join("subagents")).unwrap();
        let raw = format!(r#"{{"rate_limits":{{"five_hour":{{"used_percentage":1,"resets_at":{}}}}}}}"#, base + 18_000);
        let rows: Vec<_> = status::parse_hook(raw.as_bytes(), Provider::Claude, base as f64).into_iter().collect();
        journal::append_v03(&crate::default_journal(&config), &rows).unwrap();
        (root, config, project)
    }

    fn claude_call(id: &str, at: u64, entrypoint: Option<&str>) -> String {
        let entrypoint = entrypoint.map_or(String::new(), |name| format!("\"entrypoint\":\"{name}\","));
        format!(concat!("{{\"type\":\"assistant\",{}\"timestamp\":{},\"message\":{{\"id\":\"{}\",",
            "\"model\":\"claude-opus-4-6\",\"usage\":{{\"input_tokens\":5000,\"output_tokens\":200}}}}}}\n"), entrypoint, at, id)
    }

    #[test]
    fn copies_of_a_call_across_transcripts_count_once_and_are_not_duplicates() {
        const BASE: u64 = 1_700_000_000;
        let (root, config, project) = claude_project("copies", BASE);
        let subagents = project.join("session").join("subagents");
        let call = |id: &str, at: u64| claude_call(id, at, Some("cli"));
        // Forked subagents start with a copy of the history they inherit: same message ids, times and usage.
        let history = call("first", BASE + 2) + &call("second", BASE + 3);
        fs::write(project.join("session.jsonl"), &history).unwrap();
        fs::write(subagents.join("agent-a.jsonl"), history.clone() + &call("own-a", BASE + 4)).unwrap();
        fs::write(subagents.join("agent-b.jsonl"), history.clone() + &history + &call("own-b", BASE + 5)).unwrap();
        let (report, _) = collect(&config, BASE as f64, (BASE + 1000) as f64, &Plans::default(), false);
        assert_eq!(report.calls, 4, "each call counts once");
        assert_eq!(report.faults[3], 0, "{report:?}");
        // A copy under another message id would count twice: that is a duplicate.
        fs::write(subagents.join("agent-c.jsonl"), call("first-renamed", BASE + 2)).unwrap();
        let (report, _) = collect(&config, BASE as f64, (BASE + 1000) as f64, &Plans::default(), false);
        assert_eq!(report.calls, 5);
        assert_eq!(report.faults[3], 1, "{report:?}");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clients_without_a_status_line_are_outside_status_coverage() {
        const BASE: u64 = 1_700_000_000;
        let (root, config, project) = claude_project("entrypoints", BASE);
        // Print mode, the SDKs and the desktop app never draw the status line, so a call 2,000 s after the only
        // reading is not a coverage fault there. In the terminal, or with no recorded entrypoint, it is.
        for (entrypoint, faults) in [(Some("sdk-cli"), 0), (Some("sdk-ts"), 0), (Some("claude-desktop"), 0),
            (Some("claude-vscode"), 0), (Some("cli"), 1), (None, 1)]
        {
            let content = claude_call("near", BASE + 2, Some("cli")) + &claude_call("late", BASE + 2000, entrypoint);
            fs::write(project.join("session.jsonl"), content).unwrap();
            let (report, _) = collect(&config, BASE as f64, (BASE + 5000) as f64, &Plans::default(), false);
            assert_eq!(report.calls, 2, "{entrypoint:?}: the call still counts as work");
            assert_eq!(report.faults[4], faults, "{entrypoint:?}: {report:?}");
        }
        fs::remove_dir_all(root).unwrap();
    }
}
