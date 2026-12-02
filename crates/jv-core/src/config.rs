use crate::error::CoreError;

/// File format. In NDJSON every raw `\n` is a record boundary (and resets string state).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Json,
    Ndjson,
}

/// Indexing parameters. Defaults follow `docs/ARCHITECTURE.md`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexConfig {
    pub format: Format,
    /// Chunk size in bytes (the unit of Pass A / Pass B). Max `u32::MAX`.
    pub chunk_size: usize,
    /// Size of the first chunk — small, so the first rows show up immediately.
    pub first_chunk_size: usize,
    /// `T`: containers with span >= this go into the skeleton.
    pub big_threshold: u64,
    /// `C`: minimum byte distance between two checkpoints among a big container's children.
    pub checkpoint_gap: u64,
    /// Line table stride in bytes.
    pub line_stride: u64,
    /// Number of errors stored in detail (the counter keeps running).
    pub max_errors: usize,
    /// The driver sends `IndexEvent::Delta` after this many processed bytes.
    pub delta_bytes: u64,
    /// Number of chunks in flight at once (buffer pool size).
    pub in_flight: usize,
}

pub const KIB: usize = 1024;
pub const MIB: usize = 1024 * KIB;

/// Upper bound for `T` and `C`, so the window budget (`2 * (T + C)`) always fits in `u32`.
pub const MAX_THRESHOLD: u64 = 256 * MIB as u64;

impl IndexConfig {
    pub fn new(format: Format) -> Self {
        Self {
            format,
            // 512 KiB × (workers + 2): with the parallel Stage 2 this is faster AND uses less
            // RAM than 4 MiB × 6 (measured: ARCHITECTURE.md §5.2).
            chunk_size: 512 * KIB,
            first_chunk_size: MIB,
            big_threshold: 256 * KIB as u64,
            checkpoint_gap: 64 * KIB as u64,
            line_stride: MIB as u64,
            max_errors: 1000,
            delta_bytes: 32 * MIB as u64,
            // Stage 2 also runs on the workers, so parallelism depends on chunks in flight.
            in_flight: crate::pool::worker_threads().min(16) + 2,
        }
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        if self.chunk_size == 0 || self.first_chunk_size == 0 {
            return Err(CoreError::Config("chunk size cannot be 0"));
        }
        if u32::try_from(self.chunk_size).is_err() || u32::try_from(self.first_chunk_size).is_err()
        {
            return Err(CoreError::Config("chunk size can be at most u32::MAX"));
        }
        if self.checkpoint_gap == 0 || self.line_stride == 0 {
            return Err(CoreError::Config(
                "checkpoint_gap and line_stride cannot be 0",
            ));
        }
        // T >= C is required: then the sibling after a big child is guaranteed to be a
        // checkpoint, and navigation never scans across a big child.
        if self.big_threshold < self.checkpoint_gap {
            return Err(CoreError::Config(
                "big_threshold >= checkpoint_gap is required",
            ));
        }
        if self.big_threshold > MAX_THRESHOLD || self.checkpoint_gap > MAX_THRESHOLD {
            return Err(CoreError::Config(
                "big_threshold / checkpoint_gap is at most 256 MiB",
            ));
        }
        if self.in_flight < 2 {
            return Err(CoreError::Config("in_flight must be at least 2"));
        }
        Ok(())
    }

    /// Window budget for navigation: < C bytes from a checkpoint + one small (< T) child,
    /// with 2× headroom. After `validate()` it is guaranteed to fit in `u32`
    /// (2 * (256 + 256) MiB = 1 GiB).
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
