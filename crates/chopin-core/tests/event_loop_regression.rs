// tests/event_loop_regression.rs
//!
//! Regression tests for event-loop bugs in the epoll/kqueue worker, driven over
//! real sockets against a single-worker server on a free 127.0.0.1 port.
//!
//! Covered:
//!   - stale READ + WRITE events for a connection that was closed (client RST)
//!     earlier in the same batch must not touch the freed slab slot
//!   - pipelined responses stay byte-exact and in order with a slow reader, even
//!     while a zero-copy (writev) body or a sendfile body is still in flight
//!   - a `Response::raw` larger than the write buffer is sent once, with no spin
//!   - a handler runs exactly once per request, even when its response does not
//!     fit in the remaining write buffer (and >32 KiB streams are not a 500)
//!   - a `101 Switching Protocols` response is the last thing on the connection

use chopin_core::{Context, Response, Router, Server};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

// ─── server ─────────────────────────────────────────────────────────────────

/// Large enough that a client which is not reading fills the socket buffers,
/// so the server has to park the body and wait for writability.
const BIG_LEN: usize = 8 * 1024 * 1024;
const MEDIUM_LEN: usize = 8192;
const RAW_BODY_LEN: usize = 40_000;
const STREAM_CHUNKS: usize = 10;
const STREAM_CHUNK_LEN: usize = 4096;
const FILE_LEN: usize = 300_000;

static STREAM_CALLS: AtomicUsize = AtomicUsize::new(0);
static RAW_CALLS: AtomicUsize = AtomicUsize::new(0);
static ADMIN_CALLS: AtomicUsize = AtomicUsize::new(0);
static SMUGGLED_CALLS: AtomicUsize = AtomicUsize::new(0);

static ADDR: OnceLock<String> = OnceLock::new();
static BIG: OnceLock<Vec<u8>> = OnceLock::new();
static RAW: OnceLock<Vec<u8>> = OnceLock::new();
static FILE_PATH: OnceLock<std::path::PathBuf> = OnceLock::new();

/// Non-periodic-looking pattern so any shifted or spliced byte is detected.
fn pattern(len: usize, salt: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i % 251) as u8).wrapping_add(salt))
        .collect()
}

fn big_body() -> &'static [u8] {
    BIG.get_or_init(|| pattern(BIG_LEN, 0))
}

fn raw_body() -> Vec<u8> {
    pattern(RAW_BODY_LEN, 17)
}

fn raw_response() -> &'static [u8] {
    RAW.get_or_init(|| {
        let mut v = format!(
            "HTTP/1.1 200 OK\r\nServer: raw\r\nContent-Type: application/octet-stream\r\nContent-Length: {RAW_BODY_LEN}\r\n\r\n"
        )
        .into_bytes();
        v.extend_from_slice(&raw_body());
        v
    })
}

fn file_body() -> Vec<u8> {
    pattern(FILE_LEN, 99)
}

fn addr() -> &'static str {
    ADDR.get_or_init(|| {
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("pick a free port")
            .port();
        let addr = format!("127.0.0.1:{port}");

        let path = std::env::temp_dir().join(format!(
            "chopin-event-loop-regression-{}.bin",
            std::process::id()
        ));
        std::fs::write(&path, file_body()).expect("write sendfile fixture");
        FILE_PATH.set(path).unwrap();
        big_body();
        raw_response();

        let mut router = Router::new();
        router.get("/small", |_: Context| Response::text_static(b"ok"));
        router.get("/medium", |_: Context| {
            Response::text(vec![b'm'; MEDIUM_LEN])
        });
        router.get("/big", |_: Context| Response::text_static(big_body()));
        router.get("/raw", |_: Context| {
            RAW_CALLS.fetch_add(1, Ordering::SeqCst);
            Response::raw(raw_response())
        });
        router.get("/stream", |_: Context| {
            STREAM_CALLS.fetch_add(1, Ordering::SeqCst);
            Response::stream((0..STREAM_CHUNKS).map(|_| vec![b's'; STREAM_CHUNK_LEN]))
        });
        router.get("/file", |_: Context| {
            let f = std::fs::File::open(FILE_PATH.get().unwrap()).expect("open fixture");
            Response::sendfile(
                f.into_raw_fd(),
                0,
                FILE_LEN as u64,
                "application/octet-stream",
            )
        });
        // Declares more bytes than the file holds (file truncated after stat).
        router.get("/file-short", |_: Context| {
            let f = std::fs::File::open(FILE_PATH.get().unwrap()).expect("open fixture");
            Response::sendfile(
                f.into_raw_fd(),
                0,
                FILE_LEN as u64 + 1000,
                "application/octet-stream",
            )
        });
        router.get("/ws", |_: Context| {
            Response::new(101)
                .with_header("Upgrade", "websocket")
                .with_header("Connection", "Upgrade")
                .with_header("Sec-WebSocket-Accept", "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
        });
        router.get("/smuggled", |_: Context| {
            SMUGGLED_CALLS.fetch_add(1, Ordering::SeqCst);
            Response::text_static(b"smuggled")
        });
        router.get("/admin", |_: Context| {
            ADMIN_CALLS.fetch_add(1, Ordering::SeqCst);
            Response::text_static(b"admin")
        });

        let server_addr = addr.clone();
        thread::spawn(move || {
            Server::bind(&server_addr).workers(1).serve(router).unwrap();
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        while TcpStream::connect(&addr).is_err() {
            assert!(Instant::now() < deadline, "server did not start");
            thread::sleep(Duration::from_millis(10));
        }
        addr
    })
}

// ─── raw HTTP/1.1 client ────────────────────────────────────────────────────

struct Resp {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.split("\r\n").skip(1).find_map(|line| {
            let (k, v) = line.split_once(':')?;
            k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
        })
    }
}

struct Client {
    s: TcpStream,
    buf: Vec<u8>,
    /// Slow-reader mode: (max bytes per read, pause before each read).
    slow: Option<(usize, Duration)>,
}

impl Client {
    fn connect() -> Self {
        let s = TcpStream::connect(addr()).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        s.set_nodelay(true).unwrap();
        Client {
            s,
            buf: Vec::new(),
            slow: None,
        }
    }

    fn send(&mut self, data: &[u8]) {
        self.s.write_all(data).expect("send request");
    }

    /// Read more bytes into `buf`. Returns false on EOF / connection reset.
    fn fill(&mut self) -> bool {
        let mut tmp = vec![0u8; 1 << 20];
        let limit = match self.slow {
            Some((chunk, pause)) => {
                thread::sleep(pause);
                chunk
            }
            None => tmp.len(),
        };
        match self.s.read(&mut tmp[..limit]) {
            Ok(0) => false,
            Ok(n) => {
                self.buf.extend_from_slice(&tmp[..n]);
                true
            }
            Err(e) if e.kind() == ErrorKind::ConnectionReset => false,
            Err(e) => panic!("read failed (server stalled?): {e}"),
        }
    }

    fn need(&mut self, n: usize) {
        while self.buf.len() < n {
            assert!(
                self.fill(),
                "connection closed early: have {} of {n} bytes",
                self.buf.len()
            );
        }
    }

    fn take(&mut self, n: usize) -> Vec<u8> {
        self.need(n);
        self.buf.drain(..n).collect()
    }

    fn read_response(&mut self) -> Resp {
        let head_end = loop {
            if let Some(p) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p;
            }
            assert!(self.fill(), "connection closed before response head");
        };
        let head = String::from_utf8(self.buf.drain(..head_end + 4).collect()).unwrap();
        let head = head.trim_end().to_string();
        assert!(
            head.starts_with("HTTP/1.1 "),
            "bad status line: {:?}",
            &head[..head.len().min(60)]
        );
        let status: u16 = head[9..12].parse().unwrap();
        let mut resp = Resp {
            status,
            head,
            body: Vec::new(),
        };
        if status == 101 {
            return resp;
        }
        if resp
            .header("transfer-encoding")
            .is_some_and(|v| v.eq_ignore_ascii_case("chunked"))
        {
            loop {
                let line_end = loop {
                    if let Some(p) = self.buf.windows(2).position(|w| w == b"\r\n") {
                        break p;
                    }
                    assert!(self.fill(), "connection closed inside chunked body");
                };
                let line = String::from_utf8(self.buf.drain(..line_end + 2).collect()).unwrap();
                let size = usize::from_str_radix(line.trim(), 16).expect("chunk size");
                if size == 0 {
                    assert_eq!(self.take(2), b"\r\n", "chunked trailer");
                    break;
                }
                let chunk = self.take(size);
                resp.body.extend_from_slice(&chunk);
                assert_eq!(self.take(2), b"\r\n", "chunk terminator");
            }
        } else {
            let len: usize = resp
                .header("content-length")
                .expect("content-length")
                .parse()
                .unwrap();
            resp.body = self.take(len);
        }
        resp
    }

    /// Everything the server sends until it closes the connection.
    /// Panics if the connection is still open after the read timeout.
    fn read_until_close(&mut self) -> Vec<u8> {
        while self.fill() {}
        std::mem::take(&mut self.buf)
    }

    /// Close with SO_LINGER=0 so the kernel sends RST instead of FIN.
    fn reset(self) {
        let linger = libc::linger {
            l_onoff: 1,
            l_linger: 0,
        };
        unsafe {
            libc::setsockopt(
                self.s.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_LINGER,
                &linger as *const _ as *const libc::c_void,
                std::mem::size_of::<libc::linger>() as libc::socklen_t,
            );
        }
        drop(self.s);
    }
}

fn get(path: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.1\r\nHost: test\r\n\r\n").into_bytes()
}

fn assert_ok_body(r: &Resp, expected: &[u8], what: &str) {
    assert_eq!(r.status, 200, "{what}: status ({})", r.head);
    assert_eq!(r.body.len(), expected.len(), "{what}: body length");
    if let Some(i) = r.body.iter().zip(expected).position(|(a, b)| a != b) {
        let end = (i + 40).min(r.body.len());
        panic!(
            "{what}: body differs at byte {i}: {:?}",
            String::from_utf8_lossy(&r.body[i..end])
        );
    }
}

/// Keep-alive sanity check that also detects two connections sharing a slot.
fn assert_server_healthy() {
    let mut a = Client::connect();
    let mut b = Client::connect();
    for _ in 0..10 {
        a.send(&get("/small"));
        b.send(&get("/medium"));
        let rb = b.read_response();
        let ra = a.read_response();
        assert_ok_body(&ra, b"ok", "health /small");
        assert_ok_body(&rb, &[b'm'; MEDIUM_LEN], "health /medium");
    }
}

// ─── tests ──────────────────────────────────────────────────────────────────

/// A large response leaves write interest registered; the client then sends a
/// `Connection: close` request and resets. kqueue reports READ and WRITE as two
/// events in one batch: the first closes and frees the slot, the second must be
/// ignored instead of writing to / closing the free-list "fd" and freeing the
/// slot twice (which underflowed `active_count` and corrupted the free list).
#[test]
fn stale_events_after_reset_do_not_touch_freed_slot() {
    for i in 0..40 {
        let mut c = Client::connect();
        c.send(&get("/big"));
        let r = c.read_response();
        assert_eq!(r.body.len(), BIG_LEN, "iteration {i}: /big length");
        c.send(b"GET /small HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n");
        c.reset();
    }
    // Reset while the big body is still parked on write interest.
    for _ in 0..20 {
        let mut c = Client::connect();
        c.send(&get("/big"));
        c.need(64 * 1024);
        c.send(&get("/small"));
        c.reset();
    }
    // Many short-lived connections reuse the slots that were just freed.
    for _ in 0..50 {
        let mut c = Client::connect();
        c.send(&get("/small"));
        assert_ok_body(&c.read_response(), b"ok", "/small after resets");
    }
    assert_server_healthy();
}

/// Pipelined requests whose responses go through every output path (inline
/// buffer, zero-copy writev body, raw, sendfile, chunked) must come back
/// byte-exact and in request order while the client reads slowly.
#[test]
fn pipelined_responses_do_not_interleave_with_slow_reader() {
    let paths = [
        "/medium", "/big", "/small", "/raw", "/medium", "/file", "/small", "/stream", "/big",
        "/small",
    ];
    let mut c = Client::connect();
    let mut req = Vec::new();
    for p in paths {
        req.extend_from_slice(&get(p));
    }
    c.send(&req);
    c.slow = Some((64 * 1024, Duration::from_millis(1)));

    let stream_body = vec![b's'; STREAM_CHUNKS * STREAM_CHUNK_LEN];
    let raw = raw_body();
    let file = file_body();
    let medium = vec![b'm'; MEDIUM_LEN];
    for p in paths {
        let r = c.read_response();
        let expected: &[u8] = match p {
            "/medium" => &medium,
            "/big" => big_body(),
            "/small" => b"ok",
            "/raw" => &raw,
            "/file" => &file,
            "/stream" => &stream_body,
            _ => unreachable!(),
        };
        assert_ok_body(&r, expected, p);
    }
    c.slow = None;
    c.send(&get("/small"));
    assert_ok_body(&c.read_response(), b"ok", "/small after pipeline");
}

/// A `Response::raw` that does not fit in the 32 KiB write buffer used to
/// leave the request unconsumed and re-run it forever at 100% CPU.
#[test]
fn raw_response_larger_than_write_buffer_is_sent_once() {
    let before = RAW_CALLS.load(Ordering::SeqCst);
    let raw = raw_body();

    let mut c = Client::connect();
    c.send(&get("/raw"));
    assert_ok_body(&c.read_response(), &raw, "/raw alone");

    // Pipelined after a buffered response (non-empty write buffer).
    let mut req = get("/small");
    req.extend_from_slice(&get("/raw"));
    req.extend_from_slice(&get("/raw"));
    req.extend_from_slice(&get("/small"));
    c.send(&req);
    assert_ok_body(&c.read_response(), b"ok", "/small #1");
    assert_ok_body(&c.read_response(), &raw, "/raw #2");
    assert_ok_body(&c.read_response(), &raw, "/raw #3");
    assert_ok_body(&c.read_response(), b"ok", "/small #2");

    assert_eq!(RAW_CALLS.load(Ordering::SeqCst) - before, 3);
}

/// A response that does not fit behind already-queued responses must not cause
/// the request to be parsed and handled a second time, and a chunked stream
/// larger than the default write buffer must be delivered (not a 500).
#[test]
fn handler_runs_exactly_once_per_request() {
    let before = STREAM_CALLS.load(Ordering::SeqCst);
    let expected = vec![b's'; STREAM_CHUNKS * STREAM_CHUNK_LEN];

    let mut c = Client::connect();
    c.send(&get("/stream"));
    assert_ok_body(&c.read_response(), &expected, "/stream alone");

    let order = [
        "/small", "/stream", "/small", "/stream", "/stream", "/small",
    ];
    let mut req = Vec::new();
    for p in order {
        req.extend_from_slice(&get(p));
    }
    c.send(&req);
    for p in order {
        let r = c.read_response();
        if p == "/stream" {
            assert_eq!(r.header("transfer-encoding"), Some("chunked"));
            assert_ok_body(&r, &expected, p);
        } else {
            assert_ok_body(&r, b"ok", p);
        }
    }
    assert_eq!(STREAM_CALLS.load(Ordering::SeqCst) - before, 4);
}

/// After a `101 Switching Protocols` the bytes on the socket are no longer
/// HTTP/1.1 (a reverse proxy tunnels them blindly), so the server must not
/// parse or serve anything after it: it flushes the 101 and closes.
#[test]
fn switching_protocols_is_last_response_on_connection() {
    let upgrade =
        b"GET /ws HTTP/1.1\r\nHost: test\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
    let before = ADMIN_CALLS.load(Ordering::SeqCst);

    // Smuggled request pipelined in the same segment as the handshake.
    let mut c = Client::connect();
    let mut req = upgrade.to_vec();
    req.extend_from_slice(&get("/admin"));
    c.send(&req);
    let all = c.read_until_close();
    let text = String::from_utf8_lossy(&all);
    assert!(text.starts_with("HTTP/1.1 101 "), "got {text:?}");
    assert_eq!(text.matches("HTTP/1.1 ").count(), 1, "got {text:?}");
    assert!(!text.contains("admin"), "got {text:?}");

    // Request sent after the 101 has been received.
    let mut c = Client::connect();
    c.send(upgrade);
    let r = c.read_response();
    assert_eq!(r.status, 101);
    assert!(
        r.header("content-length").is_none(),
        "101 must not carry Content-Length"
    );
    let _ = c.s.write_all(&get("/admin")); // may fail if already reset
    let rest = c.read_until_close();
    assert!(rest.is_empty(), "served after 101: {rest:?}");

    assert_eq!(ADMIN_CALLS.load(Ordering::SeqCst), before);

    // Sanity: the route itself works on a normal connection.
    let mut c = Client::connect();
    c.send(&get("/admin"));
    assert_ok_body(&c.read_response(), b"admin", "/admin");
    assert_eq!(ADMIN_CALLS.load(Ordering::SeqCst), before + 1);
}

/// A sendfile body whose file ends before the declared length can never be
/// completed: the connection must be closed (client sees a short body + EOF)
/// instead of being parked forever waiting for a writable event.
#[test]
fn truncated_sendfile_body_closes_connection() {
    let mut c = Client::connect();
    let mut req = get("/file-short");
    req.extend_from_slice(&get("/small"));
    c.send(&req);
    let all = c.read_until_close();
    let head_end = all
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response head")
        + 4;
    let head = String::from_utf8_lossy(&all[..head_end]);
    assert!(head.starts_with("HTTP/1.1 200 "), "got {head:?}");
    assert!(head.contains(&format!("Content-Length: {}", FILE_LEN + 1000)));
    assert_eq!(
        &all[head_end..],
        &file_body()[..],
        "body = whole file, nothing after"
    );
    assert_server_healthy();
}

/// Request-framing errors are answered (400 / 413) and end the connection;
/// nothing after the bad request is parsed. Covers the smuggling shapes the
/// parser now rejects, end to end through the worker.
#[test]
fn malformed_requests_get_error_status_and_close() {
    let before = SMUGGLED_CALLS.load(Ordering::SeqCst);
    let cases: [(&[u8], &str); 5] = [
        // Overflowing chunk size used to panic (and abort the process).
        (
            b"POST /small HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nA\r\nFFFFFFFFFFFFFFFF\r\nZZ",
            "HTTP/1.1 413 ",
        ),
        // Unparseable Content-Length used to become 0 (body = next request).
        (
            b"POST /small HTTP/1.1\r\nHost: t\r\nContent-Length: 5x\r\n\r\nGET /smuggled HTTP/1.1\r\nHost: t\r\n\r\n",
            "HTTP/1.1 400 ",
        ),
        // TE + CL together.
        (
            b"POST /small HTTP/1.1\r\nHost: t\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\nGET /smuggled HTTP/1.1\r\nHost: t\r\n\r\n",
            "HTTP/1.1 400 ",
        ),
        // Request line in the chunked trailer section.
        (
            b"POST /small HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nGET /smuggled HTTP/1.1\r\nHost: t\r\n\r\n",
            "HTTP/1.1 400 ",
        ),
        // Space before the colon.
        (
            b"POST /small HTTP/1.1\r\nHost: t\r\nContent-Length : 5\r\n\r\nhello",
            "HTTP/1.1 400 ",
        ),
    ];
    for (req, want) in cases {
        let mut c = Client::connect();
        c.send(req);
        let all = c.read_until_close();
        let text = String::from_utf8_lossy(&all);
        assert!(text.starts_with(want), "want {want:?}, got {text:?}");
        assert_eq!(text.matches("HTTP/1.1 ").count(), 1, "got {text:?}");
    }
    assert_eq!(
        SMUGGLED_CALLS.load(Ordering::SeqCst),
        before,
        "smuggled request was served"
    );

    // A valid request pipelined before a bad one is still answered first.
    let mut c = Client::connect();
    let mut req = get("/small");
    req.extend_from_slice(b"GET / HTTP/9.9\r\n\r\n");
    c.send(&req);
    let text = String::from_utf8_lossy(&c.read_until_close()).into_owned();
    assert!(text.starts_with("HTTP/1.1 200 "), "got {text:?}");
    assert!(text.contains("HTTP/1.1 400 "), "got {text:?}");
    assert_server_healthy();
}
