use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead};
use std::path::Path;
use std::time::UNIX_EPOCH;

pub(crate) fn for_lines(mut reader: impl BufRead, mut visit: impl FnMut(&[u8])) -> io::Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            return Ok(());
        }
        visit(&line);
    }
}

pub(crate) fn walk(dir: &Path, visit: &mut impl FnMut(&fs::DirEntry)) {
    let Ok(entries) = fs::read_dir(dir) else { return; };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    entries.sort_unstable_by_key(fs::DirEntry::file_name);
    for entry in entries {
        if let Ok(kind) = entry.file_type() {
            if kind.is_dir() {
                walk(&entry.path(), visit);
            } else if kind.is_file() {
                visit(&entry);
            }
        }
    }
}

// Windows directory entries can retain stale sizes and write times for open logs.
pub(crate) fn log_metadata(path: &Path) -> io::Result<fs::Metadata> {
    #[cfg(windows)]
    return fs::File::open(path)?.metadata();
    #[cfg(not(windows))]
    fs::metadata(path)
}

const LOG_LOOKBACK: f64 = 7.0 * 86_400.0;

/// A local inventory of path bytes and lengths. Record lengths before parsing so
/// that an append during the pass remains detectable on the next pass.
#[derive(Default)]
pub struct LogSizes {
    previous: BTreeMap<Vec<u8>, u64>,
    observed: BTreeMap<Vec<u8>, u64>,
}

impl LogSizes {
    pub fn decode(bytes: &[u8]) -> Self {
        let previous = bytes.split(|&byte| byte == b'\n').filter_map(|row| {
            let mut fields = row.splitn(2, |&byte| byte == b'\t');
            let (path, size) = (fields.next()?, fields.next()?);
            Some((crate::inbox::unhex(path)?, std::str::from_utf8(size).ok()?.parse().ok()?))
        }).collect();
        Self { previous, observed: BTreeMap::new() }
    }

    pub fn encode(&self) -> String {
        use std::fmt::Write as _;
        let mut output = String::new();
        for (path, size) in &self.observed {
            writeln!(output, "{}\t{size}", crate::inbox::hex(path)).unwrap();
        }
        output
    }
}

pub(crate) fn modified_seconds(meta: &fs::Metadata) -> Option<f64> {
    meta.modified().ok().and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .map(|at| at.as_secs_f64())
}

pub(crate) fn select_log(path: &Path, meta: &fs::Metadata, cutoff: f64, sizes: Option<&mut LogSizes>) -> bool {
    let modified = modified_seconds(meta);
    if modified.is_some_and(|at| at < cutoff - LOG_LOOKBACK) {
        return false;
    }
    let changed = sizes.is_none_or(|sizes| {
        let path = path.as_os_str().as_encoded_bytes();
        let size = meta.len();
        sizes.observed.insert(path.to_vec(), size);
        sizes.previous.get(path) != Some(&size)
    });
    changed || modified.is_none_or(|at| at >= cutoff)
}
