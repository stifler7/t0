use anyhow::{Context, Result, anyhow, bail};
use serde_json::Value;
use std::fmt;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};
use t0_core::{HostConfig, T0Config};
use t0_server::{validate_bind_ip, validate_safe_id};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedHostUrl {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub base_path: String,
    pub canonical: String,
}

impl fmt::Display for ValidatedHostUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical)
    }
}

/// Validates a federated host base URL.
/// Requires `http://` or `https://` AND strict loopback (`127.0.0.1`, `::1`, `localhost`)
/// or Tailscale (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`) IP literals via `t0_server::validate_bind_ip`.
/// Rejects public IPs, LAN IPs, arbitrary hostnames, embedded credentials, control chars, and non-HTTP schemes.
pub fn validate_host_url(raw: &str) -> Result<ValidatedHostUrl> {
    if raw.chars().any(char::is_control) {
        bail!("host URL must not contain control characters");
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("host URL cannot be empty");
    }
    if trimmed.chars().any(char::is_whitespace) {
        bail!("host URL must not contain whitespace");
    }

    let (scheme, rest) = if let Some(r) = trimmed.strip_prefix("http://") {
        ("http".to_string(), r)
    } else if let Some(r) = trimmed.strip_prefix("https://") {
        ("https".to_string(), r)
    } else if trimmed
        .get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
    {
        ("http".to_string(), &trimmed[7..])
    } else if trimmed
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        ("https".to_string(), &trimmed[8..])
    } else {
        bail!("host URL must start with http:// or https://");
    };

    if rest.contains('?') || rest.contains('#') {
        bail!("host URL must not contain query or fragment components");
    }

    let (authority, path_raw) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };

    if authority.is_empty() {
        bail!("host URL missing authority/host");
    }
    if authority.contains('@') {
        bail!("host URL must not contain embedded userinfo credentials");
    }

    let default_port: u16 = if scheme == "https" { 443 } else { 80 };
    let (host, port, is_ipv6) = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some(end_bracket) = bracketed.find(']') else {
            bail!("host URL has unclosed IPv6 bracket");
        };
        let ip_str = &bracketed[..end_bracket];
        let after = &bracketed[end_bracket + 1..];
        let port = if after.is_empty() {
            default_port
        } else if let Some(port_str) = after.strip_prefix(':') {
            parse_port(port_str)?
        } else {
            bail!("invalid authority after IPv6 literal");
        };
        (ip_str.to_string(), port, true)
    } else if let Some((h, port_str)) = authority.rsplit_once(':') {
        if h.contains(':') {
            bail!("IPv6 host literals must be enclosed in brackets [...]");
        }
        (h.to_string(), parse_port(port_str)?, false)
    } else {
        (authority.to_string(), default_port, false)
    };

    if host.is_empty() {
        bail!("host URL missing host");
    }

    if !host.eq_ignore_ascii_case("localhost") {
        let ip: IpAddr = host.parse().map_err(|_| {
            anyhow!(
                "refusing non-IP host '{host}': only 'localhost' or loopback/Tailscale IP literals are allowed"
            )
        })?;
        validate_bind_ip(ip)?;
    }

    let base_path = path_raw.trim_end_matches('/').to_string();
    let host_fmt = if is_ipv6 {
        format!("[{host}]")
    } else {
        host.to_ascii_lowercase()
    };
    let canonical = if port == default_port {
        format!("{scheme}://{host_fmt}{base_path}")
    } else {
        format!("{scheme}://{host_fmt}:{port}{base_path}")
    };

    Ok(ValidatedHostUrl {
        scheme,
        host: if host.eq_ignore_ascii_case("localhost") {
            "localhost".to_string()
        } else {
            host
        },
        port,
        base_path,
        canonical,
    })
}

fn parse_port(raw: &str) -> Result<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        bail!("invalid port '{raw}'");
    }
    let port: u16 = raw
        .parse()
        .with_context(|| format!("parsing port '{raw}'"))?;
    if port == 0 {
        bail!("port must be 1..=65535");
    }
    Ok(port)
}

fn validate_env_var_name(name: &str) -> Result<()> {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        bail!("token_env must not be empty");
    };
    if !(first.is_ascii_alphabetic() || first == b'_')
        || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        bail!("token_env '{name}' must be a valid environment variable identifier");
    }
    Ok(())
}

pub fn cmd_host_list(cfg: &T0Config, json_out: bool) -> Result<()> {
    if json_out {
        println!("{}", serde_json::to_string_pretty(&cfg.hosts)?);
        return Ok(());
    }
    if cfg.hosts.is_empty() {
        println!("No remote hosts configured. Use `t0 host add <name> --url <url>`.");
        return Ok(());
    }
    for (name, h) in &cfg.hosts {
        let ssh = h.ssh.as_deref().unwrap_or("-");
        println!(
            "{:<16} {:<34} token_env={:<18} ssh={}",
            name, h.url, h.token_env, ssh
        );
    }
    Ok(())
}

pub fn cmd_host_add(
    cfg: &mut T0Config,
    path: &Path,
    name: &str,
    url: &str,
    token_env: &str,
    ssh: Option<String>,
) -> Result<()> {
    validate_safe_id(name)?;
    let validated = validate_host_url(url)?;
    validate_env_var_name(token_env.trim())?;

    let clean_ssh = match ssh {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else {
                if trimmed.starts_with('-')
                    || trimmed.contains(';')
                    || trimmed.chars().any(char::is_control)
                {
                    bail!("invalid ssh target '{trimmed}'");
                }
                Some(trimmed.to_string())
            }
        }
        None => None,
    };

    cfg.hosts.insert(
        name.to_string(),
        HostConfig {
            url: validated.canonical.clone(),
            token_env: token_env.trim().to_string(),
            ssh: clean_ssh,
        },
    );
    cfg.save(path)?;
    println!("Added host '{}' -> {}", name, validated.canonical);
    Ok(())
}

pub fn cmd_host_ping(cfg: &T0Config, name: &str) -> Result<()> {
    let started = Instant::now();
    let val = fetch_remote_json(cfg, name, "/api/health")?;
    let elapsed_ms = started.elapsed().as_millis();
    let ok = val.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if !ok {
        bail!("host '{name}' returned unexpected health payload: {val}");
    }
    println!("host '{name}' reachable ({elapsed_ms} ms): ok=true");
    Ok(())
}

pub fn fetch_remote_json(cfg: &T0Config, host_name: &str, api_path: &str) -> Result<Value> {
    validate_safe_id(host_name)?;
    let host = cfg
        .hosts
        .get(host_name)
        .ok_or_else(|| anyhow!("unknown host '{host_name}'"))?;
    let parsed = validate_host_url(&host.url)?;

    if parsed.scheme != "http" {
        bail!(
            "unsupported remote host scheme '{}' for '{}': use http:// over Tailscale (t0 daemon serves plain HTTP inside the encrypted Tailscale tunnel)",
            parsed.scheme,
            host_name
        );
    }

    let token = std::env::var(&host.token_env)
        .map_err(|_| {
            anyhow!(
                "missing bearer token env '{}' for host '{host_name}'",
                host.token_env
            )
        })?
        .trim()
        .to_string();
    if token.is_empty() || token.chars().any(char::is_control) {
        bail!(
            "bearer token in '{}' for host '{host_name}' is empty or invalid",
            host.token_env
        );
    }

    let ip: IpAddr = if parsed.host == "localhost" {
        IpAddr::V4(Ipv4Addr::LOCALHOST)
    } else {
        parsed.host.parse()?
    };
    let addr = SocketAddr::new(ip, parsed.port);

    let normalized_api = if api_path.starts_with('/') {
        api_path.to_string()
    } else {
        format!("/{api_path}")
    };
    let request_path = format!("{}{}", parsed.base_path, normalized_api);
    let host_header = match ip {
        IpAddr::V6(_) => format!("[{}]:{}", parsed.host, parsed.port),
        IpAddr::V4(_) => format!("{}:{}", parsed.host, parsed.port),
    };

    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .with_context(|| format!("connecting to host '{host_name}' at {addr}"))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let req = format!(
        "GET {request_path} HTTP/1.1\r\nHost: {host_header}\r\nAuthorization: Bearer {token}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .with_context(|| format!("sending HTTP request to '{host_name}'"))?;
    stream.flush()?;

    let mut raw_resp = Vec::new();
    stream
        .take(4 * 1024 * 1024)
        .read_to_end(&mut raw_resp)
        .with_context(|| format!("reading HTTP response from '{host_name}'"))?;

    parse_http_json_response(&raw_resp, host_name)
}

fn parse_http_json_response(raw: &[u8], host_name: &str) -> Result<Value> {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| anyhow!("malformed HTTP response from '{host_name}'"))?;
    let head = String::from_utf8_lossy(&raw[..sep]);
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| anyhow!("missing HTTP status line from '{host_name}'"))?;
    let status_code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow!("invalid HTTP status line from '{host_name}': {status_line}"))?;

    let mut is_chunked = false;
    let mut content_length: Option<usize> = None;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                is_chunked = true;
            } else if key == "content-length" {
                let len = val.parse::<usize>().with_context(|| {
                    format!("invalid Content-Length '{val}' from '{host_name}'")
                })?;
                content_length = Some(len);
            }
        }
    }

    let raw_body = &raw[sep + 4..];
    let body_bytes: Vec<u8> = if is_chunked {
        decode_chunked_body(raw_body)?
    } else if let Some(len) = content_length {
        if raw_body.len() < len {
            bail!(
                "truncated HTTP body from '{host_name}': expected {len} bytes, got {}",
                raw_body.len()
            );
        }
        raw_body[..len].to_vec()
    } else {
        raw_body.to_vec()
    };

    if !(200..300).contains(&status_code) {
        let preview = String::from_utf8_lossy(&body_bytes);
        bail!(
            "host '{host_name}' returned HTTP {status_code}: {}",
            preview.trim()
        );
    }

    serde_json::from_slice(&body_bytes)
        .with_context(|| format!("parsing JSON body from host '{host_name}'"))
}

fn decode_chunked_body(mut input: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut saw_terminating_chunk = false;
    while let Some(pos) = input.windows(2).position(|w| w == b"\r\n") {
        let size_line = std::str::from_utf8(&input[..pos])
            .context("invalid UTF-8 in chunk size")?
            .split(';')
            .next()
            .unwrap_or("")
            .trim();
        let size = usize::from_str_radix(size_line, 16)
            .with_context(|| format!("invalid chunk size '{size_line}'"))?;
        input = &input[pos + 2..];
        if size == 0 {
            saw_terminating_chunk = true;
            break;
        }
        let needed = size
            .checked_add(2)
            .ok_or_else(|| anyhow!("chunked HTTP body size overflow"))?;
        if input.len() < needed {
            bail!("truncated chunked HTTP body");
        }
        if &input[size..size + 2] != b"\r\n" {
            bail!("malformed chunked HTTP body: missing CRLF terminator after chunk");
        }
        out.extend_from_slice(&input[..size]);
        input = &input[needed..];
    }
    if !saw_terminating_chunk {
        bail!("truncated chunked HTTP body: missing terminating 0 chunk");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_host_url_enforces_loopback_and_tailscale_only() {
        for ok in [
            "http://127.0.0.1:7420",
            "http://localhost:7420/",
            "https://[::1]:7420",
            "http://100.64.0.1:7420",
            "https://100.100.42.7:7420",
            "http://[fd7a:115c:a1e0::1]:7420",
        ] {
            assert!(validate_host_url(ok).is_ok(), "expected ok for {ok}");
        }

        for bad in [
            "",
            "file:///etc/passwd",
            "ftp://127.0.0.1:21",
            "http://0.0.0.0:7420",
            "http://[::]:7420",
            "http://8.8.8.8:7420",
            "http://192.168.1.50:7420",
            "http://10.0.0.5:7420",
            "http://example.com:7420",
            "http://user:pass@127.0.0.1:7420",
            "http://127.0.0.1:7420\n",
            "http://127.0.0.1:7420?foo=bar",
        ] {
            assert!(
                validate_host_url(bad).is_err(),
                "expected rejection for {bad}"
            );
        }
    }

    #[test]
    fn parse_http_json_response_handles_content_length_and_chunked() {
        let cl_resp = b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\n\r\n{\"ok\":true}";
        let val = parse_http_json_response(cl_resp, "box1").unwrap();
        assert_eq!(val["ok"], true);

        let chunked_resp =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"ok\r\n7\r\n\":true}\r\n0\r\n\r\n";
        let val2 = parse_http_json_response(chunked_resp, "box1").unwrap();
        assert_eq!(val2["ok"], true);

        let err_resp = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 12\r\n\r\nunauthorized";
        assert!(parse_http_json_response(err_resp, "box1").is_err());

        // Truncated Content-Length body must be rejected.
        let trunc_cl = b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\n{\"ok\":true}";
        assert!(parse_http_json_response(trunc_cl, "box1").is_err());

        // Missing terminating 0\r\n chunk must be rejected (even if body is valid JSON so far).
        let missing_zero =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nb\r\n{\"ok\":true}\r\n";
        assert!(parse_http_json_response(missing_zero, "box1").is_err());

        // Missing CRLF after chunk payload must be rejected.
        let missing_crlf =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nb\r\n{\"ok\":true}XX0\r\n\r\n";
        assert!(parse_http_json_response(missing_crlf, "box1").is_err());
    }
}
