//! Fájlforrás a megjelenítéshez (mmap) és formátum-felismerés.

use crate::config::Format;
use crate::error::CoreError;
use crate::window::{NoBig, Stop, parse_value};
use memmap2::Mmap;
use std::path::Path;

/// Memóriába mappelt, csak olvasható fájl. Üres fájlnál nincs map (több platformon hibát adna).
pub struct Source {
    map: Option<Mmap>,
}

impl Source {
    pub fn open(path: &Path) -> Result<Self, CoreError> {
        let file = std::fs::File::open(path)?;
        if file.metadata()?.len() == 0 {
            return Ok(Self { map: None });
        }
        // SAFETY: a map csak olvasható. Ismert korlát: ha egy MÁSIK folyamat csonkítja a fájlt,
        // Unixon a levágott lapok olvasása SIGBUS-t okoz (Windows a csonkítást tiltja, amíg
        // mappelve van). Ez a crate egyetlen ilyen `unsafe`-je; lásd ARCHITECTURE.md 8. fejezet.
        let map = unsafe { Mmap::map(&file)? };
        Ok(Self { map: Some(map) })
    }

    pub fn bytes(&self) -> &[u8] {
        self.map.as_deref().unwrap_or(&[])
    }

    pub fn len(&self) -> u64 {
        self.bytes().len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.bytes().is_empty()
    }
}

/// NDJSON-felismerés: kiterjesztés, különben az első érték után sorvég + újabb érték.
pub fn detect_format(prefix: &[u8], extension: Option<&str>) -> Format {
    if let Some(ext) = extension {
        let ext = ext.to_ascii_lowercase();
        if matches!(ext.as_str(), "ndjson" | "jsonl" | "ldjson") {
            return Format::Ndjson;
        }
    }
    let start = prefix
        .iter()
        .position(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .unwrap_or(prefix.len());
    let budget = u32::try_from(prefix.len()).unwrap_or(u32::MAX);
    let tape = parse_value(prefix, start as u64, budget, &NoBig);
    if tape.stop != Stop::Complete || tape.error.is_some() {
        return Format::Json;
    }
    let rest = prefix
        .get(usize::try_from(tape.end).unwrap_or(prefix.len())..)
        .unwrap_or(&[]);
    let mut saw_newline = false;
    for &b in rest {
        match b {
            b'\n' => saw_newline = true,
            b' ' | b'\t' | b'\r' => {}
            _ => {
                return if saw_newline {
                    Format::Ndjson
                } else {
                    Format::Json
                };
            }
        }
    }
    Format::Json
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_formats() {
        assert_eq!(
            detect_format(b"{\"a\":1}\n{\"a\":2}\n", None),
            Format::Ndjson
        );
        assert_eq!(detect_format(b"{\n  \"a\": 1\n}\n", None), Format::Json);
        assert_eq!(detect_format(b"[1,2]", None), Format::Json);
        assert_eq!(detect_format(b"{\"a\":", Some("JSONL")), Format::Ndjson);
        assert_eq!(detect_format(b"{\"a\":\"cut", None), Format::Json);
    }

    #[test]
    fn maps_file_and_empty_file() {
        let dir = std::env::temp_dir().join(format!("jv-core-src-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("a.json");
        std::fs::write(&p, b"[1]").unwrap();
        assert_eq!(Source::open(&p).unwrap().bytes(), b"[1]");
        let e = dir.join("e.json");
        std::fs::write(&e, b"").unwrap();
        assert!(Source::open(&e).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
