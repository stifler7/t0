# Report-Only Native Hooks (`t0 hooks`)

Terminal Zero (`t0`) can observe live agent lifecycle events directly from Claude Code and Codex CLI via **opt-in, report-only hooks**. Hooks are disabled by default (`hooks.enabled = false` in `~/.config/t0/config.toml`) and never modify, approve, or deny agent tool calls.

---

## Core Safety Guarantees

1. **Strictly Opt-In** — Running `t0 init` or `t0 ui` never touches `~/.claude/settings.json` or any other CLI configuration file. Hooks are installed only when you explicitly run `t0 hooks install`.
2. **Automatic `.t0.bak` Backups** — Before modifying any settings file, `t0 hooks install` writes a verbatim backup (`<filename>.t0.bak`) alongside the original file.
3. **Non-Destructive Coexistence** — `t0` appends its hook entry alongside your existing hooks instead of replacing hook arrays. Your custom formatters, linters, secret scanners, and permission reviewers continue to execute unchanged.
4. **Empty `stdout` on `PreToolUse`** — `t0`'s hook handler always exits `0` with **zero bytes written to `stdout`** during `PreToolUse`. In Claude Code's hook protocol, an empty stdout + exit code `0` signals pure observation—meaning `t0` can never override a `deny` or `ask` decision returned by another security or permission hook.
5. **Loopback-Only Delivery** — Hook payloads are POSTed exclusively to `http://127.0.0.1:<port>/internal/hook` with a short local timeout. If `t0 daemon` is not running, the hook fails open silently and returns `0` immediately so your agent CLI never hangs or blocks.
6. **Clean Reversal** — `t0 hooks uninstall` strips only `t0`-tagged entries (or restores from `.t0.bak`), leaving every other hook intact.

---

## Commands

```bash
# Inspect current hook installation state without modifying files
t0 hooks status

# Install report-only hooks (creates *.t0.bak backups before editing)
t0 hooks install

# Remove all t0 hook entries cleanly
t0 hooks uninstall
```

---

## Observed Events

When enabled, `t0` forwards minimal lifecycle telemetry to `http://127.0.0.1:7420/internal/hook` (stored in `~/.t0/t0.db`):

| Event | What `t0` Records | Effect on Agent Execution |
| :--- | :--- | :--- |
| `SessionStart` / `SessionEnd` | Profile, cwd, pane ID, session ID, timestamps | None (report-only) |
| `PreToolUse` | Tool name and start timestamp (for live "running tool" badge in `t0 ui` and Mobile PWA) | **Empty `stdout`, exit `0`** — never approves or denies |
| `PostToolUse` | Tool completion status and duration | None (report-only) |
| `Notification` / `Stop` | Idle/waiting-for-input state; triggers optional VAPID Web Push or Telegram alert | None (report-only) |

---

## Coexistence with Existing Permission Reviewers

Many teams run strict `PreToolUse` hooks (for example, blocking destructive shell commands, validating file paths, or auditing git pushes). Because Claude Code evaluates hook entries independently and treats stdout JSON (`decision: "allow" | "deny"`) as an authoritative override:

- **`t0` never emits JSON decision payloads on `stdout`.**
- **`t0` never exits with blocking exit codes (e.g., exit code `2`).**
- **Failure isolation:** If the local daemon is stopped or unreachable, `t0`'s hook subcommand swallows the connection error within milliseconds and exits `0`, ensuring zero latency penalty and zero false-positive denials.

---

## Security Boundary for `/internal/hook`

The daemon's `/internal/hook` endpoint enforces a strict socket peer check:

- Only connections originating from loopback (`127.0.0.1` or `::1`) are accepted.
- Requests arriving over the Tailscale interface (`100.64.0.0/10`) are rejected outright, even with a valid mobile bearer token.
- Payload sizes are bounded to prevent local memory exhaustion.

See [`docs/security.md`](security.md) for the full threat model.
