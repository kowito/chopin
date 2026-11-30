//! Multipart/form-data body parser (RFC 2046).
//!
//! Parses a raw request body into a sequence of [`Part`] slices with zero
//! copying.  Extract the boundary string from the `Content-Type` header and
//! pass it together with the body to [`Multipart::new`]:
//!
//! ```rust,ignore
//! use chopin_core::multipart::Multipart;
//! use chopin_core::{post, Context, Response};
//!
//! #[post("/upload")]
//! fn upload(ctx: Context) -> Response {
//!     let boundary = ctx.request.content_type_boundary().unwrap_or("");
//!     let mp = Multipart::new(ctx.request.body(), boundary);
//!     for part in mp.parts() {
//!         // part.name, part.filename, part.body
//!     }
//!     Response::status(200)
//! }
//! ```
use crate::parser::ParseError;
use memchr::memchr;

#[derive(Debug)]
pub struct Part<'a> {
    pub name: Option<&'a str>,
    pub filename: Option<&'a str>,
    pub content_type: Option<&'a str>,
    pub body: &'a [u8],
}

pub struct Multipart<'a> {
    body: &'a [u8],
    boundary_marker: std::vec::Vec<u8>,
}

impl<'a> Multipart<'a> {
    pub fn new(body: &'a [u8], boundary: &str) -> Self {
        let mut marker = std::vec::Vec::with_capacity(boundary.len() + 2);
        marker.extend_from_slice(b"--");
        marker.extend_from_slice(boundary.as_bytes());
        Self {
            body,
            boundary_marker: marker,
        }
    }

    // helper to find byte sequence (SIMD-accelerated via memchr for first byte)
    fn find(data: &[u8], needle: &[u8]) -> Option<usize> {
        if needle.is_empty() {
            return Some(0);
        }
        let first = needle[0];
        let mut offset = 0;
        while offset + needle.len() <= data.len() {
            {
                let pos = memchr(first, &data[offset..])?;
                let abs = offset + pos;
                if abs + needle.len() <= data.len() && data[abs..abs + needle.len()] == *needle {
                    return Some(abs);
                }
                offset = abs + 1;
            }
        }
        None
    }
}

/// Look up parameter `key` in a header value such as
/// `form-data; name="a"; filename="b.txt"` or
/// `multipart/form-data; boundary="xyz"; charset=utf-8`.
///
/// Parameters follow the leading token and are `;`-separated; names match
/// case-insensitively; values are a token or a quoted string (returned without
/// the quotes; backslash escapes are left as-is).  Returns `None` if absent or
/// malformed.
pub fn header_param<'a>(value: &'a str, key: &str) -> Option<&'a str> {
    let mut rest = &value[value.find(';')? + 1..];
    loop {
        rest = rest.trim_start();
        let eq = rest.find('=')?;
        let name = rest[..eq].trim();
        let after = rest[eq + 1..].trim_start();
        let (val, used) = if let Some(quoted) = after.strip_prefix('"') {
            let bytes = quoted.as_bytes();
            let mut i = 0;
            while i < bytes.len() && bytes[i] != b'"' {
                i += if bytes[i] == b'\\' { 2 } else { 1 };
            }
            if i >= bytes.len() {
                return None; // unterminated quoted string
            }
            (&quoted[..i], i + 2)
        } else {
            let end = after.find(';').unwrap_or(after.len());
            (after[..end].trim_end(), end)
        };
        if name.eq_ignore_ascii_case(key) {
            return Some(val);
        }
        let remaining = &after[used.min(after.len())..];
        rest = &remaining[remaining.find(';')? + 1..];
    }
}

impl<'a> Iterator for Multipart<'a> {
    type Item = Result<Part<'a>, ParseError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.body.is_empty() {
            return None;
        }

        let mut start = Self::find(self.body, &self.boundary_marker)?;
        start += self.boundary_marker.len();

        // Check for -- (end of multiparts)
        if self.body.len() >= start + 2 && self.body[start] == b'-' && self.body[start + 1] == b'-'
        {
            self.body = &[];
            return None;
        }

        // Skip \r\n
        if self.body.len() >= start + 2
            && self.body[start] == b'\r'
            && self.body[start + 1] == b'\n'
        {
            start += 2;
        }

        // Parse headers until \r\n\r\n
        let header_end = Self::find(&self.body[start..], b"\r\n\r\n")?;
        let header_slice = &self.body[start..start + header_end];
        let body_start = start + header_end + 4;

        // find next boundary to determine body end
        let end_boundary_pos = Self::find(&self.body[body_start..], &self.boundary_marker);

        let body_end = match end_boundary_pos {
            Some(pos) => body_start + pos,
            None => return Some(Err(ParseError::Incomplete)),
        };

        // Body usually ends with \r\n before the boundary.  Only strip it if
        // it lies inside this part's body: for an empty part the two bytes
        // before the boundary are the header terminator, and stripping them
        // would make the slice end before it starts.
        let actual_body_end = if body_end >= body_start + 2
            && self.body[body_end - 2] == b'\r'
            && self.body[body_end - 1] == b'\n'
        {
            body_end - 2
        } else {
            body_end
        };

        let body_slice = &self.body[body_start..actual_body_end];

        // Advance self.body to the next boundary
        self.body = &self.body[body_end..];

        // Very basic header parsing for name/filename/content-type
        let mut name = None;
        let mut filename = None;
        let mut content_type = None;

        let headers_str = std::str::from_utf8(header_slice).ok()?;
        for line in headers_str.split("\r\n") {
            if line
                .as_bytes()
                .get(..20)
                .is_some_and(|h| h.eq_ignore_ascii_case(b"content-disposition:"))
            {
                // `form-data; name="field"; filename="a.txt"` — matched as
                // whole parameters, so `name` is never read out of `filename`.
                let rest = &line[20..];
                name = header_param(rest, "name");
                filename = header_param(rest, "filename");
            } else if line
                .as_bytes()
                .get(..13)
                .is_some_and(|h| h.eq_ignore_ascii_case(b"content-type:"))
            {
                content_type = Some(line[13..].trim());
            }
        }

        Some(Ok(Part {
            name,
            filename,
            content_type,
            body: body_slice,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_name_not_taken_from_filename() {
        let body = b"--b\r\nContent-Disposition: form-data; filename=\"evil.sh\"; name=\"avatar\"\r\n\r\nx\r\n--b--";
        let part = Multipart::new(body, "b").next().unwrap().unwrap();
        assert_eq!(part.name, Some("avatar"));
        assert_eq!(part.filename, Some("evil.sh"));

        let body =
            b"--b\r\nContent-Disposition: form-data; filename=\"only.txt\"\r\n\r\nx\r\n--b--";
        let part = Multipart::new(body, "b").next().unwrap().unwrap();
        assert_eq!(part.name, None);
    }

    #[test]
    fn test_header_param() {
        let v = "multipart/form-data; boundary=\"a b;c\"; charset=utf-8";
        assert_eq!(header_param(v, "boundary"), Some("a b;c"));
        assert_eq!(header_param(v, "CHARSET"), Some("utf-8"));
        assert_eq!(
            header_param("multipart/form-data;BOUNDARY=xyz", "boundary"),
            Some("xyz")
        );
        assert_eq!(
            header_param("form-data; name=\"a\\\"b\"", "name"),
            Some("a\\\"b")
        );
        assert_eq!(header_param("form-data; name=\"unterminated", "name"), None);
        assert_eq!(header_param("form-data", "name"), None);
    }

    #[test]
    fn test_empty_part_body_does_not_panic() {
        // Boundary immediately after the part headers: previously sliced
        // body[start..start-2] and panicked.
        let body = b"--b\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n--b--";
        let parts: Vec<_> = Multipart::new(body, "b").collect();
        assert!(
            parts
                .iter()
                .all(|p| p.as_ref().map_or(true, |p| p.body.is_empty()))
        );
    }

    fn boundary() -> &'static str {
        "testboundary"
    }

    /// Build a minimal single-field multipart body.
    fn single_field(field_name: &str, body: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(b"--testboundary\r\n");
        v.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{}\"\r\n\r\n",
                field_name
            )
            .as_bytes(),
        );
        v.extend_from_slice(body);
        v.extend_from_slice(b"\r\n--testboundary--\r\n");
        v
    }

    /// Build a two-field multipart body with optional filename.
    fn two_fields(n1: &str, b1: &[u8], n2: &str, file: Option<&str>, b2: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        // Part 1
        v.extend_from_slice(b"--testboundary\r\n");
        v.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{}\"\r\n\r\n", n1).as_bytes(),
        );
        v.extend_from_slice(b1);
        v.extend_from_slice(b"\r\n");
        // Part 2
        v.extend_from_slice(b"--testboundary\r\n");
        match file {
            Some(f) => v.extend_from_slice(
                format!(
                    "Content-Disposition: form-data; name=\"{}\"; filename=\"{}\"\r\n\r\n",
                    n2, f
                )
                .as_bytes(),
            ),
            None => v.extend_from_slice(
                format!("Content-Disposition: form-data; name=\"{}\"\r\n\r\n", n2).as_bytes(),
            ),
        }
        v.extend_from_slice(b2);
        v.extend_from_slice(b"\r\n--testboundary--\r\n");
        v
    }

    // ─── single part ─────────────────────────────────────────────────────────

    #[test]
    fn test_single_part_name_and_body() {
        let body = single_field("username", b"alice");
        let mut mp = Multipart::new(&body, boundary());
        let part = mp.next().expect("should have one part").unwrap();
        assert_eq!(part.name, Some("username"));
        assert_eq!(part.body, b"alice");
        assert!(mp.next().is_none(), "should have no more parts");
    }

    #[test]
    fn test_single_part_empty_body() {
        let body = single_field("field", b"");
        let mut mp = Multipart::new(&body, boundary());
        let part = mp.next().unwrap().unwrap();
        assert_eq!(part.name, Some("field"));
        assert_eq!(part.body, b"");
    }

    // ─── two parts ────────────────────────────────────────────────────────────

    #[test]
    fn test_two_parts_basic() {
        let body = two_fields("first", b"hello", "second", None, b"world");
        let mut mp = Multipart::new(&body, boundary());
        let p1 = mp.next().unwrap().unwrap();
        assert_eq!(p1.name, Some("first"));
        assert_eq!(p1.body, b"hello");
        let p2 = mp.next().unwrap().unwrap();
        assert_eq!(p2.name, Some("second"));
        assert_eq!(p2.body, b"world");
        assert!(mp.next().is_none());
    }

    #[test]
    fn test_file_part_has_filename() {
        let body = two_fields("meta", b"info", "upload", Some("photo.jpg"), b"JPEG_DATA");
        let mut mp = Multipart::new(&body, boundary());
        let _meta = mp.next().unwrap().unwrap();
        let file_part = mp.next().unwrap().unwrap();
        assert_eq!(file_part.name, Some("upload"));
        assert_eq!(file_part.filename, Some("photo.jpg"));
        assert_eq!(file_part.body, b"JPEG_DATA");
    }

    // ─── content-type header ─────────────────────────────────────────────────

    #[test]
    fn test_content_type_parsed() {
        let mut v = Vec::new();
        v.extend_from_slice(b"--testboundary\r\n");
        v.extend_from_slice(
            b"Content-Disposition: form-data; name=\"file\"; filename=\"data.json\"\r\n",
        );
        v.extend_from_slice(b"Content-Type: application/json\r\n");
        v.extend_from_slice(b"\r\n");
        v.extend_from_slice(b"{\"key\":\"val\"}");
        v.extend_from_slice(b"\r\n--testboundary--\r\n");

        let mut mp = Multipart::new(&v, boundary());
        let part = mp.next().unwrap().unwrap();
        assert_eq!(part.content_type, Some("application/json"));
        assert_eq!(part.body, b"{\"key\":\"val\"}");
    }

    // ─── empty / missing boundary ────────────────────────────────────────────

    #[test]
    fn test_empty_body_yields_none() {
        let mut mp = Multipart::new(b"", boundary());
        assert!(mp.next().is_none());
    }

    #[test]
    fn test_no_boundary_in_body_yields_none() {
        // Body has content but not the right boundary
        let mut mp = Multipart::new(
            b"--wrongboundary\r\nsome data\r\n--wrongboundary--",
            boundary(),
        );
        assert!(mp.next().is_none());
    }

    // ─── incomplete body ─────────────────────────────────────────────────────

    #[test]
    fn test_missing_closing_boundary_returns_err() {
        // Part starts but never terminates with --boundary or --boundary--
        let mut v = Vec::new();
        v.extend_from_slice(b"--testboundary\r\n");
        v.extend_from_slice(b"Content-Disposition: form-data; name=\"f\"\r\n\r\n");
        v.extend_from_slice(b"truncated body with no closing boundary");
        let mut mp = Multipart::new(&v, boundary());
        let result = mp.next().unwrap();
        assert!(
            result.is_err(),
            "truncated body should return Err(Incomplete)"
        );
    }
}
