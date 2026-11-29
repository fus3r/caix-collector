//! Optional Warden adapter. Dynamic project keys are discarded as raw bytes.
use crate::contracts::{Call, ModelWorkSummary, Plans, Provider, ReadingJournalRecord, WindowKind, WindowObservation, Work, basket, work_between};
use crate::journal;
use crate::json::Value;
use crate::time::{APPLE_EPOCH, date, timestamp};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub(crate) fn readings(support: &Path) -> (Vec<ReadingJournalRecord>, Vec<ReadingJournalRecord>) {
    let journal = journal::read(&support.join("usage-readings.jsonl"));
    let live = fs::read(support.join("usage.json")).ok().and_then(|raw| {
        let body = Value::parse(&raw)?;
        Some(body.items().filter_map(|row| journal::read_record(row, true)).collect())
    }).unwrap_or_default();
    (journal, live)
}

struct Segment {
    pct: f64,
    attributed: f64,
    unexplained: f64,
    dollars: f64,
    priced_points: f64,
    mid_reset: bool,
    observed: Option<f64>,
    current: bool,
}

type Basket = (Provider, WindowKind);

fn segment(row: Value<'_>, observed: Value<'_>, current: bool) -> Option<(Basket, f64, Segment)> {
    let [window, reset, pct, unexplained, dollars, points, mid_reset, projects] = row.fields([
        b"window", b"resetsAt", b"percent", b"unexplained", b"dollars", b"pricedPoints", b"midWindowReset", b"projects",
    ])?;
    let basket = basket(window.bytes()?)?;
    let reset = timestamp(reset, APPLE_EPOCH)?;
    let pct = pct.number().filter(|pct| (0.0..=100.0).contains(pct))?;
    let nonnegative = |n: Value<'_>| n.number().unwrap_or_default().clamp(0.0, 1e100);
    let mut attributed = 0.0;
    if projects.is_object() {
        projects.members(|_, value| {
            attributed += nonnegative(value);
            Some(())
        })?;
    } else {
        attributed = projects.items().map(nonnegative).sum();
    }
    Some((basket, reset, Segment { pct, attributed, unexplained: nonnegative(unexplained),
        dollars: nonnegative(dollars), priced_points: nonnegative(points), mid_reset: mid_reset.boolean() == Some(true),
        observed: timestamp(observed, APPLE_EPOCH), current }))
}

struct LedgerGroup {
    reset: f64,
    segments: Vec<Segment>,
}

fn parse(raw: &[u8]) -> Option<BTreeMap<Basket, Vec<LedgerGroup>>> {
    let [version, finished, current, trackers] = Value::parse(raw)?.fields([b"version", b"finished", b"current", b"trackers"])?;
    if !version.absent() && version.number() != Some(1.0) {
        return None;
    }
    let entries = finished.items().filter_map(|row| segment(row, Value::default(), false))
        .chain(values(current).into_iter().filter_map(|row| segment(row, Value::default(), true)))
        .chain(values(trackers).into_iter().filter_map(|row| {
            let [period, window] = row.fields([b"period", b"window"])?;
            let [observed] = window.fields([b"observedAt"])?;
            segment(period, observed, true)
        }));
    let mut groups = BTreeMap::<_, Vec<LedgerGroup>>::new();
    for (basket, reset, entry) in entries {
        let groups = groups.entry(basket).or_default();
        if let Some(group) = groups.iter_mut().find(|group| (group.reset - reset).abs() <= 120.0) {
            group.segments.push(entry);
        } else {
            groups.push(LedgerGroup { reset, segments: vec![entry] });
        }
    }
    for groups in groups.values_mut() {
        groups.sort_unstable_by(|a, b| a.reset.total_cmp(&b.reset));
    }
    Some(groups)
}

fn values(row: Value<'_>) -> Vec<Value<'_>> {
    if !row.is_object() {
        return row.items().collect();
    }
    let mut values = Vec::new();
    row.members(|_, item| { values.push(item); Some(()) });
    values
}

fn fallback(usd: f64) -> Work {
    BTreeMap::from([("ledger-unallocated", ModelWorkSummary { list_usd: usd, ..Default::default() })])
}

pub(crate) fn windows(
    support: &Path, calls: &[Call], cutoff: Option<f64>, plans: &Plans, journal: &[WindowObservation], now: f64,
) -> (Vec<WindowObservation>, Vec<WindowObservation>) {
    let Some(groups) = fs::read(support.join("quota-ledger.json")).ok().and_then(|raw| parse(&raw)) else {
        return (Vec::new(), Vec::new());
    };
    let mut present = Vec::new();
    let mut replay = Vec::new();
    let known_start = date(b"2026-11-27").unwrap();
    let known_end = known_start + 86_400.0;
    let retention = date(b"2026-10-31").unwrap();
    for ((provider, kind), groups) in groups {
        for (i, group) in groups.iter().enumerate() {
            let reset = group.reset;
            let row = &group.segments[0];
            let verified = journal.iter().find(|r| r.provider == provider && r.kind == kind && r.mid_window_reset
                && r.reset.is_some_and(|stamp| (stamp - reset).abs() <= 120.0));
            let claude_week = provider == Provider::Claude && kind == WindowKind::SevenDay;
            let known_reset = claude_week && (known_start..known_end).contains(&reset);
            let segment = if row.pct >= 50.0 && (verified.is_some() || known_reset) {
                // max() in the reference keeps the first segment on a tie.
                group.segments[1..].iter().rev().max_by(|a, b| a.current.cmp(&b.current)
                    .then_with(|| a.priced_points.total_cmp(&b.priced_points)).then_with(|| a.pct.total_cmp(&b.pct)))
            } else { None };
            let active = segment.unwrap_or(row);
            let mut at = if active.current { reset.min(active.observed.or(row.observed).unwrap_or(now)) } else { reset };
            let start = reset - kind.seconds();
            if let Some(next_start) = groups.get(i + 1).map(|next| next.reset - kind.seconds()) {
                if start < next_start && next_start < at {
                    at = next_start;
                }
            }
            let combined = |metric: fn(&Segment) -> f64| metric(row) + segment.map_or(0.0, metric);
            let mut unexplained = combined(|r| r.unexplained);
            let mut points = combined(|r| r.pct).max(combined(|r| r.attributed) + unexplained);
            if let Some(confirmed) = verified {
                points = points.max(confirmed.points_used);
            }
            let mid = segment.is_some() || verified.is_some() || row.mid_reset || points > row.pct + 5.0;

            let make = |at, end_pct, points, unexplained_points, coverage_ok| WindowObservation {
                provider, plan_tier: plans.get(provider, kind), kind, at, start_at: Some(start), reset: Some(reset), start_pct: 0.0, end_pct,
                points_used: points, reading_count: 1, mid_window_reset: mid, priced_list_usd: 0.0, unpriced_tokens: 0,
                unexplained_points, coverage_ok, source: "warden-ledger", work_by_model: Default::default(),
            };
            if claude_week && reset < known_end && row.dollars > 0.0 && row.priced_points > 0.0 {
                let replay_unexplained = row.priced_points.min(row.priced_points * unexplained / points.max(1.0));
                replay.push(make(reset, row.pct, row.priced_points, replay_unexplained, true)
                    .with_work(fallback(row.dollars), 0));
            }
            if cutoff.is_some_and(|cut| at < cut) {
                continue;
            }
            let (mut work, unpriced) = if provider == Provider::Claude && start >= retention {
                work_between(calls, start, at, false, kind == WindowKind::FableWeek)
            } else { (Work::new(), 0) };
            if work.is_empty() && unpriced == 0 {
                let dollars = combined(|r| r.dollars);
                let priced = combined(|r| r.priced_points);
                if dollars > 0.0 && priced > 0.0 {
                    unexplained = if points > 0.0 { (unexplained / points).min(1.0) * priced } else { 0.0 };
                    points = priced;
                    work = fallback(dollars);
                }
            }
            present.push(make(at, active.pct, points, unexplained.min(points), !work.is_empty()).with_work(work, unpriced));
        }
    }
    (present, replay)
}
