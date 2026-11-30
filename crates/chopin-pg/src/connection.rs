//! PostgreSQL connection with poll-based non-blocking I/O.
//!
//! Designed for integration with a thread-per-core event loop. The socket is set
//! to **non-blocking mode** at connect time; all reads and writes go through
//! `try_fill_read_buf` / `try_flush_write_buf` which return `WouldBlock` when
//! the socket is not ready. Higher-level methods use `poll_read` / `poll_write`
//! with a configurable timeout so the caller can integrate with epoll/kqueue.
//!
//! Features:
//! - **Non-blocking I/O** with application-level timeouts
//! - SCRAM-SHA-256 and cleartext authentication
//! - Extended Query Protocol with implicit statement caching
//! - Transaction support with safe closure-based API
//! - COPY IN (writer) and COPY OUT (reader)
//! - LISTEN/NOTIFY with notification buffering
//! - Proper affected row count from CommandComplete
//! - Raw socket fd accessor for event-loop registration

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::auth::ScramClient;
use crate::codec;
use crate::error::{PgError, PgResult};
use crate::protocol::*;
use crate::row::Row;
use crate::statement::{CacheStats, PreparedStatement, StatementCache};
#[cfg(feature = "tls")]
use crate::tls;
use crate::types::{self, PgValue, ToSql};

/// Default I/O timeout for poll operations (5 seconds).
const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Default bound on establishing a connection: TCP connect, TLS handshake,
/// startup and authentication together (10 seconds).
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

// ─── SecretString ─────────────────────────────────────────────

/// A `String` wrapper that zeroes its memory when dropped.
///
/// Uses `std::ptr::write_volatile` to prevent the compiler from optimising
/// away the zero-fill before the allocator reclaims the bytes.  This
/// limits credential exposure through core dumps, `/proc/self/mem`, and
/// page-file leaks.
#[derive(Clone)]
pub struct SecretString(String);

impl SecretString {
    /// Wrap a string value.
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    /// Borrow the contained string slice.
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        // SAFETY: we own the allocation and will never read it again.
        // write_volatile prevents the optimizer from eliding the zeroing.
        let bytes = unsafe { self.0.as_mut_vec() };
        for b in bytes.iter_mut() {
            unsafe { std::ptr::write_volatile(b as *mut u8, 0) };
        }
    }
}

impl From<&str> for SecretString {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl From<String> for SecretString {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl std::fmt::Debug for SecretString {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretString(***)")
    }
}

impl PartialEq<&str> for SecretString {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<str> for SecretString {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq for SecretString {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

// ─── Stream Abstraction ──────────────────────────────────────

/// Unified stream type supporting TCP, Unix domain sockets, and TLS.
enum PgStream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
    #[cfg(feature = "tls")]
    Tls(Box<tls::TlsStream>),
}

impl Read for PgStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            PgStream::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            PgStream::Unix(s) => s.read(buf),
            #[cfg(feature = "tls")]
            PgStream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for PgStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            PgStream::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            PgStream::Unix(s) => s.write(buf),
            #[cfg(feature = "tls")]
            PgStream::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            PgStream::Tcp(s) => s.flush(),
            #[cfg(unix)]
            PgStream::Unix(s) => s.flush(),
            #[cfg(feature = "tls")]
            PgStream::Tls(s) => s.flush(),
        }
    }

    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        match self {
            PgStream::Tcp(s) => s.write_all(buf),
            #[cfg(unix)]
            PgStream::Unix(s) => s.write_all(buf),
            #[cfg(feature = "tls")]
            PgStream::Tls(s) => s.write_all(buf),
        }
    }
}

impl PgStream {
    fn set_nonblocking(&self, nonblocking: bool) -> std::io::Result<()> {
        match self {
            PgStream::Tcp(s) => s.set_nonblocking(nonblocking),
            #[cfg(unix)]
            PgStream::Unix(s) => s.set_nonblocking(nonblocking),
            #[cfg(feature = "tls")]
            PgStream::Tls(s) => s.set_nonblocking(nonblocking),
        }
    }

    #[cfg(unix)]
    fn as_raw_fd(&self) -> std::os::unix::io::RawFd {
        match self {
            PgStream::Tcp(s) => s.as_raw_fd(),
            PgStream::Unix(s) => s.as_raw_fd(),
            #[cfg(feature = "tls")]
            PgStream::Tls(s) => s.as_raw_fd(),
        }
    }

    /// Get the SHA-256 hash of the server's TLS certificate for channel binding.
    /// Returns `None` if the connection is not TLS or no cert is available.
    #[cfg(feature = "tls")]
    fn tls_server_cert_hash(&self) -> Option<Vec<u8>> {
        match self {
            PgStream::Tls(s) => s.server_cert_hash(),
            _ => None,
        }
    }
}

/// Connection configuration.
#[derive(Debug, Clone)]
pub struct PgConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    /// Password stored in a zeroing wrapper — never appears in `Debug` output.
    pub password: SecretString,
    pub database: String,
    /// Optional Unix domain socket directory.
    /// When set, connect via `<socket_dir>/.s.PGSQL.<port>` instead of TCP.
    pub socket_dir: Option<String>,
    /// Optional `application_name` sent during startup.
    /// Visible in `pg_stat_activity.application_name` for observability.
    pub application_name: Option<String>,
    /// Initial read buffer size in bytes.  The buffer grows dynamically as
    /// needed; this only controls the initial allocation. Default: 64 KiB.
    pub read_buf_size: usize,
    /// Initial write buffer size in bytes. Default: 64 KiB.
    pub write_buf_size: usize,
    /// Upper bound on establishing a connection — resolving and connecting
    /// to every address of `host` in turn, the TLS handshake, startup and
    /// authentication — after which [`PgConnection::connect`] fails with
    /// [`PgError::Timeout`].  `None` disables the overall deadline (each
    /// read of the handshake is then still bounded by the I/O timeout).
    /// Default: 10 seconds; URL parameter `connect_timeout` (seconds, `0` =
    /// no deadline).
    pub connect_timeout: Option<Duration>,
    /// SSL/TLS mode. Only effective when the `tls` feature is enabled.
    /// Default: `Prefer` (try TLS, fall back to plaintext).
    #[cfg(feature = "tls")]
    pub ssl_mode: tls::SslMode,
    /// Path to a PEM file containing one or more root CA certificates.
    ///
    /// Use this to trust a private CA, such as the
    /// [AWS RDS CA bundle](https://truststore.pki.rds.amazonaws.com/global/global-bundle.pem).
    /// When set, these certs replace the default Mozilla WebPKI root store.
    /// Only effective when the `tls` feature is enabled.
    #[cfg(feature = "tls")]
    pub ssl_root_cert: Option<String>,
}

impl PgConfig {
    pub fn new(host: &str, port: u16, user: &str, password: &str, database: &str) -> Self {
        Self {
            host: host.to_string(),
            port,
            user: user.to_string(),
            password: SecretString::new(password),
            database: database.to_string(),
            socket_dir: None,
            application_name: None,
            read_buf_size: 64 * 1024,
            write_buf_size: 64 * 1024,
            connect_timeout: Some(DEFAULT_CONNECT_TIMEOUT),
            #[cfg(feature = "tls")]
            ssl_mode: tls::SslMode::default(),
            #[cfg(feature = "tls")]
            ssl_root_cert: None,
        }
    }

    /// Bound the whole connection establishment (see
    /// [`connect_timeout`](Self::connect_timeout)); `None` disables it.
    pub fn with_connect_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Set a Unix domain socket directory for the connection.
    /// The actual socket path will be `<dir>/.s.PGSQL.<port>`.
    pub fn with_socket_dir(mut self, dir: &str) -> Self {
        self.socket_dir = Some(dir.to_string());
        self
    }

    /// Set `application_name` to identify this connection in `pg_stat_activity`.
    pub fn with_application_name(mut self, name: &str) -> Self {
        self.application_name = Some(name.to_string());
        self
    }

    /// Set the initial read and write buffer sizes (bytes).
    ///
    /// Buffers grow automatically as needed; this controls only the initial
    /// allocation size. Both values are clamped to a minimum of 8 KiB.
    pub fn with_buf_sizes(mut self, read_buf_size: usize, write_buf_size: usize) -> Self {
        self.read_buf_size = read_buf_size.max(8 * 1024);
        self.write_buf_size = write_buf_size.max(8 * 1024);
        self
    }

    /// Set the SSL/TLS mode for the connection.
    #[cfg(feature = "tls")]
    pub fn with_ssl_mode(mut self, mode: tls::SslMode) -> Self {
        self.ssl_mode = mode;
        self
    }

    /// Set the path to a PEM file of root CA certificates.
    ///
    /// Required for connecting to AWS RDS (and other servers backed by a
    /// private CA). Download the bundle from:
    /// <https://truststore.pki.rds.amazonaws.com/global/global-bundle.pem>
    ///
    /// # Example
    /// ```ignore
    /// let config = PgConfig::new("mydb.cluster-xyz.us-east-1.rds.amazonaws.com", 5432, "user", "pass", "mydb")
    ///     .with_ssl_mode(SslMode::VerifyFull)
    ///     .with_ssl_root_cert("/etc/ssl/certs/aws-rds-bundle.pem");
    /// ```
    #[cfg(feature = "tls")]
    pub fn with_ssl_root_cert(mut self, path: &str) -> Self {
        self.ssl_root_cert = Some(path.to_string());
        self
    }

    /// Parse from a connection string: `postgres://user:pass@host:port/db`
    ///
    /// For Unix domain sockets, use a path as the host:
    /// `postgres://user:pass@%2Fvar%2Frun%2Fpostgresql/db`  (URL-encoded slashes)
    /// or `postgres://user:pass@/db?host=/var/run/postgresql`
    ///
    /// IPv6 addresses must use bracket notation: `postgres://user:pass@[::1]:5432/db`
    ///
    /// Passwords containing `@` or `:` must be percent-encoded.  Percent-
    /// encoded and raw non-ASCII characters are decoded as UTF-8 (a
    /// component that is not valid UTF-8 after decoding is an error).
    ///
    /// Query parameters: `host` (Unix socket directory), `application_name`,
    /// `connect_timeout` (seconds; `0` = no deadline), `sslmode` and
    /// `sslrootcert`.  `sslmode` accepts the libpq values `disable`,
    /// `allow`, `prefer`, `require`, `verify-ca` and `verify-full`; any
    /// other value is an error.  Without the `tls` feature, `require`,
    /// `verify-ca` and `verify-full` are errors (instead of silently
    /// connecting without TLS), and `allow` / `prefer` connect in plaintext.
    /// With it, `allow` behaves like `prefer` (TLS first).
    pub fn from_url(url: &str) -> PgResult<Self> {
        let url = url
            .strip_prefix("postgres://")
            .or_else(|| url.strip_prefix("postgresql://"))
            .ok_or_else(|| PgError::Protocol("Invalid URL scheme".to_string()))?;

        // Use rsplit_once so that passwords containing '@' (percent-encoded as %40
        // or literal '@') are handled correctly — the last '@' separates
        // userinfo from host.
        let (userpass, hostdb) = url
            .rsplit_once('@')
            .ok_or_else(|| PgError::Protocol("Missing @ in URL".to_string()))?;

        // Split user:password on the FIRST ':' only so passwords containing
        // ':' (percent-encoded) are preserved intact.
        let (user, password) = userpass.split_once(':').unwrap_or((userpass, ""));

        // Check for ?host= query parameter (Unix socket)
        let (hostdb_part, query_part) = hostdb.split_once('?').unwrap_or((hostdb, ""));

        let (hostport, database) = hostdb_part
            .split_once('/')
            .ok_or_else(|| PgError::Protocol("Missing database in URL".to_string()))?;

        // Parse query params for socket dir, sslmode, and sslrootcert
        let mut socket_dir: Option<String> = None;
        let mut application_name: Option<String> = None;
        let mut connect_timeout = Some(DEFAULT_CONNECT_TIMEOUT);
        #[cfg(feature = "tls")]
        let mut ssl_mode = tls::SslMode::default();
        #[cfg(feature = "tls")]
        let mut ssl_root_cert: Option<String> = None;
        if !query_part.is_empty() {
            for param in query_part.split('&') {
                if let Some(value) = param.strip_prefix("host=") {
                    let value = percent_decode(value)?;
                    if value.starts_with('/') {
                        socket_dir = Some(value);
                    }
                }
                if let Some(value) = param.strip_prefix("application_name=") {
                    application_name = Some(percent_decode(value)?);
                }
                if let Some(value) = param.strip_prefix("connect_timeout=") {
                    let secs: u64 = percent_decode(value)?.trim().parse().map_err(|_| {
                        PgError::Protocol(format!("invalid connect_timeout {:?} in URL", value))
                    })?;
                    connect_timeout = (secs > 0).then(|| Duration::from_secs(secs));
                }
                if let Some(value) = param.strip_prefix("sslmode=") {
                    let value = percent_decode(value)?;
                    #[cfg(feature = "tls")]
                    {
                        ssl_mode = tls::SslMode::parse(&value).ok_or_else(|| {
                            PgError::Protocol(format!("invalid sslmode {:?} in URL", value))
                        })?;
                    }
                    #[cfg(not(feature = "tls"))]
                    match value.as_str() {
                        "disable" | "allow" | "prefer" => {}
                        "require" | "verify-ca" | "verify_ca" | "verify-full" | "verify_full" => {
                            return Err(PgError::Protocol(format!(
                                "sslmode={} requires TLS, but chopin-pg was built without \
                                 the `tls` feature",
                                value
                            )));
                        }
                        _ => {
                            return Err(PgError::Protocol(format!(
                                "invalid sslmode {:?} in URL",
                                value
                            )));
                        }
                    }
                }
                #[cfg(feature = "tls")]
                if let Some(value) = param.strip_prefix("sslrootcert=") {
                    ssl_root_cert = Some(percent_decode(value)?);
                }
            }
        }

        // Decode percent-encoded host (e.g., %2Fvar%2Frun -> /var/run)
        let decoded_host = percent_decode(hostport)?;
        let is_unix_path = decoded_host.starts_with('/');
        if is_unix_path {
            socket_dir = Some(decoded_host);
        }

        let (host, port) = if socket_dir.is_some() {
            // Unix socket — host is irrelevant, use default port
            let port_str = if hostport.is_empty() || is_unix_path {
                "5432"
            } else {
                hostport.rsplit_once(':').map(|(_, p)| p).unwrap_or("5432")
            };
            let port: u16 = port_str
                .parse()
                .map_err(|_| PgError::Protocol("Invalid port".to_string()))?;
            ("localhost".to_string(), port)
        } else {
            // Handle IPv6 bracket notation: [::1]:5432 or [::1]
            let (h, port_str) = if hostport.starts_with('[') {
                let bracket_end = hostport.find(']').ok_or_else(|| {
                    PgError::Protocol("Unterminated IPv6 address in URL".to_string())
                })?;
                let addr = &hostport[1..bracket_end];
                let rest = &hostport[bracket_end + 1..];
                let p = rest.strip_prefix(':').unwrap_or("5432");
                (addr, p)
            } else {
                let (h, p) = hostport.split_once(':').unwrap_or((hostport, "5432"));
                (h, p)
            };
            let port: u16 = port_str
                .parse()
                .map_err(|_| PgError::Protocol("Invalid port".to_string()))?;
            (h.to_string(), port)
        };

        Ok(Self {
            host,
            port,
            user: percent_decode(user)?,
            password: SecretString::new(percent_decode(password)?),
            database: percent_decode(database)?,
            socket_dir,
            application_name,
            read_buf_size: 64 * 1024,
            write_buf_size: 64 * 1024,
            connect_timeout,
            #[cfg(feature = "tls")]
            ssl_mode,
            #[cfg(feature = "tls")]
            ssl_root_cert,
        })
    }
}

/// Quote `ident` as an SQL identifier: wrap it in double quotes and double
/// every embedded double quote, so the server always parses it as exactly
/// one identifier with exactly this spelling (case preserved, no keyword or
/// SQL interpretation).
///
/// Fails for an empty identifier or one containing a NUL byte, neither of
/// which PostgreSQL can represent.
///
/// ```
/// use chopin_pg::quote_ident;
/// assert_eq!(quote_ident("orders").unwrap(), r#""orders""#);
/// assert_eq!(quote_ident(r#"a"; DROP TABLE t; --"#).unwrap(), r#""a""; DROP TABLE t; --""#);
/// assert!(quote_ident("a\0b").is_err());
/// ```
pub fn quote_ident(ident: &str) -> PgResult<String> {
    if ident.is_empty() {
        return Err(PgError::Protocol(
            "invalid SQL identifier: must not be empty".to_string(),
        ));
    }
    if ident.contains('\0') {
        return Err(PgError::Protocol(
            "invalid SQL identifier: must not contain a NUL byte".to_string(),
        ));
    }
    let mut quoted = String::with_capacity(ident.len() + 2);
    quoted.push('"');
    for c in ident.chars() {
        if c == '"' {
            quoted.push('"');
        }
        quoted.push(c);
    }
    quoted.push('"');
    Ok(quoted)
}

/// Percent-decode a URL component: `%XX` escapes become the byte `0xXX`
/// (a `%` not followed by two hex digits is kept literally), and the
/// resulting bytes — together with any raw non-ASCII characters — must form
/// valid UTF-8.
fn percent_decode(input: &str) -> PgResult<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_digit(bytes[i + 1]), hex_digit(bytes[i + 2]))
        {
            out.push(hi << 4 | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    // The message must not echo the input: it may be a password.
    String::from_utf8(out).map_err(|_| {
        PgError::Protocol(
            "connection URL component is not valid UTF-8 after percent-decoding".to_string(),
        )
    })
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Time left until `deadline`, or [`PgError::Timeout`] once it has passed.
fn time_left(deadline: Instant) -> PgResult<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Err(PgError::Timeout)
    } else {
        Ok(left)
    }
}

/// Connect to `host:port`, trying every address it resolves to in turn
/// (e.g. both `::1` and `127.0.0.1` for `localhost`), each attempt bounded
/// by what is left until `deadline`.
///
/// (Name resolution itself uses the system resolver and cannot be
/// interrupted.)
fn connect_tcp(host: &str, port: u16, deadline: Option<Instant>) -> PgResult<TcpStream> {
    let addrs = (host, port).to_socket_addrs().map_err(PgError::Io)?;
    let mut last_err = None;
    for addr in addrs {
        let attempt = match deadline {
            None => TcpStream::connect(addr),
            Some(deadline) => TcpStream::connect_timeout(&addr, time_left(deadline)?),
        };
        match attempt {
            Ok(tcp) => {
                // Disable Nagle's algorithm for lower latency.
                let _ = tcp.set_nodelay(true);
                return Ok(tcp);
            }
            Err(e) => last_err = Some(e),
        }
    }
    Err(match last_err {
        Some(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) =>
        {
            PgError::Timeout
        }
        Some(e) => PgError::Io(e),
        None => PgError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("host {:?} did not resolve to any address", host),
        )),
    })
}

/// Open the transport to the server: a Unix socket, or TCP (with TLS when
/// configured), within `deadline`.
fn open_stream(config: &PgConfig, deadline: Option<Instant>) -> PgResult<PgStream> {
    if let Some(ref socket_dir) = config.socket_dir {
        #[cfg(unix)]
        {
            let socket_path = format!("{}/.s.PGSQL.{}", socket_dir, config.port);
            let unix_stream = UnixStream::connect(&socket_path).map_err(PgError::Io)?;
            return Ok(PgStream::Unix(unix_stream));
        }
        #[cfg(not(unix))]
        {
            let _ = socket_dir;
            return Err(PgError::Protocol(
                "Unix domain sockets are not supported on this platform".to_string(),
            ));
        }
    }

    let tcp = connect_tcp(&config.host, config.port, deadline)?;

    #[cfg(feature = "tls")]
    {
        let root_cert = config.ssl_root_cert.as_deref();
        let stream = match config.ssl_mode {
            tls::SslMode::Disable => PgStream::Tcp(tcp),
            tls::SslMode::Prefer => match tls::negotiate(tcp, &config.host, root_cert, deadline) {
                Ok(tls::TlsNegotiateResult::Tls(tls_stream)) => PgStream::Tls(tls_stream),
                Ok(tls::TlsNegotiateResult::Rejected(tcp)) => PgStream::Tcp(tcp),
                Err(PgError::Timeout) => return Err(PgError::Timeout),
                // TLS negotiation failed — reconnect plain-text
                Err(_) => PgStream::Tcp(connect_tcp(&config.host, config.port, deadline)?),
            },
            tls::SslMode::Require | tls::SslMode::VerifyFull => {
                match tls::negotiate(tcp, &config.host, root_cert, deadline)? {
                    tls::TlsNegotiateResult::Tls(tls_stream) => PgStream::Tls(tls_stream),
                    tls::TlsNegotiateResult::Rejected(_) => {
                        return Err(PgError::Protocol(format!(
                            "Server does not support SSL (sslmode={:?})",
                            config.ssl_mode
                        )));
                    }
                }
            }
        };
        Ok(stream)
    }

    #[cfg(not(feature = "tls"))]
    Ok(PgStream::Tcp(tcp))
}

/// A notification received via LISTEN/NOTIFY.
#[derive(Debug, Clone)]
pub struct Notification {
    /// Process ID of the notifying backend.
    pub process_id: i32,
    /// Channel name.
    pub channel: String,
    /// Payload string.
    pub payload: String,
}

/// Type alias for a notice handler function pointer.
type NoticeHandler = Box<dyn Fn(&str, &str, &str) + Send + Sync>;

/// Where the connection is in the request/response cycle.
///
/// Every request the driver sends is answered by exactly one
/// `ReadyForQuery`.  Until that message has been consumed the connection is
/// *in flight*: unread responses to the request may still be on the wire or
/// in `read_buf`, and handing the connection to the next operation would make
/// it read those stale responses as its own.
///
/// Invariants maintained by [`PgConnection`]:
/// - every operation starts with `begin_op()`: a broken connection is
///   refused, and a connection left in flight (e.g. by a leaked COPY guard)
///   is first brought back to `Idle` by [`PgConnection::recover`], which is
///   bounded by the I/O timeout and marks the connection broken on failure;
/// - every operation ends with `settle()`: if it failed while still in
///   flight and the byte stream is still intact (e.g. a server error), the
///   connection is recovered the same way;
/// - any failure that leaves the byte stream in an unknown position (I/O
///   error, timeout, closed socket, malformed message, partial write) marks
///   the connection **broken** on the spot.  A broken connection never talks
///   to the server again and is discarded by the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProtoState {
    /// No request outstanding; the server is waiting for a new command.
    Idle,
    /// A Sync-terminated (extended) or simple-Query request has been sent and
    /// its `ReadyForQuery` has not been consumed yet.
    AwaitingReady,
    /// Extended-protocol messages were sent with Flush but no Sync (an open
    /// cursor portal).  Recovery sends Sync, then drains.
    NeedsSync,
    /// The server is in COPY FROM STDIN mode.  Recovery sends CopyFail,
    /// then drains.
    CopyIn,
    /// The server is streaming COPY TO STDOUT data.  Recovery drains.
    CopyOut,
}

/// A synchronous PostgreSQL connection with poll-based non-blocking I/O.
///
/// The socket is set to non-blocking mode at connect time.  I/O methods
/// internally poll with a configurable timeout so they can be adapted to
/// an event-loop's readiness notifications.
pub struct PgConnection {
    stream: PgStream,
    read_buf: Vec<u8>,
    write_buf: Vec<u8>,
    read_pos: usize,
    tx_status: TransactionStatus,
    stmt_cache: StatementCache,
    process_id: i32,
    secret_key: i32,
    server_params: Vec<(String, String)>,
    /// Buffered notifications received during query processing.
    notifications: VecDeque<Notification>,
    /// Number of rows affected by the last command (from CommandComplete).
    last_affected_rows: u64,
    /// The last CommandComplete tag string.
    last_command_tag: String,
    /// Whether the socket is in non-blocking mode.
    nonblocking: bool,
    /// Application-level I/O timeout for poll operations.
    io_timeout: Duration,
    /// Optional callback invoked when the server sends a NoticeResponse.
    notice_handler: Option<NoticeHandler>,
    /// Flag set when the protocol stream can no longer be trusted (I/O
    /// error, timeout while waiting for the server, malformed message,
    /// failed recovery).  A broken connection refuses all further
    /// operations, must not be returned to the pool, and is discarded on
    /// drop.
    broken: bool,
    /// Request/response state — see [`ProtoState`].
    state: ProtoState,
    /// Host used to connect — stored for cancel request.
    cancel_host: String,
    /// Port used to connect — stored for cancel request.
    cancel_port: u16,
    /// Unix socket directory, if used — stored for cancel request.
    cancel_socket_dir: Option<String>,
    /// Monotonically increasing counter for generating unique portal names.
    portal_counter: u32,
    /// Set when the current request failed because a *cached* prepared
    /// statement was stale (see [`is_stale_statement_error`]) before any
    /// part of the request executed; the statement has been evicted and
    /// the request may be retried once (re-preparing it).
    stale_statement_retry: bool,
    /// Server-side statements that left the cache and still have to be
    /// closed.  The Close messages are sent at the start of the next
    /// prepare request (never inside a request that may use them) and
    /// dropped from this list once that request has completed.
    pending_close: Vec<Arc<str>>,
    /// Reusable scratch buffer for the declared parameter type OIDs of a
    /// query (no per-query allocation once warm).
    oid_buf: Vec<u32>,
    /// Deadline of the connection handshake, while it is in progress: every
    /// read and write of the startup/authentication exchange is bounded by
    /// it instead of the per-operation I/O timeout.
    handshake_deadline: Option<Instant>,
    /// Bound on connecting to the server for cancel requests.
    connect_timeout: Option<Duration>,
}

impl PgConnection {
    /// Connect to PostgreSQL.
    ///
    /// The whole establishment — resolving the host and trying each of its
    /// addresses, the optional TLS handshake, startup and authentication —
    /// is bounded by [`PgConfig::connect_timeout`]; the socket is
    /// non-blocking throughout.
    pub fn connect(config: &PgConfig) -> PgResult<Self> {
        Self::connect_bounded(config, config.connect_timeout)
    }

    /// [`connect`](Self::connect) with an explicit overall deadline
    /// (`None` = none) instead of `config.connect_timeout`.
    pub(crate) fn connect_bounded(
        config: &PgConfig,
        connect_timeout: Option<Duration>,
    ) -> PgResult<Self> {
        let deadline = connect_timeout.map(|t| Instant::now() + t);
        let stream = open_stream(config, deadline)?;
        stream.set_nonblocking(true).map_err(PgError::Io)?;

        let mut conn = Self {
            stream,
            read_buf: vec![0u8; config.read_buf_size],
            write_buf: vec![0u8; config.write_buf_size],
            read_pos: 0,
            tx_status: TransactionStatus::Idle,
            stmt_cache: StatementCache::new(),
            process_id: 0,
            secret_key: 0,
            server_params: Vec::new(),
            notifications: VecDeque::new(),
            last_affected_rows: 0,
            last_command_tag: String::new(),
            nonblocking: true,
            io_timeout: DEFAULT_IO_TIMEOUT,
            notice_handler: None,
            broken: false,
            state: ProtoState::Idle,
            cancel_host: config.host.clone(),
            cancel_port: config.port,
            cancel_socket_dir: config.socket_dir.clone(),
            portal_counter: 0,
            stale_statement_retry: false,
            pending_close: Vec::new(),
            oid_buf: Vec::new(),
            handshake_deadline: deadline,
            connect_timeout,
        };

        let res = conn.startup(config);
        conn.handshake_deadline = None;
        if res.is_err() {
            // Never reuse (or say goodbye on) a half-established session.
            conn.broken = true;
        }
        res?;
        Ok(conn)
    }

    /// Connect with a custom I/O timeout.
    pub fn connect_with_timeout(config: &PgConfig, timeout: Duration) -> PgResult<Self> {
        let mut conn = Self::connect(config)?;
        conn.io_timeout = timeout;
        Ok(conn)
    }

    /// Set the application-level I/O timeout.
    pub fn set_io_timeout(&mut self, timeout: Duration) {
        self.io_timeout = timeout;
    }

    /// Get the current I/O timeout.
    pub fn io_timeout(&self) -> Duration {
        self.io_timeout
    }

    /// Set a callback that is invoked when the server sends a NoticeResponse.
    ///
    /// The callback receives `(severity, code, message)`. This is useful for
    /// logging warnings, deprecation notices, etc.
    ///
    /// # Example
    /// ```ignore
    /// conn.set_notice_handler(|severity, code, message| {
    ///     eprintln!("PG {}: {} ({})", severity, message, code);
    /// });
    /// ```
    pub fn set_notice_handler<F>(&mut self, handler: F)
    where
        F: Fn(&str, &str, &str) + Send + Sync + 'static,
    {
        self.notice_handler = Some(Box::new(handler));
    }

    /// Remove the notice handler.
    pub fn clear_notice_handler(&mut self) {
        self.notice_handler = None;
    }

    /// Set the maximum number of statements to cache before LRU eviction.
    pub fn set_statement_cache_capacity(&mut self, capacity: usize) {
        self.stmt_cache.set_max_capacity(capacity);
    }

    /// Return the raw file descriptor for event-loop registration
    /// (epoll / kqueue).
    #[cfg(unix)]
    pub fn raw_fd(&self) -> std::os::unix::io::RawFd {
        self.stream.as_raw_fd()
    }

    /// Check if the socket is in non-blocking mode.
    pub fn is_nonblocking(&self) -> bool {
        self.nonblocking
    }

    /// Set non-blocking mode on the socket.
    pub fn set_nonblocking(&mut self, nonblocking: bool) -> PgResult<()> {
        self.stream
            .set_nonblocking(nonblocking)
            .map_err(PgError::Io)?;
        self.nonblocking = nonblocking;
        Ok(())
    }

    /// Perform the startup and authentication handshake.
    ///
    /// Besides `user` and `database`, the startup message pins the session
    /// settings the driver depends on: `client_encoding=UTF8` (all text is
    /// read and written as UTF-8), `DateStyle=ISO` (the text-format
    /// date/time parsers read ISO output) and `extra_float_digits=3`
    /// (lossless float text output on servers older than 12).
    fn startup(&mut self, config: &PgConfig) -> PgResult<()> {
        // Build optional startup parameters
        let mut extra_params: Vec<(&str, &str)> = vec![
            ("client_encoding", "UTF8"),
            ("DateStyle", "ISO"),
            ("extra_float_digits", "3"),
        ];
        if let Some(ref name) = config.application_name {
            extra_params.push(("application_name", name.as_str()));
        }

        // Send StartupMessage
        self.reserve_write(codec::startup_len(
            &config.user,
            &config.database,
            &extra_params,
        ));
        let n = codec::encode_startup(
            &mut self.write_buf,
            &config.user,
            &config.database,
            &extra_params,
        );
        self.flush_write_buf(n)?;

        self.authenticate(config)?;

        // After AuthenticationOk: parameter status, backend key data, then
        // the first ReadyForQuery.
        loop {
            let msg_len = self.next_message()?;
            let tag = BackendTag::from(self.read_buf[0]);
            match tag {
                BackendTag::ParameterStatus => {
                    // Records the parameter (and rejects a non-UTF8
                    // client_encoding).
                    self.handle_async_or_skip(tag, msg_len)?;
                    continue;
                }
                BackendTag::BackendKeyData => {
                    let (pid, key) = codec::parse_backend_key_data(&self.read_buf[5..msg_len])?;
                    self.process_id = pid;
                    self.secret_key = key;
                }
                BackendTag::ReadyForQuery => {
                    // Connection is ready!
                    self.on_ready_for_query(msg_len)?;
                    return match self.server_param("client_encoding") {
                        Some(enc) if !enc.eq_ignore_ascii_case("UTF8") => {
                            Err(PgError::Protocol(format!(
                                "server uses client_encoding {} although UTF8 was requested",
                                enc
                            )))
                        }
                        _ => Ok(()),
                    };
                }
                BackendTag::ErrorResponse => {
                    return Err(self.parse_error(&self.read_buf[5..msg_len]));
                }
                BackendTag::AuthenticationRequest => {
                    return Err(PgError::Protocol(
                        "unexpected authentication request after AuthenticationOk".to_string(),
                    ));
                }
                _ => {
                    // Skip notices and unknown messages
                }
            }
            self.consume_read(msg_len);
        }
    }

    /// Run the authentication exchange up to and including
    /// AuthenticationOk.
    ///
    /// Once a SASL (SCRAM) exchange has started, the server may only
    /// continue it: AuthenticationOk is accepted only after the
    /// server-final-message has been received **and** its ServerSignature
    /// verified, so a server that cannot prove knowledge of the password
    /// (e.g. an impersonator that skips the final step) is rejected.
    fn authenticate(&mut self, config: &PgConfig) -> PgResult<()> {
        let mut scram: Option<ScramClient> = None;
        loop {
            let msg_len = self.next_message()?;
            let tag = BackendTag::from(self.read_buf[0]);
            match tag {
                BackendTag::AuthenticationRequest => {}
                BackendTag::ErrorResponse => {
                    let mut err = self.parse_error(&self.read_buf[5..msg_len]);
                    // 28P01 invalid_password after a SCRAM exchange.
                    if let PgError::Server(ref mut e) = err
                        && e.code == "28P01"
                        && scram.is_some()
                        && let Some(hint) = crate::auth::saslprep_hint(config.password.as_str())
                    {
                        e.hint = Some(match e.hint.take() {
                            Some(h) => format!("{h}; {hint}"),
                            None => hint.to_string(),
                        });
                    }
                    return Err(err);
                }
                BackendTag::NoticeResponse | BackendTag::NegotiateProtocolVersion => {
                    self.consume_read(msg_len);
                    continue;
                }
                _ => {
                    return Err(PgError::Protocol(format!(
                        "unexpected {:?} message during authentication",
                        tag
                    )));
                }
            }

            let auth_type = self.auth_request_type(msg_len)?;
            let auth = AuthType::from_i32(auth_type);

            if let Some(client) = scram.as_mut() {
                // A SASL exchange is in progress: only its continuation
                // (and, once verified, AuthenticationOk) is acceptable.
                match auth {
                    Some(AuthType::SASLContinue) => {
                        let client_final = client
                            .process_server_first(&self.read_buf[9..msg_len])
                            .map_err(PgError::Auth)?;
                        self.consume_read(msg_len);
                        self.reserve_write(codec::sasl_response_len(client_final.len()));
                        let n = codec::encode_sasl_response(&mut self.write_buf, &client_final);
                        self.flush_write_buf(n)?;
                    }
                    Some(AuthType::SASLFinal) => {
                        client
                            .verify_server_final(&self.read_buf[9..msg_len])
                            .map_err(PgError::Auth)?;
                        self.consume_read(msg_len);
                    }
                    Some(AuthType::Ok) => {
                        if !client.is_authenticated() {
                            return Err(PgError::Auth(
                                "server sent AuthenticationOk before proving knowledge of the \
                                 password (SCRAM server signature missing or not verified)"
                                    .to_string(),
                            ));
                        }
                        self.consume_read(msg_len);
                        return Ok(());
                    }
                    _ => {
                        return Err(PgError::Auth(format!(
                            "unexpected authentication request (type {}) during SASL exchange",
                            auth_type
                        )));
                    }
                }
                continue;
            }

            match auth {
                Some(AuthType::Ok) => {
                    self.consume_read(msg_len);
                    return Ok(());
                }
                Some(AuthType::CleartextPassword) => {
                    self.consume_read(msg_len);
                    self.send_password(config.password.as_str())?;
                }
                Some(AuthType::MD5Password) => {
                    // Salt is 4 bytes following the auth_type int32
                    if msg_len < 13 {
                        return Err(PgError::Protocol(
                            "MD5Password message too short".to_string(),
                        ));
                    }
                    let salt: [u8; 4] = [
                        self.read_buf[9],
                        self.read_buf[10],
                        self.read_buf[11],
                        self.read_buf[12],
                    ];
                    let hash = crate::auth::md5_password_hash(
                        &config.user,
                        config.password.as_str(),
                        &salt,
                    );
                    self.consume_read(msg_len);
                    self.send_password(&hash)?;
                }
                Some(AuthType::SASLInit) => {
                    let offered = crate::auth::parse_sasl_mechanisms(&self.read_buf[9..msg_len])
                        .map_err(PgError::Protocol)?;
                    self.consume_read(msg_len);

                    // Channel binding is possible only over TLS.
                    #[cfg(feature = "tls")]
                    let cb_data = self.stream.tls_server_cert_hash();
                    #[cfg(not(feature = "tls"))]
                    let cb_data: Option<Vec<u8>> = None;

                    let (mechanism, binding) =
                        crate::auth::select_sasl_mechanism(&offered, cb_data)
                            .map_err(PgError::Auth)?;
                    let mut client = ScramClient::with_channel_binding(
                        &config.user,
                        config.password.as_str(),
                        binding,
                    )
                    .map_err(PgError::Auth)?;

                    let client_first = client.client_first_message();
                    self.reserve_write(codec::sasl_initial_len(mechanism, client_first.len()));
                    let n =
                        codec::encode_sasl_initial(&mut self.write_buf, mechanism, &client_first);
                    self.flush_write_buf(n)?;
                    scram = Some(client);
                }
                Some(AuthType::SASLContinue) | Some(AuthType::SASLFinal) => {
                    return Err(PgError::Protocol(
                        "SASL continuation received before the SASL exchange started".to_string(),
                    ));
                }
                None => {
                    return Err(PgError::Auth(format!(
                        "Unsupported auth type: {}",
                        auth_type
                    )));
                }
            }
        }
    }

    /// Read the auth sub-type of an AuthenticationRequest message.
    fn auth_request_type(&self, msg_len: usize) -> PgResult<i32> {
        if msg_len < 9 {
            return Err(PgError::Protocol(
                "AuthenticationRequest message too short".to_string(),
            ));
        }
        Ok(codec::read_i32(&self.read_buf, 5))
    }

    /// Send a PasswordMessage (cleartext or MD5 hash).
    fn send_password(&mut self, password: &str) -> PgResult<()> {
        self.reserve_write(codec::password_len(password));
        let n = codec::encode_password(&mut self.write_buf, password);
        self.flush_write_buf(n)
    }

    // ─── Query Methods ────────────────────────────────────────

    /// Execute a simple query (no parameters). Returns all result rows.
    pub fn query_simple(&mut self, sql: &str) -> PgResult<Vec<Row>> {
        self.begin_op()?;
        let res = self.query_simple_inner(sql);
        self.settle(res)
    }

    fn query_simple_inner(&mut self, sql: &str) -> PgResult<Vec<Row>> {
        let n = self.put_query(0, sql)?;
        self.send_request(n)?;
        self.read_query_results()
    }

    /// Execute a parameterized query using the Extended Query Protocol.
    /// Uses implicit statement caching for performance.
    ///
    /// If the cached prepared statement for `sql` has become stale on the
    /// server — its result type changed (e.g. `SELECT *` after
    /// `ALTER TABLE … ADD COLUMN`, SQLSTATE `0A000`) or it no longer exists
    /// (e.g. after `DEALLOCATE`, SQLSTATE `26000`) — it is evicted from the
    /// cache and the query is transparently re-prepared and retried once.
    /// Inside an explicit transaction block the failed attempt has already
    /// aborted the transaction, so the error is returned instead; the next
    /// attempt (after rollback) re-prepares the statement.
    pub fn query(&mut self, sql: &str, params: &[&dyn ToSql]) -> PgResult<Vec<Row>> {
        self.begin_op()?;
        self.stale_statement_retry = false;
        let res = self.query_inner(sql, params);
        let res = self.settle(res);
        if res.is_err() && self.take_stale_statement_retry() {
            let res = self.query_inner(sql, params);
            return self.settle(res);
        }
        res
    }

    fn query_inner(&mut self, sql: &str, params: &[&dyn ToSql]) -> PgResult<Vec<Row>> {
        let values = to_values(params);
        let (stmt, cached) = self.statement_for(sql, params, &values)?;

        // Bind (unnamed portal, per-column result formats) + Execute + Sync
        let mut pos = self.put_bind(0, "", &stmt, &values)?;
        pos += self.put_execute(pos, "", 0);
        pos += self.put_sync(pos);

        self.send_request(pos)?;
        self.read_extended_results(sql, &stmt, cached)
    }

    /// The prepared statement for `sql` with the parameter types of
    /// `params` / `values` (see [`types::param_type_oid`]): taken from the
    /// cache (`true`) or prepared now (`false`).
    fn statement_for(
        &mut self,
        sql: &str,
        params: &[&dyn ToSql],
        values: &[PgValue],
    ) -> PgResult<(PreparedStatement, bool)> {
        let mut oids = std::mem::take(&mut self.oid_buf);
        fill_param_oids(&mut oids, params, values);
        let res = match self.stmt_cache.lookup(sql, &oids) {
            Some(stmt) => Ok((stmt, true)),
            None => self
                .prepare_statements(&[(sql, &oids)])
                .map(|mut v| (v.remove(0), false)),
        };
        self.oid_buf = oids;
        res
    }

    /// Prepare `items` — (SQL, declared parameter type OIDs) — in one round
    /// trip (Parse + Describe each, then Sync), cache them and return them
    /// in order.
    ///
    /// The statements' result columns are known from Describe before they
    /// are ever bound, so each column can be requested in the format the
    /// driver decodes it best (see [`PreparedStatement::new`]).  Statements
    /// waiting to be closed on the server are closed first in the same
    /// request.
    fn prepare_statements(&mut self, items: &[(&str, &[u32])]) -> PgResult<Vec<PreparedStatement>> {
        let closes = self.pending_close.len();
        let mut pos = 0;
        for i in 0..closes {
            let name = Arc::clone(&self.pending_close[i]);
            pos += self.put_close(pos, CloseTarget::Statement, &name);
        }
        let mut names = Vec::with_capacity(items.len());
        for &(sql, oids) in items {
            let name = self.stmt_cache.next_name();
            pos += self.put_parse(pos, &name, sql, oids)?;
            pos += self.put_describe_statement(pos, &name);
            names.push(name);
        }
        pos += self.put_sync(pos);
        self.send_request(pos)?;

        let mut prepared: Vec<PreparedStatement> = Vec::with_capacity(items.len());
        let mut parsed = 0;
        loop {
            let msg_len = self.next_message()?;
            let tag = BackendTag::from(self.read_buf[0]);
            match tag {
                BackendTag::ParseComplete => {
                    parsed += 1;
                    self.consume_read(msg_len);
                }
                BackendTag::ParameterDescription | BackendTag::CloseComplete => {
                    self.consume_read(msg_len);
                }
                BackendTag::RowDescription | BackendTag::NoData => {
                    let i = prepared.len();
                    if i >= parsed {
                        return Err(self.protocol_violation(format!(
                            "unexpected {:?} while preparing statements",
                            tag
                        )));
                    }
                    let columns = if tag == BackendTag::RowDescription {
                        codec::parse_row_description(&self.read_buf[5..msg_len])
                            .map_err(|e| self.protocol_violation_err(e))?
                    } else {
                        Vec::new()
                    };
                    self.consume_read(msg_len);
                    prepared.push(PreparedStatement::new(Arc::clone(&names[i]), columns));
                }
                BackendTag::ReadyForQuery => {
                    self.on_ready_for_query(msg_len)?;
                    if prepared.len() != items.len() {
                        return Err(self.protocol_violation(format!(
                            "{} of {} statements described",
                            prepared.len(),
                            items.len()
                        )));
                    }
                    self.pending_close.drain(..closes);
                    for (stmt, &(sql, oids)) in prepared.iter().zip(items) {
                        self.cache_prepared(sql, oids, stmt);
                    }
                    return Ok(prepared);
                }
                BackendTag::ErrorResponse => {
                    let sql = items.get(prepared.len()).map_or("", |it| it.0);
                    let err = self.parse_error_with_context(&self.read_buf[5..msg_len], sql);
                    self.consume_read(msg_len);
                    let _ = self.drain_to_ready();
                    // Statements described before the failure exist on the
                    // server: keep them.  One parsed but not described
                    // must still be closed.
                    for (stmt, &(sql, oids)) in prepared.iter().zip(items) {
                        self.cache_prepared(sql, oids, stmt);
                    }
                    if parsed > prepared.len() {
                        self.pending_close.push(Arc::clone(&names[prepared.len()]));
                    }
                    return Err(err);
                }
                _ => self.handle_async_or_skip(tag, msg_len)?,
            }
        }
    }

    /// Execute a query expecting exactly one row.
    ///
    /// Returns `Ok(Row)` when exactly one row is returned, `Err(NoRows)` when
    /// zero rows are returned, and `Err(TooManyRows)` when more than one row
    /// is returned.  Use [`query_opt`](Self::query_opt) when zero rows are acceptable.
    pub fn query_one(&mut self, sql: &str, params: &[&dyn ToSql]) -> PgResult<Row> {
        let mut rows = self.query(sql, params)?;
        match rows.len() {
            0 => Err(PgError::NoRows),
            1 => Ok(rows.remove(0)),
            _ => Err(PgError::TooManyRows),
        }
    }

    /// Execute a query expecting zero or one row.
    ///
    /// Returns `Ok(None)` when zero rows are returned, `Ok(Some(Row))` when
    /// exactly one row is returned, and `Err(TooManyRows)` when more than one
    /// row is returned.
    pub fn query_opt(&mut self, sql: &str, params: &[&dyn ToSql]) -> PgResult<Option<Row>> {
        let mut rows = self.query(sql, params)?;
        match rows.len() {
            0 => Ok(None),
            1 => Ok(Some(rows.remove(0))),
            _ => Err(PgError::TooManyRows),
        }
    }

    /// Execute a statement that returns no rows (INSERT, UPDATE, DELETE).
    /// Returns the number of affected rows as reported by the server.
    pub fn execute(&mut self, sql: &str, params: &[&dyn ToSql]) -> PgResult<u64> {
        let _rows = self.query(sql, params)?;
        Ok(self.last_affected_rows)
    }

    // ─── Transaction Support ──────────────────────────────────

    /// Begin a transaction.
    pub fn begin(&mut self) -> PgResult<()> {
        self.query_simple("BEGIN")?;
        Ok(())
    }

    /// Commit the current transaction.
    ///
    /// If the transaction had already failed (a statement inside it raised
    /// an error that was then ignored), PostgreSQL answers `COMMIT` by
    /// rolling back — none of the transaction's changes are saved — and
    /// this returns an error with SQLSTATE `25P02`
    /// (`in_failed_sql_transaction`) instead of `Ok`.  The connection is
    /// out of the transaction either way.
    pub fn commit(&mut self) -> PgResult<()> {
        self.query_simple("COMMIT")?;
        if self.last_command_tag == "ROLLBACK" {
            return Err(PgError::from_fields(&[
                (b'S', "ERROR".to_string()),
                (b'C', "25P02".to_string()),
                (
                    b'M',
                    "COMMIT failed: the transaction had already been aborted by an earlier \
                     error and was rolled back"
                        .to_string(),
                ),
                (
                    b'D',
                    "The server answered COMMIT with ROLLBACK; none of the transaction's \
                     changes were saved."
                        .to_string(),
                ),
            ]));
        }
        Ok(())
    }

    /// Rollback the current transaction.
    pub fn rollback(&mut self) -> PgResult<()> {
        self.query_simple("ROLLBACK")?;
        Ok(())
    }

    /// Create a savepoint.
    ///
    /// `name` is sent as a quoted identifier (see [`quote_ident`]): it is
    /// used verbatim — case-sensitive, any characters except NUL — and can
    /// never be interpreted as SQL.
    pub fn savepoint(&mut self, name: &str) -> PgResult<()> {
        let sql = format!("SAVEPOINT {}", quote_ident(name)?);
        self.query_simple(&sql)?;
        Ok(())
    }

    /// Rollback to a savepoint.  `name` is quoted as in
    /// [`savepoint`](Self::savepoint).
    pub fn rollback_to(&mut self, name: &str) -> PgResult<()> {
        let sql = format!("ROLLBACK TO SAVEPOINT {}", quote_ident(name)?);
        self.query_simple(&sql)?;
        Ok(())
    }

    /// Release a savepoint.  `name` is quoted as in
    /// [`savepoint`](Self::savepoint).
    pub fn release_savepoint(&mut self, name: &str) -> PgResult<()> {
        let sql = format!("RELEASE SAVEPOINT {}", quote_ident(name)?);
        self.query_simple(&sql)?;
        Ok(())
    }

    /// Execute a closure within a transaction.
    ///
    /// Automatically BEGINs before calling `f`, COMMITs on success,
    /// and ROLLBACKs on error. This ensures the transaction is always
    /// finalized, even if the closure panics (via Drop).
    ///
    /// # Example
    /// ```ignore
    /// conn.transaction(|tx| {
    ///     tx.execute("INSERT INTO users (name) VALUES ($1)", &[&"Alice"])?;
    ///     tx.execute("INSERT INTO logs (msg) VALUES ($1)", &[&"User created"])?;
    ///     Ok(())
    /// })?;
    /// ```
    pub fn transaction<F, T>(&mut self, f: F) -> PgResult<T>
    where
        F: FnOnce(&mut Transaction<'_>) -> PgResult<T>,
    {
        self.begin()?;
        let mut tx = Transaction {
            conn: self,
            finished: false,
            savepoint_name: None,
            savepoint_counter: 0,
        };
        match f(&mut tx) {
            Ok(val) => {
                tx.commit()?;
                Ok(val)
            }
            Err(e) => {
                // Attempt rollback, but propagate original error
                let _ = tx.rollback();
                Err(e)
            }
        }
    }

    // ─── COPY Protocol ────────────────────────────────────────

    /// Start a COPY FROM STDIN operation.
    ///
    /// The returned [`CopyWriter`] must be completed with
    /// [`finish`](CopyWriter::finish) (or [`fail`](CopyWriter::fail)); if it
    /// is dropped without either, the COPY is aborted with CopyFail and the
    /// connection is resynchronised (or marked broken if that fails).
    pub fn copy_in(&mut self, sql: &str) -> PgResult<CopyWriter<'_>> {
        self.begin_op()?;
        let res = self.start_copy(sql, ProtoState::CopyIn);
        self.settle(res)?;
        Ok(CopyWriter { conn: self })
    }

    /// Start a COPY TO STDOUT operation.
    /// Returns a CopyReader that yields data chunks.
    ///
    /// If the [`CopyReader`] is dropped before all data has been read, the
    /// rest of the COPY output is drained (bounded by the I/O timeout) or the
    /// connection is marked broken.
    pub fn copy_out(&mut self, sql: &str) -> PgResult<CopyReader<'_>> {
        self.begin_op()?;
        let res = self.start_copy(sql, ProtoState::CopyOut);
        self.settle(res)?;
        Ok(CopyReader {
            conn: self,
            done: false,
        })
    }

    /// Send `sql` as a simple Query and wait until the server enters the
    /// expected COPY mode (`ProtoState::CopyIn` or `ProtoState::CopyOut`).
    fn start_copy(&mut self, sql: &str, want: ProtoState) -> PgResult<()> {
        let n = self.put_query(0, sql)?;
        self.send_request(n)?;

        loop {
            let msg_len = self.next_message()?;
            let tag = BackendTag::from(self.read_buf[0]);
            match tag {
                BackendTag::CopyInResponse | BackendTag::CopyOutResponse => {
                    codec::parse_copy_response(&self.read_buf[5..msg_len])
                        .map_err(|e| self.protocol_violation_err(e))?;
                    self.consume_read(msg_len);
                    let got = if tag == BackendTag::CopyInResponse {
                        ProtoState::CopyIn
                    } else {
                        ProtoState::CopyOut
                    };
                    self.state = got;
                    if got == want {
                        return Ok(());
                    }
                    // Wrong direction: abort it and resynchronise.
                    let _ = self.recover();
                    return Err(PgError::Protocol(format!(
                        "statement started COPY {} but {} was called",
                        if got == ProtoState::CopyIn {
                            "FROM STDIN"
                        } else {
                            "TO STDOUT"
                        },
                        if want == ProtoState::CopyIn {
                            "copy_in()"
                        } else {
                            "copy_out()"
                        },
                    )));
                }
                BackendTag::ErrorResponse => {
                    let err = self.parse_error(&self.read_buf[5..msg_len]);
                    self.consume_read(msg_len);
                    let _ = self.drain_to_ready();
                    return Err(err);
                }
                BackendTag::ReadyForQuery => {
                    self.on_ready_for_query(msg_len)?;
                    return Err(PgError::Protocol(
                        "statement did not start a COPY operation".to_string(),
                    ));
                }
                _ => self.handle_async_or_skip(tag, msg_len)?,
            }
        }
    }

    // ─── LISTEN / NOTIFY ──────────────────────────────────────

    /// Subscribe to a notification channel.
    ///
    /// `channel` is sent as a quoted identifier (see [`quote_ident`]), so it
    /// is matched **exactly** — case-sensitive, any characters except NUL —
    /// just like the channel given to [`notify`](Self::notify) (which uses
    /// `pg_notify`).  Note that unquoted names in raw SQL are folded to lower
    /// case: `NOTIFY MyChannel` from SQL reaches `listen("mychannel")`.
    pub fn listen(&mut self, channel: &str) -> PgResult<()> {
        let sql = format!("LISTEN {}", quote_ident(channel)?);
        self.query_simple(&sql)?;
        Ok(())
    }

    /// Send a notification.
    ///
    /// Runs `SELECT pg_notify($1, $2)` with `channel` and `payload` as bound
    /// parameters, so neither is ever interpreted as SQL.  The channel name
    /// is used verbatim (case-sensitive), matching [`listen`](Self::listen).
    pub fn notify(&mut self, channel: &str, payload: &str) -> PgResult<()> {
        self.query("SELECT pg_notify($1, $2)", &[&channel, &payload])?;
        Ok(())
    }

    /// Unsubscribe from a notification channel.  `channel` is quoted as in
    /// [`listen`](Self::listen); use [`unlisten_all`](Self::unlisten_all) to
    /// unsubscribe from every channel.
    pub fn unlisten(&mut self, channel: &str) -> PgResult<()> {
        let sql = format!("UNLISTEN {}", quote_ident(channel)?);
        self.query_simple(&sql)?;
        Ok(())
    }

    /// Unsubscribe from all notification channels.
    pub fn unlisten_all(&mut self) -> PgResult<()> {
        self.query_simple("UNLISTEN *")?;
        Ok(())
    }

    /// Drain and return all buffered notifications.
    pub fn drain_notifications(&mut self) -> Vec<Notification> {
        self.notifications.drain(..).collect()
    }

    /// Check if there are buffered notifications.
    pub fn has_notifications(&self) -> bool {
        !self.notifications.is_empty()
    }

    /// Get the number of buffered notifications.
    pub fn notification_count(&self) -> usize {
        self.notifications.len()
    }

    /// Poll for a notification (always non-blocking).
    /// Reads from the socket and returns the first notification found,
    /// or None if no notification is immediately available.
    ///
    /// While idle the server only sends asynchronous messages; anything
    /// else is an error that marks the connection broken: an ErrorResponse
    /// (e.g. the session was terminated by an administrator or an idle
    /// timeout — returned as the server error), the server closing the
    /// connection, an I/O error, or an unexpected message type.
    pub fn poll_notification(&mut self) -> PgResult<Option<Notification>> {
        // First check buffer
        if let Some(n) = self.notifications.pop_front() {
            return Ok(Some(n));
        }
        self.begin_op()?;

        // Try a non-blocking read (socket is already non-blocking).  A
        // closed socket or I/O error marks the connection broken.
        match self.try_fill_read_buf() {
            Ok(_) | Err(PgError::WouldBlock) => {}
            Err(e) => return Err(e),
        }

        // Process any complete messages.
        loop {
            let msg_len = match codec::message_complete(&self.read_buf[..self.read_pos]) {
                Ok(Some(n)) => n,
                Ok(None) => break,
                Err(e) => return Err(self.protocol_violation_err(e)),
            };
            let tag = BackendTag::from(self.read_buf[0]);
            match tag {
                BackendTag::ErrorResponse => {
                    let err = self.parse_error(&self.read_buf[5..msg_len]);
                    self.consume_read(msg_len);
                    self.broken = true;
                    return Err(err);
                }
                BackendTag::NotificationResponse
                | BackendTag::NoticeResponse
                | BackendTag::ParameterStatus => self.handle_async_or_skip(tag, msg_len)?,
                _ => {
                    return Err(self.protocol_violation(format!(
                        "unexpected {:?} message (type 0x{:02x}) while idle",
                        tag, self.read_buf[0]
                    )));
                }
            }
        }

        Ok(self.notifications.pop_front())
    }

    // ─── Accessors ────────────────────────────────────────────

    /// Get the current transaction status.
    pub fn transaction_status(&self) -> TransactionStatus {
        self.tx_status
    }

    /// Get the number of cached statements.
    pub fn cached_statements(&self) -> usize {
        self.stmt_cache.len()
    }

    /// Get the number of rows affected by the last command.
    pub fn last_affected_rows(&self) -> u64 {
        self.last_affected_rows
    }

    /// Get the last CommandComplete tag string.
    pub fn last_command_tag(&self) -> &str {
        &self.last_command_tag
    }

    /// Get the backend process ID.
    pub fn process_id(&self) -> i32 {
        self.process_id
    }

    /// Get the backend secret key (used for cancel requests).
    pub fn secret_key(&self) -> i32 {
        self.secret_key
    }

    /// Get server parameters received during startup.
    pub fn server_params(&self) -> &[(String, String)] {
        &self.server_params
    }

    /// Get a specific server parameter by name.
    pub fn server_param(&self, name: &str) -> Option<&str> {
        self.server_params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// Check if the connection is in a transaction.
    pub fn in_transaction(&self) -> bool {
        matches!(
            self.tx_status,
            TransactionStatus::InTransaction | TransactionStatus::Failed
        )
    }

    /// Clear the statement cache and deallocate all server-side prepared statements.
    ///
    /// Sends `DEALLOCATE ALL` to the server before clearing the client-side
    /// cache.  The statement name counter is preserved to prevent name
    /// collisions with any stale server-side references.
    pub fn clear_statement_cache(&mut self) {
        let _ = self.query_simple("DEALLOCATE ALL");
        self.stmt_cache.clear();
    }

    /// Returns `true` if the connection has been marked as broken: an I/O
    /// error, a timeout while waiting for the server, a malformed message or
    /// a failed resynchronisation left the protocol stream in an unknown
    /// state.  Every further operation on a broken connection fails with
    /// [`PgError::ConnectionClosed`]; it should be discarded (the pool does
    /// this automatically).
    pub fn is_broken(&self) -> bool {
        self.broken
    }

    /// Returns `true` while a request is outstanding — the server's final
    /// `ReadyForQuery` for it has not been consumed yet (this includes an
    /// open cursor or an unfinished COPY).  The next operation on such a
    /// connection first drains the outstanding response (bounded by the I/O
    /// timeout) or marks the connection broken.
    pub fn is_in_flight(&self) -> bool {
        self.state != ProtoState::Idle
    }

    /// Returns `true` if bytes received from the server are buffered but not
    /// yet processed.
    pub fn has_unread_data(&self) -> bool {
        self.read_pos > 0
    }

    /// Reset the connection to a clean state for pool reuse.
    ///
    /// Sends `DISCARD ALL` which resets session state, deallocates prepared
    /// statements, closes cursors, drops temps, releases advisory locks.
    /// Then clears the client-side statement cache.
    pub fn reset(&mut self) -> PgResult<()> {
        self.query_simple("DISCARD ALL")?;
        self.stmt_cache.clear();
        Ok(())
    }

    /// Execute one or more SQL statements separated by semicolons, using
    /// the Simple Query Protocol.  Returns the number of affected rows from
    /// the **last** command.
    ///
    /// This is useful for running DDL migrations, multi-statement scripts,
    /// or any sequence of commands that don't require parameters.
    ///
    /// # Example
    /// ```ignore
    /// conn.execute_batch("CREATE TABLE t(id INT); INSERT INTO t VALUES (1); INSERT INTO t VALUES (2);")?;
    /// ```
    pub fn execute_batch(&mut self, sql: &str) -> PgResult<u64> {
        self.query_simple(sql)?;
        Ok(self.last_affected_rows)
    }

    /// Check if the connection is alive by sending a simple query.
    pub fn is_alive(&mut self) -> bool {
        self.query_simple("SELECT 1").is_ok()
    }

    // ─── Streaming Cursor ─────────────────────────────────────

    /// Open a streaming cursor over a parameterized query.
    ///
    /// Uses a PostgreSQL **named portal** to stream rows in batches without
    /// buffering the entire result set in memory. Ideal for large result sets
    /// where collecting all rows upfront would be impractical.
    ///
    /// The connection is exclusively borrowed for the lifetime of the cursor;
    /// no other queries can run until the cursor is dropped.
    ///
    /// # Parameters
    /// - `fetch_size`: number of rows to retrieve per [`Cursor::fetch`] call.
    ///   A value of `0` is clamped to `1`.
    ///
    /// # Example
    /// ```ignore
    /// let mut cursor = conn.query_cursor(
    ///     "SELECT id, email FROM users WHERE active = $1",
    ///     &[&true],
    ///     100,
    /// )?;
    /// while let batch = cursor.fetch()? {
    ///     if batch.is_empty() { break; }
    ///     for row in &batch { /* process row */ }
    /// }
    /// ```
    pub fn query_cursor(
        &mut self,
        sql: &str,
        params: &[&dyn ToSql],
        fetch_size: usize,
    ) -> PgResult<Cursor<'_>> {
        self.begin_op()?;
        self.portal_counter = self.portal_counter.wrapping_add(1);
        let portal_name = format!("p{}", self.portal_counter);
        self.stale_statement_retry = false;
        let res = self.open_cursor(sql, params, &portal_name);
        let mut res = self.settle(res);
        if res.is_err() && self.take_stale_statement_retry() {
            let retry = self.open_cursor(sql, params, &portal_name);
            res = self.settle(retry);
        }
        let columns = res?;

        Ok(Cursor {
            conn: self,
            portal_name,
            fetch_size: fetch_size.max(1),
            exhausted: false,
            columns,
        })
    }

    /// Parse?/Describe?/Bind `sql` into the named portal `portal_name`,
    /// followed by Flush (not Sync) so the portal stays open for subsequent
    /// Execute calls.  Leaves the connection in `ProtoState::NeedsSync`.
    fn open_cursor(
        &mut self,
        sql: &str,
        params: &[&dyn ToSql],
        portal_name: &str,
    ) -> PgResult<Arc<Vec<codec::ColumnDesc>>> {
        let values = to_values(params);
        let (stmt, cached) = self.statement_for(sql, params, &values)?;

        // Bind to the named portal (not the unnamed "").
        let mut pos = self.put_bind(0, portal_name, &stmt, &values)?;
        pos += self.put_flush(pos);

        self.state = ProtoState::NeedsSync;
        self.flush_write_buf(pos)?;

        self.read_cursor_bind(sql, &stmt, cached)?;
        Ok(Arc::clone(&stmt.columns))
    }

    /// Internal: wait for the BindComplete of a named portal.
    fn read_cursor_bind(
        &mut self,
        sql: &str,
        stmt: &PreparedStatement,
        cached: bool,
    ) -> PgResult<()> {
        loop {
            let msg_len = self.next_message()?;
            let tag = BackendTag::from(self.read_buf[0]);
            match tag {
                BackendTag::BindComplete => {
                    self.consume_read(msg_len);
                    return Ok(());
                }
                BackendTag::ErrorResponse => {
                    let err = self.parse_error_with_context(&self.read_buf[5..msg_len], sql);
                    self.consume_read(msg_len);
                    // Sent a Flush (not Sync): Sync + drain to restore a clean state.
                    let _ = self.recover();
                    // BindComplete ends this function, so any error here
                    // happened before the portal existed.
                    if cached && is_stale_statement_error(&err) {
                        self.invalidate_statement(sql, &stmt.name, true);
                    }
                    return Err(err);
                }
                BackendTag::ParseComplete
                | BackendTag::ParameterDescription
                | BackendTag::RowDescription
                | BackendTag::NoData => {
                    return Err(self
                        .protocol_violation(format!("unexpected {:?} in response to Bind", tag)));
                }
                _ => self.handle_async_or_skip(tag, msg_len)?,
            }
        }
    }

    // ─── Query Pipelining ─────────────────────────────────────

    /// Execute multiple queries as a single pipelined batch.
    ///
    /// All queries are serialised into one write to the server and their
    /// results are read back in order. This eliminates per-query
    /// round-trip latency for workloads that require many sequential
    /// queries.
    ///
    /// Statement caching is applied per query: new statements are
    /// automatically parsed and described; cached statements are reused.
    ///
    /// # Returns
    /// `Vec<Vec<Row>>` — one inner `Vec<Row>` per query, in order.
    ///
    /// # Error behaviour
    /// The first query error aborts the pipeline. Results for prior queries
    /// in the same pipeline that already completed are **not** rolled back
    /// unless they were inside the same transaction. Wrap in
    /// [`transaction`](Self::transaction) for atomicity.
    ///
    /// # Example
    /// ```ignore
    /// let results = conn.pipeline(&[
    ///     ("SELECT $1::int4 + $2::int4", &[&1_i32, &2_i32] as &[&dyn ToSql]),
    ///     ("SELECT $1::text", &[&"hello"]),
    /// ])?;
    /// ```
    pub fn pipeline(&mut self, queries: &[(&str, &[&dyn ToSql])]) -> PgResult<Vec<Vec<Row>>> {
        if queries.is_empty() {
            return Ok(Vec::new());
        }
        self.begin_op()?;
        self.stale_statement_retry = false;
        let res = self.pipeline_inner(queries);
        let res = self.settle(res);
        // A stale cached statement is evicted wherever it fails; the whole
        // pipeline is retried only if it was the first query (nothing ran).
        if res.is_err() && self.take_stale_statement_retry() {
            let res = self.pipeline_inner(queries);
            return self.settle(res);
        }
        res
    }

    fn pipeline_inner(&mut self, queries: &[(&str, &[&dyn ToSql])]) -> PgResult<Vec<Vec<Row>>> {
        let n = queries.len();
        let values: Vec<Vec<PgValue>> = queries.iter().map(|(_, p)| to_values(p)).collect();

        // Resolve every statement: cached ones directly, the others are
        // prepared together in one round trip before the pipeline is sent.
        let mut stmts: Vec<Option<PreparedStatement>> = Vec::with_capacity(n);
        let mut was_cached: Vec<bool> = Vec::with_capacity(n);
        // Distinct (SQL, parameter types) to prepare; `slot[i]` indexes it.
        let mut to_prepare: Vec<(&str, Box<[u32]>)> = Vec::new();
        let mut slot: Vec<usize> = Vec::with_capacity(n);
        let mut oids = std::mem::take(&mut self.oid_buf);
        for ((sql, params), vals) in queries.iter().zip(&values) {
            fill_param_oids(&mut oids, params, vals);
            let stmt = self.stmt_cache.lookup(sql, &oids);
            was_cached.push(stmt.is_some());
            if stmt.is_none() {
                let idx = to_prepare
                    .iter()
                    .position(|(s, o)| s == sql && **o == *oids)
                    .unwrap_or_else(|| {
                        to_prepare.push((sql, oids.as_slice().into()));
                        to_prepare.len() - 1
                    });
                slot.push(idx);
            } else {
                slot.push(usize::MAX);
            }
            stmts.push(stmt);
        }
        self.oid_buf = oids;
        if !to_prepare.is_empty() {
            let items: Vec<(&str, &[u32])> = to_prepare.iter().map(|(s, o)| (*s, &**o)).collect();
            let prepared = self.prepare_statements(&items)?;
            for (stmt, &idx) in stmts.iter_mut().zip(&slot) {
                if stmt.is_none() {
                    *stmt = Some(prepared[idx].clone());
                }
            }
        }
        let stmts: Vec<PreparedStatement> = stmts.into_iter().flatten().collect();

        let mut pos = 0;
        for (stmt, vals) in stmts.iter().zip(&values) {
            // Unnamed portal — discarded after Execute.
            pos += self.put_bind(pos, "", stmt, vals)?;
            pos += self.put_execute(pos, "", 0);
        }
        // Single Sync terminates the whole pipeline.
        pos += self.put_sync(pos);
        self.send_request(pos)?;

        // Read all pipeline results.
        let mut results: Vec<Vec<Row>> = (0..n).map(|_| Vec::new()).collect();
        let mut query_idx: usize = 0;
        let mut bound = false;

        loop {
            let msg_len = self.next_message()?;
            let tag = BackendTag::from(self.read_buf[0]);
            if (query_idx >= n
                && matches!(
                    tag,
                    BackendTag::BindComplete
                        | BackendTag::DataRow
                        | BackendTag::CommandComplete
                        | BackendTag::EmptyQueryResponse
                        | BackendTag::CopyInResponse
                ))
                || matches!(
                    tag,
                    BackendTag::ParseComplete
                        | BackendTag::ParameterDescription
                        | BackendTag::RowDescription
                        | BackendTag::NoData
                )
            {
                return Err(self.protocol_violation(format!(
                    "unexpected {:?} message in pipeline response",
                    tag
                )));
            }
            match tag {
                BackendTag::BindComplete => {
                    bound = true;
                    self.consume_read(msg_len);
                }
                BackendTag::DataRow => {
                    let row = Row::from_data_row(
                        Arc::clone(&stmts[query_idx].columns),
                        &self.read_buf[5..msg_len],
                    )
                    .map_err(|e| self.protocol_violation_err(e))?;
                    results[query_idx].push(row);
                    self.consume_read(msg_len);
                }
                BackendTag::CommandComplete | BackendTag::EmptyQueryResponse => {
                    if tag == BackendTag::CommandComplete {
                        self.on_command_complete(msg_len)?;
                    }
                    self.consume_read(msg_len);
                    query_idx += 1;
                    bound = false;
                }
                BackendTag::ReadyForQuery => {
                    self.on_ready_for_query(msg_len)?;
                    return Ok(results);
                }
                BackendTag::ErrorResponse => {
                    let sql = queries.get(query_idx).map_or("", |q| q.0);
                    let err = self.parse_error_with_context(&self.read_buf[5..msg_len], sql);
                    self.consume_read(msg_len);
                    let _ = self.drain_to_ready();
                    if query_idx < queries.len()
                        && was_cached[query_idx]
                        && !bound
                        && is_stale_statement_error(&err)
                    {
                        // Retrying is only safe if nothing in the pipeline
                        // has executed yet, i.e. the first query failed.
                        let name = Arc::clone(&stmts[query_idx].name);
                        self.invalidate_statement(sql, &name, query_idx == 0);
                    }
                    return Err(err);
                }
                BackendTag::CopyInResponse => {
                    self.consume_read(msg_len);
                    if query_idx + 1 == n {
                        // Only the Sync follows the COPY's Execute, so
                        // CopyFail + Sync yields exactly one ReadyForQuery.
                        self.abort_copy_in(true)?;
                    } else {
                        // The following pipelined messages abort the COPY
                        // themselves; how many ReadyForQuery messages follow
                        // is then ambiguous, so give up on this connection.
                        self.broken = true;
                        return Err(PgError::Protocol(
                            "COPY FROM STDIN is not supported inside pipeline(); use copy_in()"
                                .to_string(),
                        ));
                    }
                }
                _ => self.handle_async_or_skip(tag, msg_len)?,
            }
        }
    }

    /// Return statement cache statistics (hits, misses, evictions, size).
    pub fn cache_stats(&self) -> CacheStats {
        self.stmt_cache.stats()
    }

    /// Create a cancel token for this connection.
    ///
    /// The returned [`CancelToken`] can be cloned and sent to any thread or
    /// worker.  Calling [`CancelToken::send`] will interrupt a query that is
    /// currently executing on this connection by sending a `CancelRequest`
    /// over a fresh, short-lived TCP connection to the server.
    pub fn cancel_token(&self) -> CancelToken {
        CancelToken {
            host: self.cancel_host.clone(),
            port: self.cancel_port,
            socket_dir: self.cancel_socket_dir.clone(),
            process_id: self.process_id,
            secret_key: self.secret_key,
            connect_timeout: self.connect_timeout,
        }
    }

    // ─── Internal Methods ─────────────────────────────────────

    /// Mark the connection broken because the server sent something the
    /// protocol does not allow here, and return the error describing it.
    #[cold]
    fn protocol_violation(&mut self, msg: String) -> PgError {
        self.broken = true;
        PgError::Protocol(msg)
    }

    /// Mark the connection broken because of the (protocol) error `err`
    /// raised while decoding a server message, and return it.
    #[cold]
    fn protocol_violation_err(&mut self, err: PgError) -> PgError {
        self.broken = true;
        err
    }

    // ─── Protocol state machine ───────────────────────────────

    /// Start of every operation that talks to the server: refuse a broken
    /// connection, and resynchronise one that a previous operation left in
    /// flight (bounded by the I/O timeout; marks it broken on failure).
    #[inline]
    fn begin_op(&mut self) -> PgResult<()> {
        if self.broken {
            return Err(PgError::ConnectionClosed);
        }
        if self.state != ProtoState::Idle {
            self.recover()?;
        }
        Ok(())
    }

    /// End of every operation: if it failed while its request was still in
    /// flight and the byte stream is intact (e.g. a server or client-side
    /// error), resynchronise right away so the connection is immediately
    /// reusable — or marked broken if that is not possible.
    #[inline]
    fn settle<T>(&mut self, res: PgResult<T>) -> PgResult<T> {
        if res.is_err() && self.state != ProtoState::Idle && !self.broken {
            let _ = self.recover();
        }
        res
    }

    /// Bring the protocol back to `Idle`: finish whatever the server is
    /// waiting for (Sync for an open portal, CopyFail for COPY IN) and
    /// consume everything up to the matching ReadyForQuery.  The whole
    /// recovery is bounded by the I/O timeout; on failure the connection is
    /// marked broken.
    fn recover(&mut self) -> PgResult<()> {
        let res = self.recover_inner();
        if res.is_err() {
            self.broken = true;
        }
        res
    }

    fn recover_inner(&mut self) -> PgResult<()> {
        if self.broken {
            return Err(PgError::ConnectionClosed);
        }
        let deadline = Instant::now() + self.io_timeout;
        let n = match self.state {
            ProtoState::Idle => return Ok(()),
            ProtoState::AwaitingReady | ProtoState::CopyOut => 0,
            ProtoState::NeedsSync => self.put_sync(0),
            ProtoState::CopyIn => self.put_copy_fail(0, "COPY aborted by the client"),
        };
        self.state = ProtoState::AwaitingReady;
        if n > 0 {
            self.flush_write_buf(n)?;
        }
        self.drain_to_ready_by(deadline)
    }

    /// Consume messages up to and including the next ReadyForQuery, bounded
    /// by the I/O timeout overall.  Marks the connection broken on failure.
    fn drain_to_ready(&mut self) -> PgResult<()> {
        let deadline = Instant::now() + self.io_timeout;
        let res = self.drain_to_ready_by(deadline);
        if res.is_err() {
            self.broken = true;
        }
        res
    }

    fn drain_to_ready_by(&mut self, deadline: Instant) -> PgResult<()> {
        loop {
            let msg_len = self.next_message_by(Some(deadline))?;
            let tag = BackendTag::from(self.read_buf[0]);
            match tag {
                BackendTag::ReadyForQuery => return self.on_ready_for_query(msg_len),
                BackendTag::CopyInResponse => {
                    // Whether a Sync must follow a CopyFail depends on how
                    // the COPY was started, which is unknown here.
                    self.broken = true;
                    return Err(PgError::Protocol(
                        "unexpected CopyInResponse while resynchronising".to_string(),
                    ));
                }
                _ => self.handle_async_or_skip(tag, msg_len)?,
            }
        }
    }

    /// Process the ReadyForQuery message of `msg_len` bytes at the front of
    /// `read_buf`: the outstanding request is complete and the connection is
    /// idle again.  A malformed message marks the connection broken.
    fn on_ready_for_query(&mut self, msg_len: usize) -> PgResult<()> {
        let status = codec::parse_ready_for_query(&self.read_buf[5..msg_len])
            .map_err(|e| self.protocol_violation_err(e))?;
        self.tx_status = status;
        self.state = ProtoState::Idle;
        self.consume_read(msg_len);
        Ok(())
    }

    /// Consume a message that is not part of the response being decoded:
    /// buffer notifications, dispatch notices, track run-time parameter
    /// changes and skip anything else (e.g. CloseComplete).
    ///
    /// Fails — marking the connection broken — on a malformed notification
    /// or parameter status, and when the server switches `client_encoding`
    /// away from UTF8 (e.g. `SET client_encoding = 'LATIN1'`): the driver
    /// reads and writes all text as UTF-8, so continuing would silently
    /// corrupt data.
    fn handle_async_or_skip(&mut self, tag: BackendTag, msg_len: usize) -> PgResult<()> {
        let body = &self.read_buf[5..msg_len];
        let res = match tag {
            BackendTag::NotificationResponse => {
                codec::parse_notification(body).map(|(process_id, channel, payload)| {
                    self.notifications.push_back(Notification {
                        process_id,
                        channel: channel.to_string(),
                        payload: payload.to_string(),
                    });
                })
            }
            BackendTag::NoticeResponse => {
                self.dispatch_notice(body);
                Ok(())
            }
            BackendTag::ParameterStatus => {
                codec::parse_parameter_status(body).and_then(|(name, value)| {
                    if name == "client_encoding" && !value.eq_ignore_ascii_case("UTF8") {
                        return Err(PgError::Protocol(format!(
                            "server switched client_encoding to {}; chopin-pg requires UTF8",
                            value
                        )));
                    }
                    match self.server_params.iter_mut().find(|(k, _)| k == name) {
                        Some(entry) => entry.1 = value.to_string(),
                        None => self
                            .server_params
                            .push((name.to_string(), value.to_string())),
                    }
                    Ok(())
                })
            }
            _ => Ok(()),
        };
        self.consume_read(msg_len);
        res.map_err(|e| self.protocol_violation_err(e))
    }

    /// Abort a COPY FROM STDIN that the server entered for a statement run
    /// through an API that cannot supply COPY data; the server then answers
    /// with ErrorResponse + ReadyForQuery.  With the extended protocol the
    /// request's own Sync was swallowed by COPY mode (the server ignores Sync
    /// while copying), so a fresh Sync must follow the CopyFail.
    fn abort_copy_in(&mut self, extended: bool) -> PgResult<()> {
        let mut n = self.put_copy_fail(0, "COPY FROM STDIN is only supported through copy_in()");
        if extended {
            n += self.put_sync(n);
        }
        self.state = ProtoState::AwaitingReady;
        self.flush_write_buf(n)
    }

    /// Cache a freshly prepared statement; a statement the LRU cache evicts
    /// is closed on the server with the next prepare request.
    fn cache_prepared(&mut self, sql: &str, param_oids: &[u32], stmt: &PreparedStatement) {
        if let Some(evicted) = self
            .stmt_cache
            .insert_prepared(sql, param_oids, stmt.clone())
        {
            self.pending_close.push(evicted);
        }
    }

    /// Record a CommandComplete message of `msg_len` bytes at the front of
    /// `read_buf` (it is not consumed): the command tag and affected-row
    /// count.  Commands that drop every prepared statement of the session
    /// (`DEALLOCATE ALL`, `DISCARD ALL`) also empty the statement cache, so
    /// no later request tries to use a statement that no longer exists.
    fn on_command_complete(&mut self, msg_len: usize) -> PgResult<()> {
        let (tag, rows_affected) = extract_command_complete(&self.read_buf[5..msg_len])
            .map_err(|e| self.protocol_violation_err(e))?;
        if tag == "DEALLOCATE ALL" || tag == "DISCARD ALL" {
            self.stmt_cache.clear();
            self.pending_close.clear();
        }
        self.last_command_tag = tag;
        self.last_affected_rows = rows_affected;
        Ok(())
    }

    /// Evict the cached statement `stmt_name` for `sql` after the server
    /// rejected it as stale while binding it (see
    /// [`is_stale_statement_error`]).
    ///
    /// The statement is also closed on the server (a no-op if it no longer
    /// exists) with the next prepare request.  `retryable` records that the
    /// failed request had not executed anything, so it may be re-run once —
    /// which [`take_stale_statement_retry`](Self::take_stale_statement_retry)
    /// only allows outside an explicit transaction block.
    fn invalidate_statement(&mut self, sql: &str, stmt_name: &Arc<str>, retryable: bool) {
        if !self.stmt_cache.invalidate(sql, stmt_name) {
            return;
        }
        self.pending_close.push(Arc::clone(stmt_name));
        self.stale_statement_retry = retryable;
    }

    /// Whether the request that just failed may be retried after evicting a
    /// stale cached statement: nothing of it executed, the connection is
    /// healthy and idle, and it ran outside an explicit transaction block
    /// (inside one, the error has aborted the transaction).  Consumes the
    /// flag, so a request is retried at most once.
    fn take_stale_statement_retry(&mut self) -> bool {
        std::mem::take(&mut self.stale_statement_retry)
            && !self.broken
            && self.state == ProtoState::Idle
            && self.tx_status == TransactionStatus::Idle
    }

    // ─── Message encoding helpers ─────────────────────────────
    //
    // Each `put_*` encodes one frontend message at `write_buf[pos..]`, first
    // growing the buffer to the message's exact encoded size, and returns the
    // number of bytes written.  No input size can make an encoder write past
    // the end of the buffer.

    #[inline]
    fn reserve_write(&mut self, needed: usize) {
        codec::ensure_buf_len(&mut self.write_buf, needed);
    }

    fn put_query(&mut self, pos: usize, sql: &str) -> PgResult<usize> {
        let len = codec::query_len(sql);
        codec::check_frontend_message_len(len)?;
        self.reserve_write(pos + len);
        Ok(codec::encode_query(&mut self.write_buf[pos..], sql))
    }

    /// Parse `sql` as `stmt_name`, declaring the parameter types `param_oids`.
    fn put_parse(
        &mut self,
        pos: usize,
        stmt_name: &str,
        sql: &str,
        param_oids: &[u32],
    ) -> PgResult<usize> {
        if param_oids.len() > codec::MAX_BIND_PARAMS {
            return Err(PgError::Protocol(format!(
                "too many query parameters: {} (the protocol limit is {})",
                param_oids.len(),
                codec::MAX_BIND_PARAMS
            )));
        }
        let len = codec::parse_len(stmt_name, sql, param_oids.len());
        codec::check_frontend_message_len(len)?;
        self.reserve_write(pos + len);
        Ok(codec::encode_parse_oids(
            &mut self.write_buf[pos..],
            stmt_name,
            sql,
            param_oids,
        ))
    }

    fn put_describe_statement(&mut self, pos: usize, stmt_name: &str) -> usize {
        self.reserve_write(pos + codec::describe_len(stmt_name));
        codec::encode_describe(
            &mut self.write_buf[pos..],
            DescribeTarget::Statement,
            stmt_name,
        )
    }

    /// Bind `values` (each in binary or text format as the value prefers)
    /// to `stmt`, requesting each result column in the format chosen when
    /// the statement was prepared.
    fn put_bind(
        &mut self,
        pos: usize,
        portal: &str,
        stmt: &PreparedStatement,
        values: &[PgValue],
    ) -> PgResult<usize> {
        codec::encode_bind_values(
            &mut self.write_buf,
            pos,
            portal,
            &stmt.name,
            values,
            &stmt.result_formats,
        )
    }

    fn put_execute(&mut self, pos: usize, portal: &str, max_rows: i32) -> usize {
        self.reserve_write(pos + codec::execute_len(portal));
        codec::encode_execute(&mut self.write_buf[pos..], portal, max_rows)
    }

    fn put_close(&mut self, pos: usize, target: CloseTarget, name: &str) -> usize {
        self.reserve_write(pos + codec::close_len(name));
        codec::encode_close(&mut self.write_buf[pos..], target, name)
    }

    fn put_sync(&mut self, pos: usize) -> usize {
        self.reserve_write(pos + codec::SIMPLE_MESSAGE_LEN);
        codec::encode_sync(&mut self.write_buf[pos..])
    }

    fn put_flush(&mut self, pos: usize) -> usize {
        self.reserve_write(pos + codec::SIMPLE_MESSAGE_LEN);
        codec::encode_flush(&mut self.write_buf[pos..])
    }

    fn put_copy_fail(&mut self, pos: usize, reason: &str) -> usize {
        self.reserve_write(pos + codec::copy_fail_len(reason));
        codec::encode_copy_fail(&mut self.write_buf[pos..], reason)
    }

    /// Send the first `n` bytes of `write_buf` as a request that the server
    /// answers with ReadyForQuery.  The connection is in flight from here
    /// until that ReadyForQuery is consumed.
    fn send_request(&mut self, n: usize) -> PgResult<()> {
        self.state = ProtoState::AwaitingReady;
        self.flush_write_buf(n)
    }

    // ─── Non-blocking read/write primitives ───────────────────

    /// Try to read data into the read buffer without blocking.
    /// Returns `Ok(n)` with bytes read, or `Err(PgError::WouldBlock)` if no
    /// data is available, or another error on failure (which marks the
    /// connection broken).
    pub fn try_fill_read_buf(&mut self) -> PgResult<usize> {
        self.ensure_read_space();

        match self.stream.read(&mut self.read_buf[self.read_pos..]) {
            Ok(0) => {
                self.broken = true;
                Err(PgError::ConnectionClosed)
            }
            Ok(n) => {
                self.read_pos += n;
                Ok(n)
            }
            Err(e) if is_retryable_io(&e) => Err(PgError::WouldBlock),
            Err(e) => {
                self.broken = true;
                Err(PgError::Io(e))
            }
        }
    }

    /// Try to write a buffer to the socket without blocking.
    /// Returns `Ok(n)` with bytes written, or `Err(PgError::WouldBlock)` if the
    /// socket is not writable.
    pub fn try_write(&mut self, data: &[u8]) -> PgResult<usize> {
        match self.stream.write(data) {
            Ok(n) => Ok(n),
            Err(e) if is_retryable_io(&e) => Err(PgError::WouldBlock),
            Err(e) => {
                self.broken = true;
                Err(PgError::Io(e))
            }
        }
    }

    /// Poll the socket for readability with a timeout.
    ///
    /// Uses the OS `poll(2)` syscall for efficient, zero-waste waiting.
    /// The thread sleeps in the kernel until data arrives or the timeout
    /// expires — no busy-loop, no `thread::sleep`.
    ///
    /// A `Timeout` from this public method does not by itself mark the
    /// connection broken (it may be used to wait for notifications on an
    /// idle connection); a timeout while a query is waiting for its response
    /// does.
    pub fn poll_read(&mut self, timeout: Duration) -> PgResult<usize> {
        let start = Instant::now();
        loop {
            match self.try_fill_read_buf() {
                Ok(n) => return Ok(n),
                Err(PgError::WouldBlock) => {
                    match wait_remaining(&self.stream, false, start, timeout) {
                        Ok(()) => {}
                        Err(PgError::Timeout) => return Err(PgError::Timeout),
                        Err(e) => {
                            self.broken = true;
                            return Err(e);
                        }
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Poll the socket for writability with a timeout.
    /// Writes all of `data` or times out.  Any failure marks the connection
    /// broken, since part of `data` may already have been sent.
    pub fn poll_write(&mut self, data: &[u8], timeout: Duration) -> PgResult<()> {
        let res = write_all_nonblocking(&mut self.stream, data, timeout);
        if res.is_err() {
            self.broken = true;
        }
        res
    }

    /// Internal: read more data into `read_buf`, waiting up to `timeout`.
    ///
    /// Only used while a response is expected, so *any* failure — including
    /// a timeout — leaves the stream at an unknown position and marks the
    /// connection broken.
    fn fill_read_buf(&mut self, timeout: Duration) -> PgResult<()> {
        let res = if self.nonblocking {
            self.poll_read(timeout).map(|_| ())
        } else {
            // Blocking path (only after the user called
            // `set_nonblocking(false)`).
            self.ensure_read_space();
            loop {
                match self.stream.read(&mut self.read_buf[self.read_pos..]) {
                    Ok(0) => break Err(PgError::ConnectionClosed),
                    Ok(n) => {
                        self.read_pos += n;
                        break Ok(());
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => break Err(PgError::Io(e)),
                }
            }
        };
        if res.is_err() {
            self.broken = true;
        }
        res
    }

    /// Return the length of the complete message at the front of `read_buf`,
    /// reading from the socket (each read bounded by the I/O timeout, or by
    /// the handshake deadline while connecting) until one is available.  A
    /// malformed or oversized message marks the connection broken.
    #[inline]
    fn next_message(&mut self) -> PgResult<usize> {
        self.next_message_by(self.handshake_deadline)
    }

    /// Like [`next_message`](Self::next_message), but additionally gives up
    /// (marking the connection broken) once `deadline` has passed.
    fn next_message_by(&mut self, deadline: Option<Instant>) -> PgResult<usize> {
        loop {
            match codec::message_complete(&self.read_buf[..self.read_pos]) {
                Ok(Some(n)) => return Ok(n),
                Ok(None) => {
                    let timeout = match deadline {
                        None => self.io_timeout,
                        Some(deadline) => match time_left(deadline) {
                            Ok(left) => left,
                            Err(e) => {
                                self.broken = true;
                                return Err(e);
                            }
                        },
                    };
                    self.fill_read_buf(timeout)?;
                }
                Err(e) => {
                    self.broken = true;
                    return Err(e);
                }
            }
        }
    }

    /// Internal: write the first `n` bytes of `self.write_buf` to the stream,
    /// bounded by the I/O timeout (or what is left of the handshake
    /// deadline while connecting).
    ///
    /// Any failure (including a timeout after a partial write) leaves the
    /// server with a partial request and marks the connection broken.
    fn flush_write_buf(&mut self, n: usize) -> PgResult<()> {
        let timeout = match self.handshake_deadline {
            None => Ok(self.io_timeout),
            Some(deadline) => time_left(deadline),
        };
        let res = if self.nonblocking {
            timeout.and_then(|timeout| {
                write_all_nonblocking(&mut self.stream, &self.write_buf[..n], timeout)
            })
        } else {
            self.stream
                .write_all(&self.write_buf[..n])
                .and_then(|()| self.stream.flush())
                .map_err(PgError::Io)
        };
        if res.is_err() {
            self.broken = true;
        }
        res
    }

    /// Ensure there is room in read_buf for at least one read call.
    fn ensure_read_space(&mut self) {
        if self.read_pos == self.read_buf.len() {
            if self.read_pos >= 5
                && let Some(header) = codec::decode_header(&self.read_buf)
            {
                // Guard against malicious or corrupt servers advertising a
                // length that exceeds our safety limit — do not allocate.
                // The overflow will be caught as Err(BufferOverflow) by the
                // next call to message_complete().
                if header.length as usize > codec::MAX_MESSAGE_SIZE {
                    return;
                }
                let total = 1 + header.length as usize;
                if total > self.read_pos {
                    self.ensure_read_capacity(total - self.read_pos);
                    return;
                }
            }
            self.ensure_read_capacity(8192);
        }
    }

    fn consume_read(&mut self, n: usize) {
        self.read_buf.copy_within(n..self.read_pos, 0);
        self.read_pos -= n;
    }

    fn ensure_read_capacity(&mut self, additional: usize) {
        if self.read_pos + additional > self.read_buf.len() {
            let new_len = (self.read_pos + additional).max(self.read_buf.len() * 2);
            self.read_buf.resize(new_len, 0);
        }
    }

    fn read_query_results(&mut self) -> PgResult<Vec<Row>> {
        let mut rows = Vec::new();
        let mut columns_rc: Arc<Vec<codec::ColumnDesc>> = Arc::new(Vec::new());

        loop {
            let msg_len = self.next_message()?;
            let tag = BackendTag::from(self.read_buf[0]);
            match tag {
                BackendTag::RowDescription => {
                    let columns = codec::parse_row_description(&self.read_buf[5..msg_len])
                        .map_err(|e| self.protocol_violation_err(e))?;
                    columns_rc = Arc::new(columns);
                }
                BackendTag::DataRow => {
                    let row =
                        Row::from_data_row(Arc::clone(&columns_rc), &self.read_buf[5..msg_len])
                            .map_err(|e| self.protocol_violation_err(e))?;
                    rows.push(row);
                }
                BackendTag::CommandComplete => self.on_command_complete(msg_len)?,
                BackendTag::EmptyQueryResponse => {}
                BackendTag::ReadyForQuery => {
                    self.on_ready_for_query(msg_len)?;
                    return Ok(rows);
                }
                BackendTag::ErrorResponse => {
                    let err = self.parse_error(&self.read_buf[5..msg_len]);
                    self.consume_read(msg_len);
                    let _ = self.drain_to_ready();
                    return Err(err);
                }
                BackendTag::CopyInResponse => {
                    // query_simple cannot supply COPY data: abort the COPY
                    // so the server answers with an error + ReadyForQuery.
                    self.consume_read(msg_len);
                    self.abort_copy_in(false)?;
                    continue;
                }
                _ => {
                    self.handle_async_or_skip(tag, msg_len)?;
                    continue;
                }
            }
            self.consume_read(msg_len);
        }
    }

    /// Read the response to Bind + Execute + Sync of the prepared statement
    /// `stmt` (`cached`: taken from the statement cache).
    fn read_extended_results(
        &mut self,
        sql: &str,
        stmt: &PreparedStatement,
        cached: bool,
    ) -> PgResult<Vec<Row>> {
        let mut rows = Vec::new();
        let mut bound = false;

        loop {
            let msg_len = self.next_message()?;
            let tag = BackendTag::from(self.read_buf[0]);
            match tag {
                BackendTag::BindComplete => bound = true,
                BackendTag::DataRow => {
                    let row =
                        Row::from_data_row(Arc::clone(&stmt.columns), &self.read_buf[5..msg_len])
                            .map_err(|e| self.protocol_violation_err(e))?;
                    rows.push(row);
                }
                BackendTag::CommandComplete => self.on_command_complete(msg_len)?,
                BackendTag::ReadyForQuery => {
                    self.on_ready_for_query(msg_len)?;
                    return Ok(rows);
                }
                BackendTag::ErrorResponse => {
                    let err = self.parse_error_with_context(&self.read_buf[5..msg_len], sql);
                    self.consume_read(msg_len);
                    let _ = self.drain_to_ready();
                    if cached && !bound && is_stale_statement_error(&err) {
                        // Failed at Bind: nothing executed.
                        self.invalidate_statement(sql, &stmt.name, true);
                    }
                    return Err(err);
                }
                BackendTag::CopyInResponse => {
                    // query() cannot supply COPY data: abort the COPY so the
                    // server answers with an error + ReadyForQuery.
                    self.consume_read(msg_len);
                    self.abort_copy_in(true)?;
                    continue;
                }
                BackendTag::ParseComplete
                | BackendTag::ParameterDescription
                | BackendTag::RowDescription
                | BackendTag::NoData => {
                    return Err(self.protocol_violation(format!(
                        "unexpected {:?} in response to Bind/Execute",
                        tag
                    )));
                }
                _ => {
                    self.handle_async_or_skip(tag, msg_len)?;
                    continue;
                }
            }
            self.consume_read(msg_len);
        }
    }

    fn parse_error(&self, body: &[u8]) -> PgError {
        let fields = codec::parse_error_fields(body);
        PgError::from_fields(&fields)
    }

    /// Parse an error and attach query context for better debugging.
    fn parse_error_with_context(&self, body: &[u8], query: &str) -> PgError {
        let fields = codec::parse_error_fields(body);
        let mut err = PgError::from_fields(&fields);
        if let PgError::Server(ref mut server_err) = err
            && server_err.internal_query.is_none()
        {
            server_err.internal_query = Some(query.to_string());
        }
        err
    }

    /// Dispatch a NoticeResponse to the registered handler.
    fn dispatch_notice(&self, body: &[u8]) {
        if let Some(ref handler) = self.notice_handler {
            let fields = codec::parse_error_fields(body);
            let mut severity = "";
            let mut code = "";
            let mut message = "";
            for (field_type, value) in &fields {
                match field_type {
                    b'S' => severity = value,
                    b'C' => code = value,
                    b'M' => message = value,
                    _ => {}
                }
            }
            handler(severity, code, message);
        }
    }
}

/// Convert query parameters to the values that are bound.
fn to_values(params: &[&dyn ToSql]) -> Vec<PgValue> {
    params.iter().map(|p| p.to_sql()).collect()
}

/// Fill `oids` (cleared first) with the parameter type OIDs to declare for
/// `params` / their `values` (see [`types::param_type_oid`]).
fn fill_param_oids(oids: &mut Vec<u32>, params: &[&dyn ToSql], values: &[PgValue]) {
    oids.clear();
    oids.extend(
        values
            .iter()
            .zip(params)
            .map(|(v, p)| types::param_type_oid(v, p.type_oid())),
    );
}

/// Extract the command tag and affected row count from a CommandComplete body.
/// This is a free function (not a method) to avoid borrow conflicts when
/// `body` is a slice of the connection's read buffer.
fn extract_command_complete(body: &[u8]) -> PgResult<(String, u64)> {
    let tag = codec::parse_command_complete(body)?;
    let affected_rows = tag
        .rsplit(' ')
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0);
    Ok((tag.to_string(), affected_rows))
}

/// Errors with which the server rejects a *cached* prepared statement that
/// has gone stale:
/// - `0A000` (feature_not_supported) — "cached plan must not change result
///   type": a table it reads changed shape (e.g. `SELECT *` after
///   `ALTER TABLE … ADD COLUMN`);
/// - `26000` (invalid_sql_statement_name) — the statement no longer exists
///   (e.g. after `DEALLOCATE`).
///
/// Only meaningful for an error raised while *binding* a statement taken
/// from the cache, i.e. before anything executed.
fn is_stale_statement_error(err: &PgError) -> bool {
    matches!(err.sql_state(), Some("0A000") | Some("26000"))
}

/// `WouldBlock` / `Interrupted`: the operation should simply be retried once
/// the socket is ready.
#[inline]
fn is_retryable_io(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
    )
}

/// Wait until the socket is readable (`write == false`) or writable, for at
/// most `timeout`.  Uses `poll(2)` — the thread sleeps in the kernel.
#[cfg(unix)]
fn wait_socket(stream: &PgStream, write: bool, timeout: Duration) -> PgResult<()> {
    let events = if write { libc::POLLOUT } else { libc::POLLIN };
    let mut pfd = libc::pollfd {
        fd: stream.as_raw_fd(),
        events,
        revents: 0,
    };
    // Round up so a sub-millisecond remainder does not become a busy poll(0).
    let timeout_ms = timeout.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
    let ret = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if ret < 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() == std::io::ErrorKind::Interrupted {
            return Ok(()); // EINTR — caller will retry
        }
        return Err(PgError::Io(e));
    }
    if ret == 0 {
        return Err(PgError::Timeout);
    }
    if pfd.revents & events != 0 {
        // Ready (possibly together with HUP/ERR): let the read or write
        // itself report EOF or the error, so buffered data — such as a FATAL
        // ErrorResponse sent just before the server closed — is not lost.
        return Ok(());
    }
    if pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
        return Err(PgError::ConnectionClosed);
    }
    Ok(())
}

#[cfg(not(unix))]
fn wait_socket(_stream: &PgStream, _write: bool, _timeout: Duration) -> PgResult<()> {
    std::thread::sleep(Duration::from_micros(50));
    Ok(())
}

/// Wait for socket readiness with whatever is left of `timeout` since `start`.
fn wait_remaining(
    stream: &PgStream,
    write: bool,
    start: Instant,
    timeout: Duration,
) -> PgResult<()> {
    let elapsed = start.elapsed();
    if elapsed >= timeout {
        return Err(PgError::Timeout);
    }
    wait_socket(stream, write, timeout - elapsed)
}

/// Write all of `data` to a non-blocking stream, waiting for writability as
/// needed, then flush whatever the stream still buffers internally (TLS
/// records).  Fails with `Timeout` if this takes longer than `timeout`.
fn write_all_nonblocking(stream: &mut PgStream, data: &[u8], timeout: Duration) -> PgResult<()> {
    let start = Instant::now();
    let mut written = 0;
    while written < data.len() {
        match stream.write(&data[written..]) {
            Ok(0) => {
                return Err(PgError::Io(std::io::Error::from(
                    std::io::ErrorKind::WriteZero,
                )));
            }
            Ok(n) => written += n,
            Err(e) if is_retryable_io(&e) => wait_remaining(stream, true, start, timeout)?,
            Err(e) => return Err(PgError::Io(e)),
        }
    }
    loop {
        match stream.flush() {
            Ok(()) => return Ok(()),
            Err(e) if is_retryable_io(&e) => wait_remaining(stream, true, start, timeout)?,
            Err(e) => return Err(PgError::Io(e)),
        }
    }
}

impl Drop for PgConnection {
    fn drop(&mut self) {
        // A broken or busy connection is simply closed: its stream position
        // is unknown, and a blocking write could hang if the server is not
        // reading (e.g. after a write timeout).
        if self.broken || self.state != ProtoState::Idle {
            return;
        }
        // Switch to blocking mode so the Terminate message is reliably sent.
        // On a non-blocking socket write_all may fail with WouldBlock,
        // silently leaving the server-side session open.
        if self.nonblocking {
            let _ = self.stream.set_nonblocking(false);
        }
        self.reserve_write(codec::SIMPLE_MESSAGE_LEN);
        let n = codec::encode_terminate(&mut self.write_buf);
        let _ = self.stream.write_all(&self.write_buf[..n]);
        let _ = self.stream.flush();
    }
}

// ─── CancelToken ──────────────────────────────────────────────

/// Cancel token for interrupting a running backend query.
///
/// Obtained via [`PgConnection::cancel_token`].  The token is cheap to
/// clone and can be stored or sent to another worker.  Calling
/// [`CancelToken::send`] opens a new, short-lived connection to the same
/// PostgreSQL server and sends a `CancelRequest` message, which causes the
/// backend to interrupt the currently executing query and return a server
/// error with SQLSTATE `57014` (`query_canceled`) to the original
/// connection.
///
/// # Notes
/// - A successful `send()` does **not** guarantee the query was cancelled —
///   it may have already completed.
/// - The original connection stays open and valid after cancellation.
#[derive(Debug, Clone)]
pub struct CancelToken {
    host: String,
    port: u16,
    socket_dir: Option<String>,
    /// Backend process ID (from `BackendKeyData`).
    process_id: i32,
    /// Backend secret key (from `BackendKeyData`).
    secret_key: i32,
    /// Bound on connecting to the server (the connection's
    /// `connect_timeout`).
    connect_timeout: Option<Duration>,
}

impl CancelToken {
    /// Send a cancel request to the PostgreSQL backend.
    ///
    /// Opens a fresh TCP (or Unix domain socket) connection to the server,
    /// sends the 16-byte `CancelRequest` message, and closes immediately.
    pub fn send(&self) -> PgResult<()> {
        use std::io::Write as _;

        // CancelRequest wire format (no message type byte, just raw bytes):
        //   Int32(16)         — total message length including self
        //   Int32(80877102)   — cancel request code (1234 << 16 | 5678)
        //   Int32(process_id) — backend PID
        //   Int32(secret_key) — backend secret key
        let mut msg = [0u8; 16];
        msg[0..4].copy_from_slice(&16i32.to_be_bytes());
        msg[4..8].copy_from_slice(&80877102i32.to_be_bytes());
        msg[8..12].copy_from_slice(&self.process_id.to_be_bytes());
        msg[12..16].copy_from_slice(&self.secret_key.to_be_bytes());

        if let Some(ref dir) = self.socket_dir {
            #[cfg(unix)]
            {
                use std::os::unix::net::UnixStream;
                let path = format!("{}/.s.PGSQL.{}", dir, self.port);
                UnixStream::connect(path)
                    .map_err(PgError::Io)?
                    .write_all(&msg)
                    .map_err(PgError::Io)
            }
            #[cfg(not(unix))]
            {
                let _ = dir;
                Err(PgError::Protocol(
                    "Unix domain sockets not supported on this platform".to_string(),
                ))
            }
        } else {
            let deadline = self.connect_timeout.map(|t| Instant::now() + t);
            let mut tcp = connect_tcp(&self.host, self.port, deadline)?;
            if let Some(deadline) = deadline {
                let _ = tcp.set_write_timeout(Some(time_left(deadline)?));
            }
            tcp.write_all(&msg).map_err(PgError::Io)
        }
    }
}

// ─── Cursor ───────────────────────────────────────────────────

/// A server-side streaming cursor backed by a named PostgreSQL portal.
///
/// Created by [`PgConnection::query_cursor`]. Call [`fetch`](Cursor::fetch)
/// repeatedly to retrieve rows in batches. The cursor is automatically
/// closed when dropped.
///
/// The connection is exclusively borrowed for the lifetime of the cursor —
/// no other queries can run while the cursor is open.
pub struct Cursor<'a> {
    conn: &'a mut PgConnection,
    portal_name: String,
    fetch_size: usize,
    /// True once the server has sent `CommandComplete` (no more rows).
    exhausted: bool,
    /// Column layout shared by all fetched rows.
    columns: Arc<Vec<codec::ColumnDesc>>,
}

impl<'a> Cursor<'a> {
    /// Fetch the next batch of up to `fetch_size` rows.
    ///
    /// Returns an empty `Vec` when no more rows are available.
    pub fn fetch(&mut self) -> PgResult<Vec<Row>> {
        if self.exhausted {
            return Ok(Vec::new());
        }
        if self.conn.broken {
            self.exhausted = true;
            return Err(PgError::ConnectionClosed);
        }
        let res = self.fetch_inner();
        if res.is_err() {
            self.exhausted = true;
        }
        self.conn.settle(res)
    }

    fn fetch_inner(&mut self) -> PgResult<Vec<Row>> {
        let conn = &mut *self.conn;

        // Encode Execute(portal, fetch_size) + Flush.
        let fetch_size = i32::try_from(self.fetch_size).unwrap_or(i32::MAX);
        let mut pos = conn.put_execute(0, &self.portal_name, fetch_size);
        pos += conn.put_flush(pos);
        conn.flush_write_buf(pos)?;

        let mut rows = Vec::new();
        loop {
            let msg_len = conn.next_message()?;
            let tag = BackendTag::from(conn.read_buf[0]);
            match tag {
                BackendTag::DataRow => {
                    let row =
                        Row::from_data_row(Arc::clone(&self.columns), &conn.read_buf[5..msg_len])
                            .map_err(|e| conn.protocol_violation_err(e))?;
                    rows.push(row);
                    conn.consume_read(msg_len);
                }
                BackendTag::PortalSuspended => {
                    // More rows available; caller may call fetch() again.
                    conn.consume_read(msg_len);
                    return Ok(rows);
                }
                BackendTag::CommandComplete => {
                    conn.on_command_complete(msg_len)?;
                    conn.consume_read(msg_len);
                    self.exhausted = true;
                    // Send Sync to finalize the pipeline and receive ReadyForQuery.
                    conn.recover()?;
                    return Ok(rows);
                }
                BackendTag::ErrorResponse => {
                    let err = conn
                        .parse_error_with_context(&conn.read_buf[5..msg_len], &self.portal_name);
                    conn.consume_read(msg_len);
                    // Sync (unless one was already sent) + drain to restore a
                    // clean protocol state.
                    let _ = conn.recover();
                    return Err(err);
                }
                BackendTag::CopyInResponse => {
                    // Only a Flush follows the Execute, so CopyFail + Sync
                    // yields an ErrorResponse and exactly one ReadyForQuery.
                    conn.consume_read(msg_len);
                    conn.abort_copy_in(true)?;
                }
                _ => conn.handle_async_or_skip(tag, msg_len)?,
            }
        }
    }
}

impl Drop for Cursor<'_> {
    fn drop(&mut self) {
        if self.exhausted || self.conn.broken {
            return; // Protocol is already in a clean state (or beyond repair).
        }
        if self.conn.state != ProtoState::NeedsSync {
            let _ = self.conn.recover();
            return;
        }
        // The named portal is still open on the server (it would survive the
        // Sync inside an explicit transaction block).  Close it and sync to
        // prevent resource leaks.
        let conn = &mut *self.conn;
        let mut pos = conn.put_close(0, CloseTarget::Portal, &self.portal_name);
        pos += conn.put_sync(pos);
        conn.state = ProtoState::AwaitingReady;
        if conn.flush_write_buf(pos).is_ok() {
            // drain_to_ready() marks the connection broken on failure.
            let _ = conn.drain_to_ready();
        }
    }
}

// ─── Transaction ──────────────────────────────────────────────
/// A transaction guard. Ensures the transaction is committed or rolled back.
/// methods as `PgConnection`. On drop, if neither `commit` nor `rollback`
/// was called, automatically rolls back.
pub struct Transaction<'a> {
    conn: &'a mut PgConnection,
    finished: bool,
    /// If Some, this is a nested transaction backed by a SAVEPOINT.
    savepoint_name: Option<String>,
    /// Counter for generating unique savepoint names in nested calls.
    savepoint_counter: u32,
}

impl<'a> Transaction<'a> {
    /// Commit this transaction (or release savepoint if nested).
    pub fn commit(&mut self) -> PgResult<()> {
        if !self.finished {
            self.finished = true;
            if let Some(ref name) = self.savepoint_name {
                self.conn.release_savepoint(name)
            } else {
                self.conn.commit()
            }
        } else {
            Ok(())
        }
    }

    /// Rollback this transaction (or rollback to savepoint if nested).
    pub fn rollback(&mut self) -> PgResult<()> {
        if !self.finished {
            self.finished = true;
            if let Some(ref name) = self.savepoint_name {
                self.conn.rollback_to(name)
            } else {
                self.conn.rollback()
            }
        } else {
            Ok(())
        }
    }

    /// Execute a nested transaction using a SAVEPOINT.
    ///
    /// Creates a savepoint, calls the closure, and either releases
    /// (on success) or rolls back to the savepoint (on error/drop).
    ///
    /// Nesting is unlimited — each level creates a new savepoint.
    ///
    /// # Example
    /// ```ignore
    /// conn.transaction(|tx| {
    ///     tx.execute("INSERT INTO users (name) VALUES ($1)", &[&"Alice"])?;
    ///     tx.transaction(|nested| {
    ///         nested.execute("INSERT INTO logs (msg) VALUES ($1)", &[&"nested"])?;
    ///         Ok(())
    ///     })?;
    ///     Ok(())
    /// })?;
    /// ```
    pub fn transaction<F, T>(&mut self, f: F) -> PgResult<T>
    where
        F: FnOnce(&mut Transaction<'_>) -> PgResult<T>,
    {
        self.savepoint_counter += 1;
        let sp_name = format!("chopin_sp_{}", self.savepoint_counter);
        self.conn.savepoint(&sp_name)?;
        let mut nested = Transaction {
            conn: self.conn,
            finished: false,
            savepoint_name: Some(sp_name),
            savepoint_counter: 0,
        };
        match f(&mut nested) {
            Ok(val) => {
                nested.commit()?;
                Ok(val)
            }
            Err(e) => {
                let _ = nested.rollback();
                Err(e)
            }
        }
    }

    /// Execute a simple query (no parameters).
    pub fn query_simple(&mut self, sql: &str) -> PgResult<Vec<Row>> {
        self.conn.query_simple(sql)
    }

    /// Execute a parameterized query.
    pub fn query(&mut self, sql: &str, params: &[&dyn ToSql]) -> PgResult<Vec<Row>> {
        self.conn.query(sql, params)
    }

    /// Execute a query expecting exactly one row.
    pub fn query_one(&mut self, sql: &str, params: &[&dyn ToSql]) -> PgResult<Row> {
        self.conn.query_one(sql, params)
    }

    /// Execute a query expecting zero or one row.
    pub fn query_opt(&mut self, sql: &str, params: &[&dyn ToSql]) -> PgResult<Option<Row>> {
        self.conn.query_opt(sql, params)
    }

    /// Execute a statement that returns no rows.
    pub fn execute(&mut self, sql: &str, params: &[&dyn ToSql]) -> PgResult<u64> {
        self.conn.execute(sql, params)
    }

    /// Create a savepoint within this transaction.
    pub fn savepoint(&mut self, name: &str) -> PgResult<()> {
        self.conn.savepoint(name)
    }

    /// Rollback to a savepoint.
    pub fn rollback_to(&mut self, name: &str) -> PgResult<()> {
        self.conn.rollback_to(name)
    }

    /// Release a savepoint.
    pub fn release_savepoint(&mut self, name: &str) -> PgResult<()> {
        self.conn.release_savepoint(name)
    }

    /// Get the transaction status.
    pub fn status(&self) -> TransactionStatus {
        self.conn.transaction_status()
    }
}

impl<'a> Drop for Transaction<'a> {
    fn drop(&mut self) {
        if !self.finished {
            // Auto-rollback on drop (savepoint if nested, full rollback otherwise)
            if let Some(ref name) = self.savepoint_name {
                let _ = self.conn.rollback_to(name);
            } else {
                let _ = self.conn.rollback();
            }
        }
    }
}

// ─── COPY Writer ──────────────────────────────────────────────

/// COPY writer for streaming data into PostgreSQL via COPY FROM STDIN.
///
/// Complete the operation with [`finish`](CopyWriter::finish) or abort it
/// with [`fail`](CopyWriter::fail).  If the writer is dropped without either
/// (e.g. an early `?` return), the COPY is aborted with CopyFail and the
/// connection is resynchronised, bounded by the I/O timeout; if that is not
/// possible the connection is marked broken.
pub struct CopyWriter<'a> {
    conn: &'a mut PgConnection,
}

impl<'a> CopyWriter<'a> {
    /// Write a chunk of COPY data.
    pub fn write_data(&mut self, data: &[u8]) -> PgResult<()> {
        let conn = &mut *self.conn;
        if conn.broken {
            return Err(PgError::ConnectionClosed);
        }
        if conn.state != ProtoState::CopyIn {
            return Err(PgError::Protocol(
                "COPY FROM STDIN is no longer in progress".to_string(),
            ));
        }
        let len = codec::copy_data_len(data.len());
        codec::check_frontend_message_len(len)?;
        conn.reserve_write(len);
        let n = codec::encode_copy_data(&mut conn.write_buf, data);
        conn.flush_write_buf(n)
    }

    /// Abort the COPY operation with an error message.
    ///
    /// Sends a CopyFail message to the server. The server will respond
    /// with an ErrorResponse and then ReadyForQuery. The connection
    /// remains usable after this call.
    pub fn fail(self, reason: &str) -> PgResult<()> {
        let conn = &mut *self.conn;
        if conn.broken {
            return Err(PgError::ConnectionClosed);
        }
        if conn.state != ProtoState::CopyIn {
            return conn.recover();
        }
        let n = conn.put_copy_fail(0, reason);
        conn.state = ProtoState::AwaitingReady;
        conn.flush_write_buf(n)?;
        // Drain to ReadyForQuery (the server sends the expected
        // ErrorResponse acknowledging the CopyFail first).
        conn.drain_to_ready()
    }

    /// Write a text row (tab-separated values with newline).
    pub fn write_row(&mut self, columns: &[&str]) -> PgResult<()> {
        let line = columns.join("\t") + "\n";
        self.write_data(line.as_bytes())
    }

    /// Finish the COPY operation successfully.
    ///
    /// Returns the number of rows copied.  If the server rejects the data
    /// (e.g. a constraint violation), its error is returned after the
    /// connection has been brought back to a clean state.
    pub fn finish(self) -> PgResult<u64> {
        let conn = &mut *self.conn;
        if conn.broken {
            return Err(PgError::ConnectionClosed);
        }
        let res = Self::finish_inner(conn);
        conn.settle(res)
    }

    fn finish_inner(conn: &mut PgConnection) -> PgResult<u64> {
        if conn.state != ProtoState::CopyIn {
            return Err(PgError::Protocol(
                "COPY FROM STDIN is no longer in progress".to_string(),
            ));
        }
        conn.reserve_write(codec::SIMPLE_MESSAGE_LEN);
        let n = codec::encode_copy_done(&mut conn.write_buf);
        conn.state = ProtoState::AwaitingReady;
        conn.flush_write_buf(n)?;

        // Read CommandComplete + ReadyForQuery (or ErrorResponse + RFQ).
        loop {
            let msg_len = conn.next_message()?;
            let tag = BackendTag::from(conn.read_buf[0]);
            match tag {
                BackendTag::CommandComplete => {
                    conn.on_command_complete(msg_len)?;
                    conn.consume_read(msg_len);
                }
                BackendTag::ReadyForQuery => {
                    conn.on_ready_for_query(msg_len)?;
                    return Ok(conn.last_affected_rows);
                }
                BackendTag::ErrorResponse => {
                    let err = conn.parse_error(&conn.read_buf[5..msg_len]);
                    conn.consume_read(msg_len);
                    let _ = conn.drain_to_ready();
                    return Err(err);
                }
                _ => conn.handle_async_or_skip(tag, msg_len)?,
            }
        }
    }
}

impl Drop for CopyWriter<'_> {
    fn drop(&mut self) {
        // Dropped without finish()/fail(): abort the COPY (CopyFail) and
        // drain to ReadyForQuery; recover() marks the connection broken if
        // that fails.
        if self.conn.state == ProtoState::CopyIn && !self.conn.broken {
            let _ = self.conn.recover();
        }
    }
}

// ─── COPY Reader ──────────────────────────────────────────────

/// COPY reader for receiving data from PostgreSQL via COPY TO STDOUT.
///
/// If the reader is dropped before the COPY has completed, the remaining
/// output is drained (bounded by the I/O timeout); if that is not possible
/// the connection is marked broken.
pub struct CopyReader<'a> {
    conn: &'a mut PgConnection,
    done: bool,
}

impl<'a> CopyReader<'a> {
    /// Read the next chunk of COPY data.
    /// Returns None when the COPY operation is complete.
    pub fn read_data(&mut self) -> PgResult<Option<Vec<u8>>> {
        if self.done {
            return Ok(None);
        }
        if self.conn.broken {
            self.done = true;
            return Err(PgError::ConnectionClosed);
        }
        let res = Self::read_data_inner(self.conn);
        if !matches!(res, Ok(Some(_))) {
            self.done = true;
        }
        self.conn.settle(res)
    }

    fn read_data_inner(conn: &mut PgConnection) -> PgResult<Option<Vec<u8>>> {
        loop {
            // next_message() only reads from the socket when the buffer does
            // not already hold a complete message, so CopyData / CopyDone /
            // ReadyForQuery bytes received in one segment are processed
            // without blocking.
            let msg_len = conn.next_message()?;
            let tag = BackendTag::from(conn.read_buf[0]);
            match tag {
                BackendTag::CopyData => {
                    let data = conn.read_buf[5..msg_len].to_vec();
                    conn.consume_read(msg_len);
                    return Ok(Some(data));
                }
                BackendTag::CopyDone => {
                    conn.consume_read(msg_len);
                    // Continue to receive CommandComplete + ReadyForQuery
                    conn.state = ProtoState::AwaitingReady;
                }
                BackendTag::CommandComplete => {
                    conn.on_command_complete(msg_len)?;
                    conn.consume_read(msg_len);
                }
                BackendTag::ReadyForQuery => {
                    conn.on_ready_for_query(msg_len)?;
                    return Ok(None);
                }
                BackendTag::ErrorResponse => {
                    let err = conn.parse_error(&conn.read_buf[5..msg_len]);
                    conn.consume_read(msg_len);
                    // The server follows the error with ReadyForQuery.
                    let _ = conn.drain_to_ready();
                    return Err(err);
                }
                _ => conn.handle_async_or_skip(tag, msg_len)?,
            }
        }
    }

    /// Read all remaining COPY data into a single Vec.
    pub fn read_all(&mut self) -> PgResult<Vec<u8>> {
        let mut result = Vec::new();
        while let Some(chunk) = self.read_data()? {
            result.extend_from_slice(&chunk);
        }
        Ok(result)
    }

    /// Check if the COPY operation is complete.
    pub fn is_done(&self) -> bool {
        self.done
    }
}

impl Drop for CopyReader<'_> {
    fn drop(&mut self) {
        // Dropped before the end of the COPY output: drain the rest (bounded
        // by the I/O timeout); recover() marks the connection broken if that
        // fails.
        if self.conn.state != ProtoState::Idle && !self.conn.broken {
            let _ = self.conn.recover();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ─── PgConfig::new ────────────────────────────────────────────────────────

    #[test]
    fn test_pgconfig_new_fields() {
        let cfg = PgConfig::new("db.example.com", 5432, "alice", "s3cret", "mydb");
        assert_eq!(cfg.host, "db.example.com");
        assert_eq!(cfg.port, 5432);
        assert_eq!(cfg.user, "alice");
        assert_eq!(cfg.password, "s3cret");
        assert_eq!(cfg.database, "mydb");
        assert!(cfg.socket_dir.is_none());
    }

    #[test]
    fn test_pgconfig_new_custom_port() {
        let cfg = PgConfig::new("host", 9999, "u", "p", "d");
        assert_eq!(cfg.port, 9999);
    }

    #[test]
    fn test_pgconfig_with_socket_dir_sets_field() {
        let cfg =
            PgConfig::new("localhost", 5432, "u", "p", "d").with_socket_dir("/var/run/postgresql");
        assert_eq!(cfg.socket_dir.as_deref(), Some("/var/run/postgresql"));
    }

    #[test]
    fn test_pgconfig_clone_preserves_all_fields() {
        let cfg = PgConfig::new("h", 1234, "u", "p", "db").with_socket_dir("/tmp");
        let cloned = cfg.clone();
        assert_eq!(cloned.host, "h");
        assert_eq!(cloned.port, 1234);
        assert_eq!(cloned.user, "u");
        assert_eq!(cloned.password, "p");
        assert_eq!(cloned.database, "db");
        assert_eq!(cloned.socket_dir, Some("/tmp".to_string()));
    }

    #[test]
    fn test_pgconfig_debug_contains_host() {
        let cfg = PgConfig::new("myhost", 5432, "u", "p", "d");
        let s = format!("{:?}", cfg);
        assert!(s.contains("myhost"), "Debug must include host: {}", s);
    }

    // ─── PgConfig::from_url — happy paths ────────────────────────────────────

    #[test]
    fn test_from_url_basic_postgres_scheme() {
        let cfg = PgConfig::from_url("postgres://bob:hunter2@dbhost:5432/appdb").unwrap();
        assert_eq!(cfg.host, "dbhost");
        assert_eq!(cfg.port, 5432);
        assert_eq!(cfg.user, "bob");
        assert_eq!(cfg.password, "hunter2");
        assert_eq!(cfg.database, "appdb");
        assert!(cfg.socket_dir.is_none());
    }

    #[test]
    fn test_from_url_postgresql_scheme() {
        let cfg = PgConfig::from_url("postgresql://u:p@host:5432/db").unwrap();
        assert_eq!(cfg.host, "host");
        assert_eq!(cfg.user, "u");
    }

    #[test]
    fn test_from_url_default_port() {
        // When no port is given, should default to 5432
        let cfg = PgConfig::from_url("postgres://u:p@myhost/mydb").unwrap();
        assert_eq!(cfg.port, 5432);
        assert_eq!(cfg.host, "myhost");
    }

    #[test]
    fn test_from_url_no_password() {
        // user only, no colon → password is empty string
        let cfg = PgConfig::from_url("postgres://alice@host:5432/db").unwrap();
        assert_eq!(cfg.user, "alice");
        assert_eq!(cfg.password, "");
    }

    #[test]
    fn test_from_url_custom_port() {
        let cfg = PgConfig::from_url("postgres://u:p@host:9000/db").unwrap();
        assert_eq!(cfg.port, 9000);
    }

    #[test]
    fn test_from_url_unix_socket_query_param() {
        let cfg = PgConfig::from_url("postgres://u:p@/db?host=/var/run/postgresql").unwrap();
        assert_eq!(cfg.socket_dir.as_deref(), Some("/var/run/postgresql"));
        assert_eq!(cfg.database, "db");
    }

    #[test]
    fn test_from_url_unix_socket_percent_encoded() {
        let cfg = PgConfig::from_url("postgres://u:p@%2Fvar%2Frun%2Fpostgresql/db").unwrap();
        assert_eq!(cfg.socket_dir.as_deref(), Some("/var/run/postgresql"));
        assert_eq!(cfg.database, "db");
    }

    // ─── PgConfig::from_url — error paths ────────────────────────────────────

    #[test]
    fn test_from_url_invalid_scheme_errors() {
        let result = PgConfig::from_url("mysql://u:p@host/db");
        assert!(result.is_err(), "Non-postgres scheme must fail");
    }

    #[test]
    fn test_from_url_missing_at_symbol_errors() {
        let result = PgConfig::from_url("postgres://no-at-sign/db");
        assert!(result.is_err(), "URL without @ must fail");
    }

    #[test]
    fn test_from_url_missing_database_errors() {
        // No "/" after host — no database segment
        let result = PgConfig::from_url("postgres://u:p@host");
        assert!(result.is_err(), "URL without database must fail");
    }

    #[test]
    fn test_from_url_invalid_port_errors() {
        let result = PgConfig::from_url("postgres://u:p@host:notaport/db");
        assert!(result.is_err(), "Non-numeric port must fail");
    }

    #[test]
    fn test_from_url_empty_string_errors() {
        let result = PgConfig::from_url("");
        assert!(result.is_err());
    }

    #[test]
    fn test_from_url_special_chars_in_password() {
        // Passwords with @ in them need proper URL encoding, but basic case works
        let cfg = PgConfig::from_url("postgres://user:p%40ss@host:5432/db");
        // Parser finds last @ — this might fail or partially parse; just verify no panic
        let _ = cfg; // result can be Ok or Err, but must not panic
    }

    // ─── quote_ident ──────────────────────────────────────────────────────────

    #[test]
    fn test_quote_ident() {
        assert_eq!(quote_ident("chan").unwrap(), "\"chan\"");
        assert_eq!(quote_ident("MixedCase").unwrap(), "\"MixedCase\"");
        assert_eq!(quote_ident("a\"b").unwrap(), "\"a\"\"b\"");
        assert_eq!(quote_ident("\"").unwrap(), "\"\"\"\"");
        assert_eq!(
            quote_ident("x; DROP TABLE t; --").unwrap(),
            "\"x; DROP TABLE t; --\""
        );
        assert_eq!(quote_ident("o'brien").unwrap(), "\"o'brien\"");
        assert_eq!(quote_ident("ünï").unwrap(), "\"ünï\"");
        assert!(quote_ident("").is_err());
        assert!(quote_ident("a\0b").is_err());
    }

    // ─── Notification struct ──────────────────────────────────────────────────

    #[test]
    fn test_notification_fields() {
        let n = Notification {
            process_id: 12345,
            channel: "my_channel".to_string(),
            payload: "hello world".to_string(),
        };
        assert_eq!(n.process_id, 12345);
        assert_eq!(n.channel, "my_channel");
        assert_eq!(n.payload, "hello world");
    }

    #[test]
    fn test_notification_clone() {
        let n = Notification {
            process_id: 42,
            channel: "ch".to_string(),
            payload: "pay".to_string(),
        };
        let n2 = n.clone();
        assert_eq!(n2.process_id, n.process_id);
        assert_eq!(n2.channel, n.channel);
        assert_eq!(n2.payload, n.payload);
    }

    #[test]
    fn test_notification_debug() {
        let n = Notification {
            process_id: 1,
            channel: "c".to_string(),
            payload: "p".to_string(),
        };
        let s = format!("{:?}", n);
        assert!(
            s.contains("process_id"),
            "Debug must include process_id: {}",
            s
        );
    }

    // ─── from_url: decoding, sslmode, connect_timeout ────────────────────────

    #[test]
    fn test_from_url_percent_decodes_utf8() {
        let cfg = PgConfig::from_url("postgres://us%C3%A9r:p%C3%A9ss@h/d%C3%A9b").unwrap();
        assert_eq!(cfg.user, "usér");
        assert_eq!(cfg.password, "péss");
        assert_eq!(cfg.database, "déb");
        let cfg = PgConfig::from_url("postgres://usér:pässwörd@h/日本").unwrap();
        assert_eq!(cfg.user, "usér");
        assert_eq!(cfg.password, "pässwörd");
        assert_eq!(cfg.database, "日本");
        let cfg = PgConfig::from_url("postgres://u:p%40ss%3A%%zz@h/d").unwrap();
        assert_eq!(cfg.password, "p@ss:%%zz");
        let err = PgConfig::from_url("postgres://u:s3cr%FFt@h/d").unwrap_err();
        assert!(!err.to_string().contains("s3cr"), "{}", err);
        let cfg = PgConfig::from_url("postgres://u:p@/d?host=%2Ftmp%2Fpg").unwrap();
        assert_eq!(cfg.socket_dir.as_deref(), Some("/tmp/pg"));
    }

    #[test]
    fn test_from_url_connect_timeout() {
        let cfg = PgConfig::from_url("postgres://u:p@h/d").unwrap();
        assert_eq!(cfg.connect_timeout, Some(DEFAULT_CONNECT_TIMEOUT));
        let cfg = PgConfig::from_url("postgres://u:p@h/d?connect_timeout=3").unwrap();
        assert_eq!(cfg.connect_timeout, Some(Duration::from_secs(3)));
        let cfg = PgConfig::from_url("postgres://u:p@h/d?connect_timeout=0").unwrap();
        assert_eq!(cfg.connect_timeout, None);
        assert!(PgConfig::from_url("postgres://u:p@h/d?connect_timeout=soon").is_err());
    }

    #[test]
    fn test_from_url_sslmode_values() {
        for mode in ["disable", "allow", "prefer"] {
            let url = format!("postgres://u:p@h/d?sslmode={}", mode);
            assert!(PgConfig::from_url(&url).is_ok(), "{}", mode);
        }
        for bad in ["requir", "true", ""] {
            let url = format!("postgres://u:p@h/d?sslmode={}", bad);
            assert!(PgConfig::from_url(&url).is_err(), "{:?}", bad);
        }
        for strict in ["require", "verify-ca", "verify-full"] {
            let url = format!("postgres://u:p@h/d?sslmode={}", strict);
            // Without TLS support these must fail instead of silently
            // connecting in plaintext.
            #[cfg(not(feature = "tls"))]
            assert!(PgConfig::from_url(&url).is_err(), "{}", strict);
            #[cfg(feature = "tls")]
            assert_ne!(
                PgConfig::from_url(&url).unwrap().ssl_mode,
                tls::SslMode::Prefer,
                "{}",
                strict
            );
        }
    }

    // ─── Fake server: hostile / stalled responses ────────────────────────────

    use std::net::TcpListener;

    fn msg(tag: u8, body: &[u8]) -> Vec<u8> {
        let mut m = vec![tag];
        m.extend_from_slice(&(body.len() as i32 + 4).to_be_bytes());
        m.extend_from_slice(body);
        m
    }

    /// Read one untagged startup-phase message, answering SSLRequest with 'N'.
    fn read_startup(s: &mut TcpStream) -> std::io::Result<()> {
        loop {
            let mut len = [0u8; 4];
            s.read_exact(&mut len)?;
            let mut rest = vec![0u8; (u32::from_be_bytes(len) as usize).saturating_sub(4)];
            s.read_exact(&mut rest)?;
            if rest.len() == 4 && rest[..] == 80877103u32.to_be_bytes() {
                s.write_all(b"N")?;
                continue;
            }
            return Ok(());
        }
    }

    /// A one-connection fake server: completes startup (unless `stall`),
    /// then answers the first frontend message with `reply` and keeps the
    /// socket open until the client goes away.
    fn fake_server(stall: bool, reply: Vec<u8>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let Ok((mut s, _)) = listener.accept() else {
                return;
            };
            let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
            if read_startup(&mut s).is_err() {
                return;
            }
            if !stall {
                let mut out = msg(b'R', &0i32.to_be_bytes());
                out.extend(msg(b'S', b"client_encoding\0UTF8\0"));
                out.extend(msg(b'K', &[0, 0, 0, 1, 0, 0, 0, 2]));
                out.extend(msg(b'Z', b"I"));
                let _ = s.write_all(&out);
                if reply.is_empty() {
                    // Push asynchronous data while idle.
                    let _ = s.write_all(&reply);
                } else {
                    let mut head = [0u8; 5];
                    if s.read_exact(&mut head).is_ok() {
                        let n = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
                        let mut rest = vec![0u8; n.saturating_sub(4)];
                        let _ = s.read_exact(&mut rest);
                        let _ = s.write_all(&reply);
                    }
                }
            }
            let mut sink = [0u8; 256];
            while matches!(s.read(&mut sink), Ok(n) if n > 0) {}
        });
        port
    }

    fn fake_config(port: u16) -> PgConfig {
        PgConfig::new("127.0.0.1", port, "u", "p", "d")
    }

    /// Run `sql` through query_simple against a server answering `reply`;
    /// it must fail (not panic) and leave the connection broken.
    fn assert_rejected(reply: Vec<u8>) {
        let port = fake_server(false, reply);
        let mut conn = PgConnection::connect(&fake_config(port)).unwrap();
        conn.set_io_timeout(Duration::from_secs(2));
        assert!(conn.query_simple("SELECT 1").is_err());
        assert!(conn.is_broken());
        assert!(matches!(
            conn.query_simple("SELECT 1"),
            Err(PgError::ConnectionClosed)
        ));
    }

    fn row_desc_int4() -> Vec<u8> {
        let mut b = 1i16.to_be_bytes().to_vec();
        b.extend_from_slice(b"n\0");
        b.extend_from_slice(&[0; 6]);
        b.extend_from_slice(&23u32.to_be_bytes());
        b.extend_from_slice(&4i16.to_be_bytes());
        b.extend_from_slice(&(-1i32).to_be_bytes());
        b.extend_from_slice(&0i16.to_be_bytes());
        msg(b'T', &b)
    }

    #[test]
    fn test_hostile_data_row_count_minus_one() {
        let mut reply = row_desc_int4();
        reply.extend(msg(b'D', &(-1i16).to_be_bytes()));
        assert_rejected(reply);
    }

    #[test]
    fn test_hostile_data_row_length_past_end() {
        let mut body = 1i16.to_be_bytes().to_vec();
        body.extend_from_slice(&1000i32.to_be_bytes());
        body.extend_from_slice(b"42");
        let mut reply = row_desc_int4();
        reply.extend(msg(b'D', &body));
        assert_rejected(reply);
    }

    #[test]
    fn test_hostile_data_row_fewer_values_than_columns() {
        let mut reply = row_desc_int4();
        reply.extend(msg(b'D', &0i16.to_be_bytes()));
        assert_rejected(reply);
    }

    #[test]
    fn test_hostile_row_description_and_empty_bodies() {
        assert_rejected(msg(b'T', &(-1i16).to_be_bytes()));
        assert_rejected(msg(b'T', &i16::MAX.to_be_bytes()));
        assert_rejected(msg(b'D', &[]));
        assert_rejected(msg(b'Z', &[]));
        assert_rejected(msg(b'Z', b"?"));
        assert_rejected(msg(b'C', b"SELECT 1"));
        assert_rejected(msg(b'A', &[0, 0, 0, 1, b'c']));
        assert_rejected(msg(b'S', b"client_encoding\0LATIN1\0"));
        // Length field below 4.
        assert_rejected(vec![b'D', 0, 0, 0, 2]);
    }

    #[test]
    fn test_poll_notification_rejects_unexpected_messages() {
        // A message that may not arrive while idle, pushed right after
        // startup.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            read_startup(&mut s).unwrap();
            let mut out = msg(b'R', &0i32.to_be_bytes());
            out.extend(msg(b'Z', b"I"));
            out.extend(msg(b'A', &[0, 0, 0, 7, b'c', 0, b'p', 0]));
            out.extend(msg(b'D', &0i16.to_be_bytes()));
            s.write_all(&out).unwrap();
            let mut sink = [0u8; 64];
            while matches!(s.read(&mut sink), Ok(n) if n > 0) {}
        });
        let mut conn = PgConnection::connect(&fake_config(port)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got = Vec::new();
        let err = loop {
            match conn.poll_notification() {
                Ok(Some(n)) => got.push(n),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Ok(None) => panic!("no error reported"),
                Err(e) => break e,
            }
        };
        assert!(matches!(err, PgError::Protocol(_)), "{:?}", err);
        assert!(conn.is_broken());
        // The notification that arrived before the bad message is kept.
        got.extend(conn.drain_notifications());
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].payload, "p");
    }

    #[test]
    fn test_poll_notification_reports_closed_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            read_startup(&mut s).unwrap();
            let mut out = msg(b'R', &0i32.to_be_bytes());
            out.extend(msg(b'Z', b"I"));
            s.write_all(&out).unwrap();
            // Close immediately.
        });
        let mut conn = PgConnection::connect(&fake_config(port)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match conn.poll_notification() {
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Ok(other) => panic!("unexpected {:?}", other),
                Err(_) => break,
            }
        }
        assert!(conn.is_broken());
    }

    #[test]
    fn test_connect_handshake_is_bounded_by_connect_timeout() {
        // The server accepts the TCP connection but never answers.
        let port = fake_server(true, Vec::new());
        let cfg = fake_config(port).with_connect_timeout(Some(Duration::from_millis(300)));
        let start = Instant::now();
        let err = PgConnection::connect(&cfg).map(|_| ()).unwrap_err();
        assert!(matches!(err, PgError::Timeout), "{:?}", err);
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn test_connect_tries_every_resolved_address() {
        // "localhost" may resolve to ::1 first; a server listening only on
        // 127.0.0.1 must still be reached.
        let port = fake_server(false, msg(b'Z', b"I"));
        let cfg = PgConfig::new("localhost", port, "u", "p", "d");
        let conn = PgConnection::connect(&cfg);
        assert!(conn.is_ok(), "{:?}", conn.err());
    }

    #[test]
    fn test_connect_to_ipv6_literal_host() {
        // `host:port` formatting used to turn "::1" into the unparsable
        // "::1:5432"; the address is now resolved from (host, port).
        let Ok(listener) = TcpListener::bind("[::1]:0") else {
            return; // no IPv6 loopback on this machine
        };
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            read_startup(&mut s).unwrap();
            let mut out = msg(b'R', &0i32.to_be_bytes());
            out.extend(msg(b'Z', b"I"));
            s.write_all(&out).unwrap();
            let mut sink = [0u8; 64];
            while matches!(s.read(&mut sink), Ok(n) if n > 0) {}
        });
        let cfg = PgConfig::from_url(&format!("postgres://u:p@[::1]:{}/d", port)).unwrap();
        assert_eq!(cfg.host, "::1");
        let conn = PgConnection::connect(&cfg);
        assert!(conn.is_ok(), "{:?}", conn.err());
    }

    #[test]
    fn test_startup_requests_utf8_and_iso_dates() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut startup;
            loop {
                let mut len = [0u8; 4];
                s.read_exact(&mut len).unwrap();
                startup = vec![0u8; u32::from_be_bytes(len) as usize - 4];
                s.read_exact(&mut startup).unwrap();
                if startup[..] == 80877103u32.to_be_bytes() {
                    s.write_all(b"N").unwrap();
                    continue;
                }
                break;
            }
            let mut out = msg(b'R', &0i32.to_be_bytes());
            out.extend(msg(b'Z', b"I"));
            s.write_all(&out).unwrap();
            startup
        });
        let _conn = PgConnection::connect(&fake_config(port)).unwrap();
        let startup = handle.join().unwrap();
        let text = String::from_utf8_lossy(&startup);
        assert!(text.contains("client_encoding\0UTF8\0"), "{:?}", text);
        assert!(text.contains("DateStyle\0ISO\0"), "{:?}", text);
    }
}
