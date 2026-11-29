//! Signed release manifest parsing and client updates.
#[cfg(any(unix, windows))]
use crate::files::open_lock;
use crate::files::TempDir;
use crate::{Result, crypto, invalid};
use caix_core::sha256::sha256_hex;
use std::collections::BTreeMap;
#[cfg(any(unix, windows))]
use std::fs;
use std::fs::File;
use std::path::Path;
#[cfg(any(unix, windows))]
use std::path::PathBuf;
#[cfg(any(unix, windows))]
use std::process::{Command, Stdio};

pub const DOWNLOAD: &str = "https://allowanceindex.tech/download/";
pub const MAGIC: &str = "caix-release.v1";
#[cfg(any(unix, windows))]
const MANIFEST_MAX: u64 = 16_384;
#[cfg(any(unix, windows))]
const ROLLBACK: &str = "caix.rollback";
pub const BINARY_MAX: u64 = 100 * 1024 * 1024;
pub const PLATFORMS: [&str; 6] = ["macos-aarch64", "macos-x86_64", "linux-aarch64", "linux-x86_64",
    "windows-x86_64", "windows-x86_64-tick"];

type Version = [u32; 3];

pub struct Artifact<'a> {
    pub url: &'a str,
    pub size: u64,
    pub hash: &'a str,
}

fn version(raw: &str) -> Result<Version> {
    let parts = raw.split('.').map(|part| {
        let n = part.parse::<u32>()?;
        if n.to_string() != part {
            return Err(invalid("expected a canonical version"));
        }
        Ok(n)
    }).collect::<Result<Vec<_>>>()?;
    parts.try_into().map_err(|_| invalid("expected a three-part version"))
}

pub fn artifact_url(url: &str) -> bool {
    url.strip_prefix(DOWNLOAD).is_some_and(|name| !matches!(name, "" | "." | "..")
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')))
}

pub fn parse(body: &str) -> Result<(Version, BTreeMap<&str, Artifact<'_>>)> {
    let mut lines = body.lines();
    if lines.next() != Some(MAGIC) || !body.ends_with('\n') || body.contains('\r') {
        return Err(invalid("invalid release manifest version"));
    }
    let version = version(lines.next().ok_or("missing release version")?)?;
    let mut entries = BTreeMap::new();
    for line in lines {
        let columns: Vec<_> = line.split('\t').collect();
        let &[platform, url, size, hash] = columns.as_slice() else {
            return Err(invalid("invalid release artifact fields"));
        };
        let bytes: u64 = size.parse()?;
        if !PLATFORMS.contains(&platform) || !artifact_url(url) || !(1..=BINARY_MAX).contains(&bytes)
            || bytes.to_string() != size || hash.len() != 64
            || caix_core::inbox::unhex(hash.as_bytes()).is_none()
            || entries.insert(platform, Artifact { url, size: bytes, hash }).is_some()
        {
            return Err(invalid("invalid or repeated release artifact"));
        }
    }
    if entries.is_empty() {
        return Err(invalid("missing release artifacts"));
    }
    Ok((version, entries))
}

pub fn verified(manifest: &str, key: &[u8]) -> Result<String> {
    if !crypto::valid_der(key) {
        return Err(invalid("this build has no release verification key"));
    }
    let (payload, signature) = manifest.strip_suffix('\n').unwrap_or(manifest)
        .strip_prefix("{\"payload\":\"").and_then(|raw| raw.strip_suffix("\"}"))
        .and_then(|raw| raw.split_once("\",\"signature\":\"")).ok_or("invalid release manifest wrapper")?;
    let body = crypto::decode_base64(payload, payload.len() * 6 / 8)?;
    let signature = crypto::decode_base64(signature, 64)?;
    crypto::verify(key, &signature, &body)?;
    Ok(String::from_utf8(body)?)
}

pub fn read_limited(path: &Path, max: u64) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    File::open(path)?.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(invalid("release download exceeds size limit"));
    }
    Ok(bytes)
}

#[cfg(any(unix, windows, test))]
fn newer(release: Version, running: Version) -> Result<bool> {
    if release < running {
        return Err(invalid("release manifest would downgrade caix"));
    }
    Ok(release > running)
}

#[cfg(any(unix, windows))]
fn fetch(url: &str, limit: u64, destination: &Path) -> Result<Vec<u8>> {
    let mut command = child(if cfg!(windows) { "curl.exe" } else { "curl" });
    let status = command.arg("-q")
        .args(["--fail", "--silent", "--show-error", "--proto", "=https", "--connect-timeout", "10",
            "--max-time", "90", "--max-filesize"]).arg(limit.to_string())
        .arg("--output").arg(destination).arg(url).stdin(Stdio::null()).status()?;
    if !status.success() {
        return Err(invalid("could not fetch release file"));
    }
    read_limited(destination, limit)
}

#[cfg(unix)]
fn replace(executable: &Path, bytes: &[u8], validate: impl FnOnce(&Path) -> Result<()>) -> Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let parent = executable.parent().ok_or("invalid executable location")?;
    let scratch = TempDir::new(parent, ".caix-update")?;
    let staged = scratch.path().join("new");
    let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o700).open(&staged)?;
    let mode = fs::metadata(executable)?.permissions().mode() & 0o777;
    file.write_all(bytes)?;
    file.set_permissions(fs::Permissions::from_mode(mode))?;
    file.sync_all()?;
    drop(file);
    validate(&staged)?;
    activate_unix(&staged, executable)?.ok_or_else(|| invalid("previous executable disappeared"))
}

#[cfg(any(unix, windows))]
fn record_backup(previous: &Path) -> Result<()> {
    let mut path = previous.file_name().ok_or("invalid backup path")?.as_encoded_bytes().to_vec();
    path.push(b'\n');
    Ok(crate::inbox::durable(&previous.with_file_name(ROLLBACK), &path, true)?)
}

#[cfg(unix)]
fn activate_unix(staged: &Path, executable: &Path) -> Result<Option<PathBuf>> {
    let parent = executable.parent().ok_or("invalid executable location")?;
    let previous = match fs::symlink_metadata(executable) {
        Ok(meta) if meta.is_file() || meta.is_symlink() => {
            let backup = staged.with_file_name("previous");
            fs::hard_link(executable, &backup)?;
            let mut name = executable.file_name().ok_or("invalid executable location")?.to_os_string();
            name.push(".previous");
            let previous = parent.join(name);
            fs::rename(backup, &previous)?;
            record_backup(&previous)?;
            Some(previous)
        }
        Ok(_) => return Err(invalid("the CAIX executable path is not a file")),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    fs::rename(staged, executable)?;
    File::open(parent)?.sync_all()?;
    Ok(previous)
}

/// The shell installer runs this from the validated download in the install directory.
#[cfg(unix)]
pub fn install_staged(executable: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let staged = std::env::current_exe()?;
    let parent = executable.parent().ok_or("invalid executable location")?;
    let _lock = open_lock(&parent.join(".caix-update.lock"))?;
    if fs::metadata(executable).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0) {
        if executable_version(executable)? > version(crate::CLIENT_VERSION)? {
            return Err(invalid("the installer would downgrade CAIX"));
        }
        if read_limited(executable, BINARY_MAX)? == read_limited(&staged, BINARY_MAX)? {
            return Ok(());
        }
    }
    File::open(&staged)?.sync_all()?;
    activate_unix(&staged, executable)?;
    Ok(())
}

#[cfg(windows)]
fn replace(executable: &Path, bytes: &[u8], validate: impl FnOnce(&Path) -> Result<()>) -> Result<PathBuf> {
    use std::time::{SystemTime, UNIX_EPOCH};

    let parent = executable.parent().ok_or("invalid executable location")?;
    let scratch = TempDir::new(parent, ".caix-update")?;
    let staged = scratch.path().join("caix.exe");
    crate::files::write_new(&staged, bytes)?;
    validate(&staged)?;
    let record = parent.join(ROLLBACK);
    let old_record = fs::read(&record).ok();
    let standard_backup = executable.with_extension("previous.exe");
    let previous = if !standard_backup.exists() && fs::rename(executable, &standard_backup).is_ok() {
        standard_backup.clone()
    } else {
        // Older watchers can keep the standard backup in use across updates.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let backup = executable.with_extension(format!("previous-{now}-{}.exe", std::process::id()));
        fs::rename(executable, &backup)?;
        backup
    };
    let saved = record_backup(&previous);
    let recorded = saved.is_ok();
    if let Err(err) = saved.and_then(|()| Ok(fs::rename(staged, executable)?)) {
        if let Err(rollback) = fs::rename(&previous, executable) {
            return Err(invalid(format!("Could not install update: {err}; could not restore previous executable: {rollback}")));
        }
        if recorded {
            if let Some(bytes) = old_record {
                crate::inbox::durable(&record, &bytes, true)?;
            } else {
                fs::remove_file(record)?;
            }
        }
        return Err(err);
    }
    let prefix = standard_backup.file_stem().expect("backup has a file stem").as_encoded_bytes();
    let retained = previous.file_name().expect("backup has a file name").as_encoded_bytes();
    for entry in fs::read_dir(parent).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.as_encoded_bytes();
        if name.starts_with(prefix) && name.ends_with(b".exe") && !name.eq_ignore_ascii_case(retained) {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(previous)
}

#[cfg(any(unix, windows))]
fn child(executable: impl AsRef<std::ffi::OsStr>) -> Command {
    let command = Command::new(executable);
    #[cfg(windows)]
    let command = {
        use std::os::windows::process::CommandExt;
        let mut command = command;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        command
    };
    command
}

#[cfg(any(unix, windows))]
fn executable_version(executable: &Path) -> Result<Version> {
    let result = child(executable).arg("--version").stdin(Stdio::null()).output()?;
    let reported = std::str::from_utf8(&result.stdout)?.trim().strip_prefix("caix ")
        .filter(|_| result.status.success()).ok_or("could not read executable CAIX version")?;
    version(reported)
}

#[cfg(any(unix, windows))]
pub fn update(executable: &Path, current: &str, key: &[u8]) -> Result<Option<PathBuf>> {
    update_with(executable, current, key, fetch)
}

#[cfg(any(unix, windows))]
pub(crate) fn update_with(executable: &Path, current: &str, key: &[u8],
    fetch: impl Fn(&str, u64, &Path) -> Result<Vec<u8>>,
) -> Result<Option<PathBuf>> {
    if !crypto::valid_der(key) {
        return Err(invalid("this build has no release verification key"));
    }
    let platform = match std::env::consts::OS {
        "macos" => format!("macos-{}", std::env::consts::ARCH),
        "linux" => format!("linux-{}", std::env::consts::ARCH),
        "windows" => format!("windows-{}", std::env::consts::ARCH),
        _ => return Err(invalid("unsupported release platform")),
    };
    let parent = executable.parent().ok_or("invalid executable location")?;
    let _lock = open_lock(&parent.join(".caix-update.lock"))?;
    let scratch = TempDir::new(&std::env::temp_dir(), "caix-download")?;
    let raw = fetch(&format!("{DOWNLOAD}manifest.json"), MANIFEST_MAX, &scratch.path().join("manifest"))?;
    let body = verified(std::str::from_utf8(&raw)?, key)?;
    let (candidate, entries) = parse(&body)?;
    // Another process could have already replaced the executable while this
    // process was running. Check the version at the installed path as well.
    if !newer(candidate, version(current)?.max(executable_version(executable)?))? {
        return Ok(None);
    }
    let artifact = entries.get(platform.as_str()).ok_or("release has no binary for this platform")?;
    let bytes = fetch(artifact.url, artifact.size, &scratch.path().join("binary"))?;
    if bytes.len() as u64 != artifact.size || sha256_hex(&bytes) != artifact.hash {
        return Err(invalid("release binary size or SHA-256 mismatch"));
    }
    replace(executable, &bytes, |staged| {
        if executable_version(staged)? != candidate {
            return Err(invalid("downloaded binary version differs from the manifest"));
        }
        Ok(())
    }).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_manifest_and_version_policy() {
        let root = TempDir::new(&std::env::temp_dir(), "caix-test-release").unwrap();
        let (private, public) = crypto::keypair(root.path()).unwrap();
        let body = format!("{MAGIC}\n1.2.3\nlinux-x86_64\t{DOWNLOAD}caix\t10\t{}\n", "a".repeat(64));
        let signature = crypto::sign(&private, body.as_bytes()).unwrap();
        let signed = format!("{{\"payload\":\"{}\",\"signature\":\"{}\"}}\n",
            crypto::base64(body.as_bytes()), crypto::base64(&signature));
        let verified_body = verified(&signed, &public).unwrap();
        let (candidate, _) = parse(&verified_body).unwrap();
        assert!(newer(candidate, [1, 1, 99]).unwrap());
        assert!(!newer(candidate, [1, 2, 3]).unwrap());
        assert!(newer(candidate, [1, 2, 4]).is_err());
        let tampered = signed.replace(&crypto::base64(body.as_bytes()), &crypto::base64(body.replace("1.2.3", "1.2.4").as_bytes()));
        assert_ne!(tampered, signed);
        assert!(verified(&tampered, &public).is_err());
        assert!(verified(&signed, &[]).is_err());
    }
    #[cfg(unix)]
    #[test]
    fn atomic_replace_preserves_running_inode_and_allows_rollback() {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;
        let root = TempDir::new(&std::env::temp_dir(), "caix-test-replace").unwrap();
        let path = root.path().join("caix");
        fs::write(&path, b"old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        let mut old = File::open(&path).unwrap();
        assert!(replace(&path, b"rejected", |_| Err("version mismatch".into())).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert!(!root.path().join("caix.previous").exists());
        assert!(!root.path().join(ROLLBACK).exists());
        replace(&path, b"new", |_| Ok(())).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o755);
        let mut bytes = Vec::new();
        old.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"old");
        let backup = fs::read_to_string(root.path().join(ROLLBACK)).unwrap();
        assert_eq!(backup, "caix.previous\n");
        fs::rename(root.path().join(backup.trim_end()), &path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"old");
    }

    #[cfg(windows)]
    #[test]
    fn replace_and_rollback_with_previous_in_use() {
        use std::io;
        use std::os::windows::fs::OpenOptionsExt;

        let root = TempDir::new(&std::env::temp_dir(), "caix-test-replace").unwrap();
        let executable = root.path().join("caix.exe");
        let previous = root.path().join("caix.previous.exe");
        let obsolete = root.path().join("caix.previous-obsolete.exe");
        fs::write(&executable, b"old").unwrap();
        fs::write(&previous, b"running").unwrap();
        fs::write(&obsolete, b"obsolete").unwrap();
        record_backup(&previous).unwrap();
        // FILE_SHARE_READ allows inspecting the file while blocking replacement and deletion.
        let in_use = fs::OpenOptions::new().read(true).share_mode(1).open(&previous).unwrap();
        assert!(fs::rename(&executable, &previous).is_err());

        let error = replace(&executable, b"rejected", |staged| {
            fs::remove_file(staged)?;
            Ok(())
        }).unwrap_err();
        assert_eq!(error.downcast_ref::<io::Error>().unwrap().kind(), io::ErrorKind::NotFound);
        assert_eq!(fs::read(&executable).unwrap(), b"old");
        assert!(obsolete.is_file());
        assert_eq!(fs::read_to_string(root.path().join(ROLLBACK)).unwrap(), "caix.previous.exe\n");

        let backup = replace(&executable, b"new", |_| Ok(())).unwrap();
        assert_ne!(backup, previous);
        assert_eq!(fs::read(&backup).unwrap(), b"old");
        assert_eq!(fs::read(&executable).unwrap(), b"new");
        assert_eq!(fs::read(&previous).unwrap(), b"running");
        assert!(!obsolete.exists());
        let recorded = fs::read_to_string(root.path().join(ROLLBACK)).unwrap();
        assert_eq!(root.path().join(recorded.trim_end()), backup);
        drop(in_use);
    }
}
