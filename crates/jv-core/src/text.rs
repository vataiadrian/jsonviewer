//! Reading text from the source — only for visible rows, with bounded length.

use crate::bytes::Bytes;

/// Decodes a JSON string starting at the opening quote, producing at most `max_out` output
/// bytes. Returns (text, truncated?). Bad escape / UTF-8 → U+FFFD, never panics.
///
/// Bounded (F5): reads at most ~`max_out` bytes even if the string is 50 MB — previously it
/// searched the entire remainder of the string for the closing quote, on every frame.
pub fn decode_string<'a>(
    src: impl Into<Bytes<'a>>,
    quote_pos: u64,
    max_out: usize,
) -> (String, bool) {
    let src = src.into();
    let Some(start) = usize::try_from(quote_pos).ok().map(|p| p + 1) else {
        return (String::new(), false);
    };
    let mut raw: Vec<u8> = Vec::new();
    let mut i = start;
    loop {
        if raw.len() >= max_out {
            return (lossy_truncated(raw, max_out), true);
        }
        let Some(&b) = src.get(i) else {
            // End of the view (pread window) counts as truncation; end of file does not.
            let cut = (i as u64) < src.file_len();
            return (lossy_truncated(raw, max_out), cut);
        };
        match b {
            b'"' => return (lossy_truncated(raw, max_out), false),
            b'\\' => {
                let esc = src.get(i + 1).copied();
                i += 2;
                match esc {
                    Some(b'"') => raw.push(b'"'),
                    Some(b'\\') => raw.push(b'\\'),
                    Some(b'/') => raw.push(b'/'),
                    Some(b'b') => raw.push(0x08),
                    Some(b'f') => raw.push(0x0C),
                    Some(b'n') => raw.push(b'\n'),
                    Some(b'r') => raw.push(b'\r'),
                    Some(b't') => raw.push(b'\t'),
                    Some(b'u') => {
                        let (ch, used) = decode_unicode_escape(src, i);
                        i += used;
                        let mut buf = [0u8; 4];
                        raw.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                    _ => raw.extend_from_slice("\u{FFFD}".as_bytes()),
                }
            }
            _ => {
                // Copy an escape-free run in one go — searching only as far as still needed.
                let want = max_out.saturating_sub(raw.len()).max(1);
                let rest = src.range(i..i.saturating_add(want)).unwrap_or(&[]);
                // `b` is not a quote / backslash here, so the run is at least 1 byte.
                let run = memchr::memchr2(b'"', b'\\', rest)
                    .unwrap_or(rest.len())
                    .max(1);
                raw.extend_from_slice(rest.get(..run).unwrap_or(rest));
                i += run;
            }
        }
    }
}

/// `\uXXXX` (and surrogate pair) from the 4 hex digits after `\u`.
/// Returns (char, bytes consumed).
fn decode_unicode_escape(src: Bytes<'_>, at: usize) -> (char, usize) {
    let hex4 = |p: usize| -> Option<u32> {
        let h = src.range(p..p + 4).filter(|h| h.len() == 4)?;
        u32::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()
    };
    let Some(hi) = hex4(at) else {
        return ('\u{FFFD}', 0);
    };
    if (0xD800..0xDC00).contains(&hi)
        && src.range(at + 4..at + 6) == Some(b"\\u")
        && let Some(lo) = hex4(at + 6).filter(|lo| (0xDC00..0xE000).contains(lo))
    {
        let c = 0x10000 + ((hi - 0xD800) << 10) + (lo - 0xDC00);
        return (char::from_u32(c).unwrap_or('\u{FFFD}'), 10);
    }
    (char::from_u32(hi).unwrap_or('\u{FFFD}'), 4)
}

fn lossy_truncated(mut raw: Vec<u8>, max_out: usize) -> String {
    if raw.len() > max_out {
        raw.truncate(max_out);
    }
    // Cut at a char boundary: a truncated UTF-8 tail is dropped, not replaced with U+FFFD.
    match std::str::from_utf8(&raw) {
        Ok(_) => String::from_utf8(raw).unwrap_or_default(),
        Err(e) if e.error_len().is_none() => {
            raw.truncate(e.valid_up_to());
            String::from_utf8_lossy(&raw).into_owned()
        }
        Err(_) => String::from_utf8_lossy(&raw).into_owned(),
    }
}

/// Start of the value after a key: end of key string, whitespace, `:`, whitespace.
/// If the colon is missing (malformed input), the first non-whitespace after the key.
pub fn value_after_key<'a>(src: impl Into<Bytes<'a>>, key_start: u64) -> Option<u64> {
    let src = src.into();
    let mut i = usize::try_from(key_start).ok()? + 1;
    loop {
        let rest = src.range(i..)?;
        let rel = memchr::memchr2(b'"', b'\\', rest)?;
        i += rel;
        if src.get(i) == Some(&b'"') {
            i += 1;
            break;
        }
        i += 2;
    }
    let skip_ws = |i: usize| i + crate::scan::skip_whitespace(src.range(i..).unwrap_or(&[])).0;
    i = skip_ws(i);
    if src.get(i) == Some(&b':') {
        i = skip_ws(i + 1);
    }
    Some(i as u64)
}

/// JSON Path key segment: `.name` for ASCII identifiers, otherwise `['...']` escaped (F7).
pub fn key_segment(key: &str) -> String {
    let mut chars = key.chars();
    let ident = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if ident {
        return format!(".{key}");
    }
    let mut out = String::with_capacity(key.len() + 4);
    out.push_str("['");
    for c in key.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\u{:04x}", c as u32))
            }
            c => out.push(c),
        }
    }
    out.push_str("']");
    out
}

/// Raw text of a scalar (number/literal), at most `max` bytes.
pub fn raw_slice<'a>(src: impl Into<Bytes<'a>>, start: u64, len: u64, max: usize) -> String {
    let src = src.into();
    let s = usize::try_from(start).unwrap_or(usize::MAX);
    let l = usize::try_from(len).unwrap_or(usize::MAX).min(max);
    String::from_utf8_lossy(src.range(s..s.saturating_add(l)).unwrap_or(&[])).into_owned()
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_escapes_and_surrogates() {
        // `\uXXXX` sequences are assembled programmatically to keep the source file pure ASCII.
        let bs = '\\';
        let src = format!("\"a{bs}\"b{bs}{bs}c{bs}n{bs}u00e9{bs}ud83e{bs}udd80\"");
        let expected = format!("a\"b{bs}c\n{}{}", '\u{e9}', '\u{1F980}');
        assert_eq!(decode_string(src.as_bytes(), 0, 100), (expected, false));
    }

    #[test]
    fn truncates_on_char_boundary() {
        let src = "\"ááá\"".as_bytes();
        let (s, cut) = decode_string(src, 0, 3);
        assert_eq!(s, "á");
        assert!(cut);
    }

    #[test]
    fn key_segments() {
        assert_eq!(key_segment("email"), ".email");
        assert_eq!(key_segment("a b"), "['a b']");
        assert_eq!(key_segment("it's"), "['it\\'s']");
        assert_eq!(key_segment(""), "['']");
    }

    #[test]
    fn value_after_key_skips_escaped_quote() {
        let src = br#"{"k\"x" :  42}"#;
        assert_eq!(value_after_key(src, 1), Some(11));
    }
}
