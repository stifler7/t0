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
use t0_core::{ProfileConfig, T0Config, expand_tilde};
use t0_store::Store;

const PROBE_TIMEOUT: Duration = Duration::from_millis(1200);
const STALE_QUOTA_SECS: i64 = 15 * 60;
const CODEX_QUOTA_TAIL_BYTES: u64 = 256 * 1024;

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

/// Incrementally scans Claude, Codex, and Antigravity JSONL session logs using SQLite byte-offset checkpoints.
/// Never double-counts bytes that have already been checkpointed.
pub fn scan_all_profiles(cfg: &T0Config, store: &Store) -> Result<UsageSummary> {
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
    match provider {
        "claude" => {
            let usage = val
                .get("message")
                .and_then(|m| m.get("usage"))
                .or_else(|| val.get("usage"))?;
            parse_usage_object(usage)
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
                        return parse_usage_object(u);
                    }
                    return None;
                }
                if let Some(u) = payload.get("usage") {
                    return parse_usage_object(u);
                }
            }
            if val.get("type").and_then(Value::as_str) == Some("token_count") {
                let u = val
                    .get("info")
                    .and_then(|i| i.get("last_token_usage"))
                    .or_else(|| val.get("last_token_usage"))
                    .or_else(|| val.get("usage"))?;
                return parse_usage_object(u);
            }
            let usage = val.get("usage").or_else(|| val.get("token_usage"))?;
            parse_usage_object(usage)
        }
        _ => {
            let usage = val
                .get("usageMetadata")
                .or_else(|| val.get("usage"))
                .or_else(|| val.get("message").and_then(|m| m.get("usage")))?;
            parse_usage_object(usage)
        }
    }
}

fn parse_usage_object(u: &Value) -> Option<(i64, i64, i64, i64)> {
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
    let input = get_i64(&["input_tokens", "prompt_tokens", "promptTokenCount"]);
    let output = get_i64(&["output_tokens", "completion_tokens", "candidatesTokenCount"])
        + get_i64(&["reasoning_output_tokens"]);
    let cache_read = get_i64(&[
        "cache_read_input_tokens",
        "cache_read_tokens",
        "cached_input_tokens",
        "cachedContentTokenCount",
    ]);
    let cache_write = get_i64(&["cache_creation_input_tokens", "cache_write_tokens"]);
    Some((input, output, cache_read, cache_write))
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
                        let _ = store.record_quota(
                            &profile.name,
                            "codex",
                            &w.window_name,
                            w.used_percent,
                            w.reset_at.as_deref(),
                            "codex_jsonl",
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
    let mut best_measured: Option<(&'a ProfileConfig, f64)> = None;
    let mut first_unmeasured: Option<&'a ProfileConfig> = None;

    for profile in profiles {
        if profile.provider.to_ascii_lowercase() != target {
            continue;
        }
        let matching: Vec<&QuotaStatus> = quotas
            .iter()
            .filter(|q| {
                q.profile == profile.name && q.provider.to_ascii_lowercase() == target && !q.stale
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

        let event_ts = parse_event_timestamp_secs(&val).unwrap_or(file_mtime_secs);
        let stale = Utc::now().timestamp().saturating_sub(event_ts) > STALE_QUOTA_SECS;

        return Some(CodexQuotaSnapshot { windows, stale });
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
                },
            ],
            shells: Vec::new(),
        };

        let store = Store::open_in_memory().expect("open store");
        let summary = scan_all_profiles(&cfg, &store).expect("scan shared profiles");

        assert_eq!(summary.files_scanned, 1);
        assert_eq!(summary.lines_processed, 1);
        assert_eq!(summary.input_tokens, 120);
        assert_eq!(summary.output_tokens, 30);

        let daily = store.list_usage_daily(7).expect("list daily");
        assert_eq!(daily.len(), 1);
        assert_eq!(daily[0].input_tokens, 120);
        assert_eq!(daily[0].output_tokens, 30);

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
}
