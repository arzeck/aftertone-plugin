//! Network & Tailscale Detection
//! Checks whether Tailscale is actively connected and resolves its Tailscale IPv4 address.

use serde::Deserialize;
use std::net::{IpAddr, Ipv4Addr, UdpSocket};
use std::process::Command;

#[derive(Debug, Deserialize)]
struct TailscaleStatus {
    #[serde(rename = "BackendState")]
    backend_state: Option<String>,
    #[serde(rename = "Self")]
    self_node: Option<TailscaleSelf>,
}

#[derive(Debug, Deserialize)]
struct TailscaleSelf {
    #[serde(rename = "Online")]
    online: Option<bool>,
    #[serde(rename = "TailscaleIPs")]
    tailscale_ips: Option<Vec<String>>,
}

/// Checks if an IPv4 address belongs to Tailscale's CGNAT range (100.64.0.0/10).
pub fn is_tailscale_cgnat(ip: &Ipv4Addr) -> bool {
    let octets = ip.octets();
    octets[0] == 100 && (64..=127).contains(&octets[1])
}

/// Parses `tailscale status --json` output and returns the connected Tailscale IPv4 if running & online.
pub fn parse_tailscale_status_json(raw: &str) -> Option<String> {
    let status: TailscaleStatus = serde_json::from_str(raw).ok()?;
    if status.backend_state.as_deref() != Some("Running") {
        return None;
    }

    let self_node = status.self_node?;
    // If Online is explicitly false, treat as disconnected.
    if self_node.online == Some(false) {
        return None;
    }

    let ips = self_node.tailscale_ips?;
    for ip_str in ips {
        if let Ok(IpAddr::V4(ipv4)) = ip_str.trim().parse::<IpAddr>() {
            if is_tailscale_cgnat(&ipv4) {
                return Some(ipv4.to_string());
            }
        }
    }

    None
}

/// Detects an active Tailscale IPv4 address when Tailscale is connected.
/// First queries `tailscale status --json`, then falls back to checking the OS route to MagicDNS (100.100.100.100).
pub fn detect_tailscale_ip() -> Option<String> {
    let mut cmd = Command::new("tailscale");
    cmd.args(["status", "--json"]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x08000000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    if let Ok(output) = cmd.output() {
        if output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if let Some(ip) = parse_tailscale_status_json(&stdout) {
                return Some(ip);
            }
            // Tailscale CLI explicitly answered and is NOT Running/Online -> do not fall back to stale interface IP.
            return None;
        }
    }

    // Fallback when `tailscale` CLI is unavailable: query kernel route to Tailscale MagicDNS (100.100.100.100:53).
    if let Ok(socket) = UdpSocket::bind("0.0.0.0:0") {
        if socket.connect("100.100.100.100:53").is_ok() {
            if let Ok(local_addr) = socket.local_addr() {
                if let IpAddr::V4(ipv4) = local_addr.ip() {
                    if is_tailscale_cgnat(&ipv4) {
                        return Some(ipv4.to_string());
                    }
                }
            }
        }
    }

    None
}

/// Extracts the bare lowercase hostname from a `Host` header value (handling IPv6 brackets and ports).
pub fn extract_hostname(host: &str) -> String {
    let trimmed = host.trim();
    let hostname = if let Some(rest) = trimmed.strip_prefix('[') {
        rest.split(']').next().unwrap_or(trimmed)
    } else if trimmed.matches(':').count() == 1 {
        trimmed.split(':').next().unwrap_or(trimmed)
    } else {
        trimmed
    };
    hostname.trim().to_ascii_lowercase()
}

/// Returns true if an HTTP `Host` header value refers to a local loopback address.
pub fn is_loopback_host(host: &str) -> bool {
    let lower = extract_hostname(host);
    lower == "127.0.0.1" || lower == "localhost" || lower == "::1" || lower == "0.0.0.0"
}

/// Strictly parses an HTTP `Host` header as `[ipv6](:port)?` or `hostname(:port)?`.
/// Rejects malformed brackets, invalid ports, userinfo (`@`), paths (`/`), or trailing junk.
pub fn parse_host_header(host: &str) -> Option<String> {
    let trimmed = host.trim();
    if trimmed.is_empty()
        || trimmed
            .bytes()
            .any(|b| b <= 0x20 || matches!(b, b'@' | b'/' | b'\\' | b'?' | b'#'))
    {
        return None;
    }

    let (hostname, port_str) = if let Some(rest) = trimmed.strip_prefix('[') {
        let (addr, after) = rest.split_once(']')?;
        if addr.is_empty()
            || addr.contains(['[', ']'])
            || addr.parse::<std::net::Ipv6Addr>().is_err()
        {
            return None;
        }
        let port = if after.is_empty() {
            None
        } else {
            Some(after.strip_prefix(':')?)
        };
        (addr, port)
    } else if let Some((h, p)) = trimmed.split_once(':') {
        if h.is_empty() || p.contains(':') {
            return None;
        }
        (h, Some(p))
    } else {
        (trimmed, None)
    };

    if let Some(p) = port_str {
        if p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let port_num: u16 = p.parse().ok()?;
        if port_num == 0 {
            return None;
        }
    }

    Some(hostname.to_ascii_lowercase())
}

/// Validates an incoming HTTP `Host` header against loopback, active Tailscale IP, MagicDNS (`*.ts.net`),
/// and any explicitly configured `--host` / `AFTERTONE_PLUGIN_HOST`.
pub fn is_allowed_host_value(
    host_header: &str,
    active_tailscale_ip: Option<&str>,
    explicit_host: Option<&str>,
) -> bool {
    let Some(hostname) = parse_host_header(host_header) else {
        return false;
    };

    if let Some(explicit) = explicit_host {
        if explicit.trim() == "0.0.0.0" {
            return true;
        }
    }

    if hostname == "127.0.0.1" || hostname == "localhost" || hostname == "::1" {
        return true;
    }

    if hostname
        .strip_suffix(".ts.net")
        .is_some_and(|p| !p.is_empty())
    {
        return true;
    }

    if let Some(ts_host) = active_tailscale_ip {
        let ts_hostname = extract_hostname(ts_host);
        if !ts_hostname.is_empty() && hostname == ts_hostname {
            return true;
        }
    }

    if let Some(explicit) = explicit_host {
        let exp_hostname = extract_hostname(explicit);
        if !exp_hostname.is_empty() && hostname == exp_hostname {
            return true;
        }
    }

    false
}

/// Returns true if a CORS `Origin` header is allowed to access this addon server.
/// Allows desktop webviews (including Electron `Origin: null`), loopback, and Tailscale origins.
pub fn is_allowed_cors_origin(origin: &str) -> bool {
    let trimmed = origin.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.eq_ignore_ascii_case("null") {
        return true;
    }

    let lower = trimmed.to_ascii_lowercase();
    if lower == "file://"
        || lower.starts_with("file://")
        || lower.starts_with("app://")
        || lower.starts_with("capacitor://")
        || lower.starts_with("tauri://")
        || lower.starts_with("bitchord://")
    {
        return true;
    }

    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return false;
    }
    let Some(host_str) = parsed.host_str() else {
        return false;
    };
    let host_clean = extract_hostname(host_str);

    if host_clean == "127.0.0.1"
        || host_clean == "localhost"
        || host_clean == "::1"
        || host_clean == "tauri.localhost"
        || host_clean.ends_with(".tauri.localhost")
        || host_clean.ends_with(".ts.net")
    {
        return true;
    }

    if let Ok(ipv4) = host_clean.parse::<Ipv4Addr>() {
        return is_tailscale_cgnat(&ipv4);
    }

    false
}
