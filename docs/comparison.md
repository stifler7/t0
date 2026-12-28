# How Terminal Zero (`t0`) Compares

Choosing a multi-agent workspace comes down to one architectural question: **do you want to replace your terminal and wrap your agents, or keep your native terminal and unmodified CLIs while adding a lightweight control plane around them?**

This comparison is factual and intentionally non-biased, including clear guidance on when another tool is a better fit than `t0`.

---

## Feature & Architecture Matrix

| Dimension | t0 (Terminal Zero) | Orca | Paperclip (`paperclip.ing`) | T3 Code | Traycer | Paneflow | Herdr | Agent-Deck |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **Primary Form Factor** | Native Rust CLI + Ratatui TUI + optional daemon | Electron desktop workspace | Browser-based control plane | Desktop / web coding UI | IDE extension & spec planner | Terminal pane workflow manager | Multi-agent CLI / TUI orchestrator | tmux-based agent session deck |
| **Runtime Footprint** | ~2–10 MB Rust binary, zero Node/Electron | Electron desktop app | Node / web server + browser | Electron / web stack | IDE extension host | Lightweight terminal tool | Lightweight CLI/TUI | Lightweight TUI + tmux |
| **Keeps Your Native Terminal** | Yes (WezTerm, Kitty, tmux, Windows Terminal) | No (own desktop app with embedded terminals) | No (browser UI) | No (embedded terminal inside app) | Inside VS Code / JetBrains | Yes (terminal layout layer) | Mostly tmux-oriented | Requires tmux |
| **Zero Harness (Unmodified CLIs)** | Yes (`claude`, `codex`, `agy` run untouched) | Managed workspace + CLI/IPC orchestration | Agent orchestration runtime | Wrapped agent sessions | Spec/plan harness around coding agents | Yes (pass-through panes) | Pass-through / launcher | Pass-through in tmux |
| **Windows Native Support** | First-class (WezTerm + Windows Terminal + PowerShell) | Yes (desktop app) | Cross-platform web | Yes | Yes (IDE) | Unix-first | Unix / WSL-oriented | Requires tmux (WSL on Windows) |
| **Multi-Profile Quota Guardrails** | Yes (multi-account JSONL + 80% warn / 95% pause) | Workspace-level tracking | Yes (org budgets & hard caps) | Provider-dependent | No | No | Basic | Basic status |
| **Read-Only Transcript Lens** | Yes (`t0 chat` over native JSONL) | Built-in conversation UI | Built-in run logs | Built-in chat UI | Plan/diff review UI | No | No | Pane preview |
| **Task DAG & Git Worktrees** | Yes (SQLite WAL DAG, leases, decision gates, worktrees) | Yes (managed worktrees, child tasks, handoffs) | Yes (hierarchical agent goals & tasks) | Workspace branches | Spec-to-task decomposition | No | Multi-session dispatch | Session grouping |
| **Persistent Scheduled Bots** | Yes (`~/.t0/bots/<name>/` cron/watch + `SOUL.md`/`MEMORY.md`) | Automations | Yes (autonomous agent org loops) | No | No | No | No | No |
| **Mobile Remote Control** | Embedded PWA + VAPID Push + Telegram bridge | Companion / paired server | Web UI | Web UI | No | No | No | No |
| **Cloud Relay Required** | Never (Tailscale WireGuard direct) | Optional server pairing | Self-hosted or hosted | Local / hosted | Cloud planning backend | None | None | None |

---

## Tool-by-Tool Breakdown

### `t0` vs Orca
- **What Orca excels at:** Orca is a polished, cohesive desktop workspace for parallel git worktrees, embedded browser inspection, computer-use helpers, and structured worker handoffs—all inside a single GUI app without configuring WezTerm, Kitty, or Tailscale.
- **Where `t0` differs:** `t0` refuses to replace your GPU terminal or ship Electron. If you already invested in WezTerm or Kitty configs, custom fonts, tmux workflows, or native Windows PowerShell + WezTerm setups, `t0` slots into your existing terminal as a ~2–10 MB Rust binary while keeping `claude`, `codex`, and `agy` completely unmodified.
- **When to choose Orca:** You want an integrated desktop GUI with built-in worktree UI, embedded browser testing, and zero terminal configuration.
- **When to choose `t0`:** You want to stay inside WezTerm, Kitty, tmux, or Windows Terminal with minimal RAM overhead, native multi-account quota guardrails, and direct Tailscale mobile approvals.

### `t0` vs Paperclip (`paperclip.ing`)
- **What Paperclip excels at:** Paperclip pioneers the browser-based "agent company" control plane—org charts, budgets, role hierarchies, and governance for teams running autonomous agent fleets.
- **Where `t0` differs:** `t0` adopts Paperclip's strongest operational idea (80% warn / 95% pause budget guardrails and persistent role/memory bots) but brings it down to a single-developer, terminal-native Rust binary with zero web-app bloat and zero harness lock-in.
- **When to choose Paperclip:** You are coordinating a multi-agent organization from a browser dashboard with team-wide governance.
- **When to choose `t0`:** You are an individual engineer or power user working directly in your terminal who wants local SQLite orchestration, heartbeat bots, and strict quota guardrails without leaving the shell.

### `t0` vs T3 Code
- **What T3 Code excels at:** Providing a clean, unified chat-first desktop/web interface over coding agents for developers who prefer a graphical conversation UX over raw terminal panes.
- **Where `t0` differs:** `t0` keeps the real interactive terminal CLI as the primary interface (so slash commands, native keybindings, TUI diffs, and upstream updates work on day zero) and provides `t0 chat` as a **read-only lens** over native JSONL files whenever you want structured transcript review.
- **When to choose T3 Code:** You prefer a chat-first GUI over working directly in terminal CLIs.
- **When to choose `t0`:** You want full native CLI fidelity plus an optional read-only transcript viewer.

### `t0` vs Traycer
- **What Traycer excels at:** Deep spec-first planning, architectural verification, and plan-before-code workflows integrated directly inside VS Code and JetBrains IDEs.
- **Where `t0` differs:** Traycer is an IDE planning harness; `t0` is a terminal control plane. They can actually complement each other, though `t0` focuses on terminal pane orchestration, worktree execution, multi-account quotas, and remote mobile approvals without any cloud planning backend.
- **When to choose Traycer:** Your workflow centers on IDE-integrated spec generation and code review before invoking coding agents.
- **When to choose `t0`:** Your workflow lives in the terminal across multiple concurrent CLI agents.

### `t0` vs Paneflow, Herdr, and Agent-Deck
- **What they excel at:** Fast, lightweight terminal-native switching and multiplexing for developers already committed to tmux or simple pane layouts.
- **Where `t0` differs:**
  - **No tmux requirement:** Works natively on WezTerm (including Windows without WSL), Kitty, tmux, and Windows Terminal.
  - **Beyond pane switching:** Adds multi-account usage/quota guardrails (80%/95%), opt-in report-only hooks, read-only JSONL Chat Lens, SQLite WAL task DAG with git worktree dirty-tree protection, heartbeat persistent bots, and an embedded Tailscale Mobile PWA with VAPID Web Push and Telegram control.
- **When to choose Paneflow / Herdr / Agent-Deck:** You only need minimal tmux pane switching and do not want a daemon, quota tracker, task DAG, or mobile control.
- **When to choose `t0`:** You want a native terminal feel *plus* full multi-agent observability, orchestration, and mobile approvals in one binary.

---

## Quick Decision Guide

- Choose **`t0`** if you use **WezTerm, Kitty, tmux, or Windows Terminal**, run unmodified **`claude` / `codex` / `agy`** (often across multiple accounts), want **zero Electron and zero cloud relay**, and need **task orchestration, quota guardrails, or Tailscale mobile control**.
- Choose **Orca** if you want a batteries-included **Electron desktop workspace** with an embedded browser and GUI worktree manager.
- Choose **Paperclip** if you want a **browser-first multi-agent org dashboard** for autonomous agent teams.
- Choose **Traycer** if you live inside **VS Code / JetBrains** and want an IDE-native spec-planning layer.
