use crate::contracts::{Call, Plans, Provider, ReadingJournalRecord, ReadingSource, WindowKind, WindowObservation, basket, work_between};
use crate::disk::for_lines;
use crate::json::Value;
use crate::time::timestamp;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

pub(crate) fn read_record(row: Value<'_>, live: bool) -> Option<ReadingJournalRecord> {
    let [version, at, observed, id, provider, pct, reset, minutes, source] = row.fields([
        b"v", b"at", b"observedAt", b"id", b"provider", b"usedPercent", b"resetsAt", b"minutes", b"source"
    ])?;
    if !live && !matches!(version.number(), Some(1.0 | 2.0)) {
        return None;
    }
    let (p, kind) = basket(id.bytes()?)?;
    if provider.bytes()? != p.name().as_bytes() || (!minutes.absent() && minutes.number() != kind.minutes().map(f64::from)) {
        return None;
    }
    ReadingJournalRecord::new(p, kind, timestamp(if live { observed } else { at }, 0.0)?,
        pct.number()?, timestamp(reset, 0.0), ReadingSource::parse(source.bytes().unwrap_or_default()))
}

pub fn read(path: &Path) -> Vec<ReadingJournalRecord> {
    let mut records = Vec::new();
    if let Ok(file) = File::open(path) {
        let _ = for_lines(BufReader::new(file), |raw| {
            records.extend(Value::parse(raw).and_then(|row| read_record(row, false)));
        });
    }
    records
}

/// Read complete records after a byte cursor, leaving a partially flushed line for next time.
pub fn tail(path: &Path, offset: Option<u64>) -> io::Result<(u64, Vec<ReadingJournalRecord>)> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((0, Vec::new())),
        Err(err) => return Err(err),
    };
    let size = file.metadata()?.len();
    let resume = offset.filter(|&offset| offset <= size);
    // A new or reset cursor starts at the recent tail. Tick handles the older journal.
    let start = resume.unwrap_or_else(|| size.saturating_sub(65_536));
    let skip_first = resume.is_none() && start != 0;
    let mut offset = if skip_first { start - 1 } else { start };
    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::new(file.take(size - offset));
    let mut records = Vec::new();
    let mut line = Vec::new();
    if skip_first {
        offset += reader.read_until(b'\n', &mut line)? as u64;
        line.clear();
    }
    while reader.read_until(b'\n', &mut line)? > 0 && line.ends_with(b"\n") {
        offset += line.len() as u64;
        records.extend(Value::parse(&line).and_then(|row| read_record(row, false)));
        line.clear();
    }
    Ok((offset, records))
}

pub fn encode_cursor_row(row: &ReadingJournalRecord, out: &mut String) {
    row.encode_wire(out);
}

pub fn decode_cursor_row(line: &[u8]) -> Option<ReadingJournalRecord> {
    read_record(Value::parse(line)?, false)
}

pub fn append(path: &Path, records: &[ReadingJournalRecord]) -> io::Result<usize> {
    append_records(path, records, false)
}

/// Write v0.3 meter observations, retaining the last observation of a flat
/// run even if there is never a subsequent change. V1 journals remain readable.
pub fn append_v03(path: &Path, records: &[ReadingJournalRecord]) -> io::Result<usize> {
    append_records(path, records, true)
}

fn append_records(path: &Path, records: &[ReadingJournalRecord], v03: bool) -> io::Result<usize> {
    if records.is_empty() {
        return Ok(0);
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.read(true).append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    // File::lock uses flock on Unix and LockFileEx on Windows.
    file.lock()?;
    let size = file.seek(SeekFrom::End(0))?;
    let start = size.saturating_sub(65_536);
    let mut tail = Vec::with_capacity((size - start) as usize);
    if start != 0 {
        file.seek(SeekFrom::Start(start - 1))?;
        (&mut file).take(size - start + 1).read_to_end(&mut tail)?;
    } else {
        file.rewind()?;
        (&mut file).take(size).read_to_end(&mut tail)?;
    }
    let ends_at_boundary = tail.is_empty() || tail.last() == Some(&b'\n');
    let tail_lines = if start == 0 {
        tail.as_slice()
    } else {
        tail.iter().position(|&byte| byte == b'\n').map_or(&[][..], |newline| &tail[newline + 1..])
    };
    let mut latest = BTreeMap::new();
    for raw in tail_lines.rsplit(|&byte| byte == b'\n') {
        if let Some(record) = Value::parse(raw).and_then(|row| read_record(row, false)) {
            let key = (record.provider, record.kind);
            if records.iter().any(|row| (row.provider, row.kind) == key) {
                latest.entry(key).or_insert(record);
                if records.iter().all(|row| latest.contains_key(&(row.provider, row.kind))) {
                    break;
                }
            }
        }
    }

    let mut out = String::new();
    let mut written = 0;
    for record in records {
        let key = (record.provider, record.kind);
        let same = latest.get(&key).filter(|old|
            old.used_percent == record.used_percent && old.reset == record.reset);
        if same.is_some_and(|old| !v03 || old.at == record.at) {
            continue;
        }
        if !ends_at_boundary && out.is_empty() {
            out.push('\n');
        }
        if v03 {
            record.encode_wire_v03(&mut out, same.is_some());
        } else {
            record.encode_wire(&mut out);
        }
        out.push('\n');
        latest.insert(key, *record);
        written += 1;
    }
    if written > 0 {
        file.write_all(out.as_bytes())?;
        file.flush()?;
    }
    file.unlock()?;
    Ok(written)
}

pub(crate) fn dedup(mut rows: Vec<ReadingJournalRecord>) -> Vec<ReadingJournalRecord> {
    rows.sort_by_key(|r| r.source == ReadingSource::AccountPoll);
    let mut positions = HashMap::new();
    let mut out = Vec::new();
    for row in rows {
        let i = *positions.entry(row.key()).or_insert(out.len());
        if i == out.len() {
            out.push(row);
        } else {
            out[i] = row;
        }
    }
    out
}

struct Period {
    first: ReadingJournalRecord,
    last: ReadingJournalRecord,
    high: f64,
    low: f64,
    gained: f64,
    count: usize,
    resets: usize,
    inferred_zero: bool,
}

impl Period {
    fn new(row: ReadingJournalRecord, low: f64, inferred_zero: bool) -> Self {
        Self { first: row, last: row, high: row.used_percent, low, gained: 0.0, count: 1, resets: 0, inferred_zero }
    }

    fn points(&self) -> f64 {
        self.gained + self.high - self.low
    }
}

fn periods(rows: &[ReadingJournalRecord]) -> Vec<Period> {
    let mut groups = BTreeMap::<_, Vec<_>>::new();
    for &row in rows {
        groups.entry((row.provider, row.kind)).or_default().push(row);
    }
    let mut periods = Vec::new();
    for ((_, kind), mut rows) in groups {
        rows.sort_by(|a, b| a.at.total_cmp(&b.at)
            .then_with(|| (a.source != ReadingSource::AccountPoll).cmp(&(b.source != ReadingSource::AccountPoll)))
            .then_with(|| b.used_percent.total_cmp(&a.used_percent)));
        let first = rows[0];
        let mut cur = Period::new(first, first.used_percent, false);
        let mut pending: Option<ReadingJournalRecord> = None;
        for mut row in rows.into_iter().skip(1) {
            if let Some((reset, previous)) = row.reset.zip(cur.last.reset) {
                if reset < previous - 120.0 {
                    continue;
                }
                if reset > previous + 120.0 && !(row.at < previous - 120.0 && row.used_percent >= cur.high - 5.0) {
                    let begin = reset - kind.seconds();
                    let low = if (cur.last.at - 120.0..=row.at).contains(&begin) { 0.0 } else { row.used_percent };
                    periods.push(cur);
                    cur = Period::new(row, low, low == 0.0);
                    pending = None;
                    continue;
                }
            }
            if row.at == cur.last.at {
                continue;
            }
            if row.used_percent < cur.high - 30.0 {
                match pending {
                    None => pending = Some(row),
                    Some(candidate) if row.at - candidate.at >= 600.0 => {
                        cur.gained += cur.high - cur.low;
                        cur.high = row.used_percent;
                        cur.low = row.used_percent.min(candidate.used_percent);
                        cur.resets += 1;
                        cur.last = row;
                        cur.count += 2;
                        pending = None;
                    }
                    Some(_) => (),
                }
                continue;
            }
            pending = None;
            if row.used_percent < cur.high {
                continue;
            }
            cur.high = row.used_percent;
            row.reset = row.reset.or(cur.last.reset);
            cur.last = row;
            cur.count += 1;
        }
        periods.push(cur);
    }
    periods
}

pub(crate) fn windows(
    rows: &[ReadingJournalRecord], claude_calls: &[Call], antigravity_calls: &[Call], cutoff: Option<f64>, plans: &Plans,
) -> Vec<WindowObservation> {
    periods(rows).into_iter().filter_map(|period| {
        let end = period.last.at;
        if cutoff.is_some_and(|cutoff| end < cutoff) {
            return None;
        }
        let (provider, kind, reset) = (period.first.provider, period.first.kind, period.last.reset);
        let start = match reset {
            Some(reset) if period.inferred_zero || period.first.used_percent == 0.0 => {
                (reset - kind.seconds()).max(cutoff.unwrap_or_default())
            }
            _ => period.first.at,
        };
        let (work, unpriced) = match provider {
            Provider::Claude => work_between(claude_calls, start, end, false, kind == WindowKind::FableWeek),
            Provider::Antigravity => work_between(antigravity_calls, start, end, false, false),
            Provider::Codex => (BTreeMap::new(), 0),
        };
        if period.count < 2 && work.is_empty() {
            return None;
        }
        let has_work = !work.is_empty();
        let points = period.points();
        Some(WindowObservation { provider, plan_tier: plans.get(provider, kind), kind, at: end, start_at: Some(start), reset,
            start_pct: period.first.used_percent, end_pct: period.high, points_used: points,
            reading_count: period.count, mid_window_reset: period.resets > 0, priced_list_usd: 0.0,
            unpriced_tokens: 0, unexplained_points: if has_work { 0.0 } else { points }, coverage_ok: has_work,
            source: if period.last.source == ReadingSource::StatusLine { "status-hook" } else { "warden-journal" },
            work_by_model: Default::default() }.with_work(work, unpriced))
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmed_reset_preserves_rises_before_and_after() {
        let first = 1_700_000_000.0;
        let readings: Vec<_> = [(0.0, 20.0), (20.0, 75.0), (440.0, 2.0), (500.0, 80.0),
            (600.0, 9.0), (1199.0, 12.0), (1200.0, 13.0), (1300.0, 20.0)].into_iter().map(|(elapsed, pct)|
            ReadingJournalRecord::new(Provider::Claude, WindowKind::SevenDay, first + elapsed, pct, Some(first + 15_000.0),
                ReadingSource::StatusLine).unwrap()).collect();
        let rows = windows(&readings, &[], &[], None, &Plans::default());
        assert_eq!(rows.len(), 1);
        assert!(rows[0].mid_window_reset);
        assert_eq!(rows[0].reading_count, 6);
        assert_eq!(rows[0].points_used, 71.0);
        assert_eq!(rows[0].unexplained_points, 71.0);
    }
}

#[cfg(test)]
#[test]
fn v03_journal_keeps_flat_work_and_pairs_it_through_last_seen() {
    use crate::increments::{IncrementWork, claude_increments};

    let path = std::env::temp_dir().join(format!("caix-flat-journal-{}", std::process::id()));
    let base = 1_800_000_000.0;
    let readings: Vec<_> = [(0.0, 0.0), (1.0, 0.0), (2.0, 1.0), (3.0, 1.0)]
        .into_iter().map(|(elapsed, pct)| ReadingJournalRecord::new(
            Provider::Claude, WindowKind::FiveHour, base + elapsed, pct,
            Some(base + 18_000.0), ReadingSource::StatusLine).unwrap()).collect();
    append(&path, &readings[..1]).unwrap();
    for row in &readings[1..] { append_v03(&path, &[*row]).unwrap(); }
    let stored = read(&path);
    fs::remove_file(&path).unwrap();
    assert_eq!(stored, readings);
    let work = [0.3, 0.8, 0.4].into_iter().enumerate().map(|(i, usd)|
        IncrementWork::new(base + (i + 1) as f64, "claude-opus-5-5", Some(usd), false, false)
    ).collect::<Vec<_>>();
    let projection = claude_increments("synthetic", &stored, &work, &Plans::default());
    assert_eq!(projection.increments.iter().map(|r| r.delta_reading).collect::<Vec<_>>(), [0, 1, 0]);
    assert_eq!(projection.increments.iter().map(|r| r.work_by_model[0].1).collect::<Vec<_>>(), [0.3, 0.8, 0.4]);
}

#[cfg(test)]
#[test]
fn v03_journal_preserves_the_uniform_phase_mean_including_no_tick_windows() {
    use crate::increments::{IncrementWork, claude_increments};

    let path = std::env::temp_dir().join(format!("caix-uniform-journal-{}", std::process::id()));
    let origin = 1_800_000_000.0;
    let mut samples = Vec::new();
    let mut work = Vec::new();
    for i in 0..100 {
        let start = origin + f64::from(i) * 18_000.0;
        let phase = (f64::from(i) + 0.5) / 100.0;
        for (at, pct) in [(start, phase.floor()), (start + 1.0, (phase + 0.3).floor())] {
            samples.push(ReadingJournalRecord::new(Provider::Claude, WindowKind::FiveHour,
                at, pct, Some(start + 18_000.0), ReadingSource::StatusLine).unwrap());
        }
        work.push(IncrementWork::new(start + 1.0, "claude-opus-5-5", Some(0.3), false, false));
    }
    append_v03(&path, &samples).unwrap();
    let records = read(&path);
    fs::remove_file(&path).unwrap();
    let projected = claude_increments("synthetic", &records, &work, &Plans::default());
    let n = projected.increments.len();
    assert_eq!(n, 100);
    let points: i32 = projected.increments.iter().map(|row| row.delta_reading).sum();
    let dollars: f64 = projected.increments.iter().map(|row| row.work_by_model[0].1).sum();
    assert_eq!(points, 30);
    assert!((f64::from(points) / dollars - 1.0).abs() < 1e-12);
}
