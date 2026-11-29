//! Atomic installation and restoration of the local Claude status-line hook.
use crate::files::atomic_write;
use crate::json::{self, Object, Value};
use crate::{Result, invalid};
use base64ct::{Base64, Encoding};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const BACKUP: &str = "settings.allowance-index-backup.json";
const CHANGED: &str = "Claude statusLine changed after connection";

fn settings(raw: &[u8]) -> Result<Object> {
    match json::parse(raw) {
        Some(Value::Object(data)) => Ok(data),
        _ => Err(invalid("Claude settings must be a JSON object")),
    }
}

fn quote(word: &str) -> String {
    if !word.is_empty()
        && word.bytes().all(|c| c.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&c))
    {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\"'\"'"))
    }
}

fn encode_argument(word: &str) -> String {
    let mut buffer = vec![0; Base64::encoded_len(word.as_bytes())];
    Base64::encode(word.as_bytes(), &mut buffer).expect("sized Base64 argument buffer").to_owned()
}

fn hook_command(executable: &str, chain: Option<&str>, data_dir: Option<&str>, windows: bool) -> Result<String> {
    if executable.chars().any(char::is_control) {
        return Err(invalid("The caix executable path cannot be quoted safely for the status line"));
    }
    if windows {
        let executable = executable.strip_prefix(r"\\?\").unwrap_or(executable).replace('\\', "/");
        // The outer double quotes work in both Git Bash and PowerShell. Encode
        // any path that would need escaping in either shell.
        let path = if executable.bytes().all(|b| b.is_ascii_alphanumeric() || b" _@%+=:,./&()-".contains(&b)) {
            format!("'{executable}'")
        } else {
            format!("([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}')))", encode_argument(&executable))
        };
        let chain = chain.map(|word| format!(" --chain-base64 {}", encode_argument(word))).unwrap_or_default();
        let data = data_dir.map(|dir| format!(" --data-dir ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}')))", encode_argument(dir))).unwrap_or_default();
        Ok(format!("powershell.exe -NoProfile -NonInteractive -Command \"& {path}{data} hook claude-status{chain}\""))
    } else {
        let chain = chain.map(|word| format!(" --chain {}", quote(word))).unwrap_or_default();
        let data = data_dir.map(|dir| format!(" --data-dir {}", quote(dir))).unwrap_or_default();
        Ok(format!("{}{data} hook claude-status{chain}", quote(executable)))
    }
}

fn status_line(
    old: Option<&Value>,
    executable: &Path,
    data_dir: Option<&Path>,
    validate_chain: impl FnOnce(&str) -> Result<()>,
) -> Result<Value> {
    let executable = executable.to_str().ok_or_else(|| invalid("The caix executable path must be UTF-8"))?;
    let mut chain = None;
    let mut wired = Object::new();
    if let Some(old) = old.filter(|value| **value != Value::Null) {
        let unsupported = || invalid("The existing statusLine has an unsupported format");
        let old = old.object().ok_or_else(unsupported)?;
        let previous = old.get("command").and_then(Value::text).ok_or_else(unsupported)?;
        if old.get("type").and_then(Value::text) != Some("command") {
            return Err(unsupported());
        }
        validate_chain(previous)?;
        chain = Some(previous);
        wired.clone_from(old);
    }
    wired.insert("type".to_owned(), "command".into());
    wired.insert("command".to_owned(), Value::String(hook_command(executable, chain,
        data_dir.map(|path| path.to_str().ok_or("data directory must be UTF-8")).transpose()?, cfg!(windows))?));
    Ok(Value::Object(wired))
}

/// Back up settings and install the hook after validating the existing command
/// with the same direct-executable parser used by the hook at runtime.
pub fn connect(
    path: &Path,
    executable: &Path,
    data_dir: Option<&Path>,
    validate_chain: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    let backup = backup_path(path, data_dir);
    match fs::symlink_metadata(&backup) {
        Ok(_) => return Err(invalid("A Claude status-line backup already exists")),
        Err(err) if err.kind() == io::ErrorKind::NotFound => (),
        Err(err) => return Err(err.into()),
    }
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => b"{}".to_vec(),
        Err(err) => return Err(err.into()),
    };
    let mut data = settings(&raw)?;
    let wired = status_line(data.get("statusLine"), executable, data_dir, validate_chain)?;
    data.insert("statusLine".to_owned(), wired);
    let content = json::settings(data)?;
    atomic_write(&backup, &raw, false).map_err(|err| {
        if err.kind() == io::ErrorKind::AlreadyExists {
            invalid("A Claude status-line backup already exists")
        } else {
            err.into()
        }
    })?;
    if let Err(err) = atomic_write(path, content.as_bytes(), true) {
        fs::remove_file(backup)?;
        return Err(err.into());
    }
    Ok(())
}

fn backup_path(path: &Path, data_dir: Option<&Path>) -> PathBuf {
    match data_dir {
        Some(dir) => {
            let hash = caix_core::sha256::sha256_hex(dir.as_os_str().as_encoded_bytes());
            path.with_file_name(format!("settings.allowance-index-backup-{}.json", &hash[..8]))
        }
        None => path.with_file_name(BACKUP),
    }
}

pub fn has_backup(path: &Path, data_dir: Option<&Path>) -> bool {
    backup_path(path, data_dir).is_file()
}

pub fn disconnect(path: &Path, executable: &Path, data_dir: Option<&Path>) -> Result<()> {
    let backup = backup_path(path, data_dir);
    let mut before = settings(&fs::read(&backup).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            invalid("No Claude status-line backup exists")
        } else {
            err.into()
        }
    })?)?;
    let mut current = match fs::read(path) {
        Ok(raw) => settings(&raw)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Err(invalid(CHANGED)),
        Err(err) => return Err(err.into()),
    };
    let expected = status_line(before.get("statusLine"), executable, data_dir, |_| Ok(()))?;
    if current.get("statusLine") != Some(&expected) {
        return Err(invalid(CHANGED));
    }
    if let Some(old) = before.remove("statusLine") {
        current.insert("statusLine".to_owned(), old);
    } else {
        current.remove("statusLine");
    }
    let content = json::settings(current)?;
    atomic_write(path, content.as_bytes(), true)?;
    fs::remove_file(backup)?;
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_status_command_works_through_both_shells() {
        assert_eq!(
            hook_command(r"C:\Users\Alice & Bob\Programs\caix\caix.exe", None, None, true).unwrap(),
            r#"powershell.exe -NoProfile -NonInteractive -Command "& 'C:/Users/Alice & Bob/Programs/caix/caix.exe' hook claude-status""#
        );
        let command = hook_command(r"C:\Users\A$lice\caix.exe", Some(r#""C:/my tool.exe" "one arg""#), None, true).unwrap();
        assert!(command.contains(&encode_argument("C:/Users/A$lice/caix.exe")));
        assert!(command.contains(&format!("--chain-base64 {}", encode_argument(r#""C:/my tool.exe" "one arg""#))));
        assert!(!command.contains('$'));
    }
}
