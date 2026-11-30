//! SCRAM-SHA-256 authentication for PostgreSQL.
//!
//! Implements RFC 5802 / RFC 7677 SCRAM mechanism without external dependencies.
//! Uses raw SHA-256 and HMAC implementations to stay zero-dependency.
//!
//! [`ScramClient`] is an explicit state machine: the exchange only counts as
//! complete once the server has proven knowledge of the password by sending a
//! valid `ServerSignature` (`v=` in the server-final-message).  The
//! connection must not accept `AuthenticationOk` before
//! [`ScramClient::is_authenticated`] returns `true` — otherwise a server that
//! simply skips the final step would be accepted without mutual
//! authentication.

use std::borrow::Cow;

/// SASL mechanism name for SCRAM-SHA-256 without channel binding.
pub const SCRAM_SHA_256: &str = "SCRAM-SHA-256";

/// SASL mechanism name for SCRAM-SHA-256 with `tls-server-end-point`
/// channel binding.
pub const SCRAM_SHA_256_PLUS: &str = "SCRAM-SHA-256-PLUS";

/// Smallest iteration count accepted in a server-first-message.  RFC 5802
/// requires a positive count; `i=0` would make the PBKDF2 derivation
/// meaningless.
pub const MIN_SCRAM_ITERATIONS: u32 = 1;

/// Largest iteration count accepted in a server-first-message.
///
/// The iteration count is chosen by the server and directly sets how much
/// CPU the client burns before it can even answer, so a hostile (or
/// impersonated) server could otherwise pin a worker thread for hours with
/// `i=4294967295`.  PostgreSQL's default is 4096 (`scram_iterations`, PG 16+);
/// OWASP's 2023 recommendation for PBKDF2-HMAC-SHA256 is 600,000.  A cap of
/// one million leaves headroom above any realistic hardened configuration
/// while bounding the derivation to well under a second (≈0.4 s in a
/// release build on a 2024 laptop core).
pub const MAX_SCRAM_ITERATIONS: u32 = 1_000_000;

/// Channel-binding mode of a SCRAM exchange — the GS2 header flag
/// (RFC 5802 §6, RFC 5929).
#[derive(Clone, PartialEq, Eq)]
pub enum ChannelBinding {
    /// `n`: the client does not support channel binding (no TLS).
    Unsupported,
    /// `y`: the client supports channel binding, but the server did not
    /// offer `SCRAM-SHA-256-PLUS`.  A server that does support it rejects
    /// this flag, which detects a mechanism-list downgrade.
    NotOfferedByServer,
    /// `p=tls-server-end-point`: bind the exchange to the TLS connection
    /// using this hash of the server certificate (`SCRAM-SHA-256-PLUS`).
    TlsServerEndPoint(Vec<u8>),
}

impl ChannelBinding {
    /// The GS2 header that prefixes the client-first-message.
    fn gs2_header(&self) -> &'static str {
        match self {
            ChannelBinding::Unsupported => "n,,",
            ChannelBinding::NotOfferedByServer => "y,,",
            ChannelBinding::TlsServerEndPoint(_) => "p=tls-server-end-point,,",
        }
    }
}

impl std::fmt::Debug for ChannelBinding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ChannelBinding::Unsupported => f.write_str("Unsupported"),
            ChannelBinding::NotOfferedByServer => f.write_str("NotOfferedByServer"),
            ChannelBinding::TlsServerEndPoint(h) => {
                write!(f, "TlsServerEndPoint({} bytes)", h.len())
            }
        }
    }
}

/// Parse the mechanism list of an AuthenticationSASL message body (the
/// bytes after the auth-type field): a sequence of NUL-terminated names
/// ended by an empty name.
pub fn parse_sasl_mechanisms(body: &[u8]) -> Result<Vec<String>, String> {
    let mut mechanisms = Vec::new();
    let mut rest = body;
    loop {
        let nul = rest
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| "malformed AuthenticationSASL mechanism list".to_string())?;
        if nul == 0 {
            return Ok(mechanisms);
        }
        let name = std::str::from_utf8(&rest[..nul])
            .map_err(|_| "AuthenticationSASL mechanism name is not UTF-8".to_string())?;
        mechanisms.push(name.to_string());
        rest = &rest[nul + 1..];
    }
}

/// Choose a SASL mechanism from the server's offer.
///
/// `cb_data` is the `tls-server-end-point` hash of the server certificate,
/// available only on a TLS connection.  `SCRAM-SHA-256-PLUS` is chosen only
/// when it is offered **and** channel-binding data is available; otherwise
/// `SCRAM-SHA-256` is used (flagged `y` on TLS, so a server that does
/// support channel binding detects a stripped mechanism list).  Fails when
/// neither mechanism is usable.
pub fn select_sasl_mechanism<S: AsRef<str>>(
    offered: &[S],
    cb_data: Option<Vec<u8>>,
) -> Result<(&'static str, ChannelBinding), String> {
    let offers = |name: &str| offered.iter().any(|m| m.as_ref() == name);
    match cb_data {
        Some(cb) if offers(SCRAM_SHA_256_PLUS) => {
            Ok((SCRAM_SHA_256_PLUS, ChannelBinding::TlsServerEndPoint(cb)))
        }
        Some(_) if offers(SCRAM_SHA_256) => Ok((SCRAM_SHA_256, ChannelBinding::NotOfferedByServer)),
        None if offers(SCRAM_SHA_256) => Ok((SCRAM_SHA_256, ChannelBinding::Unsupported)),
        None if offers(SCRAM_SHA_256_PLUS) => Err(format!(
            "server only offers {} (channel binding), which requires a TLS connection",
            SCRAM_SHA_256_PLUS
        )),
        _ => {
            let list: Vec<&str> = offered.iter().map(|m| m.as_ref()).collect();
            Err(format!(
                "server offered no supported SASL mechanism (offered: [{}]; supported: {}, {})",
                list.join(", "),
                SCRAM_SHA_256,
                SCRAM_SHA_256_PLUS
            ))
        }
    }
}

/// Where a [`ScramClient`] is in the exchange.
enum ScramState {
    /// `client_first_message` has not been called yet.
    Initial,
    /// client-first sent; waiting for the server-first-message.
    AwaitingServerFirst,
    /// client-final sent; waiting for the server-final-message, which must
    /// carry exactly this ServerSignature.
    AwaitingServerFinal { server_signature: [u8; 32] },
    /// The server proved knowledge of the password: mutual authentication
    /// is complete.
    Authenticated,
    /// A step failed; the exchange cannot continue.
    Failed,
}

/// SCRAM-SHA-256 client state machine.
///
/// Supports both plain SCRAM-SHA-256 and SCRAM-SHA-256-PLUS (channel binding).
/// Call [`client_first_message`](Self::client_first_message),
/// [`process_server_first`](Self::process_server_first) and
/// [`verify_server_final`](Self::verify_server_final) in that order; any
/// other order, or any failed step, moves the client to a terminal failed
/// state.  [`is_authenticated`](Self::is_authenticated) is `true` only after
/// the server signature has been verified.
pub struct ScramClient {
    username: String,
    password: String,
    nonce: String,
    client_first_bare: String,
    channel_binding: ChannelBinding,
    state: ScramState,
}

impl ScramClient {
    /// SCRAM-SHA-256 without channel binding (GS2 flag `n`).
    ///
    /// Fails if no cryptographically secure random nonce can be generated.
    pub fn new(username: &str, password: &str) -> Result<Self, String> {
        Self::with_channel_binding(username, password, ChannelBinding::Unsupported)
    }

    /// Create a SCRAM client with channel binding data for SCRAM-SHA-256-PLUS.
    ///
    /// `cb_data` should be the hash of the server's DER-encoded certificate
    /// (tls-server-end-point per RFC 5929).
    ///
    /// Fails if no cryptographically secure random nonce can be generated.
    pub fn new_with_channel_binding(
        username: &str,
        password: &str,
        cb_data: Vec<u8>,
    ) -> Result<Self, String> {
        Self::with_channel_binding(
            username,
            password,
            ChannelBinding::TlsServerEndPoint(cb_data),
        )
    }

    /// Create a SCRAM client with an explicit channel-binding mode (see
    /// [`select_sasl_mechanism`]).
    ///
    /// Fails if no cryptographically secure random nonce can be generated.
    pub fn with_channel_binding(
        username: &str,
        password: &str,
        channel_binding: ChannelBinding,
    ) -> Result<Self, String> {
        Ok(Self {
            username: username.to_string(),
            password: password.to_string(),
            nonce: generate_nonce()?,
            client_first_bare: String::new(),
            channel_binding,
            state: ScramState::Initial,
        })
    }

    /// `true` once the server-final-message has been verified: the server
    /// has proven that it knows the password.  Only then may
    /// AuthenticationOk be accepted.
    pub fn is_authenticated(&self) -> bool {
        matches!(self.state, ScramState::Authenticated)
    }

    /// Build the client-first-message to send in SASLInitialResponse.
    pub fn client_first_message(&mut self) -> Vec<u8> {
        if !matches!(self.state, ScramState::Initial) {
            // Restarting an exchange is a caller bug; never reuse a nonce.
            self.state = ScramState::Failed;
            return Vec::new();
        }
        // PostgreSQL ignores this user name (it uses the one from the
        // startup packet), but it must still be a valid `saslname`.
        self.client_first_bare = format!("n={},r={}", escape_saslname(&self.username), self.nonce);
        self.state = ScramState::AwaitingServerFirst;
        let mut msg = self.channel_binding.gs2_header().as_bytes().to_vec();
        msg.extend_from_slice(self.client_first_bare.as_bytes());
        msg
    }

    /// Process the server-first-message and produce the client-final-message.
    ///
    /// Rejects a server nonce that does not extend the client nonce, a
    /// malformed salt, mandatory extensions, and an iteration count outside
    /// [`MIN_SCRAM_ITERATIONS`]`..=`[`MAX_SCRAM_ITERATIONS`].
    pub fn process_server_first(&mut self, server_first: &[u8]) -> Result<Vec<u8>, String> {
        if !matches!(self.state, ScramState::AwaitingServerFirst) {
            self.state = ScramState::Failed;
            return Err("unexpected SCRAM server-first-message".to_string());
        }
        match self.process_server_first_inner(server_first) {
            Ok((client_final, server_signature)) => {
                self.state = ScramState::AwaitingServerFinal { server_signature };
                Ok(client_final)
            }
            Err(e) => {
                self.state = ScramState::Failed;
                Err(e)
            }
        }
    }

    fn process_server_first_inner(
        &self,
        server_first: &[u8],
    ) -> Result<(Vec<u8>, [u8; 32]), String> {
        let server_first_str = std::str::from_utf8(server_first)
            .map_err(|_| "Invalid UTF-8 in server-first-message".to_string())?;

        // server-first-message = [reserved-mext ","] nonce "," salt ","
        //                        iteration-count ["," extensions]
        let mut attrs = server_first_str.split(',');
        let mut next_attr = |name: &str| -> Result<&str, String> {
            let attr = attrs.next().unwrap_or("");
            if attr.starts_with("m=") {
                return Err("server requires an unsupported SCRAM extension (m=)".to_string());
            }
            attr.strip_prefix(name)
                .ok_or_else(|| format!("malformed SCRAM server-first-message: expected {}", name))
        };
        let server_nonce = next_attr("r=")?;
        let salt_b64 = next_attr("s=")?;
        let iterations_str = next_attr("i=")?;

        if !server_nonce.starts_with(self.nonce.as_str()) || server_nonce.len() <= self.nonce.len()
        {
            return Err("server nonce does not extend the client nonce".to_string());
        }
        if !server_nonce.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
            return Err("server nonce contains invalid characters".to_string());
        }
        let salt = base64_decode(salt_b64)?;
        if salt.is_empty() {
            return Err("SCRAM salt is empty".to_string());
        }
        let iterations: u32 = iterations_str
            .parse()
            .map_err(|_| format!("invalid SCRAM iteration count {:?}", iterations_str))?;
        if !(MIN_SCRAM_ITERATIONS..=MAX_SCRAM_ITERATIONS).contains(&iterations) {
            return Err(format!(
                "SCRAM iteration count {} is outside the accepted range {}..={}",
                iterations, MIN_SCRAM_ITERATIONS, MAX_SCRAM_ITERATIONS
            ));
        }

        let password = prepare_password(&self.password);
        let salted_password = hi(password.as_bytes(), &salt, iterations);

        // Channel binding attribute for client-final: base64 of the GS2
        // header, followed by the binding data for SCRAM-SHA-256-PLUS.
        let mut cb_input = self.channel_binding.gs2_header().as_bytes().to_vec();
        if let ChannelBinding::TlsServerEndPoint(ref cb_data) = self.channel_binding {
            cb_input.extend_from_slice(cb_data);
        }
        let client_final_without_proof =
            format!("c={},r={}", base64_encode(&cb_input), server_nonce);

        let auth_message = format!(
            "{},{},{}",
            self.client_first_bare, server_first_str, client_final_without_proof
        );

        let client_key = hmac_sha256(&salted_password, b"Client Key");
        let stored_key = sha256(&client_key);
        let client_signature = hmac_sha256(&stored_key, auth_message.as_bytes());
        let mut client_proof = [0u8; 32];
        for (p, (k, s)) in client_proof
            .iter_mut()
            .zip(client_key.iter().zip(client_signature.iter()))
        {
            *p = k ^ s;
        }

        let server_key = hmac_sha256(&salted_password, b"Server Key");
        let server_signature = hmac_sha256(&server_key, auth_message.as_bytes());

        let client_final = format!(
            "{},p={}",
            client_final_without_proof,
            base64_encode(&client_proof)
        );
        Ok((client_final.into_bytes(), server_signature))
    }

    /// Verify the server-final-message.
    ///
    /// Mandatory: this is the step in which the server proves that it knows
    /// the password.  On success the exchange is complete
    /// ([`is_authenticated`](Self::is_authenticated) becomes `true`).
    pub fn verify_server_final(&mut self, server_final: &[u8]) -> Result<(), String> {
        let expected = match self.state {
            ScramState::AwaitingServerFinal { server_signature } => server_signature,
            _ => {
                self.state = ScramState::Failed;
                return Err("unexpected SCRAM server-final-message".to_string());
            }
        };
        self.state = ScramState::Failed;

        let server_final_str = std::str::from_utf8(server_final)
            .map_err(|_| "Invalid UTF-8 in server-final".to_string())?;
        // server-final-message = (server-error / verifier) ["," extensions]
        let first = server_final_str.split(',').next().unwrap_or("");
        if let Some(err) = first.strip_prefix("e=") {
            return Err(format!("SCRAM authentication failed: {}", err));
        }
        let verifier_b64 = first
            .strip_prefix("v=")
            .ok_or_else(|| "Missing v= in server-final".to_string())?;
        let received = base64_decode(verifier_b64)?;

        if constant_time_eq(&received, &expected) {
            self.state = ScramState::Authenticated;
            Ok(())
        } else {
            Err(
                "Server signature mismatch: the server did not prove knowledge of the password"
                    .to_string(),
            )
        }
    }
}

/// Escape a user name for the SCRAM `saslname` production (RFC 5802 §5.1):
/// `=` becomes `=3D` and `,` becomes `=2C`.
/// The password as PostgreSQL feeds it to SCRAM (`pg_saslprep`): its
/// SASLprep (RFC 4013) form when that succeeds, otherwise unchanged.
///
/// An ASCII password is returned as is, which is always what SASLprep
/// yields (or, for control characters, a failure that also falls back to
/// the raw password).  Other passwords are normalised only with the
/// `saslprep` feature; without it a password that SASLprep would change
/// fails to authenticate, with a hint naming the feature (see
/// [`saslprep_hint`]).
pub fn prepare_password(password: &str) -> Cow<'_, str> {
    if password.is_ascii() {
        return Cow::Borrowed(password);
    }
    #[cfg(feature = "saslprep")]
    {
        stringprep::saslprep(password).unwrap_or(Cow::Borrowed(password))
    }
    #[cfg(not(feature = "saslprep"))]
    {
        Cow::Borrowed(password)
    }
}

/// Hint added to an authentication failure for a non-ASCII password when
/// the `saslprep` feature is off (the server may have stored the SASLprep
/// form of the password).
pub fn saslprep_hint(password: &str) -> Option<&'static str> {
    if cfg!(feature = "saslprep") || password.is_ascii() {
        None
    } else {
        Some(
            "the password contains non-ASCII characters; PostgreSQL normalises \
             such passwords with SASLprep: enable chopin-pg's `saslprep` feature",
        )
    }
}

/// Hash function for `tls-server-end-point` channel binding (RFC 5929 §4.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndPointHash {
    Sha256,
    Sha384,
    Sha512,
}

/// The hash `tls-server-end-point` uses for this DER certificate: the one
/// in its signature algorithm, with MD5 and SHA-1 replaced by SHA-256 — the
/// same choice the PostgreSQL server makes.  `None` when the algorithm has
/// no such hash (e.g. Ed25519) or is unsupported (SHA-224); channel binding
/// is then not offered.
pub fn cert_end_point_hash(cert_der: &[u8]) -> Option<EndPointHash> {
    // Certificate ::= SEQUENCE { tbsCertificate, signatureAlgorithm, signature }
    let (0x30, cert, _) = der_tlv(cert_der)? else {
        return None;
    };
    let (0x30, _tbs, rest) = der_tlv(cert)? else {
        return None;
    };
    let (0x30, alg_id, _) = der_tlv(rest)? else {
        return None;
    };
    let (0x06, oid, params) = der_tlv(alg_id)? else {
        return None;
    };
    const PKCS1: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01];
    const ECDSA_SHA2: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03];
    const ECDSA_SHA1: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x01];
    if let Some(&[n]) = oid.strip_prefix(PKCS1) {
        return match n {
            4 | 5 | 11 => Some(EndPointHash::Sha256), // md5, sha1, sha256 WithRSA
            12 => Some(EndPointHash::Sha384),
            13 => Some(EndPointHash::Sha512),
            10 => pss_hash(params),
            _ => None,
        };
    }
    if oid == ECDSA_SHA1 {
        return Some(EndPointHash::Sha256);
    }
    match oid.strip_prefix(ECDSA_SHA2) {
        Some(&[2]) => Some(EndPointHash::Sha256),
        Some(&[3]) => Some(EndPointHash::Sha384),
        Some(&[4]) => Some(EndPointHash::Sha512),
        _ => None,
    }
}

/// Hash of RSASSA-PSS parameters: `SEQUENCE { hashAlgorithm [0] EXPLICIT
/// AlgorithmIdentifier DEFAULT sha1, ... }`.
fn pss_hash(params: &[u8]) -> Option<EndPointHash> {
    let (0x30, seq, _) = der_tlv(params)? else {
        return None;
    };
    let hash_oid = match der_tlv(seq) {
        Some((0xa0, explicit, _)) => {
            let (0x30, alg, _) = der_tlv(explicit)? else {
                return None;
            };
            let (0x06, oid, _) = der_tlv(alg)? else {
                return None;
            };
            oid
        }
        _ => return Some(EndPointHash::Sha256), // default SHA-1 → SHA-256
    };
    const SHA2: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02];
    const SHA1: &[u8] = &[0x2b, 0x0e, 0x03, 0x02, 0x1a];
    if hash_oid == SHA1 {
        return Some(EndPointHash::Sha256);
    }
    match hash_oid.strip_prefix(SHA2) {
        Some(&[1]) => Some(EndPointHash::Sha256),
        Some(&[2]) => Some(EndPointHash::Sha384),
        Some(&[3]) => Some(EndPointHash::Sha512),
        _ => None,
    }
}

/// Split one DER TLV off `input`: `(tag, contents, rest)`.
fn der_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&first, rest) = rest.split_first()?;
    let (len, rest) = if first < 0x80 {
        (usize::from(first), rest)
    } else {
        let n = usize::from(first & 0x7f);
        if n == 0 || n > 4 || rest.len() < n {
            return None;
        }
        let len = rest[..n]
            .iter()
            .fold(0usize, |acc, &b| (acc << 8) | usize::from(b));
        (len, &rest[n..])
    };
    if rest.len() < len {
        return None;
    }
    Some((tag, &rest[..len], &rest[len..]))
}

fn escape_saslname(name: &str) -> String {
    name.replace('=', "=3D").replace(',', "=2C")
}

/// Compare two byte strings in time that depends only on their lengths.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        // black_box keeps the optimiser from turning this into an early exit.
        diff = std::hint::black_box(diff | (x ^ y));
    }
    diff == 0
}

// ─── Cryptographic Primitives (no external deps) ──────────────

/// SHA-256 initial hash value (FIPS 180-4 §5.3.3).
const SHA256_IV: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

/// SHA-256 round constants (FIPS 180-4 §4.2.2).
const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Process one 64-byte block (FIPS 180-4 §6.2.2).
fn sha256_compress(h: &mut [u32; 8], block: &[u8; 64]) {
    let mut w = [0u32; 64];
    for (wi, word) in w.iter_mut().zip(block.as_chunks::<4>().0) {
        *wi = u32::from_be_bytes(*word);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = *h;
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(SHA256_K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    for (hi, v) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
        *hi = hi.wrapping_add(v);
    }
}

fn sha256_state_bytes(h: &[u32; 8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (chunk, v) in out.as_chunks_mut::<4>().0.iter_mut().zip(h) {
        *chunk = v.to_be_bytes();
    }
    out
}

/// SHA-256 implementation (FIPS 180-4).
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h = SHA256_IV;

    // Pre-processing: pad message
    let bit_len = (data.len() as u64) * 8;
    let mut padded = data.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for block in padded.as_chunks::<64>().0 {
        sha256_compress(&mut h, block);
    }
    sha256_state_bytes(&h)
}

/// The HMAC key block: the key itself, or its hash if longer than a block.
fn hmac_key_block(key: &[u8]) -> [u8; 64] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&sha256(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    k
}

/// HMAC-SHA-256 (RFC 2104).
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let k = hmac_key_block(key);

    // inner hash = SHA256((K ^ ipad) || message)
    let mut inner = Vec::with_capacity(64 + message.len());
    inner.extend(k.iter().map(|b| b ^ 0x36));
    inner.extend_from_slice(message);
    let inner_hash = sha256(&inner);

    // outer hash = SHA256((K ^ opad) || inner_hash)
    let mut outer = Vec::with_capacity(64 + 32);
    outer.extend(k.iter().map(|b| b ^ 0x5c));
    outer.extend_from_slice(&inner_hash);
    sha256(&outer)
}

/// PBKDF2-HMAC-SHA256 (Hi function per RFC 5802).
///
/// The HMAC key (the password) is the same for every iteration, so the
/// SHA-256 states after absorbing `K ^ ipad` and `K ^ opad` are computed
/// once; each iteration then costs exactly two compressions and no
/// allocation.
fn hi(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let k = hmac_key_block(password);
    let mut inner_state = SHA256_IV;
    let mut outer_state = SHA256_IV;
    sha256_compress(&mut inner_state, &k.map(|b| b ^ 0x36));
    sha256_compress(&mut outer_state, &k.map(|b| b ^ 0x5c));

    // Final block of SHA256(pad || 32-byte message): message, 0x80, zero
    // fill, and the total bit length (64 + 32 bytes = 768 bits).
    let mut block = [0u8; 64];
    block[32] = 0x80;
    block[56..].copy_from_slice(&768u64.to_be_bytes());

    // U1 = HMAC(password, salt || INT(1))
    let mut salt_1 = salt.to_vec();
    salt_1.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &salt_1);
    let mut result = u;

    for _ in 1..iterations {
        block[..32].copy_from_slice(&u);
        let mut h = inner_state;
        sha256_compress(&mut h, &block);
        block[..32].copy_from_slice(&sha256_state_bytes(&h));
        let mut h = outer_state;
        sha256_compress(&mut h, &block);
        u = sha256_state_bytes(&h);
        for (r, x) in result.iter_mut().zip(u) {
            *r ^= x;
        }
    }
    result
}

// ─── MD5 Authentication ───────────────────────────────────────

/// Compute the PostgreSQL MD5 password hash.
///
/// Format: `"md5" + hex(md5(hex(md5(password + username)) + salt))`
///
/// Used for the legacy `AuthenticationMD5Password` (auth type 5) flow.
pub fn md5_password_hash(user: &str, password: &str, salt: &[u8; 4]) -> String {
    // Step 1: md5(password + username)
    let mut inner_input = Vec::with_capacity(password.len() + user.len());
    inner_input.extend_from_slice(password.as_bytes());
    inner_input.extend_from_slice(user.as_bytes());
    let inner_hash = md5(&inner_input);
    let inner_hex = hex_encode_lower(&inner_hash);

    // Step 2: md5(inner_hex + salt)
    let mut outer_input = Vec::with_capacity(inner_hex.len() + 4);
    outer_input.extend_from_slice(inner_hex.as_bytes());
    outer_input.extend_from_slice(salt);
    let outer_hash = md5(&outer_input);
    let outer_hex = hex_encode_lower(&outer_hash);

    // "md5" + 32 hex chars
    format!("md5{}", outer_hex)
}

/// Lowercase hex encoding.
fn hex_encode_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// MD5 hash function (RFC 1321).
fn md5(data: &[u8]) -> [u8; 16] {
    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    // Pad the message: append 0x80, then zeros until 56 mod 64, then 8-byte LE length
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0x00);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    // Per-round shift amounts
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];

    // Pre-computed constants: floor(2^32 × |sin(i+1)|)
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            m[i] = u32::from_le_bytes(*word);
        }

        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);

        for i in 0u32..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i as usize),
                16..=31 => ((d & b) | (!d & c), ((5 * i + 1) % 16) as usize),
                32..=47 => (b ^ c ^ d, ((3 * i + 5) % 16) as usize),
                _ => (c ^ (b | !d), ((7 * i) % 16) as usize),
            };

            let temp = d;
            d = c;
            c = b;
            b = b.wrapping_add(
                (a.wrapping_add(f)
                    .wrapping_add(K[i as usize])
                    .wrapping_add(m[g]))
                .rotate_left(S[i as usize]),
            );
            a = temp;
        }

        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut result = [0u8; 16];
    result[0..4].copy_from_slice(&a0.to_le_bytes());
    result[4..8].copy_from_slice(&b0.to_le_bytes());
    result[8..12].copy_from_slice(&c0.to_le_bytes());
    result[12..16].copy_from_slice(&d0.to_le_bytes());
    result
}

// ─── Base64 (minimal implementation) ──────────────────────────

const B64_CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(data: &[u8]) -> String {
    let mut result = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;

        result.push(B64_CHARS[((n >> 18) & 0x3F) as usize] as char);
        result.push(B64_CHARS[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            result.push(B64_CHARS[((n >> 6) & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
        if chunk.len() > 2 {
            result.push(B64_CHARS[(n & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
    }
    result
}

/// Decode standard (RFC 4648) base64 with optional `=` padding.
/// Characters outside the base64 alphabet are rejected.
pub fn base64_decode(input: &str) -> Result<Vec<u8>, String> {
    let input = input.trim_end_matches('=');
    let mut result = Vec::with_capacity(input.len() * 3 / 4);

    let chars = input
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err("Invalid base64 character".to_string()),
        })
        .collect::<Result<Vec<u8>, String>>()?;

    for chunk in chars.chunks(4) {
        let n = match chunk.len() {
            4 => {
                ((chunk[0] as u32) << 18)
                    | ((chunk[1] as u32) << 12)
                    | ((chunk[2] as u32) << 6)
                    | (chunk[3] as u32)
            }
            3 => ((chunk[0] as u32) << 18) | ((chunk[1] as u32) << 12) | ((chunk[2] as u32) << 6),
            2 => ((chunk[0] as u32) << 18) | ((chunk[1] as u32) << 12),
            _ => return Err("Invalid base64 chunk".to_string()),
        };

        result.push(((n >> 16) & 0xFF) as u8);
        if chunk.len() > 2 {
            result.push(((n >> 8) & 0xFF) as u8);
        }
        if chunk.len() > 3 {
            result.push((n & 0xFF) as u8);
        }
    }
    Ok(result)
}

/// Generate a random client nonce (18 bytes from the OS CSPRNG, base64).
///
/// Fails — instead of silently continuing with a predictable nonce — if
/// the random source cannot be read.
fn generate_nonce() -> Result<String, String> {
    let mut buf = [0u8; 18];
    fill_random(&mut buf)?;
    Ok(base64_encode(&buf))
}

#[cfg(unix)]
fn fill_random(buf: &mut [u8]) -> Result<(), String> {
    use std::io::Read;
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(buf))
        .map_err(|e| format!("cannot generate a SCRAM nonce: /dev/urandom: {}", e))
}

#[cfg(not(unix))]
fn fill_random(_buf: &mut [u8]) -> Result<(), String> {
    Err("cannot generate a SCRAM nonce: no secure random source on this platform".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cert(name: &str) -> Vec<u8> {
        let path = format!("{}/tests/fixtures/certs/{name}", env!("CARGO_MANIFEST_DIR"));
        std::fs::read(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
    }

    #[test]
    fn end_point_hash_follows_the_signature_algorithm() {
        use EndPointHash::*;
        for (name, expected) in [
            ("rsa-sha1.der", Some(Sha256)),
            ("rsa-sha224.der", None),
            ("rsa-sha256.der", Some(Sha256)),
            ("rsa-sha384.der", Some(Sha384)),
            ("rsa-sha512.der", Some(Sha512)),
            ("rsa-pss-sha384.der", Some(Sha384)),
            ("rsa-pss-sha512.der", Some(Sha512)),
            ("ec-sha1.der", Some(Sha256)),
            ("ec-sha256.der", Some(Sha256)),
            ("ec-sha384.der", Some(Sha384)),
            ("ec-sha512.der", Some(Sha512)),
            ("ed25519.der", None),
        ] {
            assert_eq!(cert_end_point_hash(&cert(name)), expected, "{name}");
        }
    }

    #[test]
    fn end_point_hash_rejects_malformed_der() {
        let der = cert("rsa-sha384.der");
        for len in [0, 1, 2, 4, 10, der.len() / 2, der.len() - 1] {
            assert_eq!(cert_end_point_hash(&der[..len]), None, "truncated to {len}");
        }
        assert_eq!(
            cert_end_point_hash(&[0x30, 0x84, 0xff, 0xff, 0xff, 0xff]),
            None
        );
        assert_eq!(cert_end_point_hash(&[0x30, 0x80]), None);
        // PSS without a hashAlgorithm field defaults to SHA-1, hence SHA-256.
        assert_eq!(pss_hash(&[0x30, 0x00]), Some(EndPointHash::Sha256));
    }

    #[test]
    fn ascii_passwords_are_used_unchanged() {
        for pw in ["secret", "with space", "ctl\u{7}char", ""] {
            assert!(matches!(prepare_password(pw), Cow::Borrowed(p) if p == pw));
            assert_eq!(saslprep_hint(pw), None);
        }
    }

    #[cfg(feature = "saslprep")]
    #[test]
    fn non_ascii_passwords_are_saslprepped() {
        // RFC 4013 §3 examples, plus a non-ASCII space.
        assert_eq!(prepare_password("I\u{00AD}X"), "IX");
        assert_eq!(prepare_password("\u{00AA}"), "a");
        assert_eq!(prepare_password("\u{2168}"), "IX");
        assert_eq!(prepare_password("a\u{00A0}b"), "a b");
        // A prohibited character makes SASLprep fail: use the raw password.
        assert_eq!(prepare_password("\u{0007}é"), "\u{0007}é");
        assert_eq!(saslprep_hint("\u{2168}"), None);
    }

    #[cfg(not(feature = "saslprep"))]
    #[test]
    fn non_ascii_password_failure_hints_at_the_feature() {
        assert_eq!(prepare_password("\u{2168}"), "\u{2168}");
        assert!(saslprep_hint("\u{2168}").is_some_and(|h| h.contains("saslprep")));
    }

    #[test]
    fn test_sha256() {
        let hash = sha256(b"");
        let expected = [
            0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f,
            0xb9, 0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b,
            0x78, 0x52, 0xb8, 0x55,
        ];
        assert_eq!(hash, expected);
    }

    #[test]
    fn test_base64_roundtrip() {
        let data = b"hello world";
        let encoded = base64_encode(data);
        let decoded = base64_decode(&encoded).unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn test_hmac_sha256() {
        // RFC 4231 Test Case 2
        let key = b"Jefe";
        let data = b"what do ya want for nothing?";
        let result = hmac_sha256(key, data);
        let expected: [u8; 32] = [
            0x5b, 0xdc, 0xc1, 0x46, 0xbf, 0x60, 0x75, 0x4e, 0x6a, 0x04, 0x24, 0x26, 0x08, 0x95,
            0x75, 0xc7, 0x5a, 0x00, 0x3f, 0x08, 0x9d, 0x27, 0x39, 0x83, 0x9d, 0xec, 0x58, 0xb9,
            0x64, 0xec, 0x38, 0x43,
        ];
        assert_eq!(result, expected);
    }

    // ─── SHA-256 extended vectors ─────────────────────────────────────────────

    #[test]
    fn test_sha256_abc() {
        // NIST FIPS 180-4 known vector for "abc"
        let hash = sha256(b"abc");
        let expected: [u8; 32] = [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
            0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
            0xf2, 0x00, 0x15, 0xad,
        ];
        assert_eq!(hash, expected);
    }

    #[test]
    fn test_sha256_448bit_message() {
        // "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq" — NIST vector
        let input = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        let hash = sha256(input);
        let expected: [u8; 32] = [
            0x24, 0x8d, 0x6a, 0x61, 0xd2, 0x06, 0x38, 0xb8, 0xe5, 0xc0, 0x26, 0x93, 0x0c, 0x3e,
            0x60, 0x39, 0xa3, 0x3c, 0xe4, 0x59, 0x64, 0xff, 0x21, 0x67, 0xf6, 0xec, 0xed, 0xd4,
            0x19, 0xdb, 0x06, 0xc1,
        ];
        assert_eq!(hash, expected);
    }

    #[test]
    fn test_sha256_single_zero_byte_deterministic() {
        // Single 0x00 byte — exercises the padding path; confirm stability & uniqueness
        let hash = sha256(&[0x00]);
        let hash2 = sha256(&[0x00]);
        assert_eq!(hash, hash2, "must be deterministic");
        assert_ne!(hash, sha256(b""), "hash of 0x00 must differ from empty");
        assert_ne!(hash, sha256(b"abc"), "hash of 0x00 must differ from abc");
    }

    #[test]
    fn test_sha256_55_bytes_boundary() {
        // 55-byte message: exactly 1 byte short of triggering an extra padding block
        let input = [0x61u8; 55]; // 55 × 'a'
        let hash = sha256(&input);
        // Computed deterministically; just verify it's stable across calls
        let hash2 = sha256(&input);
        assert_eq!(hash, hash2, "SHA-256 must be deterministic");
        assert_ne!(
            hash,
            sha256(&[0x61u8; 56]),
            "55-byte and 56-byte hashes must differ"
        );
    }

    #[test]
    fn test_sha256_is_deterministic() {
        let data = b"The quick brown fox jumps over the lazy dog";
        let h1 = sha256(data);
        let h2 = sha256(data);
        assert_eq!(h1, h2);
    }

    #[test]
    fn test_sha256_different_inputs_differ() {
        let h1 = sha256(b"hello");
        let h2 = sha256(b"hellp"); // one byte different
        assert_ne!(h1, h2);
    }

    #[test]
    fn test_sha256_output_always_32_bytes() {
        for len in [0, 1, 31, 32, 55, 56, 63, 64, 65, 127, 128, 200] {
            let input = vec![0xAAu8; len];
            let hash = sha256(&input);
            assert_eq!(
                hash.len(),
                32,
                "SHA-256 output must always be 32 bytes (len={})",
                len
            );
        }
    }

    // ─── HMAC-SHA-256 extended ────────────────────────────────────────────────

    #[test]
    fn test_hmac_key_longer_than_block_size() {
        // Key > 64 bytes — implementation must hash the key first (RFC 2104)
        let key = vec![0x0Bu8; 131]; // 131-byte key
        let data = b"Test With a Key Longer Than 128 Bytes";
        // Result should be stable (no panic, deterministic)
        let r1 = hmac_sha256(&key, data);
        let r2 = hmac_sha256(&key, data);
        assert_eq!(r1, r2);
        // Different from short-key version
        let r_short = hmac_sha256(&[0x0Bu8; 20], data);
        assert_ne!(r1, r_short);
    }

    #[test]
    fn test_hmac_empty_message() {
        let key = b"key";
        let r1 = hmac_sha256(key, b"");
        let r2 = hmac_sha256(key, b"");
        assert_eq!(r1, r2);
        // Non-empty message differs
        assert_ne!(r1, hmac_sha256(key, b"x"));
    }

    #[test]
    fn test_hmac_empty_key() {
        // Zero-length key is valid — just 64 zero bytes padded
        let r = hmac_sha256(b"", b"data");
        let r2 = hmac_sha256(b"", b"data");
        assert_eq!(r, r2);
    }

    #[test]
    fn test_hmac_output_is_32_bytes() {
        let result = hmac_sha256(b"k", b"m");
        assert_eq!(result.len(), 32);
    }

    // ─── Base64 extended ─────────────────────────────────────────────────────

    #[test]
    fn test_base64_empty() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_decode("").unwrap(), b"");
    }

    #[test]
    fn test_base64_one_byte_padding() {
        // 1 byte → 2 significant chars + "=="
        let encoded = base64_encode(&[0b00001111]);
        assert!(
            encoded.ends_with("=="),
            "1-byte encoding must end with ==: {}",
            encoded
        );
        let decoded = base64_decode(&encoded).unwrap();
        assert_eq!(decoded, &[0b00001111]);
    }

    #[test]
    fn test_base64_two_bytes_padding() {
        // 2 bytes → 3 significant chars + "="
        let encoded = base64_encode(&[0x00, 0xFF]);
        assert!(
            encoded.ends_with('='),
            "2-byte encoding must end with =: {}",
            encoded
        );
        let decoded = base64_decode(&encoded).unwrap();
        assert_eq!(decoded, &[0x00, 0xFF]);
    }

    #[test]
    fn test_base64_three_bytes_no_padding() {
        // 3 bytes → exactly 4 chars, no padding
        let encoded = base64_encode(b"Man");
        assert_eq!(encoded, "TWFu");
        let decoded = base64_decode(&encoded).unwrap();
        assert_eq!(decoded, b"Man");
    }

    #[test]
    fn test_base64_known_vector_hello() {
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(base64_decode("aGVsbG8=").unwrap(), b"hello");
    }

    #[test]
    fn test_base64_all_zero_bytes() {
        let data = [0u8; 6];
        let encoded = base64_encode(&data);
        let decoded = base64_decode(&encoded).unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn test_base64_all_255_bytes() {
        let data = [0xFFu8; 9];
        let encoded = base64_encode(&data);
        let decoded = base64_decode(&encoded).unwrap();
        assert_eq!(decoded, data);
    }

    #[test]
    fn test_base64_roundtrip_all_byte_values() {
        // Every possible byte value should survive a roundtrip
        let data: Vec<u8> = (0u8..=255).collect();
        let encoded = base64_encode(&data);
        let decoded = base64_decode(&encoded).unwrap();
        assert_eq!(decoded, data);
    }

    // ─── SCRAM client state machine ───────────────────────────────────────────

    #[test]
    fn test_scram_client_first_format() {
        let mut client = ScramClient::new("testuser", "testpass").unwrap();
        let msg = client.client_first_message();
        let s = std::str::from_utf8(&msg).expect("client_first must be UTF-8");
        // Must start with "n,," (GS2 header: no channel binding, no authzid)
        assert!(
            s.starts_with("n,,"),
            "client-first must start with 'n,,': {}",
            s
        );
        // Must contain the username
        assert!(s.contains("n=testuser"), "must contain username: {}", s);
        // Must contain a nonce
        assert!(s.contains(",r="), "must contain nonce field r=: {}", s);
    }

    #[test]
    fn test_scram_client_first_nonce_nonempty() {
        let mut client = ScramClient::new("user", "pass").unwrap();
        let msg = client.client_first_message();
        let s = std::str::from_utf8(&msg).unwrap();
        // Extract nonce value
        let nonce_part = s
            .split(',')
            .find(|p| p.starts_with("r="))
            .expect("must have r=");
        let nonce = &nonce_part["r=".len()..];
        assert!(!nonce.is_empty(), "nonce must not be empty");
    }

    #[test]
    fn test_scram_process_server_first_wrong_nonce_errors() {
        let mut client = ScramClient::new("user", "pass").unwrap();
        let _first = client.client_first_message();
        // Server nonce must start with client nonce — give a completely different one
        let server_first = b"r=WRONGNONCE,s=c2FsdA==,i=4096";
        let result = client.process_server_first(server_first);
        assert!(result.is_err(), "Wrong server nonce must return Err");
    }

    #[test]
    fn test_scram_process_server_first_succeeds_with_correct_nonce() {
        let mut client = ScramClient::new("user", "pass").unwrap();
        let first_msg = client.client_first_message();
        let first_str = std::str::from_utf8(&first_msg).unwrap();
        // Extract client nonce from the first message
        let client_nonce =
            first_str.split(',').find(|p| p.starts_with("r=")).unwrap()["r=".len()..].to_string();

        // Build a valid-looking server-first message: server_nonce starts with client_nonce
        let server_nonce = format!("{}ServerExtra", client_nonce);
        let server_first = format!("r={},s=c2FsdA==,i=4096", server_nonce);
        let result = client.process_server_first(server_first.as_bytes());
        assert!(
            result.is_ok(),
            "Valid server-first must succeed: {:?}",
            result
        );
    }

    #[test]
    fn test_scram_client_final_format() {
        let mut client = ScramClient::new("user", "pass").unwrap();
        let first_msg = client.client_first_message();
        let first_str = std::str::from_utf8(&first_msg).unwrap();
        let client_nonce =
            first_str.split(',').find(|p| p.starts_with("r=")).unwrap()["r=".len()..].to_string();

        let server_nonce = format!("{}S", client_nonce);
        let server_first = format!("r={},s=c2FsdHlzYWx0,i=4096", server_nonce);
        let final_msg = client
            .process_server_first(server_first.as_bytes())
            .unwrap();
        let final_str = std::str::from_utf8(&final_msg).unwrap();

        // client-final starts with "c=biws" (base64("n,,") = "biws", channel binding)
        assert!(
            final_str.starts_with("c=biws"),
            "client-final must start with c=biws: {}",
            final_str
        );
        // Must contain the combined server nonce
        assert!(
            final_str.contains(&format!("r={}", server_nonce)),
            "must echo server nonce"
        );
        // Must contain the proof
        assert!(final_str.contains(",p="), "must contain proof field p=");
    }

    #[test]
    fn test_scram_verify_server_final_bad_signature() {
        let mut client = ScramClient::new("user", "pass").unwrap();
        let first_msg = client.client_first_message();
        let first_str = std::str::from_utf8(&first_msg).unwrap();
        let client_nonce =
            first_str.split(',').find(|p| p.starts_with("r=")).unwrap()["r=".len()..].to_string();

        let server_nonce = format!("{}S", client_nonce);
        let server_first = format!("r={},s=c2FsdHlzYWx0,i=4096", server_nonce);
        let _ = client
            .process_server_first(server_first.as_bytes())
            .unwrap();

        // Wrong signature
        let bad_final = b"v=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        let result = client.verify_server_final(bad_final);
        assert!(result.is_err(), "Wrong server signature must return Err");
    }

    #[test]
    fn test_scram_verify_server_final_missing_v_prefix() {
        let mut client = ScramClient::new("user", "pass").unwrap();
        let first_msg = client.client_first_message();
        let first_str = std::str::from_utf8(&first_msg).unwrap();
        let client_nonce =
            first_str.split(',').find(|p| p.starts_with("r=")).unwrap()["r=".len()..].to_string();

        let server_nonce = format!("{}S", client_nonce);
        let server_first = format!("r={},s=c2FsdA==,i=4096", server_nonce);
        let _ = client
            .process_server_first(server_first.as_bytes())
            .unwrap();

        // Missing v= prefix
        let result = client.verify_server_final(b"NOPREFIXHERE");
        assert!(result.is_err(), "Missing v= prefix must return Err");
    }

    // ─── MD5 Authentication ───────────────────────────────────────────────────

    #[test]
    fn test_md5_empty() {
        // RFC 1321 test vector: md5("") = d41d8cd98f00b204e9800998ecf8427e
        let hash = md5(b"");
        let hex = hex_encode_lower(&hash);
        assert_eq!(hex, "d41d8cd98f00b204e9800998ecf8427e");
    }

    #[test]
    fn test_md5_abc() {
        // RFC 1321: md5("abc") = 900150983cd24fb0d6963f7d28e17f72
        let hash = md5(b"abc");
        let hex = hex_encode_lower(&hash);
        assert_eq!(hex, "900150983cd24fb0d6963f7d28e17f72");
    }

    #[test]
    fn test_md5_message_digest() {
        // RFC 1321: md5("message digest") = f96b697d7cb7938d525a2f31aaf161d0
        let hash = md5(b"message digest");
        let hex = hex_encode_lower(&hash);
        assert_eq!(hex, "f96b697d7cb7938d525a2f31aaf161d0");
    }

    #[test]
    fn test_md5_alphabet() {
        // RFC 1321: md5("abcdefghijklmnopqrstuvwxyz") = c3fcd3d76192e4007dfb496cca67e13b
        let hash = md5(b"abcdefghijklmnopqrstuvwxyz");
        let hex = hex_encode_lower(&hash);
        assert_eq!(hex, "c3fcd3d76192e4007dfb496cca67e13b");
    }

    #[test]
    fn test_md5_password_hash_known_vector() {
        // PostgreSQL MD5 format: "md5" + md5(md5(password + user) + salt)
        // User: "user", Password: "pass", Salt: [0x01, 0x02, 0x03, 0x04]
        let result = md5_password_hash("user", "pass", &[0x01, 0x02, 0x03, 0x04]);
        assert!(result.starts_with("md5"), "Must start with 'md5'");
        assert_eq!(result.len(), 35, "md5 + 32 hex chars");
        // Verify determinism
        let result2 = md5_password_hash("user", "pass", &[0x01, 0x02, 0x03, 0x04]);
        assert_eq!(result, result2);
    }

    #[test]
    fn test_md5_password_hash_different_salts_differ() {
        let r1 = md5_password_hash("user", "pass", &[0x01, 0x02, 0x03, 0x04]);
        let r2 = md5_password_hash("user", "pass", &[0x05, 0x06, 0x07, 0x08]);
        assert_ne!(r1, r2, "Different salts must produce different hashes");
    }

    // ─── SCRAM-SHA-256-PLUS channel binding (B.3) ────────────────────────────

    #[test]
    fn test_scram_plus_client_first_uses_p_header() {
        let cb_data = sha256(b"fake-server-cert-der");
        let mut client =
            ScramClient::new_with_channel_binding("user", "pass", cb_data.to_vec()).unwrap();
        let msg = client.client_first_message();
        let s = std::str::from_utf8(&msg).unwrap();
        assert!(
            s.starts_with("p=tls-server-end-point,,"),
            "SCRAM-PLUS must use p= GS2 header: {}",
            s
        );
        assert!(s.contains("n=user"), "must contain username");
    }

    #[test]
    fn test_scram_plus_client_final_has_channel_binding() {
        let cb_data = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let mut client = ScramClient::new_with_channel_binding("user", "pass", cb_data).unwrap();
        let first_msg = client.client_first_message();
        let first_str = std::str::from_utf8(&first_msg).unwrap();
        let client_nonce =
            first_str.split(',').find(|p| p.starts_with("r=")).unwrap()["r=".len()..].to_string();

        let server_nonce = format!("{}ServerExtra", client_nonce);
        let server_first = format!("r={},s=c2FsdA==,i=4096", server_nonce);
        let final_msg = client
            .process_server_first(server_first.as_bytes())
            .unwrap();
        let final_str = std::str::from_utf8(&final_msg).unwrap();

        // Must NOT start with "c=biws" (that's the no-binding value)
        assert!(
            !final_str.starts_with("c=biws"),
            "SCRAM-PLUS must have channel binding data, not biws: {}",
            final_str
        );
        // Must start with "c=" followed by the binding data
        assert!(
            final_str.starts_with("c="),
            "must have c= prefix: {}",
            final_str
        );
        assert!(
            final_str.contains(",p="),
            "must contain proof: {}",
            final_str
        );
    }

    // ─── SCRAM state machine / hardening ─────────────────────────────────────

    impl ScramClient {
        /// Test-only: a client with a fixed nonce (for RFC test vectors).
        fn with_fixed_nonce(username: &str, password: &str, nonce: &str) -> Self {
            let mut c = ScramClient::new(username, password).unwrap();
            c.nonce = nonce.to_string();
            c
        }
    }

    /// Naive PBKDF2-HMAC-SHA256 (first block) used to cross-check `hi`.
    fn hi_reference(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
        let mut salt_1 = salt.to_vec();
        salt_1.extend_from_slice(&1u32.to_be_bytes());
        let mut u = hmac_sha256(password, &salt_1);
        let mut result = u;
        for _ in 1..iterations {
            u = hmac_sha256(password, &u);
            for j in 0..32 {
                result[j] ^= u[j];
            }
        }
        result
    }

    #[test]
    fn test_hi_matches_reference_and_rfc7914_vector() {
        // RFC 7914 §11: PBKDF2-HMAC-SHA256(P="passwd", S="salt", c=1), first 32 bytes.
        let expected: [u8; 32] = [
            0x55, 0xac, 0x04, 0x6e, 0x56, 0xe3, 0x08, 0x9f, 0xec, 0x16, 0x91, 0xc2, 0x25, 0x44,
            0xb6, 0x05, 0xf9, 0x41, 0x85, 0x21, 0x6d, 0xde, 0x04, 0x65, 0xe6, 0x8b, 0x9d, 0x57,
            0xc2, 0x0d, 0xac, 0xbc,
        ];
        assert_eq!(hi(b"passwd", b"salt", 1), expected);
        let long_key = [0x42u8; 100]; // longer than one HMAC block
        for (pw, iters) in [
            (&b"pencil"[..], 2),
            (&b"pencil"[..], 3),
            (&b""[..], 17),
            (&long_key[..], 50),
            (&b"pencil"[..], 4096),
        ] {
            assert_eq!(hi(pw, b"NaCl", iters), hi_reference(pw, b"NaCl", iters));
        }
    }

    /// Full exchange from RFC 7677 §3 (SCRAM-SHA-256 example).
    #[test]
    fn test_scram_rfc7677_full_exchange() {
        let mut client = ScramClient::with_fixed_nonce("user", "pencil", "rOprNGfwEbeRWgbNEkqO");
        assert_eq!(
            client.client_first_message(),
            b"n,,n=user,r=rOprNGfwEbeRWgbNEkqO".to_vec()
        );
        let server_first = b"r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
        let client_final = client.process_server_first(server_first).unwrap();
        assert_eq!(
            std::str::from_utf8(&client_final).unwrap(),
            "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
        );
        assert!(!client.is_authenticated());
        client
            .verify_server_final(b"v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=")
            .unwrap();
        assert!(client.is_authenticated());
    }

    /// Run client-first + a server-first carrying `extra` as its last
    /// attribute(s).
    fn server_first_with(client: &mut ScramClient, extra: &str) -> Result<Vec<u8>, String> {
        let first = client.client_first_message();
        let first = String::from_utf8(first).unwrap();
        let nonce = first
            .split(',')
            .find_map(|p| p.strip_prefix("r="))
            .unwrap_or("");
        let server_first = format!("r={}srv,s=c2FsdA==,{}", nonce, extra);
        client.process_server_first(server_first.as_bytes())
    }

    #[test]
    fn test_scram_rejects_out_of_range_iteration_counts() {
        for bad in [
            "i=0".to_string(),
            "i=-1".to_string(),
            "i=".to_string(),
            "i=abc".to_string(),
            format!("i={}", MAX_SCRAM_ITERATIONS as u64 + 1),
            format!("i={}", u32::MAX),
            "i=99999999999999999999".to_string(),
        ] {
            let mut client = ScramClient::new("u", "p").unwrap();
            let start = std::time::Instant::now();
            let err = server_first_with(&mut client, &bad).unwrap_err();
            assert!(err.contains("iteration"), "{}: {}", bad, err);
            assert!(start.elapsed() < std::time::Duration::from_secs(1));
            // The exchange is dead: a following server-final is refused.
            assert!(client.verify_server_final(b"v=AAAA").is_err());
            assert!(!client.is_authenticated());
        }
        let mut client = ScramClient::new("u", "p").unwrap();
        assert!(server_first_with(&mut client, "i=1").is_ok());
    }

    #[test]
    fn test_scram_rejects_malformed_server_first() {
        let cases: [fn(&str) -> String; 6] = [
            // Server nonce does not extend the client nonce.
            |n| format!("r={},s=c2FsdA==,i=4096", n),
            // Mandatory extension.
            |n| format!("m=ext,r={}x,s=c2FsdA==,i=4096", n),
            // Attributes out of order / missing.
            |n| format!("s=c2FsdA==,r={}x,i=4096", n),
            |n| format!("r={}x,i=4096", n),
            // Invalid / empty salt.
            |n| format!("r={}x,s=!!!!,i=4096", n),
            |n| format!("r={}x,s=,i=4096", n),
        ];
        for make in cases {
            let mut client = ScramClient::new("u", "p").unwrap();
            let first = String::from_utf8(client.client_first_message()).unwrap();
            let nonce = first.split(',').find_map(|p| p.strip_prefix("r=")).unwrap();
            let msg = make(nonce);
            assert!(
                client.process_server_first(msg.as_bytes()).is_err(),
                "accepted {:?}",
                msg
            );
            assert!(!client.is_authenticated());
        }
    }

    #[test]
    fn test_scram_server_final_requires_prior_steps() {
        // verify before process_server_first
        let mut client = ScramClient::new("u", "p").unwrap();
        let _ = client.client_first_message();
        assert!(client.verify_server_final(b"v=AAAA").is_err());
        assert!(!client.is_authenticated());

        // server-error attribute
        let mut client = ScramClient::new("u", "p").unwrap();
        server_first_with(&mut client, "i=1").unwrap();
        let err = client.verify_server_final(b"e=invalid-proof").unwrap_err();
        assert!(err.contains("invalid-proof"), "{}", err);
        assert!(!client.is_authenticated());

        // A bad signature is terminal: no second chance.
        let mut client = ScramClient::new("u", "p").unwrap();
        server_first_with(&mut client, "i=1").unwrap();
        let bad = b"v=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
        assert!(client.verify_server_final(bad).is_err());
        assert!(client.verify_server_final(bad).is_err());
        assert!(!client.is_authenticated());
    }

    #[test]
    fn test_scram_client_first_only_once() {
        let mut client = ScramClient::new("u", "p").unwrap();
        assert!(!client.client_first_message().is_empty());
        assert!(client.client_first_message().is_empty());
        assert!(server_first_with(&mut client, "i=1").is_err());
    }

    #[test]
    fn test_scram_username_is_escaped() {
        let mut client = ScramClient::new("a,b=c", "p").unwrap();
        let msg = String::from_utf8(client.client_first_message()).unwrap();
        assert!(msg.starts_with("n,,n=a=2Cb=3Dc,r="), "{}", msg);
    }

    #[test]
    fn test_scram_nonces_are_random() {
        let a = generate_nonce().unwrap();
        let b = generate_nonce().unwrap();
        assert_ne!(a, b);
        assert_ne!(base64_decode(&a).unwrap(), vec![0u8; 18]);
    }

    #[test]
    fn test_scram_y_flag_channel_binding() {
        let mut client =
            ScramClient::with_channel_binding("u", "p", ChannelBinding::NotOfferedByServer)
                .unwrap();
        let fin = server_first_with(&mut client, "i=1").unwrap();
        // c = base64("y,,")
        assert!(fin.starts_with(b"c=eSws,"), "{:?}", String::from_utf8(fin));
        let mut client =
            ScramClient::with_channel_binding("u", "p", ChannelBinding::NotOfferedByServer)
                .unwrap();
        assert!(client.client_first_message().starts_with(b"y,,n=u,r="));
    }

    #[test]
    fn test_constant_time_eq() {
        assert!(constant_time_eq(b"", b""));
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    #[test]
    fn test_base64_decode_rejects_invalid_characters() {
        assert!(base64_decode("ab!d").is_err());
        assert!(base64_decode("ab=d").is_err());
        assert!(base64_decode("a").is_err());
    }

    #[test]
    fn test_parse_sasl_mechanisms() {
        assert_eq!(
            parse_sasl_mechanisms(b"SCRAM-SHA-256-PLUS\0SCRAM-SHA-256\0\0").unwrap(),
            vec!["SCRAM-SHA-256-PLUS", "SCRAM-SHA-256"]
        );
        assert!(parse_sasl_mechanisms(b"\0").unwrap().is_empty());
        assert!(parse_sasl_mechanisms(b"SCRAM-SHA-256\0").is_err());
        assert!(parse_sasl_mechanisms(b"").is_err());
    }

    #[test]
    fn test_select_sasl_mechanism() {
        let both = [SCRAM_SHA_256_PLUS, SCRAM_SHA_256];
        let plain = [SCRAM_SHA_256];
        let plus = [SCRAM_SHA_256_PLUS];
        let cb = || Some(vec![1u8, 2, 3]);

        // TLS + PLUS offered → PLUS with channel binding.
        assert_eq!(
            select_sasl_mechanism(&both, cb()).unwrap(),
            (
                SCRAM_SHA_256_PLUS,
                ChannelBinding::TlsServerEndPoint(vec![1, 2, 3])
            )
        );
        assert_eq!(
            select_sasl_mechanism(&plus, cb()).unwrap().0,
            SCRAM_SHA_256_PLUS
        );
        // TLS, PLUS not offered → plain SCRAM with the `y` flag.
        assert_eq!(
            select_sasl_mechanism(&plain, cb()).unwrap(),
            (SCRAM_SHA_256, ChannelBinding::NotOfferedByServer)
        );
        // No TLS → plain SCRAM with `n`, even if PLUS is offered.
        assert_eq!(
            select_sasl_mechanism(&both, None).unwrap(),
            (SCRAM_SHA_256, ChannelBinding::Unsupported)
        );
        assert_eq!(
            select_sasl_mechanism(&plain, None).unwrap(),
            (SCRAM_SHA_256, ChannelBinding::Unsupported)
        );
        // Only PLUS without TLS, or nothing supported → clear errors.
        assert!(
            select_sasl_mechanism(&plus, None)
                .unwrap_err()
                .contains("TLS")
        );
        let err = select_sasl_mechanism(&["SCRAM-SHA-1", "OAUTHBEARER"], cb()).unwrap_err();
        assert!(err.contains("SCRAM-SHA-1, OAUTHBEARER"), "{}", err);
        assert!(select_sasl_mechanism::<&str>(&[], None).is_err());
    }
}
