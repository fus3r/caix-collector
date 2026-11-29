use crate::files::{atomic_write, open_lock, private_dir};
use crate::{Result, invalid};
use base64ct::{Base64, Encoding};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use ed25519_dalek::pkcs8::{DecodePrivateKey, DecodePublicKey, EncodePrivateKey, EncodePublicKey};
use std::{fs, path::{Path, PathBuf}};
use zeroize::Zeroizing;

const DER_PREFIX: &[u8] = b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00";
const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

pub(crate) fn valid_der(der: &[u8]) -> bool {
    der.len() == 44 && der.starts_with(DER_PREFIX)
}

pub fn base64(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = chunk.get(1).copied().unwrap_or(0);
        let c = chunk.get(2).copied().unwrap_or(0);
        for value in [a >> 2, ((a & 3) << 4) | (b >> 4), ((b & 15) << 2) | (c >> 6), c & 63]
            .into_iter().take(chunk.len() + 1)
        {
            out.push(char::from(ALPHABET[usize::from(value)]));
        }
    }
    out
}

pub(crate) fn decode_base64(encoded: &str, size: usize) -> Result<Vec<u8>> {
    if encoded.len() != (size * 8).div_ceil(6) {
        return Err(invalid("Invalid signature or public key length"));
    }
    let (mut buffer, mut bits) = (0u16, 0usize);
    let mut decoded = Vec::with_capacity(size);
    for byte in encoded.bytes() {
        let value = ALPHABET.iter().position(|&letter| letter == byte)
            .ok_or_else(|| invalid("Invalid signature or public key encoding"))?;
        buffer = (buffer << 6) | value as u16;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            decoded.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    if buffer != 0 || decoded.len() != size {
        return Err(invalid("Invalid signature or public key encoding"));
    }
    Ok(decoded)
}

fn pem_der(pem: &str, label: &str) -> Result<Zeroizing<Vec<u8>>> {
    let mut lines = pem.trim().lines();
    let begin = format!("-----BEGIN {label}-----");
    let end = format!("-----END {label}-----");
    let mut body = Zeroizing::new(String::with_capacity(pem.len()));
    if lines.next() != Some(begin.as_str()) || lines.next_back() != Some(end.as_str()) {
        return Err(invalid(format!("Expected a {label} PEM key")));
    }
    for line in lines {
        body.push_str(line);
    }
    let mut der = Zeroizing::new(vec![0; body.len()]);
    let len = Base64::decode(&body, &mut der)
        .map_err(|_| invalid("Invalid PEM key encoding"))?.len();
    der.truncate(len);
    Ok(der)
}

fn pem(label: &str, der: &[u8]) -> Zeroizing<String> {
    // Both Ed25519 documents fit on one PEM line.
    let mut body = Zeroizing::new(vec![0; Base64::encoded_len(der)]);
    let body = Base64::encode(der, &mut body).expect("sized PEM buffer");
    Zeroizing::new(format!("-----BEGIN {label}-----\n{body}\n-----END {label}-----\n"))
}

fn private_key(path: &Path) -> Result<SigningKey> {
    let file = Zeroizing::new(fs::read(path)?);
    let der = pem_der(std::str::from_utf8(&file)?, "PRIVATE KEY")?;
    SigningKey::from_pkcs8_der(&der).map_err(|_| invalid("Expected a PKCS#8 Ed25519 private key"))
}

pub fn keypair(root: &Path) -> Result<(PathBuf, Vec<u8>)> {
    private_dir(root)?;
    let private = root.join("ed25519.pem");
    let public = root.join("ed25519-public.pem");
    let _lock = open_lock(&root.join(".lock"))?;
    if !private.is_file() {
        if public.exists() {
            return Err(invalid("The local signing key is missing"));
        }
        let mut seed = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *seed).map_err(|err| invalid(format!("Could not generate a signing seed: {err}")))?;
        let key = ed25519_dalek::pkcs8::KeypairBytes { secret_key: *seed, public_key: None };
        let der = key.to_pkcs8_der().map_err(|_| invalid("Could not encode Ed25519 private key"))?;
        atomic_write(&private, pem("PRIVATE KEY", der.as_bytes()).as_bytes(), true)?;
    }
    let der = public_der(&private)?;
    if public.is_file() {
        let stored = pem_der(&fs::read_to_string(&public)?, "PUBLIC KEY")?;
        if *stored != der {
            return Err(invalid("The local public key does not match the private key"));
        }
    } else {
        atomic_write(&public, pem("PUBLIC KEY", &der).as_bytes(), true)?;
    }
    Ok((private, der))
}

pub fn public_der(private: &Path) -> Result<Vec<u8>> {
    let key = private_key(private)?;
    Ok(key.verifying_key().to_public_key_der()
        .map_err(|_| invalid("Could not encode Ed25519 public key"))?.as_bytes().to_vec())
}

pub fn sign(private: &Path, message: &[u8]) -> Result<Vec<u8>> {
    Ok(private_key(private)?.sign(message).to_bytes().to_vec())
}

pub(crate) fn verify(der: &[u8], signature: &[u8], message: &[u8]) -> Result<()> {
    let key = VerifyingKey::from_public_key_der(der).map_err(|_| invalid("Invalid Ed25519 public key"))?;
    let signature = Signature::from_slice(signature).map_err(|_| invalid("Invalid Ed25519 signature"))?;
    key.verify_strict(message, &signature).map_err(|_| invalid("Ed25519 signature verification failed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::files::TempDir;
    use caix_core::inbox::unhex;

    #[test]
    fn rfc8032_empty_message_and_pkcs8_round_trip() {
        let seed: [u8; 32] = unhex(b"9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60")
            .unwrap().try_into().unwrap();
        let key = ed25519_dalek::pkcs8::KeypairBytes { secret_key: seed, public_key: None };
        let der = key.to_pkcs8_der().unwrap();
        let root = TempDir::new(&std::env::temp_dir(), "caix-test-pkcs8").unwrap();
        let path = root.path().join("ed25519.pem");
        let encoded = pem("PRIVATE KEY", der.as_bytes());
        fs::write(&path, encoded.as_bytes()).unwrap();
        let (private, public) = keypair(root.path()).unwrap();
        assert_eq!(fs::read(&private).unwrap(), encoded.as_bytes());
        assert_eq!(&public[12..], unhex(b"d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a").unwrap());
        let signature = sign(&private, b"").unwrap();
        assert_eq!(signature, unhex(concat!(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155",
            "5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b"
        ).as_bytes()).unwrap());
        verify(&public, &signature, b"").unwrap();
        assert_eq!(keypair(root.path()).unwrap().1, public);
    }

    #[test]
    #[ignore = "optional OpenSSL 3 interoperability check"]
    fn openssl_3_cross_verifies_generated_keys_and_signatures() {
        use std::ffi::OsStr;
        use std::process::Command;

        let executable = std::env::var_os("CAIX_TEST_OPENSSL").unwrap_or_else(|| "openssl".into());
        let Ok(version) = Command::new(&executable).arg("version").output() else { return };
        if !version.stdout.starts_with(b"OpenSSL 3.") {
            eprintln!("OpenSSL 3 unavailable; set CAIX_TEST_OPENSSL to its executable");
            return;
        }
        let run = |args: &[&OsStr]| {
            let result = Command::new(&executable).args(args).output().unwrap();
            assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
            result.stdout
        };
        let root = TempDir::new(&std::env::temp_dir(), "caix-test-interop").unwrap();
        let fixture = root.path().join("openssl");
        fs::create_dir(&fixture).unwrap();
        let fixture_key = fixture.join("ed25519.pem");
        let original = run(&["genpkey".as_ref(), "-algorithm".as_ref(), "Ed25519".as_ref()]);
        fs::write(&fixture_key, &original).unwrap();
        let public_pem = run(&["pkey".as_ref(), "-in".as_ref(), fixture_key.as_os_str(), "-pubout".as_ref()]);
        fs::write(fixture.join("ed25519-public.pem"), public_pem).unwrap();
        let (_, public) = keypair(&fixture).unwrap();
        assert_eq!(fs::read(&fixture_key).unwrap(), original);

        let body = root.path().join("message");
        fs::write(&body, b"interop").unwrap();
        let signature = run(&["pkeyutl".as_ref(), "-sign".as_ref(), "-rawin".as_ref(), "-inkey".as_ref(),
            fixture_key.as_os_str(), "-in".as_ref(), body.as_os_str()]);
        assert_eq!(sign(&fixture_key, b"interop").unwrap(), signature);
        verify(&public, &signature, b"interop").unwrap();

        let (private, _) = keypair(root.path()).unwrap();
        let sig_file = root.path().join("signature");
        let public_pem = root.path().join("ed25519-public.pem");
        fs::write(&sig_file, sign(&private, b"interop").unwrap()).unwrap();
        run(&["pkey".as_ref(), "-in".as_ref(), private.as_os_str(), "-pubout".as_ref()]);
        run(&["pkeyutl".as_ref(), "-verify".as_ref(), "-rawin".as_ref(), "-pubin".as_ref(),
            "-inkey".as_ref(), public_pem.as_os_str(), "-in".as_ref(), body.as_os_str(),
            "-sigfile".as_ref(), sig_file.as_os_str()]);
    }
}
