// tests/large_requests_tls.rs
//!
//! Large requests over TLS (feature `tls`): TLS reads fill the read buffer
//! through `tls::tls_read`, so the buffer growth, the size limit and the
//! lingering close after a 413 are exercised through rustls as well.
//! Single-worker server with `max_request_size` = 2 MiB and a self-signed
//! certificate for `localhost`; the client is rustls.
#![cfg(feature = "tls")]

use chopin_core::{Context, Response, Router, Server};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const LIMIT: usize = 2 * 1024 * 1024;

// Throwaway self-signed P-256 certificate for `localhost` / 127.0.0.1, valid
// until 2126, used only by this test.  Not a secret.
const CERT_PEM: &str = "-----BEGIN CERTIFICATE-----
MIIBwDCCAWWgAwIBAgIULLnazU/yS6V7vd8JSfM3BKtBHq8wCgYIKoZIzj0EAwIw
FDESMBAGA1UEAwwJbG9jYWxob3N0MCAXDTI2MTEyNzExMjcwMFoYDzIxMjYxMTAz
MTEyNzAwWjAUMRIwEAYDVQQDDAlsb2NhbGhvc3QwWTATBgcqhkjOPQIBBggqhkjO
PQMBBwNCAATpYiv7GZ6ui13j8K/ZlrD1OzPp8MCHfndt2o/jeu8652zzR0+F6j6h
Btpk9+dtBMBQYrOtZonPEOe6EjOEfWkqo4GSMIGPMB0GA1UdDgQWBBS9YYjUL/TZ
s77hDDkEPdRnmu0/ljAfBgNVHSMEGDAWgBS9YYjUL/TZs77hDDkEPdRnmu0/ljAa
BgNVHREEEzARgglsb2NhbGhvc3SHBH8AAAEwDAYDVR0TAQH/BAIwADAOBgNVHQ8B
Af8EBAMCB4AwEwYDVR0lBAwwCgYIKwYBBQUHAwEwCgYIKoZIzj0EAwIDSQAwRgIh
AJifJDjMl7wOeZC4Q0ExV8mqTtn5vUJc0X9pyHu4LLo5AiEA4+qlScL7SReI4GP3
F6Y+dApdo2GZKwWbxH22Q1hhO+c=
-----END CERTIFICATE-----
";
const KEY_PEM: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgbRxpWRrcxvksgRqh
xnryhrWTUFV9a9QXmBvh0Qt5+VihRANCAATpYiv7GZ6ui13j8K/ZlrD1OzPp8MCH
fndt2o/jeu8652zzR0+F6j6hBtpk9+dtBMBQYrOtZonPEOe6EjOEfWkq
-----END PRIVATE KEY-----
";

static ADDR: OnceLock<String> = OnceLock::new();
static BIG: OnceLock<Vec<u8>> = OnceLock::new();
static FILE_PATH: OnceLock<std::path::PathBuf> = OnceLock::new();

/// Larger than rustls' send buffer and the socket buffers together, so a
/// client that reads slowly makes the server park TLS output.
const BIG_LEN: usize = 8 * 1024 * 1024;
/// Served with `Response::sendfile` (read + encrypt fallback under TLS).
const FILE_LEN: usize = 3 * 1024 * 1024 + 123;

fn big_body() -> &'static [u8] {
    BIG.get_or_init(|| pattern(BIG_LEN, 7))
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

fn addr() -> &'static str {
    ADDR.get_or_init(|| {
        let port = TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .expect("pick a free port")
            .port();
        let addr = format!("127.0.0.1:{port}");

        let dir = std::env::temp_dir();
        let pid = std::process::id();
        let cert = dir.join(format!("chopin-large-requests-tls-{pid}.crt"));
        let key = dir.join(format!("chopin-large-requests-tls-{pid}.key"));
        std::fs::write(&cert, CERT_PEM).unwrap();
        std::fs::write(&key, KEY_PEM).unwrap();

        let mut router = Router::new();
        router.post("/echo", |ctx: Context| {
            Response::text(echo_of(ctx.req.body))
        });
        router.get("/small", |_: Context| Response::text_static(b"ok"));
        big_body();
        router.get("/big", |_: Context| Response::text_static(big_body()));
        let file = dir.join(format!("chopin-large-requests-tls-{pid}.bin"));
        std::fs::write(&file, pattern(FILE_LEN, 9)).unwrap();
        FILE_PATH.set(file).unwrap();
        router.get("/file", |_: Context| {
            let f = std::fs::File::open(FILE_PATH.get().unwrap()).expect("open fixture");
            Response::sendfile(
                std::os::fd::IntoRawFd::into_raw_fd(f),
                0,
                FILE_LEN as u64,
                "application/octet-stream",
            )
        });

        let server = Server::bind(&addr)
            .workers(1)
            .with_max_request_size(LIMIT)
            .with_tls(cert.to_str().unwrap(), key.to_str().unwrap())
            .expect("load test certificate");
        thread::spawn(move || server.serve(router).unwrap());

        let deadline = Instant::now() + Duration::from_secs(10);
        while TcpStream::connect(&addr).is_err() {
            assert!(Instant::now() < deadline, "server did not start");
            thread::sleep(Duration::from_millis(10));
        }
        addr
    })
}

fn client_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let mut roots = rustls::RootCertStore::empty();
            for cert in rustls_pemfile::certs(&mut CERT_PEM.as_bytes()) {
                roots.add(cert.unwrap()).unwrap();
            }
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            Arc::new(
                rustls::ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .unwrap()
                    .with_root_certificates(roots)
                    .with_no_client_auth(),
            )
        })
        .clone()
}

struct Client {
    s: rustls::StreamOwned<rustls::ClientConnection, TcpStream>,
    buf: Vec<u8>,
}

impl Client {
    fn connect() -> Self {
        let tcp = TcpStream::connect(addr()).expect("connect");
        tcp.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        tcp.set_write_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        tcp.set_nodelay(true).unwrap();
        let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let conn = rustls::ClientConnection::new(client_config(), name).unwrap();
        Client {
            s: rustls::StreamOwned::new(conn, tcp),
            buf: Vec::new(),
        }
    }

    fn send(&mut self, data: &[u8]) {
        self.s.write_all(data).expect("send request");
        self.s.flush().unwrap();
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
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof
                ) =>
            {
                false
            }
            Err(e) => panic!("read failed (server stalled?): {e}"),
        }
    }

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
}

fn post(body: &[u8]) -> Vec<u8> {
    let mut req = format!(
        "POST /echo HTTP/1.1\r\nHost: t\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    req.extend_from_slice(body);
    req
}

#[test]
fn large_bodies_over_tls() {
    let mut c = Client::connect();
    for (len, salt) in [(70_000, 1), (1_500_000, 2), (100, 3)] {
        let body = pattern(len, salt);
        c.send(&post(&body));
        c.expect_echo(&body, &format!("{len}-byte body over TLS"));
    }

    // 1 MB chunked, one TLS record per chunk, then a pipelined request.
    let body = pattern(1_000_000, 4);
    c.send(b"POST /echo HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n");
    for (i, part) in body.chunks(3000).enumerate() {
        let mut chunk = format!("{:x}\r\n", part.len()).into_bytes();
        chunk.extend_from_slice(part);
        chunk.extend_from_slice(b"\r\n");
        if i % 2 == 0 {
            c.send(&chunk);
        } else {
            // Split a chunk across two records.
            c.send(&chunk[..chunk.len() / 2]);
            c.send(&chunk[chunk.len() / 2..]);
        }
    }
    let mut tail = b"0\r\n\r\n".to_vec();
    tail.extend_from_slice(b"GET /small HTTP/1.1\r\nHost: t\r\n\r\n");
    c.send(&tail);
    c.expect_echo(&body, "1 MB chunked body over TLS");
    let (status, _, got) = c.read_response();
    assert_eq!((status, &got[..]), (200, &b"ok"[..]));
}

#[test]
fn still_uploading_tls_client_receives_413() {
    const UPLOAD: usize = 8 * 1024 * 1024;
    let mut req =
        format!("POST /echo HTTP/1.1\r\nHost: t\r\nContent-Length: {UPLOAD}\r\n\r\n").into_bytes();
    req.extend(vec![b'x'; UPLOAD]);

    let mut c = Client::connect();
    c.send(&req);
    while c.fill() {}
    let text = String::from_utf8_lossy(&c.buf);
    assert!(text.starts_with("HTTP/1.1 413 "), "got {text:?}");
    assert_eq!(text.matches("HTTP/1.1 ").count(), 1, "got {text:?}");

    // Over the limit only by its (chunked) body: rejected mid-upload.
    let mut req = b"POST /echo HTTP/1.1\r\nHost: t\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
    for part in pattern(UPLOAD, 5).chunks(16 * 1024) {
        req.extend(format!("{:x}\r\n", part.len()).into_bytes());
        req.extend_from_slice(part);
        req.extend_from_slice(b"\r\n");
    }
    req.extend_from_slice(b"0\r\n\r\n");
    let mut c = Client::connect();
    c.send(&req);
    while c.fill() {}
    let text = String::from_utf8_lossy(&c.buf);
    assert!(text.starts_with("HTTP/1.1 413 "), "got {text:?}");
}

#[test]
fn large_response_to_slow_tls_reader_arrives_complete() {
    let mut c = Client::connect();
    c.send(b"GET /big HTTP/1.1\r\nHost: t\r\n\r\n");
    // Let the server fill the socket and rustls' buffer, then read slowly:
    // the rest of the response is parked as TLS records the socket could
    // not take yet, and must still go out.
    thread::sleep(Duration::from_millis(300));
    let head_end = loop {
        if let Some(p) = c.buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
        assert!(c.fill(), "connection closed before the response head");
    };
    let head = String::from_utf8(c.buf.drain(..head_end).collect()).unwrap();
    assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
    // Small reads with pauses keep the socket full, so the server's last
    // records are still queued in rustls when all plaintext has been handed
    // over — they must be sent anyway.
    let mut tmp = [0u8; 16 * 1024];
    while c.buf.len() < BIG_LEN {
        let n = match c.s.read(&mut tmp) {
            Ok(n) => n,
            Err(e) => panic!(
                "response stalled at {} of {BIG_LEN} bytes: {e}",
                c.buf.len()
            ),
        };
        assert!(
            n > 0,
            "response cut off at {} of {BIG_LEN} bytes",
            c.buf.len()
        );
        c.buf.extend_from_slice(&tmp[..n]);
        thread::sleep(Duration::from_micros(500));
    }
    assert_eq!(c.buf.len(), BIG_LEN, "extra bytes after the response");
    assert!(c.buf == big_body(), "response corrupted");
    c.buf.clear();

    // The connection is still usable.
    c.send(b"GET /small HTTP/1.1\r\nHost: t\r\n\r\n");
    let (status, _, got) = c.read_response();
    assert_eq!((status, &got[..]), (200, &b"ok"[..]));
}

#[test]
fn large_file_body_over_tls() {
    let mut c = Client::connect();
    for _ in 0..2 {
        c.send(b"GET /file HTTP/1.1\r\nHost: t\r\n\r\n");
        thread::sleep(Duration::from_millis(100));
        let (status, head, body) = c.read_response();
        assert_eq!(status, 200, "{head}");
        assert_eq!(body.len(), FILE_LEN);
        assert!(body == pattern(FILE_LEN, 9), "file body corrupted");
    }
}
