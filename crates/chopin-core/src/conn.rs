//! Per-connection state, buffer constants, and [`Conn`] struct.
//!
//! Each accepted TCP connection gets a [`Conn`] slot in the worker's
//! [`ConnectionSlab`](crate::slab::ConnectionSlab).  A request must be fully
//! buffered before it is parsed, so the read buffer grows on demand from
//! [`DEFAULT_READ_BUF_SIZE`] up to the worker's `max_request_size`, and
//! shrinks back once the large request has been consumed.
//!
//! This is an internal module; application code interacts with connections
//! through [`Context`](crate::http::Context) and [`Response`](crate::http::Response).
// src/conn.rs

pub const DEFAULT_READ_BUF_SIZE: usize = 32768; // 32 KiB read buffer
pub const DEFAULT_WRITE_BUF_SIZE: usize = 32768;

/// Hard ceiling for the adaptive read buffer (`read_len` is a `u32`).  The
/// effective ceiling is the `limit` the worker passes to
/// [`Conn::maybe_grow_read_buf`]: its `max_request_size`.
pub const MAX_READ_BUF_SIZE: usize = u32::MAX as usize;
/// Maximum size the write buffer is allowed to grow to.
/// 16 MiB gives ample headroom for large JSON API responses; responses larger
/// than this threshold will still be served via the zero-copy writev path
/// (Body::Bytes / Body::Static) which bypasses the write buffer entirely.
pub const MAX_WRITE_BUF_SIZE: usize = 16 * 1024 * 1024; // 16 MiB

/// Grow threshold: grow when buffer is ≥ 75% utilised.
const GROW_THRESH_NUM: usize = 3;
const GROW_THRESH_DEN: usize = 4;

/// Shrink threshold: shrink when buffer is > 2× default and utilisation is 0.
const SHRINK_FACTOR: usize = 2;

/// Connection flags (bit field)
pub const CONN_KEEP_ALIVE: u8 = 1;
/// Write interest is currently registered with epoll/kqueue — on io_uring:
/// a multishot `POLLOUT` poll is armed for the socket.
pub const CONN_EPOLLOUT: u8 = 2;
/// The socket may still hold unread bytes: a read-readiness notification was
/// received but not fully consumed (edge-triggered — no new event will come).
pub const CONN_READ_MORE: u8 = 4;
/// The peer has shut down its sending side: io_uring saw a read return 0;
/// epoll/kqueue reported `EPOLLRDHUP` / `EV_EOF`, so the socket must be read
/// until it returns 0 (the EOF may have arrived together with the last data,
/// and under edge-triggering no further event would announce it).
pub const CONN_PEER_EOF: u8 = 8;
/// Close with a lingering close once the queued output has been flushed: a
/// request was rejected, so the client may still be sending its body.
/// Closing a socket with unread input makes the kernel send an RST, which
/// can destroy the error response before the client has read it.
pub const CONN_LINGER: u8 = 16;
/// io_uring: the request being received timed out while a read was in
/// flight; the read has been cancelled and its completion sends the `408`.
pub const CONN_TIMED_OUT: u8 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum ConnState {
    #[default]
    Free = 0,
    Accepted = 1,
    Reading = 2,
    Parsing = 3,
    Routing = 4,
    Handling = 5,
    Writing = 6,
    Closing = 7,
    /// Lingering close: the final response has been sent and the write side
    /// shut down; input is read and discarded until the client closes, or
    /// until `linger_budget` bytes run out or `deadline` passes.
    Lingering = 8,
}

// 64-byte aligned struct avoiding false sharing and fitting cache lines.
// Field order matters: with every feature enabled (`io-uring` + `tls`) the
// struct is exactly 192 bytes (see `verify_conn_alignment`).
#[repr(C, align(64))]
pub struct Conn {
    pub fd: i32,          // File Descriptor or Free List Next Index
    pub state: ConnState, // State machine enum
    pub flags: u8,        // CONN_* bit flags
    /// Number of requests currently being processed on this connection (Phase 3.1).
    /// Incremented when a request is dispatched to a handler, decremented when the
    /// response has been serialized.
    pub inflight: u8,

    // io_uring: tracks which operation is currently in-flight for this connection.
    // Prevents double-submission (e.g. submitting OP_READ while previous OP_READ pending).
    // 0 = no pending op.
    #[cfg(feature = "io-uring")]
    pub pending_op: u8,

    /// IPv6-mapped peer address captured at accept time via `getpeername(2)`.
    /// IPv4 addresses are stored as IPv4-mapped IPv6 (`::ffff:a.b.c.d`).
    /// Falls back to `[0u8; 16]` on UNIX sockets or errors.
    pub peer_addr: [u8; 16],
    pub read_len: u32,  // Valid bytes in read_buf
    pub write_pos: u32, // Bytes already written (for partial write resume)
    pub write_len: u32, // Total bytes to write in write_buf
    /// Timer-wheel tick (see [`crate::timer`]) after which the connection
    /// times out: the idle / no-progress timeout, the request-head timeout
    /// (counted from the first byte of the head, never extended) or the
    /// lingering-close deadline, depending on what the connection is doing.
    pub deadline: u32,
    pub requests_served: u32, // Number of HTTP requests served on this keep-alive connection

    // Zero-copy sendfile state (set when serving Body::File)
    pub sendfile_fd: i32, // File descriptor to sendfile from (-1 = inactive)
    /// Slot generation, bumped every time the slot is freed. Part of the
    /// event-loop token so stale events for a closed connection are ignored.
    pub generation: u32,
    /// Lingering close: bytes still allowed to be discarded before closing.
    pub linger_budget: u32,
    /// Tick of this connection's live entry in the timer wheel.  Entries
    /// for any other tick are stale and are dropped when they come due.
    pub timer_tick: u32,
    /// Progress of the request being received, so that a request arriving
    /// in pieces is not re-parsed from the start on every read.
    pub parse: crate::parser::ParseProgress,
    pub sendfile_offset: u64,    // Current offset in the file
    pub sendfile_remaining: u64, // Bytes still to transfer

    // Zero-copy body tracking (writev path — set for large Body::Static/Bytes/Raw;
    // sent after write_buf[..write_len], so batching stops once it is set)
    pub body_ptr: usize, // raw ptr to body bytes (0 = no body pending)
    pub body_total: u32, // total body length in bytes
    pub body_sent: u32,  // bytes already flushed
    pub body_owned: Option<Box<[u8]>>, // owns Body::Bytes allocation; None for Static/empty

    /// io_uring: iovecs referenced by an in-flight WRITEV SQE. They must stay
    /// valid until the kernel consumes the SQE, so they live in the slot rather
    /// than on the submitting function's stack.
    #[cfg(feature = "io-uring")]
    pub uring_iov: [libc::iovec; 2],

    /// Per-connection TLS session. `None` for plain-text connections.
    /// Populated immediately after `accept()` when the server is configured with TLS.
    #[cfg(feature = "tls")]
    pub tls_session: Option<Box<crate::tls::TlsSession>>,

    pub read_buf: Box<[u8]>,
    pub write_buf: Box<[u8]>,
}

impl Conn {
    // A fresh unused connection slot using default buffer sizes.
    pub fn empty() -> Self {
        Self::with_buf_sizes(DEFAULT_READ_BUF_SIZE, DEFAULT_WRITE_BUF_SIZE)
    }

    /// Create a connection slot with explicit buffer sizes (set at slab-init time).
    pub fn with_buf_sizes(read_size: usize, write_size: usize) -> Self {
        Self {
            fd: -1,
            state: ConnState::Free,
            flags: 0,
            inflight: 0,
            #[cfg(feature = "io-uring")]
            pending_op: 0,
            peer_addr: [0u8; 16],
            read_len: 0,
            write_pos: 0u32,
            write_len: 0u32,
            deadline: 0,
            requests_served: 0,
            sendfile_fd: -1,
            generation: 0,
            linger_budget: 0,
            timer_tick: 0,
            parse: crate::parser::ParseProgress::new(),
            sendfile_offset: 0,
            sendfile_remaining: 0,
            body_ptr: 0,
            body_total: 0,
            body_sent: 0,
            body_owned: None,
            #[cfg(feature = "io-uring")]
            uring_iov: [libc::iovec {
                iov_base: std::ptr::null_mut(),
                iov_len: 0,
            }; 2],
            #[cfg(feature = "tls")]
            tls_session: None,
            read_buf: vec![0u8; read_size].into_boxed_slice(),
            write_buf: vec![0u8; write_size].into_boxed_slice(),
        }
    }

    /// Close and reset any in-progress sendfile transfer.
    #[inline]
    pub fn close_sendfile(&mut self) {
        if self.sendfile_fd >= 0 {
            unsafe {
                libc::close(self.sendfile_fd);
            }
            self.sendfile_fd = -1;
            self.sendfile_offset = 0;
            self.sendfile_remaining = 0;
        }
    }

    /// Clear any pending zero-copy body state (writev path).
    #[inline]
    pub fn body_clear(&mut self) {
        self.body_ptr = 0;
        self.body_total = 0;
        self.body_sent = 0;
        self.body_owned = None;
    }

    /// True while any part of a serialized response has not been written yet:
    /// buffered bytes, a zero-copy body, or a sendfile body.  Output is always
    /// emitted in that order, so nothing may be appended to the write buffer
    /// once a zero-copy or sendfile body has been queued.
    #[inline(always)]
    pub fn has_pending_output(&self) -> bool {
        self.write_len != 0 || self.body_ptr != 0 || self.sendfile_fd >= 0
    }

    /// Reset all output state after everything has been flushed.
    #[inline]
    pub fn reset_output(&mut self) {
        self.close_sendfile();
        self.body_clear();
        self.write_len = 0;
        self.write_pos = 0;
    }

    /// Drop the TLS session associated with this connection (plain-text no-op).
    #[inline]
    pub fn tls_clear(&mut self) {
        #[cfg(feature = "tls")]
        {
            self.tls_session = None;
        }
    }

    // ── Phase 1.3: Adaptive buffer watermarks ────────────────────────────────

    /// Make room for more input before a read.  When the buffered bytes fill
    /// at least 75% of `read_buf`, the buffer is doubled (capped at `limit`
    /// and [`MAX_READ_BUF_SIZE`]) with the data preserved, so a large request
    /// is received with amortised O(n) copying and the next read still has
    /// headroom.
    ///
    /// Returns `false` only when the buffer is full and cannot grow — it is
    /// already at the cap, or the allocation failed.
    #[inline]
    pub fn maybe_grow_read_buf(&mut self, limit: usize) -> bool {
        let used = self.read_len as usize;
        if used >= self.read_buf.len() * GROW_THRESH_NUM / GROW_THRESH_DEN {
            self.grow_read_buf(limit);
        }
        used < self.read_buf.len()
    }

    #[cold]
    #[inline(never)]
    fn grow_read_buf(&mut self, limit: usize) {
        let cap = self.read_buf.len();
        let new_cap = cap.saturating_mul(2).min(limit).min(MAX_READ_BUF_SIZE);
        if new_cap <= cap {
            return;
        }
        // Fallible: a failed allocation leaves the buffer as it is (the
        // caller rejects the request) instead of aborting the process.
        if let Some(mut new_buf) = try_zeroed_buf(new_cap) {
            let used = self.read_len as usize;
            new_buf[..used].copy_from_slice(&self.read_buf[..used]);
            self.read_buf = new_buf;
        }
    }

    /// Grow `write_buf` so it is at least `needed` bytes.  Returns `true` when
    /// the buffer is now large enough.  Returns `false` if `needed` exceeds
    /// [`MAX_WRITE_BUF_SIZE`] (caller should fall back to a smaller response).
    /// Existing write data (bytes `0..write_len`) is preserved.
    #[inline]
    pub fn try_grow_write_buf(&mut self, needed: usize) -> bool {
        let keep = self.write_len as usize;
        self.grow_write_buf(needed, keep)
    }

    /// Like [`try_grow_write_buf`](Self::try_grow_write_buf) but preserves the
    /// first `keep` bytes (used while a response is being serialized, before
    /// `write_len` has been advanced).
    #[cold]
    pub fn grow_write_buf(&mut self, needed: usize, keep: usize) -> bool {
        if needed <= self.write_buf.len() {
            return true;
        }
        if needed > MAX_WRITE_BUF_SIZE {
            return false;
        }
        let new_cap = needed
            .next_power_of_two()
            .max(self.write_buf.len() * 2)
            .min(MAX_WRITE_BUF_SIZE);
        let keep = keep.min(self.write_buf.len());
        let mut new_buf = vec![0u8; new_cap].into_boxed_slice();
        if keep > 0 {
            new_buf[..keep].copy_from_slice(&self.write_buf[..keep]);
        }
        self.write_buf = new_buf;
        true
    }

    /// Overwrite the current write buffer position/length accounting directly.
    /// For use in tests only.
    #[cfg(test)]
    pub fn set_write_cursor(&mut self, pos: u32, len: u32) {
        self.write_pos = pos;
        self.write_len = len;
    }

    /// Shrink oversized buffers back to the default size once the large
    /// request or response that grew them is done: the read buffer when what
    /// is left in it (at most the start of the next request) fits comfortably
    /// in the default size, the write buffer when it is empty.  A waiting
    /// keep-alive connection therefore never pins a multi-MiB buffer.
    #[inline]
    pub fn maybe_shrink_bufs(&mut self) {
        if self.read_buf.len() > DEFAULT_READ_BUF_SIZE * SHRINK_FACTOR
            && self.read_len as usize <= DEFAULT_READ_BUF_SIZE / 2
        {
            self.shrink_read_buf();
        }
        if self.write_len == 0 && self.write_buf.len() > DEFAULT_WRITE_BUF_SIZE * SHRINK_FACTOR {
            self.write_buf = vec![0u8; DEFAULT_WRITE_BUF_SIZE].into_boxed_slice();
        }
    }

    #[cold]
    #[inline(never)]
    fn shrink_read_buf(&mut self) {
        let used = self.read_len as usize;
        let mut new_buf = vec![0u8; DEFAULT_READ_BUF_SIZE].into_boxed_slice();
        new_buf[..used].copy_from_slice(&self.read_buf[..used]);
        self.read_buf = new_buf;
    }
}

/// A zero-initialised buffer of `len` bytes, or `None` if the allocation
/// fails (where `vec![0u8; len]` would abort the process).
fn try_zeroed_buf(len: usize) -> Option<Box<[u8]>> {
    if len == 0 {
        return Some(Box::default());
    }
    let layout = std::alloc::Layout::array::<u8>(len).ok()?;
    // SAFETY: `layout` has a non-zero size.  A non-null result points to
    // `len` zero-initialised bytes from the global allocator, allocated with
    // the same layout (size `len`, align 1) that `Box<[u8]>` deallocates with.
    unsafe {
        let ptr = std::alloc::alloc_zeroed(layout);
        if ptr.is_null() {
            return None;
        }
        Some(Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)))
    }
}

impl Default for Conn {
    fn default() -> Self {
        Self::empty()
    }
}

// Ensure tests verify our struct sizing statically
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verify_conn_alignment() {
        assert_eq!(std::mem::align_of::<Conn>(), 64);
        // Buffer data is now heap-allocated (Box<[u8]>); the struct holds fat pointers.
        // We only verify alignment and that size is a multiple of 64.
        let total_size = std::mem::size_of::<Conn>();
        assert_eq!(total_size % 64, 0, "Conn struct size not a multiple of 64!");
        assert!(
            total_size <= 192,
            "Conn grew past 3 cache lines: {total_size}"
        );
    }

    // ── Phase 1.3: watermark tests ──────────────────────────────────────────

    #[test]
    fn test_maybe_grow_read_buf_triggers_at_75_percent() {
        let mut conn = Conn::with_buf_sizes(64, 64);
        // 47/64 ≈ 73.4% — below the threshold: no growth
        conn.read_len = 47;
        assert!(conn.maybe_grow_read_buf(1 << 20));
        assert_eq!(conn.read_buf.len(), 64);

        // 48/64 = 75% — grows (threshold is >=)
        conn.read_len = 48;
        assert!(conn.maybe_grow_read_buf(1 << 20));
        assert_eq!(conn.read_buf.len(), 128);
        assert_eq!(conn.read_len, 48);
    }

    #[test]
    fn test_maybe_grow_read_buf_capped_at_limit() {
        let mut conn = Conn::with_buf_sizes(64, 64);
        conn.read_len = 64;
        // Doubling would overshoot the limit: grows to exactly the limit.
        assert!(conn.maybe_grow_read_buf(100));
        assert_eq!(conn.read_buf.len(), 100);
        // Full at the limit: no growth, no room.
        conn.read_len = 100;
        assert!(!conn.maybe_grow_read_buf(100));
        assert_eq!(conn.read_buf.len(), 100);
        // A buffer already larger than the limit is left alone.
        let mut conn = Conn::with_buf_sizes(256, 64);
        conn.read_len = 200;
        assert!(conn.maybe_grow_read_buf(100));
        assert_eq!(conn.read_buf.len(), 256);
    }

    /// Receive a large request the way the worker does (grow before each read,
    /// fill, repeat), then consume it: the buffer grows past the old 64 KiB
    /// cap with every byte preserved, and shrinks back to the default.
    #[test]
    fn test_read_buf_grows_for_large_request_and_shrinks_back() {
        const LIMIT: usize = 4 * 1024 * 1024;
        let request: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
        let mut conn = Conn::empty();
        let mut sent = 0;
        let mut grows = 0;
        while sent < request.len() {
            let before = conn.read_buf.len();
            assert!(conn.maybe_grow_read_buf(LIMIT), "room below the limit");
            if conn.read_buf.len() != before {
                grows += 1;
            }
            let start = conn.read_len as usize;
            let n = (conn.read_buf.len() - start).min(request.len() - sent);
            conn.read_buf[start..start + n].copy_from_slice(&request[sent..sent + n]);
            conn.read_len += n as u32;
            sent += n;
        }
        assert_eq!(&conn.read_buf[..request.len()], &request[..]);
        assert!(conn.read_buf.len() >= request.len() && conn.read_buf.len() <= LIMIT);
        assert!(grows <= 7, "amortised doubling, got {grows} reallocations");

        // Request consumed; the next request has started (10 bytes buffered).
        conn.read_buf[..10].copy_from_slice(b"GET / HTTP");
        conn.read_len = 10;
        conn.maybe_shrink_bufs();
        assert_eq!(conn.read_buf.len(), DEFAULT_READ_BUF_SIZE);
        assert_eq!(&conn.read_buf[..10], b"GET / HTTP");
    }

    #[test]
    fn test_try_grow_write_buf_basic() {
        let mut conn = Conn::with_buf_sizes(64, 64);
        // Already large enough
        assert!(conn.try_grow_write_buf(32));
        assert_eq!(conn.write_buf.len(), 64);

        // Needs to grow
        assert!(conn.try_grow_write_buf(100));
        assert!(conn.write_buf.len() >= 100);
    }

    #[test]
    fn test_try_grow_write_buf_preserves_data() {
        let mut conn = Conn::with_buf_sizes(64, 64);
        conn.write_buf[0] = 0xAB;
        conn.write_buf[1] = 0xCD;
        conn.write_len = 2;
        conn.try_grow_write_buf(200);
        assert_eq!(conn.write_buf[0], 0xAB);
        assert_eq!(conn.write_buf[1], 0xCD);
    }

    #[test]
    fn test_try_grow_write_buf_exceeds_max() {
        let mut conn = Conn::with_buf_sizes(64, 64);
        // Request that exceeds MAX_WRITE_BUF_SIZE (16 MiB) — must return false
        assert!(!conn.try_grow_write_buf(MAX_WRITE_BUF_SIZE + 1));
        assert_eq!(conn.write_buf.len(), 64); // Unchanged
    }

    #[test]
    fn test_try_grow_write_buf_large_response() {
        // Ensure buffers can grow well past the old 64 KiB u16 limit
        let mut conn = Conn::with_buf_sizes(64, 64);
        let target = 4 * 1024 * 1024; // 4 MiB — previously impossible
        assert!(conn.try_grow_write_buf(target));
        assert!(conn.write_buf.len() >= target);
    }

    #[test]
    fn test_maybe_shrink_bufs() {
        // Buffers at > 2× default → empty → shrink
        let mut conn = Conn::with_buf_sizes(DEFAULT_READ_BUF_SIZE * 3, DEFAULT_WRITE_BUF_SIZE * 3);
        conn.read_len = 0;
        conn.write_len = 0;
        conn.maybe_shrink_bufs();
        assert_eq!(conn.read_buf.len(), DEFAULT_READ_BUF_SIZE);
        assert_eq!(conn.write_buf.len(), DEFAULT_WRITE_BUF_SIZE);
    }

    #[test]
    fn test_maybe_shrink_bufs_keeps_large_partial_request() {
        let large = DEFAULT_READ_BUF_SIZE * 3;
        let mut conn = Conn::with_buf_sizes(large, large);
        // More buffered than fits comfortably in the default size: keep it.
        conn.read_len = (DEFAULT_READ_BUF_SIZE / 2 + 1) as u32;
        conn.write_len = 1;
        conn.maybe_shrink_bufs();
        assert_eq!(conn.read_buf.len(), large);
        assert_eq!(conn.write_buf.len(), large, "pending output: no shrink");
    }
}
