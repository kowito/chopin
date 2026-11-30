//! PostgreSQL type system — type OIDs, value conversions, and ToSql/FromSql traits.
use crate::error::{PgError, PgResult};

/// Well-known PostgreSQL type OIDs.
pub mod oid {
    pub const BOOL: u32 = 16;
    pub const BYTEA: u32 = 17;
    pub const CHAR: u32 = 18;
    pub const NAME: u32 = 19;
    pub const INT8: u32 = 20;
    pub const INT2: u32 = 21;
    pub const INT4: u32 = 23;
    pub const TEXT: u32 = 25;
    pub const OID: u32 = 26;
    pub const UNKNOWN: u32 = 705;
    pub const FLOAT4: u32 = 700;
    pub const FLOAT8: u32 = 701;
    pub const BPCHAR: u32 = 1042;
    pub const VARCHAR: u32 = 1043;
    pub const DATE: u32 = 1082;
    pub const TIME: u32 = 1083;
    pub const TIMESTAMP: u32 = 1114;
    pub const TIMESTAMPTZ: u32 = 1184;
    pub const INTERVAL: u32 = 1186;
    pub const NUMERIC: u32 = 1700;
    pub const UUID: u32 = 2950;
    pub const JSONB: u32 = 3802;
    pub const JSON: u32 = 114;
    pub const INET: u32 = 869;
    pub const CIDR: u32 = 650;
    pub const MACADDR: u32 = 829;
    pub const MACADDR8: u32 = 774;
    pub const POINT: u32 = 600;
    pub const LINE: u32 = 628;
    pub const LSEG: u32 = 601;
    pub const BOX: u32 = 603;
    pub const PATH: u32 = 602;
    pub const POLYGON: u32 = 604;
    pub const CIRCLE: u32 = 718;

    // Array types
    pub const BOOL_ARRAY: u32 = 1000;
    pub const INT2_ARRAY: u32 = 1005;
    pub const INT4_ARRAY: u32 = 1007;
    pub const INT8_ARRAY: u32 = 1016;
    pub const TEXT_ARRAY: u32 = 1009;
    pub const FLOAT4_ARRAY: u32 = 1021;
    pub const FLOAT8_ARRAY: u32 = 1022;
    pub const VARCHAR_ARRAY: u32 = 1015;
    pub const UUID_ARRAY: u32 = 2951;
    pub const JSONB_ARRAY: u32 = 3807;
    pub const JSON_ARRAY: u32 = 199;
    pub const NUMERIC_ARRAY: u32 = 1231;

    // Bit string types
    pub const BIT: u32 = 1560;
    pub const VARBIT: u32 = 1562;

    // Range types
    pub const INT4RANGE: u32 = 3904;
    pub const INT8RANGE: u32 = 3926;
    pub const NUMRANGE: u32 = 3906;
    pub const TSRANGE: u32 = 3908;
    pub const TSTZRANGE: u32 = 3910;
    pub const DATERANGE: u32 = 3912;
}

/// A PostgreSQL value that can be used as a query parameter or read from a row.
#[derive(Debug, Clone, PartialEq)]
pub enum PgValue {
    Null,
    Bool(bool),
    Int2(i16),
    Int4(i32),
    Int8(i64),
    Float4(f32),
    Float8(f64),
    Text(String),
    Bytes(Vec<u8>),
    Json(String),
    Jsonb(Vec<u8>),
    /// UUID stored as 16-byte array.
    Uuid([u8; 16]),
    /// Date: days since 2000-01-01 (PostgreSQL epoch).
    Date(i32),
    /// Time: microseconds since midnight.
    Time(i64),
    /// Timestamp: microseconds since 2000-01-01 00:00:00 (PostgreSQL epoch).
    Timestamp(i64),
    /// Timestamptz: microseconds since 2000-01-01 00:00:00 UTC.
    Timestamptz(i64),
    /// Interval: months, days, microseconds.
    Interval {
        months: i32,
        days: i32,
        microseconds: i64,
    },
    /// Network address (stored as text representation).
    Inet(String),
    /// Numeric (stored as text representation for lossless precision).
    Numeric(String),
    /// MAC address stored as 6 bytes.
    MacAddr([u8; 6]),
    /// 2D point: (x, y).
    Point {
        x: f64,
        y: f64,
    },
    /// MAC address stored as 8 bytes (EUI-64).
    MacAddr8([u8; 8]),
    /// Bit string: number of bits + packed bytes.
    Bit {
        len: u32,
        data: Vec<u8>,
    },
    /// Range value (stored as text representation).
    /// Examples: `"[1,10)"`, `"[2024-01-01,2024-12-31]"`, `"empty"`.
    Range(String),
    /// Array of values (homogeneous).  A multi-dimensional array is an
    /// array of arrays (row-major); lower bounds are not preserved.
    Array(Vec<PgValue>),
    /// Object identifier (`oid`), an unsigned 32-bit value.
    Oid(u32),
}

impl PgValue {
    /// Encode this value as text-format bytes for use as a query parameter.
    pub fn to_text_bytes(&self) -> Option<Vec<u8>> {
        match self {
            PgValue::Null => None,
            PgValue::Bool(b) => Some(if *b { b"t".to_vec() } else { b"f".to_vec() }),
            PgValue::Int2(v) => Some(v.to_string().into_bytes()),
            PgValue::Int4(v) => Some(v.to_string().into_bytes()),
            PgValue::Int8(v) => Some(v.to_string().into_bytes()),
            PgValue::Float4(v) => Some(v.to_string().into_bytes()),
            PgValue::Float8(v) => Some(v.to_string().into_bytes()),
            PgValue::Text(s) => Some(s.as_bytes().to_vec()),
            // The text input form of bytea is hex: \x0a1b…
            PgValue::Bytes(b) => Some(encode_bytea_hex(b)),
            PgValue::Json(s) => Some(s.as_bytes().to_vec()),
            PgValue::Jsonb(b) => Some(b.clone()),
            PgValue::Uuid(bytes) => Some(format_uuid(bytes).into_bytes()),
            PgValue::Date(days) => Some(format_date(*days).into_bytes()),
            PgValue::Time(us) => Some(format_time(*us).into_bytes()),
            PgValue::Timestamp(us) => Some(format_timestamp(*us).into_bytes()),
            PgValue::Timestamptz(us) => Some(format_timestamp_tz(*us).into_bytes()),
            PgValue::Interval {
                months,
                days,
                microseconds,
            } => Some(format_interval(*months, *days, *microseconds).into_bytes()),
            PgValue::Inet(s) => Some(s.as_bytes().to_vec()),
            PgValue::Numeric(s) => Some(s.as_bytes().to_vec()),
            PgValue::MacAddr(bytes) => Some(
                format!(
                    "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                    bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]
                )
                .into_bytes(),
            ),
            PgValue::Point { x, y } => Some(format!("({},{})", x, y).into_bytes()),
            PgValue::MacAddr8(bytes) => Some(
                format!(
                    "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                    bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7]
                )
                .into_bytes(),
            ),
            PgValue::Bit { len, data } => {
                // Never render more bits than `data` holds (a corrupt
                // length must not turn into a multi-gigabyte string).
                let n = bit_count(*len, data);
                let mut s = String::with_capacity(n);
                for i in 0..n {
                    let bit = (data[i / 8] >> (7 - (i % 8))) & 1;
                    s.push(if bit == 1 { '1' } else { '0' });
                }
                Some(s.into_bytes())
            }
            PgValue::Range(s) => Some(s.as_bytes().to_vec()),
            PgValue::Array(values) => Some(format_text_array(values).into_bytes()),
            PgValue::Oid(v) => Some(v.to_string().into_bytes()),
        }
    }

    /// Encode this value as binary-format bytes for use as a query parameter.
    ///
    /// Returns `None` for Null; `Some(bytes)` for everything else.
    /// The binary format matches what PostgreSQL expects when the
    /// parameter format code is 1 (binary).
    pub fn to_binary_bytes(&self) -> Option<Vec<u8>> {
        match self {
            PgValue::Null => None,
            PgValue::Bool(b) => Some(vec![if *b { 1 } else { 0 }]),
            PgValue::Int2(v) => Some(v.to_be_bytes().to_vec()),
            PgValue::Int4(v) => Some(v.to_be_bytes().to_vec()),
            PgValue::Int8(v) => Some(v.to_be_bytes().to_vec()),
            PgValue::Float4(v) => Some(v.to_be_bytes().to_vec()),
            PgValue::Float8(v) => Some(v.to_be_bytes().to_vec()),
            PgValue::Text(s) => Some(s.as_bytes().to_vec()),
            PgValue::Bytes(b) => Some(b.clone()),
            PgValue::Json(s) => Some(s.as_bytes().to_vec()),
            PgValue::Jsonb(b) => {
                // Prefix with version byte (1) for binary JSONB
                let mut buf = Vec::with_capacity(1 + b.len());
                buf.push(1);
                buf.extend_from_slice(b);
                Some(buf)
            }
            PgValue::Uuid(bytes) => Some(bytes.to_vec()),
            PgValue::Date(days) => Some(days.to_be_bytes().to_vec()),
            PgValue::Time(us) => Some(us.to_be_bytes().to_vec()),
            PgValue::Timestamp(us) | PgValue::Timestamptz(us) => Some(us.to_be_bytes().to_vec()),
            PgValue::Interval {
                months,
                days,
                microseconds,
            } => {
                let mut buf = Vec::with_capacity(16);
                buf.extend_from_slice(&microseconds.to_be_bytes());
                buf.extend_from_slice(&days.to_be_bytes());
                buf.extend_from_slice(&months.to_be_bytes());
                Some(buf)
            }
            PgValue::Inet(s) => encode_inet_binary(s).ok(),
            PgValue::Numeric(s) => {
                // NUMERIC is complex in binary — fall back to text encoding
                Some(s.as_bytes().to_vec())
            }
            PgValue::MacAddr(bytes) => Some(bytes.to_vec()),
            PgValue::MacAddr8(bytes) => Some(bytes.to_vec()),
            PgValue::Bit { len, data } => {
                // Binary format: 4-byte bit length (big-endian) + packed
                // bytes, both limited to the bits `data` actually holds.
                let n = bit_count(*len, data);
                let bytes = n.div_ceil(8);
                let mut buf = Vec::with_capacity(4 + bytes);
                buf.extend_from_slice(&(n as i32).to_be_bytes());
                buf.extend_from_slice(&data[..bytes]);
                Some(buf)
            }
            PgValue::Oid(v) => Some(v.to_be_bytes().to_vec()),
            PgValue::Point { x, y } => {
                let mut buf = Vec::with_capacity(16);
                buf.extend_from_slice(&x.to_be_bytes());
                buf.extend_from_slice(&y.to_be_bytes());
                Some(buf)
            }
            PgValue::Range(s) => {
                // Range binary encoding is complex — use text
                Some(s.as_bytes().to_vec())
            }
            PgValue::Array(values) => {
                // Use text array format for encoding — binary array encoding
                // requires knowing the element OID which PgValue doesn't carry.
                Some(format_text_array(values).into_bytes())
            }
        }
    }

    /// Call `f` with the parameter encoding of this value — exactly the bytes
    /// [`to_binary_bytes`](Self::to_binary_bytes) (when `binary`) or
    /// [`to_text_bytes`](Self::to_text_bytes) would return — without
    /// allocating for the common cases (strings, byte arrays and fixed-size
    /// binary scalars are passed by reference / from the stack).
    pub(crate) fn with_param_bytes<R>(
        &self,
        binary: bool,
        f: impl FnOnce(Option<&[u8]>) -> R,
    ) -> R {
        match self {
            PgValue::Null => f(None),
            PgValue::Text(s) | PgValue::Json(s) | PgValue::Numeric(s) | PgValue::Range(s) => {
                f(Some(s.as_bytes()))
            }
            PgValue::Inet(s) if !binary => f(Some(s.as_bytes())),
            PgValue::Bytes(b) if binary => f(Some(b)),
            PgValue::Jsonb(b) if !binary => f(Some(b)),
            PgValue::Bool(b) if binary => f(Some(&[u8::from(*b)])),
            PgValue::Int2(v) if binary => f(Some(&v.to_be_bytes())),
            PgValue::Int4(v) | PgValue::Date(v) if binary => f(Some(&v.to_be_bytes())),
            PgValue::Oid(v) if binary => f(Some(&v.to_be_bytes())),
            PgValue::Int8(v)
            | PgValue::Time(v)
            | PgValue::Timestamp(v)
            | PgValue::Timestamptz(v)
                if binary =>
            {
                f(Some(&v.to_be_bytes()))
            }
            PgValue::Float4(v) if binary => f(Some(&v.to_be_bytes())),
            PgValue::Float8(v) if binary => f(Some(&v.to_be_bytes())),
            PgValue::Uuid(bytes) if binary => f(Some(bytes)),
            PgValue::MacAddr(bytes) if binary => f(Some(bytes)),
            PgValue::MacAddr8(bytes) if binary => f(Some(bytes)),
            _ => {
                let owned = if binary {
                    self.to_binary_bytes()
                } else {
                    self.to_text_bytes()
                };
                f(owned.as_deref())
            }
        }
    }

    /// Determine if this value should be sent as binary or text format.
    ///
    /// Returns `true` for types that have an efficient binary encoding
    /// (scalars, dates, etc.), `false` for types best sent as text
    /// (arrays, numeric, inet).
    pub fn prefers_binary(&self) -> bool {
        matches!(
            self,
            PgValue::Bool(_)
                | PgValue::Int2(_)
                | PgValue::Int4(_)
                | PgValue::Int8(_)
                | PgValue::Float4(_)
                | PgValue::Float8(_)
                | PgValue::Bytes(_)
                | PgValue::Uuid(_)
                | PgValue::Date(_)
                | PgValue::Time(_)
                | PgValue::Timestamp(_)
                | PgValue::Timestamptz(_)
                | PgValue::Interval { .. }
                | PgValue::Jsonb(_)
                | PgValue::MacAddr(_)
                | PgValue::Point { .. }
                | PgValue::Oid(_)
        )
    }

    /// The type OID that exactly matches this value's binary encoding, for
    /// the values sent in binary format ([`prefers_binary`](Self::prefers_binary)),
    /// or 0 ("unspecified": the server infers the type from context).
    ///
    /// `Bytes` is left unspecified: its binary encoding (the raw bytes) is
    /// also the binary encoding of `text`, `varchar`, `json`, … so the
    /// server may pick whichever the context requires.
    pub fn binary_type_oid(&self) -> u32 {
        match self {
            PgValue::Bool(_) => oid::BOOL,
            PgValue::Int2(_) => oid::INT2,
            PgValue::Int4(_) => oid::INT4,
            PgValue::Int8(_) => oid::INT8,
            PgValue::Float4(_) => oid::FLOAT4,
            PgValue::Float8(_) => oid::FLOAT8,
            PgValue::Uuid(_) => oid::UUID,
            PgValue::Date(_) => oid::DATE,
            PgValue::Time(_) => oid::TIME,
            PgValue::Timestamp(_) => oid::TIMESTAMP,
            PgValue::Timestamptz(_) => oid::TIMESTAMPTZ,
            PgValue::Interval { .. } => oid::INTERVAL,
            PgValue::Jsonb(_) => oid::JSONB,
            PgValue::MacAddr(_) => oid::MACADDR,
            PgValue::Point { .. } => oid::POINT,
            PgValue::Oid(_) => oid::OID,
            _ => 0,
        }
    }

    /// Parse a text-format column value based on its type OID.
    pub fn from_text(type_oid: u32, data: &[u8]) -> PgResult<Self> {
        let s = std::str::from_utf8(data)
            .map_err(|_| PgError::TypeConversion("Invalid UTF-8".to_string()))?;
        match type_oid {
            oid::BOOL => Ok(PgValue::Bool(parse_bool_text(s)?)),
            oid::INT2 => {
                Ok(PgValue::Int2(s.parse().map_err(|_| {
                    PgError::TypeConversion("Invalid INT2".to_string())
                })?))
            }
            oid::INT4 => {
                Ok(PgValue::Int4(s.parse().map_err(|_| {
                    PgError::TypeConversion("Invalid INT4".to_string())
                })?))
            }
            oid::OID => {
                Ok(PgValue::Oid(s.parse().map_err(|_| {
                    PgError::TypeConversion("Invalid OID".to_string())
                })?))
            }
            oid::INT8 => {
                Ok(PgValue::Int8(s.parse().map_err(|_| {
                    PgError::TypeConversion("Invalid INT8".to_string())
                })?))
            }
            oid::FLOAT4 => {
                Ok(PgValue::Float4(s.parse().map_err(|_| {
                    PgError::TypeConversion("Invalid FLOAT4".to_string())
                })?))
            }
            oid::FLOAT8 => {
                Ok(PgValue::Float8(s.parse().map_err(|_| {
                    PgError::TypeConversion("Invalid FLOAT8".to_string())
                })?))
            }
            oid::NUMERIC => Ok(PgValue::Numeric(s.to_string())),
            oid::JSONB => Ok(PgValue::Jsonb(data.to_vec())),
            oid::JSON => Ok(PgValue::Json(s.to_string())),
            oid::BYTEA => Ok(PgValue::Bytes(decode_bytea_text(data)?)),
            oid::UUID => Ok(PgValue::Uuid(parse_uuid_text(s)?)),
            oid::DATE => Ok(PgValue::Date(parse_date_text(s)?)),
            oid::TIME => Ok(PgValue::Time(parse_time_text(s)?)),
            oid::TIMESTAMP => Ok(PgValue::Timestamp(parse_timestamp_text(s, false)?)),
            oid::TIMESTAMPTZ => Ok(PgValue::Timestamptz(parse_timestamp_text(s, true)?)),
            oid::INTERVAL => {
                let (months, days, us) = parse_interval_text(s)?;
                Ok(PgValue::Interval {
                    months,
                    days,
                    microseconds: us,
                })
            }
            oid::INET | oid::CIDR => Ok(PgValue::Inet(s.to_string())),
            oid::MACADDR => {
                // Parse "xx:xx:xx:xx:xx:xx" text format
                let bytes = parse_macaddr_text(s)?;
                Ok(PgValue::MacAddr(bytes))
            }
            oid::MACADDR8 => {
                // Parse "xx:xx:xx:xx:xx:xx:xx:xx" text format
                let bytes = parse_macaddr8_text(s)?;
                Ok(PgValue::MacAddr8(bytes))
            }
            oid::BIT | oid::VARBIT => {
                // Text format: string of '0' and '1' characters
                let len = u32::try_from(s.len())
                    .map_err(|_| PgError::TypeConversion("BIT string too long".into()))?;
                let mut data = vec![0u8; s.len().div_ceil(8)];
                for (i, b) in s.bytes().enumerate() {
                    match b {
                        b'0' => {}
                        b'1' => data[i / 8] |= 1 << (7 - (i % 8)),
                        _ => {
                            return Err(PgError::TypeConversion(format!(
                                "Invalid BIT string: {:?}",
                                s
                            )));
                        }
                    }
                }
                Ok(PgValue::Bit { len, data })
            }
            oid::POINT => {
                // Parse "(x,y)" text format
                let (x, y) = parse_point_text(s)?;
                Ok(PgValue::Point { x, y })
            }
            oid::INT4RANGE
            | oid::INT8RANGE
            | oid::NUMRANGE
            | oid::TSRANGE
            | oid::TSTZRANGE
            | oid::DATERANGE => Ok(PgValue::Range(s.to_string())),
            _ => Ok(PgValue::Text(s.to_string())),
        }
    }

    /// Parse a binary-format column value based on its type OID.
    ///
    /// Every type for which [`has_binary_decoder`] is true is validated
    /// strictly (exact sizes, valid UTF-8, sane array headers) and a
    /// malformed value is an error.  For any other type the binary
    /// representation is not interpreted: it is returned unchanged as
    /// [`PgValue::Bytes`] — never as lossily-decoded text.  (The connection
    /// requests such columns in text format.)
    pub fn from_binary(type_oid: u32, data: &[u8]) -> PgResult<Self> {
        match type_oid {
            oid::BOOL => Ok(PgValue::Bool(fixed::<1>(type_oid, data)?[0] != 0)),
            oid::INT2 => Ok(PgValue::Int2(i16::from_be_bytes(fixed(type_oid, data)?))),
            oid::INT4 => Ok(PgValue::Int4(i32::from_be_bytes(fixed(type_oid, data)?))),
            oid::OID => Ok(PgValue::Oid(u32::from_be_bytes(fixed(type_oid, data)?))),
            oid::INT8 => Ok(PgValue::Int8(i64::from_be_bytes(fixed(type_oid, data)?))),
            oid::FLOAT4 => Ok(PgValue::Float4(f32::from_be_bytes(fixed(type_oid, data)?))),
            oid::FLOAT8 => Ok(PgValue::Float8(f64::from_be_bytes(fixed(type_oid, data)?))),
            oid::UUID => Ok(PgValue::Uuid(fixed(type_oid, data)?)),
            oid::DATE => Ok(PgValue::Date(i32::from_be_bytes(fixed(type_oid, data)?))),
            oid::TIME => Ok(PgValue::Time(i64::from_be_bytes(fixed(type_oid, data)?))),
            oid::TIMESTAMP => Ok(PgValue::Timestamp(i64::from_be_bytes(fixed(
                type_oid, data,
            )?))),
            oid::TIMESTAMPTZ => Ok(PgValue::Timestamptz(i64::from_be_bytes(fixed(
                type_oid, data,
            )?))),
            oid::INTERVAL => {
                let b: [u8; 16] = fixed(type_oid, data)?;
                let (us, rest) = b.split_at(8);
                let (days, months) = rest.split_at(4);
                Ok(PgValue::Interval {
                    microseconds: i64::from_be_bytes(us.try_into().unwrap_or_default()),
                    days: i32::from_be_bytes(days.try_into().unwrap_or_default()),
                    months: i32::from_be_bytes(months.try_into().unwrap_or_default()),
                })
            }
            oid::MACADDR => Ok(PgValue::MacAddr(fixed(type_oid, data)?)),
            oid::MACADDR8 => Ok(PgValue::MacAddr8(fixed(type_oid, data)?)),
            oid::POINT => {
                let b: [u8; 16] = fixed(type_oid, data)?;
                let (x, y) = b.split_at(8);
                Ok(PgValue::Point {
                    x: f64::from_be_bytes(x.try_into().unwrap_or_default()),
                    y: f64::from_be_bytes(y.try_into().unwrap_or_default()),
                })
            }
            // The binary form of these types is their text.
            oid::TEXT | oid::VARCHAR | oid::BPCHAR | oid::NAME | oid::JSON => {
                let s = std::str::from_utf8(data).map_err(|_| {
                    PgError::TypeConversion(format!("type {} value is not valid UTF-8", type_oid))
                })?;
                Ok(PgValue::Text(s.to_string()))
            }
            oid::JSONB => match data.split_first() {
                // Version byte (only version 1 exists), then the JSON text.
                Some((1, json)) => Ok(PgValue::Jsonb(json.to_vec())),
                Some((v, _)) => Err(PgError::TypeConversion(format!(
                    "unsupported binary JSONB version {}",
                    v
                ))),
                None => Err(PgError::TypeConversion("empty binary JSONB value".into())),
            },
            oid::BYTEA => Ok(PgValue::Bytes(data.to_vec())),
            oid::INET | oid::CIDR => decode_inet_binary(type_oid, data),
            oid::NUMERIC => {
                // Binary NUMERIC format:
                //   ndigits(u16) + weight(i16) + sign(u16) + dscale(u16) + digits(u16 * ndigits)
                // Each digit is a base-10000 value.
                if data.len() < 8 {
                    return Err(PgError::TypeConversion("NUMERIC binary too short".into()));
                }
                let ndigits = u16::from_be_bytes([data[0], data[1]]) as usize;
                let weight = i16::from_be_bytes([data[2], data[3]]);
                let sign = u16::from_be_bytes([data[4], data[5]]);
                let dscale = u16::from_be_bytes([data[6], data[7]]);

                if data.len() != 8 + ndigits * 2 {
                    return Err(PgError::TypeConversion(
                        "NUMERIC binary length does not match its digit count".into(),
                    ));
                }

                let digits: Vec<u16> = data[8..]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|d| u16::from_be_bytes(*d))
                    .collect();

                Ok(PgValue::Numeric(format_numeric_binary(
                    weight, sign, dscale, &digits,
                )?))
            }
            oid::BIT | oid::VARBIT => {
                // Binary format: 4-byte bit length + exactly enough packed bytes.
                if data.len() < 4 {
                    return Err(PgError::TypeConversion("BIT binary too short".into()));
                }
                let bit_len = i32::from_be_bytes([data[0], data[1], data[2], data[3]]);
                let packed = &data[4..];
                match usize::try_from(bit_len) {
                    Ok(n) if n.div_ceil(8) == packed.len() => Ok(PgValue::Bit {
                        len: n as u32,
                        data: packed.to_vec(),
                    }),
                    _ => Err(PgError::TypeConversion(format!(
                        "invalid BIT binary value: length {} with {} data bytes",
                        bit_len,
                        packed.len()
                    ))),
                }
            }
            _ => match array_element_oid(type_oid) {
                Some(element_oid) => parse_binary_array(element_oid, data),
                None => Ok(PgValue::Bytes(data.to_vec())),
            },
        }
    }

    /// Try to extract as i32.
    pub fn as_i32(&self) -> Option<i32> {
        match self {
            PgValue::Int4(v) => Some(*v),
            PgValue::Int2(v) => Some(*v as i32),
            PgValue::Oid(v) => i32::try_from(*v).ok(),
            _ => None,
        }
    }

    /// Try to extract as i64.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            PgValue::Int8(v) => Some(*v),
            PgValue::Int4(v) => Some(*v as i64),
            PgValue::Int2(v) => Some(*v as i64),
            PgValue::Oid(v) => Some(i64::from(*v)),
            _ => None,
        }
    }

    /// Try to extract as &str.
    pub fn as_str(&self) -> Option<&str> {
        match self {
            PgValue::Text(s) => Some(s),
            PgValue::Json(s) => Some(s),
            PgValue::Inet(s) => Some(s),
            PgValue::Numeric(s) => Some(s),
            PgValue::Range(s) => Some(s),
            _ => None,
        }
    }

    /// Try to extract as bool.
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            PgValue::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Try to extract as f64.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            PgValue::Float8(v) => Some(*v),
            PgValue::Float4(v) => Some(*v as f64),
            PgValue::Int4(v) => Some(*v as f64),
            PgValue::Int8(v) => Some(*v as f64),
            _ => None,
        }
    }

    /// Returns true if this is a Null value.
    pub fn is_null(&self) -> bool {
        matches!(self, PgValue::Null)
    }
}

// ─── ToSql / FromSql Traits ──────────────────────────────────

/// Trait for converting Rust types to PostgreSQL parameter values.
/// Replaces the older `ToParam` — provides the same functionality with
/// a more standard name and the ability to specify the OID.
///
/// # Declared parameter types
///
/// The type of each parameter declared to the server (in the Parse message)
/// is derived from the [`PgValue`] that [`to_sql`](Self::to_sql) returns,
/// see [`param_type_oid`]:
/// - values sent in **binary** format (integers, floats, bool, uuid,
///   date/time types, interval, jsonb, …) are declared with the type their
///   bytes encode, so the server converts them as needed (e.g. an `i32`
///   compared to a `bigint` column, or bound to `$1::int8`);
/// - values sent in **text** format (strings, numeric, arrays, inet, …) and
///   NULLs are left untyped so the server infers the type from context —
///   unless [`type_oid`](Self::type_oid) names a user-defined type (OID ≥
///   16384, e.g. an enum or domain), which is then declared.
pub trait ToSql {
    /// Convert this value to a PgValue for use as a query parameter.
    fn to_sql(&self) -> PgValue;

    /// The PostgreSQL type OID this value maps to (0 = let the server decide).
    fn type_oid(&self) -> u32 {
        0
    }
}

/// First OID assigned to user-defined objects (`FirstNormalObjectId`).
const FIRST_NORMAL_OBJECT_ID: u32 = 16384;

/// The parameter type OID to declare in Parse for `value`, given the
/// [`ToSql::type_oid`] hint of the Rust value it came from (0 = untyped:
/// the server infers the type).
///
/// Binary-format values are always declared with the type that exactly
/// matches their encoding ([`PgValue::binary_type_oid`]), so the server can
/// never misread their bytes.  Text-format values and NULLs are untyped
/// unless `hint` is a user-defined type.
pub fn param_type_oid(value: &PgValue, hint: u32) -> u32 {
    if value.prefers_binary() {
        value.binary_type_oid()
    } else if hint >= FIRST_NORMAL_OBJECT_ID {
        hint
    } else {
        0
    }
}

/// Whether [`PgValue::from_binary`] decodes `type_oid` (all other types are
/// requested from the server in text format).
pub fn has_binary_decoder(type_oid: u32) -> bool {
    matches!(
        type_oid,
        oid::BOOL
            | oid::BYTEA
            | oid::NAME
            | oid::INT8
            | oid::INT2
            | oid::INT4
            | oid::TEXT
            | oid::OID
            | oid::JSON
            | oid::FLOAT4
            | oid::FLOAT8
            | oid::BPCHAR
            | oid::VARCHAR
            | oid::DATE
            | oid::TIME
            | oid::TIMESTAMP
            | oid::TIMESTAMPTZ
            | oid::INTERVAL
            | oid::NUMERIC
            | oid::UUID
            | oid::JSONB
            | oid::INET
            | oid::CIDR
            | oid::MACADDR
            | oid::MACADDR8
            | oid::BIT
            | oid::VARBIT
            | oid::POINT
    ) || array_element_oid(type_oid).is_some()
}

/// Whether the binary representation of `type_oid` is its text
/// representation (so binary column data can be read as a string).
pub fn binary_is_text(type_oid: u32) -> bool {
    matches!(
        type_oid,
        oid::TEXT | oid::VARCHAR | oid::BPCHAR | oid::NAME | oid::JSON | oid::UNKNOWN
    )
}

/// The element type of the array types decoded by [`PgValue::from_binary`].
fn array_element_oid(array_oid: u32) -> Option<u32> {
    Some(match array_oid {
        oid::BOOL_ARRAY => oid::BOOL,
        oid::INT2_ARRAY => oid::INT2,
        oid::INT4_ARRAY => oid::INT4,
        oid::INT8_ARRAY => oid::INT8,
        oid::FLOAT4_ARRAY => oid::FLOAT4,
        oid::FLOAT8_ARRAY => oid::FLOAT8,
        oid::TEXT_ARRAY => oid::TEXT,
        oid::VARCHAR_ARRAY => oid::VARCHAR,
        oid::UUID_ARRAY => oid::UUID,
        oid::JSONB_ARRAY => oid::JSONB,
        oid::JSON_ARRAY => oid::JSON,
        oid::NUMERIC_ARRAY => oid::NUMERIC,
        _ => return None,
    })
}

/// Trait for converting PostgreSQL values to Rust types.
pub trait FromSql: Sized {
    /// Convert a PgValue to this Rust type.
    fn from_sql(value: &PgValue) -> PgResult<Self>;
}

// ─── ToSql Implementations ───────────────────────────────────

impl ToSql for i16 {
    fn to_sql(&self) -> PgValue {
        PgValue::Int2(*self)
    }
    fn type_oid(&self) -> u32 {
        oid::INT2
    }
}

impl ToSql for i32 {
    fn to_sql(&self) -> PgValue {
        PgValue::Int4(*self)
    }
    fn type_oid(&self) -> u32 {
        oid::INT4
    }
}

impl ToSql for i64 {
    fn to_sql(&self) -> PgValue {
        PgValue::Int8(*self)
    }
    fn type_oid(&self) -> u32 {
        oid::INT8
    }
}

impl ToSql for f32 {
    fn to_sql(&self) -> PgValue {
        PgValue::Float4(*self)
    }
    fn type_oid(&self) -> u32 {
        oid::FLOAT4
    }
}

impl ToSql for f64 {
    fn to_sql(&self) -> PgValue {
        PgValue::Float8(*self)
    }
    fn type_oid(&self) -> u32 {
        oid::FLOAT8
    }
}

impl ToSql for bool {
    fn to_sql(&self) -> PgValue {
        PgValue::Bool(*self)
    }
    fn type_oid(&self) -> u32 {
        oid::BOOL
    }
}

impl ToSql for &str {
    fn to_sql(&self) -> PgValue {
        PgValue::Text(self.to_string())
    }
    fn type_oid(&self) -> u32 {
        oid::TEXT
    }
}

impl ToSql for String {
    fn to_sql(&self) -> PgValue {
        PgValue::Text(self.clone())
    }
    fn type_oid(&self) -> u32 {
        oid::TEXT
    }
}

impl ToSql for &[u8] {
    fn to_sql(&self) -> PgValue {
        PgValue::Bytes(self.to_vec())
    }
    fn type_oid(&self) -> u32 {
        oid::BYTEA
    }
}

impl ToSql for Vec<u8> {
    fn to_sql(&self) -> PgValue {
        PgValue::Bytes(self.clone())
    }
    fn type_oid(&self) -> u32 {
        oid::BYTEA
    }
}

impl<T: ToSql> ToSql for Option<T> {
    fn to_sql(&self) -> PgValue {
        match self {
            Some(v) => v.to_sql(),
            None => PgValue::Null,
        }
    }
    fn type_oid(&self) -> u32 {
        self.as_ref().map_or(0, |v| v.type_oid())
    }
}

impl ToSql for PgValue {
    fn to_sql(&self) -> PgValue {
        self.clone()
    }
    fn type_oid(&self) -> u32 {
        self.binary_type_oid()
    }
}

impl ToSql for u32 {
    /// Binds an `oid` value.
    fn to_sql(&self) -> PgValue {
        PgValue::Oid(*self)
    }
    fn type_oid(&self) -> u32 {
        oid::OID
    }
}

// ─── Array ToSql Implementations ──────────────────────────────

impl ToSql for Vec<i16> {
    fn to_sql(&self) -> PgValue {
        PgValue::Array(self.iter().map(|v| v.to_sql()).collect())
    }
    fn type_oid(&self) -> u32 {
        oid::INT2_ARRAY
    }
}

impl ToSql for Vec<i32> {
    fn to_sql(&self) -> PgValue {
        PgValue::Array(self.iter().map(|v| v.to_sql()).collect())
    }
    fn type_oid(&self) -> u32 {
        oid::INT4_ARRAY
    }
}

impl ToSql for Vec<i64> {
    fn to_sql(&self) -> PgValue {
        PgValue::Array(self.iter().map(|v| v.to_sql()).collect())
    }
    fn type_oid(&self) -> u32 {
        oid::INT8_ARRAY
    }
}

impl ToSql for Vec<f32> {
    fn to_sql(&self) -> PgValue {
        PgValue::Array(self.iter().map(|v| v.to_sql()).collect())
    }
    fn type_oid(&self) -> u32 {
        oid::FLOAT4_ARRAY
    }
}

impl ToSql for Vec<f64> {
    fn to_sql(&self) -> PgValue {
        PgValue::Array(self.iter().map(|v| v.to_sql()).collect())
    }
    fn type_oid(&self) -> u32 {
        oid::FLOAT8_ARRAY
    }
}

impl ToSql for Vec<bool> {
    fn to_sql(&self) -> PgValue {
        PgValue::Array(self.iter().map(|v| v.to_sql()).collect())
    }
    fn type_oid(&self) -> u32 {
        oid::BOOL_ARRAY
    }
}

impl ToSql for Vec<String> {
    fn to_sql(&self) -> PgValue {
        PgValue::Array(self.iter().map(|v| v.to_sql()).collect())
    }
    fn type_oid(&self) -> u32 {
        oid::TEXT_ARRAY
    }
}

impl ToSql for &[i16] {
    fn to_sql(&self) -> PgValue {
        PgValue::Array(self.iter().map(|v| v.to_sql()).collect())
    }
    fn type_oid(&self) -> u32 {
        oid::INT2_ARRAY
    }
}

impl ToSql for &[i32] {
    fn to_sql(&self) -> PgValue {
        PgValue::Array(self.iter().map(|v| v.to_sql()).collect())
    }
    fn type_oid(&self) -> u32 {
        oid::INT4_ARRAY
    }
}

impl ToSql for &[i64] {
    fn to_sql(&self) -> PgValue {
        PgValue::Array(self.iter().map(|v| v.to_sql()).collect())
    }
    fn type_oid(&self) -> u32 {
        oid::INT8_ARRAY
    }
}

impl ToSql for &[f32] {
    fn to_sql(&self) -> PgValue {
        PgValue::Array(self.iter().map(|v| v.to_sql()).collect())
    }
    fn type_oid(&self) -> u32 {
        oid::FLOAT4_ARRAY
    }
}

impl ToSql for &[f64] {
    fn to_sql(&self) -> PgValue {
        PgValue::Array(self.iter().map(|v| v.to_sql()).collect())
    }
    fn type_oid(&self) -> u32 {
        oid::FLOAT8_ARRAY
    }
}

impl ToSql for &[bool] {
    fn to_sql(&self) -> PgValue {
        PgValue::Array(self.iter().map(|v| v.to_sql()).collect())
    }
    fn type_oid(&self) -> u32 {
        oid::BOOL_ARRAY
    }
}

// ─── Network Type ToSql Implementations ───────────────────────

impl ToSql for std::net::IpAddr {
    fn to_sql(&self) -> PgValue {
        PgValue::Inet(self.to_string())
    }
    fn type_oid(&self) -> u32 {
        oid::INET
    }
}

impl ToSql for std::net::Ipv4Addr {
    fn to_sql(&self) -> PgValue {
        PgValue::Inet(self.to_string())
    }
    fn type_oid(&self) -> u32 {
        oid::INET
    }
}

impl ToSql for std::net::Ipv6Addr {
    fn to_sql(&self) -> PgValue {
        PgValue::Inet(self.to_string())
    }
    fn type_oid(&self) -> u32 {
        oid::INET
    }
}

// ─── MacAddr / Point ToSql Implementations ────────────────────

impl ToSql for [u8; 6] {
    fn to_sql(&self) -> PgValue {
        PgValue::MacAddr(*self)
    }
    fn type_oid(&self) -> u32 {
        oid::MACADDR
    }
}

impl ToSql for (f64, f64) {
    fn to_sql(&self) -> PgValue {
        PgValue::Point {
            x: self.0,
            y: self.1,
        }
    }
    fn type_oid(&self) -> u32 {
        oid::POINT
    }
}

// ─── Chrono ToSql Implementations ────────────────────────────

/// PostgreSQL epoch offset: 2000-01-01T00:00:00 UTC − Unix epoch = 946,684,800 seconds.
#[cfg(feature = "chrono")]
const PG_EPOCH_OFFSET_SECS: i64 = 946_684_800;

#[cfg(feature = "chrono")]
impl ToSql for chrono::NaiveDateTime {
    fn to_sql(&self) -> PgValue {
        let unix_secs = self.and_utc().timestamp();
        let sub_micros = self.and_utc().timestamp_subsec_micros() as i64;
        let pg_micros = (unix_secs - PG_EPOCH_OFFSET_SECS) * 1_000_000 + sub_micros;
        PgValue::Timestamp(pg_micros)
    }
    fn type_oid(&self) -> u32 {
        oid::TIMESTAMP
    }
}

// ─── rust_decimal ToSql Implementations ──────────────────────

#[cfg(feature = "decimal")]
impl ToSql for rust_decimal::Decimal {
    fn to_sql(&self) -> PgValue {
        PgValue::Numeric(self.to_string())
    }
    fn type_oid(&self) -> u32 {
        oid::NUMERIC
    }
}

// ─── FromSql Implementations ─────────────────────────────────

impl FromSql for i16 {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Int2(v) => Ok(*v),
            PgValue::Text(s) => s
                .parse()
                .map_err(|_| PgError::TypeConversion("Not an i16".into())),
            _ => Err(PgError::TypeConversion("Cannot convert to i16".into())),
        }
    }
}

impl FromSql for i32 {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Int4(v) => Ok(*v),
            PgValue::Int2(v) => Ok(*v as i32),
            PgValue::Oid(v) => i32::try_from(*v)
                .map_err(|_| PgError::TypeConversion(format!("OID {} does not fit in i32", v))),
            PgValue::Text(s) => s
                .parse()
                .map_err(|_| PgError::TypeConversion("Not an i32".into())),
            _ => Err(PgError::TypeConversion("Cannot convert to i32".into())),
        }
    }
}

impl FromSql for i64 {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Int8(v) => Ok(*v),
            PgValue::Int4(v) => Ok(*v as i64),
            PgValue::Int2(v) => Ok(*v as i64),
            PgValue::Oid(v) => Ok(i64::from(*v)),
            PgValue::Text(s) => s
                .parse()
                .map_err(|_| PgError::TypeConversion("Not an i64".into())),
            _ => Err(PgError::TypeConversion("Cannot convert to i64".into())),
        }
    }
}

impl FromSql for u32 {
    /// Reads an `oid` value (or a non-negative integer that fits).
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        let out_of_range = || PgError::TypeConversion("value does not fit in u32".into());
        match value {
            PgValue::Oid(v) => Ok(*v),
            PgValue::Int2(v) => u32::try_from(*v).map_err(|_| out_of_range()),
            PgValue::Int4(v) => u32::try_from(*v).map_err(|_| out_of_range()),
            PgValue::Int8(v) => u32::try_from(*v).map_err(|_| out_of_range()),
            PgValue::Text(s) => s
                .parse()
                .map_err(|_| PgError::TypeConversion("Not a u32".into())),
            _ => Err(PgError::TypeConversion("Cannot convert to u32".into())),
        }
    }
}

impl FromSql for f32 {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Float4(v) => Ok(*v),
            PgValue::Text(s) => s
                .parse()
                .map_err(|_| PgError::TypeConversion("Not an f32".into())),
            _ => Err(PgError::TypeConversion("Cannot convert to f32".into())),
        }
    }
}

impl FromSql for f64 {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Float8(v) => Ok(*v),
            PgValue::Float4(v) => Ok(*v as f64),
            PgValue::Int4(v) => Ok(*v as f64),
            PgValue::Int8(v) => Ok(*v as f64),
            PgValue::Text(s) => s
                .parse()
                .map_err(|_| PgError::TypeConversion("Not an f64".into())),
            _ => Err(PgError::TypeConversion("Cannot convert to f64".into())),
        }
    }
}

impl FromSql for bool {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Bool(v) => Ok(*v),
            PgValue::Text(s) => Ok(s == "t" || s == "true" || s == "1"),
            _ => Err(PgError::TypeConversion("Cannot convert to bool".into())),
        }
    }
}

impl FromSql for String {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Text(s) => Ok(s.clone()),
            PgValue::Json(s) => Ok(s.clone()),
            PgValue::Inet(s) => Ok(s.clone()),
            PgValue::Numeric(s) => Ok(s.clone()),
            PgValue::Range(s) => Ok(s.clone()),
            PgValue::Oid(v) => Ok(v.to_string()),
            PgValue::Int2(v) => Ok(v.to_string()),
            PgValue::Int4(v) => Ok(v.to_string()),
            PgValue::Int8(v) => Ok(v.to_string()),
            PgValue::Float4(v) => Ok(v.to_string()),
            PgValue::Float8(v) => Ok(v.to_string()),
            PgValue::Bool(v) => Ok(v.to_string()),
            PgValue::Uuid(b) => Ok(format_uuid(b)),
            PgValue::Null => Err(PgError::TypeConversion(
                "Cannot convert NULL to String".into(),
            )),
            _ => Err(PgError::TypeConversion("Cannot convert to String".into())),
        }
    }
}

impl<T: FromSql> FromSql for Option<T> {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        if value.is_null() {
            Ok(None)
        } else {
            T::from_sql(value).map(Some)
        }
    }
}

impl FromSql for Vec<u8> {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Bytes(b) => Ok(b.clone()),
            PgValue::Null => Err(PgError::TypeConversion(
                "Cannot convert NULL to Vec<u8>".into(),
            )),
            _ => Err(PgError::TypeConversion("Cannot convert to Vec<u8>".into())),
        }
    }
}

impl FromSql for [u8; 16] {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Uuid(b) => Ok(*b),
            PgValue::Null => Err(PgError::TypeConversion(
                "Cannot convert NULL to [u8; 16]".into(),
            )),
            _ => Err(PgError::TypeConversion("Cannot convert to [u8; 16]".into())),
        }
    }
}

// ─── Array FromSql Implementations ────────────────────────────

impl FromSql for Vec<i16> {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Array(arr) => arr.iter().map(i16::from_sql).collect(),
            PgValue::Null => Err(PgError::TypeConversion(
                "Cannot convert NULL to Vec<i16>".into(),
            )),
            _ => Err(PgError::TypeConversion("Cannot convert to Vec<i16>".into())),
        }
    }
}

impl FromSql for Vec<i32> {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Array(arr) => arr.iter().map(i32::from_sql).collect(),
            PgValue::Null => Err(PgError::TypeConversion(
                "Cannot convert NULL to Vec<i32>".into(),
            )),
            _ => Err(PgError::TypeConversion("Cannot convert to Vec<i32>".into())),
        }
    }
}

impl FromSql for Vec<i64> {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Array(arr) => arr.iter().map(i64::from_sql).collect(),
            PgValue::Null => Err(PgError::TypeConversion(
                "Cannot convert NULL to Vec<i64>".into(),
            )),
            _ => Err(PgError::TypeConversion("Cannot convert to Vec<i64>".into())),
        }
    }
}

impl FromSql for Vec<f32> {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Array(arr) => arr.iter().map(f32::from_sql).collect(),
            PgValue::Null => Err(PgError::TypeConversion(
                "Cannot convert NULL to Vec<f32>".into(),
            )),
            _ => Err(PgError::TypeConversion("Cannot convert to Vec<f32>".into())),
        }
    }
}

impl FromSql for Vec<f64> {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Array(arr) => arr.iter().map(f64::from_sql).collect(),
            PgValue::Null => Err(PgError::TypeConversion(
                "Cannot convert NULL to Vec<f64>".into(),
            )),
            _ => Err(PgError::TypeConversion("Cannot convert to Vec<f64>".into())),
        }
    }
}

impl FromSql for Vec<bool> {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Array(arr) => arr.iter().map(bool::from_sql).collect(),
            PgValue::Null => Err(PgError::TypeConversion(
                "Cannot convert NULL to Vec<bool>".into(),
            )),
            _ => Err(PgError::TypeConversion(
                "Cannot convert to Vec<bool>".into(),
            )),
        }
    }
}

impl FromSql for Vec<String> {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Array(arr) => arr.iter().map(String::from_sql).collect(),
            PgValue::Null => Err(PgError::TypeConversion(
                "Cannot convert NULL to Vec<String>".into(),
            )),
            _ => Err(PgError::TypeConversion(
                "Cannot convert to Vec<String>".into(),
            )),
        }
    }
}

// ─── Network Type FromSql Implementations ─────────────────────

impl FromSql for std::net::IpAddr {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Inet(s) => {
                let addr_str = s.split('/').next().unwrap_or(s);
                addr_str
                    .parse()
                    .map_err(|_| PgError::TypeConversion(format!("Invalid IP address: {}", s)))
            }
            PgValue::Null => Err(PgError::TypeConversion(
                "Cannot convert NULL to IpAddr".into(),
            )),
            _ => Err(PgError::TypeConversion("Cannot convert to IpAddr".into())),
        }
    }
}

impl FromSql for std::net::Ipv4Addr {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Inet(s) => {
                let addr_str = s.split('/').next().unwrap_or(s);
                addr_str
                    .parse()
                    .map_err(|_| PgError::TypeConversion(format!("Invalid IPv4 address: {}", s)))
            }
            PgValue::Null => Err(PgError::TypeConversion(
                "Cannot convert NULL to Ipv4Addr".into(),
            )),
            _ => Err(PgError::TypeConversion("Cannot convert to Ipv4Addr".into())),
        }
    }
}

impl FromSql for std::net::Ipv6Addr {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Inet(s) => {
                let addr_str = s.split('/').next().unwrap_or(s);
                addr_str
                    .parse()
                    .map_err(|_| PgError::TypeConversion(format!("Invalid IPv6 address: {}", s)))
            }
            PgValue::Null => Err(PgError::TypeConversion(
                "Cannot convert NULL to Ipv6Addr".into(),
            )),
            _ => Err(PgError::TypeConversion("Cannot convert to Ipv6Addr".into())),
        }
    }
}

// ─── MacAddr / Point FromSql ──────────────────────────────────

impl FromSql for [u8; 6] {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::MacAddr(bytes) => Ok(*bytes),
            PgValue::Null => Err(PgError::TypeConversion(
                "Cannot convert NULL to [u8; 6]".into(),
            )),
            _ => Err(PgError::TypeConversion(
                "Cannot convert to [u8; 6] (MacAddr)".into(),
            )),
        }
    }
}

impl FromSql for (f64, f64) {
    fn from_sql(value: &PgValue) -> PgResult<Self> {
        match value {
            PgValue::Point { x, y } => Ok((*x, *y)),
            PgValue::Null => Err(PgError::TypeConversion(
                "Cannot convert NULL to (f64, f64)".into(),
            )),
            _ => Err(PgError::TypeConversion(
                "Cannot convert to (f64, f64) (Point)".into(),
            )),
        }
    }
}

// ─── Backward Compatibility ──────────────────────────────────

/// Convenience trait for converting Rust types to PgValue parameters.
/// Kept for backward compatibility — prefer `ToSql` for new code.
pub trait ToParam {
    fn to_param(&self) -> PgValue;
}

impl<T: ToSql> ToParam for T {
    fn to_param(&self) -> PgValue {
        self.to_sql()
    }
}

// ─── MacAddr / Point Text Parsing ─────────────────────────────

/// Parse a MAC address from text format "xx:xx:xx:xx:xx:xx" or "xx-xx-xx-xx-xx-xx".
fn parse_macaddr_text(s: &str) -> PgResult<[u8; 6]> {
    let parts: Vec<&str> = if s.contains(':') {
        s.split(':').collect()
    } else if s.contains('-') {
        s.split('-').collect()
    } else {
        return Err(PgError::TypeConversion(format!(
            "Invalid MAC address format: {}",
            s
        )));
    };
    if parts.len() != 6 {
        return Err(PgError::TypeConversion(format!(
            "Invalid MAC address: {}",
            s
        )));
    }
    let mut bytes = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        bytes[i] = u8::from_str_radix(part, 16)
            .map_err(|_| PgError::TypeConversion(format!("Invalid MAC address hex: {}", part)))?;
    }
    Ok(bytes)
}

/// Parse a MACADDR8 from text format "xx:xx:xx:xx:xx:xx:xx:xx".
fn parse_macaddr8_text(s: &str) -> PgResult<[u8; 8]> {
    let parts: Vec<&str> = if s.contains(':') {
        s.split(':').collect()
    } else if s.contains('-') {
        s.split('-').collect()
    } else {
        return Err(PgError::TypeConversion(format!(
            "Invalid MACADDR8 format: {}",
            s
        )));
    };
    if parts.len() != 8 {
        return Err(PgError::TypeConversion(format!("Invalid MACADDR8: {}", s)));
    }
    let mut bytes = [0u8; 8];
    for (i, part) in parts.iter().enumerate() {
        bytes[i] = u8::from_str_radix(part, 16)
            .map_err(|_| PgError::TypeConversion(format!("Invalid MACADDR8 hex: {}", part)))?;
    }
    Ok(bytes)
}

/// Parse a point from text format "(x,y)".
fn parse_point_text(s: &str) -> PgResult<(f64, f64)> {
    let trimmed = s.trim();
    let inner = if trimmed.starts_with('(') && trimmed.ends_with(')') {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    };
    let comma = inner
        .find(',')
        .ok_or_else(|| PgError::TypeConversion(format!("Invalid point format: {}", s)))?;
    let x: f64 = inner[..comma]
        .trim()
        .parse()
        .map_err(|_| PgError::TypeConversion(format!("Invalid point x: {}", &inner[..comma])))?;
    let y: f64 = inner[comma + 1..].trim().parse().map_err(|_| {
        PgError::TypeConversion(format!("Invalid point y: {}", &inner[comma + 1..]))
    })?;
    Ok((x, y))
}

// ─── Binary NUMERIC Formatting ────────────────────────────────

/// NUMERIC sign word values (PostgreSQL `numeric.c`).
const NUMERIC_POS: u16 = 0x0000;
const NUMERIC_NEG: u16 = 0x4000;
const NUMERIC_NAN: u16 = 0xC000;
const NUMERIC_PINF: u16 = 0xD000;
const NUMERIC_NINF: u16 = 0xF000;
/// Largest display scale PostgreSQL can represent (`NUMERIC_DSCALE_MASK`).
const NUMERIC_DSCALE_MAX: u16 = 0x3FFF;
/// Base of one NUMERIC digit group.
const NBASE: u16 = 10_000;

/// Format a PostgreSQL binary NUMERIC value to a decimal string — exactly
/// the server's own text rendering (`numeric_out`).
///
/// PostgreSQL stores NUMERIC as base-10000 digit groups: the value is
/// `Σ digits[i] · 10000^(weight − i)`, so `weight` is the power of the first
/// group and may be negative (e.g. 0.00000001 = 1 · 10000⁻² has
/// `weight = −2`, `digits = [1]`).  Groups outside `digits` are zero.
/// `dscale` is the number of decimal digits shown after the point.
fn format_numeric_binary(weight: i16, sign: u16, dscale: u16, digits: &[u16]) -> PgResult<String> {
    use std::fmt::Write as _;

    match sign {
        NUMERIC_POS | NUMERIC_NEG => {}
        NUMERIC_NAN => return Ok("NaN".to_string()),
        NUMERIC_PINF => return Ok("Infinity".to_string()),
        NUMERIC_NINF => return Ok("-Infinity".to_string()),
        _ => {
            return Err(PgError::TypeConversion(format!(
                "invalid NUMERIC sign 0x{:04x}",
                sign
            )));
        }
    }
    if dscale > NUMERIC_DSCALE_MAX {
        return Err(PgError::TypeConversion(format!(
            "invalid NUMERIC display scale {}",
            dscale
        )));
    }
    if let Some(d) = digits.iter().find(|&&d| d >= NBASE) {
        return Err(PgError::TypeConversion(format!(
            "invalid NUMERIC digit group {}",
            d
        )));
    }

    // Work in i32: `weight + 1` overflows i16 for weight = i16::MAX.
    let weight = i32::from(weight);
    let dscale = usize::from(dscale);
    let group = |i: i32| -> u16 {
        usize::try_from(i)
            .ok()
            .and_then(|i| digits.get(i).copied())
            .unwrap_or(0)
    };

    let int_groups = usize::try_from(weight + 1).unwrap_or(0);
    let mut out = String::with_capacity(2 + int_groups * 4 + 1 + dscale + 4);
    if sign == NUMERIC_NEG {
        out.push('-');
    }

    // Integer part: groups 0..=weight; the first one without leading zeros.
    if weight < 0 {
        out.push('0');
    } else {
        let _ = write!(out, "{}", group(0));
        for i in 1..=weight {
            let _ = write!(out, "{:04}", group(i));
        }
    }

    // Fractional part: groups weight+1, weight+2, … — for weight < −1 the
    // first −(weight+1) of these are leading zero groups — truncated to
    // `dscale` digits.
    if dscale > 0 {
        out.push('.');
        let frac_start = out.len();
        let mut i = weight + 1;
        while out.len() - frac_start < dscale {
            let _ = write!(out, "{:04}", group(i));
            i += 1;
        }
        out.truncate(frac_start + dscale);
    }

    Ok(out)
}

// ─── Binary Array Parsing ─────────────────────────────────────

/// Most dimensions a PostgreSQL array can have (`MAXDIM`).
const MAX_ARRAY_DIMS: usize = 6;

/// Parse a PostgreSQL binary array value whose elements must be of type
/// `element_oid` (a scalar type, so this never recurses into arrays).
///
/// Binary array format:
///   ndim (i32) + flags (i32) + element_oid (i32)
///   for each dimension: len (i32) + lower_bound (i32)
///   for each element: len (i32) + data (len bytes), or len=-1 for NULL
///
/// The header is validated before anything is allocated: at most
/// [`MAX_ARRAY_DIMS`] dimensions, non-negative lengths, no lower-bound
/// overflow, the declared element type, and an element count that the
/// remaining bytes can hold (each element needs at least its 4-byte
/// length).  Multi-dimensional arrays are returned as nested arrays.
fn parse_binary_array(element_oid: u32, data: &[u8]) -> PgResult<PgValue> {
    let bad = |detail: String| PgError::TypeConversion(format!("invalid binary array: {}", detail));
    let mut r = crate::codec::MsgReader::new(data, "array");
    let ndim = r.read_i32().map_err(|_| bad("truncated header".into()))?;
    let flags = r.read_i32().map_err(|_| bad("truncated header".into()))?;
    let elem = r.read_u32().map_err(|_| bad("truncated header".into()))?;
    let ndim = usize::try_from(ndim)
        .ok()
        .filter(|&n| n <= MAX_ARRAY_DIMS)
        .ok_or_else(|| bad(format!("{} dimensions", ndim)))?;
    if flags != 0 && flags != 1 {
        return Err(bad(format!("flags {}", flags)));
    }
    if elem != element_oid {
        return Err(bad(format!(
            "element type {} where {} was expected",
            elem, element_oid
        )));
    }

    let mut dims = [0usize; MAX_ARRAY_DIMS];
    let mut total: usize = if ndim == 0 { 0 } else { 1 };
    for dim in dims.iter_mut().take(ndim) {
        let len = r
            .read_i32()
            .map_err(|_| bad("truncated dimensions".into()))?;
        let lower = r
            .read_i32()
            .map_err(|_| bad("truncated dimensions".into()))?;
        let len_usize =
            usize::try_from(len).map_err(|_| bad(format!("dimension length {}", len)))?;
        if lower.checked_add(len).is_none() {
            return Err(bad(format!(
                "lower bound {} + length {} overflows",
                lower, len
            )));
        }
        *dim = len_usize;
        total = total
            .checked_mul(len_usize)
            .ok_or_else(|| bad("element count overflows".into()))?;
    }
    if total > r.remaining() / 4 {
        return Err(bad(format!(
            "{} elements cannot fit in {} bytes",
            total,
            r.remaining()
        )));
    }

    let mut values = Vec::with_capacity(total);
    for _ in 0..total {
        let len = r.read_i32().map_err(|_| bad("truncated element".into()))?;
        if len == -1 {
            values.push(PgValue::Null);
            continue;
        }
        let len = usize::try_from(len).map_err(|_| bad(format!("element length {}", len)))?;
        let bytes = r
            .read_bytes(len)
            .map_err(|_| bad("truncated element".into()))?;
        values.push(PgValue::from_binary(element_oid, bytes)?);
    }
    if r.remaining() != 0 {
        return Err(bad(format!("{} trailing bytes", r.remaining())));
    }

    // Nest row-major: the innermost dimension groups consecutive elements.
    if total > 0 {
        for &d in dims[1..ndim].iter().rev() {
            let mut grouped = Vec::with_capacity(values.len() / d);
            let mut it = values.into_iter();
            loop {
                let chunk: Vec<PgValue> = it.by_ref().take(d).collect();
                if chunk.is_empty() {
                    break;
                }
                grouped.push(PgValue::Array(chunk));
            }
            values = grouped;
        }
    }
    Ok(PgValue::Array(values))
}

// ─── UUID Formatting/Parsing ─────────────────────────────────

/// Format a 16-byte UUID as a string: xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx
fn format_uuid(bytes: &[u8; 16]) -> String {
    fn hex(b: u8) -> (char, char) {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        (
            HEX[(b >> 4) as usize] as char,
            HEX[(b & 0xf) as usize] as char,
        )
    }
    let mut s = String::with_capacity(36);
    for (i, &b) in bytes.iter().enumerate() {
        if i == 4 || i == 6 || i == 8 || i == 10 {
            s.push('-');
        }
        let (hi, lo) = hex(b);
        s.push(hi);
        s.push(lo);
    }
    s
}

/// Parse a UUID from text format: 32 hex digits, optionally separated by
/// hyphens and optionally wrapped in braces.
fn parse_uuid_text(s: &str) -> PgResult<[u8; 16]> {
    let invalid = || PgError::TypeConversion(format!("Invalid UUID: {:?}", s));
    let inner = s
        .strip_prefix('{')
        .and_then(|t| t.strip_suffix('}'))
        .unwrap_or(s);
    let mut bytes = [0u8; 16];
    let mut n = 0usize;
    for b in inner.bytes() {
        if b == b'-' {
            continue;
        }
        let v = hex_value(b).ok_or_else(invalid)?;
        if n >= 32 {
            return Err(invalid());
        }
        bytes[n / 2] |= if n.is_multiple_of(2) { v << 4 } else { v };
        n += 1;
    }
    if n != 32 {
        return Err(invalid());
    }
    Ok(bytes)
}

// ─── Date/Time Formatting/Parsing ────────────────────────────

/// PostgreSQL epoch: 2000-01-01. Days from Unix epoch (1970-01-01) to PG epoch.
const PG_EPOCH_DAYS: i64 = 10957;
const USECS_PER_SEC: i64 = 1_000_000;
const USECS_PER_MINUTE: i64 = 60 * USECS_PER_SEC;
const USECS_PER_HOUR: i64 = 60 * USECS_PER_MINUTE;
const USECS_PER_DAY: i64 = 24 * USECS_PER_HOUR;

/// Format a PostgreSQL date (days since 2000-01-01) the way the server does
/// with `DateStyle = ISO`: `YYYY-MM-DD`, a ` BC` suffix for years before 1
/// AD, and `infinity` / `-infinity` for `i32::MAX` / `i32::MIN`.
fn format_date(days: i32) -> String {
    match days {
        i32::MAX => "infinity".to_string(),
        i32::MIN => "-infinity".to_string(),
        _ => {
            let (y, m, d) = civil_from_days(i64::from(days) + PG_EPOCH_DAYS);
            let mut s = format_ymd(y, m, d);
            if y <= 0 {
                s.push_str(" BC");
            }
            s
        }
    }
}

/// `YYYY-MM-DD` for astronomical year `y` (year `y ≤ 0` is `1 - y` BC; the
/// caller appends the ` BC` marker).
fn format_ymd(y: i64, m: u32, d: u32) -> String {
    let year = if y <= 0 { 1 - y } else { y };
    format!("{:04}-{:02}-{:02}", year, m, d)
}

/// Format a PostgreSQL time (microseconds since midnight) as HH:MM:SS.ffffff.
fn format_time(us: i64) -> String {
    format_hms(us)
}

/// Format a signed number of microseconds as `[-]HH:MM:SS[.ffffff]` (hours
/// may exceed 24) — a time of day or the time part of an interval.
fn format_hms(us: i64) -> String {
    use std::fmt::Write as _;
    let abs = us.unsigned_abs();
    let secs = abs / 1_000_000;
    let frac = abs % 1_000_000;
    let mut s = String::with_capacity(16);
    if us < 0 {
        s.push('-');
    }
    let _ = write!(
        s,
        "{:02}:{:02}:{:02}",
        secs / 3600,
        secs / 60 % 60,
        secs % 60
    );
    if frac > 0 {
        let _ = write!(s, ".{:06}", frac);
    }
    s
}

/// Format a PostgreSQL timestamp as YYYY-MM-DD HH:MM:SS.ffffff.
fn format_timestamp(us: i64) -> String {
    format_timestamp_with_zone(us, "")
}

/// Format a timestamp followed by `zone`, with `infinity` / `-infinity`
/// and the ` BC` era marker handled as the server does.
fn format_timestamp_with_zone(us: i64, zone: &str) -> String {
    match us {
        i64::MAX => return "infinity".to_string(),
        i64::MIN => return "-infinity".to_string(),
        _ => {}
    }
    let (y, m, d) = civil_from_days(us.div_euclid(USECS_PER_DAY) + PG_EPOCH_DAYS);
    let mut s = format!(
        "{} {}{}",
        format_ymd(y, m, d),
        format_hms(us.rem_euclid(USECS_PER_DAY)),
        zone
    );
    if y <= 0 {
        s.push_str(" BC");
    }
    s
}

/// Format a PostgreSQL timestamptz (rendered in UTC).
fn format_timestamp_tz(us: i64) -> String {
    format_timestamp_with_zone(us, "+00")
}

/// Format a PostgreSQL interval.
fn format_interval(months: i32, days: i32, us: i64) -> String {
    let mut parts = Vec::new();
    if months != 0 {
        let years = months / 12;
        let mons = months % 12;
        if years != 0 {
            parts.push(format!(
                "{} year{}",
                years,
                if years.abs() != 1 { "s" } else { "" }
            ));
        }
        if mons != 0 {
            parts.push(format!(
                "{} mon{}",
                mons,
                if mons.abs() != 1 { "s" } else { "" }
            ));
        }
    }
    if days != 0 {
        parts.push(format!(
            "{} day{}",
            days,
            if days.abs() != 1 { "s" } else { "" }
        ));
    }
    if us != 0 || parts.is_empty() {
        parts.push(format_hms(us));
    }
    parts.join(" ")
}

fn invalid_text(what: &str, s: &str) -> PgError {
    PgError::TypeConversion(format!("Invalid {}: {:?}", what, s))
}

/// An unsigned decimal made only of ASCII digits (at most 18, so it can
/// never overflow an `i64`).
fn parse_digits(s: &str) -> Option<i64> {
    if s.is_empty() || s.len() > 18 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Split an optional leading `+`/`-`: (sign, rest, sign was explicit).
fn split_sign(s: &str) -> (i64, &str, bool) {
    if let Some(rest) = s.strip_prefix('-') {
        (-1, rest, true)
    } else if let Some(rest) = s.strip_prefix('+') {
        (1, rest, true)
    } else {
        (1, s, false)
    }
}

/// `[+-]digits`.
fn parse_signed_int(s: &str) -> Option<i64> {
    let (sign, digits, _) = split_sign(s);
    Some(sign * parse_digits(digits)?)
}

/// `SS[.f…]` with 1–6 fraction digits: (seconds, microseconds).
fn parse_secs_frac(s: &str) -> Option<(i64, i64)> {
    let (int_s, frac_s) = match s.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (s, None),
    };
    let secs = parse_digits(int_s)?;
    let micros = match frac_s {
        None => 0,
        Some(f) if (1..=6).contains(&f.len()) => parse_digits(f)? * 10i64.pow(6 - f.len() as u32),
        Some(_) => return None,
    };
    Some((secs, micros))
}

/// `[+-]SS[.ffffff]` in microseconds.
fn parse_signed_secs_us(s: &str) -> Option<i64> {
    let (sign, rest, _) = split_sign(s);
    let (secs, micros) = parse_secs_frac(rest)?;
    Some(sign * secs.checked_mul(USECS_PER_SEC)?.checked_add(micros)?)
}

/// Unsigned `H:MM[:SS[.ffffff]]` in microseconds, with at most `max_hours`
/// hours.
fn parse_hms_us(s: &str, max_hours: i64) -> Option<i64> {
    let mut it = s.split(':');
    let h = parse_digits(it.next()?)?;
    let m = parse_digits(it.next()?)?;
    let (sec, micros) = match it.next() {
        Some(sec) => parse_secs_frac(sec)?,
        None => (0, 0),
    };
    if it.next().is_some() || h > max_hours || m > 59 || sec > 60 {
        return None;
    }
    h.checked_mul(USECS_PER_HOUR)?
        .checked_add(m * USECS_PER_MINUTE + sec * USECS_PER_SEC + micros)
}

/// `[+-]H:MM:SS[.ffffff]` (an interval's time field) in microseconds.
fn parse_signed_hms_us(s: &str) -> Option<i64> {
    let (sign, rest, _) = split_sign(s);
    Some(sign * parse_hms_us(rest, i64::MAX / USECS_PER_HOUR)?)
}

/// Strip the ` BC` era marker the server appends to dates before 1 AD.
fn strip_bc(s: &str) -> (&str, bool) {
    match s.strip_suffix(" BC") {
        Some(rest) => (rest, true),
        None => (s, false),
    }
}

/// Days in month `m` of astronomical year `y` (proleptic Gregorian).
fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 => 29,
        _ => 28,
    }
}

/// ISO `YYYY-MM-DD` (the year may have more than four digits; `bc` = the
/// date carried a ` BC` marker) to days since 1970-01-01.  Rejects month 0
/// or 13, day 0 and days past the end of the month.
fn parse_ymd(s: &str, bc: bool) -> Option<i64> {
    let mut parts = s.splitn(3, '-');
    let (y, m, d) = (parts.next()?, parts.next()?, parts.next()?);
    if y.len() > 9 {
        return None;
    }
    let (y, m, d) = (parse_digits(y)?, parse_digits(m)?, parse_digits(d)?);
    if y == 0 || !(1..=12).contains(&m) || d == 0 {
        return None;
    }
    let year = if bc { 1 - y } else { y };
    let (m, d) = (m as u32, d as u32);
    if d > days_in_month(year, m) {
        return None;
    }
    Some(days_from_civil(year, m, d))
}

/// Parse an ISO date (`DateStyle = ISO`) to PG days since 2000-01-01:
/// `YYYY-MM-DD`, optionally with ` BC`, or `infinity` / `-infinity`
/// (`i32::MAX` / `i32::MIN`, as in the binary format).
fn parse_date_text(s: &str) -> PgResult<i32> {
    match s {
        "infinity" => return Ok(i32::MAX),
        "-infinity" => return Ok(i32::MIN),
        _ => {}
    }
    let (body, bc) = strip_bc(s);
    parse_ymd(body, bc)
        .and_then(|days| i32::try_from(days - PG_EPOCH_DAYS).ok())
        .filter(|&d| d != i32::MAX && d != i32::MIN)
        .ok_or_else(|| invalid_text("date", s))
}

/// Parse HH:MM:SS[.ffffff] to microseconds since midnight (up to 24:00:00).
fn parse_time_text(s: &str) -> PgResult<i64> {
    parse_hms_us(s, 24)
        .filter(|&us| us <= USECS_PER_DAY)
        .ok_or_else(|| invalid_text("time", s))
}

/// Parse a UTC offset `±HH`, `±HH:MM`, `±HH:MM:SS` or `±HHMM` into
/// seconds east of UTC.
fn parse_utc_offset(s: &str) -> Option<i64> {
    let (sign, rest, explicit) = split_sign(s);
    if !explicit || !rest.is_ascii() {
        return None;
    }
    let (h, m, sec) = if rest.len() == 4 && !rest.contains(':') {
        (parse_digits(&rest[..2])?, parse_digits(&rest[2..])?, 0)
    } else {
        let mut it = rest.split(':');
        let h = parse_digits(it.next()?)?;
        let m = it.next().map_or(Some(0), parse_digits)?;
        let sec = it.next().map_or(Some(0), parse_digits)?;
        if it.next().is_some() {
            return None;
        }
        (h, m, sec)
    };
    if h > 23 || m > 59 || sec > 59 {
        return None;
    }
    Some(sign * (h * 3600 + m * 60 + sec))
}

/// Parse an ISO timestamp (`DateStyle = ISO`) to microseconds since
/// 2000-01-01 00:00 — UTC for `with_tz`, whose value must carry a UTC
/// offset (`+07`, `-03:30`, `+05:53:28`, …) that is applied; a plain
/// timestamp must not have one.  Accepts a variable-length fraction (up to
/// microseconds), ` BC`, and `infinity` / `-infinity` (`i64::MAX` /
/// `i64::MIN`, as in the binary format).
fn parse_timestamp_text(s: &str, with_tz: bool) -> PgResult<i64> {
    match s {
        "infinity" => return Ok(i64::MAX),
        "-infinity" => return Ok(i64::MIN),
        _ => {}
    }
    let what = if with_tz { "timestamptz" } else { "timestamp" };
    let parse = || -> Option<i64> {
        let (body, bc) = strip_bc(s);
        let (date, rest) = body.split_once(' ').or_else(|| body.split_once('T'))?;
        let days = parse_ymd(date, bc)?;
        let (time, offset) = match rest.find(['+', '-']) {
            Some(i) => (&rest[..i], Some(&rest[i..])),
            None => (rest, None),
        };
        let time_us = parse_hms_us(time, 24).filter(|&us| us <= USECS_PER_DAY)?;
        let offset_secs = match (offset, with_tz) {
            (Some(o), true) => parse_utc_offset(o)?,
            (None, false) => 0,
            _ => return None,
        };
        (days - PG_EPOCH_DAYS)
            .checked_mul(USECS_PER_DAY)?
            .checked_add(time_us)?
            .checked_sub(offset_secs * USECS_PER_SEC)
            .filter(|&us| us != i64::MAX && us != i64::MIN)
    };
    parse().ok_or_else(|| invalid_text(what, s))
}

/// Accumulates interval fields with overflow checks.
#[derive(Default)]
struct IntervalAcc {
    months: i64,
    days: i64,
    us: i64,
}

impl IntervalAcc {
    fn add_months(&mut self, v: i64) -> Option<()> {
        self.months = self.months.checked_add(v)?;
        Some(())
    }
    fn add_days(&mut self, v: i64) -> Option<()> {
        self.days = self.days.checked_add(v)?;
        Some(())
    }
    fn add_us(&mut self, v: i64) -> Option<()> {
        self.us = self.us.checked_add(v)?;
        Some(())
    }
    fn negate(&mut self) -> Option<()> {
        self.months = self.months.checked_neg()?;
        self.days = self.days.checked_neg()?;
        self.us = self.us.checked_neg()?;
        Some(())
    }
    fn finish(self) -> Option<(i32, i32, i64)> {
        Some((
            i32::try_from(self.months).ok()?,
            i32::try_from(self.days).ok()?,
            self.us,
        ))
    }
}

/// Parse a PostgreSQL interval in the output format of any `IntervalStyle`:
/// - `postgres`: `1 year 2 mons -3 days -04:05:06`
/// - `postgres_verbose`: `@ 1 year 2 mons -3 days 4 hours 5 mins 6.5 secs ago`
/// - `sql_standard`: `1-2`, `-3 4:05:06`, `+1-2 -3 +4:05:06`
/// - `iso_8601`: `P1Y2M-3DT4H5M6.5S`
///
/// Anything else is an error — never a silently zero interval.
fn parse_interval_text(s: &str) -> PgResult<(i32, i32, i64)> {
    let t = s.trim();
    let mut acc = IntervalAcc::default();
    let parsed = if let Some(iso) = t.strip_prefix('P') {
        parse_iso_interval(iso, &mut acc)
    } else if t.bytes().any(|b| b.is_ascii_alphabetic()) || t.starts_with('@') {
        parse_unit_interval(t, &mut acc)
    } else {
        parse_sql_standard_interval(t, &mut acc)
    };
    parsed
        .and_then(|()| acc.finish())
        .ok_or_else(|| invalid_text("interval", s))
}

/// `postgres` / `postgres_verbose` style: `<number> <unit>` pairs and an
/// optional signed `H:MM:SS` field; verbose style starts with `@` and a
/// trailing `ago` negates the whole interval.
fn parse_unit_interval(t: &str, acc: &mut IntervalAcc) -> Option<()> {
    let (t, verbose) = match t.strip_prefix('@') {
        Some(rest) => (rest.trim_start(), true),
        None => (t, false),
    };
    let (t, ago) = match t.strip_suffix("ago") {
        Some(rest) if verbose => (rest.trim_end(), true),
        _ => (t, false),
    };
    let mut tokens = t.split_whitespace().peekable();
    tokens.peek()?;
    while let Some(tok) = tokens.next() {
        if tok.contains(':') {
            acc.add_us(parse_signed_hms_us(tok)?)?;
            continue;
        }
        let Some(unit) = tokens.next() else {
            // `@ 0` — the verbose rendering of a zero interval.
            return (verbose && parse_signed_int(tok)? == 0).then_some(());
        };
        match unit.to_ascii_lowercase().as_str() {
            "year" | "years" => acc.add_months(parse_signed_int(tok)?.checked_mul(12)?)?,
            "mon" | "mons" | "month" | "months" => acc.add_months(parse_signed_int(tok)?)?,
            "week" | "weeks" => acc.add_days(parse_signed_int(tok)?.checked_mul(7)?)?,
            "day" | "days" => acc.add_days(parse_signed_int(tok)?)?,
            "hour" | "hours" => acc.add_us(parse_signed_int(tok)?.checked_mul(USECS_PER_HOUR)?)?,
            "min" | "mins" | "minute" | "minutes" => {
                acc.add_us(parse_signed_int(tok)?.checked_mul(USECS_PER_MINUTE)?)?
            }
            "sec" | "secs" | "second" | "seconds" => acc.add_us(parse_signed_secs_us(tok)?)?,
            _ => return None,
        }
    }
    if ago {
        acc.negate()?;
    }
    Some(())
}

/// `sql_standard` style: `[Y-M] [D] [H:MM:SS]`.  A leading `-` applies to
/// every field when no other field carries an explicit sign (otherwise each
/// field has its own sign), exactly as the server reads and writes it.
fn parse_sql_standard_interval(t: &str, acc: &mut IntervalAcc) -> Option<()> {
    let tokens: Vec<&str> = t.split_whitespace().collect();
    let first = tokens.first()?;
    let negate_all =
        first.starts_with('-') && tokens[1..].iter().all(|tok| !tok.starts_with(['+', '-']));
    // Fields must appear in order: year-month, day, time.
    let mut stage = 0;
    for tok in &tokens {
        let (sign, body, _) = split_sign(tok);
        let sign = if negate_all { -1 } else { sign };
        if body.contains(':') {
            if stage > 2 {
                return None;
            }
            stage = 3;
            acc.add_us(sign * parse_hms_us(body, i64::MAX / USECS_PER_HOUR)?)?;
        } else if let Some((y, m)) = body.split_once('-') {
            if stage > 0 {
                return None;
            }
            stage = 1;
            let months = parse_digits(y)?
                .checked_mul(12)?
                .checked_add(parse_digits(m)?)?;
            acc.add_months(sign * months)?;
        } else {
            if stage > 1 {
                return None;
            }
            stage = 2;
            acc.add_days(sign * parse_digits(body)?)?;
        }
    }
    Some(())
}

/// `iso_8601` style after the leading `P`: `[nY][nM][nW][nD][T[nH][nM][n.nS]]`
/// with optionally signed numbers (a fraction only on seconds).
fn parse_iso_interval(t: &str, acc: &mut IntervalAcc) -> Option<()> {
    let mut rest = t;
    let mut in_time = false;
    let mut any = false;
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix('T') {
            if in_time {
                return None;
            }
            in_time = true;
            rest = r;
            continue;
        }
        let end = rest.find(|c: char| !(c.is_ascii_digit() || matches!(c, '+' | '-' | '.')))?;
        let (num, r) = rest.split_at(end);
        let unit = r.chars().next()?;
        rest = &r[unit.len_utf8()..];
        any = true;
        match (in_time, unit) {
            (false, 'Y') => acc.add_months(parse_signed_int(num)?.checked_mul(12)?)?,
            (false, 'M') => acc.add_months(parse_signed_int(num)?)?,
            (false, 'W') => acc.add_days(parse_signed_int(num)?.checked_mul(7)?)?,
            (false, 'D') => acc.add_days(parse_signed_int(num)?)?,
            (true, 'H') => acc.add_us(parse_signed_int(num)?.checked_mul(USECS_PER_HOUR)?)?,
            (true, 'M') => acc.add_us(parse_signed_int(num)?.checked_mul(USECS_PER_MINUTE)?)?,
            (true, 'S') => acc.add_us(parse_signed_secs_us(num)?)?,
            _ => return None,
        }
    }
    any.then_some(())
}

/// Parse a boolean in text format (`t`/`f` from the server; the other
/// spellings PostgreSQL accepts as input are tolerated).
fn parse_bool_text(s: &str) -> PgResult<bool> {
    match s {
        "t" | "true" | "1" | "y" | "yes" | "on" => Ok(true),
        "f" | "false" | "0" | "n" | "no" | "off" => Ok(false),
        _ => Err(invalid_text("boolean", s)),
    }
}

// ─── INET / Array Helpers ────────────────────────────────────

/// Format 16 bytes as an IPv6 address (abbreviated).
fn format_ipv6(bytes: &[u8]) -> String {
    // Build 8 groups of 16-bit values
    let mut groups = [0u16; 8];
    for i in 0..8 {
        groups[i] = u16::from_be_bytes([bytes[i * 2], bytes[i * 2 + 1]]);
    }
    // Simple formatting (no zero-compression for correctness)
    groups
        .iter()
        .map(|g| format!("{:x}", g))
        .collect::<Vec<_>>()
        .join(":")
}

/// Encode an INET/CIDR text value into PostgreSQL binary format.
///
/// Accepts strings like `"192.168.1.0/24"`, `"10.0.0.1"`,
/// `"::1"`, `"2001:db8::/32"`.
pub fn encode_inet_binary(s: &str) -> PgResult<Vec<u8>> {
    let (addr_part, mask) = if let Some((a, m)) = s.split_once('/') {
        let mask: u8 = m
            .parse()
            .map_err(|_| PgError::TypeConversion(format!("Invalid mask: {}", m)))?;
        (a, Some(mask))
    } else {
        (s, None)
    };

    // Try IPv4 first
    if let Some(bytes) = parse_ipv4(addr_part) {
        let mask = mask.unwrap_or(32);
        Ok(vec![2, mask, 0, 4, bytes[0], bytes[1], bytes[2], bytes[3]])
    } else if let Some(bytes) = parse_ipv6(addr_part) {
        let mask = mask.unwrap_or(128);
        let mut buf = vec![3, mask, 0, 16];
        buf.extend_from_slice(&bytes);
        Ok(buf)
    } else {
        Err(PgError::TypeConversion(format!(
            "Invalid IP address: {}",
            s
        )))
    }
}

/// Parse an IPv4 dotted-decimal string into 4 bytes.
fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.len() != 4 {
        return None;
    }
    let mut bytes = [0u8; 4];
    for (i, part) in parts.iter().enumerate() {
        bytes[i] = part.parse().ok()?;
    }
    Some(bytes)
}

/// Parse an IPv6 address string into 16 bytes.
/// Supports `::` abbreviation.
fn parse_ipv6(s: &str) -> Option<[u8; 16]> {
    let mut bytes = [0u8; 16];

    if s == "::" {
        return Some(bytes); // all zeros
    }

    // Split on `::`
    let (left, right) = if let Some((l, r)) = s.split_once("::") {
        (l, r)
    } else {
        (s, "")
    };

    let left_groups: Vec<&str> = if left.is_empty() {
        Vec::new()
    } else {
        left.split(':').collect()
    };
    let right_groups: Vec<&str> = if right.is_empty() {
        Vec::new()
    } else {
        right.split(':').collect()
    };

    let left_count = left_groups.len();
    let right_count = right_groups.len();

    if s.contains("::") {
        if left_count + right_count > 8 {
            return None;
        }
    } else if left_count != 8 {
        return None;
    }

    // Fill from left
    for (i, group) in left_groups.iter().enumerate() {
        let val = u16::from_str_radix(group, 16).ok()?;
        bytes[i * 2] = (val >> 8) as u8;
        bytes[i * 2 + 1] = val as u8;
    }

    // Fill from right (anchored to the end)
    let right_start = 8 - right_count;
    for (i, group) in right_groups.iter().enumerate() {
        let val = u16::from_str_radix(group, 16).ok()?;
        let idx = (right_start + i) * 2;
        bytes[idx] = (val >> 8) as u8;
        bytes[idx + 1] = val as u8;
    }

    Some(bytes)
}

/// Escape an array element for PostgreSQL text array format.
///
/// PostgreSQL rules:
/// - `NULL` is unquoted.
/// - If the element contains `{`, `}`, `"`, `,`, `\`, or whitespace, or is
///   empty, wrap it in double quotes and escape embedded `"` and `\` by
///   doubling / backslash-escaping.
fn escape_array_element(s: &str) -> String {
    if s.is_empty() || s.eq_ignore_ascii_case("null") || needs_array_quoting(s) {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        for ch in s.chars() {
            if ch == '"' || ch == '\\' {
                out.push('\\');
            }
            out.push(ch);
        }
        out.push('"');
        out
    } else {
        s.to_string()
    }
}

/// Returns true if the string needs quoting inside a PG array literal.
fn needs_array_quoting(s: &str) -> bool {
    s.chars()
        .any(|c| matches!(c, '{' | '}' | ',' | '"' | '\\') || c.is_whitespace())
}

// ─── Calendar Helpers ────────────────────────────────────────

/// Convert a proleptic Gregorian date (astronomical year numbering: year 0
/// is 1 BC) to days since the Unix epoch (1970-01-01).
///
/// Algorithm from <http://howardhinnant.github.io/date_algorithms.html>,
/// in `i64` so no representable PostgreSQL date or timestamp overflows.
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400); // [0, 399]
    let mp = i64::from((m + 9) % 12); // March = 0
    let doy = (153 * mp + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Convert days since the Unix epoch to (astronomical year, month, day).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097); // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Decode a bytea value in text format: hex (`\x0a1b…`, the default
/// `bytea_output`) or escape format (`bytea_output = escape`: printable
/// bytes as-is, `\\` for a backslash and `\ooo` octal for the rest).
/// Invalid hex digits, an odd number of hex digits and malformed escapes
/// are errors.
fn decode_bytea_text(data: &[u8]) -> PgResult<Vec<u8>> {
    let invalid = |what: &str| PgError::TypeConversion(format!("Invalid bytea {} value", what));
    if let Some(hex) = data.strip_prefix(b"\\x") {
        if !hex.len().is_multiple_of(2) {
            return Err(invalid("hex (odd number of digits)"));
        }
        return hex
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&[hi, lo]| Some(hex_value(hi)? << 4 | hex_value(lo)?))
            .collect::<Option<Vec<u8>>>()
            .ok_or_else(|| invalid("hex"));
    }
    let is_octal = |b: u8| (b'0'..=b'7').contains(&b);
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i] != b'\\' {
            out.push(data[i]);
            i += 1;
            continue;
        }
        match data.get(i + 1..i + 4) {
            Some(&[a, b, c]) if (b'0'..=b'3').contains(&a) && is_octal(b) && is_octal(c) => {
                out.push((a - b'0') << 6 | (b - b'0') << 3 | (c - b'0'));
                i += 4;
            }
            _ if data.get(i + 1) == Some(&b'\\') => {
                out.push(b'\\');
                i += 2;
            }
            _ => return Err(invalid("escape")),
        }
    }
    Ok(out)
}

/// Encode bytes as bytea hex text: `\x` followed by two lowercase hex
/// digits per byte.
fn encode_bytea_hex(bytes: &[u8]) -> Vec<u8> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = Vec::with_capacity(2 + 2 * bytes.len());
    out.extend_from_slice(b"\\x");
    for &b in bytes {
        out.push(HEX[usize::from(b >> 4)]);
        out.push(HEX[usize::from(b & 0xf)]);
    }
    out
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// `data` as exactly `N` bytes — the size of a fixed-width binary value of
/// type `type_oid`.
fn fixed<const N: usize>(type_oid: u32, data: &[u8]) -> PgResult<[u8; N]> {
    data.try_into().map_err(|_| {
        PgError::TypeConversion(format!(
            "binary value of type {} must be {} bytes, got {}",
            type_oid,
            N,
            data.len()
        ))
    })
}

/// Decode a binary INET/CIDR value: family, netmask bits, is_cidr flag,
/// address length, address bytes — all validated.
fn decode_inet_binary(type_oid: u32, data: &[u8]) -> PgResult<PgValue> {
    let bad =
        |what: &str| PgError::TypeConversion(format!("invalid INET/CIDR binary value: {}", what));
    let [family, mask, is_cidr, addr_len, addr @ ..] = data else {
        return Err(bad("too short"));
    };
    let (max_mask, len) = match family {
        2 => (32, 4),   // PGSQL_AF_INET
        3 => (128, 16), // PGSQL_AF_INET6
        _ => return Err(bad("unknown address family")),
    };
    if usize::from(*addr_len) != len || addr.len() != len {
        return Err(bad("wrong address length"));
    }
    if *mask > max_mask {
        return Err(bad("netmask out of range"));
    }
    if *is_cidr > 1 {
        return Err(bad("invalid is_cidr flag"));
    }
    let addr_str = if len == 4 {
        format!("{}.{}.{}.{}", addr[0], addr[1], addr[2], addr[3])
    } else {
        format_ipv6(addr)
    };
    // Include the mask for CIDR and for non-host masks, as the server does.
    if *mask != max_mask || type_oid == oid::CIDR {
        Ok(PgValue::Inet(format!("{}/{}", addr_str, mask)))
    } else {
        Ok(PgValue::Inet(addr_str))
    }
}

/// Number of bits of a `Bit` value that can actually be rendered: its
/// declared length, capped by the bits its data holds.
fn bit_count(len: u32, data: &[u8]) -> usize {
    (len as usize).min(data.len().saturating_mul(8))
}

/// Render values as a PostgreSQL text array literal (`{a,"b c",NULL}`);
/// nested arrays become further dimensions.
fn format_text_array(values: &[PgValue]) -> String {
    let mut out = String::from("{");
    for (i, v) in values.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match v {
            PgValue::Null => out.push_str("NULL"),
            PgValue::Array(inner) => out.push_str(&format_text_array(inner)),
            _ => match v.to_text_bytes() {
                Some(b) => out.push_str(&escape_array_element(&String::from_utf8_lossy(&b))),
                None => out.push_str("NULL"),
            },
        }
    }
    out.push('}');
    out
}

// ─── C.2: Custom Type Registry ───────────────────────────────

/// Function type for encoding a custom type to text format.
pub type CustomEncoder = Box<dyn Fn(&PgValue) -> Option<Vec<u8>> + Send + Sync>;
/// Function type for decoding a custom type from text format.
pub type CustomDecoder = Box<dyn Fn(&[u8]) -> PgResult<PgValue> + Send + Sync>;

/// A registry mapping PostgreSQL OIDs to custom encode/decode functions.
///
/// This allows extensions, custom enums, and composite types to be handled
/// transparently by `PgValue::from_text` and `PgValue::to_text_bytes`.
///
/// # Example
/// ```ignore
/// use chopin_pg::types::{TypeRegistry, PgValue};
///
/// let mut registry = TypeRegistry::new();
/// // Register a custom enum type at OID 12345
/// registry.register_enum(12345, &["active", "inactive", "pending"]);
/// let val = registry.decode(12345, b"active").unwrap();
/// ```
pub struct TypeRegistry {
    decoders: std::collections::HashMap<u32, CustomDecoder>,
    encoders: std::collections::HashMap<u32, CustomEncoder>,
}

impl TypeRegistry {
    /// Create an empty type registry.
    pub fn new() -> Self {
        Self {
            decoders: std::collections::HashMap::new(),
            encoders: std::collections::HashMap::new(),
        }
    }

    /// Register custom encode and decode functions for a given OID.
    pub fn register(&mut self, type_oid: u32, encoder: CustomEncoder, decoder: CustomDecoder) {
        self.encoders.insert(type_oid, encoder);
        self.decoders.insert(type_oid, decoder);
    }

    /// Decode a value using the registered decoder for the given OID.
    /// Returns `None` if no decoder is registered for this OID.
    pub fn decode(&self, type_oid: u32, data: &[u8]) -> Option<PgResult<PgValue>> {
        self.decoders.get(&type_oid).map(|f| f(data))
    }

    /// Encode a value using the registered encoder for the given OID.
    /// Returns `None` if no encoder is registered for this OID.
    pub fn encode(&self, type_oid: u32, value: &PgValue) -> Option<Option<Vec<u8>>> {
        self.encoders.get(&type_oid).map(|f| f(value))
    }

    /// Check if a decoder is registered for the given OID.
    pub fn has_decoder(&self, type_oid: u32) -> bool {
        self.decoders.contains_key(&type_oid)
    }

    // ── C.3: Custom PostgreSQL Enum Support ─────────────────────

    /// Register a PostgreSQL enum type.
    ///
    /// Enum values are stored as `PgValue::Text` and validated against the
    /// provided variant list on decode. Encoding just returns the text bytes.
    ///
    /// # Arguments
    /// * `type_oid` — The OID of the enum type (query `pg_type` to find it).
    /// * `variants` — The valid variant labels for this enum.
    pub fn register_enum(&mut self, type_oid: u32, variants: &[&str]) {
        let variants_owned: Vec<String> = variants.iter().map(|s| s.to_string()).collect();

        let decode_variants = variants_owned.clone();
        let decoder: CustomDecoder = Box::new(move |data: &[u8]| {
            let text = std::str::from_utf8(data)
                .map_err(|_| PgError::Protocol("Invalid UTF-8 in enum value".to_string()))?;
            if !decode_variants.iter().any(|v| v == text) {
                return Err(PgError::Protocol(format!(
                    "Unknown enum variant: '{}' (expected one of: {:?})",
                    text, decode_variants
                )));
            }
            Ok(PgValue::Text(text.to_string()))
        });

        let encoder: CustomEncoder = Box::new(|value: &PgValue| match value {
            PgValue::Text(s) => Some(s.as_bytes().to_vec()),
            _ => None,
        });

        self.register(type_oid, encoder, decoder);
    }

    // ── C.4: Composite / Record Type Support ────────────────────

    /// Register a composite type with named fields and their OIDs.
    ///
    /// Composite values are decoded from PostgreSQL's text representation
    /// (parenthesized, comma-separated fields) and stored as `PgValue::Array`
    /// (one element per field). Fields are decoded using their respective OIDs
    /// via `PgValue::from_text`.
    ///
    /// # Arguments
    /// * `type_oid` — The OID of the composite type.
    /// * `field_oids` — The OIDs of each field in order.
    pub fn register_composite(&mut self, type_oid: u32, field_oids: &[u32]) {
        let oids = field_oids.to_vec();

        let decoder: CustomDecoder = Box::new(move |data: &[u8]| {
            let text = std::str::from_utf8(data)
                .map_err(|_| PgError::Protocol("Invalid UTF-8 in composite value".to_string()))?;
            // PostgreSQL text format: (val1,val2,val3)
            let inner = text.trim();
            let inner = if inner.starts_with('(') && inner.ends_with(')') {
                &inner[1..inner.len() - 1]
            } else {
                inner
            };

            let fields = parse_composite_fields(inner);
            if fields.len() != oids.len() {
                return Err(PgError::Protocol(format!(
                    "Composite field count mismatch: expected {}, got {}",
                    oids.len(),
                    fields.len()
                )));
            }

            let mut values = Vec::with_capacity(oids.len());
            for (field_val, &field_oid) in fields.iter().zip(oids.iter()) {
                if field_val.is_empty() {
                    values.push(PgValue::Null);
                } else {
                    values.push(PgValue::from_text(field_oid, field_val.as_bytes())?);
                }
            }
            Ok(PgValue::Array(values))
        });

        let encoder: CustomEncoder = Box::new(|value: &PgValue| {
            match value {
                PgValue::Array(fields) => {
                    let mut out = String::from("(");
                    for (i, field) in fields.iter().enumerate() {
                        if i > 0 {
                            out.push(',');
                        }
                        match field {
                            PgValue::Null => {} // empty field
                            PgValue::Text(s) => out.push_str(s),
                            other => {
                                if let Some(bytes) = other.to_text_bytes()
                                    && let Ok(s) = std::str::from_utf8(&bytes)
                                {
                                    out.push_str(s);
                                }
                            }
                        }
                    }
                    out.push(')');
                    Some(out.into_bytes())
                }
                _ => None,
            }
        });

        self.register(type_oid, encoder, decoder);
    }
}

impl Default for TypeRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Parse composite field values from the inner text (without surrounding parens).
/// Handles quoted fields and escaped characters.
fn parse_composite_fields(input: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    // Escaped quote
                    chars.next();
                    current.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                current.push(ch);
            }
        } else if ch == '"' {
            in_quotes = true;
        } else if ch == ',' {
            fields.push(std::mem::take(&mut current));
        } else {
            current.push(ch);
        }
    }
    fields.push(current);
    fields
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_uuid_roundtrip() {
        let uuid_str = "550e8400-e29b-41d4-a716-446655440000";
        let bytes = parse_uuid_text(uuid_str).unwrap();
        let formatted = format_uuid(&bytes);
        assert_eq!(formatted, uuid_str);
    }

    #[test]
    fn test_date_roundtrip() {
        let s = "2024-03-15";
        let days = parse_date_text(s).unwrap();
        let formatted = format_date(days);
        assert_eq!(formatted, s);
    }

    #[test]
    fn test_time_roundtrip() {
        let s = "14:30:45";
        let us = parse_time_text(s).unwrap();
        let formatted = format_time(us);
        assert_eq!(formatted, s);
    }

    #[test]
    fn test_time_with_frac() {
        let s = "14:30:45.123456";
        let us = parse_time_text(s).unwrap();
        let formatted = format_time(us);
        assert_eq!(formatted, s);
    }

    #[test]
    fn test_to_sql_i32() {
        assert_eq!(42i32.to_sql(), PgValue::Int4(42));
    }

    #[test]
    fn test_from_sql_i32() {
        let val = PgValue::Int4(42);
        assert_eq!(i32::from_sql(&val).unwrap(), 42);
    }

    #[test]
    fn test_from_sql_option() {
        let null = PgValue::Null;
        assert_eq!(Option::<i32>::from_sql(&null).unwrap(), None);
        let val = PgValue::Int4(42);
        assert_eq!(Option::<i32>::from_sql(&val).unwrap(), Some(42));
    }

    #[test]
    fn test_pg_epoch() {
        // 2000-01-01 should be day 0 in PG
        assert_eq!(parse_date_text("2000-01-01").unwrap(), 0);
        // 2000-01-02 should be day 1
        assert_eq!(parse_date_text("2000-01-02").unwrap(), 1);
    }

    // ─── INET binary format tests ─────────────────────────────

    #[test]
    fn test_inet_binary_ipv4() {
        // Binary: family=2, mask=32, is_cidr=0, len=4, addr=192.168.1.1
        let data = vec![2, 32, 0, 4, 192, 168, 1, 1];
        let val = PgValue::from_binary(oid::INET, &data).unwrap();
        assert_eq!(val, PgValue::Inet("192.168.1.1".to_string()));
    }

    #[test]
    fn test_inet_binary_ipv4_cidr() {
        // CIDR: 10.0.0.0/8
        let data = vec![2, 8, 1, 4, 10, 0, 0, 0];
        let val = PgValue::from_binary(oid::CIDR, &data).unwrap();
        assert_eq!(val, PgValue::Inet("10.0.0.0/8".to_string()));
    }

    #[test]
    fn test_inet_binary_ipv6() {
        // ::1 in binary: family=3, mask=128, is_cidr=0, len=16
        let mut data = vec![3, 128, 0, 16];
        data.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let val = PgValue::from_binary(oid::INET, &data).unwrap();
        assert_eq!(val, PgValue::Inet("0:0:0:0:0:0:0:1".to_string()));
    }

    #[test]
    fn test_encode_inet_binary_ipv4() {
        let encoded = encode_inet_binary("192.168.1.1").unwrap();
        assert_eq!(encoded, vec![2, 32, 0, 4, 192, 168, 1, 1]);
    }

    #[test]
    fn test_encode_inet_binary_ipv4_cidr() {
        let encoded = encode_inet_binary("10.0.0.0/8").unwrap();
        assert_eq!(encoded, vec![2, 8, 0, 4, 10, 0, 0, 0]);
    }

    #[test]
    fn test_encode_inet_binary_ipv6_loopback() {
        let encoded = encode_inet_binary("::1").unwrap();
        assert_eq!(encoded.len(), 20); // 4 header + 16 addr
        assert_eq!(encoded[0], 3); // AF_INET6
        assert_eq!(encoded[1], 128); // /128
        assert_eq!(encoded[19], 1); // last byte = 1
    }

    // ─── Array escaping tests ─────────────────────────────────

    #[test]
    fn test_array_simple() {
        let arr = PgValue::Array(vec![PgValue::Int4(1), PgValue::Int4(2), PgValue::Int4(3)]);
        let bytes = arr.to_text_bytes().unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), "{1,2,3}");
    }

    #[test]
    fn test_array_with_null() {
        let arr = PgValue::Array(vec![
            PgValue::Text("hello".to_string()),
            PgValue::Null,
            PgValue::Text("world".to_string()),
        ]);
        let bytes = arr.to_text_bytes().unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), "{hello,NULL,world}");
    }

    #[test]
    fn test_array_escaping_special_chars() {
        let arr = PgValue::Array(vec![
            PgValue::Text("hello world".to_string()), // contains space
            PgValue::Text("a,b".to_string()),         // contains comma
            PgValue::Text("say \"hi\"".to_string()),  // contains quotes
        ]);
        let bytes = arr.to_text_bytes().unwrap();
        let s = String::from_utf8(bytes).unwrap();
        assert_eq!(s, r#"{"hello world","a,b","say \"hi\""}"#);
    }

    #[test]
    fn test_array_escaping_empty_string() {
        let arr = PgValue::Array(vec![PgValue::Text("".to_string())]);
        let bytes = arr.to_text_bytes().unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), r#"{""}"#);
    }

    #[test]
    fn test_array_escaping_null_string() {
        // A text value that literally says "NULL" should be quoted
        let arr = PgValue::Array(vec![PgValue::Text("NULL".to_string())]);
        let bytes = arr.to_text_bytes().unwrap();
        assert_eq!(String::from_utf8(bytes).unwrap(), r#"{"NULL"}"#);
    }

    // ─── IPv6 parse / format tests ────────────────────────────

    #[test]
    fn test_parse_ipv6_loopback() {
        let bytes = parse_ipv6("::1").unwrap();
        let mut expected = [0u8; 16];
        expected[15] = 1;
        assert_eq!(bytes, expected);
    }

    #[test]
    fn test_parse_ipv6_full() {
        let bytes = parse_ipv6("2001:db8:0:0:0:0:0:1").unwrap();
        assert_eq!(bytes[0], 0x20);
        assert_eq!(bytes[1], 0x01);
        assert_eq!(bytes[2], 0x0d);
        assert_eq!(bytes[3], 0xb8);
        assert_eq!(bytes[15], 1);
    }

    #[test]
    fn test_parse_ipv6_abbreviated() {
        let bytes = parse_ipv6("2001:db8::1").unwrap();
        assert_eq!(bytes[0], 0x20);
        assert_eq!(bytes[1], 0x01);
        assert_eq!(bytes[15], 1);
    }

    // ─── Sprint 1: FromSql for Vec<u8> and [u8; 16] ──────────

    #[test]
    fn test_from_sql_vec_u8() {
        let val = PgValue::Bytes(vec![1, 2, 3]);
        assert_eq!(Vec::<u8>::from_sql(&val).unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn test_from_sql_vec_u8_null() {
        let val = PgValue::Null;
        assert!(Vec::<u8>::from_sql(&val).is_err());
    }

    #[test]
    fn test_from_sql_uuid_bytes() {
        let bytes = [1u8, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let val = PgValue::Uuid(bytes);
        assert_eq!(<[u8; 16]>::from_sql(&val).unwrap(), bytes);
    }

    #[test]
    fn test_from_sql_uuid_bytes_null() {
        let val = PgValue::Null;
        assert!(<[u8; 16]>::from_sql(&val).is_err());
    }

    // ─── Sprint 1: Array ToSql / FromSql ──────────────────────

    #[test]
    fn test_to_sql_vec_i32() {
        let arr = vec![1i32, 2, 3];
        assert_eq!(
            arr.to_sql(),
            PgValue::Array(vec![PgValue::Int4(1), PgValue::Int4(2), PgValue::Int4(3)])
        );
    }

    #[test]
    fn test_to_sql_vec_i32_type_oid() {
        let arr = vec![1i32, 2, 3];
        assert_eq!(arr.type_oid(), oid::INT4_ARRAY);
    }

    #[test]
    fn test_from_sql_vec_i32() {
        let val = PgValue::Array(vec![PgValue::Int4(1), PgValue::Int4(2), PgValue::Int4(3)]);
        assert_eq!(Vec::<i32>::from_sql(&val).unwrap(), vec![1, 2, 3]);
    }

    #[test]
    fn test_to_sql_vec_string() {
        let arr = vec!["hello".to_string(), "world".to_string()];
        assert_eq!(
            arr.to_sql(),
            PgValue::Array(vec![
                PgValue::Text("hello".to_string()),
                PgValue::Text("world".to_string())
            ])
        );
    }

    #[test]
    fn test_from_sql_vec_string() {
        let val = PgValue::Array(vec![
            PgValue::Text("hello".to_string()),
            PgValue::Text("world".to_string()),
        ]);
        assert_eq!(
            Vec::<String>::from_sql(&val).unwrap(),
            vec!["hello".to_string(), "world".to_string()]
        );
    }

    #[test]
    fn test_to_sql_vec_bool() {
        let arr = vec![true, false, true];
        assert_eq!(
            arr.to_sql(),
            PgValue::Array(vec![
                PgValue::Bool(true),
                PgValue::Bool(false),
                PgValue::Bool(true)
            ])
        );
    }

    #[test]
    fn test_from_sql_vec_bool() {
        let val = PgValue::Array(vec![PgValue::Bool(true), PgValue::Bool(false)]);
        assert_eq!(Vec::<bool>::from_sql(&val).unwrap(), vec![true, false]);
    }

    #[test]
    fn test_to_sql_vec_f64() {
        let arr = vec![1.5f64, 2.5];
        assert_eq!(
            arr.to_sql(),
            PgValue::Array(vec![PgValue::Float8(1.5), PgValue::Float8(2.5)])
        );
    }

    #[test]
    fn test_from_sql_vec_f64() {
        let val = PgValue::Array(vec![PgValue::Float8(1.5), PgValue::Float8(2.5)]);
        assert_eq!(Vec::<f64>::from_sql(&val).unwrap(), vec![1.5, 2.5]);
    }

    #[test]
    fn test_to_sql_slice_i32() {
        let arr: &[i32] = &[10, 20, 30];
        assert_eq!(
            arr.to_sql(),
            PgValue::Array(vec![
                PgValue::Int4(10),
                PgValue::Int4(20),
                PgValue::Int4(30)
            ])
        );
    }

    #[test]
    fn test_from_sql_vec_i64() {
        let val = PgValue::Array(vec![PgValue::Int8(100), PgValue::Int8(200)]);
        assert_eq!(Vec::<i64>::from_sql(&val).unwrap(), vec![100i64, 200]);
    }

    #[test]
    fn test_from_sql_empty_array() {
        let val = PgValue::Array(vec![]);
        assert_eq!(Vec::<i32>::from_sql(&val).unwrap(), Vec::<i32>::new());
    }

    // ─── Sprint 1: Network type ToSql / FromSql ──────────────

    #[test]
    fn test_to_sql_ipaddr_v4() {
        use std::net::{IpAddr, Ipv4Addr};
        let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1));
        assert_eq!(ip.to_sql(), PgValue::Inet("192.168.1.1".to_string()));
        assert_eq!(ip.type_oid(), oid::INET);
    }

    #[test]
    fn test_to_sql_ipaddr_v6() {
        use std::net::{IpAddr, Ipv6Addr};
        let ip = IpAddr::V6(Ipv6Addr::LOCALHOST);
        assert_eq!(ip.to_sql(), PgValue::Inet("::1".to_string()));
    }

    #[test]
    fn test_to_sql_ipv4addr() {
        use std::net::Ipv4Addr;
        let ip = Ipv4Addr::new(10, 0, 0, 1);
        assert_eq!(ip.to_sql(), PgValue::Inet("10.0.0.1".to_string()));
    }

    #[test]
    fn test_to_sql_ipv6addr() {
        use std::net::Ipv6Addr;
        let ip = Ipv6Addr::LOCALHOST;
        assert_eq!(ip.to_sql(), PgValue::Inet("::1".to_string()));
    }

    #[test]
    fn test_from_sql_ipaddr() {
        use std::net::{IpAddr, Ipv4Addr};
        let val = PgValue::Inet("192.168.1.1".to_string());
        let ip: IpAddr = IpAddr::from_sql(&val).unwrap();
        assert_eq!(ip, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1)));
    }

    #[test]
    fn test_from_sql_ipaddr_with_cidr() {
        use std::net::{IpAddr, Ipv4Addr};
        // Should strip the CIDR mask when converting to IpAddr
        let val = PgValue::Inet("10.0.0.0/8".to_string());
        let ip: IpAddr = IpAddr::from_sql(&val).unwrap();
        assert_eq!(ip, IpAddr::V4(Ipv4Addr::new(10, 0, 0, 0)));
    }

    #[test]
    fn test_from_sql_ipv4addr() {
        use std::net::Ipv4Addr;
        let val = PgValue::Inet("10.0.0.1".to_string());
        let ip = Ipv4Addr::from_sql(&val).unwrap();
        assert_eq!(ip, Ipv4Addr::new(10, 0, 0, 1));
    }

    #[test]
    fn test_from_sql_ipv6addr() {
        use std::net::Ipv6Addr;
        let val = PgValue::Inet("::1".to_string());
        let ip = Ipv6Addr::from_sql(&val).unwrap();
        assert_eq!(ip, Ipv6Addr::LOCALHOST);
    }

    #[test]
    fn test_from_sql_ipaddr_null() {
        use std::net::IpAddr;
        let val = PgValue::Null;
        assert!(IpAddr::from_sql(&val).is_err());
    }

    // ─── Sprint 3: Binary encoding/decoding ───────────────────

    #[test]
    fn test_to_binary_bytes_bool() {
        assert_eq!(PgValue::Bool(true).to_binary_bytes(), Some(vec![1]));
        assert_eq!(PgValue::Bool(false).to_binary_bytes(), Some(vec![0]));
    }

    #[test]
    fn test_to_binary_bytes_int2() {
        let val = PgValue::Int2(256);
        assert_eq!(val.to_binary_bytes(), Some(vec![1, 0]));
    }

    #[test]
    fn test_to_binary_bytes_int4() {
        let val = PgValue::Int4(0x01020304);
        assert_eq!(val.to_binary_bytes(), Some(vec![1, 2, 3, 4]));
    }

    #[test]
    fn test_to_binary_bytes_int8() {
        let val = PgValue::Int8(1);
        assert_eq!(val.to_binary_bytes(), Some(vec![0, 0, 0, 0, 0, 0, 0, 1]));
    }

    #[test]
    fn test_to_binary_bytes_float4() {
        let val = PgValue::Float4(1.0);
        assert_eq!(val.to_binary_bytes(), Some(1.0_f32.to_be_bytes().to_vec()));
    }

    #[test]
    fn test_to_binary_bytes_float8() {
        let val = PgValue::Float8(std::f64::consts::PI);
        assert_eq!(
            val.to_binary_bytes(),
            Some(std::f64::consts::PI.to_be_bytes().to_vec())
        );
    }

    #[test]
    fn test_to_binary_bytes_uuid() {
        let bytes = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
        let val = PgValue::Uuid(bytes);
        assert_eq!(val.to_binary_bytes(), Some(bytes.to_vec()));
    }

    #[test]
    fn test_to_binary_bytes_date() {
        // 2000-01-01 = day 0
        let val = PgValue::Date(0);
        assert_eq!(val.to_binary_bytes(), Some(vec![0, 0, 0, 0]));
    }

    #[test]
    fn test_to_binary_bytes_interval() {
        let val = PgValue::Interval {
            months: 1,
            days: 2,
            microseconds: 3_000_000,
        };
        let mut expected = Vec::new();
        expected.extend_from_slice(&3_000_000_i64.to_be_bytes());
        expected.extend_from_slice(&2_i32.to_be_bytes());
        expected.extend_from_slice(&1_i32.to_be_bytes());
        assert_eq!(val.to_binary_bytes(), Some(expected));
    }

    #[test]
    fn test_to_binary_bytes_jsonb() {
        let val = PgValue::Jsonb(b"{}".to_vec());
        assert_eq!(val.to_binary_bytes(), Some(vec![1, b'{', b'}']));
    }

    #[test]
    fn test_to_binary_bytes_null() {
        assert_eq!(PgValue::Null.to_binary_bytes(), None);
    }

    #[test]
    fn test_to_binary_bytes_text() {
        let val = PgValue::Text("hello".to_string());
        assert_eq!(val.to_binary_bytes(), Some(b"hello".to_vec()));
    }

    #[test]
    fn test_prefers_binary() {
        assert!(PgValue::Int4(1).prefers_binary());
        assert!(PgValue::Bool(true).prefers_binary());
        assert!(PgValue::Float8(1.0).prefers_binary());
        assert!(PgValue::Uuid([0; 16]).prefers_binary());
        assert!(!PgValue::Text("hi".into()).prefers_binary());
        assert!(!PgValue::Numeric("1.23".into()).prefers_binary());
        assert!(!PgValue::Array(vec![]).prefers_binary());
        assert!(!PgValue::Inet("127.0.0.1".into()).prefers_binary());
    }

    #[test]
    fn test_from_binary_numeric_zero() {
        // ndigits=0, weight=0, sign=0 (pos), dscale=0
        let data = [0u8, 0, 0, 0, 0, 0, 0, 0];
        let val = PgValue::from_binary(oid::NUMERIC, &data).unwrap();
        assert_eq!(val, PgValue::Numeric("0".to_string()));
    }

    #[test]
    fn test_from_binary_numeric_simple_integer() {
        // Value: 42
        // ndigits=1, weight=0, sign=0(pos), dscale=0, digit=42
        let data = [
            0, 1, // ndigits = 1
            0, 0, // weight = 0
            0, 0, // sign = positive
            0, 0, // dscale = 0
            0, 42, // digit[0] = 42
        ];
        let val = PgValue::from_binary(oid::NUMERIC, &data).unwrap();
        assert_eq!(val, PgValue::Numeric("42".to_string()));
    }

    #[test]
    fn test_from_binary_numeric_negative() {
        // Value: -42
        // ndigits=1, weight=0, sign=0x4000(neg), dscale=0, digit=42
        let data = [
            0, 1, // ndigits = 1
            0, 0, // weight = 0
            0x40, 0x00, // sign = NUMERIC_NEG
            0, 0, // dscale = 0
            0, 42, // digit[0] = 42
        ];
        let val = PgValue::from_binary(oid::NUMERIC, &data).unwrap();
        assert_eq!(val, PgValue::Numeric("-42".to_string()));
    }

    #[test]
    fn test_from_binary_numeric_with_decimal() {
        // Value: 1.23
        // ndigits=2, weight=0, sign=0(pos), dscale=2
        // digit[0]=1 (integer part), digit[1]=2300 (.2300 → 2 decimal places)
        let data = [
            0, 2, // ndigits = 2
            0, 0, // weight = 0
            0, 0, // sign = positive
            0, 2, // dscale = 2
            0, 1, // digit[0] = 1
            0x08, 0xFC, // digit[1] = 2300
        ];
        let val = PgValue::from_binary(oid::NUMERIC, &data).unwrap();
        assert_eq!(val, PgValue::Numeric("1.23".to_string()));
    }

    #[test]
    fn test_from_binary_numeric_nan() {
        // NaN: ndigits=0, weight=0, sign=0xC000, dscale=0
        let data = [0, 0, 0, 0, 0xC0, 0x00, 0, 0];
        let val = PgValue::from_binary(oid::NUMERIC, &data).unwrap();
        assert_eq!(val, PgValue::Numeric("NaN".to_string()));
    }

    #[test]
    fn test_from_binary_numeric_zero_with_scale() {
        // 0.00: ndigits=0, weight=0, sign=0, dscale=2
        let data = [0, 0, 0, 0, 0, 0, 0, 2];
        let val = PgValue::from_binary(oid::NUMERIC, &data).unwrap();
        assert_eq!(val, PgValue::Numeric("0.00".to_string()));
    }

    #[test]
    fn test_from_binary_numeric_large() {
        // Value: 10000 (weight=1, digit=1 → 1*10000^(1+1-1) = 1*10000 = 10000)
        // Actually: weight=1 means 2 digit groups before decimal
        // digit[0]=1 → "1" then pad 4 zeros for next group = "10000"
        let data = [
            0, 1, // ndigits = 1
            0, 1, // weight = 1
            0, 0, // sign = positive
            0, 0, // dscale = 0
            0, 1, // digit[0] = 1
        ];
        let val = PgValue::from_binary(oid::NUMERIC, &data).unwrap();
        assert_eq!(val, PgValue::Numeric("10000".to_string()));
    }

    /// Binary NUMERIC wire bytes for the given fields.
    fn numeric_wire(weight: i16, sign: u16, dscale: u16, digits: &[u16]) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&(digits.len() as u16).to_be_bytes());
        v.extend_from_slice(&weight.to_be_bytes());
        v.extend_from_slice(&sign.to_be_bytes());
        v.extend_from_slice(&dscale.to_be_bytes());
        for d in digits {
            v.extend_from_slice(&d.to_be_bytes());
        }
        v
    }

    fn decode_numeric(bytes: &[u8]) -> PgResult<String> {
        match PgValue::from_binary(oid::NUMERIC, bytes)? {
            PgValue::Numeric(s) => Ok(s),
            other => panic!("expected Numeric, got {:?}", other),
        }
    }

    /// Reference encoder: canonical decimal text → the binary form PostgreSQL
    /// sends (`numeric_in` + `numeric_send`: groups aligned on the decimal
    /// point, leading/trailing zero groups stripped, zero is positive with
    /// weight 0).
    fn encode_numeric_reference(text: &str) -> Vec<u8> {
        let (neg, abs) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text),
        };
        let (int_part, frac_part) = abs.split_once('.').unwrap_or((abs, ""));
        let int_pad = (4 - int_part.len() % 4) % 4;
        let frac_pad = (4 - frac_part.len() % 4) % 4;
        let int_digits = format!("{}{}", "0".repeat(int_pad), int_part);
        let frac_digits = format!("{}{}", frac_part, "0".repeat(frac_pad));
        let all = format!("{}{}", int_digits, frac_digits);
        let mut groups: Vec<u16> = all
            .as_bytes()
            .chunks(4)
            .map(|c| std::str::from_utf8(c).unwrap().parse().unwrap())
            .collect();
        let mut weight = (int_digits.len() / 4) as i32 - 1;
        while groups.first() == Some(&0) {
            groups.remove(0);
            weight -= 1;
        }
        while groups.last() == Some(&0) {
            groups.pop();
        }
        let (weight, sign) = if groups.is_empty() {
            (0, NUMERIC_POS)
        } else if neg {
            (weight, NUMERIC_NEG)
        } else {
            (weight, NUMERIC_POS)
        };
        numeric_wire(weight as i16, sign, frac_part.len() as u16, &groups)
    }

    #[test]
    fn test_from_binary_numeric_small_magnitudes() {
        // 0.00000001 = 1 · 10000⁻²: weight −2 — the first fractional group
        // is a leading zero group that must not be skipped.
        assert_eq!(
            decode_numeric(&numeric_wire(-2, NUMERIC_POS, 8, &[1])).unwrap(),
            "0.00000001"
        );
        assert_eq!(
            decode_numeric(&numeric_wire(-3, NUMERIC_POS, 12, &[123])).unwrap(),
            "0.000000000123"
        );
        assert_eq!(
            decode_numeric(&numeric_wire(-5, NUMERIC_POS, 20, &[1])).unwrap(),
            "0.00000000000000000001"
        );
        assert_eq!(
            decode_numeric(&numeric_wire(-1, NUMERIC_NEG, 8, &[1, 2300])).unwrap(),
            "-0.00012300"
        );
        assert_eq!(
            decode_numeric(&numeric_wire(-1, NUMERIC_POS, 4, &[1])).unwrap(),
            "0.0001"
        );
        assert_eq!(
            decode_numeric(&numeric_wire(2, NUMERIC_POS, 6, &[1, 2345, 6789, 1])).unwrap(),
            "123456789.000100"
        );
        // Huge negative weight: only `dscale` digits are produced.
        assert_eq!(
            decode_numeric(&numeric_wire(i16::MIN, NUMERIC_POS, 4, &[1])).unwrap(),
            "0.0000"
        );
    }

    #[test]
    fn test_from_binary_numeric_max_weight_does_not_overflow() {
        // 10^131071: weight = i16::MAX, first group 1000.
        let s = decode_numeric(&numeric_wire(i16::MAX, NUMERIC_POS, 0, &[1000])).unwrap();
        assert_eq!(s.len(), 131_072);
        assert!(s.starts_with('1') && s[1..].bytes().all(|b| b == b'0'));
        let s = decode_numeric(&numeric_wire(i16::MAX, NUMERIC_NEG, 2, &[9999])).unwrap();
        assert!(
            s.starts_with("-9999") && s.ends_with("0000.00"),
            "{}",
            &s[..10]
        );
    }

    #[test]
    fn test_from_binary_numeric_special_values() {
        assert_eq!(
            decode_numeric(&numeric_wire(0, NUMERIC_NAN, 0, &[])).unwrap(),
            "NaN"
        );
        assert_eq!(
            decode_numeric(&numeric_wire(0, NUMERIC_PINF, 0, &[])).unwrap(),
            "Infinity"
        );
        assert_eq!(
            decode_numeric(&numeric_wire(0, NUMERIC_NINF, 0, &[])).unwrap(),
            "-Infinity"
        );
    }

    #[test]
    fn test_from_binary_numeric_rejects_corrupt_input() {
        // Digit group out of range (would print 5 digits).
        assert!(decode_numeric(&numeric_wire(0, NUMERIC_POS, 0, &[10_000])).is_err());
        // Unknown sign word.
        assert!(decode_numeric(&numeric_wire(0, 0x8000, 0, &[1])).is_err());
        // Display scale beyond NUMERIC_DSCALE_MASK.
        assert!(decode_numeric(&numeric_wire(0, NUMERIC_POS, 0x4000, &[1])).is_err());
        // Truncated / trailing bytes.
        let mut v = numeric_wire(0, NUMERIC_POS, 0, &[1, 2]);
        v.pop();
        assert!(decode_numeric(&v).is_err());
        let mut v = numeric_wire(0, NUMERIC_POS, 0, &[1]);
        v.push(0);
        assert!(decode_numeric(&v).is_err());
    }

    #[test]
    fn test_from_binary_numeric_matches_reference_encoder() {
        let mut cases: Vec<String> = [
            "0",
            "0.000",
            "1",
            "-1",
            "10000",
            "9999",
            "100000000",
            "0.0001",
            "0.1",
            "0.01",
            "0.001",
            "0.00000001",
            "0.000000000123",
            "-0.00012300",
            "123456789.000100",
            "99999999.99999999",
            "1.5",
            "12345678901234567890.12345678901234567890",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        for k in 0..40 {
            let tiny = format!("0.{}1", "0".repeat(k));
            let tiny_trailing = format!("0.{}12300", "0".repeat(k));
            let big = format!("1{}", "0".repeat(k));
            let mixed = format!("7{}.{}5", "0".repeat(k), "0".repeat(k));
            for s in [tiny, tiny_trailing, big, mixed] {
                cases.push(format!("-{}", s));
                cases.push(s);
            }
        }
        for text in &cases {
            let wire = encode_numeric_reference(text);
            assert_eq!(&decode_numeric(&wire).unwrap(), text, "wire {:?}", wire);
        }
    }

    #[test]
    fn test_from_binary_array_i32() {
        // Binary array: 1 dimension, no nulls, element OID = INT4 (23)
        // dimension: len=3, lower_bound=1
        // elements: 10, 20, 30
        let mut data = Vec::new();
        data.extend_from_slice(&1_i32.to_be_bytes()); // ndim = 1
        data.extend_from_slice(&0_i32.to_be_bytes()); // flags = 0
        data.extend_from_slice(&23_u32.to_be_bytes()); // element OID = INT4
        data.extend_from_slice(&3_i32.to_be_bytes()); // dim length = 3
        data.extend_from_slice(&1_i32.to_be_bytes()); // lower bound = 1
        // element 0: 10
        data.extend_from_slice(&4_i32.to_be_bytes()); // len = 4
        data.extend_from_slice(&10_i32.to_be_bytes()); // value = 10
        // element 1: 20
        data.extend_from_slice(&4_i32.to_be_bytes());
        data.extend_from_slice(&20_i32.to_be_bytes());
        // element 2: 30
        data.extend_from_slice(&4_i32.to_be_bytes());
        data.extend_from_slice(&30_i32.to_be_bytes());

        let val = PgValue::from_binary(oid::INT4_ARRAY, &data).unwrap();
        assert_eq!(
            val,
            PgValue::Array(vec![
                PgValue::Int4(10),
                PgValue::Int4(20),
                PgValue::Int4(30),
            ])
        );
    }

    #[test]
    fn test_from_binary_array_with_null() {
        // Binary array with a NULL element
        let mut data = Vec::new();
        data.extend_from_slice(&1_i32.to_be_bytes()); // ndim = 1
        data.extend_from_slice(&1_i32.to_be_bytes()); // flags = has_null
        data.extend_from_slice(&23_u32.to_be_bytes()); // element OID = INT4
        data.extend_from_slice(&2_i32.to_be_bytes()); // dim length = 2
        data.extend_from_slice(&1_i32.to_be_bytes()); // lower bound = 1
        // element 0: 42
        data.extend_from_slice(&4_i32.to_be_bytes());
        data.extend_from_slice(&42_i32.to_be_bytes());
        // element 1: NULL
        data.extend_from_slice(&(-1_i32).to_be_bytes());

        let val = PgValue::from_binary(oid::INT4_ARRAY, &data).unwrap();
        assert_eq!(val, PgValue::Array(vec![PgValue::Int4(42), PgValue::Null,]));
    }

    #[test]
    fn test_from_binary_array_empty() {
        // ndim=0 → empty array
        let mut data = Vec::new();
        data.extend_from_slice(&0_i32.to_be_bytes()); // ndim = 0
        data.extend_from_slice(&0_i32.to_be_bytes()); // flags = 0
        data.extend_from_slice(&23_u32.to_be_bytes()); // element OID

        let val = PgValue::from_binary(oid::INT4_ARRAY, &data).unwrap();
        assert_eq!(val, PgValue::Array(Vec::new()));
    }

    #[test]
    fn test_from_binary_array_bool() {
        let mut data = Vec::new();
        data.extend_from_slice(&1_i32.to_be_bytes()); // ndim = 1
        data.extend_from_slice(&0_i32.to_be_bytes()); // flags
        data.extend_from_slice(&16_u32.to_be_bytes()); // element OID = BOOL
        data.extend_from_slice(&2_i32.to_be_bytes()); // dim length = 2
        data.extend_from_slice(&1_i32.to_be_bytes()); // lower bound
        // true
        data.extend_from_slice(&1_i32.to_be_bytes()); // len = 1
        data.push(1);
        // false
        data.extend_from_slice(&1_i32.to_be_bytes());
        data.push(0);

        let val = PgValue::from_binary(oid::BOOL_ARRAY, &data).unwrap();
        assert_eq!(
            val,
            PgValue::Array(vec![PgValue::Bool(true), PgValue::Bool(false)])
        );
    }

    #[test]
    fn test_from_binary_array_float8() {
        let mut data = Vec::new();
        data.extend_from_slice(&1_i32.to_be_bytes());
        data.extend_from_slice(&0_i32.to_be_bytes());
        data.extend_from_slice(&701_u32.to_be_bytes()); // FLOAT8
        data.extend_from_slice(&2_i32.to_be_bytes());
        data.extend_from_slice(&1_i32.to_be_bytes());
        // 1.5
        data.extend_from_slice(&8_i32.to_be_bytes());
        data.extend_from_slice(&1.5_f64.to_be_bytes());
        // 2.5
        data.extend_from_slice(&8_i32.to_be_bytes());
        data.extend_from_slice(&2.5_f64.to_be_bytes());

        let val = PgValue::from_binary(oid::FLOAT8_ARRAY, &data).unwrap();
        assert_eq!(
            val,
            PgValue::Array(vec![PgValue::Float8(1.5), PgValue::Float8(2.5)])
        );
    }

    #[test]
    fn test_binary_roundtrip_int4() {
        let original = PgValue::Int4(12345);
        let bytes = original.to_binary_bytes().unwrap();
        let decoded = PgValue::from_binary(oid::INT4, &bytes).unwrap();
        assert_eq!(original, decoded);
    }

    #[test]
    fn test_binary_roundtrip_float8() {
        let original = PgValue::Float8(std::f64::consts::PI);
        let bytes = original.to_binary_bytes().unwrap();
        let decoded = PgValue::from_binary(oid::FLOAT8, &bytes).unwrap();
        assert_eq!(original, decoded);
    }

    #[test]
    fn test_binary_roundtrip_uuid() {
        let original = PgValue::Uuid([
            0xDE, 0xAD, 0xBE, 0xEF, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
        ]);
        let bytes = original.to_binary_bytes().unwrap();
        let decoded = PgValue::from_binary(oid::UUID, &bytes).unwrap();
        assert_eq!(original, decoded);
    }

    #[test]
    fn test_binary_roundtrip_interval() {
        let original = PgValue::Interval {
            months: 13,
            days: 5,
            microseconds: 7_200_000_000,
        };
        let bytes = original.to_binary_bytes().unwrap();
        let decoded = PgValue::from_binary(oid::INTERVAL, &bytes).unwrap();
        assert_eq!(original, decoded);
    }

    #[test]
    fn test_binary_roundtrip_bool() {
        for b in [true, false] {
            let original = PgValue::Bool(b);
            let bytes = original.to_binary_bytes().unwrap();
            let decoded = PgValue::from_binary(oid::BOOL, &bytes).unwrap();
            assert_eq!(original, decoded);
        }
    }

    // ─── MacAddr Tests ────────────────────────────────────────────

    #[test]
    fn test_macaddr_text_roundtrip() {
        let mac = [0x08, 0x00, 0x2b, 0x01, 0x02, 0x03];
        let val = PgValue::MacAddr(mac);
        let text = val.to_text_bytes().unwrap();
        assert_eq!(std::str::from_utf8(&text).unwrap(), "08:00:2b:01:02:03");
        let decoded = PgValue::from_text(oid::MACADDR, b"08:00:2b:01:02:03").unwrap();
        assert_eq!(decoded, PgValue::MacAddr(mac));
    }

    #[test]
    fn test_macaddr_binary_roundtrip() {
        let mac = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF];
        let val = PgValue::MacAddr(mac);
        let bytes = val.to_binary_bytes().unwrap();
        assert_eq!(bytes, vec![0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        let decoded = PgValue::from_binary(oid::MACADDR, &bytes).unwrap();
        assert_eq!(decoded, PgValue::MacAddr(mac));
    }

    #[test]
    fn test_macaddr_dash_format() {
        let decoded = parse_macaddr_text("08-00-2b-01-02-03").unwrap();
        assert_eq!(decoded, [0x08, 0x00, 0x2b, 0x01, 0x02, 0x03]);
    }

    #[test]
    fn test_macaddr_invalid() {
        assert!(parse_macaddr_text("not_a_mac").is_err());
        assert!(parse_macaddr_text("08:00:2b").is_err()); // too few
        assert!(parse_macaddr_text("08:00:2b:01:02:03:04").is_err()); // too many
        assert!(parse_macaddr_text("ZZ:00:2b:01:02:03").is_err()); // bad hex
    }

    #[test]
    fn test_macaddr_tosql_fromsql() {
        let mac: [u8; 6] = [0x01, 0x23, 0x45, 0x67, 0x89, 0xAB];
        let val = mac.to_sql();
        assert!(matches!(val, PgValue::MacAddr(_)));
        assert_eq!(mac.type_oid(), oid::MACADDR);
        let decoded: [u8; 6] = FromSql::from_sql(&val).unwrap();
        assert_eq!(decoded, mac);
    }

    // ─── Point Tests ──────────────────────────────────────────────

    #[test]
    fn test_point_text_roundtrip() {
        let val = PgValue::Point { x: 1.5, y: -2.5 };
        let text = val.to_text_bytes().unwrap();
        assert_eq!(std::str::from_utf8(&text).unwrap(), "(1.5,-2.5)");
        let decoded = PgValue::from_text(oid::POINT, b"(1.5,-2.5)").unwrap();
        match decoded {
            PgValue::Point { x, y } => {
                assert!((x - 1.5).abs() < f64::EPSILON);
                assert!((y - (-2.5)).abs() < f64::EPSILON);
            }
            _ => panic!("Expected Point"),
        }
    }

    #[test]
    fn test_point_binary_roundtrip() {
        let val = PgValue::Point {
            x: std::f64::consts::PI,
            y: std::f64::consts::E,
        };
        let bytes = val.to_binary_bytes().unwrap();
        assert_eq!(bytes.len(), 16);
        let decoded = PgValue::from_binary(oid::POINT, &bytes).unwrap();
        match decoded {
            PgValue::Point { x, y } => {
                assert!((x - std::f64::consts::PI).abs() < f64::EPSILON);
                assert!((y - std::f64::consts::E).abs() < f64::EPSILON);
            }
            _ => panic!("Expected Point"),
        }
    }

    #[test]
    fn test_point_tosql_fromsql() {
        let pt: (f64, f64) = (10.0, 20.0);
        let val = pt.to_sql();
        assert!(matches!(val, PgValue::Point { .. }));
        assert_eq!(pt.type_oid(), oid::POINT);
        let decoded: (f64, f64) = FromSql::from_sql(&val).unwrap();
        assert!((decoded.0 - 10.0).abs() < f64::EPSILON);
        assert!((decoded.1 - 20.0).abs() < f64::EPSILON);
    }

    #[test]
    fn test_point_parse_without_parens() {
        let (x, y) = parse_point_text("3.5,7.2").unwrap();
        assert!((x - 3.5).abs() < f64::EPSILON);
        assert!((y - 7.2).abs() < f64::EPSILON);
    }

    #[test]
    fn test_point_parse_with_spaces() {
        let (x, y) = parse_point_text("( 3.5 , 7.2 )").unwrap();
        assert!((x - 3.5).abs() < f64::EPSILON);
        assert!((y - 7.2).abs() < f64::EPSILON);
    }

    #[test]
    fn test_point_parse_invalid() {
        assert!(parse_point_text("nope").is_err());
        assert!(parse_point_text("(1.0)").is_err());
    }

    // ─── Range Tests ──────────────────────────────────────────────

    #[test]
    fn test_range_text_roundtrip() {
        let val = PgValue::Range("[1,10)".to_string());
        let text = val.to_text_bytes().unwrap();
        assert_eq!(std::str::from_utf8(&text).unwrap(), "[1,10)");
    }

    #[test]
    fn test_range_from_text_int4range() {
        let decoded = PgValue::from_text(oid::INT4RANGE, b"[1,10)").unwrap();
        assert_eq!(decoded, PgValue::Range("[1,10)".to_string()));
    }

    #[test]
    fn test_range_from_text_tsrange() {
        let decoded = PgValue::from_text(oid::TSRANGE, b"[2024-01-01,2024-12-31]").unwrap();
        assert_eq!(
            decoded,
            PgValue::Range("[2024-01-01,2024-12-31]".to_string())
        );
    }

    #[test]
    fn test_range_empty() {
        let decoded = PgValue::from_text(oid::INT4RANGE, b"empty").unwrap();
        assert_eq!(decoded, PgValue::Range("empty".to_string()));
    }

    #[test]
    fn test_range_all_oid_variants() {
        for oid_val in [
            oid::INT4RANGE,
            oid::INT8RANGE,
            oid::NUMRANGE,
            oid::TSRANGE,
            oid::TSTZRANGE,
            oid::DATERANGE,
        ] {
            let decoded = PgValue::from_text(oid_val, b"[1,10)").unwrap();
            assert!(matches!(decoded, PgValue::Range(_)));
        }
    }

    // ─── Unix Socket Config Tests ─────────────────────────────────

    #[test]
    fn test_pgconfig_with_socket_dir() {
        use crate::connection::PgConfig;
        let config = PgConfig::new("localhost", 5432, "user", "pass", "mydb")
            .with_socket_dir("/var/run/postgresql");
        assert_eq!(config.socket_dir, Some("/var/run/postgresql".to_string()));
    }

    #[test]
    fn test_pgconfig_from_url_unix_query_param() {
        use crate::connection::PgConfig;
        let config =
            PgConfig::from_url("postgres://user:pass@/mydb?host=/var/run/postgresql").unwrap();
        assert_eq!(config.socket_dir, Some("/var/run/postgresql".to_string()));
        assert_eq!(config.database, "mydb");
        assert_eq!(config.user, "user");
    }

    #[test]
    fn test_pgconfig_from_url_percent_encoded() {
        use crate::connection::PgConfig;
        let config =
            PgConfig::from_url("postgres://user:pass@%2Fvar%2Frun%2Fpostgresql/mydb").unwrap();
        assert_eq!(config.socket_dir, Some("/var/run/postgresql".to_string()));
        assert_eq!(config.database, "mydb");
    }

    #[test]
    fn test_pgconfig_from_url_tcp_unchanged() {
        use crate::connection::PgConfig;
        let config = PgConfig::from_url("postgres://user:pass@localhost:5433/mydb").unwrap();
        assert!(config.socket_dir.is_none());
        assert_eq!(config.host, "localhost");
        assert_eq!(config.port, 5433);
        assert_eq!(config.database, "mydb");
    }

    #[test]
    fn test_macaddr_prefers_binary() {
        let val = PgValue::MacAddr([0; 6]);
        assert!(val.prefers_binary());
    }

    #[test]
    fn test_point_prefers_binary() {
        let val = PgValue::Point { x: 0.0, y: 0.0 };
        assert!(val.prefers_binary());
    }

    // ─── C.2: TypeRegistry tests ──────────────────────────────────────────────

    #[test]
    fn test_type_registry_custom_codec() {
        let mut registry = TypeRegistry::new();
        let oid = 99999;
        registry.register(
            oid,
            Box::new(|v| match v {
                PgValue::Text(s) => Some(s.as_bytes().to_vec()),
                _ => None,
            }),
            Box::new(|data| {
                let s =
                    std::str::from_utf8(data).map_err(|_| PgError::Protocol("bad utf8".into()))?;
                Ok(PgValue::Text(s.to_uppercase()))
            }),
        );
        assert!(registry.has_decoder(oid));
        let decoded = registry.decode(oid, b"hello").unwrap().unwrap();
        assert_eq!(decoded, PgValue::Text("HELLO".to_string()));

        let encoded = registry
            .encode(oid, &PgValue::Text("world".to_string()))
            .unwrap();
        assert_eq!(encoded, Some(b"world".to_vec()));
    }

    #[test]
    fn test_type_registry_unknown_oid() {
        let registry = TypeRegistry::new();
        assert!(registry.decode(12345, b"data").is_none());
        assert!(registry.encode(12345, &PgValue::Null).is_none());
        assert!(!registry.has_decoder(12345));
    }

    // ─── C.3: Custom Enum tests ───────────────────────────────────────────────

    #[test]
    fn test_register_enum_decode_valid() {
        let mut registry = TypeRegistry::new();
        registry.register_enum(50001, &["active", "inactive", "pending"]);
        let val = registry.decode(50001, b"active").unwrap().unwrap();
        assert_eq!(val, PgValue::Text("active".to_string()));
    }

    #[test]
    fn test_register_enum_decode_invalid_variant() {
        let mut registry = TypeRegistry::new();
        registry.register_enum(50001, &["active", "inactive"]);
        let result = registry.decode(50001, b"deleted");
        assert!(result.unwrap().is_err());
    }

    #[test]
    fn test_register_enum_encode() {
        let mut registry = TypeRegistry::new();
        registry.register_enum(50001, &["active", "inactive"]);
        let encoded = registry
            .encode(50001, &PgValue::Text("active".to_string()))
            .unwrap();
        assert_eq!(encoded, Some(b"active".to_vec()));
    }

    // ─── C.4: Composite type tests ───────────────────────────────────────────

    #[test]
    fn test_register_composite_decode() {
        let mut registry = TypeRegistry::new();
        // Composite with (int4, text, bool) fields
        registry.register_composite(60001, &[oid::INT4, oid::TEXT, oid::BOOL]);
        let val = registry.decode(60001, b"(42,hello,t)").unwrap().unwrap();
        match val {
            PgValue::Array(fields) => {
                assert_eq!(fields.len(), 3);
                assert_eq!(fields[0], PgValue::Int4(42));
                assert_eq!(fields[1], PgValue::Text("hello".to_string()));
                assert_eq!(fields[2], PgValue::Bool(true));
            }
            other => panic!("Expected Array, got {:?}", other),
        }
    }

    #[test]
    fn test_register_composite_with_nulls() {
        let mut registry = TypeRegistry::new();
        registry.register_composite(60002, &[oid::INT4, oid::TEXT]);
        let val = registry.decode(60002, b"(42,)").unwrap().unwrap();
        match val {
            PgValue::Array(fields) => {
                assert_eq!(fields.len(), 2);
                assert_eq!(fields[0], PgValue::Int4(42));
                assert_eq!(fields[1], PgValue::Null);
            }
            other => panic!("Expected Array, got {:?}", other),
        }
    }

    #[test]
    fn test_register_composite_encode() {
        let mut registry = TypeRegistry::new();
        registry.register_composite(60001, &[oid::INT4, oid::TEXT]);
        let val = PgValue::Array(vec![PgValue::Int4(42), PgValue::Text("hello".to_string())]);
        let encoded = registry.encode(60001, &val).unwrap();
        assert_eq!(encoded, Some(b"(42,hello)".to_vec()));
    }

    #[test]
    fn test_parse_composite_fields_quoted() {
        let fields = parse_composite_fields(r#"42,"hello, world",t"#);
        assert_eq!(fields, vec!["42", "hello, world", "t"]);
    }

    #[test]
    fn test_parse_composite_fields_escaped_quote() {
        let fields = parse_composite_fields(r#""say ""hi""",42"#);
        assert_eq!(fields, vec![r#"say "hi""#, "42"]);
    }

    // ─── with_param_bytes parity ──────────────────────────────────

    #[test]
    fn test_with_param_bytes_matches_to_bytes() {
        let values = vec![
            PgValue::Null,
            PgValue::Bool(true),
            PgValue::Bool(false),
            PgValue::Int2(-12),
            PgValue::Int4(123_456),
            PgValue::Int8(-9_000_000_000),
            PgValue::Float4(1.25),
            PgValue::Float8(-2.5),
            PgValue::Text("héllo".to_string()),
            PgValue::Bytes(vec![0, 1, 2, 255]),
            PgValue::Json("{\"a\":1}".to_string()),
            PgValue::Jsonb(b"{\"a\":1}".to_vec()),
            PgValue::Uuid([7u8; 16]),
            PgValue::Date(8_000),
            PgValue::Time(3_600_000_000),
            PgValue::Timestamp(1_000_000),
            PgValue::Timestamptz(-1_000_000),
            PgValue::Interval {
                months: 1,
                days: 2,
                microseconds: 3,
            },
            PgValue::Inet("10.0.0.1/32".to_string()),
            PgValue::Numeric("123.4500".to_string()),
            PgValue::MacAddr([1, 2, 3, 4, 5, 6]),
            PgValue::MacAddr8([1, 2, 3, 4, 5, 6, 7, 8]),
            PgValue::Point { x: 1.0, y: -2.0 },
            PgValue::Bit {
                len: 10,
                data: vec![0b1010_1010, 0b1100_0000],
            },
            PgValue::Range("[1,10)".to_string()),
            PgValue::Array(vec![PgValue::Int4(1), PgValue::Null]),
            PgValue::Oid(3_000_000_000),
            PgValue::Bytes(vec![0, 0x5c, 0xff]),
        ];
        for v in &values {
            for binary in [true, false] {
                let expected = if binary {
                    v.to_binary_bytes()
                } else {
                    v.to_text_bytes()
                };
                let got = v.with_param_bytes(binary, |b| b.map(<[u8]>::to_vec));
                assert_eq!(got, expected, "{:?} (binary = {})", v, binary);
            }
        }
    }

    // ─── Hostile / malformed binary values ────────────────────────────────────

    /// Build a binary array value (1-D unless `dims` says otherwise).
    fn array_wire(elem_oid: u32, dims: &[(i32, i32)], elems: &[Option<&[u8]>]) -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(&(dims.len() as i32).to_be_bytes());
        d.extend_from_slice(&i32::from(elems.iter().any(Option::is_none)).to_be_bytes());
        d.extend_from_slice(&elem_oid.to_be_bytes());
        for (len, lower) in dims {
            d.extend_from_slice(&len.to_be_bytes());
            d.extend_from_slice(&lower.to_be_bytes());
        }
        for e in elems {
            match e {
                None => d.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(b) => {
                    d.extend_from_slice(&(b.len() as i32).to_be_bytes());
                    d.extend_from_slice(b);
                }
            }
        }
        d
    }

    /// A valid binary sample for every type with a binary decoder.
    fn binary_samples() -> Vec<(u32, Vec<u8>)> {
        let one = 1i32.to_be_bytes();
        let two = 2i32.to_be_bytes();
        let mut interval = Vec::new();
        interval.extend_from_slice(&(-5_400_000_000i64).to_be_bytes());
        interval.extend_from_slice(&3i32.to_be_bytes());
        interval.extend_from_slice(&14i32.to_be_bytes());
        let mut point = 1.5f64.to_be_bytes().to_vec();
        point.extend_from_slice(&(-2.0f64).to_be_bytes());
        let mut inet6 = vec![3, 64, 0, 16];
        inet6.extend_from_slice(&[0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        let numeric = numeric_wire(0, 0, 2, &[12, 3400]);
        let uuid = [0x55u8; 16];
        let mut samples = vec![
            (oid::BOOL, vec![1]),
            (oid::BYTEA, vec![0, 1, 0xff]),
            (oid::NAME, b"name".to_vec()),
            (oid::INT8, 42i64.to_be_bytes().to_vec()),
            (oid::INT2, 42i16.to_be_bytes().to_vec()),
            (oid::INT4, 42i32.to_be_bytes().to_vec()),
            (oid::TEXT, "héllo".as_bytes().to_vec()),
            (oid::OID, 3_000_000_000u32.to_be_bytes().to_vec()),
            (oid::JSON, b"{\"a\":1}".to_vec()),
            (oid::FLOAT4, 1.5f32.to_be_bytes().to_vec()),
            (oid::FLOAT8, 1.5f64.to_be_bytes().to_vec()),
            (oid::BPCHAR, b"ab  ".to_vec()),
            (oid::VARCHAR, b"v".to_vec()),
            (oid::DATE, 8840i32.to_be_bytes().to_vec()),
            (oid::TIME, 3_600_000_000i64.to_be_bytes().to_vec()),
            (
                oid::TIMESTAMP,
                763_776_000_000_000i64.to_be_bytes().to_vec(),
            ),
            (
                oid::TIMESTAMPTZ,
                763_776_000_000_000i64.to_be_bytes().to_vec(),
            ),
            (oid::INTERVAL, interval),
            (oid::NUMERIC, numeric.clone()),
            (oid::UUID, uuid.to_vec()),
            (oid::JSONB, b"\x01{\"a\": 1}".to_vec()),
            (oid::INET, vec![2, 32, 0, 4, 10, 0, 0, 1]),
            (oid::CIDR, inet6),
            (oid::MACADDR, vec![1, 2, 3, 4, 5, 6]),
            (oid::MACADDR8, vec![1, 2, 3, 4, 5, 6, 7, 8]),
            (oid::BIT, vec![0, 0, 0, 10, 0b1010_1010, 0b1100_0000]),
            (oid::VARBIT, vec![0, 0, 0, 3, 0b1010_0000]),
            (oid::POINT, point),
        ];
        let arrays: [(u32, u32, Vec<u8>); 12] = [
            (oid::BOOL_ARRAY, oid::BOOL, vec![1]),
            (oid::INT2_ARRAY, oid::INT2, vec![0, 7]),
            (oid::INT4_ARRAY, oid::INT4, one.to_vec()),
            (oid::INT8_ARRAY, oid::INT8, 9i64.to_be_bytes().to_vec()),
            (
                oid::FLOAT4_ARRAY,
                oid::FLOAT4,
                0.5f32.to_be_bytes().to_vec(),
            ),
            (
                oid::FLOAT8_ARRAY,
                oid::FLOAT8,
                0.5f64.to_be_bytes().to_vec(),
            ),
            (oid::TEXT_ARRAY, oid::TEXT, b"a,b".to_vec()),
            (oid::VARCHAR_ARRAY, oid::VARCHAR, b"x".to_vec()),
            (oid::UUID_ARRAY, oid::UUID, uuid.to_vec()),
            (oid::JSONB_ARRAY, oid::JSONB, b"\x01[]".to_vec()),
            (oid::JSON_ARRAY, oid::JSON, b"[]".to_vec()),
            (oid::NUMERIC_ARRAY, oid::NUMERIC, numeric),
        ];
        for (array_oid, elem_oid, elem) in arrays {
            samples.push((
                array_oid,
                array_wire(elem_oid, &[(2, 1)], &[Some(&elem), None]),
            ));
        }
        samples.push((
            oid::INT4_ARRAY,
            array_wire(oid::INT4, &[(2, 1), (1, 1)], &[Some(&one), Some(&two)]),
        ));
        samples
    }

    #[test]
    fn test_binary_samples_decode() {
        for (type_oid, data) in binary_samples() {
            assert!(has_binary_decoder(type_oid), "{}", type_oid);
            let v = PgValue::from_binary(type_oid, &data);
            assert!(v.is_ok(), "type {}: {:?}", type_oid, v);
        }
    }

    /// Deterministic mini-fuzz: every prefix, every single-byte mutation and
    /// some extensions of a valid value of every binary-decoded type must be
    /// decoded (or rejected) without panicking — and rendering the result
    /// as text must not panic either.
    #[test]
    fn test_from_binary_never_panics() {
        let check = |type_oid: u32, data: &[u8]| {
            if let Ok(v) = PgValue::from_binary(type_oid, data) {
                let _ = v.to_text_bytes();
                let _ = v.to_binary_bytes();
            }
        };
        for (type_oid, sample) in binary_samples() {
            for end in 0..=sample.len() {
                check(type_oid, &sample[..end]);
            }
            for i in 0..sample.len() {
                for v in [0x00, 0x01, 0x7f, 0x80, 0xfe, 0xff, sample[i] ^ 0xff] {
                    let mut m = sample.clone();
                    m[i] = v;
                    check(type_oid, &m);
                }
            }
            for extra in [&[0u8][..], &[0xff; 4], &[0; 16]] {
                let mut m = sample.clone();
                m.extend_from_slice(extra);
                check(type_oid, &m);
            }
        }
    }

    #[test]
    fn test_from_text_never_panics() {
        let samples: &[&str] = &[
            "2024-03-15 10:00:00.123456+07",
            "0044-03-15 10:00:00+00:53:28 BC",
            "-1 days -01:30:00.5",
            "@ 1 year 2 mons ago",
            "+1-2 -3 +4:05:06",
            "P1Y2M3DT4H5M6.5S",
            "550e8400-e29b-41d4-a716-446655440000",
            "\\x00ff5c",
            "a\\000b\\\\",
            "(1.5,-2)",
            "01:02:03:04:05:06",
            "10101",
            "é",
            "infinity",
            "t",
        ];
        let oids = [
            oid::BOOL,
            oid::INT2,
            oid::INT4,
            oid::OID,
            oid::INT8,
            oid::FLOAT4,
            oid::FLOAT8,
            oid::NUMERIC,
            oid::BYTEA,
            oid::UUID,
            oid::DATE,
            oid::TIME,
            oid::TIMESTAMP,
            oid::TIMESTAMPTZ,
            oid::INTERVAL,
            oid::MACADDR,
            oid::MACADDR8,
            oid::BIT,
            oid::POINT,
            oid::INT4RANGE,
            oid::TEXT,
        ];
        for s in samples {
            let bytes = s.as_bytes();
            let mut variants: Vec<Vec<u8>> =
                (0..=bytes.len()).map(|e| bytes[..e].to_vec()).collect();
            for i in 0..bytes.len() {
                for v in [b'-', b'+', b':', b'.', b' ', b'9', 0xc3, 0xff] {
                    let mut m = bytes.to_vec();
                    m[i] = v;
                    variants.push(m);
                }
            }
            for v in &variants {
                for &o in &oids {
                    let _ = PgValue::from_text(o, v);
                }
            }
        }
    }

    #[test]
    fn test_binary_array_rejects_hostile_headers() {
        let one = 1i32.to_be_bytes();
        // Dimension length -1 and i32::MAX: errors, no huge allocation.
        for len in [-1, i32::MAX] {
            let d = array_wire(oid::INT4, &[(len, 1)], &[]);
            assert!(
                PgValue::from_binary(oid::INT4_ARRAY, &d).is_err(),
                "{}",
                len
            );
        }
        // Product of dimensions overflowing / exceeding the payload.
        let d = array_wire(oid::INT4, &[(65_536, 1), (65_536, 1)], &[]);
        assert!(PgValue::from_binary(oid::INT4_ARRAY, &d).is_err());
        // Too many dimensions, bad flags, lower bound overflow.
        let d = array_wire(oid::INT4, &[(1, 1); 7], &[Some(&one)]);
        assert!(PgValue::from_binary(oid::INT4_ARRAY, &d).is_err());
        let mut d = array_wire(oid::INT4, &[(1, 1)], &[Some(&one)]);
        d[7] = 2;
        assert!(PgValue::from_binary(oid::INT4_ARRAY, &d).is_err());
        let d = array_wire(oid::INT4, &[(2, i32::MAX)], &[Some(&one), Some(&one)]);
        assert!(PgValue::from_binary(oid::INT4_ARRAY, &d).is_err());
        // Element type must match the array type.
        let d = array_wire(oid::TEXT, &[(1, 1)], &[Some(b"hi")]);
        assert!(PgValue::from_binary(oid::INT4_ARRAY, &d).is_err());
        // Element length below -1, trailing bytes.
        let mut d = array_wire(oid::INT4, &[(1, 1)], &[]);
        d.extend_from_slice(&(-2i32).to_be_bytes());
        assert!(PgValue::from_binary(oid::INT4_ARRAY, &d).is_err());
        let mut d = array_wire(oid::INT4, &[(1, 1)], &[Some(&one)]);
        d.push(0);
        assert!(PgValue::from_binary(oid::INT4_ARRAY, &d).is_err());
    }

    #[test]
    fn test_binary_array_nested_array_oid_does_not_recurse() {
        // Each level claims int4[] elements that are themselves int4[]
        // values: rejected at the first level instead of recursing (a deep
        // payload used to overflow the stack and abort the process).
        let depth = 100_000usize;
        let mut value = array_wire(oid::INT4, &[], &[]);
        let mut wire = Vec::with_capacity(depth * 24 + 12);
        for _ in 0..depth {
            wire.clear();
            wire.extend_from_slice(&1i32.to_be_bytes());
            wire.extend_from_slice(&0i32.to_be_bytes());
            wire.extend_from_slice(&oid::INT4_ARRAY.to_be_bytes());
            wire.extend_from_slice(&1i32.to_be_bytes());
            wire.extend_from_slice(&1i32.to_be_bytes());
            wire.extend_from_slice(&(value.len() as i32).to_be_bytes());
            wire.extend_from_slice(&value);
            std::mem::swap(&mut value, &mut wire);
        }
        assert!(PgValue::from_binary(oid::INT4_ARRAY, &value).is_err());
    }

    #[test]
    fn test_binary_array_multi_dimensional() {
        let e: Vec<[u8; 4]> = (1..=6i32).map(|i| i.to_be_bytes()).collect();
        let elems: Vec<Option<&[u8]>> = e.iter().map(|b| Some(&b[..])).collect();
        let d = array_wire(oid::INT4, &[(2, 1), (3, 1)], &elems);
        let row = |a: i32| PgValue::Array((a..a + 3).map(PgValue::Int4).collect());
        assert_eq!(
            PgValue::from_binary(oid::INT4_ARRAY, &d).unwrap(),
            PgValue::Array(vec![row(1), row(4)])
        );
        // Round trip through the text encoder keeps the dimensions.
        let v = PgValue::Array(vec![row(1), row(4)]);
        assert_eq!(v.to_text_bytes().unwrap(), b"{{1,2,3},{4,5,6}}");
    }

    #[test]
    fn test_binary_fixed_sizes_are_exact() {
        assert!(PgValue::from_binary(oid::INT4, &[0, 5]).is_err());
        assert!(PgValue::from_binary(oid::INT4, &[0, 0, 0, 5, 0]).is_err());
        assert!(PgValue::from_binary(oid::BOOL, &[]).is_err());
        assert!(PgValue::from_binary(oid::UUID, &[0; 15]).is_err());
        assert!(PgValue::from_binary(oid::INET, &[2, 200, 0, 4, 1, 2, 3, 4]).is_err());
        assert!(PgValue::from_binary(oid::INET, &[2, 32, 0, 16, 1, 2, 3, 4]).is_err());
        assert!(PgValue::from_binary(oid::JSONB, b"\x02{}").is_err());
        assert!(PgValue::from_binary(oid::JSONB, b"").is_err());
        assert!(PgValue::from_binary(oid::TEXT, b"\xff").is_err());
    }

    #[test]
    fn test_binary_unknown_types_are_raw_bytes_not_lossy_text() {
        // int4range [1,10): no binary decoder → raw bytes, never text.
        let d = [0x02, 0, 0, 0, 4, 0, 0, 0, 1, 0, 0, 0, 4, 0, 0, 0, 10];
        assert_eq!(
            PgValue::from_binary(oid::INT4RANGE, &d).unwrap(),
            PgValue::Bytes(d.to_vec())
        );
        assert!(!has_binary_decoder(oid::INT4RANGE));
        assert!(!has_binary_decoder(1182)); // date[]
        assert!(!has_binary_decoder(790)); // money
        assert!(has_binary_decoder(oid::INT4_ARRAY));
    }

    #[test]
    fn test_varbit_length_is_validated() {
        // A bit length of -1 used to decode as 4294967295 and make
        // to_text_bytes allocate gigabytes.
        assert!(PgValue::from_binary(oid::VARBIT, &[0xff, 0xff, 0xff, 0xff]).is_err());
        assert!(PgValue::from_binary(oid::VARBIT, &[0x7f, 0xff, 0xff, 0xff]).is_err());
        assert!(PgValue::from_binary(oid::VARBIT, &[0, 0, 0, 9, 0xff]).is_err());
        // A corrupt length in a user-built value is capped by its data.
        let v = PgValue::Bit {
            len: u32::MAX,
            data: vec![0b1010_0000],
        };
        assert_eq!(v.to_text_bytes().unwrap(), b"10100000");
        assert_eq!(v.to_binary_bytes().unwrap(), vec![0, 0, 0, 8, 0b1010_0000]);
        assert!(PgValue::from_text(oid::BIT, b"1012").is_err());
    }

    // ─── Text parsers ─────────────────────────────────────────────────────────

    fn ts(s: &str, tz: bool) -> PgResult<i64> {
        parse_timestamp_text(s, tz)
    }

    #[test]
    fn test_multibyte_text_never_panics() {
        assert!(
            PgValue::from_text(oid::UUID, "00000000000000000000000000000é0".as_bytes()).is_err()
        );
        assert!(PgValue::from_text(oid::UUID, b"+0+0+0+0+0+0+0+0+0+0+0+0+0+0+0+0").is_err());
        assert!(PgValue::from_text(oid::TIME, "10:00:00.12345é".as_bytes()).is_err());
        assert!(PgValue::from_text(oid::TIMESTAMPTZ, "2024-01-01 00:00:00+0é".as_bytes()).is_err());
        assert_eq!(
            parse_uuid_text("{550E8400-E29B-41D4-A716-446655440000}").unwrap(),
            parse_uuid_text("550e8400e29b41d4a716446655440000").unwrap()
        );
    }

    #[test]
    fn test_date_text_validation() {
        assert!(parse_date_text("2024-03-00").is_err());
        assert!(parse_date_text("2024-13-01").is_err());
        assert!(parse_date_text("2023-02-29").is_err());
        assert!(parse_date_text("2024-02-29").is_ok());
        assert!(parse_date_text("0000-01-01").is_err());
        assert_eq!(parse_date_text("infinity").unwrap(), i32::MAX);
        assert_eq!(parse_date_text("-infinity").unwrap(), i32::MIN);
        // 44 BC = astronomical year -43.
        let bc = parse_date_text("0044-03-15 BC").unwrap();
        assert_eq!(format_date(bc), "0044-03-15 BC");
        assert_eq!(
            format_date(parse_date_text("0001-01-01 BC").unwrap()),
            "0001-01-01 BC"
        );
        assert_eq!(
            format_date(parse_date_text("10000-01-01").unwrap()),
            "10000-01-01"
        );
        assert_eq!(format_date(i32::MAX), "infinity");
        assert_eq!(format_date(i32::MIN), "-infinity");
        // Near the extremes: no overflow panic.
        let _ = format_date(i32::MAX - 1);
        let _ = format_date(i32::MIN + 1);
        let _ = format_timestamp(i64::MAX - 1);
        let _ = format_timestamp(i64::MIN + 1);
        assert_eq!(format_timestamp(i64::MAX), "infinity");
        assert_eq!(
            PgValue::Timestamptz(i64::MIN).to_text_bytes().unwrap(),
            b"-infinity"
        );
    }

    #[test]
    fn test_timestamptz_text_applies_utc_offset() {
        let utc = ts("2024-03-15 03:00:00.123456+00", true).unwrap();
        assert_eq!(ts("2024-03-15 10:00:00.123456+07", true).unwrap(), utc);
        assert_eq!(ts("2024-03-14 23:30:00.123456-03:30", true).unwrap(), utc);
        assert_eq!(ts("2024-03-15 03:00:00.123456", false).unwrap(), utc);
        // Variable-length fractions and none at all.
        assert_eq!(
            ts("2024-03-15 10:00:00.5+07", true).unwrap(),
            ts("2024-03-15 03:00:00.500000+00", true).unwrap()
        );
        assert_eq!(ts("2024-03-15 10:00:00+07", true).unwrap() + 123_456, utc);
        // Offsets with seconds (LMT) and BC.
        let lmt = ts("1900-01-01 00:00:00+06:42:04", true).unwrap();
        assert_eq!(lmt, ts("1899-12-31 17:17:56+00", true).unwrap());
        let bc = ts("0044-03-15 10:00:00+00 BC", true).unwrap();
        assert_eq!(format_timestamp_tz(bc), "0044-03-15 10:00:00+00 BC");
        // Infinity, and the offset must match the type.
        assert_eq!(ts("infinity", true).unwrap(), i64::MAX);
        assert_eq!(ts("-infinity", false).unwrap(), i64::MIN);
        assert!(ts("2024-03-15 10:00:00+07", false).is_err());
        assert!(ts("2024-03-15 10:00:00", true).is_err());
        assert!(ts("2024-03-15 10:00:00.1234567+00", true).is_err());
        assert!(ts("2024-03-15 25:00:00+00", true).is_err());
    }

    #[test]
    fn test_interval_text_all_styles() {
        const H: i64 = 3_600_000_000;
        const M: i64 = 60_000_000;
        const S: i64 = 1_000_000;
        let iv = |s: &str| parse_interval_text(s).unwrap();
        // postgres: the sign of the time field applies to all of it.
        assert_eq!(iv("-01:30:00"), (0, 0, -90 * M));
        assert_eq!(iv("-1 days -01:30:00"), (0, -1, -90 * M));
        assert_eq!(
            iv("1 year 2 mons -3 days +04:05:06.5"),
            (14, -3, 4 * H + 5 * M + 6 * S + 500_000)
        );
        assert_eq!(iv("00:00:00"), (0, 0, 0));
        assert_eq!(iv("-00:00:00.5"), (0, 0, -500_000));
        // postgres_verbose
        assert_eq!(
            iv("@ 1 year 2 mons -3 days 4 hours 5 mins 6.5 secs ago"),
            (-14, 3, -(4 * H + 5 * M + 6 * S + 500_000))
        );
        assert_eq!(iv("@ 0"), (0, 0, 0));
        // sql_standard: a leading '-' applies to every unsigned field.
        assert_eq!(iv("-1-2"), (-14, 0, 0));
        assert_eq!(iv("-3 4:05:06"), (0, -3, -(4 * H + 5 * M + 6 * S)));
        assert_eq!(iv("+1-2 -3 +4:05:06"), (14, -3, 4 * H + 5 * M + 6 * S));
        assert_eq!(iv("0"), (0, 0, 0));
        assert_eq!(iv("100:00:00"), (0, 0, 100 * H));
        // iso_8601 — used to decode silently as all zeros.
        assert_eq!(
            iv("P1Y2M-3DT4H5M6.5S"),
            (14, -3, 4 * H + 5 * M + 6 * S + 500_000)
        );
        assert_eq!(iv("PT0S"), (0, 0, 0));
        assert_eq!(iv("P-1Y-2MT-0.5S"), (-14, 0, -500_000));
        for bad in [
            "",
            "P",
            "PT",
            "garbage",
            "1 fortnight",
            "1-2-3",
            "P1X",
            "01:61:00",
        ] {
            assert!(parse_interval_text(bad).is_err(), "{:?}", bad);
        }
    }

    #[test]
    fn test_format_interval_negative_time() {
        let v = PgValue::Interval {
            months: 0,
            days: 0,
            microseconds: -5_400_000_000,
        };
        assert_eq!(v.to_text_bytes().unwrap(), b"-01:30:00");
        let v = PgValue::Interval {
            months: -14,
            days: 3,
            microseconds: -500_000,
        };
        let text = String::from_utf8(v.to_text_bytes().unwrap()).unwrap();
        assert_eq!(text, "-1 year -2 mons 3 days -00:00:00.500000");
        assert_eq!(parse_interval_text(&text).unwrap(), (-14, 3, -500_000));
    }

    #[test]
    fn test_bytea_text_decoding() {
        let d = |s: &[u8]| decode_bytea_text(s);
        assert_eq!(d(b"\\x00ff5C").unwrap(), vec![0, 0xff, 0x5c]);
        assert_eq!(d(b"\\x").unwrap(), Vec::<u8>::new());
        assert!(d(b"\\xzz1").is_err());
        assert!(d(b"\\x0").is_err());
        assert!(d(b"\\x0g").is_err());
        // Escape format (bytea_output = escape).
        assert_eq!(d(b"a\\000b\\\\").unwrap(), vec![b'a', 0, b'b', b'\\']);
        assert_eq!(d(b"\\377\\134").unwrap(), vec![0xff, 0x5c]);
        assert!(d(b"bad\\9").is_err());
        assert!(d(b"bad\\").is_err());
        assert!(d(b"\\400").is_err());
        assert_eq!(
            PgValue::from_text(oid::BYTEA, b"plain").unwrap(),
            PgValue::Bytes(b"plain".to_vec())
        );
    }

    #[test]
    fn test_bytes_in_text_array_are_hex_encoded() {
        let v = PgValue::Array(vec![PgValue::Bytes(vec![0xde, 0xad, b'\\']), PgValue::Null]);
        assert_eq!(v.to_text_bytes().unwrap(), br#"{"\\xdead5c",NULL}"#);
        assert_eq!(
            PgValue::Bytes(vec![1, 0xab]).to_text_bytes().unwrap(),
            b"\\x01ab"
        );
    }

    #[test]
    fn test_oid_is_unsigned() {
        let big = PgValue::from_text(oid::OID, b"3000000000").unwrap();
        assert_eq!(big, PgValue::Oid(3_000_000_000));
        assert_eq!(
            PgValue::from_binary(oid::OID, &3_000_000_000u32.to_be_bytes()).unwrap(),
            big
        );
        assert!(i32::from_sql(&big).is_err());
        assert_eq!(i64::from_sql(&big).unwrap(), 3_000_000_000);
        assert_eq!(u32::from_sql(&big).unwrap(), 3_000_000_000);
        assert_eq!(i32::from_sql(&PgValue::Oid(1259)).unwrap(), 1259);
        assert_eq!(String::from_sql(&big).unwrap(), "3000000000");
        assert!(PgValue::from_text(oid::OID, b"-1").is_err());
        assert_eq!(3_000_000_000u32.to_sql().binary_type_oid(), oid::OID);
    }

    #[test]
    fn test_bool_text_is_strict() {
        assert_eq!(
            PgValue::from_text(oid::BOOL, b"t").unwrap(),
            PgValue::Bool(true)
        );
        assert_eq!(
            PgValue::from_text(oid::BOOL, b"f").unwrap(),
            PgValue::Bool(false)
        );
        assert!(PgValue::from_text(oid::BOOL, b"maybe").is_err());
    }

    #[test]
    fn test_param_type_oid() {
        assert_eq!(param_type_oid(&PgValue::Int4(1), 0), oid::INT4);
        assert_eq!(param_type_oid(&PgValue::Int8(1), oid::INT4), oid::INT8);
        assert_eq!(param_type_oid(&PgValue::Float4(1.0), 0), oid::FLOAT4);
        assert_eq!(param_type_oid(&PgValue::Jsonb(vec![]), 0), oid::JSONB);
        assert_eq!(
            param_type_oid(&PgValue::Timestamptz(0), 0),
            oid::TIMESTAMPTZ
        );
        // Text-format values and NULLs are inferred by the server…
        assert_eq!(param_type_oid(&PgValue::Text("x".into()), oid::TEXT), 0);
        assert_eq!(
            param_type_oid(&PgValue::Numeric("1".into()), oid::NUMERIC),
            0
        );
        assert_eq!(param_type_oid(&PgValue::Array(vec![]), oid::INT4_ARRAY), 0);
        assert_eq!(param_type_oid(&PgValue::Null, oid::INT4), 0);
        assert_eq!(param_type_oid(&PgValue::Bytes(vec![]), oid::BYTEA), 0);
        // …unless the value names a user-defined type (e.g. an enum).
        assert_eq!(
            param_type_oid(&PgValue::Text("happy".into()), 16_385),
            16_385
        );
        assert_eq!(Some(5i64).type_oid(), oid::INT8);
        assert_eq!(None::<i64>.type_oid(), 0);
    }
}
