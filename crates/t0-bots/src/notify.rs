use anyhow::{Context, Result, bail};
use reqwest::Url;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::time::Duration;

/// Validates an outbound bot notification webhook URL against SSRF and unsafe schemes.
///
/// Rules:
/// - Rejects control characters, empty hosts, and URL credentials (`user:pass@`).
/// - Allows `https://` for public hosts (including loopback and Tailscale), while rejecting
///   explicit unspecified (`0.0.0.0`, `::`), link-local (`169.254.0.0/16`, `fe80::/10`),
///   RFC1918 (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`), and non-Tailscale ULA (`fc00::/7`).
/// - Allows `http://` strictly for loopback (`localhost`, `127.0.0.0/8`, `::1`) and
///   Tailscale (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`).
/// - Rejects all other schemes (`file://`, `ftp://`, etc.).
pub fn validate_webhook_url(raw: &str) -> Result<Url> {
    if raw.chars().any(|c| c.is_control()) {
        bail!("webhook URL must not contain control characters");
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("webhook URL cannot be empty");
    }

    let url = Url::parse(trimmed).context("invalid webhook URL")?;
    if !url.username().is_empty() || url.password().is_some() {
        bail!("webhook URL must not include embedded credentials");
    }

    let Some(host) = url.host_str() else {
        bail!("webhook URL must include a host");
    };
    if host.is_empty() {
        bail!("webhook URL host cannot be empty");
    }

    match url.scheme() {
        "https" => {
            if let Some(ip) = parse_host_ip(host)
                && is_disallowed_ip_for_https(ip)
            {
                bail!("https webhook URL targets disallowed non-public IP '{ip}'");
            }
            Ok(url)
        }
        "http" => {
            if !is_http_allowed_host(host) {
                bail!(
                    "http webhook URLs are only permitted for loopback or Tailscale hosts, got '{host}'"
                );
            }
            Ok(url)
        }
        other => bail!("unsupported webhook URL scheme '{other}'"),
    }
}

/// Returns `true` if `ip` is permitted for outbound webhook delivery under `is_https`.
pub fn is_allowed_webhook_ip(ip: IpAddr, is_https: bool) -> bool {
    if is_https {
        !is_disallowed_ip_for_https(ip)
    } else {
        match ip {
            IpAddr::V4(v4) => v4.is_loopback() || is_tailscale_v4(v4),
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    v4.is_loopback() || is_tailscale_v4(v4)
                } else {
                    v6.is_loopback() || is_tailscale_v6(v6)
                }
            }
        }
    }
}

/// Sends a webhook notification JSON payload (`text` and `content` keys for Slack/Discord
/// compatibility) with a 5-second timeout and redirects disabled.
/// Resolves non-IP hostnames and verifies every resolved address passes `is_allowed_webhook_ip`
/// before issuing the HTTP POST.
pub async fn send_webhook_notification(url: &str, title: &str, body: &str) -> Result<()> {
    let parsed = validate_webhook_url(url)?;
    let is_https = parsed.scheme() == "https";
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("webhook URL missing host"))?
        .to_string();
    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| anyhow::anyhow!("webhook URL missing port"))?;

    let pinned_addr = if let Some(ip) = parse_host_ip(&host) {
        if !is_allowed_webhook_ip(ip, is_https) {
            bail!(
                "webhook URL IP '{ip}' is disallowed for {} scheme",
                parsed.scheme()
            );
        }
        None
    } else {
        let resolved: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
            .await
            .with_context(|| format!("resolving webhook host '{host}:{port}'"))?
            .collect();
        if resolved.is_empty() {
            bail!("webhook host '{host}' resolved to no addresses");
        }
        for addr in &resolved {
            if !is_allowed_webhook_ip(addr.ip(), is_https) {
                bail!(
                    "webhook host '{host}' resolved to disallowed IP '{}' for {} scheme",
                    addr.ip(),
                    parsed.scheme()
                );
            }
        }
        resolved.into_iter().next()
    };

    let mut builder = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none());
    if let Some(addr) = pinned_addr {
        builder = builder.resolve(&host, addr);
    }
    let client = builder.build().context("building webhook HTTP client")?;

    let message = format!("{title}\n{body}");
    let payload = serde_json::json!({
        "text": message,
        "content": message,
    });

    let resp = client
        .post(parsed)
        .json(&payload)
        .send()
        .await
        .context("sending webhook notification")?;

    if !resp.status().is_success() {
        bail!("webhook notification failed with HTTP {}", resp.status());
    }
    Ok(())
}

fn parse_host_ip(host: &str) -> Option<IpAddr> {
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    bare.parse::<IpAddr>().ok()
}

fn is_tailscale_v4(ip: Ipv4Addr) -> bool {
    // 100.64.0.0/10 (CGNAT / Tailscale)
    (u32::from(ip) & 0xffc0_0000) == 0x6440_0000
}

fn is_tailscale_v6(ip: Ipv6Addr) -> bool {
    // fd7a:115c:a1e0::/48
    let s = ip.segments();
    s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
}

fn is_ipv6_link_local(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

fn is_ipv6_ula(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xfe00) == 0xfc00
}

fn is_http_allowed_host(host: &str) -> bool {
    if host.trim_end_matches('.').eq_ignore_ascii_case("localhost") {
        return true;
    }
    let Some(ip) = parse_host_ip(host) else {
        return false;
    };
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || is_tailscale_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                v4.is_loopback() || is_tailscale_v4(v4)
            } else {
                v6.is_loopback() || is_tailscale_v6(v6)
            }
        }
    }
}

fn is_disallowed_ip_for_https(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            if v4.is_loopback() || is_tailscale_v4(v4) {
                return false;
            }
            v4.is_unspecified()
                || v4.is_link_local()
                || v4.is_private()
                || v4.is_multicast()
                || v4.is_broadcast()
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_disallowed_ip_for_https(IpAddr::V4(v4));
            }
            if v6.is_loopback() || is_tailscale_v6(v6) {
                return false;
            }
            v6.is_unspecified() || v6.is_multicast() || is_ipv6_link_local(v6) || is_ipv6_ula(v6)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_allowed_webhook_ip_enforces_scheme_and_ssrf_rules() {
        let public_v4: IpAddr = "8.8.8.8".parse().unwrap();
        let meta_v4: IpAddr = "169.254.169.254".parse().unwrap();
        let rfc1918: IpAddr = "10.0.0.1".parse().unwrap();
        let loopback_v4: IpAddr = "127.0.0.1".parse().unwrap();
        let ts_v4: IpAddr = "100.64.0.1".parse().unwrap();
        let mapped_meta: IpAddr = "::ffff:169.254.169.254".parse().unwrap();
        let ula_v6: IpAddr = "fc00::1".parse().unwrap();
        let ts_v6: IpAddr = "fd7a:115c:a1e0::1".parse().unwrap();

        assert!(is_allowed_webhook_ip(public_v4, true));
        assert!(!is_allowed_webhook_ip(public_v4, false));

        assert!(!is_allowed_webhook_ip(meta_v4, true));
        assert!(!is_allowed_webhook_ip(meta_v4, false));
        assert!(!is_allowed_webhook_ip(rfc1918, true));
        assert!(!is_allowed_webhook_ip(rfc1918, false));
        assert!(!is_allowed_webhook_ip(mapped_meta, true));
        assert!(!is_allowed_webhook_ip(ula_v6, true));

        assert!(is_allowed_webhook_ip(loopback_v4, true));
        assert!(is_allowed_webhook_ip(loopback_v4, false));
        assert!(is_allowed_webhook_ip(ts_v4, true));
        assert!(is_allowed_webhook_ip(ts_v4, false));
        assert!(is_allowed_webhook_ip(ts_v6, true));
        assert!(is_allowed_webhook_ip(ts_v6, false));
    }
}
