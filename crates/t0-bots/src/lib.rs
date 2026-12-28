pub mod persona;
pub mod telegram;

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
}
