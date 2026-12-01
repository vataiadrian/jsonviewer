//! Small helpers: number formatting, memory measurement, a minimal PNG writer (for the measure-mode
//! screenshot).

/// Thousands grouping with commas: 1204331 → "1,204,331".
pub fn group(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Byte range `[start, end)` of `s` with whole UTF-8 characters only, for a slice cut out of a
/// larger text: when `cut_start`, leading continuation bytes (`10xxxxxx`) are skipped; when
/// `cut_end`, a trailing incomplete sequence is dropped. At most 3 bytes are dropped at each end.
pub fn utf8_bounds(s: &[u8], cut_start: bool, cut_end: bool) -> (usize, usize) {
    let cont = |b: u8| b & 0xC0 == 0x80;
    let mut start = 0;
    if cut_start {
        while start < 3 && s.get(start).copied().is_some_and(cont) {
            start += 1;
        }
    }
    let mut end = s.len();
    if cut_end {
        // Find the last lead byte within the final 4 bytes and check that its sequence fits.
        for back in 1..=4.min(s.len().saturating_sub(start)) {
            let i = s.len() - back;
            let Some(&b) = s.get(i) else { break };
            if cont(b) {
                continue;
            }
            let need = match b {
                0x00..=0x7F => 1,
                0xC0..=0xDF => 2,
                0xE0..=0xEF => 3,
                _ => 4,
            };
            if back < need {
                end = i;
            }
            break;
        }
    }
    (start, end.max(start))
}

/// A count with its noun in the right number: `count(1, "row")` → "1 row", 1204 → "1,204 rows".
pub fn count(n: u64, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{} {noun}s", group(n))
    }
}

pub fn human_bytes(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    let unit = UNITS.get(u).copied().unwrap_or("B");
    if u == 0 {
        format!("{b} {unit}")
    } else {
        format!("{v:.1} {unit}")
    }
}

/// `(physical, private)` in bytes. physical = RSS / Windows working set. private = memory that
/// belongs to this process only: Windows pagefile/commit; Linux the anonymous pages
/// (`/proc/self/smaps_rollup` `Anonymous`, falling back to `/proc/self/status` `RssAnon`) —
/// not the virtual size, which counts the whole file mapping (1–2 GiB for nothing).
/// `Private_Clean` is not used: it also counts mapped file pages only we touched.
pub fn memory() -> Option<(u64, u64)> {
    let m = memory_stats::memory_stats()?;
    #[cfg(target_os = "linux")]
    let private = linux_anon_bytes().unwrap_or(m.virtual_mem as u64);
    #[cfg(not(target_os = "linux"))]
    let private = m.virtual_mem as u64;
    Some((m.physical_mem as u64, private))
}

#[cfg(target_os = "linux")]
fn linux_anon_bytes() -> Option<u64> {
    let rollup = std::fs::read_to_string("/proc/self/smaps_rollup").ok();
    let status = || std::fs::read_to_string("/proc/self/status").ok();
    rollup
        .as_deref()
        .and_then(|s| kib_field(s, "Anonymous:"))
        .or_else(|| status().as_deref().and_then(|s| kib_field(s, "RssAnon:")))
}

/// The value of a `Name:   1234 kB` line, in bytes.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn kib_field(text: &str, name: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.starts_with(name))?;
    let kib: u64 = line
        .get(name.len()..)?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    Some(kib * 1024)
}

fn crc32(data: &[u8], mut crc: u32) -> u32 {
    crc = !crc;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &x in chunk {
            a += u32::from(x);
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

/// Encodes RGBA as PNG using uncompressed ("stored") deflate blocks — no dependencies.
pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let stride = width as usize * 4;
    let mut raw = Vec::with_capacity((stride + 1) * height as usize);
    for row in rgba.chunks(stride.max(1)).take(height as usize) {
        raw.push(0);
        raw.extend_from_slice(row);
    }
    let mut z = vec![0x78, 0x01];
    let mut blocks = raw.chunks(65_535).peekable();
    if blocks.peek().is_none() {
        z.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
    }
    while let Some(b) = blocks.next() {
        let last = blocks.peek().is_none();
        let len = u16::try_from(b.len()).unwrap_or(u16::MAX);
        z.push(u8::from(last));
        z.extend_from_slice(&len.to_le_bytes());
        z.extend_from_slice(&(!len).to_le_bytes());
        z.extend_from_slice(b);
    }
    z.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut chunk = |ty: &[u8; 4], data: &[u8]| {
        png.extend_from_slice(&u32::try_from(data.len()).unwrap_or(u32::MAX).to_be_bytes());
        png.extend_from_slice(ty);
        png.extend_from_slice(data);
        let crc = crc32(data, crc32(ty, 0));
        png.extend_from_slice(&crc.to_be_bytes());
    };
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    chunk(b"IHDR", &ihdr);
    chunk(b"IDAT", &z);
    chunk(b"IEND", &[]);
    png
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(group(0), "0");
        assert_eq!(group(1_204_331), "1,204,331");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(count(1, "row"), "1 row");
        // 日 = E6 97 A5, é = C3 A9, 😀 = F0 9F 98 80
        let s = "日本é😀".as_bytes();
        assert_eq!(utf8_bounds(s, true, true), (0, s.len()));
        for a in 0..s.len() {
            for b in a..=s.len() {
                let sub = &s[a..b];
                let (x, y) = utf8_bounds(sub, a > 0, b < s.len());
                let text = std::str::from_utf8(&sub[x..y]).expect("whole characters only");
                assert!(sub.len() - (y - x) <= 6, "at most 3 bytes dropped per side");
                assert!("日本é😀".contains(text));
            }
        }
        // A cut in the middle of 本 at both ends leaves only whole characters.
        assert_eq!(utf8_bounds(&s[1..7], true, true), (2, 5));
        let rollup = "Rss:      94208 kB\nAnonymous:          23552 kB\nLazyFree: 0 kB\n";
        assert_eq!(kib_field(rollup, "Anonymous:"), Some(23552 * 1024));
        assert_eq!(kib_field(rollup, "RssAnon:"), None);
        assert_eq!(count(0, "hit"), "0 hits");
        assert_eq!(
            count(1_204, "uncommitted modification"),
            "1,204 uncommitted modifications"
        );
    }

    #[test]
    fn crc_and_adler_known_values() {
        assert_eq!(crc32(b"123456789", 0), 0xCBF4_3926);
        assert_eq!(adler32(b"Wikipedia"), 0x11E6_0398);
        let png = encode_png(1, 1, &[255, 0, 0, 255]);
        assert_eq!(&png[1..4], b"PNG");
    }
}
