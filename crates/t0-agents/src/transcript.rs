use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const MAX_TAIL_BYTES: u64 = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TranscriptEntry {
    User {
        text: String,
    },
    Assistant {
        text: String,
    },
    ToolCall {
        name: String,
        summary: String,
        ok: bool,
        duration_ms: Option<u64>,
    },
    Question {
        text: String,
        options: Vec<String>,
    },
}

/// Read-only JSONL tailer powering `t0 chat` and the Mobile PWA Chat Lens.
/// Accepts either a profile home directory or a direct `.jsonl` file path.
pub fn read_recent_transcript(
    profile_home: &Path,
    provider: &str,
    limit: usize,
) -> Result<Vec<TranscriptEntry>> {
    if limit == 0 || !profile_home.exists() {
        return Ok(Vec::new());
    }

    let session_file = if profile_home.is_file() {
        profile_home.to_path_buf()
    } else {
        let Some(latest) = find_latest_jsonl(profile_home, provider) else {
            return Ok(Vec::new());
        };
        latest
    };

    read_transcript_file(&session_file, provider, limit)
}

#[cfg(windows)]
fn is_reparse_point(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_meta: &fs::Metadata) -> bool {
    false
}

fn check_no_symlink_or_reparse(path: &Path) -> Result<fs::Metadata> {
    let meta = fs::symlink_metadata(path)
        .with_context(|| format!("inspecting transcript path {}", path.display()))?;
    if meta.file_type().is_symlink() || is_reparse_point(&meta) {
        anyhow::bail!(
            "refusing to follow symlink or reparse point: {}",
            path.display()
        );
    }
    Ok(meta)
}

fn parse_transcript_from_file(
    file: &mut File,
    provider: &str,
    limit: usize,
) -> Result<Vec<TranscriptEntry>> {
    let meta = file.metadata()?;
    if !meta.is_file() || is_reparse_point(&meta) {
        anyhow::bail!("transcript handle is not a regular file");
    }
    if limit == 0 {
        return Ok(Vec::new());
    }

    let content = read_tail_utf8_from_file(file, meta.len(), MAX_TAIL_BYTES)?;
    let mut entries = Vec::new();
    let mut call_index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let provider_norm = provider.to_ascii_lowercase();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        parse_transcript_line(&provider_norm, &val, &mut entries, &mut call_index);
    }

    if entries.len() > limit {
        let start = entries.len() - limit;
        entries.drain(0..start);
    }
    Ok(entries)
}

/// Reads a specific JSONL transcript file directly (bounded tail) without directory scanning.
/// Rejects symlinks, directories, and non-regular files.
pub fn read_transcript_file(
    path: &Path,
    provider: &str,
    limit: usize,
) -> Result<Vec<TranscriptEntry>> {
    let meta = check_no_symlink_or_reparse(path)?;
    if !meta.file_type().is_file() {
        anyhow::bail!("transcript path is not a regular file: {}", path.display());
    }
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    parse_transcript_from_file(&mut file, provider, limit)
}

/// Reads a specific JSONL transcript file only if its canonical path resides inside one of
/// `allowed_roots` with no symlink/reparse-point components, validating on a single opened handle.
pub fn read_transcript_file_confined(
    path: &Path,
    allowed_roots: &[PathBuf],
    provider: &str,
    limit: usize,
) -> Result<Vec<TranscriptEntry>> {
    if allowed_roots.is_empty() {
        anyhow::bail!("no allowed transcript roots configured");
    }

    let mut canon_roots = Vec::new();
    for root in allowed_roots {
        if let Ok(canon) = fs::canonicalize(root) {
            canon_roots.push((root, canon));
        }
    }
    if canon_roots.is_empty() {
        anyhow::bail!("none of the allowed transcript roots exist");
    }

    let meta = check_no_symlink_or_reparse(path)?;
    if !meta.file_type().is_file() {
        anyhow::bail!("transcript path is not a regular file: {}", path.display());
    }

    let canon_path = fs::canonicalize(path)
        .with_context(|| format!("canonicalizing transcript file {}", path.display()))?;

    let matched_root = canon_roots
        .iter()
        .find(|(_, canon_root)| canon_path.starts_with(canon_root))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "transcript path {} is outside allowed roots",
                path.display()
            )
        })?;

    // Ensure no relative component under the matched root is a symlink/reparse point.
    if let Ok(rel) = canon_path.strip_prefix(&matched_root.1) {
        let mut cur = matched_root.1.clone();
        for comp in rel.components() {
            cur.push(comp);
            check_no_symlink_or_reparse(&cur)?;
        }
    }
    if let Ok(rel_raw) = path.strip_prefix(matched_root.0) {
        let mut cur = matched_root.0.to_path_buf();
        for comp in rel_raw.components() {
            cur.push(comp);
            check_no_symlink_or_reparse(&cur)?;
        }
    }

    let mut file = File::open(&canon_path)
        .with_context(|| format!("opening confined transcript {}", canon_path.display()))?;
    parse_transcript_from_file(&mut file, provider, limit)
}

fn find_latest_jsonl(profile_home: &Path, provider: &str) -> Option<PathBuf> {
    let mut search_roots = Vec::new();
    match provider.to_ascii_lowercase().as_str() {
        "claude" => search_roots.push(profile_home.join("projects")),
        "codex" => search_roots.push(profile_home.join("sessions")),
        _ => search_roots.push(profile_home.to_path_buf()),
    }
    if search_roots.iter().all(|p| !p.exists()) {
        search_roots.push(profile_home.to_path_buf());
    }

    let mut best: Option<(SystemTime, PathBuf)> = None;
    for root in search_roots {
        if root.exists() {
            walk_latest_jsonl(&root, &mut best);
        }
    }
    best.map(|(_, p)| p)
}

fn walk_latest_jsonl(dir: &Path, best: &mut Option<(SystemTime, PathBuf)>) {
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
            walk_latest_jsonl(&path, best);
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
                Some((best_t, _)) if mtime <= *best_t => {}
                _ => *best = Some((mtime, path)),
            }
        }
    }
}

fn read_tail_utf8_from_file(file: &mut File, len: u64, max_bytes: u64) -> Result<String> {
    let skip = len.saturating_sub(max_bytes);
    if skip > 0 {
        file.seek(SeekFrom::Start(skip))?;
    }
    let mut buf = Vec::new();
    file.take(max_bytes).read_to_end(&mut buf)?;
    let mut text = String::from_utf8_lossy(&buf).into_owned();
    // If we started mid-file, drop the first potentially truncated line.
    if skip > 0
        && let Some(pos) = text.find('\n')
    {
        text = text[pos + 1..].to_string();
    }
    Ok(text)
}

fn parse_transcript_line(
    provider: &str,
    val: &Value,
    out: &mut Vec<TranscriptEntry>,
    call_index: &mut std::collections::HashMap<String, usize>,
) {
    match provider {
        "claude" => parse_claude_line(val, out, call_index),
        "codex" => parse_codex_line(val, out, call_index),
        _ => {
            if val.get("message").is_some() {
                parse_claude_line(val, out, call_index);
            } else {
                parse_codex_line(val, out, call_index);
            }
        }
    }
}

fn parse_claude_line(
    val: &Value,
    out: &mut Vec<TranscriptEntry>,
    call_index: &mut std::collections::HashMap<String, usize>,
) {
    let msg = val.get("message").unwrap_or(val);
    let role = msg
        .get("role")
        .or_else(|| val.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let Some(content) = msg.get("content") else {
        return;
    };

    if let Some(s) = content.as_str() {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return;
        }
        match role {
            "user" => out.push(TranscriptEntry::User {
                text: trimmed.to_string(),
            }),
            "assistant" => out.push(TranscriptEntry::Assistant {
                text: trimmed.to_string(),
            }),
            _ => {}
        }
        return;
    }

    let Some(blocks) = content.as_array() else {
        return;
    };
    for block in blocks {
        let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
        match btype {
            "text" => {
                if let Some(t) = block.get("text").and_then(Value::as_str) {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        if role == "user" {
                            out.push(TranscriptEntry::User {
                                text: trimmed.to_string(),
                            });
                        } else {
                            out.push(TranscriptEntry::Assistant {
                                text: trimmed.to_string(),
                            });
                        }
                    }
                }
            }
            "tool_use" => {
                let name = block
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                if name.eq_ignore_ascii_case("AskUserQuestion") {
                    let input = block.get("input").unwrap_or(&Value::Null);
                    let text = input
                        .get("question")
                        .and_then(Value::as_str)
                        .unwrap_or("Agent asked a question")
                        .to_string();
                    let options = input
                        .get("options")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|o| {
                                    o.as_str()
                                        .or_else(|| o.get("label").and_then(Value::as_str))
                                        .map(str::to_string)
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    out.push(TranscriptEntry::Question { text, options });
                } else {
                    let summary = summarize_tool_input(block.get("input"));
                    let idx = out.len();
                    if let Some(id) = block.get("id").and_then(Value::as_str) {
                        call_index.insert(id.to_string(), idx);
                    }
                    out.push(TranscriptEntry::ToolCall {
                        name,
                        summary,
                        ok: true,
                        duration_ms: block.get("duration_ms").and_then(Value::as_u64),
                    });
                }
            }
            "tool_result" if block.get("is_error").and_then(Value::as_bool) == Some(true) => {
                let target = block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .and_then(|id| call_index.get(id).copied())
                    .and_then(|idx| out.get_mut(idx));
                if let Some(TranscriptEntry::ToolCall { ok, .. }) = target {
                    *ok = false;
                } else if block.get("tool_use_id").is_none()
                    && let Some(TranscriptEntry::ToolCall { ok, .. }) = out
                        .iter_mut()
                        .rev()
                        .find(|e| matches!(e, TranscriptEntry::ToolCall { .. }))
                {
                    *ok = false;
                }
            }
            _ => {}
        }
    }
}

fn parse_codex_line(
    val: &Value,
    out: &mut Vec<TranscriptEntry>,
    call_index: &mut std::collections::HashMap<String, usize>,
) {
    let payload = val.get("payload").unwrap_or(val);
    let ptype = payload
        .get("type")
        .or_else(|| val.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("");

    match ptype {
        "message" | "response_item" => {
            let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
            let text = extract_text_content(payload.get("content"));
            if !text.is_empty() {
                match role {
                    "user" => out.push(TranscriptEntry::User { text }),
                    "assistant" => out.push(TranscriptEntry::Assistant { text }),
                    _ => {}
                }
            }
        }
        "function_call" | "custom_tool_call" | "tool_call" => {
            let name = payload
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let summary = payload
                .get("arguments")
                .or_else(|| payload.get("input"))
                .map(|v| summarize_tool_input(Some(v)))
                .unwrap_or_default();
            let idx = out.len();
            if let Some(id) = payload
                .get("call_id")
                .or_else(|| payload.get("id"))
                .and_then(Value::as_str)
            {
                call_index.insert(id.to_string(), idx);
            }
            out.push(TranscriptEntry::ToolCall {
                name,
                summary,
                ok: true,
                duration_ms: payload.get("duration_ms").and_then(Value::as_u64),
            });
        }
        "function_call_output" | "tool_result" => {
            let is_err = payload.get("is_error").and_then(Value::as_bool) == Some(true)
                || payload
                    .get("exit_code")
                    .and_then(Value::as_i64)
                    .map(|c| c != 0)
                    .unwrap_or(false);
            if is_err {
                let cid = payload
                    .get("call_id")
                    .or_else(|| payload.get("tool_use_id"))
                    .and_then(Value::as_str);
                if let Some(id) = cid {
                    if let Some(idx) = call_index.get(id).copied()
                        && let Some(TranscriptEntry::ToolCall { ok, .. }) = out.get_mut(idx)
                    {
                        *ok = false;
                    }
                } else if let Some(TranscriptEntry::ToolCall { ok, .. }) = out
                    .iter_mut()
                    .rev()
                    .find(|e| matches!(e, TranscriptEntry::ToolCall { .. }))
                {
                    *ok = false;
                }
            }
        }
        _ => {
            if let Some(role) = payload.get("role").and_then(Value::as_str) {
                let text = extract_text_content(payload.get("content"));
                if !text.is_empty() {
                    if role == "user" {
                        out.push(TranscriptEntry::User { text });
                    } else if role == "assistant" {
                        out.push(TranscriptEntry::Assistant { text });
                    }
                }
            }
        }
    }
}

fn extract_text_content(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.trim().to_string();
    }
    if let Some(arr) = val.as_array() {
        let parts: Vec<&str> = arr
            .iter()
            .filter_map(|item| {
                item.get("text")
                    .or_else(|| item.get("input_text"))
                    .or_else(|| item.get("output_text"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .collect();
        return parts.join("\n");
    }
    String::new()
}

fn summarize_tool_input(input: Option<&Value>) -> String {
    let Some(val) = input else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return truncate_chars(s.trim(), 120);
    }
    for key in ["command", "cmd", "file_path", "path", "pattern", "query"] {
        if let Some(s) = val.get(key).and_then(Value::as_str) {
            return truncate_chars(s.trim(), 120);
        }
    }
    truncate_chars(&val.to_string(), 120)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push_str("...");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    fn make_temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "t0-agents-transcript-{label}-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn test_read_transcript_file_parses_jsonl_and_rejects_non_files() {
        let root = make_temp_dir("direct");
        let file = root.join("session.jsonl");
        let lines = [
            r#"{"message":{"role":"user","content":"Check tests"}}"#,
            r#"{"message":{"role":"assistant","content":[{"type":"tool_use","id":"c1","name":"Bash","input":{"command":"cargo test"}}]}}"#,
            r#"{"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"c1","is_error":true}]}}"#,
            r#"{"message":{"role":"assistant","content":"Tests failed"}}"#,
        ]
        .join("\n");
        fs::write(&file, format!("{lines}\n")).unwrap();

        let entries = read_transcript_file(&file, "claude", 10).expect("read valid transcript");
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries[0],
            TranscriptEntry::User {
                text: "Check tests".into()
            }
        );
        assert_eq!(
            entries[1],
            TranscriptEntry::ToolCall {
                name: "Bash".into(),
                summary: "cargo test".into(),
                ok: false,
                duration_ms: None
            }
        );
        assert_eq!(
            entries[2],
            TranscriptEntry::Assistant {
                text: "Tests failed".into()
            }
        );

        // Tail limit trims oldest entries cleanly.
        let limited = read_transcript_file(&file, "claude", 1).expect("limit transcript");
        assert_eq!(limited.len(), 1);
        assert_eq!(
            limited[0],
            TranscriptEntry::Assistant {
                text: "Tests failed".into()
            }
        );

        // Reject directories and missing paths.
        assert!(read_transcript_file(&root, "claude", 10).is_err());
        assert!(read_transcript_file(&root.join("missing.jsonl"), "claude", 10).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_read_transcript_file_confined_enforces_allowed_roots() {
        let root = make_temp_dir("confined");
        let allowed_home = root.join("profile-a");
        let nested = allowed_home.join("projects");
        let outside_dir = root.join("profile-b");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();

        let inside_file = nested.join("session.jsonl");
        let outside_file = outside_dir.join("secret.jsonl");
        fs::write(
            &inside_file,
            "{\"message\":{\"role\":\"user\",\"content\":\"inside ok\"}}\n",
        )
        .unwrap();
        fs::write(
            &outside_file,
            "{\"message\":{\"role\":\"user\",\"content\":\"cross-profile secret\"}}\n",
        )
        .unwrap();

        let allowed_roots = vec![allowed_home.clone()];
        let entries = read_transcript_file_confined(&inside_file, &allowed_roots, "claude", 10)
            .expect("inside file should parse");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0],
            TranscriptEntry::User {
                text: "inside ok".into()
            }
        );

        // File outside allowed_roots MUST be rejected.
        assert!(
            read_transcript_file_confined(&outside_file, &allowed_roots, "claude", 10).is_err()
        );
        // Empty allowed_roots MUST be rejected.
        assert!(read_transcript_file_confined(&inside_file, &[], "claude", 10).is_err());
        // Traversal path resolving outside allowed_roots MUST be rejected.
        let traversal = allowed_home
            .join("..")
            .join("profile-b")
            .join("secret.jsonl");
        assert!(read_transcript_file_confined(&traversal, &allowed_roots, "claude", 10).is_err());

        let _ = fs::remove_dir_all(&root);
    }
}
