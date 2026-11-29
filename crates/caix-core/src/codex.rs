use crate::contracts::{Call, Provider, ReadingJournalRecord, ReadingSource, WindowKind, WindowObservation, effort, work_between};
use crate::disk::for_lines;
use crate::json::Value;
use crate::pricing::{CODEX_CREDITS_PER_DOLLAR, Model, multiplier};
use crate::sha256::identifier;
use crate::time::timestamp;
use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Meter {
    pub at: f64,
    pub pct: f64,
    pub reset: Option<f64>,
    pub plan: &'static str,
}

impl Meter {
    fn key(&self) -> (u64, u64, Option<u64>, &'static str) {
        (self.at.to_bits(), self.pct.to_bits(), self.reset.map(f64::to_bits), self.plan)
    }
}

/// Timing of one call on the account timeline.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Timing {
    /// Estimated start (admission): the last input-side line before the call's first output line.
    pub start: f64,
    /// The estimate fell back to the event time itself (no earlier line in the rollout).
    pub fallback: bool,
    pub inverted: bool,
    /// Input-side list USD: uncached input, cache writes and cached input. The rest is output-side.
    pub input_usd: f64,
}

/// A reading with its snapshot time: the start of the call whose token count carries it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct TimedMeter {
    /// `at` stays the token-count event time, the legacy pairing time.
    pub meter: Meter,
    pub start: f64,
    pub fallback: bool,
    /// The token count reported new usage. Zero-usage counts re-emit an earlier snapshot.
    pub own_call: bool,
}

/// Per-file calls and readings for the account timeline. Numeric metadata only.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct FileTimeline {
    pub calls: Vec<(Call, Timing)>,
    pub meters: Vec<TimedMeter>,
    pub parse_errors: [u64; 2],
}

/// Which side of a model call a rollout line belongs to, judged from its type tags alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side { Input, Output, Neutral }

fn side(event: &[u8], kind: &[u8], role: &[u8]) -> Side {
    match event {
        b"response_item" => match kind {
            b"reasoning" | b"function_call" | b"custom_tool_call" | b"web_search_call" | b"local_shell_call"
            | b"image_generation_call" => Side::Output,
            b"message" if matches!(role, b"user" | b"developer" | b"system") => Side::Input,
            b"message" => Side::Output,
            b"function_call_output" | b"custom_tool_call_output" | b"local_shell_call_output" | b"agent_message"
            | b"additional_tools" | b"configuration_update" | b"compaction" => Side::Input,
            _ => Side::Neutral,
        },
        b"event_msg" if matches!(kind, b"task_started" | b"turn_started") => Side::Input,
        b"session_meta" | b"turn_context" | b"compacted" | b"inter_agent_communication_metadata" | b"world_state" => Side::Input,
        _ => Side::Neutral,
    }
}

/// Call-start estimator. A reading is the account meter as of the call's start, so each call is
/// timed by the last input-side line (tool output, user message, turn start) before its first
/// output line. It falls back to the previous token count, then to the event itself.
#[derive(Debug, Default)]
struct Starts {
    last_input: Option<f64>,
    seen_output: bool,
    pending: Option<f64>,
    previous: Option<f64>,
}

impl Starts {
    fn observe(&mut self, at: f64, side: Side) {
        if self.seen_output {
            return;
        }
        match side {
            Side::Input => self.last_input = Some(at),
            Side::Output => {
                self.pending = self.last_input.or(self.previous);
                self.seen_output = true;
            }
            Side::Neutral => (),
        }
    }

    fn estimate(&self, at: f64) -> (f64, bool, bool) {
        match self.pending.or(self.last_input).or(self.previous) {
            Some(start) if start <= at => (start, false, false),
            Some(_) => (at, true, true),
            None => (at, true, false),
        }
    }

    fn close(&mut self, at: f64) {
        *self = Self { previous: Some(at), ..Self::default() };
    }
}

type Counts = [u64; 5];

fn counts(value: Value<'_>) -> Option<Counts> {
    if !value.nonempty_object() {
        return None;
    }
    Some(value.fields([b"input_tokens", b"cached_input_tokens", b"cache_write_input_tokens", b"output_tokens",
        b"reasoning_output_tokens"])?.map(Value::tokens))
}

#[derive(Default)]
struct Session {
    model: (Model, bool, bool),
    effort: u8,
    fast: bool,
    previous: Option<Counts>,
    own: Option<u64>,
    fork_at: Option<f64>,
    own_metadata: bool,
    legacy: Vec<Call>,
    responses: Vec<Call>,
    meters: Vec<Meter>,
    starts: Starts,
    legacy_timing: Vec<Timing>,
    response_timing: Vec<Timing>,
    timed_meters: Vec<TimedMeter>,
}

impl Session {
    fn call(&self, at: f64, usage: Counts, last: Option<Counts>, includes_reasoning: bool) -> Call {
        let [input, read, write, output, reasoning] = usage;
        let charged = [input.saturating_sub(read).saturating_sub(write),
            output.saturating_add(if includes_reasoning { 0 } else { reasoning }), write, 0, read];
        let mut call = Call::price(at, self.model.0, charged, self.fast || self.model.1,
            self.model.2 || last.unwrap_or(usage)[0] > 272_000, self.effort);
        call.reasoning = reasoning;
        call
    }

    /// Input-side list USD of the same charged counts as `call`, with the output removed.
    fn timing(&self, (start, fallback, inverted): (f64, bool, bool), usage: Counts) -> Timing {
        let [input, read, write, _, _] = usage;
        let charged = [input.saturating_sub(read).saturating_sub(write), 0, write, 0, read];
        let input_usd = self.model.0.cost(charged, self.fast || self.model.1).unwrap_or_default();
        Timing { start, fallback, inverted, input_usd }
    }

    fn line(&mut self, row: Value<'_>) -> Option<()> {
        let [event, at, data] = row.fields([b"type", b"timestamp", b"payload"])?;
        let at = timestamp(at, 0.0)?;
        let [subtype, model, turn_effort, tier, id, fork, thread, mode, thread_settings, usage, info, limits, role] = data
            .fields([b"type", b"model", b"effort", b"service_tier", b"id", b"forked_from_id", b"thread_id",
                b"collaboration_mode", b"thread_settings", b"usage", b"info", b"rate_limits", b"role"])?;
        let event = event.bytes()?;
        // Type tags and roles are protocol enums; no content is read.
        self.starts.observe(at, side(event, subtype.bytes().unwrap_or_default(), role.bytes().unwrap_or_default()));
        let subtype = if event == b"event_msg" { subtype.bytes().unwrap_or_default() } else { b"" };
        match (event, subtype) {
            (b"session_meta", _) if !self.own_metadata => {
                self.own_metadata = true;
                self.own = id.bytes().and_then(identifier);
                self.fork_at = fork.bytes().and_then(identifier).map(|_| at);
                self.model = Model::variant(model.bytes().unwrap_or_default());
            }
            (b"turn_context", _) => {
                self.resume(at);
                let [settings] = mode.fields([b"settings"])?;
                let [collab_model, collab_effort] = settings.fields([b"model", b"reasoning_effort"])?;
                if let Some(name) = model.bytes().filter(|name| !name.is_empty()).or_else(|| collab_model.bytes().filter(|name| !name.is_empty())) {
                    self.model = Model::variant(name);
                }
                self.effort = effort(turn_effort.bytes().filter(|name| !name.is_empty())
                    .or_else(|| collab_effort.bytes()).unwrap_or_default());
            }
            (b"thread_settings_applied", _) | (_, b"thread_settings_applied") => {
                let tier = if thread_settings.nonempty_object() {
                    thread_settings.fields([b"service_tier"])?[0]
                } else {
                    tier
                };
                if !tier.absent() {
                    self.fast = tier.bytes() == Some(b"priority");
                }
            }
            (b"turn_started" | b"task_started", _) | (_, b"turn_started" | b"task_started") => self.resume(at),
            (b"token_usage_record", _) => {
                let count = counts(usage)?;
                let thread = thread.bytes().and_then(identifier);
                if self.fork_at.is_none() && (self.own.is_none() || thread.is_none() || thread == self.own)
                    && count != [0; 5] {
                    self.responses.push(self.call(at, count, None, true));
                    self.response_timing.push(self.timing(self.starts.estimate(at), count));
                }
            }
            (_, b"token_count") | (b"token_count", _) => {
                // The count closes its call: estimate the start before any early return.
                let start = self.starts.estimate(at);
                self.starts.close(at);
                let [includes, last, total] = info.fields([b"last_usage_includes_reasoning", b"last_token_usage", b"total_token_usage"])?;
                let (last, total) = (counts(last), counts(total));
                let delta = total.zip(self.previous)
                    .filter(|(now, previous)| now.iter().zip(previous).all(|(a,b)| a >= b))
                    .map(|(now, previous)| std::array::from_fn(|i| now[i] - previous[i]));
                if total.is_some() {
                    self.previous = total;
                }
                if self.fork_at.is_none() {
                    let own = delta.or(last).or(total).filter(|count| *count != [0; 5]);
                    if let Some(count) = own {
                        self.legacy.push(self.call(at, count, last, includes.boolean() != Some(false)));
                        self.legacy_timing.push(self.timing(start, count));
                    }
                    if let Some(meter) = meter(limits, at) {
                        self.meters.push(meter);
                        self.timed_meters.push(TimedMeter { meter, start: start.0, fallback: start.1, own_call: own.is_some() });
                    }
                }
            }
            _ => (),
        }
        Some(())
    }

    fn resume(&mut self, at: f64) {
        if self.fork_at.is_some_and(|forked| at > forked) {
            self.fork_at = None;
        }
    }
}

fn meter(limits: Value<'_>, at: f64) -> Option<Meter> {
    let [id, plan, primary, secondary] = limits.fields([b"limit_id", b"plan_type", b"primary", b"secondary"])?;
    if !id.absent() && !matches!(id.bytes(), Some(b"codex" | b"primary")) {
        return None;
    }
    let keys: [&[u8]; 3] = [b"window_minutes", b"used_percent", b"resets_at"];
    let mut weekly = primary.fields(keys)?;
    if weekly[0].number() != Some(10080.0) {
        let secondary = secondary.fields(keys)?;
        if secondary[0].number() == Some(10080.0) {
            weekly = secondary;
        }
    }
    let [duration, pct, reset] = weekly;
    if !duration.absent() && duration.number() != Some(10080.0) {
        return None;
    }
    let pct = pct.number().filter(|pct| (0.0..=100.0).contains(pct))?;
    let plan = plan.bytes().and_then(|name| Provider::Codex.plan(name)).unwrap_or("unknown");
    Some(Meter { at, pct, reset: timestamp(reset, 0.0), plan })
}

pub(crate) fn collect(reader: impl BufRead) -> io::Result<(Vec<Call>, Vec<Meter>)> {
    let mut session = Session::default();
    for_lines(reader, |line| { Value::parse(line).and_then(|row| session.line(row)); })?;
    let calls = if session.responses.is_empty() { session.legacy } else { session.responses };
    Ok((calls, session.meters))
}

/// Same selection rules as `collect`, with each call and reading timed for the account timeline.
pub(crate) fn collect_timeline(reader: impl BufRead) -> io::Result<FileTimeline> {
    let mut session = Session::default();
    let mut parse_errors = [0; 2];
    for_lines(reader, |line| {
        if line.trim_ascii().is_empty() {
            return;
        }
        match Value::parse(line) {
            None => parse_errors[0] += 1,
            Some(row) if session.line(row).is_none() => parse_errors[1] += 1,
            Some(_) => (),
        }
    })?;
    let calls = if session.responses.is_empty() {
        session.legacy.into_iter().zip(session.legacy_timing).collect()
    } else {
        session.responses.into_iter().zip(session.response_timing).collect()
    };
    Ok(FileTimeline { calls, meters: session.timed_meters, parse_errors })
}

/// Merge per-file timelines into one account timeline. As in `merge`, repeated calls within a file
/// are kept, and copies across active and archived files are suppressed. Calls are sorted by
/// completion and readings by snapshot (estimated call start), then by event time.
pub(crate) fn merge_timeline(files: impl IntoIterator<Item = FileTimeline>, cutoff: Option<f64>) -> FileTimeline {
    let mut out = FileTimeline::default();
    let (mut seen_calls, mut seen_meters) = (HashSet::new(), HashSet::new());
    for file in files {
        for (total, count) in out.parse_errors.iter_mut().zip(file.parse_errors) {
            *total += count;
        }
        let call_start = out.calls.len();
        out.calls.extend(file.calls.into_iter().filter(|(call, _)| cutoff.is_none_or(|cut| call.at >= cut)
            && !seen_calls.contains(&call.identity())));
        seen_calls.extend(out.calls[call_start..].iter().map(|(call, _)| call.identity()));
        let meter_start = out.meters.len();
        out.meters.extend(file.meters.into_iter().filter(|row| cutoff.is_none_or(|cut| row.meter.at >= cut)
            && !seen_meters.contains(&row.meter.key())));
        seen_meters.extend(out.meters[meter_start..].iter().map(|row| row.meter.key()));
    }
    out.calls.sort_by(|a, b| a.0.at.total_cmp(&b.0.at));
    out.meters.sort_by(|a, b| a.start.total_cmp(&b.start).then_with(|| a.meter.at.total_cmp(&b.meter.at)));
    out
}

pub(crate) fn merge(files: impl IntoIterator<Item = (Vec<Call>, Vec<Meter>)>, cutoff: Option<f64>) -> (Vec<Call>, Vec<Meter>) {
    let (mut calls, mut meters) = (Vec::new(), Vec::new());
    let (mut seen_calls, mut seen_meters) = (HashSet::new(), HashSet::new());
    for (work, readings) in files {
        // Preserve repeated calls within a file. Suppress overlaps across active/archived copies.
        let call_start = calls.len();
        calls.extend(work.into_iter().filter(|call| cutoff.is_none_or(|cut| call.at >= cut) && !seen_calls.contains(&call.identity())));
        seen_calls.extend(calls[call_start..].iter().map(|call| call.identity()));
        let meter_start = meters.len();
        meters.extend(readings.into_iter().filter(|meter| cutoff.is_none_or(|cut| meter.at >= cut) && !seen_meters.contains(&meter.key())));
        seen_meters.extend(meters[meter_start..].iter().map(Meter::key));
    }
    calls.sort_by(|a, b| a.at.total_cmp(&b.at));
    meters.sort_by(|a, b| a.at.total_cmp(&b.at));
    (calls, meters)
}

fn periods(meters: impl IntoIterator<Item = Meter>) -> Vec<Vec<Meter>> {
    let (mut all, mut current) = (Vec::new(), Vec::<Meter>::new());
    let mut high = 0.0f64;
    for mut meter in meters {
        if meter.reset.is_some_and(|reset| reset < meter.at - 120.0) {
            continue;
        }
        if let Some(prev) = current.last() {
            let same_plan = meter.plan == prev.plan || meter.plan == "unknown" || prev.plan == "unknown";
            let reset_delta = meter.reset.zip(prev.reset).map(|(a,b)| a - b).unwrap_or_default();
            if same_plan && reset_delta < -120.0 {
                continue;
            }
            if !same_plan || reset_delta > 120.0 || meter.pct < high - 5.0 {
                all.push(std::mem::take(&mut current));
                high = 0.0;
            } else {
                meter.reset = meter.reset.or(prev.reset);
            }
        }
        high = high.max(meter.pct);
        current.push(meter);
    }
    if !current.is_empty() {
        all.push(current);
    }
    all
}

pub(crate) fn journal(meters: &[Meter]) -> Vec<ReadingJournalRecord> {
    periods(meters.iter().copied()).into_iter().flatten()
        .filter_map(|m| ReadingJournalRecord::new(Provider::Codex, WindowKind::SevenDay, m.at, m.pct, m.reset, ReadingSource::LocalLog))
        .collect()
}

/// A one-point rise counts as non-local use (web, phone or another machine) when its local
/// work is under this share of the plan's lower-quartile credits per point. This is the
/// research rule ("a quarter of the lowest regime's rate"). It depends on the outcome only in
/// the extreme tail, so a genuine allowance change smaller than 75% is never censored as
/// missing coverage, and it needs no plan- or owner-specific constants.
const SILENT_SHARE: f64 = 0.25;
/// Below one credit (0.04 API-list $) of local work per point, a rise is non-local on any plan.
const MIN_LOCAL_CREDITS: f64 = 1.0;

fn credits(row: &WindowObservation) -> f64 {
    CODEX_CREDITS_PER_DOLLAR * row.work_by_model.iter().map(|(model, work)| multiplier(model) * work.list_usd).sum::<f64>() / row.points_used
}

pub(crate) fn windows(calls: &[Call], meters: &[Meter]) -> Vec<WindowObservation> {
    use WindowKind::{SevenDay, StepBlock, StepOne};
    let mut meters = meters.to_vec();
    meters.sort_by(|a, b| a.at.total_cmp(&b.at).then_with(|| a.reset.unwrap_or_default().total_cmp(&b.reset.unwrap_or_default()))
        .then_with(|| a.pct.total_cmp(&b.pct)).then_with(|| a.plan.cmp(b.plan)));
    meters.dedup();
    let (mut out, mut rises, mut blocks, mut weeks) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for readings in periods(meters) {
        let first = readings[0];
        let last = *readings.last().unwrap();
        let plan = readings.iter().rev().find(|r| r.plan != "unknown").map_or("unknown", |r| r.plan);
        let reset = readings.iter().rev().find_map(|r| r.reset);
        let make = |kind, left: usize, right: usize, end_pct: f64| {
            let start = readings[left];
            let end = readings[right];
            let (work, unknown) = work_between(calls, start.at, end.at, left == 0 && first.pct == 0.0, false);
            WindowObservation { provider: Provider::Codex, plan_tier: plan, kind, at: end.at, start_at: Some(start.at), reset,
                start_pct: start.pct, end_pct, points_used: end_pct - start.pct,
                reading_count: right - left + 1, mid_window_reset: false, priced_list_usd: 0.0, unpriced_tokens: 0,
                unexplained_points: 0.0, coverage_ok: true, source: "codex-rollout", work_by_model: Default::default() }
                .with_work(work, unknown)
        };
        let high = readings.iter().map(|r| r.pct).fold(last.pct, f64::max);
        let week = make(SevenDay, 0, readings.len() - 1, high);
        let week_slot = if week.points_used > 0.0 || week.priced_list_usd > 0.0 || week.unpriced_tokens > 0 {
            out.push(week);
            Some(out.len() - 1)
        } else {
            None
        };
        let period_rises = rises.len();

        let (mut previous, mut block_start, mut block_run) = (0, 0, rises.len());
        for (i, meter) in readings.iter().enumerate().skip(1) {
            if meter.pct <= readings[previous].pct {
                continue;
            }
            rises.push(make(StepOne, previous, i, meter.pct));
            previous = i;
            let rise = meter.pct - readings[block_start].pct;
            if rise >= 5.0 {
                if rise == 5.0 {
                    blocks.push((make(StepBlock, block_start, i, meter.pct), block_run..rises.len()));
                }
                block_start = i;
                block_run = rises.len();
            }
        }
        if let Some(slot) = week_slot {
            weeks.push((slot, period_rises..rises.len()));
        }
    }

    // Reference level per plan: the inclusive lower quartile of credits per point over
    // priced, unsaturated rises, once at least eight are available.
    let mut samples = HashMap::<&str, Vec<f64>>::new();
    for row in &rises {
        if row.coverage_ok && row.priced_list_usd > 0.0 && row.end_pct < 100.0 {
            samples.entry(row.plan_tier).or_default().push(credits(row));
        }
    }
    let references: HashMap<_, _> = samples.into_iter().filter_map(|(plan, mut values)| {
        if values.len() < 8 { return None; }
        values.sort_by(f64::total_cmp);
        let rank = values.len() - 1;
        let fraction = (rank % 4) as f64 / 4.0;
        let quartile = values[rank / 4] * (1.0 - fraction) + values[rank / 4 + 1] * fraction;
        Some((plan, quartile))
    }).collect();
    for row in &mut rises {
        if row.points_used <= 0.0 {
            continue;
        }
        let local = credits(row);
        let silent = row.priced_list_usd == 0.0 || local < MIN_LOCAL_CREDITS
            || references.get(row.plan_tier).is_some_and(|reference| local < SILENT_SHARE * reference);
        row.unexplained_points = if silent { row.points_used } else { 0.0 };
        row.coverage_ok &= !silent;
    }
    // Weekly windows and five-point blocks carry the points of their silent rises.
    let silent_points = |range: std::ops::Range<usize>| rises[range].iter().map(|rise| rise.unexplained_points).sum::<f64>();
    for (slot, range) in weeks {
        let row = &mut out[slot];
        if row.points_used > 0.0 {
            row.unexplained_points = silent_points(range).min(row.points_used);
            row.coverage_ok &= row.unexplained_points / row.points_used <= 0.25;
        }
    }
    for (mut block, run) in blocks {
        block.unexplained_points = silent_points(run.clone()).min(block.points_used);
        block.coverage_ok &= block.unexplained_points / block.points_used <= 0.25 && rises[run].iter().all(|rise| rise.coverage_ok);
        out.push(block);
    }
    out.extend(rises.into_iter().filter(|row| row.points_used == 1.0 && row.end_pct.fract() == 0.0));
    out.sort_by(|a, b| a.at.total_cmp(&b.at).then_with(|| a.kind.name().cmp(b.kind.name())));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::date;

    #[test]
    fn fork_inheritance_totals_and_response_precedence() {
        let log = br#"{"type":"session_meta","timestamp":1700000000,"payload":{"id":"child","forked_from_id":"parent","model":"gpt-6.2-sol"}}
{"type":"event_msg","timestamp":1699999999,"payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100}}}}
{"type":"turn_context","timestamp":1700000000,"payload":{"effort":"high"}}
{"type":"token_usage_record","timestamp":1700000000,"payload":{"usage":{"input_tokens":999}}}
{"type":"event_msg","timestamp":1700000001,"payload":{"type":"task_started"}}
{"type":"thread_settings_applied","timestamp":1700000001,"payload":{"thread_settings":{"service_tier":"priority"}}}
{"type":"event_msg","timestamp":1700000002,"payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":150,"output_tokens":3,"reasoning_output_tokens":2},"last_token_usage":{"input_tokens":300000},"last_usage_includes_reasoning":false},"rate_limits":{"primary":{"window_minutes":300,"used_percent":30},"secondary":{"window_minutes":10080,"used_percent":7}}}}
"#;
        let (legacy, meters) = collect(log.as_slice()).unwrap();
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0].usd, 0.0003);
        assert!(legacy[0].fast && legacy[0].long);
        assert_eq!(meters[0].pct, 7.0);
        let mut response = log.to_vec();
        response.extend_from_slice(br#"{"type":"token_usage_record","timestamp":1700000003,"payload":{"thread_id":"parent","usage":{"input_tokens":999}}}
{"type":"token_usage_record","timestamp":1700000004,"payload":{"thread_id":"ch\u0069ld","usage":{"input_tokens":272001,"cached_input_tokens":1}}}
"#);
        let (modern, _) = collect(response.as_slice()).unwrap();
        assert_eq!(modern.len(), 1);
        assert_eq!(modern[0].at, 1_700_000_004.0);
        assert!(modern[0].long);
    }

    #[test]
    fn clean_blocks_ticks_and_historical_floor() {
        let base = date(b"2026-11-03").unwrap();
        let model = Model::of(b"gpt-6.2-astra");
        let meters: Vec<_> = [0., 1., 2., 3., 4., 5., 7., 9.].into_iter().enumerate()
            .map(|(i, pct)| Meter { at: base + i as f64, pct, reset: None, plan: "prolite" }).collect();
        let calls: Vec<_> = (1..=7).map(|i| Call::price(base + i as f64, model,
            [0, if i == 3 { 1 } else { 210_000 }, 0, 0, 0], false, false, 0)).collect();
        let rows = windows(&calls, &meters);
        assert_eq!(rows.iter().filter(|r| r.kind == WindowKind::StepOne).count(), 5);
        let block = rows.iter().find(|r| r.kind == WindowKind::StepBlock).unwrap();
        assert_eq!(block.points_used, 5.0);
        assert!(!block.coverage_ok);
        assert!(block.unexplained_points >= 0.0);
        assert_eq!(rows.last().unwrap().kind, WindowKind::SevenDay);
    }

    #[test]
    fn silent_rises_follow_the_quarter_rule_without_owner_floors() {
        let model = Model::of(b"gpt-6.2-sol");
        let base = date(b"2026-11-03").unwrap();
        let meters = |n| (0..=n).map(|i| Meter { at: base + i as f64, pct: i as f64, reset: None, plan: "plus" }).collect::<Vec<_>>();
        // Eight rises at 250 credits per point (1M output tokens = $10), then one at 50% and one at 10% of that.
        let mut usd: Vec<u64> = vec![10; 8];
        usd.extend([5, 1]);
        let calls: Vec<_> = usd.iter().enumerate()
            .map(|(i, usd)| Call::price(base + (i + 1) as f64, model, [0, usd * 100_000, 0, 0, 0], false, false, 0)).collect();
        let rows = windows(&calls, &meters(10));
        let rises: Vec<_> = rows.iter().filter(|row| row.kind == WindowKind::StepOne).collect();
        assert_eq!(rises.len(), 10);
        // A rise at half the usual work is a possible allowance change, not missing coverage.
        assert!(rises[8].coverage_ok && rises[8].unexplained_points == 0.0);
        // A rise at a tenth of the usual work is below the quarter rule: non-local use.
        assert!(!rises[9].coverage_ok && rises[9].unexplained_points == 1.0);
        let week = rows.iter().find(|row| row.kind == WindowKind::SevenDay).unwrap();
        assert_eq!(week.unexplained_points, 1.0);
        assert!(week.coverage_ok);

        // No hardcoded Pro Lite floor: a lone priced rise is covered on any date.
        for day in [b"2026-11-01", b"2026-11-03"] {
            let start = date(day).unwrap();
            let call = Call::price(start + 1.0, model, [0, 200_000, 0, 0, 0], false, false, 0);
            let meters = vec![Meter { at: start, pct: 0.0, reset: None, plan: "prolite" },
                              Meter { at: start + 1.0, pct: 1.0, reset: None, plan: "prolite" }];
            let rows = windows(&[call], &meters);
            assert!(rows.iter().all(|row| row.coverage_ok && row.unexplained_points == 0.0));
        }
    }

}
