use crate::json::{self, Encode};
use crate::pricing::Model;
use crate::time::{iso, journal_time};
use std::collections::BTreeMap;
use std::fmt::Write;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Provider { Antigravity, Claude, Codex }

impl Provider {
    pub fn parse(raw: &str) -> Option<Self> {
        [Self::Claude, Self::Codex, Self::Antigravity].into_iter()
            .find(|provider| provider.name().eq_ignore_ascii_case(raw))
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
        }
    }

    pub const fn plans(self) -> &'static [&'static str] {
        match self {
            Self::Claude => &["unknown", "free", "pro", "max", "max5", "max20", "team", "enterprise"],
            Self::Codex => &["unknown", "free", "go", "plus", "pro", "prolite", "team", "business", "enterprise", "edu"],
            Self::Antigravity => &["unknown", "free", "ai-pro", "ai-ultra"],
        }
    }

    pub fn plan(self, raw: &[u8]) -> Option<&'static str> {
        self.plans().iter().copied().find(|plan| plan.as_bytes() == raw)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WindowKind { FiveHour, SevenDay, FableWeek, GeminiFiveHour, GeminiWeek, StepBlock, StepOne }

impl WindowKind {
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "5h" | "five_hour" => Self::FiveHour,
            "7d" | "seven_day" => Self::SevenDay,
            "fable-7d" => Self::FableWeek,
            "gemini-5h" => Self::GeminiFiveHour,
            "gemini-7d" | "gemini-weekly" => Self::GeminiWeek,
            "step-block" => Self::StepBlock,
            "step-1" => Self::StepOne,
            _ => return None,
        })
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::FiveHour => "5h",
            Self::SevenDay => "7d",
            Self::FableWeek => "fable-7d",
            Self::GeminiFiveHour => "gemini-5h",
            Self::GeminiWeek => "gemini-7d",
            Self::StepBlock => "step-block",
            Self::StepOne => "step-1",
        }
    }

    pub const fn minutes(self) -> Option<u32> {
        match self {
            Self::FiveHour | Self::GeminiFiveHour => Some(300),
            Self::SevenDay | Self::FableWeek | Self::GeminiWeek => Some(10080),
            Self::StepBlock | Self::StepOne => None,
        }
    }

    pub(crate) fn seconds(self) -> f64 {
        f64::from(self.minutes().unwrap_or_default()) * 60.0
    }
}

pub(crate) const EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

pub(crate) fn effort(raw: &[u8]) -> u8 {
    EFFORTS.iter().position(|name| name.as_bytes() == raw).unwrap_or_default() as u8
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Call {
    pub at: f64,
    pub model: Model,
    pub usd: f64,
    pub unpriced: u64,
    pub counts: [u64; 5],
    pub reasoning: u64,
    pub fast: bool,
    pub long: bool,
    pub effort: u8,
}

pub(crate) fn token_sum(values: impl IntoIterator<Item = u64>) -> u64 {
    values.into_iter().fold(0, u64::saturating_add)
}

impl Call {
    pub fn price(at: f64, model: Model, counts: [u64; 5], fast: bool, long: bool, effort: u8) -> Self {
        let price = model.cost(counts, fast);
        Self { at, model, counts, reasoning: 0, usd: price.unwrap_or_default(), unpriced: if price.is_none() { token_sum(counts) } else { 0 },
            fast, long, effort }
    }

    pub fn identity(self) -> (u64, Model, u64, u64, bool, bool, u8) {
        (self.at.to_bits(), self.model, self.usd.to_bits(), self.unpriced, self.fast, self.long, self.effort)
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Sum { sum: f64, correction: f64 }

impl Sum {
    pub fn add(&mut self, value: f64) {
        let next = self.sum + value;
        self.correction += if self.sum.abs() >= value.abs() { (self.sum - next) + value } else { (value - next) + self.sum };
        self.sum = next;
    }

    pub fn total(self) -> f64 { self.sum + self.correction }
}

pub(crate) fn sum(values: impl IntoIterator<Item = f64>) -> f64 {
    let mut result = Sum::default();
    for value in values {
        result.add(value);
    }
    result.total()
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ModelWorkSummary {
    pub list_usd: f64,
    pub calls: usize,
    pub fast_share: f64,
    pub long_context_share: f64,
    pub effort_shares: BTreeMap<&'static str, f64>,
}

impl Encode for ModelWorkSummary {
    fn encode(&self, out: &mut String) {
        write!(out, r#"{{"list_usd":{},"calls":{},"fast_share":{},"long_context_share":{},"effort_shares":{{"#,
            self.list_usd, self.calls, self.fast_share, self.long_context_share).unwrap();
        for (i, (key, value)) in self.effort_shares.iter().enumerate() {
            if i != 0 { out.push(','); }
            write!(out, r#""{key}":{value}"#).unwrap();
        }
        out.push_str("}}");
    }
}

pub(crate) type Work = BTreeMap<&'static str, ModelWorkSummary>;

pub(crate) fn work_between(
    calls: &[Call], left: f64, right: f64, inclusive: bool, fable_only: bool,
) -> (Work, u64) {
    #[derive(Default)]
    struct Accumulator {
        usd: Sum,
        calls: usize,
        fast: usize,
        long: usize,
        efforts: [usize; EFFORTS.len()],
    }
    let lo = calls.partition_point(|call| if inclusive { call.at < left } else { call.at <= left });
    let hi = calls.partition_point(|call| call.at <= right);
    let mut by_model = BTreeMap::<_, Accumulator>::new();
    let mut unpriced = 0u64;
    for call in calls.get(lo..hi).unwrap_or_default() {
        let name = call.model.name();
        if fable_only && !name.starts_with("claude-fable-") {
            continue;
        }
        unpriced = unpriced.saturating_add(call.unpriced);
        if call.usd <= 0.0 {
            continue;
        }
        let model = by_model.entry(name).or_default();
        model.usd.add(call.usd);
        model.calls += 1;
        model.fast += usize::from(call.fast);
        model.long += usize::from(call.long);
        model.efforts[call.effort as usize] += 1;
    }
    let work = by_model.into_iter().map(|(name, entry)| {
        let n = entry.calls as f64;
        let effort_shares = EFFORTS.iter().copied().zip(entry.efforts).filter(|(_, count)| *count != 0)
            .map(|(name, count)| (name, count as f64 / n)).collect();
        (name, ModelWorkSummary { list_usd: entry.usd.total(), calls: entry.calls,
            fast_share: entry.fast as f64 / n, long_context_share: entry.long as f64 / n, effort_shares })
    }).collect();
    (work, unpriced)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadingSource { AccountPoll, StatusLine, LocalLog, Provider }

impl ReadingSource {
    pub(crate) fn parse(name: &[u8]) -> Self {
        match name {
            b"accountPoll" => Self::AccountPoll,
            b"statusLine" => Self::StatusLine,
            b"localLog" => Self::LocalLog,
            _ => Self::Provider,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::AccountPoll => "accountPoll",
            Self::StatusLine => "statusLine",
            Self::LocalLog => "localLog",
            Self::Provider => "provider",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReadingJournalRecord {
    pub at: f64,
    pub provider: Provider,
    pub kind: WindowKind,
    pub used_percent: f64,
    pub reset: Option<f64>,
    pub source: ReadingSource,
}

impl ReadingJournalRecord {
    pub fn new(provider: Provider, kind: WindowKind, at: f64, pct: f64, reset: Option<f64>, source: ReadingSource) -> Option<Self> {
        wire_id(provider, kind)?;
        let dates = -62_135_596_800.0..253_402_300_800.0;
        if !dates.contains(&at) || reset.is_some_and(|stamp| !dates.contains(&stamp)) || !(0.0..=100.0).contains(&pct) {
            return None;
        }
        Some(Self { at: journal_time(at), provider, kind, used_percent: if pct == 0.0 { 0.0 } else { pct },
            reset: reset.map(journal_time), source })
    }

    pub(crate) fn key(self) -> (Provider, WindowKind, u64, Option<u64>, u64) {
        (self.provider, self.kind, self.at.to_bits(), self.reset.map(f64::to_bits), self.used_percent.to_bits())
    }

    fn encode_with_id(&self, out: &mut String, id: &str, version: u8, unchanged: bool) {
        write!(out, r#"{{"v":{version},"at":"{}","id":"{}","provider":"{}","label":"{}","usedPercent":{},"resetsAt":"#,
            iso(self.at), id, self.provider.name(), self.kind.name(), self.used_percent).unwrap();
        optional_date(out, self.reset);
        write!(out, r#","minutes":{},"scope":null,"source":"{}""#,
            self.kind.minutes().unwrap(), self.source.name()).unwrap();
        if unchanged {
            write!(out, r#","last_seen_at":"{}""#, iso(self.at)).unwrap();
        }
        out.push('}');
    }

    pub(crate) fn encode_wire_v03(&self, out: &mut String, unchanged: bool) {
        self.encode_with_id(out, wire_id(self.provider, self.kind).unwrap(), 2, unchanged);
    }

    pub(crate) fn encode_wire(&self, out: &mut String) {
        self.encode_with_id(out, wire_id(self.provider, self.kind).unwrap(), 1, false);
    }
}

impl Encode for ReadingJournalRecord {
    fn encode(&self, out: &mut String) {
        self.encode_with_id(out, &format!("{}-{}", self.provider.name(), self.kind.name()), 1, false);
    }
}

pub(crate) const BASKETS: &[(&str, Provider, WindowKind)] = &[
    ("Claude-five_hour", Provider::Claude, WindowKind::FiveHour),
    ("Claude-seven_day", Provider::Claude, WindowKind::SevenDay),
    ("Claude-model-fable", Provider::Claude, WindowKind::FableWeek),
    ("Codex-primary", Provider::Codex, WindowKind::SevenDay),
    ("Antigravity-gemini-5h", Provider::Antigravity, WindowKind::GeminiFiveHour),
    ("Antigravity-gemini-7d", Provider::Antigravity, WindowKind::GeminiWeek),
];

pub(crate) fn wire_id(provider: Provider, kind: WindowKind) -> Option<&'static str> {
    BASKETS.iter().find(|entry| (entry.1, entry.2) == (provider, kind)).map(|entry| entry.0)
}

pub(crate) fn basket(id: &[u8]) -> Option<(Provider, WindowKind)> {
    let aliases = [
        ("Claude-5h", Provider::Claude, WindowKind::FiveHour),
        ("Claude-7d", Provider::Claude, WindowKind::SevenDay),
        ("Claude-fable-7d", Provider::Claude, WindowKind::FableWeek),
        ("Codex-secondary", Provider::Codex, WindowKind::SevenDay),
        ("Codex-7d", Provider::Codex, WindowKind::SevenDay),
        ("Antigravity-gemini-weekly", Provider::Antigravity, WindowKind::GeminiWeek),
    ];
    BASKETS.iter().chain(aliases.iter()).find(|entry| entry.0.as_bytes() == id).map(|entry| (entry.1, entry.2))
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowObservation {
    pub provider: Provider,
    pub plan_tier: &'static str,
    pub kind: WindowKind,
    pub at: f64,
    /// Start of the local pairing span. Historical exports omit this timestamp.
    pub start_at: Option<f64>,
    pub reset: Option<f64>,
    pub start_pct: f64,
    pub end_pct: f64,
    pub points_used: f64,
    pub reading_count: usize,
    pub mid_window_reset: bool,
    pub priced_list_usd: f64,
    pub unpriced_tokens: u64,
    pub unexplained_points: f64,
    pub coverage_ok: bool,
    pub source: &'static str,
    pub work_by_model: Work,
}

impl WindowObservation {
    pub(crate) fn with_work(mut self, work: Work, unpriced: u64) -> Self {
        self.priced_list_usd = sum(work.values().map(|model| model.list_usd));
        self.unpriced_tokens = unpriced;
        self.work_by_model = work;
        let unpriced_ok = unpriced == 0 || (self.priced_list_usd > 0.0 && unpriced as f64 * 15e-6 <= 0.05 * self.priced_list_usd);
        self.coverage_ok &= unpriced_ok && self.unexplained_points <= 0.25 * self.points_used + 1e-9;
        self
    }
}

impl Encode for WindowObservation {
    fn encode(&self, out: &mut String) {
        let stamp = iso(self.at);
        write!(out, r#"{{"user_id":"local","provider":"{}","plan_tier":"{}","window_type":"{}","duration_minutes":"#,
            self.provider.name(), self.plan_tier, self.kind.name()).unwrap();
        match self.kind.minutes() {
            Some(minutes) => write!(out, "{minutes}").unwrap(),
            None => out.push_str("null"),
        }
        write!(out, r#","day_utc":"{}","timestamp_utc":"{}","reset_at_utc":"#, &stamp[..10], stamp).unwrap();
        optional_date(out, self.reset);
        write!(out, concat!(r#","start_pct":{},"end_pct":{},"points_used":{},"reading_count":{},"mid_window_reset":{},"#,
            r#""priced_list_usd":{},"unpriced_tokens":{},"unexplained_points":{},"coverage_ok":{},"source":"{}","work_by_model":{{"#),
            self.start_pct, self.end_pct, self.points_used, self.reading_count, self.mid_window_reset,
            self.priced_list_usd, self.unpriced_tokens, self.unexplained_points, self.coverage_ok, self.source).unwrap();
        for (index, (model, work)) in self.work_by_model.iter().enumerate() {
            if index != 0 { out.push(','); }
            write!(out, r#""{model}":"#).unwrap();
            work.encode(out);
        }
        write!(out, r#"}},"client_version":"{}"}}"#, env!("CARGO_PKG_VERSION")).unwrap();
    }
}

fn optional_date(out: &mut String, value: Option<f64>) {
    match value {
        Some(value) => json::string(out, &iso(value)),
        None => out.push_str("null"),
    }
}

#[derive(Default)]
pub struct Plans {
    claude: Option<&'static str>,
    antigravity: Option<&'static str>,
}

impl Plans {
    pub fn set(&mut self, provider: Provider, name: &str) -> Option<()> {
        let plan = provider.plan(name.as_bytes())?;
        match provider {
            Provider::Claude => self.claude = Some(plan),
            Provider::Antigravity => self.antigravity = Some(plan),
            Provider::Codex => return None,
        }
        Some(())
    }

    pub(crate) fn get(&self, provider: Provider, kind: WindowKind) -> &'static str {
        match provider {
            Provider::Claude => self.claude.unwrap_or(if kind == WindowKind::FableWeek { "max" } else { "unknown" }),
            Provider::Antigravity => self.antigravity.unwrap_or("unknown"),
            Provider::Codex => "unknown",
        }
    }
}
