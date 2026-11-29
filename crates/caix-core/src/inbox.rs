//! Shared framing for the friend inbox. Integer fields are big-endian.
use crate::contracts::{Provider, WindowKind};
use crate::pricing::PRICE_TABLE;
use crate::sha256::sha256_hex;

pub mod checkins;

pub const LEAVE_PAYLOAD: &[u8] = b"caix-leave.v1";
pub const REVOKED_DIR: &str = "revoked";
pub const MAX_PAYLOAD: usize = 32_768;
const HEADER: usize = 88;
pub const MAX_WIRE: usize = (HEADER + MAX_PAYLOAD + 64) * 2 + 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Health = 1,
    Events = 2,
    Export = 3,
    Leave = 4,
    Checkin = 5,
}

pub struct Envelope<'a> {
    pub client_version: [u16; 3],
    pub methods: [u8; 32],
    pub key: [u8; 32],
    pub sent_at: u64,
    pub kind: Kind,
    pub payload: &'a [u8],
}

impl Envelope<'_> {
    pub fn canonical(&self) -> Result<Vec<u8>, &'static str> {
        if self.payload.len() > MAX_PAYLOAD {
            return Err("payload_too_large");
        }
        check_payload(self.kind, self.payload.len(), &self.methods)?;
        let mut out = Vec::with_capacity(HEADER + self.payload.len());
        out.extend(b"CAIX\x01");
        for part in self.client_version {
            out.extend(part.to_be_bytes());
        }
        out.extend(self.methods);
        out.extend(self.key);
        out.extend(self.sent_at.to_be_bytes());
        out.push(self.kind as u8);
        out.extend((self.payload.len() as u32).to_be_bytes());
        out.extend(self.payload);
        Ok(out)
    }
}

pub struct Signed<'a> {
    pub envelope: Envelope<'a>,
    pub canonical: &'a [u8],
    pub signature: &'a [u8; 64],
}

pub fn decode(bytes: &[u8]) -> Result<Signed<'_>, &'static str> {
    if bytes.len() < HEADER + 64 || &bytes[..4] != b"CAIX" {
        return Err("invalid_envelope");
    }
    if bytes[4] != 1 {
        return Err("unsupported_schema");
    }
    let size = u32::from_be_bytes(bytes[84..88].try_into().unwrap()) as usize;
    if size > MAX_PAYLOAD {
        return Err("payload_too_large");
    }
    if bytes.len() != HEADER + size + 64 {
        return Err("invalid_payload_length");
    }
    let kind = match bytes[83] {
        1 => Kind::Health,
        2 => Kind::Events,
        3 => Kind::Export,
        4 => Kind::Leave,
        5 => Kind::Checkin,
        _ => return Err("unknown_payload_kind"),
    };
    let methods = bytes[11..43].try_into().unwrap();
    check_payload(kind, size, &methods)?;
    let (canonical, signature) = bytes.split_at(HEADER + size);
    Ok(Signed {
        envelope: Envelope {
            client_version: std::array::from_fn(|i| u16::from_be_bytes(bytes[5+i*2..7+i*2].try_into().unwrap())),
            methods,
            key: bytes[43..75].try_into().unwrap(),
            sent_at: u64::from_be_bytes(bytes[75..83].try_into().unwrap()),
            kind,
            payload: &canonical[HEADER..],
        },
        canonical,
        signature: signature.try_into().unwrap(),
    })
}

fn check_payload(kind: Kind, size: usize, methods: &[u8; 32]) -> Result<(), &'static str> {
    if (kind == Kind::Checkin) != (size == 0) {
        return Err("invalid_payload_length");
    }
    if kind == Kind::Checkin && methods != &[0; 32] {
        return Err("invalid_checkin_metadata");
    }
    Ok(())
}

pub fn unhex(text: &[u8]) -> Option<Vec<u8>> {
    fn digit(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        }
    }
    if text.len() % 2 != 0 {
        return None;
    }
    text.chunks_exact(2).map(|pair| Some(digit(pair[0])? * 16 + digit(pair[1])?)).collect()
}

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(out, "{byte:02x}").unwrap();
    }
    out
}

pub fn wrap(bytes: &[u8]) -> Vec<u8> {
    format!("\"{}\"", hex(bytes)).into_bytes()
}

pub fn unwrap_wire(bytes: &[u8]) -> Option<Vec<u8>> {
    unhex(bytes.strip_prefix(b"\"")?.strip_suffix(b"\"")?)
}

pub fn key_id(key: &[u8; 32]) -> String {
    let mut der = [0; 44];
    der[..12].copy_from_slice(b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00");
    der[12..].copy_from_slice(key);
    sha256_hex(&der)
}

pub fn owner_message(action: &str, at: u64, target: &str) -> String {
    format!("caix-inbox-owner.v1\n{action}\n{at}\n{target}")
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_bytes_round_trip() {
        let envelope = Envelope { client_version: [0, 3, 2], methods: [1; 32], key: [2; 32],
            sent_at: 0x0102030405060708, kind: Kind::Health, payload: &[42] };
        let canonical = envelope.canonical().unwrap();
        assert_eq!(&canonical[..11], b"CAIX\x01\x00\x00\x00\x03\x00\x02");
        assert_eq!(&canonical[75..], &[1, 2, 3, 4, 5, 6, 7, 8, 1, 0, 0, 0, 1, 42]);
        let signed = [canonical.as_slice(), &[3; 64]].concat();
        let decoded = decode(&signed).unwrap();
        assert_eq!(decoded.envelope.canonical().unwrap(), canonical);
        assert_eq!(unwrap_wire(&wrap(&signed)).unwrap(), signed);
        assert!(Envelope { payload: &[0; MAX_PAYLOAD + 1], ..envelope }.canonical().is_err());
    }
}

/// Encode an allowlisted projection row, without its local account or window identifiers.
pub fn event(row: &crate::increments::Increment, key: &[u8; 32]) -> Option<Vec<u8>> {
    fn tag(out: &mut Vec<u8>, text: &str) -> Option<()> {
        out.push(text.len().try_into().ok()?);
        out.extend(text.as_bytes());
        Some(())
    }

    let (provider, rest) = row.cell.split_once('/')?;
    let (plan, window) = rest.split_once('/')?;
    let provider = Provider::parse(provider)?.name();
    let plan = Provider::parse(provider)?.plan(plan.as_bytes())?;
    let window = WindowKind::parse(window)?.name();
    if !(0..=100).contains(&row.delta_reading) || !row.t_start.is_finite()
        || !row.t_end.is_finite() || row.t_start >= row.t_end
    {
        return None;
    }
    let mut out = Vec::new();
    tag(&mut out, provider)?;
    tag(&mut out, plan)?;
    tag(&mut out, window)?;
    let window_hash = sha256_hex(&[b"caix-inbox-window.v1\0".as_slice(), key, row.cell.as_bytes(), b"\0", row.window_id.as_bytes()].concat());
    out.extend(unhex(window_hash.as_bytes())?);
    out.extend(row.t_start.to_bits().to_be_bytes());
    out.extend(row.t_end.to_bits().to_be_bytes());
    out.push(row.delta_reading.try_into().ok()?);
    out.push(u8::from(row.silent));
    out.push(row.work_by_model.len().try_into().ok()?);
    for (model, usd) in &row.work_by_model {
        let (base, long) = model.strip_suffix("[long]").map_or((model.as_str(), false), |base| (base, true));
        let (base, fast) = base.strip_suffix("[fast]").map_or((base, false), |base| (base, true));
        let (base, _) = PRICE_TABLE.iter().find(|(name, _)| *name == base)?;
        if !usd.is_finite() || *usd < 0.0 {
            return None;
        }
        tag(&mut out, base)?;
        out.push(u8::from(fast) | (u8::from(long) << 1));
        out.extend(usd.to_bits().to_be_bytes());
    }
    Some(out)
}

/// The allowlisted fields of a paired meter interval used for owner diagnostics.
pub struct Event {
    pub provider: Provider,
    pub plan: &'static str,
    pub window: WindowKind,
    pub window_key: [u8; 32],
    pub start: f64,
    pub end: f64,
    pub points: u8,
    pub silent: bool,
    pub work_by_model: Vec<EventWork>,
}

pub struct EventWork {
    pub model: &'static str,
    pub usd: f64,
    pub fast: bool,
    pub long: bool,
}

pub fn decode_event(mut row: &[u8]) -> Option<Event> {
    fn take<const N: usize>(row: &mut &[u8]) -> Option<[u8; N]> {
        let (field, rest) = row.split_at_checked(N)?;
        *row = rest;
        field.try_into().ok()
    }

    fn tag<'a>(row: &mut &'a [u8]) -> Option<&'a str> {
        let [length] = take(row)?;
        let (field, rest) = row.split_at_checked(usize::from(length))?;
        *row = rest;
        std::str::from_utf8(field).ok()
    }

    let provider = Provider::parse(tag(&mut row)?)?;
    let plan = provider.plan(tag(&mut row)?.as_bytes())?;
    let window = WindowKind::parse(tag(&mut row)?)?;
    let window_key = take::<32>(&mut row)?;
    let start = f64::from_be_bytes(take(&mut row)?);
    let end = f64::from_be_bytes(take(&mut row)?);
    let [points, silent, models] = take(&mut row)?;
    if !(0.0..253_402_300_800.0).contains(&start) || !(start..253_402_300_800.0).contains(&end)
        || start == end || points > 100 || silent > 1
    {
        return None;
    }
    let mut work_by_model = Vec::new();
    for _ in 0..models {
        let name = tag(&mut row)?;
        let &(model, _) = PRICE_TABLE.iter().find(|(model, _)| *model == name)?;
        let [flags] = take(&mut row)?;
        let usd = f64::from_be_bytes(take(&mut row)?);
        if flags > 3 || !usd.is_finite() || usd < 0.0 {
            return None;
        }
        work_by_model.push(EventWork { model, usd, fast: flags & 1 != 0, long: flags & 2 != 0 });
    }
    row.is_empty().then_some(Event { provider, plan, window, window_key, start, end, points, silent: silent != 0, work_by_model })
}

pub fn event_rows(mut payload: &[u8], mut visit: impl FnMut(&[u8]) -> std::io::Result<()>) -> std::io::Result<()> {
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid event batch");
    while !payload.is_empty() {
        let (size, rest) = payload.split_at_checked(2).ok_or_else(invalid)?;
        let size = u16::from_be_bytes(size.try_into().unwrap()) as usize;
        let (row, rest) = rest.split_at_checked(size).filter(|(row, _)| !row.is_empty()).ok_or_else(invalid)?;
        visit(row)?;
        payload = rest;
    }
    Ok(())
}

pub fn envelope_target(bytes: &[u8], row: &Envelope<'_>) -> String {
    format!("{}/{}/{}", key_id(&row.key), row.sent_at / 86_400, sha256_hex(bytes))
}

pub fn is_fingerprint(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn read_state(path: &std::path::Path) -> std::io::Result<String> {
    use std::{fs, io};
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "expected a regular inbox state file"));
    }
    fs::read_to_string(path)
}

/// The filename is the revocation marker. A missing or damaged timestamp is reported as zero.
pub fn tombstones(dir: &std::path::Path) -> std::io::Result<std::collections::BTreeMap<String, u64>> {
    use std::{fs, io};
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(err) => return Err(err),
    };
    let mut out = std::collections::BTreeMap::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(id) = name.to_str().filter(|id| is_fingerprint(id)) else { continue; };
        let path = entry.path();
        let at = read_state(&path).and_then(|text| {
            text.parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid revocation time"))
        }).unwrap_or_else(|err| {
            eprintln!("caix: could not read revocation time in {}: {err}", path.display());
            0
        });
        out.insert(id.to_owned(), at);
    }
    Ok(out)
}
