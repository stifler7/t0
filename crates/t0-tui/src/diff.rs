use crate::{CORAL, FG, FG_SEC, MINT};
use ratatui::style::{Modifier, Style};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    FileHeader,
    Meta,
    Hunk,
    Add,
    Del,
    Context,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub file: Option<String>,
    pub old_line: Option<i64>,
    pub new_line: Option<i64>,
    pub text: String,
}

pub fn diff_line_style(kind: DiffLineKind) -> Style {
    match kind {
        DiffLineKind::FileHeader => Style::default().fg(FG).add_modifier(Modifier::BOLD),
        DiffLineKind::Meta | DiffLineKind::Hunk => Style::default().fg(FG_SEC),
        DiffLineKind::Add => Style::default().fg(MINT),
        DiffLineKind::Del => Style::default().fg(CORAL),
        DiffLineKind::Context => Style::default().fg(FG),
    }
}

fn parse_hunk_range(token: &str, prefix: char) -> Option<(i64, usize)> {
    let rest = token.strip_prefix(prefix)?;
    if let Some((start_s, count_s)) = rest.split_once(',') {
        let start = start_s.parse::<i64>().ok()?;
        let count = count_s.parse::<usize>().ok()?;
        Some((start, count))
    } else {
        let start = rest.parse::<i64>().ok()?;
        Some((start, 1))
    }
}

fn parse_hunk_header(line: &str) -> Option<(i64, usize, i64, usize)> {
    let after = line.strip_prefix("@@ ")?;
    let end = after.find(" @@")?;
    let span = &after[..end];
    let mut parts = span.split_whitespace();
    let old_tok = parts.next()?;
    let new_tok = parts.next()?;
    let (old_start, old_count) = parse_hunk_range(old_tok, '-')?;
    let (new_start, new_count) = parse_hunk_range(new_tok, '+')?;
    Some((old_start, old_count, new_start, new_count))
}

fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim();
    let Some(inner) = trimmed.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return trimmed.to_string();
    };
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'\\' => {
                    out.push(b'\\');
                    i += 2;
                }
                b'"' => {
                    out.push(b'"');
                    i += 2;
                }
                b't' => {
                    out.push(b'\t');
                    i += 2;
                }
                b'n' => {
                    out.push(b'\n');
                    i += 2;
                }
                b'r' => {
                    out.push(b'\r');
                    i += 2;
                }
                b'a' => {
                    out.push(0x07);
                    i += 2;
                }
                b'b' => {
                    out.push(0x08);
                    i += 2;
                }
                b'f' => {
                    out.push(0x0c);
                    i += 2;
                }
                b'v' => {
                    out.push(0x0b);
                    i += 2;
                }
                b0 @ b'0'..=b'7'
                    if i + 3 < bytes.len()
                        && matches!(bytes[i + 2], b'0'..=b'7')
                        && matches!(bytes[i + 3], b'0'..=b'7') =>
                {
                    let val =
                        ((b0 - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
                    out.push(val);
                    i += 4;
                }
                other => {
                    out.push(other);
                    i += 2;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn find_closing_quote(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'"') {
        return None;
    }
    let mut i = 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn split_git_diff_tokens(rest: &str) -> Option<(&str, &str)> {
    if rest.starts_with('"')
        && let Some(end) = find_closing_quote(rest)
    {
        let old_tok = &rest[..=end];
        let rem = rest[end + 1..].trim_start();
        if !rem.is_empty() {
            return Some((old_tok, rem));
        }
    }
    if let Some(pos) = rest.find(" \"b/") {
        return Some((&rest[..pos], rest[pos + 1..].trim()));
    }
    if let Some((a_part, _)) = rest.rsplit_once(" b/") {
        return Some((a_part, &rest[a_part.len() + 1..]));
    }
    rest.split_once(' ')
}

fn extract_git_header_file(line: &str) -> Option<String> {
    let rest = line.strip_prefix("diff --git ")?;
    if let Some((old_raw, new_raw)) = split_git_diff_tokens(rest) {
        let new_unquoted = unquote_git_path(new_raw);
        if new_unquoted == "/dev/null" {
            let old_unquoted = unquote_git_path(old_raw);
            return Some(
                old_unquoted
                    .strip_prefix("a/")
                    .unwrap_or(&old_unquoted)
                    .to_string(),
            );
        }
        return Some(
            new_unquoted
                .strip_prefix("b/")
                .or_else(|| new_unquoted.strip_prefix("a/"))
                .unwrap_or(&new_unquoted)
                .to_string(),
        );
    }
    let last = rest.split_whitespace().next_back()?;
    let unquoted = unquote_git_path(last);
    Some(
        unquoted
            .strip_prefix("b/")
            .or_else(|| unquoted.strip_prefix("a/"))
            .unwrap_or(&unquoted)
            .to_string(),
    )
}

fn extract_plus_minus_file(line: &str, marker: &str, strip_prefix: &str) -> Option<String> {
    let rest = line.strip_prefix(marker)?.trim();
    let raw_path = if rest.starts_with('"') {
        if let Some(end) = find_closing_quote(rest) {
            &rest[..=end]
        } else {
            rest.split('\t').next().unwrap_or(rest).trim()
        }
    } else {
        rest.split('\t').next().unwrap_or(rest).trim()
    };
    let path = unquote_git_path(raw_path);
    if path.is_empty() || path == "/dev/null" {
        return None;
    }
    Some(path.strip_prefix(strip_prefix).unwrap_or(&path).to_string())
}

/// Structure-aware unified diff parser tracking hunk boundaries and old/new line numbers.
pub fn parse_unified_diff(raw: &str) -> Vec<DiffLine> {
    let mut out = Vec::new();
    let mut current_file: Option<String> = None;
    let mut pending_old_file: Option<String> = None;
    let mut in_hunk = false;
    let mut cur_old: i64 = 1;
    let mut cur_new: i64 = 1;
    let mut old_rem: usize = 0;
    let mut new_rem: usize = 0;

    for line in raw.lines() {
        if line.starts_with("diff --git ") {
            in_hunk = false;
            old_rem = 0;
            new_rem = 0;
            current_file = None;
            pending_old_file = None;
            if let Some(f) = extract_git_header_file(line) {
                current_file = Some(f);
            }
            out.push(DiffLine {
                kind: DiffLineKind::FileHeader,
                file: current_file.clone(),
                old_line: None,
                new_line: None,
                text: line.to_string(),
            });
            continue;
        }

        if line.starts_with("@@ ")
            && let Some((old_start, old_count, new_start, new_count)) = parse_hunk_header(line)
        {
            cur_old = old_start;
            cur_new = new_start;
            old_rem = old_count;
            new_rem = new_count;
            in_hunk = old_rem > 0 || new_rem > 0;
            out.push(DiffLine {
                kind: DiffLineKind::Hunk,
                file: current_file.clone(),
                old_line: None,
                new_line: None,
                text: line.to_string(),
            });
            continue;
        }

        if in_hunk {
            if line.starts_with('+') {
                out.push(DiffLine {
                    kind: DiffLineKind::Add,
                    file: current_file.clone(),
                    old_line: None,
                    new_line: Some(cur_new),
                    text: line.to_string(),
                });
                cur_new += 1;
                new_rem = new_rem.saturating_sub(1);
            } else if line.starts_with('-') {
                out.push(DiffLine {
                    kind: DiffLineKind::Del,
                    file: current_file.clone(),
                    old_line: Some(cur_old),
                    new_line: None,
                    text: line.to_string(),
                });
                cur_old += 1;
                old_rem = old_rem.saturating_sub(1);
            } else if line.starts_with('\\') {
                out.push(DiffLine {
                    kind: DiffLineKind::Meta,
                    file: current_file.clone(),
                    old_line: None,
                    new_line: None,
                    text: line.to_string(),
                });
            } else {
                out.push(DiffLine {
                    kind: DiffLineKind::Context,
                    file: current_file.clone(),
                    old_line: Some(cur_old),
                    new_line: Some(cur_new),
                    text: line.to_string(),
                });
                cur_old += 1;
                cur_new += 1;
                old_rem = old_rem.saturating_sub(1);
                new_rem = new_rem.saturating_sub(1);
            }
            if old_rem == 0 && new_rem == 0 {
                in_hunk = false;
            }
            continue;
        }

        if line.starts_with("--- ") {
            current_file = None;
            pending_old_file = extract_plus_minus_file(line, "--- ", "a/");
        } else if line.starts_with("+++ ") {
            if let Some(f) = extract_plus_minus_file(line, "+++ ", "b/") {
                current_file = Some(f);
            } else if let Some(old_f) = pending_old_file.clone() {
                current_file = Some(old_f);
            }
        }

        out.push(DiffLine {
            kind: DiffLineKind::Meta,
            file: current_file.clone(),
            old_line: None,
            new_line: None,
            text: line.to_string(),
        });
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_unified_diff_keeps_added_triple_plus_as_add_and_tracks_lines() {
        let raw = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -10,3 +10,4 @@ fn first()
 let a = 1;
-let b = 2;
+++added heading inside hunk
+let b = 3;
 let c = 4;
@@ -30,2 +31,2 @@ fn second()
-old_call();
+new_call();
 ctx();
diff --git a/README.md b/README.md
--- a/README.md
+++ b/README.md
@@ -1,1 +1,2 @@
 title
+subtitle
";
        let lines = parse_unified_diff(raw);

        let triple_plus = lines
            .iter()
            .find(|l| l.text == "+++added heading inside hunk")
            .expect("missing added +++ line");
        assert_eq!(triple_plus.kind, DiffLineKind::Add);
        assert_eq!(triple_plus.file.as_deref(), Some("src/lib.rs"));
        assert_eq!(triple_plus.old_line, None);
        assert_eq!(triple_plus.new_line, Some(11));

        let deleted = lines
            .iter()
            .find(|l| l.text == "-let b = 2;")
            .expect("missing deleted line");
        assert_eq!(deleted.kind, DiffLineKind::Del);
        assert_eq!(deleted.old_line, Some(11));
        assert_eq!(deleted.new_line, None);

        let second_hunk_del = lines
            .iter()
            .find(|l| l.text == "-old_call();")
            .expect("missing second hunk deletion");
        assert_eq!(second_hunk_del.old_line, Some(30));
        assert_eq!(second_hunk_del.new_line, None);

        let readme_add = lines
            .iter()
            .find(|l| l.text == "+subtitle")
            .expect("missing second file addition");
        assert_eq!(readme_add.kind, DiffLineKind::Add);
        assert_eq!(readme_add.file.as_deref(), Some("README.md"));
        assert_eq!(readme_add.new_line, Some(2));
    }

    #[test]
    fn parse_unified_diff_handles_quoted_paths_deleted_a_a_test_and_plain_multi_file() {
        let raw = "\
--- a/first.rs
+++ b/first.rs
@@ -1,1 +1,1 @@
-old
+new
--- a/a/test
+++ /dev/null
@@ -1,1 +0,0 @@
-deleted_line
diff --git \"a/dir/quote \\\"x\\\"\\t\\303\\251.txt\" \"b/dir/quote \\\"x\\\"\\t\\303\\251.txt\"
--- \"a/dir/quote \\\"x\\\"\\t\\303\\251.txt\"\t2026-12-29
+++ \"b/dir/quote \\\"x\\\"\\t\\303\\251.txt\"\t2026-12-29
@@ -1,1 +1,2 @@
 keep
+added
";
        let lines = parse_unified_diff(raw);

        let first_add = lines.iter().find(|l| l.text == "+new").unwrap();
        assert_eq!(first_add.file.as_deref(), Some("first.rs"));

        let deleted_a_a = lines.iter().find(|l| l.text == "-deleted_line").unwrap();
        assert_eq!(deleted_a_a.kind, DiffLineKind::Del);
        assert_eq!(deleted_a_a.file.as_deref(), Some("a/test"));
        assert_eq!(deleted_a_a.old_line, Some(1));

        let quoted_add = lines.iter().find(|l| l.text == "+added").unwrap();
        assert_eq!(quoted_add.kind, DiffLineKind::Add);
        assert_eq!(quoted_add.file.as_deref(), Some("dir/quote \"x\"\té.txt"));
    }
}
