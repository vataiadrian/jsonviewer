//! Parent ↔ `--jq-worker` protocol: frames `[u32 len][u8 kind][payload]`, little-endian,
//! `len` = 1 + payload length, at most [`MAX_FRAME`].
//!
//! Parent → worker: `Job`, then the snapshot in [`CHUNK`]-sized `Pieces` / `Add` frames (an add
//! buffer can be far larger than a frame: drafts go up to 16 MiB), the head and tail of a
//! transformed export ([`TransformSpec`]) in `Head` / `Tail` frames, then `End`. After that stdin
//! stays open; EOF means the parent is gone and the worker exits.
//!
//! Worker → parent: `Compiled` or `CompileError`, `Progress` (every 100 ms), `Output`,
//! `RecordError`, `Done`.

use super::layout::Layout;
use super::mutation::Literal;
use crate::edit::{Buf, Piece};
use std::io::{self, Read, Write};
use std::path::PathBuf;

pub const VERSION: u32 = 6;
/// Upper bound of one frame (kind byte + payload).
pub const MAX_FRAME: usize = 1 << 20;
/// Snapshot chunk size (pieces or add-buffer bytes per frame).
pub const CHUNK: usize = 512 << 10;

const K_JOB: u8 = 1;
const K_PIECES: u8 = 2;
const K_ADD: u8 = 3;
const K_END: u8 = 4;
const K_HEAD: u8 = 5;
const K_TAIL: u8 = 6;
const K_COMPILED: u8 = 10;
const K_COMPILE_ERROR: u8 = 11;
const K_PROGRESS: u8 = 12;
const K_OUTPUT: u8 = 13;
const K_RECORD_ERROR: u8 = 14;
const K_DONE: u8 = 15;

/// What the worker splits the range into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// The whole range is one JSON value (the selected node).
    Single,
    /// Every non-blank line is a record (NDJSON).
    Lines,
    /// The range is one array; every element is a record.
    Elements,
    /// The whole JSON document, lazily ([`super::lazy`]): the job's `index` is the snapshot
    /// of its logical index, the sink takes the edits.
    Document,
}

impl Mode {
    pub fn is_stream(self) -> bool {
        matches!(self, Self::Lines | Self::Elements)
    }

    fn code(self) -> u8 {
        match self {
            Self::Single => 0,
            Self::Lines => 1,
            Self::Elements => 2,
            Self::Document => 3,
        }
    }
}

/// What the worker writes into a [`Sink`] file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SinkFormat {
    /// Every output compact, one per line (JSON Lines).
    Lines,
    /// One JSON array of every output in order; elements are laid out one level deeper than
    /// the layout (its `base` is ignored: the array is a file of its own).
    Array(Layout),
    /// Exactly one output of at most [`crate::edit::ops::MAX_DRAFT`] bytes, laid out as given
    /// (the replacement text of a node); 0 or 2+ outputs fail the run.
    Value(Layout),
    /// An element-wise mutation (ARCHITECTURE.md §16.7): the edits of every changed record
    /// ([`super::edits`] format). The first failing record, or more than
    /// [`crate::edit::ops::MAX_BATCH`] edits, fails the run.
    Edits(EditsSpec),
    /// A transformed export of an element-wise mutation (ARCHITECTURE.md §16.10): the whole
    /// document with every record replaced by its results, written in full instead of as
    /// edits. No limit on edits; the first failing record fails the run.
    Transformed(Box<TransformSpec>),
}

/// The bytes around the records of a transformed export: `head`, then per record `lead` +
/// text + `term` (`sep` between two records), then `close` if any record was written, then
/// `tail`. JSON: `head` ends with the array's `[`, `tail` starts with its `]`; NDJSON: every
/// record is a line (`term` is the line break).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransformSpec {
    pub edits: EditsSpec,
    pub head: Vec<u8>,
    pub lead: Vec<u8>,
    pub sep: Vec<u8>,
    pub term: Vec<u8>,
    pub close: Vec<u8>,
    pub tail: Vec<u8>,
}

/// Bytes of a transformed export's head and tail together.
pub const MAX_SPLICE: usize = 64 << 20;

/// How the records of a mutation are run and laid out ([`super::elementwise::Shape`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditsSpec {
    /// `Elements`: the object keys of the array (the filter runs on `{keys: [record]}`).
    pub keys: Vec<String>,
    /// Indentation of the line a record starts on.
    pub prefix: Vec<u8>,
    /// The document's first bytes.
    pub doc_head: Vec<u8>,
}

/// A file every output also goes into: created, flushed and synced by the worker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sink {
    pub path: PathBuf,
    pub format: SinkFormat,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Hard memory limit of the worker process (Job Object / `RLIMIT_DATA`).
    pub memory: u64,
    /// Largest input value converted to `Val` (≈ 16× in memory): the whole range in `Single`
    /// mode, one record in the stream modes (a larger record is a record error).
    pub input: u64,
    /// Outputs sent with their text; the rest are only counted.
    pub max_outputs: u64,
    /// Text bytes sent per output (the rest is cut; the output is marked truncated).
    pub preview: u32,
    /// Nesting limit of the input converter.
    pub depth: u32,
    /// jq threads of the stream modes (`Single` uses one).
    pub threads: u32,
}

/// One query job. `pieces` / `add` are the snapshot of the logical range: pieces whose logical
/// position starts at 0 = `offset`, add-buffer pieces rebased into `add`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub base: PathBuf,
    /// Logical offset of the range in the document (reported back with outputs).
    pub offset: u64,
    pub mode: Mode,
    pub filter: String,
    pub pretty: bool,
    pub limits: Limits,
    /// Stream modes: skip records that cannot contain this string / number
    /// ([`super::prefilter`]).
    pub prefilter: Option<Literal>,
    /// Every output, complete, also goes into this file ([`super::client::spawn`] renames or
    /// removes it).
    pub sink: Option<Sink>,
    /// `Document`: the scratch file with the logical index ([`super::lazy::snapshot`]); the
    /// worker removes it after reading, [`super::client::spawn`] when the run ends.
    pub index: Option<PathBuf>,
    /// The spill file `Buf::Spill` pieces read from.
    pub spill: Option<PathBuf>,
    pub pieces: Vec<Piece>,
    pub add: Vec<u8>,
}

impl Job {
    pub fn len(&self) -> u64 {
        self.pieces.iter().map(|p| p.len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub bytes: u64,
    pub records: u64,
    pub outputs: u64,
    pub errors: u64,
    /// Records the prefilter skipped (counted in `records` too).
    pub skipped: u64,
    /// Worker resident memory (working set / RSS).
    pub rss: u64,
    /// The prefilter let more than half of the first 64 MiB through and was switched off.
    pub prefilter_off: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Output {
    /// Logical offset of the input record.
    pub offset: u64,
    /// Running number of the output (0-based).
    pub ordinal: u64,
    pub truncated: bool,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Msg {
    Compiled {
        micros: u64,
    },
    CompileError(String),
    Progress(Progress),
    Output(Output),
    RecordError {
        offset: u64,
        msg: String,
    },
    Done {
        halt: Option<i32>,
        error: Option<String>,
    },
}

// ---------------- encoding ----------------

#[derive(Default)]
struct Enc(Vec<u8>);

impl Enc {
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.u64(v.len() as u64);
        self.0.extend_from_slice(v);
        self
    }
    fn edits_spec(&mut self, x: &EditsSpec) -> &mut Self {
        self.u32(x.keys.len() as u32);
        for k in &x.keys {
            self.bytes(k.as_bytes());
        }
        self.bytes(&x.prefix).bytes(&x.doc_head)
    }

    fn layout(&mut self, l: &Layout) -> &mut Self {
        match &l.unit {
            Some(u) => self.u8(1).bytes(u),
            None => self.u8(0),
        };
        self.bytes(&l.base).u8(u8::from(l.crlf))
    }
}

struct Dec<'a>(&'a [u8]);

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("jq protocol: {what}"))
}

impl<'a> Dec<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.0.len() < n {
            return Err(bad("short frame"));
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Ok(a)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?.first().copied().unwrap_or(0))
    }
    fn u32(&mut self) -> io::Result<u32> {
        let mut a = [0u8; 4];
        a.copy_from_slice(self.take(4)?);
        Ok(u32::from_le_bytes(a))
    }
    fn u64(&mut self) -> io::Result<u64> {
        let mut a = [0u8; 8];
        a.copy_from_slice(self.take(8)?);
        Ok(u64::from_le_bytes(a))
    }
    fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let n = usize::try_from(self.u64()?).map_err(|_| bad("length"))?;
        self.take(n)
    }
    fn string(&mut self) -> io::Result<String> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|_| bad("utf-8"))
    }
    fn edits_spec(&mut self) -> io::Result<EditsSpec> {
        let n = self.u32()?;
        if n > 4096 {
            return Err(bad("keys"));
        }
        let keys = (0..n)
            .map(|_| self.string())
            .collect::<io::Result<Vec<_>>>()?;
        Ok(EditsSpec {
            keys,
            prefix: self.bytes()?.to_vec(),
            doc_head: self.bytes()?.to_vec(),
        })
    }

    fn layout(&mut self) -> io::Result<Layout> {
        let unit = match self.u8()? {
            0 => None,
            _ => Some(self.bytes()?.to_vec()),
        };
        Ok(Layout {
            unit,
            base: self.bytes()?.to_vec(),
            crlf: self.u8()? != 0,
        })
    }
}

fn path_bytes(p: &std::path::Path) -> Vec<u8> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        p.as_os_str()
            .encode_wide()
            .flat_map(u16::to_le_bytes)
            .collect()
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        p.as_os_str().as_bytes().to_vec()
    }
}

fn path_from(b: &[u8]) -> PathBuf {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        let w: Vec<u16> = b
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        std::ffi::OsString::from_wide(&w).into()
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::OsStr::from_bytes(b).into()
    }
}

fn frame(w: &mut impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len() + 1).map_err(|_| bad("frame too large"))?;
    if len as usize > MAX_FRAME {
        return Err(bad("frame too large"));
    }
    w.write_all(&len.to_le_bytes())?;
    w.write_all(&[kind])?;
    w.write_all(payload)
}

/// Reads one frame: `Ok(None)` at a clean EOF before the length.
pub fn read_frame(r: &mut impl Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > MAX_FRAME {
        return Err(bad("frame length out of range"));
    }
    let mut kind = [0u8; 1];
    r.read_exact(&mut kind)?;
    let mut buf = vec![0u8; len - 1];
    r.read_exact(&mut buf)?;
    Ok(Some((kind[0], buf)))
}

/// Writes the job: header, snapshot in chunks, `End`.
pub fn write_job(w: &mut impl Write, job: &Job) -> io::Result<()> {
    let mut e = Enc::default();
    e.u32(VERSION)
        .bytes(&path_bytes(&job.base))
        .u64(job.offset)
        .u8(job.mode.code())
        .bytes(job.filter.as_bytes())
        .u8(u8::from(job.pretty))
        .u64(job.limits.memory)
        .u64(job.limits.input)
        .u64(job.limits.max_outputs)
        .u32(job.limits.preview)
        .u32(job.limits.depth)
        .u32(job.limits.threads);
    match &job.prefilter {
        Some(Literal::Str(p)) => e.u8(1).bytes(p),
        Some(Literal::Int(n)) => e.u8(2).u64(*n as u64),
        None => e.u8(0),
    };
    match &job.sink {
        Some(s) => {
            e.u8(1).bytes(&path_bytes(&s.path));
            match &s.format {
                SinkFormat::Lines => e.u8(0),
                SinkFormat::Array(l) => e.u8(1).layout(l),
                SinkFormat::Value(l) => e.u8(2).layout(l),
                SinkFormat::Edits(x) => e.u8(3).edits_spec(x),
                SinkFormat::Transformed(t) => {
                    if t.head.len() + t.tail.len() > MAX_SPLICE {
                        return Err(bad("transformed export: head and tail too large"));
                    }
                    e.u8(4)
                        .edits_spec(&t.edits)
                        .bytes(&t.lead)
                        .bytes(&t.sep)
                        .bytes(&t.term)
                        .bytes(&t.close)
                        .u64(t.head.len() as u64)
                        .u64(t.tail.len() as u64)
                }
            };
        }
        None => {
            e.u8(0);
        }
    }
    match &job.index {
        Some(p) => e.u8(1).bytes(&path_bytes(p)),
        None => e.u8(0),
    };
    match &job.spill {
        Some(p) => e.u8(1).bytes(&path_bytes(p)),
        None => e.u8(0),
    };
    e.u64(job.pieces.len() as u64).u64(job.add.len() as u64);
    frame(w, K_JOB, &e.0)?;
    const PIECE: usize = 17;
    for chunk in job.pieces.chunks(CHUNK / PIECE) {
        let mut e = Enc::default();
        for p in chunk {
            e.u8(match p.buf {
                Buf::Orig => 0,
                Buf::Add => 1,
                Buf::Spill => 2,
            })
            .u64(p.start)
            .u64(p.len);
        }
        frame(w, K_PIECES, &e.0)?;
    }
    for chunk in job.add.chunks(CHUNK) {
        frame(w, K_ADD, chunk)?;
    }
    if let Some(Sink {
        format: SinkFormat::Transformed(t),
        ..
    }) = &job.sink
    {
        for chunk in t.head.chunks(CHUNK) {
            frame(w, K_HEAD, chunk)?;
        }
        for chunk in t.tail.chunks(CHUNK) {
            frame(w, K_TAIL, chunk)?;
        }
    }
    frame(w, K_END, &[])?;
    w.flush()
}

/// Reads a job written by [`write_job`]; checks that the snapshot arrived complete.
pub fn read_job(r: &mut impl Read) -> io::Result<Job> {
    let (kind, payload) = read_frame(r)?.ok_or_else(|| bad("no job"))?;
    if kind != K_JOB {
        return Err(bad("expected a job"));
    }
    let mut d = Dec(&payload);
    if d.u32()? != VERSION {
        return Err(bad("version mismatch"));
    }
    let base = path_from(d.bytes()?);
    let offset = d.u64()?;
    let mode = match d.u8()? {
        0 => Mode::Single,
        1 => Mode::Lines,
        2 => Mode::Elements,
        3 => Mode::Document,
        _ => return Err(bad("mode")),
    };
    let filter = d.string()?;
    let pretty = d.u8()? != 0;
    let limits = Limits {
        memory: d.u64()?,
        input: d.u64()?,
        max_outputs: d.u64()?,
        preview: d.u32()?,
        depth: d.u32()?,
        threads: d.u32()?,
    };
    let prefilter = match d.u8()? {
        0 => None,
        1 => Some(Literal::Str(d.bytes()?.to_vec())),
        2 => Some(Literal::Int(d.u64()? as i64)),
        _ => return Err(bad("prefilter")),
    };
    // Announced head and tail lengths of a transformed export.
    let mut splice = (0usize, 0usize);
    let sink = match d.u8()? {
        0 => None,
        _ => {
            let path = path_from(d.bytes()?);
            let format = match d.u8()? {
                0 => SinkFormat::Lines,
                1 => SinkFormat::Array(d.layout()?),
                2 => SinkFormat::Value(d.layout()?),
                3 => SinkFormat::Edits(d.edits_spec()?),
                4 => {
                    let edits = d.edits_spec()?;
                    let lead = d.bytes()?.to_vec();
                    let sep = d.bytes()?.to_vec();
                    let term = d.bytes()?.to_vec();
                    let close = d.bytes()?.to_vec();
                    let head = usize::try_from(d.u64()?).map_err(|_| bad("head length"))?;
                    let tail = usize::try_from(d.u64()?).map_err(|_| bad("tail length"))?;
                    if head.saturating_add(tail) > MAX_SPLICE {
                        return Err(bad("transformed export: head and tail too large"));
                    }
                    splice = (head, tail);
                    SinkFormat::Transformed(Box::new(TransformSpec {
                        edits,
                        head: Vec::new(),
                        lead,
                        sep,
                        term,
                        close,
                        tail: Vec::new(),
                    }))
                }
                _ => return Err(bad("sink format")),
            };
            Some(Sink { path, format })
        }
    };
    let index = match d.u8()? {
        0 => None,
        _ => Some(path_from(d.bytes()?)),
    };
    let spill = match d.u8()? {
        0 => None,
        _ => Some(path_from(d.bytes()?)),
    };
    let n_pieces = usize::try_from(d.u64()?).map_err(|_| bad("piece count"))?;
    let n_add = usize::try_from(d.u64()?).map_err(|_| bad("add length"))?;
    // Never trust a count for an allocation: grow as data arrives.
    let mut pieces = Vec::with_capacity(n_pieces.min(1 << 16));
    let mut add = Vec::with_capacity(n_add.min(CHUNK));
    let (mut head, mut tail) = (Vec::new(), Vec::new());
    loop {
        let (kind, payload) = read_frame(r)?.ok_or_else(|| bad("snapshot cut short"))?;
        match kind {
            K_PIECES => {
                let mut d = Dec(&payload);
                while !d.0.is_empty() {
                    let buf = match d.u8()? {
                        0 => Buf::Orig,
                        1 => Buf::Add,
                        2 => Buf::Spill,
                        _ => return Err(bad("piece buffer")),
                    };
                    pieces.push(Piece {
                        buf,
                        start: d.u64()?,
                        len: d.u64()?,
                    });
                }
            }
            K_ADD => add.extend_from_slice(&payload),
            K_HEAD => head.extend_from_slice(&payload),
            K_TAIL => tail.extend_from_slice(&payload),
            K_END => break,
            _ => return Err(bad("unexpected frame in the snapshot")),
        }
        if pieces.len() > n_pieces
            || add.len() > n_add
            || head.len() > splice.0
            || tail.len() > splice.1
        {
            return Err(bad("snapshot larger than announced"));
        }
    }
    if pieces.len() != n_pieces || add.len() != n_add || (head.len(), tail.len()) != splice {
        return Err(bad("snapshot incomplete"));
    }
    let mut sink = sink;
    if let Some(Sink {
        format: SinkFormat::Transformed(t),
        ..
    }) = &mut sink
    {
        t.head = head;
        t.tail = tail;
    }
    let add_ok = pieces.iter().filter(|p| p.buf == Buf::Add).all(|p| {
        p.start
            .checked_add(p.len)
            .is_some_and(|e| e <= add.len() as u64)
    });
    if !add_ok {
        return Err(bad("an add piece points outside the add buffer"));
    }
    Ok(Job {
        base,
        offset,
        mode,
        filter,
        pretty,
        limits,
        prefilter,
        sink,
        index,
        spill,
        pieces,
        add,
    })
}

pub fn write_msg(w: &mut impl Write, m: &Msg) -> io::Result<()> {
    let mut e = Enc::default();
    let kind = match m {
        Msg::Compiled { micros } => {
            e.u64(*micros);
            K_COMPILED
        }
        Msg::CompileError(s) => {
            e.bytes(s.as_bytes());
            K_COMPILE_ERROR
        }
        Msg::Progress(p) => {
            e.u64(p.bytes)
                .u64(p.records)
                .u64(p.outputs)
                .u64(p.errors)
                .u64(p.skipped)
                .u64(p.rss)
                .u8(u8::from(p.prefilter_off));
            K_PROGRESS
        }
        Msg::Output(o) => {
            e.u64(o.offset)
                .u64(o.ordinal)
                .u8(u8::from(o.truncated))
                .bytes(o.text.as_bytes());
            K_OUTPUT
        }
        Msg::RecordError { offset, msg } => {
            e.u64(*offset).bytes(msg.as_bytes());
            K_RECORD_ERROR
        }
        Msg::Done { halt, error } => {
            e.u8(u8::from(halt.is_some()))
                .u32(halt.unwrap_or(0) as u32)
                .u8(u8::from(error.is_some()))
                .bytes(error.as_deref().unwrap_or("").as_bytes());
            K_DONE
        }
    };
    frame(w, kind, &e.0)
}

pub fn decode_msg(kind: u8, payload: &[u8]) -> io::Result<Msg> {
    let mut d = Dec(payload);
    Ok(match kind {
        K_COMPILED => Msg::Compiled { micros: d.u64()? },
        K_COMPILE_ERROR => Msg::CompileError(d.string()?),
        K_PROGRESS => Msg::Progress(Progress {
            bytes: d.u64()?,
            records: d.u64()?,
            outputs: d.u64()?,
            errors: d.u64()?,
            skipped: d.u64()?,
            rss: d.u64()?,
            prefilter_off: d.u8()? != 0,
        }),
        K_OUTPUT => Msg::Output(Output {
            offset: d.u64()?,
            ordinal: d.u64()?,
            truncated: d.u8()? != 0,
            text: d.string()?,
        }),
        K_RECORD_ERROR => Msg::RecordError {
            offset: d.u64()?,
            msg: d.string()?,
        },
        K_DONE => {
            let has_halt = d.u8()? != 0;
            let code = d.u32()? as i32;
            let has_err = d.u8()? != 0;
            let err = d.string()?;
            Msg::Done {
                halt: has_halt.then_some(code),
                error: has_err.then_some(err),
            }
        }
        _ => return Err(bad("unknown message")),
    })
}
