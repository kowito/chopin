//! TLS support for PostgreSQL connections.
//!
//! Implements the PostgreSQL SSLRequest protocol and wraps the TCP stream
//! with rustls for encrypted communication. Enabled via the `tls` feature.

use std::io::{self, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Instant;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore};

use crate::error::{PgError, PgResult};

// ─── SSL Mode ─────────────────────────────────────────────────

/// SSL/TLS mode for PostgreSQL connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SslMode {
    /// Never use TLS. Fail if the server requires it.
    Disable,
    /// Try TLS first; fall back to plaintext if the server doesn't support it.
    #[default]
    Prefer,
    /// Require TLS. Verify the server certificate against the configured
    /// root CA(s). Fail if the server doesn't support TLS or the certificate
    /// cannot be verified.
    Require,
    /// Require TLS, verify the server certificate, **and** verify that the
    /// server hostname matches the certificate's CN / SAN. This is the
    /// strictest mode and is recommended for production / AWS RDS connections.
    VerifyFull,
}

impl SslMode {
    /// Parse from a string (e.g., URL query parameter `?sslmode=verify-full`).
    ///
    /// `allow` (libpq: plaintext first, TLS only if the server insists) is
    /// treated as `prefer` (TLS first, plaintext fallback), which connects
    /// to every server `allow` can reach and prefers encryption.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "disable" => Some(SslMode::Disable),
            "allow" | "prefer" => Some(SslMode::Prefer),
            "require" => Some(SslMode::Require),
            "verify-full" | "verify_full" => Some(SslMode::VerifyFull),
            // Map verify-ca to Require (cert verification without extra hostname check)
            "verify-ca" | "verify_ca" => Some(SslMode::Require),
            _ => None,
        }
    }
}

// ─── PostgreSQL SSLRequest ────────────────────────────────────

/// PostgreSQL SSLRequest message:
/// Int32(8) — message length including self,
/// Int32(80877103) — the SSL request code.
const SSL_REQUEST: [u8; 8] = [0x00, 0x00, 0x00, 0x08, 0x04, 0xd2, 0x16, 0x2f];

// ─── TLS Negotiation ─────────────────────────────────────────

/// Result of attempting TLS negotiation with the server.
pub(crate) enum TlsNegotiateResult {
    /// Server accepted TLS — stream is encrypted.
    Tls(Box<TlsStream>),
    /// Server rejected TLS — TCP stream returned for plain-text use.
    Rejected(TcpStream),
}

/// Attempt TLS negotiation on an existing TCP connection.
///
/// Sends the PostgreSQL SSLRequest message, reads the server's single-byte
/// response (`S` = proceed, `N` = refused), and either completes the TLS
/// handshake or returns the TCP stream for plain-text use.
///
/// `ssl_root_cert` — optional path to a PEM file containing one or more root
/// CA certificates to use as the trust store. When `Some`, these certs
/// **replace** the Mozilla WebPKI roots, which is required for AWS RDS
/// (and other services backed by a private CA). When `None`, the standard
/// Mozilla root bundle is used.
///
/// The TCP stream **must** be in blocking mode when this is called.  Every
/// blocking read and write is bounded by what is left until `deadline`
/// (`None` = unbounded); running out of time fails with
/// [`PgError::Timeout`].  The socket timeouts are cleared again before the
/// stream is returned.
pub(crate) fn negotiate(
    mut tcp: TcpStream,
    host: &str,
    ssl_root_cert: Option<&str>,
    deadline: Option<Instant>,
) -> PgResult<TlsNegotiateResult> {
    // Send SSLRequest
    arm_deadline(&tcp, deadline)?;
    tcp.write_all(&SSL_REQUEST).map_err(io_error)?;

    // Read single-byte response
    let mut response = [0u8; 1];
    arm_deadline(&tcp, deadline)?;
    tcp.read_exact(&mut response).map_err(io_error)?;

    if response[0] != b'S' {
        disarm(&tcp);
        return Ok(TlsNegotiateResult::Rejected(tcp));
    }

    // Build root cert store — custom CA bundle takes priority over WebPKI roots.
    let root_store = match ssl_root_cert {
        Some(path) => load_root_certs_from_pem(path)?,
        None => RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned()),
    };

    let config = client_config(root_store)?;

    let server_name = ServerName::try_from(host.to_owned())
        .map_err(|e| PgError::Protocol(format!("Invalid TLS server name '{}': {}", host, e)))?;

    let tls_conn = ClientConnection::new(Arc::new(config), server_name)
        .map_err(|e| PgError::Protocol(format!("TLS connection init failed: {}", e)))?;

    let mut stream = TlsStream { tcp, tls: tls_conn };

    // Complete the TLS handshake (blocking)
    stream.complete_handshake(deadline)?;
    disarm(&stream.tcp);

    Ok(TlsNegotiateResult::Tls(Box::new(stream)))
}

/// Bound the next blocking socket operations by what is left until
/// `deadline`.
fn arm_deadline(tcp: &TcpStream, deadline: Option<Instant>) -> PgResult<()> {
    let Some(deadline) = deadline else {
        return Ok(());
    };
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(PgError::Timeout);
    }
    tcp.set_read_timeout(Some(left)).map_err(PgError::Io)?;
    tcp.set_write_timeout(Some(left)).map_err(PgError::Io)
}

/// Remove the socket timeouts set by [`arm_deadline`].
fn disarm(tcp: &TcpStream) {
    let _ = tcp.set_read_timeout(None);
    let _ = tcp.set_write_timeout(None);
}

/// A socket timeout (`WouldBlock` / `TimedOut` on a blocking socket with a
/// timeout) becomes [`PgError::Timeout`].
fn io_error(e: io::Error) -> PgError {
    match e.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => PgError::Timeout,
        _ => PgError::Io(e),
    }
}

/// Build the rustls client configuration.
///
/// The crypto provider is chosen explicitly (`ring`) instead of relying on
/// `ClientConfig::builder()`, which panics when rustls cannot determine a
/// single process-level provider — both when none is enabled and when
/// feature unification enables several (e.g. `ring` and `aws-lc-rs` pulled
/// in by different crates of the same build).
fn client_config(root_store: RootCertStore) -> PgResult<ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| PgError::Protocol(format!("TLS configuration error: {}", e)))?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    Ok(config)
}

// ─── PEM Certificate Loading ──────────────────────────────────

/// Load root CA certificates from a PEM file into a `RootCertStore`.
///
/// This is used for custom CA bundles, most notably the
/// [AWS RDS CA bundle](https://truststore.pki.rds.amazonaws.com/global/global-bundle.pem).
fn load_root_certs_from_pem(path: &str) -> PgResult<RootCertStore> {
    let file = std::fs::File::open(path)
        .map_err(|e| PgError::Protocol(format!("Cannot open sslrootcert '{}': {}", path, e)))?;
    let mut reader = BufReader::new(file);

    let certs: Vec<_> = rustls_pemfile::certs(&mut reader)
        .filter_map(|c| c.ok())
        .collect();

    if certs.is_empty() {
        return Err(PgError::Protocol(format!(
            "No certificates found in sslrootcert file '{}'",
            path
        )));
    }

    let mut store = RootCertStore::empty();
    for cert in certs {
        store
            .add(cert)
            .map_err(|e| PgError::Protocol(format!("Invalid certificate in '{}': {}", path, e)))?;
    }
    Ok(store)
}

// ─── TLS Stream ───────────────────────────────────────────────

/// A TLS-wrapped TCP stream using the lower-level rustls API.
///
/// Handles non-blocking I/O correctly by using `read_tls()`/`write_tls()`
/// and `process_new_packets()` instead of `StreamOwned` (which does not
/// support non-blocking sockets).
pub(crate) struct TlsStream {
    tcp: TcpStream,
    tls: ClientConnection,
}

impl TlsStream {
    /// Drive the TLS handshake to completion (blocking), each socket
    /// operation bounded by what is left until `deadline`.
    fn complete_handshake(&mut self, deadline: Option<Instant>) -> PgResult<()> {
        while self.tls.is_handshaking() {
            // Write pending TLS data to socket
            while self.tls.wants_write() {
                arm_deadline(&self.tcp, deadline)?;
                self.tls.write_tls(&mut self.tcp).map_err(io_error)?;
            }

            // Read more TLS data if handshake needs it
            if self.tls.is_handshaking() {
                arm_deadline(&self.tcp, deadline)?;
                let n = self.tls.read_tls(&mut self.tcp).map_err(io_error)?;
                if n == 0 {
                    return Err(PgError::ConnectionClosed);
                }
                self.tls
                    .process_new_packets()
                    .map_err(|e| PgError::Protocol(format!("TLS handshake failed: {}", e)))?;
            }
        }

        // Flush any remaining TLS data
        while self.tls.wants_write() {
            arm_deadline(&self.tcp, deadline)?;
            self.tls.write_tls(&mut self.tcp).map_err(io_error)?;
        }

        Ok(())
    }

    /// Set the underlying TCP stream to non-blocking mode.
    pub(crate) fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.tcp.set_nonblocking(nonblocking)
    }

    /// Get the raw file descriptor of the underlying TCP stream.
    #[cfg(unix)]
    pub(crate) fn as_raw_fd(&self) -> std::os::unix::io::RawFd {
        use std::os::unix::io::AsRawFd;
        self.tcp.as_raw_fd()
    }
}

impl Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            // Try to read plaintext data that rustls has already decrypted
            match self.tls.reader().read(buf) {
                Ok(0) => {}
                Ok(n) => return Ok(n),
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(e),
            }

            // Need more TLS records from the socket
            match self.tls.read_tls(&mut self.tcp) {
                Ok(0) => return Ok(0), // TCP EOF
                Ok(_) => {
                    self.tls
                        .process_new_packets()
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                }
                Err(e) => return Err(e),
            }
        }
    }
}

impl Write for TlsStream {
    /// Non-blocking-safe write.
    ///
    /// `WouldBlock` is only returned *before* any of `buf` has been accepted:
    /// first previously encrypted records are pushed to the socket, then the
    /// plaintext is handed to rustls and its records are sent on a
    /// best-effort basis.  Records that do not fit into the socket yet stay
    /// buffered and are sent by the next `write`/`flush`.  (Reporting
    /// `WouldBlock` after rustls accepted the bytes would make the caller
    /// retry — and thus send — them twice.)
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.flush_tls()?;
        let n = self.tls.writer().write(buf)?;
        match self.flush_tls() {
            Ok(()) => Ok(n),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(n),
            Err(e) => Err(e),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.tls.writer().flush()?;
        self.flush_tls()?;
        self.tcp.flush()
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.tls.writer().write_all(buf)?;
        self.flush_tls()
    }
}

impl TlsStream {
    /// Flush pending TLS records to the underlying TCP socket.
    fn flush_tls(&mut self) -> io::Result<()> {
        while self.tls.wants_write() {
            match self.tls.write_tls(&mut self.tcp) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Hash of the server's DER-encoded certificate for SCRAM-SHA-256-PLUS
    /// channel binding (`tls-server-end-point`, RFC 5929): SHA-256, -384 or
    /// -512, following the certificate's signature algorithm.
    ///
    /// Returns `None` if the server presented no certificate or its
    /// signature algorithm has no usable hash (then channel binding is not
    /// used; see [`crate::auth::cert_end_point_hash`]).
    pub(crate) fn server_cert_hash(&self) -> Option<Vec<u8>> {
        let der = self.tls.peer_certificates()?.first()?.as_ref();
        end_point_hash(der)
    }
}

/// `tls-server-end-point` channel-binding data for a DER certificate.
pub(crate) fn end_point_hash(der: &[u8]) -> Option<Vec<u8>> {
    use crate::auth::EndPointHash;
    use ring::digest;
    let alg = match crate::auth::cert_end_point_hash(der)? {
        EndPointHash::Sha256 => &digest::SHA256,
        EndPointHash::Sha384 => &digest::SHA384,
        EndPointHash::Sha512 => &digest::SHA512,
    };
    Some(digest::digest(alg, der).as_ref().to_vec())
}

// ─── Tests ───────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    // ─── tls-server-end-point ────────────────────────────────────────────────

    #[test]
    fn end_point_hash_matches_openssl_fingerprints() {
        let hex = |b: Vec<u8>| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let read = |name: &str| {
            std::fs::read(format!(
                "{}/tests/fixtures/certs/{name}",
                env!("CARGO_MANIFEST_DIR")
            ))
            .unwrap()
        };
        // `openssl x509 -noout -fingerprint -sha384` etc.
        for (name, fingerprint) in [
            (
                "rsa-sha384.der",
                "170ae3cdbe14913261e82d2d7115c353345ac40721eec9a534f619c6578ccac9\
                 3fa29f1ab076201aa973cf0375a36b3f",
            ),
            (
                "rsa-pss-sha384.der",
                "b58d612eed51938e02f60df9fd5766e58c0fae01c689e58939c2638f8af8af00\
                 0a74d205264fc137437500a6b3d90863",
            ),
            (
                "ec-sha512.der",
                "946a1a4c19185d1408ba9035501246e1e6a930922eec3365e9f52ed5be09cbc3\
                 29b52d2fa7145a6bf6852740f58111fd9ed80d844a817042f34224b238a2ba32",
            ),
            (
                "rsa-sha1.der",
                "66f9618caceaab2ce8fde828d1691ad0dcbb5ad75f31c4fb825bfe66f5512cde",
            ),
        ] {
            assert_eq!(
                end_point_hash(&read(name)).map(hex).as_deref(),
                Some(fingerprint),
                "{name}"
            );
        }
        assert_eq!(end_point_hash(&read("ed25519.der")), None);
    }

    // ─── SslMode::parse ───────────────────────────────────────────────────────

    #[test]
    fn test_ssl_mode_parse_disable() {
        assert_eq!(SslMode::parse("disable"), Some(SslMode::Disable));
    }

    #[test]
    fn test_ssl_mode_parse_prefer() {
        assert_eq!(SslMode::parse("prefer"), Some(SslMode::Prefer));
    }

    #[test]
    fn test_ssl_mode_parse_require() {
        assert_eq!(SslMode::parse("require"), Some(SslMode::Require));
    }

    #[test]
    fn test_ssl_mode_parse_verify_full_hyphen() {
        assert_eq!(SslMode::parse("verify-full"), Some(SslMode::VerifyFull));
    }

    #[test]
    fn test_ssl_mode_parse_verify_full_underscore() {
        assert_eq!(SslMode::parse("verify_full"), Some(SslMode::VerifyFull));
    }

    #[test]
    fn test_ssl_mode_parse_verify_ca_hyphen_maps_to_require() {
        assert_eq!(SslMode::parse("verify-ca"), Some(SslMode::Require));
    }

    #[test]
    fn test_ssl_mode_parse_verify_ca_underscore_maps_to_require() {
        assert_eq!(SslMode::parse("verify_ca"), Some(SslMode::Require));
    }

    #[test]
    fn test_ssl_mode_parse_unknown_returns_none() {
        assert!(SslMode::parse("invalid").is_none());
    }

    #[test]
    fn test_ssl_mode_parse_empty_returns_none() {
        assert!(SslMode::parse("").is_none());
    }

    #[test]
    fn test_ssl_mode_parse_is_case_sensitive() {
        // Should NOT match uppercase variants
        assert!(SslMode::parse("PREFER").is_none());
        assert!(SslMode::parse("Require").is_none());
        assert!(SslMode::parse("DISABLE").is_none());
    }

    // ─── SslMode default ─────────────────────────────────────────────────────

    #[test]
    fn test_ssl_mode_default_is_prefer() {
        assert_eq!(SslMode::default(), SslMode::Prefer);
    }

    #[test]
    fn test_ssl_mode_copy_and_eq() {
        let a = SslMode::VerifyFull;
        let b = a; // Copy trait
        assert_eq!(a, b);
        assert_ne!(a, SslMode::Require);
    }

    // ─── client_config ───────────────────────────────────────────────────────

    #[test]
    fn test_client_config_builds_without_panic() {
        // Regression: `ClientConfig::builder()` panicked with "Could not
        // automatically determine the process-level CryptoProvider" because
        // no (or more than one) rustls provider was enabled.
        let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = client_config(roots).expect("TLS client config should build");
        let server_name = ServerName::try_from("db.example.com".to_owned()).unwrap();
        ClientConnection::new(Arc::new(config), server_name)
            .expect("TLS client connection should initialise");
    }

    // ─── load_root_certs_from_pem — error paths ───────────────────────────────

    #[test]
    fn test_load_root_certs_file_not_found() {
        let result = load_root_certs_from_pem("/nonexistent/chopin_test_missing.pem");
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Cannot open sslrootcert")
        );
    }

    #[test]
    fn test_load_root_certs_empty_file_returns_error() {
        let path =
            std::env::temp_dir().join(format!("chopin_tls_test_empty_{}.pem", std::process::id()));
        std::fs::write(&path, b"").expect("write temp file");
        let result = load_root_certs_from_pem(path.to_str().unwrap());
        let _ = std::fs::remove_file(&path);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("No certificates found")
        );
    }

    #[test]
    fn test_load_root_certs_non_pem_content_returns_error() {
        let path = std::env::temp_dir().join(format!(
            "chopin_tls_test_garbage_{}.pem",
            std::process::id()
        ));
        std::fs::write(&path, b"this is not a pem file\njust garbage\n").expect("write temp file");
        let result = load_root_certs_from_pem(path.to_str().unwrap());
        let _ = std::fs::remove_file(&path);
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("No certificates found")
        );
    }

    #[test]
    fn test_load_root_certs_pem_marker_only_no_cert_data_returns_error() {
        // PEM markers present but content is not a valid certificate
        let path = std::env::temp_dir().join(format!(
            "chopin_tls_test_badcert_{}.pem",
            std::process::id()
        ));
        std::fs::write(
            &path,
            b"-----BEGIN CERTIFICATE-----\nnot-valid-base64!!!\n-----END CERTIFICATE-----\n",
        )
        .expect("write temp file");
        let result = load_root_certs_from_pem(path.to_str().unwrap());
        let _ = std::fs::remove_file(&path);
        // rustls-pemfile will fail to decode the base64, producing no certs
        assert!(result.is_err());
    }

    // ─── load_root_certs_from_pem — success path ─────────────────────────────

    /// A minimal self-signed CA certificate used as a test fixture for PEM loading.
    /// Generated with: openssl req -x509 -newkey rsa:2048 -keyout /dev/null
    ///   -out cert.pem -days 3650 -nodes -subj "/CN=chopin-test-ca"
    const TEST_CA_PEM: &str = "\
-----BEGIN CERTIFICATE-----\n\
MIIDEzCCAfugAwIBAgIUAb/5iIK6uUPgrgzQPwkllDb2cQUwDQYJKoZIhvcNAQEL\n\
BQAwGTEXMBUGA1UEAwwOY2hvcGluLXRlc3QtY2EwHhcNMjYwNTA4MDIzNjMyWhcN\n\
MzYwNTA1MDIzNjMyWjAZMRcwFQYDVQQDDA5jaG9waW4tdGVzdC1jYTCCASIwDQYJ\n\
KoZIhvcNAQEBBQADggEPADCCAQoCggEBAMLZsTKdc2SFNZuGQeysSI/6ijeLwMCr\n\
K2PIZMqoURD2KdKDmt/wViOfVoZmcY3qG5h0BvZPpJZw2bcu7PJLCRU0Mti/sOdN\n\
u/u1/F58c/hSaCylGfumabejcgbUid+YIX1wAlOjpLKTIXQ439kd62SxPgZyy7ZH\n\
CiZXhhORBR3mgECn3jeFBEGZIMCnzfwiRa0jKm9XZmUlDGC75XofVaV6zvzqeOWa\n\
6UTJH1mJr4N0izIXGNzEwX4DZjIeNZG+QA0ClbPe/Bm5IQgMzLTiQYd/hOvoTaKI\n\
f5yn2O436ISX8bvKZEXh4ogpN9l/JGx699BOxYOp6bWM4v8I9/hL7zsCAwEAAaNT\n\
MFEwHQYDVR0OBBYEFE5ZgIQ6J1AZA0mFyF9Gyp3OvOIZMB8GA1UdIwQYMBaAFE5Z\n\
gIQ6J1AZA0mFyF9Gyp3OvOIZMA8GA1UdEwEB/wQFMAMBAf8wDQYJKoZIhvcNAQEL\n\
BQADggEBAFwoIkwUVw8hyEdgTjjasbv8/oNJTmoYuSffXz+6mCkI5mqNCR9PhN92\n\
+zccVmyLpNKyjEKLRjZhFJQ2vT3Rozg5wNWUW6Si3+ArjGFntWDDB0yx2pr71KMW\n\
flTFPYZYPCcMTwwr0EnG/X9C29Icc/moaSUD9ZBhtX2dJNElMxg+bcK2D0w2rmIl\n\
ZGUnlElmQgfNmeLKpjYfoz1oYWfhwg/GTL8LT4jjUKpFMDa1EqiwWOqM1FUhTkJj\n\
9iUIr4DAmZ9tqK+NxjS2dXVKmNIH+71gElMuuEYQNgtr0p/NspGxajsMHTMGhxeG\n\
Syqu0vqCzEHcHDjYi2wmwViXlLloP+0=\n\
-----END CERTIFICATE-----\n";

    #[test]
    fn test_load_root_certs_valid_cert() {
        let path =
            std::env::temp_dir().join(format!("chopin_tls_test_valid_{}.pem", std::process::id()));
        std::fs::write(&path, TEST_CA_PEM.as_bytes()).expect("write temp file");
        let result = load_root_certs_from_pem(path.to_str().unwrap());
        let _ = std::fs::remove_file(&path);
        let store = result.expect("valid CA cert should load without error");
        assert_eq!(store.len(), 1, "should contain exactly one certificate");
    }

    #[test]
    fn test_load_root_certs_multiple_certs() {
        // Two copies of the same cert → store should contain 2 entries.
        let two_certs = format!("{}\n{}", TEST_CA_PEM, TEST_CA_PEM);
        let path =
            std::env::temp_dir().join(format!("chopin_tls_test_multi_{}.pem", std::process::id()));
        std::fs::write(&path, two_certs.as_bytes()).expect("write temp file");
        let result = load_root_certs_from_pem(path.to_str().unwrap());
        let _ = std::fs::remove_file(&path);
        let store = result.expect("two valid certs should load without error");
        assert_eq!(store.len(), 2);
    }
}
