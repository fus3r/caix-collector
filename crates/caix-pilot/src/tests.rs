use super::*;
use crate::files::TempDir;
use crate::json::Object;
use crate::schema::{decode_export, encode_window, guard_pii};

fn fixture_dir() -> TempDir {
    TempDir::new(&std::env::temp_dir(), "caix-pilot-test").unwrap()
}

fn day(day: &str) -> f64 {
    time::date(day.as_bytes()).unwrap()
}

#[path = "../tests/fixtures/window.rs"]
mod fixture;
use fixture::window;

fn options(key_dir: &Path) -> ExportOptions<'_> {
    ExportOptions { consent: true, key_dir, since: None, now: day("2026-11-26") }
}

fn object_mut(value: &mut Value) -> &mut Object {
    let Value::Object(object) = value else { panic!("expected fixture object") };
    object
}

fn replace(value: &mut Value, key: &str, new_value: Value) -> Value {
    object_mut(value).insert(key.to_owned(), new_value).unwrap_or(Value::Null)
}

fn sign_fixture(mut payload: Value, keys: &Path) -> Value {
    object_mut(&mut payload).remove("signature_b64");
    let (private, _) = crypto::keypair(keys).unwrap();
    let signature = crypto::sign(&private, json::canonical(&payload).unwrap().as_bytes()).unwrap();
    replace(&mut payload, "signature_b64", Value::String(crypto::base64(&signature)));
    payload
}

fn wire(raw: &str) -> Value {
    json::parse(raw.as_bytes()).unwrap()
}

fn envelope() -> Value {
    let mut der = vec![0u8; 44];
    der[..12].copy_from_slice(b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00");
    json::object([
        ("schema_version", SCHEMA_VERSION.into()),
        ("methods_version", METHODS_VERSION.into()),
        ("methods_sha256", methods_sha256().into()),
        ("price_book_date", PRICE_BOOK_DATE.into()),
        ("install_id", Value::String(sha256_hex(&der))),
        ("public_key_b64", Value::String(crypto::base64(&der))),
        ("exported_day_utc", "2026-11-26".into()),
        ("client_version", CLIENT_VERSION.into()),
        ("windows", Value::Array(vec![encode_window(&window(day("2026-11-05")), "2026-11-05".to_owned()).unwrap()])),
        ("signature_b64", Value::String(crypto::base64(&[0; 64]))),
    ])
}

fn window_mut(payload: &mut Value) -> &mut Value {
    let Value::Array(rows) = object_mut(payload).get_mut("windows").unwrap() else { unreachable!() };
    &mut rows[0]
}

#[test]
fn envelope_rejects_malformed_metadata_identity_dates_and_unknown_members() {
    assert!(decode_export(&envelope(), true).is_ok());
    for (field, value, message) in [
        ("schema_version", "allowance-export.v99".into(), "Unknown"),
        ("methods_version", Value::Null, "string"),
        ("price_book_date", "2026-11-25".into(), "Unknown"),
        ("client_version", "".into(), "Missing"),
        ("methods_sha256", Value::String("z".repeat(64)), "hash"),
        ("install_id", Value::String("0".repeat(64)), "identity"),
        ("public_key_b64", "with+padding=".into(), "public key"),
        ("public_key_b64", Value::String(crypto::base64(&[0; 44])), "identity"),
        ("exported_day_utc", "2026-02-29".into(), "coarsened"),
        ("exported_day_utc", "2026-11-5".into(), "coarsened"),
        ("windows", wire("{}"), "list"),
        ("unknown", Value::Null, "unknown fields"),
    ] {
        let mut document = envelope();
        replace(&mut document, field, value);
        let err = decode_export(&document, true).unwrap_err().to_string();
        assert!(err.contains(message), "{field}: {err}");
    }
    let mut document = envelope();
    object_mut(&mut document).remove("methods_sha256");
    assert!(decode_export(&document, true).is_err());
    assert!(json::parse(br#"{"install_id":1,"install_id":2}"#).is_none());
    assert!(json::parse(br#"{"windows":[{"id":1,"\u0069d":2}]}"#).is_none());
}

#[test]
fn window_checks_strict_fields_ranges_coarsening_provider_and_flags() {
    for (field, bad_value) in [
        ("provider", r#""claude""#),
        ("provider", "1"),
        ("plan_tier", r#""prolite""#),
        ("window_type", r#""five_hour""#),
        ("window_type", r#""gemini-5h""#),
        ("window_type", r#""step-1""#),
        ("duration_minutes", "301"),
        ("duration_minutes", "300.0"),
        ("duration_minutes", "null"),
        ("day_utc", r#""2026-11-05T00:00:00Z""#),
        ("reset_hour_utc", r#""2026-11-05T12:47:59Z""#),
        ("reset_hour_utc", r#""2026-11-05T24:00:00Z""#),
        ("reset_hour_utc", r#""2026-11-05T12:00:00+00:00""#),
        ("start_pct", "-0.00000001"),
        ("end_pct", "100.00000001"),
        ("start_pct", "true"),
        ("end_pct", "1e999"),
        ("points_used", "100.00000001"),
        ("points_used", "-0.1"),
        ("reading_count", "0"),
        ("reading_count", "1.0"),
        ("reading_count", "10000001"),
        ("mid_window_reset", "1"),
        ("unexplained_share", "0.25000001"),
        ("unexplained_share", "-0.01"),
        ("coverage_ok", "null"),
        ("unused_field", "1"),
        ("email", r#""fixture@example.org""#),
    ] {
        let mut payload = envelope();
        replace(window_mut(&mut payload), field, wire(bad_value));
        assert!(decode_export(&payload, true).is_err(), "{field}: {bad_value}");
    }
    let mut payload = envelope();
    replace(window_mut(&mut payload), "mid_window_reset", wire("true"));
    replace(window_mut(&mut payload), "points_used", wire("100000"));
    assert!(decode_export(&payload, true).is_ok());
    replace(window_mut(&mut payload), "points_used", wire("100001"));
    assert!(decode_export(&payload, true).is_err());
}

#[test]
fn models_and_efforts_are_allowlisted_and_bounded() {
    for bad_work in [
        "[]",
        r#"{"unknown":{}}"#,
        r#"{"gpt-6.2-sol":{"list_usd":1,"calls":0,"fast_share":0,"long_context_share":0,"effort_shares":{}}}"#,
    ] {
        let mut payload = envelope();
        replace(window_mut(&mut payload), "work_by_model", wire(bad_work));
        assert!(decode_export(&payload, true).is_err(), "{bad_work}");
    }
    for (key, invalid) in [
        ("list_usd", "-1"),
        ("list_usd", "10000000.1"),
        ("calls", "100000001"),
        ("calls", "1.0"),
        ("calls", "false"),
        ("fast_share", "1.01"),
        ("long_context_share", "-0.01"),
        ("effort_shares", "[]"),
        ("effort_shares", r#"{"moderate":0.1}"#),
        ("effort_shares", r#"{"low":-0.1}"#),
        ("effort_shares", r#"{"low":1.01}"#),
        ("effort_shares", r#"{"low":0.7,"high":0.5}"#),
        ("unused_field", "1"),
    ] {
        let mut payload = envelope();
        let model = object_mut(window_mut(&mut payload)).get_mut("work_by_model").unwrap();
        replace(object_mut(model).get_mut("claude-opus-5-5").unwrap(), key, wire(invalid));
        assert!(decode_export(&payload, true).is_err(), "{key}: {invalid}");
    }
}

#[test]
fn pii_guard_rejects_paths_emails_and_uuids_in_keys_and_values() {
    for raw in ["/Users/fixture/project", r"C:\fixture\dir", "test@example.org",
        "9a2b5266-3d55-4A1B-847E-611e1949d342"]
    {
        for payload in [json::object([("value", raw.into())]), json::object([(raw, Value::integer(1))])] {
            assert!(guard_pii(&json::canonical(&payload).unwrap()).is_err());
        }
    }
}

#[test]
fn consent_precedes_key_creation() {
    let root = fixture_dir();
    let keys = root.path().join("keys");
    let path = root.path().join("snapshot.json");
    let options = ExportOptions { consent: false, ..options(&keys) };
    assert!(write_export(&path, &[], &options).unwrap_err().to_string().contains("consent"));
    assert!(!keys.exists());
    assert!(!path.exists());
}

#[test]
fn signing_clamps_float_dust_coarsens_dates_and_limits_to_28_days() {
    let root = fixture_dir();
    let keys = root.path().join("keys");
    let path = root.path().join("snapshot.json");
    let mut near = window(day("2026-10-30") + 71.0);
    near.points_used = 100.000_001;
    near.start_pct = -0.000_000_01;
    near.end_pct = 100.000_000_01;
    let model = near.work_by_model.get_mut("claude-opus-5-5").unwrap();
    model.fast_share = 1.000_000_01;
    model.long_context_share = -0.000_000_01;
    let mut tick = window(day("2026-11-01"));
    tick.kind = WindowKind::StepOne;
    let rows = [
        window(day("2026-10-29") + 80_000.0), near, tick,
        window(day("2026-11-26") + 1.0), window(day("2026-11-27")),
    ];
    let document = write_export(&path, &rows, &options(&keys)).unwrap();
    let loaded = load_export(&path).unwrap();
    assert_eq!(document, loaded);
    assert_eq!(document.install_id, install_identity(&keys).unwrap());
    assert_eq!(document.windows.len(), 2);
    let row = &document.windows[0];
    assert_eq!(row.day_utc, "2026-10-30");
    assert_eq!(row.reset_hour_utc.as_deref(), Some("2026-10-30T12:00:00Z"));
    assert_eq!((row.start_pct, row.end_pct, row.points_used), (0.0, 100.0, 100.0));
    let model = &row.work_by_model["claude-opus-5-5"];
    assert_eq!((model.fast_share, model.long_context_share), (1.0, 0.0));
    let raw = fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("timestamp_utc"));
    assert!(!raw.contains('/'));
    assert_eq!(options(&keys).start().unwrap(), day("2026-10-30"));
    assert!(keys.join(".lock").is_file());
    assert!(keys.join("ed25519-public.pem").is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&keys).unwrap().permissions().mode() & 0o777, 0o700);
        for path in [keys.join("ed25519.pem"), keys.join("ed25519-public.pem"), path] {
            assert_eq!(fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
}

#[test]
fn tampered_signature_and_in_range_change_fail_verification() {
    let root = fixture_dir();
    let keys = root.path().join("keys");
    let path = root.path().join("snapshot.json");
    write_export(&path, &[window(day("2026-11-05"))], &options(&keys)).unwrap();
    let original = fs::read_to_string(&path).unwrap();
    for (before, after) in [("\"end_pct\":20.1", "\"end_pct\":12"), ("\"signature_b64\":\"", "\"signature_b64\":\"=")] {
        let tampered = original.replacen(before, after, 1);
        assert_ne!(original, tampered);
        fs::write(&path, tampered).unwrap();
        assert!(load_export(&path).is_err());
    }
    let duplicate = original.replacen("\"install_id\":", "\"install_id\":\"extra\",\"install_id\":", 1);
    fs::write(&path, duplicate).unwrap();
    assert!(load_export(&path).unwrap_err().to_string().contains("Invalid export JSON"));
}


#[test]
fn signed_export_under_frozen_methods_preserves_its_provenance() {
    // SHA-256 of the METHODS.md used by the v0.2.0 client.
    let old_digest = "5d68825db5d76e29ec072a87e4b7bb01ca375504596a9af8542cad3258c983cc";
    let root = fixture_dir();
    let keys = root.path().join("keys");
    let path = root.path().join("frozen.json");
    let current = write_export(&path, &[window(day("2026-11-05"))], &options(&keys)).unwrap();
    assert!(!current.uses_older_methods());
    let mut payload = json::parse(&fs::read(&path).unwrap()).unwrap();
    replace(&mut payload, "methods_sha256", old_digest.into());
    replace(&mut payload, "client_version", "0.2.0".into());
    assert!(verify(payload.clone()).is_err()); // Changing the signed provenance invalidates the signature.

    for (field, wrong_version) in [("methods_version", "old"), ("client_version", "0.1.1")] {
        let mut mismatched = payload.clone();
        replace(&mut mismatched, field, wrong_version.into());
        let error = verify(sign_fixture(mismatched, &keys)).unwrap_err();
        assert_eq!(error.to_string(), "Unknown export methodology or client version for this hash");
        assert!(!error.is::<UnsupportedMethodsDigest>());
    }
    fs::write(&path, json::canonical(&sign_fixture(payload, &keys)).unwrap()).unwrap();
    let loaded = load_export(&path).unwrap();
    assert!(loaded.uses_older_methods());
    assert_eq!(loaded.methods_sha256, old_digest);
    assert_eq!(loaded.client_version, "0.2.0");
    assert_eq!(loaded.windows, current.windows);
}

#[test]
fn signed_windows_exports_verify_with_the_shipped_crlf_digest() {
    let digest = "285c7c2fa3f4dd32948574fa17e620be1726c23cdce9614e57fd605a2d97afde";
    let root = fixture_dir();
    let keys = root.path().join("keys");
    let path = root.path().join("windows.json");
    let observation = WindowObservation { plan_tier: "pro", ..window(day("2026-11-05")) };
    let current = write_export_v03(&path, &[observation], &options(&keys), false).unwrap();
    let mut payload = json::parse(&fs::read(&path).unwrap()).unwrap();
    replace(&mut payload, "methods_sha256", digest.into());

    for client in ["0.3.0", "0.3.1", "0.3.2", "0.3.3", "0.3.4", "0.3.5", "0.3.6"] {
        replace(&mut payload, "client_version", client.into());
        let loaded = verify(sign_fixture(payload.clone(), &keys)).unwrap();
        assert!(loaded.uses_older_methods());
        assert_eq!(loaded.methods_sha256, digest);
        assert_eq!(loaded.client_version, client);
        assert_eq!(loaded.windows, current.windows);
    }
}

#[test]
fn frozen_python_key_keeps_its_install_id() {
    let root = fixture_dir();
    let keys = root.path().join("keys");
    let private_path = keys.join("ed25519.pem");
    let private = include_bytes!("../tests/fixtures/ed25519.pem");
    let expected = include_str!("../tests/fixtures/install_id.txt").trim();

    write_private_file(&private_path, private).unwrap();
    assert_eq!(install_identity(&keys).unwrap(), expected);
    assert_eq!(fs::read(private_path).unwrap(), private.as_slice());
}

#[test]
fn frozen_python_export_verifies_over_its_canonical_payload() {
    let wire = include_bytes!("../tests/fixtures/signed-export.json").trim_ascii_end();
    let signed_payload = include_bytes!("../tests/fixtures/signed-payload.json");
    let expected_id = include_str!("../tests/fixtures/install_id.txt").trim();
    assert_eq!(canonical_json(wire).unwrap().as_bytes(), wire);

    let mut export = json::parse(wire).unwrap();
    let fields = object_mut(&mut export);
    let signature = fields.remove("signature_b64").unwrap();
    let signature = crypto::decode_base64(signature.text().unwrap(), 64).unwrap();
    let public = crypto::decode_base64(fields["public_key_b64"].text().unwrap(), 44).unwrap();
    assert_eq!(fields["install_id"].text(), Some(expected_id));
    assert_eq!(sha256_hex(&public), expected_id);
    assert_eq!(json::canonical(&export).unwrap().as_bytes(), signed_payload);

    // This interop fixture uses a digest outside the recorded METHODS.md history.
    crypto::verify(&public, &signature, signed_payload).unwrap();
}

#[test]
fn canonical_json_matches_frozen_python_float_and_unicode_bytes() {
    let raw = include_bytes!("../tests/fixtures/float-input.json");
    let expected = include_bytes!("../tests/fixtures/float-canonical.json");
    let actual = canonical_json(raw).unwrap();
    let actual = actual.as_bytes();
    if actual != expected {
        let index = actual.iter().zip(expected).position(|(a, b)| a != b)
            .unwrap_or(actual.len().min(expected.len()));
        let around = |length: usize| index.saturating_sub(32)..(index + 32).min(length);
        panic!(
            "canonical bytes diverged at {index}: Rust {:?}, reference {:?}",
            String::from_utf8_lossy(&actual[around(actual.len())]),
            String::from_utf8_lossy(&expected[around(expected.len())]),
        );
    }
    assert!(canonical_json(b"[1e999]").is_err());
    assert_eq!(canonical_json(br#"[1,1.0,0.1,1e-5,-0.0]"#).unwrap(), "[1,1.0,0.1,1e-05,-0.0]");
}

#[test]
fn v03_snapshots_are_immutable_and_exclude_known_open_windows() {
    let root = fixture_dir();
    let keys = root.path().join("keys");
    let path = root.path().join("snapshot.json");
    let now = day("2026-11-26");
    let opts = ExportOptions { now, ..options(&keys) };
    let closed = window(now - DAY);
    let open = window(now);
    let original = write_export_v03(&path, &[closed, open.clone()], &opts, false).unwrap();
    assert_eq!(original.windows.len(), 1);
    assert!(write_export_v03(&path, &[open], &opts, false).is_err());
    assert_eq!(load_export(&path).unwrap(), original);
}

#[test]
fn previous_client_exports_verify_with_the_methods_they_bundled() {
    let root = fixture_dir();
    let keys = root.path().join("keys");
    let path = root.path().join("previous.json");
    let current = write_export_v03(&path, &[window(day("2026-11-05"))], &options(&keys), false).unwrap();
    assert_eq!(current.client_version, "0.3.11");
    // 0.3.11 states the stale-reading rule in METHODS.md; 0.3.10 bundled the text before it.
    let mut payload = json::parse(&fs::read(&path).unwrap()).unwrap();
    replace(&mut payload, "client_version", "0.3.10".into());
    let claimed = payload.clone();
    replace(&mut payload, "methods_sha256", "1ea1e489f7ff4af75723f891790b03af75b6ea53597cfe1d86a383da31d40c50".into());
    let previous = verify(sign_fixture(payload, &keys)).unwrap();
    assert_eq!(previous.client_version, "0.3.10");
    assert!(previous.uses_older_methods());
    assert_eq!(previous.windows, current.windows);
    // A previous client never bundled the current text.
    assert!(verify(sign_fixture(claimed, &keys)).is_err());
}
