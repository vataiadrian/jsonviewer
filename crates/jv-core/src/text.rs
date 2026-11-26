//! Szöveg kiolvasása a forrásból — csak a látható sorokhoz, korlátos hosszon.

/// Egy JSON string dekódolása a nyitó idézőjeltől, legfeljebb `max_out` bájt kimenetig.
/// Visszaad: (szöveg, csonkolva-e). Hibás escape / UTF-8 → U+FFFD, nem pánik.
pub fn decode_string(src: &[u8], quote_pos: u64, max_out: usize) -> (String, bool) {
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
            return (lossy_truncated(raw, max_out), false);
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
                // Escape nélküli futam másolása egyben.
                let rest = src.get(i..).unwrap_or(&[]);
                let run = memchr::memchr2(b'"', b'\\', rest).unwrap_or(rest.len());
                let take = run.min(max_out.saturating_sub(raw.len()).max(1));
                raw.extend_from_slice(rest.get(..take).unwrap_or(&[]));
                i += take;
            }
        }
    }
}

/// `\uXXXX` (és surrogate-pár) a `\u` utáni 4 hex-jegytől. Visszaad: (karakter, felhasznált bájtok).
fn decode_unicode_escape(src: &[u8], at: usize) -> (char, usize) {
    let hex4 = |p: usize| -> Option<u32> {
        let s = std::str::from_utf8(src.get(p..p + 4)?).ok()?;
        u32::from_str_radix(s, 16).ok()
    };
    let Some(hi) = hex4(at) else {
        return ('\u{FFFD}', 0);
    };
    if (0xD800..0xDC00).contains(&hi)
        && src.get(at + 4..at + 6) == Some(b"\\u")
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
    // Karakterhatáron vágás: a csonka UTF-8 végét levágjuk, nem cseréljük U+FFFD-re.
    match std::str::from_utf8(&raw) {
        Ok(_) => String::from_utf8(raw).unwrap_or_default(),
        Err(e) if e.error_len().is_none() => {
            raw.truncate(e.valid_up_to());
            String::from_utf8_lossy(&raw).into_owned()
        }
        Err(_) => String::from_utf8_lossy(&raw).into_owned(),
    }
}

/// Kulcs utáni érték eleje: kulcs-string vége, whitespace, `:`, whitespace.
pub fn value_after_key(src: &[u8], key_start: u64) -> Option<u64> {
    let mut i = usize::try_from(key_start).ok()? + 1;
    loop {
        let rest = src.get(i..)?;
        let rel = memchr::memchr2(b'"', b'\\', rest)?;
        i += rel;
        if src.get(i) == Some(&b'"') {
            i += 1;
            break;
        }
        i += 2;
    }
    let skip_ws = |mut i: usize| {
        while src
            .get(i)
            .is_some_and(|b| matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        {
            i += 1;
        }
        i
    };
    i = skip_ws(i);
    if src.get(i) != Some(&b':') {
        return None;
    }
    Some(skip_ws(i + 1) as u64)
}

/// JSON Path kulcs-szegmens: `.name` azonosítónál, egyébként `['...']`.
pub fn key_segment(key: &str) -> String {
    let mut chars = key.chars();
    let ident = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    if ident {
        format!(".{key}")
    } else {
        let escaped = key.replace('\\', "\\\\").replace('\'', "\\'");
        format!("['{escaped}']")
    }
}

/// Skalár nyers szövege (szám/literál) legfeljebb `max` bájton.
pub fn raw_slice(src: &[u8], start: u64, len: u64, max: usize) -> String {
    let s = usize::try_from(start).unwrap_or(usize::MAX);
    let l = usize::try_from(len).unwrap_or(usize::MAX).min(max);
    let e = s.saturating_add(l).min(src.len());
    String::from_utf8_lossy(src.get(s..e).unwrap_or(&[])).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_escapes_and_surrogates() {
        // A `\uXXXX` szekvenciákat programból rakjuk össze, hogy a forrásfájl tisztán ASCII maradjon.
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
