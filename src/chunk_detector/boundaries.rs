use super::{ChunkDetector, ChunkDetectorError};
use crate::token::Token;

impl ChunkDetector {
    pub(super) fn detect_chunk_boundaries(&mut self, tokens: &[Token]) -> Result<(), ChunkDetectorError> {
        const MAX_SEARCH_TOKENS: usize = 100_000;

        trace_chunk!("=== DETECTING CHUNK BOUNDARIES ===");
        trace_chunk!("searching for webpack push patterns");

        let search_limit = tokens.len().min(MAX_SEARCH_TOKENS);
        let mut found_boundaries: usize = 0;

        for i in 0..search_limit {
            assert!(i < tokens.len(), "index {} out of bounds (len={})", i, tokens.len());

            if self.is_webpack_push_pattern(&tokens[i..]) {
                trace_chunk!("found webpack push pattern at position {}", i);

                if let Some((chunk_id, start, end)) = self.extract_chunk_boundary(&tokens[i..], i)? {
                    trace_chunk!(
                        "✓ extracted chunk boundary: id={}, start={}, end={}",
                        chunk_id,
                        start,
                        end
                    );

                    if let Some(chunk) = self.chunks.get_mut(&chunk_id) {
                        chunk.set_bounds(start, end)?;
                        found_boundaries = found_boundaries.checked_add(1).ok_or_else(|| {
                            ChunkDetectorError::BoundaryDetectionFailed {
                                reason: "found boundaries counter overflow".to_string(),
                            }
                        })?;
                        trace_chunk!("set bounds for chunk {}: {}..{}", chunk_id, start, end);
                    } else {
                        trace_chunk!("chunk_id {} not found in chunks map, skipping", chunk_id);
                    }
                }
            }

            if found_boundaries > 0 && found_boundaries.is_multiple_of(10) {
                trace_chunk!("progress: found {} chunk boundaries so far", found_boundaries);
            }
        }

        trace_chunk!("=== BOUNDARY DETECTION COMPLETE ===");
        trace_chunk!("found {} chunk boundaries", found_boundaries);

        Ok(())
    }

    fn is_webpack_push_pattern(&self, tokens: &[Token]) -> bool {
        const MIN_TOKENS: usize = 10;
        if tokens.len() < MIN_TOKENS {
            return false;
        }

        let has_self_or_window = tokens[0].text == "self" || tokens[0].text == "window";
        let has_webpack_chunk = tokens.iter().take(6).any(|t| t.text.contains("webpackChunk"));
        let has_push = tokens.iter().take(10).any(|t| t.text == "push");

        has_self_or_window && has_webpack_chunk && has_push
    }

    fn extract_chunk_boundary(
        &self,
        tokens: &[Token],
        base_pos: usize,
    ) -> Result<Option<(usize, usize, usize)>, ChunkDetectorError> {
        const MAX_SEARCH: usize = 100;

        trace_chunk!("extracting chunk boundary from position {}", base_pos);
        let mut push_pos = None;

        for (i, token) in tokens.iter().enumerate().take(MAX_SEARCH) {
            if token.text == "push" {
                push_pos = Some(i);
                trace_chunk!("found 'push' at offset {}", i);
                break;
            }
        }

        let Some(push_pos) = push_pos else {
            trace_chunk!("no 'push' found in first {} tokens", MAX_SEARCH);
            return Ok(None);
        };

        let array_start = push_pos
            .checked_add(2)
            .ok_or_else(|| ChunkDetectorError::BoundaryDetectionFailed {
                reason: "position overflow while finding array start".to_string(),
            })?;

        if array_start >= tokens.len() || tokens[array_start].text != "[" {
            trace_chunk!("expected '[' at position {}, skipping", array_start);
            return Ok(None);
        }

        let chunk_id_pos = array_start
            .checked_add(1)
            .ok_or_else(|| ChunkDetectorError::BoundaryDetectionFailed {
                reason: "position overflow while finding chunk ID".to_string(),
            })?;

        if chunk_id_pos >= tokens.len() || tokens[chunk_id_pos].text != "[" {
            trace_chunk!("expected nested '[' at position {}, skipping", chunk_id_pos);
            return Ok(None);
        }

        let id_pos = chunk_id_pos
            .checked_add(1)
            .ok_or_else(|| ChunkDetectorError::BoundaryDetectionFailed {
                reason: "position overflow while finding ID value".to_string(),
            })?;

        if id_pos >= tokens.len() {
            return Ok(None);
        }

        let chunk_id = if let Ok(id) = tokens[id_pos].text.parse::<usize>() {
            trace_chunk!("parsed chunk_id: {}", id);
            id
        } else {
            trace_chunk!("failed to parse chunk_id from '{}'", tokens[id_pos].text);
            return Ok(None);
        };

        let modules_obj_pos = self.find_modules_object(tokens, id_pos)?;
        let obj_end = self.find_object_end(tokens, modules_obj_pos)?;

        let start = base_pos;
        let end = base_pos
            .checked_add(obj_end)
            .ok_or_else(|| ChunkDetectorError::BoundaryDetectionFailed {
                reason: "position overflow calculating chunk end".to_string(),
            })?;

        debug_assert!(start < end, "chunk start must be before end");
        trace_chunk!("chunk boundary: start={}, end={} (size={})", start, end, end - start);

        Ok(Some((chunk_id, start, end)))
    }

    fn find_modules_object(&self, tokens: &[Token], start: usize) -> Result<usize, ChunkDetectorError> {
        const MAX_SEARCH: usize = 20;
        let search_limit = tokens.len().min(start.checked_add(MAX_SEARCH).ok_or_else(|| {
            ChunkDetectorError::BoundaryDetectionFailed {
                reason: "overflow calculating search limit".to_string(),
            }
        })?);

        for (i, token) in tokens.iter().enumerate().take(search_limit).skip(start) {
            if token.text == "{" {
                trace_chunk!("found modules object at position {}", i);
                return Ok(i);
            }
        }

        Err(ChunkDetectorError::BoundaryDetectionFailed {
            reason: format!("modules object not found after position {start}"),
        })
    }

    fn find_object_end(&self, tokens: &[Token], start: usize) -> Result<usize, ChunkDetectorError> {
        let mut depth: usize = 0;
        let mut i = start;

        while i < tokens.len() {
            if tokens[i].text == "{" {
                depth = depth
                    .checked_add(1)
                    .ok_or_else(|| ChunkDetectorError::BoundaryDetectionFailed {
                        reason: "depth overflow".to_string(),
                    })?;
            } else if tokens[i].text == "}" {
                if depth == 0 {
                    break;
                }
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| ChunkDetectorError::BoundaryDetectionFailed {
                        reason: "depth underflow".to_string(),
                    })?;
                if depth == 0 {
                    trace_chunk!("found object end at position {} (relative to start)", i - start);
                    return Ok(i);
                }
            }

            i = i
                .checked_add(1)
                .ok_or_else(|| ChunkDetectorError::BoundaryDetectionFailed {
                    reason: "position overflow".to_string(),
                })?;
        }

        Err(ChunkDetectorError::BoundaryDetectionFailed {
            reason: format!("object end not found starting from position {start}"),
        })
    }
}
