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

    let content = read_tail_utf8(&session_file, MAX_TAIL_BYTES)?;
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

fn read_tail_utf8(path: &Path, max_bytes: u64) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let len = file.metadata()?.len();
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
