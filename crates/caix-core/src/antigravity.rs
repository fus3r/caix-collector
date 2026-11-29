//! Passive usage projection for owner-launched Antigravity sessions.
use crate::contracts::{Call, effort};
use crate::disk::for_lines;
use crate::json::Value;
use crate::pricing::Model;
use crate::sha256::identifier;
use crate::time::parse_iso;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

fn transcripts(root: &Path) -> impl Iterator<Item = (u64, PathBuf)> {
    fs::read_dir(root.join("brain"))
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let session = identifier(entry.file_name().as_encoded_bytes())?;
            if !entry.file_type().ok()?.is_dir() {
                return None;
            }
            let logs = entry.path().join(".system_generated/logs");
            ["transcript_full.jsonl", "transcript.jsonl"]
                .map(|name| logs.join(name))
                .into_iter()
                .find(|path| path.is_file())
                .map(|path| (session, path))
        })
}

pub(crate) fn has_transcripts(root: &Path) -> bool {
    transcripts(root).next().is_some()
}

fn model_and_effort(raw: &[u8]) -> (Model, u8) {
    let mut parts = raw.rsplitn(2, |&byte| byte == b'-');
    match (parts.next(), parts.next()) {
        (Some(suffix @ (b"low" | b"medium" | b"high" | b"xhigh" | b"max")), Some(model)) => {
            (Model::of(model), effort(suffix))
        }
        _ => (Model::of(raw), 0),
    }
}

fn parse(row: Value<'_>) -> Result<Option<(u64, Call)>, ()> {
    let [step, at, model, input, output, read] = row.fields([
        b"step_index", b"created_at", b"model", b"input_tokens", b"output_tokens", b"cache_read_tokens",
    ]).ok_or(())?;
    // Checkpoints include token totals but have no model ID.
    if model.absent() || model.bytes() == Some(b"") {
        return Ok(None);
    }
    let raw_model = model.bytes().ok_or(())?;
    let step = step.unsigned().ok_or(())?;
    let at = at.bytes().and_then(parse_iso).ok_or(())?;
    let counts = [input.tokens(), output.tokens(), 0, 0, read.tokens()];
    if counts == [0; 5] {
        return Ok(None);
    }
    let (model, effort) = model_and_effort(raw_model);
    Ok(Some((step, Call::price(at, model, counts, false, false, effort))))
}

pub(crate) fn collect(root: &Path, cutoff: Option<f64>) -> Vec<Call> {
    collect_diagnostics(root, cutoff).0
}

#[derive(Default)]
pub(crate) struct Diagnostics {
    pub json: u64,
    pub fields: u64,
    pub unreadable: u64,
    pub duplicates: u64,
}

pub(crate) fn collect_diagnostics(root: &Path, cutoff: Option<f64>) -> (Vec<Call>, Diagnostics) {
    let mut steps = BTreeMap::new();
    let mut faults = Diagnostics::default();
    for (session, path) in transcripts(root) {
        let modified = fs::metadata(&path).ok().and_then(|meta| meta.modified().ok())
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok()).map(|at| at.as_secs_f64());
        if cutoff.zip(modified).is_some_and(|(cutoff, modified)| modified < cutoff) {
            continue;
        }
        let read = File::open(path).and_then(|file| for_lines(BufReader::new(file), |raw| {
            if raw.trim_ascii().is_empty() {
                return;
            }
            let Some(row) = Value::parse(raw) else {
                faults.json += 1;
                return;
            };
            match parse(row) {
                Ok(Some((step, call))) => {
                    use std::collections::btree_map::Entry;
                    match steps.entry((session, step)) {
                        Entry::Vacant(entry) => { entry.insert(call); }
                        Entry::Occupied(entry) => {
                            faults.duplicates += u64::from(entry.get().identity() == call.identity()
                                && cutoff.is_none_or(|cut| call.at >= cut));
                        }
                    }
                }
                Err(()) => faults.fields += 1,
                Ok(None) => (),
            }
        }));
        faults.unreadable += u64::from(read.is_err());
    }
    let mut calls: Vec<_> = steps.into_values().filter(|call| cutoff.is_none_or(|cut| call.at >= cut)).collect();
    calls.sort_by(|a, b| a.at.total_cmp(&b.at));
    (calls, faults)
}
