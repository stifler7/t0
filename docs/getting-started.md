# Getting Started with t0

Terminal Zero (`t0`) is a native Rust control plane for running unmodified **Claude Code**, **Codex**, and **Antigravity** CLIs inside your own terminal (`WezTerm`, `Kitty`, `tmux`, or `Windows Terminal`).

---

## 1. Zero-Setup Entry (`t0`) & Profiles

Open any terminal and type `t0`:

```sh
t0
```

You enter the **full-screen 3-column Main Cockpit** immediately — zero prerequisite `t0 init` required. On first run, `t0` auto-discovers local agent profiles (`~/.codex*`, `~/.claude*`, `~/.gemini/antigravity-cli`), your host terminal adapter, and your Tailscale address, writes `~/.config/t0/config.toml`, and initializes the SQLite WAL database (`~/.local/share/t0/t0.db` or platform equivalent).

- **Automatic compact fallback:** Minimum Cockpit size is `84x20`; when `width < 84` or `height < 20`, `t0` automatically switches to the compact split-pane sidebar layout. Run `t0 ui --sidebar` at any size to force the compact sidebar.
- **Optional explicit setup:** When `config.toml` already exists, run `t0 init --force` to re-run discovery, or `t0 info` to inspect detected profiles, terminal, and Tailscale address.
- **Zero wrapper:** `t0` launches your native CLIs directly and sets profile environment variables (such as `T0_PROFILE`, `CODEX_HOME`, `CLAUDE_CONFIG_DIR`) without intercepting flags, prompts, or stdio.
- **Optional hooks:** Run `t0 hooks install` to install report-only hooks (existing files are backed up to `.t0.bak`, and `PreToolUse` emits zero stdout).

---

## 2. Main Cockpit Layout & Controls

Run `t0` (or `t0 ui`) to open the 3-column Main Cockpit, or `t0 ui --sidebar` to force the compact split-pane sidebar layout:

- **Left rail (`PROJECTS` + `PANES`)**: Browse registered projects and active terminal panes grouped by project.
- **Center stage**: Switch between 5 views:
  - `[P]` **Agents** — `[v]` live Terminal/Chat preview toggle, `[i]` reply, `[y]` approve, `[N]` deny, `[x]` kill
  - `[O]` **Orch & A2A** — `[F]` fan-out, `[G]` resolve gate, `[i]` reply & wake, `[v]` diff viewer
  - `[B]` **Bots** — `j`/`k` navigate + `Enter` run
  - `[U]` **Usage** — 14-day SQLite history & quotas (`[R]` refresh live quotas)
  - `[C]` **CLI Output** — output from `:` Command Palette runs, displayed when the command completes (bounded timeout)
- **Right rail**: Quick Launch (`[1]`–`[6]`, `[a]`, shells `[7]` plus Windows-specific `[8]` `git bash` / `[9]` `wsl ubuntu`, `[g]` `lazygit` when installed, layout `[d]`/`[e]`/`[t]`) + live Quotas mini-meter.

Global keybindings in the Cockpit:

| Key | Action |
| --- | --- |
| `P` / `O` / `B` / `U` / `C` | Switch Center stage view (`Agents`, `Orch & A2A`, `Bots`, `Usage`, `CLI Output`) |
| `1`–`6`, `a` | Quick Launch mapped agent profiles in the active project directory |
| `7`–`9`, `g` | Quick Launch shells (`7`, plus Windows-specific `8` `git bash` / `9` `wsl ubuntu`) and `[g]` (`lazygit`, shown when installed) in the Right rail |
| `d` / `e` / `t` | Right rail layout actions |
| `p` | Open Project Picker |
| `c` | Add/change project directory (saved to `config.toml`) |
| `:` | Open Command Palette (`t0 <subcmd>` or `!<shell>`) |
| `m` | Cycle Access Mode (`Read-Only`, `Supervised`, `Full Access`) |
| `s` | Cycle Launch Mode (`Work`, `Split`, `Tab`) |
| `?` | Open the built-in 5-page Guide |
| `q` | Quit |

### Access Modes (`[m]`)

Every profile launch carries `T0_ACCESS_MODE` and maps cleanly to native provider CLI flags:

- `read_only` — read-only / plan permissions where supported
- `supervised` — default workspace-write / interactive confirmation mode
- `full_access` — bypasses CLI confirmation prompts (use with caution; git worktrees are not OS sandboxes)

From the CLI you can also inspect active panes and read a profile's latest JSONL transcript without attaching to its PTY:

```sh
t0 panes
t0 chat codex-plus --limit 30
```

---

## 3. Usage & Live Quotas

Scan session JSONL logs incrementally (using canonical path deduplication and atomic SQLite checkpoints) and fetch live provider quota readings:

```sh
t0 usage --quotas
```

- Quota guardrails mark profiles at **`80%` warn** and **`95%` pause**, and recommend the next available profile per provider.
- Open the `[U]` **Usage** view in `t0` (`[R]` to refresh live quotas), check the Right rail live Quotas mini-meter, or open the **Usage** tab in the Mobile PWA to view 14-day daily totals.
- Run `t0 usage --reset` if you ever need to rebuild checkpoints and daily totals from scratch.

---

## 4. 1 Orchestrator + 2 Sub-Agents (A2A)

Coordinate one orchestrator run with two sub-agents running in separate terminal panes and isolated git worktrees, communicating through SQLite WAL agent-to-agent (`A2A`) messages and decision gates.

### Step A — Create the run and two tasks

```sh
t0 orch run-create \
  --id auth-refactor \
  --name "Auth Refactor" \
  --objective "Split JWT validation and expand integration tests"

t0 orch task-create \
  --id jwt-claims \
  --run auth-refactor \
  --name "JWT claims" \
  --spec "Tighten clock skew leeway to 30s in src/auth.rs"

t0 orch task-create \
  --id auth-tests \
  --run auth-refactor \
  --name "Auth tests" \
  --spec "Add token expiry and rotation tests"
```

### Step B — Spawn 2 sub-agents in separate git worktrees

```sh
t0 orch spawn --task jwt-claims --profile claude-work --worktree
t0 orch spawn --task auth-tests --profile codex-plus --worktree
```

Inspect active tasks and live worktree dispatches:

```sh
t0 orch tasks --run auth-refactor
t0 orch dispatches --run auth-refactor
```

### Step C — Fan-out, Review Loop, Diff & Worker Lifecycle (`v0.3`)

In `v0.3`, you can fan out ready tasks in a batch (default 4, max 8), pair builders with reviewers, inspect worktree diffs, post inline review comments, run verification commands, and manage worker panes/leases:

```sh
# Fan out ready tasks in a batch (default 4, max 8) into isolated git worktrees
t0 orch fanout --run auth-refactor --profile claude-work --worktree

# Pair a builder task with a reviewer child task
t0 orch review-loop --run auth-refactor --task jwt-claims --builder claude-work --reviewer codex-plus

# Inspect a dispatch's worktree diff and post a review comment
t0 orch diff --dispatch <dispatch-id>
t0 orch comment --dispatch <dispatch-id> --file src/auth.rs --line 42 --severity major --body "Check leeway edge case" --send-to-pane

# Run task verification, inspect worktree status, or manage worker panes/leases
t0 orch verify --task jwt-claims
t0 orch worktree --dispatch <dispatch-id>
t0 orch worker-read --dispatch <dispatch-id>
t0 orch lease-renew --dispatch <dispatch-id>
t0 orch deny --dispatch <dispatch-id>
t0 orch worker-stop --dispatch <dispatch-id>
t0 orch worker-release --dispatch <dispatch-id>
```

### Step D — Exchange A2A messages & resolve gates

Sub-agents ask questions, receive orchestrator replies, and settle tasks:

```sh
# Sub-agent asks a question
t0 orch ask \
  --run auth-refactor \
  --task jwt-claims \
  --question "Keep refresh token TTL at 7d or tighten to 24h?" \
  --options "7d,24h"

# Inspect A2A message log
t0 orch messages --run auth-refactor

# Orchestrator (or user) replies to message #1
t0 orch reply --run auth-refactor --id 1 --body "Tighten to 24h"

# Optional decision gate
t0 orch gate-create \
  --id gate-1 \
  --run auth-refactor \
  --question "Merge both worktrees into main after CI?" \
  --options "merge-main,hold"

t0 orch gate-resolve --id gate-1 --resolution merge-main

# Mark task done (with dispatch ID from `t0 orch dispatches`)
t0 orch done --task auth-tests --dispatch <dispatch-id> --ok true --summary "14 tests pass"
```

Watch the entire run, dispatches, and gates live in `t0` under `[O]` **Orch & A2A** (`[F]` fan-out, `[G]` resolve gate, `[i]` reply & wake, `[v]` diff viewer) or in the **Orch** tab in the Mobile PWA.

---

## 5. Mobile Pairing Over Tailscale (`t0 daemon --qr`)

Ensure both your workstation and phone are connected to the same Tailscale tailnet, then start the daemon and print a pairing QR code in one command:

```sh
t0 daemon --qr
```

(Alternatively, run `t0 daemon` in one terminal and `t0 pair` in a second terminal.)

Scan the QR code on your phone to open the 6-tab Mobile PWA (`http://<tailscale-ip>:7420/`, for example `100.64.0.10:7420`):

1. **Agents** — Filter panes by project, tap `+ Launch in <project>` to pre-fill the directory, pick profile chips, set Access Mode (`Supervised` / `Read-Only` / `Full Access`) + optional model override, or one-tap `Approve`.
2. **Chat** — Project-grouped pane selector, live JSONL transcript, `Approve` / `Deny`, and reply bar.
3. **Orch** — Monitor the orchestrator run, builder/reviewer child tasks, fan-out ready tasks in a batch (default 4, max 8), inspect worktree **Diff** modals with inline review comments, **Stop** workers, jump to a sub-agent's Chat/Terminal, reply inline to A2A `ask` messages, and resolve decision gates.
4. **Bots** — View configured bots (`name`, `profile`, `schedule`, `next_run`), trigger bots live with **Run**, and inspect recent bot run history.
5. **Term** — Live terminal screen mirror and soft keys (`Esc`, `Tab`, `^C`, `y`, `n`, `Enter`).
6. **Usage** — Live quota meters (`80% warn / 95% pause`) and 14-day daily token table.

Tap the `?` button in the PWA topbar at any time to open the built-in quick guide.

---

## 6. Bots, MCP Server, Host Federation & Browser Inspect (`v0.3`)

### Persistent Bots (`~/.t0/bots/`)

Define scheduled (cron) or manually triggered bots backed by `bot.toml`, `SOUL.md`, and `MEMORY.md`, trigger runs via `t0 bot run`, the Mobile PWA **Bots** tab, or Telegram allowlist commands, and send outbound `[hooks.notify]` webhook alerts for Slack, Discord, or ntfy:

```sh
t0 bot init triage --profile codex-plus
t0 bot list
t0 bot run triage
t0 bot runs
```

In `t0`, open `[B]` **Bots** in the Center stage and use `j`/`k` + `Enter` to run a bot directly, or trigger runs via `t0 bot run`, the **Bots** tab in the Mobile PWA, or Telegram.

### Local MCP Server (`t0 mcp`)

Start the stdio MCP server (with optional `--access read_only|supervised|full_access` capability ceiling; default `supervised`) exposing these 11 tools:

- **Read-only**: `t0_list_panes`, `t0_orch_status`, `t0_orch_diff`, `t0_worker_read`
- **Mutating**: `t0_orch_task_create`, `t0_orch_spawn`, `t0_orch_ask`, `t0_orch_reply`, `t0_orch_done`, `t0_gate_resolve`, `t0_bot_run`

```sh
t0 mcp --access supervised
```

### Multi-Machine Federation (`t0 host` / `--host`)

Register remote `t0 daemon` peers (over Tailscale or SSH tunnel) and target them from CLI commands using `--host <name>`:

```sh
t0 host list
t0 host add workstation --url http://100.64.0.10:7420
t0 --host workstation panes
```

### Browser Inspection (`t0 browser inspect <url>`)

Inspect an `http://` or `https://` page with a local headless browser directly from the CLI:

```sh
t0 browser inspect http://127.0.0.1:3000
```
