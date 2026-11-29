use caix_core::contracts::{ModelWorkSummary, Provider, WindowKind, WindowObservation};

pub fn window(at: f64) -> WindowObservation {
    WindowObservation {
        provider: Provider::Claude,
        plan_tier: "max",
        kind: WindowKind::FiveHour,
        at,
        start_at: None,
        reset: Some(at + 12.0 * 3600.0 + 47.0 * 60.0 + 59.0),
        start_pct: 0.1,
        end_pct: 20.1,
        points_used: 20.0,
        reading_count: 5,
        mid_window_reset: false,
        priced_list_usd: 1.0,
        unpriced_tokens: 0,
        unexplained_points: 0.0,
        coverage_ok: true,
        source: "fixture",
        work_by_model: [("claude-opus-5-5", ModelWorkSummary {
            list_usd: 1.0,
            calls: 8,
            fast_share: 1e-5,
            long_context_share: 0.0,
            effort_shares: [("high", 0.1)].into(),
        })].into(),
    }
}
