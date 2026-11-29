use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const INVALID: &str = "A chained status command must be a direct executable with safe arguments";

pub(crate) struct Chain {
    executable: PathBuf,
    args: Vec<String>,
}

fn words(command: &str) -> Result<Vec<String>, &'static str> {
    // A leading, unquoted `~/` names the home directory (`expand_home`); `~` anywhere else is refused.
    let body = command.trim_start();
    let checked = if body.starts_with("~/") || (cfg!(windows) && body.starts_with("~\\")) { &body[1..] } else { command };
    if checked.chars().any(|c| "|&;<>\u{0060}$(){}*?[]!#~^%".contains(c) || (c.is_control() && c != '\t')) {
        return Err(INVALID);
    }
    let mut args = Vec::new();
    let (mut word, mut quoting, mut started) = (String::new(), None, false);
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, quoting) {
            (c, Some(quote)) if c == quote => quoting = None,
            ('\'' | '"', None) => { quoting = Some(c); started = true; }
            (c, None) if c.is_whitespace() => {
                if started {
                    args.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            ('\\', None | Some('"')) if cfg!(unix) && chars.peek().is_some_and(|c| c.is_whitespace() || matches!(*c, '\\' | '"' | '\'')) => {
                word.push(chars.next().unwrap());
                started = true;
            }
            _ => { word.push(c); started = true; }
        }
    }
    if quoting.is_some() {
        return Err(INVALID);
    }
    if started {
        args.push(word);
    }
    if args.first().is_none_or(String::is_empty) {
        return Err(INVALID);
    }
    Ok(args)
}

fn stem(arg: &str) -> String {
    let name = arg.rsplit(['/', '\\']).next().unwrap_or(arg).to_ascii_lowercase();
    [".exe", ".com", ".cmd", ".bat", ".ps1"].iter()
        .find_map(|suffix| name.strip_suffix(suffix).map(str::to_owned)).unwrap_or(name)
}

fn provider(name: &str) -> bool {
    matches!(name, "claude" | "claude-code" | "codex" | "agy")
}

fn forbidden(name: &str) -> bool {
    provider(name) || matches!(name,
        "caix" | "sh" | "ash" | "dash" | "bash" | "zsh" | "fish" | "ksh" | "csh" | "tcsh" | "nu" | "busybox"
        | "cmd" | "powershell" | "pwsh" | "wscript" | "cscript" | "wsl" | "env" | "sudo" | "doas" | "su"
        | "timeout" | "nohup" | "exec" | "command" | "xargs" | "eval" | "start" | "runas" | "node" | "deno"
        | "bun" | "ruby" | "perl" | "php" | "osascript")
        || name.starts_with("python")
}

/// Expand a leading `~/` to the home directory, as the Antigravity CLI does for its status-line
/// command. Any other word is used as written.
fn expand_home(word: &str) -> PathBuf {
    let rest = word.strip_prefix("~/").or_else(|| word.strip_prefix("~\\").filter(|_| cfg!(windows)));
    match (rest, std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })) {
        (Some(rest), Some(home)) if !home.is_empty() => PathBuf::from(home).join(rest),
        _ => PathBuf::from(word),
    }
}

pub(crate) fn resolve(path: &Path) -> Option<PathBuf> {
    let has_path = path.components().count() > 1 || path.is_absolute();
    let candidates = if has_path {
        vec![path.to_path_buf()]
    } else {
        let env = std::env::var_os("PATH").unwrap_or_default();
        std::env::split_paths(&env).map(|dir| dir.join(path)).collect()
    };
    for candidate in candidates {
        let candidate = if cfg!(windows) && candidate.extension().is_none() {
            candidate.with_extension("exe")
        } else { candidate };
        let Ok(meta) = candidate.metadata() else { continue; };
        if !meta.is_file() { continue; }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o111 == 0 { continue; }
        }
        if let Ok(canonical) = candidate.canonicalize() {
            return Some(canonical);
        }
    }
    None
}

impl Chain {
    pub(crate) fn parse(command: &str) -> Result<Self, &'static str> {
        let mut args = words(command)?;
        if forbidden(&stem(&args[0])) || args.iter().skip(1).any(|arg| provider(&stem(arg))) {
            return Err(INVALID);
        }
        let executable = resolve(&expand_home(&args.remove(0))).ok_or("Chained executable was not found")?;
        let name = executable.file_name().and_then(|name| name.to_str()).ok_or(INVALID)?;
        if forbidden(&stem(name)) || (cfg!(windows) && !name.to_ascii_lowercase().ends_with(".exe"))
            || std::env::current_exe().is_ok_and(|current| current == executable) {
            return Err(INVALID);
        }
        Ok(Self { executable, args })
    }

    pub(crate) fn run(self, input: Vec<u8>) -> Result<u8, &'static str> {
        let mut child = Command::new(self.executable).args(self.args).stdin(Stdio::piped())
            .spawn().map_err(|_| "Could not start chained executable")?;
        let mut stdin = child.stdin.take().unwrap();
        let writer = thread::spawn(move || stdin.write_all(&input));
        let start = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    // A child can exit without reading its pipe. A descendant may still hold it open.
                    if writer.is_finished() {
                        match writer.join() {
                            Ok(Ok(())) => (),
                            Ok(Err(err)) if err.kind() == io::ErrorKind::BrokenPipe => (),
                            _ => return Err("Could not forward status input"),
                        }
                    }
                    return Ok(status.code().and_then(|code| u8::try_from(code).ok()).unwrap_or(1));
                }
                Ok(None) if start.elapsed() < Duration::from_secs(10) => thread::sleep(Duration::from_millis(1)),
                outcome => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(if outcome.is_ok() { "Chained executable timed out" } else { "Could not wait for chained executable" });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn home_prefix_is_allowed_only_at_the_start() {
        assert_eq!(words("~/bin/line --compact").unwrap(), ["~/bin/line", "--compact"]);
        for command in ["'~/bin/line'", "line ~/x", "~user/line", "~", "a~/b"] {
            assert!(words(command).is_err(), "{command}");
        }
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap();
        assert_eq!(expand_home("~/bin/line"), PathBuf::from(home).join("bin/line"));
        assert_eq!(expand_home("bin/~/line"), PathBuf::from("bin/~/line"));
    }

    #[test]
    fn disallows_shells_wrappers_and_embedded_metacharacters() {
        for command in ["", "sh -c x", "C:\\bin\\cmd.exe /c hi", "claude", "codex.exe", "agy.cmd",
            "/usr/bin/env cat", "cmd | cat", "cat '$(x)'", "cat hi;bye", "cat agy", "cat x>y", "cat '"] {
            assert!(Chain::parse(command).is_err());
        }
        assert_eq!(words(r#""/a status/tool" 'a b' """#).unwrap(), ["/a status/tool", "a b", ""]);
    }
}
