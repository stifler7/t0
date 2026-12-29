use crate::detect::{command_exists, expand_tilde, home_dir};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AccessMode {
    ReadOnly,
    #[default]
    Supervised,
    FullAccess,
}

impl AccessMode {
    pub fn next(self) -> Self {
        match self {
            Self::ReadOnly => Self::Supervised,
            Self::Supervised => Self::FullAccess,
            Self::FullAccess => Self::ReadOnly,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "Read-Only",
            Self::Supervised => "Supervised",
            Self::FullAccess => "Full Access",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Supervised => "supervised",
            Self::FullAccess => "full_access",
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::ReadOnly => 0,
            Self::Supervised => 1,
            Self::FullAccess => 2,
        }
    }

    /// Caps `self` at `max`, returning the stricter (lower-privilege) of the two.
    pub fn cap(self, max: Self) -> Self {
        if self.rank() <= max.rank() { self } else { max }
    }

    pub fn cli_flags(self, provider: &str) -> Vec<String> {
        match provider.trim().to_ascii_lowercase().as_str() {
            "claude" => match self {
                Self::ReadOnly => vec!["--permission-mode".into(), "plan".into()],
                Self::Supervised => Vec::new(),
                Self::FullAccess => vec!["--dangerously-skip-permissions".into()],
            },
            "codex" => match self {
                Self::ReadOnly => vec![
                    "--ask-for-approval".into(),
                    "on-request".into(),
                    "--sandbox".into(),
                    "read-only".into(),
                ],
                Self::Supervised => vec![
                    "--ask-for-approval".into(),
                    "on-request".into(),
                    "--sandbox".into(),
                    "workspace-write".into(),
                ],
                Self::FullAccess => vec!["--dangerously-bypass-approvals-and-sandbox".into()],
            },
            _ => Vec::new(),
        }
    }
}

impl fmt::Display for AccessMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for AccessMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read-only" | "read_only" | "ro" => Ok(Self::ReadOnly),
            "supervised" | "default" => Ok(Self::Supervised),
            "full-access" | "full_access" | "yolo" => Ok(Self::FullAccess),
            other => anyhow::bail!("unknown access mode: '{other}'"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BillingMode {
    #[default]
    Auto,
    Subscription,
    ApiKey,
}

impl BillingMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Subscription => "subscription",
            Self::ApiKey => "api_key",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Subscription => "Subscription",
            Self::ApiKey => "API Key",
        }
    }
}

impl fmt::Display for BillingMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LaunchMode {
    #[default]
    Work,
    Split,
    Tab,
}

impl LaunchMode {
    pub fn next(self) -> Self {
        match self {
            Self::Work => Self::Split,
            Self::Split => Self::Tab,
            Self::Tab => Self::Work,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Work => "Work",
            Self::Split => "Split",
            Self::Tab => "Tab",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GeneralConfig {
    #[serde(default = "default_terminal")]
    pub terminal: String,
    #[serde(default)]
    pub default_mode: LaunchMode,
    #[serde(default)]
    pub default_access_mode: AccessMode,
    #[serde(default = "default_db_path")]
    pub db_path: String,
    #[serde(default = "default_true")]
    pub enforce_quota_guardrails: bool,
}

fn default_terminal() -> String {
    "auto".to_string()
}

fn default_db_path() -> String {
    "~/.t0/t0.db".to_string()
}

fn default_true() -> bool {
    true
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            terminal: default_terminal(),
            default_mode: LaunchMode::Work,
            default_access_mode: AccessMode::default(),
            db_path: default_db_path(),
            enforce_quota_guardrails: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_bind")]
    pub bind: String,
    #[serde(default = "default_port")]
    pub port: u16,
}

fn default_bind() -> String {
    "tailscale".to_string()
}

fn default_port() -> u16 {
    7420
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            bind: default_bind(),
            port: default_port(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotifyConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_webhook_url_env")]
    pub webhook_url_env: String,
    #[serde(default)]
    pub events: Vec<String>,
}

fn default_webhook_url_env() -> String {
    "T0_NOTIFY_WEBHOOK_URL".to_string()
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            webhook_url_env: default_webhook_url_env(),
            events: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HooksConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub notify: NotifyConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelegramSection {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_tg_token_env")]
    pub bot_token_env: String,
    #[serde(default)]
    pub allowed_user_ids: Vec<i64>,
}

fn default_tg_token_env() -> String {
    "T0_TELEGRAM_BOT_TOKEN".to_string()
}

impl Default for TelegramSection {
    fn default() -> Self {
        Self {
            enabled: false,
            bot_token_env: default_tg_token_env(),
            allowed_user_ids: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostConfig {
    pub url: String,
    #[serde(default = "default_host_token_env")]
    pub token_env: String,
    #[serde(default)]
    pub ssh: Option<String>,
}

fn default_host_token_env() -> String {
    "T0_HOST_TOKEN".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileConfig {
    pub key: String,
    pub group: String,
    pub name: String,
    pub provider: String,
    /// Shell invocation typed into an idle pane (Work mode)
    pub shell_command: String,
    /// Full spawn argv used when opening a fresh split or tab
    pub spawn_args: Vec<String>,
    #[serde(default)]
    pub home: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub access_mode: AccessMode,
    #[serde(default)]
    pub billing_mode: BillingMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_token_budget: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ShellConfig {
    pub key: String,
    pub name: String,
    #[serde(default)]
    pub shell_command: String,
    pub spawn_args: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct T0Config {
    #[serde(default)]
    pub general: GeneralConfig,
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub hooks: HooksConfig,
    #[serde(default)]
    pub telegram: TelegramSection,
    #[serde(default)]
    pub hosts: BTreeMap<String, HostConfig>,
    #[serde(default)]
    pub profiles: Vec<ProfileConfig>,
    #[serde(default)]
    pub shells: Vec<ShellConfig>,
    #[serde(default)]
    pub projects: Vec<String>,
}

impl T0Config {
    pub fn default_path() -> PathBuf {
        home_dir().join(".config").join("t0").join("config.toml")
    }

    pub fn load_or_discover(path: Option<&Path>) -> Result<(Self, PathBuf)> {
        let p = path.map(PathBuf::from).unwrap_or_else(Self::default_path);
        if p.exists() {
            let text = fs::read_to_string(&p)
                .with_context(|| format!("reading config {}", p.display()))?;
            let cfg: Self =
                toml::from_str(&text).with_context(|| format!("parsing TOML {}", p.display()))?;
            return Ok((cfg, p));
        }
        Ok((Self::discover(), p))
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating dir {}", parent.display()))?;
        }
        let content = toml::to_string_pretty(self).context("serializing config to TOML")?;
        let header = "# Terminal Zero (t0) configuration\n# Zero Electron · Zero Harness · Zero Mini-Tmux\n\n";
        fs::write(path, format!("{header}{content}"))
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(())
    }

    /// Auto-discovers installed Codex, Claude, Antigravity profiles and local shells.
    pub fn discover() -> Self {
        let home = home_dir();
        let mut profiles = Vec::new();
        // Single-char keys avoiding TUI navigation/layout/action keys (including 'z' for Zoom) and shell keys 7/8/9.
        let mut key_idx: usize = 0;
        let mut next_key = || next_profile_key(&mut key_idx);

        #[cfg(windows)]
        let win_shell: &'static str = if command_exists("pwsh") {
            "pwsh.exe"
        } else {
            "powershell.exe"
        };

        let make_spawn = |cmd: &str| -> Vec<String> {
            #[cfg(windows)]
            {
                vec![
                    win_shell.into(),
                    "-NoLogo".into(),
                    "-NoExit".into(),
                    "-Command".into(),
                    cmd.into(),
                ]
            }
            #[cfg(not(windows))]
            {
                vec!["sh".into(), "-lc".into(), cmd.into()]
            }
        };

        // 1. Codex profiles (~/.codex, ~/.codex_personal, ~/.codex_plus, etc.)
        let mut codex_candidates: Vec<(String, String, bool)> = Vec::new();
        if home.join(".codex").exists() || command_exists("codex") {
            codex_candidates.push(("codex".into(), "~/.codex".into(), false));
        }
        for dir_name in collect_extra_profile_dirs(&home, ".codex_") {
            let suffix = dir_name.trim_start_matches(".codex_");
            let cli_name = format!("codex-{suffix}");
            codex_candidates.push((cli_name, format!("~/{dir_name}"), true));
        }
        for (name, tilde_home, is_extra) in codex_candidates {
            let key = next_key();
            let (shell_command, env) = if is_extra {
                resolve_extra_profile_command(
                    &name,
                    "codex",
                    "CODEX_HOME",
                    &tilde_home,
                    command_exists(&name),
                )
            } else {
                (name.clone(), BTreeMap::new())
            };
            profiles.push(ProfileConfig {
                key,
                group: "CODEX".into(),
                spawn_args: make_spawn(&shell_command),
                shell_command,
                name,
                provider: "codex".into(),
                home: Some(tilde_home),
                env,
                access_mode: AccessMode::default(),
                billing_mode: BillingMode::Auto,
                daily_token_budget: None,
            });
        }

        // 2. Claude profiles (~/.claude, ~/.claude_personal, ~/.claude_work, etc.)
        let mut claude_candidates: Vec<(String, String, bool)> = Vec::new();
        if home.join(".claude").exists() || command_exists("claude") {
            claude_candidates.push(("claude".into(), "~/.claude".into(), false));
        }
        for dir_name in collect_extra_profile_dirs(&home, ".claude_") {
            let suffix = dir_name.trim_start_matches(".claude_");
            let cli_name = format!("claude-{suffix}");
            claude_candidates.push((cli_name, format!("~/{dir_name}"), true));
        }
        for (name, tilde_home, is_extra) in claude_candidates {
            let key = next_key();
            let (shell_command, env) = if is_extra {
                resolve_extra_profile_command(
                    &name,
                    "claude",
                    "CLAUDE_CONFIG_DIR",
                    &tilde_home,
                    command_exists(&name),
                )
            } else {
                (name.clone(), BTreeMap::new())
            };
            profiles.push(ProfileConfig {
                key,
                group: "CLAUDE".into(),
                spawn_args: make_spawn(&shell_command),
                shell_command,
                name,
                provider: "claude".into(),
                home: Some(tilde_home),
                env,
                access_mode: AccessMode::default(),
                billing_mode: BillingMode::Auto,
                daily_token_budget: None,
            });
        }

        // 3. Antigravity (agy)
        if home.join(".gemini").join("antigravity-cli").exists() || command_exists("agy") {
            profiles.push(ProfileConfig {
                key: "a".into(),
                group: "ANTIGRAVITY".into(),
                name: "agy".into(),
                provider: "agy".into(),
                shell_command: "agy".into(),
                spawn_args: make_spawn("agy"),
                home: Some("~/.gemini/antigravity-cli".into()),
                env: BTreeMap::new(),
                access_mode: AccessMode::default(),
                billing_mode: BillingMode::Auto,
                daily_token_budget: None,
            });
        }

        // 4. Shells & tools
        let mut shells = Vec::new();
        #[cfg(windows)]
        {
            shells.push(ShellConfig {
                key: "7".into(),
                name: if win_shell == "pwsh.exe" {
                    "pwsh"
                } else {
                    "powershell"
                }
                .into(),
                shell_command: String::new(),
                spawn_args: vec![win_shell.into(), "-NoLogo".into()],
            });
            let git_bash = "C:/Program Files/Git/bin/bash.exe";
            if Path::new(git_bash).exists() {
                shells.push(ShellConfig {
                    key: "8".into(),
                    name: "git bash".into(),
                    shell_command: format!("& '{git_bash}' -l"),
                    spawn_args: vec![git_bash.into(), "-l".into()],
                });
            }
            if command_exists("wsl") {
                shells.push(ShellConfig {
                    key: "9".into(),
                    name: "wsl ubuntu".into(),
                    shell_command: "wsl.exe -d Ubuntu".into(),
                    spawn_args: vec!["wsl.exe".into(), "-d".into(), "Ubuntu".into()],
                });
            }
            if command_exists("lazygit") {
                shells.push(ShellConfig {
                    key: "g".into(),
                    name: "lazygit".into(),
                    shell_command: "lazygit".into(),
                    spawn_args: make_spawn("lazygit"),
                });
            }
        }
        #[cfg(not(windows))]
        {
            let sh = std::env::var("SHELL").unwrap_or_else(|_| "/bin/bash".into());
            shells.push(ShellConfig {
                key: "7".into(),
                name: Path::new(&sh)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| "shell".into()),
                shell_command: String::new(),
                spawn_args: vec![sh],
            });
            if command_exists("lazygit") {
                shells.push(ShellConfig {
                    key: "g".into(),
                    name: "lazygit".into(),
                    shell_command: "lazygit".into(),
                    spawn_args: vec!["lazygit".into()],
                });
            }
        }

        Self {
            general: GeneralConfig::default(),
            server: ServerConfig::default(),
            hooks: HooksConfig::default(),
            telegram: TelegramSection::default(),
            hosts: BTreeMap::new(),
            profiles,
            shells,
            projects: Vec::new(),
        }
    }
}

const DISCOVER_KEY_POOL: &[char] = &['1', '2', '3', '4', '5', '6', 'w', '0'];

fn next_profile_key(key_idx: &mut usize) -> String {
    let key = DISCOVER_KEY_POOL
        .get(*key_idx)
        .map(|c| c.to_string())
        .unwrap_or_default();
    *key_idx = key_idx.saturating_add(1);
    key
}

fn collect_extra_profile_dirs(home: &Path, dot_prefix: &str) -> Vec<String> {
    let Ok(entries) = fs::read_dir(home) else {
        return Vec::new();
    };
    let mut extras: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with(dot_prefix) && e.path().is_dir() {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    extras.sort();
    extras
}

fn resolve_extra_profile_command(
    cli_name: &str,
    base_cmd: &str,
    env_key: &str,
    tilde_home: &str,
    has_cli: bool,
) -> (String, BTreeMap<String, String>) {
    let mut env = BTreeMap::new();
    if has_cli {
        (cli_name.to_string(), env)
    } else {
        env.insert(
            env_key.to_string(),
            expand_tilde(tilde_home).to_string_lossy().to_string(),
        );
        (base_cmd.to_string(), env)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_toml() {
        let cfg = T0Config::discover();
        let s = toml::to_string_pretty(&cfg).unwrap();
        let parsed: T0Config = toml::from_str(&s).unwrap();
        assert_eq!(parsed.server.port, 7420);
        assert_eq!(parsed.general.terminal, "auto");
    }

    #[test]
    fn launch_mode_cycles() {
        assert_eq!(LaunchMode::Work.next(), LaunchMode::Split);
        assert_eq!(LaunchMode::Split.next(), LaunchMode::Tab);
        assert_eq!(LaunchMode::Tab.next(), LaunchMode::Work);
    }

    #[test]
    fn extra_profile_falls_back_to_env_when_wrapper_missing() {
        let (cmd, env) = resolve_extra_profile_command(
            "codex-personal",
            "codex",
            "CODEX_HOME",
            "~/.codex_personal",
            false,
        );
        assert_eq!(cmd, "codex");
        assert_eq!(
            env.get("CODEX_HOME").map(String::as_str),
            Some(expand_tilde("~/.codex_personal").to_string_lossy().as_ref())
        );

        let (cmd_wrapper, env_wrapper) = resolve_extra_profile_command(
            "codex-personal",
            "codex",
            "CODEX_HOME",
            "~/.codex_personal",
            true,
        );
        assert_eq!(cmd_wrapper, "codex-personal");
        assert!(env_wrapper.is_empty());

        let (claude_cmd, claude_env) = resolve_extra_profile_command(
            "claude-work",
            "claude",
            "CLAUDE_CONFIG_DIR",
            "~/.claude_work",
            false,
        );
        assert_eq!(claude_cmd, "claude");
        assert_eq!(
            claude_env.get("CLAUDE_CONFIG_DIR").map(String::as_str),
            Some(expand_tilde("~/.claude_work").to_string_lossy().as_ref())
        );
    }

    #[test]
    fn access_mode_parsing_cycling_display_and_cli_flags() {
        assert_eq!(AccessMode::default(), AccessMode::Supervised);
        assert_eq!(AccessMode::ReadOnly.next(), AccessMode::Supervised);
        assert_eq!(AccessMode::Supervised.next(), AccessMode::FullAccess);
        assert_eq!(AccessMode::FullAccess.next(), AccessMode::ReadOnly);

        assert_eq!(AccessMode::ReadOnly.label(), "Read-Only");
        assert_eq!(AccessMode::Supervised.label(), "Supervised");
        assert_eq!(AccessMode::FullAccess.label(), "Full Access");

        assert_eq!(AccessMode::ReadOnly.as_str(), "read_only");
        assert_eq!(AccessMode::Supervised.as_str(), "supervised");
        assert_eq!(AccessMode::FullAccess.as_str(), "full_access");

        assert_eq!(
            AccessMode::FullAccess.cap(AccessMode::ReadOnly),
            AccessMode::ReadOnly
        );
        assert_eq!(
            AccessMode::FullAccess.cap(AccessMode::Supervised),
            AccessMode::Supervised
        );
        assert_eq!(
            AccessMode::ReadOnly.cap(AccessMode::FullAccess),
            AccessMode::ReadOnly
        );
        assert_eq!(
            AccessMode::Supervised.cap(AccessMode::FullAccess),
            AccessMode::Supervised
        );

        for mode in [
            AccessMode::ReadOnly,
            AccessMode::Supervised,
            AccessMode::FullAccess,
        ] {
            let roundtrip: AccessMode = mode.to_string().parse().unwrap();
            assert_eq!(roundtrip, mode);
        }

        for alias in ["read-only", "read_only", "ro", " RO "] {
            assert_eq!(alias.parse::<AccessMode>().unwrap(), AccessMode::ReadOnly);
        }
        for alias in ["supervised", "default", "DEFAULT"] {
            assert_eq!(alias.parse::<AccessMode>().unwrap(), AccessMode::Supervised);
        }
        for alias in ["full-access", "full_access", "yolo", "YOLO"] {
            assert_eq!(alias.parse::<AccessMode>().unwrap(), AccessMode::FullAccess);
        }
        assert!("unrestricted".parse::<AccessMode>().is_err());

        assert_eq!(
            AccessMode::ReadOnly.cli_flags("Claude"),
            vec!["--permission-mode", "plan"]
        );
        assert!(AccessMode::Supervised.cli_flags("CLAUDE").is_empty());
        assert_eq!(
            AccessMode::FullAccess.cli_flags("claude"),
            vec!["--dangerously-skip-permissions"]
        );

        assert_eq!(
            AccessMode::ReadOnly.cli_flags("Codex"),
            vec!["--ask-for-approval", "on-request", "--sandbox", "read-only"]
        );
        assert_eq!(
            AccessMode::Supervised.cli_flags("codex"),
            vec![
                "--ask-for-approval",
                "on-request",
                "--sandbox",
                "workspace-write"
            ]
        );
        assert_eq!(
            AccessMode::FullAccess.cli_flags("CODEX"),
            vec!["--dangerously-bypass-approvals-and-sandbox"]
        );

        for mode in [
            AccessMode::ReadOnly,
            AccessMode::Supervised,
            AccessMode::FullAccess,
        ] {
            assert!(mode.cli_flags("agy").is_empty());
            assert!(mode.cli_flags("other").is_empty());
        }
    }

    #[test]
    fn legacy_v02_toml_parses_with_v03_defaults() {
        let legacy_toml = r#"
[general]
terminal = "wezterm"
default_mode = "split"
db_path = "~/.t0/t0.db"

[server]
bind = "127.0.0.1"
port = 7420

[hooks]
enabled = true

[[profiles]]
key = "1"
group = "CODEX"
name = "codex"
provider = "codex"
shell_command = "codex"
spawn_args = ["codex"]
"#;
        let cfg: T0Config = toml::from_str(legacy_toml).expect("legacy v0.2 TOML must parse");
        assert_eq!(cfg.general.default_access_mode, AccessMode::Supervised);
        assert!(cfg.hooks.enabled);
        assert!(!cfg.hooks.notify.enabled);
        assert_eq!(cfg.hooks.notify.webhook_url_env, "T0_NOTIFY_WEBHOOK_URL");
        assert!(cfg.hooks.notify.events.is_empty());
        assert!(!cfg.telegram.enabled);
        assert_eq!(cfg.telegram.bot_token_env, "T0_TELEGRAM_BOT_TOKEN");
        assert!(cfg.telegram.allowed_user_ids.is_empty());
        assert!(cfg.hosts.is_empty());
        assert_eq!(cfg.profiles.len(), 1);
        assert_eq!(cfg.profiles[0].access_mode, AccessMode::Supervised);
    }

    #[test]
    fn projects_defaults_empty_and_roundtrips() {
        let legacy_toml = r#"
[general]
terminal = "auto"
"#;
        let parsed_legacy: T0Config =
            toml::from_str(legacy_toml).expect("legacy config without projects must parse");
        assert!(parsed_legacy.projects.is_empty());

        let mut cfg = T0Config::discover();
        cfg.projects = vec![
            "D:\\wezterm-plugin".to_string(),
            "~/code/other-repo".to_string(),
        ];
        let serialized = toml::to_string_pretty(&cfg).expect("serialize config with projects");
        let roundtripped: T0Config =
            toml::from_str(&serialized).expect("parse config with projects");
        assert_eq!(roundtripped.projects, cfg.projects);
    }

    #[test]
    fn discover_key_pool_avoids_cockpit_action_and_navigation_keys() {
        let cfg = T0Config::discover();
        let forbidden = ["b", "f", "h", "i", "m", "n", "v", "y", "z"];
        for p in &cfg.profiles {
            let lower = p.key.to_ascii_lowercase();
            assert!(
                !forbidden.contains(&lower.as_str()),
                "profile '{}' key '{}' collides with TUI action/navigation key",
                p.name,
                p.key
            );
        }
    }

    #[test]
    fn billing_mode_and_guardrail_defaults_on_legacy_toml() {
        let legacy_toml = r#"
[general]
terminal = "auto"

[[profiles]]
key = "1"
group = "CLAUDE"
name = "claude"
provider = "claude"
shell_command = "claude"
spawn_args = ["claude"]
"#;
        let cfg: T0Config = toml::from_str(legacy_toml).expect("legacy TOML must parse");
        assert!(cfg.general.enforce_quota_guardrails);
        assert_eq!(cfg.profiles[0].billing_mode, BillingMode::Auto);
        assert_eq!(cfg.profiles[0].daily_token_budget, None);

        assert_eq!(BillingMode::Auto.as_str(), "auto");
        assert_eq!(BillingMode::Auto.label(), "Auto");
        assert_eq!(BillingMode::Subscription.as_str(), "subscription");
        assert_eq!(BillingMode::Subscription.label(), "Subscription");
        assert_eq!(BillingMode::ApiKey.as_str(), "api_key");
        assert_eq!(BillingMode::ApiKey.label(), "API Key");
        assert_eq!(BillingMode::ApiKey.to_string(), "api_key");

        let explicit_toml = r#"
[general]
enforce_quota_guardrails = false

[[profiles]]
key = "2"
group = "CODEX"
name = "codex"
provider = "codex"
shell_command = "codex"
spawn_args = ["codex"]
billing_mode = "api_key"
daily_token_budget = 250000
"#;
        let explicit: T0Config = toml::from_str(explicit_toml).expect("explicit TOML must parse");
        assert!(!explicit.general.enforce_quota_guardrails);
        assert_eq!(explicit.profiles[0].billing_mode, BillingMode::ApiKey);
        assert_eq!(explicit.profiles[0].daily_token_budget, Some(250_000));
    }

    #[test]
    fn discover_overflow_profiles_do_not_reuse_z() {
        let mut idx = 0usize;
        let mut keys = Vec::new();
        for _ in 0..14 {
            keys.push(next_profile_key(&mut idx));
        }
        assert_eq!(&keys[..8], &["1", "2", "3", "4", "5", "6", "w", "0"]);
        assert!(keys[8..].iter().all(|k| k.is_empty()));
        assert!(!keys.iter().any(|k| k.eq_ignore_ascii_case("z")));
    }
}
