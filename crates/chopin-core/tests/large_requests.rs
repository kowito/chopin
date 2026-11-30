// tests/large_requests.rs
//!
//! Requests larger than the old 64 KiB read buffer, end to end over real
//! sockets against a single-worker server on a free 127.0.0.1 port, with
//! `max_request_size` set to 2 MiB.
//!
//! Covered:
//!   - Content-Length bodies of 70 KB, 1 MB and exactly the limit (head + body)
//!     arrive intact (the handler echoes the length and a checksum)
//!   - a 1 MB chunked body sent in hundreds of small writes
//!   - over the limit → the client receives a 413 (431 for an oversized head)
//!     and the connection closes — also when the client keeps uploading the
//!     rest of an 8 MiB body before it reads the response (lingering close)
//!   - requests pipelined behind a large one on the same keep-alive connection
//!   - a slow uploader (head and body dribbled in small pieces)
//!
//! `Server::serve` installs a process-wide Ctrl-C handler, so all tests share
//! one server.

use chopin_core::{Context, Response, Router, Server};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

/// `max_request_size` of the test server (head + body).
const LIMIT: usize = 2 * 1024 * 1024;

static ADDR: OnceLock<String> = OnceLock::new();

/// 64-bit FNV-1a: the echo handler's checksum of the received body.
fn fnv1a(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// Non-periodic-looking pattern so a shifted or spliced byte is detected.
fn pattern(len: usize, salt: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i % 251) as u8).wrapping_add(salt))
        .collect()
}

fn echo_of(body: &[u8]) -> String {
    format!("{} {:016x}", body.len(), fnv1a(body))
}

fn addr() -> &'static str {
    ADDR.get_or_init(|| {
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("pick a free port")
            .port();
        let addr = format!("127.0.0.1:{port}");

        let mut router = Router::new();
        router.post("/echo", |ctx: Context| {
            Response::text(echo_of(ctx.req.body))
        });
        router.get("/small", |_: Context| Response::text_static(b"ok"));

        let server_addr = addr.clone();
        thread::spawn(move || {
            Server::bind(&server_addr)
                .workers(1)
                .with_max_request_size(LIMIT)
                .serve(router)
                .unwrap();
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

struct Client {
    s: TcpStream,
    buf: Vec<u8>,
}

impl Client {
    fn connect() -> Self {
        let s = TcpStream::connect(addr()).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        s.set_write_timeout(Some(Duration::from_secs(10))).unwrap();
        s.set_nodelay(true).unwrap();
        Client { s, buf: Vec::new() }
    }

    fn send(&mut self, data: &[u8]) {
        self.s.write_all(data).expect("send request");
    }

    /// Read more bytes into `buf`. Returns false on EOF / connection reset.
    fn fill(&mut self) -> bool {
        let mut tmp = [0u8; 64 * 1024];
        match self.s.read(&mut tmp) {
            Ok(0) => false,
            Ok(n) => {
                self.buf.extend_from_slice(&tmp[..n]);
                true
            }
            Err(e) if e.kind() == ErrorKind::ConnectionReset => false,
            Err(e) => panic!("read failed (server stalled?): {e}"),
        }
    }

    /// Read one Content-Length-framed response: (status, head, body).
    fn read_response(&mut self) -> (u16, String, Vec<u8>) {
        let head_end = loop {
            if let Some(p) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break p + 4;
            }
            assert!(self.fill(), "connection closed before response head");
        };
        let head = String::from_utf8(self.buf.drain(..head_end).collect()).unwrap();
        assert!(head.starts_with("HTTP/1.1 "), "bad status line: {head:?}");
        let status = head[9..12].parse().unwrap();
        let len: usize = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().unwrap())
            })
            .expect("content-length");
        while self.buf.len() < len {
            assert!(self.fill(), "connection closed inside response body");
        }
        let body = self.buf.drain(..len).collect();
        (status, head, body)
    }

    fn expect_echo(&mut self, body: &[u8], what: &str) {
        let (status, head, got) = self.read_response();
        assert_eq!(status, 200, "{what}: {head}");
        assert_eq!(String::from_utf8_lossy(&got), echo_of(body), "{what}");
    }

    fn expect_ok(&mut self, what: &str) {
        let (status, head, got) = self.read_response();
        assert_eq!(status, 200, "{what}: {head}");
        assert_eq!(got, b"ok", "{what}");
    }

    /// Everything the server sends until it closes the connection.
    fn read_until_close(&mut self) -> Vec<u8> {
        while self.fill() {}
        std::mem::take(&mut self.buf)
    }

    /// The connection must end with exactly one response with `status`.
    fn expect_rejected(&mut self, status: &str, what: &str) {
        let all = self.read_until_close();
        let text = String::from_utf8_lossy(&all);
        assert!(
            text.starts_with(&format!("HTTP/1.1 {status} ")),
            "{what}: got {:?}",
            &text[..text.len().min(200)]
        );
        assert_eq!(text.matches("HTTP/1.1 ").count(), 1, "{what}: {text:?}");
        assert!(text.contains("Connection: close"), "{what}: {text:?}");
    }
}

fn get(path: &str) -> Vec<u8> {
    format!("GET {path} HTTP/1.1\r\nHost: t\r\n\r\n").into_bytes()
}

fn post_head(content_length: usize) -> Vec<u8> {
    format!("POST /echo HTTP/1.1\r\nHost: t\r\nContent-Length: {content_length}\r\n\r\n")
        .into_bytes()
}

fn post(body: &[u8]) -> Vec<u8> {
    let mut req = post_head(body.len());
    req.extend_from_slice(body);
    req
}

/// Body length for which `post(body)` is exactly `total` bytes long.
fn body_len_for_total(total: usize) -> usize {
    let mut n = total - post_head(total).len();
    while post_head(n).len() + n != total {
        n = total - post_head(n).len();
    }
    n
}

/// Chunked encoding of `body` with chunk sizes varying between 1 and 8000.
fn chunks(body: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut off = 0;
    let mut i = 0usize;
    while off < body.len() {
        let n = (1 + (i * 7919) % 8000).min(body.len() - off);
        let mut c = format!("{n:x}\r\n").into_bytes();
        c.extend_from_slice(&body[off..off + n]);
        c.extend_from_slice(b"\r\n");
        out.push(c);
        off += n;
        i += 1;
    }
    out.push(b"0\r\n\r\n".to_vec());
    out
}

const CHUNKED_HEAD: &[u8] = b"POST /echo HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n";

// ─── tests ──────────────────────────────────────────────────────────────────

/// Used to be: anything over ~64 KiB closed the connection without a response.
#[test]
fn content_length_bodies_up_to_the_limit() {
    let mut c = Client::connect();
    // On one keep-alive connection: the read buffer grows for the large
    // requests and shrinks back in between.
    for (len, salt) in [(70_000, 1), (1_000_000, 2), (100, 3), (70_000, 4)] {
        let body = pattern(len, salt);
        c.send(&post(&body));
        c.expect_echo(&body, &format!("{len}-byte body"));
    }

    // Exactly at the limit: head + body == max_request_size.
    let body = pattern(body_len_for_total(LIMIT), 5);
    let req = post(&body);
    assert_eq!(req.len(), LIMIT);
    c.send(&req);
    c.expect_echo(&body, "request of exactly max_request_size");

    c.send(&get("/small"));
    c.expect_ok("keep-alive after large requests");

    // A fresh connection whose first request is large.
    let body = pattern(1_000_000, 6);
    let mut c = Client::connect();
    c.send(&post(&body));
    c.expect_echo(&body, "1 MB on a new connection");
}

#[test]
fn chunked_body_sent_in_many_writes() {
    let body = pattern(1_000_000, 7);
    let parts = chunks(&body);
    assert!(parts.len() > 200);

    let mut c = Client::connect();
    c.send(CHUNKED_HEAD);
    for part in &parts {
        // Size line, data and CRLF of every chunk in separate writes.
        let data_start = part.iter().position(|&b| b == b'\n').unwrap() + 1;
        c.send(&part[..data_start]);
        if part.len() > data_start {
            c.send(&part[data_start..part.len() - 2]);
            c.send(&part[part.len() - 2..]);
        }
    }
    c.expect_echo(&body, "1 MB chunked body");

    // The same body in a single write, followed by a pipelined request.
    let mut req = CHUNKED_HEAD.to_vec();
    req.extend(parts.concat());
    req.extend(get("/small"));
    c.send(&req);
    c.expect_echo(&body, "1 MB chunked body, one write");
    c.expect_ok("request pipelined after the chunked body");
}

#[test]
fn requests_pipelined_after_a_large_one() {
    let big = pattern(1_000_000, 8);
    let small = pattern(100, 9);
    let mut req = post(&big);
    req.extend(get("/small"));
    req.extend(post(&small));
    req.extend(post(&big));
    req.extend(get("/small"));

    let mut c = Client::connect();
    c.send(&req);
    c.expect_echo(&big, "large #1");
    c.expect_ok("small after large");
    c.expect_echo(&small, "small post after large");
    c.expect_echo(&big, "large #2");
    c.expect_ok("small after large #2");

    // A small request whose start arrives in the same segment as the end of
    // a large one, and whose rest arrives later.
    let mut req = post(&big);
    let tail = get("/small");
    req.extend_from_slice(&tail[..10]);
    c.send(&req);
    c.expect_echo(&big, "large #3");
    c.send(&tail[10..]);
    c.expect_ok("split request after large");
}

#[test]
fn slow_uploader_succeeds() {
    let body = pattern(150_000, 10);
    let req = post(&body);
    let head_len = post_head(body.len()).len();

    let mut c = Client::connect();
    for piece in req[..head_len].chunks(5) {
        c.send(piece);
        thread::sleep(Duration::from_millis(1));
    }
    for piece in req[head_len..].chunks(1500) {
        c.send(piece);
        thread::sleep(Duration::from_millis(1));
    }
    c.expect_echo(&body, "dribbled 150 KB body");

    c.send(&get("/small"));
    c.expect_ok("keep-alive after slow upload");
}

#[test]
fn over_the_limit_gets_413_and_close() {
    // Declared too large: rejected as soon as the head arrives.
    let mut c = Client::connect();
    c.send(&post_head(LIMIT));
    c.expect_rejected("413", "Content-Length over the limit");

    // One byte over the limit, whole request sent before reading.
    let body = pattern(body_len_for_total(LIMIT + 1), 11);
    let req = post(&body);
    assert_eq!(req.len(), LIMIT + 1);
    let mut c = Client::connect();
    c.send(&req);
    c.expect_rejected("413", "one byte over the limit");

    // Responses queued before the rejection are still delivered.
    let mut c = Client::connect();
    let mut req = get("/small");
    req.extend(post_head(LIMIT + 10));
    c.send(&req);
    let (status, _, body) = c.read_response();
    assert_eq!((status, &body[..]), (200, &b"ok"[..]));
    c.expect_rejected("413", "rejection after a pipelined request");

    // Head larger than 64 KiB.
    let mut req = b"GET /small HTTP/1.1\r\nHost: t\r\nX-Big: ".to_vec();
    req.extend(vec![b'a'; 70_000]);
    req.extend_from_slice(b"\r\n\r\n");
    let mut c = Client::connect();
    c.send(&req);
    c.expect_rejected("431", "70 KB request head");

    // More header fields than the parser accepts.
    let mut req = b"GET /small HTTP/1.1\r\n".to_vec();
    for i in 0..40 {
        req.extend(format!("X-H{i}: v\r\n").into_bytes());
    }
    req.extend_from_slice(b"\r\n");
    let mut c = Client::connect();
    c.send(&req);
    c.expect_rejected("431", "40 header fields");

    // The server is still fine.
    let mut c = Client::connect();
    c.send(&get("/small"));
    c.expect_ok("after rejections");
}

/// A client that sends its whole (too large) body before reading anything:
/// the server must keep draining input after its 413 (lingering close) —
/// closing with unread input would send an RST that destroys the 413.
#[test]
fn still_uploading_client_receives_413() {
    const UPLOAD: usize = 8 * 1024 * 1024;

    // Rejected from the head (Content-Length), body still on its way.
    let mut req = post_head(UPLOAD);
    req.extend(vec![b'x'; UPLOAD]);
    let mut c = Client::connect();
    c.send(&req);
    c.expect_rejected("413", "8 MiB Content-Length upload");

    // Chunked: the server only finds out after buffering the limit.
    let body = pattern(UPLOAD, 12);
    let mut req = CHUNKED_HEAD.to_vec();
    req.extend(chunks(&body).concat());
    let mut c = Client::connect();
    c.send(&req);
    c.expect_rejected("413", "8 MiB chunked upload");

    // Same, with the upload still in progress while the client reads.
    let mut c = Client::connect();
    let mut writer = c.s.try_clone().unwrap();
    let uploader = thread::spawn(move || {
        writer.write_all(CHUNKED_HEAD)?;
        for part in chunks(&body) {
            writer.write_all(&part)?;
        }
        Ok::<_, std::io::Error>(())
    });
    c.expect_rejected("413", "chunked upload, concurrent reader");
    uploader
        .join()
        .unwrap()
        .expect("server kept draining the upload");

    let mut c = Client::connect();
    c.send(&get("/small"));
    c.expect_ok("after rejected uploads");
}
