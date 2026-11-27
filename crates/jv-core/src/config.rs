use crate::error::CoreError;

/// A fájl formátuma. NDJSON-ban minden nyers `\n` rekordhatár (és string-állapot reset).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Json,
    Ndjson,
}

/// Indexelési paraméterek. Az alapértékek a `docs/ARCHITECTURE.md` szerintiek.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexConfig {
    pub format: Format,
    /// Chunk-méret bájtban (Pass A / Pass B egysége). Max `u32::MAX`.
    pub chunk_size: usize,
    /// Az első chunk mérete — kicsi, hogy az első sorok azonnal látszódjanak.
    pub first_chunk_size: usize,
    /// `T`: ennél nagyobb (vagy egyenlő) span-ű konténer kerül a skeletonba.
    pub big_threshold: u64,
    /// `C`: két checkpoint közti minimális bájttávolság egy nagy konténer gyerekei között.
    pub checkpoint_gap: u64,
    /// Sorszám-tábla lépésköze bájtban.
    pub line_stride: u64,
    /// Ennyi hibát tárolunk részletesen (a számláló tovább fut).
    pub max_errors: usize,
    /// Ennyi feldolgozott bájt után küld a driver `IndexEvent::Delta`-t.
    pub delta_bytes: u64,
    /// Egyszerre feldolgozás alatt álló chunkok száma (buffer-pool mérete).
    pub in_flight: usize,
}

pub const KIB: usize = 1024;
pub const MIB: usize = 1024 * KIB;

/// Felső korlát `T`-re és `C`-re, hogy az ablak-budget (`2 * (T + C)`) biztosan beférjen `u32`-be.
pub const MAX_THRESHOLD: u64 = 256 * MIB as u64;

impl IndexConfig {
    pub fn new(format: Format) -> Self {
        Self {
            format,
            // 512 KiB × (worker + 2): a párhuzamos Stage 2-vel ez gyorsabb ÉS kevesebb RAM, mint 4 MiB × 6
            // (mérés: ARCHITECTURE.md 11.).
            chunk_size: 512 * KIB,
            first_chunk_size: MIB,
            big_threshold: 256 * KIB as u64,
            checkpoint_gap: 64 * KIB as u64,
            line_stride: MIB as u64,
            max_errors: 1000,
            delta_bytes: 32 * MIB as u64,
            // A Stage 2 is a workereken fut, így a párhuzamosság a levegőben lévő chunkokon múlik.
            in_flight: crate::pool::worker_threads().min(16) + 2,
        }
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        if self.chunk_size == 0 || self.first_chunk_size == 0 {
            return Err(CoreError::Config("a chunk-méret nem lehet 0"));
        }
        if u32::try_from(self.chunk_size).is_err() || u32::try_from(self.first_chunk_size).is_err()
        {
            return Err(CoreError::Config("a chunk-méret legfeljebb u32::MAX lehet"));
        }
        if self.checkpoint_gap == 0 || self.line_stride == 0 {
            return Err(CoreError::Config(
                "checkpoint_gap és line_stride nem lehet 0",
            ));
        }
        // T >= C kell: így egy nagy gyerek utáni testvér garantáltan checkpoint,
        // és a navigáció sosem scannel át nagy gyereken.
        if self.big_threshold < self.checkpoint_gap {
            return Err(CoreError::Config(
                "big_threshold >= checkpoint_gap szükséges",
            ));
        }
        if self.big_threshold > MAX_THRESHOLD || self.checkpoint_gap > MAX_THRESHOLD {
            return Err(CoreError::Config(
                "big_threshold / checkpoint_gap max. 256 MiB",
            ));
        }
        if self.in_flight < 2 {
            return Err(CoreError::Config("in_flight legalább 2"));
        }
        Ok(())
    }

    /// Ablak-budget a navigációhoz: egy checkpointtól < C bájt + egy kicsi (< T) gyerek, kétszeres tartalékkal.
    /// `validate()` után garantáltan `u32`-be fér (2 * (256 + 256) MiB = 1 GiB).
    pub fn window_budget(&self) -> u32 {
        let b = 2 * (self.big_threshold + self.checkpoint_gap);
        u32::try_from(b).unwrap_or(u32::MAX)
    }
}

impl Default for IndexConfig {
    fn default() -> Self {
        Self::new(Format::Json)
    }
}
