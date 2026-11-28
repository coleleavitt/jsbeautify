use super::*;

fn make_token(text: &str) -> Token {
    use crate::token::TokenType;
    Token::new(TokenType::Unknown, text.to_string())
}

#[test]
fn test_chunk_metadata_creation() {
    let chunk = ChunkMetadata::new(937, "LoginView".to_string(), "363842".to_string());

    assert_eq!(chunk.id, 937);
    assert_eq!(chunk.name, "LoginView");
    assert_eq!(chunk.hash, "363842");
    assert_eq!(chunk.filename, "LoginView.chunk.363842.js");
    assert_eq!(chunk.modules, Vec::<usize>::new());
}

#[test]
fn test_add_module() {
    let mut chunk = ChunkMetadata::new(937, "LoginView".to_string(), "363842".to_string());

    chunk.add_module(65277);
    chunk.add_module(12345);

    assert_eq!(chunk.modules.len(), 2);
    assert!(chunk.modules.contains(&65277));
    assert!(chunk.modules.contains(&12345));
}

#[test]
fn set_bounds_accepts_valid_range() {
    let mut chunk = ChunkMetadata::new(1, "A".to_string(), "h".to_string());
    chunk.set_bounds(10, 20).expect("valid bounds should be accepted");
    assert_eq!(chunk.start_pos, 10);
    assert_eq!(chunk.end_pos, 20);
}

#[test]
fn set_bounds_rejects_inverted_and_empty_range() {
    let mut chunk = ChunkMetadata::new(1, "A".to_string(), "h".to_string());

    // start == end (empty) is rejected.
    let eq = chunk.set_bounds(5, 5);
    assert!(matches!(eq, Err(ChunkDetectorError::BoundaryDetectionFailed { .. })));

    // start > end (inverted) is rejected.
    let inv = chunk.set_bounds(20, 10);
    assert!(matches!(inv, Err(ChunkDetectorError::BoundaryDetectionFailed { .. })));

    // A rejected call must not mutate the chunk.
    assert_eq!(chunk.start_pos, 0);
    assert_eq!(chunk.end_pos, 0);
}

#[test]
fn test_detector_initialization() {
    let detector = ChunkDetector::new();

    assert_eq!(detector.chunk_count(), 0);
    assert!(!detector.detected_boundaries);
}

#[test]
fn test_is_chunk_map_start() {
    let detector = ChunkDetector::new();

    let tokens = vec![
        make_token("return"),
        make_token("("),
        make_token("{"),
        make_token("14"),
        make_token(":"),
        make_token("\"LoginView\""),
        make_token(","),
        make_token("68"),
        make_token(":"),
        make_token("\"SearchView\""),
        make_token("}"),
        make_token("["),
        make_token("A"),
        make_token("]"),
        make_token("||"),
        make_token("A"),
        make_token(")"),
        make_token("+"),
        make_token("\".chunk.\""),
        make_token("+"),
        make_token("{"),
        make_token("14"),
        make_token(":"),
        make_token("\"abc123\""),
        make_token(","),
        make_token("68"),
        make_token(":"),
        make_token("\"def456\""),
        make_token("}"),
        make_token("["),
        make_token("A"),
        make_token("]"),
    ];

    debug_assert!(tokens.len() >= 30, "test needs at least 30 tokens");
    assert!(detector.is_chunk_map_start(&tokens));
}

#[test]
fn test_extract_simple_object_literal() {
    let detector = ChunkDetector::new();

    let tokens = vec![
        make_token("{"),
        make_token("14"),
        make_token(":"),
        make_token("\"LoginView\""),
        make_token(","),
        make_token("68"),
        make_token(":"),
        make_token("\"SearchResultsView\""),
        make_token("}"),
    ];

    let result = detector.extract_object_literal(&tokens, 0).unwrap();

    assert_eq!(result.len(), 2);
    assert_eq!(result.get(&14), Some(&"LoginView".to_string()));
    assert_eq!(result.get(&68), Some(&"SearchResultsView".to_string()));
}

fn detect(code: &str) -> (ChunkDetector, Result<(), ChunkDetectorError>) {
    let tokens = crate::tokenizer::Tokenizer::new(code).tokenize().expect("tokenizes");
    let mut detector = ChunkDetector::new();
    let result = detector.detect_chunks(&tokens);
    (detector, result)
}

/// A webpack runtime chunk-URL function; the extra entries reach the
/// detector's minimum token count.
fn runtime(names: &str, hashes: &str) -> String {
    let names = format!("{names},2:\"pad\"");
    let hashes = format!("{hashes},2:\"def\"");
    format!("function u(e){{return({{{names}}}[e]||e)+\".chunk.\"+{{{hashes}}}[e]+\".js\"}}\n")
}

#[test]
fn rejects_chunk_names_that_leave_the_chunk_directory() {
    for name in ["../../escaped", "/tmp/escaped", "a/../../b", ""] {
        let code = runtime(&format!("1:\"{name}\""), "1:\"abc\"");
        let (_, result) = detect(&code);
        assert!(
            matches!(result, Err(ChunkDetectorError::UnsafeChunkFilename { chunk_id: 1, .. })),
            "{name:?}: {result:?}"
        );
    }
    let (_, result) = detect(&runtime("1:\"main\"", "1:\"../x\""));
    assert!(matches!(result, Err(ChunkDetectorError::UnsafeChunkFilename { .. })));
}

#[test]
fn duplicate_map_keys_keep_the_last_value_like_javascript() {
    let (detector, _) = detect(&runtime("1:\"a\",1:\"b\"", "1:\"abc\""));
    assert_eq!(detector.get_chunk(1).map(|c| c.name.as_str()), Some("b"));
}

#[test]
fn single_quoted_map_values_lose_their_quotes() {
    let (detector, _) = detect(&runtime("1:'main'", "1:'abc'"));
    assert_eq!(
        detector.get_chunk(1).map(|c| c.filename.as_str()),
        Some("main.chunk.abc.js")
    );
}

#[test]
fn large_maps_and_chunks_are_read_to_the_end() {
    let hashes = (1..3000).map(|i| format!("{i}:\"h{i}\"")).collect::<Vec<_>>().join(",");
    let body = "x=1;".repeat(30_000);
    let code = format!(
        "{}self.webpackChunkapp.push([[1],{{1:function(m){{{body}}}}}]);\n",
        runtime("1:\"main\"", &hashes)
    );
    let (detector, result) = detect(&code);
    result.expect("detects");
    assert_eq!(detector.chunk_count(), 2999);
    assert!(detector.get_chunk(1).is_some_and(|c| c.end_pos > c.start_pos));
}
