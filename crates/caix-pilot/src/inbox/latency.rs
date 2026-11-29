//! Whole seconds from an interval's reading timestamp to successful inbox acknowledgement.
use super::*;
use std::fs::OpenOptions;

const DAY: u64 = 86_400;
const PREFIX: &str = "upload-latency-";

pub(super) fn record(root: &Path, bytes: &[u8], at: u64) -> Result<()> {
    let envelope = wire::decode(bytes).map_err(invalid)?.envelope;
    if envelope.kind != Kind::Events {
        return Ok(());
    }
    let mut samples = String::new();
    wire::event_rows(envelope.payload, |row| {
        if let Some((_, fields)) = interval_fields(row) {
            let end = f64::from_be_bytes(fields[40..48].try_into().unwrap());
            if end.is_finite() {
                use std::fmt::Write as _;
                writeln!(samples, "{}", (at as f64 - end).round() as u64).unwrap();
            }
        }
        Ok(())
    })?;
    let mut file = OpenOptions::new().create(true).append(true)
        .open(root.join(format!("{PREFIX}{}", at / DAY)))?;
    file.write_all(samples.as_bytes())?;
    Ok(())
}

pub(super) fn summary(root: &Path, at: u64) -> Option<[u64; 2]> {
    let day = at / DAY;
    let _ = prune(root, |sample_day| sample_day < day.saturating_sub(1));
    let data = fs::read_to_string(root.join(format!("{PREFIX}{}", day.checked_sub(1)?))).ok()?;
    let mut samples: Vec<u64> = data.lines().filter_map(|line| line.parse().ok()).collect();
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    let n = samples.len();
    let low = samples[(n - 1) / 2];
    let median = low + (samples[n / 2] - low) / 2;
    let p95 = samples[(n * 95).div_ceil(100) - 1];
    Some([median, p95])
}

fn prune(root: &Path, remove: impl Fn(u64) -> bool) -> io::Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_name().to_str().and_then(|name| name.strip_prefix(PREFIX))
            .and_then(|day| day.parse().ok()).is_some_and(&remove)
        {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

pub(super) fn clear(root: &Path) -> io::Result<()> {
    prune(root, |_| true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn previous_day_percentiles_and_report_compatibility() {
        let temp = TempDir::new(&std::env::temp_dir(), "caix-latency").unwrap();
        let dir = temp.path();
        fs::write(dir.join(format!("{PREFIX}1")), (1..=20).map(|n| format!("{n}\n")).collect::<String>()).unwrap();
        fs::write(dir.join(format!("{PREFIX}0")), "200\n").unwrap();
        let report = Report { upload_latency_seconds: summary(dir, DAY * 2), ..Report::default() };
        assert_eq!(report.upload_latency_seconds, Some([10, 19]));
        assert_eq!(Report::decode(&report.encode()), Some(report));
        assert_eq!(Report::decode(&Report::default().encode()), Some(Report::default()));
        assert!(!dir.join(format!("{PREFIX}0")).exists());
    }
}
