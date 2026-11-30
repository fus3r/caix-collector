//! Incremental collection and the cross-process status-line trigger.
use super::*;
use caix_core::contracts::ReadingJournalRecord;
use caix_core::{Rollout, default_journal, journal, recent_rollouts, rollout_stamp};
use std::collections::HashSet;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const POLL: Duration = Duration::from_secs(2);
const IDLE_POLL: Duration = Duration::from_secs(30);
const IDLE_AFTER: Duration = Duration::from_secs(600);
pub(super) const CURSOR: &str = "push-cursor";
pub(super) const CODEX_CACHE: &str = "push-codex-cache";
pub(super) const DEBOUNCE: &str = "push-trigger-at";

#[derive(Default, PartialEq, Eq)]
struct Sources {
    journal: Option<(u64, SystemTime)>,
    rollouts: Vec<Rollout>,
}

impl Sources {
    fn observe(config: &PlatformConfig) -> Self {
        let scope = config.provider_scope;
        let journal = fs::metadata(default_journal(config)).ok()
            .and_then(|meta| Some((meta.len(), meta.modified().ok()?)));
        let rollouts = if scope.includes(Provider::Codex) { recent_rollouts(config) } else { Vec::new() };
        Self { journal, rollouts }
    }
}

#[derive(Default)]
struct Cursor {
    journal: u64,
    codex: String,
    latest: BTreeMap<(Provider, caix_core::contracts::WindowKind), ReadingJournalRecord>,
}

impl Cursor {
    fn load(path: &Path) -> Result<Self> {
        let data = match fs::read_to_string(path) {
            Ok(data) => data,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err.into()),
        };
        let mut lines = data.lines();
        let mut cursor = Self {
            journal: lines.next().ok_or("missing journal cursor")?.parse()?,
            codex: lines.next().ok_or("missing Codex cursor")?.to_owned(),
            ..Self::default()
        };
        for line in lines {
            let row = journal::decode_cursor_row(line.as_bytes()).ok_or("invalid journal cursor row")?;
            cursor.latest.insert((row.provider, row.kind), row);
        }
        Ok(cursor)
    }

    fn save(&self, path: &Path) -> Result<()> {
        let mut data = format!("{}\n{}\n", self.journal, self.codex);
        for row in self.latest.values() {
            journal::encode_cursor_row(row, &mut data);
            data.push('\n');
        }
        Ok(durable(path, data.as_bytes(), true)?)
    }
}

fn push_data(config: &PlatformConfig, root: &Path, sources: Sources, now: u64,
    clock: impl Fn() -> u64, mut send: impl FnMut(&str, &[u8]) -> Result<()>) -> Result<()>
{
    let (url, enrolled_at, key) = enrollment(root)?;
    let cursor_path = root.join(CURSOR);
    let mut cursor = Cursor::load(&cursor_path)?;
    let stamp = rollout_stamp(&sources.rollouts);
    let codex_changed = cursor.codex != stamp;
    let path = default_journal(config);
    let size = sources.journal.map_or(0, |(size, _)| size);
    let journal_changed = size != cursor.journal;
    let mut events = Vec::new();
    let history = config.native_data_dir().join("history-v1");
    if journal_changed {
        if size < cursor.journal {
            cursor.latest.clear();
        }
        let (next, fresh) = journal::tail(&path, cursor_path.is_file().then_some(cursor.journal))?;
        cursor.journal = next;
        let mut fresh: Vec<_> = fresh.into_iter().filter(|row| {
            row.at >= enrolled_at as f64 && config.provider_scope.includes(row.provider)
        }).collect();
        fresh.sort_by(|a, b| a.at.total_cmp(&b.at));
        let providers = fresh.iter().fold(0, |bits, row| bits | (1 << row.provider as u8));
        if let Some(scope) = ProviderScope::from_bits(providers) {
            let mut collection = config.clone();
            collection.provider_scope = scope;
            let endpoints: HashSet<_> = fresh.iter().map(|row| (row.provider, row.kind, row.at.to_bits())).collect();
            let mut since = now as f64;
            let mut context = Vec::new();
            for mut row in fresh.iter().copied() {
                if let Some(previous) = cursor.latest.get(&(row.provider, row.kind)).copied() {
                    // A reading below the last paired one before its reset is stale, such as a status line redrawn
                    // by an idle session. It neither starts an interval nor moves the cursor (`segments::current`).
                    if previous.at < row.at && caix_core::segments::falls(&previous, &row) {
                        continue;
                    }
                }
                since = since.min(row.at);
                if let Some(previous) = cursor.latest.get(&(row.provider, row.kind)).copied() {
                    if previous.at < row.at {
                        context.push(previous);
                        since = since.min(previous.at);
                        // The projection carries an established reset through compatible
                        // observations that omit it. Preserve that context across pushes.
                        if row.reset.is_none() && previous.used_percent <= row.used_percent {
                            row.reset = previous.reset.filter(|reset| row.at < *reset);
                        }
                    } else if previous.at > row.at {
                        // The full pass reconciles observations that arrived out of order.
                        continue;
                    }
                }
                cursor.latest.insert((row.provider, row.kind), row);
                context.push(row);
            }
            let (projected, calls) =
                health::push_snapshot(&collection, since, now as f64, &plans(&collection)?, context);
            crate::history::append(&history, &calls, &fresh)?;
            events.extend(projected.into_iter().filter(|event| {
                let cell = event.cell.split('/').collect::<Vec<_>>();
                let provider = Provider::parse(cell[0]).unwrap();
                let kind = caix_core::contracts::WindowKind::parse(cell[2]).unwrap();
                endpoints.contains(&(provider, kind, event.t_end.to_bits()))
            }));
        }
    }
    if codex_changed {
        if !sources.rollouts.is_empty() {
            let cache_path = root.join(CODEX_CACHE);
            let cached = fs::read(&cache_path).unwrap_or_default();
            let codex = health::push_codex(&sources.rollouts, &cached, enrolled_at.max(now.saturating_sub(LOOKBACK)) as f64);
            crate::history::append(&history, &codex.calls, &codex.readings)?;
            durable(&cache_path, codex.cache.as_bytes(), true)?;
            // An unreadable active rollout may recover without a visible metadata change.
            if codex.complete {
                cursor.codex = stamp;
                events.extend(codex.events);
            } else {
                cursor.codex.clear();
            }
        } else {
            cursor.codex = stamp;
        }
    }
    let queue_dir = root.join("queue");
    if !events.is_empty() || queue_dir.is_dir() && !paths(&queue_dir)?.is_empty() {
        let queue = Queue::open(root)?;
        queue.repair()?;
        if !events.is_empty() {
            let identity = Identity::open(&crate::key_dir(config))?;
            if hex(&identity.key) != key {
                return Err(invalid("enrolled key changed"));
            }
            queue.events(&identity, events, now)?;
        }
        if journal_changed || codex_changed {
            cursor.save(&cursor_path)?;
        }
        queue.deliver(clock, |bytes| send(&url, bytes))?;
    } else if journal_changed || codex_changed {
        cursor.save(&cursor_path)?;
    }
    Ok(())
}

fn poll_push(config: &PlatformConfig, root: &Path) -> Result<bool> {
    if !root.join(STATE).try_exists()? {
        return Ok(true);
    }
    let Some(_lock) = try_installation_lock(root)? else { return Ok(false); };
    if root.join(STATE).try_exists()? {
        let collection = enrolled_config(config)?;
        let sources = Sources::observe(&collection);
        push_data(&collection, root, sources, wire::now(), wire::now, |url, bytes|
            success(request(url, "/v1/upload", Some(&wire::wrap(bytes)), None)?))?;
    }
    Ok(true)
}

pub fn push(config: &PlatformConfig) -> Result<()> {
    poll_push(config, &root(config))?;
    Ok(())
}

struct Watch {
    last_change: Duration,
    seen: Option<Sources>,
    pending: bool,
}

impl Watch {
    fn observe(&mut self, now: Duration, sources: Sources) {
        if self.seen.as_ref() != Some(&sources) {
            self.last_change = now;
            self.seen = Some(sources);
            self.pending = true;
        }
    }

    fn delay(&self, now: Duration) -> Duration {
        if !self.pending && now.saturating_sub(self.last_change) >= IDLE_AFTER { IDLE_POLL } else { POLL }
    }
}

/// Size and modification time of the running executable. A signed update replaces the file at this path.
fn executable_identity(path: &Path) -> Option<(u64, SystemTime)> {
    let metadata = fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

pub fn watch(config: &PlatformConfig) -> Result<()> {
    let root = root(config);
    let collection = enrolled_config(config)?;
    let start = Instant::now();
    // The watcher exits when an update replaces its executable, so the service manager starts the new version:
    // launchd KeepAlive and systemd Restart=always relaunch it at once, and on Windows the next five-minute tick
    // starts the stopped watch task. Without this, the watcher ran the old code until the next login.
    let executable = std::env::current_exe().ok();
    let identity = executable.as_deref().and_then(executable_identity);
    let mut watch = Watch { last_change: Duration::ZERO, seen: None, pending: false };
    while root.join(STATE).try_exists()? {
        let sources = Sources::observe(&collection);
        watch.observe(start.elapsed(), sources);
        // Retry with the existing backoff even if the providers go quiet after a failed send.
        let retry_due = retry_state(&root).ok().flatten().is_some_and(|(_, next)| wire::now() >= next);
        if watch.pending || retry_due {
            match poll_push(config, &root) {
                Ok(done) => watch.pending = !done,
                Err(err) => {
                    // A transport failure already persisted the cursor and scheduled its retry.
                    watch.pending = retry_state(&root).ok().flatten().is_none();
                    eprintln!("caix: watch push failed: {err}");
                }
            }
        }
        if identity.is_some() && executable.as_deref().and_then(executable_identity) != identity {
            eprintln!("caix: the executable was updated; exiting so the new version starts");
            return Ok(());
        }
        std::thread::sleep(watch.delay(start.elapsed()));
    }
    Ok(())
}

/// The gate serializes hook invocations while they check and reserve a spawn.
pub fn trigger_claude(config: &PlatformConfig, spawn: impl FnOnce() -> io::Result<()>) -> Result<()> {
    let root = root(config);
    if !root.join(STATE).try_exists()? || !enrolled_config(config)?.provider_scope.includes(Provider::Claude) {
        return Ok(());
    }
    trigger(&root, SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(), spawn)
}

fn trigger(root: &Path, now: u128, spawn: impl FnOnce() -> io::Result<()>) -> Result<()> {
    let Some(_gate) = try_lock(&root.join("push-trigger-lock"))? else { return Ok(()); };
    let path = root.join(DEBOUNCE);
    if let Ok(at) = fs::read_to_string(&path)
        && at.parse::<u128>().is_ok_and(|at| now >= at && now - at < POLL.as_millis()) {
        return Ok(());
    }
    let Some(_lock) = try_installation_lock(root)? else { return Ok(()); };
    if root.join(STATE).try_exists()? {
        // The cooldown is advisory after restart, so the hook need not sync it to disk.
        let mut stamp = lock_file(&path)?;
        stamp.set_len(0)?;
        write!(stamp, "{now}")?;
        // The child also takes the inbox lock. Release it before spawning so it can run immediately.
        drop(_lock);
        spawn()?;
    }
    Ok(())
}

pub(super) fn try_lock(path: &Path) -> Result<Option<File>> {
    let lock = lock_file(path)?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(err) => Err(io::Error::from(err).into()),
    }
}

pub(super) fn try_installation_lock(root: &Path) -> Result<Option<File>> {
    try_lock(&root.join("lock"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use caix_core::contracts::{ReadingSource, WindowKind};
    use caix_core::platform::OsFamily;

    const BASE: u64 = 1_700_000_000;

    fn installation(home: &Path, scope: &str) -> (PlatformConfig, PathBuf) {
        let mut config = PlatformConfig::new(OsFamily::Linux, home.to_owned());
        config.data_dir = Some(home.join("custom"));
        config.provider_scope = ProviderScope::parse(scope).unwrap();
        config.codex_dir = Some(home.join("codex"));
        let root = root(&config);
        private_dir(&root).unwrap();
        let identity = Identity::open(&crate::key_dir(&config)).unwrap();
        let options = collection_options(&config).unwrap();
        durable(&root.join(STATE), format!("http://127.0.0.1:1\n{BASE}\n{}\n{options}",
            hex(&identity.key)).as_bytes(), false).unwrap();
        (config, root)
    }

    fn add_reading(config: &PlatformConfig, seconds: u64, used: f64) {
        let row = ReadingJournalRecord::new(Provider::Claude, WindowKind::FiveHour, (BASE + seconds) as f64,
            used, Some((BASE + 1000) as f64), ReadingSource::StatusLine).unwrap();
        journal::append_v03(&default_journal(config), &[row]).unwrap();
    }

    fn rollout(seconds: u64, used: u64) -> String {
        let at = BASE + seconds;
        let reset = BASE + 1000;
        format!(concat!(
            "{{\"type\":\"turn_context\",\"timestamp\":{at},\"payload\":{{\"model\":\"gpt-6.2-sol\"}}}}\n",
            "{{\"type\":\"event_msg\",\"timestamp\":{at},\"payload\":{{\"type\":\"token_count\",",
            "\"info\":{{\"last_token_usage\":{{\"input_tokens\":100}}}},",
            "\"rate_limits\":{{\"secondary\":{{\"window_minutes\":10080,\"used_percent\":{used},\"resets_at\":{reset}}}}}}}}}\n"
        ), at = at, used = used, reset = reset)
    }

    #[test]
    fn push_and_tick_share_interval_markers_and_push_resumes_at_the_journal_cursor() {
        let temp = TempDir::new(&std::env::temp_dir(), "caix-push").unwrap();
        let (config, root) = installation(temp.path(), "claude");
        let mut received = Vec::new();
        let mut windows = HashSet::new();
        let mut receive = |_: &str, bytes: &[u8]| {
            let envelope = verified(bytes)?.envelope;
            if envelope.kind == Kind::Events {
                wire::event_rows(envelope.payload, |row| {
                    received.push(interval_marker(row).unwrap());
                    windows.insert(<[u8; 32]>::try_from(&interval_fields(row).unwrap().1[..32]).unwrap());
                    Ok(())
                })?;
            }
            Ok(())
        };
        let fast = |n, send: &mut dyn FnMut(&str, &[u8]) -> Result<()>| {
            push_data(&config, &root, Sources::observe(&config), BASE + n, || BASE + n, send).unwrap();
        };
        add_reading(&config, 1, 1.0);
        add_reading(&config, 3, 3.0);
        fast(4, &mut receive);
        let before = fs::read(root.join(CURSOR)).unwrap();
        fast(5, &mut |_, _| panic!("unchanged push sent an envelope"));
        assert_eq!(fs::read(root.join(CURSOR)).unwrap(), before);
        add_reading(&config, 7, 4.0);
        tick_data(&config, &root, BASE + 8, || BASE + 8, &mut receive).unwrap();
        fast(10, &mut |_, _| panic!("push resent an interval from tick"));
        add_reading(&config, 12, 5.0);
        fast(13, &mut receive);
        tick_data(&config, &root, BASE + 14, || BASE + 14, |_, _| panic!("tick resent an interval")).unwrap();
        assert_eq!(received.len(), 3);
        assert_eq!(received.iter().collect::<HashSet<_>>().len(), 3);
        assert_eq!(windows.len(), 1, "push and tick keep one pseudonym across the window");
        assert_eq!(latency::summary(&root, BASE + 86_400), Some([1, 1]));
    }

    #[test]
    fn a_stale_reading_moves_neither_the_push_cursor_nor_the_meter() {
        let temp = TempDir::new(&std::env::temp_dir(), "caix-push-stale").unwrap();
        let (config, root) = installation(temp.path(), "claude");
        let mut deltas = Vec::new();
        let mut receive = |_: &str, bytes: &[u8]| {
            let envelope = verified(bytes)?.envelope;
            if envelope.kind == Kind::Events {
                wire::event_rows(envelope.payload, |row| {
                    let (cell, _) = interval_fields(row).unwrap();
                    deltas.push(row[cell.len() + 48]);
                    Ok(())
                })?;
            }
            Ok(())
        };
        let fast = |n, send: &mut dyn FnMut(&str, &[u8]) -> Result<()>| {
            push_data(&config, &root, Sources::observe(&config), BASE + n, || BASE + n, send).unwrap();
        };
        add_reading(&config, 1, 1.0);
        add_reading(&config, 3, 3.0);
        fast(4, &mut receive);
        let before = fs::read_to_string(root.join(CURSOR)).unwrap();
        // An idle session redraws the 1% it last saw.
        add_reading(&config, 5, 1.0);
        fast(6, &mut |_, _| panic!("a stale reading sent an interval"));
        let after = fs::read_to_string(root.join(CURSOR)).unwrap();
        assert_eq!(before.lines().skip(1).collect::<Vec<_>>(), after.lines().skip(1).collect::<Vec<_>>(),
            "only the journal offset moves");
        add_reading(&config, 7, 4.0);
        fast(8, &mut receive);
        tick_data(&config, &root, BASE + 9, || BASE + 9, &mut receive).unwrap();
        assert_eq!(deltas, [2, 1], "1% to 3% and 3% to 4%; the tick finds the same intervals");
    }

    #[test]
    fn scope_limits_watch_and_push_and_codex_reuses_unchanged_rollout_context() {
        let temp = TempDir::new(&std::env::temp_dir(), "caix-watch-scope").unwrap();
        let (config, root) = installation(temp.path(), "codex");
        let sources = || Sources::observe(&enrolled_config(&config).unwrap());
        let mut watch = Watch { last_change: Duration::ZERO, seen: Some(sources()), pending: false };
        add_reading(&config, 1, 1.0);
        add_reading(&config, 3, 3.0);
        watch.observe(Duration::from_secs(2), sources());
        assert!(watch.pending, "the shared journal grew");
        push_data(&config, &root, sources(), BASE + 4, || BASE + 4, |_, _| panic!("Claude is excluded")).unwrap();
        assert!(!config.native_data_dir().join("history-v1").exists());

        let sessions = config.codex_dir.as_ref().unwrap().join("sessions/2023/11/14");
        fs::create_dir_all(&sessions).unwrap();
        let first = sessions.join("rollout-a.jsonl");
        fs::write(&first, rollout(5, 5)).unwrap();
        let selected = sources();
        let claude_only = PlatformConfig { provider_scope: ProviderScope::parse("claude").unwrap(), ..config.clone() };
        assert!(Sources::observe(&claude_only).rollouts.is_empty());
        assert_eq!(selected.rollouts.len(), 1);
        assert!(selected.journal.is_some());
        push_data(&config, &root, selected, BASE + 6, || BASE + 6, |_, _| panic!("one reading")).unwrap();

        let second = sessions.join("rollout-b.jsonl");
        fs::write(&second, rollout(7, 7)).unwrap();
        let selected = sources();
        assert_eq!(selected.rollouts.len(), 2);
        fs::remove_file(&first).unwrap(); // Only the numeric cache can supply the predecessor.
        let mut received = 0;
        push_data(&config, &root, selected, BASE + 9, || BASE + 10, |_, bytes| {
            let envelope = verified(bytes)?.envelope;
            assert_eq!(envelope.sent_at, BASE + 9);
            wire::event_rows(envelope.payload, |row| {
                assert!(row.starts_with(b"\x05Codex"));
                received += 1;
                Ok(())
            })?;
            Ok(())
        }).unwrap();
        assert_eq!(received, 1);
        assert_eq!(latency::summary(&root, BASE + 86_400), Some([3, 3]));
        assert!(!root.join(DEBOUNCE).exists());
        trigger_claude(&config, || panic!("Claude excluded")).unwrap();
    }

    #[test]
    fn executable_identity_changes_when_the_file_is_replaced() {
        let temp = TempDir::new(&std::env::temp_dir(), "caix-exe").unwrap();
        let path = temp.path().join("caix");
        fs::write(&path, b"old binary").unwrap();
        let before = executable_identity(&path);
        assert!(before.is_some());
        // An update writes a new file and renames it over the old one.
        let staged = temp.path().join("caix.new");
        fs::write(&staged, b"new binary, longer").unwrap();
        fs::rename(&staged, &path).unwrap();
        assert_ne!(executable_identity(&path), before);
        assert_eq!(executable_identity(&temp.path().join("missing")), None);
    }

    #[test]
    fn watch_resumes_fast_polling_on_file_growth() {
        let temp = TempDir::new(&std::env::temp_dir(), "caix-watch-time").unwrap();
        let (config, _) = installation(temp.path(), "claude");
        let mut watch = Watch { last_change: Duration::ZERO, seen: None, pending: false };
        let observe = |watch: &mut Watch, seconds| watch.observe(Duration::from_secs(seconds), Sources::observe(&config));
        let delay = |watch: &Watch, seconds| watch.delay(Duration::from_secs(seconds));
        observe(&mut watch, 0);
        assert!(watch.pending);
        watch.pending = false;
        observe(&mut watch, 599);
        assert_eq!(delay(&watch, 599), POLL);
        observe(&mut watch, 600);
        assert_eq!(delay(&watch, 600), IDLE_POLL);
        add_reading(&config, 1, 1.0);
        observe(&mut watch, 630);
        assert!(watch.pending);
        assert_eq!(delay(&watch, 630), POLL);
        watch.pending = false;
        assert_eq!(delay(&watch, 1229), POLL);
        assert_eq!(delay(&watch, 1230), IDLE_POLL);
    }

    #[test]
    fn trigger_debounces_per_installation_and_skips_a_competing_pass() {
        let temp = TempDir::new(&std::env::temp_dir(), "caix-push-gate").unwrap();
        let (config, root) = installation(temp.path(), "claude");
        let mut count = 0;
        trigger(&root, 1000, || {
            count += 1;
            trigger(&root, 3000, || panic!("trigger gate was held")).unwrap();
            Ok(())
        }).unwrap();
        trigger(&root, 2999, || panic!("trigger was debounced")).unwrap();
        let lock = open_lock(&root.join("lock")).unwrap();
        trigger(&root, 3000, || panic!("upload in flight")).unwrap();
        assert!(!poll_push(&config, &root).unwrap());
        drop(lock);
        trigger(&root, 3000, || { count += 1; Ok(()) }).unwrap();
        assert_eq!(count, 2);
    }
}
