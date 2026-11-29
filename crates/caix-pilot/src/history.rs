//! Immutable batches of numeric projections, partitioned by UTC day.
use crate::files::{atomic_write, private_dir};
use caix_core::contracts::ReadingJournalRecord;
use caix_core::health::LocalCall;
use caix_core::pricing::PRICE_TABLE;
use caix_core::sha256::{digest64, sha256_hex};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
#[cfg(unix)]
use std::fs::File;
use std::io;
use std::path::Path;

fn valid(row: &str) -> bool {
    let fields: Vec<&str> = row.split(',').collect();
    let integer = |field: &str| field.parse::<u64>().is_ok();
    let number = |field: &str| field.parse::<f64>().is_ok_and(f64::is_finite);
    match fields.as_slice() {
        ["1", end, start, provider, model, input, output, write, hour, read, reasoning, effort, error] => {
            number(end) && number(start)
                && [provider, model, input, output, write, hour, read, reasoning, effort, error]
                    .into_iter().all(|field| integer(field))
        }
        ["2", at, provider, kind, pct, has_reset, reset, source] => {
            number(at) && number(pct) && number(reset)
                && [provider, kind, has_reset, source].into_iter().all(|field| integer(field))
        }
        _ => false,
    }
}

pub(crate) fn append(root: &Path, calls: &[LocalCall], readings: &[ReadingJournalRecord]) -> io::Result<()> {
    let mut days = BTreeMap::<i64, Vec<String>>::new();
    for call in calls {
        // Hash the allowlisted model name for a stable number across price table revisions.
        let model = if call.model == "unknown" {
            0
        } else if PRICE_TABLE.iter().any(|(name, _)| *name == call.model) {
            digest64(call.model.as_bytes())
        } else {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid local model code"));
        };
        let [input, output, write, hour, read] = call.counts;
        days.entry(day(call.end)).or_default().push(format!(
            "1,{},{},{},{model},{input},{output},{write},{hour},{read},{},{},{}",
            call.end, call.start, call.provider as u8, call.reasoning, call.effort, call.error
        ));
    }
    for row in readings {
        days.entry(day(row.at)).or_default().push(format!(
            "2,{},{},{},{},{},{},{}", row.at, row.provider as u8, row.kind as u8, row.used_percent,
            u8::from(row.reset.is_some()), row.reset.unwrap_or_default(), row.source as u8
        ));
    }
    let wrote = !days.is_empty();
    for (day, rows) in days {
        append_day(&root.join(day.to_string()), rows)?;
    }
    if wrote {
        sync_directory(root)?;
        if let Some(parent) = root.parent() {
            sync_directory(parent)?;
        }
    }
    Ok(())
}

/// Find a predecessor for a newly active meter after an idle gap. Use the
/// existing numeric history to avoid repeatedly scanning dormant source logs.
pub(crate) fn pairing_cutoff(root: &Path, readings: &[ReadingJournalRecord], since: u64, last: u64,
    enrolled_at: u64) -> io::Result<u64>
{
    let key = |row: &ReadingJournalRecord| (row.provider as u8, row.kind as u8);
    let mut wanted: HashSet<_> = readings.iter().filter(|row| row.at >= last as f64).map(key).collect();
    for row in readings.iter().filter(|row| row.at < last as f64) {
        wanted.remove(&key(row));
    }
    let earliest = since.saturating_sub(7 * 86_400).max(enrolled_at);
    let mut cutoff = since;
    for utc_day in (day(earliest as f64)..=day(since as f64)).rev() {
        if wanted.is_empty() || earliest == since {
            break;
        }
        let batches = match fs::read_dir(root.join(utc_day.to_string())) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        let mut found = HashMap::<(u8, u8), u64>::new();
        for entry in batches {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "csv") {
                continue;
            }
            for line in fs::read_to_string(path)?.lines() {
                let mut columns = line.split(',');
                if columns.next() != Some("2") {
                    continue;
                }
                let (Some(at), Some(provider), Some(window)) = (columns.next(), columns.next(), columns.next()) else {
                    continue;
                };
                if let (Ok(at), Ok(provider), Ok(window)) = (at.parse::<f64>(), provider.parse(), window.parse())
                    && at >= earliest as f64 && at < since as f64 && wanted.contains(&(provider, window))
                {
                    let newest = found.entry((provider, window)).or_default();
                    *newest = (*newest).max(at.floor() as u64);
                }
            }
        }
        for (key, at) in found {
            cutoff = cutoff.min(at);
            wanted.remove(&key);
        }
    }
    Ok(cutoff)
}

fn sync_directory(_path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(_path)?.sync_all()?;
    Ok(())
}

fn day(at: f64) -> i64 {
    (at / 86_400.0).floor() as i64
}

#[derive(Default)]
struct DayIndex {
    covered: BTreeSet<String>,
    counts: BTreeMap<String, usize>,
}

impl DayIndex {
    fn read(path: &Path) -> Option<Self> {
        let data = fs::read_to_string(path).ok()?;
        let (covered, counts) = data.split_once("\n\n")?;
        let covered = covered.lines().map(str::to_owned).collect();
        let counts = counts.lines().map(|line| {
            let (hash, count) = line.split_once(' ')?;
            Some((hash.to_owned(), count.parse().ok()?))
        }).collect::<Option<_>>()?;
        Some(Self { covered, counts })
    }

    fn write(&self, path: &Path) -> io::Result<()> {
        let mut data = String::new();
        for name in &self.covered {
            writeln!(data, "{name}").unwrap();
        }
        data.push('\n');
        for (hash, count) in &self.counts {
            writeln!(data, "{hash} {count}").unwrap();
        }
        atomic_write(path, data.as_bytes(), true)
    }
}

fn append_day(dir: &Path, rows: Vec<String>) -> io::Result<()> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid numeric history row");
    if !rows.iter().all(|row| valid(row)) {
        return Err(invalid());
    }
    private_dir(dir)?;
    let index_path = dir.with_extension("index");
    let batches = fs::read_dir(dir)?.map(|entry| {
        Ok(entry?.file_name().into_string().ok().filter(|name| name.ends_with(".csv")))
    }).collect::<io::Result<Vec<_>>>()?.into_iter().flatten().collect::<BTreeSet<_>>();
    let mut index = DayIndex::read(&index_path).filter(|index| index.covered.is_subset(&batches)).unwrap_or_default();
    let mut dirty = index.covered != batches;
    for file in batches.difference(&index.covered) {
        for row in fs::read_to_string(dir.join(file))?.lines() {
            if !valid(row) {
                return Err(invalid());
            }
            *index.counts.entry(sha256_hex(row.as_bytes())).or_default() += 1;
        }
    }
    index.covered = batches;
    // Preserve multiplicity for identical observations in the same sample.
    let mut batch = String::new();
    let mut ordered = rows;
    ordered.sort_unstable();
    let mut identity = String::new();
    for group in ordered.chunk_by(|a, b| a == b) {
        let row = &group[0];
        let hash = sha256_hex(row.as_bytes());
        let previous = index.counts.get(&hash).copied().unwrap_or_default();
        if group.len() > previous {
            index.counts.insert(hash, group.len());
            writeln!(identity, "{previous},{}", group.len()).unwrap();
            for _ in previous..group.len() {
                batch.push_str(row);
                batch.push('\n');
            }
        }
    }
    if !batch.is_empty() {
        identity.push_str(&batch);
        let name = format!("{}.csv", sha256_hex(identity.as_bytes()));
        atomic_write(&dir.join(&name), batch.as_bytes(), false)?;
        index.covered.insert(name);
        dirty = true;
    }
    // A crash before the index is replaced leaves the batch to be indexed next time.
    sync_directory(dir)?;
    if dirty {
        index.write(&index_path)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::TempDir;

    #[test]
    fn append_only_and_rejects_text() {
        let tmp = TempDir::new(&std::env::temp_dir(), "caix-history").unwrap();
        let day = tmp.path().join("0");
        let dir = day.as_path();
        let first = "1,1700000000,1699999999,1,456,3,5,0,0,1,0,2,0".to_owned();
        let second = "2,1700000000,1,0,25.5,1,1700000010,1".to_owned();
        append_day(dir, vec![first.clone()]).unwrap();
        let original = fs::read_dir(dir).unwrap().next().unwrap().unwrap().path();
        let before = fs::read(dir.with_extension("index")).unwrap();
        append_day(dir, vec![first.clone(), second.clone()]).unwrap();
        // Simulate the batch surviving an interruption before the index update.
        fs::write(dir.with_extension("index"), before).unwrap();
        append_day(dir, vec![first.clone(), second]).unwrap();
        assert_eq!(fs::read_to_string(original).unwrap(), format!("{first}\n"));
        assert!(append_day(dir, vec![format!("{first},planted prompt")]).is_err());
        assert!(append_day(dir, vec![first.replacen(",456,", ",planted-model,", 1)]).is_err());
        assert_eq!(fs::read_dir(dir).unwrap().count(), 2);
    }
}
