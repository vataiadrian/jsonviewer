//! Byte-by-byte reference tokenizer: slow but obviously correct. Test oracle for the
//! block/SIMD path, and the basis of [`crate::index::index_reference`].

use super::{ScanState, is_scalar_byte};

/// Absolute token positions + NDJSON string resets + final state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RefTokens {
    pub positions: Vec<u64>,
    pub string_resets: Vec<u64>,
    pub exit: ScanState,
}

pub fn tokenize_reference(input: &[u8], entry: ScanState, ndjson: bool) -> RefTokens {
    let mut out = RefTokens::default();
    let mut in_string = entry.in_string;
    let mut escaped = entry.escaped;
    let mut prev_scalar = entry.prev_scalar;
    for (i, &b) in input.iter().enumerate() {
        let pos = i as u64;
        let is_escaped = escaped;
        // Escape semantics independent of string state (as in the bitmask version).
        escaped = b == b'\\' && !is_escaped;
        if b == b'"' && !is_escaped {
            if !in_string {
                out.positions.push(pos);
            }
            in_string = !in_string;
            prev_scalar = false;
            continue;
        }
        if in_string {
            if ndjson && b == b'\n' {
                in_string = false;
                out.positions.push(pos);
                out.string_resets.push(pos);
            }
            prev_scalar = false;
            continue;
        }
        match b {
            b'{' | b'}' | b'[' | b']' | b',' | b':' => {
                out.positions.push(pos);
                prev_scalar = false;
            }
            b'\n' => {
                if ndjson {
                    out.positions.push(pos);
                }
                prev_scalar = false;
            }
            _ if !is_scalar_byte(b) => prev_scalar = false,
            _ => {
                if !prev_scalar {
                    out.positions.push(pos);
                }
                prev_scalar = true;
            }
        }
    }
    out.exit = ScanState {
        in_string,
        escaped,
        prev_scalar,
    };
    out
}
