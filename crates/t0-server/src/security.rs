use anyhow::{Context, Result, anyhow, bail};
use axum::http::{HeaderMap, header};
use rand::RngCore;
use rand::rngs::OsRng;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use subtle::ConstantTimeEq;

/// Hard security boundary: ONLY allows binding to loopback (`127.0.0.0/8`, `::1`),
/// Tailscale CGNAT IPv4 (`100.64.0.0/10`), or Tailscale IPv6 ULA (`fd7a:115c:a1e0::/48`).
/// Explicitly rejects `0.0.0.0`, `::`, LAN addresses, and public IPs.
pub fn validate_bind_ip(ip: IpAddr) -> Result<()> {
    if is_allowed_bind_ip(ip) {
        return Ok(());
    }
    bail!(
        "refusing to bind t0-server to disallowed address '{ip}': \
         only loopback (127.0.0.1 / ::1) and Tailscale (100.64.0.0/10 / fd7a:115c:a1e0::/48) are permitted"
    )
}

fn is_allowed_bind_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_allowed_ipv4(v4),
        IpAddr::V6(v6) => is_allowed_ipv6(v6),
    }
}

fn is_allowed_ipv4(v4: Ipv4Addr) -> bool {
    if v4.is_unspecified() {
        return false;
    }
    if v4.is_loopback() {
        return true;
    }
    // Tailscale IPv4 CGNAT range: 100.64.0.0/10 (100.64.0.0 ..= 100.127.255.255)
    let octets = v4.octets();
    octets[0] == 100 && (octets[1] & 0b1100_0000) == 64
}

fn is_allowed_ipv6(v6: Ipv6Addr) -> bool {
    if v6.is_unspecified() {
        return false;
    }
    if v6.is_loopback() {
        return true;
    }
    // Tailscale IPv6 ULA range: fd7a:115c:a1e0::/48
    let segs = v6.segments();
    segs[0] == 0xfd7a && segs[1] == 0x115c && segs[2] == 0xa1e0
}

/// Resolves a config bind specifier (`"loopback"`, `"tailscale"`, or an explicit IP)
/// into a validated `SocketAddr`.
pub fn resolve_bind_addr(bind: &str, port: u16) -> Result<SocketAddr> {
    let trimmed = bind.trim();
    let ip: IpAddr = match trimmed.to_ascii_lowercase().as_str() {
        "loopback" | "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
        "tailscale" => {
            let ts = t0_core::tailscale_ip().ok_or_else(|| {
                anyhow!(
                    "tailscale IP not detected; set server.bind = \"127.0.0.1\" for local-only mode"
                )
            })?;
            ts.parse::<IpAddr>()
                .with_context(|| format!("parsing detected tailscale IP '{ts}'"))?
        }
        _ => trimmed
            .parse::<IpAddr>()
            .with_context(|| format!("invalid bind IP '{trimmed}'"))?,
    };
    validate_bind_ip(ip)?;
    Ok(SocketAddr::new(ip, port))
}

/// Constant-time token comparison backed by `subtle::ConstantTimeEq`.
/// Rejects empty tokens unconditionally.
pub fn constant_time_token_eq(expected: &str, provided: &str) -> bool {
    if expected.is_empty() || provided.is_empty() {
        return false;
    }
    bool::from(expected.as_bytes().ct_eq(provided.as_bytes()))
}

/// Extracts `Bearer <token>` from the HTTP `Authorization` header.
pub fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() { None } else { Some(token) }
}

/// Loads an existing 256-bit hex auth token from `path`, or generates and persists a
/// fresh cryptographically random 32-byte (64 hex chars) token (`0600` on Unix).
pub fn load_or_create_token(path: &Path) -> Result<String> {
    if path.exists() {
        let existing = fs::read_to_string(path)
            .with_context(|| format!("reading auth token {}", path.display()))?;
        let trimmed = existing.trim().to_string();
        if trimmed.len() >= 32 && trimmed.chars().all(|c| !c.is_whitespace()) {
            return Ok(trimmed);
        }
        bail!(
            "existing auth token at {} is invalid or too short; remove it to regenerate",
            path.display()
        );
    }

    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating token directory {}", parent.display()))?;
    }

    // Write atomically to a unique temp file then publish without clobbering a concurrent winner.
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(
        ".auth.token.{}-{}.tmp",
        std::process::id(),
        hex.get(..8).unwrap_or("0")
    ));
    write_secret_file(&tmp, &hex)?;
    match fs::hard_link(&tmp, path) {
        Ok(()) => {
            let _ = fs::remove_file(&tmp);
            Ok(hex)
        }
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&tmp);
            let existing = fs::read_to_string(path)
                .with_context(|| format!("reading winning auth token {}", path.display()))?;
            let trimmed = existing.trim().to_string();
            if trimmed.len() >= 32 && trimmed.chars().all(|c| !c.is_whitespace()) {
                Ok(trimmed)
            } else {
                bail!("winning auth token at {} is invalid", path.display());
            }
        }
        Err(_) => {
            // Fallback for filesystems that disallow hard links.
            let _ = fs::remove_file(&tmp);
            write_secret_file(path, &hex)?;
            Ok(hex)
        }
    }
}

fn write_secret_file(path: &Path, content: &str) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("creating secret file {}", path.display()))?;
        file.write_all(content.as_bytes())
            .with_context(|| format!("writing secret file {}", path.display()))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("setting 0600 permissions on {}", path.display()))?;
        Ok(())
    }

    #[cfg(not(unix))]
    {
        fs::write(path, content)
            .with_context(|| format!("writing secret file {}", path.display()))?;
        // Restrict Windows DACL to current user, SYSTEM, and Administrators (remove inherited ACLs).
        if let Ok(user) = std::env::var("USERNAME")
            && !user.is_empty()
            && !user.contains([';', '&', '|', '\0'])
        {
            let _ = std::process::Command::new("icacls")
                .arg(path)
                .arg("/inheritance:r")
                .arg("/grant:r")
                .arg(format!("{user}:(F)"))
                .arg("*S-1-5-18:(F)")
                .arg("*S-1-5-32-544:(F)")
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        Ok(())
    }
}

/// Validates WebSocket `Origin` header to prevent Cross-Site WebSocket Hijacking (CSWSH).
///
/// - If `Origin` is present, its authority (`host[:port]`) must exactly match `Host` and
///   its scheme must be `http` or `https`.
/// - If `Origin` is absent (non-browser clients), requires an `Authorization: Bearer` header.
pub fn validate_ws_origin(headers: &HeaderMap) -> bool {
    let Some(origin_val) = headers.get(header::ORIGIN) else {
        // Non-browser clients omit Origin; require explicit Authorization header.
        return extract_bearer_token(headers).is_some();
    };

    let Ok(origin_str) = origin_val.to_str() else {
        return false;
    };
    let origin_str = origin_str.trim();
    if origin_str.eq_ignore_ascii_case("null") || origin_str.is_empty() {
        return false;
    }

    let Some(rest) = origin_str
        .strip_prefix("http://")
        .or_else(|| origin_str.strip_prefix("https://"))
    else {
        return false;
    };

    // Origin must not contain path/query/fragment/userinfo
    if rest.contains('/') || rest.contains('?') || rest.contains('#') || rest.contains('@') {
        return false;
    }

    let Some(host_val) = headers.get(header::HOST) else {
        return false;
    };
    let Ok(host_str) = host_val.to_str() else {
        return false;
    };

    rest.eq_ignore_ascii_case(host_str.trim())
}

/// Validates a path parameter identifier (pane ID, bot name, etc.) against traversal,
/// CLI flag injection, and terminal match-expression injection.
/// Allowed format: `^[A-Za-z0-9][A-Za-z0-9._:-]{0,63}$` (or tmux `%<digits>`).
pub fn validate_safe_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 64 {
        bail!("identifier must be 1..=64 ASCII characters");
    }
    if id.contains("..") {
        bail!("identifier contains disallowed sequence '..'");
    }
    let bytes = id.as_bytes();
    let first_ok = bytes[0].is_ascii_alphanumeric()
        || (bytes[0] == b'%' && bytes.len() > 1 && bytes[1..].iter().all(u8::is_ascii_digit));
    if !first_ok {
        bail!("identifier must start with an ASCII letter or digit");
    }
    if bytes[0] != b'%'
        && !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'_' | b':' | b'-'))
    {
        bail!("identifier contains disallowed characters");
    }
    Ok(())
}
