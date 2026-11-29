#![forbid(unsafe_code)]
//! Consent-gated, signed pilot snapshots and friend inbox clients.

pub mod status_line;
pub mod inbox;
pub mod release;
mod history;
pub mod crypto;
pub mod files;
mod json;
mod schema;
#[cfg(test)]
mod tests;

use caix_core::contracts::{WindowKind, WindowObservation};
use caix_core::platform::PlatformConfig;
use caix_core::sha256::sha256_hex;
use caix_core::time;
use json::Value;
use schema::{date_text, decode_export, encode_window, verify};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub use json::has_export_header;
pub use schema::{ExportWindow, SignedExport, UnsupportedMethodsDigest};

pub type Error = Box<dyn std::error::Error + Send + Sync>;
pub type Result<T> = std::result::Result<T, Error>;

const DAY: f64 = 86_400.0;
const SCHEMA_VERSION_V03: &str = "allowance-export.v2";
const SCHEMA_VERSION: &str = "allowance-export.v1";
pub const METHODS_VERSION: &str = "caix-methods-v0.2.0";
const CLIENT_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PRICE_BOOK_DATE: &str = "2026-11-26";

pub fn invalid(message: impl Into<String>) -> Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into()).into()
}

// SHA-256 of METHODS.md with CRLF line endings normalized to LF.
const METHODS_SHA256: &str = "1ea1e489f7ff4af75723f891790b03af75b6ea53597cfe1d86a383da31d40c50";

pub fn methods_sha256() -> &'static str {
    METHODS_SHA256
}

/// Atomically replace a local artifact with permissions restricted to the owner on Unix.
pub fn write_private_file(path: &Path, content: &[u8]) -> io::Result<()> {
    files::atomic_write(path, content, true)
}

/// Canonicalize JSON with Python's compact, sorted, ASCII encoding.
pub fn canonical_json(raw: &[u8]) -> Result<String> {
    json::canonical(&json::parse(raw).ok_or_else(|| invalid("Invalid export JSON"))?)
}

/// Resolve the same location the Python client uses, including its legacy journal rule.
pub fn key_dir(config: &PlatformConfig) -> PathBuf {
    let legacy = config.legacy_data_dir();
    let data = if config.data_dir.is_none()
        && ["ALLOWANCE_INDEX_HOME", "XDG_DATA_HOME"].iter()
            .all(|key| config.env.get(*key).is_none_or(|value| value.is_empty()))
        && legacy.join("usage-readings.jsonl").is_file()
    {
        legacy
    } else {
        config.native_data_dir()
    };
    data.join("keys")
}

pub fn install_identity(key_dir: &Path) -> Result<String> {
    let (_, der) = crypto::keypair(key_dir)?;
    Ok(sha256_hex(&der))
}

pub struct ExportOptions<'a> {
    pub consent: bool,
    pub key_dir: &'a Path,
    /// Optional explicit UTC midnight at the start of the 28-day horizon.
    pub since: Option<f64>,
    pub now: f64,
}

impl ExportOptions<'_> {
    pub fn start(&self) -> Result<f64> {
        if !self.consent {
            return Err(invalid("Pilot exports require explicit --consent"));
        }
        let today = time::date(date_text(self.now)?.as_bytes()).unwrap();
        let start = self.since.unwrap_or(today - 27.0 * DAY);
        if !start.is_finite() || start % DAY != 0.0 {
            return Err(invalid("Export must start at UTC midnight"));
        }
        date_text(start)?;
        Ok(start)
    }
}

pub fn write_export(
    path: &Path,
    windows: &[WindowObservation],
    options: &ExportOptions<'_>,
) -> Result<SignedExport> {
    write_export_version(path, windows, options, false, false)
}

/// Write a v0.3 snapshot with stable window keys. A correction explicitly
/// supersedes matching keys from strictly earlier export dates.
pub fn write_export_v03(
    path: &Path, windows: &[WindowObservation], options: &ExportOptions<'_>, correction: bool,
) -> Result<SignedExport> {
    write_export_version(path, windows, options, true, correction)
}

fn write_export_version(
    path: &Path, windows: &[WindowObservation], options: &ExportOptions<'_>,
    v03: bool, correction: bool,
) -> Result<SignedExport> {
    let start = options.start()?;
    let first_day = date_text(start)?;
    let after_last_day = date_text(start + 28.0 * DAY)?;
    let (private, der) = crypto::keypair(options.key_dir)?;
    let install = sha256_hex(&der);
    let window_salt = v03.then(|| fs::read(&private).map(|key| sha256_hex(&key))).transpose()?;
    let mut rows = Vec::new();
    for window in windows.iter().filter(|window| window.kind != WindowKind::StepOne) {
        if v03 && window.kind != WindowKind::StepBlock && window.reset.is_some_and(|reset| reset > options.now) {
            continue;
        }
        let day = date_text(window.at)?;
        if day >= first_day && day < after_last_day {
            let key = if let Some(salt) = &window_salt {
                // Step blocks share their weekly reset, and need a second discriminator.
                let reset = window.reset.unwrap_or(window.at).round() as i64;
                let end = if window.kind == WindowKind::StepBlock { window.at.round() as i64 } else { 0 };
                Some(sha256_hex(format!("caix-window-v2|{salt}|{install}|{}|{}|{reset}|{end}",
                    window.provider.name(), window.kind.name()).as_bytes()))
            } else { None };
            let mut row = encode_window(window, day)?;
            if let (Value::Object(fields), Some(key)) = (&mut row, key) {
                fields.insert("window_key".into(), Value::String(key));
            }
            rows.push(row);
        }
    }
    let mut payload = json::object([
        ("schema_version", if v03 { SCHEMA_VERSION_V03 } else { SCHEMA_VERSION }.into()),
        ("methods_version", METHODS_VERSION.into()),
        ("methods_sha256", methods_sha256().into()),
        ("price_book_date", PRICE_BOOK_DATE.into()),
        ("install_id", Value::String(install)),
        ("public_key_b64", Value::String(crypto::base64(&der))),
        ("exported_day_utc", Value::String(date_text(options.now)?)),
        ("client_version", CLIENT_VERSION.into()),
        ("windows", Value::Array(rows)),
    ]);
    if v03 && let Value::Object(fields) = &mut payload {
        fields.insert("correction".into(), Value::Bool(correction));
    }
    let (mut document, _, canonical) = decode_export(&payload, false)?;
    let signature = crypto::sign(&private, canonical.as_bytes())?;
    document.signature_b64 = crypto::base64(&signature);
    let Value::Object(fields) = &mut payload else { unreachable!() };
    fields.insert("signature_b64".to_owned(), document.signature_b64.as_str().into());
    let mut content = json::canonical(&payload)?;
    content.push('\n');
    files::atomic_write(path, content.as_bytes(), !v03)?;
    Ok(document)
}

pub fn load_export(path: &Path) -> Result<SignedExport> {
    verify_export(&fs::read(path)?)
}

pub fn verify_export(raw: &[u8]) -> Result<SignedExport> {
    let payload = json::parse(raw).ok_or_else(|| invalid("Invalid export JSON"))?;
    verify(payload)
}
