//! Monotone meter segments. A usage meter is cumulative within one reset period, so it cannot fall before its
//! reset. A status line is drawn from the last response its session received, and an idle Claude Code session
//! redraws it from time to time, so it can report an older, lower value after other sessions have moved the meter.
//! Such a reading is stale. Pairing an interval from it would count the climb back to the current value as usage.
use crate::contracts::ReadingJournalRecord;
use std::collections::HashSet;

/// Resets that differ by at most this many seconds name the same period, as in the interval projection.
pub const RESET_TOLERANCE: f64 = 120.0;

/// Both readings carry a reset, the resets agree, and the later reading comes before that reset: one reset period
/// of one meter. Without both resets the period is unknown, and nothing is dropped.
pub fn same_period(earlier: &ReadingJournalRecord, later: &ReadingJournalRecord) -> bool {
    earlier.provider == later.provider && earlier.kind == later.kind
        && earlier.reset.zip(later.reset).is_some_and(|(a, b)| (a - b).abs() <= RESET_TOLERANCE && later.at < a)
}

/// The later reading is below the earlier one within one reset period.
pub fn falls(earlier: &ReadingJournalRecord, later: &ReadingJournalRecord) -> bool {
    same_period(earlier, later) && later.used_percent < earlier.used_percent
}

fn time_order(rows: &mut [ReadingJournalRecord]) {
    // At one instant the higher reading is current, so it comes first and the lower one falls below it.
    rows.sort_by(|a, b| a.provider.cmp(&b.provider).then(a.kind.cmp(&b.kind)).then(a.at.total_cmp(&b.at))
        .then(b.used_percent.total_cmp(&a.used_percent)));
}

/// The readings a monotone segment can pair, in time order per provider and window kind: each reading below the
/// last kept one in the same reset period is dropped. A meter that really falls before its reset therefore stays
/// at its last kept level until it rises past it or the reset passes, and the health check reports the fall.
/// A reading without a reset is kept, since its period is unknown, and is not compared against.
pub fn current(rows: &[ReadingJournalRecord]) -> Vec<ReadingJournalRecord> {
    let mut rows = rows.to_vec();
    time_order(&mut rows);
    let mut kept: Vec<ReadingJournalRecord> = Vec::with_capacity(rows.len());
    // The last kept reading with a reset, of the meter being walked.
    let mut anchor: Option<ReadingJournalRecord> = None;
    for row in rows {
        let previous = anchor.filter(|anchor| anchor.provider == row.provider && anchor.kind == row.kind);
        if previous.is_some_and(|previous| falls(&previous, &row)) {
            continue;
        }
        if row.reset.is_some() || previous.is_none() {
            anchor = Some(row).filter(|row| row.reset.is_some());
        }
        kept.push(row);
    }
    kept
}

const SUSTAINED_SECONDS: f64 = 600.0;

fn value(row: &ReadingJournalRecord) -> i64 {
    (row.used_percent * 100.0).round() as i64
}

/// Count meter decreases that a stale status line cannot explain. Within one provider, window kind and reset
/// period, a reading more than one point below the last kept reading opens a decrease, and the next kept reading
/// closes it. A decrease counts once, when one of its readings shows a value the meter never held while observed
/// (another account on the same reset, or a fall to new ground), or when its readings continue for ten minutes.
/// Observation starts at the period's first kept reading: below it the meter's values are unknown, so a stale
/// reading from before installation does not count. A stale reading repeats a value the meter held earlier, so a
/// lone one never counts, nor does a gap before the next reading. Readings without a reset are left out.
/// `context` holds earlier readings that only set the state; decreases are counted in `rows`.
pub fn decreases(rows: &[ReadingJournalRecord], context: &[ReadingJournalRecord]) -> u64 {
    let mut all: Vec<(ReadingJournalRecord, bool)> = context.iter().map(|row| (*row, false))
        .chain(rows.iter().map(|row| (*row, true))).filter(|(row, _)| row.reset.is_some()).collect();
    all.sort_by(|(a, _), (b, _)| a.provider.cmp(&b.provider).then(a.kind.cmp(&b.kind)).then(a.at.total_cmp(&b.at))
        .then(b.used_percent.total_cmp(&a.used_percent)));
    let mut count = 0;
    let mut last: Option<ReadingJournalRecord> = None;
    let mut seen = HashSet::new();
    // The period's first kept reading, where observation of its values starts.
    let mut floor = 0.0;
    // When the open decrease started, and whether it has been counted.
    let mut open: Option<(f64, bool)> = None;
    for (row, counted_here) in all {
        let previous = last.filter(|last| last.provider == row.provider && last.kind == row.kind);
        match previous {
            Some(previous) if same_period(&previous, &row) => {
                if row.used_percent >= previous.used_percent {
                    last = Some(row);
                    seen.insert(value(&row));
                    open = None;
                } else if row.used_percent < previous.used_percent - 1.0 {
                    let (start, counted) = open.get_or_insert((row.at, false));
                    let unheld = row.used_percent >= floor && !seen.contains(&value(&row));
                    if !*counted && (unheld || row.at - *start >= SUSTAINED_SECONDS) {
                        *counted = true;
                        count += u64::from(counted_here);
                    }
                }
            }
            _ => {
                last = Some(row);
                seen.clear();
                seen.insert(value(&row));
                floor = row.used_percent;
                open = None;
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::{Provider, ReadingSource, WindowKind};

    fn row(at: f64, pct: f64, reset: Option<f64>) -> ReadingJournalRecord {
        ReadingJournalRecord::new(Provider::Claude, WindowKind::SevenDay, at, pct, reset, ReadingSource::StatusLine).unwrap()
    }

    fn levels(rows: &[ReadingJournalRecord]) -> Vec<(f64, f64)> {
        current(rows).iter().map(|row| (row.at, row.used_percent)).collect()
    }

    #[test]
    fn a_stale_reading_is_never_kept() {
        // An idle session redraws an older 40% between two current 65% readings.
        let reset = Some(10_000.0);
        let rows = [row(1.0, 65.0, reset), row(2.0, 40.0, reset), row(3.0, 40.0, reset), row(4.0, 65.0, reset), row(5.0, 66.0, reset)];
        assert_eq!(levels(&rows), [(1.0, 65.0), (4.0, 65.0), (5.0, 66.0)]);
        // Order of arrival does not matter, and at one instant the higher reading is the current one.
        let mut shuffled = rows.to_vec();
        shuffled.reverse();
        shuffled.push(row(4.0, 40.0, reset));
        assert_eq!(levels(&shuffled), [(1.0, 65.0), (4.0, 65.0), (5.0, 66.0)]);
    }

    #[test]
    fn a_new_reset_period_starts_a_new_segment() {
        let rows = [row(1.0, 80.0, Some(100.0)), row(150.0, 2.0, Some(18_100.0)), row(160.0, 1.0, Some(18_100.0))];
        assert_eq!(levels(&rows), [(1.0, 80.0), (150.0, 2.0)]);
        // A reading after its period's reset is a new period even with the same reset field.
        assert_eq!(levels(&[row(1.0, 80.0, Some(100.0)), row(101.0, 3.0, Some(100.0))]).len(), 2);
        // Resets that disagree by more than the tolerance are different periods.
        assert_eq!(levels(&[row(1.0, 80.0, Some(10_000.0)), row(2.0, 3.0, Some(10_200.0))]).len(), 2);
        assert_eq!(levels(&[row(1.0, 80.0, Some(10_000.0)), row(2.0, 3.0, Some(10_100.0))]).len(), 1);
    }

    #[test]
    fn without_a_reset_the_period_is_unknown_and_nothing_is_dropped() {
        assert_eq!(levels(&[row(1.0, 80.0, None), row(2.0, 3.0, None)]).len(), 2);
        assert_eq!(levels(&[row(1.0, 80.0, Some(10_000.0)), row(2.0, 3.0, None)]).len(), 2);
        // A reading without a reset is not what later readings are compared against.
        let reset = Some(10_000.0);
        let rows = [row(0.0, 40.0, reset), row(1.0, 66.0, reset), row(2.0, 50.0, None), row(3.0, 40.0, reset), row(4.0, 66.0, reset)];
        assert_eq!(levels(&rows), [(0.0, 40.0), (1.0, 66.0), (2.0, 50.0), (4.0, 66.0)]);
        assert_eq!(decreases(&rows[2..], &rows[..2]), 0);
    }

    #[test]
    fn a_real_fall_holds_the_meter_until_it_passes_its_level() {
        let reset = Some(100_000.0);
        let rows = [row(0.0, 60.0, reset), row(10.0, 30.0, reset), row(2000.0, 45.0, reset), row(3000.0, 61.0, reset)];
        assert_eq!(levels(&rows), [(0.0, 60.0), (3000.0, 61.0)]);
    }

    #[test]
    fn meters_are_kept_apart() {
        let reset = Some(10_000.0);
        let five = ReadingJournalRecord::new(Provider::Claude, WindowKind::FiveHour, 2.0, 3.0, reset, ReadingSource::StatusLine).unwrap();
        let other = ReadingJournalRecord::new(Provider::Antigravity, WindowKind::GeminiWeek, 3.0, 1.0, reset, ReadingSource::StatusLine).unwrap();
        assert_eq!(current(&[row(1.0, 70.0, reset), five, other]).len(), 3);
    }

    #[test]
    fn replayed_values_and_gaps_are_not_decreases() {
        let reset = Some(100_000.0);
        // 65% is current; an idle session redraws the earlier 64% and 40%, then nothing is read for most of an hour.
        let history = [row(0.0, 40.0, reset), row(100.0, 64.0, reset), row(200.0, 65.0, reset)];
        let later = [row(531.0, 40.0, reset), row(532.0, 64.0, reset), row(3470.0, 65.0, reset)];
        assert_eq!(decreases(&later, &history), 0);
        // The same reading counts once the replay continues for ten minutes with nothing current in between.
        assert_eq!(decreases(&[row(531.0, 40.0, reset), row(1131.0, 40.0, reset), row(1200.0, 65.0, reset)], &history), 1);
        // One point is within the meter's rounding.
        assert_eq!(decreases(&[row(300.0, 64.0, reset), row(5000.0, 64.0, reset)], &[row(200.0, 65.0, reset)]), 0);
    }

    #[test]
    fn values_the_meter_never_held_are_decreases() {
        let reset = Some(100_000.0);
        // Another account on the same reset, alternating with this one, in a period observed from its start.
        let rows = [row(0.0, 0.0, reset), row(1.0, 40.0, reset), row(2.0, 10.0, reset), row(603.0, 41.0, reset),
            row(604.0, 11.0, reset), row(1205.0, 42.0, reset)];
        assert_eq!(decreases(&rows, &[]), 2);
        // A fall to new ground counts once, however long it lasts.
        let fall = [row(0.0, 5.0, reset), row(1.0, 20.0, reset), row(2.0, 12.0, reset), row(602.0, 13.0, reset), row(5000.0, 14.0, reset)];
        assert_eq!(decreases(&fall, &[]), 1);
    }

    #[test]
    fn values_below_the_first_observation_are_unknown() {
        let reset = Some(100_000.0);
        // Installed mid-period with several sessions open: a current 20% and a stale 14% in the same second.
        assert_eq!(decreases(&[row(1.0, 20.0, reset), row(1.0, 14.0, reset), row(9.0, 20.0, reset)], &[]), 0);
        // A drop below the first observation still counts once it lasts ten minutes.
        assert_eq!(decreases(&[row(1.0, 20.0, reset), row(2.0, 14.0, reset), row(602.0, 14.0, reset)], &[]), 1);
    }

    #[test]
    fn only_decreases_in_the_counted_rows_are_reported() {
        let reset = Some(100_000.0);
        let earlier = [row(0.0, 0.0, reset), row(1.0, 40.0, reset), row(2.0, 10.0, reset)];
        // The decrease was counted with the earlier rows; it is still open but is not counted again.
        assert_eq!(decreases(&[row(700.0, 10.0, reset)], &earlier), 0);
        assert_eq!(decreases(&[row(700.0, 10.0, reset)], &earlier[..2]), 1);
    }
}
