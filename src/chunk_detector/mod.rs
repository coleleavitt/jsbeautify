use crate::token::Token;
use std::collections::HashMap;
use std::path::{Component, Path};
use thiserror::Error;

#[cfg(debug_assertions)]
macro_rules! trace_chunk {
    ($($arg:tt)*) => {
        eprintln!("[CHUNK] {}", format!($($arg)*));
    };
}

#[cfg(not(debug_assertions))]
macro_rules! trace_chunk {
    ($($arg:tt)*) => {
        let _ = format_args!($($arg)*);
    };
}

mod boundaries;
mod id_map;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ChunkMetadata {
    pub id: usize,
    pub name: String,
    pub hash: String,
    pub filename: String,
    pub modules: Vec<usize>,
    pub start_pos: usize,
    pub end_pos: usize,
}

/// Whether `{name}.chunk.{hash}.js` stays inside the chunk directory: the
/// name is a relative path of plain components, the hash a single one.
fn is_safe_chunk_filename(name: &str, hash: &str) -> bool {
    let plain = |part: &str| {
        !part.is_empty()
            && Path::new(part)
                .components()
                .all(|component| matches!(component, Component::Normal(_)))
    };
    plain(name) && plain(hash) && !hash.contains(['/', '\\'])
}

impl ChunkMetadata {
    /// # Panics
    /// Panics if `name` or `hash` is empty.
    #[must_use]
    pub fn new(id: usize, name: String, hash: String) -> Self {
        assert!(!name.is_empty(), "chunk name must not be empty");
        assert!(!hash.is_empty(), "chunk hash must not be empty");

        let filename = format!("{name}.chunk.{hash}.js");
        trace_chunk!("created ChunkMetadata: id={}, name={}, hash={}", id, name, hash);

        Self {
            id,
            name,
            hash,
            filename,
            modules: Vec::new(),
            start_pos: 0,
            end_pos: 0,
        }
    }

    /// # Panics
    /// Panics if `module_id` is already in this chunk.
    pub fn add_module(&mut self, module_id: usize) {
        assert!(
            !self.modules.contains(&module_id),
            "duplicate module {} in chunk {}",
            module_id,
            self.id
        );
        self.modules.push(module_id);
        trace_chunk!("added module {} to chunk {}", module_id, self.id);
    }

    /// # Errors
    /// Returns [`ChunkDetectorError::BoundaryDetectionFailed`] if `start >= end`.
    pub fn set_bounds(&mut self, start: usize, end: usize) -> Result<(), ChunkDetectorError> {
        if start >= end {
            return Err(ChunkDetectorError::BoundaryDetectionFailed {
                reason: format!("invalid bounds: start={start} >= end={end}"),
            });
        }
        self.start_pos = start;
        self.end_pos = end;
        trace_chunk!("set bounds for chunk {}: {}..{}", self.id, start, end);
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum ChunkDetectorError {
    #[error("invalid chunk ID map format at position {pos}")]
    InvalidIdMapFormat { pos: usize },

    #[error("chunk ID {chunk_id} appears in multiple locations")]
    DuplicateChunkId { chunk_id: usize },

    #[error("chunk boundary detection failed: {reason}")]
    BoundaryDetectionFailed { reason: String },

    #[error("no chunk map found in token stream")]
    NoChunkMapFound,

    #[error(
        "chunk {chunk_id} has name {name:?} and hash {hash:?}, which do not make a file name inside the chunk directory"
    )]
    UnsafeChunkFilename {
        chunk_id: usize,
        name: String,
        hash: String,
    },
}

pub struct ChunkDetector {
    pub chunks: HashMap<usize, ChunkMetadata>,
    detected_boundaries: bool,
}

impl ChunkDetector {
    #[must_use]
    pub fn new() -> Self {
        trace_chunk!("initializing ChunkDetector");
        Self {
            chunks: HashMap::new(),
            detected_boundaries: false,
        }
    }

    /// # Errors
    /// Returns an error if the operation fails.
    ///
    /// # Panics
    /// Panics if `tokens` is empty.
    pub fn detect_chunks(&mut self, tokens: &[Token]) -> Result<(), ChunkDetectorError> {
        assert!(!tokens.is_empty(), "token stream must not be empty");
        trace_chunk!("=== STARTING CHUNK DETECTION ===");
        trace_chunk!("total tokens: {}", tokens.len());

        trace_chunk!("step 1: detecting chunk ID map");
        self.detect_chunk_id_map(tokens)?;
        trace_chunk!("✓ detected {} chunks from ID map", self.chunks.len());

        if self.chunks.is_empty() {
            trace_chunk!("✗ no chunks found in ID map");
            return Err(ChunkDetectorError::NoChunkMapFound);
        }

        trace_chunk!("step 2: detecting chunk boundaries (webpack push patterns)");
        self.detect_chunk_boundaries(tokens)?;

        let chunks_with_bounds = self.chunks.values().filter(|c| c.start_pos < c.end_pos).count();

        debug_assert!(
            chunks_with_bounds <= self.chunks.len(),
            "chunks_with_bounds must not exceed total chunks"
        );

        trace_chunk!(
            "chunks with valid boundaries: {}/{}",
            chunks_with_bounds,
            self.chunks.len()
        );

        if chunks_with_bounds == 0 {
            trace_chunk!("⚠ no chunk boundaries found - this is likely a code-split bundle");
            trace_chunk!("  (chunks are already in separate files, not embedded in this bundle)");
            self.detected_boundaries = false;
        } else {
            trace_chunk!("✓ detected boundaries for {} chunks", chunks_with_bounds);
            self.detected_boundaries = true;
        }

        trace_chunk!("=== CHUNK DETECTION COMPLETE ===");
        debug_assert!(!self.chunks.is_empty(), "must have at least one chunk");

        Ok(())
    }

    #[must_use]
    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    #[must_use]
    pub fn get_chunk(&self, id: usize) -> Option<&ChunkMetadata> {
        self.chunks.get(&id)
    }

    #[must_use]
    pub const fn has_boundaries(&self) -> bool {
        self.detected_boundaries
    }
}

impl Default for ChunkDetector {
    fn default() -> Self {
        Self::new()
    }
}
