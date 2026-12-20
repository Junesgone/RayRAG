//! Parser configuration helpers — mirrors `common/parser_config_utils.py`
//! normalize_layout_recognizer (used by naive/one/manual/book/laws apps).

use crate::common::constants::ParseMethod;

/// Normalize a layout_recognize value (parser_config_utils.py:20-36).
///
/// Strings ending with `@mineru` / `@paddleocr` / `@opendataloader` /
/// `@monkeyocrv2` / `@mistral ocr` / `@somark` select the canonical
/// recognizer while the full original raw string stays as the parser model
/// name. Upstream keeps all provider-instance segments because downstream
/// `split_model_name` resolves the full composite name (see upstream
/// `test_parser_config_utils_mistral.py`). Anything else passes through
/// unchanged with a None model name.
pub fn normalize_layout_recognizer(raw: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(layout_recognizer_raw) = raw else {
        return (None, None);
    };
    let lowered = layout_recognizer_raw.to_lowercase();
    for (suffix, canonical) in [
        ("@monkeyocrv2", "MonkeyOCRv2"),
        ("@mineru", "MinerU"),
        ("@paddleocr", "PaddleOCR"),
        ("@opendataloader", "OpenDataLoader"),
        ("@somark", "SoMark"),
        ("@mistral ocr", "Mistral OCR"),
    ] {
        if lowered.ends_with(suffix) {
            return (
                Some(canonical.to_string()),
                Some(layout_recognizer_raw.to_string()),
            );
        }
    }
    (Some(layout_recognizer_raw.to_string()), None)
}

/// Resolve a boolean layout_recognize to the canonical name
/// (one.py:92-93 / naive.py): true → "DeepDOC", false → "Plain Text".
pub fn layout_recognizer_name(layout_recognizer: Option<String>) -> String {
    match layout_recognizer.as_deref() {
        Some("true") | Some("True") => "DeepDOC".to_string(),
        Some("false") | Some("False") => "Plain Text".to_string(),
        Some(other) => other.trim().to_lowercase(),
        // RayRAG defaults to Docling for new knowledge bases; an explicit
        // `true`/`false` still follows RAGFlow's boolean compatibility.
        None => "docling".to_string(),
    }
}

/// Resolve the RAGFlow `parse_method` argument implied by RayRAG's
/// `chunk_method` (upstream `parser_id`). Upstream's parser apps pass:
/// - `rag/app/manual.py` -> `"manual"`
/// - `rag/app/paper.py` -> `"paper"`
/// - every other app (`naive`, `book`, `laws`, `one`, …) keeps the parser's
///   default `"raw"`.
///
/// `pipeline` is selected by RAGFlow's flow `Parser` component rather than a
/// chunk method; callers that model that path pass [`ParseMethod::Pipeline`]
/// explicitly.
pub fn parse_method_for_chunk_method(chunk_method: &str) -> ParseMethod {
    match chunk_method.trim().to_ascii_lowercase().as_str() {
        "manual" => ParseMethod::Manual,
        "paper" => ParseMethod::Paper,
        _ => ParseMethod::Raw,
    }
}

/// MinerU-specific variant of [`parse_method_for_chunk_method`]: upstream
/// `rag/app/naive.py` sets `kwargs["parse_method"] = "naive"` only when the
/// dispatched parser is MinerU, so naive chunking receives the
/// `naive`/`manual`/`paper` media exclusion while the other external PDF
/// adapters keep `raw`.
pub fn mineru_parse_method_for_chunk_method(chunk_method: &str) -> ParseMethod {
    if chunk_method.trim().eq_ignore_ascii_case("naive") {
        ParseMethod::Naive
    } else {
        parse_method_for_chunk_method(chunk_method)
    }
}


