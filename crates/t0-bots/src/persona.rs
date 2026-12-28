use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use cron::Schedule;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use t0_core::expand_tilde;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BotConfig {
    pub name: String,
    pub profile: String,
    pub cwd: String,
    #[serde(default)]
    pub schedule: Option<String>,
    #[serde(default)]
    pub watch_dir: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub heartbeat_only: bool,
    #[serde(default)]
    pub precheck_cmd: Option<String>,
    #[serde(default)]
    pub headless: bool,
    #[serde(default)]
    pub access_mode: Option<String>,
    #[serde(default)]
    pub notify_webhook_env: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BotPersona {
    pub config: BotConfig,
    pub soul_md: String,
    pub memory_md: String,
    pub dir: PathBuf,
}

impl BotPersona {
    /// Resolves the bot's configured `cwd` with tilde expansion via `t0-core`.
    pub fn resolved_cwd(&self) -> PathBuf {
        expand_tilde(&self.config.cwd)
    }

    /// Computes the next scheduled UTC run time after `after`, if the bot is enabled
    /// and defines a valid cron `schedule`.
    pub fn next_run(&self, after: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
        if !self.config.enabled {
            return Ok(None);
        }
        let Some(expr) = self.config.schedule.as_deref() else {
            return Ok(None);
        };
        let sched = parse_cron_schedule(expr)?;
        Ok(sched.after(&after).next())
    }

    /// Builds a clean, control-character-sanitized single-line instruction referencing
    /// the bot's `SOUL.md` and `MEMORY.md` paths plus an optional trigger message.
    pub fn build_prompt(&self, trigger_message: Option<&str>) -> String {
        let soul_path = sanitize_single_line(&self.dir.join("SOUL.md").display().to_string());
        let memory_path = sanitize_single_line(&self.dir.join("MEMORY.md").display().to_string());
        let name = sanitize_single_line(&self.config.name);

        let mut prompt = format!(
            "Run bot '{name}'. Read persona instructions at {soul_path} and memory at {memory_path}."
        );
        if self.config.heartbeat_only {
            prompt.push_str(" Heartbeat mode: report concise findings and exit.");
        }
        if let Some(msg) = trigger_message {
            let clean = sanitize_single_line(msg);
            if !clean.is_empty() {
                prompt.push_str(" Trigger: ");
                prompt.push_str(&clean);
            }
        }
        prompt
    }

    /// Runs the optional `precheck_cmd` in `self.resolved_cwd()`.
    /// Returns `Ok(true)` if `precheck_cmd` is unset/blank, or if the command exits
    /// successfully with non-empty trimmed stdout.
    pub fn run_precheck(&self) -> Result<bool> {
        let Some(cmd) = self.config.precheck_cmd.as_deref() else {
            return Ok(true);
        };
        let cmd = cmd.trim();
        if cmd.is_empty() {
            return Ok(true);
        }
        if cmd.contains('\0') {
            bail!("precheck_cmd must not contain NUL bytes");
        }

        let cwd = self.resolved_cwd();

        #[cfg(windows)]
        let out = match std::process::Command::new("pwsh")
            .args(["-NoProfile", "-Command", cmd])
            .current_dir(&cwd)
            .output()
        {
            Ok(output) => output,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::process::Command::new("powershell")
                    .args(["-NoProfile", "-Command", cmd])
                    .current_dir(&cwd)
                    .output()
                    .with_context(|| format!("running precheck_cmd in {}", cwd.display()))?
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("running precheck_cmd in {}", cwd.display()));
            }
        };

        #[cfg(not(windows))]
        let out = std::process::Command::new("sh")
            .args(["-lc", cmd])
            .current_dir(&cwd)
            .output()
            .with_context(|| format!("running precheck_cmd in {}", cwd.display()))?;

        Ok(out.status.success() && !String::from_utf8_lossy(&out.stdout).trim().is_empty())
    }
}

fn sanitize_single_line(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Validates a bot identifier strictly against path traversal, hidden files,
/// filesystem separators, control characters, and Windows reserved device names.
///
/// Allowed format: `^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$`.
pub fn validate_bot_name(name: &str) -> Result<()> {
    if name.is_empty() || name.len() > 64 {
        bail!("bot name must be 1..=64 ASCII characters");
    }

    let bytes = name.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        bail!("bot name '{name}' must start with an ASCII letter or digit");
    }

    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
    {
        bail!("bot name '{name}' may only contain ASCII letters, digits, '-' and '_'");
    }

    let upper = name.to_ascii_uppercase();
    const RESERVED: &[&str] = &[
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    if RESERVED.contains(&upper.as_str()) {
        bail!("bot name '{name}' is a reserved filesystem name");
    }

    Ok(())
}

/// Parses either a standard 5-field cron expression (`min hour dom mon dow`) or a
/// 6/7-field expression (`sec min hour dom mon dow [year]`) accepted by `cron`.
pub fn parse_cron_schedule(expr: &str) -> Result<Schedule> {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        bail!("cron schedule expression cannot be empty");
    }
    let field_count = trimmed.split_whitespace().count();
    let normalized = if field_count == 5 {
        format!("0 {trimmed}")
    } else {
        trimmed.to_string()
    };
    Schedule::from_str(&normalized)
        .with_context(|| format!("invalid cron schedule expression '{expr}'"))
}

/// Returns the default bots directory (`~/.t0/bots`).
pub fn default_bots_dir() -> PathBuf {
    expand_tilde("~/.t0/bots")
}

/// Discovers all valid bot personas inside `bots_dir` (e.g. `~/.t0/bots`).
/// Rejects unsafe directory names and symlinks escaping `bots_dir`.
pub fn discover_bots(bots_dir: &Path) -> Result<Vec<BotPersona>> {
    if !bots_dir.exists() {
        return Ok(Vec::new());
    }
    let canonical_root = fs::canonicalize(bots_dir)
        .with_context(|| format!("canonicalizing bots directory {}", bots_dir.display()))?;

    let mut personas = Vec::new();
    let entries = fs::read_dir(&canonical_root)
        .with_context(|| format!("reading bots directory {}", canonical_root.display()))?;

    for entry in entries {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if !file_type.is_dir() {
            continue;
        }

        let folder_name = entry.file_name().to_string_lossy().to_string();
        if validate_bot_name(&folder_name).is_err() {
            continue;
        }

        let dir_path = fs::canonicalize(entry.path())
            .with_context(|| format!("canonicalizing bot dir {}", entry.path().display()))?;
        if !dir_path.starts_with(&canonical_root) {
            bail!(
                "bot directory '{}' escapes bots root",
                entry.path().display()
            );
        }

        let config_path = dir_path.join("bot.toml");
        if !config_path.is_file() {
            continue;
        }

        let raw_toml = fs::read_to_string(&config_path)
            .with_context(|| format!("reading {}", config_path.display()))?;
        let config: BotConfig = toml::from_str(&raw_toml)
            .with_context(|| format!("parsing {}", config_path.display()))?;
        validate_bot_name(&config.name)?;
        if let Some(sched) = config.schedule.as_deref() {
            parse_cron_schedule(sched)?;
        }

        let soul_md = fs::read_to_string(dir_path.join("SOUL.md")).unwrap_or_default();
        let memory_md = fs::read_to_string(dir_path.join("MEMORY.md")).unwrap_or_default();

        personas.push(BotPersona {
            config,
            soul_md,
            memory_md,
            dir: dir_path,
        });
    }

    personas.sort_by(|a, b| a.config.name.cmp(&b.config.name));
    Ok(personas)
}

/// Initializes a new bot folder under `bots_dir/<name>/` containing `bot.toml`,
/// `SOUL.md`, and `MEMORY.md`.
pub fn init_sample_bot(bots_dir: &Path, name: &str, profile: &str) -> Result<PathBuf> {
    validate_bot_name(name)?;
    let profile = profile.trim();
    if profile.is_empty() || profile.chars().any(|c| c.is_control()) {
        bail!("bot profile must be a non-empty identifier");
    }

    let bot_dir = bots_dir.join(name);
    if bot_dir.exists() {
        bail!("bot directory already exists: {}", bot_dir.display());
    }

    fs::create_dir_all(&bot_dir)
        .with_context(|| format!("creating bot directory {}", bot_dir.display()))?;

    let config = BotConfig {
        name: name.to_string(),
        profile: profile.to_string(),
        cwd: ".".to_string(),
        schedule: Some("0 */30 * * * *".to_string()),
        watch_dir: None,
        enabled: true,
        heartbeat_only: true,
        precheck_cmd: None,
        headless: false,
        access_mode: None,
        notify_webhook_env: None,
    };

    let toml_text = toml::to_string_pretty(&config).context("serializing bot.toml")?;
    fs::write(bot_dir.join("bot.toml"), toml_text)
        .with_context(|| format!("writing {}/bot.toml", bot_dir.display()))?;

    let soul = format!(
        "# {name}\n\n\
         ## Mission\n\
         Monitor the configured workspace concisely and report actionable items.\n\n\
         ## Rules\n\
         - Never make destructive changes without explicit user approval.\n\
         - Keep summaries terse and structured.\n"
    );
    fs::write(bot_dir.join("SOUL.md"), soul)
        .with_context(|| format!("writing {}/SOUL.md", bot_dir.display()))?;

    let memory = format!("# {name} Memory\n\n- Initialized via t0.\n");
    fs::write(bot_dir.join("MEMORY.md"), memory)
        .with_context(|| format!("writing {}/MEMORY.md", bot_dir.display()))?;

    Ok(bot_dir)
}
