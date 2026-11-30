//! TLS 1.2/1.3 termination via rustls (requires feature `tls`).
//!
//! The raw socket fd is kept for epoll/kqueue readiness; all plaintext I/O
//! goes through [`rustls::ServerConnection`].  Enable TLS on a server with
//! [`Server::with_tls`](crate::server::Server::with_tls) (PEM certificate
//! chain and private key; loaded into a [`TlsServerConfig`]), or use
//! [`Chopin::serve_tls`](crate::server::Chopin::serve_tls).
//!
//! ```rust,no_run
//! use chopin_core::{Context, Response, Router, Server};
//!
//! let mut router = Router::new();
//! router.get("/", |_ctx: Context| Response::text("hello over TLS"));
//! Server::bind("0.0.0.0:443")
//!     .with_tls("cert.pem", "key.pem")
//!     .unwrap()
//!     .serve(router)
//!     .unwrap();
//! ```
//!
//! Output is only reported as sent once rustls has written all of its
//! ciphertext to the socket ([`tls_flush`]), so a large response to a slow
//! client waits for writability instead of stalling inside rustls.
// src/tls.rs — TLS server support for chopin-core (feature = "tls")

use rustls::pki_types::CertificateDer;
use rustls::{ServerConfig, ServerConnection};
use std::io::{self, Read, Write};
use std::sync::Arc;

// ─── Server TLS Configuration ─────────────────────────────────────────────────

/// Shared TLS server configuration.
///
/// Created once at startup from PEM files and then cloned (cheaply) per worker
/// because it wraps an `Arc` internally.
#[derive(Clone)]
pub struct TlsServerConfig {
    inner: Arc<ServerConfig>,
}

impl TlsServerConfig {
    /// Load TLS configuration from PEM-encoded certificate and private key files.
    ///
    /// Supports certificate chains (multiple `BEGIN CERTIFICATE` blocks) and
    /// all key types supported by rustls (RSA PKCS#1, PKCS#8, EC).
    ///
    /// # Example
    ///
    /// ```rust,no_run
    /// use chopin_core::tls::TlsServerConfig;
    /// let cfg = TlsServerConfig::from_pem_files("cert.pem", "key.pem").unwrap();
    /// ```
    pub fn from_pem_files(cert_path: &str, key_path: &str) -> Result<Self, String> {
        let cert_pem = std::fs::read(cert_path)
            .map_err(|e| format!("Cannot read cert '{}': {}", cert_path, e))?;
        let key_pem = std::fs::read(key_path)
            .map_err(|e| format!("Cannot read key '{}': {}", key_path, e))?;

        // Parse certificate chain
        let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_pem.as_slice())
            .filter_map(|c| c.ok())
            .collect();
        if certs.is_empty() {
            return Err(format!("No certificates found in '{}'", cert_path));
        }

        // Parse private key (any supported format)
        let key = rustls_pemfile::private_key(&mut key_pem.as_slice())
            .map_err(|e| format!("Cannot parse key '{}': {}", key_path, e))?
            .ok_or_else(|| format!("No private key found in '{}'", key_path))?;

        // Use an explicit provider rather than `ServerConfig::builder()`: the
        // process-default lookup panics when zero or several rustls providers
        // are compiled in (feature unification with other crates can enable
        // aws-lc-rs alongside ring).
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| format!("TLS config error: {}", e))?
            .with_no_client_auth()
            .with_single_cert(certs, key)
            .map_err(|e| format!("TLS config error: {}", e))?;

        Ok(TlsServerConfig {
            inner: Arc::new(config),
        })
    }

    /// Create a new per-connection TLS session from this configuration.
    pub fn new_session(&self) -> Result<TlsSession, rustls::Error> {
        let conn = ServerConnection::new(Arc::clone(&self.inner))?;
        Ok(TlsSession { conn })
    }
}

// ─── Per-connection TLS Session ───────────────────────────────────────────────

/// Per-connection TLS state (one per accepted socket).
pub struct TlsSession {
    pub conn: ServerConnection,
}

// ─── Raw fd I/O adapters ──────────────────────────────────────────────────────

/// Zero-allocation `Read` impl that reads from a raw non-blocking fd.
struct FdReader(i32);

impl Read for FdReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = unsafe { libc::read(self.0, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }
}

/// Zero-allocation `Write` impl that writes to a raw non-blocking fd.
struct FdWriter(i32);

impl Write for FdWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = unsafe { libc::write(self.0, buf.as_ptr() as *const libc::c_void, buf.len()) };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

// ─── TLS I/O Helpers ──────────────────────────────────────────────────────────

/// Pull ciphertext from the socket fd into rustls, decrypt, and read plaintext
/// into `buf`.
///
/// Keeps reading ciphertext until `buf` is full or the socket would block, so
/// a short (`< buf.len()`) result means the socket is drained — the event loop
/// relies on that under edge-triggered readiness.  Handshake responses
/// produced while processing input are flushed immediately.
///
/// Returns the number of plaintext bytes written into `buf`, `Ok(0)` on EOF
/// (TLS close_notify or TCP close), or `WouldBlock` if no plaintext is
/// available yet (e.g. mid-handshake).
pub fn tls_read(fd: i32, session: &mut TlsSession, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    let mut socket_eof = false;
    loop {
        // Hand out plaintext that is already decrypted.
        while filled < buf.len() {
            match session.conn.reader().read(&mut buf[filled..]) {
                Ok(0) => return Ok(filled), // close_notify: clean TLS EOF
                Ok(n) => filled += n,
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                // TCP closed without close_notify: treat as EOF.
                Err(ref e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(filled),
                Err(e) => return Err(e),
            }
        }
        if filled == buf.len() || socket_eof {
            return Ok(filled);
        }

        // Need more ciphertext.
        match session.conn.read_tls(&mut FdReader(fd)) {
            Ok(0) => socket_eof = true,
            Ok(_) => {}
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                return if filled > 0 {
                    Ok(filled)
                } else {
                    Err(io::ErrorKind::WouldBlock.into())
                };
            }
            Err(e) => return Err(e),
        }

        // Decrypt and validate the newly received TLS records.
        if let Err(e) = session.conn.process_new_packets() {
            // Try to tell the peer why (alert), then fail the connection.
            let _ = tls_flush_pending(fd, session);
            return Err(io::Error::new(io::ErrorKind::InvalidData, e.to_string()));
        }
        // Send handshake messages (ServerHello, ...) without waiting for the
        // next event: the client will not send anything until it gets them.
        if session.conn.wants_write() {
            tls_flush_pending(fd, session)?;
        }
    }
}

/// Write the ciphertext rustls has buffered to the socket until it is all
/// written (`Ok(true)`) or the socket would block (`Ok(false)` — ciphertext
/// is still pending, and the caller must wait for writability before
/// reporting its output as sent).
pub fn tls_flush(fd: i32, session: &mut TlsSession) -> io::Result<bool> {
    while session.conn.wants_write() {
        match session.conn.write_tls(&mut FdWriter(fd)) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(_) => {}
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

/// Hand `data` to rustls, flushing ciphertext to the socket whenever rustls'
/// send buffer is full (it refuses plaintext beyond its buffer limit).
/// Returns how much of `data` was accepted and whether the socket would
/// block — then less than all of `data` may have been accepted, and some
/// ciphertext may still be pending.
fn feed_plaintext(fd: i32, session: &mut TlsSession, data: &[u8]) -> io::Result<(usize, bool)> {
    let mut done = 0;
    while done < data.len() {
        let n = session.conn.writer().write(&data[done..])?;
        if n > 0 {
            done += n;
            continue;
        }
        // Buffer full: make room.  No progress at all means the socket is
        // full (or rustls cannot take data now); report it as blocked.
        let pending_before = session.conn.wants_write();
        if !tls_flush(fd, session)? || !pending_before {
            return Ok((done, true));
        }
    }
    Ok((done, false))
}

/// Encrypt `buf` and flush ciphertext to the socket fd.
///
/// Returns the number of plaintext bytes consumed from `buf` — `0` only
/// when the socket would block.  Ciphertext may remain buffered in rustls
/// when the socket is full: check [`wants_write`] (and wait for writability)
/// before treating the output as sent.
pub fn tls_write(fd: i32, session: &mut TlsSession, buf: &[u8]) -> io::Result<usize> {
    tls_writev(fd, session, &[buf])
}

/// Write multiple non-contiguous plaintext slices through TLS in a single
/// logical operation (replaces `writev` for TLS connections).  Same contract
/// as [`tls_write`]; the slices are consumed in order.
pub fn tls_writev(fd: i32, session: &mut TlsSession, slices: &[&[u8]]) -> io::Result<usize> {
    let mut total = 0usize;
    for slice in slices {
        let (n, blocked) = feed_plaintext(fd, session, slice)?;
        total += n;
        if blocked {
            return Ok(total);
        }
    }
    // Push out what can be sent now; the rest stays pending in rustls.
    tls_flush(fd, session)?;
    Ok(total)
}

/// Flush any pending TLS output (server hello, application data) to the socket.
///
/// Safe to call after every handshake step and write; it is a no-op if there
/// is nothing to send.  Stops when the socket would block (see [`tls_flush`]
/// to learn whether everything was written).
pub fn tls_flush_pending(fd: i32, session: &mut TlsSession) -> io::Result<()> {
    tls_flush(fd, session).map(|_| ())
}

/// Read a file range and encrypt/send it through a TLS session — the
/// fallback for `Body::File` when TLS is active (kernel `sendfile()` cannot
/// encrypt).  Reads at most one TLS record's worth at a time and only as
/// much as rustls accepts, so a body of any size streams through rustls'
/// bounded buffer.
///
/// Returns the number of plaintext bytes sent (`0` only when the socket
/// would block), advancing `offset`.  Fails with `UnexpectedEof` when the
/// file ends before `remaining` bytes.
pub fn tls_sendfile(
    socket_fd: i32,
    session: &mut TlsSession,
    file_fd: i32,
    offset: &mut u64,
    remaining: u64,
) -> io::Result<u64> {
    const CHUNK: usize = 16 * 1024; // one TLS record
    let mut chunk_buf = [0u8; CHUNK];
    let mut sent: u64 = 0;

    while sent < remaining {
        let to_read = ((remaining - sent) as usize).min(CHUNK);
        let n = unsafe {
            libc::pread(
                file_fd,
                chunk_buf.as_mut_ptr() as *mut libc::c_void,
                to_read,
                *offset as libc::off_t,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            // The file is shorter than the response promised.
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        // Whatever rustls does not accept now is read again next time.
        let (accepted, blocked) = feed_plaintext(socket_fd, session, &chunk_buf[..n as usize])?;
        *offset += accepted as u64;
        sent += accepted as u64;
        if blocked {
            return Ok(sent);
        }
    }
    tls_flush(socket_fd, session)?;
    Ok(sent)
}

/// Returns `true` once the TLS handshake has completed and application data
/// can be exchanged.
#[inline(always)]
pub fn is_handshake_complete(session: &TlsSession) -> bool {
    !session.conn.is_handshaking()
}

/// Returns `true` if rustls has pending ciphertext that must be flushed to
/// the socket before we can receive more data.
#[inline(always)]
pub fn wants_write(session: &TlsSession) -> bool {
    session.conn.wants_write()
}
