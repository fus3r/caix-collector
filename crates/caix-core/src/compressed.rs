//! Bounded, streaming Zstandard input for Codex rollouts.
use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::Path;

const OUTPUT_LIMIT: u64 = 256 * 1024 * 1024;
const WINDOW_LIMIT: u64 = 32 * 1024 * 1024;

struct Frames<R> {
    decoder: FrameDecoder,
    source: R,
    active: bool,
    remaining: u64,
}

impl<R: BufRead> Read for Frames<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if !self.active {
                if self.source.fill_buf()?.is_empty() {
                    return Ok(0);
                }
                match self.decoder.reset(&mut self.source) {
                    Ok(()) => self.active = true,
                    Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame { length, .. })) => {
                        if io::copy(&mut (&mut self.source).take(length.into()), &mut io::sink())? != u64::from(length) {
                            return Err(io::Error::other("Truncated Zstandard skippable frame"));
                        }
                        continue;
                    }
                    Err(err) => return Err(io::Error::other(err)),
                }
            }
            if self.decoder.can_collect() == 0 && !self.decoder.is_finished() {
                self.decoder.decode_blocks(&mut self.source, BlockDecodingStrategy::UptoBlocks(1))
                    .map_err(io::Error::other)?;
                continue;
            }
            let allowed = buf.len().min(self.remaining.saturating_add(1) as usize);
            let count = self.decoder.read(&mut buf[..allowed])?;
            if count != 0 {
                self.remaining = self.remaining.checked_sub(count as u64)
                    .ok_or_else(|| io::Error::other("Codex rollout exceeds decompressed size limit"))?;
                return Ok(count);
            }
            if let Some(checksum) = self.decoder.get_checksum_from_data()
                && self.decoder.get_calculated_checksum() != Some(checksum)
            {
                return Err(io::Error::other("Codex rollout checksum mismatch"));
            }
            self.active = false;
        }
    }
}

pub(crate) fn open(path: &Path) -> io::Result<impl BufRead> {
    let source = BufReader::new(File::open(path)?);
    let mut decoder = FrameDecoder::new();
    decoder.set_max_window_size(WINDOW_LIMIT);
    Ok(BufReader::with_capacity(64 * 1024, Frames { decoder, source, active: false, remaining: OUTPUT_LIMIT }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bound_applies_across_frames_and_allows_exact_limit() {
        // Single-segment frames with a three-byte raw last block.
        let frame = b"\x28\xb5\x2f\xfd\x20\x03\x19\x00\x00abc";
        let input = [frame.as_slice(), frame.as_slice()].concat();
        for (limit, success) in [(5, false), (6, true)] {
            let mut reader = Frames { decoder: FrameDecoder::new(), source: input.as_slice(), active: false, remaining: limit };
            let mut output = Vec::new();
            assert_eq!(reader.read_to_end(&mut output).is_ok(), success);
            if success {
                assert_eq!(output, b"abcabc");
            }
        }
    }
}
