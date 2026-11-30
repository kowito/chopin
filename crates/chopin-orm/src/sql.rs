//! Low-level SQL text helpers: identifier quoting, `LIKE` escaping and
//! placeholder scanning.
//!
//! Every identifier the ORM generates (table names, column names, index
//! names, …) goes through [`quote_ident`] / [`quote_table`], so reserved
//! words such as `order`, `user` or `group` work as column and table names.
//!
//! Note that a quoted identifier is **case-sensitive** in PostgreSQL:
//! `"Users"` and `users` are different tables.
use crate::{OrmError, OrmResult};

/// Quotes a single SQL identifier: wraps it in double quotes and doubles any
/// embedded `"`.
///
/// ```
/// assert_eq!(chopin_orm::quote_ident("order"), "\"order\"");
/// assert_eq!(chopin_orm::quote_ident("we\"ird"), "\"we\"\"ird\"");
/// ```
pub fn quote_ident(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 2);
    out.push('"');
    for c in name.chars() {
        if c == '"' {
            out.push('"');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// Quotes a table name that may be schema-qualified: each `.`-separated part
/// is quoted with [`quote_ident`], so `"app.users"` becomes `"app"."users"`.
///
/// ```
/// assert_eq!(chopin_orm::quote_table("user"), "\"user\"");
/// assert_eq!(chopin_orm::quote_table("app.users"), "\"app\".\"users\"");
/// ```
pub fn quote_table(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (i, part) in name.split('.').enumerate() {
        if i > 0 {
            out.push('.');
        }
        out.push_str(&quote_ident(part));
    }
    out
}

/// Quotes a column qualified by its table: `"table"."column"`.
pub fn quote_qualified(table: &str, column: &str) -> String {
    let mut out = quote_table(table);
    out.push('.');
    out.push_str(&quote_ident(column));
    out
}

/// Escapes the `LIKE` / `ILIKE` wildcards `%` and `_` (and the escape
/// character `\` itself) so that user input matches literally.
///
/// PostgreSQL's default `LIKE` escape character is the backslash, so the
/// result can be embedded in a pattern directly:
///
/// ```
/// let pattern = format!("{}%", chopin_orm::escape_like("50%_off"));
/// assert_eq!(pattern, "50\\%\\_off%");
/// ```
pub fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// A bind-parameter placeholder found in SQL text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Placeholder {
    /// `{}` — the next parameter, in order.
    Seq,
    /// `$n` — an explicitly numbered parameter (1-based).
    Numbered(usize),
}

/// A piece of SQL text produced by [`scan`].
pub(crate) enum Segment<'a> {
    /// Verbatim SQL text (including string literals, quoted identifiers,
    /// dollar-quoted strings and comments).
    Text(&'a str),
    /// A placeholder outside any literal/identifier/comment.
    Placeholder(Placeholder),
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

/// Splits SQL text into verbatim text and placeholders.
///
/// Text inside single-quoted literals (with `''` escapes, and backslash
/// escapes for `E'...'` strings), double-quoted identifiers, dollar-quoted
/// strings (`$$...$$`, `$tag$...$tag$`) and comments (`-- ...`, nested
/// `/* ... */`) is never treated as a placeholder. A `$` that continues an
/// identifier (`a$1`) is not a placeholder either.
pub(crate) fn scan<'a>(sql: &'a str, mut f: impl FnMut(Segment<'a>)) {
    let b = sql.as_bytes();
    let len = b.len();
    let mut i = 0;
    let mut text_start = 0;

    // Only ASCII bytes are ever compared below, so every slice boundary falls
    // on a UTF-8 character boundary.
    macro_rules! flush {
        ($end:expr) => {
            if text_start < $end {
                f(Segment::Text(&sql[text_start..$end]));
            }
        };
    }

    while i < len {
        match b[i] {
            b'\'' => {
                let escape_backslash = i > 0
                    && (b[i - 1] == b'E' || b[i - 1] == b'e')
                    && (i < 2 || !is_ident_byte(b[i - 2]));
                i += 1;
                while i < len {
                    if escape_backslash && b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b[i] == b'\'' {
                        if i + 1 < len && b[i + 1] == b'\'' {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i = (i + 1).min(len);
            }
            b'"' => {
                i += 1;
                while i < len {
                    if b[i] == b'"' {
                        if i + 1 < len && b[i + 1] == b'"' {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i = (i + 1).min(len);
            }
            b'-' if i + 1 < len && b[i + 1] == b'-' => {
                while i < len && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < len && b[i + 1] == b'*' => {
                let mut depth = 1usize;
                i += 2;
                while i < len && depth > 0 {
                    if b[i] == b'/' && i + 1 < len && b[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if b[i] == b'*' && i + 1 < len && b[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b'{' if i + 1 < len && b[i + 1] == b'}' => {
                flush!(i);
                f(Segment::Placeholder(Placeholder::Seq));
                i += 2;
                text_start = i;
            }
            b'$' if i == 0 || !is_ident_byte(b[i - 1]) => {
                let mut j = i + 1;
                if j < len && b[j].is_ascii_digit() {
                    while j < len && b[j].is_ascii_digit() {
                        j += 1;
                    }
                    // A number too large for usize can never be a valid
                    // parameter; report it as out of range.
                    let n = sql[i + 1..j].parse().unwrap_or(usize::MAX);
                    flush!(i);
                    f(Segment::Placeholder(Placeholder::Numbered(n)));
                    i = j;
                    text_start = i;
                    continue;
                }
                // Possible dollar-quote opening tag: `$$` or `$tag$`.
                if j < len && (b[j].is_ascii_alphabetic() || b[j] == b'_' || b[j] >= 0x80) {
                    while j < len && (is_ident_byte(b[j]) && b[j] != b'$') {
                        j += 1;
                    }
                }
                if j < len && b[j] == b'$' {
                    let tag = &sql[i..=j];
                    let body_start = j + 1;
                    match sql[body_start..].find(tag) {
                        Some(pos) => i = body_start + pos + tag.len(),
                        None => i = len,
                    }
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    flush!(len);
}

/// Checks that the `$n` placeholders in a final SQL statement are exactly
/// `$1..=$n_params` (each parameter referenced at least once, none out of
/// range).
pub(crate) fn verify_placeholders(sql: &str, n_params: usize) -> OrmResult<()> {
    let mut seen = vec![false; n_params];
    let mut out_of_range = None;
    scan(sql, |seg| {
        if let Segment::Placeholder(Placeholder::Numbered(n)) = seg {
            if n >= 1 && n <= n_params {
                seen[n - 1] = true;
            } else if out_of_range.is_none() {
                out_of_range = Some(n);
            }
        }
    });
    if let Some(n) = out_of_range {
        return Err(OrmError::ModelError(format!(
            "placeholder ${} is out of range: {} parameter(s) supplied for query `{}`",
            n, n_params, sql
        )));
    }
    if let Some(missing) = seen.iter().position(|s| !s) {
        return Err(OrmError::ModelError(format!(
            "parameter ${} is never referenced: {} parameter(s) supplied for query `{}`",
            missing + 1,
            n_params,
            sql
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn placeholders(sql: &str) -> Vec<Placeholder> {
        let mut out = Vec::new();
        scan(sql, |seg| {
            if let Segment::Placeholder(p) = seg {
                out.push(p);
            }
        });
        out
    }

    fn roundtrip(sql: &str) -> String {
        let mut out = String::new();
        scan(sql, |seg| match seg {
            Segment::Text(t) => out.push_str(t),
            Segment::Placeholder(Placeholder::Seq) => out.push_str("{}"),
            Segment::Placeholder(Placeholder::Numbered(n)) => out.push_str(&format!("${}", n)),
        });
        out
    }

    #[test]
    fn quote_ident_escapes_quotes() {
        assert_eq!(quote_ident("id"), "\"id\"");
        assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(quote_ident(""), "\"\"");
        assert_eq!(quote_table("s.t"), "\"s\".\"t\"");
        assert_eq!(quote_qualified("user", "order"), "\"user\".\"order\"");
    }

    #[test]
    fn escape_like_escapes_wildcards() {
        assert_eq!(escape_like("a%b_c\\d"), "a\\%b\\_c\\\\d");
        assert_eq!(escape_like("plain"), "plain");
    }

    #[test]
    fn scan_finds_placeholders_outside_literals() {
        assert_eq!(
            placeholders("a = {} AND b = $2"),
            vec![Placeholder::Seq, Placeholder::Numbered(2)]
        );
        assert!(placeholders("tags = '{}'").is_empty());
        assert!(placeholders("x = 'it''s {} $1'").is_empty());
        assert!(placeholders("x = E'it\\'s {} $1'").is_empty());
        assert!(placeholders("\"we{}ird$1\" = 1").is_empty());
        assert!(placeholders("x = $$ {} $1 $$").is_empty());
        assert!(placeholders("x = $tag$ {} $1 $tag$").is_empty());
        assert!(placeholders("x = 1 -- {} $1\n").is_empty());
        assert!(placeholders("x = 1 /* {} /* $1 */ $2 */").is_empty());
        assert!(placeholders("a$1 = 1").is_empty());
        assert_eq!(placeholders("x = 'a' || {} || 'b'"), vec![Placeholder::Seq]);
        assert_eq!(placeholders("x = '' AND y = {}"), vec![Placeholder::Seq]);
    }

    #[test]
    fn scan_roundtrips_text() {
        for sql in [
            "SELECT 'é{}' , \"ü\" FROM t WHERE a = $1 AND b = {}",
            "unterminated 'literal {}",
            "unterminated \"ident",
            "x = $tag$ never closed",
            "trailing $",
        ] {
            assert_eq!(roundtrip(sql), sql);
        }
    }

    #[test]
    fn verify_placeholders_checks_counts() {
        assert!(verify_placeholders("SELECT 1", 0).is_ok());
        assert!(verify_placeholders("a = $1 AND b = $2 OR c = $1", 2).is_ok());
        assert!(verify_placeholders("a = $1", 2).is_err());
        assert!(verify_placeholders("a = $3", 2).is_err());
        assert!(verify_placeholders("a = '$1'", 1).is_err());
        assert!(verify_placeholders("a = '$1'", 0).is_ok());
    }
}
