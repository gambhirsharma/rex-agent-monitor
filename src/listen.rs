// Bind the dashboard on localhost and, when asked, on this machine's Tailscale addresses.
use std::collections::HashSet;
use std::process::Command;
use std::sync::OnceLock;
use tiny_http::Server;

/// Dedicated dashboard port. Unregistered with IANA, outside common dev-server defaults, and below the ephemeral range.
pub const DEFAULT_PORT: u16 = 18742;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListenMode {
    Local,
    Tailscale,
}

pub fn listen_mode() -> ListenMode {
    match std::env::var("REX_LISTEN") {
        Ok(v) if v.trim().eq_ignore_ascii_case("tailscale") => ListenMode::Tailscale,
        _ => ListenMode::Local,
    }
}

pub fn requested_port() -> u16 {
    std::env::var("PORT").ok().and_then(|p| p.parse().ok()).filter(|p| *p > 0).unwrap_or(DEFAULT_PORT)
}

pub fn requested_host() -> String {
    std::env::var("HOST").ok().filter(|h| !h.is_empty()).unwrap_or_else(|| "127.0.0.1".into())
}

/// True when a single bind on this host already covers every interface, including Tailscale.
pub fn covers_all_interfaces(host: &str) -> bool {
    matches!(host, "0.0.0.0" | "::" | "[::]" | "*")
}

pub fn http_url(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("http://[{host}]:{port}")
    } else {
        format!("http://{host}:{port}")
    }
}

pub fn bind_addr(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

pub fn bind_http(host: &str, port: u16) -> Result<Server, String> {
    Server::http(bind_addr(host, port).as_str()).map_err(|e| e.to_string())
}

/// Addresses currently assigned to Tailscale (`tailscale0`, or the 100.64/10 and fd7a:115c:a1e0::/48 ranges).
pub fn tailscale_addrs() -> Vec<String> {
    let mut addrs = addrs_from_ip_cmd();
    if addrs.is_empty() {
        addrs = addrs_from_tailscale_cli();
    }
    addrs.sort();
    addrs.dedup();
    addrs
}

pub fn parse_ip_addr_output(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let _idx = parts.next();
        let iface = parts.next().unwrap_or("").trim_end_matches(':');
        let mut family = "";
        let mut cidr = "";
        while let Some(tok) = parts.next() {
            if tok == "inet" || tok == "inet6" {
                family = tok;
                cidr = parts.next().unwrap_or("");
                break;
            }
        }
        if family.is_empty() || cidr.is_empty() {
            continue;
        }
        let ip = cidr.split('/').next().unwrap_or("");
        if ip.is_empty() || ip.starts_with("fe80:") {
            continue;
        }
        if iface == "tailscale0" || is_tailscale_ip(ip) {
            out.push(ip.to_string());
        }
    }
    out
}

pub fn is_tailscale_ip(ip: &str) -> bool {
    if let Ok(v4) = ip.parse::<std::net::Ipv4Addr>() {
        let o = v4.octets();
        return o[0] == 100 && (o[1] & 0b1100_0000) == 0b0100_0000; // 100.64.0.0/10
    }
    ip.to_ascii_lowercase().starts_with("fd7a:115c:a1e0:")
}

/// Is this `Host` header one the dashboard is meant to be opened with?
///
/// A website can point its own domain at 127.0.0.1 or a Tailscale address (DNS rebinding) and
/// then read the dashboard and send it actions as if it were the same site. The browser still
/// sends that domain as `Host`, so names are checked. IP addresses can't be rebound, and
/// Tailscale controls every *.ts.net record.
pub fn host_allowed(header: &str, extra: &[String]) -> bool {
    let h = header.trim().to_ascii_lowercase();
    let name = match h.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => h.split(':').next().unwrap_or(""),
    }
    .trim_end_matches('.');
    if name.is_empty() {
        return false;
    }
    name.parse::<std::net::IpAddr>().is_ok()
        || name == "localhost"
        || name.ends_with(".localhost")
        || name.ends_with(".ts.net")
        || extra.iter().any(|e| e == name)
}

/// Names allowed besides the built-in ones: this machine's own, `HOST`, and `REX_ALLOWED_HOSTS` (comma-separated).
pub fn extra_hosts() -> &'static [String] {
    static E: OnceLock<Vec<String>> = OnceLock::new();
    E.get_or_init(|| {
        let own = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
        let listed = std::env::var("REX_ALLOWED_HOSTS").unwrap_or_default();
        std::iter::once(own.as_str())
            .chain(std::iter::once(requested_host().as_str()))
            .chain(listed.split(','))
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

pub fn unique_hosts(hosts: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for h in hosts {
        if seen.insert(h.clone()) {
            out.push(h);
        }
    }
    out
}

fn addrs_from_ip_cmd() -> Vec<String> {
    match Command::new("ip").args(["-o", "addr", "show"]).output() {
        Ok(o) if o.status.success() => parse_ip_addr_output(&String::from_utf8_lossy(&o.stdout)),
        _ => Vec::new(),
    }
}

fn addrs_from_tailscale_cli() -> Vec<String> {
    let mut out = Vec::new();
    for flag in ["-4", "-6"] {
        if let Ok(o) = Command::new("tailscale").args(["ip", flag]).output() {
            if o.status.success() {
                for line in String::from_utf8_lossy(&o.stdout).lines() {
                    let ip = line.trim();
                    if !ip.is_empty() && (is_tailscale_ip(ip) || ip.contains(':')) {
                        out.push(ip.to_string());
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tailscale_addresses_and_skips_link_local() {
        let sample = "\
1: lo    inet 127.0.0.1/8 scope host lo\\       valid_lft forever preferred_lft forever
4: tailscale0    inet 100.118.237.109/32 scope global tailscale0\\       valid_lft forever preferred_lft forever
4: tailscale0    inet6 fd7a:115c:a1e0::1039:ed6e/128 scope global \\       valid_lft forever preferred_lft forever
4: tailscale0    inet6 fe80::6ccb:38a7:7252:b596/64 scope link stable-privacy proto kernel_ll \\       valid_lft forever preferred_lft forever
2: wlan0    inet 192.168.1.20/24 scope global wlan0\\       valid_lft forever preferred_lft forever
";
        let addrs = parse_ip_addr_output(sample);
        assert_eq!(addrs, vec!["100.118.237.109".to_string(), "fd7a:115c:a1e0::1039:ed6e".to_string()]);
    }

    #[test]
    fn recognizes_tailscale_ranges() {
        assert!(is_tailscale_ip("100.64.0.1"));
        assert!(is_tailscale_ip("100.127.255.254"));
        assert!(!is_tailscale_ip("100.63.255.255"));
        assert!(!is_tailscale_ip("192.168.1.1"));
        assert!(is_tailscale_ip("fd7a:115c:a1e0::1"));
        assert!(!is_tailscale_ip("fe80::1"));
    }

    #[test]
    fn formats_ipv6_urls_with_brackets() {
        assert_eq!(http_url("127.0.0.1", DEFAULT_PORT), "http://127.0.0.1:18742");
        assert_eq!(http_url("fd7a:115c:a1e0::1", DEFAULT_PORT), "http://[fd7a:115c:a1e0::1]:18742");
        assert_eq!(bind_addr("fd7a:115c:a1e0::1", DEFAULT_PORT), "[fd7a:115c:a1e0::1]:18742");
    }

    #[test]
    fn only_known_host_names_are_allowed() {
        let extra = vec!["my-pc".to_string()];
        for h in ["127.0.0.1:18742", "localhost:18742", "LOCALHOST", "[::1]:18742", "100.64.0.1:18742", "[fd7a:115c:a1e0::1]:18742", "my-pc:18742", "my-pc.tail1234.ts.net:18742", "my-pc.tail1234.ts.net."] {
            assert!(host_allowed(h, &extra), "{h} should be allowed");
        }
        for h in ["", "evil.example", "evil.example:18742", "localhost.evil.example", "127.0.0.1.evil.example", "evilts.net", "ts.net.evil.example", "other-pc"] {
            assert!(!host_allowed(h, &extra), "{h} should be refused");
        }
    }

    #[test]
    fn wildcard_hosts_already_cover_tailscale() {
        assert!(!covers_all_interfaces("127.0.0.1"));
        assert!(covers_all_interfaces("0.0.0.0"));
    }
}
