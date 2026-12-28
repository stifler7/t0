# Security Model & Threat Boundaries

Terminal Zero (`t0`) runs on developer workstations that hold SSH keys, cloud credentials, git repositories, and live terminal sessions. Security is treated as an architectural invariant, not an optional plugin.

---

## Core Security Invariants

### 1. Strict Bind-Address Guard
`t0 daemon` validates every listen address before opening a TCP socket:
- **Allowed:** Loopback (`127.0.0.1`, `::1`) and verified Tailscale CGNAT addresses (`100.64.0.0/10`, RFC 6598).
- **Refused:** `0.0.0.0`, `::`, LAN Wi-Fi/Ethernet interfaces, and public routable IPs. If a user misconfigures `server.bind` to a wildcard or non-Tailscale interface, the daemon refuses to start rather than silently exposing terminal controls to a local coffee-shop Wi-Fi network.

### 2. Loopback-Only `/internal/hook`
The internal hook ingestion route (`/internal/hook`) verifies the peer socket IP at the transport layer:
- Accepts connections **strictly** from `127.0.0.1` / `::1`.
- Rejects all connections arriving on the Tailscale interface—even if accompanied by a valid mobile bearer token.
- Ensures remote clients cannot inject fabricated `PreToolUse`, `PostToolUse`, or `Stop` lifecycle events into the telemetry database.

### 3. Constant-Time Bearer Token Authentication
All remote HTTP API endpoints and WebSocket streams require a cryptographically random bearer token generated locally on your machine:
- Tokens are compared using constant-time byte comparison to prevent timing side-channels.
- Tokens are never transmitted to any third-party relay or pairing server; `t0 pair` renders the pairing URL locally as a terminal QR code.
- Unauthenticated requests to API routes receive `401 Unauthorized` without leaking pane titles, directory names, or profile counts.

### 4. WebSocket Origin Enforcement (CSWSH Defense)
Browser WebSockets do not enforce the Same-Origin Policy on their own, making localhost and Tailnet daemons vulnerable to Cross-Site WebSocket Hijacking (CSWSH) from arbitrary web pages.
- `t0 daemon` strictly validates the HTTP `Origin` header on every WebSocket upgrade request.
- Connections whose `Origin` does not match the allowed local (`127.0.0.1` / `localhost`) or configured Tailscale/MagicDNS host are rejected with `403 Forbidden`.

### 5. Default-Deny Telegram Allowlist
When the optional Telegram remote control bridge is configured:
- Incoming updates are checked against an explicit owner Telegram numeric user ID allowlist **before** parsing commands or touching SQLite/terminal adapters.
- If the allowlist is empty or unset, **all** incoming Telegram messages are dropped by default (fail-closed, never fail-open).
- Group chats and unauthorized user IDs receive zero response and cannot enumerate panes, trigger bots, or approve decision gates.

### 6. Report-Only Hooks (`PreToolUse` Non-Interference)
- Opt-in only via `t0 hooks install` (creates `.t0.bak` backups).
- Always emits **empty `stdout`** and exit code `0` on `PreToolUse`, guaranteeing `t0` never overrides allow/deny/ask decisions from your existing Claude Code or Codex permission hooks. See [`docs/hooks.md`](hooks.md).

### 7. Git Worktree Dirty-Tree Guard
Before `t0 orch` creates, resets, or removes a worker git worktree, it verifies working-tree cleanliness so uncommitted or untracked developer changes are never silently discarded.

---

## Out-of-Scope / Residual Risks

Be honest about what `t0` does and does not isolate:

- **Not a Sandbox:** `t0` does **not** sandbox `claude`, `codex`, or `agy`. Because `t0` enforces a Zero Harness invariant, agents run with the exact OS permissions and sandbox policies configured in their native CLIs (e.g., Codex sandbox flags, Claude Code permission hooks, OS containers/VMs).
- **Local User Boundary:** Any process running under your same local OS user account can read `~/.config/t0/config.toml` and `~/.t0/t0.db`, just as it can read `~/.claude` and `~/.codex`. Protect local state files with standard user-only filesystem permissions (`0600` / Windows ACLs).
- **Do Not Use `tailscale funnel`:** Exposing `t0` to the public internet via `tailscale funnel` or reverse proxies without strong upstream auth is unsupported. Always use direct Tailscale WireGuard or `tailscale serve` (Tailnet-only).

---

## Security Checklist for Users

- Keep `server.bind = "tailscale"` or `"localhost"` in `~/.config/t0/config.toml`.
- Use `tailscale serve` (never `tailscale funnel`) when enabling HTTPS for iOS Web Push.
- Restrict Tailscale ACLs so only your personal devices can reach port `7420` on your workstation.
- If enabling Telegram, pin your exact numeric Telegram user ID in the allowlist and keep your bot token out of version control.
- Rotate your pairing token immediately if a paired mobile device is lost.

---

## Responsible Disclosure

If you discover a security vulnerability in Terminal Zero (`t0`)—especially involving bind-address bypass, authentication bypass, CSWSH, command injection via terminal IPC, or hook safety—please **do not** open a public GitHub issue with exploit details.

Instead:
1. Use GitHub Private Vulnerability Reporting (**Security → Advisories → Report a vulnerability**) on [`STiFLeR7/t0`](https://github.com/STiFLeR7/t0/security/advisories).
2. Include reproduction steps, affected OS/terminal adapter, and impact assessment.

We aim to acknowledge reports promptly and coordinate a fix before public disclosure.
