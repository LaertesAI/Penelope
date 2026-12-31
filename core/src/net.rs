//! HTTP with a strict redirect rule.
//!
//! A provider or an API may answer with a redirect. Following it can send an `Authorization` header to another host,
//! which is a key leak the privacy filter cannot see. Every request of Penelope therefore uses an agent with redirects
//! switched off; a 3xx is returned as an error or as a status, never followed.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::{Mutex, OnceLock};

/// True when `ip` is a globally routable public address (not private, loopback, link-local,
/// CGNAT, documentation, multicast, unspecified, or IPv4-mapped private).
pub fn ip_is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0
                || (a == 100 && (b & 0xc0) == 64)
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b & 0xfe) == 18))
        }
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return ip_is_public(IpAddr::V4(mapped));
            }
            let seg = v6.segments();
            !(v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00
                || (seg[0] & 0xffc0) == 0xfe80
                || (seg[0] == 0x2001 && seg[1] == 0x0db8))
        }
    }
}

/// Resolves `netloc` once and rejects any non-public or empty address set before TCP connect,
/// eliminating DNS rebinding TOCTOU.
pub fn resolve_public_netloc(netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
    let addrs: Vec<SocketAddr> = netloc.to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no addresses resolved"));
    }
    if let Some(bad) = addrs.iter().find(|a| !ip_is_public(a.ip())) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("refusing non-public address {}", bad.ip()),
        ));
    }
    Ok(addrs)
}

fn plain_pool() -> &'static Mutex<HashMap<u64, ureq::Agent>> {
    static POOL: OnceLock<Mutex<HashMap<u64, ureq::Agent>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn public_pool() -> &'static Mutex<HashMap<u64, ureq::Agent>> {
    static POOL: OnceLock<Mutex<HashMap<u64, ureq::Agent>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

fn stream_pool() -> &'static Mutex<HashMap<u64, ureq::Agent>> {
    static POOL: OnceLock<Mutex<HashMap<u64, ureq::Agent>>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(HashMap::new()))
}

/// An agent without redirects and with a timeout in seconds, pooled for HTTP keep-alive connection reuse.
pub fn agent(seconds: u64) -> ureq::Agent {
    let mut map = plain_pool().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = map.get(&seconds) {
        return cached.clone();
    }
    let built = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(std::time::Duration::from_secs(seconds))
        .build();
    if map.len() < 16 {
        map.insert(seconds, built.clone());
    }
    built
}

/// An agent without redirects that resolves each target once and connects only to public IP addresses.
pub fn agent_public(seconds: u64) -> ureq::Agent {
    let mut map = public_pool().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = map.get(&seconds) {
        return cached.clone();
    }
    let built = ureq::AgentBuilder::new()
        .redirects(0)
        .try_proxy_from_env(false)
        .timeout(std::time::Duration::from_secs(seconds))
        .resolver(resolve_public_netloc)
        .build();
    if map.len() < 16 {
        map.insert(seconds, built.clone());
    }
    built
}

/// An agent for a streamed answer: no redirects, pooled for keep-alive reuse, with `seconds` of silence on the
/// socket ending it. The caller keeps its own deadline for the whole stream.
pub fn agent_stream(seconds: u64) -> ureq::Agent {
    let mut map = stream_pool().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(cached) = map.get(&seconds) {
        return cached.clone();
    }
    let read_secs = seconds.clamp(1, 120);
    let built = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout_connect(std::time::Duration::from_secs(read_secs.min(30)))
        .timeout_read(std::time::Duration::from_secs(read_secs))
        .build();
    if map.len() < 16 {
        map.insert(seconds, built.clone());
    }
    built
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_redirect_is_not_followed() {
        // The fake server answers 302 once. The agent must return that status, not ask the Location target.
        let (address, seen) = crate::llm::fake::serve(vec![(302, "moved".to_string())]);
        let result = agent(5).get(&format!("{}/first", address)).call();
        match result {
            Ok(r) => assert_eq!(r.status(), 302),
            Err(ureq::Error::Status(302, _)) => {}
            Err(e) => panic!("expected status 302, got {}", e),
        }
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn agent_public_blocks_loopback_and_private_addresses_without_connecting() {
        for bad in ["127.0.0.1:80", "10.0.0.1:443", "169.254.169.254:80", "[::1]:80", "[::ffff:127.0.0.1]:80", "localhost:80"] {
            assert!(resolve_public_netloc(bad).is_err(), "{bad} must be rejected");
        }
        let ok = resolve_public_netloc("93.184.216.34:443").unwrap();
        assert_eq!(ok.len(), 1);

        let (address, seen) = crate::llm::fake::serve(vec![(200, "secret".to_string())]);
        let err = super::agent_public(5).get(&format!("{}/leak", address)).call().unwrap_err();
        assert!(err.to_string().contains("non-public") || err.to_string().contains("PermissionDenied") || err.to_string().contains("Dns"), "{err}");
        assert_eq!(seen.lock().unwrap().len(), 0, "must fail in resolver before opening TCP socket");
    }
}
