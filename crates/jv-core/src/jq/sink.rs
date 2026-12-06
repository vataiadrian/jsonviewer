//! Writes the outputs of a run into its [`Sink`] file in the sink's format: JSON Lines, one
//! JSON array, exactly one value (a node's replacement) or the edits of a mutation (encoded
//! records, [`super::edits`]). Used by the node run and by the stream emitter, which both hand
//! over outputs in order.

use super::layout::Layout;
use super::proto::{Sink, SinkFormat};
use crate::edit::ops::MAX_DRAFT;
use std::fs::File;
use std::io::{BufWriter, Write};

pub(super) struct SinkWriter {
    w: BufWriter<File>,
    format: SinkFormat,
    /// Line break + base indentation + one unit before an array element (pretty arrays).
    element_break: Vec<u8>,
    n: u64,
}

fn io_err(e: std::io::Error) -> String {
    format!("cannot write the output file: {e}")
}

impl SinkWriter {
    pub fn create(s: &Sink) -> Result<Self, String> {
        let f = File::create(&s.path)
            .map_err(|e| format!("cannot create {}: {e}", s.path.display()))?;
        let mut w = BufWriter::with_capacity(1 << 20, f);
        let mut element_break = Vec::new();
        if let SinkFormat::Edits(_) = &s.format {
            super::edits::write_header(&mut w).map_err(io_err)?;
        }
        if let SinkFormat::Transformed(t) = &s.format {
            w.write_all(&t.head).map_err(io_err)?;
        }
        if let SinkFormat::Array(l) = &s.format {
            w.write_all(b"[").map_err(io_err)?;
            if let Some(u) = &l.unit {
                element_break = if l.crlf {
                    b"\r\n".to_vec()
                } else {
                    b"\n".to_vec()
                };
                element_break.extend_from_slice(u);
            }
        }
        Ok(Self {
            w,
            format: s.format.clone(),
            element_break,
            n: 0,
        })
    }

    /// The layout outputs are written with before [`Self::put`].
    pub fn item_layout(format: &SinkFormat) -> Layout {
        match format {
            SinkFormat::Lines | SinkFormat::Edits(_) | SinkFormat::Transformed(_) => {
                Layout::compact()
            }
            SinkFormat::Array(l) => l.element(),
            SinkFormat::Value(l) => l.clone(),
        }
    }

    /// Text bytes an output may take: a replacement over [`MAX_DRAFT`] fails, so writing it
    /// stops one byte beyond.
    pub fn text_limit(format: &SinkFormat) -> usize {
        match format {
            SinkFormat::Value(_) => MAX_DRAFT + 1,
            _ => usize::MAX,
        }
    }

    /// Writes the next output (`complete`: not cut at [`Self::text_limit`]); `Edits`: one
    /// encoded record, as is; `Transformed`: one record of the new document.
    pub fn put(&mut self, text: &[u8], complete: bool) -> Result<(), String> {
        match &self.format {
            SinkFormat::Edits(_) => self.w.write_all(text).map_err(io_err)?,
            SinkFormat::Transformed(t) => {
                if self.n > 0 {
                    self.w.write_all(&t.sep).map_err(io_err)?;
                }
                self.w.write_all(&t.lead).map_err(io_err)?;
                self.w.write_all(text).map_err(io_err)?;
                self.w.write_all(&t.term).map_err(io_err)?;
            }
            SinkFormat::Lines => {
                self.w.write_all(text).map_err(io_err)?;
                self.w.write_all(b"\n").map_err(io_err)?;
            }
            SinkFormat::Array(_) => {
                if self.n > 0 {
                    self.w.write_all(b",").map_err(io_err)?;
                }
                self.w.write_all(&self.element_break).map_err(io_err)?;
                self.w.write_all(text).map_err(io_err)?;
            }
            SinkFormat::Value(_) => {
                if self.n > 0 {
                    return Err(
                        "the filter produced more than one output — replacing a node needs \
                         exactly one (wrap several in [ … ] or pick one with first(…))"
                            .into(),
                    );
                }
                if !complete || text.len() > MAX_DRAFT {
                    return Err(format!(
                        "the result is larger than {} MiB — a replacement can be at most that",
                        MAX_DRAFT >> 20
                    ));
                }
                self.w.write_all(text).map_err(io_err)?;
            }
        }
        self.n += 1;
        Ok(())
    }

    /// Closes the array, checks the replacement's output count, flushes and syncs.
    pub fn finish(mut self) -> Result<(), String> {
        match &self.format {
            SinkFormat::Lines | SinkFormat::Edits(_) => {}
            SinkFormat::Transformed(t) => {
                if self.n > 0 {
                    self.w.write_all(&t.close).map_err(io_err)?;
                }
                self.w.write_all(&t.tail).map_err(io_err)?;
            }
            SinkFormat::Array(l) => {
                if self.n > 0 && l.is_pretty() {
                    let nl: &[u8] = if l.crlf { b"\r\n" } else { b"\n" };
                    self.w.write_all(nl).map_err(io_err)?;
                }
                self.w.write_all(b"]").map_err(io_err)?;
                let nl: &[u8] = if l.crlf { b"\r\n" } else { b"\n" };
                self.w.write_all(nl).map_err(io_err)?;
            }
            SinkFormat::Value(_) => {
                if self.n == 0 {
                    return Err(
                        "the filter produced no output — replacing a node needs exactly one \
                         (e.g. a select(…) that matched nothing, or empty)"
                            .into(),
                    );
                }
            }
        }
        let f = self.w.into_inner().map_err(|e| io_err(e.into_error()))?;
        f.sync_all().map_err(io_err)
    }
}
