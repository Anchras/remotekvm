use axum::http::HeaderMap;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Hash a token using SHA-256 for storage.
pub fn hash_token(token: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(token.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// The network a request came from, for limits kept per client.
///
/// A peer on a private address is taken to be our own proxy. The last
/// `X-Forwarded-For` entry is the address that proxy saw; earlier entries are
/// whatever the client sent. IPv6 clients count per /64, because one client
/// usually has a whole /64 to itself.
pub fn client_network(peer: IpAddr, headers: &HeaderMap) -> IpAddr {
    let peer = peer.to_canonical();
    let forwarded = || {
        let value = headers
            .get_all("x-forwarded-for")
            .iter()
            .next_back()
            .or_else(|| headers.get("x-real-ip"))?;
        let last = value.to_str().ok()?.rsplit(',').next()?.trim();
        let addr = last
            .parse::<IpAddr>()
            .or_else(|_| last.parse::<SocketAddr>().map(|addr| addr.ip()));
        Some(addr.ok()?.to_canonical())
    };
    let client = if is_private(peer) {
        forwarded().unwrap_or(peer)
    } else {
        peer
    };
    match client {
        IpAddr::V6(ip) => Ipv6Addr::from(u128::from(ip) & (!0 << 64)).into(),
        v4 => v4,
    }
}

fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            // 100.64.0.0/10 is shared address space, used by tailnets.
            let [a, b, ..] = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || (a == 100 && b & 0xc0 == 64)
        }
        IpAddr::V6(ip) => {
            let prefix = ip.segments()[0];
            ip.is_loopback() || prefix & 0xfe00 == 0xfc00 || prefix & 0xffc0 == 0xfe80
        }
    }
}

const MAX_RATE_LIMIT_BUCKETS: usize = 16_384;

/// Small fixed-window limiter for public auth entry points.
#[derive(Clone)]
pub struct RateLimiter {
    inner: Arc<Mutex<RateLimiterState>>,
    max_requests: u32,
    window: Duration,
    max_buckets: usize,
}

struct RateLimiterState {
    buckets: HashMap<String, Bucket>,
    last_prune: Instant,
}

#[derive(Clone, Copy)]
struct Bucket {
    count: u32,
    reset_at: Instant,
}

impl RateLimiter {
    pub fn new(max_requests: u32, window: Duration) -> Self {
        Self::with_capacity(max_requests, window, MAX_RATE_LIMIT_BUCKETS)
    }

    pub fn with_capacity(max_requests: u32, window: Duration, max_buckets: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(RateLimiterState {
                buckets: HashMap::new(),
                last_prune: Instant::now(),
            })),
            max_requests,
            window,
            max_buckets: max_buckets.max(1),
        }
    }

    pub fn auth_defaults() -> Self {
        Self::new(30, Duration::from_secs(60))
    }

    pub fn check(&self, key: &str) -> bool {
        let now = Instant::now();
        let mut state = self.inner.lock().expect("rate limiter mutex poisoned");
        if now.duration_since(state.last_prune) >= self.window
            || state.buckets.len() >= self.max_buckets
        {
            state.buckets.retain(|_, bucket| bucket.reset_at > now);
            state.last_prune = now;
        }

        if !state.buckets.contains_key(key) && state.buckets.len() >= self.max_buckets {
            if let Some(oldest) = state
                .buckets
                .iter()
                .min_by_key(|(_, b)| b.reset_at)
                .map(|(k, _)| k.clone())
            {
                state.buckets.remove(&oldest);
            }
        }

        let bucket = state.buckets.entry(key.to_string()).or_insert(Bucket {
            count: 0,
            reset_at: now + self.window,
        });
        if bucket.reset_at <= now {
            *bucket = Bucket {
                count: 0,
                reset_at: now + self.window,
            };
        }
        if bucket.count >= self.max_requests {
            return false;
        }
        bucket.count += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn network(peer: &str, headers: &[(&'static str, &str)]) -> String {
        let mut map = HeaderMap::new();
        for (name, value) in headers {
            map.append(*name, value.parse().unwrap());
        }
        client_network(peer.parse().unwrap(), &map).to_string()
    }

    #[test]
    fn a_proxy_names_the_client_in_its_last_entry() {
        for proxy in [
            "127.0.0.1",
            "10.0.0.2",
            "100.64.0.9",
            "::ffff:172.17.0.1",
            "fd00::1",
        ] {
            let forwarded = [("x-forwarded-for", "192.0.2.1, 203.0.113.10")];
            assert_eq!(network(proxy, &forwarded), "203.0.113.10", "{proxy}");
        }
        let repeated = [
            ("x-forwarded-for", "192.0.2.1"),
            ("x-forwarded-for", "203.0.113.10:4711"),
        ];
        assert_eq!(network("127.0.0.1", &repeated), "203.0.113.10");
        assert_eq!(
            network("127.0.0.1", &[("x-real-ip", "203.0.113.10")]),
            "203.0.113.10"
        );
    }

    #[test]
    fn headers_from_a_public_peer_are_ignored() {
        for peer in ["198.51.100.7", "100.128.0.1", "172.32.0.1"] {
            let forwarded = [
                ("x-forwarded-for", "203.0.113.10"),
                ("x-real-ip", "203.0.113.10"),
            ];
            assert_eq!(network(peer, &forwarded), peer);
        }
    }

    #[test]
    fn an_unusable_header_falls_back_to_the_peer() {
        assert_eq!(network("127.0.0.1", &[]), "127.0.0.1");
        for value in ["", "unknown", "203.0.113.10, "] {
            assert_eq!(
                network("127.0.0.1", &[("x-forwarded-for", value)]),
                "127.0.0.1"
            );
        }
    }

    #[test]
    fn ipv6_clients_share_a_limit_per_64() {
        let a = [("x-forwarded-for", "2001:db8:1:2:aaaa::1")];
        let b = [("x-forwarded-for", "2001:db8:1:2:bbbb::2")];
        let other = [("x-forwarded-for", "2001:db8:1:3::1")];
        assert_eq!(network("::1", &a), "2001:db8:1:2::");
        assert_eq!(network("::1", &a), network("::1", &b));
        assert_ne!(network("::1", &a), network("::1", &other));
    }

    #[test]
    fn rate_limiter_caps_bucket_table_size() {
        let limiter = RateLimiter::with_capacity(2, Duration::from_secs(60), 4);
        for i in 0..20 {
            assert!(limiter.check(&format!("client-{i}")));
        }
        let state = limiter.inner.lock().unwrap();
        assert!(state.buckets.len() <= 4);
    }
}
