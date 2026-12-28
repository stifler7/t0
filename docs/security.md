# Security

t0 can read terminal output and send input to supported panes. Agents run with the permissions of their existing CLI configuration. Treat daemon access as access to your terminal.

## Implemented controls

- **Bind guard:** `t0 daemon` rejects wildcard (`0.0.0.0`, `::`), LAN, and public addresses. It accepts only loopback (`127.0.0.1` / `::1`) and Tailscale address ranges (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`). Bind validation runs before creating `~/.t0/auth.token`.
- **Loopback-only hook receiver:** `/internal/hook` rejects non-loopback peers at the socket layer.
- **Auth & WebSocket origin:** API routes require a bearer token verified with `subtle::ConstantTimeEq`. WebSocket upgrades enforce same-origin `Origin` matching against `Host` and pass auth via `Sec-WebSocket-Protocol`.
- **Safe token storage:** Auth tokens are generated with `OsRng`, written atomically without clobbering concurrent winners, set to `0600` on Unix, and restricted with `icacls` on Windows.
- **Body & line limits:** `/internal/hook` is capped at 256 KiB; pane send is capped at 64 KiB; terminal line queries are clamped to `1..=5000`.
- **Terminal & worktree guards:** Pane IDs are strictly validated, `send-text` / `send-keys` use `--` separators, PowerShell quotes/Unicode curly quotes and control chars are escaped, and worktree removal enforces containment inside `.t0-worktrees/` plus dirty-tree checks.
- **Telegram allowlist:** `authorize_sender` in `t0-bots` is default-deny (empty list rejects every sender). Note that live Telegram polling is not yet started by `t0 daemon`.
- **Report-only hooks:** Empty stdout and exit code `0` on all hook events.

## Limitations

- `t0` checks IP ranges, not cryptographic Tailscale node identity; rely on Tailscale ACLs to restrict which tailnet devices can reach port `7420`.
- Anyone holding your bearer token can read panes and send input to terminals via supported adapters.
- Local agents running as your OS user already share access to `~/.t0/`.

## Reporting issues

Open a private security advisory on [GitHub](https://github.com/STiFLeR7/t0/security/advisories/new).
