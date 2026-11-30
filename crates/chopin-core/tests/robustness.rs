// tests/robustness.rs
//!
//! Robustness of the HTTP/1.1 engine against slow, unusual or half-closed
//! clients, end to end over real sockets against a single-worker server
//! (`max_request_size` 8 MiB) on a free 127.0.0.1 port.
//!
//! Covered:
//!   - a request arriving in many small pieces costs CPU linear in its size:
//!     1 MiB of 1-byte chunks (6 MiB on the wire) and a 60 KiB head, each
//!     dribbled in thousands of segments (process CPU time is measured with
//!     `getrusage`, with no other test running)
//!   - `Expect: 100-continue` gets an interim `100 Continue` before the body
//!     is sent — once, only for HTTP/1.1, never after the body is there and
//!     never ahead of a final error response
//!   - HTTP/1.0: the connection closes after the response unless the request
//!     says `Connection: keep-alive`; a streamed body is close-delimited
//!   - `serve()` returns an error for a port in use (also by another
//!     `SO_REUSEPORT` server, unless port sharing is enabled) or a malformed address,
//!     and binds `[::1]:port` and `localhost:port`
//!   - a client that has shut down its sending side still receives a whole
//!     8 MiB response; an EOF right behind a partial request (or behind
//!     pipelined requests) is noticed at once
//!
//! `Server::serve` installs a process-wide Ctrl-C handler once; later servers
//! in the process (the address tests) share it.

use chopin_core::{ChopinError, Context, Response, Router, Server};
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::{OnceLock, RwLock, RwLockReadGuard};
use std::thread;
use std::time::{Duration, Instant};

const LIMIT: usize = 8 * 1024 * 1024;
const BIG_LEN: usize = 8 * 1024 * 1024;

static ADDR: OnceLock<String> = OnceLock::new();
static BIG: OnceLock<Vec<u8>> = OnceLock::new();

/// CPU-time measurements need the process to themselves: they take this
/// lock exclusively, every other test takes it shared.
static CPU: RwLock<()> = RwLock::new(());

fn shared() -> RwLockReadGuard<'static, ()> {
    CPU.read().unwrap_or_else(|e| e.into_inner())
}

fn fnv1a(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn pattern(len: usize, salt: u8) -> Vec<u8> {
    (0..len)
        .map(|i| ((i % 251) as u8).wrapping_add(salt))
        .collect()
}

fn echo_of(body: &[u8]) -> String {
    format!("{} {:016x}", body.len(), fnv1a(body))
}

fn big_body() -> &'static [u8] {
    BIG.get_or_init(|| pattern(BIG_LEN, 5))
}

fn router() -> Router {
    let mut router = Router::new();
    router.post("/echo", |ctx: Context| {
        Response::text(echo_of(ctx.req.body))
    });
    router.get("/small", |_: Context| Response::text_static(b"ok"));
    router.get("/big", |_: Context| Response::text_static(big_body()));
    router.get("/stream", |_: Context| {
        Response::stream((0..3).map(|i| format!("part{i};").into_bytes()))
    });
    router
}

fn wait_until_listening(addr: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect(addr).is_err() {
        assert!(Instant::now() < deadline, "server on {addr} did not start");
        thread::sleep(Duration::from_millis(10));
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .expect("pick a free port")
        .port()
}

fn addr() -> &'static str {
    ADDR.get_or_init(|| {
        let addr = format!("127.0.0.1:{}", free_port());
        big_body();
        let server_addr = addr.clone();
        thread::spawn(move || {
            Server::bind(&server_addr)
                .workers(1)
                .with_max_request_size(LIMIT)
                .serve(router())
                .unwrap();
        });
        wait_until_listening(&addr);
        addr
    })
}

fn connect_to(addr: &str) -> TcpStream {
    let s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.set_nodelay(true).unwrap();
    s
}

fn connect() -> TcpStream {
    connect_to(addr())
}

/// Read one response; the body is read by Content-Length, or to EOF when
/// there is none.  Returns (head, body).
fn read_response(s: &mut TcpStream) -> (String, Vec<u8>) {
    let mut buf = Vec::new();
    let mut tmp = vec![0u8; 64 * 1024];
    let head_end = loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        let n = s.read(&mut tmp).expect("read response head");
        assert!(
            n > 0,
            "connection closed before the response head: {:?}",
            String::from_utf8_lossy(&buf)
        );
        buf.extend_from_slice(&tmp[..n]);
    };
    let head = String::from_utf8(buf[..head_end].to_vec()).unwrap();
    let mut body = buf[head_end + 4..].to_vec();
    match header(&head, "content-length") {
        Some(len) => {
            let len: usize = len.parse().unwrap();
            while body.len() < len {
                let n = s.read(&mut tmp).expect("read body");
                assert!(n > 0, "connection closed after {} body bytes", body.len());
                body.extend_from_slice(&tmp[..n]);
            }
            assert_eq!(body.len(), len, "extra bytes after the body");
        }
        None => loop {
            let n = s.read(&mut tmp).expect("read close-delimited body");
            if n == 0 {
                break;
            }
            body.extend_from_slice(&tmp[..n]);
        },
    }
    (head, body)
}

fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.split("\r\n").skip(1).find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

/// `true` once the server has closed the connection (EOF or reset).
fn closed(s: &mut TcpStream) -> bool {
    let mut b = [0u8; 1];
    match s.read(&mut b) {
        Ok(0) => true,
        Ok(_) => false,
        Err(e) => e.kind() == ErrorKind::ConnectionReset,
    }
}

/// User + system CPU time of the whole process.
fn cpu_time() -> Duration {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) }, 0);
    let tv = |t: libc::timeval| Duration::new(t.tv_sec as u64, t.tv_usec as u32 * 1000);
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

/// Send `data` in `piece`-byte writes, pausing briefly every write so the
/// server sees (and reacts to) many small reads.
fn dribble(s: &mut TcpStream, data: &[u8], piece: usize, pause: Duration) {
    for chunk in data.chunks(piece) {
        s.write_all(chunk).expect("send piece");
        thread::sleep(pause);
    }
}

// ─── CPU cost of slowly arriving requests ───────────────────────────────────
//
// The exact linear-work guarantee is unit-tested in `parser` (number of full
// parses); these check the end-to-end cost through the event loop.

#[test]
fn dribbled_chunked_body_costs_linear_cpu() {
    let _exclusive = CPU.write().unwrap_or_else(|e| e.into_inner());
    let data = pattern(1024 * 1024, 11);
    let mut req = b"POST /echo HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    for &b in &data {
        req.extend_from_slice(b"1\r\n");
        req.push(b);
        req.extend_from_slice(b"\r\n");
    }
    req.extend_from_slice(b"0\r\n\r\n");
    assert!(req.len() > 6 * 1024 * 1024);

    let mut s = connect();
    let (cpu0, wall0) = (cpu_time(), Instant::now());
    // ~1 500 segments of 4 KiB, paced over a few seconds.  A server that
    // re-parses the whole buffered body on every read cannot keep up: it is
    // busy for the entire upload (CPU ≈ wall time).  Processing only the new
    // bytes leaves it mostly idle, even in an unoptimised build.
    let pause = if cfg!(debug_assertions) {
        Duration::from_micros(2000)
    } else {
        Duration::from_micros(1000)
    };
    dribble(&mut s, &req, 4096, pause);
    let (head, body) = read_response(&mut s);
    let (cpu, wall) = (cpu_time() - cpu0, wall0.elapsed());
    eprintln!("1 MiB of 1-byte chunks in 4 KiB pieces: {cpu:?} CPU, {wall:?} wall");
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert_eq!(String::from_utf8(body).unwrap(), echo_of(&data));
    assert!(
        cpu < wall / 2,
        "dribbled chunked body cost {cpu:?} CPU in {wall:?}: the server was busy re-parsing"
    );
}

#[test]
fn dribbled_head_costs_linear_cpu() {
    let _exclusive = CPU.write().unwrap_or_else(|e| e.into_inner());
    let mut req = b"POST /echo HTTP/1.1\r\nHost: t\r\nContent-Length: 2\r\n".to_vec();
    for i in 0..30 {
        req.extend_from_slice(format!("X-Pad-{i:02}: {}\r\n", "p".repeat(2040)).as_bytes());
    }
    req.extend_from_slice(b"\r\nhi");
    assert!(
        req.len() > 60 * 1024 && req.len() < 64 * 1024,
        "{}",
        req.len()
    );

    let mut s = connect();
    let (cpu0, wall0) = (cpu_time(), Instant::now());
    // ~7 700 segments of 8 bytes.
    dribble(&mut s, &req, 8, Duration::from_micros(20));
    let (head, body) = read_response(&mut s);
    let (cpu, wall) = (cpu_time() - cpu0, wall0.elapsed());
    eprintln!("60 KiB head in 8-byte pieces: {cpu:?} CPU, {wall:?} wall");
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert_eq!(String::from_utf8(body).unwrap(), echo_of(b"hi"));
    // Mostly syscalls: ~7 700 writes and reads.
    assert!(
        cpu < Duration::from_secs(1),
        "dribbled head cost {cpu:?} CPU"
    );
}

// ─── Expect: 100-continue ───────────────────────────────────────────────────

const CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";

#[test]
fn expect_100_continue_gets_interim_response() {
    let _g = shared();
    let body = pattern(300_000, 3);
    let mut s = connect();
    s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
    s.write_all(
        format!(
            "POST /echo HTTP/1.1\r\nHost: t\r\nExpect: 100-continue\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .as_bytes(),
    )
    .unwrap();
    // The client sends nothing more until it is told to.
    let mut interim = vec![0u8; CONTINUE.len()];
    s.read_exact(&mut interim)
        .expect("no 100 Continue: the client would have to wait for its timeout");
    assert_eq!(interim, CONTINUE);

    // Half of the body, then the rest: still exactly one 100.
    s.write_all(&body[..150_000]).unwrap();
    thread::sleep(Duration::from_millis(50));
    s.write_all(&body[150_000..]).unwrap();
    let (head, resp) = read_response(&mut s);
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert_eq!(String::from_utf8(resp).unwrap(), echo_of(&body));

    // The connection carries on normally.
    s.write_all(b"GET /small HTTP/1.1\r\nHost: t\r\n\r\n")
        .unwrap();
    let (head, resp) = read_response(&mut s);
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert_eq!(resp, b"ok");
}

#[test]
fn no_100_continue_unless_waiting_for_the_body() {
    let _g = shared();
    // Body sent along with the head: the final response comes first.
    let mut s = connect();
    s.write_all(
        b"POST /echo HTTP/1.1\r\nHost: t\r\nExpect: 100-continue\r\nContent-Length: 3\r\n\r\nabc",
    )
    .unwrap();
    let (head, resp) = read_response(&mut s);
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert_eq!(String::from_utf8(resp).unwrap(), echo_of(b"abc"));

    // Too large: the final 413 instead of an invitation to upload.
    let mut s = connect();
    s.write_all(
        format!(
            "POST /echo HTTP/1.1\r\nHost: t\r\nExpect: 100-continue\r\nContent-Length: {}\r\n\r\n",
            LIMIT * 2
        )
        .as_bytes(),
    )
    .unwrap();
    let (head, _) = read_response(&mut s);
    assert!(head.starts_with("HTTP/1.1 413 "), "{head}");

    // HTTP/1.0 clients do not understand 1xx responses.
    let mut s = connect();
    s.write_all(b"POST /echo HTTP/1.0\r\nExpect: 100-continue\r\nContent-Length: 3\r\n\r\n")
        .unwrap();
    s.set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let mut b = [0u8; 1];
    match s.read(&mut b) {
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
        other => panic!("unexpected bytes for an HTTP/1.0 request: {other:?}"),
    }
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.write_all(b"abc").unwrap();
    let (head, resp) = read_response(&mut s);
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert_eq!(String::from_utf8(resp).unwrap(), echo_of(b"abc"));
}

// ─── HTTP/1.0 ───────────────────────────────────────────────────────────────

#[test]
fn http10_closes_unless_keep_alive_is_requested() {
    let _g = shared();
    let mut s = connect();
    s.write_all(b"GET /small HTTP/1.0\r\n\r\n").unwrap();
    let (head, body) = read_response(&mut s);
    assert_eq!(header(&head, "connection"), Some("close"), "{head}");
    assert_eq!(body, b"ok");
    assert!(closed(&mut s), "HTTP/1.0 connection left open");

    let mut s = connect();
    for _ in 0..2 {
        s.write_all(b"GET /small HTTP/1.0\r\nConnection: Keep-Alive\r\n\r\n")
            .unwrap();
        let (head, body) = read_response(&mut s);
        assert_eq!(header(&head, "connection"), Some("keep-alive"), "{head}");
        assert_eq!(body, b"ok");
    }
    s.write_all(b"GET /small HTTP/1.0\r\n\r\n").unwrap();
    let (head, _) = read_response(&mut s);
    assert_eq!(header(&head, "connection"), Some("close"), "{head}");
    assert!(closed(&mut s));

    // HTTP/1.1 stays persistent by default.
    let mut s = connect();
    s.write_all(b"GET /small HTTP/1.1\r\nHost: t\r\n\r\n")
        .unwrap();
    let (head, _) = read_response(&mut s);
    assert_eq!(header(&head, "connection"), Some("keep-alive"), "{head}");
}

#[test]
fn http10_streamed_body_is_close_delimited() {
    let _g = shared();
    let mut s = connect();
    s.write_all(b"GET /stream HTTP/1.0\r\nConnection: keep-alive\r\n\r\n")
        .unwrap();
    let (head, body) = read_response(&mut s);
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert_eq!(header(&head, "transfer-encoding"), None, "{head}");
    assert_eq!(header(&head, "connection"), Some("close"), "{head}");
    assert_eq!(body, b"part0;part1;part2;");

    let mut s = connect();
    s.write_all(b"GET /stream HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
        .unwrap();
    let (head, body) = read_response(&mut s);
    assert_eq!(
        header(&head, "transfer-encoding"),
        Some("chunked"),
        "{head}"
    );
    assert_eq!(
        body,
        b"6\r\npart0;\r\n6\r\npart1;\r\n6\r\npart2;\r\n0\r\n\r\n"
    );
}

// ─── Listening addresses ────────────────────────────────────────────────────

#[test]
fn serve_reports_bind_errors() {
    let _g = shared();
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let started = Instant::now();
    let err = Server::bind(&format!("127.0.0.1:{port}"))
        .workers(2)
        .serve(router())
        .expect_err("serve() on a port in use must fail");
    assert!(started.elapsed() < Duration::from_secs(5));
    match err {
        ChopinError::Io(e) => assert_eq!(e.kind(), ErrorKind::AddrInUse, "{e}"),
        other => panic!("unexpected error: {other}"),
    }
    drop(taken);

    for bad in ["127.0.0.1", "[::1:8080", "127.0.0.1:99999", "1.2.3.4.5:80x"] {
        assert!(
            Server::bind(bad).workers(1).serve(router()).is_err(),
            "{bad} accepted"
        );
    }
}

#[test]
fn second_server_on_a_served_port_fails_unless_sharing() {
    let _g = shared();
    let port = free_port();
    let addr = format!("127.0.0.1:{port}");
    serve_in_background(addr.clone());
    wait_until_listening(&addr);

    // Run `serve` on a thread: one that binds never returns.
    let try_serve = |sharing: bool| {
        let (tx, rx) = std::sync::mpsc::channel();
        let addr = addr.clone();
        thread::spawn(move || {
            let r = Server::bind(&addr)
                .workers(1)
                .with_port_sharing(sharing)
                .serve(router());
            let _ = tx.send(r);
        });
        rx
    };

    // Both would bind with SO_REUSEPORT; without the check the second one
    // would start and silently take part of the traffic.
    match try_serve(false).recv_timeout(Duration::from_secs(5)) {
        Ok(Err(ChopinError::Io(e))) => assert_eq!(e.kind(), ErrorKind::AddrInUse, "{e}"),
        Ok(other) => panic!("unexpected result: {other:?}"),
        Err(_) => panic!("a second server on a served port started instead of failing"),
    }

    // Opting in lets it join (zero-downtime handover).
    if let Ok(r) = try_serve(true).recv_timeout(Duration::from_millis(500)) {
        panic!("shared bind returned early: {r:?}");
    }
    get_small(&addr);
}

fn serve_in_background(addr: String) {
    thread::spawn(move || {
        Server::bind(&addr).workers(1).serve(router()).unwrap();
    });
}

fn get_small(addr: &str) {
    wait_until_listening(addr);
    let mut s = connect_to(addr);
    s.write_all(b"GET /small HTTP/1.1\r\nHost: t\r\n\r\n")
        .unwrap();
    let (head, body) = read_response(&mut s);
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    assert_eq!(body, b"ok");
}

#[test]
fn binds_ipv6_literals_and_host_names() {
    let _g = shared();
    match TcpListener::bind("[::1]:0") {
        Err(e) => eprintln!("skipping [::1]: IPv6 loopback unavailable ({e})"),
        Ok(probe) => {
            let port = probe.local_addr().unwrap().port();
            drop(probe);
            serve_in_background(format!("[::1]:{port}"));
            get_small(&format!("[::1]:{port}"));
        }
    }

    // A host name is resolved (an IPv4 address is preferred).
    let port = free_port();
    serve_in_background(format!("localhost:{port}"));
    get_small(&format!("127.0.0.1:{port}"));
}

// ─── Half-closed clients ────────────────────────────────────────────────────

#[test]
fn half_closed_client_gets_whole_large_response() {
    let _g = shared();
    for extra in ["", "Connection: close\r\n"] {
        let mut s = connect();
        s.write_all(format!("GET /big HTTP/1.1\r\nHost: t\r\n{extra}\r\n").as_bytes())
            .unwrap();
        s.shutdown(Shutdown::Write).unwrap();
        // Let the server fill the socket and park the rest of the body.
        thread::sleep(Duration::from_millis(200));
        let (head, body) = read_response(&mut s);
        assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
        assert_eq!(body.len(), BIG_LEN, "truncated response ({extra:?})");
        assert!(body == big_body(), "corrupted response ({extra:?})");
        assert!(closed(&mut s), "not closed after the response ({extra:?})");
    }
}

#[test]
fn eof_behind_a_partial_request_closes_promptly() {
    let _g = shared();
    let mut s = connect();
    // The FIN arrives together with the (incomplete) head.
    s.write_all(b"GET /small HTTP/1.1\r\nHost: t\r\n").unwrap();
    s.shutdown(Shutdown::Write).unwrap();
    let start = Instant::now();
    assert!(closed(&mut s), "server answered an incomplete request");
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "EOF noticed only after {:?}",
        start.elapsed()
    );
}

#[test]
fn eof_behind_pipelined_requests_answers_them_all() {
    let _g = shared();
    let mut s = connect();
    s.write_all(
        b"GET /small HTTP/1.1\r\nHost: t\r\n\r\nGET /small HTTP/1.1\r\nHost: t\r\n\r\nGET /small HTTP/1.1\r\nHost: t\r\n\r\n",
    )
    .unwrap();
    s.shutdown(Shutdown::Write).unwrap();
    let start = Instant::now();
    let mut all = Vec::new();
    s.read_to_end(&mut all)
        .expect("connection closed after the responses");
    assert!(start.elapsed() < Duration::from_secs(2));
    let text = String::from_utf8(all).unwrap();
    assert_eq!(text.matches("HTTP/1.1 200 OK\r\n").count(), 3, "{text}");
    assert!(text.ends_with("\r\n\r\nok"), "{text}");
}
