use anyhow::{Context, Result, anyhow, bail};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use t0_server::validate_safe_id;
use t0_terminal::{PaneKind, TerminalBackend};

const INSPECT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_DOM_BYTES: usize = 2 * 1024 * 1024;
const MAX_EXCERPT_CHARS: usize = 1000;

/// Validates that a browser inspection URL is strictly `http://` or `https://`
/// with no control characters, whitespace, or empty host.
pub fn validate_inspect_url(raw: &str) -> Result<String> {
    if raw.chars().any(char::is_control) {
        bail!("browser URL must not contain control characters");
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("browser URL cannot be empty");
    }
    if trimmed.chars().any(char::is_whitespace) {
        bail!("browser URL must not contain whitespace");
    }

    let rest = if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
    {
        &trimmed[7..]
    } else if trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        &trimmed[8..]
    } else {
        bail!("browser inspect only accepts http:// or https:// URLs");
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        bail!("browser URL is missing a host");
    }

    Ok(trimmed.to_string())
}

fn find_command_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    #[cfg(windows)]
    let candidates = [format!("{name}.exe"), name.to_string()];
    #[cfg(not(windows))]
    let candidates = [name.to_string()];

    for dir in std::env::split_paths(&path_var) {
        for cand in &candidates {
            let full = dir.join(cand);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}

fn find_playwright_chromium(cache_root: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(cache_root).ok()?;
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("chromium"))
        })
        .collect();
    dirs.sort();
    dirs.reverse();

    #[cfg(windows)]
    let rel_bins = [
        "chrome-win/chrome.exe",
        "chrome-win64/chrome.exe",
        "chrome-headless-shell-win64/chrome-headless-shell.exe",
    ];
    #[cfg(target_os = "macos")]
    let rel_bins = [
        "chrome-mac/Chromium.app/Contents/MacOS/Chromium",
        "chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing",
        "chrome-headless-shell-mac-arm64/chrome-headless-shell",
    ];
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let rel_bins = [
        "chrome-linux/chrome",
        "chrome-headless-shell-linux64/chrome-headless-shell",
    ];

    for dir in dirs {
        for rel in rel_bins {
            let candidate = dir.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn discover_browser_binary() -> Result<PathBuf> {
    if let Ok(explicit) = std::env::var("CHROME_PATH") {
        let p = PathBuf::from(explicit.trim());
        if p.is_file() {
            return Ok(p);
        }
    }

    #[cfg(windows)]
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        let pw_dir = PathBuf::from(local_app).join("ms-playwright");
        if let Some(found) = find_playwright_chromium(&pw_dir) {
            return Ok(found);
        }
    }

    #[cfg(not(windows))]
    if let Ok(home) = std::env::var("HOME") {
        let pw_dir = PathBuf::from(home).join(".cache").join("ms-playwright");
        if let Some(found) = find_playwright_chromium(&pw_dir) {
            return Ok(found);
        }
    }

    for name in [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "chrome",
        "msedge",
    ] {
        if let Some(p) = find_command_in_path(name) {
            return Ok(p);
        }
    }

    #[cfg(windows)]
    let os_paths = [
        r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files (x86)\Google\Chrome\Application\chrome.exe",
        r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
        r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
    ];
    #[cfg(target_os = "macos")]
    let os_paths = [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
        "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
    ];
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let os_paths: [&str; 0] = [];

    for raw in os_paths {
        let p = PathBuf::from(raw);
        if p.is_file() {
            return Ok(p);
        }
    }

    Err(anyhow!(
        "no headless Chromium/Chrome/Edge binary found.\n\
         Install guidance:\n\
           - Install Chrome/Chromium/Edge and ensure it is on PATH, or\n\
           - Run `npx playwright install chromium`, or\n\
           - Set `CHROME_PATH=/path/to/chrome`"
    ))
}

/// Inspects a web page with a local headless browser, prints `<title>` and a concise
/// visible text excerpt, optionally captures a screenshot, and optionally forwards a
/// summary line to `pane_id`.
pub fn cmd_browser_inspect(
    backend: Option<&dyn TerminalBackend>,
    url: &str,
    screenshot: Option<&Path>,
    pane_id: Option<&str>,
) -> Result<()> {
    let valid_url = validate_inspect_url(url)?;
    if let Some(pid) = pane_id {
        validate_safe_id(pid)?;
        if let Some(term) = backend {
            validate_agent_pane(term, pid)?;
        }
    }

    if let Some(shot) = screenshot {
        let raw_shot = shot.to_string_lossy();
        if raw_shot.chars().any(char::is_control) {
            bail!("screenshot path must not contain control characters");
        }
        if let Some(parent) = shot.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating screenshot directory {}", parent.display()))?;
        }
    }

    let browser_bin = discover_browser_binary()?;
    let mut cmd = Command::new(&browser_bin);
    cmd.args([
        "--headless",
        "--disable-gpu",
        "--no-first-run",
        "--no-default-browser-check",
        "--dump-dom",
    ]);
    if let Some(shot) = screenshot {
        cmd.arg(format!("--screenshot={}", shot.display()));
    }
    cmd.arg(&valid_url)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("launching headless browser {}", browser_bin.display()))?;

    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.take(MAX_DOM_BYTES as u64).read_to_end(&mut buf);
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.take(64 * 1024).read_to_end(&mut buf);
        buf
    });

    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().context("waiting for headless browser")? {
            break st;
        }
        if start.elapsed() >= INSPECT_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            let _ = out_handle.join();
            let _ = err_handle.join();
            bail!("headless browser inspection timed out after 15s for {valid_url}");
        }
        std::thread::sleep(Duration::from_millis(50));
    };

    let dom_bytes = out_handle.join().unwrap_or_default();
    let err_bytes = err_handle.join().unwrap_or_default();
    if !status.success() && dom_bytes.is_empty() {
        let err_msg = String::from_utf8_lossy(&err_bytes).trim().to_string();
        bail!("headless browser failed ({status}): {err_msg}");
    }

    let dom = String::from_utf8_lossy(&dom_bytes);
    let (title, excerpt) = extract_title_and_excerpt(&dom, MAX_EXCERPT_CHARS);

    println!("URL       : {valid_url}");
    println!(
        "Title     : {}",
        if title.is_empty() { "(none)" } else { &title }
    );
    if let Some(shot) = screenshot {
        let valid_shot = std::fs::symlink_metadata(shot)
            .map(|m| m.is_file() && m.len() > 0)
            .unwrap_or(false);
        if valid_shot {
            println!("Screenshot: {}", shot.display());
        } else {
            eprintln!(
                "Warning   : screenshot was not generated at {}",
                shot.display()
            );
        }
    }
    println!(
        "Excerpt   : {}",
        if excerpt.is_empty() {
            "(empty)"
        } else {
            &excerpt
        }
    );

    if let (Some(pid), Some(term)) = (pane_id, backend) {
        forward_excerpt_to_pane(term, pid, &title, &valid_url, &excerpt)?;
    }

    Ok(())
}

fn validate_agent_pane(term: &dyn TerminalBackend, pid: &str) -> Result<()> {
    if term.capabilities().can_list {
        let panes = term.list_panes()?;
        let Some(pane) = panes.into_iter().find(|p| p.pane_id == pid) else {
            bail!("target pane '#{pid}' not found");
        };
        if !matches!(pane.kind, PaneKind::Agent(_)) {
            bail!(
                "refusing to send browser excerpt to non-agent pane #{pid} ({:?})",
                pane.kind
            );
        }
    }
    Ok(())
}

fn forward_excerpt_to_pane(
    term: &dyn TerminalBackend,
    pid: &str,
    title: &str,
    valid_url: &str,
    excerpt: &str,
) -> Result<()> {
    validate_agent_pane(term, pid)?;
    let short_title = if title.is_empty() { "untitled" } else { title };
    let short_excerpt: String = excerpt.chars().take(280).collect();
    let summary = format!(
        "[t0 browser] {} ({}) {}",
        sanitize_single_line(short_title),
        valid_url,
        sanitize_single_line(&short_excerpt),
    );
    term.send_text(pid, &summary)
}

fn sanitize_single_line(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Extracts `<title>` and a concise visible-text excerpt from HTML DOM output,
/// stripping `<script>` and `<style>` blocks as well as markup tags.
pub fn extract_title_and_excerpt(html: &str, max_chars: usize) -> (String, String) {
    let lower = html.to_ascii_lowercase();
    let title = if let Some(start) = lower.find("<title")
        && let Some(gt) = lower[start..].find('>')
        && let Some(end) = lower[start + gt + 1..].find("</title>")
    {
        let raw_title = &html[start + gt + 1..start + gt + 1 + end];
        decode_basic_entities(&sanitize_single_line(raw_title))
    } else {
        String::new()
    };

    let stripped = strip_tag_blocks(&strip_tag_blocks(html, "script"), "style");
    let mut text = String::with_capacity(stripped.len().min(max_chars * 2));
    let mut in_tag = false;
    for ch in stripped.chars() {
        match ch {
            '<' => {
                in_tag = true;
                text.push(' ');
            }
            '>' => {
                in_tag = false;
                text.push(' ');
            }
            _ if !in_tag => text.push(ch),
            _ => {}
        }
    }

    let decoded = decode_basic_entities(&sanitize_single_line(&text));
    let excerpt: String = decoded.chars().take(max_chars).collect();
    (title, excerpt)
}

fn strip_tag_blocks(html: &str, tag: &str) -> String {
    let open_pat = format!("<{tag}");
    let close_pat = format!("</{tag}>");
    let lower = html.to_ascii_lowercase();
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0;

    while let Some(rel_start) = lower[cursor..].find(&open_pat) {
        let start = cursor + rel_start;
        out.push_str(&html[cursor..start]);
        if let Some(rel_end) = lower[start..].find(&close_pat) {
            cursor = start + rel_end + close_pat.len();
        } else {
            cursor = html.len();
            break;
        }
    }
    out.push_str(&html[cursor..]);
    out
}

fn decode_basic_entities(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_inspect_url_rejects_unsafe_schemes_and_control_chars() {
        assert!(validate_inspect_url("http://127.0.0.1:7420").is_ok());
        assert!(validate_inspect_url("https://example.com/app?x=1").is_ok());

        for bad in [
            "",
            "   ",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<h1>hi</h1>",
            "http://",
            "https://example.com/a\nb",
            "http://example.com/with space",
        ] {
            assert!(
                validate_inspect_url(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn extract_title_and_excerpt_strips_scripts_styles_and_tags() {
        let html = r#"
        <html>
          <head>
            <title>Dashboard &amp; Status</title>
            <style>body { color: red; }</style>
            <script>console.log("secret");</script>
          </head>
          <body>
            <h1>Hello   World</h1>
            <p>Agents &lt;ready&gt;</p>
          </body>
        </html>
        "#;
        let (title, excerpt) = extract_title_and_excerpt(html, 200);
        assert_eq!(title, "Dashboard & Status");
        assert!(!excerpt.contains("color: red"));
        assert!(!excerpt.contains("console.log"));
        assert!(excerpt.contains("Hello World Agents <ready>"));
    }

    #[test]
    fn forward_excerpt_requires_agent_pane_and_omits_submit_newline() {
        use std::sync::Mutex;
        use t0_terminal::{Capabilities, PaneInfo, SplitDirection};

        struct MockTerm {
            panes: Vec<PaneInfo>,
            sent: Mutex<Vec<(String, String)>>,
        }

        impl TerminalBackend for MockTerm {
            fn name(&self) -> &'static str {
                "mock"
            }
            fn capabilities(&self) -> Capabilities {
                Capabilities {
                    can_list: true,
                    can_spawn: false,
                    can_read: false,
                    can_send: true,
                    can_focus: false,
                    can_kill: false,
                }
            }
            fn self_pane_id(&self) -> Option<String> {
                None
            }
            fn list_panes(&self) -> Result<Vec<PaneInfo>> {
                Ok(self.panes.clone())
            }
            fn get_text(&self, _: &str, _: Option<i32>, _: bool) -> Result<String> {
                Ok(String::new())
            }
            fn send_text(&self, pane_id: &str, text: &str) -> Result<()> {
                self.sent
                    .lock()
                    .unwrap()
                    .push((pane_id.to_string(), text.to_string()));
                Ok(())
            }
            fn spawn_tab(&self, _: &Path, _: &[String]) -> Result<Option<String>> {
                Ok(None)
            }
            fn split_pane(
                &self,
                _: Option<&str>,
                _: SplitDirection,
                _: u8,
                _: &Path,
                _: &[String],
            ) -> Result<Option<String>> {
                Ok(None)
            }
            fn focus_pane(&self, _: &str) -> Result<()> {
                Ok(())
            }
            fn kill_pane(&self, _: &str) -> Result<()> {
                Ok(())
            }
        }

        let pane = |id: &str, kind: PaneKind| PaneInfo {
            pane_id: id.into(),
            tab_id: "1".into(),
            window_id: "1".into(),
            title: "t".into(),
            cwd: None,
            cols: 80,
            rows: 24,
            is_active: false,
            kind,
        };
        let term = MockTerm {
            panes: vec![
                pane("1", PaneKind::Sidebar),
                pane("2", PaneKind::IdleShell),
                pane("3", PaneKind::BusyShell),
                pane("4", PaneKind::Agent("claude".into())),
            ],
            sent: Mutex::new(Vec::new()),
        };

        for non_agent in ["1", "2", "3", "999"] {
            assert!(
                forward_excerpt_to_pane(&term, non_agent, "Title", "http://127.0.0.1", "rm -rf /")
                    .is_err(),
                "expected refusal for pane {non_agent}"
            );
        }
        assert!(term.sent.lock().unwrap().is_empty());

        forward_excerpt_to_pane(
            &term,
            "4",
            "App\nTitle",
            "http://127.0.0.1:7420",
            "hello\r\nworld",
        )
        .unwrap();
        let sent = term.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "4");
        assert!(!sent[0].1.ends_with('\n'));
        assert!(!sent[0].1.ends_with('\r'));
        assert!(!sent[0].1.chars().any(char::is_control));
    }
}
