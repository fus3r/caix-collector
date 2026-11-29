//! Atomic installation and restoration of the local status-line hooks of Claude Code and the
//! Antigravity CLI. Both keep a `statusLine` object with a `type` and a `command` in settings.json.
use crate::files::atomic_write;
use crate::json::{self, Object, Value};
use crate::{Result, invalid};
use base64ct::{Base64, Encoding};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const BACKUP: &str = "settings.allowance-index-backup.json";

/// A tool whose settings.json runs a status-line command.
pub struct Tool {
    /// Name used in messages.
    pub name: &'static str,
    /// The `caix hook` subcommand that the status line runs.
    hook: &'static str,
    /// Keep the tool's built-in status line when the person has no command of their own.
    stack_with_default: bool,
    /// The tool runs the command through `cmd /c` on Windows, which expands `%` inside quotes.
    windows_cmd: bool,
    /// An existing status line must name its `type`; Antigravity defaults it to "command".
    type_required: bool,
}

pub const CLAUDE: Tool = Tool {
    name: "Claude", hook: "claude-status", stack_with_default: false, windows_cmd: false, type_required: true,
};

/// The Antigravity CLI runs the command with `sh -c` (`cmd /c` on Windows), and the command
/// replaces its built-in status line unless `stack_with_default` is set.
pub const ANTIGRAVITY: Tool = Tool {
    name: "Antigravity", hook: "agy-status", stack_with_default: true, windows_cmd: true, type_required: false,
};

fn settings(tool: &Tool, raw: &[u8]) -> Result<Object> {
    match json::parse(raw) {
        Some(Value::Object(data)) => Ok(data),
        _ => Err(invalid(format!("{} settings must be a JSON object", tool.name))),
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

fn hook_command(tool: &Tool, executable: &str, chain: Option<&str>, data_dir: Option<&str>, windows: bool) -> Result<String> {
    if executable.chars().any(char::is_control) {
        return Err(invalid("The caix executable path cannot be quoted safely for the status line"));
    }
    let hook = tool.hook;
    if windows {
        let executable = executable.strip_prefix(r"\\?\").unwrap_or(executable).replace('\\', "/");
        // The outer double quotes work in Git Bash, PowerShell and cmd. Encode any path that would
        // need escaping in one of them; cmd also expands `%` inside double quotes.
        let plain: &[u8] = if tool.windows_cmd { b" _@+=:,./&()-" } else { b" _@%+=:,./&()-" };
        let path = if executable.bytes().all(|b| b.is_ascii_alphanumeric() || plain.contains(&b)) {
            format!("'{executable}'")
        } else {
            format!("([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}')))", encode_argument(&executable))
        };
        let chain = chain.map(|word| format!(" --chain-base64 {}", encode_argument(word))).unwrap_or_default();
        let data = data_dir.map(|dir| format!(" --data-dir ([Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('{}')))", encode_argument(dir))).unwrap_or_default();
        Ok(format!("powershell.exe -NoProfile -NonInteractive -Command \"& {path}{data} hook {hook}{chain}\""))
    } else {
        let chain = chain.map(|word| format!(" --chain {}", quote(word))).unwrap_or_default();
        let data = data_dir.map(|dir| format!(" --data-dir {}", quote(dir))).unwrap_or_default();
        Ok(format!("{}{data} hook {hook}{chain}", quote(executable)))
    }
}

fn status_line(
    tool: &Tool,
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
        match old.get("type").and_then(Value::text) {
            Some("command") => (),
            None if !tool.type_required && old.get("type").is_none() => (),
            _ => return Err(unsupported()),
        }
        validate_chain(previous)?;
        chain = Some(previous);
        wired.clone_from(old);
    } else if tool.stack_with_default {
        wired.insert("stack_with_default".to_owned(), Value::Bool(true));
    }
    wired.insert("type".to_owned(), "command".into());
    wired.insert("command".to_owned(), Value::String(hook_command(tool, executable, chain,
        data_dir.map(|path| path.to_str().ok_or("data directory must be UTF-8")).transpose()?, cfg!(windows))?));
    Ok(Value::Object(wired))
}

/// The command of the existing status line, if any.
pub fn existing_command(path: &Path) -> Option<String> {
    let raw = fs::read(path).ok()?;
    let Some(Value::Object(data)) = json::parse(&raw) else { return None };
    data.get("statusLine")?.object()?.get("command")?.text().map(str::to_owned)
}

/// Back up settings and install the hook after validating the existing command
/// with the same direct-executable parser used by the hook at runtime.
pub fn connect(
    tool: &Tool,
    path: &Path,
    executable: &Path,
    data_dir: Option<&Path>,
    validate_chain: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    let exists = || invalid(format!("A {} status-line backup already exists", tool.name));
    let backup = backup_path(path, data_dir);
    match fs::symlink_metadata(&backup) {
        Ok(_) => return Err(exists()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => (),
        Err(err) => return Err(err.into()),
    }
    let raw = match fs::read(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => b"{}".to_vec(),
        Err(err) => return Err(err.into()),
    };
    let mut data = settings(tool, &raw)?;
    let wired = status_line(tool, data.get("statusLine"), executable, data_dir, validate_chain)?;
    data.insert("statusLine".to_owned(), wired);
    let content = json::settings(data)?;
    atomic_write(&backup, &raw, false).map_err(|err| {
        if err.kind() == io::ErrorKind::AlreadyExists {
            exists()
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

pub fn disconnect(tool: &Tool, path: &Path, executable: &Path, data_dir: Option<&Path>) -> Result<()> {
    let changed = || invalid(format!("{} statusLine changed after connection", tool.name));
    let backup = backup_path(path, data_dir);
    let mut before = settings(tool, &fs::read(&backup).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            invalid(format!("No {} status-line backup exists", tool.name))
        } else {
            err.into()
        }
    })?)?;
    let mut current = match fs::read(path) {
        Ok(raw) => settings(tool, &raw)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Err(changed()),
        Err(err) => return Err(err.into()),
    };
    let expected = status_line(tool, before.get("statusLine"), executable, data_dir, |_| Ok(()))?;
    if current.get("statusLine") != Some(&expected) {
        return Err(changed());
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
            hook_command(&CLAUDE, r"C:\Users\Alice & Bob\Programs\caix\caix.exe", None, None, true).unwrap(),
            r#"powershell.exe -NoProfile -NonInteractive -Command "& 'C:/Users/Alice & Bob/Programs/caix/caix.exe' hook claude-status""#
        );
        let command = hook_command(&CLAUDE, r"C:\Users\A$lice\caix.exe", Some(r#""C:/my tool.exe" "one arg""#), None, true).unwrap();
        assert!(command.contains(&encode_argument("C:/Users/A$lice/caix.exe")));
        assert!(command.contains(&format!("--chain-base64 {}", encode_argument(r#""C:/my tool.exe" "one arg""#))));
        assert!(!command.contains('$'));
    }

    #[test]
    fn antigravity_command_survives_cmd_expansion() {
        assert_eq!(
            hook_command(&ANTIGRAVITY, r"C:\Users\Alice & Bob\Programs\caix\caix.exe", None, None, true).unwrap(),
            r#"powershell.exe -NoProfile -NonInteractive -Command "& 'C:/Users/Alice & Bob/Programs/caix/caix.exe' hook agy-status""#
        );
        // cmd /c expands %VAR% even inside double quotes, so such paths travel encoded.
        let path = r"C:\Users\100%USERNAME%\caix.exe";
        assert!(hook_command(&CLAUDE, path, None, None, true).unwrap().contains("'C:/Users/100%USERNAME%/caix.exe'"));
        let command = hook_command(&ANTIGRAVITY, path, None, None, true).unwrap();
        assert!(!command.contains('%') && command.contains(&encode_argument("C:/Users/100%USERNAME%/caix.exe")));
        assert_eq!(hook_command(&ANTIGRAVITY, "/opt/caix bin/caix", None, None, false).unwrap(), "'/opt/caix bin/caix' hook agy-status");
    }

    #[test]
    fn antigravity_keeps_its_built_in_line_only_without_a_command_of_its_own() {
        let executable = Path::new("/opt/caix/caix");
        let fresh = status_line(&ANTIGRAVITY, None, executable, None, |_| Ok(())).unwrap();
        let fresh = fresh.object().unwrap();
        assert_eq!(fresh.get("stack_with_default"), Some(&Value::Bool(true)));
        assert_eq!(fresh.get("command").and_then(Value::text), Some("/opt/caix/caix hook agy-status"));
        assert!(status_line(&CLAUDE, None, executable, None, |_| Ok(())).unwrap().object().unwrap().get("stack_with_default").is_none());

        // A person's own command replaces the built-in line; chaining keeps that choice and the
        // object's other fields. Antigravity's `type` is optional and defaults to "command".
        let mut own = Object::new();
        own.insert("command".to_owned(), "/usr/local/bin/myline".into());
        own.insert("padding".to_owned(), Value::Number("1".to_owned()));
        let wired = status_line(&ANTIGRAVITY, Some(&Value::Object(own.clone())), executable, None, |_| Ok(())).unwrap();
        let wired = wired.object().unwrap();
        assert!(wired.get("stack_with_default").is_none());
        assert_eq!(wired.get("padding"), Some(&Value::Number("1".to_owned())));
        assert!(wired.get("command").and_then(Value::text).unwrap().ends_with("hook agy-status --chain /usr/local/bin/myline"));
        assert!(status_line(&CLAUDE, Some(&Value::Object(own)), executable, None, |_| Ok(())).is_err());
    }
}
