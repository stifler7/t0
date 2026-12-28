# Terminal Zero (`t0`) — Architecture

Terminal Zero (`t0`) is a single-binary Rust control plane designed around one constraint: **observe and coordinate terminal AI agents without taking ownership of their PTYs, prompts, or model traffic.**

---

## Design Invariants

1. **Zero Electron** — Compiled to a native Rust binary (~2–10 MB with `lto = "thin"`, `strip = true`, `opt-level = 3`). Web assets for the mobile PWA are embedded at compile time via `rust-embed`, removing any Node.js or browser-shell dependency.
2. **Zero Harness** — Agents (`claude`, `codex`, `agy`) are invoked directly as unmodified executables. `t0` never injects hidden system prompts, never proxies LLM API calls, and never translates through an intermediate agent protocol (ACP/SDK).
3. **Zero Mini-Tmux** — `t0` does not allocate a custom PTY multiplexer or VT100 emulator. Every shell and agent runs natively inside WezTerm, Kitty, tmux, or Windows Terminal.
4. **Zero Cloud Relay** — Network state stays strictly local (`127.0.0.1`) or inside your private Tailscale WireGuard mesh (`100.64.0.0/10`).

---

## Process Boundaries & Data Flow

`t0` separates short-lived interactive commands from its optional background daemon so you can use the Ratatui sidebar (`t0 ui`) or CLI (`t0 panes`, `t0 status --bar`) with zero background processes running, and start `t0 daemon` only when you want continuous telemetry, orchestration, bots, or mobile access.

```text
+-------------------------------------------------------------------------+
| Host Terminal (WezTerm | Kitty | tmux | Windows Terminal)               |
|  - Owns all PTYs, scrollback, GPU rendering, fonts, and keybindings     |
|  - Exposes native IPC (wezterm cli / kitty @ / tmux / wt.exe)           |
+----------------------------+--------------------------------------------+
                             |
        +--------------------+--------------------+
        |                                         |
        v                                         v
+-------+-------------------+       +-------------+-----------------------+
| t0 ui (Ratatui TUI)       |       | Unmodified Agent CLIs               |
| - Reads config.toml       |       | - claude / codex / agy              |
| - Queries TerminalBackend |       | - Write native JSONL transcripts    |
| - Launches Work/Split/Tab |       | - Optional report-only hooks ->     |
+---------------------------+       |   POST http://127.0.0.1:7420/       |
                                    |        internal/hook                |
                                    +-------------+-----------------------+
                                                  |
                                                  v
+-------------------------------------------------+-----------------------+
| t0 daemon                                                               |
|  +---------------------------+  +------------------------------------+  |
|  | Ingestion Layer           |  | Coordination & Persistence         |  |
|  | - Loopback hook receiver  |  | - SQLite WAL (~/.t0/t0.db)         |  |
|  | - Incremental byte-offset |  | - Orchestration DAG & lease locks  |  |
|  |   JSONL scanners          |  | - Git worktree guard               |  |
|  | - Provider quota pollers  |  | - Heartbeat bot scheduler          |  |
|  +---------------------------+  +------------------------------------+  |
|  +-------------------------------------------------------------------+  |
|  | Remote Interfaces (Bind-Guarded: 127.0.0.1 + Tailscale 100.64/10) |  |
|  | - Embedded Mobile PWA (rust-embed) + Bearer Auth + WS Origin check|  |
|  | - VAPID Web Push notifier                                         |  |
|  | - Telegram Bot API bridge (owner-ID allowlist)                    |  |
|  +-------------------------------------------------------------------+  |
+-------------------------------------------------------------------------+
```

---

## Workspace Layout

The Rust workspace is organized around strict separation of concerns:

| Crate / Subsystem | Responsibility |
| :--- | :--- |
| `t0-core` | Configuration (`~/.config/t0/config.toml`), profile auto-discovery (`~/.codex*`, `~/.claude*`, `~/.gemini/antigravity-cli`), git branch helpers, Tailscale IP detection. |
| `t0-terminal` | `TerminalBackend` trait (`list_panes`, `get_text`, `send_text`, `spawn_tab`, `split_pane`, `focus_pane`, `kill_pane`) and adapters for WezTerm, Kitty, tmux, Windows Terminal (`wt.exe`), and Generic fallback. |
| `t0-tui` | Zero-flicker Ratatui sidebar (`t0 ui`) with matte neutral graphite theme, Launch/Panes views, Work/Split/Tab launch modes, and working-directory switcher. |
| `t0-cli` | Unified `t0` entrypoint (`init`, `ui`, `panes`, `status`, `info`, `daemon`, `pair`, `hooks`, `chat`, `orch`). |

---

## Terminal Adapter Abstraction

Every supported terminal implements the `TerminalBackend` trait and advertises an explicit `Capabilities` bitset (`can_list`, `can_spawn`, `can_read`, `can_send`, `can_focus`, `can_kill`):

- **WezTerm (`wezterm cli`)** — Full capabilities across Windows, Linux, and macOS. Auto-detected via `WEZTERM_PANE` or `wezterm` executable discovery.
- **Kitty (`kitty @`)** — Full capabilities on Linux and macOS when remote control is enabled. Auto-detected via `KITTY_WINDOW_ID`.
- **tmux (`tmux`)** — Full capabilities on Linux, macOS, and WSL. Auto-detected via `TMUX`.
- **Windows Terminal (`wt.exe`)** — Supports native split/tab spawning via `wt.exe`; pane telemetry and session state flow passively from JSONL scanners and opt-in hooks because `wt.exe` does not expose a read/list IPC API.
- **Generic** — Safe fallback when no multiplexer IPC is available; config, JSONL scanning, Chat Lens, and SQLite orchestration continue to function.

Pane classification (`PaneKind`) inspects pane titles and process metadata to distinguish `Sidebar`, `Agent(name)`, `Tool(name)`, `IdleShell`, and `BusyShell` without injecting wrappers into shell prompts.

---

## Persistence & SQLite WAL Design

All durable runtime state lives in a single SQLite database at `~/.t0/t0.db` (configurable via `general.db_path` in `config.toml`), opened with:

- `PRAGMA journal_mode = WAL;` — Concurrent non-blocking readers (`t0 ui`, `t0 chat`, `t0 orch status`, Mobile PWA) alongside daemon writes.
- `PRAGMA synchronous = NORMAL;` — High write throughput while preserving crash durability under WAL.
- `PRAGMA busy_timeout = 5000;` — Clean contention handling when CLI subcommands and the daemon access the database concurrently.
- `PRAGMA foreign_keys = ON;` — Referential integrity across runs, tasks, edges, leases, and events.

### Core Schema Domains

| Table Domain | Purpose |
| :--- | :--- |
| **Telemetry & Hooks** | Normalized agent lifecycle events (`session_start`, `pre_tool_use`, `post_tool_use`, `stop`, `notification`) correlated by provider, profile, cwd, and pane ID. |
| **Usage & Quotas** | Incremental file-offset cursors (`path`, `inode/mtime`, `byte_offset`) for native JSONL logs plus aggregated per-profile token counts, estimated spend, and 80% warn / 95% pause guardrail state. |
| **Orchestration DAG** | `runs`, `tasks`, `task_deps` (DAG edges), `leases` (single-owner atomic claim with TTL heartbeat), `decision_gates` (blocking human approvals), and `worktrees` (branch + dirty-tree safety metadata). |
| **Bots & Delivery** | Scheduled heartbeat bot run history, last-trigger cursors, Web Push VAPID subscriptions, and paired device bearer-token hashes. |

---

## Incremental JSONL Scanning & Chat Lens

Instead of intercepting stdout or wrapping CLIs in a proxy, `t0` reads the native JSONL transcript files already written by Claude Code and Codex CLI:

1. **Byte-Offset Cursors** — Each tracked JSONL file stores its last parsed byte offset in SQLite. On each tick or file-change event, `t0` seeks directly to the saved offset and parses only newly appended lines, keeping CPU and I/O flat even on multi-megabyte sessions.
2. **Quota Guardrails** — Token usage aggregated across profiles (`~/.codex`, `~/.codex_personal`, `~/.claude`, `~/.claude_work`, etc.) is combined with provider quota checks to trigger Paperclip-inspired **80% warning** and **95% pause** states before runaway loops exhaust an account.
3. **Read-Only Chat Lens (`t0 chat`)** — Renders the same native JSONL logs into a structured conversation view with collapsible tool-call rows, letting you audit an agent's reasoning and tool output without disturbing its live terminal buffer.

---

## Orchestration DAG & `SKILL.md` Coordination

Multi-agent orchestration (`t0 orch`) avoids prompt-harness lock-in by exposing deterministic CLI primitives backed by SQLite transactions and documenting them to agents via a plain `SKILL.md` file:

- **DAG Scheduling** — Tasks declare upstream dependencies (`task_deps`). A task becomes claimable only when all upstream tasks settle cleanly.
- **Single-Owner Lease Locks** — Workers acquire a task via an atomic SQLite transaction assigning a lease owner and expiry timestamp, preventing double-execution.
- **Atomic `worker_done` Settlement** — Completing a task records output summary, artifacts, and exit status in one transaction and immediately unlocks downstream tasks (or pauses at a human `decision_gate`).
- **Git Worktree Isolation with Dirty-Tree Guard** — Worker tasks can run in dedicated `git worktree` directories; before creating, resetting, or cleaning a worktree, `t0` verifies there are no uncommitted or untracked changes that would be silently lost.

---

## Heartbeat Persistent Bots

Persistent background bots are defined declaratively on disk under `~/.t0/bots/<name>/`:

```text
~/.t0/bots/<name>/
├── bot.toml     # Trigger (cron schedule or file watch), profile, cwd, budget cap
├── SOUL.md      # Role definition and operating constraints
└── MEMORY.md    # Persistent scratchpad maintained across runs
```

On each trigger, `t0 daemon` checks quota guardrails, invokes the configured unmodified CLI profile with the bot's context, logs output to SQLite, and optionally posts summaries or approval prompts to the Mobile PWA or owner-allowlisted Telegram bridge.

---

## Configuration

All user-facing configuration lives in a single TOML file at `~/.config/t0/config.toml`:

```toml
[general]
terminal = "auto"        # auto | wezterm | kitty | tmux | wt | generic
default_mode = "work"    # work | split | tab
db_path = "~/.t0/t0.db"

[server]
bind = "tailscale"       # tailscale | localhost
port = 7420

[hooks]
enabled = false          # opt-in via `t0 hooks install`
```

Profiles (`[[profiles]]`) and shells (`[[shells]]`) are auto-discovered on `t0 init` and remain plain TOML so they can be version-controlled in dotfiles.
