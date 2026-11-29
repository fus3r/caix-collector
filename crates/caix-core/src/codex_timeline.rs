//! Account-level Codex timeline.
//!
//! Every rollout of the account is parsed with `codex::collect_timeline`, which times each call
//! and reading from line timestamps and type tags only, and the files are merged into one timeline.
//! Files are parsed in parallel and merged in input order, so deduplication is deterministic.
//! This path does not use the scan cache, whose rows carry no call starts.
use crate::codex::{self, FileTimeline, TimedMeter, Timing};
use crate::contracts::Provider;
use crate::json::Value;
use crate::{cache, sha256};
use std::collections::HashMap;
use std::fmt::Write as _;
use crate::disk::{LogSizes, log_metadata, select_log, walk};
use crate::platform::PlatformConfig;
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

fn is_rollout(name: &[u8]) -> bool {
    !name.windows(7).any(|part| part == b".local.") && name.starts_with(b"rollout-")
        && (name.ends_with(b".jsonl") || name.ends_with(b".jsonl.zst"))
}

/// Keep discovery bounded to the newest calendar buckets. Tick covers archives and rollouts
/// still receiving writes in older buckets.
pub fn recent_rollouts(config: &PlatformConfig) -> Vec<Rollout> {
    fn visit(dir: &Path, depth: usize, files: &mut Vec<Rollout>) {
        let Ok(entries) = fs::read_dir(dir) else { return; };
        let mut dates = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.as_encoded_bytes();
            if depth < 3 && name.len() == if depth == 0 { 4 } else { 2 }
                && name.iter().all(u8::is_ascii_digit) && entry.file_type().is_ok_and(|kind| kind.is_dir())
            {
                dates.push(entry);
            } else if is_rollout(name) && entry.file_type().is_ok_and(|kind| kind.is_file())
                && let Ok(meta) = log_metadata(&path) && let Ok(modified) = meta.modified()
            {
                files.push((path, meta.len(), modified));
            }
        }
        dates.sort_unstable_by_key(fs::DirEntry::file_name);
        for date in dates.iter().rev().take(2) {
            visit(&date.path(), depth + 1, files);
        }
    }

    let mut files = Vec::new();
    for home in config.codex_dirs() {
        visit(&home.join("sessions"), 0, &mut files);
    }
    files.sort_unstable_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    files.dedup();
    files.truncate(8);
    files
}

/// Rollout files under every Codex home, active and archived, in a stable order. With a cutoff,
/// also consider changed files in the preceding seven days.
pub(crate) fn rollout_files(config: &PlatformConfig, cutoff: Option<f64>, mut sizes: Option<&mut LogSizes>) -> Vec<PathBuf> {
    let mut dirs: Vec<_> = config.codex_dirs().into_iter()
        .flat_map(|dir| [dir.join("archived_sessions"), dir.join("sessions")]).collect();
    dirs.sort_unstable();
    dirs.dedup();
    let mut out = Vec::new();
    for base in dirs {
        walk(&base, &mut |entry| {
            let name = entry.file_name();
            let name = name.as_encoded_bytes();
            if !is_rollout(name) {
                return;
            }
            let path = entry.path();
            if let Some(cutoff) = cutoff
                && let Ok(meta) = log_metadata(&path)
                && !select_log(&path, &meta, cutoff, sizes.as_deref_mut())
            {
                return;
            }
            out.push(path);
        });
    }
    out
}

fn read(path: &Path) -> Option<FileTimeline> {
    if path.as_os_str().as_encoded_bytes().ends_with(b".zst") {
        codex::collect_timeline(crate::compressed::open(path).ok()?).ok()
    } else {
        codex::collect_timeline(BufReader::with_capacity(64 * 1024, File::open(path).ok()?)).ok()
    }
}

pub type Rollout = (PathBuf, u64, SystemTime);

fn rollout_key((path, len, modified): &Rollout) -> u64 {
    let mut key = path.as_os_str().as_encoded_bytes().to_vec();
    key.extend_from_slice(&len.to_be_bytes());
    let nanos = match modified.duration_since(UNIX_EPOCH) {
        Ok(value) => value.as_nanos() as i128,
        Err(err) => -(err.duration().as_nanos() as i128),
    };
    key.extend_from_slice(&nanos.to_be_bytes());
    sha256::digest64(&key)
}

pub fn rollout_stamp(inputs: &[Rollout]) -> String {
    let keys: Vec<_> = inputs.iter().flat_map(|input| rollout_key(input).to_be_bytes()).collect();
    sha256::sha256_hex(&keys)
}

fn read_recent(row: Value<'_>) -> Option<(u64, FileTimeline)> {
    let [key, calls, meters] = row.tuple()?;
    let calls = calls.items().map(|row| {
        let [base, start, input, counts, reasoning] = row.tuple()?;
        let mut call = cache::read_call(base)?;
        let counts: [Value<'_>; 5] = counts.tuple()?;
        for (slot, value) in call.counts.iter_mut().zip(counts) {
            *slot = value.unsigned()?;
        }
        call.reasoning = reasoning.unsigned()?;
        Some((call, Timing { start: cache::read_timestamp(start)?, input_usd: input.number()?,
            fallback: false, inverted: false }))
    }).collect::<Option<_>>()?;
    let meters = meters.items().map(|row| {
        let [base, start, own] = row.tuple()?;
        Some(TimedMeter { meter: cache::read_meter(base)?, start: cache::read_timestamp(start)?,
            own_call: own.boolean()?, fallback: false })
    }).collect::<Option<_>>()?;
    Some((key.unsigned()?, FileTimeline { calls, meters, parse_errors: [0; 2] }))
}

fn write_recent(out: &mut String, key: u64, timeline: &FileTimeline) {
    write!(out, "[{key},[").unwrap();
    for (index, (call, timing)) in timeline.calls.iter().enumerate() {
        if index != 0 { out.push(','); }
        out.push('[');
        cache::write_call(out, *call);
        let [input, output, write, hour, read] = call.counts;
        write!(out, ",{},{},[{input},{output},{write},{hour},{read}],{}]",
            timing.start, timing.input_usd, call.reasoning).unwrap();
    }
    out.push_str("],[");
    for (index, row) in timeline.meters.iter().enumerate() {
        if index != 0 { out.push(','); }
        let meter = row.meter;
        let reset = meter.reset.map_or_else(|| "null".to_owned(), |reset| reset.to_string());
        let plan = Provider::Codex.plans().iter().position(|p| *p == meter.plan).unwrap_or_default();
        write!(out, "[[{},{},{reset},{plan}],{},{}]", meter.at, meter.pct, row.start, row.own_call).unwrap();
    }
    out.push_str("]]\n");
}

/// Parse only rollouts whose size or mtime changed. Unchanged files contribute numeric context
/// from the previous pass, so a reading in one rollout can pair with work in another.
pub(crate) fn recent_timeline(inputs: &[Rollout], cache: &[u8], since: f64) -> (FileTimeline, String, bool) {
    let mut cached: HashMap<_, _> = cache.split(|&byte| byte == b'\n')
        .filter_map(|line| Value::parse(line).and_then(read_recent)).collect();
    let mut rows = Vec::new();
    let mut next = String::new();
    let mut complete = true;
    let mut inputs: Vec<_> = inputs.iter().collect();
    inputs.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    for input in inputs {
        let key = rollout_key(input);
        if let Some(mut parsed) = cached.remove(&key).or_else(|| read(&input.0)) {
            parsed.calls.retain(|(call, _)| call.at >= since);
            parsed.meters.retain(|row| row.meter.at >= since);
            write_recent(&mut next, key, &parsed);
            rows.push(parsed);
        } else {
            complete = false;
        }
    }
    (codex::merge_timeline(rows, Some(since)), next, complete)
}

/// Parse and merge the given rollouts. Returns the timeline and the number of unreadable files
pub(crate) fn from_files(paths: &[PathBuf], cutoff: Option<f64>) -> (FileTimeline, usize) {
    let workers = thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 8)).min(paths.len().max(1));
    let next = AtomicUsize::new(0);
    let slots: Vec<Mutex<Option<FileTimeline>>> = paths.iter().map(|_| Mutex::new(None)).collect();
    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(path) = paths.get(index) else { break };
                let parsed = read(path);
                *slots[index].lock().unwrap() = parsed;
            });
        }
    });
    let mut unreadable = 0;
    let files: Vec<_> = slots.into_iter().filter_map(|slot| {
        let parsed = slot.into_inner().unwrap();
        unreadable += usize::from(parsed.is_none());
        parsed
    }).collect();
    (codex::merge_timeline(files, cutoff), unreadable)
}
