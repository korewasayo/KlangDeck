//! Client IP extraction for a local reverse-proxy / Cloudflare Tunnel deployment.
//!
//! Mirrors `security/client_ip.py`: forwarding headers (`CF-Connecting-IP`,
//! `X-Forwarded-For`) are trusted ONLY when the direct TCP peer is loopback.

use axum::http::HeaderMap;
use std::net::IpAddr;

fn parse_ip(raw: &str) -> Option<IpAddr> {
    raw.trim().parse::<IpAddr>().ok()
}

/// Extract the effective client IP from peer address and HTTP headers.
pub fn get_client_ip(peer_ip: Option<IpAddr>, headers: &HeaderMap) -> String {
    let Some(peer) = peer_ip else {
        return "unknown".to_string();
    };

    if peer.is_loopback() {
        if let Some(cf) = headers
            .get("CF-Connecting-IP")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_ip)
        {
            return cf.to_string();
        }

        if let Some(xff) = headers
            .get("X-Forwarded-For")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.split(',').next())
            .and_then(parse_ip)
        {
            return xff.to_string();
        }
    }

    peer.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use std::net::Ipv4Addr;

    #[test]
    fn trusts_forwarded_headers_only_from_loopback() {
        let mut headers = HeaderMap::new();
        headers.insert("CF-Connecting-IP", HeaderValue::from_static("198.51.100.7"));
        headers.insert("X-Forwarded-For", HeaderValue::from_static("203.0.113.5, 10.0.0.1"));

        let loopback = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(get_client_ip(loopback, &headers), "198.51.100.7");

        // Spoofed headers from a public peer must be ignored
        let public_peer = Some(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 42)));
        assert_eq!(get_client_ip(public_peer, &headers), "192.0.2.42");
    }

    #[test]
    fn falls_back_to_xff_when_cf_header_missing() {
        let mut headers = HeaderMap::new();
        headers.insert("X-Forwarded-For", HeaderValue::from_static("203.0.113.5, 10.0.0.1"));
        let loopback = Some(IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(get_client_ip(loopback, &headers), "203.0.113.5");
    }
}
