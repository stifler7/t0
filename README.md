# t0

**Terminal Zero, Harness Zero, Electron Zero.**

[![CI](https://github.com/STiFLeR7/t0/actions/workflows/ci.yml/badge.svg)](https://github.com/STiFLeR7/t0/actions/workflows/ci.yml)

t0 launches and monitors Claude Code, Codex, and Antigravity inside your terminal. Switch profiles, inspect project-grouped panes, track usage, coordinate sub-agents with SQLite A2A messaging, and approve prompts over Tailscale in a single Rust binary.

<p align="center">
  <a href="assets/t0-v0.2.mp4">
    <img src="assets/t0-v0.2-video.jpg" alt="t0 v0.2.0 launch film (24s)" width="100%">
  </a>
</p>

## Install

Download a binary from [Releases](https://github.com/STiFLeR7/t0/releases) or build from source with Rust 1.85+ (2024 edition):

```sh
git clone https://github.com/STiFLeR7/t0.git
cd t0
cargo install --path crates/t0-cli
```

## Getting started

```sh
t0 init
t0 ui
```

`t0 init` discovers local profiles (`~/.codex*`, `~/.claude*`, `~/.gemini/antigravity-cli`), your host terminal, and Tailscale IP, then writes `~/.config/t0/config.toml`. `t0 ui` opens the interactive sidebar (`[?]` for the built-in guide, `[c]` to change directory, `[p]` for project switching across panes, `[U]` for usage, `[O]` for orchestration).

See the full walkthrough in [`docs/getting-started.md`](docs/getting-started.md).

## Commands

| Command | Purpose |
| --- | --- |
| `t0 info` | Show config, detected terminal, and Tailscale address |
| `t0 panes` | List panes (`--json` for scripts) |
| `t0 usage` | Scan session logs and show token totals (`--quotas` for live quotas, `--reset` to rebuild checkpoints and daily totals) |
| `t0 chat <profile>` | Read the latest JSONL transcript without attaching to the PTY |
| `t0 orch --help` | Manage runs, tasks, leases, gates, and worktrees |
| `t0 orch dispatches` | List active and historical sub-agent pane/worktree dispatches |
| `t0 orch messages` | Inspect the A2A (`ask` / `reply` / `done` / `failed`) message log |
| `t0 bot list` | List configured bot definitions under `~/.t0/bots/` |
| `t0 hooks install` | Add optional report-only hooks with `.t0.bak` backups |
| `t0 hooks uninstall` | Remove t0-managed hooks |
| `t0 daemon` | Run the local + Tailscale HTTP/WebSocket server (`--qr` for 1-command mobile pairing; serves the 5-tab Mobile PWA: **Agents**, **Chat**, **Orch (A2A)**, **Terminal**, **Usage** plus `?` guide) |
| `t0 pair` | Print a pairing QR code (run in a second terminal while `t0 daemon` runs) |

## Terminal support

| Terminal | List / Read / Send | Spawn / Split | Notes |
| --- | --- | --- | --- |
| **WezTerm** | Full | Full | `wezterm cli` IPC (Windows, Linux, macOS) |
| **Kitty** | Full | Full | `kitty @` remote control (Linux, macOS) |
| **tmux** | Full | Full | Auto-detected inside `$TMUX` (Linux, macOS, WSL) |
| **Windows Terminal** | Hooks / JSONL only | `wt.exe` | Tab and split launching only; cannot list, read, or send text |

## Security

`t0 daemon` refuses wildcard or public bind addresses and listens only on loopback (`127.0.0.1` / `::1`) and Tailscale ranges (`100.64.0.0/10` / `fd7a:115c:a1e0::/48`). `/internal/hook` accepts loopback peers only. API and WebSocket routes require a bearer token checked in constant time, and WebSocket upgrades check `Origin`. Optional hooks write nothing to stdout on `PreToolUse`. See [`docs/security.md`](docs/security.md).

## Documentation

- [Getting Started](docs/getting-started.md)
- [Architecture](docs/architecture.md)
- [When to use t0](docs/comparison.md)
- [Hooks](docs/hooks.md)
- [Mobile access over Tailscale](docs/tailscale-mobile.md)
- [Security](docs/security.md)
- [Identity & assets](assets/brand/README.md)

## License

MIT — see [LICENSE](LICENSE).
