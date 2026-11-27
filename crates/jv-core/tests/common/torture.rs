//! Szerkezet- és tartalom-alapú szélsőséges tesztesetek („torture”).
//! Közös: a `tests/torture.rs` és az `examples/gen_torture.rs` is ezt használja.
#![allow(dead_code)]

pub struct Case {
    /// Rövid azonosító (fájlnév alapja).
    pub name: &'static str,
    pub ext: &'static str,
    pub bytes: Vec<u8>,
    /// Keresendő szöveg (UI-ban erre ugrik a mérőmód), ha van.
    pub needle: Option<String>,
    /// Mit vizsgál.
    pub about: &'static str,
}

/// Determinisztikus xorshift64* — nincs `rand` függőség.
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

/// 1. 1+ MiB összefüggő whitespace elemek, kulcs és érték, valamint NDJSON-sorok között.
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

/// 2. Nagyon hosszú kulcs és nagyon hosszú string, a közepén a keresett szóval.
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

/// 3. `depth` szint mély beágyazás, minden szinten testvérekkel; a legmélyén a cél.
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

/// 4a. Véletlen bájtok.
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

/// 4b. UTF-16LE (BOM-mal).
pub fn utf16le() -> Vec<u8> {
    let mut v = vec![0xFF, 0xFE];
    for u in SAMPLE.encode_utf16() {
        v.extend_from_slice(&u.to_le_bytes());
    }
    v
}

/// 4c. UTF-8 BOM-mal (Windows-os eszközök gyakran így mentenek).
pub fn utf8_bom() -> Vec<u8> {
    let mut v = vec![0xEF, 0xBB, 0xBF];
    v.extend_from_slice(SAMPLE.as_bytes());
    v
}

/// 5. Speciális kulcsok: escape-ek, Zalgo, RTL, `é`, emoji, vezérlőkarakter, üres kulcs...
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

/// 6. Csonkolt fájl: egy string közepén vágva.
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

/// Az összes eset. `big = false`: kisebb méretek (gyors debug tesztekhez).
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
            about: "1,5 MiB whitespace elemek, illetve kulcs és érték között (640 KiB ablak-budget)",
        },
        Case {
            name: "ws_64mib",
            ext: "json",
            bytes: whitespace(if big { 64 * MIB } else { 4 * MIB }),
            needle: Some("KESOI_ERTEK".into()),
            about: "64 MiB whitespace — a soronkénti átugrás költsége",
        },
        Case {
            name: "ws_lines",
            ext: "jsonl",
            bytes: whitespace_ndjson(2 * MIB),
            needle: Some("NDJSON_WS_CEL".into()),
            about: "NDJSON: 2 MiB üres / whitespace sor két rekord között",
        },
        Case {
            name: "longkey_bigstr",
            ext: "json",
            bytes: long_key_and_string(key, string),
            needle: Some("TORTURE_TU_A_KOZEPEN".into()),
            about: "400 KiB-os kulcs és 50 MiB-os string, a közepén a keresett szó",
        },
        Case {
            name: "longkey_1mib",
            ext: "json",
            bytes: long_key_and_string(MIB, 1000),
            needle: Some("utana".into()),
            about: "1 MiB-os kulcs (nagyobb a 640 KiB-os ablaknál)",
        },
        Case {
            name: "deep500",
            ext: "json",
            bytes: deep(500),
            needle: Some("MELY_CEL_LEGALUL".into()),
            about: "500 szint mély beágyazás, a cél a legalján",
        },
        Case {
            name: "random",
            ext: "bin",
            bytes: random_bytes(if big { 8 * MIB } else { MIB }, 42),
            needle: None,
            about: "véletlen bináris bájtok",
        },
        Case {
            name: "utf16le",
            ext: "json",
            bytes: utf16le(),
            needle: Some("ok".into()),
            about: "UTF-16LE kódolású JSON (BOM-mal)",
        },
        Case {
            name: "utf8bom",
            ext: "json",
            bytes: utf8_bom(),
            needle: Some("érték".into()),
            about: "UTF-8 BOM-mal kezdődő JSON",
        },
        Case {
            name: "special_keys",
            ext: "json",
            bytes: special_keys(),
            needle: Some("élément".into()),
            about: "escape-elt / Zalgo / RTL / emoji / vezérlő / üres kulcsok; `é` keresése `\\u00e9`-re",
        },
        Case {
            name: "truncated",
            ext: "json",
            bytes: truncated(),
            needle: Some("elem 19990".into()),
            about: "csonkolt fájl (string közepén vágva)",
        },
    ]
}
