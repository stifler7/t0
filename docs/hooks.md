# Hooks

Hooks are optional. `t0 hooks install` adds reporting commands to supported agent configs and creates a timestamped `.t0.bak` backup before the first edit. `t0 hooks uninstall` removes only entries marked `_t0_managed` (or exact legacy `t0 hook <provider>` commands).

The hook command posts normalized state to `http://127.0.0.1:<port>/internal/hook` and writes **nothing** to stdout, so existing permission hooks retain control.

## Registered events

Defined in `crates/t0-agents/src/hooks.rs`:

| Provider | File | Events |
| --- | --- | --- |
| Claude | `settings.json` | `PreToolUse`, `PostToolUse`, `PermissionRequest`, `Notification`, `Stop` |
| Codex | `hooks.json` | `UserPromptSubmit`, `PermissionRequest`, `Stop` |
| Antigravity | `settings.json` | `BeforeAgent`, `PreToolUse`, `AfterAgent`, `Stop` |

## Safety

- Refuses symlinked target or backup files.
- Writes via an exclusively created sibling temp file (`create_new(true)`), preserving permissions before atomic rename.
- Bails out instead of overwriting incompatible non-object `hooks` fields or non-array event entries.
- Drops oversized payloads before sending instead of posting truncated or empty `{}` events.
- `/internal/hook` rejects any non-loopback peer IP.
