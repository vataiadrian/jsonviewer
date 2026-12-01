//! Structure- and content-based edge-case inputs ("torture").
//! Shared by `tests/torture.rs` and `examples/gen_torture.rs`.
#![allow(dead_code)]

pub struct Case {
    /// Short identifier (file name stem).
    pub name: &'static str,
    pub ext: &'static str,
    pub bytes: Vec<u8>,
    /// Text to search for (the UI's measurement mode jumps to it), if any.
    pub needle: Option<String>,
    /// What the case exercises.
    pub about: &'static str,
}

/// Deterministic xorshift64* — no `rand` dependency.
pub struct Rng(u64);
impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.max(1))
    }
    pub fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

const MIB: usize = 1024 * 1024;

/// Case 1: 1+ MiB of contiguous whitespace between elements, between key and value, and
/// between NDJSON lines.
pub fn whitespace(ws: usize) -> Vec<u8> {
    let pad = |n: usize| -> String {
        let mut s = String::with_capacity(n);
        let pattern = [' ', '\n', '\t', ' ', '\r', '\n'];
        for i in 0..n {
            s.push(pattern[i % pattern.len()]);
        }
        s
    };
    let mut s = String::new();
    s.push_str("{\"elotte\":1,");
    s.push_str(&pad(ws));
    s.push_str("\"utana\":2,\"tomb\":[\"elso\",");
    s.push_str(&pad(ws));
    s.push_str("\"masodik\",3],\"kulcs_ws_ertek\":");
    s.push_str(&pad(ws));
    s.push_str("\"KESOI_ERTEK\",\"vege\":true}");
    s.into_bytes()
}

pub fn whitespace_ndjson(ws: usize) -> Vec<u8> {
    let mut s = String::from("{\"sor\":1}\n");
    for i in 0..ws {
        s.push(if i % 3 == 0 { '\n' } else { ' ' });
    }
    s.push_str("\n{\"sor\":2,\"cel\":\"NDJSON_WS_CEL\"}\n");
    s.into_bytes()
}

/// Case 2: Very long key and very long string, with the search word in the middle.
pub fn long_key_and_string(key_len: usize, str_len: usize) -> Vec<u8> {
    let mut s = String::with_capacity(key_len + str_len + 256);
    s.push_str("{\"rovid\":0,\"");
    for i in 0..key_len {
        s.push((b'a' + (i % 26) as u8) as char);
    }
    s.push_str("\":\"hosszu kulcs erteke\",\"nagy\":\"");
    let half = str_len / 2;
    for i in 0..half {
        s.push((b'A' + (i % 26) as u8) as char);
    }
    s.push_str("TORTURE_TU_A_KOZEPEN");
    for i in 0..half {
        s.push((b'a' + (i % 26) as u8) as char);
    }
    s.push_str("\",\"utana\":[1,2,3]}");
    s.into_bytes()
}

/// Case 3: `depth`-level deep nesting with siblings on every level; the target at the bottom.
pub fn deep(depth: usize) -> Vec<u8> {
    let mut s = String::new();
    for d in 0..depth {
        if d % 2 == 0 {
            s.push_str(&format!("[\"szint {d}\","));
        } else {
            s.push_str(&format!("{{\"k{d}\":"));
        }
    }
    s.push_str("\"MELY_CEL_LEGALUL\"");
    for d in (0..depth).rev() {
        if d % 2 == 0 {
            s.push_str(&format!(",{d}]"));
        } else {
            s.push_str(&format!(",\"z{d}\":{d}}}"));
        }
    }
    s.into_bytes()
}

/// 4a. Random bytes.
pub fn random_bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut r = Rng::new(seed);
    let mut v = Vec::with_capacity(len + 8);
    while v.len() < len {
        v.extend_from_slice(&r.next().to_le_bytes());
    }
    v.truncate(len);
    v
}

const SAMPLE: &str = "{\"név\": \"érték\", \"n\": [1, 2, 3], \"ok\": true}";

/// 4b. UTF-16LE (with BOM).
pub fn utf16le() -> Vec<u8> {
    let mut v = vec![0xFF, 0xFE];
    for u in SAMPLE.encode_utf16() {
        v.extend_from_slice(&u.to_le_bytes());
    }
    v
}

/// 4c. UTF-8 with BOM (Windows tools often save it this way).
pub fn utf8_bom() -> Vec<u8> {
    let mut v = vec![0xEF, 0xBB, 0xBF];
    v.extend_from_slice(SAMPLE.as_bytes());
    v
}

/// Case 5: Special keys: escapes, Zalgo, RTL, `é`, emoji, control characters, empty key...
pub fn special_keys() -> Vec<u8> {
    let mut r = Rng::new(7);
    let mut zalgo = String::new();
    for c in "ZALGO szöveg".chars() {
        zalgo.push(c);
        for _ in 0..24 {
            let cp = 0x300 + (r.next() % 0x70) as u32;
            zalgo.push(char::from_u32(cp).unwrap_or('\u{301}'));
        }
    }
    let bs = '\\';
    let entries: Vec<(String, String)> = vec![
        (format!("a{bs}\"b{bs}nc[0]"), "1".into()),
        (format!("zalgo {zalgo}"), format!("\"{zalgo}\"")),
        ("עברית".into(), "\"שלום עולם\"".into()),
        ("العربية".into(), "\"مرحبا بالعالم\"".into()),
        ("vegyes RTL".into(), "\"abc עברית 123 العربية xyz\"".into()),
        (
            format!("caf{bs}u00e9"),
            format!("\"na{bs}u00efve {bs}u00e9l{bs}u00e9ment\""),
        ),
        ("emoji 🦀".into(), "\"👨‍👩‍👧‍👦 család\"".into()),
        (
            format!("ctrl{bs}u0000{bs}u0007kulcs"),
            format!("\"tab{bs}there\""),
        ),
        (String::new(), "\"üres kulcs\"".into()),
        ("$".into(), "\"dollár\"".into()),
        ("it's".into(), "\"aposztróf\"".into()),
        (
            format!("{bs}ud83e{bs}udd80"),
            "\"surrogate pár kulcsban\"".into(),
        ),
        (
            format!("magányos {bs}ud800"),
            "\"érvénytelen surrogate\"".into(),
        ),
        ("szóköz  és\ttab".into(), "null".into()),
    ];
    let mut s = String::from("{\n");
    for (i, (k, v)) in entries.iter().enumerate() {
        let comma = if i + 1 < entries.len() { "," } else { "" };
        s.push_str(&format!("  \"{k}\": {v}{comma}\n"));
    }
    s.push_str("}\n");
    s.into_bytes()
}

/// Case 6: Truncated file: cut in the middle of a string.
pub fn truncated() -> Vec<u8> {
    let mut s = String::from("{\"items\":[");
    for i in 0..20_000 {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!(
            "{{\"id\":{i},\"nev\":\"elem {i}\",\"tags\":[\"x\",\"y\"]}}"
        ));
    }
    let cut = s.len() - 25;
    s.truncate(cut);
    s.into_bytes()
}

/// All cases. `big = false`: smaller sizes (for fast debug tests).
pub fn cases(big: bool) -> Vec<Case> {
    let (ws, key, string) = if big {
        (MIB + MIB / 2, 400 * 1024, 50 * MIB)
    } else {
        (MIB + 4096, 400 * 1024, 2 * MIB)
    };
    vec![
        Case {
            name: "ws_1_5mib",
            ext: "json",
            bytes: whitespace(ws),
            needle: Some("KESOI_ERTEK".into()),
            about: "1.5 MiB of whitespace between elements and between key and value (640 KiB window budget)",
        },
        Case {
            name: "ws_64mib",
            ext: "json",
            bytes: whitespace(if big { 64 * MIB } else { 4 * MIB }),
            needle: Some("KESOI_ERTEK".into()),
            about: "64 MiB of whitespace — the cost of skipping it line by line",
        },
        Case {
            name: "ws_lines",
            ext: "jsonl",
            bytes: whitespace_ndjson(2 * MIB),
            needle: Some("NDJSON_WS_CEL".into()),
            about: "NDJSON: 2 MiB of empty / whitespace lines between two records",
        },
        Case {
            name: "longkey_bigstr",
            ext: "json",
            bytes: long_key_and_string(key, string),
            needle: Some("TORTURE_TU_A_KOZEPEN".into()),
            about: "400 KiB key and 50 MiB string, with the search word in the middle",
        },
        Case {
            name: "longkey_1mib",
            ext: "json",
            bytes: long_key_and_string(MIB, 1000),
            needle: Some("utana".into()),
            about: "1 MiB key (larger than the 640 KiB window)",
        },
        Case {
            name: "deep500",
            ext: "json",
            bytes: deep(500),
            needle: Some("MELY_CEL_LEGALUL".into()),
            about: "500-level deep nesting, target at the very bottom",
        },
        Case {
            name: "random",
            ext: "bin",
            bytes: random_bytes(if big { 8 * MIB } else { MIB }, 42),
            needle: None,
            about: "random binary bytes",
        },
        Case {
            name: "utf16le",
            ext: "json",
            bytes: utf16le(),
            needle: Some("ok".into()),
            about: "UTF-16LE encoded JSON (with BOM)",
        },
        Case {
            name: "utf8bom",
            ext: "json",
            bytes: utf8_bom(),
            needle: Some("érték".into()),
            about: "JSON starting with a UTF-8 BOM",
        },
        Case {
            name: "special_keys",
            ext: "json",
            bytes: special_keys(),
            needle: Some("élément".into()),
            about: "escaped / Zalgo / RTL / emoji / control / empty keys; searching for `é` finds `\\u00e9`",
        },
        Case {
            name: "truncated",
            ext: "json",
            bytes: truncated(),
            needle: Some("elem 19990".into()),
            about: "truncated file (cut in the middle of a string)",
        },
    ]
}
