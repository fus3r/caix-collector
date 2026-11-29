use super::{Identity, Kind, Result, envelope, enrolled_config, event_payloads, latency, plans, root};
use caix_core::display::{thousands, utc_minute};
use caix_core::health::{self, Report};
use caix_core::inbox::{self as wire, Event, hex};
use caix_core::platform::PlatformConfig;
use caix_core::time;
use std::fmt::Write;

const DAY: u64 = 86_400;
const NEVER_SENT: &str = "Never sent in CAIX messages: prompts, conversations, code, file contents, paths, project and machine names, provider credentials, account IDs, emails, raw session IDs, per-call rows, and the private signing key.";
const RETENTION: &str = "The EU inbox keeps pending copies until the owner pulls them and monitoring copies for 90 days. Pulled records stay in the owner’s inbox until withdrawal or manual deletion. The owner can read exact interval times.";
const OWNER_PAGE: &str = "The private owner page shows live activity totals across all installations and a combined live feed without installation IDs. For each installation, it shows health and failing checks, client version, last UTC day seen, daily totals, whether the collector checked in during the last 30 minutes, and when it last checked in.";
const CHECKIN: &str = "The collector checks in every 15 minutes while it runs, even without AI tool use. A check-in carries only the client version, timestamp, installation public key and signature, with no usage data or health details.";
const LEAVE: &str = "Run caix leave to stop sharing and delete your inbox records. The next successful owner pull removes its local copies. Published aggregates stay.";

pub struct Preview {
    key: [u8; 32],
    now: u64,
    days: [(usize, usize); 7],
    interval: Option<Vec<u8>>,
    health: Vec<u8>,
}

pub fn preview(config: &PlatformConfig) -> Result<Preview> {
    preview_at(config, wire::now())
}

fn preview_at(config: &PlatformConfig, now: u64) -> Result<Preview> {
    let root = root(config);
    let config = enrolled_config(config)?;
    let plans = plans(&config)?;
    let key = Identity::open(&crate::key_dir(&config))?.key;
    let first_day = (now / DAY).saturating_sub(6);
    let (_, events) = health::collect(&config, (first_day * DAY) as f64, now as f64, &plans, true);
    let mut by_day: [Vec<_>; 7] = Default::default();
    for event in events {
        let day = event.t_end as u64 / DAY;
        if event.t_end <= now as f64 && let Some(rows) = day.checked_sub(first_day).and_then(|i| by_day.get_mut(i as usize)) {
            rows.push(event);
        }
    }
    let mut days = [(0, 0); 7];
    let mut interval = None;
    for (rows, (messages, intervals)) in by_day.into_iter().zip(&mut days) {
        event_payloads(&key, rows, None, |batch| {
            *messages += 1;
            let mut first = None;
            wire::event_rows(batch, |row| {
                *intervals += 1;
                first.get_or_insert(row.len() + 2);
                Ok(())
            })?;
            // Show a valid single-record batch so the sample stays short.
            if let Some(end) = first {
                interval = Some(batch[..end].to_vec());
            }
            Ok(())
        })?;
    }
    let (mut report, _) = health::collect(&config, now.saturating_sub(DAY) as f64, now as f64, &plans, false);
    report.upload_latency_seconds = latency::summary(&root, now);
    Ok(Preview { key, now, days, interval, health: report.encode() })
}

fn work(event: &Event, summary: bool) -> String {
    event.work_by_model.iter().map(|work| {
        if summary {
            format!("{} ${} (fast {}, long context {})",
                work.model, thousands(&work.usd.to_string()), work.fast, work.long)
        } else {
            format!(r#"{{"model":"{}","list_usd":{},"fast":{},"long_context":{}}}"#, work.model, work.usd, work.fast, work.long)
        }
    }).collect::<Vec<_>>().join(if summary { ", " } else { ",\n                   " })
}

impl Preview {
    pub fn render(&self, summary: bool) -> Result<String> {
        let mut out = String::from("Sharing preview for this device. Joining starts collection from enrollment.\n");
        out.push_str("Past 7 UTC dates | interval messages (records) | health messages\n");
        for (i, (messages, records)) in self.days.iter().enumerate() {
            let day = (self.now / DAY).saturating_sub(6) + i as u64;
            let date = time::iso((day * DAY) as f64);
            writeln!(out, "{} | {} ({}) | 1", &date[..10], thousands(&messages.to_string()), thousands(&records.to_string()))?;
        }
        out.push_str("A record is one small numeric interval between meter readings.\n");
        out.push_str("Estimates group intervals by end date and assume one health report per daily run. Live batching varies.\n");

        if let Some(payload) = &self.interval {
            let event = wire::decode_event(&payload[2..]).ok_or("invalid preview interval")?;
            writeln!(out, "\nExample interval (one record):")?;
            if summary {
                writeln!(out, "  {} {} {} | {} → {} | {} points | silent rise: {}",
                    event.provider.name(), event.plan, event.window.name(), utc_minute(event.start), utc_minute(event.end), event.points, event.silent)?;
                writeln!(out, "  Model work at API list prices: [{}]", work(&event, true))?;
                writeln!(out, "  Window key: {}", hex(&event.window_key))?;
            } else {
                writeln!(out, concat!(
                    "{{\n  \"provider\": \"{}\",\n  \"plan\": \"{}\",\n  \"window\": \"{}\",\n  \"window_key\": \"{}\",\n",
                    "  \"start_unix_seconds\": {},\n  \"end_unix_seconds\": {},\n  \"points\": {},\n  \"silent_rise\": {},\n",
                    "  \"work_by_model\": [{}]\n}}"
                ), event.provider.name(), event.plan, event.window.name(), hex(&event.window_key),
                    event.start, event.end, event.points, event.silent, work(&event, false))?;
            }
            self.metadata(&mut out, Kind::Events, payload, summary)?;
        } else {
            out.push_str("\nNo meter interval is available to show.\n");
        }
        if !summary || self.interval.is_none() {
            let report = Report::decode(&self.health).ok_or("invalid preview health report")?;
            out.push_str("\nExample health report:\n");
            if summary {
                let faults: u64 = report.faults.iter().sum();
                writeln!(out, "  {} calls, {} readings, {} recorded faults",
                    thousands(&report.calls.to_string()), thousands(&report.readings.to_string()), thousands(&faults.to_string()))?;
                let counters = health::CHECKS.iter().zip(report.faults).map(|(name, count)| format!("{name}={count}")).collect::<Vec<_>>();
                writeln!(out, "  {}", counters.join(", "))?;
            } else {
                let mut fields = health::CHECKS.iter().zip(report.faults).map(|(name, count)| format!("  \"{name}\": {count}")).collect::<Vec<_>>();
                fields.extend([format!("  \"readings\": {}", report.readings), format!("  \"calls\": {}", report.calls)]);
                if self.health.len() > (health::CHECKS.len() + 2) * 8 {
                    fields.push(format!("  \"provider_mask\": {}", report.providers.bits()));
                }
                if let Some([median, p95]) = report.upload_latency_seconds {
                    fields.extend([format!("  \"upload_latency_median_seconds\": {median}"), format!("  \"upload_latency_p95_seconds\": {p95}")]);
                }
                writeln!(out, "{{\n{}\n}}", fields.join(",\n"))?;
            }
            self.metadata(&mut out, Kind::Health, &self.health, summary)?;
        }
        writeln!(out, "\n{NEVER_SENT}\n{RETENTION}\n{OWNER_PAGE}\n{CHECKIN}\n{LEAVE}")?;
        out.push_str("Joining registers your invite and public key. HTTPS infrastructure can see your connection address.\n");
        Ok(out)
    }

    fn metadata(&self, out: &mut String, kind: Kind, payload: &[u8], summary: bool) -> Result<()> {
        let row = envelope(self.key, kind, payload, self.now)?;
        let [major, minor, patch] = row.client_version;
        let sent_at = if summary { utc_minute(row.sent_at as f64) }
            else { format!("{} ({})", row.sent_at, time::iso(row.sent_at as f64)) };
        writeln!(out, "  Envelope: CAIX schema 1, client {major}.{minor}.{patch}, kind {}, {} payload bytes, sent_at {sent_at}",
            kind as u8, row.payload.len())?;
        writeln!(out, "  Installation public key: {} | methods SHA-256: {}", hex(&row.key), hex(&row.methods))?;
        if !summary {
            writeln!(out, "  Plaintext payload bytes (hex): {}", hex(payload))?;
            out.push_str("  The Ed25519 signature is added on send.\n");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::TempDir;
    use crate::inbox::{Queue, verified};
    use caix_core::contracts::{Provider, ReadingJournalRecord, ReadingSource, WindowKind};
    use caix_core::platform::OsFamily;

    #[test]
    fn summary_groups_counts_and_prices_and_explains_records() {
        let end = time::parse_iso(b"2026-11-24T18:22:26.956000Z").unwrap();
        let key = [1; 32];
        let event = wire::event(&caix_core::increments::Increment {
            cell: "Claude/max/7d".into(), account: "synthetic".into(), window_id: "synthetic".into(),
            t_start: end - 120.0, t_end: end, delta_reading: 1, silent: false,
            work_by_model: vec![("claude-opus-4-6".into(), 1234.56)],
        }, &key).unwrap();
        let mut days = [(0, 0); 7];
        days[6] = (1_003, 19_818);
        let interval = [(event.len() as u16).to_be_bytes().as_slice(), &event].concat();
        let preview = Preview { key, now: end as u64 + 1, days, interval: Some(interval), health: Report::default().encode() };
        let summary = preview.render(true).unwrap();
        for label in ["2026-11-24 | 1,003 (19,818) | 1", "A record is one small numeric interval",
            "Nov 24, 18:20 UTC → Nov 24, 18:22 UTC", "sent_at Nov 24, 18:22 UTC",
            "claude-opus-4-6 $1,234.56", NEVER_SENT, RETENTION, OWNER_PAGE, CHECKIN, LEAVE] {
            assert!(summary.contains(label), "{summary}");
        }
        let full = preview.render(false).unwrap();
        assert!(full.contains(&format!("\"end_unix_seconds\": {end}")));
        assert!(full.contains(r#""list_usd":1234.56"#));
    }

    #[test]
    fn examples_match_the_uploaders_payload_bytes() {
        let temp = TempDir::new(&std::env::temp_dir(), "caix-preview").unwrap();
        let config = PlatformConfig::new(OsFamily::Linux, temp.path().to_owned());
        let now = 1_800_101_500;
        let rows = [120, 60].map(|ago| ReadingJournalRecord::new(Provider::Claude, WindowKind::FiveHour,
            (now - ago) as f64, ((180 - ago) / 6) as f64, Some((now + 7200) as f64), ReadingSource::StatusLine).unwrap());
        caix_core::journal::append_v03(&caix_core::default_journal(&config), &rows).unwrap();
        let preview = preview_at(&config, now).unwrap();
        let identity = Identity::open(&crate::key_dir(&config)).unwrap();
        let queue = Queue::open(&root(&config)).unwrap();
        let (report, events) = health::collect(&config, (now - DAY) as f64, now as f64, &plans(&config).unwrap(), true);
        assert_eq!(events.len(), 1);
        queue.events(&identity, events, now).unwrap();
        queue.add(&identity, Kind::Health, &report.encode(), now).unwrap();
        let mut seen = 0;
        queue.drain(|| now, |bytes| {
            let signed = verified(bytes)?;
            let expected = match signed.envelope.kind {
                Kind::Events => preview.interval.as_deref().unwrap(),
                Kind::Health => &preview.health,
                _ => unreachable!(),
            };
            assert_eq!(expected, signed.envelope.payload);
            assert_eq!(envelope(preview.key, signed.envelope.kind, expected, now)?.canonical().unwrap(), signed.canonical);
            seen += 1;
            Ok(())
        }).unwrap();
        assert_eq!(seen, 2);
        let full = preview.render(false).unwrap();
        assert!(full.contains("Example health report"));
        assert!(full.contains(&hex(preview.interval.as_deref().unwrap())));
        let summary = preview.render(true).unwrap();
        assert!(summary.lines().count() <= 25);
        assert!(summary.contains("Example interval"));
        assert!(summary.contains("caix leave"));
        for notice in [OWNER_PAGE, CHECKIN] {
            assert!(full.contains(notice));
            assert!(summary.contains(notice));
        }
    }
}
