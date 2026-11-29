//! Enrollment and durable outbox for the friend inbox.
use crate::files::{TempDir, atomic_write, lock_file, open_lock, private_dir};
use crate::{Result, crypto, invalid, methods_sha256, write_private_file};
use caix_core::contracts::{Plans, Provider, ReadingJournalRecord};
use caix_core::health::{self, LogSizes};
#[cfg(test)]
use caix_core::health::Report;
use caix_core::inbox::{self as wire, Envelope, Kind, MAX_PAYLOAD, MAX_WIRE, hex, unhex};
use caix_core::platform::{PlatformConfig, ProviderScope};
use caix_core::sha256::sha256_hex;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

mod latency;
mod live;
mod preview;
pub use preview::{Preview, preview};
pub use live::{push, trigger_claude, watch};

const STATE: &str = "enrolled";
const INVITE: &str = "invite";
const JOIN_PENDING: &str = "join-pending";
const WITHDRAWN: &str = "withdrawn";
const HOOK_LOCK: &str = "status-hook.lock";
const CLAUDE_SIZES: &str = "claude-log-sizes";
const CODEX_SIZES: &str = "codex-log-sizes";
const RETRY: &str = "retry";
const CHECKIN_AT: &str = "checkin-at";
const CHECKIN_SECONDS: u64 = 15 * 60;
const CHECKIN_TIMEOUT: &str = "5";
const REQUEST_TIMEOUT: &str = "20";
/// Retry delay after a request that never reached the inbox: curl could not resolve or connect, which is the
/// usual state during a dark wake or a network change. No request reached the server, so a longer backoff
/// protects nothing and only delays recovery; it held uploads for up to an hour after the lid opened. At most one
/// failed connect attempt (5 s connect timeout) per minute is under 10% of the time while offline, and uploads
/// resume within a minute of the network returning.
const UNREACHED_RETRY_SECONDS: u64 = 60;
const LOOKBACK: u64 = 7 * 86_400;

pub struct Identity {
    private: PathBuf,
    pub key: [u8; 32],
}

impl Identity {
    pub fn open(root: &Path) -> Result<Self> {
        let (private, der) = crypto::keypair(root)?;
        Ok(Self { private, key: der[12..].try_into()? })
    }

    pub fn sign(&self, bytes: &[u8]) -> Result<Vec<u8>> {
        crypto::sign(&self.private, bytes)
    }

    fn envelope(&self, kind: Kind, payload: &[u8], now: u64) -> Result<Vec<u8>> {
        let mut bytes = envelope(self.key, kind, payload, now)?.canonical().map_err(invalid)?;
        bytes.extend(self.sign(&bytes)?);
        Ok(bytes)
    }
}

fn envelope(key: [u8; 32], kind: Kind, payload: &[u8], now: u64) -> Result<Envelope<'_>> {
    let versions = env!("CARGO_PKG_VERSION").split('.').map(str::parse).collect::<std::result::Result<Vec<u16>, _>>()?;
    let methods = if kind == Kind::Checkin { [0; 32] } else { unhex(methods_sha256().as_bytes()).unwrap().try_into().unwrap() };
    Ok(Envelope {
        client_version: versions.try_into().map_err(|_| invalid("invalid package version"))?,
        methods,
        key, sent_at: now, kind, payload,
    })
}

fn root(config: &PlatformConfig) -> PathBuf {
    config.native_data_dir().join("inbox")
}

pub fn status_hook_disabled(config: &PlatformConfig) -> io::Result<bool> {
    root(config).join(WITHDRAWN).try_exists()
}

pub fn append_status_hook(config: &PlatformConfig, journal: &Path, rows: &[ReadingJournalRecord]) -> io::Result<Option<usize>> {
    let root = root(config);
    let withdrawn = root.join(WITHDRAWN);
    if withdrawn.try_exists()? {
        return Ok(None);
    }
    if rows.is_empty() {
        return Ok(Some(0));
    }
    private_dir(&root)?;
    // Serialize journal writes with withdrawal without waiting for upload or tick work.
    let _lock = open_lock(&root.join(HOOK_LOCK))?;
    if withdrawn.try_exists()? {
        return Ok(None);
    }
    caix_core::journal::append_v03(journal, rows).map(Some)
}

pub fn enable_status_hook(config: &PlatformConfig) -> io::Result<()> {
    let root = root(config);
    match fs::remove_file(root.join(WITHDRAWN)) {
        Ok(()) => sync_directory(&root),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn plans(config: &PlatformConfig) -> Result<Plans> {
    let mut plans = Plans::default();
    for (provider, var) in [(Provider::Claude, "ALLOWANCE_INDEX_CLAUDE_PLAN"), (Provider::Antigravity, "ALLOWANCE_INDEX_ANTIGRAVITY_PLAN")] {
        if config.provider_scope.includes(provider) && let Some(plan) = config.env_text(var) {
            plans.set(provider, plan).ok_or("unknown plan tier")?;
        }
    }
    Ok(plans)
}

pub fn checked_url(url: &str) -> Result<&str> {
    let url = url.trim_end_matches('/');
    let (scheme, authority) = url.split_once("://").ok_or("expected a server origin")?;
    let (host, port) = authority.split_once(':').map_or((authority, None), |(host, port)| (host, Some(port)));
    if host.is_empty() || !host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        || port.is_some_and(|port| port.parse::<u16>().is_err())
        || !(scheme == "https" || (scheme == "http" && host == "127.0.0.1"))
    {
        return Err(invalid("expected an HTTPS server origin or HTTP on 127.0.0.1"));
    }
    Ok(url)
}

fn request(url: &str, route: &str, body: Option<&[u8]>, auth: Option<&str>) -> Result<Vec<u8>> {
    request_via(url, route, body, auth, None)
}

pub fn request_via(url: &str, route: &str, body: Option<&[u8]>, auth: Option<&str>, socket: Option<&Path>) -> Result<Vec<u8>> {
    request_with_timeout(url, route, body, auth, socket, REQUEST_TIMEOUT)
}

fn request_with_timeout(url: &str, route: &str, body: Option<&[u8]>, auth: Option<&str>,
    socket: Option<&Path>, max_time: &str,
) -> Result<Vec<u8>> {
    let url = checked_url(url)?;
    let curl = if cfg!(windows) { "curl.exe" } else { "curl" };
    let mut cmd = Command::new(curl);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.args(["-q", "--silent", "--fail-with-body", "--connect-timeout", "5", "--max-time", max_time,
        "--max-filesize", &MAX_WIRE.to_string(), "--proto", "=https,http", "--globoff"]);
    cmd.args(["--noproxy", "127.0.0.1"]);
    if let Some(socket) = socket {
        cmd.arg("--unix-socket").arg(socket);
    }
    if let Some(auth) = auth {
        cmd.args(["--header", &format!("Authorization: {auth}")]);
    }
    if body.is_some() {
        cmd.args(["--header", "Content-Type: application/json", "--data-binary", "@-"]);
    }
    let mut child = cmd.arg(format!("{url}{route}")).stdin(if body.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped()).stderr(Stdio::null()).spawn()?;
    let written = body.map(|body| child.stdin.take().unwrap().write_all(body)).transpose();
    let mut output = Vec::new();
    let read = child.stdout.take().unwrap().take(MAX_WIRE as u64 + 1).read_to_end(&mut output);
    if read.is_err() || output.len() > MAX_WIRE {
        let _ = child.kill();
    }
    let status = child.wait()?;
    read?;
    if !status.success() {
        // curl exit 6 (could not resolve host) and 7 (could not connect): the request never reached the inbox.
        if matches!(status.code(), Some(6 | 7)) {
            return Err(unreached());
        }
        if let Some(code) = output.strip_prefix(b"{\"error\":\"").and_then(|s| s.strip_suffix(b"\"}"))
            && code.len() <= 64 && code.iter().all(|&b| b.is_ascii_lowercase() || b == b'_')
        {
            return Err(invalid(format!("inbox rejected request ({})", String::from_utf8_lossy(code))));
        }
        return Err(invalid("inbox transport failed"));
    }
    written?;
    if output.len() > MAX_WIRE {
        return Err(invalid("inbox response too large"));
    }
    Ok(output)
}

pub fn success(response: Vec<u8>) -> Result<()> {
    if response != b"true" {
        return Err(invalid("unexpected inbox response"));
    }
    Ok(())
}

pub fn sync_directory(_path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    File::open(_path)?.sync_all()?;
    Ok(())
}

pub fn durable(path: &Path, bytes: &[u8], replace: bool) -> io::Result<()> {
    atomic_write(path, bytes, replace)?;
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    sync_directory(parent)
}

/// Resolve the collection settings stored with the enrollment. Older enrollments
/// have no scope or home overrides and continue to use host discovery.
fn collection(config: &PlatformConfig, options: &str) -> Result<PlatformConfig> {
    let mut config = config.clone();
    let mut lines = options.lines();
    if let Some(scope) = lines.next() {
        config.provider_scope = ProviderScope::parse(scope).ok_or("invalid enrolled provider scope")?;
        for dir in [&mut config.claude_dir, &mut config.codex_dir, &mut config.antigravity_dir] {
            let value = lines.next().ok_or("missing enrolled provider directory")?;
            if !value.is_empty() {
                let path = PathBuf::from(value);
                if !path.is_absolute() { return Err("enrolled provider directory must be absolute".into()); }
                *dir = Some(path);
            }
        }
        if lines.next().is_some() { return Err("unexpected enrollment settings".into()); }
    }
    Ok(config)
}

pub fn enrolled_config(config: &PlatformConfig) -> Result<PlatformConfig> {
    match fs::read_to_string(root(config).join(STATE)) {
        Ok(state) => collection(config, state.splitn(4, '\n').nth(3).unwrap_or("")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(config.clone()),
        Err(err) => Err(err.into()),
    }
}

fn collection_options(config: &PlatformConfig) -> Result<String> {
    let mut options = String::new();
    let scope = config.provider_scope;
    if scope == ProviderScope::default() && config.data_dir.is_none()
        && config.claude_dir.is_none() && config.codex_dir.is_none() && config.antigravity_dir.is_none()
    {
        return Ok(options);
    }
    options.push_str(&scope.names());
    options.push('\n');
    let homes = [
        scope.includes(Provider::Claude).then(|| config.claude_dirs().remove(0)),
        scope.includes(Provider::Codex).then(|| config.codex_dirs().remove(0)),
        scope.includes(Provider::Antigravity).then(|| config.antigravity_dir()),
    ];
    for home in homes {
        if let Some(home) = home {
            let home = std::path::absolute(home)?;
            let home = home.to_str().filter(|path| !path.contains(['\n', '\r']))
                .ok_or("provider directory must be UTF-8 and on one line")?;
            options.push_str(home);
        }
        options.push('\n');
    }
    Ok(options)
}

pub fn is_enrolled(config: &PlatformConfig) -> Result<bool> {
    let root = root(config);
    if root.join(STATE).try_exists()? {
        enrollment(&root)?;
        return Ok(true);
    }
    Ok(false)
}

fn invite_bytes(invite: &str) -> Result<Vec<u8>> {
    unhex(invite.as_bytes()).filter(|token| token.len() == 32).ok_or("invalid invite token".into())
}

pub fn store_invite(config: &PlatformConfig, invite: &str) -> Result<()> {
    invite_bytes(invite)?;
    let root = root(config);
    private_dir(&root)?;
    let _lock = open_lock(&root.join("lock"))?;
    if is_enrolled(config)? {
        return Err("CAIX is already enrolled".into());
    }
    #[cfg(not(windows))]
    durable(&root.join(INVITE), invite.as_bytes(), true)?;
    #[cfg(windows)]
    {
        // Apply the per-user ACL to an empty file before writing the invitation.
        use std::os::windows::process::CommandExt;
        let temp = TempDir::new(&root, ".invite")?;
        let staged = temp.path().join(INVITE);
        File::create(&staged)?;
        let status = Command::new("powershell.exe").args(["-NoProfile", "-NonInteractive", "-Command", r#"
            $ErrorActionPreference = 'Stop'
            $Sid = [Security.Principal.WindowsIdentity]::GetCurrent().User
            $Acl = New-Object Security.AccessControl.FileSecurity
            $Acl.SetAccessRuleProtection($true, $false)
            $Rule = [Security.AccessControl.FileSystemAccessRule]::new($Sid, 'FullControl', 'Allow')
            $Acl.AddAccessRule($Rule)
            Set-Acl -LiteralPath $env:CAIX_INVITE_STAGE -AclObject $Acl
        "#]).env("CAIX_INVITE_STAGE", &staged).creation_flags(0x0800_0000).status()?;
        if !status.success() {
            return Err("could not restrict the local invitation file to this Windows user".into());
        }
        let mut file = File::options().write(true).open(&staged)?;
        file.write_all(invite.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&staged, root.join(INVITE))?;
    }
    Ok(())
}

pub fn saved_invite(config: &PlatformConfig) -> Result<String> {
    match fs::read_to_string(root(config).join(INVITE)) {
        Ok(invite) => Ok(invite),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Err("No saved invitation. Pass --invite TOKEN.".into()),
        Err(err) => Err(err.into()),
    }
}

pub fn join_pending(config: &PlatformConfig) -> io::Result<bool> {
    root(config).join(JOIN_PENDING).try_exists()
}

pub fn begin_join(config: &PlatformConfig) -> Result<()> {
    Ok(durable(&root(config).join(JOIN_PENDING), b"", true)?)
}

pub fn finish_join(config: &PlatformConfig) -> Result<()> {
    let root = root(config);
    for name in [INVITE, JOIN_PENDING] {
        match fs::remove_file(root.join(name)) {
            Ok(()) => (),
            Err(err) if err.kind() == io::ErrorKind::NotFound => (),
            Err(err) => return Err(err.into()),
        }
    }
    Ok(sync_directory(&root)?)
}

pub fn enroll(config: &PlatformConfig, url: &str, invite: &str) -> Result<()> {
    let url = checked_url(url)?;
    let options = collection_options(config)?;
    let token = invite_bytes(invite)?;
    let root = root(config);
    private_dir(&root)?;
    let _lock = open_lock(&root.join("lock"))?;
    let state = root.join(STATE);
    if state.is_file() {
        if enrollment(&root)?.0 != url {
            return Err(invalid("already enrolled at another inbox"));
        }
        let existing = fs::read_to_string(&state)?;
        if existing.splitn(4, '\n').nth(3).unwrap_or("") != options {
            return Err(invalid("provider scope and directories are fixed at enrollment"));
        }
        enable_status_hook(config)?;
        return Ok(());
    }
    let identity = Identity::open(&crate::key_dir(config))?;
    let since = wire::now();
    let mut bytes = [token.as_slice(), &identity.key].concat();
    let message = [b"caix-inbox-enroll.v1\0".as_slice(), &bytes].concat();
    bytes.extend(identity.sign(&message)?);
    success(request(url, "/v1/enroll", Some(&wire::wrap(&bytes)), None)?)?;
    durable(&state, format!("{url}\n{since}\n{}\n{options}", hex(&identity.key)).as_bytes(), false)?;
    sync_directory(root.parent().unwrap())?;
    enable_status_hook(config)?;
    Ok(())
}

/// Sign without creating or repairing any local files. Cleanup starts after confirmation from the inbox.
pub fn leave(config: &PlatformConfig) -> Result<usize> {
    let (url, _, expected) = enrollment(&root(config))?;
    let private = crate::key_dir(config).join("ed25519.pem");
    let der = crypto::public_der(&private)?;
    let identity = Identity { private, key: der[12..].try_into()? };
    if hex(&identity.key) != expected {
        return Err(invalid("enrolled key changed"));
    }
    let bytes = identity.envelope(Kind::Leave, wire::LEAVE_PAYLOAD, wire::now())?;
    let retry = |err: &dyn std::fmt::Display| {
        invalid(format!("Could not confirm removal with the inbox ({err}). Local files and jobs are still in place. Run caix leave to retry."))
    };
    let response = request(&url, "/v1/leave", Some(&wire::wrap(&bytes)), None).map_err(|err| retry(&err))?;
    std::str::from_utf8(&response).ok().and_then(|text| text.strip_prefix(r#"{"deleted":"#))
        .and_then(|text| text.strip_suffix('}'))
        .and_then(|count| count.parse().ok()).ok_or_else(|| retry(&"unexpected inbox response"))
}

fn enrollment(root: &Path) -> Result<(String, u64, String)> {
    let state = fs::read_to_string(root.join(STATE))?;
    let mut lines = state.lines();
    let url = checked_url(lines.next().ok_or("missing server origin")?)?.to_owned();
    let since = lines.next().ok_or("missing enrollment time")?.parse()?;
    Ok((url, since, lines.next().ok_or("missing enrolled key")?.to_owned()))
}

pub fn paths(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "box") {
            paths.push(path);
        }
    }
    paths.sort_unstable();
    Ok(paths)
}

pub fn read_envelope(path: &Path) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    File::open(path)?.take(MAX_WIRE as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > MAX_WIRE {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "oversized inbox file"));
    }
    Ok(bytes)
}

// The v1 window pseudonym can change when a sliding scan loses the original
// anchor. Deduplicate by cell and endpoints as well as the original wire hash.
fn interval_marker(row: &[u8]) -> Option<String> {
    let (cell, fields) = interval_fields(row)?;
    Some(format!("interval-{}", sha256_hex(&[cell, &fields[32..48]].concat())))
}

/// The three length-prefixed cell tags followed by the pseudonym and two times.
fn interval_fields(row: &[u8]) -> Option<(&[u8], &[u8; 48])> {
    let mut tags = row;
    for _ in 0..3 {
        let (&length, tail) = tags.split_first()?;
        tags = tail.get(usize::from(length)..)?;
    }
    Some((&row[..row.len() - tags.len()], tags.get(..48)?.try_into().ok()?))
}

fn window_end(cell: &[u8], end: &[u8]) -> String {
    format!("window-end-{}", sha256_hex(&[cell, end].concat()))
}

fn read_window(path: &Path) -> Option<[u8; 32]> {
    let mut window = [0; 32];
    File::open(path).ok()?.read_exact(&mut window).ok()?;
    Some(window)
}

fn event_payloads(key: &[u8; 32], events: Vec<caix_core::increments::Increment>, seen: Option<&Path>,
    mut visit: impl FnMut(&[u8]) -> Result<()>) -> Result<()>
{
    let mut payload = Vec::new();
    let mut batch = std::collections::HashSet::new();
    let mut windows = BTreeMap::<String, [u8; 32]>::new();
    for event in events {
        let mut row = wire::event(&event, key).ok_or("event projection outside wire bounds")?;
        let hash = sha256_hex(&row);
        let interval = interval_marker(&row).ok_or("invalid projected interval")?;
        if seen.is_some_and(|dir| dir.join(&hash).is_file() || dir.join(&interval).is_file()) || !batch.insert(interval) {
            continue;
        }
        // Preserve the window pseudonym when the incremental projection starts at
        // the predecessor and no longer has the original window anchor in memory.
        let (cell, fields) = interval_fields(&row).unwrap();
        let start = window_end(cell, &fields[32..40]);
        let end = window_end(cell, &fields[40..48]);
        let offset = cell.len();
        let window = windows.get(&start).copied().or_else(|| {
            seen.and_then(|dir| read_window(&dir.join(start)))
        }).unwrap_or_else(|| fields[..32].try_into().unwrap());
        row[offset..offset + 32].copy_from_slice(&window);
        windows.insert(end, window);
        if payload.len() + row.len() + 2 > MAX_PAYLOAD {
            visit(&payload)?;
            payload.clear();
        }
        let size = u16::try_from(row.len())?;
        payload.extend(size.to_be_bytes());
        payload.extend(row);
    }
    if !payload.is_empty() {
        visit(&payload)?;
    }
    Ok(())
}

struct Queue {
    dir: PathBuf,
    seen: PathBuf,
    root: PathBuf,
}

impl Queue {
    fn open(root: &Path) -> Result<Self> {
        let queue = Self { dir: root.join("queue"), seen: root.join("seen"), root: root.to_owned() };
        private_dir(&queue.dir)?;
        private_dir(&queue.seen)?;
        sync_directory(root)?;
        Ok(queue)
    }

    fn add(&self, identity: &Identity, kind: Kind, payload: &[u8], now: u64) -> Result<()> {
        let bytes = identity.envelope(kind, payload, now)?;
        let path = self.dir.join(format!("{now:020}-{}.box", sha256_hex(&bytes)));
        if !path.is_file() {
            durable(&path, &bytes, false)?;
        }
        self.remember(kind, payload, now)?;
        Ok(())
    }

    fn mark(&self, name: &str) -> io::Result<()> {
        let path = self.seen.join(name);
        if !path.is_file() {
            atomic_write(&path, b"", false)?;
        }
        Ok(())
    }

    fn remember(&self, kind: Kind, payload: &[u8], now: u64) -> io::Result<()> {
        if kind == Kind::Events {
            wire::event_rows(payload, |row| {
                self.mark(&sha256_hex(row))?;
                if let Some(marker) = interval_marker(row) {
                    self.mark(&marker)?;
                    let (cell, fields) = interval_fields(row).unwrap();
                    let end = self.seen.join(window_end(cell, &fields[40..48]));
                    if !end.is_file() {
                        atomic_write(&end, &fields[..32], false)?;
                    }
                }
                Ok(())
            })?;
        }
        if kind == Kind::Health {
            self.mark(&format!("health-day-{}", now / 86_400))?;
        }
        sync_directory(&self.seen)
    }

    fn repair(&self) -> Result<()> {
        for path in paths(&self.dir)? {
            let bytes = read_envelope(&path)?;
            let signed = wire::decode(&bytes).map_err(invalid)?;
            self.remember(signed.envelope.kind, signed.envelope.payload, signed.envelope.sent_at)?;
        }
        Ok(())
    }

    fn events(&self, identity: &Identity, events: Vec<caix_core::increments::Increment>, now: u64) -> Result<()> {
        event_payloads(&identity.key, events, Some(&self.seen), |payload| self.add(identity, Kind::Events, payload, now))
    }

    fn deliver(&self, now: impl Fn() -> u64, mut send: impl FnMut(&[u8]) -> Result<()>) -> Result<usize> {
        self.drain(&now, |bytes| {
            send(bytes)?;
            if let Err(err) = latency::record(&self.root, bytes, now()) {
                eprintln!("caix: could not record upload latency: {err}");
            }
            Ok(())
        })
    }

    fn drain(&self, now: impl Fn() -> u64, mut send: impl FnMut(&[u8]) -> Result<()>) -> Result<usize> {
        let retry = self.root.join(RETRY);
        let (failures, next) = retry_state(&self.root)?.unwrap_or_default();
        if now() < next {
            return Ok(0);
        }
        let mut sent = 0;
        for path in paths(&self.dir)? {
            let bytes = read_envelope(&path)?;
            if let Err(err) = send(&bytes) {
                // A request that never reached the inbox neither grows the backoff nor waits long for the next try.
                let (failures, delay) = if is_unreached(err.as_ref()) {
                    (failures, UNREACHED_RETRY_SECONDS)
                } else {
                    let failures = if sent == 0 { failures.saturating_add(1) } else { 1 };
                    (failures, (5 * (1u64 << failures.saturating_sub(1).min(10))).min(3600))
                };
                durable(&retry, format!("{failures} {}", now().saturating_add(delay)).as_bytes(), true)?;
                return Err(err);
            }
            fs::remove_file(path)?;
            sync_directory(&self.dir)?;
            sent += 1;
        }
        if retry.is_file() {
            fs::remove_file(retry)?;
            sync_directory(&self.root)?;
        }
        Ok(sent)
    }
}

fn unreached() -> Box<dyn std::error::Error + Send + Sync> {
    io::Error::new(io::ErrorKind::NotConnected, "inbox unreachable").into()
}

fn is_unreached(err: &(dyn std::error::Error + 'static)) -> bool {
    err.downcast_ref::<io::Error>().is_some_and(|err| err.kind() == io::ErrorKind::NotConnected)
}

fn retry_state(root: &Path) -> Result<Option<(u32, u64)>> {
    match fs::read_to_string(root.join(RETRY)) {
        Ok(value) => {
            let (failures, next) = value.split_once(' ').ok_or("invalid retry state")?;
            Ok(Some((failures.parse()?, next.parse()?)))
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

pub fn health(config: &PlatformConfig, out: Option<&Path>) -> Result<PathBuf> {
    let root = root(config);
    private_dir(&root)?;
    let _lock = open_lock(&root.join("lock"))?;
    let now = wire::now();
    let enrolled = root.join(STATE).is_file().then(|| enrollment(&root)).transpose()?;
    let since = now.saturating_sub(LOOKBACK).max(enrolled.as_ref().map_or(0, |(_, since, _)| *since));
    let collection = enrolled_config(config)?;
    let (mut report, _) = health::collect(&collection, since as f64, now as f64, &plans(&collection)?, false);
    report.upload_latency_seconds = latency::summary(&root, now);
    let path = out.map(Path::to_owned).unwrap_or_else(|| root.join("health.json"));
    write_private_file(&path, report.json().as_bytes())?;
    if let Some((_, _, key)) = enrolled {
        let identity = Identity::open(&crate::key_dir(config))?;
        if hex(&identity.key) != key {
            return Err(invalid("enrolled key changed"));
        }
        Queue::open(&root)?.add(&identity, Kind::Health, &report.encode(), now)?;
    }
    Ok(path)
}

pub fn upload(config: &PlatformConfig) -> Result<usize> {
    let root = root(config);
    private_dir(&root)?;
    let _lock = open_lock(&root.join("lock"))?;
    let (url, since, key) = enrollment(&root)?;
    let identity = Identity::open(&crate::key_dir(config))?;
    if hex(&identity.key) != key {
        return Err(invalid("enrolled key changed"));
    }
    let queue = Queue::open(&root)?;
    queue.repair()?;
    let now = wire::now();
    let collection = enrolled_config(config)?;
    let (mut report, events) = health::collect(&collection, since as f64, now as f64, &plans(&collection)?, true);
    report.upload_latency_seconds = latency::summary(&root, now);
    // Send a fresh diagnostic at most once per UTC hour during scheduled uploads.
    let hour = now / 3600;
    let marker = format!("health-{hour}");
    if !queue.seen.join(&marker).is_file() {
        queue.add(&identity, Kind::Health, &report.encode(), now)?;
        queue.mark(&marker)?;
        sync_directory(&queue.seen)?;
    }
    queue.events(&identity, events, now)?;
    queue.deliver(wire::now, |bytes| success(request(&url, "/v1/upload", Some(&wire::wrap(bytes)), None)?))
}

fn wait_for_tick_lock(root: &Path, timeout: Duration) -> Result<File> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(lock) = live::try_installation_lock(root)? {
            return Ok(lock);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("tick timed out waiting for the CAIX collection lock".into());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(250)));
    }
}

#[derive(Default)]
pub struct TickReport {
    /// Providers with observed calls or readings, and their meter reading counts.
    pub activity: BTreeMap<Provider, usize>,
    pub health_sent: bool,
}

/// A single scheduled pass. Wait for any running collector to finish.
pub fn tick(config: &PlatformConfig, update: impl FnOnce() -> Result<()>) -> Result<Option<TickReport>> {
    tick_with(config, update, wire::now, |url, bytes, timeout| {
        success(request_with_timeout(url, "/v1/upload", Some(&wire::wrap(bytes)), None, None, timeout)?)
    })
}

fn tick_with(config: &PlatformConfig, update: impl FnOnce() -> Result<()>, clock: impl Fn() -> u64,
    mut send: impl FnMut(&str, &[u8], &str) -> Result<()>,
) -> Result<Option<TickReport>> {
    let root = root(config);
    private_dir(&root)?;
    let lock = wait_for_tick_lock(&root, Duration::from_secs(120))?;
    if !root.join(STATE).try_exists()? {
        return Ok(None);
    }
    let now = clock();
    let result = tick_data(config, &root, now, &clock, |url, bytes| send(url, bytes, REQUEST_TIMEOUT));
    // A failed update check (unpublished release, offline, server error) must not make the
    // periodic job look failed: collection and upload already succeeded or failed on their own.
    if let Err(err) = update_hourly(&root, now, update) {
        eprintln!("caix: update check failed: {err}");
    }
    let checkin = prepare_checkin(config, &root, clock());
    drop(lock);
    if let Err(err) = checkin.and_then(|checkin| {
        checkin.map_or(Ok(()), |(url, bytes)| send(&url, &bytes, CHECKIN_TIMEOUT))
    }) {
        eprintln!("caix: check-in failed: {err}");
    }
    result.map(Some)
}

pub fn update_installation(config: &PlatformConfig, update: impl FnOnce() -> Result<()>) -> Result<()> {
    if !is_enrolled(config)? {
        return Err("Local-only installation. Re-run the installer to update.".into());
    }
    if config.data_dir.is_none() {
        return update();
    }
    let root = root(config);
    private_dir(&root)?;
    let _lock = open_lock(&root.join("lock"))?;
    update()
}

/// Update checks run hourly. A fix then reaches an awake machine within the hour, and one signed manifest of at
/// most 16 KiB per machine per hour is negligible load. The time is recorded only after a successful check, so a
/// failed check is retried at the next tick, not a day later. A recorded time in the future, from a clock change,
/// does not block checks.
const UPDATE_EVERY_SECONDS: u64 = 3_600;

fn update_hourly(root: &Path, now: u64, update: impl FnOnce() -> Result<()>) -> Result<()> {
    let path = root.join("update-at");
    match fs::read_to_string(&path) {
        Ok(previous) => {
            let previous = previous.trim().parse::<u64>()?;
            if previous <= now && now < previous.saturating_add(UPDATE_EVERY_SECONDS) {
                return Ok(());
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => (),
        Err(err) => return Err(err.into()),
    }
    update()?;
    durable(&path, now.to_string().as_bytes(), true)?;
    Ok(())
}

fn prepare_checkin(config: &PlatformConfig, root: &Path, now: u64) -> Result<Option<(String, Vec<u8>)>> {
    let stamp = root.join(CHECKIN_AT);
    match fs::read_to_string(&stamp) {
        Ok(last) if now < last.parse::<u64>()?.saturating_add(CHECKIN_SECONDS) => return Ok(None),
        Ok(_) => (),
        Err(err) if err.kind() == io::ErrorKind::NotFound => (),
        Err(err) => return Err(err.into()),
    }
    let (url, _, key) = enrollment(root)?;
    let identity = Identity::open(&crate::key_dir(config))?;
    if hex(&identity.key) != key {
        return Err(invalid("enrolled key changed"));
    }
    let bytes = identity.envelope(Kind::Checkin, &[], now)?;
    // Record attempts as well as successes. Liveness uses fresh check-ins, never a retry queue.
    durable(&stamp, now.to_string().as_bytes(), true)?;
    Ok(Some((url, bytes)))
}

fn tick_data(config: &PlatformConfig, root: &Path, now: u64, clock: impl Fn() -> u64,
    mut send: impl FnMut(&str, &[u8]) -> Result<()>) -> Result<TickReport>
{
    let (url, enrolled_at, key) = enrollment(root)?;
    let collection = enrolled_config(config)?;
    let config = &collection;
    let queue = Queue::open(root)?;
    queue.repair()?;
    let checkpoint = root.join("tick-at");
    let last = match fs::read_to_string(&checkpoint) {
        Ok(value) => value.parse::<u64>()?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => enrolled_at,
        Err(err) => return Err(err.into()),
    };
    let health_due = !queue.seen.join(format!("health-day-{}", now / 86_400)).is_file();
    // Include recent context for pairing and late-flushed observations. A daily
    // diagnostic covers the trailing day, including calls near UTC midnight.
    let since = last.min(now).saturating_sub(3600).max(enrolled_at);
    let since = if health_due { since.min(now.saturating_sub(86_400)).max(enrolled_at) } else { since };
    let plans = plans(config)?;
    let history = config.native_data_dir().join("history-v1");
    let claude_index = root.join(CLAUDE_SIZES);
    let codex_index = root.join(CODEX_SIZES);
    let previous_claude = fs::read(&claude_index).ok();
    let previous_codex = fs::read(&codex_index).ok();
    let mut claude_sizes = LogSizes::decode(previous_claude.as_deref().unwrap_or_default());
    let mut codex_sizes = LogSizes::decode(previous_codex.as_deref().unwrap_or_default());
    let (mut report, mut events, calls, readings) = health::indexed_snapshot(
        config, since as f64, now as f64, &plans, &mut claude_sizes, &mut codex_sizes,
    );
    let pairing = crate::history::pairing_cutoff(&history, &readings, since, last, enrolled_at)?;
    let mut complete = report.faults[8] == 0;
    if pairing < since {
        let (extended_report, extended, _, _) = health::snapshot(config, pairing as f64, now as f64, &plans, true);
        complete &= extended_report.faults[8] == 0;
        events = extended.into_iter().filter(|event| event.t_end >= since as f64).collect();
    }
    crate::history::append(&history, &calls, &readings)?;
    if health_due || !events.is_empty() {
        let identity = Identity::open(&crate::key_dir(config))?;
        if hex(&identity.key) != key {
            return Err(invalid("enrolled key changed"));
        }
        if health_due {
            report.upload_latency_seconds = latency::summary(root, now);
            queue.add(&identity, Kind::Health, &report.encode(), now)?;
        }
        queue.events(&identity, events, now)?;
    }
    // History and the outbox are durable. Retry unreadable input with the previous inventory.
    if complete {
        for (path, sizes, previous) in [
            (claude_index, claude_sizes, previous_claude),
            (codex_index, codex_sizes, previous_codex),
        ] {
            let next = sizes.encode();
            if previous.as_deref() != Some(next.as_bytes()) {
                durable(&path, next.as_bytes(), true)?;
            }
        }
    }
    durable(&checkpoint, last.max(now).to_string().as_bytes(), true)?;
    let mut summary = TickReport::default();
    for call in &calls {
        summary.activity.entry(call.provider).or_default();
    }
    for reading in &readings {
        *summary.activity.entry(reading.provider).or_default() += 1;
    }
    queue.deliver(clock, |bytes| {
        let is_health = wire::decode(bytes).is_ok_and(|signed| signed.envelope.kind == Kind::Health);
        send(&url, bytes)?;
        summary.health_sent |= is_health;
        Ok(())
    })?;
    Ok(summary)
}

/// Disable further inbox submissions and discard pending envelopes.
pub fn stop(config: &PlatformConfig) -> Result<Option<String>> {
    clear_local(config, false)
}

pub fn erase_local(config: &PlatformConfig) -> Result<()> {
    clear_local(config, true)?;
    Ok(())
}

fn clear_local(config: &PlatformConfig, erase: bool) -> Result<Option<String>> {
    let root = root(config);
    private_dir(&root)?;
    let _lock = open_lock(&root.join("lock"))?;
    let key = root.join(STATE).is_file().then(|| enrollment(&root)).transpose()?
        .map(|(_, _, key)| key).map(|key| -> Result<_> {
            let raw = unhex(key.as_bytes()).ok_or("invalid enrolled key")?;
            Ok(wire::key_id(&raw.try_into().map_err(|_| "invalid enrolled key")?))
        }).transpose()?;
    if erase {
        let _hook = open_lock(&root.join(HOOK_LOCK))?;
        durable(&root.join(WITHDRAWN), b"", true)?;
    }
    let remove = |result: io::Result<()>| match result {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    };
    remove(fs::remove_dir_all(root.join("queue")))?;
    let erase = erase || (key.is_none() && root.join(INVITE).is_file());
    let key_dir = crate::key_dir(config);
    let data = config.native_data_dir();
    if erase || config.data_dir.is_some() {
        for path in [root.join("seen"), data.join("history-v1")] {
            remove(fs::remove_dir_all(path))?;
        }
        for path in [root.join("health.json"), caix_core::default_journal(config)] {
            remove(fs::remove_file(path))?;
        }
    }
    if erase {
        remove(fs::remove_file(data.join(caix_core::CACHE_FILE)))?;
        // Established installations may keep the default identity alongside the legacy journal.
        if key_dir.starts_with(config.legacy_data_dir()) && data != config.legacy_data_dir() && config.data_dir.is_none() {
            remove(fs::remove_file(config.legacy_data_dir().join("usage-readings.jsonl")))?;
        }
    }
    for name in [RETRY, live::CURSOR, live::CODEX_CACHE, live::DEBOUNCE, CLAUDE_SIZES, CODEX_SIZES, "tick-at", "update-day", "update-at", CHECKIN_AT, INVITE, JOIN_PENDING] {
        remove(fs::remove_file(root.join(name)))?;
    }
    latency::clear(&root)?;
    if erase || config.data_dir.is_some() {
        remove(fs::remove_dir_all(key_dir))?;
    }
    remove(fs::remove_file(root.join(STATE)))?;
    sync_directory(&root)?;
    Ok(key)
}

pub fn verified(bytes: &[u8]) -> Result<wire::Signed<'_>> {
    let signed = wire::decode(bytes).map_err(invalid)?;
    let mut der = b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00".to_vec();
    der.extend(signed.envelope.key);
    crypto::verify(&der, signed.signature, signed.canonical)?;
    Ok(signed)
}

pub fn selftest() -> Result<String> {
    selftest_in(&std::env::temp_dir())
}

pub fn selftest_in(directory: &Path) -> Result<String> {
    if !directory.is_dir() {
        private_dir(directory)?;
    }
    let tmp = TempDir::new(directory, "caix-selftest")?;
    let (mut journal, events) = health::fixture(tmp.path())?;
    for event in events {
        journal.extend(wire::event(&event, &[0; 32]).ok_or("invalid synthetic event")?);
    }
    Ok(sha256_hex(&journal))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn two_mac_ticks_preserve_legacy_enrollments_through_one_signed_upgrade() {
        use crate::release::{DOWNLOAD, MAGIC, update_with};
        use caix_core::platform::OsFamily;
        use std::os::unix::fs::PermissionsExt;
        use std::sync::{Barrier, atomic::{AtomicUsize, Ordering}};

        let temp = TempDir::new(&std::env::temp_dir(), "caix-shared-upgrade").unwrap();
        let home = temp.path();
        let bin = home.join(".local/bin");
        fs::create_dir_all(&bin).unwrap();
        let executable = bin.join("caix");
        let old = b"#!/bin/sh\nprintf '%s\\n' 'caix 0.3.7'\n";
        fs::write(&executable, old).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
        let version = env!("CARGO_PKG_VERSION");
        let wire_version: [u16; 3] = version.split('.').map(|n| n.parse().unwrap()).collect::<Vec<_>>().try_into().unwrap();
        let new = format!("#!/bin/sh\nprintf '%s\\n' 'caix {version}'\n");
        let platform = format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH);
        let artifact_url = format!("{DOWNLOAD}caix-fixture");
        let manifest_url = format!("{DOWNLOAD}manifest.json");
        let body = format!("{MAGIC}\n{version}\n{platform}\t{artifact_url}\t{}\t{}\n",
            new.len(), sha256_hex(new.as_bytes()));
        let (private, public) = crypto::keypair(&home.join("release-key")).unwrap();
        let signature = crypto::sign(&private, body.as_bytes()).unwrap();
        let manifest = |signature: &[u8]| format!(r#"{{"payload":"{}","signature":"{}"}}"#,
            crypto::base64(body.as_bytes()), crypto::base64(signature)).into_bytes();
        let mut bad_signature = signature.clone();
        bad_signature[0] ^= 1;
        assert!(update_with(&executable, "0.3.7", &public, |url, _, _| {
            assert_eq!(url, manifest_url);
            Ok(manifest(&bad_signature))
        }).is_err());
        assert_eq!(fs::read(&executable).unwrap(), old);
        assert!(!bin.join("caix.previous").exists());

        let first = PlatformConfig::new(OsFamily::Macos, home.to_owned());
        let mut second = first.clone();
        second.data_dir = Some(home.join("second-account"));
        let since = 1_700_000_000;
        let now = since + 300;
        let setup = |config: &PlatformConfig, name: &str| {
            let inbox = root(config);
            private_dir(&inbox).unwrap();
            let key = Identity::open(&crate::key_dir(config)).unwrap().key;
            let mut state = format!("https://{name}.test\n{since}\n{}\n", hex(&key));
            if config.data_dir.is_some() {
                state.push_str(&format!("codex\n\n{}\n\n", home.join("codex-second").display()));
            }
            fs::write(inbox.join(STATE), &state).unwrap();
            fs::write(inbox.join("update-at"), (now - UPDATE_EVERY_SECONDS).to_string()).unwrap();
            (key, state)
        };
        let first_state = setup(&first, "default");
        let second_state = setup(&second, "second");
        let manifest = manifest(&signature);
        let artifact_requests = AtomicUsize::new(0);
        let fetch = |url: &str, _: u64, _: &Path| {
            if url == manifest_url {
                Ok(manifest.clone())
            } else {
                assert_eq!(url, artifact_url);
                artifact_requests.fetch_add(1, Ordering::Relaxed);
                Ok(new.as_bytes().to_vec())
            }
        };
        let both_ready = Barrier::new(2);
        let tick = |config: &PlatformConfig, (key, state): &([u8; 32], String)| {
            both_ready.wait();
            let mut upgraded = false;
            let mut sent = Vec::new();
            tick_with(config, || {
                upgraded = update_with(&executable, "0.3.7", &public, fetch)?.is_some();
                Ok(())
            }, || now, |url, bytes, _| {
                let row = verified(bytes)?.envelope;
                assert_eq!(url, state.lines().next().unwrap());
                assert_eq!(&row.key, key);
                assert_eq!(row.client_version, wire_version);
                sent.push(row.kind);
                Ok(())
            }).unwrap().unwrap();
            assert_eq!(sent, [Kind::Health, Kind::Checkin]);
            assert_eq!(fs::read_to_string(root(config).join(STATE)).unwrap(), *state);
            assert_eq!(fs::read_to_string(root(config).join("update-at")).unwrap(), now.to_string());
            upgraded
        };
        let upgrades = std::thread::scope(|scope| {
            let a = scope.spawn(|| tick(&first, &first_state));
            let b = scope.spawn(|| tick(&second, &second_state));
            [a.join().unwrap(), b.join().unwrap()]
        });
        assert_eq!(upgrades.into_iter().filter(|upgraded| *upgraded).count(), 1);
        assert_eq!(artifact_requests.load(Ordering::Relaxed), 1);
        assert_eq!(fs::read_to_string(&executable).unwrap(), new);
        assert_eq!(fs::read(bin.join("caix.previous")).unwrap(), old);
    }

    #[test]
    fn scoped_tick_isolates_history_keys_and_envelopes() {
        use caix_core::contracts::{ReadingJournalRecord, ReadingSource, WindowKind};
        use caix_core::platform::OsFamily;

        let temp = TempDir::new(&std::env::temp_dir(), "caix-scoped").unwrap();
        let home = temp.path();
        let default = PlatformConfig::new(OsFamily::Macos, home.to_owned());
        assert_eq!(root(&default), home.join("Library/Application Support/allowance-index/inbox"));
        assert_eq!(crate::key_dir(&default), home.join("Library/Application Support/allowance-index/keys"));
        let mut first = default.clone();
        first.data_dir = Some(home.join("first"));
        let mut second = default.clone();
        second.data_dir = Some(home.join("second"));
        second.provider_scope = ProviderScope::parse("codex").unwrap();
        second.codex_dir = Some(home.join("other-codex"));

        let base = 1_700_000_000;
        let add_journal = |config: &PlatformConfig, providers: &[Provider]| {
            let rows: Vec<_> = providers.iter().flat_map(|&provider| {
                let kind = match provider {
                    Provider::Claude => WindowKind::FiveHour,
                    Provider::Codex => WindowKind::SevenDay,
                    Provider::Antigravity => WindowKind::GeminiFiveHour,
                };
                [1, 3].map(|offset| ReadingJournalRecord::new(provider, kind, (base + offset) as f64,
                    offset as f64, Some((base + 600) as f64), ReadingSource::StatusLine).unwrap())
            }).collect();
            caix_core::journal::append_v03(&caix_core::default_journal(config), &rows).unwrap();
        };
        add_journal(&first, &[Provider::Claude, Provider::Antigravity]);
        add_journal(&second, &[Provider::Claude, Provider::Antigravity]);
        let mut legacy = default.clone();
        legacy.data_dir = Some(default.legacy_data_dir());
        add_journal(&legacy, &[Provider::Claude]);
        assert_eq!(crate::key_dir(&default), default.legacy_data_dir().join("keys"));

        let projects = first.claude_dirs().remove(0).join("projects");
        fs::create_dir_all(&projects).unwrap();
        fs::write(projects.join("fixture.jsonl"), br#"{"type":"assistant","timestamp":1700000002,"message":{"id":"fixture","model":"claude-opus-4-6","usage":{"input_tokens":100}}}
{broken claude
"#).unwrap();
        let transcripts = first.antigravity_dir().join("brain/fixture/.system_generated/logs");
        fs::create_dir_all(&transcripts).unwrap();
        fs::write(transcripts.join("transcript.jsonl"), br#"{"step_index":1,"created_at":"2023-11-14T22:13:22Z","model":"gemini-3-pro-preview","input_tokens":100}
{broken antigravity
"#).unwrap();
        let sessions = second.codex_dir.as_ref().unwrap().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let mut rollout = String::new();
        for i in [1, 3] {
            rollout.push_str(&format!(concat!(
                "{{\"type\":\"turn_context\",\"timestamp\":{},\"payload\":{{\"model\":\"gpt-6.2-sol\"}}}}\n",
                "{{\"type\":\"event_msg\",\"timestamp\":{},\"payload\":{{\"type\":\"token_count\",",
                "\"info\":{{\"last_token_usage\":{{\"input_tokens\":{i}}}}},",
                "\"rate_limits\":{{\"secondary\":{{\"window_minutes\":10080,\"used_percent\":{i},\"resets_at\":{}}}}}}}}}\n"
            ), base + i, base + i, base + 600, i = i));
        }
        fs::write(sessions.join("rollout-fixture.jsonl"), rollout).unwrap();

        let provision = |config: &PlatformConfig| {
            let root = root(config);
            private_dir(&root).unwrap();
            let identity = Identity::open(&crate::key_dir(config)).unwrap();
            let options = collection_options(config).unwrap();
            let state = format!("http://127.0.0.1:1\n{base}\n{}\n{options}", hex(&identity.key));
            durable(&root.join(STATE), state.as_bytes(), false).unwrap();
            identity.key
        };
        let first_key = provision(&first);
        let second_key = provision(&second);
        assert_ne!(first_key, second_key);
        assert!(enroll(&second, "http://127.0.0.1:1", &"00".repeat(32)).is_ok());
        second.provider_scope = ProviderScope::default();
        second.codex_dir = None;
        assert!(enroll(&second, "http://127.0.0.1:1", &"00".repeat(32)).is_err());

        for config in [&first, &second] {
            assert!(tick_data(config, &root(config), base + 300, || base + 300, |_, _| Err("offline".into())).is_err());
        }
        let mut event_count = 0;
        for path in paths(&root(&second).join("queue")).unwrap() {
            let bytes = read_envelope(&path).unwrap();
            let envelope = verified(&bytes).unwrap().envelope;
            assert_eq!(envelope.key, second_key);
            match envelope.kind {
                Kind::Health => {
                    let report = Report::decode(envelope.payload).unwrap();
                    assert_eq!(report.providers.names(), "codex");
                    assert_eq!(report.faults[6], 0);
                    assert!(report.calls > 0);
                }
                Kind::Events => wire::event_rows(envelope.payload, |event| {
                    assert!(event.starts_with(b"\x05Codex"));
                    event_count += 1;
                    Ok(())
                }).unwrap(),
                _ => panic!("unexpected envelope"),
            }
        }
        assert!(event_count > 0);
        let day = (base / 86_400).to_string();
        let history = second.native_data_dir().join("history-v1").join(&day);
        let files: Vec<_> = fs::read_dir(&history).unwrap().map(|entry| entry.unwrap().path()).collect();
        assert!(!files.is_empty());
        for file in files {
            for row in fs::read_to_string(file).unwrap().lines() {
                let provider_column = if row.starts_with("1,") { 3 } else { 2 };
                assert_eq!(row.split(',').nth(provider_column).unwrap(), (Provider::Codex as u8).to_string());
            }
        }
        assert_eq!(stop(&second).unwrap(), Some(wire::key_id(&second_key)));
        assert!(!root(&second).join(STATE).exists());
        assert!(!root(&second).join("queue").exists());
        assert!(!crate::key_dir(&second).exists());
        assert!(!history.exists());
        assert!(root(&first).join(STATE).is_file());
        assert!(!paths(&root(&first).join("queue")).unwrap().is_empty());
        assert_eq!(Identity::open(&crate::key_dir(&first)).unwrap().key, first_key);
        let first_history = first.native_data_dir().join("history-v1").join(day);
        let batches = fs::read_dir(first_history).unwrap().map(|file| fs::read_to_string(file.unwrap().path()).unwrap())
            .collect::<Vec<_>>().join("");
        for provider in [Provider::Claude, Provider::Antigravity] {
            let code = (provider as u8).to_string();
            assert!(batches.lines().any(|row| row.starts_with("1,") && row.split(',').nth(3) == Some(&code)));
        }
        assert!(caix_core::default_journal(&legacy).is_file());
    }

    #[test]
    fn tick_persists_and_queues_once() {
        use caix_core::platform::OsFamily;

        let temp = TempDir::new(&std::env::temp_dir(), "caix-tick-test").unwrap();
        let config = PlatformConfig::new(OsFamily::Linux, temp.path().to_owned());
        let root = root(&config);
        private_dir(&root).unwrap();
        let identity = Identity::open(&crate::key_dir(&config)).unwrap();
        let base = 1_700_000_000;
        durable(&root.join(STATE), format!("http://127.0.0.1:1\n{base}\n{}\n", hex(&identity.key)).as_bytes(), false).unwrap();

        let projects = config.claude_dirs()[0].join("projects");
        fs::create_dir_all(&projects).unwrap();
        let transcript = projects.join("test.jsonl");
        fs::write(&transcript, format!(r#"{{"type":"assistant","timestamp":{},"message":{{"id":"private-id","model":"claude-opus-4-6","usage":{{"input_tokens":5000,"output_tokens":200}},"content":"planted text"}}}}"#, base + 2)).unwrap();
        let rows: Vec<_> = [1, 2].into_iter().enumerate().flat_map(|(i, pct)| {
            caix_core::status::parse_hook(format!(r#"{{"rate_limits":{{"five_hour":{{"used_percentage":{pct},"resets_at":{}}}}}}}"#, base + 10000).as_bytes(),
                Provider::Claude, (base + 1 + i as u64 * 2) as f64)
        }).collect();
        caix_core::journal::append_v03(&caix_core::default_journal(&config), &rows).unwrap();

        let mut sent = Vec::new();
        let report = tick_data(&config, &root, base + 300, || base + 300, |_, bytes| {
            let envelope = wire::decode(bytes).unwrap().envelope;
            sent.push(envelope.kind);
            Ok(())
        }).unwrap();
        assert_eq!(report.activity, BTreeMap::from([(Provider::Claude, 2)]));
        assert!(report.health_sent);
        assert_eq!(sent.len(), 2);
        assert!(sent.contains(&Kind::Health) && sent.contains(&Kind::Events));
        tick_data(&config, &root, base + 600, || base + 600, |_, _| panic!("duplicate envelope")).unwrap();
        let history = config.native_data_dir().join("history-v1").join((base / 86_400).to_string());
        let files: Vec<_> = fs::read_dir(history).unwrap().map(|entry| entry.unwrap().path()).collect();
        assert_eq!(files.len(), 1);
        let batch = fs::read_to_string(&files[0]).unwrap();
        assert_eq!(batch.lines().count(), 3);
        assert!(!batch.contains("private-id") && !batch.contains("planted text"));

        tick_data(&config, &root, base + 4100, || base + 4100, |_, _| panic!("duplicate after idle")).unwrap();
        let fresh = caix_core::status::parse_hook(
            format!(r#"{{"rate_limits":{{"five_hour":{{"used_percentage":3,"resets_at":{}}}}}}}"#, base + 10000).as_bytes(),
            Provider::Claude, (base + 4200) as f64,
        );
        caix_core::journal::append_v03(&caix_core::default_journal(&config), &fresh).unwrap();
        let mut after_gap = 0;
        tick_data(&config, &root, base + 4500, || base + 4500, |_, bytes| {
            let envelope = wire::decode(bytes).unwrap().envelope;
            assert_eq!(envelope.kind, Kind::Events);
            wire::event_rows(envelope.payload, |_| { after_gap += 1; Ok(()) })?;
            Ok(())
        }).unwrap();
        assert_eq!(after_gap, 1, "a new reading pairs with the last one after idle time");
        tick_data(&config, &root, base + 4800, || base + 4800, |_, _| panic!("duplicate after idle")).unwrap();

        // A failed check is retried at the next tick; a successful one waits an hour.
        assert!(update_hourly(&root, base, || Err("offline".into())).is_err());
        update_hourly(&root, base + 300, || Ok(())).unwrap();
        update_hourly(&root, base + 600, || panic!("update checked twice within the hour")).unwrap();
        update_hourly(&root, base + 300 + UPDATE_EVERY_SECONDS, || Ok(())).unwrap();

        assert!(stop(&config).unwrap().is_some());
        assert!(!root.join(CHECKIN_AT).exists());
        fs::remove_file(transcript).unwrap();
        tick(&config, || panic!("tick ran after removal")).unwrap();
        assert!(!root.join("queue").exists());
        assert_eq!(fs::read_to_string(&files[0]).unwrap(), batch);
    }

    #[test]
    fn checkins_follow_uploads_outside_the_lock_and_never_change_backoff() {
        use caix_core::platform::OsFamily;

        let temp = TempDir::new(&std::env::temp_dir(), "caix-checkin-test").unwrap();
        let config = PlatformConfig::new(OsFamily::Linux, temp.path().to_owned());
        let root = root(&config);
        assert!(tick(&config, || panic!("a local-only install checked for an update")).unwrap().is_none());
        assert!(!root.join(CHECKIN_AT).exists());
        let identity = Identity::open(&crate::key_dir(&config)).unwrap();
        let start = 20_000 * 86_400;
        durable(&root.join(STATE), format!("https://example.test\n{start}\n{}\n", hex(&identity.key)).as_bytes(), false).unwrap();
        let mut attempts = Vec::new();
        for offset in [0, 1, 300, 899, 900, 1200, 1799, 1800] {
            let now = start + offset;
            if offset == 900 {
                durable(&root.join(RETRY), format!("2 {}", now + 60).as_bytes(), false).unwrap();
            }
            let mut health_uploaded = false;
            let report = tick_with(&config, || Ok(()), || now, |url, bytes, timeout| {
                let row = verified(bytes)?.envelope;
                assert_eq!(url, "https://example.test");
                if row.kind == Kind::Checkin {
                    assert_eq!(timeout, "5");
                    let lock = lock_file(&root.join("lock")).unwrap();
                    lock.try_lock().expect("check-in held the collection lock");
                    assert_eq!(row.key, identity.key);
                    assert_eq!(row.methods, [0; 32]);
                    assert!(row.payload.is_empty());
                    attempts.push(row.sent_at);
                    if offset == 0 {
                        assert!(health_uploaded, "check-in delayed the upload");
                        return Err("inbox rejected request (unknown_kind)".into());
                    }
                    if offset == 900 {
                        return Err("inbox rejected request (key_rate_limit)".into());
                    }
                } else {
                    assert_eq!(row.kind, Kind::Health);
                    assert_eq!(timeout, "20");
                    health_uploaded = true;
                }
                Ok(())
            }).unwrap().unwrap();
            assert!(report.activity.is_empty());
            assert_eq!(report.health_sent, offset == 0);
            assert_eq!(retry_state(&root).unwrap(), (offset == 900).then_some((2, now + 60)));
            assert!(paths(&root.join("queue")).unwrap().is_empty());
        }
        assert_eq!(attempts, [start, start + 900, start + 1800]);
    }

    #[test]
    fn tick_updates_size_indexes_and_deduplicates_grown_logs() {
        use caix_core::platform::OsFamily;
        use std::time::UNIX_EPOCH;

        let temp = TempDir::new(&std::env::temp_dir(), "caix-log-sizes").unwrap();
        let config = PlatformConfig::new(OsFamily::Linux, temp.path().to_owned());
        let root = root(&config);
        private_dir(&root).unwrap();
        let identity = Identity::open(&crate::key_dir(&config)).unwrap();
        let base = 1_700_000_000;
        fs::write(root.join(STATE), format!("http://127.0.0.1:1\n{base}\n{}\n", hex(&identity.key))).unwrap();

        let transcript = config.claude_dirs()[0].join("projects").join("test.jsonl");
        let rollout = config.codex_dirs()[0].join("sessions").join("rollout-test.jsonl");
        let mut writers = [&transcript, &rollout].map(|path| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            File::create(path).unwrap();
            File::options().append(true).open(path).unwrap()
        });
        let old = UNIX_EPOCH + Duration::from_secs(base - 60);
        let mut append = |at| {
            writeln!(&mut writers[0], concat!(
                "{{\"type\":\"assistant\",\"timestamp\":{},\"message\":",
                "{{\"id\":\"fixture-{}\",\"model\":\"claude-opus-4-6\",\"usage\":{{\"input_tokens\":5000}}}}}}"
            ), at, at).unwrap();
            writeln!(&mut writers[1], concat!(
                "{{\"type\":\"turn_context\",\"timestamp\":{},\"payload\":{{\"model\":\"gpt-6.2-sol\"}}}}\n",
                "{{\"type\":\"event_msg\",\"timestamp\":{},\"payload\":{{\"type\":\"token_count\",",
                "\"info\":{{\"last_token_usage\":{{\"input_tokens\":1000}}}}}}}}"
            ), at, at + 1).unwrap();
            for path in [&transcript, &rollout] {
                File::options().write(true).open(path).unwrap().set_modified(old).unwrap();
                assert_eq!(File::open(path).unwrap().metadata().unwrap().modified().unwrap(), old);
            }
        };
        let pass = |now| tick_data(&config, &root, now, || now, |_, _| Ok(())).unwrap();
        let check_indexes = || {
            for (path, name) in [(&transcript, CLAUDE_SIZES), (&rollout, CODEX_SIZES)] {
                let len = File::open(path).unwrap().metadata().unwrap().len();
                assert_eq!(fs::read_to_string(root.join(name)).unwrap(),
                    format!("{}\t{len}\n", hex(path.as_os_str().as_encoded_bytes())));
            }
        };
        append(base + 2);
        assert_eq!(pass(base + 300).activity.len(), 2);
        check_indexes();
        assert!(pass(base + 600).activity.is_empty());

        // The overlap deliberately includes the first two calls when the files are read again.
        append(base + 602);
        assert_eq!(pass(base + 900).activity.len(), 2);
        check_indexes();
        assert!(pass(base + 1200).activity.is_empty());
        let day = config.native_data_dir().join("history-v1").join((base / 86_400).to_string());
        let directory = fs::read_dir(day).unwrap();
        let calls = directory.map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
            .map(|batch| batch.lines().filter(|row| row.starts_with("1,")).count()).sum::<usize>();
        assert_eq!(calls, 4);
        drop(writers);
        stop(&config).unwrap();
        assert!(!root.join(CLAUDE_SIZES).exists());
        assert!(!root.join(CODEX_SIZES).exists());
    }

    #[test]
    fn tick_waits_for_another_handle_and_times_out_if_it_stays_locked() {
        use caix_core::platform::OsFamily;
        let temp = TempDir::new(&std::env::temp_dir(), "caix-tick-lock").unwrap();
        let config = PlatformConfig::new(OsFamily::Linux, temp.path().to_owned());
        let root = root(&config);
        private_dir(&root).unwrap();
        let lock = open_lock(&root.join("lock")).unwrap();
        let err = wait_for_tick_lock(&root, Duration::from_millis(20)).unwrap_err();
        assert!(err.to_string().contains("timed out"));

        let now = wire::now();
        let identity = Identity::open(&crate::key_dir(&config)).unwrap();
        fs::write(root.join(STATE), format!("http://127.0.0.1:1\n{now}\n{}\n", hex(&identity.key))).unwrap();
        // Mark today's health report queued to keep this collection pass offline.
        let queue = Queue::open(&root).unwrap();
        for day in [now / 86_400, now / 86_400 + 1] {
            queue.mark(&format!("health-day-{day}")).unwrap();
        }
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(lock);
        });
        let mut updated = false;
        let result = tick_with(&config, || {
            updated = true;
            Ok(())
        }, wire::now, |_, bytes, _| {
            assert_eq!(wire::decode(bytes).unwrap().envelope.kind, Kind::Checkin);
            Ok(())
        });
        release.join().unwrap();
        assert!(result.unwrap().unwrap().activity.is_empty());
        assert!(updated, "tick should continue after the competing handle releases the lock");
    }

    #[test]
    fn selftest_hash_is_stable() {
        const HASH: &str = "2b31b6276bd2bec41b0b427f3b392f6f38f85c0dc62f931390dc389a34f2dc9b";
        assert_eq!(selftest().unwrap(), HASH);
        assert_eq!(selftest().unwrap(), HASH);
    }

    #[test]
    fn queue_survives_failure_restart_and_backoff() {
        let temp = TempDir::new(&std::env::temp_dir(), "caix-outbox").unwrap();
        let root = temp.path();
        let queue = Queue::open(root).unwrap();
        // A deterministic unsigned fixture is enough to prove the drain never
        // modifies or drops bytes on transport failure.
        let path = queue.dir.join("pending.box");
        durable(&path, b"example", false).unwrap();
        assert!(queue.drain(|| 100, |_| Err("offline".into())).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"example");
        let queue = Queue::open(root).unwrap();
        assert_eq!(queue.drain(|| 104, |_| panic!("attempt during backoff")).unwrap(), 0);
        assert!(queue.drain(|| 105, |_| Err("offline".into())).is_err());
        assert_eq!(queue.drain(|| 114, |_| panic!("attempt during backoff")).unwrap(), 0);
        assert_eq!(queue.drain(|| 115, |bytes| {
            assert_eq!(bytes, b"example");
            Ok(())
        }).unwrap(), 1);
        assert!(!path.exists());
        assert!(!root.join(RETRY).exists());
    }

    #[test]
    fn updates_are_checked_hourly_and_a_failed_check_is_retried() {
        let temp = TempDir::new(&std::env::temp_dir(), "caix-update").unwrap();
        let root = temp.path();
        let calls = std::cell::Cell::new(0);
        let ok = || { calls.set(calls.get() + 1); Ok(()) };
        update_hourly(root, 10_000, ok).unwrap();
        update_hourly(root, 10_000 + UPDATE_EVERY_SECONDS - 1, ok).unwrap();
        assert_eq!(calls.get(), 1);
        update_hourly(root, 10_000 + UPDATE_EVERY_SECONDS, ok).unwrap();
        assert_eq!(calls.get(), 2);
        // A failed check records nothing, so the next tick tries again.
        let at = 10_000 + 2 * UPDATE_EVERY_SECONDS;
        assert!(update_hourly(root, at, || Err("offline".into())).is_err());
        update_hourly(root, at + 300, ok).unwrap();
        assert_eq!(calls.get(), 3);
        // A recorded time in the future does not block checks.
        durable(&root.join("update-at"), b"99999999", true).unwrap();
        update_hourly(root, at + 600, ok).unwrap();
        assert_eq!(calls.get(), 4);
    }

    #[test]
    fn unreachable_inbox_retries_within_a_minute_without_growing_the_backoff() {
        let temp = TempDir::new(&std::env::temp_dir(), "caix-outbox").unwrap();
        let root = temp.path();
        let queue = Queue::open(root).unwrap();
        let path = queue.dir.join("pending.box");
        durable(&path, b"example", false).unwrap();
        // Two transport failures that reached the server grow the backoff to 10 s.
        assert!(queue.drain(|| 100, |_| Err("rejected".into())).is_err());
        assert!(queue.drain(|| 105, |_| Err("rejected".into())).is_err());
        assert_eq!(retry_state(root).unwrap(), Some((2, 115)));
        // Sixteen unreachable attempts, as overnight in dark wakes, keep the count and wait only a minute each.
        let mut at = 115;
        for _ in 0..16 {
            assert!(queue.drain(|| at, |_| Err(unreached())).is_err());
            assert_eq!(retry_state(root).unwrap(), Some((2, at + UNREACHED_RETRY_SECONDS)));
            assert_eq!(queue.drain(|| at + UNREACHED_RETRY_SECONDS - 1, |_| panic!("attempt during backoff")).unwrap(), 0);
            at += UNREACHED_RETRY_SECONDS;
        }
        // The network is back: the next attempt succeeds and clears the retry state.
        assert_eq!(queue.drain(|| at, |bytes| {
            assert_eq!(bytes, b"example");
            Ok(())
        }).unwrap(), 1);
        assert!(!root.join(RETRY).exists());
        assert_eq!(fs::read(&path).err().map(|err| err.kind()), Some(io::ErrorKind::NotFound));
    }

    #[test]
    fn queue_repairs_event_markers_after_interrupted_write() {
        let temp = TempDir::new(&std::env::temp_dir(), "caix-outbox").unwrap();
        let queue = Queue::open(temp.path()).unwrap();
        let row = b"event";
        let payload = [b"\0\x05".as_slice(), row].concat();
        let mut bytes = Envelope { client_version: [0, 2, 0], methods: [0; 32], key: [0; 32],
            sent_at: 100, kind: Kind::Events, payload: &payload }.canonical().unwrap();
        bytes.extend([0; 64]);
        durable(&queue.dir.join("pending.box"), &bytes, false).unwrap();
        let marker = queue.seen.join(sha256_hex(row));
        assert!(!marker.exists());
        queue.repair().unwrap();
        assert!(marker.is_file());
    }

    #[test]
    fn origins_reject_credentials_paths_and_cleartext() {
        assert_eq!(checked_url("https://example.com///").unwrap(), "https://example.com");
        assert!(checked_url("http://127.0.0.1:8787").is_ok());
        for url in ["https://secret@example.com", "http://example.com", "https://example.com/extra",
            "https://example.com?x=y", "file:///tmp/test", "https://example.com:bad", "https://example.com\nignored"]
        {
            assert!(checked_url(url).is_err());
        }
    }
}
