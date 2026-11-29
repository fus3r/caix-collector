//! FIPS 180-4 SHA-256. Identifier digests retain the first 64 bits.
const INITIAL: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];
const ROUND: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

struct Sha256 {
    state: [u32; 8],
    buffer: [u8; 64],
    len: u64,
}

impl Sha256 {
    fn new() -> Self {
        Self { state: INITIAL, buffer: [0; 64], len: 0 }
    }

    fn compress(&mut self) {
        let mut words = [0u32; 64];
        for (word, bytes) in words.iter_mut().zip(self.buffer.chunks_exact(4)) {
            *word = u32::from_be_bytes(bytes.try_into().unwrap());
        }
        for i in 16..64 {
            let x = words[i - 15];
            let y = words[i - 2];
            words[i] = words[i - 16]
                .wrapping_add(x.rotate_right(7) ^ x.rotate_right(18) ^ (x >> 3))
                .wrapping_add(words[i - 7])
                .wrapping_add(y.rotate_right(17) ^ y.rotate_right(19) ^ (y >> 10));
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&word, &constant) in words.iter().zip(&ROUND) {
            let t1 = h.wrapping_add(e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25))
                .wrapping_add((e & f) ^ (!e & g)).wrapping_add(constant).wrapping_add(word);
            let t2 = (a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22))
                .wrapping_add((a & b) ^ (a & c) ^ (b & c));
            [a, b, c, d, e, f, g, h] = [t1.wrapping_add(t2), a, b, c, d.wrapping_add(t1), e, f, g];
        }
        for (state, value) in self.state.iter_mut().zip([a,b,c,d,e,f,g,h]) {
            *state = state.wrapping_add(value);
        }
    }

    fn update(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() {
            let offset = (self.len % 64) as usize;
            let n = bytes.len().min(64 - offset);
            self.buffer[offset..offset + n].copy_from_slice(&bytes[..n]);
            self.len = self.len.wrapping_add(n as u64);
            if offset + n == 64 {
                self.compress();
            }
            bytes = &bytes[n..];
        }
    }

    fn finish(mut self) -> [u8; 32] {
        let length_bits = self.len.wrapping_mul(8);
        let padding = 64 - ((self.len % 64 + 8) % 64);
        let mut pad = [0; 64];
        pad[0] = 0x80;
        self.update(&pad[..padding as usize]);
        self.update(&length_bits.to_be_bytes());
        let mut output = [0; 32];
        for (bytes, word) in output.chunks_exact_mut(4).zip(self.state) {
            bytes.copy_from_slice(&word.to_be_bytes());
        }
        output
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut hash = Sha256::new();
    hash.update(bytes);
    let mut hex = String::with_capacity(64);
    for byte in hash.finish() {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

pub fn digest64(bytes: &[u8]) -> u64 {
    let mut hash = Sha256::new();
    hash.update(bytes);
    prefix(hash)
}

fn prefix(hash: Sha256) -> u64 {
    u64::from_be_bytes(hash.finish()[..8].try_into().unwrap())
}

/// Decode JSON escapes directly into SHA-256, never into an owned identifier.
pub(crate) fn identifier(mut bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    std::str::from_utf8(bytes).ok()?;
    if !bytes.contains(&b'\\') {
        return Some(digest64(bytes));
    }
    let mut hash = Sha256::new();
    while let Some(escape) = bytes.iter().position(|&byte| byte == b'\\') {
        hash.update(&bytes[..escape]);
        let escaped = *bytes.get(escape + 1)?;
        bytes = &bytes[escape + 2..];
        let byte = match escaped {
            b'u' => {
                let mut scalar = hex_quad(&mut bytes)?;
                if (0xd800..=0xdbff).contains(&scalar) {
                    bytes = bytes.strip_prefix(b"\\u")?;
                    let low = hex_quad(&mut bytes)?;
                    if !(0xdc00..=0xdfff).contains(&low) {
                        return None;
                    }
                    scalar = 0x10000 + ((scalar - 0xd800) << 10) + low - 0xdc00;
                }
                let mut utf8 = [0; 4];
                hash.update(char::from_u32(scalar)?.encode_utf8(&mut utf8).as_bytes());
                continue;
            }
            b'b' => 8,
            b'f' => 12,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'"' | b'\\' | b'/' => escaped,
            _ => return None,
        };
        hash.update(&[byte]);
    }
    hash.update(bytes);
    Some(prefix(hash))
}

fn hex_quad(bytes: &mut &[u8]) -> Option<u32> {
    let digits = std::str::from_utf8(bytes.get(..4)?).ok()?;
    *bytes = &bytes[4..];
    u32::from_str_radix(digits, 16).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nist_vectors() {
        for (input, expected) in [
            (&b""[..], "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"),
            (&b"abc"[..], "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
            (&b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"[..],
             "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"),
            (&vec![b'a'; 1_000_000][..],
             "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"),
        ] {
            assert_eq!(sha256_hex(input), expected);
        }
        assert_eq!(identifier(br"\u0224\/\uD83D\uDE00\n"), Some(digest64("Ȥ/😀\n".as_bytes())));
        assert!(identifier(br"\uD800").is_none());
    }
}
