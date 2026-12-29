use anyhow::{Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use t0_core::{BillingMode, ProfileConfig, T0Config, expand_tilde};
use t0_store::{Store, UsageDailyRecord};

const PROBE_TIMEOUT: Duration = Duration::from_millis(1200);
const STALE_QUOTA_SECS: i64 = 15 * 60;
const CODEX_QUOTA_TAIL_BYTES: u64 = 256 * 1024;
const USAGE_ACCOUNTING_VERSION: &str = "2";
const CLAUDE_BOT_OAUTH_ADVISORY: &str = "Anthropic consumer subscription OAuth is intended for interactive official Claude Code usage; prefer billing_mode = \"api_key\" (ANTHROPIC_API_KEY / Bedrock / Vertex) for automated unattended bot loops.";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProfileUsageTotals {
    pub profile: String,
    pub provider: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageSummary {
    pub files_scanned: usize,
    pub lines_processed: usize,
    pub bytes_scanned: u64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_read_tokens: i64,
    pub cache_write_tokens: i64,
    pub by_profile: Vec<ProfileUsageTotals>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GuardrailLevel {
    Ok,
    Warn,
    Pause,
}

/// Paperclip-inspired quota guardrail thresholds:
/// - `< 80%` => `Ok`
/// - `80%..95%` => `Warn`
/// - `>= 95%` => `Pause`
pub fn evaluate_quota_guardrail(used_pct: f64) -> GuardrailLevel {
    if used_pct.is_nan() || used_pct < 80.0 {
        GuardrailLevel::Ok
    } else if used_pct < 95.0 {
        GuardrailLevel::Warn
    } else {
        GuardrailLevel::Pause
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaStatus {
    pub profile: String,
    pub provider: String,
    pub window_name: String,
    pub used_percent: f64,
    pub reset_at: Option<String>,
    pub source: String,
    pub guardrail: GuardrailLevel,
    pub stale: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", content = "reason", rename_all = "snake_case")]
pub enum GuardrailDecision {
    Allow,
    Warn(String),
    Pause(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileAnalytics {
    pub profile: String,
    pub provider: String,
    pub billing_mode: BillingMode,
    pub daily_tokens: [u64; 14],
    pub processed_tokens: [u64; 14],
    pub today_tokens: u64,
    pub today_processed_tokens: u64,
    pub cache_hit_ratio: Option<f64>,
    pub today_cache_hit_ratio: Option<f64>,
    pub daily_token_budget: Option<u64>,
    pub budget_used_pct: Option<f64>,
    pub guardrail: GuardrailDecision,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageAnalytics {
    pub as_of_utc: String,
    pub days: [String; 14],
    pub daily_tokens: [u64; 14],
    pub processed_tokens: [u64; 14],
    pub today_tokens: u64,
    pub cache_hit_ratio: Option<f64>,
    pub profiles: Vec<ProfileAnalytics>,
}

fn cache_hit_ratio_from_totals(input: u64, cache_read: u64) -> Option<f64> {
    let denom = input.saturating_add(cache_read);
    if denom > 0 {
        Some(cache_read as f64 / denom as f64)
    } else {
        None
    }
}

fn quota_reset_is_in_past(reset_at: Option<&str>, now_secs: i64) -> bool {
    let Some(raw) = reset_at.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return dt.timestamp() < now_secs;
    }
    if let Ok(n) = raw.parse::<i64>() {
        let secs = if n > 10_000_000_000 { n / 1000 } else { n };
        return secs < now_secs;
    }
    false
}

fn normalize_path_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(_) | Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out
}

fn canonical_or_normalized_home(raw_home: &str) -> String {
    let expanded = expand_tilde(raw_home);
    let resolved = fs::canonicalize(&expanded).unwrap_or_else(|_| {
        let lexical = normalize_path_lexical(&expanded);
        fs::canonicalize(&lexical).unwrap_or(lexical)
    });
    let s = resolved.to_string_lossy();
    #[cfg(windows)]
    {
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s.into_owned()
    }
}

/// Returns a map from `profile.name` to other profile names in `cfg.profiles` whose configured
/// `home` directory resolves to the same canonical path.
pub fn shared_canonical_home_peers(cfg: &T0Config) -> HashMap<String, Vec<String>> {
    let mut by_home: HashMap<String, Vec<String>> = HashMap::new();
    for profile in &cfg.profiles {
        let Some(ref raw_home) = profile.home else {
            continue;
        };
        if raw_home.trim().is_empty() {
            continue;
        }
        by_home
            .entry(canonical_or_normalized_home(raw_home))
            .or_default()
            .push(profile.name.clone());
    }

    let mut peers = HashMap::new();
    for names in by_home.values() {
        if names.len() <= 1 {
            continue;
        }
        for name in names {
            let others: Vec<String> = names.iter().filter(|n| *n != name).cloned().collect();
            if !others.is_empty() {
                peers.insert(name.clone(), others);
            }
        }
    }
    peers
}

/// Evaluates quota, daily token budget, enforcement flag, and Claude subscription bot advisory.
pub fn evaluate_profile_guardrail(
    profile: &ProfileConfig,
    quotas: &[QuotaStatus],
    today_tokens: u64,
    enforce: bool,
    is_automated_bot: bool,
) -> GuardrailDecision {
    let mut pause_reason: Option<String> = None;
    let mut warn_reasons: Vec<String> = Vec::new();
    let now = Utc::now().timestamp();

    for q in quotas {
        if q.profile != profile.name
            || q.stale
            || !q.used_percent.is_finite()
            || quota_reset_is_in_past(q.reset_at.as_deref(), now)
        {
            continue;
        }
        if !q.provider.is_empty() && !q.provider.eq_ignore_ascii_case(&profile.provider) {
            continue;
        }
        if q.used_percent >= 95.0 {
            if pause_reason.is_none() {
                pause_reason = Some(format!(
                    "quota {} at {:.1}% (>= 95%)",
                    q.window_name, q.used_percent
                ));
            }
        } else if q.used_percent >= 80.0 {
            warn_reasons.push(format!(
                "quota {} at {:.1}% (>= 80%)",
                q.window_name, q.used_percent
            ));
        }
    }

    if let Some(budget) = profile.daily_token_budget {
        if budget == 0 {
            if pause_reason.is_none() {
                pause_reason = Some("daily_token_budget is 0".to_string());
            }
        } else if today_tokens >= budget {
            if pause_reason.is_none() {
                pause_reason = Some(format!(
                    "daily token budget exhausted ({today_tokens}/{budget})"
                ));
            }
        } else if (today_tokens as u128) * 100 >= (budget as u128) * 95 {
            if pause_reason.is_none() {
                let pct = (today_tokens as f64 * 100.0) / budget as f64;
                pause_reason = Some(format!(
                    "daily token budget at {pct:.1}% >= 95% ({today_tokens}/{budget})"
                ));
            }
        } else if (today_tokens as u128) * 100 >= (budget as u128) * 80 {
            let pct = (today_tokens as f64 * 100.0) / budget as f64;
            warn_reasons.push(format!(
                "daily token budget at {pct:.1}% ({today_tokens}/{budget})"
            ));
        }
    }

    let mut decision = if let Some(reason) = pause_reason {
        if enforce {
            GuardrailDecision::Pause(reason)
        } else {
            GuardrailDecision::Warn(format!("{reason} (guardrails disabled)"))
        }
    } else if !warn_reasons.is_empty() {
        GuardrailDecision::Warn(warn_reasons.join("; "))
    } else {
        GuardrailDecision::Allow
    };

    if is_automated_bot
        && profile.provider.eq_ignore_ascii_case("claude")
        && profile.billing_mode == BillingMode::Subscription
    {
        decision = match decision {
            GuardrailDecision::Pause(reason) => GuardrailDecision::Pause(reason),
            GuardrailDecision::Warn(existing) => {
                GuardrailDecision::Warn(format!("{existing}; {CLAUDE_BOT_OAUTH_ADVISORY}"))
            }
            GuardrailDecision::Allow => {
                GuardrailDecision::Warn(CLAUDE_BOT_OAUTH_ADVISORY.to_string())
            }
        };
    }

    decision
}

/// Evaluates `evaluate_profile_guardrail` with shared-canonical-home detection across `cfg.profiles`.
/// When a budgeted profile shares a canonical `home` with another profile, today's tokens across
/// the shared home are summed for guardrail evaluation and a `Warn` advisory is attached unless a
/// `Pause` already applies.
pub fn evaluate_profile_guardrail_for_config(
    cfg: &T0Config,
    profile: &ProfileConfig,
    quotas: &[QuotaStatus],
    today_tokens_by_profile: &HashMap<&str, u64>,
    is_automated_bot: bool,
) -> GuardrailDecision {
    let shared_peers = shared_canonical_home_peers(cfg);
    let own_tokens = today_tokens_by_profile
        .get(profile.name.as_str())
        .copied()
        .unwrap_or(0);
    let peers = shared_peers.get(&profile.name);

    let effective_tokens = if profile.daily_token_budget.is_some()
        && let Some(other_names) = peers
    {
        other_names.iter().fold(own_tokens, |acc, name| {
            acc.saturating_add(
                today_tokens_by_profile
                    .get(name.as_str())
                    .copied()
                    .unwrap_or(0),
            )
        })
    } else {
        own_tokens
    };

    let decision = evaluate_profile_guardrail(
        profile,
        quotas,
        effective_tokens,
        cfg.general.enforce_quota_guardrails,
        is_automated_bot,
    );

    if profile.daily_token_budget.is_some()
        && let Some(other_names) = peers
    {
        let advisory = format!(
            "shared canonical home with [{}]; configure distinct home directories for independent per-profile budgets",
            other_names.join(", ")
        );
        return match decision {
            GuardrailDecision::Pause(reason) => GuardrailDecision::Pause(reason),
            GuardrailDecision::Warn(existing) => {
                GuardrailDecision::Warn(format!("{existing}; {advisory}"))
            }
            GuardrailDecision::Allow => GuardrailDecision::Warn(advisory),
        };
    }

    decision
}

/// Computes 14-day UTC usage analytics, weighted cache hit ratios, budget percentages, and guardrails.
pub fn compute_usage_analytics(
    cfg: &T0Config,
    daily: &[UsageDailyRecord],
    quotas: &[QuotaStatus],
) -> UsageAnalytics {
    let now = Utc::now();
    let today_date = now.date_naive();
    let days: [String; 14] = std::array::from_fn(|i| {
        (today_date - chrono::Duration::days((13 - i) as i64))
            .format("%Y-%m-%d")
            .to_string()
    });
    let day_index: HashMap<&str, usize> = days
        .iter()
        .enumerate()
        .map(|(idx, d)| (d.as_str(), idx))
        .collect();

    let mut global_daily_tokens = [0u64; 14];
    let mut global_processed_tokens = [0u64; 14];
    let mut global_input_sum = 0u64;
    let mut global_cache_read_sum = 0u64;

    struct ProfileBuckets {
        daily_tokens: [u64; 14],
        processed_tokens: [u64; 14],
        input_tokens: [u64; 14],
        cache_read_tokens: [u64; 14],
    }

    let mut per_profile: HashMap<&str, ProfileBuckets> = HashMap::new();
    for rec in daily {
        let Some(&idx) = day_index.get(rec.day.as_str()) else {
            continue;
        };
        let input = rec.input_tokens.max(0) as u64;
        let output = rec.output_tokens.max(0) as u64;
        let cache_read = rec.cache_read_tokens.max(0) as u64;
        let cache_write = rec.cache_write_tokens.max(0) as u64;

        let fresh = input.saturating_add(output).saturating_add(cache_write);
        let processed = fresh.saturating_add(cache_read);

        global_daily_tokens[idx] = global_daily_tokens[idx].saturating_add(fresh);
        global_processed_tokens[idx] = global_processed_tokens[idx].saturating_add(processed);
        global_input_sum = global_input_sum.saturating_add(input);
        global_cache_read_sum = global_cache_read_sum.saturating_add(cache_read);

        let entry = per_profile
            .entry(rec.profile.as_str())
            .or_insert_with(|| ProfileBuckets {
                daily_tokens: [0u64; 14],
                processed_tokens: [0u64; 14],
                input_tokens: [0u64; 14],
                cache_read_tokens: [0u64; 14],
            });
        entry.daily_tokens[idx] = entry.daily_tokens[idx].saturating_add(fresh);
        entry.processed_tokens[idx] = entry.processed_tokens[idx].saturating_add(processed);
        entry.input_tokens[idx] = entry.input_tokens[idx].saturating_add(input);
        entry.cache_read_tokens[idx] = entry.cache_read_tokens[idx].saturating_add(cache_read);
    }

    let today_tokens_by_profile: HashMap<&str, u64> = per_profile
        .iter()
        .map(|(name, b)| (*name, b.daily_tokens[13]))
        .collect();

    let profiles = cfg
        .profiles
        .iter()
        .map(|profile| {
            let buckets = per_profile.get(profile.name.as_str());
            let daily_tokens = buckets.map(|b| b.daily_tokens).unwrap_or([0u64; 14]);
            let processed_tokens = buckets.map(|b| b.processed_tokens).unwrap_or([0u64; 14]);
            let input_sum: u64 = buckets
                .map(|b| {
                    b.input_tokens
                        .iter()
                        .copied()
                        .fold(0u64, u64::saturating_add)
                })
                .unwrap_or(0);
            let cache_read_sum: u64 = buckets
                .map(|b| {
                    b.cache_read_tokens
                        .iter()
                        .copied()
                        .fold(0u64, u64::saturating_add)
                })
                .unwrap_or(0);
            let today_input = buckets.map(|b| b.input_tokens[13]).unwrap_or(0);
            let today_cache_read = buckets.map(|b| b.cache_read_tokens[13]).unwrap_or(0);

            let today_tokens = daily_tokens[13];
            let today_processed_tokens = processed_tokens[13];
            let cache_hit_ratio = cache_hit_ratio_from_totals(input_sum, cache_read_sum);
            let today_cache_hit_ratio = cache_hit_ratio_from_totals(today_input, today_cache_read);
            let budget_used_pct = match profile.daily_token_budget {
                Some(b) if b > 0 => Some((today_tokens as f64 * 100.0) / b as f64),
                _ => None,
            };
            let guardrail = evaluate_profile_guardrail_for_config(
                cfg,
                profile,
                quotas,
                &today_tokens_by_profile,
                false,
            );

            ProfileAnalytics {
                profile: profile.name.clone(),
                provider: profile.provider.clone(),
                billing_mode: profile.billing_mode,
                daily_tokens,
                processed_tokens,
                today_tokens,
                today_processed_tokens,
                cache_hit_ratio,
                today_cache_hit_ratio,
                daily_token_budget: profile.daily_token_budget,
                budget_used_pct,
                guardrail,
            }
        })
        .collect();

    UsageAnalytics {
        as_of_utc: now.to_rfc3339(),
        days,
        daily_tokens: global_daily_tokens,
        processed_tokens: global_processed_tokens,
        today_tokens: global_daily_tokens[13],
        cache_hit_ratio: cache_hit_ratio_from_totals(global_input_sum, global_cache_read_sum),
        profiles,
    }
}

/// Incrementally scans Claude, Codex, and Antigravity JSONL session logs using SQLite byte-offset checkpoints.
/// Never double-counts bytes that have already been checkpointed.
pub fn scan_all_profiles(cfg: &T0Config, store: &Store) -> Result<UsageSummary> {
    let target_version: u32 = USAGE_ACCOUNTING_VERSION
        .parse()
        .context("invalid USAGE_ACCOUNTING_VERSION")?;
    let migrated = store.migrate_usage_accounting_version(target_version)?;

    let mut summary = UsageSummary::default();
    let mut visited_files = HashSet::new();

    for profile in &cfg.profiles {
        let Some(ref raw_home) = profile.home else {
            continue;
        };
        let home = expand_tilde(raw_home);
        if !home.exists() {
            continue;
        }
        let provider = profile.provider.to_ascii_lowercase();
        let files = discover_usage_files(&home, &provider);

        let mut profile_totals = ProfileUsageTotals {
            profile: profile.name.clone(),
            provider: provider.clone(),
            ..Default::default()
        };

        for file_path in files {
            let canonical = fs::canonicalize(&file_path).unwrap_or_else(|_| file_path.clone());
            let key = canonical.to_string_lossy().to_string();
            if !visited_files.insert(key.clone()) {
                continue;
            }
            let delta = scan_single_jsonl(&canonical, &key, &profile.name, &provider, store)?;
            if delta.bytes_scanned > 0 || delta.lines_processed > 0 {
                summary.files_scanned += 1;
                summary.lines_processed += delta.lines_processed;
                summary.bytes_scanned += delta.bytes_scanned;
            }
            profile_totals.input_tokens += delta.input_tokens;
            profile_totals.output_tokens += delta.output_tokens;
            profile_totals.cache_read_tokens += delta.cache_read_tokens;
            profile_totals.cache_write_tokens += delta.cache_write_tokens;
        }

        summary.input_tokens += profile_totals.input_tokens;
        summary.output_tokens += profile_totals.output_tokens;
        summary.cache_read_tokens += profile_totals.cache_read_tokens;
        summary.cache_write_tokens += profile_totals.cache_write_tokens;
        summary.by_profile.push(profile_totals);
    }

    if migrated || store.get_meta("usage_rebuild_complete")?.as_deref() != Some("1") {
        store.set_meta("usage_rebuild_complete", "1")?;
    }

    Ok(summary)
}

#[derive(Default)]
struct FileScanDelta {
    lines_processed: usize,
    bytes_scanned: u64,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
}

fn discover_usage_files(home: &Path, provider: &str) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    match provider {
        "claude" => roots.push(home.join("projects")),
        "codex" => roots.push(home.join("sessions")),
        "agy" | "antigravity" | "gemini" => {
            roots.push(home.join("logs"));
            roots.push(home.join("sessions"));
            roots.push(home.join("brain"));
        }
        _ => roots.push(home.to_path_buf()),
    }

    let mut out = Vec::new();
    for root in roots {
        if root.exists() {
            collect_jsonl_recursive(&root, &mut out);
        }
    }
    out.sort();
    out
}

fn collect_jsonl_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            collect_jsonl_recursive(&path, out);
        } else if ft.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("jsonl"))
                .unwrap_or(false)
        {
            out.push(path);
        }
    }
}

fn scan_single_jsonl(
    path: &Path,
    checkpoint_key: &str,
    profile: &str,
    provider: &str,
    store: &Store,
) -> Result<FileScanDelta> {
    let meta = fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
    let file_len = meta.len();
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let existing = store.get_checkpoint(checkpoint_key)?;
    let start_offset: u64 = match existing {
        Some(ref cp) if cp.byte_offset >= 0 && (cp.byte_offset as u64) <= file_len => {
            if (cp.byte_offset as u64) == file_len && cp.mtime_secs == mtime_secs {
                return Ok(FileScanDelta::default());
            }
            cp.byte_offset as u64
        }
        _ => 0,
    };

    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    file.seek(SeekFrom::Start(start_offset))
        .with_context(|| format!("seek {} to {start_offset}", path.display()))?;

    let mut reader = BufReader::new(file);
    let mut current_offset = start_offset;
    let mut raw_line = Vec::new();
    let mut delta = FileScanDelta::default();
    let mut per_day: BTreeMap<String, (i64, i64, i64, i64)> = BTreeMap::new();
    let fallback_day = date_from_epoch_secs(mtime_secs);

    loop {
        raw_line.clear();
        const MAX_LINE_BYTES: u64 = 4 * 1024 * 1024;
        let n = reader
            .by_ref()
            .take(MAX_LINE_BYTES)
            .read_until(b'\n', &mut raw_line)?;
        if n == 0 {
            break;
        }
        if (n as u64) == MAX_LINE_BYTES && raw_line.last() != Some(&b'\n') {
            // Skip oversized single line without OOMing.
            current_offset += n as u64;
            delta.bytes_scanned += n as u64;
            continue;
        }
        let ends_with_nl = raw_line.last() == Some(&b'\n');
        let line_str = String::from_utf8_lossy(&raw_line);
        let trimmed = line_str.trim();

        if trimmed.is_empty() {
            if ends_with_nl {
                current_offset += n as u64;
                delta.bytes_scanned += n as u64;
            }
            continue;
        }

        match serde_json::from_str::<Value>(trimmed) {
            Ok(val) => {
                current_offset += n as u64;
                delta.bytes_scanned += n as u64;
                delta.lines_processed += 1;

                if let Some((inp, out, cr, cw)) = extract_token_usage(provider, &val)
                    && (inp > 0 || out > 0 || cr > 0 || cw > 0)
                {
                    let day = extract_day(&val, path).unwrap_or_else(|| fallback_day.clone());
                    let entry = per_day.entry(day).or_insert((0, 0, 0, 0));
                    entry.0 += inp;
                    entry.1 += out;
                    entry.2 += cr;
                    entry.3 += cw;
                    delta.input_tokens += inp;
                    delta.output_tokens += out;
                    delta.cache_read_tokens += cr;
                    delta.cache_write_tokens += cw;
                }
            }
            Err(_) => {
                if ends_with_nl {
                    // Complete non-JSON or corrupted line: advance past it so we never get stuck.
                    current_offset += n as u64;
                    delta.bytes_scanned += n as u64;
                } else {
                    // Partial line still being flushed by agent: do NOT advance offset past it.
                    break;
                }
            }
        }
    }

    let deltas: Vec<(String, i64, i64, i64, i64)> = per_day
        .into_iter()
        .map(|(day, (inp, out, cr, cw))| (day, inp, out, cr, cw))
        .collect();

    if current_offset != start_offset || existing.as_ref().map(|c| c.mtime_secs) != Some(mtime_secs)
    {
        let committed = store.commit_usage_scan_atomic(
            checkpoint_key,
            start_offset as i64,
            current_offset as i64,
            mtime_secs,
            profile,
            provider,
            &deltas,
        )?;
        if !committed {
            // Another scanner already advanced this checkpoint; discard stale delta.
            return Ok(FileScanDelta::default());
        }
    }

    Ok(delta)
}

fn extract_token_usage(provider: &str, val: &Value) -> Option<(i64, i64, i64, i64)> {
    let provider_norm = provider.trim().to_ascii_lowercase();
    match provider_norm.as_str() {
        "claude" => {
            let usage = val
                .get("message")
                .and_then(|m| m.get("usage"))
                .or_else(|| val.get("usage"))?;
            parse_usage_object("claude", usage)
        }
        "codex" => {
            // Codex session JSONL records per-turn token counts under payload.info.last_token_usage
            // or top-level info.last_token_usage / usage. Avoid double-counting cumulative totals
            // when last_token_usage is present.
            if let Some(payload) = val.get("payload") {
                if payload.get("type").and_then(Value::as_str) == Some("token_count") {
                    if let Some(u) = payload
                        .get("info")
                        .and_then(|i| i.get("last_token_usage"))
                        .or_else(|| payload.get("last_token_usage"))
                        .or_else(|| payload.get("usage"))
                    {
                        return parse_usage_object("codex", u);
                    }
                    return None;
                }
                if let Some(u) = payload.get("usage") {
                    return parse_usage_object("codex", u);
                }
            }
            if val.get("type").and_then(Value::as_str) == Some("token_count") {
                let u = val
                    .get("info")
                    .and_then(|i| i.get("last_token_usage"))
                    .or_else(|| val.get("last_token_usage"))
                    .or_else(|| val.get("usage"))?;
                return parse_usage_object("codex", u);
            }
            let usage = val.get("usage").or_else(|| val.get("token_usage"))?;
            parse_usage_object("codex", usage)
        }
        _ => {
            let usage = val
                .get("usageMetadata")
                .or_else(|| val.get("usage"))
                .or_else(|| val.get("message").and_then(|m| m.get("usage")))?;
            parse_usage_object(&provider_norm, usage)
        }
    }
}

fn parse_usage_object(provider: &str, u: &Value) -> Option<(i64, i64, i64, i64)> {
    if !u.is_object() {
        return None;
    }
    let get_i64 = |keys: &[&str]| -> i64 {
        for k in keys {
            if let Some(n) = u.get(*k).and_then(Value::as_i64) {
                return n.max(0);
            }
        }
        0
    };
    match provider.trim().to_ascii_lowercase().as_str() {
        "claude" => {
            let input = get_i64(&["input_tokens", "prompt_tokens"]);
            let output = get_i64(&["output_tokens", "completion_tokens"]);
            let cache_read = get_i64(&["cache_read_input_tokens", "cache_read_tokens"]);
            let cache_write = get_i64(&["cache_creation_input_tokens", "cache_write_tokens"]);
            Some((input, output, cache_read, cache_write))
        }
        "codex" => {
            let raw_input = get_i64(&["input_tokens", "prompt_tokens"]);
            let raw_cached = get_i64(&[
                "cached_input_tokens",
                "cache_read_input_tokens",
                "cache_read_tokens",
            ]);
            let cache_read = raw_cached.min(raw_input);
            let ordinary_input = raw_input.saturating_sub(cache_read);
            // `reasoning_output_tokens` is already included in `output_tokens`.
            let output = get_i64(&["output_tokens", "completion_tokens"]);
            Some((ordinary_input, output, cache_read, 0))
        }
        _ => {
            let raw_input = get_i64(&["promptTokenCount", "input_tokens", "prompt_tokens"]);
            let raw_cached = get_i64(&[
                "cachedContentTokenCount",
                "cached_input_tokens",
                "cache_read_input_tokens",
                "cache_read_tokens",
            ]);
            let cache_read = raw_cached.min(raw_input);
            let ordinary_input = raw_input.saturating_sub(cache_read);
            let output = get_i64(&["candidatesTokenCount", "output_tokens", "completion_tokens"])
                + get_i64(&["thoughtsTokenCount"]);
            Some((ordinary_input, output, cache_read, 0))
        }
    }
}

fn extract_day(val: &Value, path: &Path) -> Option<String> {
    if let Some(ts) = val
        .get("timestamp")
        .or_else(|| val.get("created_at"))
        .or_else(|| val.get("time"))
    {
        if let Some(s) = ts.as_str() {
            if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
                return Some(dt.with_timezone(&Utc).format("%Y-%m-%d").to_string());
            }
            if let Some(prefix) = s.get(..10)
                && chrono::NaiveDate::parse_from_str(prefix, "%Y-%m-%d").is_ok()
            {
                return Some(prefix.to_string());
            }
        } else if let Some(n) = ts.as_i64() {
            let secs = if n > 10_000_000_000 { n / 1000 } else { n };
            return Some(date_from_epoch_secs(secs));
        }
    }

    // Fallback: Codex stores sessions in sessions/YYYY/MM/DD/*.jsonl.
    let components: Vec<String> = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    for win in components.windows(3) {
        if win[0].len() == 4
            && win[1].len() == 2
            && win[2].len() == 2
            && win[0].chars().all(|c| c.is_ascii_digit())
            && win[1].chars().all(|c| c.is_ascii_digit())
            && win[2].chars().all(|c| c.is_ascii_digit())
        {
            return Some(format!("{}-{}-{}", win[0], win[1], win[2]));
        }
    }
    None
}

fn date_from_epoch_secs(secs: i64) -> String {
    Utc.timestamp_opt(secs, 0)
        .single()
        .unwrap_or_else(Utc::now)
        .format("%Y-%m-%d")
        .to_string()
}

// -------------------------------------------------------------------------
// Live quota probes & profile recommendation
// -------------------------------------------------------------------------

/// Safe, bounded-timeout (1200ms) provider quota probes + instant Codex JSONL reader with cached SQLite fallback.
pub fn fetch_live_quotas(cfg: &T0Config, store: &Store) -> Vec<QuotaStatus> {
    let mut results = Vec::new();
    let mut probed_keys = HashSet::new();
    let mut codex_cache: HashMap<PathBuf, Option<CodexQuotaSnapshot>> = HashMap::new();
    let mut agy_available: Option<bool> = None;

    for profile in &cfg.profiles {
        let provider = profile.provider.to_ascii_lowercase();
        if provider == "agy" || provider == "antigravity" {
            let has_agy =
                *agy_available.get_or_insert_with(|| t0_core::detect::command_exists("agy"));
            if !has_agy {
                continue;
            }
            for q in probe_agy_quota(&profile.name, &provider, store) {
                probed_keys.insert((q.profile.clone(), q.provider.clone(), q.window_name.clone()));
                results.push(q);
            }
        } else if provider == "codex" {
            let Some(ref raw_home) = profile.home else {
                continue;
            };
            let sessions_dir = expand_tilde(raw_home).join("sessions");
            if !sessions_dir.exists() {
                continue;
            }
            let Some(newest) = find_newest_codex_jsonl(&sessions_dir) else {
                continue;
            };
            let canonical = fs::canonicalize(&newest).unwrap_or(newest);
            let snapshot = codex_cache
                .entry(canonical.clone())
                .or_insert_with(|| read_codex_quota_snapshot(&canonical));

            if let Some(snap) = snapshot {
                for w in &snap.windows {
                    if !snap.stale {
                        let _ = store.record_quota_at(
                            &profile.name,
                            "codex",
                            &w.window_name,
                            w.used_percent,
                            w.reset_at.as_deref(),
                            "codex_jsonl",
                            Some(snap.observed_at),
                        );
                    }
                    probed_keys.insert((
                        profile.name.clone(),
                        "codex".to_string(),
                        w.window_name.clone(),
                    ));
                    results.push(QuotaStatus {
                        profile: profile.name.clone(),
                        provider: "codex".to_string(),
                        window_name: w.window_name.clone(),
                        used_percent: w.used_percent,
                        reset_at: w.reset_at.clone(),
                        source: "codex_jsonl".to_string(),
                        guardrail: evaluate_quota_guardrail(w.used_percent),
                        stale: snap.stale,
                    });
                }
            }
        }
    }

    // Merge cached readings from SQLite for Claude, Codex, and any provider whose live probe failed.
    let now = Utc::now().timestamp();
    if let Ok(cached) = store.latest_quotas() {
        for r in cached {
            let key = (r.profile.clone(), r.provider.clone(), r.window_name.clone());
            if probed_keys.contains(&key) {
                continue;
            }
            let stale = now.saturating_sub(r.recorded_at) > STALE_QUOTA_SECS;
            results.push(QuotaStatus {
                profile: r.profile,
                provider: r.provider,
                window_name: r.window_name,
                used_percent: r.used_percent,
                reset_at: r.reset_at,
                source: r.source,
                guardrail: evaluate_quota_guardrail(r.used_percent),
                stale,
            });
        }
    }

    results
}

fn probe_agy_quota(profile: &str, provider: &str, store: &Store) -> Vec<QuotaStatus> {
    let Some(stdout) =
        run_command_bounded("agy", &["usage", "--output-format", "json"], PROBE_TIMEOUT)
    else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&stdout) else {
        return Vec::new();
    };
    let mut out = Vec::new();

    if let Some(windows) = val.get("windows").and_then(Value::as_array) {
        for w in windows {
            let name = w
                .get("name")
                .or_else(|| w.get("window"))
                .and_then(Value::as_str)
                .unwrap_or("default");
            let used = w
                .get("used_percent")
                .or_else(|| w.get("usedPercent"))
                .and_then(Value::as_f64);
            if let Some(used_pct) = used {
                let reset_at = w
                    .get("reset_at")
                    .or_else(|| w.get("resetAt"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let _ = store.record_quota(
                    profile,
                    provider,
                    name,
                    used_pct,
                    reset_at.as_deref(),
                    "agy_cli",
                );
                out.push(QuotaStatus {
                    profile: profile.to_string(),
                    provider: provider.to_string(),
                    window_name: name.to_string(),
                    used_percent: used_pct,
                    reset_at,
                    source: "agy_cli".to_string(),
                    guardrail: evaluate_quota_guardrail(used_pct),
                    stale: false,
                });
            }
        }
    } else if let Some(used_pct) = val
        .get("used_percent")
        .or_else(|| val.get("usedPercent"))
        .and_then(Value::as_f64)
    {
        let reset_at = val
            .get("reset_at")
            .or_else(|| val.get("resetAt"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let _ = store.record_quota(
            profile,
            provider,
            "default",
            used_pct,
            reset_at.as_deref(),
            "agy_cli",
        );
        out.push(QuotaStatus {
            profile: profile.to_string(),
            provider: provider.to_string(),
            window_name: "default".to_string(),
            used_percent: used_pct,
            reset_at,
            source: "agy_cli".to_string(),
            guardrail: evaluate_quota_guardrail(used_pct),
            stale: false,
        });
    }

    out
}

fn run_command_bounded(bin: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let stdout = child.stdout.take();
    let reader_handle = stdout.map(|out| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = out.take(256 * 1024).read_to_end(&mut buf);
            buf
        })
    });

    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let bytes = reader_handle
                    .and_then(|h| h.join().ok())
                    .unwrap_or_default();
                if !status.success() {
                    return None;
                }
                return String::from_utf8(bytes).ok();
            }
            Ok(None) => {
                if start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Recommends the best profile for `provider` that is NOT paused (>= 95% quota),
/// preferring `Ok` over `Warn` and picking the lowest maximum quota utilization.
pub fn recommend_next_profile<'a>(
    provider: &str,
    profiles: &'a [ProfileConfig],
    quotas: &[QuotaStatus],
) -> Option<&'a ProfileConfig> {
    let target = provider.to_ascii_lowercase();
    let now = Utc::now().timestamp();
    let mut best_measured: Option<(&'a ProfileConfig, f64)> = None;
    let mut first_unmeasured: Option<&'a ProfileConfig> = None;

    for profile in profiles {
        if profile.provider.to_ascii_lowercase() != target {
            continue;
        }
        let matching: Vec<&QuotaStatus> = quotas
            .iter()
            .filter(|q| {
                q.profile == profile.name
                    && q.provider.to_ascii_lowercase() == target
                    && !q.stale
                    && q.used_percent.is_finite()
                    && !quota_reset_is_in_past(q.reset_at.as_deref(), now)
            })
            .collect();

        if matching.is_empty() {
            if first_unmeasured.is_none() {
                first_unmeasured = Some(profile);
            }
            continue;
        }

        let max_used = matching
            .iter()
            .map(|q| q.used_percent)
            .fold(0.0_f64, f64::max);

        if evaluate_quota_guardrail(max_used) == GuardrailLevel::Pause {
            continue;
        }

        match best_measured {
            None => best_measured = Some((profile, max_used)),
            Some((_, best_used)) if max_used < best_used => {
                best_measured = Some((profile, max_used))
            }
            _ => {}
        }
    }

    best_measured.map(|(p, _)| p).or(first_unmeasured)
}

/// Recommends the best profile for `provider` that is NOT paused by either live quota
/// (`>= 95%`, ignoring stale or expired windows) OR evaluated profile guardrails
/// (such as `daily_token_budget` >= 95% / exhausted / `Some(0)`).
/// Prefers `Allow` over `Warn`, and picks the lowest maximum quota utilization.
pub fn recommend_next_profile_guarded<'a>(
    provider: &str,
    profiles: &'a [ProfileConfig],
    quotas: &[QuotaStatus],
    analytics: &[ProfileAnalytics],
) -> Option<&'a ProfileConfig> {
    let target = provider.to_ascii_lowercase();
    let now = Utc::now().timestamp();
    let mut best_ok_measured: Option<(&'a ProfileConfig, f64)> = None;
    let mut first_ok_unmeasured: Option<&'a ProfileConfig> = None;
    let mut best_warn_measured: Option<(&'a ProfileConfig, f64)> = None;
    let mut first_warn_unmeasured: Option<&'a ProfileConfig> = None;

    for profile in profiles {
        if profile.provider.to_ascii_lowercase() != target {
            continue;
        }
        let guardrail = analytics
            .iter()
            .find(|a| a.profile == profile.name)
            .map(|a| &a.guardrail);
        if matches!(guardrail, Some(GuardrailDecision::Pause(_)))
            || (guardrail.is_none() && profile.daily_token_budget == Some(0))
        {
            continue;
        }
        let guardrail_is_warn = matches!(guardrail, Some(GuardrailDecision::Warn(_)));

        let matching: Vec<&QuotaStatus> = quotas
            .iter()
            .filter(|q| {
                q.profile == profile.name
                    && q.provider.to_ascii_lowercase() == target
                    && !q.stale
                    && q.used_percent.is_finite()
                    && !quota_reset_is_in_past(q.reset_at.as_deref(), now)
            })
            .collect();

        if matching.is_empty() {
            if guardrail_is_warn {
                if first_warn_unmeasured.is_none() {
                    first_warn_unmeasured = Some(profile);
                }
            } else if first_ok_unmeasured.is_none() {
                first_ok_unmeasured = Some(profile);
            }
            continue;
        }

        let max_used = matching
            .iter()
            .map(|q| q.used_percent)
            .fold(0.0_f64, f64::max);

        let quota_level = evaluate_quota_guardrail(max_used);
        if quota_level == GuardrailLevel::Pause {
            continue;
        }

        if quota_level == GuardrailLevel::Warn || guardrail_is_warn {
            match best_warn_measured {
                None => best_warn_measured = Some((profile, max_used)),
                Some((_, best_used)) if max_used < best_used => {
                    best_warn_measured = Some((profile, max_used))
                }
                _ => {}
            }
        } else {
            match best_ok_measured {
                None => best_ok_measured = Some((profile, max_used)),
                Some((_, best_used)) if max_used < best_used => {
                    best_ok_measured = Some((profile, max_used))
                }
                _ => {}
            }
        }
    }

    best_ok_measured
        .map(|(p, _)| p)
        .or(first_ok_unmeasured)
        .or(best_warn_measured.map(|(p, _)| p))
        .or(first_warn_unmeasured)
}

#[derive(Debug, Clone)]
struct CodexQuotaWindow {
    window_name: String,
    used_percent: f64,
    reset_at: Option<String>,
}

#[derive(Debug, Clone)]
struct CodexQuotaSnapshot {
    windows: Vec<CodexQuotaWindow>,
    stale: bool,
    observed_at: i64,
}

fn find_newest_codex_jsonl(sessions_dir: &Path) -> Option<PathBuf> {
    let mut best: Option<(SystemTime, PathBuf)> = None;
    walk_newest_jsonl(sessions_dir, &mut best);
    best.map(|(_, path)| path)
}

fn walk_newest_jsonl(dir: &Path, best: &mut Option<(SystemTime, PathBuf)>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            walk_newest_jsonl(&path, best);
        } else if ft.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("jsonl"))
                .unwrap_or(false)
            && let Ok(meta) = entry.metadata()
            && let Ok(mtime) = meta.modified()
        {
            match best {
                Some((best_t, best_p))
                    if mtime < *best_t || (mtime == *best_t && path <= *best_p) => {}
                _ => *best = Some((mtime, path)),
            }
        }
    }
}

fn read_codex_quota_snapshot(path: &Path) -> Option<CodexQuotaSnapshot> {
    let mut file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    let file_len = meta.len();
    let skip = file_len.saturating_sub(CODEX_QUOTA_TAIL_BYTES);
    if skip > 0 {
        file.seek(SeekFrom::Start(skip)).ok()?;
    }

    let mut buf = Vec::new();
    file.take(CODEX_QUOTA_TAIL_BYTES)
        .read_to_end(&mut buf)
        .ok()?;
    let text = String::from_utf8_lossy(&buf);
    let slice = if skip > 0 {
        text.find('\n').map(|pos| &text[pos + 1..]).unwrap_or("")
    } else {
        text.as_ref()
    };

    let file_mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    for line in slice.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(payload) = val.get("payload").and_then(Value::as_object) else {
            continue;
        };
        if payload.get("type").and_then(Value::as_str) != Some("token_count") {
            continue;
        }
        let Some(rate_limits) = payload.get("rate_limits").and_then(Value::as_object) else {
            continue;
        };
        let Some(primary_obj) = rate_limits.get("primary").and_then(Value::as_object) else {
            continue;
        };
        let Some(primary) = parse_codex_rate_limit_window(primary_obj) else {
            continue;
        };

        let mut windows = vec![primary];
        if let Some(secondary_obj) = rate_limits.get("secondary").and_then(Value::as_object)
            && let Some(secondary) = parse_codex_rate_limit_window(secondary_obj)
        {
            windows.push(secondary);
        }

        let observed_at = parse_event_timestamp_secs(&val).unwrap_or(file_mtime_secs);
        let stale = Utc::now().timestamp().saturating_sub(observed_at) > STALE_QUOTA_SECS;

        return Some(CodexQuotaSnapshot {
            windows,
            stale,
            observed_at,
        });
    }

    None
}

fn parse_codex_rate_limit_window(obj: &serde_json::Map<String, Value>) -> Option<CodexQuotaWindow> {
    let raw_used = obj.get("used_percent").and_then(Value::as_f64)?;
    if !raw_used.is_finite() {
        return None;
    }
    let used_percent = raw_used.clamp(0.0, 100.0);
    let window_minutes = obj.get("window_minutes").and_then(Value::as_u64)?;
    let window_name = format_codex_window_name(window_minutes);
    let reset_at = obj
        .get("resets_at")
        .and_then(Value::as_i64)
        .and_then(|secs| DateTime::from_timestamp(secs, 0))
        .map(|dt| dt.to_rfc3339());
    Some(CodexQuotaWindow {
        window_name,
        used_percent,
        reset_at,
    })
}

fn format_codex_window_name(window_minutes: u64) -> String {
    match window_minutes {
        300 => "5h".to_string(),
        10080 => "7d".to_string(),
        m if m > 0 && m % 1440 == 0 => format!("{}d", m / 1440),
        m if m > 0 && m % 60 == 0 => format!("{}h", m / 60),
        m => format!("{m}m"),
    }
}

fn parse_event_timestamp_secs(val: &Value) -> Option<i64> {
    let ts = val
        .get("timestamp")
        .or_else(|| val.get("created_at"))
        .or_else(|| val.get("time"))?;
    if let Some(s) = ts.as_str() {
        return DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|dt| dt.timestamp());
    }
    ts.as_i64()
        .map(|n| if n > 10_000_000_000 { n / 1000 } else { n })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use t0_core::{GeneralConfig, HooksConfig, ServerConfig};

    fn make_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "t0-agents-usage-{label}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn test_incremental_jsonl_checkpoint_does_not_double_count() {
        let root = make_temp_dir("checkpoint");
        let claude_home = root.join(".claude");
        let proj_dir = claude_home.join("projects").join("demo");
        fs::create_dir_all(&proj_dir).unwrap();
        let session_file = proj_dir.join("session.jsonl");

        let today = Utc::now().format("%Y-%m-%d").to_string();
        let line1 = format!(
            r#"{{"timestamp":"{today}T10:00:00Z","message":{{"role":"assistant","usage":{{"input_tokens":100,"output_tokens":40,"cache_read_input_tokens":20,"cache_creation_input_tokens":5}}}}}}"#
        );
        let line2 = format!(
            r#"{{"timestamp":"{today}T10:01:00Z","message":{{"role":"assistant","usage":{{"input_tokens":200,"output_tokens":60,"cache_read_input_tokens":30,"cache_creation_input_tokens":10}}}}}}"#
        );
        fs::write(&session_file, format!("{line1}\n{line2}\n")).unwrap();

        let cfg = T0Config {
            general: GeneralConfig::default(),
            server: ServerConfig::default(),
            hooks: HooksConfig::default(),
            telegram: Default::default(),
            hosts: BTreeMap::new(),
            projects: Vec::new(),
            profiles: vec![ProfileConfig {
                key: "1".into(),
                group: "CLAUDE".into(),
                name: "claude".into(),
                provider: "claude".into(),
                shell_command: "claude".into(),
                spawn_args: vec!["claude".into()],
                home: Some(claude_home.to_string_lossy().to_string()),
                env: BTreeMap::new(),
                access_mode: Default::default(),
                billing_mode: Default::default(),
                daily_token_budget: None,
            }],
            shells: Vec::new(),
        };

        let store = Store::open_in_memory().expect("open store");

        // First scan reads lines 1 and 2.
        let s1 = scan_all_profiles(&cfg, &store).expect("first scan");
        assert_eq!(s1.lines_processed, 2);
        assert_eq!(s1.input_tokens, 300);
        assert_eq!(s1.output_tokens, 100);
        assert_eq!(s1.cache_read_tokens, 50);
        assert_eq!(s1.cache_write_tokens, 15);

        // Immediate re-scan with no appended bytes MUST count zero new tokens.
        let s2 = scan_all_profiles(&cfg, &store).expect("second scan");
        assert_eq!(s2.lines_processed, 0);
        assert_eq!(s2.input_tokens, 0);
        assert_eq!(s2.output_tokens, 0);

        // Append line 3 and scan again: MUST count ONLY the delta from line 3.
        let line3 = format!(
            r#"{{"timestamp":"{today}T10:02:00Z","message":{{"role":"assistant","usage":{{"input_tokens":50,"output_tokens":25,"cache_read_input_tokens":10,"cache_creation_input_tokens":2}}}}}}"#
        );
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&session_file)
            .unwrap();
        writeln!(f, "{line3}").unwrap();
        drop(f);

        let s3 = scan_all_profiles(&cfg, &store).expect("third scan");
        assert_eq!(s3.lines_processed, 1);
        assert_eq!(s3.input_tokens, 50);
        assert_eq!(s3.output_tokens, 25);
        assert_eq!(s3.cache_read_tokens, 10);
        assert_eq!(s3.cache_write_tokens, 2);

        // SQLite daily aggregate MUST equal exact sum (lines 1 + 2 + 3) with zero double counting.
        let daily = store.list_usage_daily(7).expect("list daily");
        assert_eq!(daily.len(), 1);
        assert_eq!(daily[0].input_tokens, 350);
        assert_eq!(daily[0].output_tokens, 125);
        assert_eq!(daily[0].cache_read_tokens, 60);
        assert_eq!(daily[0].cache_write_tokens, 17);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_quota_guardrail_thresholds_80_warn_95_pause() {
        assert_eq!(evaluate_quota_guardrail(0.0), GuardrailLevel::Ok);
        assert_eq!(evaluate_quota_guardrail(79.99), GuardrailLevel::Ok);
        assert_eq!(evaluate_quota_guardrail(80.0), GuardrailLevel::Warn);
        assert_eq!(evaluate_quota_guardrail(94.99), GuardrailLevel::Warn);
        assert_eq!(evaluate_quota_guardrail(95.0), GuardrailLevel::Pause);
        assert_eq!(evaluate_quota_guardrail(100.0), GuardrailLevel::Pause);

        let profiles = vec![
            ProfileConfig {
                key: "1".into(),
                group: "CODEX".into(),
                name: "codex-a".into(),
                provider: "codex".into(),
                shell_command: "codex-a".into(),
                spawn_args: vec!["codex-a".into()],
                home: None,
                env: BTreeMap::new(),
                access_mode: Default::default(),
                billing_mode: Default::default(),
                daily_token_budget: None,
            },
            ProfileConfig {
                key: "2".into(),
                group: "CODEX".into(),
                name: "codex-b".into(),
                provider: "codex".into(),
                shell_command: "codex-b".into(),
                spawn_args: vec!["codex-b".into()],
                home: None,
                env: BTreeMap::new(),
                access_mode: Default::default(),
                billing_mode: Default::default(),
                daily_token_budget: None,
            },
            ProfileConfig {
                key: "3".into(),
                group: "CODEX".into(),
                name: "codex-c".into(),
                provider: "codex".into(),
                shell_command: "codex-c".into(),
                spawn_args: vec!["codex-c".into()],
                home: None,
                env: BTreeMap::new(),
                access_mode: Default::default(),
                billing_mode: Default::default(),
                daily_token_budget: None,
            },
        ];

        let quotas = vec![
            QuotaStatus {
                profile: "codex-a".into(),
                provider: "codex".into(),
                window_name: "5h".into(),
                used_percent: 96.0,
                reset_at: None,
                source: "test".into(),
                guardrail: GuardrailLevel::Pause,
                stale: false,
            },
            QuotaStatus {
                profile: "codex-b".into(),
                provider: "codex".into(),
                window_name: "5h".into(),
                used_percent: 82.0,
                reset_at: None,
                source: "test".into(),
                guardrail: GuardrailLevel::Warn,
                stale: false,
            },
            QuotaStatus {
                profile: "codex-c".into(),
                provider: "codex".into(),
                window_name: "5h".into(),
                used_percent: 40.0,
                reset_at: None,
                source: "test".into(),
                guardrail: GuardrailLevel::Ok,
                stale: false,
            },
        ];

        let chosen = recommend_next_profile("codex", &profiles, &quotas).expect("recommended");
        assert_eq!(chosen.name, "codex-c");

        // When all profiles are paused (>= 95%), recommendation returns None.
        let all_paused: Vec<QuotaStatus> = profiles
            .iter()
            .map(|p| QuotaStatus {
                profile: p.name.clone(),
                provider: "codex".into(),
                window_name: "5h".into(),
                used_percent: 98.0,
                reset_at: None,
                source: "test".into(),
                guardrail: GuardrailLevel::Pause,
                stale: false,
            })
            .collect();
        assert!(recommend_next_profile("codex", &profiles, &all_paused).is_none());
    }

    #[test]
    fn test_canonical_path_dedupes_shared_sessions_across_profiles() {
        let root = make_temp_dir("dedupe");
        let shared_home = root.join(".codex");
        let sessions_dir = shared_home
            .join("sessions")
            .join("2026")
            .join("12")
            .join("28");
        fs::create_dir_all(&sessions_dir).unwrap();
        let session_file = sessions_dir.join("rollout-demo.jsonl");

        let today = Utc::now().format("%Y-%m-%d").to_string();
        let line = format!(
            r#"{{"timestamp":"{today}T10:00:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"last_token_usage":{{"input_tokens":120,"output_tokens":30,"cached_input_tokens":10}}}}}}}}"#
        );
        fs::write(&session_file, format!("{line}\n")).unwrap();

        // Point two distinct profile entries at the exact same canonical path via a relative dot segment.
        let aliased_home = shared_home.join("sessions").join("..");
        let cfg = T0Config {
            general: GeneralConfig::default(),
            server: ServerConfig::default(),
            hooks: HooksConfig::default(),
            telegram: Default::default(),
            hosts: BTreeMap::new(),
            projects: Vec::new(),
            profiles: vec![
                ProfileConfig {
                    key: "1".into(),
                    group: "CODEX".into(),
                    name: "codex".into(),
                    provider: "codex".into(),
                    shell_command: "codex".into(),
                    spawn_args: vec!["codex".into()],
                    home: Some(shared_home.to_string_lossy().to_string()),
                    env: BTreeMap::new(),
                    access_mode: Default::default(),
                    billing_mode: Default::default(),
                    daily_token_budget: None,
                },
                ProfileConfig {
                    key: "2".into(),
                    group: "CODEX".into(),
                    name: "codex-plus".into(),
                    provider: "codex".into(),
                    shell_command: "codex-plus".into(),
                    spawn_args: vec!["codex-plus".into()],
                    home: Some(aliased_home.to_string_lossy().to_string()),
                    env: BTreeMap::new(),
                    access_mode: Default::default(),
                    billing_mode: Default::default(),
                    daily_token_budget: None,
                },
            ],
            shells: Vec::new(),
        };

        let store = Store::open_in_memory().expect("open store");
        let summary = scan_all_profiles(&cfg, &store).expect("scan shared profiles");

        assert_eq!(summary.files_scanned, 1);
        assert_eq!(summary.lines_processed, 1);
        assert_eq!(summary.input_tokens, 110);
        assert_eq!(summary.output_tokens, 30);
        assert_eq!(summary.cache_read_tokens, 10);

        let daily = store.list_usage_daily(7).expect("list daily");
        assert_eq!(daily.len(), 1);
        assert_eq!(daily[0].input_tokens, 110);
        assert_eq!(daily[0].output_tokens, 30);
        assert_eq!(daily[0].cache_read_tokens, 10);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_extract_day_handles_multibyte_utf8_without_panicking() {
        let val = serde_json::json!({ "timestamp": "2026-12-€" });
        assert_eq!(extract_day(&val, Path::new("session.jsonl")), None);
        let valid = serde_json::json!({ "timestamp": "2026-12-28T00:00:00" });
        assert_eq!(
            extract_day(&valid, Path::new("session.jsonl")).as_deref(),
            Some("2026-12-28")
        );
    }

    #[test]
    fn test_codex_jsonl_rate_limits_extracted_accurately() {
        let root = make_temp_dir("codex-quota");
        let codex_home = root.join(".codex");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("12")
            .join("28");
        fs::create_dir_all(&sessions_dir).unwrap();

        let now_rfc = Utc::now().to_rfc3339();
        let expected_reset = DateTime::from_timestamp(1_799_028_003, 0)
            .unwrap()
            .to_rfc3339();

        // Case 1: primary only (secondary: null)
        let session_file = sessions_dir.join("rollout-001.jsonl");
        let primary_only = format!(
            r#"{{"timestamp":"{now_rfc}","type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"limit_id":"codex","primary":{{"used_percent":7.0,"window_minutes":10080,"resets_at":1799028003}},"secondary":null}}}}}}"#
        );
        fs::write(&session_file, format!("{primary_only}\n")).unwrap();

        let cfg = T0Config {
            general: GeneralConfig::default(),
            server: ServerConfig::default(),
            hooks: HooksConfig::default(),
            telegram: Default::default(),
            hosts: BTreeMap::new(),
            projects: Vec::new(),
            profiles: vec![ProfileConfig {
                key: "1".into(),
                group: "CODEX".into(),
                name: "codex-work".into(),
                provider: "codex".into(),
                shell_command: "codex".into(),
                spawn_args: vec!["codex".into()],
                home: Some(codex_home.to_string_lossy().to_string()),
                env: BTreeMap::new(),
                access_mode: Default::default(),
                billing_mode: Default::default(),
                daily_token_budget: None,
            }],
            shells: Vec::new(),
        };

        let store = Store::open_in_memory().expect("open store");
        let quotas = fetch_live_quotas(&cfg, &store);
        assert_eq!(quotas.len(), 1);
        assert_eq!(quotas[0].profile, "codex-work");
        assert_eq!(quotas[0].provider, "codex");
        assert_eq!(quotas[0].window_name, "7d");
        assert!((quotas[0].used_percent - 7.0).abs() < f64::EPSILON);
        assert_eq!(quotas[0].reset_at.as_deref(), Some(expected_reset.as_str()));
        assert_eq!(quotas[0].source, "codex_jsonl");
        assert_eq!(quotas[0].guardrail, GuardrailLevel::Ok);
        assert!(!quotas[0].stale);

        // Case 2: append newer event with both primary and secondary (82.5%, 300 -> "5h" -> Warn).
        let with_secondary = format!(
            r#"{{"timestamp":"{now_rfc}","type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"limit_id":"codex","primary":{{"used_percent":7.0,"window_minutes":10080,"resets_at":1799028003}},"secondary":{{"used_percent":82.5,"window_minutes":300,"resets_at":1799029000}}}}}}}}"#
        );
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&session_file)
            .unwrap();
        writeln!(f, "{with_secondary}").unwrap();
        drop(f);

        let quotas2 = fetch_live_quotas(&cfg, &store);
        assert_eq!(quotas2.len(), 2);
        let p = quotas2.iter().find(|q| q.window_name == "7d").unwrap();
        assert!((p.used_percent - 7.0).abs() < f64::EPSILON);
        assert_eq!(p.guardrail, GuardrailLevel::Ok);

        let s = quotas2.iter().find(|q| q.window_name == "5h").unwrap();
        assert!((s.used_percent - 82.5).abs() < f64::EPSILON);
        assert_eq!(s.guardrail, GuardrailLevel::Warn);
        assert!(!s.stale);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_stale_codex_jsonl_quota_is_not_cached_as_fresh_in_store() {
        let root = make_temp_dir("codex-stale-quota");
        let codex_home = root.join(".codex");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("12")
            .join("28");
        fs::create_dir_all(&sessions_dir).unwrap();

        let stale_ts = (Utc::now() - chrono::Duration::hours(2)).to_rfc3339();
        let session_file = sessions_dir.join("rollout-stale.jsonl");
        let stale_line = format!(
            r#"{{"timestamp":"{stale_ts}","type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"limit_id":"codex","primary":{{"used_percent":42.0,"window_minutes":300,"resets_at":1799028003}}}}}}}}"#
        );
        fs::write(&session_file, format!("{stale_line}\n")).unwrap();

        let cfg = T0Config {
            general: GeneralConfig::default(),
            server: ServerConfig::default(),
            hooks: HooksConfig::default(),
            telegram: Default::default(),
            hosts: BTreeMap::new(),
            projects: Vec::new(),
            profiles: vec![ProfileConfig {
                key: "1".into(),
                group: "CODEX".into(),
                name: "codex-stale".into(),
                provider: "codex".into(),
                shell_command: "codex".into(),
                spawn_args: vec!["codex".into()],
                home: Some(codex_home.to_string_lossy().to_string()),
                env: BTreeMap::new(),
                access_mode: Default::default(),
                billing_mode: Default::default(),
                daily_token_budget: None,
            }],
            shells: Vec::new(),
        };

        let store = Store::open_in_memory().expect("open store");
        let quotas = fetch_live_quotas(&cfg, &store);
        assert_eq!(quotas.len(), 1);
        assert!(quotas[0].stale);
        assert!(
            store.latest_quotas().unwrap().is_empty(),
            "stale quota reading must not be persisted with fresh recorded_at"
        );

        let _ = fs::remove_dir_all(&root);
    }

    fn test_profile(
        name: &str,
        provider: &str,
        billing_mode: BillingMode,
        daily_token_budget: Option<u64>,
    ) -> ProfileConfig {
        ProfileConfig {
            key: "1".into(),
            group: provider.to_ascii_uppercase(),
            name: name.into(),
            provider: provider.into(),
            shell_command: name.into(),
            spawn_args: vec![name.into()],
            home: None,
            env: BTreeMap::new(),
            access_mode: Default::default(),
            billing_mode,
            daily_token_budget,
        }
    }

    #[test]
    fn test_canonical_codex_and_claude_token_normalization() {
        // Codex: ordinary_input = input - cached, output does NOT double-count reasoning_output_tokens, cache_write = 0.
        let codex_val = serde_json::json!({
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "last_token_usage": {
                        "input_tokens": 120,
                        "cached_input_tokens": 10,
                        "output_tokens": 50,
                        "reasoning_output_tokens": 20
                    }
                }
            }
        });
        assert_eq!(
            extract_token_usage("codex", &codex_val),
            Some((110, 50, 10, 0))
        );

        // Codex saturates if cached_input_tokens > input_tokens.
        let codex_clamped = serde_json::json!({
            "usage": {
                "input_tokens": 100,
                "cached_input_tokens": 150,
                "output_tokens": 10
            }
        });
        assert_eq!(
            extract_token_usage("codex", &codex_clamped),
            Some((0, 10, 100, 0))
        );

        // Claude preserves Anthropic semantics unchanged.
        let claude_val = serde_json::json!({
            "message": {
                "usage": {
                    "input_tokens": 120,
                    "output_tokens": 40,
                    "cache_read_input_tokens": 30,
                    "cache_creation_input_tokens": 15
                }
            }
        });
        assert_eq!(
            extract_token_usage("claude", &claude_val),
            Some((120, 40, 30, 15))
        );

        // Gemini / agy subtracts cachedContentTokenCount and sums candidates + thoughts.
        let agy_val = serde_json::json!({
            "usageMetadata": {
                "promptTokenCount": 200,
                "cachedContentTokenCount": 50,
                "candidatesTokenCount": 60,
                "thoughtsTokenCount": 15
            }
        });
        assert_eq!(extract_token_usage("agy", &agy_val), Some((150, 75, 50, 0)));

        // Accounting migration v2 resets stale unversioned rows and re-scans canonically.
        let root = make_temp_dir("v2-migration");
        let codex_home = root.join(".codex");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("12")
            .join("29");
        fs::create_dir_all(&sessions_dir).unwrap();
        let today = Utc::now().format("%Y-%m-%d").to_string();
        let line = format!(
            r#"{{"timestamp":"{today}T01:00:00Z","type":"event_msg","payload":{{"type":"token_count","info":{{"last_token_usage":{{"input_tokens":120,"cached_input_tokens":10,"output_tokens":50,"reasoning_output_tokens":20}}}}}}}}"#
        );
        fs::write(sessions_dir.join("rollout.jsonl"), format!("{line}\n")).unwrap();

        let store = Store::open_in_memory().unwrap();
        // Seed stale v1 daily data that would otherwise remain inflated.
        store
            .add_usage_daily(&today, "codex", "codex", 999, 999, 0, 0)
            .unwrap();
        let cfg = T0Config {
            general: GeneralConfig::default(),
            server: ServerConfig::default(),
            hooks: HooksConfig::default(),
            telegram: Default::default(),
            hosts: BTreeMap::new(),
            projects: Vec::new(),
            profiles: vec![ProfileConfig {
                home: Some(codex_home.to_string_lossy().to_string()),
                ..test_profile("codex", "codex", BillingMode::Auto, None)
            }],
            shells: Vec::new(),
        };

        let summary = scan_all_profiles(&cfg, &store).unwrap();
        assert_eq!(summary.input_tokens, 110);
        assert_eq!(summary.output_tokens, 50);
        assert_eq!(summary.cache_read_tokens, 10);
        assert_eq!(
            store
                .get_meta("usage_accounting_version")
                .unwrap()
                .as_deref(),
            Some("2")
        );
        let daily = store.list_usage_daily(7).unwrap();
        assert_eq!(daily.len(), 1);
        assert_eq!(daily[0].input_tokens, 110);
        assert_eq!(daily[0].output_tokens, 50);
        assert_eq!(daily[0].cache_read_tokens, 10);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_usage_analytics_14_day_buckets_and_weighted_cache_ratio() {
        let today_date = Utc::now().date_naive();
        let today = today_date.format("%Y-%m-%d").to_string();
        let five_days_ago = (today_date - chrono::Duration::days(5))
            .format("%Y-%m-%d")
            .to_string();
        let oldest_in_window = (today_date - chrono::Duration::days(13))
            .format("%Y-%m-%d")
            .to_string();
        let outside_window = (today_date - chrono::Duration::days(14))
            .format("%Y-%m-%d")
            .to_string();

        let cfg = T0Config {
            general: GeneralConfig::default(),
            server: ServerConfig::default(),
            hooks: HooksConfig::default(),
            telegram: Default::default(),
            hosts: BTreeMap::new(),
            projects: Vec::new(),
            profiles: vec![
                test_profile("claude", "claude", BillingMode::ApiKey, Some(1000)),
                test_profile("codex", "codex", BillingMode::Subscription, Some(0)),
            ],
            shells: Vec::new(),
        };

        let daily = vec![
            // Outside 14-day window: must be ignored.
            UsageDailyRecord {
                day: outside_window,
                profile: "claude".into(),
                provider: "claude".into(),
                input_tokens: 5000,
                output_tokens: 5000,
                cache_read_tokens: 5000,
                cache_write_tokens: 0,
            },
            // Day [0]: 13 days ago.
            UsageDailyRecord {
                day: oldest_in_window.clone(),
                profile: "claude".into(),
                provider: "claude".into(),
                input_tokens: 900,
                output_tokens: 50,
                cache_read_tokens: 100,
                cache_write_tokens: 25,
            },
            // Day [8]: 5 days ago.
            UsageDailyRecord {
                day: five_days_ago.clone(),
                profile: "codex".into(),
                provider: "codex".into(),
                input_tokens: 200,
                output_tokens: 50,
                cache_read_tokens: 300,
                cache_write_tokens: 0,
            },
            // Day [13]: today (small input, high cache hit ratio -> tests weighted vs unweighted!).
            UsageDailyRecord {
                day: today.clone(),
                profile: "claude".into(),
                provider: "claude".into(),
                input_tokens: 10,
                output_tokens: 200,
                cache_read_tokens: 90,
                cache_write_tokens: 40,
            },
        ];

        let analytics = compute_usage_analytics(&cfg, &daily, &[]);
        assert_eq!(analytics.days[0], oldest_in_window);
        assert_eq!(analytics.days[13], today);

        // Day [0]: fresh = 900+50+25 = 975, processed = 1075
        assert_eq!(analytics.daily_tokens[0], 975);
        assert_eq!(analytics.processed_tokens[0], 1075);
        // Day [8]: fresh = 200+50+0 = 250, processed = 550
        assert_eq!(analytics.daily_tokens[8], 250);
        assert_eq!(analytics.processed_tokens[8], 550);
        // Day [13]: fresh = 10+200+40 = 250, processed = 340
        assert_eq!(analytics.daily_tokens[13], 250);
        assert_eq!(analytics.processed_tokens[13], 340);
        assert_eq!(analytics.today_tokens, 250);

        // Weighted global ratio = (100 + 300 + 90) / (900 + 200 + 10 + 100 + 300 + 90) = 490 / 1600
        let global_ratio = analytics.cache_hit_ratio.unwrap();
        assert!((global_ratio - (490.0 / 1600.0)).abs() < 1e-9);

        let claude_p = &analytics.profiles[0];
        assert_eq!(claude_p.today_tokens, 250);
        assert_eq!(claude_p.today_processed_tokens, 340);
        // Claude weighted 14d ratio = (100 + 90) / (900 + 10 + 100 + 90) = 190 / 1100 (NOT (0.1 + 0.9)/2 = 0.5!)
        assert!((claude_p.cache_hit_ratio.unwrap() - (190.0 / 1100.0)).abs() < 1e-9);
        assert!((claude_p.today_cache_hit_ratio.unwrap() - 0.9).abs() < 1e-9);
        assert!((claude_p.budget_used_pct.unwrap() - 25.0).abs() < 1e-9);
        assert_eq!(claude_p.guardrail, GuardrailDecision::Allow);

        // Budget Some(0) yields budget_used_pct == None and Pause guardrail.
        let codex_p = &analytics.profiles[1];
        assert_eq!(codex_p.budget_used_pct, None);
        assert_eq!(
            codex_p.guardrail,
            GuardrailDecision::Pause("daily_token_budget is 0".into())
        );
    }

    #[test]
    fn test_evaluate_profile_guardrail_quota_budget_enforcement_and_claude_bot_advisory() {
        let codex_profile = test_profile("codex", "codex", BillingMode::Auto, Some(1000));

        // Stale >= 95% quota is ignored.
        let stale_quota = vec![QuotaStatus {
            profile: "codex".into(),
            provider: "codex".into(),
            window_name: "5h".into(),
            used_percent: 99.0,
            reset_at: None,
            source: "test".into(),
            guardrail: GuardrailLevel::Pause,
            stale: true,
        }];
        assert_eq!(
            evaluate_profile_guardrail(&codex_profile, &stale_quota, 100, true, false),
            GuardrailDecision::Allow
        );

        // Non-stale 85% quota -> Warn naming window & %.
        let warn_quota = vec![QuotaStatus {
            profile: "codex".into(),
            provider: "codex".into(),
            window_name: "7d".into(),
            used_percent: 85.0,
            reset_at: None,
            source: "test".into(),
            guardrail: GuardrailLevel::Warn,
            stale: false,
        }];
        match evaluate_profile_guardrail(&codex_profile, &warn_quota, 100, true, false) {
            GuardrailDecision::Warn(msg) => {
                assert!(msg.contains("7d") && msg.contains("85.0%"));
            }
            other => panic!("expected Warn, got {other:?}"),
        }

        // Non-stale 96% quota -> Pause naming window & %, and !enforce downgrades to Warn.
        let pause_quota = vec![QuotaStatus {
            profile: "codex".into(),
            provider: "codex".into(),
            window_name: "5h".into(),
            used_percent: 96.5,
            reset_at: None,
            source: "test".into(),
            guardrail: GuardrailLevel::Pause,
            stale: false,
        }];
        match evaluate_profile_guardrail(&codex_profile, &pause_quota, 100, true, false) {
            GuardrailDecision::Pause(msg) => {
                assert!(msg.contains("5h") && msg.contains("96.5%"));
            }
            other => panic!("expected Pause, got {other:?}"),
        }
        match evaluate_profile_guardrail(&codex_profile, &pause_quota, 100, false, false) {
            GuardrailDecision::Warn(msg) => {
                assert!(msg.contains("5h") && msg.contains("guardrails disabled"));
            }
            other => panic!("expected downgraded Warn, got {other:?}"),
        }

        // Budget thresholds: 80% -> Warn, 100% -> Pause, Some(0) -> Pause("daily_token_budget is 0").
        assert!(matches!(
            evaluate_profile_guardrail(&codex_profile, &[], 800, true, false),
            GuardrailDecision::Warn(_)
        ));
        assert!(matches!(
            evaluate_profile_guardrail(&codex_profile, &[], 1000, true, false),
            GuardrailDecision::Pause(_)
        ));
        let zero_budget = test_profile("codex", "codex", BillingMode::Auto, Some(0));
        assert_eq!(
            evaluate_profile_guardrail(&zero_budget, &[], 0, true, false),
            GuardrailDecision::Pause("daily_token_budget is 0".into())
        );

        // Claude Subscription automated bot advisory:
        let claude_sub = test_profile("claude", "claude", BillingMode::Subscription, Some(1000));
        match evaluate_profile_guardrail(&claude_sub, &[], 100, true, true) {
            GuardrailDecision::Warn(msg) => {
                assert!(msg.contains("ANTHROPIC_API_KEY"));
                assert!(msg.contains("billing_mode = \"api_key\""));
            }
            other => panic!("expected advisory Warn, got {other:?}"),
        }
        // Interactive (is_automated_bot = false) does not warn.
        assert_eq!(
            evaluate_profile_guardrail(&claude_sub, &[], 100, true, false),
            GuardrailDecision::Allow
        );
        // ApiKey automated bot does not warn.
        let claude_api = test_profile("claude", "claude", BillingMode::ApiKey, Some(1000));
        assert_eq!(
            evaluate_profile_guardrail(&claude_api, &[], 100, true, true),
            GuardrailDecision::Allow
        );
        // Pause retains higher precedence over bot advisory.
        assert!(matches!(
            evaluate_profile_guardrail(&claude_sub, &[], 1000, true, true),
            GuardrailDecision::Pause(_)
        ));
    }

    #[test]
    fn test_daily_budget_guardrail_boundaries_and_overflow_safety() {
        let profile = test_profile("codex", "codex", BillingMode::Auto, Some(1000));

        assert_eq!(
            evaluate_profile_guardrail(&profile, &[], 790, true, false),
            GuardrailDecision::Allow
        );
        assert!(matches!(
            evaluate_profile_guardrail(&profile, &[], 800, true, false),
            GuardrailDecision::Warn(_)
        ));
        assert!(matches!(
            evaluate_profile_guardrail(&profile, &[], 949, true, false),
            GuardrailDecision::Warn(_)
        ));
        assert!(matches!(
            evaluate_profile_guardrail(&profile, &[], 950, true, false),
            GuardrailDecision::Pause(ref msg) if msg.contains("95.0%")
        ));
        assert!(matches!(
            evaluate_profile_guardrail(&profile, &[], 1000, true, false),
            GuardrailDecision::Pause(ref msg) if msg.contains("exhausted")
        ));
        // When enforce = false, 95% pauses downgrade to Warn.
        assert!(matches!(
            evaluate_profile_guardrail(&profile, &[], 950, false, false),
            GuardrailDecision::Warn(ref msg) if msg.contains("guardrails disabled")
        ));

        // Large u64 budgets must not overflow u64 multiplication.
        let huge = test_profile("codex", "codex", BillingMode::Auto, Some(u64::MAX));
        assert!(matches!(
            evaluate_profile_guardrail(&huge, &[], u64::MAX - 1, true, false),
            GuardrailDecision::Pause(_)
        ));
    }

    #[test]
    fn test_shared_canonical_home_dedupes_totals_and_warns_budgeted_profiles() {
        let root = make_temp_dir("shared-home-budget");
        let shared_home = root.join(".codex");
        fs::create_dir_all(&shared_home).unwrap();
        let aliased_home = shared_home.join("sessions").join("..");

        let mut p1 = test_profile("codex-a", "codex", BillingMode::Auto, Some(1000));
        p1.home = Some(shared_home.to_string_lossy().to_string());
        let mut p2 = test_profile("codex-b", "codex", BillingMode::Auto, Some(1000));
        p2.home = Some(aliased_home.to_string_lossy().to_string());

        let cfg = T0Config {
            general: GeneralConfig::default(),
            server: ServerConfig::default(),
            hooks: HooksConfig::default(),
            telegram: Default::default(),
            hosts: BTreeMap::new(),
            projects: Vec::new(),
            profiles: vec![p1, p2],
            shells: Vec::new(),
        };

        let today = Utc::now().format("%Y-%m-%d").to_string();
        // Deduplicated scan attributes today's 960 tokens to codex-a, leaving codex-b at 0.
        let daily = vec![UsageDailyRecord {
            day: today,
            profile: "codex-a".into(),
            provider: "codex".into(),
            input_tokens: 900,
            output_tokens: 60,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }];

        let analytics = compute_usage_analytics(&cfg, &daily, &[]);
        // Global today_tokens remains strictly deduplicated (960, not 1920).
        assert_eq!(analytics.today_tokens, 960);
        // Both budgeted profiles see Pause due to shared canonical home usage (960/1000 >= 95%).
        assert!(matches!(
            analytics.profiles[0].guardrail,
            GuardrailDecision::Pause(_)
        ));
        assert!(matches!(
            analytics.profiles[1].guardrail,
            GuardrailDecision::Pause(_)
        ));

        // When usage is below 80% (e.g. 100/1000), budgeted shared-home profiles emit Warn advisory.
        let low_daily = vec![UsageDailyRecord {
            day: Utc::now().format("%Y-%m-%d").to_string(),
            profile: "codex-a".into(),
            provider: "codex".into(),
            input_tokens: 100,
            output_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
        }];
        let low_analytics = compute_usage_analytics(&cfg, &low_daily, &[]);
        assert_eq!(low_analytics.today_tokens, 100);
        assert!(matches!(
            low_analytics.profiles[1].guardrail,
            GuardrailDecision::Warn(ref msg) if msg.contains("shared canonical home")
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_codex_quota_preserves_observed_at_and_ignores_past_reset_at() {
        let root = make_temp_dir("codex-observed-at");
        let codex_home = root.join(".codex");
        let sessions_dir = codex_home
            .join("sessions")
            .join("2026")
            .join("12")
            .join("29");
        fs::create_dir_all(&sessions_dir).unwrap();

        let observed_dt = Utc::now() - chrono::Duration::minutes(10);
        let observed_rfc = observed_dt.to_rfc3339();
        let future_reset = (Utc::now() + chrono::Duration::hours(2)).timestamp();
        let line = format!(
            r#"{{"timestamp":"{observed_rfc}","type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"limit_id":"codex","primary":{{"used_percent":45.0,"window_minutes":300,"resets_at":{future_reset}}}}}}}}}"#
        );
        fs::write(sessions_dir.join("rollout.jsonl"), format!("{line}\n")).unwrap();

        let mut profile = test_profile("codex-obs", "codex", BillingMode::Auto, None);
        profile.home = Some(codex_home.to_string_lossy().to_string());
        let cfg = T0Config {
            general: GeneralConfig::default(),
            server: ServerConfig::default(),
            hooks: HooksConfig::default(),
            telegram: Default::default(),
            hosts: BTreeMap::new(),
            projects: Vec::new(),
            profiles: vec![profile.clone()],
            shells: Vec::new(),
        };

        let store = Store::open_in_memory().unwrap();
        let _ = fetch_live_quotas(&cfg, &store);
        let _ = fetch_live_quotas(&cfg, &store);

        let cached = store.latest_quotas().unwrap();
        assert_eq!(cached.len(), 1);
        // recorded_at MUST reflect the original event timestamp (~10m ago), NOT Utc::now().
        assert!(
            (cached[0].recorded_at - observed_dt.timestamp()).abs() <= 1,
            "expected preserved observed_at {}, got {}",
            observed_dt.timestamp(),
            cached[0].recorded_at
        );

        // Past reset_at (RFC3339 and epoch) is ignored by evaluate_profile_guardrail.
        let past_rfc = (Utc::now() - chrono::Duration::seconds(60)).to_rfc3339();
        let past_epoch = (Utc::now() - chrono::Duration::seconds(60))
            .timestamp()
            .to_string();
        let expired_quotas = vec![
            QuotaStatus {
                profile: "codex-obs".into(),
                provider: "codex".into(),
                window_name: "5h".into(),
                used_percent: 99.0,
                reset_at: Some(past_rfc),
                source: "test".into(),
                guardrail: GuardrailLevel::Pause,
                stale: false,
            },
            QuotaStatus {
                profile: "codex-obs".into(),
                provider: "codex".into(),
                window_name: "7d".into(),
                used_percent: 99.0,
                reset_at: Some(past_epoch),
                source: "test".into(),
                guardrail: GuardrailLevel::Pause,
                stale: false,
            },
        ];
        assert_eq!(
            evaluate_profile_guardrail(&profile, &expired_quotas, 0, true, false),
            GuardrailDecision::Allow
        );

        // Unparseable reset_at is NOT ignored.
        let unparseable = vec![QuotaStatus {
            profile: "codex-obs".into(),
            provider: "codex".into(),
            window_name: "5h".into(),
            used_percent: 98.0,
            reset_at: Some("not-a-timestamp".into()),
            source: "test".into(),
            guardrail: GuardrailLevel::Pause,
            stale: false,
        }];
        assert!(matches!(
            evaluate_profile_guardrail(&profile, &unparseable, 0, true, false),
            GuardrailDecision::Pause(_)
        ));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_scan_all_profiles_refuses_future_version_and_tracks_rebuild_complete() {
        let root = make_temp_dir("future-ver");
        let claude_home = root.join(".claude");
        let proj = claude_home.join("projects").join("p1");
        fs::create_dir_all(&proj).unwrap();
        let today = Utc::now().format("%Y-%m-%d").to_string();
        let line = format!(
            r#"{{"timestamp":"{today}T10:00:00Z","message":{{"role":"assistant","usage":{{"input_tokens":50,"output_tokens":10}}}}}}"#
        );
        fs::write(proj.join("s.jsonl"), format!("{line}\n")).unwrap();

        let mut profile = test_profile("claude", "claude", BillingMode::ApiKey, None);
        profile.home = Some(claude_home.to_string_lossy().to_string());
        let cfg = T0Config {
            general: GeneralConfig::default(),
            server: ServerConfig::default(),
            hooks: HooksConfig::default(),
            telegram: Default::default(),
            hosts: BTreeMap::new(),
            projects: Vec::new(),
            profiles: vec![profile],
            shells: Vec::new(),
        };

        let store = Store::open_in_memory().unwrap();
        store.set_meta("usage_accounting_version", "99").unwrap();
        store
            .add_usage_daily(&today, "claude", "claude", 123, 45, 0, 0)
            .unwrap();

        let err = scan_all_profiles(&cfg, &store).unwrap_err();
        assert!(err.to_string().contains("downgrade"));
        // Existing rows must NOT have been wiped.
        assert_eq!(store.list_usage_daily(7).unwrap()[0].input_tokens, 123);

        // Fresh v1 store migrates atomically and marks usage_rebuild_complete = "1".
        let store2 = Store::open_in_memory().unwrap();
        store2.set_meta("usage_accounting_version", "1").unwrap();
        let summary = scan_all_profiles(&cfg, &store2).unwrap();
        assert_eq!(summary.input_tokens, 50);
        assert_eq!(
            store2
                .get_meta("usage_rebuild_complete")
                .unwrap()
                .as_deref(),
            Some("1")
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_recommend_next_profile_guarded_skips_budget_paused_profiles() {
        let profiles = vec![
            test_profile("codex-a", "codex", BillingMode::Auto, Some(1000)),
            test_profile("codex-b", "codex", BillingMode::Auto, Some(1000)),
            test_profile("codex-c", "codex", BillingMode::Auto, Some(1000)),
        ];
        let quotas = vec![
            QuotaStatus {
                profile: "codex-a".into(),
                provider: "codex".into(),
                window_name: "5h".into(),
                used_percent: 10.0,
                reset_at: None,
                source: "test".into(),
                guardrail: GuardrailLevel::Ok,
                stale: false,
            },
            QuotaStatus {
                profile: "codex-b".into(),
                provider: "codex".into(),
                window_name: "5h".into(),
                used_percent: 85.0,
                reset_at: None,
                source: "test".into(),
                guardrail: GuardrailLevel::Warn,
                stale: false,
            },
            QuotaStatus {
                profile: "codex-c".into(),
                provider: "codex".into(),
                window_name: "5h".into(),
                used_percent: 30.0,
                reset_at: None,
                source: "test".into(),
                guardrail: GuardrailLevel::Ok,
                stale: false,
            },
        ];
        let analytics = vec![
            ProfileAnalytics {
                profile: "codex-a".into(),
                provider: "codex".into(),
                billing_mode: BillingMode::Auto,
                daily_tokens: [0; 14],
                processed_tokens: [0; 14],
                today_tokens: 960,
                today_processed_tokens: 960,
                cache_hit_ratio: None,
                today_cache_hit_ratio: None,
                daily_token_budget: Some(1000),
                budget_used_pct: Some(96.0),
                guardrail: GuardrailDecision::Pause("daily token budget at 96.0%".into()),
            },
            ProfileAnalytics {
                profile: "codex-b".into(),
                provider: "codex".into(),
                billing_mode: BillingMode::Auto,
                daily_tokens: [0; 14],
                processed_tokens: [0; 14],
                today_tokens: 100,
                today_processed_tokens: 100,
                cache_hit_ratio: None,
                today_cache_hit_ratio: None,
                daily_token_budget: Some(1000),
                budget_used_pct: Some(10.0),
                guardrail: GuardrailDecision::Warn("quota 5h at 85.0%".into()),
            },
            ProfileAnalytics {
                profile: "codex-c".into(),
                provider: "codex".into(),
                billing_mode: BillingMode::Auto,
                daily_tokens: [0; 14],
                processed_tokens: [0; 14],
                today_tokens: 200,
                today_processed_tokens: 200,
                cache_hit_ratio: None,
                today_cache_hit_ratio: None,
                daily_token_budget: Some(1000),
                budget_used_pct: Some(20.0),
                guardrail: GuardrailDecision::Allow,
            },
        ];

        // codex-a has lowest quota (10%) but is budget-paused -> MUST pick codex-c.
        let chosen = recommend_next_profile_guarded("codex", &profiles, &quotas, &analytics)
            .expect("expected codex-c");
        assert_eq!(chosen.name, "codex-c");

        // If all profiles are budget-paused, returns None.
        let all_paused: Vec<ProfileAnalytics> = analytics
            .into_iter()
            .map(|mut a| {
                a.guardrail = GuardrailDecision::Pause("paused".into());
                a
            })
            .collect();
        assert!(recommend_next_profile_guarded("codex", &profiles, &quotas, &all_paused).is_none());
    }
}
