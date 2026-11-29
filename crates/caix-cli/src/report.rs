use crate::{Args, print, text};
use caix_core::contracts::{Provider, WindowKind, WindowObservation};
use caix_core::display::{thousands, utc_minute};
use caix_core::platform::PlatformConfig;
use caix_core::{ScanOptions, ScanResult, scan, time};
use caix_pilot::Result;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

const DAY: f64 = 86_400.0;
const SCOPE: &str = "This is your own history from this device. The Allowance Index uses pooled data.";
const BASIS: &str = "Headline totals use priced work in one meter window type per provider, counting only windows entirely in range.";
const ATTRIBUTED: &str = "Windows without a detected plan are included under this plan.";

fn meter_windows(provider: Provider) -> &'static [WindowKind] {
    use WindowKind::*;
    match provider {
        Provider::Codex => &[SevenDay, FiveHour],
        Provider::Claude => &[SevenDay, FiveHour, FableWeek],
        Provider::Antigravity => &[GeminiWeek, GeminiFiveHour],
    }
}

fn plan_setting(provider: Provider) -> Option<&'static str> {
    match provider {
        Provider::Claude => Some("ALLOWANCE_INDEX_CLAUDE_PLAN"),
        Provider::Antigravity => Some("ALLOWANCE_INDEX_ANTIGRAVITY_PLAN"),
        Provider::Codex => None,
    }
}

fn dollars(usd: f64) -> String {
    format!("${}", thousands(&format!("{usd:.2}")))
}

fn median(values: &[f64]) -> f64 {
    (values[(values.len() - 1) / 2] + values[values.len() / 2]) / 2.0
}

fn fastest(rows: &[&WindowObservation]) -> Option<(f64, f64)> {
    rows.iter().filter_map(|row| {
        let hours = (row.at - row.start_at?) / 3600.0;
        (hours > 0.0 && row.points_used > 0.0).then_some((row.points_used / hours, row.at))
    }).max_by(|(a, _), (b, _)| a.total_cmp(b))
}

fn reset_times(rows: &[&WindowObservation], kind: WindowKind) -> Vec<(String, usize)> {
    let mut times = BTreeMap::new();
    for reset in rows.iter().filter_map(|row| row.reset) {
        let iso = time::iso(reset);
        let hour = &iso[11..13];
        let label = if kind.minutes() == Some(10_080) {
            let day = (reset / DAY).floor() as i64;
            let weekday = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"][(day + 3).rem_euclid(7) as usize];
            format!("{weekday} {hour}:00")
        } else {
            format!("{hour}:00")
        };
        *times.entry(label).or_insert(0) += 1;
    }
    let mut times: Vec<_> = times.into_iter().collect();
    times.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    times.truncate(3);
    times
}

fn top_models(rows: &[&WindowObservation]) -> Vec<(&'static str, f64)> {
    let mut work = BTreeMap::new();
    for row in rows {
        for (&model, value) in &row.work_by_model {
            let model = if model == "ledger-unallocated" { "unattributed work" } else { model };
            *work.entry(model).or_insert(0.0) += value.list_usd;
        }
    }
    let total: f64 = work.values().sum();
    let mut shares: Vec<_> = work.into_iter().filter(|(_, usd)| *usd > 0.0)
        .map(|(model, usd)| (model, usd / total)).collect();
    shares.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    shares.truncate(3);
    shares
}

struct MeterWindow<'a> {
    rows: Vec<&'a WindowObservation>,
    median_points: f64,
}

fn headline(windows: &BTreeMap<WindowKind, MeterWindow<'_>>, provider: Provider, since: f64) -> Option<(WindowKind, f64)> {
    // Use a single series because the same work can appear in a short and a long window.
    meter_windows(provider).iter().find_map(|&kind| {
        let usd: f64 = windows.get(&kind)?.rows.iter()
            .filter(|row| row.start_at.is_some_and(|at| at >= since))
            .map(|row| row.priced_list_usd).sum();
        (usd > 0.0).then_some((kind, usd))
    })
}

fn plan_label(tier: Option<&str>) -> String {
    match tier {
        None => "(plan not detected)".into(),
        Some("max5") => "Max 5× plan".into(),
        Some("max20") => "Max 20× plan".into(),
        Some("prolite") => "Pro Lite plan".into(),
        Some("ai-pro") => "AI Pro plan".into(),
        Some("ai-ultra") => "AI Ultra plan".into(),
        Some(other) => format!("{}{} plan", other[..1].to_ascii_uppercase(), &other[1..]),
    }
}

fn window(out: &mut String, kind: WindowKind, details: &MeterWindow<'_>, json: bool) {
    let rows = &details.rows;
    let points = details.median_points;
    let mut ratios: Vec<_> = rows.iter().filter(|row| row.points_used > 0.0 && row.priced_list_usd > 0.0)
        .map(|row| row.priced_list_usd / row.points_used).collect();
    ratios.sort_by(f64::total_cmp);
    let rate = fastest(rows);
    let resets = reset_times(rows, kind);
    let models = top_models(rows);
    let name = kind.name();
    if json {
        write!(out, r#"{{"window_type":"{name}","windows_seen":{},"median_points_per_window":{points},"list_price_usd_per_point":"#, rows.len()).unwrap();
        if let (Some(min), Some(max)) = (ratios.first(), ratios.last()) {
            write!(out, r#"{{"median":{},"min":{min},"max":{max}}}"#, median(&ratios)).unwrap();
        } else {
            out.push_str("null");
        }
        out.push_str(r#","fastest_window":"#);
        if let Some((rate, at)) = rate {
            write!(out, r#"{{"points_per_hour":{rate},"ended_at_utc":"{}"}}"#, time::iso(at)).unwrap();
        } else {
            out.push_str("null");
        }
        let resets: Vec<_> = resets.iter().map(|(label, count)| format!(r#"{{"hour_utc":"{label}","windows":{count}}}"#)).collect();
        let models: Vec<_> = models.iter().map(|(model, share)| format!(r#"{{"model":"{model}","list_price_share":{share}}}"#)).collect();
        write!(out, r#","typical_reset_hours":[{}],"top_models":[{}]}}"#, resets.join(","), models.join(",")).unwrap();
    } else {
        write!(out, "\n  {name} — {} windows seen, median {points:.2} points/window", thousands(&rows.len().to_string())).unwrap();
        if let (Some(min), Some(max)) = (ratios.first(), ratios.last()) {
            write!(out, "\n    API-list-price work/point: median {} (range {}–{})", dollars(median(&ratios)), dollars(*min), dollars(*max)).unwrap();
        } else {
            out.push_str("\n    API-list-price work/point: unavailable");
        }
        if let Some((rate, at)) = rate {
            write!(out, "\n    Fastest window: {rate:.2} points/hour, ending {}", utc_minute(at)).unwrap();
        } else {
            out.push_str("\n    Fastest window: unavailable");
        }
        let resets: Vec<_> = resets.iter().map(|(time, count)| format!("{time} ({})", thousands(&count.to_string()))).collect();
        let models: Vec<_> = models.iter().map(|(model, share)| format!("{model} ({:.1}%)", share * 100.0)).collect();
        write!(out, "\n    Typical resets (UTC): {}\n    Top models by list-price share: {}",
            if resets.is_empty() { "unavailable".into() } else { resets.join(", ") },
            if models.is_empty() { "unavailable".into() } else { models.join(", ") }).unwrap();
    }
}

pub(crate) fn run(config: &PlatformConfig, args: &mut Args) -> Result<()> {
    let mut options = ScanOptions::default();
    let (mut since, mut json) = (None, false);
    while let Some(flag) = args.next() {
        match flag.to_str() {
            Some("--since") => since = Some(time::date(text(args)?.as_bytes()).ok_or("Expected --since YYYY-MM-DD")?),
            Some("--no-warden") => options.include_warden = false,
            Some("--json") => json = true,
            _ => return Err("Unrecognized report option".into()),
        }
    }
    let period = since.map_or("the last 30 days".into(), |at| format!("the period since {}", utc_minute(at)));
    let since = since.unwrap_or(options.now - 30.0 * DAY);
    if since > options.now {
        return Err("Report start must be in the past".into());
    }
    options.since = Some(since);
    let config = caix_pilot::inbox::enrolled_config(config)?;
    // Warden's device-wide history cannot distinguish separate CAIX installations.
    options.include_warden &= config.data_dir.is_none()
        && config.provider_scope == caix_core::platform::ProviderScope::default();
    for provider in [Provider::Claude, Provider::Antigravity] {
        if config.provider_scope.includes(provider)
            && let Some(plan) = plan_setting(provider).and_then(|name| config.env_text(name))
        {
            options.plans.set(provider, plan).ok_or("Unknown plan tier for this provider")?;
        }
    }

    let result = scan(&config, &options);
    if result.skipped_compressed != 0 {
        eprintln!("caix: {} compressed rollout(s) could not be decoded", result.skipped_compressed);
    }
    print(&render(&config, &result, since, options.now, &period, json))?;
    Ok(())
}

fn render(config: &PlatformConfig, result: &ScanResult, since: f64, now: f64, period: &str, json: bool) -> String {
    let mut groups = Vec::new();
    for provider in [Provider::Codex, Provider::Claude, Provider::Antigravity] {
        let mut by_kind = BTreeMap::<_, Vec<_>>::new();
        let mut plans = BTreeSet::new();
        let meter_windows = meter_windows(provider);
        for row in result.windows.iter().filter(|row| {
            row.provider == provider && meter_windows.contains(&row.kind) && (since..=now).contains(&row.at)
        }) {
            by_kind.entry(row.kind).or_default().push(row);
            if row.plan_tier != "unknown" {
                plans.insert(row.plan_tier);
            }
        }
        if by_kind.is_empty() && !result.readings.iter().any(|row| row.provider == provider)
            && !result.surfaces.iter().any(|surface| surface.detected && surface.provider == provider.name())
        {
            continue;
        }

        // Infer the plan before dropping empty meter series. Fable can identify a Max plan
        // even when its weekly meter barely moved.
        let tier = match plans.len() {
            1 => plans.first().copied(),
            0 => plan_setting(provider).and_then(|name| config.env_text(name))
                .and_then(|value| provider.plan(value.as_bytes())).filter(|&value| value != "unknown"),
            _ => None,
        };
        let has_meter_data = !by_kind.is_empty();
        let windows: BTreeMap<_, _> = by_kind.into_iter().filter_map(|(kind, rows)| {
            let mut points: Vec<_> = rows.iter().map(|row| row.points_used).collect();
            points.sort_by(f64::total_cmp);
            let median_points = median(&points);
            (median_points > 0.0).then_some((kind, MeterWindow { rows, median_points }))
        }).collect();
        let plan_note = if tier.is_none() {
            Some(match plan_setting(provider) {
                Some(variable) => format!("Set {variable} to your subscription plan tier."),
                None => "CAIX reads the plan from Codex usage logs. Check that this installation uses one Codex account.".into(),
            })
        } else if windows.values().any(|window| window.rows.iter().any(|row| row.plan_tier == "unknown")) {
            Some(ATTRIBUTED.into())
        } else {
            None
        };

        let name = provider.name();
        let headline = headline(&windows, provider, since);
        let mut out = String::new();
        if json {
            let tier = tier.unwrap_or("unknown");
            write!(out, r#"{{"provider":"{name}","plan":"{tier}","api_list_price_equivalent_usd":"#).unwrap();
            out.push_str(&headline.map_or("null".into(), |(_, usd)| usd.to_string()));
            out.push_str(r#","headline_window_type":"#);
            out.push_str(&headline.map_or("null".into(), |(kind, _)| format!("\"{}\"", kind.name())));
            if let Some(note) = plan_note {
                write!(out, r#","plan_note":"{note}""#).unwrap();
            }
            out.push_str(r#","windows":["#);
        } else {
            let plan = plan_label(tier);
            if let Some((_, usd)) = headline {
                write!(out, "Your {name} {plan} covered about {} of work at API list prices in {period}.", dollars(usd)).unwrap();
            } else if windows.is_empty() {
                let status = if has_meter_data { "too little meter data to summarize" } else { "no meter data yet" };
                write!(out, "{name} {plan} — {status}.").unwrap();
            } else {
                write!(out, "{name} {plan} — no priced work in a window entirely in range.").unwrap();
            }
            if let Some(note) = plan_note {
                write!(out, "\n  {note}").unwrap();
            }
        }
        for (index, (kind, details)) in windows.into_iter().enumerate() {
            if json && index != 0 { out.push(','); }
            window(&mut out, kind, &details, json);
        }
        if json { out.push_str("]}"); }
        groups.push(out);
    }
    if json {
        format!(r#"{{"schema":"caix-report.v1","scope":"local_history","since_utc":"{}","through_utc":"{}","headline_basis":"{BASIS}","providers":[{}]}}"#,
            time::iso(since), time::iso(now), groups.join(","))
    } else {
        if groups.is_empty() { groups.push("No meter data yet.".into()); }
        format!("{SCOPE}\n{BASIS}\n\n{}", groups.join("\n\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use caix_core::contracts::ModelWorkSummary;
    use caix_core::platform::OsFamily;

    fn row(provider: Provider, plan_tier: &'static str, kind: WindowKind, start: f64, end: f64,
        points: f64, usd: f64,
    ) -> WindowObservation {
        WindowObservation {
            provider, plan_tier, kind, at: end, start_at: Some(start),
            reset: Some(12.0 * 3600.0), start_pct: 0.0, end_pct: points, points_used: points, reading_count: 2,
            mid_window_reset: false, priced_list_usd: usd, unpriced_tokens: 0, unexplained_points: 0.0,
            coverage_ok: true, source: "fixture", work_by_model: BTreeMap::from([("gpt-5.4", ModelWorkSummary {
                list_usd: usd, calls: 1, ..Default::default()
            })]),
        }
    }

    fn render_fixture(windows: Vec<WindowObservation>, since: f64, now: f64, json: bool) -> String {
        let os_family = OsFamily::Linux;
        let config = PlatformConfig::new(os_family, Default::default());
        let result = ScanResult {
            os_family, windows, replay_windows: vec![], readings: vec![], surfaces: vec![],
            elapsed_ms: 0.0, claude_priced_usd: 0.0, claude_calls: 0, antigravity_priced_calls: 0,
            cache_hits: 0, skipped_compressed: 0,
        };
        render(&config, &result, since, now, "the last 30 days", json)
    }

    #[test]
    fn summarizes_the_pairing_span_and_counts_work_once() {
        use WindowKind::*;
        let codex = |kind, start, end, points, usd| row(Provider::Codex, "plus", kind, start, end, points, usd);
        let rows = vec![
            codex(SevenDay, 0.0, 3600.0, 4.0, 8.0),
            codex(SevenDay, 7200.0, 9000.0, 2.0, 6.0),
            codex(FiveHour, 2.0, 3500.0, 4.0, 8.0),
        ];
        for (since, usd) in [(0.0, 14), (1.0, 6)] {
            let out = render_fixture(rows.clone(), since, 9000.0, true);
            for field in [r#""headline_window_type":"7d""#, r#""median_points_per_window":3"#,
                r#""median":2.5,"min":2,"max":3"#, r#""points_per_hour":4"#,
                r#""hour_utc":"Thu 12:00","windows":2"#, r#""model":"gpt-5.4","list_price_share":1"#] {
                assert!(out.contains(field), "{out}");
            }
            assert!(out.contains(&format!(r#""api_list_price_equivalent_usd":{usd}"#)));
        }
    }

    #[test]
    fn shows_meter_windows_and_attributes_unknown_claude_windows_to_max_once() {
        use Provider::*;
        use WindowKind::*;
        let end = time::parse_iso(b"2026-11-24T18:22:26.956000Z").unwrap();
        let start = end - 3600.0;
        let mut week = row(Claude, "unknown", SevenDay, start, end, 1.0, 1250.0);
        week.work_by_model = [("claude-opus-4-6", 885.0), ("ledger-unallocated", 365.0)]
            .into_iter().map(|(model, list_usd)| (model, ModelWorkSummary { list_usd, ..Default::default() })).collect();
        let rows = vec![
            week,
            row(Claude, "unknown", FiveHour, start, end, 2.0, 25.0),
            row(Claude, "max", FableWeek, start, end, 0.0, 0.0),
            row(Claude, "max", FableWeek, start - DAY, end - DAY, 0.0, 0.0),
            row(Claude, "max", FableWeek, start, end, 0.02, 170.03),
            row(Codex, "plus", SevenDay, start, end, 1.0, 8.0),
            row(Codex, "pro", StepOne, start, end, 1.0, 120.0),
            row(Codex, "pro", StepBlock, start, end, 5.0, 120.0),
            row(Antigravity, "ai-pro", GeminiWeek, start, end, 4.0, 80.0),
            row(Antigravity, "ai-pro", GeminiFiveHour, start, end, 2.0, 10.0),
        ];
        let since = start - 7.0 * DAY;
        let text = render_fixture(rows.clone(), since, end, false);
        assert_eq!(text.matches("Your Claude").count(), 1, "{text}");
        for label in ["Your Claude Max plan covered about $1,250.00", ATTRIBUTED,
            "Your Codex Plus plan covered about $8.00", "gemini-5h", "gemini-7d",
            "unattributed work (29.2%)", "Nov 24, 18:22 UTC", "median $1,250.00"] {
            assert!(text.contains(label), "{text}");
        }
        let json = render_fixture(rows, since, end, true);
        assert!(caix_pilot::canonical_json(json.as_bytes()).is_ok());
        assert!(json.contains(r#""provider":"Claude","plan":"max","api_list_price_equivalent_usd":1250"#));
        for out in [&text, &json] {
            for hidden in ["step-1", "step-block", "fable-7d", "ledger-unallocated"] {
                assert!(!out.contains(hidden), "{out}");
            }
        }
        assert!(!text.contains("T18:22:26"));
    }

    #[test]
    fn ambiguous_or_missing_plans_get_one_headline_and_a_hint() {
        use WindowKind::SevenDay;
        for tiers in [["unknown", "unknown"], ["max", "pro"]] {
            let rows = tiers.into_iter().enumerate().map(|(i, tier)| {
                let start = i as f64 * DAY;
                row(Provider::Claude, tier, SevenDay, start, start + 3600.0, 5.0, 750.0)
            }).collect();
            let text = render_fixture(rows, 0.0, 2.0 * DAY, false);
            assert_eq!(text.matches("plan not detected").count(), 1, "{text}");
            assert!(text.contains("Your Claude (plan not detected) covered about $1,500.00"), "{text}");
            assert!(text.contains("Set ALLOWANCE_INDEX_CLAUDE_PLAN"), "{text}");
        }
    }
}
