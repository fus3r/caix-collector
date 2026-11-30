#![forbid(unsafe_code)]
//! Passive, local usage collection with byte-projected inputs and numeric cache data.
mod antigravity;
mod cache;
mod claude;
mod codex;
mod codex_timeline;
mod compressed;
pub mod contracts;
pub mod display;
pub mod health;
mod disk;
pub mod increments;
pub mod inbox;
pub mod journal;
pub mod segments;
mod json;
pub mod platform;
pub mod pricing;
pub mod sha256;
pub mod status;
pub mod time;
mod warden;

use crate::contracts::{Plans, Provider, ReadingJournalRecord, WindowObservation, sum};
use crate::json::array;
use crate::platform::{OsFamily, PlatformConfig, SurfaceDiagnostic, surfaces};
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::time::Instant;

pub use cache::CACHE_FILE;

pub struct ScanOptions {
    /// UTC midnight. Transcript work is collected up to seven days earlier for pairing.
    pub since: Option<f64>,
    pub include_warden: bool,
    pub use_cache: bool,
    pub plans: Plans,
    pub now: f64,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self { since: None, include_warden: true, use_cache: true, plans: Plans::default(), now: time::now() }
    }
}

pub struct ScanResult {
    pub os_family: OsFamily,
    pub elapsed_ms: f64,
    pub windows: Vec<WindowObservation>,
    pub replay_windows: Vec<WindowObservation>,
    pub readings: Vec<ReadingJournalRecord>,
    pub surfaces: Vec<SurfaceDiagnostic>,
    pub claude_priced_usd: f64,
    pub claude_calls: usize,
    pub antigravity_priced_calls: usize,
    pub cache_hits: usize,
    pub skipped_compressed: usize,
}

impl ScanResult {
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        write!(out, r#"{{"schema":"caix-scan.v1","backend":"rust-caix","os_family":"{}","elapsed_ms":{},"windows":"#,
            self.os_family, self.elapsed_ms).unwrap();
        array(&mut out, &self.windows);
        out.push_str(r#","replay_windows":"#);
        array(&mut out, &self.replay_windows);
        out.push_str(r#","readings":"#);
        array(&mut out, &self.readings);
        out.push_str(r#","surfaces":"#);
        array(&mut out, &self.surfaces);
        write!(out, r#","claude_priced_usd":{},"claude_calls":{},"antigravity_priced_calls":{}}}"#,
            self.claude_priced_usd, self.claude_calls, self.antigravity_priced_calls).unwrap();
        out
    }
}

const JOURNAL_FILE: &str = "usage-readings.jsonl";

pub fn default_journal(config: &PlatformConfig) -> PathBuf {
    config.native_data_dir().join(JOURNAL_FILE)
}

fn local_readings(config: &PlatformConfig, data: &Path, warden_dir: Option<&Path>) -> Vec<ReadingJournalRecord> {
    let (mut rows, live) = warden_dir.map(warden::readings).unwrap_or_default();
    let native = data.join(JOURNAL_FILE);
    let legacy = config.legacy_data_dir().join(JOURNAL_FILE);
    rows.extend(journal::read(&native));
    if config.data_dir.is_none() && config.provider_scope == platform::ProviderScope::default() && legacy != native {
        rows.extend(journal::read(&legacy));
    }
    rows.extend(live);
    journal::dedup(rows)
}

fn similar(row: &WindowObservation, candidates: &[WindowObservation]) -> bool {
    candidates.iter().any(|other| row.provider == other.provider && row.kind == other.kind &&
        match (row.reset, other.reset) {
            (Some(a), Some(b)) => (a - b).abs() <= 120.0,
            (None, None) => (row.at / 86_400.0).floor() == (other.at / 86_400.0).floor(),
            _ => false,
        })
}

pub fn scan(config: &PlatformConfig, options: &ScanOptions) -> ScanResult {
    let start = Instant::now();
    let data = config.native_data_dir();
    let warden_dir = options.include_warden.then(|| config.warden_support_dir());
    let transcript_cutoff = options.since.map(|since| since - 7.0 * 86_400.0);
    let collected = cache::scan(config, &data, options.use_cache, transcript_cutoff, options.since);
    let antigravity_calls = if config.provider_scope.includes(Provider::Antigravity) {
        antigravity::collect(&config.antigravity_dir(), transcript_cutoff)
    } else {
        Vec::new()
    };
    let mut readings = local_readings(config, &data, warden_dir.as_deref());
    readings.retain(|row| config.provider_scope.includes(row.provider));
    let rises = journal::windows(&readings, &collected.claude, &antigravity_calls, options.since, &options.plans);
    let (ledger, mut replay_windows) = warden_dir.as_deref().map(|dir|
        warden::windows(dir, &collected.claude, options.since, &options.plans, &rises, options.now)).unwrap_or_default();
    let mut windows = codex::windows(&collected.codex, &collected.meters);
    // Keep transcript-priced Antigravity windows from the status-reading journal.
    let ledger: Vec<_> = ledger.into_iter().filter(|row| config.provider_scope.includes(row.provider) && !similar(row, &windows)
        && (row.provider != Provider::Antigravity || !similar(row, &rises))).collect();
    windows.extend(ledger);
    let extra: Vec<_> = rises.into_iter().filter(|row| !similar(row, &windows)).collect();
    windows.extend(extra);
    let chronological = |a: &WindowObservation, b: &WindowObservation| a.at.total_cmp(&b.at);
    windows.sort_by(chronological);
    replay_windows.retain(|row| config.provider_scope.includes(row.provider));
    replay_windows.sort_by(chronological);
    readings.extend(codex::journal(&collected.meters));
    let claude_priced_usd = sum(collected.claude.iter().map(|call| call.usd));
    let antigravity_priced_usd = sum(antigravity_calls.iter().map(|call| call.usd));
    let antigravity_priced_calls = antigravity_calls.iter().filter(|call| call.usd > 0.0).count();
    let surfaces = surfaces(config, options.include_warden, &windows, &readings, claude_priced_usd, antigravity_priced_usd);
    ScanResult { os_family: config.os_family, elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
        windows, replay_windows, readings, surfaces, claude_priced_usd, claude_calls: collected.claude.len(), antigravity_priced_calls,
        cache_hits: collected.cache_hits, skipped_compressed: collected.skipped_compressed }
}

pub struct DoctorResult {
    pub os_family: OsFamily,
    pub surfaces: Vec<SurfaceDiagnostic>,
    pub journal_count: usize,
    pub journal_counts: [(Provider, usize); 3],
}

impl DoctorResult {
    pub fn to_json(&self) -> String {
        let mut out = format!(r#"{{"schema":"caix-doctor.v1","os_family":"{}","journal_count":{},"journal_counts":{{"#,
            self.os_family, self.journal_count);
        for (i, (provider, count)) in self.journal_counts.iter().enumerate() {
            if i != 0 { out.push(','); }
            write!(out, r#""{}":{}"#, provider.name(), count).unwrap();
        }
        out.push_str(r#"},"surfaces":"#);
        array(&mut out, &self.surfaces);
        out.push('}');
        out
    }
}

pub fn doctor(config: &PlatformConfig, include_warden: bool) -> DoctorResult {
    let warden = include_warden.then(|| config.warden_support_dir());
    let readings = local_readings(config, &config.native_data_dir(), warden.as_deref());
    let calls = antigravity::collect(&config.antigravity_dir(), None);
    let windows = journal::windows(&readings, &[], &calls, None, &Plans::default());
    let surfaces = surfaces(config, include_warden, &windows, &readings, 0.0, sum(calls.iter().map(|call| call.usd)));
    let journal_counts = [Provider::Claude, Provider::Codex, Provider::Antigravity].map(|provider| {
        (provider, readings.iter().filter(|row| row.provider == provider).count())
    });
    DoctorResult { os_family: config.os_family, surfaces, journal_count: readings.len(), journal_counts }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::Value;

    #[test]
    fn empty_outputs_have_valid_contracts() {
        let root = std::env::temp_dir().join(format!("caix-empty-{}", std::process::id()));
        let config = PlatformConfig::new(OsFamily::Linux, root);
        let opt = ScanOptions { include_warden: false, use_cache: false, ..Default::default() };
        let result = scan(&config, &opt);
        assert!(result.windows.is_empty());
        for output in [result.to_json(), doctor(&config, false).to_json()] {
            let [surfaces] = Value::parse(output.as_bytes()).unwrap().fields([b"surfaces"]).unwrap();
            assert_eq!(surfaces.items().count(), 6);
        }
    }
}

pub use codex_timeline::{Rollout, recent_rollouts, rollout_stamp};
