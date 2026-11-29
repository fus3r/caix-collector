//! Rebuildable per-file cache. Every field on disk is a number, a boolean or null.
use crate::claude::{self, Revision};
use crate::codex::{self, Meter};
use crate::contracts::{Call, EFFORTS, Provider};
use crate::disk::walk;
use crate::json::Value;
use crate::platform::PlatformConfig;
use crate::pricing::{Model, PRICE_TABLE};
use crate::sha256::digest64;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, atomic::{AtomicU64, Ordering}, mpsc};
use std::thread;
use std::time::UNIX_EPOCH;

pub const CACHE_FILE: &str = "scan-cache.v1.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Kind { Claude, Codex }

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct Key {
    path_hash: u64,
    len: u64,
    sec: i64,
    nanos: u32,
    kind: Kind,
}

impl Key {
    fn new(path: &Path, meta: &Metadata, kind: Kind) -> Option<Self> {
        let (sec, nanos) = mtime(meta)?;
        Some(Self { path_hash: digest64(path.as_os_str().as_encoded_bytes()), len: meta.len(), sec, nanos, kind })
    }
}

fn mtime(meta: &Metadata) -> Option<(i64, u32)> {
    let modified = meta.modified().ok()?;
    let nanos = match modified.duration_since(UNIX_EPOCH) {
        Ok(value) => value.as_nanos() as i128,
        Err(error) => -(error.duration().as_nanos() as i128),
    };
    Some((nanos.div_euclid(1_000_000_000) as i64, nanos.rem_euclid(1_000_000_000) as u32))
}

enum Summary {
    Claude(Vec<Revision>),
    Codex(Vec<Call>, Vec<Meter>),
}

pub(crate) fn read_timestamp(value: Value<'_>) -> Option<f64> {
    value.number().filter(|at| (-62_135_596_800.0..253_402_300_800.0).contains(at))
}

pub(crate) fn read_call(row: Value<'_>) -> Option<Call> {
    let [at, model, usd, unpriced, flags, effort] = row.tuple()?;
    let model = model.unsigned().filter(|n| *n <= PRICE_TABLE.len() as u64)? as u8;
    let effort = effort.unsigned().filter(|n| *n < EFFORTS.len() as u64)? as u8;
    let flags = flags.unsigned().filter(|n| *n <= 3)?;
    Some(Call { counts: [0; 5], reasoning: 0, at: read_timestamp(at)?, model: Model(model), usd: usd.number().filter(|n| *n >= 0.0 && *n <= 1e18)?,
        unpriced: unpriced.unsigned()?, fast: flags & 1 != 0, long: flags & 2 != 0, effort })
}

pub(crate) fn read_meter(row: Value<'_>) -> Option<Meter> {
    let [at, pct, reset, plan] = row.tuple()?;
    Some(Meter { at: read_timestamp(at)?, pct: pct.number().filter(|p| (0.0..=100.0).contains(p))?,
        reset: if reset.absent() { None } else { Some(read_timestamp(reset)?) },
        plan: *Provider::Codex.plans().get(usize::try_from(plan.unsigned()?).ok()?)? })
}

fn read_summary(row: Value<'_>) -> Option<(Key, Summary)> {
    let [path_hash, len, sec, nanos, kind, calls, meters] = row.tuple()?;
    if !calls.is_array() || !meters.is_array() {
        return None;
    }
    let kind = match kind.unsigned()? { 0 => Kind::Claude, 1 => Kind::Codex, _ => return None };
    let key = Key { path_hash: path_hash.unsigned()?, len: len.unsigned()?, sec: sec.signed()?,
        nanos: nanos.unsigned().filter(|n| *n < 1_000_000_000)? as u32, kind };
    let summary = match kind {
        Kind::Claude => Summary::Claude(calls.items().map(|row| {
            let [id, output, total, call] = row.tuple()?;
            Some(Revision { id: if id.absent() { None } else { Some(id.unsigned()?) },
                output: output.unsigned()?, total: total.unsigned()?, call: read_call(call)? })
        }).collect::<Option<_>>()?),
        Kind::Codex => Summary::Codex(calls.items().map(read_call).collect::<Option<_>>()?,
            meters.items().map(read_meter).collect::<Option<_>>()?),
    };
    Some((key, summary))
}

fn load(path: &Path) -> HashMap<Key, Summary> {
    let Ok(raw) = fs::read(path) else { return HashMap::new(); };
    let Some([version, rows]) = Value::parse(&raw).and_then(Value::tuple) else { return HashMap::new(); };
    if version.unsigned() != Some(1) { return HashMap::new(); }
    rows.items().filter_map(read_summary).collect()
}

pub(crate) fn write_call(out: &mut String, call: Call) {
    let flags = u8::from(call.fast) | (u8::from(call.long) << 1);
    write!(out, "[{},{},{},{},{},{}]", call.at, call.model.0, call.usd, call.unpriced, flags, call.effort).unwrap();
}

fn save(path: &Path, mut rows: Vec<(Key, Summary)>) -> std::io::Result<()> {
    static NONCE: AtomicU64 = AtomicU64::new(0);
    if rows.is_empty() { return Ok(()); }
    rows.sort_unstable_by_key(|row| row.0);
    let parent = path.parent().unwrap();
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(".scan-cache.{}.{}.tmp", std::process::id(), NONCE.fetch_add(1, Ordering::Relaxed)));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&temp)?;
    let result = (|| {
        file.write_all(b"[1,[\n")?;
        let mut out = String::new();
        for (index, (key, summary)) in rows.into_iter().enumerate() {
            out.clear();
            if index != 0 { out.push_str(",\n"); }
            write!(out, "[{},{},{},{},{},[", key.path_hash, key.len, key.sec, key.nanos, key.kind as u8).unwrap();
            match summary {
                Summary::Claude(calls) => {
                    for (i, row) in calls.into_iter().enumerate() {
                        if i != 0 { out.push(','); }
                        out.push('[');
                        match row.id {
                            Some(id) => write!(out, "{id}").unwrap(),
                            None => out.push_str("null"),
                        }
                        write!(out, ",{},{},", row.output, row.total).unwrap();
                        write_call(&mut out, row.call);
                        out.push(']');
                    }
                    out.push_str("],[]]");
                }
                Summary::Codex(calls, meters) => {
                    for (i, call) in calls.into_iter().enumerate() {
                        if i != 0 { out.push(','); }
                        write_call(&mut out, call);
                    }
                    out.push_str("],[");
                    for (i, meter) in meters.into_iter().enumerate() {
                        if i != 0 { out.push(','); }
                        write!(out, "[{},{},", meter.at, meter.pct).unwrap();
                        match meter.reset {
                            Some(reset) => write!(out, "{reset}").unwrap(),
                            None => out.push_str("null"),
                        }
                        let plan = Provider::Codex.plans().iter().position(|p| *p == meter.plan).unwrap_or_default();
                        write!(out, ",{plan}]").unwrap();
                    }
                    out.push_str("]]");
                }
            }
            file.write_all(out.as_bytes())?;
        }
        file.write_all(b"\n]]\n")
    })();
    drop(file);
    let result = result.and_then(|_| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

enum Input {
    Plain(File),
    Compressed(PathBuf),
}

struct Job {
    sequence: usize,
    kind: Kind,
    key: Option<Key>,
    input: Input,
}

struct Done {
    sequence: usize,
    key: Option<Key>,
    summary: Summary,
    fresh: bool,
}

impl Job {
    fn read(self) -> Option<Done> {
        let (summary, unchanged) = match self.input {
            Input::Plain(file) => {
                let reader = BufReader::with_capacity(64 * 1024, &file);
                let summary = match self.kind {
                    Kind::Claude => Summary::Claude(claude::collect(reader).ok()?),
                    Kind::Codex => {
                        let (calls, meters) = codex::collect(reader).ok()?;
                        Summary::Codex(calls, meters)
                    }
                };
                (summary, self.key.zip(file.metadata().ok()).is_some_and(|(key, meta)| {
                    key.len == meta.len() && mtime(&meta) == Some((key.sec, key.nanos))
                }))
            }
            Input::Compressed(path) => {
                let (calls, meters) = codex::collect(crate::compressed::open(&path).ok()?).ok()?;
                let unchanged = self.key.zip(crate::disk::log_metadata(&path).ok())
                    .is_some_and(|(key, meta)| Key::new(&path, &meta, self.kind) == Some(key));
                (Summary::Codex(calls, meters), unchanged)
            }
        };
        Some(Done { sequence: self.sequence, key: self.key.filter(|_| unchanged), summary, fresh: true })
    }
}

pub(crate) struct Collected {
    pub claude: Vec<Call>,
    pub codex: Vec<Call>,
    pub meters: Vec<Meter>,
    pub cache_hits: usize,
    pub skipped_compressed: usize,
}

pub(crate) fn scan(
    config: &PlatformConfig, data: &Path, use_cache: bool, claude_cutoff: Option<f64>, codex_cutoff: Option<f64>,
) -> Collected {
    let path = data.join(CACHE_FILE);
    if use_cache {
        collect(config, &path, load(&path), use_cache, claude_cutoff, codex_cutoff)
    } else {
        collect(config, &path, HashMap::new(), use_cache, claude_cutoff, codex_cutoff)
    }
}

fn collect(
    config: &PlatformConfig, cache_path: &Path, mut cached: HashMap<Key, Summary>, use_cache: bool,
    claude_cutoff: Option<f64>, codex_cutoff: Option<f64>,
) -> Collected {
    let workers = thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 8));
    let failed_compressed = std::sync::atomic::AtomicUsize::new(0);
    let mut sequence = 0;
    let mut rows = Vec::new();

    let (send, recv) = mpsc::sync_channel::<Job>(workers * 2);
    let recv = Mutex::new(recv);
    thread::scope(|scope| {
        let handles: Vec<_> = (0..workers).map(|_| {
            let failed_compressed = &failed_compressed;
            let recv = &recv;
            scope.spawn(move || {
                let mut done = Vec::new();
                loop {
                    let job = recv.lock().unwrap().recv();
                    let Ok(job) = job else { break; };
                    let compressed = matches!(job.input, Input::Compressed(_));
                    let result = job.read();
                    if compressed && result.is_none() {
                        failed_compressed.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    }
                    done.extend(result);
                }
                done
            })
        }).collect();

        let mut dirs = Vec::new();
        if config.provider_scope.includes(crate::contracts::Provider::Claude) {
            dirs.extend(config.claude_dirs().into_iter().map(|d| (d.join("projects"), Kind::Claude)));
        }
        if config.provider_scope.includes(crate::contracts::Provider::Codex) {
            dirs.extend(config.codex_dirs().into_iter().flat_map(|d| {
                [(d.join("archived_sessions"), Kind::Codex), (d.join("sessions"), Kind::Codex)]
            }));
        }
        dirs.sort_unstable();
        dirs.dedup();
        for (base, kind) in dirs {
            walk(&base, &mut |entry| {
                let name = entry.file_name();
                let name = name.as_encoded_bytes();
                let compressed = kind == Kind::Codex && name.ends_with(b".jsonl.zst");
                if name.windows(7).any(|part| part == b".local.")
                    || (kind == Kind::Codex && !name.starts_with(b"rollout-")) || (!name.ends_with(b".jsonl") && !compressed) {
                    return;
                }
                let path = entry.path();
                let Ok(meta) = crate::disk::log_metadata(&path) else { return; };
                let key = Key::new(&path, &meta, kind);
                if codex_cutoff.is_some_and(|cutoff| !crate::disk::select_log(&path, &meta, cutoff, None)) {
                    return;
                }
                sequence += 1;
                if let Some((key, summary)) = key.and_then(|key| cached.remove(&key).map(|summary| (key, summary))) {
                    rows.push(Done { sequence, key: Some(key), summary, fresh: false });
                    return;
                }
                let input = if compressed {
                    Input::Compressed(path)
                } else {
                    let Ok(file) = File::open(path) else { return; };
                    Input::Plain(file)
                };
                let _ = send.send(Job { sequence, key, kind, input });
            });
        }
        drop(send);
        for handle in handles {
            rows.extend(handle.join().unwrap());
        }
    });
    rows.sort_unstable_by_key(|row| row.sequence);
    let cache_hits = rows.iter().filter(|row| !row.fresh).count();
    let dirty = use_cache && rows.iter().any(|row| row.fresh && row.key.is_some());
    let mut to_save = Vec::new();
    let mut revisions = Vec::new();
    let mut codex_summaries = Vec::new();
    for row in rows {
        match row.summary {
            Summary::Claude(calls) => {
                if let Some(key) = row.key.filter(|_| dirty) {
                    revisions.extend_from_slice(&calls);
                    to_save.push((key, Summary::Claude(calls)));
                } else {
                    revisions.extend(calls);
                }
            }
            Summary::Codex(calls, meters) => {
                if let Some(key) = row.key.filter(|_| dirty) {
                    codex_summaries.push((calls.clone(), meters.clone()));
                    to_save.push((key, Summary::Codex(calls, meters)));
                } else {
                    codex_summaries.push((calls, meters));
                }
            }
        }
    }
    if dirty {
        let _ = save(cache_path, to_save);
    }
    let claude = claude::merge(revisions, claude_cutoff);
    let (codex, meters) = codex::merge(codex_summaries, codex_cutoff);
    Collected { claude, codex, meters, cache_hits, skipped_compressed: failed_compressed.into_inner() }
}
