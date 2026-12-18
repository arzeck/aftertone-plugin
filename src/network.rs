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

/// Returns true if an HTTP `Host` header value refers to a local loopback address.
pub fn is_loopback_host(host: &str) -> bool {
    let hostname = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or(host)
    } else {
        host.split(':').next().unwrap_or(host)
    };
    let lower = hostname.trim().to_ascii_lowercase();
    lower == "127.0.0.1" || lower == "localhost" || lower == "::1" || lower == "0.0.0.0"
}
