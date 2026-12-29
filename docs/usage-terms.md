# Usage Terms, Token Accounting & Guardrails

`t0` is a local terminal control plane for running official AI coding CLIs. This document explains how `t0` handles credentials, counts tokens across providers, enforces quota and daily budget guardrails, and separates interactive subscriptions from unattended automation.

---

## 1. Zero-Credential-Scraping Design

`t0` launches the official, unmodified provider CLIs (`claude`, `codex`, `agy`) inside your own terminal panes. By design:

- **No OAuth scraping:** `t0` never reads, extracts, decrypts, or replays OAuth tokens, browser cookies, or keychain credentials stored by provider CLIs.
- **No subscription proxying:** `t0` never exposes consumer subscriptions behind an HTTP proxy, reverse SDK wrapper, or shared API endpoint.
- **No cap-evasion rotation:** `t0` never auto-rotates between accounts to bypass rate limits or provider usage caps. When a profile hits its pause threshold, `t0` surfaces the next available profile so you remain in explicit control.

---

## 2. Provider Operating Model

Each provider CLI manages its own authentication and billing state natively:

- **Anthropic / Claude Code:** Operational guidance is to use consumer OAuth (Claude Pro / Max) for **interactive** sessions in the official `claude` CLI, and to configure `ANTHROPIC_API_KEY` (Anthropic Console), AWS Bedrock, or Google Vertex AI for **unattended automated loops** (such as scheduled bots, `t0 orch fanout` batches, or multi-round `review-loop` runs) so automated workloads run under commercial API terms. `t0`'s subscription advisory currently applies to automated bot launches (`is_automated_bot = true`). Applicable provider terms remain controlling.
- **OpenAI / Codex:** Runs the official `codex` CLI using its native ChatGPT subscription or OpenAI API key auth tiers, using OS credential storage (system keychain / credential manager) or file-based auth under `CODEX_HOME`.
- **Google / Antigravity:** Runs the native Antigravity CLI against your configured Antigravity account quotas.

You can set `billing_mode` on each profile (`auto`, `subscription`, or `api_key`) in `config.toml` so dashboards and guardrail reports reflect how you intend the profile to be billed. `billing_mode` is user-declared metadata only: it does **not** select credentials, alter CLI authentication, or verify entitlement or license compliance.

---

## 3. Canonical v2 Token Accounting

Provider session JSONL logs do not use identical token schemas:

- **Anthropic / Claude Code** logs non-cached `input_tokens` separately from `cache_creation_input_tokens` and `cache_read_input_tokens`.
- **OpenAI / Codex** logs `input_tokens` *inclusive* of `cached_input_tokens`, and reports `reasoning_output_tokens` alongside/within `output_tokens`.

To avoid double-counting cached reads or miscomparing providers, `t0` normalizes every JSONL event into four canonical buckets:

| Symbol | Meaning | Notes |
| --- | --- | --- |
| `I` | Fresh input tokens | Non-cached input tokens (`input_tokens - cached_input_tokens` for Codex) |
| `O` | Output tokens | Assistant output tokens (normalized for `reasoning_output_tokens`) |
| `W` | Cache write tokens | Prompt cache creation tokens |
| `R` | Cache read tokens | Cached prefix reads (`cache_read_input_tokens` / `cached_input_tokens`) |

### Metrics & Formulas

- **Fresh-token daily budget (`daily_token_budget`):**

  ```text
  fresh_tokens = I + O + W
  ```

  Cache reads (`R`) are tracked in `processed_tokens` (`I + O + W + R`) for visibility, but excluded from `fresh_tokens` because cached prompt prefixes represent reused context rather than newly generated or uncached tokens.

- **Cache Hit Ratio:**

  ```text
  cache_hit_ratio = R / (I + R)
  ```

  Reported as `null` (`—` in the UI) when `I + R == 0`.

### v1 → v2 Schema Rebuild on Upgrade

When upgrading from an earlier `t0` database (`v1` usage schema), `t0` automatically resets `usage_checkpoints` and `usage_daily` and rebuilds canonical `v2` totals from your local session JSONL logs so historical numbers match `v2` semantics. You can also trigger a full local rebuild at any time with:

```sh
t0 usage --reset
```

---

## 4. Built-In Guardrails

`t0` enforces local safety thresholds across both live provider quota windows and per-profile daily fresh-token budgets:

- **`80% warn / 95% pause`:** Profiles reaching `>= 80%` of a quota window or `daily_token_budget` are marked `warn`; profiles reaching `>= 95%` are marked `pause`.
- **`enforce_quota_guardrails`:** Enabled by default (`true` in `[general]`). When a profile is at `pause`, automated spawns are blocked instead of burning through limits unattended.
- **Daemon API HTTP `429`:** `POST /api/orch/spawn`, `POST /api/orch/fanout`, and `POST /api/bots/{name}/run` return HTTP `429 Too Many Requests` with the guardrail reason when the target profile is paused.
- **`--ignore-quota` override:** CLI operators can explicitly bypass a local guardrail pause on one-off `t0 orch spawn --ignore-quota`, `t0 orch fanout --ignore-quota`, or `t0 bot run --ignore-quota` commands.
- **Bot `precheck_cmd`:** In `~/.t0/bots/<name>/bot.toml`, set `precheck_cmd` to run a lightweight shell check (for example `git status --porcelain` or a queue query) before spawning an AI agent. A precheck passes only when `precheck_cmd` exits with code `0` **and** produces nonempty stdout; if it exits non-zero or prints nothing, the bot skips the run without spending tokens.
- **Cron slot deduplication:** Scheduled bot ticks record their UTC cron slot key in SQLite so overlapping daemon restarts or poll ticks never double-trigger the same scheduled minute.

### Example Configuration

In `~/.config/t0/config.toml`:

```toml
[general]
enforce_quota_guardrails = true

[[profiles]]
key = "1"
group = "claude"
name = "claude-api"
provider = "claude"
home = "~/.claude"
shell_command = "claude"
spawn_args = ["claude"]
billing_mode = "api_key"
daily_token_budget = 1000000

# Optional non-secret environment overrides (passed in generated shell launch commands; NOT a secret store):
# [profiles.env]
# CLAUDE_CONFIG_DIR = "~/.claude"
```

- **`home` and local JSONL scanning:** Set `home` on each profile to the provider home directory actually used by the launched CLI (for example `~/.claude`, `~/.codex`, or `~/.gemini/antigravity-cli`, or a matching `CLAUDE_CONFIG_DIR` / `CODEX_HOME`). Profiles without `home` are skipped by the local JSONL scanner, so a `daily_token_budget` without `home` will not accumulate scanned usage.
- **Secrets and `[profiles.env]`:** Do **not** put plaintext API keys in `config.toml` or `[profiles.env]`. `[profiles.env]` values are interpolated into generated shell launch commands and are not stored in an encrypted secret store. Instead, inherit `ANTHROPIC_API_KEY` / `OPENAI_API_KEY` from your shell environment or inject them via a secret manager (for example `shell_command = "op"` with `spawn_args = ["op", "run", "--", "claude"]` or `direnv`).

In `~/.t0/bots/triage/bot.toml`:

```toml
name = "triage"
profile = "claude-api"
cwd = "~/projects/app"
schedule = "*/15 * * * *"
enabled = true
precheck_cmd = "gh pr list --state open --limit 1 --json number --jq '.[0].number // empty'"
```

---

## 5. Financial Responsibility & Official References

> **Important:** Local token counts, cache hit ratios, and quota percentages are best-effort estimates parsed from local JSONL session files and CLI quota probes. They are **not** an authoritative invoice, cost calculation, or billing statement. Always configure hard spend limits, usage caps, and billing alerts directly in your provider consoles.

Official provider documentation:

- Anthropic / Claude Code legal & compliance: <https://code.claude.com/docs/en/legal-and-compliance>
- OpenAI / Codex authentication: <https://developers.openai.com/codex/auth>
- Google / Antigravity plans: <https://antigravity.google/docs/plans/>
