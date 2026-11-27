use crate::config::Format;
use crate::error::ParseError;

/// Még nyitott konténer vége.
pub const OPEN_END: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerKind {
    /// Virtuális gyökér: gyerekei a top-level értékek (JSON-ban 1, NDJSON-ban soronként 1).
    Root,
    Object,
    Array,
}

/// Egy checkpoint: a nagy konténer `ordinal`-adik gyereke az `offset`-en kezdődik
/// (objektumtagnál a kulcs nyitó idézőjelén).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct Checkpoint {
    pub offset: u64,
    pub ordinal: u64,
}

/// Sorszám-jelölő: az `offset` előtt `newlines_before` darab `\n` van. Explicit (offset, darab)
/// pár — a tömbindexben implicit stride-kulcs egy hosszváltoztató mentés utáni átbázisolást nem
/// élne túl (EDITING-PLAN §3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LineMark {
    pub offset: u64,
    pub newlines_before: u64,
}

/// Nagy (span >= T) konténer. A vektorban pre-order sorrendben (start szerint rendezve) állnak.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BigContainer {
    pub start: u64,
    /// Záró zárójel utáni offset; [`OPEN_END`], amíg nyitott.
    pub end: u64,
    pub child_count: u64,
    /// Szülő indexe; gyökérnél `u32::MAX`.
    pub parent: u32,
    pub kind: ContainerKind,
    pub depth: u32,
    /// Hiba miatt lett lezárva (csonka fájl, NDJSON-sorvég, nem egyező zárójel).
    pub truncated: bool,
    /// Az első gyerek mindig checkpoint, utána minden >= C távolságra lévő.
    pub checkpoints: Vec<Checkpoint>,
}

impl BigContainer {
    pub fn is_open(&self) -> bool {
        self.end == OPEN_END
    }

    /// Az `ordinal`-adik gyerekhez legközelebbi, nem későbbi checkpoint.
    pub fn checkpoint_for_ordinal(&self, ordinal: u64) -> Option<Checkpoint> {
        let i = self.checkpoints.partition_point(|c| c.ordinal <= ordinal);
        i.checked_sub(1)
            .and_then(|i| self.checkpoints.get(i))
            .copied()
    }

    /// Az `offset`-hez legközelebbi, nem későbbi checkpoint.
    pub fn checkpoint_for_offset(&self, offset: u64) -> Option<Checkpoint> {
        let i = self.checkpoints.partition_point(|c| c.offset <= offset);
        i.checked_sub(1)
            .and_then(|i| self.checkpoints.get(i))
            .copied()
    }
}

/// A teljes fájl globális, ritka indexe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skeleton {
    pub format: Format,
    pub file_len: u64,
    pub containers: Vec<BigContainer>,
    /// Offset szerint növekvő jelölők (indexeléskor `line_stride`-onként).
    pub line_table: Vec<LineMark>,
    pub line_stride: u64,
    pub errors: Vec<ParseError>,
    pub error_count: u64,
    pub indexed_until: u64,
    pub complete: bool,
}

impl Skeleton {
    pub fn empty(format: Format, file_len: u64, line_stride: u64) -> Self {
        Self {
            format,
            file_len,
            containers: Vec::new(),
            line_table: Vec::new(),
            line_stride,
            errors: Vec::new(),
            error_count: 0,
            indexed_until: 0,
            complete: false,
        }
    }

    pub fn root(&self) -> Option<&BigContainer> {
        self.containers.first()
    }

    /// A `start` offseten kezdődő nagy (valódi, nem virtuális gyökér) konténer indexe.
    ///
    /// A virtuális gyökér (0. index) kimarad: ha a fájl a 0. bájton `{`/`[`-mal kezdődik, a gyökér
    /// és a top-level érték startja egybeesik, és a duplikált kulcsú bináris keresés bármelyiket
    /// adhatná.
    pub fn big_at(&self, start: u64) -> Option<u32> {
        let real = self.containers.get(1..)?;
        let i = real.binary_search_by_key(&start, |c| c.start).ok()?;
        u32::try_from(i + 1).ok()
    }

    pub fn container(&self, idx: u32) -> Option<&BigContainer> {
        self.containers.get(idx as usize)
    }

    /// 0-alapú sorszám egy offsethez (a sorszám-táblából + legfeljebb `line_stride` bájt számolásával).
    pub fn line_of<S: crate::bytes::ByteSource + ?Sized>(
        &self,
        src: &S,
        offset: u64,
    ) -> Option<u64> {
        if self.line_stride == 0 {
            return None;
        }
        let i = self
            .line_table
            .partition_point(|m| m.offset <= offset)
            .checked_sub(1)?;
        let mark = self.line_table.get(i)?;
        let (from, base_count) = (mark.offset, mark.newlines_before);
        let to = offset.min(src.len());
        let w = src.window(from, usize::try_from(to.saturating_sub(from)).ok()?);
        let bytes = w.bytes();
        let span = bytes
            .range(usize::try_from(from).ok()?..usize::try_from(to).ok()?)
            .unwrap_or(&[]);
        Some(base_count + memchr::memchr_iter(b'\n', span).count() as u64)
    }
    pub fn apply(&mut self, delta: SkeletonDelta) {
        self.containers.extend(delta.new_containers);
        for u in delta.updates {
            if let Some(c) = self.containers.get_mut(u.idx as usize) {
                c.child_count = u.child_count;
                c.end = u.end;
                c.truncated = u.truncated;
                c.checkpoints.extend(u.new_checkpoints);
            }
        }
        self.errors.extend(delta.new_errors);
        self.error_count = delta.error_count;
        self.line_table.extend(delta.new_lines);
        self.indexed_until = delta.indexed_until;
        self.complete = delta.complete;
    }
}

/// Inkrementális frissítés a UI-szálnak (append-only, zár nélkül alkalmazható).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SkeletonDelta {
    pub new_containers: Vec<BigContainer>,
    pub updates: Vec<ContainerUpdate>,
    pub new_errors: Vec<ParseError>,
    pub error_count: u64,
    pub new_lines: Vec<LineMark>,
    pub indexed_until: u64,
    pub complete: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerUpdate {
    pub idx: u32,
    pub child_count: u64,
    pub end: u64,
    pub truncated: bool,
    pub new_checkpoints: Vec<Checkpoint>,
}
