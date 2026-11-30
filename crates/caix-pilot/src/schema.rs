use crate::crypto;
use crate::json::{self, Object, Value};
use crate::{CLIENT_VERSION, METHODS_VERSION, PRICE_BOOK_DATE, Result, SCHEMA_VERSION, SCHEMA_VERSION_V03, invalid, methods_sha256};
use caix_core::contracts::{ModelWorkSummary, Provider, WindowKind, WindowObservation};
use caix_core::pricing::PRICE_TABLE;
use caix_core::sha256::sha256_hex;
use caix_core::time;
use std::collections::BTreeMap;

const ENVELOPE: &[&str] = &[
    "schema_version", "methods_version", "methods_sha256", "price_book_date", "install_id",
    "public_key_b64", "exported_day_utc", "client_version", "windows", "signature_b64",
];
const WINDOW: &[&str] = &[
    "provider", "plan_tier", "window_type", "duration_minutes", "day_utc", "reset_hour_utc",
    "start_pct", "end_pct", "points_used", "reading_count", "mid_window_reset", "unexplained_share",
    "coverage_ok", "work_by_model",
];
const MODEL_WORK: &[&str] = &["list_usd", "calls", "fast_share", "long_context_share", "effort_shares"];
const EFFORTS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"];
const METHODS_V01: &str = "caix-methods-v0.1.0";
const METHODS_V02: &str = "caix-methods-v0.2.0";

// SHA-256 of historical METHODS.md bytes, with their signed methods version
// and the client versions that bundled them.
const HISTORICAL_METHODS: &[(&str, &str, &[&str])] = &[
    // Release policy
    ("1ea1e489f7ff4af75723f891790b03af75b6ea53597cfe1d86a383da31d40c50", METHODS_V02, &["0.3.4", "0.3.6", "0.3.7", "0.3.8", "0.3.9", "0.3.10"]),
    // v0.3 harness fixes
    ("423594abe74b3ea8b3f4207f621921f76bc71d26f15e0344dddc217bfb1606a5", METHODS_V02,
        &["0.2.0", "0.3.0", "0.3.1", "0.3.2", "0.3.3", "0.3.4", "0.3.5", "0.3.6"]),
    // The same file with CRLF line endings, embedded in the shipped Windows binaries for 0.3.0–0.3.6.
    ("285c7c2fa3f4dd32948574fa17e620be1726c23cdce9614e57fd605a2d97afde", METHODS_V02,
        &["0.3.0", "0.3.1", "0.3.2", "0.3.3", "0.3.4", "0.3.5", "0.3.6"]),
    // v0.3 drafts
    ("fb27b9cd097731e2d28fd1e0b4be09214dff73ea49bde70d155f021ab9dfdfb8", METHODS_V02, &["0.2.0"]),
    ("d01366d4d2f3432533ebbdae6b80ce8d0bb0f1d3b4edd1efd69daa803d68913c", METHODS_V02, &["0.2.0"]),
    // Frozen v0.2 methods
    ("5d68825db5d76e29ec072a87e4b7bb01ca375504596a9af8542cad3258c983cc", METHODS_V02, &["0.1.0", "0.2.0"]),
    // Original Python export
    ("e10dd7e63c7c3adf5caa382b705feab670b0230ef520da317af9a8124a46d2b6", METHODS_V01, &["0.1.0"]),
];

#[derive(Debug)]
pub struct UnsupportedMethodsDigest;

impl std::fmt::Display for UnsupportedMethodsDigest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Unknown export methodology hash")
    }
}

impl std::error::Error for UnsupportedMethodsDigest {}

#[derive(Clone, Debug, PartialEq)]
pub struct SignedExport {
    pub schema_version: String,
    pub methods_version: String,
    pub methods_sha256: String,
    pub price_book_date: String,
    pub install_id: String,
    pub public_key_b64: String,
    pub exported_day_utc: String,
    pub client_version: String,
    pub windows: Vec<ExportWindow>,
    pub signature_b64: String,
    pub correction: bool,
}

impl SignedExport {
    pub fn uses_older_methods(&self) -> bool {
        self.methods_sha256 != methods_sha256()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExportWindow {
    pub provider: Provider,
    pub plan_tier: &'static str,
    pub window_type: WindowKind,
    pub duration_minutes: Option<u32>,
    pub day_utc: String,
    pub reset_hour_utc: Option<String>,
    pub start_pct: f64,
    pub end_pct: f64,
    pub points_used: f64,
    pub reading_count: usize,
    pub mid_window_reset: bool,
    pub unexplained_share: f64,
    pub coverage_ok: bool,
    pub window_key: Option<String>,
    pub work_by_model: BTreeMap<&'static str, ModelWorkSummary>,
}

impl ExportWindow {
    pub fn observation(&self) -> WindowObservation {
        WindowObservation {
            provider: self.provider,
            plan_tier: self.plan_tier,
            kind: self.window_type,
            at: time::date(self.day_utc.as_bytes()).unwrap(),
            start_at: None,
            reset: self.reset_hour_utc.as_ref().and_then(|reset| time::parse_iso(reset.as_bytes())),
            start_pct: self.start_pct,
            end_pct: self.end_pct,
            points_used: self.points_used,
            reading_count: self.reading_count,
            mid_window_reset: self.mid_window_reset,
            priced_list_usd: compensated_sum(self.work_by_model.values().map(|work| work.list_usd)),
            unpriced_tokens: 0,
            unexplained_points: self.points_used * self.unexplained_share,
            coverage_ok: self.coverage_ok,
            source: "pilot-export",
            work_by_model: self.work_by_model.clone(),
        }
    }
}

fn compensated_sum(values: impl IntoIterator<Item = f64>) -> f64 {
    let (mut sum, mut correction) = (0.0, 0.0);
    for value in values {
        let next = sum + value;
        correction += if sum >= value { (sum - next) + value } else { (value - next) + sum };
        sum = next;
    }
    sum + correction
}

fn strict<'a>(value: &'a Value, fields: &[&str]) -> Result<&'a Object> {
    value.object().filter(|obj| obj.len() == fields.len() && fields.iter().all(|name| obj.contains_key(*name)))
        .ok_or_else(|| invalid("Export has missing or unknown fields"))
}

fn text(value: &Value) -> Result<&str> {
    value.text().ok_or_else(|| invalid("Export field must be a string"))
}

fn numeric(value: &Value, lo: f64, hi: f64) -> Result<f64> {
    value.finite_number().filter(|number| (lo..=hi).contains(number))
        .ok_or_else(|| invalid("Export has an invalid numeric value"))
}

fn integer(value: &Value, lo: usize, hi: usize) -> Result<usize> {
    value.unsigned_integer().filter(|count| (lo..=hi).contains(count))
        .ok_or_else(|| invalid("Export has an invalid integer value"))
}

fn boolean(value: &Value) -> Result<bool> {
    match value {
        Value::Bool(flag) => Ok(*flag),
        _ => Err(invalid("Invalid export window flag")),
    }
}

fn valid_date(value: &Value, hour: bool) -> Result<&str> {
    let value = text(value)?;
    let raw = value.as_bytes();
    let valid = if hour {
        raw.len() == 20 && raw[10] == b'T' && &raw[13..] == b":00:00Z" && time::parse_iso(raw).is_some()
    } else {
        time::date(raw).is_some()
    };
    if !valid {
        return Err(invalid("Export date is not correctly coarsened"));
    }
    Ok(value)
}

fn supported_window(provider: Provider, kind: WindowKind) -> bool {
    use WindowKind::*;
    match provider {
        Provider::Claude => matches!(kind, FiveHour | SevenDay | FableWeek),
        Provider::Codex => matches!(kind, SevenDay | StepBlock),
        Provider::Antigravity => matches!(kind, GeminiFiveHour | GeminiWeek),
    }
}

fn decode_work(value: &Value, provider: Provider) -> Result<BTreeMap<&'static str, ModelWorkSummary>> {
    let work = value.object().ok_or_else(|| invalid("Unknown model in export"))?;
    work.iter().map(|(name, summary)| {
        let name = if name == "ledger-unallocated" {
            "ledger-unallocated"
        } else {
            let model = PRICE_TABLE.iter().find(|(id, _)| id == name)
                .map(|(id, _)| *id).ok_or_else(|| invalid("Unknown model in export"))?;
            let belongs = match provider {
                Provider::Claude => model.starts_with("claude-"),
                Provider::Codex => model.starts_with("gpt-") || model.starts_with("codex-"),
                Provider::Antigravity => model.starts_with("gemini-"),
            };
            if !belongs {
                return Err(invalid("Model does not belong to the recorded provider"));
            }
            model
        };
        let summary = strict(summary, MODEL_WORK)?;
        let efforts = summary["effort_shares"].object().ok_or_else(|| invalid("Unknown reasoning effort"))?;
        let effort_shares = efforts.iter().map(|(tag, share)| {
            let effort = EFFORTS.iter().copied().find(|name| name == tag)
                .ok_or_else(|| invalid("Unknown reasoning effort"))?;
            Ok((effort, numeric(share, 0.0, 1.0)?))
        }).collect::<Result<BTreeMap<_, _>>>()?;
        if compensated_sum(effort_shares.values().copied()) > 1.000_000_001 {
            return Err(invalid("Effort shares exceed one"));
        }
        Ok((name, ModelWorkSummary {
            list_usd: numeric(&summary["list_usd"], 0.0, 10_000_000.0)?,
            calls: integer(&summary["calls"], 0, 100_000_000)?,
            fast_share: numeric(&summary["fast_share"], 0.0, 1.0)?,
            long_context_share: numeric(&summary["long_context_share"], 0.0, 1.0)?,
            effort_shares,
        }))
    }).collect()
}

fn decode_window(value: &Value, v03: bool) -> Result<ExportWindow> {
    let mut fields = WINDOW.to_vec();
    if v03 { fields.push("window_key"); }
    let row = strict(value, &fields)?;
    let window_key = row.get("window_key").map(|value| {
        let key = text(value)?;
        if key.len() != 64 || !key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(invalid("Invalid window key"));
        }
        Ok(key.to_owned())
    }).transpose()?;
    let provider_text = text(&row["provider"])?;
    let kind_text = text(&row["window_type"])?;
    let unknown = || invalid("Unknown provider, plan, or export window type");
    let provider = Provider::parse(provider_text).filter(|provider| provider.name() == provider_text).ok_or_else(unknown)?;
    let plan = provider.plan(text(&row["plan_tier"])?.as_bytes()).ok_or_else(unknown)?;
    let kind = WindowKind::parse(kind_text).filter(|kind| kind.name() == kind_text && supported_window(provider, *kind))
        .ok_or_else(unknown)?;
    let duration = match &row["duration_minutes"] {
        Value::Null if kind.minutes().is_none() => None,
        value if value.unsigned_integer().is_some() && value.unsigned_integer() == kind.minutes().map(|n| n as usize) => kind.minutes(),
        _ => return Err(invalid("Wrong duration for window type")),
    };
    let day = valid_date(&row["day_utc"], false)?;
    let reset = match &row["reset_hour_utc"] {
        Value::Null => None,
        value => Some(valid_date(value, true)?.to_owned()),
    };
    let mid_window_reset = boolean(&row["mid_window_reset"])?;
    let coverage_ok = boolean(&row["coverage_ok"])?;
    let unexplained_share = numeric(&row["unexplained_share"], 0.0, 1.0)?;
    if coverage_ok && unexplained_share > 0.25 {
        return Err(invalid("Coverage flag disagrees with unexplained share"));
    }
    Ok(ExportWindow {
        provider, plan_tier: plan, window_type: kind, duration_minutes: duration,
        day_utc: day.to_owned(), reset_hour_utc: reset, window_key,
        start_pct: numeric(&row["start_pct"], 0.0, 100.0)?,
        end_pct: numeric(&row["end_pct"], 0.0, 100.0)?,
        points_used: numeric(&row["points_used"], 0.0, if mid_window_reset { 100_000.0 } else { 100.0 })?,
        reading_count: integer(&row["reading_count"], 1, 10_000_000)?,
        mid_window_reset, unexplained_share, coverage_ok,
        work_by_model: decode_work(&row["work_by_model"], provider)?,
    })
}

pub(crate) fn guard_pii(canonical: &str) -> Result<()> {
    fn is_uuid(bytes: &[u8]) -> bool {
        bytes.iter().enumerate().all(|(pos, byte)| {
            if matches!(pos, 8 | 13 | 18 | 23) { *byte == b'-' } else { byte.is_ascii_hexdigit() }
        })
    }
    if canonical.contains(['/', '@']) || canonical.contains("\\\\")
        || canonical.as_bytes().windows(36).any(is_uuid)
    {
        return Err(invalid("Export includes a prohibited path, email, or identifier"));
    }
    Ok(())
}

pub(crate) fn decode_export(value: &Value, signed: bool) -> Result<(SignedExport, Vec<u8>, String)> {
    let schema = value.object().and_then(|fields| fields.get("schema_version")).and_then(Value::text)
        .ok_or_else(|| invalid("Missing or invalid export schema version"))?;
    let v03 = match schema {
        SCHEMA_VERSION => false,
        SCHEMA_VERSION_V03 => true,
        _ => return Err(invalid("Unknown export schema version")),
    };
    let mut names = if signed { ENVELOPE } else { &ENVELOPE[..ENVELOPE.len() - 1] }.to_vec();
    if v03 { names.push("correction"); }
    let fields = strict(value, &names)?;
    if text(&fields["price_book_date"])? != PRICE_BOOK_DATE {
        return Err(invalid("Unknown export price book date"));
    }
    let digest = fields["methods_sha256"].text().filter(|digest| {
        digest.len() == 64 && digest.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }).ok_or_else(|| invalid("Invalid export methodology hash (expected 64 lowercase hexadecimal characters)"))?;
    let methods_version = text(&fields["methods_version"])?;
    let client = text(&fields["client_version"])?;
    if methods_version.is_empty() || client.is_empty() {
        return Err(invalid("Missing export methodology or client version"));
    }
    let public_key = text(&fields["public_key_b64"])?;
    let install = text(&fields["install_id"])?;
    let der = crypto::decode_base64(public_key, 44)?;
    if !crypto::valid_der(&der) || install != sha256_hex(&der) {
        return Err(invalid("Export identity does not match its Ed25519 public key"));
    }
    let day = valid_date(&fields["exported_day_utc"], false)?;
    let Value::Array(rows) = &fields["windows"] else {
        return Err(invalid("Export windows must be a list"));
    };
    let windows = rows.iter().map(|row| decode_window(row, v03)).collect::<Result<_>>()?;
    let canonical = json::canonical(value)?;
    guard_pii(&canonical)?;
    Ok((SignedExport {
        schema_version: schema.to_owned(),
        correction: fields.get("correction").map(boolean).transpose()?.unwrap_or(false),
        methods_version: methods_version.to_owned(),
        methods_sha256: digest.to_owned(),
        price_book_date: PRICE_BOOK_DATE.to_owned(),
        install_id: install.to_owned(),
        public_key_b64: public_key.to_owned(),
        exported_day_utc: day.to_owned(),
        client_version: client.to_owned(),
        windows,
        signature_b64: if signed { text(&fields["signature_b64"])?.to_owned() } else { String::new() },
    }, der, canonical))
}

pub(crate) fn verify(mut value: Value) -> Result<SignedExport> {
    let (document, der, _) = decode_export(&value, true)?;
    let signature = crypto::decode_base64(&document.signature_b64, 64)?;
    let Value::Object(fields) = &mut value else { unreachable!() };
    fields.remove("signature_b64");
    crypto::verify(&der, &signature, json::canonical(&value)?.as_bytes())?;

    let digest = document.methods_sha256.as_str();
    let current_digest = digest == methods_sha256();
    let historical = HISTORICAL_METHODS.iter().find(|(hash, _, _)| *hash == digest);
    if !current_digest && historical.is_none() {
        return Err(UnsupportedMethodsDigest.into());
    }
    let current = current_digest && document.methods_version == METHODS_VERSION && document.client_version == CLIENT_VERSION;
    let compatible = historical.is_some_and(|(_, version, clients)| {
        document.methods_version == *version && clients.contains(&document.client_version.as_str())
            && (document.schema_version != SCHEMA_VERSION_V03 || *version != METHODS_V01)
    });
    if !current && !compatible {
        return Err(invalid("Unknown export methodology or client version for this hash"));
    }
    Ok(document)
}

fn stamp(at: f64) -> Result<String> {
    if !(-62_135_596_800.0..253_402_300_800.0).contains(&at) {
        return Err(invalid("Window has inconsistent date fields"));
    }
    let stamp = time::iso(at);
    time::date(&stamp.as_bytes()[..10]).ok_or_else(|| invalid("Window has inconsistent date fields"))?;
    Ok(stamp)
}

pub(crate) fn date_text(at: f64) -> Result<String> {
    Ok(stamp(at)?[..10].to_owned())
}

fn dust(value: f64, max: f64) -> f64 {
    if (-1e-7..=max + 1e-7).contains(&value) {
        // Python's max(0.0, -0.0) returns positive zero.
        if value <= 0.0 { 0.0 } else { value.min(max) }
    } else {
        value
    }
}

pub(crate) fn encode_window(window: &WindowObservation, day: String) -> Result<Value> {
    let reset = window.reset.filter(|&at| at != 0.0).map(|at| {
        stamp(at).map(|stamp| format!("{}:00:00Z", &stamp[..13]))
    }).transpose()?;
    let points = if !window.mid_window_reset && 100.0 < window.points_used && window.points_used <= 100.0 + 1e-5 {
        100.0
    } else {
        window.points_used
    };
    let share = if window.points_used <= 0.0 {
        0.0
    } else {
        0.0f64.max(window.unexplained_points / window.points_used).min(1.0)
    };
    let work = window.work_by_model.iter().map(|(name, work)| (name.to_string(), json::object([
        ("list_usd", Value::float(work.list_usd)),
        ("calls", Value::integer(work.calls)),
        ("fast_share", Value::float(dust(work.fast_share, 1.0))),
        ("long_context_share", Value::float(dust(work.long_context_share, 1.0))),
        ("effort_shares", Value::Object(work.effort_shares.iter().map(|(name, share)| (name.to_string(), Value::float(*share))).collect())),
    ]))).collect();
    let value = json::object([
        ("provider", window.provider.name().into()),
        ("plan_tier", window.plan_tier.into()),
        ("window_type", window.kind.name().into()),
        ("duration_minutes", window.kind.minutes().map_or(Value::Null, |minutes| Value::integer(minutes as usize))),
        ("day_utc", Value::String(day)),
        ("reset_hour_utc", Value::optional_string(reset)),
        ("start_pct", Value::float(dust(window.start_pct, 100.0))),
        ("end_pct", Value::float(dust(window.end_pct, 100.0))),
        ("points_used", Value::float(points)),
        ("reading_count", Value::integer(window.reading_count)),
        ("mid_window_reset", Value::Bool(window.mid_window_reset)),
        ("unexplained_share", Value::float(share)),
        ("coverage_ok", Value::Bool(window.coverage_ok)),
        ("work_by_model", Value::Object(work)),
    ]);
    Ok(value)
}
