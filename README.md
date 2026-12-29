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

Open any terminal and run `t0`:

```sh
t0
```

`t0` launches directly into the **full-screen 3-column Main Cockpit** — no prerequisite `t0 init` is required. On first run it auto-discovers local profiles (`~/.codex*`, `~/.claude*`, `~/.gemini/antigravity-cli`), your host terminal, and Tailscale IP, writes `~/.config/t0/config.toml`, and initializes the SQLite WAL database. Minimum Cockpit size is `84x20`: if `width < 84` or `height < 20` (or when you pass `t0 ui --sidebar`), it automatically uses the compact split-pane sidebar layout. (When `config.toml` already exists, run `t0 init --force` to re-run discovery.)

### Cockpit layout & controls

- **Left rail**: `PROJECTS` + `PANES`
- **Center stage**:
  - `[P]` **Agents** — `[v]` live Terminal/Chat preview toggle, `[i]` reply, `[y]` approve, `[N]` deny, `[x]` kill
  - `[O]` **Orch & A2A** — `[F]` fan-out, `[G]` resolve gate, `[i]` reply & wake, `[v]` diff viewer
  - `[B]` **Bots** — `j`/`k` navigate + `Enter` run
  - `[U]` **Usage** — `[R]` refresh live quotas
  - `[C]` **CLI Output**
- **Right rail**: Quick Launch (`[1]`–`[6]`, `[a]`, shells `[7]` plus Windows-specific `[8]` `git bash` / `[9]` `wsl ubuntu`, `[g]` `lazygit` when installed, layout `[d]`/`[e]`/`[t]`) + live Quotas mini-meter
- **Global keys**: `[p]` Project Picker, `[c]` add/change project dir (saved to `config.toml`), `Ctrl+K` / `/` Fuzzy Palette (`:` Command Palette), `[z]` Zoom Mode, `[n]` New Agent, `[W]` New Review Loop, `[Q]` QR Pairing, `[m]` Access Mode, `[s]` Launch Mode, `[?]` Guide, `[q]` Quit

See the full walkthrough in [`docs/getting-started.md`](docs/getting-started.md) and usage/budget rules in [`docs/usage-terms.md`](docs/usage-terms.md).

## What's new in v0.4

- **Mouse + Keyboard Cockpit**: Clickable rails, tabs, and modals alongside full keyboard navigation, `[z]` **Zoom Mode** for full-width Center stage focus, and a **non-blocking background spinner** during refreshes and spawns.
- **Fuzzy Palette & Quick Actions**: Press `Ctrl+K` or `/` for the **Fuzzy Palette**, `[n]` for **NewAgent**, `[W]` for **NewReviewLoop** (`1`–`3` rounds in Cockpit or Mobile PWA `+ Review Loop`), and `[Q]` for **QrPairing**.
- **Colorized Diffs & Inline Review**: Inspect colorized unified diffs in the Cockpit (`[v]`) and Mobile PWA, tap/select source lines (`[r]` inline review in Cockpit, tap-to-prefill in PWA), and post comments directly to worker panes.
- **14-Day Sparkline, Cache Hit Ratio & Daily Budget Guardrails**: Canonical v2 token accounting (`I+O+W` fresh tokens, `R / (I+R)` Cache Hit Ratio), 14-day SVG sparkline, `daily_token_budget` with `80% warn / 95% pause`, and HTTP `429` guardrail enforcement (see [`docs/usage-terms.md`](docs/usage-terms.md)).

## What's new in v0.3

- **Access Modes (`[m]` / `--access`)**: Launch agents in `read_only`, `supervised`, or `full_access` across the Cockpit, CLI (`--access`), and the Mobile PWA.
- **Orchestrator Fan-out & Diff Review**: Run `t0 orch fanout` (batch cap: default 4, max 8) or `[F]` in `[O]` Orch & A2A, pair builders and reviewers with `t0 orch review-loop`, inspect worktree diffs (`t0 orch diff` / `[v]`), post inline review comments (`t0 orch comment`), and manage worker lifecycles (`verify`, `worktree`, `deny`, `worker-read`, `worker-stop`, `worker-release`, `lease-renew`).
- **Bots, Telegram & Outbound Webhooks**: View discovered `SOUL.md` / `MEMORY.md` bots and SQLite run history in `[B]` Bots (`j`/`k` + `Enter` to run), trigger runs via `t0 bot run`, the **Bots** PWA tab, or Telegram allowlist commands, and send outbound `[hooks.notify]` webhook alerts.
- **Local MCP, Host Federation & Browser Inspect**: Expose panes, orchestration, and `t0_bot_run` over `t0 mcp [--access <mode>]`, federate across Tailscale peers via `t0 host` / `--host`, and inspect `http(s)://` pages with `t0 browser inspect <url>`.

## Commands

| Command | Purpose |
| --- | --- |
| `t0` / `t0 ui [--sidebar]` | Open the full-screen 3-column Main Cockpit (`--sidebar`, `width < 84`, or `height < 20` uses the compact split-pane sidebar; minimum Cockpit size `84x20`) |
| `t0 init [--force]` | Optional explicit profile, terminal, and Tailscale discovery (use `--force` when `config.toml` already exists; auto-created on first `t0` run) |
| `t0 info` | Show config, detected terminal, and Tailscale address |
| `t0 panes` | List panes (`--json` for scripts; supports `--host`) |
| `t0 usage` | Scan session logs and show token totals (`--quotas` for live quotas, `--reset` to rebuild checkpoints and daily totals) |
| `t0 chat <profile>` | Read the latest JSONL transcript without attaching to the PTY |
| `t0 mcp [--access <mode>]` | Run the local stdio MCP server exposing `t0_list_panes`, `t0_orch_status`, `t0_orch_diff`, `t0_worker_read`, `t0_orch_task_create`, `t0_orch_spawn`, `t0_orch_ask`, `t0_orch_reply`, `t0_orch_done`, `t0_gate_resolve`, and `t0_bot_run` |
| `t0 host` | Manage remote `t0 daemon` peers (`add`, `list`, `remove`) for `--host` federation |
| `t0 browser inspect <url>` | Inspect an `http://` or `https://` page with a local headless browser from the CLI |
| `t0 orch --help` | Manage runs, tasks, leases, gates, and worktrees (supports `--access` on `spawn` / `fanout`) |
| `t0 orch fanout` | Spawn `ready` tasks in a batch (default 4, max 8) across parallel panes/worktrees |
| `t0 orch review-loop` | Pair a builder task with a reviewer child task and diff loop |
| `t0 orch diff` / `comment` | Inspect a dispatch's git worktree diff and post inline review comments (optionally sent to pane) |
| `t0 orch verify` / `worktree` | Run task `verify_cmd` or inspect a dispatch's git worktree status |
| `t0 orch deny` / `worker-read` | Deny a worker prompt or read recent worker pane output |
| `t0 orch worker-stop` / `worker-release` / `lease-renew` | Stop a worker pane, release a task lease, or extend a lease |
| `t0 orch dispatches` | List active and historical sub-agent pane/worktree dispatches |
| `t0 orch messages` | Inspect the A2A (`ask` / `reply` / `done` / `failed`) message log |
| `t0 bot list` / `init` | List or initialize persistent bot definitions under `~/.t0/bots/` |
| `t0 bot run` / `runs` | Trigger a configured bot live or list recent bot run history |
| `t0 hooks install` | Add optional report-only hooks with `.t0.bak` backups |
| `t0 hooks uninstall` | Remove t0-managed hooks |
| `t0 daemon` | Run the local + Tailscale HTTP/WebSocket server (`--qr` for 1-command mobile pairing; serves the 6-tab Mobile PWA: **Agents**, **Chat**, **Orch**, **Bots**, **Term**, **Usage** plus `?` guide) |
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
- [Usage Terms, Token Accounting & Guardrails](docs/usage-terms.md)
- [Architecture](docs/architecture.md)
- [When to use t0](docs/comparison.md)
- [Hooks](docs/hooks.md)
- [Mobile access over Tailscale](docs/tailscale-mobile.md)
- [Security](docs/security.md)
- [Identity & assets](assets/brand/README.md)

## License

MIT — see [LICENSE](LICENSE).
