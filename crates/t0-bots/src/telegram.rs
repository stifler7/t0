use crate::persona::validate_bot_name;
use anyhow::{Result, anyhow, bail};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fmt;
use std::time::Duration;

fn default_bot_token_env() -> String {
    "T0_TELEGRAM_BOT_TOKEN".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TelegramConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_bot_token_env")]
    pub bot_token_env: String,
    #[serde(default)]
    pub allowed_user_ids: Vec<i64>,
}

impl Default for TelegramConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bot_token_env: default_bot_token_env(),
            allowed_user_ids: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelegramCommand {
    Agents,
    Usage,
    Tail { pane_id: String },
    Send { pane_id: String, text: String },
    Approve { pane_id: String },
    Deny { pane_id: String },
    Spawn { profile: String, dir: String },
    Bot { name: String, message: String },
}

/// Default-deny authorization check for Telegram user IDs.
/// Returns `false` if `allowed` is empty, `sender_id <= 0`, or `sender_id` is not listed.
pub fn authorize_sender(allowed: &[i64], sender_id: i64) -> bool {
    if allowed.is_empty() || sender_id <= 0 {
        return false;
    }
    allowed.contains(&sender_id)
}

fn validate_pane_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 64 || id.contains("..") {
        bail!("invalid pane id '{id}'");
    }
    let bytes = id.as_bytes();
    if bytes[0] == b'%' {
        if bytes.len() > 1 && bytes[1..].iter().all(u8::is_ascii_digit) {
            return Ok(());
        }
        bail!("invalid pane id '{id}'");
    }
    if !bytes[0].is_ascii_alphanumeric()
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b':'))
    {
        bail!("invalid pane id '{id}'");
    }
    Ok(())
}

fn validate_profile_token(profile: &str) -> Result<()> {
    if profile.is_empty()
        || profile.len() > 64
        || !profile
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("invalid profile name '{profile}'");
    }
    Ok(())
}

/// Parses a Telegram slash command into a typed `TelegramCommand`.
/// Supports optional `@BotUsername` suffixes (e.g. `/agents@my_t0_bot`).
pub fn parse_telegram_command(input: &str) -> Result<TelegramCommand> {
    let trimmed = input.trim();
    if !trimmed.starts_with('/') {
        bail!("command must start with '/'");
    }

    let (raw_cmd, rest) = match trimmed.split_once(char::is_whitespace) {
        Some((cmd, tail)) => (cmd, tail.trim()),
        None => (trimmed, ""),
    };

    // Strip optional @BotUsername suffix
    let cmd = raw_cmd.split('@').next().unwrap_or(raw_cmd);

    match cmd {
        "/agents" => {
            if !rest.is_empty() {
                bail!("/agents takes no arguments");
            }
            Ok(TelegramCommand::Agents)
        }
        "/usage" => {
            if !rest.is_empty() {
                bail!("/usage takes no arguments");
            }
            Ok(TelegramCommand::Usage)
        }
        "/tail" => {
            let mut parts = rest.split_whitespace();
            let pane_id = parts
                .next()
                .ok_or_else(|| anyhow!("usage: /tail <pane_id>"))?;
            if parts.next().is_some() {
                bail!("usage: /tail <pane_id>");
            }
            validate_pane_id(pane_id)?;
            Ok(TelegramCommand::Tail {
                pane_id: pane_id.to_string(),
            })
        }
        "/send" => {
            let (pane_id, text) = rest
                .split_once(char::is_whitespace)
                .ok_or_else(|| anyhow!("usage: /send <pane_id> <text>"))?;
            let text = text.trim();
            if text.is_empty() {
                bail!("usage: /send <pane_id> <text>");
            }
            validate_pane_id(pane_id)?;
            Ok(TelegramCommand::Send {
                pane_id: pane_id.to_string(),
                text: text.to_string(),
            })
        }
        "/approve" => {
            let mut parts = rest.split_whitespace();
            let pane_id = parts
                .next()
                .ok_or_else(|| anyhow!("usage: /approve <pane_id>"))?;
            if parts.next().is_some() {
                bail!("usage: /approve <pane_id>");
            }
            validate_pane_id(pane_id)?;
            Ok(TelegramCommand::Approve {
                pane_id: pane_id.to_string(),
            })
        }
        "/deny" => {
            let mut parts = rest.split_whitespace();
            let pane_id = parts
                .next()
                .ok_or_else(|| anyhow!("usage: /deny <pane_id>"))?;
            if parts.next().is_some() {
                bail!("usage: /deny <pane_id>");
            }
            validate_pane_id(pane_id)?;
            Ok(TelegramCommand::Deny {
                pane_id: pane_id.to_string(),
            })
        }
        "/spawn" => {
            let (profile, dir) = rest
                .split_once(char::is_whitespace)
                .ok_or_else(|| anyhow!("usage: /spawn <profile> <dir>"))?;
            let dir = dir.trim();
            if dir.is_empty()
                || dir.starts_with('-')
                || dir.contains(';')
                || dir.contains('\0')
                || dir.chars().any(|c| c.is_control())
            {
                bail!("usage: /spawn <profile> <dir>");
            }
            validate_profile_token(profile)?;
            Ok(TelegramCommand::Spawn {
                profile: profile.to_string(),
                dir: dir.to_string(),
            })
        }
        "/bot" => {
            let (name, msg) = rest
                .split_once(char::is_whitespace)
                .ok_or_else(|| anyhow!("usage: /bot <name> <message>"))?;
            let msg = msg.trim();
            if msg.is_empty() {
                bail!("usage: /bot <name> <message>");
            }
            validate_bot_name(name)?;
            Ok(TelegramCommand::Bot {
                name: name.to_string(),
                message: msg.to_string(),
            })
        }
        other => bail!("unknown command '{other}'"),
    }
}

/// Parses inline keyboard callback data (`approve:<id>`, `deny:<id>`, `tail:<id>`).
pub fn parse_callback_data(data: &str) -> Result<TelegramCommand> {
    let (action, pane_id) = data
        .trim()
        .split_once(':')
        .ok_or_else(|| anyhow!("malformed callback payload"))?;
    validate_pane_id(pane_id)?;
    match action {
        "approve" => Ok(TelegramCommand::Approve {
            pane_id: pane_id.to_string(),
        }),
        "deny" => Ok(TelegramCommand::Deny {
            pane_id: pane_id.to_string(),
        }),
        "tail" => Ok(TelegramCommand::Tail {
            pane_id: pane_id.to_string(),
        }),
        other => bail!("unsupported callback action '{other}'"),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InlineButton {
    pub text: String,
    pub callback_data: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TelegramUser {
    pub id: i64,
    #[serde(default)]
    pub username: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TelegramChat {
    pub id: i64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TelegramMessage {
    pub message_id: i64,
    #[serde(default)]
    pub from: Option<TelegramUser>,
    pub chat: TelegramChat,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TelegramCallbackQuery {
    pub id: String,
    pub from: TelegramUser,
    #[serde(default)]
    pub message: Option<TelegramMessage>,
    #[serde(default)]
    pub data: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TelegramUpdate {
    pub update_id: i64,
    #[serde(default)]
    pub message: Option<TelegramMessage>,
    #[serde(default)]
    pub callback_query: Option<TelegramCallbackQuery>,
}

#[derive(Debug, Deserialize)]
struct ApiResponse<T> {
    ok: bool,
    #[serde(default)]
    result: Option<T>,
    #[serde(default)]
    description: Option<String>,
}

/// Outbound-only HTTPS Telegram Bot API client using long-polling (`getUpdates`).
/// Zero inbound ports required. Bot token is never logged or exposed in `Debug` output.
pub struct TelegramBridge {
    config: TelegramConfig,
    client: Client,
    token: String,
    api_base: String,
    offset: i64,
}

impl fmt::Debug for TelegramBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TelegramBridge")
            .field("enabled", &self.config.enabled)
            .field("bot_token_env", &self.config.bot_token_env)
            .field(
                "allowed_user_ids_count",
                &self.config.allowed_user_ids.len(),
            )
            .field("token", &"[REDACTED]")
            .field("api_base", &self.api_base)
            .field("offset", &self.offset)
            .finish()
    }
}

impl TelegramBridge {
    pub fn from_env(config: TelegramConfig) -> Result<Self> {
        let token = std::env::var(&config.bot_token_env).map_err(|_| {
            anyhow!(
                "missing Telegram bot token environment variable '{}'",
                config.bot_token_env
            )
        })?;
        Self::new(config, token)
    }

    pub fn new(config: TelegramConfig, token: String) -> Result<Self> {
        let trimmed = token.trim().to_string();
        if trimmed.is_empty() || trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
            bail!("Telegram bot token is empty or malformed");
        }
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(60))
            .https_only(true)
            .build()
            .map_err(|e| anyhow!("building rustls HTTP client: {e}"))?;

        Ok(Self {
            config,
            client,
            token: trimmed,
            api_base: "https://api.telegram.org".to_string(),
            offset: 0,
        })
    }

    pub fn config(&self) -> &TelegramConfig {
        &self.config
    }

    pub fn is_authorized(&self, sender_id: i64) -> bool {
        authorize_sender(&self.config.allowed_user_ids, sender_id)
    }

    fn endpoint(&self, method: &str) -> String {
        format!("{}/bot{}/{}", self.api_base, self.token, method)
    }

    fn redact_error(&self, err: impl fmt::Display) -> anyhow::Error {
        let raw = err.to_string();
        let encoded = self.token.replace(':', "%3A");
        let mut sanitized = raw
            .replace(&self.token, "[REDACTED]")
            .replace(&encoded, "[REDACTED]")
            .replace(&encoded.to_ascii_lowercase(), "[REDACTED]");
        if let Some(pos) = sanitized.find("/bot") {
            let after = &sanitized[pos + 4..];
            let end = after.find('/').unwrap_or(after.len());
            sanitized.replace_range(pos + 4..pos + 4 + end, "[REDACTED]");
        }
        anyhow!("{sanitized}")
    }

    /// Long-polls Telegram `getUpdates` over outbound TLS and advances internal `offset`.
    pub async fn get_updates(&mut self, timeout_secs: u64) -> Result<Vec<TelegramUpdate>> {
        let body = json!({
            "offset": self.offset,
            "timeout": timeout_secs,
            "allowed_updates": ["message", "callback_query"],
        });

        let res = self
            .client
            .post(self.endpoint("getUpdates"))
            .json(&body)
            .send()
            .await
            .map_err(|e| self.redact_error(e))?;

        let status = res.status();
        let parsed: ApiResponse<Vec<TelegramUpdate>> =
            res.json().await.map_err(|e| self.redact_error(e))?;

        if !status.is_success() || !parsed.ok {
            let desc = parsed
                .description
                .unwrap_or_else(|| format!("HTTP {status}"));
            return Err(self.redact_error(format!("Telegram getUpdates failed: {desc}")));
        }

        let updates = parsed.result.unwrap_or_default();
        if let Some(last) = updates.last() {
            self.offset = last.update_id + 1;
        }
        Ok(updates)
    }

    /// Sends a text message to `chat_id`, optionally attaching inline keyboard rows.
    pub async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        inline_buttons: Option<Vec<Vec<InlineButton>>>,
    ) -> Result<()> {
        let mut body = json!({
            "chat_id": chat_id,
            "text": text,
        });
        if let Some(rows) = inline_buttons {
            body["reply_markup"] = json!({ "inline_keyboard": rows });
        }

        let res = self
            .client
            .post(self.endpoint("sendMessage"))
            .json(&body)
            .send()
            .await
            .map_err(|e| self.redact_error(e))?;

        let status = res.status();
        let parsed: ApiResponse<serde_json::Value> =
            res.json().await.map_err(|e| self.redact_error(e))?;

        if !status.is_success() || !parsed.ok {
            let desc = parsed
                .description
                .unwrap_or_else(|| format!("HTTP {status}"));
            return Err(self.redact_error(format!("Telegram sendMessage failed: {desc}")));
        }
        Ok(())
    }

    /// Convenience helper sending an approval notification with inline `[Approve]`,
    /// `[Deny]`, and `[Tail]` buttons.
    pub async fn send_approval_prompt(
        &self,
        chat_id: i64,
        pane_id: &str,
        summary: &str,
    ) -> Result<()> {
        validate_pane_id(pane_id)?;
        let buttons = vec![vec![
            InlineButton {
                text: "Approve".to_string(),
                callback_data: format!("approve:{pane_id}"),
            },
            InlineButton {
                text: "Deny".to_string(),
                callback_data: format!("deny:{pane_id}"),
            },
            InlineButton {
                text: "Tail".to_string(),
                callback_data: format!("tail:{pane_id}"),
            },
        ]];
        self.send_message(chat_id, summary, Some(buttons)).await
    }

    /// Acknowledges an inline button press via `answerCallbackQuery`.
    pub async fn answer_callback_query(
        &self,
        callback_query_id: &str,
        text: Option<&str>,
    ) -> Result<()> {
        let mut body = json!({
            "callback_query_id": callback_query_id,
        });
        if let Some(msg) = text {
            body["text"] = json!(msg);
        }

        let res = self
            .client
            .post(self.endpoint("answerCallbackQuery"))
            .json(&body)
            .send()
            .await
            .map_err(|e| self.redact_error(e))?;

        let status = res.status();
        let parsed: ApiResponse<serde_json::Value> =
            res.json().await.map_err(|e| self.redact_error(e))?;

        if !status.is_success() || !parsed.ok {
            let desc = parsed
                .description
                .unwrap_or_else(|| format!("HTTP {status}"));
            return Err(self.redact_error(format!("Telegram answerCallbackQuery failed: {desc}")));
        }
        Ok(())
    }
}
