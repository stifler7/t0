use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Command;

pub fn home_dir() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        return home_dir().join(rest);
    }
    PathBuf::from(raw)
}

pub fn git_branch(dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["-C", &dir.to_string_lossy(), "branch", "--show-current"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

pub fn is_tailscale_cgnat(ip: Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 100 && (octets[1] & 0b1100_0000) == 64
}

fn is_tailscale_iface(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.contains("tailscale") {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("ts") {
        return rest.chars().next().is_some_and(|c| c.is_ascii_digit());
    }
    false
}

fn select_tailscale_ip<'a, I>(ifaces: I) -> Option<String>
where
    I: IntoIterator<Item = (&'a str, Ipv4Addr)>,
{
    for (name, ip) in ifaces {
        if is_tailscale_cgnat(ip) && is_tailscale_iface(name) {
            return Some(ip.to_string());
        }
    }
    None
}

fn tailscale_ip_from_if_addrs() -> Option<String> {
    let addrs = if_addrs::get_if_addrs().ok()?;
    select_tailscale_ip(addrs.iter().filter_map(|iface| match &iface.addr {
        if_addrs::IfAddr::V4(v4) => Some((iface.name.as_str(), v4.ip)),
        _ => None,
    }))
}

pub fn tailscale_ip() -> Option<String> {
    if let Some(ip) = tailscale_ip_from_if_addrs() {
        return Some(ip);
    }
    let out = Command::new("tailscale").args(["ip", "-4"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

pub fn command_exists(name: &str) -> bool {
    #[cfg(windows)]
    let finder = "where.exe";
    #[cfg(not(windows))]
    let finder = "which";

    Command::new(finder)
        .arg(name)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_tailscale_cgnat_range() {
        assert!(is_tailscale_cgnat(Ipv4Addr::new(100, 64, 0, 10)));
        assert!(is_tailscale_cgnat(Ipv4Addr::new(100, 127, 255, 255)));
        assert!(!is_tailscale_cgnat(Ipv4Addr::new(100, 63, 255, 255)));
        assert!(!is_tailscale_cgnat(Ipv4Addr::new(100, 128, 0, 0)));
        assert!(!is_tailscale_cgnat(Ipv4Addr::new(192, 168, 1, 1)));
    }

    #[test]
    fn test_select_tailscale_ip_requires_unambiguous_tailscale_iface() {
        let ifaces = [
            ("Ethernet", Ipv4Addr::new(100, 99, 0, 10)),
            ("utun4", Ipv4Addr::new(100, 64, 0, 20)),
            ("Tailscale0", Ipv4Addr::new(100, 64, 0, 10)),
        ];
        assert_eq!(select_tailscale_ip(ifaces), Some("100.64.0.10".to_string()));

        let ts_numbered = [("ts0", Ipv4Addr::new(100, 64, 0, 10))];
        assert_eq!(
            select_tailscale_ip(ts_numbered),
            Some("100.64.0.10".to_string())
        );

        let generic_cgnat = [
            ("Ethernet", Ipv4Addr::new(100, 99, 0, 10)),
            ("utun4", Ipv4Addr::new(100, 64, 0, 20)),
            ("wg0", Ipv4Addr::new(100, 64, 0, 30)),
            ("eth0", Ipv4Addr::new(100, 65, 1, 2)),
        ];
        assert_eq!(select_tailscale_ip(generic_cgnat), None);

        let none_cgnat = [("Tailscale0", Ipv4Addr::new(192, 168, 1, 10))];
        assert_eq!(select_tailscale_ip(none_cgnat), None);
    }
}
