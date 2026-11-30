//! Zero-copy binary codec for PostgreSQL v3 wire protocol.
//!
//! All encoding writes directly into a caller-provided buffer.
//! All decoding slices directly from the read buffer.
//!
//! The slice-based `encode_*` functions panic if `buf` is too small; every
//! one of them has a matching `*_len` function returning the exact number of
//! bytes it writes, so callers can size the buffer first.  The Bind encoder
//! used by the connection ([`encode_bind_values`]) instead grows a `Vec<u8>`
//! on demand, because the encoded parameter sizes are only known while
//! encoding.

use crate::error::{PgError, PgResult};
use crate::protocol::*;
use crate::types::PgValue;

/// Maximum size of a single PG message we'll accept (16 MB).
pub const MAX_MESSAGE_SIZE: usize = 16 * 1024 * 1024;

/// Maximum number of parameters in a single Bind message.
///
/// The parameter count is an Int16 on the wire which the server reads as
/// unsigned, so the protocol limit is 65 535.
pub const MAX_BIND_PARAMS: usize = u16::MAX as usize;

/// Largest value that fits in a frontend message's Int32 length field.
const MAX_FRONTEND_MESSAGE_LEN: usize = i32::MAX as usize;

// ─── Encoded sizes ────────────────────────────────────────────

/// Size of a Sync, Flush, Terminate or CopyDone message.
pub const SIMPLE_MESSAGE_LEN: usize = 5;

/// Exact number of bytes written by [`encode_query`].
#[inline]
pub fn query_len(sql: &str) -> usize {
    1 + 4 + sql.len() + 1
}

/// Exact number of bytes written by [`encode_parse`].
#[inline]
pub fn parse_len(stmt_name: &str, sql: &str, num_param_oids: usize) -> usize {
    1 + 4 + stmt_name.len() + 1 + sql.len() + 1 + 2 + 4 * num_param_oids
}

/// Exact number of bytes written by [`encode_describe`].
#[inline]
pub fn describe_len(name: &str) -> usize {
    1 + 4 + 1 + name.len() + 1
}

/// Exact number of bytes written by [`encode_execute`].
#[inline]
pub fn execute_len(portal: &str) -> usize {
    1 + 4 + portal.len() + 1 + 4
}

/// Exact number of bytes written by [`encode_close`].
#[inline]
pub fn close_len(name: &str) -> usize {
    1 + 4 + 1 + name.len() + 1
}

/// Exact number of bytes written by [`encode_copy_data`].
#[inline]
pub fn copy_data_len(data_len: usize) -> usize {
    1 + 4 + data_len
}

/// Exact number of bytes written by [`encode_copy_fail`].
#[inline]
pub fn copy_fail_len(reason: &str) -> usize {
    1 + 4 + reason.len() + 1
}

/// Exact number of bytes written by [`encode_password`].
#[inline]
pub fn password_len(password: &str) -> usize {
    1 + 4 + password.len() + 1
}

/// Exact number of bytes written by [`encode_sasl_initial`].
#[inline]
pub fn sasl_initial_len(mechanism: &str, data_len: usize) -> usize {
    1 + 4 + mechanism.len() + 1 + 4 + data_len
}

/// Exact number of bytes written by [`encode_sasl_response`].
#[inline]
pub fn sasl_response_len(data_len: usize) -> usize {
    1 + 4 + data_len
}

/// Exact number of bytes written by [`encode_startup`].
pub fn startup_len(user: &str, database: &str, params: &[(&str, &str)]) -> usize {
    let mut n = 4 + 4; // length + protocol version
    n += "user".len() + 1 + user.len() + 1;
    n += "database".len() + 1 + database.len() + 1;
    for (k, v) in params {
        n += k.len() + 1 + v.len() + 1;
    }
    n + 1 // terminator
}

/// Exact number of bytes written by [`encode_bind`].
pub fn bind_len(
    portal: &str,
    stmt_name: &str,
    num_param_formats: usize,
    param_values: &[Option<&[u8]>],
    num_result_formats: usize,
) -> usize {
    let values: usize = param_values
        .iter()
        .map(|v| 4 + v.map_or(0, |d| d.len()))
        .sum();
    1 + 4
        + portal.len()
        + 1
        + stmt_name.len()
        + 1
        + 2
        + 2 * num_param_formats
        + 2
        + values
        + 2
        + 2 * num_result_formats
}

/// Reject a frontend message whose total encoded size (tag included) does not
/// fit the protocol's Int32 length field.
#[inline]
pub fn check_frontend_message_len(total_len: usize) -> PgResult<()> {
    if total_len.saturating_sub(1) > MAX_FRONTEND_MESSAGE_LEN {
        return Err(PgError::Protocol(format!(
            "message of {} bytes exceeds the protocol limit of {} bytes",
            total_len, MAX_FRONTEND_MESSAGE_LEN
        )));
    }
    Ok(())
}

/// Grow `buf` (zero-filled) so that `buf.len() >= needed`, at least doubling
/// its size to amortise repeated growth.
#[inline]
pub fn ensure_buf_len(buf: &mut Vec<u8>, needed: usize) {
    if buf.len() < needed {
        let new_len = needed.max(buf.len().saturating_mul(2));
        buf.resize(new_len, 0);
    }
}

// ─── Encoding (Frontend → Server) ─────────────────────────────

/// Encode a StartupMessage into `buf`. Returns bytes written.
///
/// Format: Int32(len) Int32(196608=v3.0) { CString(param) CString(value) }* \0
pub fn encode_startup(
    buf: &mut [u8],
    user: &str,
    database: &str,
    params: &[(&str, &str)],
) -> usize {
    let mut pos = 4; // reserve length prefix

    // Protocol version 3.0
    put_i32(buf, pos, 196608);
    pos += 4;

    // user
    pos += put_cstring(buf, pos, "user");
    pos += put_cstring(buf, pos, user);

    // database
    pos += put_cstring(buf, pos, "database");
    pos += put_cstring(buf, pos, database);

    // extra params
    for (k, v) in params {
        pos += put_cstring(buf, pos, k);
        pos += put_cstring(buf, pos, v);
    }

    // terminator
    buf[pos] = 0;
    pos += 1;

    // write length
    put_i32(buf, 0, pos as i32);
    pos
}

/// Encode a PasswordMessage (cleartext or md5 response).
pub fn encode_password(buf: &mut [u8], password: &str) -> usize {
    let mut pos = 0;
    buf[pos] = b'p';
    pos += 1;
    let len = 4 + password.len() + 1; // length includes self + string + null
    put_i32(buf, pos, len as i32);
    pos += 4;
    pos += put_cstring(buf, pos, password);
    pos
}

/// Encode a SASLInitialResponse message.
pub fn encode_sasl_initial(buf: &mut [u8], mechanism: &str, data: &[u8]) -> usize {
    let mut pos = 0;
    buf[pos] = b'p';
    pos += 1;

    // length placeholder
    let len_pos = pos;
    pos += 4;

    // mechanism name (C string)
    pos += put_cstring(buf, pos, mechanism);

    // client-first-message length
    put_i32(buf, pos, data.len() as i32);
    pos += 4;

    // client-first-message data
    buf[pos..pos + data.len()].copy_from_slice(data);
    pos += data.len();

    // fill in length
    put_i32(buf, len_pos, (pos - len_pos) as i32);
    pos
}

/// Encode a SASLResponse message (client-final-message).
pub fn encode_sasl_response(buf: &mut [u8], data: &[u8]) -> usize {
    let mut pos = 0;
    buf[pos] = b'p';
    pos += 1;

    let len = 4 + data.len();
    put_i32(buf, pos, len as i32);
    pos += 4;

    buf[pos..pos + data.len()].copy_from_slice(data);
    pos += data.len();
    pos
}

/// Encode a Simple Query message ('Q').
pub fn encode_query(buf: &mut [u8], sql: &str) -> usize {
    let mut pos = 0;
    buf[pos] = b'Q';
    pos += 1;
    let len = 4 + sql.len() + 1;
    put_i32(buf, pos, len as i32);
    pos += 4;
    pos += put_cstring(buf, pos, sql);
    pos
}

/// Encode a Parse message ('P') for the extended query protocol.
pub fn encode_parse(buf: &mut [u8], stmt_name: &str, sql: &str, param_oids: &[i32]) -> usize {
    encode_parse_with(buf, stmt_name, sql, param_oids.iter().map(|&o| o as u32))
}

/// Encode a Parse message ('P') declaring the parameter type OIDs
/// `param_oids` (0 = let the server infer the type).
///
/// The OID count is an unsigned Int16 on the wire; callers must keep it at
/// or below [`MAX_BIND_PARAMS`].
pub fn encode_parse_oids(buf: &mut [u8], stmt_name: &str, sql: &str, param_oids: &[u32]) -> usize {
    encode_parse_with(buf, stmt_name, sql, param_oids.iter().copied())
}

fn encode_parse_with(
    buf: &mut [u8],
    stmt_name: &str,
    sql: &str,
    param_oids: impl ExactSizeIterator<Item = u32>,
) -> usize {
    let mut pos = 0;
    buf[pos] = b'P';
    pos += 1;

    let len_pos = pos;
    pos += 4;

    pos += put_cstring(buf, pos, stmt_name);
    pos += put_cstring(buf, pos, sql);

    // number of parameter type OIDs (read as unsigned by the server)
    put_i16(buf, pos, param_oids.len() as u16 as i16);
    pos += 2;
    for oid in param_oids {
        put_i32(buf, pos, oid as i32);
        pos += 4;
    }

    put_i32(buf, len_pos, (pos - len_pos) as i32);
    pos
}

/// Encode a Bind message ('B').
pub fn encode_bind(
    buf: &mut [u8],
    portal: &str,
    stmt_name: &str,
    param_formats: &[i16],
    param_values: &[Option<&[u8]>],
    result_formats: &[i16],
) -> usize {
    let mut pos = 0;
    buf[pos] = b'B';
    pos += 1;

    let len_pos = pos;
    pos += 4;

    pos += put_cstring(buf, pos, portal);
    pos += put_cstring(buf, pos, stmt_name);

    // parameter format codes
    put_i16(buf, pos, param_formats.len() as i16);
    pos += 2;
    for &f in param_formats {
        put_i16(buf, pos, f);
        pos += 2;
    }

    // parameter values
    put_i16(buf, pos, param_values.len() as i16);
    pos += 2;
    for val in param_values {
        match val {
            Some(data) => {
                put_i32(buf, pos, data.len() as i32);
                pos += 4;
                buf[pos..pos + data.len()].copy_from_slice(data);
                pos += data.len();
            }
            None => {
                put_i32(buf, pos, -1); // NULL
                pos += 4;
            }
        }
    }

    // result column format codes
    put_i16(buf, pos, result_formats.len() as i16);
    pos += 2;
    for &f in result_formats {
        put_i16(buf, pos, f);
        pos += 2;
    }

    put_i32(buf, len_pos, (pos - len_pos) as i32);
    pos
}

/// Encode a Bind message ('B') for `values` at `buf[pos..]`, growing `buf`
/// as needed.  Returns the number of bytes written.
///
/// Each parameter is sent in binary format when [`PgValue::prefers_binary`]
/// is true and in text format otherwise, with exactly the bytes produced by
/// [`PgValue::to_binary_bytes`] / [`PgValue::to_text_bytes`].  Common value
/// kinds are copied straight from the `PgValue` without an intermediate
/// allocation.
///
/// Fails (without having produced a usable message) if there are more than
/// [`MAX_BIND_PARAMS`] parameters or the message would not fit the Int32
/// length field.
pub fn encode_bind_values(
    buf: &mut Vec<u8>,
    pos: usize,
    portal: &str,
    stmt_name: &str,
    values: &[PgValue],
    result_formats: &[i16],
) -> PgResult<usize> {
    if values.len() > MAX_BIND_PARAMS {
        return Err(PgError::Protocol(format!(
            "too many query parameters: {} (the protocol limit is {})",
            values.len(),
            MAX_BIND_PARAMS
        )));
    }
    let count = values.len() as u16 as i16;

    // Fixed part: tag, length, names, format codes, value count.
    let head = 1 + 4 + portal.len() + 1 + stmt_name.len() + 1 + 2 + 2 * values.len() + 2;
    ensure_buf_len(buf, pos + head);
    let mut p = pos;
    buf[p] = b'B';
    p += 1;
    let len_pos = p;
    p += 4;
    p += put_cstring(buf, p, portal);
    p += put_cstring(buf, p, stmt_name);
    put_i16(buf, p, count);
    p += 2;
    for v in values {
        put_i16(buf, p, i16::from(v.prefers_binary()));
        p += 2;
    }
    put_i16(buf, p, count);
    p += 2;

    // Parameter values.
    for v in values {
        p = v.with_param_bytes(v.prefers_binary(), |bytes| -> PgResult<usize> {
            match bytes {
                None => {
                    ensure_buf_len(buf, p + 4);
                    put_i32(buf, p, -1); // NULL
                    Ok(p + 4)
                }
                Some(data) => {
                    if data.len() > MAX_FRONTEND_MESSAGE_LEN {
                        return Err(PgError::Protocol(format!(
                            "query parameter of {} bytes exceeds the protocol limit",
                            data.len()
                        )));
                    }
                    let end = p + 4 + data.len();
                    ensure_buf_len(buf, end);
                    put_i32(buf, p, data.len() as i32);
                    buf[p + 4..end].copy_from_slice(data);
                    Ok(end)
                }
            }
        })?;
    }

    // Result column format codes.
    ensure_buf_len(buf, p + 2 + 2 * result_formats.len());
    put_i16(buf, p, result_formats.len() as i16);
    p += 2;
    for &f in result_formats {
        put_i16(buf, p, f);
        p += 2;
    }

    check_frontend_message_len(p - pos)?;
    put_i32(buf, len_pos, (p - len_pos) as i32);
    Ok(p - pos)
}

/// Encode a Describe message ('D').
pub fn encode_describe(buf: &mut [u8], target: DescribeTarget, name: &str) -> usize {
    let mut pos = 0;
    buf[pos] = b'D';
    pos += 1;

    let len_pos = pos;
    pos += 4;

    buf[pos] = match target {
        DescribeTarget::Statement => b'S',
        DescribeTarget::Portal => b'P',
    };
    pos += 1;

    pos += put_cstring(buf, pos, name);

    put_i32(buf, len_pos, (pos - len_pos) as i32);
    pos
}

/// Encode an Execute message ('E').
pub fn encode_execute(buf: &mut [u8], portal: &str, max_rows: i32) -> usize {
    let mut pos = 0;
    buf[pos] = b'E';
    pos += 1;

    let len_pos = pos;
    pos += 4;

    pos += put_cstring(buf, pos, portal);
    put_i32(buf, pos, max_rows);
    pos += 4;

    put_i32(buf, len_pos, (pos - len_pos) as i32);
    pos
}

/// Encode a Sync message ('S').
pub fn encode_sync(buf: &mut [u8]) -> usize {
    buf[0] = b'S';
    put_i32(buf, 1, 4);
    5
}

/// Encode a Flush message ('H').
pub fn encode_flush(buf: &mut [u8]) -> usize {
    buf[0] = b'H';
    put_i32(buf, 1, 4);
    5
}

/// Encode a Terminate message ('X').
pub fn encode_terminate(buf: &mut [u8]) -> usize {
    buf[0] = b'X';
    put_i32(buf, 1, 4);
    5
}

/// Encode a Close message ('C').
pub fn encode_close(buf: &mut [u8], target: CloseTarget, name: &str) -> usize {
    let mut pos = 0;
    buf[pos] = b'C';
    pos += 1;

    let len_pos = pos;
    pos += 4;

    buf[pos] = match target {
        CloseTarget::Statement => b'S',
        CloseTarget::Portal => b'P',
    };
    pos += 1;
    pos += put_cstring(buf, pos, name);

    put_i32(buf, len_pos, (pos - len_pos) as i32);
    pos
}

/// Encode a CopyData message ('d').
pub fn encode_copy_data(buf: &mut [u8], data: &[u8]) -> usize {
    let mut pos = 0;
    buf[pos] = b'd';
    pos += 1;
    let len = 4 + data.len();
    put_i32(buf, pos, len as i32);
    pos += 4;
    buf[pos..pos + data.len()].copy_from_slice(data);
    pos += data.len();
    pos
}

/// Encode a CopyDone message ('c').
pub fn encode_copy_done(buf: &mut [u8]) -> usize {
    buf[0] = b'c';
    put_i32(buf, 1, 4);
    5
}

/// Encode a CopyFail message ('f').
///
/// Sent by the frontend to abort a COPY FROM STDIN operation.
/// The `reason` string is included in the server's error response.
pub fn encode_copy_fail(buf: &mut [u8], reason: &str) -> usize {
    let mut pos = 0;
    buf[pos] = b'f';
    pos += 1;
    let len = 4 + reason.len() + 1;
    put_i32(buf, pos, len as i32);
    pos += 4;
    pos += put_cstring(buf, pos, reason);
    pos
}

// ─── Decoding (Server → Frontend) ─────────────────────────────

/// A decoded backend message header.
#[derive(Debug, Clone, Copy)]
pub struct MessageHeader {
    pub tag: BackendTag,
    pub length: u32, // length including 4-byte self but excluding tag byte
}

/// Try to read a complete message header from `buf`.
/// Returns None if not enough data is available.
pub fn decode_header(buf: &[u8]) -> Option<MessageHeader> {
    if buf.len() < 5 {
        return None;
    }
    let tag = BackendTag::from(buf[0]);
    let length = read_u32(buf, 1);
    Some(MessageHeader { tag, length })
}

/// Check if a complete message is available in `buf`.
///
/// Returns:
/// - `Ok(Some(n))` — a complete message of `n` bytes is ready.
/// - `Ok(None)` — not enough data yet; caller should read more.
/// - `Err(PgError::BufferOverflow)` — the message length field exceeds
///   `MAX_MESSAGE_SIZE`; the connection must be closed.
/// - `Err(PgError::Protocol)` — the message length field is smaller than 4
///   (it must at least cover itself); the stream is corrupt and the
///   connection must be closed.
pub fn message_complete(buf: &[u8]) -> Result<Option<usize>, PgError> {
    if buf.len() < 5 {
        return Ok(None);
    }
    let length = read_u32(buf, 1) as usize;
    if length < 4 {
        return Err(PgError::Protocol(format!(
            "invalid length {} in server message of type {:?}",
            length, buf[0] as char
        )));
    }
    if length > MAX_MESSAGE_SIZE {
        return Err(PgError::BufferOverflow);
    }
    let total = 1 + length; // tag + length-included body
    if buf.len() >= total {
        Ok(Some(total))
    } else {
        Ok(None)
    }
}

/// Read an i32 from a backend message body.
///
/// # Panics
/// Panics if `buf` holds fewer than `offset + 4` bytes; message parsers use
/// the bounds-checked [`MsgReader`] instead.
pub fn read_i32(buf: &[u8], offset: usize) -> i32 {
    i32::from_be_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

/// Read a u32 from a backend message body.
///
/// # Panics
/// Panics if `buf` holds fewer than `offset + 4` bytes.
pub fn read_u32(buf: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ])
}

/// Read an i16 from a backend message body.
///
/// # Panics
/// Panics if `buf` holds fewer than `offset + 2` bytes.
pub fn read_i16(buf: &[u8], offset: usize) -> i16 {
    i16::from_be_bytes([buf[offset], buf[offset + 1]])
}

/// Read the NUL-terminated UTF-8 string starting at `buf[offset]`.
///
/// Returns the string and the number of bytes consumed (including the
/// terminator).  Fails if `offset` is past the end of `buf`, there is no
/// terminator, or the string is not valid UTF-8.
pub fn read_cstring(buf: &[u8], offset: usize) -> PgResult<(&str, usize)> {
    let mut r = MsgReader::new(buf.get(offset..).unwrap_or(&[]), "string");
    if offset > buf.len() {
        return Err(r.error("offset past the end of the message"));
    }
    let s = r.read_cstr()?;
    Ok((s, s.len() + 1))
}

/// Bounds-checked, fallible reader over the body of one backend message.
///
/// Every read fails with [`PgError::Protocol`] instead of panicking when the
/// body is shorter than the message claims, so a malformed or hostile server
/// message can never crash the client.
#[derive(Debug, Clone)]
pub struct MsgReader<'a> {
    buf: &'a [u8],
    pos: usize,
    what: &'static str,
}

impl<'a> MsgReader<'a> {
    /// Read `buf`, naming the message `what` in error messages.
    #[inline]
    pub fn new(buf: &'a [u8], what: &'static str) -> Self {
        Self { buf, pos: 0, what }
    }

    /// Number of unread bytes.
    #[inline]
    pub fn remaining(&self) -> usize {
        self.buf.len() - self.pos
    }

    /// A protocol error describing a malformed message of this kind.
    #[cold]
    pub fn error(&self, detail: &str) -> PgError {
        PgError::Protocol(format!("malformed {} message: {}", self.what, detail))
    }

    /// Read the next `n` bytes.
    #[inline]
    pub fn read_bytes(&mut self, n: usize) -> PgResult<&'a [u8]> {
        if n > self.remaining() {
            return Err(self.error("unexpected end of message"));
        }
        let bytes = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(bytes)
    }

    #[inline]
    fn read_array<const N: usize>(&mut self) -> PgResult<[u8; N]> {
        let bytes = self.read_bytes(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(bytes);
        Ok(out)
    }

    /// Read one byte.
    #[inline]
    pub fn read_u8(&mut self) -> PgResult<u8> {
        Ok(self.read_array::<1>()?[0])
    }

    /// Read a big-endian Int16.
    #[inline]
    pub fn read_i16(&mut self) -> PgResult<i16> {
        Ok(i16::from_be_bytes(self.read_array()?))
    }

    /// Read a big-endian Int32.
    #[inline]
    pub fn read_i32(&mut self) -> PgResult<i32> {
        Ok(i32::from_be_bytes(self.read_array()?))
    }

    /// Read a big-endian UInt32.
    #[inline]
    pub fn read_u32(&mut self) -> PgResult<u32> {
        Ok(u32::from_be_bytes(self.read_array()?))
    }

    /// Read a NUL-terminated byte string (without the terminator).
    pub fn read_cstr_bytes(&mut self) -> PgResult<&'a [u8]> {
        let rest = &self.buf[self.pos..];
        let len = rest
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| self.error("string is not NUL-terminated"))?;
        self.pos += len + 1;
        Ok(&rest[..len])
    }

    /// Read a NUL-terminated UTF-8 string (without the terminator).
    pub fn read_cstr(&mut self) -> PgResult<&'a str> {
        let bytes = self.read_cstr_bytes()?;
        std::str::from_utf8(bytes).map_err(|_| self.error("string is not valid UTF-8"))
    }

    /// Read an Int16 element count that must be non-negative and leave room
    /// for at least `min_elem_size` bytes per element, so the caller can
    /// allocate `count` elements without trusting the sender.
    pub fn read_count(&mut self, min_elem_size: usize) -> PgResult<usize> {
        let count = self.read_i16()?;
        let count =
            usize::try_from(count).map_err(|_| self.error(&format!("negative count {}", count)))?;
        if count.saturating_mul(min_elem_size) > self.remaining() {
            return Err(self.error(&format!(
                "count {} does not fit in the remaining {} bytes",
                count,
                self.remaining()
            )));
        }
        Ok(count)
    }

    /// Fail unless every byte has been consumed.
    pub fn finish(&self) -> PgResult<()> {
        if self.remaining() != 0 {
            return Err(self.error(&format!("{} unexpected trailing bytes", self.remaining())));
        }
        Ok(())
    }
}

/// Parse an ErrorResponse or NoticeResponse message body.
/// Returns a list of (field_type, value) pairs.
///
/// Best effort and infallible, so that a server error is always reported:
/// parsing stops at the terminator or the end of the body, a final field
/// without a NUL terminator runs to the end of the body, and invalid UTF-8
/// is replaced (U+FFFD).
pub fn parse_error_fields(body: &[u8]) -> Vec<(u8, String)> {
    let mut fields = Vec::new();
    let mut rest = body;
    while let Some((&field_type, tail)) = rest.split_first() {
        if field_type == 0 {
            break;
        }
        let len = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
        fields.push((
            field_type,
            String::from_utf8_lossy(&tail[..len]).into_owned(),
        ));
        rest = tail.get(len + 1..).unwrap_or(&[]);
    }
    fields
}

/// Minimum encoded size of one RowDescription field: an empty name (its
/// NUL) plus the 18 bytes of fixed-size attributes.
const ROW_DESCRIPTION_FIELD_MIN: usize = 1 + 4 + 2 + 4 + 2 + 4 + 2;

/// Parse a RowDescription message body into column descriptors.
///
/// Fails on a negative or impossible field count, a truncated field, a
/// non-UTF-8 column name, an unknown format code or trailing bytes.
pub fn parse_row_description(body: &[u8]) -> PgResult<Vec<ColumnDesc>> {
    let mut r = MsgReader::new(body, "RowDescription");
    let num_fields = r.read_count(ROW_DESCRIPTION_FIELD_MIN)?;
    let mut columns = Vec::with_capacity(num_fields);
    for _ in 0..num_fields {
        let name = r.read_cstr()?;
        let table_oid = r.read_u32()?;
        let col_attr = r.read_i16()?;
        let type_oid = r.read_u32()?;
        let type_size = r.read_i16()?;
        let type_modifier = r.read_i32()?;
        let format_code = match r.read_i16()? {
            0 => FormatCode::Text,
            1 => FormatCode::Binary,
            other => return Err(r.error(&format!("unknown format code {}", other))),
        };
        columns.push(ColumnDesc {
            name: name.to_string(),
            table_oid,
            col_attr,
            type_oid,
            type_size,
            type_modifier,
            format_code,
        });
    }
    r.finish()?;
    Ok(columns)
}

/// Call `f` with each column value of a DataRow message body, in order
/// (`None` = SQL NULL), after checking the column count against `expected`
/// (when given).
///
/// Returns the column count.  Fails on a negative count, a count different
/// from `expected`, a value length below -1 or past the end of the body, or
/// trailing bytes.
#[inline]
pub fn for_each_data_row_value<'a>(
    body: &'a [u8],
    expected: Option<usize>,
    mut f: impl FnMut(Option<&'a [u8]>),
) -> PgResult<usize> {
    let mut r = MsgReader::new(body, "DataRow");
    // Every value carries at least its 4-byte length.
    let num_columns = r.read_count(4)?;
    if let Some(expected) = expected
        && num_columns != expected
    {
        return Err(r.error(&format!(
            "{} values for {} described columns",
            num_columns, expected
        )));
    }
    for _ in 0..num_columns {
        let len = r.read_i32()?;
        if len == -1 {
            f(None);
        } else {
            let len = usize::try_from(len)
                .map_err(|_| r.error(&format!("invalid value length {}", len)))?;
            f(Some(r.read_bytes(len)?));
        }
    }
    r.finish()?;
    Ok(num_columns)
}

/// Parse a DataRow message body. Returns column byte slices.
/// Each column is Option<&[u8]> where None = SQL NULL.
///
/// Fails on a malformed body (see [`for_each_data_row_value`]).
pub fn parse_data_row(body: &[u8]) -> PgResult<Vec<Option<&[u8]>>> {
    let mut columns = Vec::new();
    for_each_data_row_value(body, None, |v| columns.push(v))?;
    Ok(columns)
}

/// Parse a ParameterStatus message body: `(name, value)`.
pub fn parse_parameter_status(body: &[u8]) -> PgResult<(&str, &str)> {
    let mut r = MsgReader::new(body, "ParameterStatus");
    let name = r.read_cstr()?;
    let value = r.read_cstr()?;
    r.finish()?;
    Ok((name, value))
}

/// Parse a NotificationResponse message body: `(process_id, channel, payload)`.
pub fn parse_notification(body: &[u8]) -> PgResult<(i32, &str, &str)> {
    let mut r = MsgReader::new(body, "NotificationResponse");
    let process_id = r.read_i32()?;
    let channel = r.read_cstr()?;
    let payload = r.read_cstr()?;
    r.finish()?;
    Ok((process_id, channel, payload))
}

/// Parse a CommandComplete message body: the command tag.
pub fn parse_command_complete(body: &[u8]) -> PgResult<&str> {
    let mut r = MsgReader::new(body, "CommandComplete");
    let tag = r.read_cstr()?;
    r.finish()?;
    Ok(tag)
}

/// Parse a ReadyForQuery message body: the transaction status indicator.
pub fn parse_ready_for_query(body: &[u8]) -> PgResult<TransactionStatus> {
    let mut r = MsgReader::new(body, "ReadyForQuery");
    let status = match r.read_u8()? {
        b'I' => TransactionStatus::Idle,
        b'T' => TransactionStatus::InTransaction,
        b'E' => TransactionStatus::Failed,
        other => {
            return Err(r.error(&format!("unknown transaction status 0x{:02x}", other)));
        }
    };
    r.finish()?;
    Ok(status)
}

/// Parse a BackendKeyData message body (protocol 3.0): `(process_id, secret_key)`.
pub fn parse_backend_key_data(body: &[u8]) -> PgResult<(i32, i32)> {
    let mut r = MsgReader::new(body, "BackendKeyData");
    let process_id = r.read_i32()?;
    let secret_key = r.read_i32()?;
    r.finish()?;
    Ok((process_id, secret_key))
}

/// Parse a CopyInResponse / CopyOutResponse body: the overall format
/// (0 = text, 1 = binary) and the per-column format codes.
pub fn parse_copy_response(body: &[u8]) -> PgResult<(u8, Vec<i16>)> {
    let mut r = MsgReader::new(body, "CopyResponse");
    let format = r.read_u8()?;
    if format > 1 {
        return Err(r.error(&format!("unknown COPY format {}", format)));
    }
    let n = r.read_count(2)?;
    let mut formats = Vec::with_capacity(n);
    for _ in 0..n {
        formats.push(r.read_i16()?);
    }
    r.finish()?;
    Ok((format, formats))
}

/// A column descriptor from RowDescription.
#[derive(Debug, Clone)]
pub struct ColumnDesc {
    pub name: String,
    pub table_oid: u32,
    pub col_attr: i16,
    pub type_oid: u32,
    pub type_size: i16,
    pub type_modifier: i32,
    pub format_code: FormatCode,
}

// ─── Helper Functions ──────────────────────────────────────────

fn put_i32(buf: &mut [u8], offset: usize, value: i32) {
    let bytes = value.to_be_bytes();
    buf[offset..offset + 4].copy_from_slice(&bytes);
}

fn put_i16(buf: &mut [u8], offset: usize, value: i16) {
    let bytes = value.to_be_bytes();
    buf[offset..offset + 2].copy_from_slice(&bytes);
}

fn put_cstring(buf: &mut [u8], offset: usize, s: &str) -> usize {
    let bytes = s.as_bytes();
    buf[offset..offset + bytes.len()].copy_from_slice(bytes);
    buf[offset + bytes.len()] = 0;
    bytes.len() + 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::PgError;
    use crate::protocol::{BackendTag, CloseTarget, DescribeTarget, FormatCode};

    #[test]
    fn test_startup_encoding() {
        let mut buf = [0u8; 256];
        let n = encode_startup(&mut buf, "postgres", "mydb", &[]);
        assert!(n > 0);
        // Check protocol version at offset 4
        assert_eq!(read_i32(&buf, 4), 196608);
    }

    #[test]
    fn test_query_encoding() {
        let mut buf = [0u8; 256];
        let n = encode_query(&mut buf, "SELECT 1");
        assert_eq!(buf[0], b'Q');
        assert!(n > 5);
    }

    #[test]
    fn test_sync_encoding() {
        let mut buf = [0u8; 8];
        let n = encode_sync(&mut buf);
        assert_eq!(n, 5);
        assert_eq!(buf[0], b'S');
    }

    #[test]
    fn test_message_complete() {
        // tag(1) + length(4) = 5 bytes minimum
        let msg = [b'Z', 0, 0, 0, 5, b'I'];
        assert_eq!(message_complete(&msg).unwrap(), Some(6));
        assert_eq!(message_complete(&msg[..4]).unwrap(), None); // incomplete
    }

    #[test]
    fn test_message_complete_rejects_oversized() {
        // Length field = MAX_MESSAGE_SIZE + 1 → should return Err(BufferOverflow)
        let huge_len = (MAX_MESSAGE_SIZE + 1) as u32;
        let mut msg = [0u8; 6];
        msg[0] = b'D';
        msg[1..5].copy_from_slice(&huge_len.to_be_bytes());
        assert!(matches!(
            message_complete(&msg),
            Err(PgError::BufferOverflow)
        ));
    }

    #[test]
    fn test_copy_fail_encoding() {
        let mut buf = [0u8; 256];
        let n = encode_copy_fail(&mut buf, "abort test");
        assert_eq!(buf[0], b'f');
        // length = 4 + len("abort test") + 1 = 15
        assert_eq!(read_i32(&buf, 1), 15);
        assert_eq!(n, 1 + 15); // tag + length-included body
    }

    // ─── Extended Query Protocol Encoding ────────────────────────────────────

    #[test]
    fn test_parse_encoding_tag_and_name() {
        let mut buf = [0u8; 256];
        let n = encode_parse(&mut buf, "s0", "SELECT $1", &[23]); // 23 = INT4 OID
        assert!(n > 0);
        assert_eq!(buf[0], b'P');
        // cstring "s0\0SELECT $1\0" + i16(1) + i32(23)
        // length = 4 + 3 + 10 + 2 + 4 = 23
        let length = read_i32(&buf, 1);
        assert_eq!(length as usize, n - 1); // length field excludes the tag byte
        assert!(n < 256, "shouldn't exceed buffer");
    }

    #[test]
    fn test_parse_encoding_anonymous_no_oids() {
        let mut buf = [0u8; 128];
        let n = encode_parse(&mut buf, "", "SELECT 1", &[]);
        assert_eq!(buf[0], b'P');
        assert!(n > 5);
    }

    #[test]
    fn test_bind_encoding_no_params() {
        let mut buf = [0u8; 256];
        let n = encode_bind(&mut buf, "", "s0", &[], &[], &[1]); // binary results
        assert_eq!(buf[0], b'B');
        let length = read_i32(&buf, 1) as usize;
        assert_eq!(length, n - 1);
        // result format count should be 1
        // find it: after portal(""\0) + stmt("s0\0") + param_format_count(i16) + param_count(i16)
        // = 1 + 3 + 2 + 2 = 8 bytes after tag+length
        let result_format_count = read_i16(&buf, 1 + 4 + 1 + 3 + 2 + 2);
        assert_eq!(result_format_count, 1);
    }

    #[test]
    fn test_bind_encoding_null_param() {
        let mut buf = [0u8; 256];
        let n = encode_bind(&mut buf, "", "s0", &[0], &[None], &[]);
        assert_eq!(buf[0], b'B');
        assert!(n > 5);
        // The NULL param should encode -1 as i32
        // Layout: tag(1) + len(4) + portal(""\0=1) + stmt("s0\0"=3)
        //       + param_fmt_cnt(2) + 1 fmt_code(2) + param_val_cnt(2) = 15
        let null_marker = read_i32(&buf, 15);
        assert_eq!(null_marker, -1, "NULL param must encode as -1");
    }

    #[test]
    fn test_bind_encoding_with_text_param() {
        let mut buf = [0u8; 256];
        let value = b"hello";
        let n = encode_bind(&mut buf, "", "s0", &[0], &[Some(value)], &[]);
        assert_eq!(buf[0], b'B');
        assert!(n > 5);
    }

    #[test]
    fn test_execute_encoding() {
        let mut buf = [0u8; 64];
        let n = encode_execute(&mut buf, "", 0); // unlimited rows
        assert_eq!(buf[0], b'E');
        let length = read_i32(&buf, 1) as usize;
        assert_eq!(length, n - 1);
        // max_rows = 0 is at the end
        let max_rows = read_i32(&buf, n - 4);
        assert_eq!(max_rows, 0);
    }

    #[test]
    fn test_execute_encoding_with_max_rows() {
        let mut buf = [0u8; 64];
        let n = encode_execute(&mut buf, "", 100);
        assert_eq!(buf[0], b'E');
        let max_rows = read_i32(&buf, n - 4);
        assert_eq!(max_rows, 100);
    }

    #[test]
    fn test_describe_statement_encoding() {
        let mut buf = [0u8; 64];
        let n = encode_describe(&mut buf, DescribeTarget::Statement, "s0");
        assert_eq!(buf[0], b'D');
        let length = read_i32(&buf, 1) as usize;
        assert_eq!(length, n - 1);
        // Target byte: 'S' for Statement
        assert_eq!(buf[5], b'S');
        // Statement name 's0\0' starts at offset 6
        assert_eq!(&buf[6..9], b"s0\0");
    }

    #[test]
    fn test_describe_portal_encoding() {
        let mut buf = [0u8; 64];
        let n = encode_describe(&mut buf, DescribeTarget::Portal, "myportal");
        assert_eq!(buf[0], b'D');
        assert_eq!(buf[5], b'P');
        assert!(n > 5);
    }

    #[test]
    fn test_close_statement_encoding() {
        let mut buf = [0u8; 64];
        let n = encode_close(&mut buf, CloseTarget::Statement, "s7");
        assert_eq!(buf[0], b'C');
        let length = read_i32(&buf, 1) as usize;
        assert_eq!(length, n - 1);
        assert_eq!(buf[5], b'S');
        assert_eq!(&buf[6..9], b"s7\0");
    }

    #[test]
    fn test_close_portal_encoding() {
        let mut buf = [0u8; 64];
        let n = encode_close(&mut buf, CloseTarget::Portal, "");
        assert_eq!(buf[0], b'C');
        assert_eq!(buf[5], b'P');
        assert!(n > 0);
    }

    #[test]
    fn test_terminate_encoding() {
        let mut buf = [0u8; 8];
        let n = encode_terminate(&mut buf);
        assert_eq!(n, 5);
        assert_eq!(buf[0], b'X');
        assert_eq!(read_i32(&buf, 1), 4);
    }

    #[test]
    fn test_flush_encoding() {
        let mut buf = [0u8; 8];
        let n = encode_flush(&mut buf);
        assert_eq!(n, 5);
        assert_eq!(buf[0], b'H');
        assert_eq!(read_i32(&buf, 1), 4);
    }

    #[test]
    fn test_copy_data_encoding() {
        let mut buf = [0u8; 64];
        let data = b"col1\tcol2\n";
        let n = encode_copy_data(&mut buf, data);
        assert_eq!(buf[0], b'd');
        let length = read_i32(&buf, 1) as usize;
        assert_eq!(length, 4 + data.len());
        assert_eq!(n, 1 + length);
        assert_eq!(&buf[5..5 + data.len()], data);
    }

    #[test]
    fn test_copy_done_encoding() {
        let mut buf = [0u8; 8];
        let n = encode_copy_done(&mut buf);
        assert_eq!(n, 5);
        assert_eq!(buf[0], b'c');
        assert_eq!(read_i32(&buf, 1), 4);
    }

    // ─── Decoding ─────────────────────────────────────────────────────────────

    #[test]
    fn test_decode_header_basic() {
        let msg = [b'Z', 0, 0, 0, 5, b'I']; // ReadyForQuery
        let hdr = decode_header(&msg).unwrap();
        assert_eq!(hdr.tag, BackendTag::ReadyForQuery);
        assert_eq!(hdr.length, 5);
    }

    #[test]
    fn test_decode_header_too_short() {
        let msg = [b'Z', 0, 0]; // only 3 bytes
        assert!(decode_header(&msg).is_none());
    }

    #[test]
    fn test_message_complete_exact_size() {
        // tag(1) + len(4) = 5-byte header, body = 1 byte → total = 6
        let msg = [b'Z', 0, 0, 0, 5, b'I'];
        assert_eq!(message_complete(&msg).unwrap(), Some(6));
    }

    #[test]
    fn test_message_complete_one_byte_short() {
        let msg = [b'Z', 0, 0, 0, 5]; // header says 5 bytes body, but we only have 4 (no body)
        assert_eq!(message_complete(&msg).unwrap(), None);
    }

    #[test]
    fn test_message_complete_needs_exactly_5_bytes() {
        // 4 bytes → None
        assert_eq!(message_complete(&[b'Z', 0, 0, 0]).unwrap(), None);
        // 5 bytes with length=4 (empty body) → Some(5)
        let msg = [b'C', 0, 0, 0, 4]; // CommandComplete with no text
        assert_eq!(message_complete(&msg).unwrap(), Some(5));
    }

    #[test]
    fn test_message_complete_large_but_valid_payload() {
        // Build a 10-byte payload message
        let payload = [0u8; 10];
        let mut msg = vec![b'D', 0, 0, 0, 14]; // length = 4 + 10 = 14
        msg.extend_from_slice(&payload);
        assert_eq!(message_complete(&msg).unwrap(), Some(15)); // 1 + 14
    }

    #[test]
    fn test_parse_data_row_all_non_null() {
        // DataRow with 2 columns: "hello" and "42"
        // Format: i16(num_cols) | i32(len1) bytes1 | i32(len2) bytes2
        let mut body = vec![];
        body.extend_from_slice(&2i16.to_be_bytes()); // 2 columns
        body.extend_from_slice(&5i32.to_be_bytes()); // col0 len = 5
        body.extend_from_slice(b"hello");
        body.extend_from_slice(&2i32.to_be_bytes()); // col1 len = 2
        body.extend_from_slice(b"42");
        let cols = parse_data_row(&body).unwrap();
        assert_eq!(cols.len(), 2);
        assert_eq!(cols[0], Some(b"hello" as &[u8]));
        assert_eq!(cols[1], Some(b"42" as &[u8]));
    }

    #[test]
    fn test_parse_data_row_with_null() {
        // DataRow with 2 columns: NULL and "value"
        let mut body = vec![];
        body.extend_from_slice(&2i16.to_be_bytes());
        body.extend_from_slice(&(-1i32).to_be_bytes()); // NULL
        body.extend_from_slice(&5i32.to_be_bytes());
        body.extend_from_slice(b"value");
        let cols = parse_data_row(&body).unwrap();
        assert_eq!(cols.len(), 2);
        assert_eq!(cols[0], None);
        assert_eq!(cols[1], Some(b"value" as &[u8]));
    }

    #[test]
    fn test_parse_data_row_empty_row() {
        let mut body = vec![];
        body.extend_from_slice(&0i16.to_be_bytes()); // 0 columns
        let cols = parse_data_row(&body).unwrap();
        assert_eq!(cols.len(), 0);
    }

    #[test]
    fn test_parse_row_description_single_column() {
        // Build a RowDescription body for 1 column "id" INT4 (OID=23, size=4)
        let mut body = vec![];
        body.extend_from_slice(&1i16.to_be_bytes()); // num_fields = 1
        body.extend_from_slice(b"id\0"); // name + null terminator
        body.extend_from_slice(&0i32.to_be_bytes()); // table_oid = 0
        body.extend_from_slice(&0i16.to_be_bytes()); // col_attr = 0
        body.extend_from_slice(&23i32.to_be_bytes()); // type_oid = INT4
        body.extend_from_slice(&4i16.to_be_bytes()); // type_size = 4
        body.extend_from_slice(&(-1i32).to_be_bytes()); // type_modifier = -1
        body.extend_from_slice(&0i16.to_be_bytes()); // format_code = text
        let cols = parse_row_description(&body).unwrap();
        assert_eq!(cols.len(), 1);
        assert_eq!(cols[0].name, "id");
        assert_eq!(cols[0].type_oid, 23);
        assert_eq!(cols[0].type_size, 4);
        assert!(matches!(cols[0].format_code, FormatCode::Text));
    }

    #[test]
    fn test_parse_row_description_binary_format() {
        let mut body = vec![];
        body.extend_from_slice(&1i16.to_be_bytes());
        body.extend_from_slice(b"score\0");
        body.extend_from_slice(&0i32.to_be_bytes());
        body.extend_from_slice(&0i16.to_be_bytes());
        body.extend_from_slice(&701i32.to_be_bytes()); // FLOAT8 OID
        body.extend_from_slice(&8i16.to_be_bytes());
        body.extend_from_slice(&(-1i32).to_be_bytes());
        body.extend_from_slice(&1i16.to_be_bytes()); // format = binary
        let cols = parse_row_description(&body).unwrap();
        assert_eq!(cols.len(), 1);
        assert_eq!(cols[0].name, "score");
        assert!(matches!(cols[0].format_code, FormatCode::Binary));
    }

    #[test]
    fn test_parse_error_fields_basic() {
        // Severity='S', Code='C', Message='M', terminator='\0'
        let mut body = vec![];
        body.push(b'S');
        body.extend_from_slice(b"ERROR\0");
        body.push(b'C');
        body.extend_from_slice(b"42601\0");
        body.push(b'M');
        body.extend_from_slice(b"syntax error\0");
        body.push(0); // terminator
        let fields = parse_error_fields(&body);
        assert_eq!(fields.len(), 3);
        assert_eq!(fields[0], (b'S', "ERROR".to_string()));
        assert_eq!(fields[1], (b'C', "42601".to_string()));
        assert_eq!(fields[2], (b'M', "syntax error".to_string()));
    }

    #[test]
    fn test_parse_error_fields_empty() {
        let body = [0u8]; // just the terminator
        let fields = parse_error_fields(&body);
        assert!(fields.is_empty());
    }

    // ─── Helper read functions ────────────────────────────────────────────────

    #[test]
    fn test_read_i32_big_endian() {
        let buf = [0x00, 0x01, 0x86, 0xA0u8]; // 100000
        assert_eq!(read_i32(&buf, 0), 100_000);
    }

    #[test]
    fn test_read_i32_negative() {
        let buf = (-1i32).to_be_bytes();
        assert_eq!(read_i32(&buf, 0), -1);
    }

    #[test]
    fn test_read_i16() {
        let buf = [0x01, 0x00u8]; // 256
        assert_eq!(read_i16(&buf, 0), 256);
    }

    #[test]
    fn test_read_u32() {
        let buf = 0xFF_FF_FF_FFu32.to_be_bytes();
        assert_eq!(read_u32(&buf, 0), 0xFF_FF_FF_FF);
    }

    #[test]
    fn test_read_cstring_normal() {
        let buf = b"hello\0world";
        let (s, consumed) = read_cstring(buf, 0).unwrap();
        assert_eq!(s, "hello");
        assert_eq!(consumed, 6); // 5 chars + null
    }

    #[test]
    fn test_read_cstring_empty() {
        let buf = b"\0rest";
        let (s, consumed) = read_cstring(buf, 0).unwrap();
        assert_eq!(s, "");
        assert_eq!(consumed, 1);
    }

    #[test]
    fn test_read_cstring_with_offset() {
        let buf = b"skip\0name\0";
        let (s, consumed) = read_cstring(buf, 5).unwrap();
        assert_eq!(s, "name");
        assert_eq!(consumed, 5); // 4 chars + null
    }

    // ─── Malformed lengths ────────────────────────────────────────────────────

    #[test]
    fn test_message_complete_rejects_length_below_four() {
        // The length field includes itself, so anything below 4 is corrupt —
        // accepting it made callers slice `buf[5..msg_len]` with msg_len < 5.
        for len in 0u32..4 {
            let mut msg = vec![b'C'];
            msg.extend_from_slice(&len.to_be_bytes());
            msg.extend_from_slice(&[0u8; 8]);
            assert!(
                matches!(message_complete(&msg), Err(PgError::Protocol(_))),
                "length {} must be rejected",
                len
            );
        }
    }

    // ─── Exact encoded sizes ──────────────────────────────────────────────────

    #[test]
    fn test_len_functions_match_encoders() {
        let mut buf = vec![0u8; 4096];
        let sql = "SELECT $1::text, 'é'";

        assert_eq!(encode_query(&mut buf, sql), query_len(sql));
        assert_eq!(encode_query(&mut buf, ""), query_len(""));
        assert_eq!(
            encode_parse(&mut buf, "s12", sql, &[23, 25]),
            parse_len("s12", sql, 2)
        );
        assert_eq!(
            encode_describe(&mut buf, DescribeTarget::Statement, "s12"),
            describe_len("s12")
        );
        assert_eq!(encode_execute(&mut buf, "p3", 10), execute_len("p3"));
        assert_eq!(
            encode_close(&mut buf, CloseTarget::Portal, "p3"),
            close_len("p3")
        );
        assert_eq!(encode_copy_data(&mut buf, b"a\tb\n"), copy_data_len(4));
        assert_eq!(encode_copy_fail(&mut buf, "nope"), copy_fail_len("nope"));
        assert_eq!(encode_password(&mut buf, "pw"), password_len("pw"));
        assert_eq!(
            encode_sasl_initial(&mut buf, "SCRAM-SHA-256", b"n,,n=,r=abc"),
            sasl_initial_len("SCRAM-SHA-256", 11)
        );
        assert_eq!(
            encode_sasl_response(&mut buf, b"c=biws"),
            sasl_response_len(6)
        );
        let params = [("application_name", "chopin")];
        assert_eq!(
            encode_startup(&mut buf, "user", "db", &params),
            startup_len("user", "db", &params)
        );
        assert_eq!(encode_sync(&mut buf), SIMPLE_MESSAGE_LEN);
        assert_eq!(encode_flush(&mut buf), SIMPLE_MESSAGE_LEN);
        let values: [Option<&[u8]>; 3] = [Some(b"abc"), None, Some(b"")];
        assert_eq!(
            encode_bind(&mut buf, "p", "s1", &[0, 1, 0], &values, &[1]),
            bind_len("p", "s1", 3, &values, 1)
        );
    }

    #[test]
    fn test_check_frontend_message_len() {
        assert!(check_frontend_message_len(5).is_ok());
        assert!(check_frontend_message_len(i32::MAX as usize + 1).is_ok());
        assert!(matches!(
            check_frontend_message_len(i32::MAX as usize + 2),
            Err(PgError::Protocol(_))
        ));
    }

    // ─── encode_bind_values ───────────────────────────────────────────────────

    fn sample_values() -> Vec<PgValue> {
        vec![
            PgValue::Int4(42),
            PgValue::Null,
            PgValue::Text("hello".to_string()),
            PgValue::Bytes(vec![0, 1, 2, 255]),
            PgValue::Bool(true),
            PgValue::Int8(-7),
            PgValue::Float8(1.5),
            PgValue::Numeric("12.50".to_string()),
            PgValue::Jsonb(b"{}".to_vec()),
            PgValue::Array(vec![PgValue::Int4(1), PgValue::Null]),
        ]
    }

    #[test]
    fn test_encode_bind_values_matches_encode_bind() {
        let values = sample_values();
        let formats: Vec<i16> = values
            .iter()
            .map(|v| i16::from(v.prefers_binary()))
            .collect();
        let encoded: Vec<Option<Vec<u8>>> = values
            .iter()
            .map(|v| {
                if v.prefers_binary() {
                    v.to_binary_bytes()
                } else {
                    v.to_text_bytes()
                }
            })
            .collect();
        let refs: Vec<Option<&[u8]>> = encoded.iter().map(|v| v.as_deref()).collect();

        let mut expected = vec![0u8; 1024];
        let n = encode_bind(&mut expected, "portal", "s9", &formats, &refs, &[1]);
        expected.truncate(n);

        // Start from a tiny buffer at a non-zero offset: the encoder must
        // grow it and leave the prefix untouched.
        let mut buf = vec![7u8; 3];
        let written = encode_bind_values(&mut buf, 3, "portal", "s9", &values, &[1]).unwrap();
        assert_eq!(written, n);
        assert_eq!(&buf[..3], &[7, 7, 7]);
        assert_eq!(&buf[3..3 + written], &expected[..]);
    }

    #[test]
    fn test_encode_bind_values_large_params_no_panic() {
        let big_text = "x".repeat(100_000);
        let big_bytes = vec![0xABu8; 300_000];
        let values = vec![
            PgValue::Text(big_text.clone()),
            PgValue::Bytes(big_bytes.clone()),
            PgValue::Null,
        ];
        let mut buf = vec![0u8; 64];
        let n = encode_bind_values(&mut buf, 0, "", "s0", &values, &[1]).unwrap();
        assert_eq!(buf[0], b'B');
        assert_eq!(read_i32(&buf, 1) as usize, n - 1);
        let refs: [Option<&[u8]>; 3] = [Some(big_text.as_bytes()), Some(&big_bytes), None];
        assert_eq!(n, bind_len("", "s0", 3, &refs, 1));
    }

    #[test]
    fn test_encode_bind_values_too_many_params_is_error() {
        let values = vec![PgValue::Int4(1); MAX_BIND_PARAMS + 1];
        let mut buf = Vec::new();
        assert!(matches!(
            encode_bind_values(&mut buf, 0, "", "s0", &values, &[1]),
            Err(PgError::Protocol(_))
        ));
    }

    #[test]
    fn test_encode_bind_values_max_params_count_encoding() {
        // 40_000 parameters: the Int16 count must carry the unsigned value.
        let values = vec![PgValue::Null; 40_000];
        let mut buf = Vec::new();
        encode_bind_values(&mut buf, 0, "", "", &values, &[]).unwrap();
        // tag(1) + len(4) + portal(1) + stmt(1) = 7
        assert_eq!(u16::from_be_bytes([buf[7], buf[8]]), 40_000);
    }

    #[test]
    fn test_ensure_buf_len_grows() {
        let mut buf = vec![1u8; 4];
        ensure_buf_len(&mut buf, 3);
        assert_eq!(buf.len(), 4);
        ensure_buf_len(&mut buf, 5);
        assert_eq!(buf.len(), 8);
        ensure_buf_len(&mut buf, 100);
        assert_eq!(buf.len(), 100);
        assert_eq!(&buf[..4], &[1, 1, 1, 1]);
    }

    #[test]
    fn test_encode_parse_oids_matches_encode_parse() {
        let mut a = vec![0u8; 128];
        let mut b = vec![0u8; 128];
        let n = encode_parse(&mut a, "s1", "SELECT $1, $2", &[23, 20]);
        let m = encode_parse_oids(&mut b, "s1", "SELECT $1, $2", &[23, 20]);
        assert_eq!(n, m);
        assert_eq!(a[..n], b[..m]);
        assert_eq!(n, parse_len("s1", "SELECT $1, $2", 2));
    }

    // ─── Malformed backend messages ───────────────────────────────────────────

    fn row_description_body() -> Vec<u8> {
        let mut body = vec![];
        body.extend_from_slice(&2i16.to_be_bytes());
        for (name, oid, fmt) in [(&b"id"[..], 23u32, 0i16), (&b"n\xc3\xa9"[..], 25, 1)] {
            body.extend_from_slice(name);
            body.push(0);
            body.extend_from_slice(&16384u32.to_be_bytes());
            body.extend_from_slice(&1i16.to_be_bytes());
            body.extend_from_slice(&oid.to_be_bytes());
            body.extend_from_slice(&(-1i16).to_be_bytes());
            body.extend_from_slice(&(-1i32).to_be_bytes());
            body.extend_from_slice(&fmt.to_be_bytes());
        }
        body
    }

    fn data_row_body() -> Vec<u8> {
        let mut body = vec![];
        body.extend_from_slice(&3i16.to_be_bytes());
        body.extend_from_slice(&4i32.to_be_bytes());
        body.extend_from_slice(&42i32.to_be_bytes());
        body.extend_from_slice(&(-1i32).to_be_bytes());
        body.extend_from_slice(&3i32.to_be_bytes());
        body.extend_from_slice(b"abc");
        body
    }

    #[test]
    fn test_parse_data_row_rejects_malformed_bodies() {
        // Empty body, negative count, value past the end, short body.
        assert!(parse_data_row(&[]).is_err());
        assert!(parse_data_row(&(-1i16).to_be_bytes()).is_err());
        let mut b = 1i16.to_be_bytes().to_vec();
        b.extend_from_slice(&100i32.to_be_bytes());
        b.extend_from_slice(b"abc");
        assert!(parse_data_row(&b).is_err());
        let mut b = 3i16.to_be_bytes().to_vec();
        b.extend_from_slice(&1i32.to_be_bytes());
        b.push(b'x');
        assert!(parse_data_row(&b).is_err());
        // Length below -1 and trailing garbage.
        let mut b = 1i16.to_be_bytes().to_vec();
        b.extend_from_slice(&(-2i32).to_be_bytes());
        assert!(parse_data_row(&b).is_err());
        let mut b = data_row_body();
        b.push(0);
        assert!(parse_data_row(&b).is_err());
        // Column-count check.
        let body = data_row_body();
        assert_eq!(for_each_data_row_value(&body, Some(3), |_| {}).unwrap(), 3);
        assert!(for_each_data_row_value(&body, Some(2), |_| {}).is_err());
    }

    #[test]
    fn test_parse_row_description_rejects_malformed_bodies() {
        assert!(parse_row_description(&[]).is_err());
        assert!(parse_row_description(&(-1i16).to_be_bytes()).is_err());
        // Truncated field.
        let mut b = 1i16.to_be_bytes().to_vec();
        b.extend_from_slice(b"id\0");
        b.extend_from_slice(&[0, 0, 0]);
        assert!(parse_row_description(&b).is_err());
        // Non-UTF-8 name is an error, not an empty name.
        let mut b = 1i16.to_be_bytes().to_vec();
        b.extend_from_slice(b"\xff\xfe\0");
        b.extend_from_slice(&[0u8; 18]);
        assert!(parse_row_description(&b).is_err());
        // Unknown format code.
        let mut b = row_description_body();
        let last = b.len() - 1;
        b[last] = 7;
        assert!(parse_row_description(&b).is_err());
        // The valid body parses, including a multibyte name.
        let cols = parse_row_description(&row_description_body()).unwrap();
        assert_eq!(cols[1].name, "né");
        assert_eq!(cols[1].format_code, FormatCode::Binary);
    }

    #[test]
    fn test_read_cstring_requires_terminator_and_utf8() {
        assert!(read_cstring(b"abc", 0).is_err());
        assert!(read_cstring(b"abc\0", 5).is_err());
        assert!(read_cstring(b"\xff\0", 0).is_err());
        assert_eq!(read_cstring(b"abc\0", 4).ok(), None);
    }

    #[test]
    fn test_parse_error_fields_without_terminators() {
        let fields = parse_error_fields(b"SERROR\0Mtrunc");
        assert_eq!(
            fields,
            vec![(b'S', "ERROR".to_string()), (b'M', "trunc".to_string())]
        );
        let fields = parse_error_fields(b"M\xffbad\0\0");
        assert_eq!(fields[0].1, "\u{fffd}bad");
    }

    #[test]
    fn test_small_message_parsers() {
        assert_eq!(
            parse_parameter_status(b"TimeZone\0UTC\0").unwrap(),
            ("TimeZone", "UTC")
        );
        assert!(parse_parameter_status(b"TimeZone\0UTC").is_err());
        let mut n = 7i32.to_be_bytes().to_vec();
        n.extend_from_slice(b"ch\0pay\0");
        assert_eq!(parse_notification(&n).unwrap(), (7, "ch", "pay"));
        assert!(parse_notification(&n[..3]).is_err());
        assert_eq!(
            parse_command_complete(b"INSERT 0 1\0").unwrap(),
            "INSERT 0 1"
        );
        assert!(parse_command_complete(b"INSERT").is_err());
        assert_eq!(
            parse_ready_for_query(b"T").unwrap(),
            TransactionStatus::InTransaction
        );
        assert!(parse_ready_for_query(b"X").is_err());
        assert!(parse_ready_for_query(b"").is_err());
        assert!(parse_ready_for_query(b"II").is_err());
        assert_eq!(
            parse_backend_key_data(&[0, 0, 0, 1, 0, 0, 0, 2]).unwrap(),
            (1, 2)
        );
        assert!(parse_backend_key_data(&[0, 0, 0, 1]).is_err());
        assert_eq!(
            parse_copy_response(&[0, 0, 2, 0, 0, 0, 0]).unwrap(),
            (0, vec![0, 0])
        );
        assert!(parse_copy_response(&[0, 0xff, 0xff]).is_err());
        assert!(parse_copy_response(&[0, 0, 2, 0]).is_err());
    }

    /// Deterministic mini-fuzz: every prefix of each valid message body and
    /// every single-byte mutation of it must be handled without panicking.
    #[test]
    fn test_backend_message_parsers_never_panic() {
        let mut notification = 7i32.to_be_bytes().to_vec();
        notification.extend_from_slice(b"chan\0payload\0");
        let samples: Vec<Vec<u8>> = vec![
            row_description_body(),
            data_row_body(),
            b"SERROR\0C42601\0Msyntax error\0\0".to_vec(),
            b"TimeZone\0Asia/Bangkok\0".to_vec(),
            notification,
            b"SELECT 10\0".to_vec(),
            b"I".to_vec(),
            vec![0, 0, 0, 9, 0, 0, 0, 10],
            vec![0, 0, 1, 0, 0],
        ];
        let run = |body: &[u8]| {
            let _ = parse_row_description(body);
            let _ = parse_data_row(body);
            let _ = for_each_data_row_value(body, Some(3), |_| {});
            let _ = parse_error_fields(body);
            let _ = parse_parameter_status(body);
            let _ = parse_notification(body);
            let _ = parse_command_complete(body);
            let _ = parse_ready_for_query(body);
            let _ = parse_backend_key_data(body);
            let _ = parse_copy_response(body);
            let _ = read_cstring(body, 0);
            let _ = read_cstring(body, body.len() / 2);
            let _ = message_complete(body);
            let _ = decode_header(body);
        };
        for sample in &samples {
            for end in 0..=sample.len() {
                run(&sample[..end]);
            }
            for i in 0..sample.len() {
                for v in [0x00, 0x01, 0x7f, 0x80, 0xff, sample[i] ^ 0xff] {
                    let mut m = sample.clone();
                    m[i] = v;
                    run(&m);
                }
            }
        }
    }
}
