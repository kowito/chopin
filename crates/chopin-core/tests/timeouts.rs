// tests/timeouts.rs
//!
//! Connection timeouts and the clock, end to end over real sockets against a
//! single-worker server with short timeouts (request head 1 s, idle 2 s).
//!
//! Covered:
//!   - a client trickling its request head (slowloris) is answered `408` and
//!     disconnected once the head timeout has passed, although it never stops
//!     sending
//!   - an idle keep-alive connection, and a connection that never sends a
//!     byte, are closed after the idle timeout
//!   - a request whose body stalls is answered `408` after the idle timeout
//!   - the `Date` header is current after the server has been idle for a while
//!
//! `Server::serve` installs a process-wide Ctrl-C handler, so all tests share
//! one server.

use chopin_core::{Context, Response, Router, Server};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const HEAD_TIMEOUT: Duration = Duration::from_secs(1);
const IDLE_TIMEOUT: Duration = Duration::from_secs(2);
/// Timer resolution plus scheduling slack.
const SLACK: Duration = Duration::from_millis(1500);

static ADDR: OnceLock<String> = OnceLock::new();

fn addr() -> &'static str {
    ADDR.get_or_init(|| {
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("pick a free port")
            .port();
        let addr = format!("127.0.0.1:{port}");

        let mut router = Router::new();
        router.get("/hello", |_: Context| Response::text_static(b"hello"));
        router.post("/echo", |ctx: Context| {
            Response::text(ctx.req.body.len().to_string())
        });

        let server_addr = addr.clone();
        thread::spawn(move || {
            Server::bind(&server_addr)
                .workers(1)
                .with_header_timeout(HEAD_TIMEOUT)
                .with_idle_timeout(IDLE_TIMEOUT)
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

fn connect() -> TcpStream {
    let s = TcpStream::connect(addr()).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.set_nodelay(true).unwrap();
    s
}

/// Read until the server closes the connection; returns what was read and
/// when the close was seen.  Panics if the server keeps it open for 10 s.
fn read_until_closed(s: &mut TcpStream) -> (Vec<u8>, Instant) {
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match s.read(&mut buf) {
            Ok(0) => return (out, Instant::now()),
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == ErrorKind::ConnectionReset => return (out, Instant::now()),
            Err(e) => panic!(
                "connection still open (read: {e}); got {:?}",
                String::from_utf8_lossy(&out)
            ),
        }
    }
}

/// Read one response with a Content-Length body; returns (head, body).
fn read_response(s: &mut TcpStream) -> (String, Vec<u8>) {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        let n = s.read(&mut tmp).expect("read response");
        assert!(n > 0, "connection closed before the response");
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8(buf[..head_end].to_vec()).unwrap();
    let len: usize = header(&head, "content-length")
        .expect("content-length")
        .parse()
        .unwrap();
    let mut body = buf[head_end + 4..].to_vec();
    while body.len() < len {
        let n = s.read(&mut tmp).expect("read body");
        assert!(n > 0, "connection closed in the body");
        body.extend_from_slice(&tmp[..n]);
    }
    (head, body)
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.split("\r\n").skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

#[test]
fn slowloris_head_is_cut_off() {
    let mut s = connect();
    let start = Instant::now();
    s.write_all(b"GET /hello HTTP/1.1\r\n").unwrap();

    // Keep trickling header lines — well within the idle timeout — until the
    // server hangs up.
    let stop = Arc::new(AtomicBool::new(false));
    let mut w = s.try_clone().unwrap();
    let stop_writer = stop.clone();
    let writer = thread::spawn(move || {
        let mut i = 0;
        while !stop_writer.load(Ordering::Relaxed) && start.elapsed() < Duration::from_secs(8) {
            if w.write_all(format!("X-Slow-{i}: y\r\n").as_bytes())
                .is_err()
            {
                break;
            }
            i += 1;
            thread::sleep(Duration::from_millis(100));
        }
    });

    let (resp, closed_at) = read_until_closed(&mut s);
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    let held = closed_at - start;
    assert!(
        resp.starts_with(b"HTTP/1.1 408 Request Timeout\r\n"),
        "got {:?}",
        String::from_utf8_lossy(&resp)
    );
    assert!(held >= HEAD_TIMEOUT, "cut off too early: {held:?}");
    assert!(
        held < HEAD_TIMEOUT + SLACK,
        "slowloris connection held for {held:?}"
    );
}

#[test]
fn idle_keep_alive_connection_is_closed() {
    let mut s = connect();
    s.write_all(b"GET /hello HTTP/1.1\r\nHost: t\r\n\r\n")
        .unwrap();
    let (head, body) = read_response(&mut s);
    assert_eq!(header(&head, "connection"), Some("keep-alive"));
    assert_eq!(body, b"hello");

    let idle_since = Instant::now();
    let (rest, closed_at) = read_until_closed(&mut s);
    let idle = closed_at - idle_since;
    assert!(
        rest.is_empty(),
        "unexpected {:?}",
        String::from_utf8_lossy(&rest)
    );
    assert!(
        idle >= IDLE_TIMEOUT - Duration::from_millis(200),
        "closed too early: {idle:?}"
    );
    assert!(
        idle < IDLE_TIMEOUT + SLACK,
        "idle connection held for {idle:?}"
    );
}

#[test]
fn silent_connection_is_closed() {
    let mut s = connect();
    let start = Instant::now();
    let (rest, closed_at) = read_until_closed(&mut s);
    let held = closed_at - start;
    assert!(rest.is_empty());
    assert!(
        held >= IDLE_TIMEOUT - Duration::from_millis(200),
        "closed too early: {held:?}"
    );
    assert!(
        held < IDLE_TIMEOUT + SLACK,
        "silent connection held for {held:?}"
    );
}

#[test]
fn stalled_body_gets_408() {
    let mut s = connect();
    s.write_all(b"POST /echo HTTP/1.1\r\nHost: t\r\nContent-Length: 100\r\n\r\n0123456789")
        .unwrap();
    let start = Instant::now();
    let (resp, closed_at) = read_until_closed(&mut s);
    let held = closed_at - start;
    assert!(
        resp.starts_with(b"HTTP/1.1 408 Request Timeout\r\n"),
        "got {:?}",
        String::from_utf8_lossy(&resp)
    );
    assert!(
        held >= IDLE_TIMEOUT - Duration::from_millis(200),
        "cut off too early: {held:?}"
    );
    assert!(
        held < IDLE_TIMEOUT + SLACK,
        "stalled upload held for {held:?}"
    );
}

#[test]
fn body_trickling_steadily_is_not_cut_off_by_the_head_timeout() {
    // The head timeout covers the head only: a body that keeps arriving —
    // for longer than the head timeout — is fine.
    let mut s = connect();
    s.write_all(b"POST /echo HTTP/1.1\r\nHost: t\r\nContent-Length: 20\r\n\r\n")
        .unwrap();
    for _ in 0..20 {
        thread::sleep(Duration::from_millis(80));
        s.write_all(b"x").unwrap();
    }
    let (head, body) = read_response(&mut s);
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert_eq!(body, b"20");
}

#[test]
fn date_header_is_fresh_after_idle() {
    let get_date = || {
        let mut s = connect();
        s.write_all(b"GET /hello HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .unwrap();
        let (head, _) = read_response(&mut s);
        let date = header(&head, "date").expect("Date header").to_string();
        httpdate::parse_http_date(&date).expect("valid HTTP date")
    };
    get_date();
    // Let the server idle: no requests at all for a while.
    thread::sleep(Duration::from_millis(3200));
    let date = get_date();
    let now = SystemTime::now();
    let lag = now.duration_since(date).unwrap_or_default();
    // The Date header has one-second resolution (truncated).
    assert!(
        lag < Duration::from_millis(2000),
        "Date header is {lag:?} behind after the server idled"
    );
    assert!(
        date.duration_since(now).unwrap_or_default() < Duration::from_secs(1),
        "Date header is in the future"
    );
}
