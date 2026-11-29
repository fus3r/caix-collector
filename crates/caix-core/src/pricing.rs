//! Frozen public API list-price numeraire, 2026-11-26.
pub const CODEX_CREDITS_PER_DOLLAR: f64 = 25.0;

#[derive(Clone, Copy, Debug)]
pub struct ModelPrice {
    pub input: f64,
    pub output: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
    pub cache_read: f64,
}

impl ModelPrice {
    const fn claude(input: f64, output: f64, cache_read: Option<f64>) -> Self {
        Self { input, output, cache_write_5m: input * 1.25, cache_write_1h: input * 2.0,
            cache_read: match cache_read { Some(read) => read, None => input / 10.0 } }
    }

    const fn standard(input: f64, cache_read: f64, output: f64) -> Self {
        Self { input, output, cache_write_5m: input, cache_write_1h: input, cache_read }
    }

    pub fn cost_usd(self, [input, output, short, hour, read]: [u64; 5]) -> f64 {
        (input as f64 * self.input + output as f64 * self.output + short as f64 * self.cache_write_5m
            + hour as f64 * self.cache_write_1h + read as f64 * self.cache_read) / 1_000_000.0
    }

    fn doubled(self) -> Self {
        Self { input: self.input * 2.0, output: self.output * 2.0, cache_write_5m: self.cache_write_5m * 2.0,
            cache_write_1h: self.cache_write_1h * 2.0, cache_read: self.cache_read * 2.0 }
    }
}

pub const PRICE_TABLE: &[(&str, ModelPrice)] = &[
    ("claude-fable-5-2", ModelPrice::claude(8.0, 40.0, Some(0.20))),
    ("claude-mythos-5-2", ModelPrice::claude(8.0, 40.0, Some(0.20))),
    ("claude-fable-5-1", ModelPrice::claude(10.0, 50.0, Some(0.25))),
    ("claude-mythos-5-1", ModelPrice::claude(10.0, 50.0, Some(0.25))),
    ("claude-fable-5", ModelPrice::claude(10.0, 50.0, None)),
    ("claude-mythos-5", ModelPrice::claude(10.0, 50.0, None)),
    ("claude-opus-5-5", ModelPrice::claude(4.0, 20.0, Some(0.20))),
    ("claude-opus-5", ModelPrice::claude(5.0, 25.0, None)),
    ("claude-opus-4-8", ModelPrice::claude(5.0, 25.0, None)),
    ("claude-opus-4-7", ModelPrice::claude(5.0, 25.0, None)),
    ("claude-opus-4-6", ModelPrice::claude(5.0, 25.0, None)),
    ("claude-opus-4-5", ModelPrice::claude(5.0, 25.0, None)),
    ("claude-opus-4-1", ModelPrice::claude(15.0, 75.0, None)),
    ("claude-opus-4", ModelPrice::claude(15.0, 75.0, None)),
    ("claude-3-opus", ModelPrice::claude(15.0, 75.0, None)),
    ("claude-sonnet-5-5", ModelPrice::claude(2.0, 10.0, Some(0.10))),
    ("claude-sonnet-5", ModelPrice::claude(2.0, 10.0, None)),
    ("claude-sonnet-4-6", ModelPrice::claude(3.0, 15.0, None)),
    ("claude-sonnet-4-5", ModelPrice::claude(3.0, 15.0, None)),
    ("claude-sonnet-4", ModelPrice::claude(3.0, 15.0, None)),
    ("claude-3-7-sonnet", ModelPrice::claude(3.0, 15.0, None)),
    ("claude-3-5-sonnet", ModelPrice::claude(3.0, 15.0, None)),
    ("claude-haiku-5-5", ModelPrice::claude(0.10, 0.50, Some(0.01))),
    ("claude-haiku-4-5", ModelPrice::claude(1.0, 5.0, None)),
    ("claude-3-5-haiku", ModelPrice::claude(0.80, 4.0, None)),
    ("claude-3-haiku", ModelPrice::claude(0.25, 1.25, None)),
    ("gpt-6.2-astra", ModelPrice::standard(8.0, 0.40, 40.0)),
    ("gpt-6.2-sol", ModelPrice::standard(2.0, 0.10, 10.0)),
    ("gpt-6.1-sol", ModelPrice::standard(2.0, 0.10, 10.0)),
    ("gpt-6.1-terra", ModelPrice::standard(1.0, 0.05, 5.0)),
    ("gpt-6-astra", ModelPrice::standard(10.0, 1.00, 50.0)),
    ("gpt-6-sol", ModelPrice::standard(2.0, 0.20, 10.0)),
    ("gpt-6-luna", ModelPrice::standard(0.10, 0.01, 0.50)),
    ("gpt-5.6-sol", ModelPrice::standard(4.0, 0.40, 20.0)),
    ("codex-auto-review", ModelPrice::standard(0.0, 0.0, 0.0)),
    ("gemini-4-carbon", ModelPrice::standard(2.0, 0.20, 10.0)),
    ("gemini-4-neon", ModelPrice::standard(3.0, 0.30, 15.0)),
    ("gemini-4-hydrogen", ModelPrice::standard(0.50, 0.05, 2.50)),
];

/// Frozen v0.2 priors used only by the legacy estimator and collector.
pub const PRIOR_MODEL_MULTIPLIERS: &[(&str, f64)] = &[
    ("claude-fable-5-2", 2.91),
    ("claude-opus-5-5", 1.00),
    ("claude-sonnet-5-5", 1.00),
    ("claude-haiku-5-5", 1.00),
    ("gpt-6.2-sol", 1.00),
    ("gpt-6.2-astra", 1.00),
    ("gpt-6.1-sol", 1.00),
    ("gpt-6-astra", 0.76),
    ("codex-auto-review", 0.00),
];

/// v0.3 convention for a priced model's relative log rate.
pub const LOG_MULTIPLIER_PRIOR_V03: (f64, f64) = (0.0, 1.0);
pub const UNMETERED_MODEL_V03: &str = "codex-auto-review";

pub fn parse_model_variant(mut raw: &[u8]) -> (&[u8], bool, bool) {
    raw = raw.trim_ascii();
    let (mut fast, mut long) = (false, false);
    while raw.ends_with(b"]") {
        let Some(index) = raw.iter().rposition(|&byte| byte == b'[') else { break; };
        let tag = raw[index + 1..raw.len() - 1].trim_ascii();
        fast |= tag.eq_ignore_ascii_case(b"fast");
        long |= [b"1m".as_slice(), b"long", b"272k+"].iter().any(|s| tag.eq_ignore_ascii_case(s));
        raw = &raw[..index];
    }
    (raw, fast, long)
}

/// Only priced, allowlisted names can leave the pricing boundary.
pub fn canonical_model_family(raw: &[u8]) -> &'static str {
    Model::of(raw).name()
}

/// Published prices flagged as promotional in the methods paper outline.
/// The frozen numerical price card stays the numeraire for both versions.
pub const PROMOTIONAL_MODELS_V03: &[&str] = &["gpt-5.6-sol"];

pub fn is_promotional_price_v03(raw: &[u8]) -> bool {
    PROMOTIONAL_MODELS_V03.contains(&canonical_model_family(raw))
}

#[test]
fn v03_promotional_flag_preserves_the_frozen_prices() {
    assert!(is_promotional_price_v03(b"gpt-5.6-sol[fast]"));
    assert!(!is_promotional_price_v03(b"gpt-6.2-sol"));
    assert_eq!(lookup_price(b"gpt-5.6-sol", false).unwrap().input, 4.0);
}

pub fn lookup_price(raw: &[u8], fast_override: bool) -> Option<ModelPrice> {
    let (model, fast, _) = Model::variant(raw);
    let price = model.price()?;
    Some(if fast || fast_override { price.doubled() } else { price })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) struct Model(pub u8);

impl Model {
    pub fn of(raw: &[u8]) -> Self {
        Self::variant(raw).0
    }

    pub fn variant(raw: &[u8]) -> (Self, bool, bool) {
        let (base, fast, long) = parse_model_variant(raw);
        let known = PRICE_TABLE.iter().position(|(name, _)| {
            let name = name.as_bytes();
            let Some(stem) = base.get(..name.len()) else { return false; };
            if !stem.eq_ignore_ascii_case(name) {
                return false;
            }
            let suffix = &base[name.len()..];
            suffix.is_empty() || suffix.eq_ignore_ascii_case(b"-latest")
                || (suffix.len() == 9 && suffix[0] == b'-' && suffix[1..].iter().all(u8::is_ascii_digit))
        });
        (Self(known.map_or(0, |index| index as u8 + 1)), fast, long)
    }

    pub fn name(self) -> &'static str {
        PRICE_TABLE.get(self.0.wrapping_sub(1) as usize).map_or("unknown", |entry| entry.0)
    }

    fn price(self) -> Option<ModelPrice> {
        PRICE_TABLE.get(self.0.wrapping_sub(1) as usize).map(|entry| entry.1)
    }

    pub fn cost(self, counts: [u64; 5], fast: bool) -> Option<f64> {
        let price = self.price()?;
        let base = if fast { price.doubled() } else { price }.cost_usd(counts);
        Some(base * long_prompt_factor(self.name(), counts))
    }
}

/// Long-prompt price tiers: (model, prompt-token threshold, factor on every rate).
/// Claude Haiku 5.5 costs 0.50 / 0.625 / 1.00 / 0.05 / 2.50 per MTok above 100K prompt
/// tokens, five times its short-prompt card (Claude pricing).
/// The prompt is uncached input plus cache writes plus cache reads of one call.
pub const LONG_PROMPT_TIERS: &[(&str, u64, f64)] = &[("claude-haiku-5-5", 100_000, 5.0)];

/// Prompt tokens at or below this threshold stay in the short-context category.
pub fn long_prompt_threshold(model: &str) -> u64 {
    LONG_PROMPT_TIERS.iter().find(|(name, _, _)| *name == model).map_or(200_000, |tier| tier.1)
}

fn long_prompt_factor(model: &str, [input, _, short, hour, read]: [u64; 5]) -> f64 {
    let prompt = input.saturating_add(short).saturating_add(hour).saturating_add(read);
    LONG_PROMPT_TIERS.iter().find(|(name, threshold, _)| *name == model && prompt > *threshold).map_or(1.0, |tier| tier.2)
}

pub(crate) fn multiplier(model: &str) -> f64 {
    PRIOR_MODEL_MULTIPLIERS.iter().find(|(name, _)| *name == model).map_or(1.0, |entry| entry.1)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prices_and_variants_match_frozen_card() {
        assert_eq!(canonical_model_family(b"CLAUDE-OPUS-5-5-20260921[1m][FAST]"), "claude-opus-5-5");
        assert_eq!(parse_model_variant(b"gpt-6.2-sol[272k+]"), (&b"gpt-6.2-sol"[..], false, true));
        assert_eq!(lookup_price(b"gpt-6.2-sol-fast", false).map(|p| p.input), None);
        assert_eq!(lookup_price(b"gpt-6.2-sol[fast]", true).unwrap().input, 4.0);
        assert_eq!(lookup_price(b"codex-auto-review", true).unwrap().cost_usd([1; 5]), 0.0);
        assert_eq!(lookup_price(b"claude-fable-5-2", false).unwrap().cache_read, 0.20);
        assert_eq!(multiplier("gpt-6-astra"), 0.76);
    }

    #[test]
    fn haiku_long_prompt_tier() {
        let haiku = Model::of(b"claude-haiku-5-5");
        // 100,000 prompt tokens stay on the short card; one more token moves the whole call to the long card.
        let short = haiku.cost([0, 1_000_000, 0, 0, 100_000], false).unwrap();
        assert!((short - (0.50 + 0.001)).abs() < 1e-12);
        let long = haiku.cost([1, 1_000_000, 0, 0, 100_000], false).unwrap();
        assert!((long - 5.0 * (0.50 + 0.001 + 0.1e-6)).abs() < 1e-12);
        // Other models never use the tier.
        let opus = Model::of(b"claude-opus-5-5");
        assert_eq!(opus.cost([200_000, 0, 0, 0, 0], false).unwrap(), 0.8);
    }
}
