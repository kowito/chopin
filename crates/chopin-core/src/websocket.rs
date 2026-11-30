//! RFC 6455 WebSocket upgrade handshake and frame codec.
//!
//! - Handshake: [`is_upgrade_request`] validates an upgrade request and
//!   [`upgrade_response`] / [`ws_upgrade`] build the `101 Switching Protocols`
//!   response (with `Sec-WebSocket-Accept` from [`accept_key`]).
//! - Frames: [`decode_frame`] parses (and validates) one client frame;
//!   [`encode_text`], [`encode_binary`], [`encode_close`], [`encode_ping`]
//!   and [`encode_pong`] build server frames.
//!
//! **Codec only for now:** the server does not yet hand an upgraded
//! connection to a WebSocket session, so a `101` response is the last thing
//! sent on its connection, which is then closed.  Use the codec with your own
//! socket handling, or terminate WebSockets in a proxy.
// src/websocket.rs — RFC 6455 WebSocket support

use crate::http::{Context, Request, Response};

// ── Constants ────────────────────────────────────────────────────────────────

/// The magic GUID from RFC 6455 §4.2.2, concatenated with the client's
/// `Sec-WebSocket-Key` to derive the accept key.
const WS_MAGIC: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// WebSocket frame opcodes (RFC 6455 §5.2).
pub const OPCODE_CONTINUATION: u8 = 0x0;
pub const OPCODE_TEXT: u8 = 0x1;
pub const OPCODE_BINARY: u8 = 0x2;
pub const OPCODE_CLOSE: u8 = 0x8;
pub const OPCODE_PING: u8 = 0x9;
pub const OPCODE_PONG: u8 = 0xA;

/// Maximum payload size we'll accept for a single frame (16 MiB).
const MAX_FRAME_PAYLOAD: u64 = 16 * 1024 * 1024;

// ── Handshake ────────────────────────────────────────────────────────────────

/// Check if a request is a valid WebSocket upgrade request (RFC 6455 §4.2.1).
///
/// Validates:
/// - method `GET`
/// - `Upgrade` contains the token `websocket` (case-insensitive)
/// - `Connection` contains the token `upgrade` (case-insensitive)
/// - `Sec-WebSocket-Version: 13`
/// - exactly one `Sec-WebSocket-Key`, the base64 encoding of 16 bytes
pub fn is_upgrade_request(req: &Request<'_>) -> bool {
    let has_token =
        |val: &str, token: &str| val.split(',').any(|t| t.trim().eq_ignore_ascii_case(token));
    let mut has_upgrade = false;
    let mut has_connection = false;
    let mut has_version_13 = false;
    let mut keys = 0;

    for &(name, val) in req.headers.iter().take(req.header_count as usize) {
        if name.eq_ignore_ascii_case("upgrade") {
            has_upgrade |= has_token(val, "websocket");
        } else if name.eq_ignore_ascii_case("connection") {
            has_connection |= has_token(val, "upgrade");
        } else if name.eq_ignore_ascii_case("sec-websocket-version") {
            has_version_13 |= val.trim() == "13";
        } else if name.eq_ignore_ascii_case("sec-websocket-key") {
            keys += if is_valid_key(val) { 1 } else { 2 }; // invalid => reject
        }
    }

    req.method == crate::http::Method::Get
        && has_upgrade
        && has_connection
        && has_version_13
        && keys == 1
}

/// A `Sec-WebSocket-Key` is the base64 encoding of 16 random bytes:
/// 22 alphabet characters followed by `==`.
fn is_valid_key(key: &str) -> bool {
    let b = key.as_bytes();
    b.len() == 24
        && b.ends_with(b"==")
        && b[..22]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'+' || *c == b'/')
}

/// Extract the `Sec-WebSocket-Key` header value from a request.
pub fn websocket_key<'a>(req: &'a Request<'a>) -> Option<&'a str> {
    req.headers
        .iter()
        .take(req.header_count as usize)
        .find(|(name, _)| name.eq_ignore_ascii_case("sec-websocket-key"))
        .map(|&(_, val)| val)
}

/// Compute the `Sec-WebSocket-Accept` value for a given client key.
///
/// Per RFC 6455 §4.2.2: `base64(SHA-1(key + MAGIC_GUID))`.
pub fn accept_key(client_key: &str) -> String {
    let mut input = Vec::with_capacity(client_key.len() + WS_MAGIC.len());
    input.extend_from_slice(client_key.as_bytes());
    input.extend_from_slice(WS_MAGIC);
    let hash = sha1(&input);
    base64_encode(&hash)
}

/// Build a `101 Switching Protocols` response for a valid WebSocket upgrade.
///
/// Returns `None` if the request is not a valid WS upgrade request.
pub fn upgrade_response(req: &Request<'_>) -> Option<Response> {
    if !is_upgrade_request(req) {
        return None;
    }
    let key = websocket_key(req)?;
    let accept = accept_key(key);

    let resp = Response::new(101)
        .with_header("Upgrade", "websocket")
        .with_header("Connection", "Upgrade")
        .with_header("Sec-WebSocket-Accept", accept);
    Some(resp)
}

/// Helper on [`Context`] to check for a WebSocket upgrade and produce the
/// 101 response in one call.
pub fn ws_upgrade(ctx: &Context<'_>) -> Option<Response> {
    upgrade_response(&ctx.req)
}

// ── Frame codec ──────────────────────────────────────────────────────────────

/// A decoded WebSocket frame.
#[derive(Debug, Clone)]
pub struct WsFrame {
    /// `true` if this is the final fragment.
    pub fin: bool,
    /// Opcode (OPCODE_TEXT, OPCODE_BINARY, etc.).
    pub opcode: u8,
    /// The unmasked payload data.
    pub payload: Vec<u8>,
}

/// A high-level WebSocket message (assembled from one or more frames).
#[derive(Debug, Clone, PartialEq)]
pub enum WsMessage {
    Text(String),
    Binary(Vec<u8>),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close(Option<(u16, String)>),
}

/// Error type for WebSocket operations.
#[derive(Debug)]
pub enum WsError {
    /// Not enough data in the buffer to parse a complete frame.
    Incomplete,
    /// Protocol violation (reserved bits set, invalid opcode, etc.).
    Protocol(&'static str),
    /// Payload exceeds the maximum allowed size.
    PayloadTooLarge,
    /// UTF-8 validation failed on a text frame.
    InvalidUtf8,
}

/// Decode a single client-to-server WebSocket frame from a byte buffer.
///
/// Returns the parsed frame and the number of bytes consumed from `buf`.
/// Enforces RFC 6455 for frames a server receives:
/// - frames must be masked (§5.1) and use no reserved bits or opcodes (§5.2);
/// - control frames (close/ping/pong) must be unfragmented with ≤ 125-byte
///   payloads (§5.5);
/// - an unfragmented text frame must be valid UTF-8 (§8.1) — fragmented text
///   can only be validated once the message is reassembled;
/// - a close frame's payload must be empty or a valid status code followed by
///   UTF-8 (§5.5.1, §7.4).
pub fn decode_frame(buf: &[u8]) -> Result<(WsFrame, usize), WsError> {
    if buf.len() < 2 {
        return Err(WsError::Incomplete);
    }

    let b0 = buf[0];
    let b1 = buf[1];

    let fin = b0 & 0x80 != 0;
    let rsv = b0 & 0x70;
    if rsv != 0 {
        return Err(WsError::Protocol("reserved bits must be 0"));
    }
    let opcode = b0 & 0x0F;
    let is_control = opcode & 0x08 != 0;
    match opcode {
        OPCODE_CONTINUATION | OPCODE_TEXT | OPCODE_BINARY | OPCODE_CLOSE | OPCODE_PING
        | OPCODE_PONG => {}
        _ => return Err(WsError::Protocol("reserved opcode")),
    }
    if is_control && !fin {
        return Err(WsError::Protocol("control frames must not be fragmented"));
    }
    let masked = b1 & 0x80 != 0;
    if !masked {
        return Err(WsError::Protocol("client frames must be masked"));
    }
    let mut payload_len = (b1 & 0x7F) as u64;

    let mut offset = 2usize;

    if payload_len == 126 {
        if buf.len() < offset + 2 {
            return Err(WsError::Incomplete);
        }
        payload_len = u16::from_be_bytes([buf[offset], buf[offset + 1]]) as u64;
        offset += 2;
    } else if payload_len == 127 {
        if buf.len() < offset + 8 {
            return Err(WsError::Incomplete);
        }
        payload_len = u64::from_be_bytes([
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
            buf[offset + 4],
            buf[offset + 5],
            buf[offset + 6],
            buf[offset + 7],
        ]);
        offset += 8;
    }

    if is_control && payload_len > 125 {
        return Err(WsError::Protocol("control frame payload over 125 bytes"));
    }
    if payload_len > MAX_FRAME_PAYLOAD {
        return Err(WsError::PayloadTooLarge);
    }

    let mask_key = if masked {
        if buf.len() < offset + 4 {
            return Err(WsError::Incomplete);
        }
        let key = [
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
        ];
        offset += 4;
        Some(key)
    } else {
        None
    };

    let payload_len = payload_len as usize;
    if buf.len() < offset + payload_len {
        return Err(WsError::Incomplete);
    }

    let mut payload = buf[offset..offset + payload_len].to_vec();

    // Unmask if masked
    if let Some(key) = mask_key {
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= key[i & 3];
        }
    }

    match opcode {
        OPCODE_TEXT if fin && std::str::from_utf8(&payload).is_err() => {
            return Err(WsError::InvalidUtf8);
        }
        OPCODE_CLOSE if !payload.is_empty() => {
            if payload.len() < 2 {
                return Err(WsError::Protocol("close payload of 1 byte"));
            }
            if !is_valid_close_code(u16::from_be_bytes([payload[0], payload[1]])) {
                return Err(WsError::Protocol("invalid close code"));
            }
            if std::str::from_utf8(&payload[2..]).is_err() {
                return Err(WsError::InvalidUtf8);
            }
        }
        _ => {}
    }

    Ok((
        WsFrame {
            fin,
            opcode,
            payload,
        },
        offset + payload_len,
    ))
}

/// Status codes a peer may send in a close frame (RFC 6455 §7.4).
fn is_valid_close_code(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999)
}

/// Encode a WebSocket frame for sending (server → client, unmasked).
///
/// Returns the encoded frame bytes ready for writing.  Only the low 4 bits
/// of `opcode` are used (the RSV bits are never set).
pub fn encode_frame(opcode: u8, payload: &[u8], fin: bool) -> Vec<u8> {
    let mut frame = Vec::with_capacity(10 + payload.len());
    let opcode = opcode & 0x0F;
    let b0 = if fin { 0x80 | opcode } else { opcode };
    frame.push(b0);

    // Server-to-client frames MUST NOT be masked (RFC 6455 §5.1).
    let len = payload.len();
    if len < 126 {
        frame.push(len as u8);
    } else if len <= 0xFFFF {
        frame.push(126);
        frame.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        frame.push(127);
        frame.extend_from_slice(&(len as u64).to_be_bytes());
    }

    frame.extend_from_slice(payload);
    frame
}

/// Encode a text message frame.
pub fn encode_text(text: &str) -> Vec<u8> {
    encode_frame(OPCODE_TEXT, text.as_bytes(), true)
}

/// Encode a binary message frame.
pub fn encode_binary(data: &[u8]) -> Vec<u8> {
    encode_frame(OPCODE_BINARY, data, true)
}

/// Encode a close frame with an optional status code and reason.
///
/// The reason is truncated (at a character boundary) to 123 bytes so the
/// control frame stays within the 125-byte limit.
pub fn encode_close(code: Option<u16>, reason: &str) -> Vec<u8> {
    let mut end = reason.len().min(123);
    while !reason.is_char_boundary(end) {
        end -= 1;
    }
    let reason = &reason[..end];
    match code {
        Some(c) => {
            let mut payload = Vec::with_capacity(2 + reason.len());
            payload.extend_from_slice(&c.to_be_bytes());
            payload.extend_from_slice(reason.as_bytes());
            encode_frame(OPCODE_CLOSE, &payload, true)
        }
        None => encode_frame(OPCODE_CLOSE, &[], true),
    }
}

/// Encode a ping frame.
pub fn encode_ping(data: &[u8]) -> Vec<u8> {
    encode_frame(OPCODE_PING, data, true)
}

/// Encode a pong frame (response to a ping).
pub fn encode_pong(data: &[u8]) -> Vec<u8> {
    encode_frame(OPCODE_PONG, data, true)
}

/// Parse a close frame's payload into a status code and reason text.
///
/// Returns `None` for an empty payload and for an invalid one (1 byte, a
/// status code peers may not send, or a reason that is not UTF-8).
pub fn parse_close_payload(payload: &[u8]) -> Option<(u16, String)> {
    if payload.len() < 2 {
        return None;
    }
    let code = u16::from_be_bytes([payload[0], payload[1]]);
    if !is_valid_close_code(code) {
        return None;
    }
    let reason = std::str::from_utf8(&payload[2..]).ok()?.to_owned();
    Some((code, reason))
}

// ── Minimal SHA-1 (RFC 3174) ────────────────────────────────────────────────
// Only used for WebSocket accept key derivation. Not for security purposes.

fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    // Pre-processing: add padding
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    // Process each 512-bit (64-byte) block
    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);

        #[allow(clippy::needless_range_loop)]
        for i in 0..80 {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };

            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(w[i]);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut result = [0u8; 20];
    result[0..4].copy_from_slice(&h0.to_be_bytes());
    result[4..8].copy_from_slice(&h1.to_be_bytes());
    result[8..12].copy_from_slice(&h2.to_be_bytes());
    result[12..16].copy_from_slice(&h3.to_be_bytes());
    result[16..20].copy_from_slice(&h4.to_be_bytes());
    result
}

// ── Minimal Base64 encode ────────────────────────────────────────────────────

const B64_CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(data: &[u8]) -> String {
    let mut result = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;

        result.push(B64_CHARS[((triple >> 18) & 0x3F) as usize] as char);
        result.push(B64_CHARS[((triple >> 12) & 0x3F) as usize] as char);

        if chunk.len() > 1 {
            result.push(B64_CHARS[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }

        if chunk.len() > 2 {
            result.push(B64_CHARS[(triple & 0x3F) as usize] as char);
        } else {
            result.push('=');
        }
    }
    result
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// Turn an (unmasked, server-encoded) frame into the masked frame a client
    /// would send, so encoder output can be fed to the server-side decoder.
    fn as_client(frame: &[u8]) -> Vec<u8> {
        let mask = [0x37u8, 0xfa, 0x21, 0x3d];
        let len_field = frame[1] & 0x7F;
        let header_len = match len_field {
            126 => 4,
            127 => 10,
            _ => 2,
        };
        let mut out = frame[..header_len].to_vec();
        out[1] |= 0x80;
        out.extend_from_slice(&mask);
        out.extend(
            frame[header_len..]
                .iter()
                .enumerate()
                .map(|(i, b)| b ^ mask[i & 3]),
        );
        out
    }

    fn rejects(frame: &[u8]) -> bool {
        matches!(
            decode_frame(frame),
            Err(WsError::Protocol(_)) | Err(WsError::InvalidUtf8)
        )
    }

    fn upgrade_req<'a>(method: crate::http::Method, hdrs: &[(&'a str, &'a str)]) -> Request<'a> {
        let mut headers = [("", ""); crate::http::MAX_HEADERS];
        headers[..hdrs.len()].copy_from_slice(hdrs);
        Request {
            method,
            path: "/ws",
            query: None,
            headers,
            header_count: hdrs.len() as u8,
            body: &[],
        }
    }

    #[test]
    fn test_handshake_validation() {
        use crate::http::Method;
        let key = ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==");
        let base = [
            ("Upgrade", "WebSocket"),
            ("Connection", "keep-alive, Upgrade"),
            ("Sec-WebSocket-Version", "13"),
        ];
        let with = |extra: &[(&'static str, &'static str)]| {
            let mut v = base.to_vec();
            v.extend_from_slice(extra);
            v
        };
        assert!(is_upgrade_request(&upgrade_req(Method::Get, &with(&[key]))));
        // Wrong method, bad key, duplicate key, no key.
        assert!(!is_upgrade_request(&upgrade_req(
            Method::Post,
            &with(&[key])
        )));
        assert!(!is_upgrade_request(&upgrade_req(
            Method::Get,
            &with(&[("Sec-WebSocket-Key", "short")])
        )));
        assert!(!is_upgrade_request(&upgrade_req(
            Method::Get,
            &with(&[key, key])
        )));
        assert!(!is_upgrade_request(&upgrade_req(Method::Get, &with(&[]))));
        // Upgrade is a token list.
        let list = [
            ("Upgrade", "h2c, websocket"),
            ("Connection", "Upgrade"),
            ("Sec-WebSocket-Version", "13"),
            key,
        ];
        assert!(is_upgrade_request(&upgrade_req(Method::Get, &list)));
    }

    #[test]
    fn test_rfc6455_violations_rejected() {
        // Unmasked client frame.
        assert!(rejects(&encode_text("hi")));
        // Reserved opcodes.
        assert!(rejects(&as_client(&encode_frame(0x3, b"", true))));
        assert!(rejects(&as_client(&encode_frame(0xB, b"", true))));
        // Control frames: >125 bytes, or fragmented.
        assert!(rejects(&as_client(&encode_frame(
            OPCODE_PING,
            &[0; 126],
            true
        ))));
        assert!(rejects(&as_client(&encode_frame(OPCODE_PING, b"x", false))));
        // Unfragmented text must be UTF-8.
        assert!(rejects(&as_client(&encode_frame(
            OPCODE_TEXT,
            &[0xff, 0xfe],
            true
        ))));
        // A fragment of text may end mid-character; validated on reassembly.
        assert!(decode_frame(&as_client(&encode_frame(OPCODE_TEXT, &[0xe2, 0x82], false))).is_ok());
        // Close payloads: 1 byte, forbidden codes, invalid UTF-8 reason.
        assert!(rejects(&as_client(&encode_frame(
            OPCODE_CLOSE,
            &[0x03],
            true
        ))));
        for code in [0u16, 999, 1004, 1005, 1006, 1015, 5000] {
            let payload = code.to_be_bytes();
            assert!(
                rejects(&as_client(&encode_frame(OPCODE_CLOSE, &payload, true))),
                "{code}"
            );
        }
        let mut bad_reason = 1000u16.to_be_bytes().to_vec();
        bad_reason.push(0xff);
        assert!(rejects(&as_client(&encode_frame(
            OPCODE_CLOSE,
            &bad_reason,
            true
        ))));
        assert_eq!(parse_close_payload(&bad_reason), None);
    }

    #[test]
    fn test_encoder_limits() {
        // Close reason truncated so the control frame stays <= 125 bytes,
        // at a character boundary.
        let long = "é".repeat(100); // 200 bytes
        let frame = encode_close(Some(1000), &long);
        let (decoded, _) = decode_frame(&as_client(&frame)).unwrap();
        assert!(decoded.payload.len() <= 125);
        assert!(parse_close_payload(&decoded.payload).is_some());
        // Opcode is masked to 4 bits: RSV bits never set.
        assert_eq!(encode_frame(0x1F, b"", true)[0], 0x8F);
    }

    #[test]
    fn test_sha1_empty() {
        let hash = sha1(b"");
        let hex: String = hash.iter().map(|b| format!("{:02x}", b)).collect();
        assert_eq!(hex, "da39a3ee5e6b4b0d3255bfef95601890afd80709");
    }

    #[test]
    fn test_sha1_abc() {
        let hash = sha1(b"abc");
        let hex: String = hash.iter().map(|b| format!("{:02x}", b)).collect();
        assert_eq!(hex, "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn test_base64_encode() {
        assert_eq!(base64_encode(b"Hello"), "SGVsbG8=");
        assert_eq!(base64_encode(b"Hi"), "SGk=");
        assert_eq!(base64_encode(b"Hel"), "SGVs");
        assert_eq!(base64_encode(b""), "");
    }

    #[test]
    fn test_sha1_multiblock() {
        // SHA-1 of the WebSocket key+GUID (60 bytes, requires 2 blocks)
        let input = b"dGhlIHNhbXBsZSBub25jZQ==258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
        assert_eq!(input.len(), 60);
        let hash = sha1(input);
        let hex: String = hash.iter().map(|b| format!("{:02x}", b)).collect();
        assert_eq!(hex, "b37a4f2cc0624f1690f64606cf385945b2bec4ea");
    }

    #[test]
    fn test_sha1_nist_vector() {
        // NIST test vector: 56 bytes, requires 2 SHA-1 blocks
        let hash = sha1(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq");
        let hex: String = hash.iter().map(|b| format!("{:02x}", b)).collect();
        assert_eq!(hex, "84983e441c3bd26ebaae4aa1f95129e5e54670f1");
    }

    #[test]
    fn test_accept_key_rfc6455_example() {
        // RFC 6455 §4.2.2 example
        let key = "dGhlIHNhbXBsZSBub25jZQ==";
        let accept = accept_key(key);
        assert_eq!(accept, "s3pPLMBiTxaQ9kYGzzhZRbK+xOo=");
    }

    #[test]
    fn test_is_upgrade_request_valid() {
        let req = Request {
            method: crate::http::Method::Get,
            path: "/ws",
            query: None,
            headers: {
                let mut h = [("", ""); crate::http::MAX_HEADERS];
                h[0] = ("Upgrade", "websocket");
                h[1] = ("Connection", "Upgrade");
                h[2] = ("Sec-WebSocket-Version", "13");
                h[3] = ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==");
                h
            },
            header_count: 4,
            body: &[],
        };
        assert!(is_upgrade_request(&req));
    }

    #[test]
    fn test_is_upgrade_request_missing_key() {
        let req = Request {
            method: crate::http::Method::Get,
            path: "/ws",
            query: None,
            headers: {
                let mut h = [("", ""); crate::http::MAX_HEADERS];
                h[0] = ("Upgrade", "websocket");
                h[1] = ("Connection", "Upgrade");
                h[2] = ("Sec-WebSocket-Version", "13");
                h
            },
            header_count: 3,
            body: &[],
        };
        assert!(!is_upgrade_request(&req));
    }

    #[test]
    fn test_is_upgrade_request_wrong_version() {
        let req = Request {
            method: crate::http::Method::Get,
            path: "/ws",
            query: None,
            headers: {
                let mut h = [("", ""); crate::http::MAX_HEADERS];
                h[0] = ("Upgrade", "websocket");
                h[1] = ("Connection", "Upgrade");
                h[2] = ("Sec-WebSocket-Version", "8");
                h[3] = ("Sec-WebSocket-Key", "abc123");
                h
            },
            header_count: 4,
            body: &[],
        };
        assert!(!is_upgrade_request(&req));
    }

    #[test]
    fn test_encode_decode_text_frame() {
        let encoded = encode_text("Hello, WebSocket!");
        let client = as_client(&encoded);
        let (frame, consumed) = decode_frame(&client).unwrap();
        assert_eq!(consumed, client.len());
        assert!(frame.fin);
        assert_eq!(frame.opcode, OPCODE_TEXT);
        assert_eq!(frame.payload, b"Hello, WebSocket!");
    }

    #[test]
    fn test_encode_decode_binary_frame() {
        let data = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let encoded = encode_binary(&data);
        let (frame, _) = decode_frame(&as_client(&encoded)).unwrap();
        assert!(frame.fin);
        assert_eq!(frame.opcode, OPCODE_BINARY);
        assert_eq!(frame.payload, data);
    }

    #[test]
    fn test_decode_masked_frame() {
        // Build a masked text frame "Hi" with mask key [0x37, 0xfa, 0x21, 0x3d]
        let payload = b"Hi";
        let mask = [0x37u8, 0xfa, 0x21, 0x3d];
        let mut frame = vec![0x81u8, 0x82]; // FIN + TEXT, MASKED + len=2
        frame.extend_from_slice(&mask);
        // Mask the payload
        for (i, &b) in payload.iter().enumerate() {
            frame.push(b ^ mask[i & 3]);
        }

        let (decoded, consumed) = decode_frame(&frame).unwrap();
        assert_eq!(consumed, frame.len());
        assert!(decoded.fin);
        assert_eq!(decoded.opcode, OPCODE_TEXT);
        assert_eq!(decoded.payload, b"Hi");
    }

    #[test]
    fn test_encode_decode_close_frame() {
        let encoded = encode_close(Some(1000), "Normal Closure");
        let (frame, _) = decode_frame(&as_client(&encoded)).unwrap();
        assert_eq!(frame.opcode, OPCODE_CLOSE);
        let (code, reason) = parse_close_payload(&frame.payload).unwrap();
        assert_eq!(code, 1000);
        assert_eq!(reason, "Normal Closure");
    }

    #[test]
    fn test_encode_close_no_code() {
        let encoded = encode_close(None, "");
        let (frame, _) = decode_frame(&as_client(&encoded)).unwrap();
        assert_eq!(frame.opcode, OPCODE_CLOSE);
        assert!(frame.payload.is_empty());
    }

    #[test]
    fn test_encode_decode_ping_pong() {
        let ping = encode_ping(b"ping-data");
        let (frame, _) = decode_frame(&as_client(&ping)).unwrap();
        assert_eq!(frame.opcode, OPCODE_PING);
        assert_eq!(frame.payload, b"ping-data");

        let pong = encode_pong(b"ping-data");
        let (frame, _) = decode_frame(&as_client(&pong)).unwrap();
        assert_eq!(frame.opcode, OPCODE_PONG);
        assert_eq!(frame.payload, b"ping-data");
    }

    #[test]
    fn test_decode_incomplete() {
        assert!(matches!(decode_frame(&[0x81]), Err(WsError::Incomplete)));
        assert!(matches!(decode_frame(&[]), Err(WsError::Incomplete)));
    }

    #[test]
    fn test_decode_reserved_bits() {
        // RSV1 set without extension negotiation
        let frame = [0xC1, 0x00]; // FIN + RSV1 + TEXT, len=0
        assert!(matches!(decode_frame(&frame), Err(WsError::Protocol(_))));
    }

    #[test]
    fn test_encode_medium_payload() {
        // Test 126-byte length encoding path
        let data = vec![0x42u8; 300];
        let encoded = as_client(&encode_frame(OPCODE_BINARY, &data, true));
        let (frame, consumed) = decode_frame(&encoded).unwrap();
        assert_eq!(consumed, encoded.len());
        assert_eq!(frame.payload.len(), 300);
    }

    #[test]
    fn test_upgrade_response() {
        let req = Request {
            method: crate::http::Method::Get,
            path: "/ws",
            query: None,
            headers: {
                let mut h = [("", ""); crate::http::MAX_HEADERS];
                h[0] = ("Upgrade", "websocket");
                h[1] = ("Connection", "Upgrade");
                h[2] = ("Sec-WebSocket-Version", "13");
                h[3] = ("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==");
                h
            },
            header_count: 4,
            body: &[],
        };

        let resp = upgrade_response(&req).unwrap();
        assert_eq!(resp.status, 101);
    }

    #[test]
    fn test_upgrade_response_not_ws() {
        let req = Request {
            method: crate::http::Method::Get,
            path: "/api",
            query: None,
            headers: {
                let mut h = [("", ""); crate::http::MAX_HEADERS];
                h[0] = ("Host", "example.com");
                h
            },
            header_count: 1,
            body: &[],
        };

        assert!(upgrade_response(&req).is_none());
    }
}
