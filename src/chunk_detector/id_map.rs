use super::{ChunkDetector, ChunkDetectorError, ChunkMetadata, is_safe_chunk_filename};
use crate::token::Token;
use std::collections::HashMap;

impl ChunkDetector {
    pub(super) fn detect_chunk_id_map(&mut self, tokens: &[Token]) -> Result<(), ChunkDetectorError> {
        const MAX_SEARCH_TOKENS: usize = 100_000;
        let search_limit = tokens.len().min(MAX_SEARCH_TOKENS);

        trace_chunk!("=== DETECTING CHUNK ID MAP ===");
        trace_chunk!("total tokens: {}", tokens.len());
        trace_chunk!("search limit: {}", search_limit);

        debug_assert!(!tokens.is_empty(), "tokens must not be empty");
        debug_assert!(search_limit <= tokens.len(), "search_limit must be <= tokens.len()");

        let mut checked_positions: usize = 0;
        for i in 0..search_limit {
            assert!(i < tokens.len(), "index {} out of bounds (len={})", i, tokens.len());

            checked_positions =
                checked_positions
                    .checked_add(1)
                    .ok_or_else(|| ChunkDetectorError::BoundaryDetectionFailed {
                        reason: "position counter overflow".to_string(),
                    })?;

            if checked_positions.is_multiple_of(10000) {
                trace_chunk!("checked {} positions so far...", checked_positions);
            }

            if self.is_chunk_map_start(&tokens[i..]) {
                trace_chunk!("✓ found potential chunk map at position {}", i);
                self.parse_chunk_maps(&tokens[i..])?;
                trace_chunk!("✓ successfully parsed chunk maps");
                return Ok(());
            }
        }

        trace_chunk!("✗ no chunk map found after checking {} positions", checked_positions);
        Err(ChunkDetectorError::NoChunkMapFound)
    }

    pub(super) fn is_chunk_map_start(&self, tokens: &[Token]) -> bool {
        const MIN_TOKENS_REQUIRED: usize = 30;
        const MAX_SKIP: usize = 10;

        fn next_significant(tokens: &[Token], start: usize, max_skip: usize) -> Option<usize> {
            debug_assert!(start < tokens.len(), "start position out of bounds");

            for offset in 0..max_skip {
                let Some(pos) = start.checked_add(offset) else {
                    break;
                };
                if pos >= tokens.len() {
                    break;
                }

                let text = tokens[pos].text.trim();
                if !text.is_empty() {
                    return Some(pos);
                }
            }
            None
        }

        trace_chunk!("checking if chunk map starts at current position");
        trace_chunk!("token count: {}", tokens.len());

        if tokens.len() < MIN_TOKENS_REQUIRED {
            trace_chunk!("not enough tokens: {} < {}", tokens.len(), MIN_TOKENS_REQUIRED);
            return false;
        }

        // 1. Check for "return" at position 0 (skipping initial whitespace)
        let return_pos = match next_significant(tokens, 0, MAX_SKIP) {
            Some(pos) if tokens[pos].text == "return" => {
                trace_chunk!("✓ found 'return' at position {}", pos);
                pos
            }
            Some(pos) => {
                trace_chunk!("token[{}] is not 'return': '{}'", pos, tokens[pos].text);
                return false;
            }
            None => {
                trace_chunk!("no significant token found at start");
                return false;
            }
        };

        // 2. Find "(" (skipping whitespace after "return")
        let Some(next_start) = return_pos.checked_add(1) else {
            return false;
        };
        let paren_pos = match next_significant(tokens, next_start, MAX_SKIP) {
            Some(pos) if tokens[pos].text == "(" => {
                trace_chunk!("✓ found '(' at position {}", pos);
                pos
            }
            Some(pos) => {
                trace_chunk!("expected '(' at position {}, found '{}'", pos, tokens[pos].text);
                return false;
            }
            None => {
                trace_chunk!("no '(' found within {} tokens", MAX_SKIP);
                return false;
            }
        };

        // 3. Find "{" (skipping whitespace after "(")
        let Some(next_start) = paren_pos.checked_add(1) else {
            return false;
        };
        let brace_pos = match next_significant(tokens, next_start, MAX_SKIP) {
            Some(pos) if tokens[pos].text == "{" => {
                trace_chunk!("✓ found '{{' at position {}", pos);
                pos
            }
            Some(pos) => {
                trace_chunk!("expected '{{' at position {}, found '{}'", pos, tokens[pos].text);
                return false;
            }
            None => {
                trace_chunk!("no '{{' found within {} tokens", MAX_SKIP);
                return false;
            }
        };

        // 4. Find ".chunk." string literal - scan 200 tokens to cover large chunk maps
        // The token is a string literal like '".chunk."' so we check if it contains .chunk.
        // Webpack chunk maps can have 30+ entries, each with 4 tokens, so we need ~150+ range
        let has_chunk = tokens
            .iter()
            .skip(brace_pos)
            .take(200)
            .any(|t| t.text.contains(".chunk."));

        if has_chunk {
            trace_chunk!("✓ found '.chunk.' string literal after position {}", brace_pos);
        } else {
            trace_chunk!("'.chunk.' not found in next 200 tokens after position {}", brace_pos);
        }

        let result = has_chunk;
        trace_chunk!("is_chunk_map_start result: {}", result);

        result
    }

    fn parse_chunk_maps(&mut self, tokens: &[Token]) -> Result<(), ChunkDetectorError> {
        trace_chunk!("=== PARSING CHUNK MAPS ===");
        trace_chunk!("total tokens: {}", tokens.len());

        trace_chunk!("step 1: extracting name map from position 2");
        let name_map = self.extract_object_literal(tokens, 2)?;
        trace_chunk!("✓ extracted {} name mappings", name_map.len());

        trace_chunk!("step 2: finding hash map start position");
        let hash_map_start = self.find_hash_map_start(tokens)?;
        trace_chunk!("✓ hash map starts at position {}", hash_map_start);

        trace_chunk!("step 3: extracting hash map");
        let hash_map = self.extract_object_literal(tokens, hash_map_start)?;
        trace_chunk!("✓ extracted {} hash mappings", hash_map.len());

        trace_chunk!("step 4: validating map sizes");
        trace_chunk!("name_map.len()={}, hash_map.len()={}", name_map.len(), hash_map.len());

        // Hash map is authoritative - all chunks have hashes
        // Name map is optional - only named chunks have entries
        debug_assert!(
            name_map.len() <= hash_map.len(),
            "name map cannot have more entries than hash map"
        );

        if name_map.len() < hash_map.len() {
            let diff = hash_map.len().checked_sub(name_map.len()).ok_or_else(|| {
                ChunkDetectorError::BoundaryDetectionFailed {
                    reason: "size difference calculation overflow".to_string(),
                }
            })?;
            trace_chunk!("⚠ {} unnamed chunks detected (hash entries without names)", diff);
        } else {
            trace_chunk!("✓ all chunks have names");
        }

        trace_chunk!("step 5: creating chunk metadata");
        let mut created_count: usize = 0;

        // Iterate through hash map (authoritative source)
        for (chunk_id, hash) in &hash_map {
            trace_chunk!("processing chunk_id={}, hash='{}'", chunk_id, hash);

            // Check if chunk has a friendly name
            let name = name_map.get(chunk_id).map_or_else(
                || {
                    let generated_name = format!("chunk_{chunk_id}");
                    trace_chunk!("⚠ no friendly name, using: '{}'", generated_name);
                    debug_assert!(!generated_name.is_empty(), "generated name must not be empty");
                    generated_name
                },
                |friendly_name| {
                    trace_chunk!("✓ found friendly name: '{}'", friendly_name);
                    friendly_name.clone()
                },
            );
            if !is_safe_chunk_filename(&name, hash) {
                return Err(ChunkDetectorError::UnsafeChunkFilename {
                    chunk_id: *chunk_id,
                    name,
                    hash: hash.clone(),
                });
            }

            trace_chunk!("creating metadata: id={}, name='{}', hash='{}'", chunk_id, name, hash);

            let metadata = ChunkMetadata::new(*chunk_id, name, hash.clone());

            debug_assert_eq!(metadata.id, *chunk_id, "metadata ID must match");
            debug_assert_eq!(&metadata.hash, hash, "metadata hash must match");
            debug_assert!(!metadata.filename.is_empty(), "filename must not be empty");

            if self.chunks.insert(*chunk_id, metadata).is_some() {
                trace_chunk!("✗ duplicate chunk_id: {}", chunk_id);
                return Err(ChunkDetectorError::DuplicateChunkId { chunk_id: *chunk_id });
            }

            created_count =
                created_count
                    .checked_add(1)
                    .ok_or_else(|| ChunkDetectorError::BoundaryDetectionFailed {
                        reason: "created count overflow".to_string(),
                    })?;

            debug_assert!(
                created_count <= hash_map.len(),
                "created count must not exceed hash map size"
            );

            trace_chunk!("✓ created chunk metadata {}/{}", created_count, hash_map.len());
        }

        debug_assert_eq!(created_count, hash_map.len(), "must create metadata for all chunks");
        debug_assert_eq!(
            self.chunks.len(),
            hash_map.len(),
            "chunks map size must match hash map size"
        );

        trace_chunk!("=== PARSING COMPLETE ===");
        trace_chunk!("successfully parsed {} chunks", self.chunks.len());

        debug_assert_eq!(
            self.chunks.len(),
            created_count,
            "chunks.len() must equal created_count"
        );

        Ok(())
    }

    pub(super) fn extract_object_literal(
        &self,
        tokens: &[Token],
        start: usize,
    ) -> Result<HashMap<usize, String>, ChunkDetectorError> {
        assert!(
            start < tokens.len(),
            "start position {} out of bounds (len={})",
            start,
            tokens.len()
        );

        trace_chunk!("=== EXTRACTING OBJECT LITERAL ===");
        trace_chunk!("start position: {}", start);
        trace_chunk!("token at start: '{}'", tokens[start].text);

        let mut result = HashMap::new();
        let mut depth: usize = 0;
        let mut i = start;
        let mut iterations: usize = 0;
        let mut extracted_count: usize = 0;

        while i < tokens.len() {
            iterations = iterations
                .checked_add(1)
                .ok_or_else(|| ChunkDetectorError::BoundaryDetectionFailed {
                    reason: "iteration counter overflow".to_string(),
                })?;

            debug_assert!(i < tokens.len(), "i must be < tokens.len() in loop");

            let token = &tokens[i];

            if iterations <= 10 || iterations.is_multiple_of(100) {
                trace_chunk!(
                    "iter {}: pos={}, token='{}', depth={}",
                    iterations,
                    i,
                    token.text,
                    depth
                );
            }

            if token.text == "{" {
                trace_chunk!("found opening brace at pos {}, depth {} -> {}", i, depth, depth + 1);
                depth = depth
                    .checked_add(1)
                    .ok_or_else(|| ChunkDetectorError::BoundaryDetectionFailed {
                        reason: "depth counter overflow".to_string(),
                    })?;
            } else if token.text == "}" {
                trace_chunk!("found closing brace at pos {}, depth={}", i, depth);
                if depth == 0 {
                    trace_chunk!("depth already 0, breaking");
                    break;
                }
                depth = depth
                    .checked_sub(1)
                    .ok_or_else(|| ChunkDetectorError::BoundaryDetectionFailed {
                        reason: "depth counter underflow".to_string(),
                    })?;
                trace_chunk!("depth after decrement: {}", depth);
                if depth == 0 {
                    trace_chunk!("depth reached 0, breaking");
                    break;
                }
            }

            if depth == 1 {
                let has_next_3 = i
                    .checked_add(3)
                    .ok_or(ChunkDetectorError::InvalidIdMapFormat { pos: i })?
                    < tokens.len();

                if has_next_3 {
                    let colon_idx = i
                        .checked_add(1)
                        .ok_or(ChunkDetectorError::InvalidIdMapFormat { pos: i })?;
                    let value_idx = i
                        .checked_add(2)
                        .ok_or(ChunkDetectorError::InvalidIdMapFormat { pos: i })?;

                    debug_assert!(colon_idx < tokens.len(), "colon_idx must be in bounds");
                    debug_assert!(value_idx < tokens.len(), "value_idx must be in bounds");

                    if tokens[colon_idx].text == ":" {
                        trace_chunk!(
                            "found colon at pos {}, checking if '{}' is numeric",
                            colon_idx,
                            token.text
                        );
                        if let Ok(key) = token.text.parse::<usize>() {
                            let value = tokens[value_idx].text.trim_matches(['"', '\'']).to_string();
                            trace_chunk!("✓ extracted mapping: {} -> '{}'", key, &value);

                            extracted_count = extracted_count.checked_add(1).ok_or_else(|| {
                                ChunkDetectorError::BoundaryDetectionFailed {
                                    reason: "extracted count overflow".to_string(),
                                }
                            })?;

                            result.insert(key, value);
                        } else {
                            trace_chunk!("token '{}' is not a valid number", token.text);
                        }
                    }
                }
            }

            i = i
                .checked_add(1)
                .ok_or_else(|| ChunkDetectorError::BoundaryDetectionFailed {
                    reason: "position counter overflow".to_string(),
                })?;
        }

        trace_chunk!("=== EXTRACTION COMPLETE ===");
        trace_chunk!("total iterations: {}", iterations);
        trace_chunk!("extracted entries: {}", extracted_count);
        trace_chunk!("final result size: {}", result.len());
        trace_chunk!("final depth: {}", depth);

        Ok(result)
    }

    fn find_hash_map_start(&self, tokens: &[Token]) -> Result<usize, ChunkDetectorError> {
        const MAX_SEARCH: usize = 1000;
        let search_limit = tokens.len().min(MAX_SEARCH);

        trace_chunk!("=== FINDING HASH MAP START ===");
        trace_chunk!("search limit: {}", search_limit);

        for i in 0..search_limit {
            assert!(i < tokens.len(), "index {} out of bounds (len={})", i, tokens.len());

            if tokens[i].text.contains(".chunk.") {
                trace_chunk!("found '.chunk.' string at position {}", i);

                if let Some(next_brace) = tokens[i..].iter().position(|t| t.text == "{") {
                    let result = i
                        .checked_add(next_brace)
                        .ok_or(ChunkDetectorError::InvalidIdMapFormat { pos: i })?;

                    debug_assert!(result < tokens.len(), "result position must be in bounds");
                    trace_chunk!(
                        "✓ found opening brace {} positions after, hash map starts at {}",
                        next_brace,
                        result
                    );

                    return Ok(result);
                }
                trace_chunk!("no opening brace found after '.chunk.' at pos {}", i);
            }
        }

        trace_chunk!("✗ hash map not found in first {} tokens", search_limit);

        Err(ChunkDetectorError::BoundaryDetectionFailed {
            reason: "hash map not found after .chunk.".to_string(),
        })
    }
}
