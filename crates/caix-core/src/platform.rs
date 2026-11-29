//! Passive discovery. All discovery inputs can be supplied without touching host state.
use crate::antigravity;
use crate::contracts::{Provider, ReadingJournalRecord, ReadingSource, WindowKind, WindowObservation};
use crate::json::{self, Encode, Value};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt::{self, Write};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OsFamily { Macos, Linux, Windows, Wsl2 }

impl OsFamily {
    pub fn detect(target: &str, env: &BTreeMap<String, OsString>, proc_version: &[u8]) -> Self {
        match target {
            "macos" | "darwin" => Self::Macos,
            "windows" | "win32" | "cygwin" | "msys" => Self::Windows,
            "wsl2" => Self::Wsl2,
            _ if ["WSL_DISTRO_NAME", "WSL_INTEROP"].iter()
                .any(|key| env.get(*key).is_some_and(|value| !value.is_empty()))
                || proc_version.windows(9).any(|word| word.eq_ignore_ascii_case(b"microsoft")) => Self::Wsl2,
            _ => Self::Linux,
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Macos => "macos",
            Self::Linux => "linux",
            Self::Windows => "windows",
            Self::Wsl2 => "wsl2",
        }
    }
}

impl fmt::Display for OsFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { f.write_str(self.name()) }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProviderScope(u8);

impl Default for ProviderScope {
    fn default() -> Self { Self(7) }
}

impl ProviderScope {
    const PROVIDERS: [Provider; 3] = [Provider::Claude, Provider::Codex, Provider::Antigravity];

    pub fn parse(raw: &str) -> Option<Self> {
        let mut bits = 0;
        for provider in raw.split(',') {
            let bit = 1 << Provider::parse(provider)? as u8;
            if bits & bit != 0 { return None; }
            bits |= bit;
        }
        Self::from_bits(bits)
    }

    pub fn from_bits(bits: u8) -> Option<Self> {
        (1..=7).contains(&bits).then_some(Self(bits))
    }

    pub fn bits(self) -> u8 { self.0 }

    pub fn includes(self, provider: Provider) -> bool {
        self.0 & (1 << provider as u8) != 0
    }

    pub fn names(self) -> String {
        Self::PROVIDERS.into_iter().filter(|&provider| self.includes(provider))
            .map(|provider| provider.name().to_ascii_lowercase()).collect::<Vec<_>>().join(",")
    }
}

#[derive(Clone)]
pub struct PlatformConfig {
    pub os_family: OsFamily,
    pub home: PathBuf,
    pub env: BTreeMap<String, OsString>,
    pub wsl_users_dir: Option<PathBuf>,
    pub applications_dir: Option<PathBuf>,
    pub claude_dir: Option<PathBuf>,
    pub codex_dir: Option<PathBuf>,
    pub antigravity_dir: Option<PathBuf>,
    pub warden_dir: Option<PathBuf>,
    pub data_dir: Option<PathBuf>,
    pub provider_scope: ProviderScope,
}

impl PlatformConfig {
    pub fn new(os_family: OsFamily, home: PathBuf) -> Self {
        Self { os_family, home, env: BTreeMap::new(), wsl_users_dir: None, applications_dir: None,
            claude_dir: None, codex_dir: None, antigravity_dir: None, warden_dir: None, data_dir: None, provider_scope: ProviderScope::default() }
    }

    pub fn host() -> Self {
        let keys = ["HOME", "USERPROFILE", "ALLOWANCE_INDEX_HOME", "XDG_DATA_HOME", "XDG_CONFIG_HOME", "LOCALAPPDATA", "APPDATA",
            "WARDEN_SUPPORT_DIR", "CLAUDE_CONFIG_DIR", "CODEX_HOME", "WSL_DISTRO_NAME", "WSL_INTEROP", "PATH",
            "ALLOWANCE_INDEX_CLAUDE_PLAN", "ALLOWANCE_INDEX_ANTIGRAVITY_PLAN"];
        let env = keys.into_iter().filter_map(|key| std::env::var_os(key).map(|v| (key.to_owned(), v))).collect();
        let target = std::env::consts::OS;
        let version = if target == "linux" && !env_flag(&env, "WSL_DISTRO_NAME") && !env_flag(&env, "WSL_INTEROP") {
            fs::read("/proc/version").unwrap_or_default()
        } else { Vec::new() };
        let os_family = OsFamily::detect(target, &env, &version);
        let home_keys = if os_family == OsFamily::Windows { ["USERPROFILE", "HOME"] } else { ["HOME", "USERPROFILE"] };
        let home = home_keys.iter().filter_map(|key| env.get(*key)).find(|value| !value.is_empty())
            .map(PathBuf::from).or_else(std::env::home_dir).unwrap_or_else(|| PathBuf::from("."));
        let mut config = Self::new(os_family, home);
        config.env = env;
        if os_family == OsFamily::Wsl2 {
            config.wsl_users_dir = Some("/mnt/c/Users".into());
        }
        if os_family == OsFamily::Macos {
            config.applications_dir = Some("/Applications".into());
        }
        config
    }

    pub fn env_text(&self, name: &str) -> Option<&str> {
        self.env.get(name)?.to_str().filter(|value| !value.is_empty())
    }

    fn env_path(&self, name: &str) -> Option<PathBuf> {
        self.env.get(name).filter(|value| !value.is_empty()).map(PathBuf::from)
    }

    pub fn native_data_dir(&self) -> PathBuf {
        self.data_dir.clone().or_else(|| self.env_path("ALLOWANCE_INDEX_HOME"))
            .or_else(|| self.env_path("XDG_DATA_HOME").map(|path| path.join("allowance-index")))
            .unwrap_or_else(|| match self.os_family {
                OsFamily::Macos => self.home.join("Library/Application Support/allowance-index"),
                OsFamily::Windows => self.local_appdata().join("allowance-index"),
                OsFamily::Linux | OsFamily::Wsl2 => self.legacy_data_dir(),
            })
    }

    pub fn legacy_data_dir(&self) -> PathBuf {
        self.home.join(".local/share/allowance-index")
    }

    pub fn warden_support_dir(&self) -> PathBuf {
        self.warden_dir.clone().or_else(|| self.env_path("WARDEN_SUPPORT_DIR")).unwrap_or_else(|| match self.os_family {
            OsFamily::Macos => self.home.join("Library/Application Support/Warden"),
            OsFamily::Windows => self.local_appdata().join("Warden"),
            OsFamily::Linux | OsFamily::Wsl2 => self.env_path("XDG_DATA_HOME")
                .unwrap_or_else(|| self.home.join(".local/share")).join("warden"),
        })
    }

    pub fn windows_install_dir(&self) -> PathBuf {
        self.local_appdata().join("Programs").join("caix")
    }

    fn local_appdata(&self) -> PathBuf {
        self.env_path("LOCALAPPDATA").unwrap_or_else(|| self.home.join("AppData/Local"))
    }

    fn roaming_appdata(&self) -> PathBuf {
        self.env_path("APPDATA").unwrap_or_else(|| self.home.join("AppData/Roaming"))
    }

    fn windows_homes(&self) -> Vec<PathBuf> {
        let Some(root) = self.wsl_users_dir.as_ref().filter(|_| self.os_family == OsFamily::Wsl2) else {
            return Vec::new();
        };
        let mut homes: Vec<_> = fs::read_dir(root).into_iter().flatten().flatten().filter(|entry| {
            let name = entry.file_name();
            entry.file_type().is_ok_and(|kind| kind.is_dir())
                && !name.as_encoded_bytes().starts_with(b".")
                && !["Public", "Default", "Default User", "All Users"].iter()
                    .any(|skip| name.as_encoded_bytes().eq_ignore_ascii_case(skip.as_bytes()))
        }).map(|entry| entry.path()).collect();
        homes.sort_unstable();
        homes
    }

    fn cli_dirs(&self, explicit: &Option<PathBuf>, env: &str, name: &str) -> Vec<PathBuf> {
        if let Some(path) = explicit.clone().or_else(|| self.env_path(env)) {
            return vec![path];
        }
        let mut dirs = vec![self.home.join(name)];
        dirs.extend(self.windows_homes().into_iter().map(|home| home.join(name)).filter(|path| path.is_dir()));
        dirs
    }

    pub fn claude_dirs(&self) -> Vec<PathBuf> {
        self.cli_dirs(&self.claude_dir, "CLAUDE_CONFIG_DIR", ".claude")
    }

    pub fn codex_dirs(&self) -> Vec<PathBuf> {
        self.cli_dirs(&self.codex_dir, "CODEX_HOME", ".codex")
    }

    pub fn antigravity_dir(&self) -> PathBuf {
        self.antigravity_dir.clone().unwrap_or_else(|| self.home.join(".gemini/antigravity-cli"))
    }

    fn mac_app(&self, app: &str) -> bool {
        self.home.join("Applications").join(app).is_dir() ||
            self.applications_dir.as_ref().is_some_and(|base| base.join(app).is_dir())
    }

    fn claude_desktop(&self) -> bool {
        match self.os_family {
            OsFamily::Macos => self.mac_app("Claude.app") || self.home.join("Library/Application Support/Claude").is_dir(),
            OsFamily::Windows => self.roaming_appdata().join("Claude").is_dir() || self.local_appdata().join("AnthropicClaude").is_dir(),
            OsFamily::Wsl2 | OsFamily::Linux => self.home.join(".config/Claude").is_dir() ||
                self.windows_homes().iter().any(|home| home.join("AppData/Roaming/Claude").is_dir()),
        }
    }

    fn codex_desktop(&self, dirs: &[PathBuf]) -> bool {
        let app = match self.os_family {
            OsFamily::Macos => self.mac_app("Codex.app") || self.home.join("Library/Application Support/Codex").is_dir(),
            OsFamily::Windows => self.roaming_appdata().join("Codex").is_dir() || self.local_appdata().join("Programs/codex").is_dir(),
            OsFamily::Wsl2 | OsFamily::Linux => self.home.join(".config/Codex").is_dir() || self.windows_homes().iter().any(|home|
                home.join("AppData/Roaming/Codex").is_dir() || home.join("AppData/Local/Programs/codex").is_dir()),
        };
        app || dirs.iter().any(|dir| dir.join(".codex-global-state.json").is_file())
    }

    fn antigravity(&self) -> bool {
        let app = match self.os_family {
            OsFamily::Macos => self.mac_app("Antigravity.app"),
            OsFamily::Windows => self.local_appdata().join("Programs/Antigravity").is_dir(),
            OsFamily::Wsl2 | OsFamily::Linux => self.home.join(".config/Antigravity").is_dir() ||
                self.windows_homes().iter().any(|home|
                    home.join("AppData/Local/Programs/Antigravity").is_dir() || home.join(".gemini/antigravity").is_dir()),
        };
        app || [".gemini/antigravity", ".gemini/antigravity-cli"].iter().any(|dir| self.home.join(dir).is_dir())
    }


}

fn env_flag(env: &BTreeMap<String, OsString>, name: &str) -> bool {
    env.get(name).is_some_and(|value| !value.is_empty())
}

fn hook_configured(path: &Path) -> bool {
    let Ok(raw) = fs::read(path) else { return false; };
    let command = Value::parse(&raw).and_then(|row| row.fields([b"statusLine"]))
        .and_then(|[status]| status.fields([b"command"])).and_then(|[command]| command.bytes());
    command.is_some_and(|cmd| {
        let contains = |needle: &[u8]| cmd.windows(needle.len()).any(|part| part == needle);
        contains(b"hook claude-status")
            && (contains(b"caix") || contains(b"allowance-index")
                || cmd.starts_with(b"powershell.exe -NoProfile -NonInteractive -Command \"& ([Text.Encoding]::UTF8.GetString"))
    })
}

#[derive(Clone, Debug)]
pub struct SurfaceDiagnostic {
    pub id: &'static str,
    pub provider: &'static str,
    pub surface_kind: &'static str,
    pub os_family: OsFamily,
    pub detected: bool,
    pub meter_mode: &'static str,
    pub priced_work_usd: f64,
    pub paired_windows: usize,
    pub setup_hint: &'static str,
}

impl Encode for SurfaceDiagnostic {
    fn encode(&self, out: &mut String) {
        write!(out, concat!(r#"{{"id":"{}","provider":"{}","surface_kind":"{}","os_family":"{}","#,
            r#""detected":{},"meter_mode":"{}","priced_work_usd":{},"paired_windows":{},"setup_hint":"#),
            self.id, self.provider, self.surface_kind, self.os_family, self.detected, self.meter_mode,
            self.priced_work_usd, self.paired_windows).unwrap();
        json::string(out, self.setup_hint);
        out.push('}');
    }
}

pub(crate) fn surfaces(
    config: &PlatformConfig, include_warden: bool, windows: &[WindowObservation],
    readings: &[ReadingJournalRecord], claude_usd: f64, antigravity_usd: f64,
) -> Vec<SurfaceDiagnostic> {
    use Provider::{Antigravity, Claude, Codex};
    use WindowKind::{FiveHour, GeminiFiveHour, StepBlock, StepOne};
    let claude = config.provider_scope.includes(Claude);
    let codex = config.provider_scope.includes(Codex);
    let claude_dirs = if claude { config.claude_dirs() } else { Vec::new() };
    let codex_dirs = if codex { config.codex_dirs() } else { Vec::new() };
    let claude_cli = claude_dirs.iter().any(|dir| dir.join("projects").is_dir() || dir.join("settings.json").is_file());
    let codex_cli = codex_dirs.iter().any(|dir| dir.join("sessions").is_dir() || dir.join("archived_sessions").is_dir());
    let claude_desktop = claude && config.claude_desktop();
    let codex_desktop = codex && config.codex_desktop(&codex_dirs);
    let claude_hook = claude_dirs.iter().any(|dir| hook_configured(&dir.join("settings.json")));
    let warden = include_warden && {
        let dir = config.warden_support_dir();
        ["usage.json", "quota-ledger.json", "usage-readings.jsonl"].iter().any(|name| dir.join(name).is_file())
    };
    let has = |provider| readings.iter().any(|row| row.provider == provider);
    let hook = |provider| readings.iter().any(|row| row.provider == provider && row.source == ReadingSource::StatusLine);
    let claude_hook = claude_hook || hook(Claude);
    let claude_mode = if claude_hook { "status_hook" } else if warden && has(Claude) {
        "warden_optional"
    } else if has(Claude) { "manual_or_import" } else { "unconfigured" };

    let amount = |provider| windows.iter().filter(|row| row.provider == provider &&
        matches!(row.kind, FiveHour | StepBlock | GeminiFiveHour)).map(|row| row.priced_list_usd).sum::<f64>();
    let paired = |provider| windows.iter().filter(|row| row.provider == provider &&
        row.kind != StepOne && row.coverage_ok && row.priced_list_usd > 0.0).count();
    let surface = |id, provider, surface_kind, detected, meter_mode, priced_work_usd, paired_windows, setup_hint|
        SurfaceDiagnostic { id, provider, surface_kind, os_family: config.os_family, detected, meter_mode, priced_work_usd, paired_windows, setup_hint };
    let claude_manual = "Use caix record claude --window 7d --used <pct> or caix import-usage <file> --provider claude.";
    vec![
        surface("codex-cli", "Codex", "cli", codex_cli, if codex_cli { "native_log" } else { "unconfigured" }, amount(Codex), paired(Codex),
            if codex_cli { "" } else { "Reads Codex rollout logs automatically when sessions are present." }),
        surface("codex-desktop", "Codex", "desktop", codex_desktop, if codex_desktop && codex_cli { "native_log" }
            else if codex_desktop || has(Codex) { "manual_or_import" } else { "unconfigured" },
            if codex_desktop { amount(Codex) } else { 0.0 }, if codex_desktop { paired(Codex) } else { 0 },
            if codex_cli { "" } else { "Use caix record codex --window 7d --used <pct> or caix import-usage <file> --provider codex." }),
        surface("claude-cli", "Claude", "cli", claude_cli, if claude_cli { claude_mode } else { "unconfigured" },
            claude_usd.max(amount(Claude)), paired(Claude),
            if claude_cli && claude_mode == "unconfigured" { "Set the Claude Code statusLine command to caix hook claude-status." }
            else if claude_cli { "" } else { claude_manual }),
        surface("claude-desktop", "Claude", "desktop", claude_desktop, if has(Claude) && claude_desktop { "manual_or_import" } else { "unconfigured" },
            0.0, if claude_desktop && !claude_cli { paired(Claude) } else { 0 }, if claude_desktop && !has(Claude) { claude_manual } else { "" }),
        surface("antigravity", "Antigravity", "hook",
            config.provider_scope.includes(Antigravity) &&
                (config.antigravity() || has(Antigravity) || antigravity::has_transcripts(&config.antigravity_dir())),
            if hook(Antigravity) { "status_hook" } else if has(Antigravity) { "manual_or_import" } else { "unconfigured" },
            antigravity_usd.max(amount(Antigravity)), paired(Antigravity),
            if has(Antigravity) { "" } else { "Pipe saved status JSON to caix hook agy-status or use caix record antigravity --window gemini-7d --used <pct>." }),
        surface("warden", "System", "adapter", warden, if warden { "warden_optional" } else { "unconfigured" },
            0.0, 0, ""),
    ]
}
