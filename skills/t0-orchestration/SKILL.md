---
name: t0-orchestration
description: Zero-harness multi-agent orchestration protocol for claude, codex, and agy workers coordinated via Terminal Zero (`t0 orch`).
---

# Terminal Zero (`t0`) Orchestration Skill

Use `t0 orch` to coordinate multi-agent DAG runs across unmodified `claude`, `codex`, and `agy` CLI sessions without wrappers or custom harnesses.

## Coordinator Commands

1. **Create a run**
   ```bash
   t0 orch run create --id <run-id> --name "<title>" --objective "<goal>"
   ```
2. **Add tasks with dependencies**
   Tasks with no `--deps` start as `ready`; tasks with `--deps` start as `pending` and promote atomically to `ready` once all dependencies succeed.
   ```bash
   t0 orch task add --run <run-id> --id <task-id> --name "<title>" --spec "<instructions>" [--deps a,b]
   ```
3. **Spawn a worker**
   Acquires the single-owner SQLite execution lease, optionally creates an isolated git worktree (`t0/<dispatch-id>`), and opens the chosen profile in a real terminal pane/tab.
   ```bash
   t0 orch spawn --task <task-id> --profile <claude|codex|agy> [--worktree] [--lease 1800]
   ```
4. **Inspect run status & messages**
   ```bash
   t0 orch status --run <run-id>
   t0 orch reply --run <run-id> --task <task-id> --reply-to <msg-id> "<answer>"
   ```
5. **Decision gates (first-resolution-wins)**
   Use gates before irreversible or ambiguous architectural decisions.
   ```bash
   t0 orch gate create --run <run-id> --id <gate-id> --question "<question>" --options "opt-a,opt-b"
   t0 orch gate resolve --id <gate-id> --resolution "<chosen-option>"
   ```

## Worker Commands

When you are dispatched with a `task_id`, `run_id`, and `dispatch_id`:

1. **Stay inside your assigned worktree and task scope.** Never modify files outside your assigned scope or remove dirty worktrees.
2. **Ask the coordinator when blocked:**
   ```bash
   t0 orch ask --run <run-id> --task <task-id> "<concise question>" [--options "a,b"]
   ```
3. **Always settle atomically on completion or failure:**
   ```bash
   # On success (automatically promotes newly unblocked downstream tasks):
   t0 orch done --task <task-id> --dispatch <dispatch-id> --summary "<concise result>"

   # On failure:
   t0 orch done --task <task-id> --dispatch <dispatch-id> --failed --summary "<root cause>"
   ```

## Safety Rules

- Identifiers (`run-id`, `task-id`, `gate-id`) MUST match `^[a-zA-Z0-9][a-zA-Z0-9._-]{0,63}$` with no `..`, slashes, or leading `-`.
- Never claim or settle another worker's dispatch lease.
- Never force-delete a dirty worktree unless explicitly instructed by the operator.
