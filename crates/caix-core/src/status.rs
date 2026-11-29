//! Numeric usage projection shared by desktop imports and stdin status hooks.
use crate::contracts::{Provider, ReadingJournalRecord, ReadingSource, WindowKind};
use crate::json::Value;
use crate::time::timestamp;

const CLAUDE: &[(&[u8], WindowKind)] = &[
    (b"five_hour", WindowKind::FiveHour),
    (b"seven_day", WindowKind::SevenDay),
    (b"seven_day_fable", WindowKind::FableWeek),
    (b"fable_7d", WindowKind::FableWeek),
    (b"seven_day_opus", WindowKind::FableWeek),
];
const GEMINI: &[(&[u8], WindowKind)] = &[
    (b"gemini-5h", WindowKind::GeminiFiveHour),
    (b"gemini-weekly", WindowKind::GeminiWeek),
    (b"gemini-7d", WindowKind::GeminiWeek),
];
const CODEX: &[(&[u8], WindowKind)] = &[(b"primary", WindowKind::SevenDay)];
const CONTAINERS: [&[u8]; 3] = [b"rate_limits", b"quota", b"rate_limit"];

fn bucket(raw: Value<'_>, at: f64) -> Option<(f64, Option<f64>)> {
    let [used_percentage, used_percent, utilization, remaining, resets_at, reset_time, reset_in, disabled] = raw.fields([
        b"used_percentage", b"used_percent", b"utilization", b"remaining_fraction", b"resets_at", b"reset_time",
        b"reset_in_seconds", b"disabled",
    ])?;
    if disabled.boolean() == Some(true) {
        return None;
    }
    let pct = used_percentage.number().or_else(|| used_percent.number()).or_else(|| {
        utilization.number().map(|n| if 0.0 < n && n <= 1.0 { n * 100.0 } else { n })
    }).or_else(|| remaining.number().map(|n| ((1.0 - n) * 1e10).round_ties_even() * 1e-8))?;
    let reset = timestamp(resets_at, 0.0).or_else(|| timestamp(reset_time, 0.0))
        .or_else(|| reset_in.number().filter(|secs| *secs > 0.0).map(|secs| at.floor() + secs));
    Some((pct, reset))
}

fn records(
    raw: Value<'_>, provider: Provider, aliases: &[(&[u8], WindowKind)], source: ReadingSource, at: f64,
) -> Vec<ReadingJournalRecord> {
    let mut rows: Vec<ReadingJournalRecord> = Vec::new();
    let mut seen = vec![false; aliases.len()];
    if raw.members(|key, item| {
        if let Some(i) = aliases.iter().position(|entry| entry.0 == key) {
            if std::mem::replace(&mut seen[i], true) {
                return None;
            }
            if let Some((pct, reset)) = bucket(item, at) {
                if provider == Provider::Antigravity && source == ReadingSource::StatusLine && reset.is_none() && pct == 0.0 {
                    return Some(());
                }
                if let Some(record) = ReadingJournalRecord::new(provider, aliases[i].1, at, pct, reset, source) {
                    if let Some(existing) = rows.iter_mut().find(|row| row.kind == record.kind) {
                        *existing = record;
                    } else {
                        rows.push(record);
                    }
                }
            }
        }
        Some(())
    }).is_none() {
        rows.clear();
    }
    rows
}

pub fn parse_hook(raw: &[u8], provider: Provider, at: f64) -> Vec<ReadingJournalRecord> {
    let Some(root) = Value::parse(raw) else { return Vec::new(); };
    let Some([limits, quota, _]) = root.fields(CONTAINERS) else { return Vec::new(); };
    let source = ReadingSource::StatusLine;
    match provider {
        Provider::Claude => records(if limits.nonempty_object() { limits } else { root }, provider, CLAUDE, source, at),
        Provider::Antigravity => records(quota, provider, GEMINI, source, at),
        Provider::Codex => Vec::new(),
    }
}

pub fn parse_import(raw: &[u8], hint: Option<Provider>, at: f64) -> Vec<ReadingJournalRecord> {
    let Some(root) = Value::parse(raw) else { return Vec::new(); };
    let Some([limits, quota, limit]) = root.fields(CONTAINERS) else { return Vec::new(); };
    let mut out = Vec::new();
    let source = ReadingSource::Provider;
    let limits = if limits.nonempty_object() { limits } else { limit };
    if hint.is_none_or(|provider| provider == Provider::Claude) {
        out.extend(records(if limits.nonempty_object() { limits } else { root }, Provider::Claude, CLAUDE, source, at));
    }
    if hint.is_none_or(|provider| provider == Provider::Antigravity) {
        out.extend(records(if quota.nonempty_object() { quota } else { root }, Provider::Antigravity, GEMINI, source, at));
    }
    if hint.is_none_or(|provider| provider == Provider::Codex) {
        out.extend(records(if limits.nonempty_object() { limits } else { root }, Provider::Codex, CODEX, source, at));
    }
    out
}
