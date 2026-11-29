use crate::contracts::{Call, effort, token_sum};
use crate::disk::for_lines;
use crate::json::Value;
use crate::pricing::{Model, long_prompt_threshold, parse_model_variant};
use crate::sha256::identifier;
use crate::time::timestamp;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::io::{self, BufRead};

#[derive(Clone, Copy, Debug)]
pub(crate) struct Revision {
    pub id: Option<u64>,
    pub output: u64,
    pub total: u64,
    pub call: Call,
}

impl Revision {
    fn compare(self, other: Self) -> Ordering {
        (self.output, self.total).cmp(&(other.output, other.total))
            .then_with(|| other.call.at.total_cmp(&self.call.at))
    }
}

pub(crate) fn parse(raw: &[u8]) -> Option<Revision> {
    if !raw.windows(b"\"assistant\"".len()).any(|piece| piece == b"\"assistant\"") {
        return None;
    }
    let [kind, at, turn_effort, effort_name, long_context, api_error, requested, uuid, message] = Value::parse(raw)?
        .fields([b"type", b"timestamp", b"perTurnEffort", b"effort", b"longContext", b"isApiErrorMessage",
            b"requestedModel", b"uuid", b"message"])?;
    if kind.bytes()? != b"assistant" || api_error.boolean() == Some(true) {
        return None;
    }
    let at = timestamp(at, 0.0)?;
    let [model, message_id, usage] = message.fields([b"model", b"id", b"usage"])?;
    let [input, output, written, read, speed, cache] = usage.fields([b"input_tokens", b"output_tokens",
        b"cache_creation_input_tokens", b"cache_read_input_tokens", b"speed", b"cache_creation"])?;
    let [short, hour] = cache.fields([b"ephemeral_5m_input_tokens", b"ephemeral_1h_input_tokens"])?;
    let (short, hour) = (short.tokens(), hour.tokens());
    let short = short.max(written.tokens().saturating_sub(hour));
    let count = [input.tokens(), output.tokens(), short, hour, read.tokens()];
    let total = token_sum(count);
    if total == 0 {
        return None;
    }
    let (model, fast, long) = Model::variant(model.bytes().unwrap_or_default());
    let effort = effort(turn_effort.bytes().filter(|value| !value.is_empty())
        .or_else(|| effort_name.bytes()).unwrap_or_default());
    let call = Call::price(at, model, count, fast || speed.bytes() == Some(b"fast"),
        long || long_context.boolean() == Some(true) || token_sum([count[0], short, hour, count[4]]) > long_prompt_threshold(model.name())
            || parse_model_variant(requested.bytes().unwrap_or_default()).2, effort);
    let id = message_id.bytes().and_then(identifier).or_else(|| uuid.bytes().and_then(identifier));
    Some(Revision { id, output: count[1], total, call })
}

pub(crate) fn collect(reader: impl BufRead) -> io::Result<Vec<Revision>> {
    let mut keyed: HashMap<u64, Vec<(usize, Revision)>> = HashMap::new();
    let mut unkeyed = Vec::new();
    let mut sequence = 0;
    for_lines(reader, |raw| {
        let Some(row) = parse(raw) else { return; };
        sequence += 1;
        let Some(id) = row.id else {
            unkeyed.push((sequence, row));
            return;
        };
        // Retain a revision only if it can win for some future cutoff. Within
        // each message, retained timestamps ascend and their ranks descend.
        let candidates = keyed.entry(id).or_default();
        let end = candidates.partition_point(|(_, old)| old.call.at <= row.call.at);
        if candidates.get(end).is_some_and(|(_, later)| !row.compare(*later).is_gt())
            || candidates[..end].last().is_some_and(|(_, same)| {
                same.call.at == row.call.at && !row.compare(*same).is_gt()
            })
        {
            return;
        }
        let start = candidates[..end].partition_point(|(_, old)| old.compare(row).is_gt());
        candidates.splice(start..end, [(sequence, row)]);
    })?;
    unkeyed.extend(keyed.into_values().flatten());
    unkeyed.sort_unstable_by_key(|(index, _)| *index);
    Ok(unkeyed.into_iter().map(|(_, row)| row).collect())
}

pub(crate) fn merge(revisions: impl IntoIterator<Item = Revision>, cutoff: Option<f64>) -> Vec<Call> {
    let mut calls = Vec::new();
    let mut best = HashMap::<u64, (usize, Revision)>::new();
    for (index, row) in revisions.into_iter().enumerate() {
        if cutoff.is_some_and(|cut| row.call.at < cut) {
            continue;
        }
        match row.id {
            Some(id) => {
                let entry = best.entry(id).or_insert((index, row));
                if row.compare(entry.1).is_gt() {
                    entry.1 = row;
                }
            }
            None => calls.push((index, row.call)),
        }
    }
    calls.extend(best.into_values().map(|(index, rev)| (index, rev.call)));
    calls.sort_unstable_by(|a, b| a.1.at.total_cmp(&b.1.at).then_with(|| a.0.cmp(&b.0)));
    calls.into_iter().map(|(_, call)| call).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carbon_haiku_tier_matches_variant_at_prompt_boundary() {
        for (input, expected_long) in [(0, false), (1, true)] {
            let raw = format!(r#"{{"type":"assistant","timestamp":1700000000,"message":{{"model":"claude-haiku-5-5","usage":{{"input_tokens":{input},"cache_read_input_tokens":100000,"output_tokens":1}}}}}}"#);
            let call = parse(raw.as_bytes()).unwrap().call;
            assert_eq!(call.long, expected_long);
            assert_eq!(Some(call.usd), Model::of(b"claude-haiku-5-5").cost([input, 1, 0, 0, 100_000], false));
        }
    }

    #[test]
    fn revisions_cache_split_fast_long_and_effort() {
        let raw = br#"{"type":"assistant","timestamp":1700000000,"message":{"id":"private-id","model":"claude-opus-5-5","usage":{"input_tokens":10,"output_tokens":30,"cache_creation_input_tokens":100,"cache_creation":{"ephemeral_5m_input_tokens":30,"ephemeral_1h_input_tokens":40},"cache_read_input_tokens":17,"speed":"fast"},"content":[{"text":"plain secret"}]},"requestedModel":"claude-opus-5-5[1m]","perTurnEffort":"high","effort":"low"}
{"type":"assistant","timestamp":1700000001,"message":{"id":"private-\u0069d","model":"claude-opus-5-5","usage":{"input_tokens":100,"output_tokens":30}}}
{"type":"assistant","timestamp":1700000002,"message":{"id":"private-id","model":"claude-opus-5-5","usage":{"input_tokens":1000,"output_tokens":29}}}
{"type":"assistant","timestamp":1700000003,"message":{"model":"claude-opus-5-5","usage":{"input_tokens":200001}}}
{"type":"assistant","timestamp":1700000004,"isApiErrorMessage":true,"message":{"usage":{"input_tokens":500}}}
{"type":"user","message":{"content":"assistant"}}
"#;
        let calls = merge(collect(raw.as_slice()).unwrap(), None);
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].at, 1_700_000_000.0);
        assert_eq!(calls[0].usd, (40.0 + 600.0 + 300.0 + 320.0 + 3.4) * 2e-6);
        assert!(calls[0].fast && calls[0].long && calls[1].long);
        assert_eq!(calls[0].effort, effort(b"high"));
    }

    #[test]
    fn file_summary_preserves_the_best_revision_for_each_cutoff() {
        let rows = br#"{"type":"assistant","timestamp":1700000002,"message":{"id":"same","model":"claude-opus-5-5","usage":{"output_tokens":10}}}
{"type":"assistant","timestamp":1700000001,"message":{"id":"same","model":"claude-opus-5-5","usage":{"output_tokens":4}}}
{"type":"assistant","timestamp":1700000000,"message":{"id":"same","model":"claude-opus-5-5","usage":{"output_tokens":12}}}
{"type":"assistant","timestamp":1700000003,"message":{"id":"same","model":"claude-opus-5-5","usage":{"output_tokens":6}}}
{"type":"assistant","timestamp":1700000002,"message":{"id":"same","model":"claude-haiku-5-5","usage":{"output_tokens":10}}}
"#;
        let revisions = collect(rows.as_slice()).unwrap();
        assert_eq!(revisions.len(), 3);
        let resolved = [None, Some(1_700_000_001.0), Some(1_700_000_003.0)].map(|cutoff|
            merge(revisions.iter().copied(), cutoff)[0]);
        assert_eq!(resolved.map(|call| call.at), [1_700_000_000.0, 1_700_000_002.0, 1_700_000_003.0]);
        assert!(resolved.iter().all(|call| call.model.name() == "claude-opus-5-5"));
    }

}
