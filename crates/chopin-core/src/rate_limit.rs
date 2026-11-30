//! Per-IP token-bucket rate limiter implemented as a standard Chopin middleware.
//!
//! The buckets are shared by every worker thread, so the configured limit is
//! the limit per client for the whole server (a client's connections are
//! spread over the workers).  They are split into shards with one lock each,
//! so requests from different clients rarely wait for one another.  Each
//! server process has its own buckets.
//!
//! By default the client is identified by the socket peer address, which
//! cannot be forged.  Forwarding headers (`X-Forwarded-For`, then `X-Real-IP`)
//! are only consulted after [`set_trusted_depth`] declares how many reverse
//! proxies you operate in front of the server — otherwise any client could
//! pick its own rate-limit key (or exhaust someone else's) by sending them.
//!
//! # Usage
//!
//! ```rust,no_run
//! use chopin_core::{Router, rate_limit};
//!
//! // 100 requests per 60 s per IP (burst up to 100)
//! rate_limit::configure(100, 60);
//!
//! // Trust one reverse proxy (e.g. nginx) in front of the server
//! rate_limit::set_trusted_depth(1);
//!
//! let mut router = Router::new();
//! router.layer(rate_limit::per_ip);
//! ```
// src/rate_limit.rs
//
// Per-IP token-bucket rate limiter implemented as a standard Chopin middleware.
//
// Design
// ------
// - **Shared, sharded state**: one bucket table for all workers, split into
//   `SHARDS` maps behind their own mutex (shard chosen by a hash of the key).
//   Per-thread tables would multiply the limit by the number of workers.
// - **Token bucket algorithm**: allows short bursts up to `capacity` while
//   sustaining `capacity/window_secs` requests/second long-term.
// - **IP source**:
//   - `trusted_depth == 0` (default): socket peer address only — captured via
//     `getpeername(2)` at accept time; cannot be forged.
//   - `trusted_depth == N > 0`: each trusted proxy appends the address it
//     received the request from, so the client is the Nth entry from the
//     right of `X-Forwarded-For` (all header lines joined in order).  If XFF
//     is missing or shorter than N, `X-Real-IP` is used, then the peer address.
// - **Truly bounded map**: two-pass eviction (idle then LRU) guarantees no
//   shard grows past `MAX_BUCKETS` (`SHARDS × MAX_BUCKETS` buckets in all).
// - **Configurable**: call [`configure`] at startup; values live in static
//   atomics so every worker thread shares the same configuration.
//
// Usage
// -----
// ```rust
// use chopin_core::rate_limit;
//
// // 100 requests per 60 seconds per IP (burst up to 100)
// rate_limit::configure(100, 60);
//
// // Optional: trust one reverse proxy (nginx/ALB) in front of the server
// rate_limit::set_trusted_depth(1);
//
// let mut router = Router::new();
// router.layer(rate_limit::per_ip);
// ```

use crate::http::{Context, Response};
use crate::router::BoxedHandler;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

// ── Global configuration ──────────────────────────────────────────────────────

static RATE_LIMIT_CAPACITY: AtomicU64 = AtomicU64::new(100);
static RATE_LIMIT_WINDOW_SECS: AtomicU64 = AtomicU64::new(60);
static TRUSTED_DEPTH: AtomicU8 = AtomicU8::new(0);
static IPV6_PREFIX_LEN: AtomicU8 = AtomicU8::new(64);

/// Set the global rate-limit parameters.
///
/// * `capacity`    – maximum requests allowed per `window_secs` (burst cap)
/// * `window_secs` – refill window in seconds
///
/// The limit applies per client across all worker threads of this process.
/// Several server processes or instances each enforce it separately.
pub fn configure(capacity: u64, window_secs: u64) {
    RATE_LIMIT_CAPACITY.store(capacity.max(1), Ordering::Relaxed);
    RATE_LIMIT_WINDOW_SECS.store(window_secs.max(1), Ordering::Relaxed);
}

/// Set the number of trusted reverse proxies in front of this server.
///
/// - `0` (default): ignore `X-Forwarded-For` and `X-Real-IP`; key buckets on
///   the socket peer address.  Clients cannot influence their key.
/// - `1`: one trusted proxy (nginx, ALB, ...) connects to this server.  It
///   appends the client's address to `X-Forwarded-For`, so the client is the
///   rightmost entry.
/// - `N`: N trusted proxies in a chain (e.g. CDN → nginx → app is `2`); the
///   client is the Nth entry from the right.
///
/// Entries left of that position are client-controlled and ignored.  If
/// `X-Forwarded-For` has fewer than N entries, `X-Real-IP` is used, then the
/// peer address.
///
/// **Security**: set `depth > 0` only when every connection to this server
/// comes through your proxies; otherwise clients can connect directly and
/// send their own forwarding headers.
pub fn set_trusted_depth(depth: u8) {
    TRUSTED_DEPTH.store(depth, Ordering::Relaxed);
}

/// Set how many leading bits of an IPv6 address identify one client
/// (default `64`).
///
/// A single host or customer is normally assigned at least a /64 (2^64
/// addresses), so keying buckets on the full /128 lets one client rotate
/// through fresh addresses and never be limited.  Use `128` to key on the
/// full address, or a shorter prefix (e.g. `56`, `48`) to group more
/// aggressively.  IPv4 clients are always keyed on their full address.
pub fn set_ipv6_prefix_len(bits: u8) {
    IPV6_PREFIX_LEN.store(bits.min(128), Ordering::Relaxed);
}

/// Reduce an address key to the bucket key: IPv4 (stored IPv4-mapped) as is,
/// IPv6 masked to the configured prefix length.
fn bucket_key(mut key: [u8; 16]) -> [u8; 16] {
    let is_v4_mapped = key[..10] == [0; 10] && key[10] == 0xff && key[11] == 0xff;
    if is_v4_mapped {
        return key;
    }
    let bits = IPV6_PREFIX_LEN.load(Ordering::Relaxed) as usize;
    for (i, byte) in key.iter_mut().enumerate() {
        let keep = bits.saturating_sub(i * 8).min(8);
        *byte &= if keep == 0 { 0 } else { 0xffu8 << (8 - keep) };
    }
    key
}

// ── Shared bucket table ───────────────────────────────────────────────────────

/// Number of independently locked shards (a power of two).
const SHARDS: usize = 64;
const _: () = assert!(SHARDS.is_power_of_two());

/// Upper bound on the buckets in one shard.
const MAX_BUCKETS: usize = 1_024;

#[derive(Clone)]
struct Bucket {
    tokens: f64,
    /// Instant of last token refill — doubles as the LRU access timestamp.
    last_refill: Instant,
}

impl Bucket {
    fn new(capacity: f64) -> Self {
        Self {
            tokens: capacity,
            last_refill: Instant::now(),
        }
    }

    fn try_consume(&mut self, capacity: f64, window_secs: f64) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + elapsed * (capacity / window_secs)).min(capacity);
        self.last_refill = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }

    /// Seconds until the next token becomes available.
    fn retry_after_secs(&self, capacity: f64, window_secs: f64) -> u64 {
        if self.tokens >= 1.0 {
            return 0;
        }
        ((1.0 - self.tokens) * window_secs / capacity).ceil() as u64
    }

    fn is_idle(&self, capacity: f64, window_secs: f64) -> bool {
        let elapsed = Instant::now()
            .duration_since(self.last_refill)
            .as_secs_f64();
        self.tokens + elapsed * (capacity / window_secs) >= capacity
    }
}

type BucketMap = HashMap<[u8; 16], Bucket>;

static BUCKETS: LazyLock<[Mutex<BucketMap>; SHARDS]> =
    LazyLock::new(|| std::array::from_fn(|_| Mutex::new(HashMap::new())));

/// The shard holding `key`'s bucket.
fn shard(key: &[u8; 16]) -> &'static Mutex<BucketMap> {
    let (hi, lo) = key.split_at(8);
    let hi = u64::from_le_bytes(hi.try_into().expect("8 bytes"));
    let lo = u64::from_le_bytes(lo.try_into().expect("8 bytes"));
    // Multiplicative hash: the top bits depend on every input bit.
    let h = (hi ^ lo.rotate_left(29)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    &BUCKETS[(h >> (64 - SHARDS.trailing_zeros())) as usize]
}

/// Take one token from `key`'s bucket: `Ok(())`, or `Err(retry_after_secs)`.
fn take_token(key: [u8; 16], capacity: f64, window_secs: f64) -> Result<(), u64> {
    // The map only holds counters: a panic elsewhere cannot leave it unusable.
    let mut map = shard(&key).lock().unwrap_or_else(|e| e.into_inner());
    evict_if_full(&mut map, capacity, window_secs);
    let bucket = map.entry(key).or_insert_with(|| Bucket::new(capacity));
    if bucket.try_consume(capacity, window_secs) {
        Ok(())
    } else {
        Err(bucket.retry_after_secs(capacity, window_secs))
    }
}

// ── Eviction ──────────────────────────────────────────────────────────────────

/// Keep a shard within `MAX_BUCKETS`.
///
/// Pass 1: remove fully-refilled (idle) buckets.
/// Pass 2 (fallback): evict the oldest 25% by last_refill (LRU).
fn evict_if_full(map: &mut HashMap<[u8; 16], Bucket>, capacity: f64, window_secs: f64) {
    if map.len() < MAX_BUCKETS {
        return;
    }
    map.retain(|_, b| !b.is_idle(capacity, window_secs));
    if map.len() < MAX_BUCKETS {
        return;
    }
    // LRU eviction: drop the oldest 25% of buckets by last_refill.
    let mut times: Vec<Instant> = map.values().map(|b| b.last_refill).collect();
    times.sort_unstable();
    let cutoff = times[times.len() / 4];
    map.retain(|_, b| b.last_refill > cutoff);
}

// ── IP extraction ─────────────────────────────────────────────────────────────

fn extract_ip_key(ctx: &Context) -> [u8; 16] {
    let depth = TRUSTED_DEPTH.load(Ordering::Relaxed) as usize;
    if depth == 0 {
        warn_if_forwarding_headers_ignored(ctx);
        return ctx.peer_addr;
    }

    // X-Forwarded-For: the client is the `depth`-th entry from the right,
    // counting across every XFF header line in order (RFC 9110 §5.3).
    let xff = || {
        ctx.req.headers[..ctx.req.header_count as usize]
            .iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("x-forwarded-for"))
            .flat_map(|(_, value)| value.split(','))
            .map(str::trim)
    };
    let entries = xff().count();
    if entries >= depth
        && let Some(entry) = xff().nth(entries - depth)
        && let Some(key) = parse_ip_to_key(entry)
    {
        return key;
    }

    if let Some(key) = ctx
        .header("x-real-ip")
        .and_then(|v| parse_ip_to_key(v.trim()))
    {
        return key;
    }

    ctx.peer_addr
}

/// Log once per process when a request carries forwarding headers that are
/// being ignored because no trusted proxy depth is configured — the usual
/// symptom of running behind a proxy without calling [`set_trusted_depth`]
/// (every client then shares the proxy's bucket).
fn warn_if_forwarding_headers_ignored(ctx: &Context) {
    use std::sync::atomic::AtomicBool;
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.load(Ordering::Relaxed)
        && (ctx.header("x-forwarded-for").is_some() || ctx.header("x-real-ip").is_some())
        && !WARNED.swap(true, Ordering::Relaxed)
    {
        tracing::warn!(
            "rate_limit: ignoring X-Forwarded-For/X-Real-IP because no trusted proxy depth \
             is set; buckets are keyed on the socket peer address. If this server runs \
             behind a reverse proxy, call rate_limit::set_trusted_depth(n)."
        );
    }
}

/// Parse an address as it appears in forwarding headers: a bare IPv4/IPv6
/// address, optionally with a port (`1.2.3.4:80`, `[2001:db8::1]:443`) or
/// brackets (`[2001:db8::1]`).  IPv4 is mapped to `::ffff:a.b.c.d`.
fn parse_ip_to_key(s: &str) -> Option<[u8; 16]> {
    use std::net::{IpAddr, SocketAddr};
    let ip = s
        .parse::<IpAddr>()
        .ok()
        .or_else(|| s.parse::<SocketAddr>().ok().map(|a| a.ip()))
        .or_else(|| {
            s.strip_prefix('[')
                .and_then(|r| r.strip_suffix(']'))
                .and_then(|r| r.parse::<IpAddr>().ok())
        })?;
    Some(match ip {
        IpAddr::V4(v4) => v4.to_ipv6_mapped().octets(),
        IpAddr::V6(v6) => v6.octets(),
    })
}

// ── Middleware ────────────────────────────────────────────────────────────────

/// Per-IP token-bucket rate limiting middleware.
///
/// Register with `router.layer(rate_limit::per_ip)`.  Configure with
/// [`configure`] and optionally [`set_trusted_depth`].
///
/// Returns `429 Too Many Requests` with `Retry-After`, `X-RateLimit-Limit`,
/// and `X-RateLimit-Reset` headers when the token bucket is exhausted.
pub fn per_ip(ctx: Context, next: BoxedHandler) -> Response {
    let capacity = RATE_LIMIT_CAPACITY.load(Ordering::Relaxed) as f64;
    let window_secs = RATE_LIMIT_WINDOW_SECS.load(Ordering::Relaxed) as f64;
    let ip_key = bucket_key(extract_ip_key(&ctx));

    match take_token(ip_key, capacity, window_secs) {
        Ok(()) => next(ctx),
        Err(retry_secs) => Response::new(429)
            .with_header("Retry-After", retry_secs)
            .with_header("Content-Type", "text/plain; charset=utf-8")
            .with_header("X-RateLimit-Limit", capacity as u64)
            .with_header("X-RateLimit-Reset", retry_secs),
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_bucket_allows_up_to_capacity() {
        let mut b = Bucket::new(5.0);
        for _ in 0..5 {
            assert!(b.try_consume(5.0, 60.0));
        }
        assert!(!b.try_consume(5.0, 60.0));
    }

    #[test]
    fn test_bucket_refills_over_time() {
        let capacity = 10.0;
        let window = 1.0;
        let mut b = Bucket {
            tokens: 0.0,
            last_refill: Instant::now(),
        };
        b.last_refill = Instant::now() - Duration::from_millis(500);
        // 0.5s × 10 tokens/s = 5 tokens refilled; consume all 5
        for _ in 0..5 {
            assert!(b.try_consume(capacity, window));
        }
        // 6th should fail (all tokens consumed)
        assert!(!b.try_consume(capacity, window));
    }

    #[test]
    fn test_retry_after_secs() {
        let mut b = Bucket::new(10.0);
        for _ in 0..10 {
            b.try_consume(10.0, 60.0);
        }
        // 0 tokens left; each token refills in 60/10 = 6 s
        let secs = b.retry_after_secs(10.0, 60.0);
        assert!(secs >= 6, "expected >=6, got {secs}");
    }

    #[test]
    fn test_parse_ipv4_key() {
        let key = parse_ip_to_key("192.168.1.1").unwrap();
        assert_eq!(&key[10..12], &[0xff, 0xff]);
        assert_eq!(&key[12..16], &[192, 168, 1, 1]);
    }

    #[test]
    fn test_parse_ipv6_key() {
        let key = parse_ip_to_key("::1").unwrap();
        let mut expected = [0u8; 16];
        expected[15] = 1;
        assert_eq!(key, expected);
    }

    #[test]
    fn test_parse_with_port_and_brackets() {
        assert_eq!(parse_ip_to_key("1.2.3.4:8080"), parse_ip_to_key("1.2.3.4"));
        assert_eq!(parse_ip_to_key("[::1]:443"), parse_ip_to_key("::1"));
        assert_eq!(parse_ip_to_key("[::1]"), parse_ip_to_key("::1"));
    }

    #[test]
    fn test_parse_unknown_returns_none() {
        assert_eq!(parse_ip_to_key("not-an-ip"), None);
        assert_eq!(parse_ip_to_key(""), None);
    }

    // ── extract_ip_key ──────────────────────────────────────────────────────

    use crate::http::{Context, MAX_HEADERS, MAX_PARAMS, Method, Request};

    const PEER: [u8; 16] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, 10, 0, 0, 1];

    fn key_for(depth: u8, hdrs: &[(&str, &str)]) -> [u8; 16] {
        let mut headers = [("", ""); MAX_HEADERS];
        headers[..hdrs.len()].copy_from_slice(hdrs);
        let ctx = Context {
            req: Request {
                method: Method::Get,
                path: "/",
                query: None,
                headers,
                header_count: hdrs.len() as u8,
                body: &[],
            },
            params: [("", ""); MAX_PARAMS],
            param_count: 0,
            peer_addr: PEER,
        };
        // TRUSTED_DEPTH is process-global; tests that change it run under a lock.
        set_trusted_depth(depth);
        extract_ip_key(&ctx)
    }

    static DEPTH_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn ip(s: &str) -> [u8; 16] {
        parse_ip_to_key(s).unwrap()
    }

    #[test]
    fn test_forwarding_headers_ignored_without_trusted_depth() {
        let _g = DEPTH_LOCK.lock().unwrap();
        assert_eq!(key_for(0, &[("X-Real-IP", "1.1.1.1")]), PEER);
        assert_eq!(key_for(0, &[("X-Forwarded-For", "1.1.1.1")]), PEER);
        assert_eq!(key_for(0, &[]), PEER);
    }

    #[test]
    fn test_xff_depth_picks_entry_added_by_first_trusted_proxy() {
        let _g = DEPTH_LOCK.lock().unwrap();
        // One proxy: it appended the client address → rightmost entry.
        assert_eq!(key_for(1, &[("X-Forwarded-For", "9.9.9.9")]), ip("9.9.9.9"));
        // Client-forged entries to the left are ignored.
        assert_eq!(
            key_for(1, &[("X-Forwarded-For", "6.6.6.6, 9.9.9.9")]),
            ip("9.9.9.9")
        );
        // CDN → nginx → app: client is second from the right.
        assert_eq!(
            key_for(2, &[("X-Forwarded-For", "6.6.6.6, 9.9.9.9, 172.16.0.5")]),
            ip("9.9.9.9")
        );
        // Multiple header lines are one list, in order.
        assert_eq!(
            key_for(
                1,
                &[
                    ("X-Forwarded-For", "6.6.6.6"),
                    ("x-forwarded-for", "9.9.9.9:5555")
                ]
            ),
            ip("9.9.9.9")
        );
    }

    #[test]
    fn test_short_xff_falls_back_to_real_ip_then_peer() {
        let _g = DEPTH_LOCK.lock().unwrap();
        assert_eq!(
            key_for(
                2,
                &[("X-Forwarded-For", "9.9.9.9"), ("X-Real-IP", "8.8.8.8")]
            ),
            ip("8.8.8.8")
        );
        assert_eq!(key_for(2, &[("X-Forwarded-For", "9.9.9.9")]), PEER);
        assert_eq!(key_for(1, &[("X-Forwarded-For", "garbage")]), PEER);
        set_trusted_depth(0);
    }

    #[test]
    fn test_configure_updates_globals() {
        configure(50, 30);
        assert_eq!(RATE_LIMIT_CAPACITY.load(Ordering::Relaxed), 50);
        assert_eq!(RATE_LIMIT_WINDOW_SECS.load(Ordering::Relaxed), 30);
        configure(100, 60);
    }

    #[test]
    fn test_ipv6_grouped_by_prefix_ipv4_untouched() {
        let _g = DEPTH_LOCK.lock().unwrap();
        let a = ip("2001:db8:1:2:aaaa::1");
        let b = ip("2001:db8:1:2:ffff::9");
        let other = ip("2001:db8:1:3::1");
        assert_eq!(bucket_key(a), bucket_key(b), "same /64");
        assert_ne!(bucket_key(a), bucket_key(other), "different /64");
        assert_eq!(bucket_key(ip("1.2.3.4")), ip("1.2.3.4"));
        assert_ne!(bucket_key(ip("1.2.3.4")), bucket_key(ip("1.2.3.5")));

        set_ipv6_prefix_len(128);
        assert_ne!(bucket_key(a), bucket_key(b));
        set_ipv6_prefix_len(48);
        assert_eq!(bucket_key(a), bucket_key(other));
        set_ipv6_prefix_len(64);
    }

    #[test]
    fn test_set_trusted_depth() {
        let _g = DEPTH_LOCK.lock().unwrap();
        set_trusted_depth(2);
        assert_eq!(TRUSTED_DEPTH.load(Ordering::Relaxed), 2);
        set_trusted_depth(0);
    }

    #[test]
    fn test_limit_is_shared_by_all_threads() {
        // A client whose requests arrive on several workers gets `capacity`
        // tokens in total, not `capacity` per worker.
        let key = [0xfe; 16];
        let allowed = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..50 {
                        if take_token(key, 100.0, 3600.0).is_ok() {
                            allowed.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                });
            }
        });
        assert_eq!(allowed.load(Ordering::Relaxed), 100);
        assert!(matches!(take_token(key, 100.0, 3600.0), Err(s) if s > 0));
    }

    #[test]
    fn test_keys_spread_over_shards() {
        let mut used = std::collections::HashSet::new();
        for i in 0..1_000u32 {
            let mut key = [0u8; 16];
            key[10] = 0xff;
            key[11] = 0xff;
            key[12..].copy_from_slice(&i.to_be_bytes());
            used.insert(shard(&key) as *const _ as usize);
        }
        assert_eq!(used.len(), SHARDS);
    }

    #[test]
    fn test_bucket_is_idle_when_full() {
        let b = Bucket::new(10.0);
        assert!(b.is_idle(10.0, 60.0));
    }

    #[test]
    fn test_bucket_not_idle_when_consumed() {
        let mut b = Bucket::new(10.0);
        b.try_consume(10.0, 60.0);
        assert!(!b.is_idle(10.0, 60.0));
    }

    #[test]
    fn test_evict_removes_idle_buckets() {
        let capacity = 5.0;
        let window = 60.0;
        let mut map: HashMap<[u8; 16], Bucket> = HashMap::new();
        for i in 0..MAX_BUCKETS as u32 {
            let mut key = [0u8; 16];
            key[12..16].copy_from_slice(&i.to_be_bytes());
            map.insert(key, Bucket::new(capacity)); // full = idle
        }
        evict_if_full(&mut map, capacity, window);
        assert!(map.len() < MAX_BUCKETS);
    }

    #[test]
    fn test_evict_lru_fallback_when_all_active() {
        let capacity = 5.0;
        let window = 60.0;
        let mut map: HashMap<[u8; 16], Bucket> = HashMap::new();
        for i in 0..MAX_BUCKETS as u32 {
            let mut key = [0u8; 16];
            key[12..16].copy_from_slice(&i.to_be_bytes());
            let mut b = Bucket::new(capacity);
            for _ in 0..capacity as usize {
                b.try_consume(capacity, window);
            }
            map.insert(key, b); // all tokens consumed = not idle
        }
        let before = map.len();
        evict_if_full(&mut map, capacity, window);
        assert!(map.len() < before, "LRU eviction should have freed buckets");
        assert!(map.len() <= MAX_BUCKETS * 3 / 4 + 1);
    }
}
