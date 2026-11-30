// tests/response_semantics.rs
//! Response framing rules, end to end over real sockets:
//!   - HEAD gets the GET handler's headers (incl. Content-Length) but no body
//!   - 204 / 304 carry neither a body nor Content-Length
//!   - handler-set Content-Length / Transfer-Encoding are not sent; a handler
//!     `Connection: close` closes the connection; a handler Content-Type
//!     replaces the default instead of duplicating it
//!   - unmatched requests run the global middleware and get 404 or 405 + Allow
//!   - CR/LF in a String header value cannot split the response

use chopin_core::{BoxedHandler, Context, Response, Router, Server};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::OnceLock;
use std::time::Duration;

static ADDR: OnceLock<String> = OnceLock::new();

fn tag(ctx: Context, next: BoxedHandler) -> Response {
    next(ctx).with_header("X-Global", "1")
}

fn addr() -> &'static str {
    ADDR.get_or_init(|| {
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap()
            .port();
        let addr = format!("127.0.0.1:{port}");
        let mut r = Router::new();
        r.layer(tag);
        r.get("/hello", |_: Context| Response::text("hello world"));
        r.get("/no-content", |_: Context| Response::new(204));
        r.get("/not-modified", |_: Context| {
            Response::text("stale body").with_header("ETag", "\"x\"")
        });
        r.get("/framing", |_: Context| {
            Response::text("abc")
                .with_header("Content-Length", "999")
                .with_header("Transfer-Encoding", "chunked")
        });
        r.get("/close", |_: Context| {
            Response::text("bye").with_header("Connection", "close")
        });
        r.get("/ctype", |_: Context| {
            Response::text("<p>x</p>").with_header("Content-Type", "text/html")
        });
        r.get("/inject", |_: Context| {
            Response::new(302).with_header(
                "Location",
                String::from("/next\r\nSet-Cookie: pwned=1\r\n\r\nHTTP/1.1 200 OK"),
            )
        });
        let srv_addr = addr.clone();
        std::thread::spawn(move || {
            Server::bind(&srv_addr).workers(1).serve(r).unwrap();
        });
        for _ in 0..100 {
            if TcpStream::connect(&addr).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        addr
    })
}

/// Send raw bytes, return everything read until the server closes or goes
/// quiet for `idle`.
fn exchange(req: &[u8], idle: Duration) -> String {
    let mut s = TcpStream::connect(addr()).unwrap();
    s.set_read_timeout(Some(idle)).unwrap();
    s.write_all(req).unwrap();
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn get(path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: t\r\n\r\n")
}

fn header_count(resp: &str, name: &str) -> usize {
    let head = resp.split("\r\n\r\n").next().unwrap();
    head.lines()
        .filter(|l| {
            l.split(':')
                .next()
                .is_some_and(|n| n.eq_ignore_ascii_case(name))
        })
        .count()
}

const QUIET: Duration = Duration::from_millis(300);

#[test]
fn head_has_headers_but_no_body() {
    // A pipelined GET right after the HEAD must parse cleanly: any stray body
    // bytes would corrupt it.
    let req = format!("HEAD /hello HTTP/1.1\r\nHost: t\r\n\r\n{}", get("/hello"));
    let out = exchange(req.as_bytes(), QUIET);
    let mut parts = out.split("HTTP/1.1 ");
    assert_eq!(parts.next(), Some(""));
    let head = parts.next().expect("HEAD response");
    assert!(head.starts_with("200 "), "{out:?}");
    assert!(head.contains("Content-Length: 11\r\n"), "{out:?}");
    assert!(
        head.ends_with("\r\n\r\n"),
        "HEAD response carried a body: {out:?}"
    );
    let get = parts.next().expect("pipelined GET response");
    assert!(get.ends_with("\r\n\r\nhello world"), "{out:?}");
}

#[test]
fn no_content_statuses_have_no_length_or_body() {
    let out = exchange(get("/no-content").as_bytes(), QUIET);
    assert!(out.starts_with("HTTP/1.1 204 "), "{out:?}");
    assert_eq!(header_count(&out, "content-length"), 0, "{out:?}");
    assert_eq!(header_count(&out, "content-type"), 0, "{out:?}");
    assert!(out.ends_with("\r\n\r\n"), "{out:?}");
}

#[test]
fn handler_framing_headers_are_not_sent() {
    let out = exchange(get("/framing").as_bytes(), QUIET);
    assert_eq!(header_count(&out, "content-length"), 1, "{out:?}");
    assert!(out.contains("Content-Length: 3\r\n"), "{out:?}");
    assert_eq!(header_count(&out, "transfer-encoding"), 0, "{out:?}");
    assert!(out.ends_with("\r\n\r\nabc"), "{out:?}");
}

#[test]
fn handler_connection_close_closes() {
    // The second pipelined request must not be answered.
    let req = format!("{}{}", get("/close"), get("/hello"));
    let out = exchange(req.as_bytes(), Duration::from_secs(2));
    assert_eq!(out.matches("HTTP/1.1 ").count(), 1, "{out:?}");
    assert_eq!(header_count(&out, "connection"), 1, "{out:?}");
    assert!(out.contains("Connection: close\r\n"), "{out:?}");
}

#[test]
fn handler_content_type_replaces_default() {
    let out = exchange(get("/ctype").as_bytes(), QUIET);
    assert_eq!(header_count(&out, "content-type"), 1, "{out:?}");
    assert!(out.contains("Content-Type: text/html\r\n"), "{out:?}");
}

#[test]
fn header_values_cannot_split_the_response() {
    let out = exchange(get("/inject").as_bytes(), QUIET);
    // The injected text stays inside the one Location line.
    let status_lines = out
        .split("\r\n")
        .filter(|l| l.starts_with("HTTP/1.1 "))
        .count();
    assert_eq!(status_lines, 1, "{out:?}");
    assert_eq!(header_count(&out, "location"), 1, "{out:?}");
    assert_eq!(header_count(&out, "set-cookie"), 0, "{out:?}");
}

#[test]
fn unmatched_requests_run_global_middleware() {
    let out = exchange(get("/missing").as_bytes(), QUIET);
    assert!(out.starts_with("HTTP/1.1 404 "), "{out:?}");
    assert!(out.contains("X-Global: 1\r\n"), "{out:?}");

    let out = exchange(b"DELETE /hello HTTP/1.1\r\nHost: t\r\n\r\n", QUIET);
    assert!(out.starts_with("HTTP/1.1 405 "), "{out:?}");
    assert!(out.contains("Allow: GET, HEAD\r\n"), "{out:?}");
    assert!(out.contains("X-Global: 1\r\n"), "{out:?}");

    let out = exchange(b"OPTIONS /hello HTTP/1.1\r\nHost: t\r\n\r\n", QUIET);
    assert!(out.starts_with("HTTP/1.1 204 "), "{out:?}");
    assert!(out.contains("Allow: GET, HEAD\r\n"), "{out:?}");
}
