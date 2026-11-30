//! Zero-copy HTTP/1.1 request parser.
//!
//! Parses raw byte slices into [`Request`] structs with
//! no heap allocation.  Returns [`ParseError::Incomplete`] for partial data
//! (the event loop will accumulate more bytes and retry),
//! [`ParseError::TooLarge`] when the request exceeds the configured size limit,
//! or [`ParseError::InvalidFormat`] for anything that is not a well-formed
//! HTTP/1.1 request.
//!
//! The parser is deliberately strict about message framing (RFC 9112), because
//! any disagreement with a front-end proxy about where a request ends is a
//! request-smuggling vector:
//!
//! * the request head is only parsed once the whole header block (up to the
//!   empty line) has arrived; bare CR / bare LF line endings, obsolete line
//!   folding and control characters are rejected;
//! * header names must be RFC 9110 tokens (no whitespace before the colon);
//! * `Content-Length` must be plain decimal digits, and repeated values must
//!   agree;
//! * `Transfer-Encoding` must be exactly `chunked`, and a request carrying
//!   both `Transfer-Encoding` and `Content-Length` is rejected;
//! * a chunked body (sizes, chunk CRLFs, trailer section) is validated in a
//!   read-only pass before the buffer is modified, so an `Incomplete` result
//!   never leaves the buffer altered and a retry sees the original bytes.
//!
//! [`parse_request`] parses from the start of the buffer on every call.  The
//! event loop uses [`parse_request_resumable`] instead, which carries a small
//! [`ParseProgress`] between retries so that a request arriving in many small
//! pieces (a slow client, or one trickling bytes on purpose) costs time linear
//! in its size: the head is only searched for its end in the new bytes, a
//! `Content-Length` body is not looked at until it is complete, and a chunked
//! body is validated chunk by chunk.  It also reports the request's HTTP
//! [`Version`] and, through [`ParseProgress`], whether the client is waiting
//! for a `100 Continue`.
//!
//! This is an internal module; application code does not call the parser directly.
// src/parser.rs
use crate::http::{MAX_HEADERS, Method, Request};
use memchr::memchr;

/// Hard limit on total request size (headers + body).  Requests exceeding this
/// are rejected with `ParseError::TooLarge` to prevent OOM from huge bodies.
/// This is the *default* used when no per-server override is configured.
pub const MAX_REQUEST_SIZE: usize = 4_194_304; // 4 MiB

#[derive(Debug)]
pub enum ParseError {
    Incomplete,
    InvalidFormat,
    TooLarge,
}

/// Upper bound on the request head (request line + header fields, including
/// any leading empty lines).  Field offsets are stored as `u16`.
pub const MAX_HEAD_SIZE: usize = u16::MAX as usize;

/// Chunk sizes longer than this many hex digits are rejected (16 digits
/// already covers the full `u64` range).
const MAX_CHUNK_SIZE_DIGITS: usize = 16;

/// Longest chunk-size line (size + extensions) we will wait for.
const MAX_CHUNK_LINE: usize = 4096;

/// RFC 9110 `tchar` lookup table.
const TCHAR: [bool; 256] = {
    let mut t = [false; 256];
    let mut i = 0;
    while i < 256 {
        let b = i as u8;
        t[i] = b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'!' | b'#'
                    | b'$'
                    | b'%'
                    | b'&'
                    | b'\''
                    | b'*'
                    | b'+'
                    | b'-'
                    | b'.'
                    | b'^'
                    | b'_'
                    | b'`'
                    | b'|'
                    | b'~'
            );
        i += 1;
    }
    t
};

#[inline(always)]
fn is_token(s: &[u8]) -> bool {
    !s.is_empty() && s.iter().all(|&b| TCHAR[b as usize])
}

#[inline(always)]
fn is_ows(b: u8) -> bool {
    b == b' ' || b == b'\t'
}

#[inline(always)]
fn trim_ows(mut s: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = s {
        if !is_ows(*first) {
            break;
        }
        s = rest;
    }
    while let [rest @ .., last] = s {
        if !is_ows(*last) {
            break;
        }
        s = rest;
    }
    s
}

/// Validate the bytes of a complete request head (request line, fields and
/// their CRLFs, including the final empty line).
///
/// Line splitting already guarantees that every CR is immediately followed by
/// LF, so the head is clean exactly when it contains no DEL and its only bytes
/// below 0x20 are those `lines` CRLF pairs.  That is checked with two
/// vectorisable counts; only if it fails (a tab in a field value, or a real
/// error) do we fall back to the precise per-byte check.
#[inline(always)]
fn head_bytes_valid(head: &[u8], lines: usize) -> bool {
    let mut low = 0usize;
    let mut del = 0u8;
    for chunk in head.chunks(255) {
        // u8 accumulators (one per <=255-byte chunk) keep the lanes narrow.
        low += chunk.iter().fold(0u8, |n, &b| n + (b < 0x20) as u8) as usize;
        del |= chunk.iter().fold(0u8, |d, &b| d | (b == 0x7f) as u8);
    }
    if del == 0 && low == 2 * lines {
        return true;
    }
    precise_head_check(head)
}

/// Slow path: HTAB is the only control character allowed (inside field
/// values); LF only as part of CRLF; no DEL.
#[cold]
fn precise_head_check(head: &[u8]) -> bool {
    let mut prev = 0u8;
    for &b in head {
        let ok = match b {
            b'\t' | b'\r' => true,
            b'\n' => prev == b'\r',
            0x7f => false,
            _ => b >= 0x20,
        };
        if !ok {
            return false;
        }
        prev = b;
    }
    true
}

/// Locate the CRLF that ends the line starting at `pos`.
/// Returns `(content_end, next_line_start)`.
#[inline(always)]
fn head_line(buf: &[u8], pos: usize, max_size: usize) -> Result<(usize, usize), ParseError> {
    match memchr(b'\r', &buf[pos..]) {
        Some(rel) => {
            let cr = pos + rel;
            if cr + 2 > MAX_HEAD_SIZE {
                return Err(ParseError::TooLarge);
            }
            match buf.get(cr + 1) {
                Some(b'\n') => Ok((cr, cr + 2)),
                Some(_) => Err(ParseError::InvalidFormat), // bare CR
                None => Err(ParseError::Incomplete),
            }
        }
        None if buf.len() >= max_size.min(MAX_HEAD_SIZE) => Err(ParseError::TooLarge),
        None => Err(ParseError::Incomplete),
    }
}

/// Strict `Content-Length` value: 1–19 ASCII digits, nothing else.
#[inline]
fn parse_content_length(v: &[u8]) -> Result<usize, ParseError> {
    if v.is_empty() || v.len() > 19 {
        return Err(ParseError::InvalidFormat);
    }
    let mut n: u64 = 0;
    for &d in v {
        if !d.is_ascii_digit() {
            return Err(ParseError::InvalidFormat);
        }
        n = n * 10 + u64::from(d - b'0'); // 19 digits always fit in u64
    }
    usize::try_from(n).map_err(|_| ParseError::TooLarge)
}

#[inline(always)]
fn hex_val(b: u8) -> u64 {
    match b {
        b'0'..=b'9' => u64::from(b - b'0'),
        b'a'..=b'f' => u64::from(b - b'a' + 10),
        _ => u64::from(b - b'A' + 10),
    }
}

/// Find the next CRLF-terminated line starting at `pos`.
/// Returns `(line_without_crlf_end, next_pos)`.
#[inline]
fn chunk_line(buf: &[u8], pos: usize) -> Result<(usize, usize), ParseError> {
    match memchr(b'\n', &buf[pos..]) {
        Some(rel) => {
            let nl = pos + rel;
            if nl == pos || buf[nl - 1] != b'\r' {
                return Err(ParseError::InvalidFormat); // bare LF
            }
            let end = nl - 1;
            if memchr(b'\r', &buf[pos..end]).is_some() {
                return Err(ParseError::InvalidFormat); // bare CR
            }
            Ok((end, nl + 1))
        }
        None if buf.len() - pos > MAX_CHUNK_LINE => Err(ParseError::InvalidFormat),
        None => Err(ParseError::Incomplete),
    }
}

/// Parse a `chunk-size [ BWS ";" chunk-ext ] CRLF` line at `pos`.
/// Returns `(chunk_len, data_start)`.
#[inline]
fn read_chunk_size(buf: &[u8], pos: usize) -> Result<(usize, usize), ParseError> {
    let (end, data_start) = chunk_line(buf, pos)?;
    let line = &buf[pos..end];
    let digits = line
        .iter()
        .position(|b| !b.is_ascii_hexdigit())
        .unwrap_or(line.len());
    if digits == 0 || digits > MAX_CHUNK_SIZE_DIGITS {
        return Err(ParseError::InvalidFormat);
    }
    // Anything after the size must be optional whitespace then a `;` extension.
    let rest = trim_ows(&line[digits..]);
    if !rest.is_empty() && rest[0] != b';' {
        return Err(ParseError::InvalidFormat);
    }
    let n = line[..digits]
        .iter()
        .fold(0u64, |acc, &b| (acc << 4) | hex_val(b));
    let len = usize::try_from(n).map_err(|_| ParseError::TooLarge)?;
    Ok((len, data_start))
}

/// Read-only validation of a complete chunked body, including the trailer
/// section.  Returns `(decoded_len, encoded_len)`.  `limit` bounds both the
/// decoded and the encoded size.
fn scan_chunked(buf: &[u8], limit: usize) -> Result<(usize, usize), ParseError> {
    let mut pos = 0usize;
    let mut total = 0usize;
    loop {
        if pos > limit {
            return Err(ParseError::TooLarge);
        }
        let (len, data_start) = read_chunk_size(buf, pos)?;
        if len == 0 {
            // Trailer section: zero or more fields, then an empty line.
            let mut p = data_start;
            loop {
                if p > limit {
                    return Err(ParseError::TooLarge);
                }
                let (end, next) = chunk_line(buf, p)?;
                let line = &buf[p..end];
                p = next;
                if line.is_empty() {
                    return Ok((total, p));
                }
                let colon = memchr(b':', line).ok_or(ParseError::InvalidFormat)?;
                if !is_token(&line[..colon]) {
                    return Err(ParseError::InvalidFormat);
                }
            }
        }
        total = total.checked_add(len).ok_or(ParseError::TooLarge)?;
        if total > limit {
            return Err(ParseError::TooLarge);
        }
        let data_end = data_start.checked_add(len).ok_or(ParseError::TooLarge)?;
        let next = data_end.checked_add(2).ok_or(ParseError::TooLarge)?;
        if next > buf.len() {
            return Err(ParseError::Incomplete);
        }
        if &buf[data_end..next] != b"\r\n" {
            return Err(ParseError::InvalidFormat);
        }
        pos = next;
    }
}

/// HTTP version of a request.  Only HTTP/1.0 and HTTP/1.1 are accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Version {
    /// `HTTP/1.0`: the connection closes after the response unless the
    /// request asks for `Connection: keep-alive`; no chunked transfer coding
    /// and no `100 Continue` may be sent to it.
    Http10,
    /// `HTTP/1.1`.
    Http11,
}

/// How the body of a request is delimited (RFC 9112 §6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyFraming {
    /// `Content-Length` bytes (0 when the request has no framing header).
    Length(usize),
    /// `Transfer-Encoding: chunked`.
    Chunked,
}

/// A validated request head, without its body (see [`parse_head`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeadInfo {
    /// Offset of the first body byte (just past the empty line ending the head).
    pub header_end: usize,
    pub version: Version,
    pub framing: BodyFraming,
    /// An HTTP/1.1 request carrying `Expect: 100-continue`.
    pub expect_continue: bool,
}

/// Header field positions: (name_start, name_end, value_start, value_end)
/// as buffer offsets.  The head is capped at `MAX_HEAD_SIZE`, so u16 offsets
/// suffice.  Kept by the caller (not returned by value) so the 256-byte
/// array is written in place on the hot path.
type Spans = [(u16, u16, u16, u16); MAX_HEADERS];

const NO_SPANS: Spans = [(0, 0, 0, 0); MAX_HEADERS];

/// Pass-1 result for a request head: offsets only, so it does not borrow
/// the buffer (field positions go to a separate [`Spans`]).
struct Head {
    start: usize,
    method_end: usize,
    target_start: usize,
    target_end: usize,
    header_count: usize,
    header_end: usize,
    content_length: Option<usize>,
    chunked: bool,
    version: Version,
}

/// A complete, validated request (a chunked body already decoded in place).
struct Parsed {
    head: Head,
    body_len: usize,
    consumed: usize,
}

/// RFC 9112 §2.2: empty lines received before the request-line are ignored.
#[inline(always)]
fn skip_empty_lines(buf: &[u8], mut start: usize) -> usize {
    while start + 1 < buf.len() && buf[start] == b'\r' && buf[start + 1] == b'\n' {
        start += 2;
    }
    start
}

/// Validate a request head and record its field positions (read-only).
/// `Incomplete` until the whole head, up to the empty line, is buffered.
#[inline(always)]
fn parse_head_raw(buf: &[u8], max_size: usize, spans: &mut Spans) -> Result<Head, ParseError> {
    let start = skip_empty_lines(buf, 0);

    // ── Request line: method SP request-target SP HTTP-version CRLF ─────────
    let (rl_end, mut pos) = head_line(buf, start, max_size)?;
    let rl = &buf[start..rl_end];
    let sp1 = memchr(b' ', rl).ok_or(ParseError::InvalidFormat)?;
    let method_bytes = &rl[..sp1];
    if !is_token(method_bytes) {
        return Err(ParseError::InvalidFormat);
    }
    let rest = &rl[sp1 + 1..];
    let sp2 = memchr(b' ', rest).ok_or(ParseError::InvalidFormat)?;
    let target = &rest[..sp2];
    let version = match &rest[sp2 + 1..] {
        b"HTTP/1.1" => Version::Http11,
        b"HTTP/1.0" => Version::Http10,
        _ => return Err(ParseError::InvalidFormat),
    };
    if target.is_empty() || target.iter().any(|&b| b <= b' ' || b == 0x7f) {
        return Err(ParseError::InvalidFormat);
    }
    let target_start = start + sp1 + 1;
    let target_end = target_start + sp2;

    // ── Header fields ───────────────────────────────────────────────────────
    let mut header_count = 0usize;
    let mut content_length: Option<usize> = None;
    let mut has_te = false;
    let mut chunked = false;

    let header_end = loop {
        let (line_end, next) = head_line(buf, pos, max_size)?;
        let line = &buf[pos..line_end];
        if line.is_empty() {
            break next; // empty line: end of the head
        }
        // Obsolete line folding is not accepted (RFC 9112 §5.2).
        if is_ows(line[0]) {
            return Err(ParseError::InvalidFormat);
        }
        let colon = memchr(b':', line).ok_or(ParseError::InvalidFormat)?;
        let name = &line[..colon];
        // Whitespace between field name and colon must be rejected (§5.1):
        // a proxy that strips it would see `Content-Length` /
        // `Transfer-Encoding` where we see an unknown field.  (Control
        // characters anywhere in the head are rejected after the loop.)
        if name.is_empty() || is_ows(name[name.len() - 1]) {
            return Err(ParseError::InvalidFormat);
        }
        let raw_value = &line[colon + 1..];
        let value = trim_ows(raw_value);
        if header_count == MAX_HEADERS {
            return Err(ParseError::TooLarge);
        }

        if name.eq_ignore_ascii_case(b"content-length") {
            let n = parse_content_length(value)?;
            match content_length {
                Some(prev) if prev != n => return Err(ParseError::InvalidFormat),
                _ => content_length = Some(n),
            }
        } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
            has_te = true;
            for coding in value.split(|&b| b == b',') {
                let coding = trim_ows(coding);
                if coding.is_empty() {
                    continue;
                }
                // Only a single `chunked` coding is supported; anything else
                // (or `chunked` not being last) cannot be framed safely.
                if chunked || !coding.eq_ignore_ascii_case(b"chunked") {
                    return Err(ParseError::InvalidFormat);
                }
                chunked = true;
            }
        }

        let value_start = colon + 1 + (raw_value.len() - trim_ows_start(raw_value).len());
        spans[header_count] = (
            pos as u16,
            (pos + colon) as u16,
            (pos + value_start) as u16,
            (pos + value_start + value.len()) as u16,
        );
        header_count += 1;
        pos = next;
    };
    if header_end > max_size {
        return Err(ParseError::TooLarge);
    }
    // Request line + fields + final empty line.
    if !head_bytes_valid(&buf[start..header_end], header_count + 2) {
        return Err(ParseError::InvalidFormat);
    }
    if has_te && (!chunked || content_length.is_some()) {
        // RFC 9112 §6.1/§6.3: unknown codings and TE+CL are framing ambiguities.
        return Err(ParseError::InvalidFormat);
    }
    // The views handed out are `&str`: validate the head as UTF-8 once
    // (obs-text bytes >= 0x80 pass the syntax checks above).
    if std::str::from_utf8(&buf[start..header_end]).is_err() {
        return Err(ParseError::InvalidFormat);
    }

    Ok(Head {
        start,
        method_end: start + sp1,
        target_start,
        target_end,
        header_count,
        header_end,
        content_length,
        chunked,
        version,
    })
}

/// Pass 1 over a whole request: validate the head, then locate the body —
/// decoding a chunked body in place once all of it has been validated.
#[inline(always)]
fn parse_raw(buf_mut: &mut [u8], max_size: usize, spans: &mut Spans) -> Result<Parsed, ParseError> {
    let head = parse_head_raw(buf_mut, max_size, spans)?;
    let header_end = head.header_end;

    let body_limit = max_size - header_end;
    let (body_len, consumed) = if head.chunked {
        // Validate the whole body without touching the buffer...
        let (decoded_len, encoded_len) = scan_chunked(&buf_mut[header_end..], body_limit)?;

        // ...then compact chunk data to the front of the body region.  The
        // write cursor always trails the read cursor by at least the framing
        // already skipped, so no unread size line is overwritten.
        let body_region = &mut buf_mut[header_end..];
        let mut read = 0usize;
        let mut write = 0usize;
        loop {
            let (len, data_start) = read_chunk_size(body_region, read)?;
            if len == 0 {
                break;
            }
            body_region.copy_within(data_start..data_start + len, write);
            write += len;
            read = data_start + len + 2;
        }
        debug_assert_eq!(write, decoded_len);
        (decoded_len, header_end + encoded_len)
    } else {
        let len = head.content_length.unwrap_or(0);
        if len > body_limit {
            return Err(ParseError::TooLarge);
        }
        if buf_mut.len() - header_end < len {
            return Err(ParseError::Incomplete);
        }
        (len, header_end + len)
    };
    Ok(Parsed {
        head,
        body_len,
        consumed,
    })
}

/// Pass 2: build the zero-copy views of a parsed request.
#[inline(always)]
fn finish<'a>(buf: &'a [u8], parsed: &Parsed, spans: &Spans) -> Request<'a> {
    let h = &parsed.head;
    let start = h.start;
    // SAFETY: `parse_head_raw` validated `buf[start..header_end]` as UTF-8,
    // and pass 1 only writes at or after `header_end` (chunked decoding).
    let head = unsafe { std::str::from_utf8_unchecked(&buf[start..h.header_end]) };
    // Every span boundary sits on an ASCII byte (SP, ':', OWS or CR), so
    // slicing the validated `str` at those offsets cannot fail.
    let field = |s: usize, e: usize| &head[s - start..e - start];

    let full_path = field(h.target_start, h.target_end);
    let (path, query) = match full_path.find('?') {
        Some(idx) => (&full_path[..idx], Some(&full_path[idx + 1..])),
        None => (full_path, None),
    };
    let mut headers = [("", ""); MAX_HEADERS];
    for (slot, &(ns, ne, vs, ve)) in headers.iter_mut().zip(&spans[..h.header_count]) {
        *slot = (
            field(ns as usize, ne as usize),
            field(vs as usize, ve as usize),
        );
    }

    Request {
        method: Method::from_bytes(&buf[start..h.method_end]),
        path,
        query,
        headers,
        header_count: h.header_count as u8,
        body: &buf[h.header_end..h.header_end + parsed.body_len],
    }
}

/// Parses an HTTP request out of the given buffer.
/// Returns the parsed Request and the total number of bytes consumed (length of headers + body).
///
/// `max_size` caps the total allowed request size (headers + body).  Pass
/// [`MAX_REQUEST_SIZE`] for the 4 MiB default or a custom value configured via
/// [`Server::with_max_request_size`].
///
/// On `Ok`, a chunked body has been decoded in place inside `buf_mut`; the
/// caller must consume the returned byte count and never re-parse those bytes.
/// [`ParseError::Incomplete`] never modifies the buffer, so the caller can
/// append more data and retry.  Other errors are fatal for the connection.
///
/// Every call parses from the start of `buf_mut`: a caller that retries as
/// data trickles in should use [`parse_request_resumable`], which keeps the
/// total work linear in the request size.
///
/// [`Server::with_max_request_size`]: crate::server::Server::with_max_request_size
#[inline]
pub fn parse_request(
    buf_mut: &mut [u8],
    max_size: usize,
) -> Result<(Request<'_>, usize), ParseError> {
    let mut spans = NO_SPANS;
    let parsed = parse_raw(buf_mut, max_size, &mut spans)?;
    let buf: &[u8] = buf_mut;
    Ok((finish(buf, &parsed, &spans), parsed.consumed))
}

/// [`parse_request`], also returning the request's HTTP version.
#[inline]
pub fn parse_request_versioned(
    buf_mut: &mut [u8],
    max_size: usize,
) -> Result<(Request<'_>, usize, Version), ParseError> {
    let mut spans = NO_SPANS;
    let parsed = parse_raw(buf_mut, max_size, &mut spans)?;
    let buf: &[u8] = buf_mut;
    Ok((
        finish(buf, &parsed, &spans),
        parsed.consumed,
        parsed.head.version,
    ))
}

/// Validate a request head without looking at the body (read-only).
///
/// Returns [`ParseError::Incomplete`] until the whole head is buffered, and
/// [`ParseError::TooLarge`] when the head — or a declared `Content-Length`
/// body — cannot fit within `max_size`.
pub fn parse_head(buf: &[u8], max_size: usize) -> Result<HeadInfo, ParseError> {
    let mut spans = NO_SPANS;
    let h = parse_head_raw(buf, max_size, &mut spans)?;
    let framing = if h.chunked {
        BodyFraming::Chunked
    } else {
        let len = h.content_length.unwrap_or(0);
        if len > max_size - h.header_end {
            return Err(ParseError::TooLarge);
        }
        BodyFraming::Length(len)
    };
    // RFC 9110 §10.1.1: `100 Continue` is only for HTTP/1.1 clients.
    let expect_continue = h.version == Version::Http11
        && spans[..h.header_count].iter().any(|&(ns, ne, vs, ve)| {
            buf[ns as usize..ne as usize].eq_ignore_ascii_case(b"expect")
                && buf[vs as usize..ve as usize]
                    .split(|&b| b == b',')
                    .any(|t| trim_ows(t).eq_ignore_ascii_case(b"100-continue"))
        });
    Ok(HeadInfo {
        header_end: h.header_end,
        version: h.version,
        framing,
        expect_continue,
    })
}

// ── Resumable parsing ───────────────────────────────────────────────────────

const P_FRESH: u8 = 0;
/// Head incomplete: `a` = start of the request line (leading empty lines
/// skipped), `b` = how far the search for the end of the head has got.
const P_HEAD: u8 = 1;
/// `Content-Length` body incomplete: `a` = total request size.
const P_LENGTH: u8 = 2;
/// Chunked body, at a chunk-size line: `a` = line start, `b` = how far the
/// search for its LF has got.
const P_CHUNK_SIZE: u8 = 3;
/// Chunked body, inside chunk data: `a` = position of the CRLF ending it.
const P_CHUNK_DATA: u8 = 4;
/// Chunked body, in the trailer section: `a` = line start, `b` = LF search.
const P_CHUNK_TRAILER: u8 = 5;

/// A full parse has run since the first line of the head was complete, so
/// syntax errors in it have been reported.
const F_LINE_CHECKED: u8 = 1;
/// The request is HTTP/1.1 with `Expect: 100-continue`.
const F_EXPECT: u8 = 2;
/// `100 Continue` has been sent for this request.
const F_CONTINUE_SENT: u8 = 4;
/// Reserved for the caller (see [`ParseProgress::mark`]).
const F_MARK: u8 = 8;

/// What [`parse_request_resumable`] has learned about a partially received
/// request, so that a retry with more data only looks at the new bytes.
///
/// Positions are offsets from the start of the request, which must stay at
/// the start of the buffer passed in (bytes are only ever appended) until
/// the request is complete.  Reset it whenever the buffer is discarded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[repr(C)]
pub struct ParseProgress {
    state: u8,
    flags: u8,
    a: u32,
    b: u32,
}

impl ParseProgress {
    /// No request in progress.
    pub const fn new() -> Self {
        Self {
            state: P_FRESH,
            flags: 0,
            a: 0,
            b: 0,
        }
    }

    /// Forget the request in progress (and the caller's mark).
    #[inline(always)]
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// `true` when the head of the request in progress has been received
    /// and validated, i.e. only (part of) the body is missing.
    #[inline(always)]
    pub fn head_complete(&self) -> bool {
        self.state >= P_LENGTH
    }

    /// `true` when the request in progress is waiting for its body and wants
    /// an interim `100 Continue` that has not been sent yet.
    #[inline(always)]
    pub fn wants_continue(&self) -> bool {
        self.head_complete() && self.flags & (F_EXPECT | F_CONTINUE_SENT) == F_EXPECT
    }

    /// Record that `100 Continue` has been sent for the request in progress.
    #[inline(always)]
    pub fn set_continue_sent(&mut self) {
        self.flags |= F_CONTINUE_SENT;
    }

    /// A flag for the caller's own use, cleared with the progress whenever a
    /// request completes or fails (the worker marks "head deadline armed").
    #[inline(always)]
    pub fn is_marked(&self) -> bool {
        self.flags & F_MARK != 0
    }

    /// Set the caller's flag (see [`is_marked`](Self::is_marked)).
    #[inline(always)]
    pub fn mark(&mut self) {
        self.flags |= F_MARK;
    }

    /// Cheap check of the new bytes: `Ok(true)` when a full parse may now
    /// succeed (or report an error), `Ok(false)` when the request certainly
    /// is still incomplete.  (Out of line: only partial requests get here.)
    #[inline(never)]
    fn resume(&mut self, buf: &[u8], max_size: usize) -> Result<bool, ParseError> {
        match self.state {
            P_FRESH => Ok(true),
            P_HEAD => {
                let start = skip_empty_lines(buf, self.a as usize);
                let scanned = (self.b as usize).max(start).min(buf.len());
                // The terminator may straddle the previous end of the data.
                let from = scanned.saturating_sub(3).max(start);
                if memchr::memmem::find(&buf[from..], b"\r\n\r\n").is_some() {
                    return Ok(true);
                }
                self.a = pos32(start);
                self.b = pos32(buf.len());
                if buf.len() >= max_size.min(MAX_HEAD_SIZE) {
                    // Too long to ever complete: let the full parse say so.
                    return Ok(true);
                }
                if self.flags & F_LINE_CHECKED == 0 && memchr(b'\n', &buf[scanned..]).is_some() {
                    // The request line is complete: parse once more so a
                    // malformed one is rejected now, not when the head ends.
                    self.flags |= F_LINE_CHECKED;
                    return Ok(true);
                }
                Ok(false)
            }
            P_LENGTH => Ok(buf.len() >= self.a as usize),
            _ => self.scan_chunks(buf, max_size),
        }
    }

    /// The full parse returned `Incomplete`: record where the request stands.
    #[cold]
    fn record(&mut self, buf: &[u8], max_size: usize) -> Result<(), ParseError> {
        let (start, from) = match self.state {
            P_FRESH => (skip_empty_lines(buf, 0), 0),
            P_HEAD => {
                let start = skip_empty_lines(buf, self.a as usize);
                (start, (self.b as usize).saturating_sub(3))
            }
            // A body state only asks for a full parse once the body is
            // complete, so this is not reached; keep the state.
            _ => return Ok(()),
        };
        let from = from.max(start).min(buf.len());
        if memchr::memmem::find(&buf[from..], b"\r\n\r\n").is_none() {
            if self.state == P_FRESH && memchr(b'\n', &buf[start..]).is_some() {
                // The parse just done has seen a complete request line.
                self.flags |= F_LINE_CHECKED;
            }
            self.state = P_HEAD;
            self.a = pos32(start);
            self.b = pos32(buf.len());
            return Ok(());
        }

        // The head is complete (and valid), so the body is what is missing.
        let head = parse_head(buf, max_size)?;
        self.flags &= F_MARK;
        if head.expect_continue {
            self.flags |= F_EXPECT;
        }
        match head.framing {
            BodyFraming::Length(len) => {
                self.state = P_LENGTH;
                self.a = pos32(head.header_end + len);
            }
            BodyFraming::Chunked => {
                self.state = P_CHUNK_SIZE;
                self.a = pos32(head.header_end);
                self.b = self.a;
                let complete = self.scan_chunks(buf, max_size)?;
                debug_assert!(!complete, "scan_chunks disagrees with scan_chunked");
            }
        }
        Ok(())
    }

    /// Validate newly arrived chunked-body bytes, resuming where the last
    /// call stopped.  Applies the same checks, in the same order, as
    /// `scan_chunked` (whose `limit` is relative to the body; here positions
    /// are relative to the request, so the limit is `max_size` itself).
    /// `Ok(true)` once the last chunk and the trailer section are complete.
    fn scan_chunks(&mut self, buf: &[u8], max_size: usize) -> Result<bool, ParseError> {
        loop {
            let pos = self.a as usize;
            match self.state {
                P_CHUNK_DATA => {
                    let Some(crlf) = buf.get(pos..pos + 2) else {
                        return Ok(false);
                    };
                    if crlf != b"\r\n" {
                        return Err(ParseError::InvalidFormat);
                    }
                    self.state = P_CHUNK_SIZE;
                    self.a = pos32(pos + 2);
                    self.b = self.a;
                }
                P_CHUNK_SIZE | P_CHUNK_TRAILER => {
                    if pos > max_size {
                        return Err(ParseError::TooLarge);
                    }
                    let from = (self.b as usize).max(pos).min(buf.len());
                    if memchr(b'\n', &buf[from..]).is_none() {
                        if buf.len() - pos > MAX_CHUNK_LINE {
                            return Err(ParseError::InvalidFormat);
                        }
                        self.b = pos32(buf.len());
                        return Ok(false);
                    }
                    if self.state == P_CHUNK_SIZE {
                        let (len, data_start) = read_chunk_size(buf, pos)?;
                        if len == 0 {
                            self.state = P_CHUNK_TRAILER;
                            self.a = pos32(data_start);
                            self.b = self.a;
                            continue;
                        }
                        let data_end = data_start.checked_add(len).ok_or(ParseError::TooLarge)?;
                        // The next line would start past the limit (and the
                        // decoded total can only be smaller): `scan_chunked`
                        // rejects this request once its data has arrived.
                        if data_end.checked_add(2).is_none_or(|next| next > max_size) {
                            return Err(ParseError::TooLarge);
                        }
                        self.state = P_CHUNK_DATA;
                        self.a = pos32(data_end);
                    } else {
                        let (end, next) = chunk_line(buf, pos)?;
                        if end == pos {
                            return Ok(true); // empty line: end of the trailer section
                        }
                        let line = &buf[pos..end];
                        let colon = memchr(b':', line).ok_or(ParseError::InvalidFormat)?;
                        if !is_token(&line[..colon]) {
                            return Err(ParseError::InvalidFormat);
                        }
                        self.a = pos32(next);
                        self.b = self.a;
                    }
                }
                _ => return Ok(true),
            }
        }
    }
}

/// Positions are stored as `u32` (connection buffers are smaller than
/// 4 GiB); a larger value saturates, which only ever means "not yet".
#[inline(always)]
fn pos32(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[cfg(test)]
thread_local! {
    /// Full parses run by `parse_request_resumable` (tests only).
    static FULL_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Like [`parse_request_versioned`], for a caller that retries every time
/// more data arrives: `progress` remembers what earlier attempts learned, so
/// a slowly arriving request costs time linear in its size instead of being
/// re-parsed from the start on every retry.
///
/// * While the head is incomplete, only the new bytes are searched for its
///   end (plus one full parse once the request line is complete, so a
///   malformed request line is still rejected early).
/// * With a `Content-Length` body, nothing is parsed until all of it is
///   buffered.
/// * A chunked body is validated incrementally, chunk by chunk.
///
/// The request is fully parsed — exactly like [`parse_request`] — only once
/// it can be complete, so results and errors are those of [`parse_request`],
/// except that some errors inside an incomplete head are only reported once
/// the head is complete (or exceeds the head size limit).
///
/// `progress` must start out reset ([`ParseProgress::new`]) for each new
/// request and must be reset if the buffered data is discarded; it is reset
/// automatically on `Ok` and on errors other than `Incomplete`.
#[inline]
pub fn parse_request_resumable<'a>(
    buf: &'a mut [u8],
    max_size: usize,
    progress: &mut ParseProgress,
) -> Result<(Request<'a>, usize, Version), ParseError> {
    if progress.state != P_FRESH {
        match progress.resume(buf, max_size) {
            Ok(true) => {}
            Ok(false) => return Err(ParseError::Incomplete),
            Err(e) => {
                progress.reset();
                return Err(e);
            }
        }
    }
    #[cfg(test)]
    FULL_PARSES.with(|n| n.set(n.get() + 1));
    let mut spans = NO_SPANS;
    match parse_raw(buf, max_size, &mut spans) {
        Ok(parsed) => {
            progress.reset();
            let buf: &'a [u8] = buf;
            Ok((
                finish(buf, &parsed, &spans),
                parsed.consumed,
                parsed.head.version,
            ))
        }
        Err(ParseError::Incomplete) => match progress.record(buf, max_size) {
            Ok(()) => Err(ParseError::Incomplete),
            Err(e) => {
                progress.reset();
                Err(e)
            }
        },
        Err(e) => {
            progress.reset();
            Err(e)
        }
    }
}

#[inline(always)]
fn trim_ows_start(mut s: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = s {
        if !is_ows(*first) {
            break;
        }
        s = rest;
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::Method;

    fn parse(bytes: &[u8]) -> Result<(Vec<u8>, usize), ParseError> {
        let mut buf = bytes.to_vec();
        parse_request(&mut buf, MAX_REQUEST_SIZE).map(|(r, n)| (r.body.to_vec(), n))
    }

    fn is_invalid(bytes: &[u8]) -> bool {
        matches!(parse(bytes), Err(ParseError::InvalidFormat))
    }

    #[test]
    fn test_parse_basic_request() {
        let mut req = b"GET /some/path?foo=bar HTTP/1.1\r\nHost: localhost\r\nContent-Length: 11\r\n\r\nBodyContent".to_vec();
        let (request, consumed) = parse_request(&mut req, MAX_REQUEST_SIZE).unwrap();

        assert_eq!(request.method, Method::Get);
        assert_eq!(request.path, "/some/path");
        assert_eq!(request.query, Some("foo=bar"));
        assert_eq!(request.header_count, 2);
        assert_eq!(request.body, b"BodyContent");
        assert_eq!(consumed, req.len());
    }

    #[test]
    fn test_parse_incomplete_request() {
        let mut req = b"GET /some/path?foo=bar HTT".to_vec();
        assert!(matches!(
            parse_request(&mut req, MAX_REQUEST_SIZE),
            Err(ParseError::Incomplete)
        ));
    }

    #[test]
    fn test_parse_chunked_request() {
        let mut req = b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n5\r\npedia\r\nE\r\n in\r\n\r\nchunks.\r\n0\r\n\r\n".to_vec();
        let len = req.len();
        let (request, consumed) = parse_request(&mut req, MAX_REQUEST_SIZE).unwrap();
        assert_eq!(request.body, b"Wikipedia in\r\n\r\nchunks.");
        assert_eq!(consumed, len);
    }

    #[test]
    fn test_parse_too_large_content_length() {
        // Content-Length within the limit but body not yet received → wait.
        let mut req = b"POST / HTTP/1.1\r\nContent-Length: 2000000\r\n\r\n".to_vec();
        assert!(matches!(
            parse_request(&mut req, MAX_REQUEST_SIZE),
            Err(ParseError::Incomplete)
        ));
    }

    #[test]
    fn test_parse_too_large_content_length_with_complete_body() {
        let body = vec![b'a'; MAX_REQUEST_SIZE + 1];
        let mut req =
            format!("POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        req.extend_from_slice(&body);

        assert!(matches!(
            parse_request(&mut req, MAX_REQUEST_SIZE),
            Err(ParseError::TooLarge)
        ));
    }

    #[test]
    fn test_oversized_content_length_rejected_before_body_arrives() {
        let req = format!(
            "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_REQUEST_SIZE + 1
        );
        assert!(matches!(parse(req.as_bytes()), Err(ParseError::TooLarge)));
    }

    #[test]
    fn test_parse_within_size_limit() {
        let mut req = b"POST / HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello".to_vec();
        let (request, _consumed) = parse_request(&mut req, MAX_REQUEST_SIZE).unwrap();
        assert_eq!(request.body, b"hello");
    }

    // ── Header block completeness ───────────────────────────────────────────

    #[test]
    fn test_head_ending_on_crlf_is_incomplete() {
        // A read that ends right after a header line must not dispatch the request.
        assert!(matches!(
            parse(b"GET / HTTP/1.1\r\n"),
            Err(ParseError::Incomplete)
        ));
        assert!(matches!(
            parse(b"POST /x HTTP/1.1\r\nHost: a\r\n"),
            Err(ParseError::Incomplete)
        ));
    }

    #[test]
    fn test_partial_header_name_is_incomplete() {
        assert!(matches!(
            parse(b"GET / HTTP/1.1\r\nHos"),
            Err(ParseError::Incomplete)
        ));
    }

    #[test]
    fn test_no_headers() {
        let (body, n) = parse(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        assert!(body.is_empty());
        assert_eq!(n, 18);
    }

    #[test]
    fn test_leading_empty_lines_skipped() {
        let (_, n) = parse(b"\r\n\r\nGET / HTTP/1.1\r\nHost: a\r\n\r\n").unwrap();
        assert_eq!(n, 31);
    }

    #[test]
    fn test_pipelined_requests_consumed_separately() {
        let mut buf =
            b"GET /a HTTP/1.1\r\nHost: x\r\n\r\nGET /b HTTP/1.1\r\nHost: x\r\n\r\n".to_vec();
        let (r, n) = parse_request(&mut buf, MAX_REQUEST_SIZE).unwrap();
        assert_eq!(r.path, "/a");
        let (r2, _) = parse_request(&mut buf[n..], MAX_REQUEST_SIZE).unwrap();
        assert_eq!(r2.path, "/b");
    }

    // ── Request line ────────────────────────────────────────────────────────

    #[test]
    fn test_version_required_and_checked() {
        assert!(is_invalid(b"GET /a\r\nHost: b c\r\n\r\n"));
        assert!(is_invalid(b"GET / HTTP/2.0\r\n\r\n"));
        assert!(is_invalid(b"GET / HTTP/1.1 \r\n\r\n"));
        assert!(parse(b"GET / HTTP/1.0\r\n\r\n").is_ok());
    }

    #[test]
    fn test_ctl_in_target_rejected() {
        assert!(is_invalid(b"GET /a\tb HTTP/1.1\r\n\r\n"));
        assert!(is_invalid(b"GET /a\x7fb HTTP/1.1\r\n\r\n"));
        assert!(is_invalid(b" / HTTP/1.1\r\n\r\n"));
    }

    // ── Header syntax ───────────────────────────────────────────────────────

    #[test]
    fn test_bare_lf_and_bare_cr_rejected() {
        assert!(is_invalid(
            b"POST / HTTP/1.1\r\nX: a\nContent-Length: 5\r\n\r\nhello"
        ));
        assert!(is_invalid(b"GET / HTTP/1.1\r\nX: a\rb\r\n\r\n"));
        assert!(is_invalid(b"GET / HTTP/1.1\nHost: a\r\n\r\n"));
    }

    #[test]
    fn test_space_before_colon_rejected() {
        assert!(is_invalid(
            b"POST / HTTP/1.1\r\nContent-Length : 5\r\n\r\nhello"
        ));
    }

    #[test]
    fn test_obs_fold_rejected() {
        assert!(is_invalid(b"GET / HTTP/1.1\r\nX: a\r\n b\r\n\r\n"));
    }

    #[test]
    fn test_ctl_in_value_rejected() {
        assert!(is_invalid(b"GET / HTTP/1.1\r\nX: a\x00b\r\n\r\n"));
        assert!(parse(b"GET / HTTP/1.1\r\nX: a\tb\r\n\r\n").is_ok());
    }

    #[test]
    fn test_del_and_bare_lf_in_value_rejected() {
        assert!(is_invalid(b"GET / HTTP/1.1\r\nX: a\x7fb\r\n\r\n"));
        // Tab present forces the slow path; the bare LF must still be caught.
        assert!(is_invalid(b"GET / HTTP/1.1\r\nX: a\tb\nc\r\n\r\n"));
        assert!(is_invalid(b"GET / HTTP/1.1\r\nX: a\x01\r\n\r\n"));
    }

    #[test]
    fn test_head_size_cap() {
        let mut req = b"GET / HTTP/1.1\r\nX-Big: ".to_vec();
        req.resize(MAX_HEAD_SIZE + 10, b'a');
        req.extend_from_slice(b"\r\n\r\n");
        assert!(matches!(parse(&req), Err(ParseError::TooLarge)));
        // ...and without a terminator once the buffer passes the cap.
        assert!(matches!(
            parse(&req[..MAX_HEAD_SIZE + 5]),
            Err(ParseError::TooLarge)
        ));
    }

    #[test]
    fn test_value_ows_trimmed_both_sides() {
        let mut buf = b"GET / HTTP/1.1\r\nX-A: \t value \t\r\n\r\n".to_vec();
        let (r, _) = parse_request(&mut buf, MAX_REQUEST_SIZE).unwrap();
        assert_eq!(r.headers[0], ("X-A", "value"));
    }

    #[test]
    fn test_header_count_limit() {
        let mut ok = String::from("GET / HTTP/1.1\r\n");
        for i in 0..MAX_HEADERS {
            ok.push_str(&format!("X-{i}: v\r\n"));
        }
        let too_many = format!("{ok}X-extra: v\r\n\r\n");
        ok.push_str("\r\n");
        let mut buf = ok.into_bytes();
        let (r, _) = parse_request(&mut buf, MAX_REQUEST_SIZE).unwrap();
        assert_eq!(r.header_count as usize, MAX_HEADERS);
        assert!(matches!(
            parse(too_many.as_bytes()),
            Err(ParseError::TooLarge)
        ));
    }

    // ── Content-Length ──────────────────────────────────────────────────────

    #[test]
    fn test_content_length_strict() {
        for bad in [
            "5x",
            "+5",
            "-5",
            "0x5",
            "5 5",
            "5,5",
            "",
            "12345678901234567890123",
        ] {
            let req = format!("POST / HTTP/1.1\r\nContent-Length: {bad}\r\n\r\nhello");
            assert!(
                is_invalid(req.as_bytes()),
                "accepted Content-Length {bad:?}"
            );
        }
        // Surrounding OWS is not part of the value.
        let (body, _) = parse(b"POST / HTTP/1.1\r\nContent-Length:\t5 \r\n\r\nhello").unwrap();
        assert_eq!(body, b"hello");
    }

    #[test]
    fn test_duplicate_content_length() {
        assert!(is_invalid(
            b"POST / HTTP/1.1\r\nContent-Length: 0\r\nContent-Length: 5\r\n\r\nhello"
        ));
        let (body, _) =
            parse(b"POST / HTTP/1.1\r\nContent-Length: 5\r\ncontent-length: 5\r\n\r\nhello")
                .unwrap();
        assert_eq!(body, b"hello");
    }

    // ── Transfer-Encoding ───────────────────────────────────────────────────

    #[test]
    fn test_transfer_encoding_must_be_chunked() {
        assert!(is_invalid(
            b"POST / HTTP/1.1\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n"
        ));
        assert!(is_invalid(
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked, gzip\r\n\r\n0\r\n\r\n"
        ));
        assert!(is_invalid(
            b"POST / HTTP/1.1\r\nTransfer-Encoding: identity\r\n\r\n"
        ));
        assert!(is_invalid(
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
        ));
        let (body, _) =
            parse(b"POST / HTTP/1.1\r\nTransfer-Encoding: Chunked \r\n\r\n1\r\na\r\n0\r\n\r\n")
                .unwrap();
        assert_eq!(body, b"a");
    }

    #[test]
    fn test_te_and_cl_together_rejected() {
        assert!(is_invalid(
            b"POST / HTTP/1.1\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
        ));
    }

    // ── Chunked bodies ──────────────────────────────────────────────────────

    #[test]
    fn test_chunk_size_overflow_does_not_panic() {
        assert!(matches!(
            parse(b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nA\r\nFFFFFFFFFFFFFFFF\r\nZZ"),
            Err(ParseError::TooLarge)
        ));
        assert!(is_invalid(
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n1FFFFFFFFFFFFFFFF\r\nZZ"
        ));
    }

    #[test]
    fn test_chunk_size_syntax() {
        for bad in ["+5", "-5", " 5", "0x5", "5 x", "g"] {
            let req = format!(
                "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n{bad}\r\nhello\r\n0\r\n\r\n"
            );
            assert!(is_invalid(req.as_bytes()), "accepted chunk size {bad:?}");
        }
    }

    #[test]
    fn test_chunk_extensions_ignored() {
        let (body, _) = parse(
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5;a=b\r\nhello\r\n0 ; x\r\n\r\n",
        )
        .unwrap();
        assert_eq!(body, b"hello");
    }

    #[test]
    fn test_chunk_data_must_end_with_crlf() {
        assert!(is_invalid(
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhelloXX0\r\n\r\n"
        ));
    }

    #[test]
    fn test_trailers_consumed() {
        let req = b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n1\r\na\r\n0\r\nX-T: 1\r\nX-U: 2\r\n\r\nGET /next HTTP/1.1\r\n\r\n";
        let (body, n) = parse(req).unwrap();
        assert_eq!(body, b"a");
        assert_eq!(&req[n..], b"GET /next HTTP/1.1\r\n\r\n");
    }

    #[test]
    fn test_request_line_in_trailer_rejected() {
        // Previously the bytes after `0\r\n` were left to be parsed as the
        // next request.
        assert!(is_invalid(
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nGET /admin HTTP/1.1\r\nHost: x\r\n\r\n"
        ));
    }

    #[test]
    fn test_chunked_split_across_reads_leaves_buffer_untouched() {
        let first: &[u8] =
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n5\r\npedia\r\n";
        let mut buf = first.to_vec();
        assert!(matches!(
            parse_request(&mut buf, MAX_REQUEST_SIZE),
            Err(ParseError::Incomplete)
        ));
        assert_eq!(buf, first, "Incomplete must not modify the buffer");

        buf.extend_from_slice(b"0\r\n\r\n");
        let len = buf.len();
        let (r, n) = parse_request(&mut buf, MAX_REQUEST_SIZE).unwrap();
        assert_eq!(r.body, b"Wikipedia");
        assert_eq!(n, len);
    }

    #[test]
    fn test_chunked_smuggling_via_reparse_prevented() {
        // Chunk data that looks like a terminating chunk + a second request.
        let inner: &[u8] = b"0\r\n\r\nGET /smuggled HTTP/1.1\r\nHost: x\r\n\r\n";
        let mut first = format!(
            "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
            inner.len()
        )
        .into_bytes();
        first.extend_from_slice(inner);
        first.extend_from_slice(b"\r\n");

        let mut buf = first.clone();
        assert!(matches!(
            parse_request(&mut buf, MAX_REQUEST_SIZE),
            Err(ParseError::Incomplete)
        ));
        assert_eq!(buf, first);

        buf.extend_from_slice(b"0\r\n\r\n");
        let len = buf.len();
        let (r, n) = parse_request(&mut buf, MAX_REQUEST_SIZE).unwrap();
        assert_eq!(r.body, inner);
        assert_eq!(n, len, "the whole message must be consumed as one request");
    }

    #[test]
    fn test_chunked_body_size_limit() {
        let mut req = b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        let header_len = req.len();
        req.extend_from_slice(b"10\r\n0123456789abcdef\r\n0\r\n\r\n");
        assert!(matches!(
            parse_request(&mut req.clone(), header_len + 8),
            Err(ParseError::TooLarge)
        ));
        assert!(parse_request(&mut req, header_len + 64).is_ok());
    }

    #[test]
    fn test_malformed_inputs_never_panic() {
        // Cheap deterministic fuzz: every prefix and single-byte mutation of a
        // few seed requests must return without panicking.
        let seeds: [&[u8]; 3] = [
            b"POST /a?b=c HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\n\r\nabc",
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3;e=1\r\nabc\r\n0\r\nT: v\r\n\r\n",
            b"\r\nGET / HTTP/1.0\r\nA: b\r\n\r\n",
        ];
        let subst = [0u8, b'\r', b'\n', b' ', b':', b';', b'0', b'F', 0xff];
        for seed in seeds {
            for cut in 0..=seed.len() {
                let _ = parse(&seed[..cut]);
            }
            for i in 0..seed.len() {
                for &s in &subst {
                    let mut m = seed.to_vec();
                    m[i] = s;
                    let _ = parse(&m);
                    let _ = parse_request(&mut m, 40);
                }
            }
        }
    }

    // ── Resumable parsing ───────────────────────────────────────────────────

    type Outcome = Result<(Vec<u8>, usize, Version, String), String>;

    fn one_shot(input: &[u8], max: usize) -> Outcome {
        let mut buf = input.to_vec();
        parse_request_versioned(&mut buf, max)
            .map(|(r, n, v)| (r.body.to_vec(), n, v, r.path.to_string()))
            .map_err(|e| format!("{e:?}"))
    }

    /// Feed `input` to `parse_request_resumable` `step` bytes at a time, as
    /// the event loop does, until it stops answering `Incomplete` (or the
    /// input runs out).  Also returns the number of full parses it ran.
    fn feed(input: &[u8], step: usize, max: usize) -> (Outcome, usize) {
        let before = FULL_PARSES.with(|n| n.get());
        let mut progress = ParseProgress::new();
        let mut buf = Vec::new();
        let mut fed = 0;
        let outcome = loop {
            let n = step.min(input.len() - fed);
            buf.extend_from_slice(&input[fed..fed + n]);
            fed += n;
            match parse_request_resumable(&mut buf, max, &mut progress) {
                Ok((r, consumed, v)) => {
                    break Ok((r.body.to_vec(), consumed, v, r.path.to_string()));
                }
                Err(ParseError::Incomplete) if fed < input.len() => {}
                Err(e) => break Err(format!("{e:?}")),
            }
        };
        (outcome, FULL_PARSES.with(|n| n.get()) - before)
    }

    #[test]
    fn test_resumable_matches_one_shot() {
        let cases: [&[u8]; 7] = [
            b"GET /a?b HTTP/1.1\r\nHost: x\r\n\r\n",
            b"\r\n\r\nGET /old HTTP/1.0\r\nA: b\r\n\r\n",
            b"POST /p HTTP/1.1\r\nContent-Length: 11\r\n\r\nhello world",
            b"POST /c HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n4\r\nWiki\r\n5;x=y\r\npedia\r\nE\r\n in\r\n\r\nchunks.\r\n0\r\nT: 1\r\n\r\n",
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\nGET /next HTTP/1.1\r\n\r\n",
            b"POST / HTTP/1.1\r\nContent-Length: 3\r\n\r\nabcGET /next HTTP/1.1\r\n\r\n",
            b"POST / HTTP/1.1\r\nContent-Length: 0\r\n\r\n",
        ];
        for case in cases {
            let expected = one_shot(case, MAX_REQUEST_SIZE);
            assert!(expected.is_ok(), "{expected:?}");
            for step in [1, 2, 3, 5, 7, 64, case.len()] {
                let (got, _) = feed(case, step, MAX_REQUEST_SIZE);
                assert_eq!(
                    got,
                    expected,
                    "step {step}: {:?}",
                    String::from_utf8_lossy(case)
                );
            }
        }
        let (got, _) = feed(cases[1], 1, MAX_REQUEST_SIZE);
        assert_eq!(got.unwrap().2, Version::Http10);
    }

    #[test]
    fn test_resumable_rejects_like_one_shot() {
        let cases: [&[u8]; 8] = [
            b"GET / HTTP/2.0\r\n\r\n",
            b"GET / HTTP/1.1\r\nBad Header\r\n\r\n",
            b"POST / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\nab",
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhelloXX0\r\n\r\n",
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nGET /admin HTTP/1.1\r\n\r\n",
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n1\r\nA\r\nFFFFFFFFFFFFFFF\r\n",
            b"POST / HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n",
        ];
        for case in cases {
            let expected = one_shot(case, MAX_REQUEST_SIZE);
            assert!(expected.is_err());
            for step in [1, 4, case.len()] {
                let (got, _) = feed(case, step, MAX_REQUEST_SIZE);
                assert_eq!(
                    got,
                    expected,
                    "step {step}: {:?}",
                    String::from_utf8_lossy(case)
                );
            }
        }
        // A bad request line is reported as soon as it is complete, not only
        // once the head is.
        let mut p = ParseProgress::new();
        let mut buf = b"GET / HTTP/9".to_vec();
        assert!(matches!(
            parse_request_resumable(&mut buf, MAX_REQUEST_SIZE, &mut p),
            Err(ParseError::Incomplete)
        ));
        buf.extend_from_slice(b"\r\nHost: x");
        assert!(matches!(
            parse_request_resumable(&mut buf, MAX_REQUEST_SIZE, &mut p),
            Err(ParseError::InvalidFormat)
        ));
        // A head that can never complete within the limit.
        let mut head = b"GET / HTTP/1.1\r\nX: ".to_vec();
        head.resize(MAX_HEAD_SIZE + 100, b'a');
        let (got, _) = feed(&head, 1000, MAX_REQUEST_SIZE);
        assert_eq!(got, Err("TooLarge".to_string()));
    }

    #[test]
    fn test_resumable_work_is_linear() {
        // 20 000 one-byte chunks, fed 7 bytes at a time: a handful of full
        // parses (request line, end of head, end of body) instead of one
        // per piece.
        let mut req = b"POST /up HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        for _ in 0..20_000 {
            req.extend_from_slice(b"1\r\nx\r\n");
        }
        req.extend_from_slice(b"0\r\n\r\n");
        let (got, full) = feed(&req, 7, MAX_REQUEST_SIZE);
        let (body, consumed, ..) = got.unwrap();
        assert_eq!((body.len(), consumed), (20_000, req.len()));
        assert!(full <= 4, "{full} full parses");

        // A ~60 KiB head fed 3 bytes at a time.
        let mut head = b"GET /h HTTP/1.1\r\n".to_vec();
        for i in 0..30 {
            head.extend_from_slice(format!("X-{i}: {}\r\n", "v".repeat(1900)).as_bytes());
        }
        head.extend_from_slice(b"\r\n");
        let (got, full) = feed(&head, 3, MAX_REQUEST_SIZE);
        assert_eq!(got.unwrap().1, head.len());
        assert!(full <= 4, "{full} full parses");

        // A Content-Length body fed byte by byte.
        let mut req = b"POST /cl HTTP/1.1\r\nContent-Length: 5000\r\n\r\n".to_vec();
        req.resize(req.len() + 5000, b'b');
        let (got, full) = feed(&req, 1, MAX_REQUEST_SIZE);
        assert_eq!(got.unwrap().0.len(), 5000);
        assert!(full <= 4, "{full} full parses");
    }

    #[test]
    fn test_progress_expect_continue_and_mark() {
        let mut p = ParseProgress::new();
        let mut buf = b"POST / HTTP/1.1\r\nHost: x".to_vec();
        assert!(parse_request_resumable(&mut buf, MAX_REQUEST_SIZE, &mut p).is_err());
        assert!(!p.head_complete() && !p.wants_continue());
        p.mark();
        buf.extend_from_slice(b"\r\nExpect: 100-Continue\r\nContent-Length: 3\r\n\r\n");
        assert!(matches!(
            parse_request_resumable(&mut buf, MAX_REQUEST_SIZE, &mut p),
            Err(ParseError::Incomplete)
        ));
        assert!(p.head_complete() && p.wants_continue() && p.is_marked());
        p.set_continue_sent();
        assert!(!p.wants_continue());
        buf.extend_from_slice(b"ab");
        assert!(parse_request_resumable(&mut buf, MAX_REQUEST_SIZE, &mut p).is_err());
        assert!(!p.wants_continue());
        buf.extend_from_slice(b"c");
        let total = buf.len();
        let (r, n, v) = parse_request_resumable(&mut buf, MAX_REQUEST_SIZE, &mut p).unwrap();
        assert_eq!((r.body, n, v), (&b"abc"[..], total, Version::Http11));
        assert_eq!(
            p,
            ParseProgress::new(),
            "reset once the request is complete"
        );

        // Never for HTTP/1.0, nor once the body is already there.
        for req in [
            &b"POST / HTTP/1.0\r\nExpect: 100-continue\r\nContent-Length: 3\r\n\r\n"[..],
            b"POST / HTTP/1.1\r\nExpect: 100-continue\r\nContent-Length: 0\r\n\r\n",
        ] {
            let mut p = ParseProgress::new();
            let mut buf = req.to_vec();
            let _ = parse_request_resumable(&mut buf, MAX_REQUEST_SIZE, &mut p);
            assert!(!p.wants_continue());
        }
    }

    #[test]
    fn test_resumable_fuzz_agrees_with_one_shot() {
        // Single-byte mutations of a few seeds, fed piecewise: whenever either
        // side accepts a request, both must accept the same request.
        let seeds: [&[u8]; 3] = [
            b"POST /a?b=c HTTP/1.1\r\nHost: x\r\nContent-Length: 3\r\n\r\nabc",
            b"POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3;e=1\r\nabc\r\n0\r\nT: v\r\n\r\n",
            b"\r\nGET / HTTP/1.0\r\nA: b\r\n\r\n",
        ];
        let subst = [0u8, b'\r', b'\n', b' ', b':', b';', b'0', b'F', 0xff];
        for seed in seeds {
            for i in 0..seed.len() {
                for &s in &subst {
                    let mut m = seed.to_vec();
                    m[i] = s;
                    for max in [MAX_REQUEST_SIZE, 40] {
                        let expected = one_shot(&m, max);
                        for step in [1, 3] {
                            let (got, _) = feed(&m, step, max);
                            if got.is_ok() || expected.is_ok() {
                                assert_eq!(
                                    got,
                                    expected,
                                    "max {max} step {step}: {:?}",
                                    String::from_utf8_lossy(&m)
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}
