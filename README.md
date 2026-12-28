<p align="center">
  <img src="assets/brand/readme-hero.png" alt="t0 — Terminal Zero: zero-harness Rust control plane for terminal AI agents" width="100%">
</p>

# t0 — Terminal Zero

**t0 = Terminal Zero · Harness Zero · Electron Zero.** The all-Rust control plane for the terminal you already use.

[![License: MIT](https://img.shields.io/badge/license-MIT-18181b?style=flat-square&labelColor=0c0c0e)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-2024%20edition-18181b?style=flat-square&labelColor=0c0c0e)](Cargo.toml)
[![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20Linux%20%7C%20macOS-18181b?style=flat-square&labelColor=0c0c0e)](#terminal-adapters)
[![CI](https://github.com/STiFLeR7/t0/actions/workflows/ci.yml/badge.svg)](https://github.com/STiFLeR7/t0/actions/workflows/ci.yml)

Keep **WezTerm**, **Kitty**, **tmux**, or **Windows Terminal**. Keep unmodified **`claude`**, **`codex`**, and **`agy`** CLIs. Get live multi-agent pane awareness, multi-profile quota tracking, read-only transcript viewing, SQLite task orchestration, persistent heartbeat bots, and direct Tailscale mobile control in a single native Rust binary (~2–10 MB).

<p align="center">
  <a href="assets/t0-v0.2.mp4">
    <img src="assets/t0-v0.2-video.jpg" alt="Watch the Terminal Zero (t0) v0.2.0 launch video (20s)" width="100%">
  </a>
</p>

---

## Why Terminal Zero?

Most AI coding workspaces force a trade-off: replace your GPU terminal with an Electron wrapper, hand your agent CLIs over to an SDK/ACP harness that intercepts prompts, or tunnel your terminal through a third-party cloud relay.

Terminal Zero (`t0`) enforces **four architectural invariants**:

| Invariant | What it means |
| :--- | :--- |
| **Zero Electron** | Single native Rust binary (~2–10 MB), zero Chromium, zero Node.js runtime. Embedded PWA assets compiled in via `rust-embed`. |
| **Zero Harness** | Runs unmodified `claude`, `codex`, and `agy` binaries directly. No SDK wrapping, no ACP proxy, no system-prompt injection. |
| **Zero Mini-Tmux** | Never embeds a custom terminal emulator or intercepts PTYs. Your host terminal owns every pane, font, ligature, and keybinding. |
| **Zero Cloud Relay** | Mobile control binds strictly to `127.0.0.1` and your Tailscale WireGuard IP (`100.64.0.0/10`). Zero accounts, zero SaaS servers. |

---

## Core Capabilities

- **Zero-Flicker Ratatui Sidebar (`t0 ui`)** — Replaces ad-hoc shell launcher scripts with a matte-graphite TUI sidebar supporting multiple accounts per provider (`~/.codex*`, `~/.claude*`, `agy`), Work/Split/Tab launch modes, live pane classification, and one-key splits.
- **Opt-In Report-Only Native Hooks (`t0 hooks`)** — `t0 hooks install` / `uninstall` with automatic `.t0.bak` backups. Emits empty stdout on `PreToolUse` so existing permission reviewers and guardrails are never overridden. See [`docs/hooks.md`](docs/hooks.md).
- **Multi-Profile Usage & Live Quotas** — Incremental byte-offset JSONL session scanners combined with provider quota endpoints and Paperclip-inspired **80% warn / 95% pause** budget guardrails.
- **Read-Only Chat Lens (`t0 chat`)** — Inspect native Claude Code and Codex JSONL transcripts in a structured reader with collapsible tool calls without attaching to or disturbing the live PTY.
- **SQLite WAL Orchestration DAG (`t0 orch`)** — Multi-agent runs, task dependency graphs, single-owner lease locks, atomic `worker_done` settlement, human decision gates, and git worktree isolation with dirty-tree guards—taught to unmodified agents via `SKILL.md`.
- **Heartbeat Persistent Bots & Telegram Bridge** — Declarative agents under `~/.t0/bots/<name>/` (`bot.toml`, `SOUL.md`, `MEMORY.md`) triggered on cron or file-watch schedules, plus an owner-allowlisted Telegram remote control bridge.
- **Embedded Tailscale Mobile PWA (`t0 daemon` + `t0 pair`)** — Served directly from the Rust binary over your private Tailnet with QR bearer-token pairing, live approval prompts, terminal pane mirror, and VAPID Web Push notifications. See [`docs/tailscale-mobile.md`](docs/tailscale-mobile.md).

---

## Terminal Adapters

`t0` auto-detects your host terminal environment (`WEZTERM_PANE`, `KITTY_WINDOW_ID`, `TMUX`, `WT_SESSION`) or lets you pin one in `~/.config/t0/config.toml`.

| Adapter | Platforms | List Panes | Spawn / Split | Read / Send | Focus / Kill | Notes |
| :--- | :--- | :---: | :---: | :---: | :---: | :--- |
| **WezTerm** | Windows, Linux, macOS | Full | Full | Full | Full | Native `wezterm cli` IPC |
| **Kitty** | Linux, macOS | Full | Full | Full | Full | Native `kitty @` remote control IPC |
| **tmux** | Linux, macOS, WSL | Full | Full | Full | Full | Auto-detected inside `$TMUX` |
| **Windows Terminal** | Windows | Hooks / JSONL | `wt.exe` | Hooks / JSONL | — | Native `wt.exe` tab/split spawn + passive telemetry |

---

## How `t0` Compares

A factual comparison across runtime architecture, harness behavior, terminal ownership, and remote control. For a deeper decision guide (including when **not** to choose `t0`), see [`docs/comparison.md`](docs/comparison.md).

| Tool | Runtime | Native Terminal | Zero Harness | Multi-Account Quotas | Task DAG / Worktrees | Mobile Control | Cloud Relay |
| :--- | :--- | :---: | :---: | :---: | :---: | :--- | :---: |
| **t0 (Terminal Zero)** | Rust (~2–10 MB) | Yes (WezTerm, Kitty, tmux, WT) | Yes | Yes (80%/95% guardrails) | Yes (SQLite WAL + worktrees) | Embedded PWA + Telegram | None (Tailscale direct) |
| **Orca** | Desktop app (Electron) | Embedded app workspace | Wraps managed workspace | Workspace-scoped | Yes (worktrees + workers) | Companion / server | Optional pairing |
| **Paperclip** | Web / Node control plane | No (browser UI) | Agent harness / runtime | Yes (budgets & guardrails) | Yes (org / task graph) | Web UI | Self-hosted / server |
| **T3 Code** | Desktop / Web UI | Embedded terminal | Wrapped session UI | Provider-dependent | Workspace-level | Web | Local / hosted |
| **Traycer** | IDE extension / app | IDE-bound | Plan/spec harness | IDE-scoped | Spec-driven tasks | No | Cloud-backed planning |
| **Paneflow** | Terminal multiplexer UI | Custom layout layer | Pass-through | No | Basic pane grouping | No | None |
| **Herdr** | TUI / CLI orchestrator | tmux-centric | Pass-through / wrappers | Basic | Multi-agent sessions | No | None |
| **Agent-Deck** | TUI / tmux manager | tmux-required | Pass-through | Basic status | Session switching | Limited | None |

---

## Quick Start

### 1. Install

Download a prebuilt binary from [GitHub Releases](https://github.com/STiFLeR7/t0/releases) (Windows x64, Linux x64, macOS arm64), or build from source with Rust 1.85+ (2024 edition):

```bash
git clone https://github.com/STiFLeR7/t0.git
cd t0
cargo install --path crates/t0-cli
```

### 2. Initialize Configuration

Auto-detect your host terminal, local CLI profiles (`~/.codex*`, `~/.claude*`, `~/.gemini/antigravity-cli`), shells, and Tailscale IP:

```bash
t0 init
```

This writes a single human-editable config file at `~/.config/t0/config.toml`.

### 3. Launch the Control Plane

```bash
# Open the zero-flicker Ratatui sidebar inside your terminal
t0 ui

# Inspect live panes or print a compact status-bar segment for WezTerm / Kitty
t0 panes --json
t0 status --bar

# Start the local + Tailscale daemon (embedded Mobile PWA, hooks receiver, orchestrator)
t0 daemon

# Print a terminal QR code with a bearer token to pair your phone over Tailscale
t0 pair

# (Optional) Install report-only hooks (creates .t0.bak backups; reversible with `t0 hooks uninstall`)
t0 hooks install
```

---

## Architecture

```text
+-----------------------------------------------------------------------------+
|  Your Native Terminal (WezTerm / Kitty / tmux / Windows Terminal)           |
|                                                                             |
|  +-----------------------+   +---------------------+  +------------------+  |
|  | t0 ui (Ratatui TUI)   |   | Pane 1: claude      |  | Pane 2: codex    |  |
|  | - Profile launcher    |   | (unmodified binary) |  | (unmodified CLI) |  |
|  | - Live pane status    |   +----------+----------+  +---------+--------+  |
|  | - Quick splits        |              |                       |           |
|  +-----------+-----------+              | native JSONL +        |           |
|              | terminal IPC             | opt-in report-only    |           |
|              | (wezterm/kitty/tmux/wt)  | loopback hooks        |           |
+--------------+--------------------------+-----------------------+-----------+
               v                          v                       v
+-----------------------------------------------------------------------------+
|  t0 daemon (Single Rust binary · zero Node · zero Electron)                 |
|  - Terminal Adapter Layer     - Incremental Byte-Offset JSONL Scanners      |
|  - SQLite WAL (~/.t0/t0.db)   - Orchestration DAG + Worktree Manager        |
|  - Heartbeat Bot Scheduler    - Telegram Allowlist Bridge                   |
|  - Embedded Mobile PWA (rust-embed) + VAPID Web Push                        |
+-------------------+-----------------------------------+---------------------+
                    | 127.0.0.1:7420                    | 100.x.y.z:7420
                    | (loopback hooks & local API)      | (Tailscale WireGuard)
                    v                                   v
            Local CLI / Hooks                 Phone Browser / iOS & Android PWA
                                              (QR Bearer Auth · Zero Cloud Relay)
```

Read the full technical breakdown in [`docs/architecture.md`](docs/architecture.md).

---

## Security Invariants

`t0` is built to run on developer workstations holding production SSH keys, git credentials, and active shells.

- **Strict Bind-Address Guard** — Refuses to bind to `0.0.0.0` or public interfaces; listens only on `127.0.0.1` and verified Tailscale CGNAT (`100.64.0.0/10`) addresses.
- **Loopback-Only Hook Receiver** — `/internal/hook` accepts connections strictly from `127.0.0.1` / `::1` and rejects Tailnet or external requests.
- **Constant-Time Bearer Auth** — Mobile PWA and API endpoints require a cryptographically random bearer token verified in constant time.
- **WebSocket Origin Enforcement** — Rejects cross-origin WebSocket upgrades to block CSWSH from browser tabs.
- **Default-Deny Telegram Allowlist** — Unconfigured or unlisted Telegram user IDs are dropped before any command dispatch.
- **Report-Only Hooks** — Never writes allow/deny payloads to `PreToolUse` stdout, preserving your existing security hooks intact.

Full threat model and disclosure policy: [`docs/security.md`](docs/security.md).

---

## Frequently Asked Questions

### What is Terminal Zero (`t0`)?
Terminal Zero (`t0`) is a lightweight, open-source Rust control plane (~2–10 MB) for developers running multiple terminal AI coding agents (`claude`, `codex`, `agy`) inside their native terminal emulator (WezTerm, Kitty, tmux, or Windows Terminal). It adds multi-agent visibility, multi-profile quota tracking, read-only transcript viewing, SQLite task DAG orchestration, heartbeat bots, and Tailscale-direct mobile control without replacing your terminal or wrapping your agents.

### Does `t0` wrap or modify Claude Code, Codex CLI, or Antigravity?
No. `t0` follows a strict **Zero Harness** invariant. It launches the exact `claude`, `codex`, or `agy` binaries already installed on your machine inside native terminal panes. It does not inject system prompts, proxy model API traffic, or require an ACP/SDK wrapper.

### How does `t0` compare to Orca, Paperclip, or T3 Code?
Choose **Orca** if you want an integrated all-in-one Electron desktop IDE/workspace with built-in browser automation and managed worktrees. Choose **Paperclip** if you want a browser-first company/org control plane for autonomous agents. Choose **t0** if you refuse to give up your GPU-accelerated native terminal (WezTerm/Kitty/tmux/WT), want unmodified agent CLIs, and want a single low-memory Rust binary with private Tailscale mobile control. See [`docs/comparison.md`](docs/comparison.md).

### How does mobile control work without a cloud relay?
`t0 daemon` embeds a static Mobile PWA inside the Rust binary via `rust-embed` and binds directly to your machine's Tailscale WireGuard IP (`100.64.0.0/10`). Run `t0 pair` to scan a QR code containing your bearer token. For iOS Web Push notifications (which require HTTPS), pair with `tailscale serve` for automatic Tailnet TLS certificates. See [`docs/tailscale-mobile.md`](docs/tailscale-mobile.md).

### Will `t0 hooks install` break my existing Claude Code permission hooks?
No. `t0 hooks install` is completely opt-in, backs up existing settings files to `*.t0.bak`, appends non-destructively alongside existing hooks, and guarantees empty stdout on `PreToolUse` so `t0` acts purely as an observer and never overrides permission decisions. Run `t0 hooks uninstall` at any time to restore cleanly. See [`docs/hooks.md`](docs/hooks.md).

### Which terminals and operating systems does `t0` support?
`t0` runs natively on **Windows**, **Linux**, and **macOS**. It provides full pane IPC for **WezTerm** (Win/Linux/macOS), **Kitty** (Linux/macOS), and **tmux** (Linux/macOS/WSL), plus native `wt.exe` spawning and JSONL/hook telemetry for **Windows Terminal / PowerShell**.

---

## Documentation

- [Architecture & SQLite WAL Design](docs/architecture.md)
- [Comparison: t0 vs Orca, Paperclip, T3 Code, Traycer, Paneflow, Herdr, Agent-Deck](docs/comparison.md)
- [Report-Only Hooks Specification](docs/hooks.md)
- [Tailscale Mobile PWA & iOS Web Push Setup](docs/tailscale-mobile.md)
- [Security Model & Threat Boundaries](docs/security.md)
- [Brand Identity & Logo Kit](assets/brand/README.md) · [Brand Board](assets/brand/t0-brand-board.jpg)
- [Launch Video (`t0` v0.2.0)](assets/t0-v0.2.mp4)
- [LLM Index (`docs/llms.txt`)](docs/llms.txt) · [Full LLM Context (`docs/llms-full.txt`)](docs/llms-full.txt)

## License

MIT — see [LICENSE](LICENSE).
