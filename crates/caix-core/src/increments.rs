//! v0.3 consecutive-reading projection from numeric usage metadata.
//!
//! A Codex `rate_limits` reading is the account
//! meter as of the start of the call that carries it: it excludes that call and includes every call
//! on the account, from any rollout, that completed earlier. So all rollouts are merged into one
//! account timeline ordered by estimated call start. Each consecutive pair of readings is paired
//! with all local calls that completed between the two call starts. The earlier convention, with
//! readings at token-count event time and work in (τ_j, τ_{j+1}], stays available as the
//! "legacy pairing" for the sensitivity comparison.
use crate::contracts::{Call, Plans, Provider, ReadingJournalRecord, ReadingSource, Sum, WindowKind};
use crate::platform::PlatformConfig;
use crate::pricing::Model;
use crate::{ScanOptions, cache, codex_timeline, local_readings};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A whole-point difference within one observed window. Times are Unix seconds.
/// Work is frozen list USD in (t_start, t_end], keyed by model and pricing mode.
#[derive(Clone, Debug, PartialEq)]
pub struct Increment {
    pub cell: String,
    pub account: String,
    pub window_id: String,
    pub t_start: f64,
    pub t_end: f64,
    pub delta_reading: i32,
    pub work_by_model: Vec<(String, f64)>,
    pub silent: bool,
}

/// Independent endpoint readings for checking the sum of a projected chain.
#[derive(Clone, Debug, PartialEq)]
pub struct IncrementWindow {
    pub cell: String,
    pub account: String,
    pub window_id: String,
    pub t_start: f64,
    pub t_end: f64,
    pub start_reading: i32,
    pub end_reading: i32,
}

/// How Codex readings are paired with work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CodexPairing {
    /// The account timeline ordered by estimated call start. Each reading change is paired
    /// with every local call, from any rollout, that completed between consecutive call starts.
    #[default]
    CallStart,
    /// Legacy pairing: readings at token-count event time, work in (τ_j, τ_{j+1}]. That includes
    /// each reading's own call, which the reading does not contain. Sensitivity comparison only.
    Legacy,
}

impl CodexPairing {
    pub const fn label(self) -> &'static str {
        match self {
            Self::CallStart => "account timeline at call start (A9.1)",
            Self::Legacy => "legacy pairing",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct IncrementProjection {
    pub increments: Vec<Increment>,
    pub windows: Vec<IncrementWindow>,
    /// Within-window pairs unavailable for the whole-point estimator.
    pub unpriced_intervals: usize,
    pub saturated_intervals: usize,
    pub fractional_intervals: usize,
    /// Consecutive compatible readings whose value fell, which breaks the chain. A cumulative meter
    /// never falls within a reset period when readings are ordered by their true snapshot time.
    pub decreasing_intervals: usize,
    /// Pairing of the Codex increments in this projection.
    pub codex_pairing: CodexPairing,
    /// Input side: whether a call's input is charged at admission (before the reading that its
    /// own call carries) is undetermined. When set, `codex_admission_sensitivity` holds the Codex
    /// increments recomputed with each call's input-side work credited to the interval that ends at
    /// its own start, and its output-side work at completion.
    pub admission_charging_undetermined: bool,
    pub codex_admission_sensitivity: Vec<Increment>,
    /// Claude readings keep "pairing unverified" until the status-line journal holds 14 days.
    pub claude_pairing_unverified: bool,
}

/// One Codex call on the account timeline. Numeric metadata only.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimelineCall {
    /// Estimated start (admission): the last input-side line before the call's first output line.
    pub start: f64,
    /// Completion: the call's usage event time.
    pub end: f64,
    /// Valuation of the whole call. Its time is replaced by `end` when pairing.
    pub work: IncrementWork,
    /// Input-side share of the call's list USD (uncached input, cache writes, cached input).
    /// `None` when the call cannot be valued.
    pub input_usd: Option<f64>,
}

/// One Codex weekly reading on the account timeline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TimelineReading {
    /// Snapshot time: the estimated start of the call whose token count carries the reading.
    pub snapshot: f64,
    /// The token-count event time, used by the legacy pairing.
    pub event: f64,
    pub used_percent: f64,
    pub reset_at: Option<f64>,
    pub plan: &'static str,
    /// The token count reported new usage. Zero-usage counts re-emit an earlier snapshot and are
    /// left out of the account timeline. The legacy pairing keeps them, as it always did.
    pub own_call: bool,
}

/// All of an account's Codex calls and readings, merged across rollouts.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodexTimeline {
    /// Sorted by completion.
    pub calls: Vec<TimelineCall>,
    /// Sorted by snapshot, then by event time.
    pub readings: Vec<TimelineReading>,
    /// Calls or readings whose start fell back to their own event time (no earlier rollout line).
    pub start_fallbacks: usize,
    /// Rollouts that could not be read.
    pub unreadable_files: usize,
}

/// One parsed Codex weekly snapshot, in Unix seconds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CodexSnapshot {
    pub at: f64,
    pub used_percent: f64,
    pub reset_at: Option<f64>,
    pub plan: &'static str,
}

/// Parsed call valuation. Only allowlisted model identifiers are retained.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct IncrementWork {
    at: f64,
    model: Model,
    list_usd: Option<f64>,
    fast: bool,
    long: bool,
}

impl IncrementWork {
    /// Use `None` when tokens cannot be valued. Use `Some(0.0)` for priced free work.
    pub fn new(at: f64, model: &str, list_usd: Option<f64>, fast: bool, long: bool) -> Self {
        let (model, tagged_fast, tagged_long) = Model::variant(model.as_bytes());
        let list_usd = (model.name() != "unknown")
            .then_some(list_usd)
            .flatten()
            .filter(|usd| usd.is_finite() && *usd >= 0.0);
        Self { at, model, list_usd, fast: fast || tagged_fast, long: long || tagged_long }
    }

    /// The `work_by_model` key: an allowlisted model name with `[fast]` and `[long]` tags.
    pub fn model_key(&self) -> String {
        format!("{}{}{}", self.model.name(), if self.fast { "[fast]" } else { "" }, if self.long { "[long]" } else { "" })
    }

    /// List USD, or `None` when the call cannot be valued.
    pub fn list_usd(&self) -> Option<f64> {
        self.list_usd
    }
}

impl From<&Call> for IncrementWork {
    fn from(call: &Call) -> Self {
        Self { at: call.at, model: call.model, list_usd: (call.unpriced == 0).then_some(call.usd),
            fast: call.fast, long: call.long }
    }
}

#[derive(Clone, Copy)]
struct Reading {
    kind: WindowKind,
    plan: &'static str,
    at: f64,
    pct: f64,
    reset: Option<f64>,
    poll: bool,
}

/// Project weekly Codex snapshots and work already parsed for one account, pairing each reading
/// pair with work in (at_j, at_{j+1}]. With snapshots at token-count event times this is the legacy
/// pairing. For real Codex data use `codex_timeline_increments`.
pub fn codex_increments(
    account: &str, snapshots: &[CodexSnapshot], work: &[IncrementWork],
) -> IncrementProjection {
    let readings = snapshots.iter().map(|row| Reading {
        kind: WindowKind::SevenDay,
        plan: Provider::Codex.plan(row.plan.as_bytes()).unwrap_or("unknown"),
        at: row.at, pct: row.used_percent, reset: row.reset_at, poll: false,
    });
    let mut out = project(Provider::Codex, account, readings, work, None);
    out.codex_pairing = CodexPairing::Legacy;
    out
}

/// The account timeline from the configured Codex homes, with a seven-day rollout lookback.
/// Calls and readings are filtered by their own timestamps.
pub fn codex_timeline(config: &PlatformConfig, since: Option<f64>) -> CodexTimeline {
    let files = codex_timeline::rollout_files(config, since, None);
    codex_timeline_from_files(&files, None, since)
}

/// The Codex timeline from an explicit list of rollout files (`.jsonl`, or `.jsonl.zst`).
/// Earlier files win when the same call or reading appears in several files.
/// The legacy executable argument is retained for existing callers.
pub fn codex_timeline_from_files(paths: &[PathBuf], _legacy_zstd: Option<&Path>, since: Option<f64>) -> CodexTimeline {
    let (merged, unreadable_files) = codex_timeline::from_files(paths, since);
    timeline_from(&merged, unreadable_files)
}

pub(crate) fn timeline_from(merged: &crate::codex::FileTimeline, unreadable_files: usize) -> CodexTimeline {
    let mut start_fallbacks = 0;
    let calls = merged.calls.iter().map(|(call, timing)| {
        start_fallbacks += usize::from(timing.fallback);
        TimelineCall { start: timing.start, end: call.at, work: IncrementWork::from(call),
            input_usd: (call.unpriced == 0).then_some(timing.input_usd) }
    }).collect();
    let readings = merged.meters.iter().map(|row| {
        start_fallbacks += usize::from(row.fallback);
        TimelineReading { snapshot: row.start, event: row.meter.at, used_percent: row.meter.pct,
            reset_at: row.meter.reset, plan: row.meter.plan, own_call: row.own_call }
    }).collect();
    CodexTimeline { calls, readings, start_fallbacks, unreadable_files }
}

/// Codex increments from the account timeline, with the call-start or the legacy pairing.
pub fn codex_timeline_increments(account: &str, timeline: &CodexTimeline, pairing: CodexPairing) -> IncrementProjection {
    timeline_projection(account, timeline, pairing, None)
}

fn timeline_projection(
    account: &str, timeline: &CodexTimeline, pairing: CodexPairing, since: Option<f64>,
) -> IncrementProjection {
    let plan = |raw: &'static str| Provider::Codex.plan(raw.as_bytes()).unwrap_or("unknown");
    let reading = |row: &TimelineReading, at: f64| Reading {
        kind: WindowKind::SevenDay, plan: plan(row.plan), at, pct: row.used_percent, reset: row.reset_at, poll: false,
    };
    // Every call is charged when it completes.
    let completed: Vec<_> = timeline.calls.iter().map(|call| IncrementWork { at: call.end, ..call.work }).collect();
    match pairing {
        CodexPairing::CallStart => {
            let readings = || timeline.readings.iter().filter(|row| row.own_call).map(|row| reading(row, row.snapshot));
            let mut out = project(Provider::Codex, account, readings(), &completed, since);
            // Sensitivity: input charged at admission (the call's start), output at completion.
            let admitted: Vec<_> = timeline.calls.iter().flat_map(|call| {
                let output = call.work.list_usd.zip(call.input_usd).map(|(total, input)| (total - input).max(0.0));
                [IncrementWork { at: call.end, list_usd: output, ..call.work },
                 IncrementWork { at: call.start, list_usd: call.input_usd.filter(|_| output.is_some()), ..call.work }]
            }).collect();
            out.codex_admission_sensitivity = project(Provider::Codex, account, readings(), &admitted, since).increments;
            out.admission_charging_undetermined = true;
            out.codex_pairing = CodexPairing::CallStart;
            out
        }
        CodexPairing::Legacy => {
            let readings = timeline.readings.iter().map(|row| reading(row, row.event));
            let mut out = project(Provider::Codex, account, readings, &completed, since);
            out.codex_pairing = CodexPairing::Legacy;
            out
        }
    }
}

fn claude_readings<'a>(
    readings: &'a [ReadingJournalRecord], plans: &'a Plans,
) -> impl Iterator<Item = Reading> + 'a {
    readings.iter().filter(|row| row.provider == Provider::Claude && matches!(
        row.kind, WindowKind::FiveHour | WindowKind::SevenDay | WindowKind::FableWeek
    )).map(|row| Reading {
        kind: row.kind, plan: plans.get(Provider::Claude, row.kind),
        at: row.at, pct: row.used_percent, reset: row.reset,
        poll: row.source == ReadingSource::AccountPoll,
    })
}

/// Project Claude journal and status-line readings and parsed work for one account.
pub fn claude_increments(
    account: &str, readings: &[ReadingJournalRecord], work: &[IncrementWork], plans: &Plans,
) -> IncrementProjection {
    let mut out = project(Provider::Claude, account, claude_readings(readings, plans), work, None);
    out.claude_pairing_unverified = true;
    out
}

/// Collect v0.3 increments, with the account timeline for Codex.
/// The ordinary scan and its wire contracts are independent of this entry point.
pub fn scan_increments(
    config: &PlatformConfig, options: &ScanOptions, account: &str,
) -> IncrementProjection {
    scan_increments_with(config, options, account, CodexPairing::CallStart)
}

/// As `scan_increments`, with an explicit Codex pairing. `Legacy` reproduces the earlier collector
/// through the scan cache, for the sensitivity comparison. `CallStart` re-reads the rollouts, since
/// the cache keeps no call starts.
pub fn scan_increments_with(
    config: &PlatformConfig, options: &ScanOptions, account: &str, pairing: CodexPairing,
) -> IncrementProjection {
    let data = config.native_data_dir();
    let warden = options.include_warden.then(|| config.warden_support_dir());
    let parsed = cache::scan(config, &data, options.use_cache, options.since, options.since);
    // Pair only readings of a monotone segment: a stale status line would add its climb back as usage.
    let claude = crate::segments::current(&local_readings(config, &data, warden.as_deref()));
    let mut out = project(Provider::Claude, account, claude_readings(&claude, &options.plans),
        &parsed.claude.iter().map(IncrementWork::from).collect::<Vec<_>>(), options.since);
    out.claude_pairing_unverified = true;
    let mut codex = match pairing {
        CodexPairing::CallStart => timeline_projection(account, &codex_timeline(config, options.since), pairing, options.since),
        CodexPairing::Legacy => {
            let readings = parsed.meters.iter().map(|row| Reading {
                kind: WindowKind::SevenDay, plan: row.plan, at: row.at, pct: row.pct, reset: row.reset, poll: false,
            });
            let mut legacy = project(Provider::Codex, account, readings,
                &parsed.codex.iter().map(IncrementWork::from).collect::<Vec<_>>(), options.since);
            legacy.codex_pairing = CodexPairing::Legacy;
            legacy
        }
    };
    out.increments.append(&mut codex.increments);
    out.windows.append(&mut codex.windows);
    out.unpriced_intervals += codex.unpriced_intervals;
    out.saturated_intervals += codex.saturated_intervals;
    out.fractional_intervals += codex.fractional_intervals;
    out.decreasing_intervals += codex.decreasing_intervals;
    out.codex_pairing = codex.codex_pairing;
    out.admission_charging_undetermined = codex.admission_charging_undetermined;
    out.codex_admission_sensitivity = codex.codex_admission_sensitivity;
    out
}

pub(crate) fn antigravity_increments(
    readings: &[ReadingJournalRecord], calls: &[Call], plans: &Plans,
) -> IncrementProjection {
    let readings = readings.iter().filter(|row| row.provider == Provider::Antigravity).map(|row| Reading {
        kind: row.kind, plan: plans.get(row.provider, row.kind),
        at: row.at, pct: row.used_percent, reset: row.reset, poll: row.source == ReadingSource::AccountPoll,
    });
    project(Provider::Antigravity, "", readings, &calls.iter().map(IncrementWork::from).collect::<Vec<_>>(), None)
}

fn interval_work(
    work: &[IncrementWork], left: f64, right: f64, fable_only: bool,
) -> Option<Vec<(String, f64)>> {
    let lo = work.partition_point(|call| call.at <= left);
    let hi = work.partition_point(|call| call.at <= right);
    let mut by_model = BTreeMap::<_, Sum>::new();
    for call in &work[lo..hi] {
        let model = call.model.name();
        // Unknown models cannot be ruled out of a scoped meter.
        if fable_only && model != "unknown" && !model.starts_with("claude-fable-") {
            continue;
        }
        let usd = call.list_usd?;
        if model == "codex-auto-review" {
            by_model.entry((model, false, false)).or_default();
        } else if usd > 0.0 {
            by_model.entry((model, call.fast, call.long)).or_default().add(usd);
        }
    }
    Some(by_model.into_iter().map(|((model, fast, long), usd)| {
        let fast = if fast { "[fast]" } else { "" };
        let long = if long { "[long]" } else { "" };
        (format!("{model}{fast}{long}"), usd.total())
    }).collect())
}

fn project(
    provider: Provider, account: &str, readings: impl Iterator<Item = Reading>,
    work: &[IncrementWork], since: Option<f64>,
) -> IncrementProjection {
    let mut readings = readings.filter(|row| row.at.is_finite()
        && since.is_none_or(|since| row.at >= since)
        && (0.0..=100.0).contains(&row.pct)
        && row.reset.is_none_or(|reset| reset.is_finite() && row.at <= reset)).collect::<Vec<_>>();
    readings.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.at.total_cmp(&b.at))
        .then_with(|| b.poll.cmp(&a.poll)).then_with(|| b.pct.total_cmp(&a.pct))
        .then_with(|| b.reset.map(f64::to_bits).cmp(&a.reset.map(f64::to_bits)))
        .then_with(|| a.plan.cmp(b.plan)));
    readings.dedup_by(|a, b| a.kind == b.kind && a.at == b.at);
    let mut work = work.iter().copied().filter(|row| row.at.is_finite()).collect::<Vec<_>>();
    work.sort_by(|a, b| a.at.total_cmp(&b.at));

    let mut out = IncrementProjection::default();
    let mut previous: Option<Reading> = None;
    let mut chain_open = false;
    for mut end in readings {
        let start = previous.replace(end);
        let Some(start) = start else { continue };
        let compatible = start.kind == end.kind
            && (end.plan == "unknown" || start.plan == end.plan)
            && !start.reset.is_some_and(|reset| end.at >= reset)
            && !start.reset.zip(end.reset).is_some_and(|(a, b)| (a - b).abs() > 120.0);
        if !compatible || end.pct < start.pct {
            // Within one reset period this is a fall of a cumulative meter: an ordering error.
            out.decreasing_intervals += usize::from(compatible);
            chain_open = false;
            continue;
        }
        end.plan = start.plan;
        end.reset = end.reset.or(start.reset);
        previous = Some(end);

        if end.pct == 100.0 {
            out.saturated_intervals += 1;
        } else if start.pct.fract() != 0.0 || end.pct.fract() != 0.0 {
            out.fractional_intervals += 1;
        } else if let Some(work) = interval_work(&work, start.at, end.at, end.kind == WindowKind::FableWeek) {
            let left = start.pct as i32;
            let right = end.pct as i32;
            if !chain_open {
                out.windows.push(IncrementWindow {
                    cell: format!("{}/{}/{}", provider.name(), end.plan, end.kind.name()),
                    account: account.to_owned(),
                    window_id: format!("{:016x}", start.at.to_bits()),
                    t_start: start.at, t_end: end.at, start_reading: left, end_reading: right,
                });
                chain_open = true;
            }
            let window = out.windows.last_mut().unwrap();
            window.t_end = end.at;
            window.end_reading = right;
            out.increments.push(Increment {
                cell: window.cell.clone(), account: account.to_owned(), window_id: window.window_id.clone(),
                t_start: start.at, t_end: end.at, delta_reading: right - left,
                silent: work.iter().all(|(_, usd)| *usd == 0.0) && right > left, work_by_model: work,
            });
            continue;
        } else {
            out.unpriced_intervals += 1;
        }
        chain_open = false;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::parse_hook;

    #[test]
    fn codex_snapshots_keep_flat_intervals_and_pair_calls_open_left_closed_right() {
        let base = 1_700_000_000.0;
        let log = br#"{"type":"session_meta","timestamp":1700000000,"payload":{"id":"synthetic","model":"gpt-6.2-sol"}}
{"type":"event_msg","timestamp":1700000001,"payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":1000}},"rate_limits":{"plan_type":"pro","secondary":{"window_minutes":10080,"used_percent":1,"resets_at":1700000300}}}}
{"type":"event_msg","timestamp":1700000002,"payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":2000}},"rate_limits":{"plan_type":"pro","secondary":{"window_minutes":10080,"used_percent":1,"resets_at":1700000300}}}}
{"type":"event_msg","timestamp":1700000003,"payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":2000}},"rate_limits":{"plan_type":"pro","secondary":{"window_minutes":10080,"used_percent":2,"resets_at":1700000300}}}}
{"type":"event_msg","timestamp":1700000004,"payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":3000}},"rate_limits":{"plan_type":"pro","secondary":{"window_minutes":10080,"used_percent":0,"resets_at":1700605100}}}}
{"type":"event_msg","timestamp":1700000005,"payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":4000}},"rate_limits":{"plan_type":"pro","secondary":{"window_minutes":10080,"used_percent":1,"resets_at":1700605100}}}}
"#;
        let (calls, meters) = crate::codex::collect(log.as_slice()).unwrap();
        let calls: Vec<_> = calls.iter().map(IncrementWork::from).collect();
        let meters: Vec<_> = meters.iter().map(|m| CodexSnapshot {
            at: m.at, used_percent: m.pct, reset_at: m.reset, plan: m.plan,
        }).collect();
        assert_eq!(meters.len(), 5);
        let projection = codex_increments("abc", &meters, &calls);
        assert_eq!(projection.windows.len(), 2);
        let [first, second, third] = projection.increments.as_slice() else { panic!("Expected three increments") };
        assert_eq!((first.t_start, first.t_end, first.delta_reading), (base+1.0, base+2.0, 0));
        assert_eq!(first.work_by_model, [("gpt-6.2-sol".into(), 0.002)]);
        assert_eq!(first.cell, "Codex/pro/7d");
        assert!(second.silent && second.work_by_model.is_empty());
        assert_eq!(third.work_by_model, first.work_by_model);
        assert_ne!(first.window_id, third.window_id);
        assert_eq!(projection.windows[0].end_reading - projection.windows[0].start_reading,
            first.delta_reading + second.delta_reading);
    }

    #[test]
    fn claude_keeps_status_and_journal_scope_but_excludes_incompatible_readings() {
        let base = 1_700_000_000.0;
        let status = parse_hook(br#"{"rate_limits":{"five_hour":{"used_percentage":3},"seven_day_fable":{"used_percentage":4}}}"#,
            Provider::Claude, base+1.0);
        let mut readings = status;
        for (elapsed, pct) in [(2.0, 4.0), (3.0, 5.0), (4.0, 6.0), (5.0, 6.25), (6.0, 7.0), (7.0, 100.0)] {
            readings.push(ReadingJournalRecord::new(Provider::Claude, WindowKind::FiveHour,
                base+elapsed, pct, None, ReadingSource::Provider).unwrap());
        }
        readings.push(ReadingJournalRecord::new(Provider::Claude, WindowKind::FableWeek,
            base+2.0, 5.0, None, ReadingSource::Provider).unwrap());
        let work = [
            IncrementWork::new(base+1.0, "claude-opus-5-5", Some(5.0), false, false),
            IncrementWork::new(base+2.0, "claude-opus-5-5", Some(2.0), false, false),
            IncrementWork::new(base+2.0, "claude-fable-5-2", Some(3.0), true, true),
            IncrementWork::new(base+3.0, "unknown", None, false, false),
        ];
        let out = claude_increments("abc", &readings, &work, &Plans::default());
        assert!(out.claude_pairing_unverified && !out.admission_charging_undetermined);
        assert_eq!(out.unpriced_intervals, 1);
        assert_eq!(out.saturated_intervals, 1);
        assert_eq!(out.fractional_intervals, 2);
        assert_eq!(out.increments.len(), 3);
        assert_eq!(out.increments[0].work_by_model, [("claude-fable-5-2[fast][long]".into(), 3.0),
            ("claude-opus-5-5".into(), 2.0)]);
        assert!(out.increments[1].silent);
        assert_ne!(out.increments[0].window_id, out.increments[1].window_id);
        assert_eq!(out.increments[2].work_by_model, [("claude-fable-5-2[fast][long]".into(), 3.0)]);
    }

    // ---- Account timeline ---------------------------------------------------------------------

    use crate::codex::{collect_timeline, merge_timeline};
    use crate::time::iso;

    /// One line in the 2026 rollout layout (timestamp, type, payload). The collector reads only
    /// type tags, roles, times and numbers; the text members below exist to prove they are ignored.
    fn line(at: f64, kind: &str, payload: &str) -> String {
        format!("{{\"timestamp\":\"{}\",\"type\":\"{kind}\",\"payload\":{payload}}}\n", iso(at))
    }

    fn usage(input: u64, cached: u64, output: u64) -> String {
        format!(r#"{{"input_tokens":{input},"cached_input_tokens":{cached},"output_tokens":{output},"reasoning_output_tokens":0}}"#)
    }

    fn count(totals: [u64; 3], last: [u64; 3], pct: f64, reset: f64) -> String {
        format!(concat!(r#"{{"type":"token_count","info":{{"total_token_usage":{},"last_token_usage":{},"#,
            r#""last_usage_includes_reasoning":true}},"rate_limits":{{"limit_id":"codex","plan_type":"prolite","#,
            r#""primary":{{"used_percent":{},"window_minutes":10080,"resets_at":{}}},"secondary":null}}}}"#),
            usage(totals[0], totals[1], totals[2]), usage(last[0], last[1], last[2]), pct, reset)
    }

    fn timeline(files: &[String]) -> CodexTimeline {
        let parsed = files.iter().map(|text| collect_timeline(text.as_bytes()).unwrap());
        timeline_from(&merge_timeline(parsed, None), 0)
    }

    /// One call with an input-side line at `start` and outputs before `end`.
    fn call_lines(out: &mut String, start: f64, end: f64, first: bool, totals: [u64; 3], last: [u64; 3], pct: f64, reset: f64) {
        if first {
            out.push_str(&line(start - 0.5, "turn_context", r#"{"model":"gpt-6.2-sol","effort":"xhigh","cwd":"/private/secret"}"#));
            out.push_str(&line(start - 0.3, "event_msg", r#"{"type":"task_started"}"#));
            out.push_str(&line(start, "response_item", r#"{"type":"message","role":"user","content":[{"type":"input_text","text":"secret prompt"}]}"#));
        } else {
            out.push_str(&line(start, "response_item", r#"{"type":"custom_tool_call_output","call_id":"c","output":"secret output"}"#));
        }
        let mid = start + 0.4 * (end - start);
        out.push_str(&line(mid, "response_item", r#"{"type":"reasoning","summary":[],"encrypted_content":"x"}"#));
        out.push_str(&line(end - 0.05, "response_item", r#"{"type":"custom_tool_call","name":"exec","input":"secret command"}"#));
        out.push_str(&line(end, "token_usage_record", &format!(r#"{{"usage":{}}}"#, usage(last[0], last[1], last[2]))));
        out.push_str(&line(end + 0.002, "event_msg", &count(totals, last, pct, reset)));
    }

    #[test]
    fn call_starts_come_from_type_tags_and_pair_completed_calls_between_starts() {
        let (base, reset) = (1_800_000_000.0, 1_800_600_000.0);
        // Rollout A: one long call [10, 40]. Rollout B: calls [15, 20] and [25, 32].
        // The account meter at a call's start counts the calls completed before it.
        let mut a = line(base, "session_meta", r#"{"id":"rollout-a","cwd":"/private/secret"}"#);
        call_lines(&mut a, base + 10.0, base + 40.0, true, [100_000, 0, 1000], [100_000, 0, 1000], 3.0, reset);
        let mut b = line(base, "session_meta", r#"{"id":"rollout-b"}"#);
        call_lines(&mut b, base + 15.0, base + 20.0, true, [50_000, 0, 500], [50_000, 0, 500], 3.0, reset);
        call_lines(&mut b, base + 25.0, base + 32.0, false, [60_000, 0, 1500], [10_000, 0, 1000], 4.0, reset);
        // A re-emitted snapshot with no new usage, then a call with no line of its own.
        b.push_str(&line(base + 33.0, "event_msg", &count([60_000, 0, 1500], [10_000, 0, 1000], 4.0, reset)));
        b.push_str(&line(base + 50.0, "token_usage_record", &format!(r#"{{"usage":{}}}"#, usage(10_000, 0, 1000))));
        b.push_str(&line(base + 50.002, "event_msg", &count([70_000, 0, 2500], [10_000, 0, 1000], 4.0, reset)));
        let timeline = timeline(&[a, b]);

        let starts: Vec<_> = timeline.calls.iter().map(|c| (c.start - base, c.end - base)).collect();
        let close = |x: f64, y: f64| (x - y).abs() < 1e-6;
        assert_eq!(starts.len(), 4);
        assert!(starts.iter().zip([(15.0, 20.0), (25.0, 32.0), (10.0, 40.0), (33.0, 50.0)])
            .all(|(got, want)| close(got.0, want.0) && close(got.1, want.1)), "{starts:?}");
        let own: Vec<_> = timeline.readings.iter().map(|r| (r.snapshot - base, r.own_call)).collect();
        assert_eq!(own.len(), 5);
        assert_eq!(own.iter().filter(|r| !r.1).count(), 1);
        assert_eq!(timeline.start_fallbacks, 0);

        let a9 = codex_timeline_increments("local", &timeline, CodexPairing::CallStart);
        assert_eq!(a9.codex_pairing, CodexPairing::CallStart);
        assert!(a9.admission_charging_undetermined);
        assert_eq!(a9.decreasing_intervals, 0);
        // Own-call readings at starts 10 (3), 15 (3), 25 (4) and 33 (4): the line-less call starts at
        // the re-emitted count before it.
        let got: Vec<_> = a9.increments.iter().map(|i| (i.t_start - base, i.t_end - base, i.delta_reading,
            i.work_by_model.iter().map(|w| w.1).sum::<f64>())).collect();
        let b1 = (50_000.0 * 2.0 + 500.0 * 10.0) / 1e6;
        let b2 = (10_000.0 * 2.0 + 1000.0 * 10.0) / 1e6;
        let a1 = (100_000.0 * 2.0 + 1000.0 * 10.0) / 1e6;
        let want = [(10.0, 15.0, 0, 0.0), (15.0, 25.0, 1, b1), (25.0, 33.0, 0, b2)];
        assert_eq!(got.len(), want.len(), "{got:?}");
        for (g, w) in got.iter().zip(want) {
            assert!(close(g.0, w.0) && close(g.1, w.1) && g.2 == w.2 && (g.3 - w.3).abs() < 1e-12, "{got:?}");
        }
        // Rollout A's call [10, 40] completes after the last start: it belongs to a later reading.
        assert!(a1 > 0.0 && got.iter().all(|g| (g.3 - a1).abs() > 1e-9));

        // Admission sensitivity: each call's input moves to the interval ending at its start.
        let sensitivity: Vec<_> = a9.codex_admission_sensitivity.iter()
            .map(|i| i.work_by_model.iter().map(|w| w.1).sum::<f64>()).collect();
        let (b1_in, b1_out) = (50_000.0 * 2.0 / 1e6, 500.0 * 10.0 / 1e6);
        let (b2_in, b2_out, b3_in) = (10_000.0 * 2.0 / 1e6, 1000.0 * 10.0 / 1e6, 10_000.0 * 2.0 / 1e6);
        let want = [b1_in, b1_out + b2_in, b2_out + b3_in];
        assert_eq!(sensitivity.len(), want.len());
        assert!(sensitivity.iter().zip(want).all(|(g, w)| (g - w).abs() < 1e-12), "{sensitivity:?}");

        // Legacy: readings at token-count time, so each reading is credited its own call.
        let legacy = codex_timeline_increments("local", &timeline, CodexPairing::Legacy);
        assert_eq!(legacy.codex_pairing, CodexPairing::Legacy);
        assert!(!legacy.admission_charging_undetermined && legacy.codex_admission_sensitivity.is_empty());
        let first = &legacy.increments[0];
        assert!(close(first.t_start - base, 20.002) && close(first.t_end - base, 32.002));
        assert!((first.work_by_model[0].1 - b2).abs() < 1e-12 && first.delta_reading == 1);
    }
}
