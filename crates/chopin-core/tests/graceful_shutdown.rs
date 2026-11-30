// tests/graceful_shutdown.rs
//!
//! Graceful shutdown on SIGTERM, end to end: the signal is raised in this
//! process, where `Server::serve` installed its handler.
//!
//! Covered:
//!   - an idle keep-alive connection is closed right away
//!   - new connections are refused right away (the listener is closed rather
//!     than left with a backlog nobody accepts from)
//!   - a request in flight — an 8 MiB response the client has only begun to
//!     read — completes, then its connection closes
//!   - `serve()` returns once the last connection is done
//!
//! The shutdown ends this binary's server, so it holds this single test.

use chopin_core::{Context, Response, Router, Server};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::OnceLock;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const BIG_LEN: usize = 8 * 1024 * 1024;
static BIG: OnceLock<Vec<u8>> = OnceLock::new();

fn big_body() -> &'static [u8] {
    BIG.get_or_init(|| (0..BIG_LEN).map(|i| (i % 251) as u8).collect())
}

fn connect(addr: &SocketAddr) -> TcpStream {
    let s = TcpStream::connect(addr).expect("connect");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    s.set_nodelay(true).unwrap();
    s
}

/// Read until `buf` holds a complete response head; returns its length.
fn read_head(s: &mut TcpStream, buf: &mut Vec<u8>) -> usize {
    let mut tmp = [0u8; 16 * 1024];
    loop {
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            return p + 4;
        }
        let n = s.read(&mut tmp).expect("read response head");
        assert!(n > 0, "closed before the response head");
        buf.extend_from_slice(&tmp[..n]);
    }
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

#[test]
fn sigterm_drains_gracefully() {
    big_body();
    let addr: SocketAddr = TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .unwrap();
    let mut router = Router::new();
    router.get("/small", |_: Context| Response::text_static(b"ok"));
    router.get("/big", |_: Context| Response::text_static(big_body()));

    let (done_tx, done_rx) = mpsc::channel();
    let server = thread::spawn(move || {
        let result = Server::bind(&addr.to_string())
            .workers(2)
            .with_drain_timeout(Duration::from_secs(10))
            .serve(router);
        done_tx.send(()).ok();
        result
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect(addr).is_err() {
        assert!(Instant::now() < deadline, "server did not start");
        thread::sleep(Duration::from_millis(10));
    }

    // An idle keep-alive connection.
    let mut idle = connect(&addr);
    idle.write_all(b"GET /small HTTP/1.1\r\nHost: t\r\n\r\n")
        .unwrap();
    let mut buf = Vec::new();
    let head = read_head(&mut idle, &mut buf);
    while buf.len() < head + 2 {
        let mut tmp = [0u8; 64];
        let n = idle.read(&mut tmp).unwrap();
        assert!(n > 0);
        buf.extend_from_slice(&tmp[..n]);
    }
    assert!(buf.starts_with(b"HTTP/1.1 200 OK\r\n"));
    assert!(String::from_utf8_lossy(&buf).contains("Connection: keep-alive"));

    // A request in flight: a large response the client has only begun to
    // read (the rest is parked in the server, waiting for writability).
    let mut busy = connect(&addr);
    busy.write_all(b"GET /big HTTP/1.1\r\nHost: t\r\n\r\n")
        .unwrap();
    let mut body = Vec::new();
    let head = read_head(&mut busy, &mut body);
    body.drain(..head);
    thread::sleep(Duration::from_millis(100));

    unsafe {
        libc::kill(libc::getpid(), libc::SIGTERM);
    }
    let signalled = Instant::now();

    // The idle connection is closed at once (not after the idle timeout).
    assert!(closed(&mut idle), "idle connection got data");
    assert!(
        signalled.elapsed() < Duration::from_secs(2),
        "idle connection closed only after {:?}",
        signalled.elapsed()
    );

    // New connections are refused promptly.
    loop {
        match TcpStream::connect_timeout(&addr, Duration::from_millis(500)) {
            Err(e) => {
                assert_eq!(e.kind(), ErrorKind::ConnectionRefused, "{e}");
                break;
            }
            Ok(_) => {
                assert!(
                    signalled.elapsed() < Duration::from_secs(2),
                    "still accepting connections {:?} after SIGTERM",
                    signalled.elapsed()
                );
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    // The in-flight response completes, then the connection is closed.
    let mut tmp = vec![0u8; 256 * 1024];
    while body.len() < BIG_LEN {
        let n = busy.read(&mut tmp).expect("read the rest of the response");
        assert!(n > 0, "response cut off at {} bytes", body.len());
        body.extend_from_slice(&tmp[..n]);
    }
    assert!(body == big_body(), "response corrupted");
    assert!(closed(&mut busy), "connection left open after its response");

    // serve() returns once every connection is done.
    done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("serve() did not return after draining");
    server.join().unwrap().expect("serve() failed");
}
