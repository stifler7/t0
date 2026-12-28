# t0 — Terminal Zero

> The zero-harness Rust control plane for the terminal you already use.

Keep **WezTerm**, **Kitty**, **Windows Terminal**, or **tmux**. Keep unmodified **`claude`**, **`codex`**, and **`agy`**. Get multi-agent pane awareness, multi-profile usage & quotas, chat lens, SQLite task orchestration, heartbeat bots, and Tailscale-direct mobile control in a single lightweight Rust binary.

- **Zero Electron** (~5–10 MB native binary)
- **Zero Harness** (no SDK/ACP wrapping, no prompt injection)
- **Zero Mini-Tmux** (your terminal owns every PTY natively)
- **Zero Cloud Relay** (Tailscale direct WireGuard)

## Quick Start

```bash
# Auto-detect terminal, local profiles (.codex*, .claude*, agy), and Tailscale IP
t0 init

# Launch the zero-flicker Ratatui sidebar (replaces dex-menu.ps1)
t0 ui

# Inspect panes or render a compact status bar string
t0 panes --json
t0 status --bar
```

## Config

Single human-editable config file at `~/.config/t0/config.toml`.
