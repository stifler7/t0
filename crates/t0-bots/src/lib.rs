pub mod notify;
pub mod persona;
pub mod telegram;

pub use notify::{send_webhook_notification, validate_webhook_url};
pub use persona::{
    BotConfig, BotPersona, default_bots_dir, discover_bots, init_sample_bot, parse_cron_schedule,
    validate_bot_name,
};
pub use telegram::{
    InlineButton, TelegramBridge, TelegramCallbackQuery, TelegramChat, TelegramCommand,
    TelegramConfig, TelegramMessage, TelegramUpdate, TelegramUser, authorize_sender,
    parse_callback_data, parse_telegram_command,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_telegram_allowlist_default_deny_and_strict_owner_check() {
        // Default-deny when allowlist is empty
        assert!(!authorize_sender(&[], 123456789));
        assert!(!authorize_sender(&[], 1));
        assert!(!authorize_sender(&[], 0));

        // Strict allowlist enforcement
        let owners = [424242_i64, 987654321_i64];
        assert!(authorize_sender(&owners, 424242));
        assert!(authorize_sender(&owners, 987654321));
        assert!(!authorize_sender(&owners, 111111));
        assert!(!authorize_sender(&owners, 0));
        assert!(!authorize_sender(&owners, -424242));

        // TelegramBridge Debug formatting must never leak bot token
        let bridge = TelegramBridge::new(
            TelegramConfig {
                enabled: true,
                bot_token_env: "T0_TELEGRAM_BOT_TOKEN".into(),
                allowed_user_ids: owners.to_vec(),
            },
            "999999:SUPER_SECRET_TOKEN_VALUE".into(),
        )
        .unwrap();
        let dbg = format!("{bridge:?}");
        assert!(!dbg.contains("SUPER_SECRET_TOKEN_VALUE"));
        assert!(dbg.contains("[REDACTED]"));
        assert!(bridge.is_authorized(424242));
        assert!(!bridge.is_authorized(999999));
    }

    #[test]
    fn test_telegram_command_parser_handles_all_commands_and_rejects_malformed() {
        assert_eq!(
            parse_telegram_command("/agents").unwrap(),
            TelegramCommand::Agents
        );
        assert_eq!(
            parse_telegram_command("/agents@t0_control_bot").unwrap(),
            TelegramCommand::Agents
        );
        assert_eq!(
            parse_telegram_command("/usage").unwrap(),
            TelegramCommand::Usage
        );
        assert_eq!(
            parse_telegram_command("/tail 12").unwrap(),
            TelegramCommand::Tail {
                pane_id: "12".into()
            }
        );
        assert_eq!(
            parse_telegram_command("/send 12 please run cargo test").unwrap(),
            TelegramCommand::Send {
                pane_id: "12".into(),
                text: "please run cargo test".into(),
            }
        );
        assert_eq!(
            parse_telegram_command("/approve 12").unwrap(),
            TelegramCommand::Approve {
                pane_id: "12".into()
            }
        );
        assert_eq!(
            parse_telegram_command("/deny 12").unwrap(),
            TelegramCommand::Deny {
                pane_id: "12".into()
            }
        );
        assert_eq!(
            parse_telegram_command("/spawn claude ~/projects/t0").unwrap(),
            TelegramCommand::Spawn {
                profile: "claude".into(),
                dir: "~/projects/t0".into(),
            }
        );
        assert_eq!(
            parse_telegram_command("/bot triage check failed CI jobs").unwrap(),
            TelegramCommand::Bot {
                name: "triage".into(),
                message: "check failed CI jobs".into(),
            }
        );

        // Callback payloads
        assert_eq!(
            parse_callback_data("approve:42").unwrap(),
            TelegramCommand::Approve {
                pane_id: "42".into()
            }
        );
        assert_eq!(
            parse_callback_data("deny:42").unwrap(),
            TelegramCommand::Deny {
                pane_id: "42".into()
            }
        );
        assert_eq!(
            parse_callback_data("tail:42").unwrap(),
            TelegramCommand::Tail {
                pane_id: "42".into()
            }
        );

        // Malformed / injection / missing args MUST be rejected
        for bad in [
            "",
            "agents",
            "/unknown",
            "/agents extra",
            "/usage extra",
            "/tail",
            "/tail 1 2",
            "/tail ../etc",
            "/send 1",
            "/send 1   ",
            "/approve",
            "/deny",
            "/spawn claude",
            "/spawn ../bad /tmp",
            "/bot ../escape hello",
            "/bot triage",
        ] {
            assert!(
                parse_telegram_command(bad).is_err(),
                "expected error for malformed command '{bad}'"
            );
        }
        assert!(parse_callback_data("exec:42").is_err());
        assert!(parse_callback_data("approve:../1").is_err());
    }

    #[test]
    fn test_bot_name_validation_blocks_path_traversal() {
        // Valid bot identifiers
        for valid in ["triage", "ci-watcher", "nightly_2", "Bot01"] {
            assert!(validate_bot_name(valid).is_ok(), "expected valid: {valid}");
        }

        // Path traversal, separators, hidden names, reserved Windows names, control chars
        for invalid in [
            "",
            ".",
            "..",
            "../evil",
            "..\\evil",
            "foo/bar",
            "foo\\bar",
            ".hidden",
            "-leading-dash",
            "has space",
            "null\0byte",
            "CON",
            "nul",
            "COM1",
            &"a".repeat(65),
        ] {
            assert!(
                validate_bot_name(invalid).is_err(),
                "expected rejection for bot name '{invalid:?}'"
            );
        }

        // init_sample_bot MUST refuse traversal names before touching the filesystem
        let tmp = std::env::temp_dir().join(format!("t0-bots-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(init_sample_bot(&tmp, "../escape", "claude").is_err());
        assert!(init_sample_bot(&tmp, "a/b", "claude").is_err());

        // Valid init + discover round-trip
        let created = init_sample_bot(&tmp, "ci-watcher", "claude").unwrap();
        assert!(created.join("bot.toml").is_file());
        assert!(created.join("SOUL.md").is_file());
        assert!(created.join("MEMORY.md").is_file());
        let bots = discover_bots(&tmp).unwrap();
        assert_eq!(bots.len(), 1);
        assert_eq!(bots[0].config.name, "ci-watcher");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_bot_config_backwards_compat_toml_parse() {
        let legacy_toml = r#"
name = "triage"
profile = "claude"
cwd = "~/repo"
schedule = "0 */15 * * * *"
enabled = true
heartbeat_only = true
"#;
        let cfg: BotConfig = toml::from_str(legacy_toml).expect("parse legacy BotConfig");
        assert_eq!(cfg.name, "triage");
        assert_eq!(cfg.precheck_cmd, None);
        assert!(!cfg.headless);
        assert_eq!(cfg.access_mode, None);
        assert_eq!(cfg.notify_webhook_env, None);

        let v3_toml = r#"
name = "watcher"
profile = "codex"
cwd = "."
precheck_cmd = "git status --short"
headless = true
access_mode = "read-only"
notify_webhook_env = "T0_BOT_WEBHOOK"
"#;
        let cfg3: BotConfig = toml::from_str(v3_toml).expect("parse v0.3 BotConfig");
        assert!(cfg3.headless);
        assert_eq!(cfg3.precheck_cmd.as_deref(), Some("git status --short"));
        assert_eq!(cfg3.access_mode.as_deref(), Some("read-only"));
        assert_eq!(cfg3.notify_webhook_env.as_deref(), Some("T0_BOT_WEBHOOK"));
    }

    #[test]
    fn test_build_prompt_sanitizes_and_references_persona_paths_without_inlining_blobs() {
        let persona = BotPersona {
            config: BotConfig {
                name: "ci-bot".into(),
                profile: "claude".into(),
                cwd: ".".into(),
                schedule: None,
                watch_dir: None,
                enabled: true,
                heartbeat_only: true,
                precheck_cmd: None,
                headless: false,
                access_mode: None,
                notify_webhook_env: None,
            },
            soul_md: "UNIQUE_SOUL_BLOB_SHOULD_NOT_BE_INLINED".repeat(50),
            memory_md: "UNIQUE_MEMORY_BLOB_SHOULD_NOT_BE_INLINED".repeat(50),
            dir: std::path::PathBuf::from("/tmp/bots/ci-bot"),
        };

        let prompt = persona.build_prompt(Some("check\nfailed\r\njob\t#42\x00"));
        assert!(!prompt.chars().any(|c| c.is_control()));
        assert!(prompt.contains("SOUL.md"));
        assert!(prompt.contains("MEMORY.md"));
        assert!(prompt.contains("Trigger: check failed job #42"));
        assert!(!prompt.contains("UNIQUE_SOUL_BLOB_SHOULD_NOT_BE_INLINED"));
        assert!(!prompt.contains("UNIQUE_MEMORY_BLOB_SHOULD_NOT_BE_INLINED"));

        let no_trigger = persona.build_prompt(Some("   \n\t  "));
        assert!(!no_trigger.contains("Trigger:"));
    }

    #[test]
    fn test_validate_webhook_url_ssrf_boundaries() {
        // Accepted URLs
        for ok in [
            "https://hooks.slack.com/services/T000/B000/XXXX",
            "https://discord.com/api/webhooks/12345/abcdef",
            "http://localhost:8080/hook",
            "http://127.0.0.1:9000/notify",
            "http://[::1]:9000/notify",
            "http://100.100.100.50:8080/hook",
            "http://[fd7a:115c:a1e0::1]:8080/hook",
        ] {
            assert!(
                validate_webhook_url(ok).is_ok(),
                "expected webhook URL to be accepted: {ok}"
            );
        }

        // Rejected URLs
        for bad in [
            "",
            "file:///etc/passwd",
            "ftp://example.com/hook",
            "http://example.com/hook",
            "http://169.254.169.254/latest/meta-data",
            "https://169.254.169.254/latest/meta-data",
            "http://192.168.1.5/hook",
            "https://192.168.1.5/hook",
            "https://10.0.0.1/hook",
            "https://172.16.0.1/hook",
            "https://0.0.0.0/hook",
            "https://[::]/hook",
            "https://[::ffff:169.254.169.254]/hook",
            "https://user:pass@hooks.slack.com/services/T000/B000/XXXX",
            "https://hooks.slack.com/services/T000\n/B000",
        ] {
            assert!(
                validate_webhook_url(bad).is_err(),
                "expected webhook URL to be rejected: {bad}"
            );
        }
    }
}
