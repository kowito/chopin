//! Per-thread event loop: epoll (Linux), kqueue (macOS/BSD), or io_uring (Linux, feature `io-uring`).
//!
//! One [`Worker`] runs per OS thread.  Each worker:
//! 1. Accepts connections on its own `SO_REUSEPORT` socket.
//! 2. Drives an epoll/kqueue or io_uring loop for I/O readiness.
//! 3. Parses HTTP/1.1 (and h2c) requests from the read buffer.
//! 4. Routes requests through the cloned [`Router`].
//! 5. Writes responses to the connection's write buffer.
//!
//! Time: the loop reads a cheap monotonic clock once per iteration (after
//! waiting), refreshes the cached `Date` header when the second changes, and
//! never waits past the next timer tick while timers are pending.  Every
//! connection has one deadline in a [`TimerWheel`]: the idle timeout (no
//! progress), the request-head timeout (counted from the first byte of a
//! request head, never extended — a client trickling its head is cut off with
//! `408`), or the lingering-close deadline.
//!
//! Shutdown: once the shutdown flag is set the worker closes its listener (new
//! connections are refused), closes idle connections, lets in-flight requests
//! finish with `Connection: close`, and exits when no connection is left or
//! the drain timeout has passed.
//!
//! This is an internal module; application code starts workers via
//! [`Chopin`](crate::server::Chopin) or [`Server`](crate::server::Server).
// src/worker.rs — unified worker: epoll/kqueue (default) + io_uring (Linux, feature = "io-uring")

use crate::conn;
use crate::conn::{Conn, ConnState};
use crate::error::{ChopinError, ChopinResult};
use crate::slab::ConnectionSlab;
use crate::syscalls;
#[cfg(all(target_os = "linux", feature = "io-uring"))]
use crate::syscalls::uring::{
    ACCEPT_CONN_IDX, IORING_CQE_F_MORE, IORING_SETUP_COOP_TASKRUN, IORING_SETUP_SINGLE_ISSUER,
    IORING_SETUP_SQPOLL, KernelTimespec, OP_TYPE_ACCEPT, OP_TYPE_CANCEL, OP_TYPE_CLOSE,
    OP_TYPE_POLL, OP_TYPE_READ, OP_TYPE_TIMEOUT, OP_TYPE_WRITE, OP_TYPE_WRITEV, UringRing,
    decode_user_data, encode_user_data, io_uring_cqe, prep_accept_multishot, prep_cancel,
    prep_close, prep_poll_multishot, prep_read, prep_timeout, prep_write, prep_writev,
};
#[cfg(not(all(target_os = "linux", feature = "io-uring")))]
use crate::syscalls::{EPOLLERR, EPOLLHUP, EPOLLIN, EPOLLOUT, EPOLLRDHUP, Epoll, epoll_event};
use crate::timer::{TICK_MS, TimerWheel, tick_before};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::metrics::WorkerMetrics;
use crate::router::Router;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Readiness a connection is always registered for: input, and the peer
/// shutting down its sending side (reported with the last data, so the EOF
/// is not missed under edge-triggering).
#[cfg(not(all(target_os = "linux", feature = "io-uring")))]
const CONN_INTERESTS: i32 = EPOLLIN | EPOLLRDHUP;

/// Pre-baked Content-Type header lines for the two most common types.
const CT_TEXT_PLAIN: &[u8] = b"Content-Type: text/plain\r\n";
const CT_APP_JSON: &[u8] = b"Content-Type: application/json\r\n";

/// Pre-baked 200 OK response prefix: status line + Server header.
const STATUS_200_PREFIX: &[u8] = b"HTTP/1.1 200 OK\r\nServer: chopin\r\n";

/// Pre-baked 200 OK fast-paths: status + server + content-type in one memcpy.
const FAST_200_JSON: &[u8] =
    b"HTTP/1.1 200 OK\r\nServer: chopin\r\nContent-Type: application/json\r\n";
const FAST_200_TEXT: &[u8] = b"HTTP/1.1 200 OK\r\nServer: chopin\r\nContent-Type: text/plain\r\n";
const FAST_200_HTML: &[u8] =
    b"HTTP/1.1 200 OK\r\nServer: chopin\r\nContent-Type: text/html; charset=utf-8\r\n";

/// Phase 2: Lookup table for fast 2-digit integer-to-ASCII conversion.
/// `DEC_DIGITS_LUT[n*2..n*2+2]` is the zero-padded ASCII representation of `n` (0..=99).
const DEC_DIGITS_LUT: &[u8; 200] = b"\
    0001020304050607080910111213141516171819\
    2021222324252627282930313233343536373839\
    4041424344454647484950515253545556575859\
    6061626364656667686970717273747576777879\
    8081828384858687888990919293949596979899";

/// Format an HTTP status line into a fixed 40-byte buffer. Returns the slice length.
#[inline(always)]
fn status_line(status: u16, out: &mut [u8; 40]) -> usize {
    let (phrase, code_bytes): (&[u8], &[u8]) = match status {
        100 => (b"Continue", b"100"),
        101 => (b"Switching Protocols", b"101"),
        200 => (b"OK", b"200"),
        201 => (b"Created", b"201"),
        202 => (b"Accepted", b"202"),
        204 => (b"No Content", b"204"),
        206 => (b"Partial Content", b"206"),
        301 => (b"Moved Permanently", b"301"),
        302 => (b"Found", b"302"),
        304 => (b"Not Modified", b"304"),
        400 => (b"Bad Request", b"400"),
        401 => (b"Unauthorized", b"401"),
        403 => (b"Forbidden", b"403"),
        404 => (b"Not Found", b"404"),
        405 => (b"Method Not Allowed", b"405"),
        408 => (b"Request Timeout", b"408"),
        409 => (b"Conflict", b"409"),
        410 => (b"Gone", b"410"),
        413 => (b"Content Too Large", b"413"),
        415 => (b"Unsupported Media Type", b"415"),
        422 => (b"Unprocessable Entity", b"422"),
        429 => (b"Too Many Requests", b"429"),
        500 => (b"Internal Server Error", b"500"),
        501 => (b"Not Implemented", b"501"),
        502 => (b"Bad Gateway", b"502"),
        503 => (b"Service Unavailable", b"503"),
        504 => (b"Gateway Timeout", b"504"),
        _ => (b"Unknown", b"000"),
    };

    let prefix = b"HTTP/1.1 ";
    let mut i = 0;
    out[i..i + prefix.len()].copy_from_slice(prefix);
    i += prefix.len();
    out[i..i + 3].copy_from_slice(code_bytes);
    i += 3;
    out[i] = b' ';
    i += 1;
    out[i..i + phrase.len()].copy_from_slice(phrase);
    i += phrase.len();
    out[i] = b'\r';
    i += 1;
    out[i] = b'\n';
    i += 1;
    i
}

/// Maximum number of requests on a single keep-alive connection before closing.
/// Prevents a single long-lived connection from monopolising a slab slot forever.
const KEEPALIVE_MAX_REQUESTS: u32 = 10_000;

/// Bodies larger than this are sent zero-copy (writev straight from the
/// response's own memory) instead of being copied into the write buffer.
const WRITEV_THRESHOLD: usize = 4096;

/// Free write-buffer space required before another pipelined request is
/// handled. Larger responses grow the buffer on demand.
const WRITE_HEADROOM: usize = 512;

/// Sent instead of a response that cannot be serialized within
/// `MAX_WRITE_BUF_SIZE` (or whose streaming body panicked).
const RESPONSE_500_CLOSE: &[u8] = b"HTTP/1.1 500 Internal Server Error\r\nServer: chopin\r\nContent-Type: text/plain\r\nContent-Length: 21\r\nConnection: close\r\n\r\nInternal Server Error";

/// Sent when a request exceeds the configured maximum size.
const RESPONSE_413_CLOSE: &[u8] =
    b"HTTP/1.1 413 Content Too Large\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";

/// Sent when the request head itself is too large: not complete within
/// `parser::MAX_HEAD_SIZE` / `max_request_size`, or too many header fields.
const RESPONSE_431_CLOSE: &[u8] = b"HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";

/// Sent when a request is malformed (invalid framing, syntax or encoding).
const RESPONSE_400_CLOSE: &[u8] =
    b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";

/// Sent when a partially received request times out (its head did not
/// arrive within the head timeout, or its body stalled for the idle timeout).
const RESPONSE_408_CLOSE: &[u8] =
    b"HTTP/1.1 408 Request Timeout\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";

/// Interim response for a request with `Expect: 100-continue` whose body
/// has not arrived yet (RFC 9110 §10.1.1).
const RESPONSE_100_CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";

/// Lingering close (after a rejected request): how long, and how many bytes
/// of further input, to read and discard before closing anyway.  Long enough
/// for a client to finish sending a typical rejected upload and read the
/// response; bounded so a lingering connection cannot hold its slot forever.
const LINGER_TIMEOUT_MS: u64 = 5_000;
const LINGER_MAX_BYTES: u32 = 64 * 1024 * 1024;

/// Default idle timeout: a connection that makes no progress for this long —
/// a keep-alive connection waiting for its next request, a stalled body
/// upload, a client not reading its response — is closed.
pub const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// Default request-head timeout: the whole head of a request must arrive
/// within this time of its first byte, however steadily it trickles in.
pub const DEFAULT_HEADER_TIMEOUT: Duration = Duration::from_secs(15);

/// Default drain timeout: how long a shutdown waits for in-flight requests.
pub const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);

/// Pause before accepting again after `accept` ran out of file descriptors.
const ACCEPT_RETRY_MS: u64 = 100;

/// Longest the epoll/kqueue loop waits for events (whatever the configured
/// `CHOPIN_EPOLL_TIMEOUT_MS`), so the shutdown flag is always seen.
#[cfg(not(all(target_os = "linux", feature = "io-uring")))]
const MAX_WAIT_MS: i32 = 1000;

/// A duration in timer ticks, rounded up (at least one tick).
fn ticks(d: Duration) -> u32 {
    let ms = u64::try_from(d.as_millis()).unwrap_or(u64::MAX);
    // Capped well inside the wrapping tick comparison range.
    ms.div_ceil(TICK_MS).clamp(1, u64::from(u32::MAX / 4)) as u32
}

/// A timeout from an environment variable holding milliseconds.
fn env_timeout(var: &str, default: Duration) -> Duration {
    std::env::var(var)
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .map_or(default, Duration::from_millis)
}

/// Outcome of [`Worker::process_requests`].
enum Batch {
    /// No complete request is buffered and no response was produced — more
    /// input is needed.
    NeedInput,
    /// Responses were queued; they must be flushed before any further request
    /// is processed.  (Malformed requests queue a 400/413 and clear
    /// keep-alive, so they also end up here and close after the flush.)
    Flush,
}

/// Outcome of `Worker::start_output` (io_uring path).
#[cfg(all(target_os = "linux", feature = "io-uring"))]
enum UringOut {
    /// A write was submitted; its completion continues the output.
    InFlight,
    /// The socket is full: wait for its POLLOUT poll.
    Parked,
    /// All queued output has been sent.
    Done,
    /// Write error, a file shorter than promised, no SQE — close.
    Failed,
}

/// Outcome of one `Worker::flush` call (epoll/kqueue path).
#[cfg(not(all(target_os = "linux", feature = "io-uring")))]
enum Flush {
    /// All queued output has been written.
    Done,
    /// The socket would block; wait for writability.
    Pending,
    /// Write error — close the connection.
    Failed,
}

pub struct Worker {
    #[allow(dead_code)]
    id: usize,
    router: Router,
    metrics: Arc<WorkerMetrics>,
    listen_fd: i32, // Dedicated SO_REUSEPORT listener
    slab_capacity: usize,
    #[cfg_attr(all(target_os = "linux", feature = "io-uring"), allow(dead_code))]
    epoll_timeout_ms: i32,
    /// Phase 3.2 Option C: maximum number of pipelined requests to dispatch per
    /// event-loop iteration before forcing a write flush.  0 = unlimited.
    /// Configurable via `CHOPIN_MAX_PIPELINE_DEPTH` env var or
    /// `Server::with_max_pipeline_depth()`.
    max_pipeline_depth: u32,
    /// Maximum allowed total request size (headers + body) in bytes.
    /// Requests exceeding this are rejected with 413 Content Too Large.
    /// Defaults to `MAX_REQUEST_SIZE`.
    max_request_size: usize,
    /// Largest size a connection's read buffer may grow to.  A request is
    /// only parsed once it is completely buffered, so this follows
    /// `max_request_size` (but is never below the default buffer size).
    read_buf_limit: usize,
    /// Timeouts, in timer ticks (see [`DEFAULT_IDLE_TIMEOUT`] and friends).
    idle_timeout_ticks: u32,
    header_timeout_ticks: u32,
    drain_timeout_ticks: u32,
    /// Monotonic clock in milliseconds ([`syscalls::monotonic_ms`]), read
    /// once per event-loop iteration.
    now_ms: u64,
    /// `now_ms` at which the cached `Date` header must be refreshed (the
    /// next wall-clock second).
    next_date_ms: u64,
    /// io_uring: tick at which to re-arm the accept after `EMFILE` & co.
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    accept_retry: std::cell::Cell<Option<u32>>,
    /// io_uring: close operations submitted and not completed yet — the
    /// worker waits for them before it tears its ring down.
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    closes_in_flight: std::cell::Cell<u32>,
    #[cfg(feature = "tls")]
    tls_config: Option<crate::tls::TlsServerConfig>,
    // Phase 4: Per-worker Date header cache. Refreshed at most once per second.
    // Stored on Worker so both epoll and io_uring event loops share the same field.
    date_cache: [u8; 29],
    date_cache_secs: u32,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.close_listener();
    }
}

impl Worker {
    /// Create a worker serving connections accepted on `listen_fd` (a
    /// non-blocking listening socket, or `-1` for none).  The worker owns the
    /// listener: it closes it when shutdown begins, or when dropped.
    pub fn new(id: usize, router: Router, metrics: Arc<WorkerMetrics>, listen_fd: i32) -> Self {
        let slab_capacity = std::env::var("CHOPIN_SLAB_CAPACITY")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(8_000); // Phase 1: 32 KiB read + 32 KiB write = 64 KiB/conn; 8k slots ≈ 512 MB/worker

        let epoll_timeout_ms = std::env::var("CHOPIN_EPOLL_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse::<i32>().ok())
            .unwrap_or(100); // Reduced from 1000ms to 100ms for better responsiveness

        let max_pipeline_depth = std::env::var("CHOPIN_MAX_PIPELINE_DEPTH")
            .ok()
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(0); // 0 = unlimited

        let max_request_size = std::env::var("CHOPIN_MAX_REQUEST_SIZE")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(crate::parser::MAX_REQUEST_SIZE);

        let mut worker = Self {
            id,
            router,
            metrics,
            listen_fd,
            slab_capacity,
            epoll_timeout_ms,
            max_pipeline_depth,
            max_request_size,
            read_buf_limit: read_buf_limit(max_request_size),
            idle_timeout_ticks: ticks(env_timeout("CHOPIN_IDLE_TIMEOUT_MS", DEFAULT_IDLE_TIMEOUT)),
            header_timeout_ticks: ticks(env_timeout(
                "CHOPIN_HEADER_TIMEOUT_MS",
                DEFAULT_HEADER_TIMEOUT,
            )),
            drain_timeout_ticks: ticks(env_timeout(
                "CHOPIN_DRAIN_TIMEOUT_MS",
                DEFAULT_DRAIN_TIMEOUT,
            )),
            now_ms: 0,
            next_date_ms: 0,
            #[cfg(all(target_os = "linux", feature = "io-uring"))]
            accept_retry: std::cell::Cell::new(None),
            #[cfg(all(target_os = "linux", feature = "io-uring"))]
            closes_in_flight: std::cell::Cell::new(0),
            #[cfg(feature = "tls")]
            tls_config: None,
            date_cache: [b' '; 29],
            date_cache_secs: 0,
        };
        worker.refresh_clock();
        worker
    }

    /// How long a connection may make no progress before it is closed (a
    /// partially received request is answered with `408` first).  Defaults to
    /// [`DEFAULT_IDLE_TIMEOUT`] or `CHOPIN_IDLE_TIMEOUT_MS`.
    pub fn set_idle_timeout(&mut self, timeout: Duration) {
        self.idle_timeout_ticks = ticks(timeout);
    }

    /// How long after its first byte the head of a request must be complete
    /// (answered with `408` otherwise).  Defaults to
    /// [`DEFAULT_HEADER_TIMEOUT`] or `CHOPIN_HEADER_TIMEOUT_MS`.
    pub fn set_header_timeout(&mut self, timeout: Duration) {
        self.header_timeout_ticks = ticks(timeout);
    }

    /// How long a shutdown waits for in-flight requests before the worker
    /// exits anyway.  Defaults to [`DEFAULT_DRAIN_TIMEOUT`] or
    /// `CHOPIN_DRAIN_TIMEOUT_MS`.
    pub fn set_drain_timeout(&mut self, timeout: Duration) {
        self.drain_timeout_ticks = ticks(timeout);
    }

    /// Close the listening socket (idempotent).  New connections are then
    /// refused by the kernel instead of waiting in a backlog nobody serves.
    fn close_listener(&mut self) {
        if self.listen_fd < 0 {
            return;
        }
        // An io_uring multishot accept holds its own reference to the
        // listener, so closing the fd alone would not stop it; shutting the
        // socket down stops listening and completes the accept.
        #[cfg(all(target_os = "linux", feature = "io-uring"))]
        unsafe {
            libc::shutdown(self.listen_fd, libc::SHUT_RD);
        }
        unsafe {
            libc::close(self.listen_fd);
        }
        self.listen_fd = -1;
    }

    /// Configure TLS for this worker. Must be called before `run()`.
    #[cfg(feature = "tls")]
    pub fn set_tls_config(&mut self, cfg: crate::tls::TlsServerConfig) {
        self.tls_config = Some(cfg);
    }

    /// Override the maximum number of pipelined requests to batch-dispatch per
    /// event-loop iteration.  `0` means unlimited (the default).
    ///
    /// Setting this to a small value (e.g. `8`) improves fairness across
    /// connections when clients send many back-to-back pipelined requests,
    /// by forcing a write flush sooner and giving other ready connections a
    /// chance to be served.
    pub fn set_max_pipeline_depth(&mut self, depth: u32) {
        self.max_pipeline_depth = depth;
    }

    /// Override the per-request size limit.  Called by the server builder when
    /// `Server::with_max_request_size()` is configured.
    pub fn set_max_request_size(&mut self, size: usize) {
        self.max_request_size = size;
        self.read_buf_limit = read_buf_limit(size);
    }

    // ── Clock and timers ────────────────────────────────────────────────────

    /// Read the clock — once per event-loop iteration, right after waiting,
    /// so that everything handled in the iteration sees the current time —
    /// and refresh the cached `Date` header when a new second has begun.
    #[inline]
    fn refresh_clock(&mut self) {
        self.now_ms = syscalls::monotonic_ms();
        if self.now_ms >= self.next_date_ms {
            self.refresh_date();
        }
    }

    #[cold]
    fn refresh_date(&mut self) {
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let secs = wall.as_secs() as u32;
        if secs != self.date_cache_secs {
            let date = httpdate::fmt_http_date(UNIX_EPOCH + Duration::from_secs(wall.as_secs()));
            self.date_cache.copy_from_slice(date.as_bytes());
            self.date_cache_secs = secs;
        }
        // Next refresh when the wall clock reaches the next second.
        self.next_date_ms = self.now_ms + 1000 - u64::from(wall.subsec_millis());
    }

    /// The current timer tick.
    #[inline(always)]
    fn now_tick(&self) -> u32 {
        (self.now_ms / TICK_MS) as u32
    }

    /// Set a connection's deadline for what it is doing now, after it made
    /// progress (any readiness event or completion):
    /// * a request head is arriving → the head timeout, counted from the
    ///   first time this is seen for the request and never extended (a
    ///   slowloris client trickling header bytes cannot keep it alive);
    /// * lingering close → unchanged (fixed when the linger began);
    /// * otherwise (idle keep-alive, receiving a body, sending a response)
    ///   → the idle timeout from now.
    #[inline]
    fn refresh_deadline(&self, conn: &mut Conn, token: u64, wheel: &mut TimerWheel) {
        let now = self.now_tick();
        match conn.state {
            ConnState::Lingering => {}
            ConnState::Reading if conn.read_len != 0 && !conn.parse.head_complete() => {
                if !conn.parse.is_marked() {
                    conn.parse.mark();
                    conn.deadline = now.wrapping_add(self.header_timeout_ticks);
                }
            }
            _ => conn.deadline = now.wrapping_add(self.idle_timeout_ticks),
        }
        arm_timer(conn, token, wheel);
    }

    /// Dispatches to the io_uring event loop on Linux with the `io-uring` feature,
    /// or falls back to the epoll/kqueue event loop on all other platforms.
    pub fn run(&mut self, shutdown: Arc<AtomicBool>) -> ChopinResult<()> {
        #[cfg(all(target_os = "linux", feature = "io-uring"))]
        {
            eprintln!("[chopin] worker-{} using io_uring event loop", self.id);
            self.run_uring(shutdown)
        }
        #[cfg(not(all(target_os = "linux", feature = "io-uring")))]
        self.run_epoll(shutdown)
    }

    // ── Shared request processing (epoll/kqueue and io_uring) ───────────────
    //
    // Invariants shared by both event loops:
    //  * Once `parse_request` returns `Ok`, the request's bytes are consumed
    //    from the read buffer *before* the handler runs, and the handler runs
    //    exactly once. A request is never parsed twice (the parser may decode
    //    chunked bodies in place, so re-parsing would misread body bytes).
    //  * A response is always fully serialized when its request is handled:
    //    the write buffer grows on demand (up to `MAX_WRITE_BUF_SIZE`; beyond
    //    that the response is replaced by a 500 and the connection closes).
    //  * Output is emitted in order: buffered bytes, then the zero-copy body,
    //    then the sendfile body. Once a zero-copy/sendfile body is queued, no
    //    further request is processed until all output has been flushed.
    //  * A `101 Switching Protocols` response is the last response on the
    //    connection: it is flushed and the connection is closed.

    /// Serialize `response` after whatever is already queued in the write
    /// buffer. Always consumes the response.
    ///
    /// Returns `true` when no further pipelined request may be processed until
    /// all queued output has been flushed: a zero-copy or sendfile body is
    /// pending (it must go out after the bytes already in the buffer), or the
    /// connection is closing (`Connection: close`, 101, fatal 500).
    ///
    /// `http10`: the request was HTTP/1.0, which has no chunked coding — a
    /// streamed body is then delimited by closing the connection.
    #[inline(always)]
    fn write_response(
        &self,
        conn: &mut Conn,
        response: crate::http::Response,
        mut keep_alive: bool,
        is_head: bool,
        http10: bool,
    ) -> bool {
        let wstart = conn.write_len as usize;
        let mut pos = wstart;
        let mut overflow = false;

        macro_rules! w {
            ($src:expr) => {
                if !overflow && !put(conn, &mut pos, $src) {
                    overflow = true;
                }
            };
        }

        // After a 101 the bytes on the socket are no longer HTTP/1.1. There is
        // no upgrade hook yet, so the 101 must be the last thing we send and
        // nothing after it may be parsed (a proxy tunnels those bytes blindly).
        let switching = response.status == 101;
        if switching {
            keep_alive = false;
        }
        // RFC 9110 §6.4.1/§8.6: 1xx, 204 and 304 responses have no content
        // and no Content-Length.  A HEAD response keeps the headers (incl.
        // the length a GET would have) but never a body.
        let bodyless = switching || matches!(response.status, 100..=199 | 204 | 304);
        let send_body = !bodyless && !is_head;

        // `Connection: close` set by the handler ends the connection; the
        // server writes the Connection header itself (except for a 101,
        // whose `Connection: Upgrade` comes from the handler).
        if !switching && keep_alive && !response.headers.is_empty() {
            for h in response.headers.iter() {
                if h.name.eq_ignore_ascii_case("connection")
                    && h.value
                        .as_str()
                        .split(',')
                        .any(|t| t.trim().eq_ignore_ascii_case("close"))
                {
                    keep_alive = false;
                }
            }
        }

        if let crate::http::Body::Raw(raw) = response.body {
            // ── Body::Raw: fully pre-baked response, written verbatim ──
            if raw.len() > WRITEV_THRESHOLD {
                // Zero-copy: sent after everything already queued.
                conn.body_ptr = raw.as_ptr() as usize;
                conn.body_total = raw.len() as u32;
                conn.body_sent = 0;
            } else {
                w!(raw);
            }
        } else {
            // Fast-path: 200 OK + known content-type → single memcpy
            // (status + server + content-type pre-baked together).
            let ct_written = if response.status == 200 {
                match response.content_type {
                    "application/json" => {
                        w!(FAST_200_JSON);
                        true
                    }
                    "text/plain" => {
                        w!(FAST_200_TEXT);
                        true
                    }
                    "text/html; charset=utf-8" => {
                        w!(FAST_200_HTML);
                        true
                    }
                    _ => {
                        w!(STATUS_200_PREFIX);
                        false
                    }
                }
            } else {
                // Phase 2: Pre-baked status line + Server for common codes.
                match response.status {
                    201 => w!(b"HTTP/1.1 201 Created\r\nServer: chopin\r\n"),
                    204 => w!(b"HTTP/1.1 204 No Content\r\nServer: chopin\r\n"),
                    206 => w!(b"HTTP/1.1 206 Partial Content\r\nServer: chopin\r\n"),
                    301 => w!(b"HTTP/1.1 301 Moved Permanently\r\nServer: chopin\r\n"),
                    302 => w!(b"HTTP/1.1 302 Found\r\nServer: chopin\r\n"),
                    304 => w!(b"HTTP/1.1 304 Not Modified\r\nServer: chopin\r\n"),
                    400 => w!(b"HTTP/1.1 400 Bad Request\r\nServer: chopin\r\n"),
                    401 => w!(b"HTTP/1.1 401 Unauthorized\r\nServer: chopin\r\n"),
                    403 => w!(b"HTTP/1.1 403 Forbidden\r\nServer: chopin\r\n"),
                    404 => w!(b"HTTP/1.1 404 Not Found\r\nServer: chopin\r\n"),
                    405 => w!(b"HTTP/1.1 405 Method Not Allowed\r\nServer: chopin\r\n"),
                    408 => w!(b"HTTP/1.1 408 Request Timeout\r\nServer: chopin\r\n"),
                    409 => w!(b"HTTP/1.1 409 Conflict\r\nServer: chopin\r\n"),
                    410 => w!(b"HTTP/1.1 410 Gone\r\nServer: chopin\r\n"),
                    413 => w!(b"HTTP/1.1 413 Content Too Large\r\nServer: chopin\r\n"),
                    422 => w!(b"HTTP/1.1 422 Unprocessable Entity\r\nServer: chopin\r\n"),
                    429 => w!(b"HTTP/1.1 429 Too Many Requests\r\nServer: chopin\r\n"),
                    500 => w!(b"HTTP/1.1 500 Internal Server Error\r\nServer: chopin\r\n"),
                    501 => w!(b"HTTP/1.1 501 Not Implemented\r\nServer: chopin\r\n"),
                    502 => w!(b"HTTP/1.1 502 Bad Gateway\r\nServer: chopin\r\n"),
                    503 => w!(b"HTTP/1.1 503 Service Unavailable\r\nServer: chopin\r\n"),
                    504 => w!(b"HTTP/1.1 504 Gateway Timeout\r\nServer: chopin\r\n"),
                    _ => {
                        let mut sl_buf = [0u8; 40];
                        let sl_len = status_line(response.status, &mut sl_buf);
                        w!(&sl_buf[..sl_len]);
                        w!(b"Server: chopin\r\n");
                    }
                }
                false
            };

            // Content-Type: skip if already baked into fast-path prefix, for
            // content-less statuses, and when the handler set its own
            // (`with_header("Content-Type", ..)` empties `content_type`).
            if !ct_written && !bodyless && !response.content_type.is_empty() {
                match response.content_type {
                    "text/plain" => w!(CT_TEXT_PLAIN),
                    "application/json" => w!(CT_APP_JSON),
                    ct => {
                        w!(b"Content-Type: ");
                        w!(ct.as_bytes());
                        w!(b"\r\n");
                    }
                }
            }

            if bodyless {
                // RFC 9110 §8.6: no Content-Length in a 1xx or 204 response
                // (and a 304's would describe the GET representation).
            } else if matches!(response.body, crate::http::Body::Stream(_)) {
                if http10 {
                    // HTTP/1.0 has no chunked coding: the body runs until
                    // the connection closes (RFC 9112 §6.3).
                    keep_alive = false;
                } else {
                    w!(b"Transfer-Encoding: chunked\r\n");
                }
            } else {
                w!(b"Content-Length: ");
                let body_len = response.body.len();
                // Phase 2: LUT-based encoding — 2 digits/iter, fills right-to-left, no reverse.
                let mut itoa_buf = [0u8; 20];
                let itoa_start = {
                    let mut n = body_len;
                    let mut p: usize = 20;
                    if n == 0 {
                        p -= 1;
                        itoa_buf[p] = b'0';
                    } else {
                        while n >= 100 {
                            let q = n / 100;
                            let r = (n % 100) * 2;
                            n = q;
                            p -= 2;
                            itoa_buf[p] = DEC_DIGITS_LUT[r];
                            itoa_buf[p + 1] = DEC_DIGITS_LUT[r + 1];
                        }
                        if n >= 10 {
                            let r = n * 2;
                            p -= 2;
                            itoa_buf[p] = DEC_DIGITS_LUT[r];
                            itoa_buf[p + 1] = DEC_DIGITS_LUT[r + 1];
                        } else {
                            p -= 1;
                            itoa_buf[p] = b'0' + n as u8;
                        }
                    }
                    p
                };
                w!(&itoa_buf[itoa_start..]);
                w!(b"\r\n");
            }

            if !switching {
                if keep_alive {
                    w!(b"Connection: keep-alive\r\n");
                } else {
                    w!(b"Connection: close\r\n");
                }
            }

            for header in response.headers.iter() {
                // Message framing belongs to the server: a handler-supplied
                // Content-Length / Transfer-Encoding would contradict the one
                // written above (a response-splitting vector behind proxies).
                let name = header.name;
                if name.eq_ignore_ascii_case("content-length")
                    || name.eq_ignore_ascii_case("transfer-encoding")
                    || (!switching && name.eq_ignore_ascii_case("connection"))
                {
                    continue;
                }
                w!(name.as_bytes());
                w!(b": ");
                w!(header.value.as_str().as_bytes());
                w!(b"\r\n");
            }

            // RFC 7231 §7.1.1.2: every response MUST include a Date.
            // Phase 4: Per-worker cache refreshed at most once per second.
            w!(b"Date: ");
            w!(&self.date_cache);
            w!(b"\r\n");

            w!(b"\r\n");

            // Body (only when the headers fit and the response has content;
            // a skipped body — e.g. HEAD — is simply dropped, closing any fd)
            if !overflow && send_body {
                match response.body {
                    crate::http::Body::Empty | crate::http::Body::Raw(_) => {}
                    crate::http::Body::Static(b) => {
                        // Small bodies are copied so pipelined responses can be
                        // batched into a single write; large ones go zero-copy
                        // via writev (after everything already queued).
                        if b.len() > WRITEV_THRESHOLD {
                            conn.body_ptr = b.as_ptr() as usize;
                            conn.body_total = b.len() as u32;
                            conn.body_sent = 0;
                        } else {
                            w!(b);
                        }
                    }
                    crate::http::Body::Bytes(b) => {
                        if b.len() > WRITEV_THRESHOLD {
                            let boxed = b.into_boxed_slice();
                            conn.body_ptr = boxed.as_ptr() as usize;
                            conn.body_total = boxed.len() as u32;
                            conn.body_sent = 0;
                            conn.body_owned = Some(boxed);
                        } else {
                            w!(b.as_slice());
                        }
                    }
                    crate::http::Body::Stream(mut iter) => {
                        // The iterator is user code running after the handler
                        // returned: contain its panics like the handler's.
                        #[cfg(feature = "catch-panic")]
                        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            put_chunks(conn, &mut pos, &mut *iter, !http10)
                        }))
                        .unwrap_or(false);
                        #[cfg(not(feature = "catch-panic"))]
                        let ok = put_chunks(conn, &mut pos, &mut *iter, !http10);
                        if !ok {
                            overflow = true;
                        }
                    }
                    crate::http::Body::File {
                        mut fd,
                        offset,
                        len,
                    } => {
                        let file_fd = fd.take();
                        if file_fd >= 0 {
                            conn.sendfile_fd = file_fd;
                            conn.sendfile_offset = offset;
                            conn.sendfile_remaining = len;
                        } else {
                            // The promised body can never be sent.
                            keep_alive = false;
                        }
                    }
                }
            }
        }

        if overflow {
            // The response does not fit even at MAX_WRITE_BUF_SIZE (or its
            // stream panicked): drop what was written for it and send a 500.
            // `WRITE_HEADROOM` free bytes were guaranteed before handling.
            conn.body_clear();
            conn.close_sendfile();
            pos = wstart;
            if !put(conn, &mut pos, RESPONSE_500_CLOSE) {
                pos = wstart;
            }
            keep_alive = false;
        }

        conn.write_len = pos as u32;
        if !keep_alive {
            conn.flags &= !crate::conn::CONN_KEEP_ALIVE;
        }
        !keep_alive || conn.body_ptr != 0 || conn.sendfile_fd >= 0
    }

    /// Parse and handle every complete request buffered in `conn.read_buf`,
    /// appending the responses to the write buffer. Must only be called when
    /// no earlier output is pending (`!conn.has_pending_output()`), so new
    /// responses can never overtake an in-flight body.
    fn process_requests(&self, conn: &mut Conn, is_shutting_down: bool) -> Batch {
        // Deferred compaction: track the consumed prefix, compact once at end.
        let mut read_offset: usize = 0;
        // Phase 3.2 Option C: count requests dispatched in this batch.
        let mut handled: u32 = 0;

        let outcome = loop {
            let rl = conn.read_len as usize;
            if rl == 0 {
                break Batch::NeedInput;
            }

            // Headroom: stop batching once the write buffer is nearly full.
            if conn.write_len as usize + WRITE_HEADROOM > conn.write_buf.len() {
                break Batch::Flush;
            }

            // Phase 3.2 Option C: enforce max pipeline depth — flush queued
            // responses before processing more requests.
            if self.max_pipeline_depth > 0 && handled >= self.max_pipeline_depth {
                break Batch::Flush;
            }

            // Resumable: a request arriving in pieces is not re-parsed from
            // its start on every read (the progress lives in `conn.parse`).
            match crate::parser::parse_request_resumable(
                &mut conn.read_buf[read_offset..read_offset + rl],
                self.max_request_size,
                &mut conn.parse,
            ) {
                Ok((req, consumed, version)) => {
                    // Consume the request *now*: whatever happens below, these
                    // bytes are never parsed (or handled) again.
                    read_offset += consumed;
                    conn.read_len = (rl - consumed) as u32;
                    handled += 1;

                    conn.requests_served += 1;
                    // Phase 3.1: track in-flight requests.
                    conn.inflight = conn.inflight.saturating_add(1);

                    // Context is built in place (the request is ~1 KiB; avoid
                    // extra by-value hops on the hot path).
                    let mut ctx = crate::http::Context {
                        req,
                        params: [("", ""); crate::http::MAX_PARAMS],
                        param_count: 0,
                        peer_addr: conn.peer_addr,
                    };

                    // D.2: Cap keep-alive requests per connection.
                    let http10 = version == crate::parser::Version::Http10;
                    let keep_alive = (conn.flags & crate::conn::CONN_KEEP_ALIVE) != 0
                        && !is_shutting_down
                        && conn.requests_served < KEEPALIVE_MAX_REQUESTS
                        && wants_keep_alive(&ctx.req, http10);

                    self.metrics.inc_req();
                    let is_head = ctx.req.method == crate::http::Method::Head;

                    // Route and run the handler — exactly once per request.
                    let response = match self.router.match_route(ctx.req.method, ctx.req.path) {
                        Some((handler, params, param_count, composed)) => {
                            ctx.params = params;
                            ctx.param_count = param_count;
                            let handler_ptr = *handler;

                            #[cfg(feature = "catch-panic")]
                            let response =
                                match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    if let Some(c) = composed {
                                        (**c)(ctx)
                                    } else {
                                        handler_ptr(ctx)
                                    }
                                })) {
                                    Ok(r) => r,
                                    Err(_) => crate::http::Response::server_error(),
                                };

                            #[cfg(not(feature = "catch-panic"))]
                            let response = if let Some(c) = composed {
                                (**c)(ctx)
                            } else {
                                handler_ptr(ctx)
                            };

                            response
                        }
                        // 404 / 405 (+ Allow), with the global middleware
                        // (CORS, logging, rate limiting) wrapped around it.
                        None => {
                            #[cfg(feature = "catch-panic")]
                            let response =
                                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    self.router.dispatch_unmatched(ctx)
                                }))
                                .unwrap_or_else(|_| crate::http::Response::server_error());
                            #[cfg(not(feature = "catch-panic"))]
                            let response = self.router.dispatch_unmatched(ctx);
                            response
                        }
                    };

                    let stop = self.write_response(conn, response, keep_alive, is_head, http10);
                    conn.inflight = conn.inflight.saturating_sub(1);
                    if stop {
                        break Batch::Flush;
                    }
                }
                Err(crate::parser::ParseError::Incomplete) => {
                    // The head is complete but not the body, and the client
                    // waits for permission to send it: `100 Continue`, once,
                    // after any responses already queued.
                    if conn.parse.wants_continue() {
                        let mut pos = conn.write_len as usize;
                        if put(conn, &mut pos, RESPONSE_100_CONTINUE) {
                            conn.write_len = pos as u32;
                            conn.parse.set_continue_sent();
                            break Batch::Flush;
                        }
                    }
                    break Batch::NeedInput;
                }
                Err(err) => {
                    // Fatal for the connection: answer with 413/431/400 after
                    // any responses already queued, then close.  Nothing after
                    // the bad request is parsed, since its framing is unknown.
                    let reply = match err {
                        crate::parser::ParseError::TooLarge => too_large_reply(
                            &conn.read_buf[read_offset..read_offset + rl],
                            self.max_request_size,
                        ),
                        _ => RESPONSE_400_CLOSE,
                    };
                    reject(conn, reply);
                    break Batch::Flush;
                }
            }
        };

        // Deferred compaction: single memcpy after all pipelined parses.
        if read_offset > 0 {
            let remaining = conn.read_len as usize;
            if remaining > 0 {
                conn.read_buf
                    .copy_within(read_offset..read_offset + remaining, 0);
            }
        }

        match outcome {
            // Responses were produced — they must be flushed before reading.
            Batch::NeedInput if handled > 0 => Batch::Flush,
            other => other,
        }
    }

    // ── epoll / kqueue path ─────────────────────────────────────────────────

    #[cfg(not(all(target_os = "linux", feature = "io-uring")))]
    #[allow(clippy::collapsible_if)]
    fn run_epoll(&mut self, shutdown: Arc<AtomicBool>) -> ChopinResult<()> {
        // 1. Setup epoll/kqueue instance
        let epoll = Epoll::new()?;

        // Register the listen fd. Connection tokens are `idx | generation << 32`
        // and can never equal u64::MAX.
        let listen_token = u64::MAX;
        if self.listen_fd >= 0 {
            epoll.add(self.listen_fd, listen_token, EPOLLIN)?;
        }

        // 2. Initialize Slab Allocator
        // Default 10k = ~80 MB per worker (Conn is ~8 KB each).
        // Override via CHOPIN_SLAB_CAPACITY env var for heavy load.
        let mut slab = ConnectionSlab::new(self.slab_capacity);

        let mut events = vec![epoll_event { events: 0, u64: 0 }; 2048]; // Process up to 2048 events at once (doubled)

        self.refresh_clock();
        let mut wheel = TimerWheel::new(self.now_tick());
        let mut due: Vec<(u64, u32)> = Vec::new();
        // Tick at which the drain ends, once shutdown has begun.
        let mut drain_deadline: Option<u32> = None;
        // Tick at which to accept again after running out of descriptors.
        let mut accept_retry: Option<u32> = None;

        loop {
            let is_shutting_down = shutdown.load(Ordering::Acquire);
            if is_shutting_down {
                if drain_deadline.is_none() {
                    self.begin_drain(&mut slab, &epoll);
                    accept_retry = None;
                    drain_deadline = Some(self.now_tick().wrapping_add(self.drain_timeout_ticks));
                }
                // D.3: exit once every connection is done, or at the drain
                // deadline even if some remain.
                if slab.is_empty()
                    || drain_deadline.is_some_and(|d| tick_before(d, self.now_tick()))
                {
                    break;
                }
            }

            self.expire_timers(&mut slab, &epoll, &mut wheel, &mut due, is_shutting_down);
            if let Some(at) = accept_retry
                && !tick_before(self.now_tick(), at)
            {
                accept_retry = self.accept_pending(&mut slab, &epoll, &mut wheel);
            }

            // Never sleep past the next tick while anything time-based is
            // pending (configured timeout: 0 = spin-poll, < 0 = no limit),
            // nor longer than a second, so a shutdown is always noticed.
            let mut wait_ms = self.epoll_timeout_ms;
            if !(0..=MAX_WAIT_MS).contains(&wait_ms) {
                wait_ms = MAX_WAIT_MS;
            }
            if !wheel.is_empty() || accept_retry.is_some() || drain_deadline.is_some() {
                wait_ms = wait_ms.min((TICK_MS - self.now_ms % TICK_MS) as i32);
            }
            let n = epoll.wait(&mut events, wait_ms).unwrap_or(0);
            self.refresh_clock();

            for event in &events[..n] {
                let token = event.u64;
                if token == listen_token {
                    // Direct accept (SO_REUSEPORT).  While backing off after
                    // EMFILE the retry timer drains the backlog.
                    if !is_shutting_down && accept_retry.is_none() {
                        accept_retry = self.accept_pending(&mut slab, &epoll, &mut wheel);
                    }
                    continue;
                }

                // Regular connection event. The token carries the slot
                // generation: an event queued for a connection that has
                // since been closed — e.g. kqueue's separate EVFILT_READ
                // and EVFILT_WRITE events for one fd in the same batch —
                // is dropped instead of acting on the freed (or reused) slot.
                let Some(idx) = slab.resolve(token) else {
                    continue;
                };
                let Some(conn) = slab.get_mut(idx) else {
                    continue;
                };
                let ev = event.events;
                let failed = ev & (EPOLLHUP | EPOLLERR) as u32 != 0;
                if failed || ev & EPOLLRDHUP as u32 != 0 {
                    // The peer is done sending: read until EOF.
                    conn.flags |= crate::conn::CONN_PEER_EOF;
                }
                let is_read = ev & (EPOLLIN | EPOLLRDHUP) as u32 != 0 || failed;
                let is_write = ev & EPOLLOUT as u32 != 0 || failed;
                let state = self.drive_conn(conn, is_read, is_write, is_shutting_down);
                self.after_drive(&mut slab, &epoll, &mut wheel, idx, token, state);
            }
        }

        for i in 0..slab.capacity() {
            if let Some(conn) = slab.get_mut(i) {
                if conn.state != ConnState::Free {
                    conn.close_sendfile();
                    conn.body_clear();
                    conn.tls_clear();
                    unsafe {
                        libc::close(conn.fd);
                    }
                }
            }
        }
        self.close_listener();

        Ok(())
    }

    /// Accept every queued connection.  Returns the tick at which to try
    /// again when accepting had to stop because the process ran out of file
    /// descriptors (or kernel memory): under edge-triggering no new event
    /// would announce the connections still queued.
    #[cfg(not(all(target_os = "linux", feature = "io-uring")))]
    fn accept_pending(
        &self,
        slab: &mut ConnectionSlab,
        epoll: &Epoll,
        wheel: &mut TimerWheel,
    ) -> Option<u32> {
        loop {
            match syscalls::accept_connection(self.listen_fd) {
                Ok(Some(client_fd)) => self.register_conn(slab, epoll, wheel, client_fd),
                Ok(None) => return None,
                Err(ChopinError::Io(e)) => {
                    match syscalls::classify_accept_error(e.raw_os_error().unwrap_or(0)) {
                        syscalls::AcceptError::Skip => continue,
                        syscalls::AcceptError::Exhausted => {
                            tracing::warn!(error = %e, "accept: out of resources; retrying shortly");
                            return Some(
                                self.now_tick()
                                    .wrapping_add(ticks(Duration::from_millis(ACCEPT_RETRY_MS))),
                            );
                        }
                        syscalls::AcceptError::Fatal => {
                            tracing::error!(error = %e, "accept failed");
                            return None;
                        }
                    }
                }
                Err(_) => return None,
            }
        }
    }

    /// Set up a freshly accepted connection (or close it if the slab is full).
    #[cfg(not(all(target_os = "linux", feature = "io-uring")))]
    fn register_conn(
        &self,
        slab: &mut ConnectionSlab,
        epoll: &Epoll,
        wheel: &mut TimerWheel,
        client_fd: i32,
    ) {
        // Explicitly set TCP_NODELAY on every accepted socket.
        // Inheritance from the listener is not guaranteed on all
        // platforms (notably macOS), so we set it unconditionally.
        unsafe {
            let one: libc::c_int = 1;
            libc::setsockopt(
                client_fd,
                libc::IPPROTO_TCP,
                libc::TCP_NODELAY,
                &one as *const _ as *const libc::c_void,
                std::mem::size_of_val(&one) as libc::socklen_t,
            );
            // Disable delayed ACK on Linux for lower latency.
            #[cfg(target_os = "linux")]
            libc::setsockopt(
                client_fd,
                libc::IPPROTO_TCP,
                libc::TCP_QUICKACK,
                &one as *const _ as *const libc::c_void,
                std::mem::size_of_val(&one) as libc::socklen_t,
            );
        }
        let Ok(idx) = slab.allocate(client_fd) else {
            // Out of capacity - backpressure
            unsafe {
                libc::close(client_fd);
            }
            return;
        };
        let token = slab.token(idx);
        if epoll.add(client_fd, token, CONN_INTERESTS).is_err() {
            slab.free(idx);
            unsafe {
                libc::close(client_fd);
            }
            return;
        }
        let Some(conn) = slab.get_mut(idx) else {
            return;
        };
        conn.state = ConnState::Reading;
        conn.flags = crate::conn::CONN_KEEP_ALIVE;
        conn.requests_served = 0;
        conn.parse.reset();
        conn.peer_addr = crate::syscalls::get_peer_addr(client_fd);
        // Initialise TLS session if server is TLS-enabled
        #[cfg(feature = "tls")]
        if let Some(ref tls_cfg) = self.tls_config {
            match tls_cfg.new_session() {
                Ok(session) => {
                    conn.tls_session = Some(Box::new(session));
                }
                Err(_e) => {
                    // TLS session init failed — drop connection
                    tracing::warn!("TLS session init failed; dropping connection");
                    epoll.delete(client_fd).ok();
                    slab.free(idx);
                    unsafe {
                        libc::close(client_fd);
                    }
                    return;
                }
            }
        }
        self.metrics.inc_conn();
        // A connection that never sends anything is idle.  Its slot may hold
        // a stale `timer_tick` of an earlier connection: always add an entry.
        conn.deadline = self.now_tick().wrapping_add(self.idle_timeout_ticks);
        conn.timer_tick = wheel.schedule(token, conn.deadline);
    }

    /// Apply the state `drive_conn` returned: close, or adjust write interest
    /// (registered exactly while output is parked — one epoll_ctl/kevent per
    /// transition; on kqueue removing it deletes the EVFILT_WRITE knote, so
    /// idle keep-alive connections get no spurious writable wakeups) and the
    /// connection's deadline.
    #[cfg(not(all(target_os = "linux", feature = "io-uring")))]
    #[inline]
    fn after_drive(
        &self,
        slab: &mut ConnectionSlab,
        epoll: &Epoll,
        wheel: &mut TimerWheel,
        idx: usize,
        token: u64,
        state: ConnState,
    ) {
        if state == ConnState::Closing {
            self.close_conn(slab, epoll, idx);
            return;
        }
        let Some(conn) = slab.get_mut(idx) else {
            return;
        };
        conn.state = state;
        let want_out = state == ConnState::Writing;
        if want_out != ((conn.flags & crate::conn::CONN_EPOLLOUT) != 0) {
            conn.flags ^= crate::conn::CONN_EPOLLOUT;
            let interests = if want_out {
                CONN_INTERESTS | EPOLLOUT
            } else {
                CONN_INTERESTS
            };
            let _ = epoll.modify(conn.fd, token, interests);
        }
        self.refresh_deadline(conn, token, wheel);
    }

    /// Handle the timer entries that have come due: drop stale ones,
    /// re-schedule connections whose deadline moved, time out the rest.
    #[cfg(not(all(target_os = "linux", feature = "io-uring")))]
    fn expire_timers(
        &self,
        slab: &mut ConnectionSlab,
        epoll: &Epoll,
        wheel: &mut TimerWheel,
        due: &mut Vec<(u64, u32)>,
        is_shutting_down: bool,
    ) {
        let now = self.now_tick();
        wheel.expire(now, due);
        for (token, tick) in due.drain(..) {
            // Entry of a connection that has been closed (its slot may
            // already belong to a newer connection, which has its own entry).
            let Some(idx) = slab.resolve(token) else {
                continue;
            };
            let Some(conn) = slab.get_mut(idx) else {
                continue;
            };
            if conn.timer_tick != tick {
                continue; // superseded by an entry for an earlier deadline
            }
            if !tick_before(conn.deadline, now) {
                // Still within its (since extended) deadline.
                conn.timer_tick = wheel.schedule(token, conn.deadline);
                continue;
            }
            self.on_timeout(slab, epoll, wheel, idx, token, is_shutting_down);
        }
    }

    /// A connection's deadline has passed.  If part of a request has arrived
    /// (its head is late, or its body stalled) and nothing is being sent,
    /// answer `408` and close gracefully; otherwise — an idle keep-alive
    /// connection, a client not reading its response, an expired lingering
    /// close — just close.
    #[cfg(not(all(target_os = "linux", feature = "io-uring")))]
    #[cold]
    fn on_timeout(
        &self,
        slab: &mut ConnectionSlab,
        epoll: &Epoll,
        wheel: &mut TimerWheel,
        idx: usize,
        token: u64,
        is_shutting_down: bool,
    ) {
        let Some(conn) = slab.get_mut(idx) else {
            return;
        };
        if conn.state == ConnState::Reading && conn.read_len != 0 && !conn.has_pending_output() {
            reject(conn, RESPONSE_408_CLOSE);
            let state = self.drive_conn(conn, false, true, is_shutting_down);
            self.after_drive(slab, epoll, wheel, idx, token, state);
        } else {
            self.close_conn(slab, epoll, idx);
        }
    }

    /// Shutdown has begun: stop accepting (closing the listener makes the
    /// kernel refuse new connections instead of queueing them in a backlog
    /// nobody serves) and close every connection with nothing in flight.
    #[cfg(not(all(target_os = "linux", feature = "io-uring")))]
    #[cold]
    fn begin_drain(&mut self, slab: &mut ConnectionSlab, epoll: &Epoll) {
        if self.listen_fd >= 0 {
            epoll.delete(self.listen_fd).ok();
        }
        self.close_listener();
        for idx in 0..slab.high_water() {
            if slab.get(idx).is_some_and(is_idle) {
                self.close_conn(slab, epoll, idx);
            }
        }
    }

    /// Drive one connection as far as it can go without blocking, after a
    /// readiness event. Returns `Reading` (wait for input), `Writing` (output
    /// parked — wait for writability), `Lingering` (lingering close in
    /// progress) or `Closing`.
    ///
    /// Order of work: (1) flush output left over from earlier responses;
    /// (2) process buffered requests; (3) read more input. Step 2 never runs
    /// while any part of an earlier response — buffered bytes, a zero-copy
    /// body or a sendfile body — is still unsent, so pipelined responses can
    /// never interleave.
    #[cfg(not(all(target_os = "linux", feature = "io-uring")))]
    fn drive_conn(
        &self,
        conn: &mut Conn,
        is_read: bool,
        is_write: bool,
        is_shutting_down: bool,
    ) -> ConnState {
        if conn.state == ConnState::Lingering {
            return self.linger_drain(conn, is_shutting_down);
        }
        if is_read {
            // Edge-triggered: remember that the socket may hold unread bytes
            // until a read returns short / WouldBlock.
            conn.flags |= crate::conn::CONN_READ_MORE;
        }
        // While parked on write interest, a read-only wakeup cannot make the
        // socket writable — skip the futile write syscall.
        let mut can_write = is_write || (conn.flags & crate::conn::CONN_EPOLLOUT) == 0;

        loop {
            // 1. Flush earlier output (including TLS records rustls holds).
            if conn.has_pending_output() || tls_backlog(conn) {
                if !can_write {
                    return ConnState::Writing;
                }
                match self.flush(conn) {
                    Flush::Pending => return ConnState::Writing,
                    Flush::Failed => return ConnState::Closing,
                    Flush::Done => {
                        conn.reset_output();
                        // Draining: a connection with nothing more in flight
                        // is done (a request still arriving is finished).
                        if is_shutting_down && conn.read_len == 0 {
                            return ConnState::Closing;
                        }
                    }
                }
            }
            if (conn.flags & crate::conn::CONN_KEEP_ALIVE) == 0 {
                // Connection: close / 101 / rejected request — everything for
                // this connection has been sent.  If the client may still be
                // sending, close gracefully so it gets to read the response.
                if !is_shutting_down && may_have_unread_input(conn) {
                    return self.begin_linger(conn);
                }
                return ConnState::Closing;
            }

            // 2. Process buffered requests.
            match self.process_requests(conn, is_shutting_down) {
                Batch::Flush => {
                    can_write = true;
                    continue;
                }
                Batch::NeedInput => {}
            }

            // 3. Read more input.
            if (conn.flags & crate::conn::CONN_READ_MORE) == 0 {
                // Phase 1.3: shrink buffers a large request has grown, once it
                // has been consumed, to reclaim heap memory.
                conn.maybe_shrink_bufs();
                return ConnState::Reading;
            }
            // Whatever is buffered now is the start of a single incomplete
            // request: make room for the rest of it (up to max_request_size).
            if !conn.maybe_grow_read_buf(self.read_buf_limit) {
                // Still incomplete with the buffer full at the size limit: the
                // request is larger than max_request_size.
                let reply = too_large_reply(
                    &conn.read_buf[..conn.read_len as usize],
                    self.max_request_size,
                );
                reject(conn, reply);
                can_write = true;
                continue;
            }
            let start = conn.read_len as usize;
            let space = conn.read_buf.len() - start;
            match Self::read_into(conn, start) {
                Ok(0) => {
                    // EOF. Every complete request has been answered; what is
                    // buffered (if anything) is a request that can never be
                    // completed, so don't hold on to it (or its buffer).
                    return ConnState::Closing;
                }
                Ok(n) => {
                    // Short read: the socket has been drained — unless the
                    // peer has shut down its side: then read on until the
                    // EOF itself is seen, since no further event will say so.
                    if n < space && (conn.flags & crate::conn::CONN_PEER_EOF) == 0 {
                        conn.flags &= !crate::conn::CONN_READ_MORE;
                    }
                    conn.read_len += n as u32;
                }
                Err(ChopinError::Io(ref e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    conn.flags &= !crate::conn::CONN_READ_MORE;
                    // TLS records produced while reading (handshake, alerts)
                    // must go out; if the socket is full, wait for
                    // writability rather than leave them in rustls.
                    #[cfg(feature = "tls")]
                    if let Some(ref mut tls) = conn.tls_session
                        && crate::tls::wants_write(tls)
                    {
                        match crate::tls::tls_flush(conn.fd, tls) {
                            Ok(true) => {}
                            Ok(false) => return ConnState::Writing,
                            Err(_) => return ConnState::Closing,
                        }
                    }
                    conn.maybe_shrink_bufs();
                    return ConnState::Reading;
                }
                Err(_) => return ConnState::Closing,
            }
        }
    }

    /// Read from the socket (or TLS session) into `conn.read_buf[start..]`.
    #[cfg(not(all(target_os = "linux", feature = "io-uring")))]
    #[inline]
    fn read_into(conn: &mut Conn, start: usize) -> ChopinResult<usize> {
        let fd = conn.fd;
        #[cfg(feature = "tls")]
        if let Some(ref mut tls) = conn.tls_session {
            // Drive handshake first if not complete
            if !crate::tls::is_handshake_complete(tls) {
                let _ = crate::tls::tls_flush_pending(fd, tls);
            }
            return crate::tls::tls_read(fd, tls, &mut conn.read_buf[start..])
                .map_err(ChopinError::Io);
        }
        syscalls::read_nonblocking(fd, &mut conn.read_buf[start..])
    }

    /// Write queued output until it is all sent (`Done`), the socket would
    /// block (`Pending` — a writable edge is guaranteed to follow), or an
    /// error occurs. Order: buffered bytes (with the zero-copy body in the
    /// same writev on the first attempt), zero-copy body, sendfile body.
    #[cfg(not(all(target_os = "linux", feature = "io-uring")))]
    fn flush(&self, conn: &mut Conn) -> Flush {
        let fd = conn.fd;
        loop {
            let write_total = conn.write_len as usize;
            let ws = conn.write_pos as usize;

            if ws < write_total {
                if ws == 0 && conn.body_ptr != 0 && conn.body_sent == 0 {
                    // Phase 1: headers + body in one writev
                    let header_slice = &conn.write_buf[0..write_total];
                    // SAFETY: body_ptr points to either 'static data
                    // (Body::Static / Body::Raw) or a Box<[u8]> stored in
                    // conn.body_owned, live until body_clear().
                    let body_slice = unsafe {
                        std::slice::from_raw_parts(
                            conn.body_ptr as *const u8,
                            conn.body_total as usize,
                        )
                    };

                    // TLS cannot use kernel writev — flatten through TLS.
                    #[cfg(feature = "tls")]
                    let result = if let Some(ref mut tls) = conn.tls_session {
                        crate::tls::tls_writev(fd, tls, &[header_slice, body_slice])
                            .map_err(ChopinError::Io)
                    } else {
                        syscalls::writev_nonblocking(fd, &[header_slice, body_slice])
                    };
                    #[cfg(not(feature = "tls"))]
                    let result = syscalls::writev_nonblocking(fd, &[header_slice, body_slice]);

                    match result {
                        Ok(0) => return Flush::Pending, // WouldBlock — wait for EPOLLOUT
                        Ok(n) => {
                            self.metrics.add_bytes(n);
                            if n >= write_total {
                                conn.write_pos = write_total as u32;
                                conn.body_sent = (n - write_total) as u32;
                            } else {
                                conn.write_pos = n as u32;
                            }
                        }
                        Err(_) => return Flush::Failed,
                    }
                } else {
                    // Phase 1a: remaining buffered bytes
                    #[cfg(feature = "tls")]
                    let result = if let Some(ref mut tls) = conn.tls_session {
                        crate::tls::tls_write(fd, tls, &conn.write_buf[ws..write_total])
                            .map_err(ChopinError::Io)
                    } else {
                        syscalls::write_nonblocking(fd, &conn.write_buf[ws..write_total])
                    };
                    #[cfg(not(feature = "tls"))]
                    let result = syscalls::write_nonblocking(fd, &conn.write_buf[ws..write_total]);

                    match result {
                        Ok(0) => return Flush::Pending,
                        Ok(n) => {
                            self.metrics.add_bytes(n);
                            conn.write_pos += n as u32;
                        }
                        Err(_) => return Flush::Failed,
                    }
                }
            } else if conn.body_ptr != 0 && conn.body_sent < conn.body_total {
                // Phase 1b: remaining zero-copy body bytes
                let body_slice = unsafe {
                    std::slice::from_raw_parts(
                        (conn.body_ptr + conn.body_sent as usize) as *const u8,
                        (conn.body_total - conn.body_sent) as usize,
                    )
                };

                #[cfg(feature = "tls")]
                let result = if let Some(ref mut tls) = conn.tls_session {
                    crate::tls::tls_write(fd, tls, body_slice).map_err(ChopinError::Io)
                } else {
                    syscalls::write_nonblocking(fd, body_slice)
                };
                #[cfg(not(feature = "tls"))]
                let result = syscalls::write_nonblocking(fd, body_slice);

                match result {
                    Ok(0) => return Flush::Pending,
                    Ok(n) => {
                        self.metrics.add_bytes(n);
                        conn.body_sent += n as u32;
                    }
                    Err(_) => return Flush::Failed,
                }
            } else if conn.sendfile_remaining > 0 {
                // Phase 2: zero-copy sendfile
                // TLS cannot use kernel sendfile — read+write fallback.
                #[cfg(feature = "tls")]
                let result = if let Some(ref mut tls) = conn.tls_session {
                    crate::tls::tls_sendfile(
                        fd,
                        tls,
                        conn.sendfile_fd,
                        &mut conn.sendfile_offset,
                        conn.sendfile_remaining,
                    )
                    .map_err(ChopinError::Io)
                } else {
                    syscalls::sendfile_nonblocking(
                        fd,
                        conn.sendfile_fd,
                        &mut conn.sendfile_offset,
                        conn.sendfile_remaining,
                    )
                    .map(|n| n as u64)
                };
                #[cfg(not(feature = "tls"))]
                let result = syscalls::sendfile_nonblocking(
                    fd,
                    conn.sendfile_fd,
                    &mut conn.sendfile_offset,
                    conn.sendfile_remaining,
                )
                .map(|n| n as u64);

                match result {
                    Ok(0) => return Flush::Pending,
                    Ok(n) => {
                        self.metrics.add_bytes(n as usize);
                        conn.sendfile_remaining = conn.sendfile_remaining.saturating_sub(n);
                    }
                    Err(_) => return Flush::Failed,
                }
            } else {
                // Everything has been handed to rustls; it is only sent once
                // rustls has written all of its ciphertext to the socket.
                #[cfg(feature = "tls")]
                if let Some(ref mut tls) = conn.tls_session
                    && crate::tls::wants_write(tls)
                {
                    return match crate::tls::tls_flush(fd, tls) {
                        Ok(true) => Flush::Done,
                        Ok(false) => Flush::Pending,
                        Err(_) => Flush::Failed,
                    };
                }
                return Flush::Done;
            }
        }
    }

    /// Start a lingering close once the final response has been flushed:
    /// shut down our sending side (the client sees the response, then EOF)
    /// and keep reading and discarding input until the client closes too, or
    /// the linger budget / deadline runs out.  Closing right away while the
    /// client is still sending (e.g. the rest of a rejected upload) would
    /// make the kernel answer with an RST, which can discard the response
    /// from the client's receive buffer before it has been read.
    #[cfg(not(all(target_os = "linux", feature = "io-uring")))]
    #[cold]
    fn begin_linger(&self, conn: &mut Conn) -> ConnState {
        #[cfg(feature = "tls")]
        if let Some(ref mut tls) = conn.tls_session {
            tls.conn.send_close_notify();
            let _ = crate::tls::tls_flush_pending(conn.fd, tls);
        }
        unsafe {
            libc::shutdown(conn.fd, libc::SHUT_WR);
        }
        conn.flags &= !crate::conn::CONN_LINGER;
        conn.read_len = 0;
        conn.parse.reset();
        conn.maybe_shrink_bufs();
        conn.linger_budget = LINGER_MAX_BYTES;
        conn.deadline = self
            .now_tick()
            .wrapping_add(ticks(Duration::from_millis(LINGER_TIMEOUT_MS)));
        // Edge-triggered: whatever is already queued must be drained now.
        conn.state = ConnState::Lingering;
        self.linger_drain(conn, false)
    }

    /// Lingering close: read and discard input until it would block
    /// (`Lingering`), or close (`Closing`) on EOF, error, an exhausted budget
    /// or a passed deadline.  Raw socket reads also for TLS: the ciphertext
    /// is discarded unread.
    #[cfg(not(all(target_os = "linux", feature = "io-uring")))]
    #[cold]
    fn linger_drain(&self, conn: &mut Conn, is_shutting_down: bool) -> ConnState {
        if is_shutting_down || tick_before(conn.deadline, self.now_tick()) {
            return ConnState::Closing;
        }
        loop {
            match syscalls::read_nonblocking(conn.fd, &mut conn.read_buf) {
                Ok(0) => return ConnState::Closing, // the client is done too
                Ok(n) => match conn.linger_budget.checked_sub(n as u32) {
                    Some(left) if left > 0 => conn.linger_budget = left,
                    _ => return ConnState::Closing,
                },
                Err(ChopinError::Io(ref e)) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    return ConnState::Lingering;
                }
                Err(_) => return ConnState::Closing,
            }
        }
    }

    /// Close a connection and return its slot to the slab (idempotent).
    #[cfg(not(all(target_os = "linux", feature = "io-uring")))]
    fn close_conn(&self, slab: &mut ConnectionSlab, epoll: &Epoll, idx: usize) {
        let Some(conn) = slab.get_mut(idx) else {
            return; // already free
        };
        let fd = conn.fd;
        conn.state = ConnState::Closing;
        conn.reset_output();
        conn.tls_clear();
        conn.flags = 0;
        conn.read_len = 0;
        conn.parse.reset();
        // The slot is reused as is: don't let it keep a grown buffer.
        conn.maybe_shrink_bufs();
        epoll.delete(fd).ok();
        unsafe {
            libc::close(fd);
        }
        slab.free(idx);
        self.metrics.dec_conn();
    }

    // ── io_uring path ────────────────────────────────────────────────────────
    // All methods below are compiled only on Linux with the `io-uring` feature.
    // They implement a completion-based event loop that replaces the epoll
    // readiness loop above, with the same request processing and the same
    // connection life cycle (timeouts with `408`, lingering close, graceful
    // drain).
    //
    // Per connection, at most one read or write is in flight (`pending_op`),
    // plus — once the socket has been found full — a multishot POLLOUT poll
    // (`CONN_EPOLLOUT`) that says when parked output can go on.  Completions
    // carry the slot generation.  A closed connection keeps its slot (state
    // `Closing`) until the kernel has completed every operation on it — they
    // reference the slot's buffers — and only then is the slot freed.

    /// Submit a multi-shot accept SQE on the listen fd.
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    #[inline]
    fn submit_accept(&self, ring: &mut UringRing) {
        if let Some(sqe) = ring.get_sqe() {
            let ud = encode_user_data(ACCEPT_CONN_IDX as usize, 0, OP_TYPE_ACCEPT);
            prep_accept_multishot(sqe, self.listen_fd, ud);
        }
    }

    /// Submit a read into the free part of the read buffer (the caller has
    /// made room).
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    #[inline]
    fn submit_read(&self, ring: &mut UringRing, c: &mut Conn, idx: usize) {
        let start = c.read_len as usize;
        if c.pending_op != 0 || start >= c.read_buf.len() {
            return;
        }
        let buf_ptr = c.read_buf[start..].as_mut_ptr();
        let buf_len = (c.read_buf.len() - start).min(u32::MAX as usize) as u32;
        let ud = encode_user_data(idx, c.generation, OP_TYPE_READ);
        // (Without an SQE — the ring could not even be flushed — the
        // connection's timer closes it.)
        if let Some(sqe) = ring.get_sqe() {
            prep_read(sqe, c.fd, buf_ptr, buf_len, ud);
            c.pending_op = OP_TYPE_READ;
        }
    }

    /// Send queued output, in order: buffered bytes (with the zero-copy body
    /// in the same writev on the first attempt), zero-copy body, sendfile
    /// body.  Only called with no operation in flight.
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    fn start_output(&self, ring: &mut UringRing, c: &mut Conn, idx: usize) -> UringOut {
        loop {
            let ws = c.write_pos as usize;
            let wt = c.write_len as usize;
            if ws < wt {
                let Some(sqe) = ring.get_sqe() else {
                    return UringOut::Failed;
                };
                if ws == 0 && c.body_ptr != 0 && c.body_sent == 0 {
                    // The iovecs must outlive this call (the kernel reads
                    // them when the SQE is submitted), so they live in the slot.
                    c.uring_iov = [
                        libc::iovec {
                            iov_base: c.write_buf.as_ptr() as *mut libc::c_void,
                            iov_len: wt,
                        },
                        libc::iovec {
                            iov_base: c.body_ptr as *mut libc::c_void,
                            iov_len: c.body_total as usize,
                        },
                    ];
                    let ud = encode_user_data(idx, c.generation, OP_TYPE_WRITEV);
                    prep_writev(sqe, c.fd, c.uring_iov.as_ptr(), 2, ud);
                    c.pending_op = OP_TYPE_WRITEV;
                } else {
                    let ud = encode_user_data(idx, c.generation, OP_TYPE_WRITE);
                    let buf = &c.write_buf[ws..wt];
                    prep_write(sqe, c.fd, buf.as_ptr(), buf.len() as u32, ud);
                    c.pending_op = OP_TYPE_WRITE;
                }
                return UringOut::InFlight;
            } else if c.body_ptr != 0 && c.body_sent < c.body_total {
                let Some(sqe) = ring.get_sqe() else {
                    return UringOut::Failed;
                };
                let remaining = c.body_total - c.body_sent;
                let body_ptr = (c.body_ptr + c.body_sent as usize) as *const u8;
                let ud = encode_user_data(idx, c.generation, OP_TYPE_WRITE);
                prep_write(sqe, c.fd, body_ptr, remaining, ud);
                c.pending_op = OP_TYPE_WRITE;
                return UringOut::InFlight;
            } else if c.sendfile_remaining > 0 {
                // io_uring has no sendfile, and splice needs a pipe on one
                // side: sendfile(2) on the non-blocking socket, parked on
                // POLLOUT when it is full — as on the epoll path.  A file
                // shorter than promised is an error (`UnexpectedEof`): the
                // response can never be completed.
                match syscalls::sendfile_nonblocking(
                    c.fd,
                    c.sendfile_fd,
                    &mut c.sendfile_offset,
                    c.sendfile_remaining,
                ) {
                    Ok(0) => return UringOut::Parked,
                    Ok(n) => {
                        self.metrics.add_bytes(n);
                        c.sendfile_remaining = c.sendfile_remaining.saturating_sub(n as u64);
                    }
                    Err(_) => return UringOut::Failed,
                }
            } else {
                return UringOut::Done;
            }
        }
    }

    /// The socket is full: wait for the POLLOUT poll.  It is armed the first
    /// time and then left armed: it only fires on wakeups (room after the
    /// socket was found full, a state change), which are ignored while no
    /// output is parked.
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    fn park_output(&self, ring: &mut UringRing, c: &mut Conn, idx: usize) {
        c.state = ConnState::Writing;
        if (c.flags & conn::CONN_EPOLLOUT) == 0
            && let Some(sqe) = ring.get_sqe()
        {
            let ud = encode_user_data(idx, c.generation, OP_TYPE_POLL);
            prep_poll_multishot(sqe, c.fd, libc::POLLOUT as u32, ud);
            c.flags |= conn::CONN_EPOLLOUT;
        }
    }

    /// Submit a close SQE for the given fd.
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    #[inline]
    fn submit_close(&self, ring: &mut UringRing, fd: i32) {
        let ud = encode_user_data(0, 0, OP_TYPE_CLOSE);
        if let Some(sqe) = ring.get_sqe() {
            prep_close(sqe, fd, ud);
            self.closes_in_flight.set(self.closes_in_flight.get() + 1);
        } else {
            unsafe {
                libc::close(fd);
            }
        }
    }

    /// Close a connection (idempotent): its fd is closed now, its slot is
    /// freed once no operation on it is in flight any more (see
    /// `release_if_done`).
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    fn close_connection(&self, ring: &mut UringRing, slab: &mut ConnectionSlab, idx: usize) {
        let Some(c) = slab.get_mut(idx) else {
            return; // already free
        };
        if c.state == ConnState::Closing {
            return; // already closed, waiting for its operations
        }
        let fd = c.fd;
        if c.pending_op != 0 {
            // A read or write is in flight.  Shut the socket down so it
            // completes promptly (an async close alone would not complete it).
            unsafe {
                libc::shutdown(fd, libc::SHUT_RDWR);
            }
        }
        if (c.flags & conn::CONN_EPOLLOUT) != 0
            && let Some(sqe) = ring.get_sqe()
        {
            let target = encode_user_data(idx, c.generation, OP_TYPE_POLL);
            prep_cancel(
                sqe,
                target,
                encode_user_data(idx, c.generation, OP_TYPE_CANCEL),
            );
        }
        // In-flight operations hold their own reference to the socket.
        self.submit_close(ring, fd);
        c.fd = -1;
        c.state = ConnState::Closing;
        c.flags &= conn::CONN_EPOLLOUT; // (still armed until its last CQE)
        c.read_len = 0;
        c.parse.reset();
        self.metrics.dec_conn();
        self.release_if_done(slab, idx);
    }

    /// Free the slot of a closed connection once the kernel has completed
    /// every operation on it (they may reference its buffers, including a
    /// zero-copy body).
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    fn release_if_done(&self, slab: &mut ConnectionSlab, idx: usize) {
        let Some(c) = slab.get_mut(idx) else {
            return;
        };
        if c.state != ConnState::Closing
            || c.pending_op != 0
            || (c.flags & conn::CONN_EPOLLOUT) != 0
        {
            return;
        }
        c.reset_output();
        c.flags = 0;
        // The slot is reused as is: don't let it keep a grown buffer.
        c.maybe_shrink_bufs();
        slab.free(idx);
    }

    /// Dispatch a completed CQE to the appropriate handler.
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    fn process_cqe(
        &self,
        ring: &mut UringRing,
        slab: &mut ConnectionSlab,
        wheel: &mut TimerWheel,
        cqe: io_uring_cqe,
        is_shutting_down: bool,
    ) -> ChopinResult<()> {
        let (idx, generation, op_type) = decode_user_data(cqe.user_data);
        match op_type {
            OP_TYPE_ACCEPT => {
                self.handle_accept(ring, slab, wheel, cqe, is_shutting_down)?;
            }
            OP_TYPE_READ | OP_TYPE_WRITE | OP_TYPE_WRITEV | OP_TYPE_POLL => {
                // A slot is freed only after its last completion, so a
                // completion never finds its slot free or reused.
                let token = ConnectionSlab::make_token(idx, generation);
                if slab.resolve(token).is_none() {
                    return Ok(());
                }
                let Some(c) = slab.get_mut(idx) else {
                    return Ok(());
                };
                if c.state == ConnState::Closing {
                    if op_type != OP_TYPE_POLL {
                        c.pending_op = 0;
                    } else if (cqe.flags & IORING_CQE_F_MORE) == 0 {
                        c.flags &= !conn::CONN_EPOLLOUT;
                    }
                    self.release_if_done(slab, idx);
                    return Ok(());
                }
                match op_type {
                    OP_TYPE_READ => self.handle_read(ring, slab, idx, cqe.res, is_shutting_down),
                    OP_TYPE_POLL => self.handle_poll(ring, slab, idx, cqe.flags, is_shutting_down),
                    _ => self.handle_write(ring, slab, idx, op_type, cqe.res, is_shutting_down),
                }
                // Activity: move the deadline of the (still open) connection.
                if let Some(c) = slab.get_mut(idx)
                    && c.generation == generation
                    && c.state != ConnState::Closing
                {
                    self.refresh_deadline(c, token, wheel);
                }
            }
            OP_TYPE_CLOSE => {
                self.closes_in_flight
                    .set(self.closes_in_flight.get().saturating_sub(1));
            }
            // Cancel and timeout completions need no handling.
            _ => {}
        }
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    fn handle_accept(
        &self,
        ring: &mut UringRing,
        slab: &mut ConnectionSlab,
        wheel: &mut TimerWheel,
        cqe: io_uring_cqe,
        is_shutting_down: bool,
    ) -> ChopinResult<()> {
        let more = (cqe.flags & IORING_CQE_F_MORE) != 0;
        if cqe.res < 0 {
            if !more && !is_shutting_down && self.listen_fd >= 0 {
                match syscalls::classify_accept_error(-cqe.res) {
                    // Out of descriptors: re-arm a little later instead of
                    // spinning on accepts that fail immediately.
                    syscalls::AcceptError::Exhausted => self.accept_retry.set(Some(
                        self.now_tick()
                            .wrapping_add(ticks(Duration::from_millis(ACCEPT_RETRY_MS))),
                    )),
                    _ => self.submit_accept(ring),
                }
            }
            return Ok(());
        }
        let client_fd = cqe.res;
        if is_shutting_down {
            // Accepted while the listener was being shut down.
            unsafe {
                libc::close(client_fd);
            }
            return Ok(());
        }
        // The socket is already non-blocking and close-on-exec (accept flags
        // of the SQE).
        unsafe {
            let one: libc::c_int = 1;
            libc::setsockopt(
                client_fd,
                libc::IPPROTO_TCP,
                libc::TCP_NODELAY,
                &one as *const _ as *const libc::c_void,
                std::mem::size_of_val(&one) as libc::socklen_t,
            );
            libc::setsockopt(
                client_fd,
                libc::IPPROTO_TCP,
                libc::TCP_QUICKACK,
                &one as *const _ as *const libc::c_void,
                std::mem::size_of_val(&one) as libc::socklen_t,
            );
        }
        if let Ok(idx) = slab.allocate(client_fd) {
            let token = slab.token(idx);
            if let Some(c) = slab.get_mut(idx) {
                c.state = ConnState::Reading;
                c.flags = conn::CONN_KEEP_ALIVE;
                c.requests_served = 0;
                c.parse.reset();
                c.peer_addr = crate::syscalls::get_peer_addr(client_fd);
                c.pending_op = 0;
                self.metrics.inc_conn();
                // The slot may hold a stale `timer_tick`: always add an entry.
                c.deadline = self.now_tick().wrapping_add(self.idle_timeout_ticks);
                c.timer_tick = wheel.schedule(token, c.deadline);
                self.submit_read(ring, c, idx);
            }
        } else {
            self.submit_close(ring, client_fd);
        }
        if !more {
            self.submit_accept(ring);
        }
        Ok(())
    }

    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    fn handle_read(
        &self,
        ring: &mut UringRing,
        slab: &mut ConnectionSlab,
        idx: usize,
        res: i32,
        is_shutting_down: bool,
    ) {
        let Some(c) = slab.get_mut(idx) else {
            return;
        };
        c.pending_op = 0;
        if c.state == ConnState::Lingering {
            return self.uring_linger_read(ring, slab, idx, res, is_shutting_down);
        }
        if (c.flags & conn::CONN_TIMED_OUT) != 0 {
            // The read was cancelled because the request timed out (whatever
            // it returned no longer matters): answer 408, close gracefully.
            c.flags &= !conn::CONN_TIMED_OUT;
            reject(c, RESPONSE_408_CLOSE);
            return self.drive_uring(ring, slab, idx, is_shutting_down);
        }
        if res > 0 {
            c.read_len += res as u32;
            return self.drive_uring(ring, slab, idx, is_shutting_down);
        }
        if res == -libc::EAGAIN || res == -libc::EINTR {
            // Woken up without data after all: read again.
            return self.submit_read(ring, c, idx);
        }
        // EOF (or an error).  Every complete request has been answered
        // before this read was submitted; what is buffered (if anything) is
        // a request that can never be completed.
        self.close_connection(ring, slab, idx);
    }

    /// Start a lingering close (see `begin_linger` on the epoll path): shut
    /// down the write side and discard input until EOF, the byte budget or
    /// the deadline.  Only called with no operation in flight.
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    #[cold]
    fn uring_begin_linger(&self, ring: &mut UringRing, c: &mut Conn, idx: usize) {
        unsafe {
            libc::shutdown(c.fd, libc::SHUT_WR);
        }
        c.flags &= !conn::CONN_LINGER;
        c.state = ConnState::Lingering;
        c.read_len = 0;
        c.parse.reset();
        c.maybe_shrink_bufs();
        c.linger_budget = LINGER_MAX_BYTES;
        c.deadline = self
            .now_tick()
            .wrapping_add(ticks(Duration::from_millis(LINGER_TIMEOUT_MS)));
        self.submit_read(ring, c, idx);
    }

    /// A read completed during a lingering close: discard it and read again,
    /// or close on EOF / error / exhausted budget / passed deadline /
    /// shutdown.  (A client that goes silent is closed by its timer.)
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    #[cold]
    fn uring_linger_read(
        &self,
        ring: &mut UringRing,
        slab: &mut ConnectionSlab,
        idx: usize,
        res: i32,
        is_shutting_down: bool,
    ) {
        let Some(c) = slab.get_mut(idx) else {
            return;
        };
        let left = if res > 0 {
            c.linger_budget.saturating_sub(res as u32)
        } else if res == -libc::EAGAIN || res == -libc::EINTR {
            c.linger_budget // woken up without data: read again
        } else {
            0
        };
        if is_shutting_down || left == 0 || tick_before(c.deadline, self.now_tick()) {
            self.close_connection(ring, slab, idx);
            return;
        }
        c.linger_budget = left;
        c.read_len = 0;
        self.submit_read(ring, c, idx);
    }

    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    fn handle_write(
        &self,
        ring: &mut UringRing,
        slab: &mut ConnectionSlab,
        idx: usize,
        op_type: u8,
        res: i32,
        is_shutting_down: bool,
    ) {
        let Some(c) = slab.get_mut(idx) else {
            return;
        };
        c.pending_op = 0;
        if res == -libc::EAGAIN || res == -libc::EINTR {
            // io_uring normally waits for room itself, but a write can still
            // come back with -EAGAIN: once the peer has shut down its sending
            // side, io_uring's internal poll always finds the socket ready
            // (POLLRDHUP), and the write is handed back when retrying it
            // fails.  Wait for the POLLOUT poll then, unless there is room
            // by now (the wakeup may have come before the poll was armed).
            if res == -libc::EAGAIN && !syscalls::uring::is_writable(c.fd) {
                self.park_output(ring, c, idx);
                return;
            }
            return self.drive_uring(ring, slab, idx, is_shutting_down);
        }
        if res <= 0 {
            // Error (or no progress at all): the connection is unusable.
            self.close_connection(ring, slab, idx);
            return;
        }
        let n = res as usize;
        self.metrics.add_bytes(n);
        let wt = c.write_len as usize;
        let ws = c.write_pos as usize;
        if op_type == OP_TYPE_WRITEV {
            // Submitted at write_pos == 0 with [write_buf[..wt], body].
            if n >= wt {
                c.write_pos = wt as u32;
                c.body_sent = (n - wt) as u32;
            } else {
                c.write_pos = n as u32;
            }
        } else if ws < wt {
            c.write_pos += n as u32;
        } else if c.body_ptr != 0 && c.body_sent < c.body_total {
            c.body_sent += n as u32;
        }
        self.drive_uring(ring, slab, idx, is_shutting_down)
    }

    /// A completion of the connection's POLLOUT poll: parked output may go
    /// on.  (Wakeups while nothing is parked are ignored.)
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    fn handle_poll(
        &self,
        ring: &mut UringRing,
        slab: &mut ConnectionSlab,
        idx: usize,
        cqe_flags: u32,
        is_shutting_down: bool,
    ) {
        let Some(c) = slab.get_mut(idx) else {
            return;
        };
        if (cqe_flags & IORING_CQE_F_MORE) == 0 {
            c.flags &= !conn::CONN_EPOLLOUT; // the poll has ended
        }
        if c.state == ConnState::Writing && c.pending_op == 0 {
            self.drive_uring(ring, slab, idx, is_shutting_down);
        }
    }

    /// Drive one connection as far as it can go without waiting — the
    /// io_uring counterpart of `drive_conn`.  Only called with no read or
    /// write in flight.  Order of work: (1) send output left over from
    /// earlier responses; (2) process buffered requests; (3) submit a read.
    /// Step 2 never runs while any part of an earlier response is unsent,
    /// so pipelined responses never interleave.
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    fn drive_uring(
        &self,
        ring: &mut UringRing,
        slab: &mut ConnectionSlab,
        idx: usize,
        is_shutting_down: bool,
    ) {
        loop {
            let Some(c) = slab.get_mut(idx) else {
                return;
            };
            debug_assert_eq!(c.pending_op, 0, "drive_uring with an op in flight");
            // 1. Earlier output.
            if c.has_pending_output() {
                match self.start_output(ring, c, idx) {
                    UringOut::InFlight => {
                        c.state = ConnState::Writing;
                        return;
                    }
                    UringOut::Parked => {
                        self.park_output(ring, c, idx);
                        return;
                    }
                    UringOut::Failed => {
                        self.close_connection(ring, slab, idx);
                        return;
                    }
                    UringOut::Done => {
                        c.reset_output();
                        // Draining: a connection with nothing more in flight
                        // is done (a request still arriving is finished).
                        if is_shutting_down && c.read_len == 0 {
                            self.close_connection(ring, slab, idx);
                            return;
                        }
                    }
                }
            }
            if (c.flags & conn::CONN_KEEP_ALIVE) == 0 {
                // Connection: close / 101 / rejected request — everything for
                // this connection has been sent.  If the client may still be
                // sending, close gracefully so it gets to read the response.
                // (Input that arrived while the response was being written
                // has not been seen: ask the socket.)
                if !is_shutting_down
                    && (may_have_unread_input(c) || syscalls::uring::has_unread_input(c.fd))
                {
                    self.uring_begin_linger(ring, c, idx);
                } else {
                    self.close_connection(ring, slab, idx);
                }
                return;
            }

            // 2. Buffered requests.
            match self.process_requests(c, is_shutting_down) {
                Batch::Flush => continue,
                Batch::NeedInput => {}
            }

            // 3. More input.  Whatever is buffered now is the start of a
            // single incomplete request: make room for the rest of it (up to
            // max_request_size).
            if !c.maybe_grow_read_buf(self.read_buf_limit) {
                // Full at the size limit and still incomplete: the request is
                // larger than max_request_size.
                let reply =
                    too_large_reply(&c.read_buf[..c.read_len as usize], self.max_request_size);
                reject(c, reply);
                continue;
            }
            c.state = ConnState::Reading;
            // Phase 1.3: shrink buffers a large request has grown, once it
            // has been consumed.
            c.maybe_shrink_bufs();
            self.submit_read(ring, c, idx);
            return;
        }
    }

    /// Arm the tick timeout unless it is armed: completions alone would
    /// never wake an idle ring to enforce deadlines or notice a shutdown.
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    #[inline]
    fn arm_tick(ring: &mut UringRing, tick: &KernelTimespec, armed: &mut bool) {
        if !*armed && let Some(sqe) = ring.get_sqe() {
            let ud = encode_user_data(ACCEPT_CONN_IDX as usize, 0, OP_TYPE_TIMEOUT);
            prep_timeout(sqe, tick, ud);
            *armed = true;
        }
    }

    /// Handle every completion that is ready.
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    fn reap(
        &self,
        ring: &mut UringRing,
        slab: &mut ConnectionSlab,
        wheel: &mut TimerWheel,
        tick_armed: &mut bool,
        is_shutting_down: bool,
    ) -> ChopinResult<()> {
        let mut cqe_count = 0u32;
        while let Some(cqe) = ring.peek_cqe() {
            ring.advance_cq(1);
            if decode_user_data(cqe.user_data).2 == OP_TYPE_TIMEOUT {
                *tick_armed = false;
                continue;
            }
            cqe_count += 1;
            self.process_cqe(ring, slab, wheel, cqe, is_shutting_down)?;
            if cqe_count >= 64 {
                ring.submit()?;
                cqe_count = 0;
            }
        }
        if cqe_count > 0 {
            ring.submit()?;
        }
        Ok(())
    }

    /// Main io_uring event loop (Linux, feature = "io-uring").
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    #[allow(clippy::collapsible_if)]
    fn run_uring(&mut self, shutdown: Arc<AtomicBool>) -> ChopinResult<()> {
        let mut setup_flags = IORING_SETUP_SINGLE_ISSUER;
        // A.3: Opt-in to SQPOLL mode via env var (kernel thread polls SQ, zero-syscall submission)
        if std::env::var("CHOPIN_SQPOLL").as_deref() == Ok("1") {
            setup_flags |= IORING_SETUP_SQPOLL;
            eprintln!("[chopin] worker-{} enabling SQPOLL mode", self.id);
        } else {
            // Not with SQPOLL: io_uring_setup rejects the IPI-related flags
            // there (EINVAL).
            setup_flags |= IORING_SETUP_COOP_TASKRUN;
        }
        let mut ring = UringRing::new(256, setup_flags)
            .map_err(|e| ChopinError::Other(format!("io_uring_setup failed: {e}")))?;

        let mut slab = ConnectionSlab::new(self.slab_capacity);

        // No buffers are registered with the ring: reads and writes go
        // through ordinary (non-fixed) operations, and a connection's buffers
        // grow and shrink, which would invalidate a registration.

        self.refresh_clock();
        let mut wheel = TimerWheel::new(self.now_tick());
        let mut due: Vec<(u64, u32)> = Vec::new();
        let mut drain_deadline: Option<u32> = None;
        // A relative timeout op wakes the loop at least once per tick.  The
        // kernel reads the timespec when it consumes the SQE (possibly
        // later, with SQPOLL), so it lives as long as the loop and never
        // changes.
        let tick = Box::new(KernelTimespec {
            tv_sec: 0,
            tv_nsec: (TICK_MS * 1_000_000) as i64,
        });
        let mut tick_armed = false;

        if self.listen_fd >= 0 {
            self.submit_accept(&mut ring);
        }
        ring.submit()?;

        loop {
            let is_shutting_down = shutdown.load(Ordering::Acquire);
            if is_shutting_down {
                if drain_deadline.is_none() {
                    self.begin_drain_uring(&mut ring, &mut slab);
                    self.accept_retry.set(None);
                    drain_deadline = Some(self.now_tick().wrapping_add(self.drain_timeout_ticks));
                }
                // D.3: exit once every connection is done, or at the drain
                // deadline even if some remain.
                if slab.is_empty()
                    || drain_deadline.is_some_and(|d| tick_before(d, self.now_tick()))
                {
                    break;
                }
            }

            self.expire_timers_uring(&mut ring, &mut slab, &mut wheel, &mut due, is_shutting_down);
            if let Some(at) = self.accept_retry.get()
                && !tick_before(self.now_tick(), at)
            {
                self.accept_retry.set(None);
                self.submit_accept(&mut ring);
            }
            Self::arm_tick(&mut ring, &tick, &mut tick_armed);

            ring.submit_and_wait(1)?;
            self.refresh_clock();
            self.reap(
                &mut ring,
                &mut slab,
                &mut wheel,
                &mut tick_armed,
                is_shutting_down,
            )?;
        }

        // Close whatever is left (the drain timed out), then give the kernel
        // a moment to complete the operations still in flight — each socket
        // has been shut down, so they complete promptly — before the slots'
        // buffers are freed, and to carry out the queued closes (the clients
        // see their connections closed now, not when the process exits; with
        // SQPOLL a submitted close only runs once the SQ thread gets to it).
        for idx in 0..slab.high_water() {
            self.close_connection(&mut ring, &mut slab, idx);
        }
        self.close_listener();
        let give_up = self.now_tick().wrapping_add(ticks(Duration::from_secs(1)));
        while (!slab.is_empty() || self.closes_in_flight.get() > 0)
            && tick_before(self.now_tick(), give_up)
        {
            Self::arm_tick(&mut ring, &tick, &mut tick_armed);
            ring.submit_and_wait(1)?;
            self.refresh_clock();
            self.reap(&mut ring, &mut slab, &mut wheel, &mut tick_armed, true)?;
        }
        // Tear the ring down (cancelling what is left) before the slab and
        // its buffers are dropped.
        drop(ring);
        drop(slab);
        Ok(())
    }

    /// io_uring: handle the timer entries that have come due (see
    /// `expire_timers`).
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    fn expire_timers_uring(
        &self,
        ring: &mut UringRing,
        slab: &mut ConnectionSlab,
        wheel: &mut TimerWheel,
        due: &mut Vec<(u64, u32)>,
        is_shutting_down: bool,
    ) {
        let now = self.now_tick();
        wheel.expire(now, due);
        for (token, tick) in due.drain(..) {
            let Some(idx) = slab.resolve(token) else {
                continue;
            };
            let Some(c) = slab.get_mut(idx) else {
                continue;
            };
            if c.timer_tick != tick {
                continue; // superseded by an entry for an earlier deadline
            }
            if !tick_before(c.deadline, now) {
                // Still within its (since extended) deadline.
                c.timer_tick = wheel.schedule(token, c.deadline);
                continue;
            }
            self.on_timeout_uring(ring, slab, wheel, idx, token, is_shutting_down);
        }
    }

    /// io_uring: a connection's deadline has passed (see `on_timeout`).  If
    /// part of a request has arrived and nothing is being sent, answer `408`
    /// and close gracefully; otherwise just close.  The read in flight
    /// references the read buffer, so it is cancelled first and its
    /// completion sends the `408`.
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    #[cold]
    fn on_timeout_uring(
        &self,
        ring: &mut UringRing,
        slab: &mut ConnectionSlab,
        wheel: &mut TimerWheel,
        idx: usize,
        token: u64,
        is_shutting_down: bool,
    ) {
        let Some(c) = slab.get_mut(idx) else {
            return;
        };
        if c.state == ConnState::Closing {
            return;
        }
        let partial_request = c.state == ConnState::Reading
            && c.read_len != 0
            && !c.has_pending_output()
            && (c.flags & conn::CONN_TIMED_OUT) == 0;
        if !partial_request {
            self.close_connection(ring, slab, idx);
        } else if c.pending_op == OP_TYPE_READ {
            let Some(sqe) = ring.get_sqe() else {
                self.close_connection(ring, slab, idx);
                return;
            };
            let target = encode_user_data(idx, c.generation, OP_TYPE_READ);
            prep_cancel(
                sqe,
                target,
                encode_user_data(idx, c.generation, OP_TYPE_CANCEL),
            );
            c.flags |= conn::CONN_TIMED_OUT;
            // Should the read not complete after all, close at the next
            // deadline.
            c.deadline = self.now_tick().wrapping_add(self.idle_timeout_ticks);
            arm_timer(c, token, wheel);
        } else {
            reject(c, RESPONSE_408_CLOSE);
            self.drive_uring(ring, slab, idx, is_shutting_down);
        }
    }

    /// io_uring: shutdown has begun — stop the accept (see `close_listener`)
    /// and close every connection with nothing in flight.
    #[cfg(all(target_os = "linux", feature = "io-uring"))]
    #[cold]
    fn begin_drain_uring(&mut self, ring: &mut UringRing, slab: &mut ConnectionSlab) {
        self.close_listener();
        for idx in 0..slab.high_water() {
            if slab.get(idx).is_some_and(is_idle) {
                self.close_connection(ring, slab, idx);
            }
        }
    }
}

/// Read buffer cap for a given `max_request_size`: a request has to fit in
/// the buffer in one piece, so the buffer may grow to the request size limit.
fn read_buf_limit(max_request_size: usize) -> usize {
    max_request_size.clamp(conn::DEFAULT_READ_BUF_SIZE, conn::MAX_READ_BUF_SIZE)
}

/// Make sure the timer wheel will look at `conn` no later than its
/// `deadline`: add an entry if its live entry is already consumed (it is
/// being timed out right now) or comes due later than the deadline.  A live
/// entry that comes due earlier is left alone — it re-schedules itself.
#[inline(always)]
fn arm_timer(conn: &mut Conn, token: u64, wheel: &mut TimerWheel) {
    let at = wheel.slot_tick(conn.deadline);
    if tick_before(conn.timer_tick, wheel.current()) || tick_before(at, conn.timer_tick) {
        conn.timer_tick = wheel.schedule(token, conn.deadline);
    }
}

/// A connection with nothing in flight — waiting for its next request, or
/// in a lingering close — which a shutdown closes right away.
#[inline]
fn is_idle(conn: &Conn) -> bool {
    conn.state == ConnState::Lingering
        || (conn.state == ConnState::Reading && conn.read_len == 0 && !conn.has_pending_output())
}

/// `true` while rustls holds ciphertext that has not been written to the
/// socket yet — output that is still pending even when the connection's own
/// buffers are empty.
#[inline(always)]
#[cfg_attr(all(target_os = "linux", feature = "io-uring"), allow(dead_code))]
fn tls_backlog(conn: &Conn) -> bool {
    #[cfg(feature = "tls")]
    if let Some(ref tls) = conn.tls_session {
        return crate::tls::wants_write(tls);
    }
    let _ = conn;
    false
}

/// Whether the response to `req` may leave the connection open, judging by
/// the request alone: HTTP/1.1 unless `Connection: close`; HTTP/1.0 only
/// with `Connection: keep-alive` (RFC 9112 §9.3).
#[inline(always)]
fn wants_keep_alive(req: &crate::http::Request, http10: bool) -> bool {
    let mut keep = !http10;
    for &(k, v) in &req.headers[..req.header_count as usize] {
        if k.len() == 10 && k.as_bytes()[0] | 0x20 == b'c' && k.eq_ignore_ascii_case("Connection") {
            for token in v.split(',') {
                let token = token.trim();
                if token.eq_ignore_ascii_case("close") {
                    return false;
                }
                if token.eq_ignore_ascii_case("keep-alive") {
                    keep = true;
                }
            }
        }
    }
    keep
}

/// Whether a connection that is about to close may still receive input the
/// server has not read — in which case closing outright could make the
/// kernel send an RST that destroys the final response (see
/// `begin_linger`).  True after a rejected request, and when unprocessed
/// input is buffered or may be waiting in the socket.
#[inline]
fn may_have_unread_input(conn: &Conn) -> bool {
    conn.read_len != 0 || (conn.flags & (conn::CONN_LINGER | conn::CONN_READ_MORE)) != 0
}

/// Queue a final error response (after any responses already queued) and
/// close the connection — with a lingering close — once it has been flushed.
/// The request is not processed further.
#[cold]
fn reject(conn: &mut Conn, reply: &[u8]) {
    let mut pos = conn.write_len as usize;
    if put(conn, &mut pos, reply) {
        conn.write_len = pos as u32;
    }
    conn.flags = (conn.flags & !conn::CONN_KEEP_ALIVE) | conn::CONN_LINGER;
    conn.parse.reset();
}

/// Response for a request that is too large, given the buffered bytes of
/// the request: `431` when its head is the problem (not complete within the
/// head size limit, longer than `max_request_size`, or more header fields
/// than the parser accepts), `413` otherwise (the body is too large).
#[cold]
fn too_large_reply(buf: &[u8], max_request_size: usize) -> &'static [u8] {
    // Empty lines before the request line are skipped, like the parser does.
    let mut start = 0;
    while buf[start..].starts_with(b"\r\n") {
        start += 2;
    }
    let window = &buf[start..buf.len().min(start + crate::parser::MAX_HEAD_SIZE)];
    match memchr::memmem::find(window, b"\r\n\r\n") {
        // One LF per header field precedes the final CRLFCRLF.
        Some(end)
            if start + end + 4 <= max_request_size
                && memchr::memchr_iter(b'\n', &window[..end]).count()
                    <= crate::http::MAX_HEADERS =>
        {
            RESPONSE_413_CLOSE
        }
        _ => RESPONSE_431_CLOSE,
    }
}

/// Append `s` at `*pos` in the connection's write buffer, growing it
/// (preserving `..*pos`) up to `MAX_WRITE_BUF_SIZE`. Returns `false` — and
/// writes nothing — if that cap would be exceeded.
#[inline(always)]
fn put(conn: &mut Conn, pos: &mut usize, s: &[u8]) -> bool {
    let end = *pos + s.len();
    if end > conn.write_buf.len() && !conn.grow_write_buf(end, *pos) {
        return false;
    }
    // SAFETY: `end <= conn.write_buf.len()` — checked above, or guaranteed by
    // `grow_write_buf` returning true. `s` cannot alias the write buffer
    // (`conn` is borrowed mutably).
    unsafe {
        std::ptr::copy_nonoverlapping(s.as_ptr(), conn.write_buf.as_mut_ptr().add(*pos), s.len());
    }
    *pos = end;
    true
}

/// Serialize a streamed body: with the chunked transfer coding, or — for an
/// HTTP/1.0 client, `chunked == false` — as raw bytes delimited by closing
/// the connection. Returns `false` if it does not fit within
/// `MAX_WRITE_BUF_SIZE`.
fn put_chunks(
    conn: &mut Conn,
    pos: &mut usize,
    iter: &mut dyn Iterator<Item = Vec<u8>>,
    chunked: bool,
) -> bool {
    if !chunked {
        for chunk in iter {
            if !put(conn, pos, &chunk) {
                return false;
            }
        }
        return true;
    }
    for chunk in iter {
        if chunk.is_empty() {
            continue; // a zero-length chunk would terminate the body early
        }
        let mut hex = [0u8; 16];
        let mut i = hex.len();
        let mut n = chunk.len();
        while n > 0 {
            i -= 1;
            let d = (n & 0xF) as u8;
            hex[i] = if d < 10 { b'0' + d } else { b'A' + d - 10 };
            n >>= 4;
        }
        if !(put(conn, pos, &hex[i..])
            && put(conn, pos, b"\r\n")
            && put(conn, pos, &chunk)
            && put(conn, pos, b"\r\n"))
        {
            return false;
        }
    }
    put(conn, pos, b"0\r\n\r\n")
}

#[cfg(all(test, not(all(target_os = "linux", feature = "io-uring"))))]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::os::fd::AsRawFd;
    use std::time::{Duration, Instant};

    fn body_len(ctx: crate::http::Context) -> crate::http::Response {
        crate::http::Response::text(ctx.req.body.len().to_string())
    }

    /// A connection's read buffer grows to hold a 1 MB request and is back at
    /// the default size once the request has been served — driven through
    /// `drive_conn` exactly as the event loop does, over a real socket.
    #[test]
    fn read_buffer_shrinks_back_after_large_request() {
        let mut router = Router::new();
        router.post("/len", body_len);
        router.finalize();
        let mut worker = Worker::new(0, router, Arc::new(WorkerMetrics::new()), -1);
        worker.set_max_request_size(4 * 1024 * 1024);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let (server, _) = listener.accept().unwrap();
        server.set_nonblocking(true).unwrap();

        let mut conn = Conn::empty();
        conn.fd = server.as_raw_fd();
        conn.state = ConnState::Reading;
        conn.flags = conn::CONN_KEEP_ALIVE;

        let body = vec![7u8; 1_000_000];
        let mut req = format!(
            "POST /len HTTP/1.1\r\nHost: t\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        req.extend_from_slice(&body);
        // Everything but the last 1000 bytes first, the rest on request.
        let split = req.len() - 1000;
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let mut upload = client.try_clone().unwrap();
        let writer = std::thread::spawn(move || {
            upload.write_all(&req[..split])?;
            go_rx.recv().unwrap();
            upload.write_all(&req[split..])
        });

        // Drive the connection as the event loop does, until `done` holds.
        let drive_until = |conn: &mut Conn, done: &dyn Fn(&Conn) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !done(conn) {
                assert!(Instant::now() < deadline, "connection made no progress");
                let mut pfd = libc::pollfd {
                    fd: conn.fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                unsafe { libc::poll(&mut pfd, 1, 50) };
                conn.state = worker.drive_conn(conn, true, true, false);
                assert_ne!(conn.state, ConnState::Closing);
            }
        };

        drive_until(&mut conn, &|c| c.read_len as usize == split);
        assert!(conn.read_buf.len() >= split, "buffer grew for the request");
        assert_eq!(conn.requests_served, 0);

        go_tx.send(()).unwrap();
        drive_until(&mut conn, &|c| {
            c.requests_served == 1 && c.state == ConnState::Reading
        });
        writer.join().unwrap().unwrap();
        assert_eq!(conn.read_len, 0);
        assert_eq!(conn.read_buf.len(), conn::DEFAULT_READ_BUF_SIZE);

        let mut resp = Vec::new();
        while !resp.ends_with(b"1000000") {
            let mut tmp = [0u8; 1024];
            let n = client.read(&mut tmp).expect("response");
            assert!(n > 0, "connection closed");
            resp.extend_from_slice(&tmp[..n]);
        }
        assert!(resp.starts_with(b"HTTP/1.1 200 OK\r\n"));
    }
}
