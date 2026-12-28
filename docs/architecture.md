# Architecture

t0 talks to your host terminal through its native CLI. It reads agent session JSONL files directly and accepts optional loopback hook events. SQLite stores pane state, usage checkpoints, and orchestration records.

## Process layout

```text
Host terminal (WezTerm / Kitty / tmux / Windows Terminal)
  ├── t0 ui (Ratatui sidebar)
  └── Unmodified agent panes (claude, codex, agy)
        │  JSONL session files + optional report-only hooks
        ▼
t0 daemon (foreground Rust binary)
  ├── HTTP/WS server + embedded web/ PWA (rust-embed)
  ├── /internal/hook (loopback only)
  └── SQLite database (~/.t0/t0.db, WAL mode)
```

## Workspace crates

| Crate | Responsibility |
| --- | --- |
| `t0-core` | Config loading/saving, profile auto-discovery, git branch, Tailscale IP |
| `t0-terminal` | `TerminalBackend` adapters for `wezterm`, `kitty`, `tmux`, `wt`, and `generic` |
| `t0-store` | SQLite WAL schema, atomic leases, settlement, gates, usage checkpoints |
| `t0-agents` | Incremental JSONL usage scanner, quota probes, transcript parser, hook installer |
| `t0-orch` | Orchestration engine, identifier validation, git worktree isolation |
| `t0-bots` | Bot config/persona loader (`bot.toml`, `SOUL.md`, `MEMORY.md`), cron parsing, Telegram command allowlist |
| `t0-server` | Axum API/WebSocket server, bind guard, bearer auth, Origin check, QR pairing |
| `t0-tui` | Ratatui sidebar (`Launch`, `Panes`, `Usage`, `Tasks`) |
| `t0-cli` | CLI entrypoint and foreground daemon bridge |

## SQLite schema

Defined in `crates/t0-store/src/lib.rs` with `PRAGMA journal_mode=WAL;`, `PRAGMA foreign_keys=ON;`, and `PRAGMA busy_timeout=5000;`:

- `pane_states` — latest hook state per pane (`pane_id`, `profile`, `provider`, `cwd`, `state`, `reason`, `session_file`, `updated_at`)
- `hook_events` — append-only event log
- `usage_checkpoints` — per-file canonical byte offset and mtime
- `usage_daily` — daily token aggregates per `(day, profile, provider)`
- `quota_readings` — provider quota probe snapshots
- `runs`, `tasks`, `dispatches`, `messages`, `decision_gates` — orchestration state with `IMMEDIATE` transactions for atomic lease claims, dependency validation, settlement, and first-resolution-wins gates

## Usage scanning and guardrails

`t0 usage` walks configured profile directories, skips symlinks, canonicalizes paths to prevent cross-profile double-counting, and commits daily deltas together with the updated byte checkpoint in a single transaction (`commit_usage_scan_atomic`). Quota thresholds are `< 80%` ok, `>= 80%` warn, and `>= 95%` pause.

## Bots

`t0 bot list` and `t0 bot init <name>` read and scaffold `~/.t0/bots/<name>/` (`bot.toml`, `SOUL.md`, `MEMORY.md`). `t0 daemon` does **not** currently execute scheduled bot runs or start a Telegram polling loop; `POST /api/bots/{name}/run` returns `501 Not Implemented` until the runner is wired.
