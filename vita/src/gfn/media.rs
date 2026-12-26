//! Media endpoint and SDP routing helpers for the Vita WebRTC transport.
//!
//! The native streamer resolves the media endpoint before negotiation. Host
//! candidates which cannot be routed directly are rewritten to that endpoint;
//! relay-only offers remain explicitly unsupported. These helpers deliberately
//! do not depend on `str0m`, so their protocol rules can be tested on a host.

use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::Value;

pub const MAX_CANDIDATES: usize = 64;
pub const MAX_CANDIDATE_BYTES: usize = 4096;
pub const MAX_MEDIA_SECTIONS: usize = 8;

/// Parses an IP address or the numeric hostname form used by GFN
/// (`192-0-2-10.example.com`). Other hostnames must be resolved by the caller.
pub fn resolve_host(host: &str) -> Result<IpAddr> {
    if host.is_empty() || host.len() > 253 {
        bail!("invalid hostname length");
    }
    if let Ok(ip) = host.parse() {
        return Ok(ip);
    }
    if let Some(label) = host.split('.').next() {
        let octets = label
            .split('-')
            .map(str::parse::<u8>)
            .collect::<std::result::Result<Vec<_>, _>>();
        if let Ok(octets) = octets {
            if let Ok(octets) = <[u8; 4]>::try_from(octets) {
                return Ok(IpAddr::V4(octets.into()));
            }
        }
    }
    bail!("caller must resolve media hostname before starting WebRTC")
}

/// Resolves a media host, retaining the native numeric-host shortcut and
/// preferring an IPv4 DNS result when a hostname has both families.
pub fn resolve_media_host(host: &str) -> Result<IpAddr> {
    if let Ok(ip) = resolve_host(host) {
        return Ok(ip);
    }
    if host.is_empty() || host.len() > 253 {
        bail!("invalid hostname length");
    }
    let addresses = (host, 0)
        .to_socket_addrs()
        .with_context(|| format!("could not resolve media hostname {host}"))?;
    let mut first = None;
    for address in addresses {
        if address.is_ipv4() {
            return Ok(address.ip());
        }
        first.get_or_insert(address.ip());
    }
    first.ok_or_else(|| anyhow!("media endpoint DNS returned no address"))
}

fn value_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|value| u64::try_from(value).ok()))
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
}

fn media_endpoint_with(
    media: Option<&Value>,
    resolve: impl Fn(&str) -> Result<IpAddr>,
) -> Result<Option<SocketAddr>> {
    let Some(endpoint) = media else {
        return Ok(None);
    };
    if !matches!(value_u64(&endpoint["usage"]), Some(2 | 14 | 15 | 17)) {
        return Ok(None);
    }
    let host = endpoint["ip"]
        .as_str()
        .ok_or_else(|| anyhow!("media endpoint requires an IP address"))?;
    let port = value_u64(&endpoint["port"])
        .and_then(|port| u16::try_from(port).ok())
        .filter(|port| *port != 0)
        .ok_or_else(|| anyhow!("media port is outside 1..=65535"))?;
    Ok(Some(SocketAddr::new(resolve(host)?, port)))
}

/// Extracts a media endpoint without performing DNS. This is useful for
/// already-resolved session data and for deterministic protocol tests.
pub fn media_endpoint(media: Option<&Value>) -> Result<Option<SocketAddr>> {
    media_endpoint_with(media, resolve_host)
}

/// Extracts and, when necessary, resolves a media endpoint.
pub fn media_endpoint_with_dns(media: Option<&Value>) -> Result<Option<SocketAddr>> {
    media_endpoint_with(media, resolve_media_host)
}

struct NormalizedCandidate {
    text: String,
    relay: bool,
}

fn parse_candidate(text: &str, endpoint: Option<SocketAddr>) -> Result<Option<NormalizedCandidate>> {
    if text.len() > MAX_CANDIDATE_BYTES {
        bail!("WebRTC candidate exceeds 4096 bytes");
    }
    let text = text.trim();
    let text = text.strip_prefix("a=").unwrap_or(text);
    if text.is_empty() || text == "end-of-candidates" {
        return Ok(None);
    }
    let mut tokens = text
        .split_ascii_whitespace()
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if tokens.len() < 8 || !tokens[0].starts_with("candidate:") {
        bail!("malformed WebRTC candidate");
    }
    if !tokens[2].eq_ignore_ascii_case("udp") {
        return Ok(None);
    }
    let relay = tokens[7] == "relay";
    if let Some(endpoint) = endpoint {
        let needs_rewrite = match tokens[4].parse::<IpAddr>() {
            Ok(IpAddr::V4(ip)) => {
                ip.is_private() || ip.is_loopback() || ip.is_unspecified() || ip.is_link_local()
            }
            Ok(IpAddr::V6(ip)) => {
                ip.is_unique_local()
                    || ip.is_loopback()
                    || ip.is_unspecified()
                    || ip.is_unicast_link_local()
            }
            Err(_) => true,
        };
        if tokens[7] == "host" && needs_rewrite {
            tokens[4] = endpoint.ip().to_string();
            tokens[5] = endpoint.port().to_string();
        }
    }
    Ok(Some(NormalizedCandidate {
        text: tokens.join(" "),
        relay,
    }))
}

/// Normalizes one SDP or trickled candidate. The returned string has no `a=`
/// prefix; `None` means an empty, end-of-candidates, or non-UDP entry.
pub fn normalize_candidate(text: &str, endpoint: Option<SocketAddr>) -> Result<Option<String>> {
    Ok(parse_candidate(text, endpoint)?.map(|candidate| candidate.text))
}

/// Applies the native media-endpoint policy to an SDP offer. Candidates are
/// bounded, non-UDP entries are ignored, and relay-only offers are rejected.
pub fn normalize_offer(sdp: &str, endpoint: Option<SocketAddr>) -> Result<String> {
    let mut lines = Vec::new();
    let mut candidates = 0;
    let mut direct_candidates = 0;
    let mut relay_candidates = 0;
    let mut media_lines = 0;
    for line in sdp.lines() {
        if line.starts_with("a=candidate:") {
            candidates += 1;
            if candidates > MAX_CANDIDATES {
                bail!("too many ICE candidates");
            }
            if let Some(candidate) = parse_candidate(line, endpoint)? {
                if candidate.relay {
                    relay_candidates += 1;
                } else {
                    direct_candidates += 1;
                }
                lines.push(format!("a={}", candidate.text));
            }
        } else {
            if line.starts_with("m=") {
                media_lines += 1;
                if media_lines > MAX_MEDIA_SECTIONS {
                    bail!("too many SDP media sections");
                }
            }
            lines.push(line.to_owned());
        }
    }
    if relay_candidates > 0 && direct_candidates == 0 {
        bail!("native WebRTC currently supports direct UDP only; TURN relay gathering is unavailable");
    }
    Ok(lines.join("\r\n") + "\r\n")
}

/// Chooses a local UDP interface for the media peer, matching the native
/// routed-socket probe. The probe is only used to select the local address.
pub fn bind_routed_socket(peer: IpAddr) -> Result<UdpSocket> {
    let unspecified = if peer.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    };
    let probe = UdpSocket::bind(unspecified)?;
    probe.connect(SocketAddr::new(peer, 9))?;
    let socket = UdpSocket::bind(SocketAddr::new(probe.local_addr()?.ip(), 0))?;
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numeric_hosts_are_bounded_and_synthetic_ipv4_is_supported() {
        assert!(resolve_host("not-a-real-host.invalid").is_err());
        assert!(resolve_host("").is_err());
        assert_eq!(
            resolve_host("192-0-2-10.example.com").unwrap(),
            "192.0.2.10".parse::<IpAddr>().unwrap()
        );
        assert_eq!(
            resolve_host("2001:db8::1").unwrap(),
            "2001:db8::1".parse::<IpAddr>().unwrap()
        );
    }

    #[test]
    fn media_endpoint_accepts_historical_usage_and_rejects_bad_ports() {
        let endpoint = json!({"ip":"192.0.2.42","port":4444,"usage":15});
        assert_eq!(
            media_endpoint(Some(&endpoint)).unwrap(),
            Some("192.0.2.42:4444".parse().unwrap())
        );
        let unsupported = json!({"ip":"192.0.2.42","port":4444,"usage":3});
        assert_eq!(media_endpoint(Some(&unsupported)).unwrap(), None);
        let invalid = json!({"ip":"192.0.2.42","port":0,"usage":15});
        assert!(media_endpoint(Some(&invalid)).is_err());
        assert_eq!(media_endpoint(None).unwrap(), None);
    }

    #[test]
    fn candidate_normalization_rewrites_only_routable_host_udp() {
        let endpoint: SocketAddr = "192.0.2.42:4444".parse().unwrap();
        let host = normalize_candidate(
            "candidate:1 1 udp 2130706431 127.0.0.1 9 typ host",
            Some(endpoint),
        )
        .unwrap()
        .unwrap();
        assert!(host.contains("192.0.2.42 4444 typ host"));
        let relay = normalize_candidate(
            "candidate:2 1 udp 16777215 192.0.2.50 5000 typ relay raddr 192.0.2.51 rport 5001",
            Some(endpoint),
        )
        .unwrap()
        .unwrap();
        assert!(relay.contains("192.0.2.50 5000 typ relay"));
        let public = normalize_candidate(
            "candidate:1 1 udp 2130706431 203.0.113.8 5555 typ host",
            Some(endpoint),
        )
        .unwrap()
        .unwrap();
        assert!(public.contains("203.0.113.8 5555 typ host"));
        assert_eq!(
            normalize_candidate(
                "candidate:2 1 tcp 2130706431 203.0.113.8 9 typ host tcptype active",
                Some(endpoint),
            )
            .unwrap(),
            None
        );
        assert_eq!(normalize_candidate("end-of-candidates", None).unwrap(), None);
    }

    #[test]
    fn offer_normalization_enforces_relay_and_section_policy() {
        let endpoint: SocketAddr = "192.0.2.42:4444".parse().unwrap();
        let tcp = "a=candidate:2 1 tcp 2130706431 203.0.113.8 9 typ host tcptype active\r\n";
        let public = "a=candidate:1 1 udp 2130706431 203.0.113.8 5555 typ host\r\n";
        let normalized = normalize_offer(&format!("{tcp}{public}"), Some(endpoint)).unwrap();
        assert!(!normalized.contains(" tcp "));
        assert!(normalized.contains("203.0.113.8 5555 typ host"));
        assert!(normalize_offer(
            "a=candidate:2 1 udp 16777215 192.0.2.50 5000 typ relay\r\n",
            None,
        )
        .is_err());
        let section = "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=inactive\r\n";
        assert!(normalize_offer(&section.repeat(MAX_MEDIA_SECTIONS), None).is_ok());
        assert!(normalize_offer(&section.repeat(MAX_MEDIA_SECTIONS + 1), None).is_err());
    }
}
