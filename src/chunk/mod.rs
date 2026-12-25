//! Chunking strategies — ported from RAGFlow's `rag/nlp/`.
//!
//! Splits parsed document text into embeddable chunks.

pub mod delim;
mod naive;
mod position;
pub mod sentence;
mod title;
mod token;
pub mod tokenizer;
pub use tokenizer::token_count;

pub use naive::{NaiveChunker, SingleChunker};
pub use title::TitleChunker;
pub use token::TokenChunker;

use crate::{Chunk, Document, ParserConfig, Result};
use std::collections::HashMap;
use uuid::Uuid;

/// Internal parser-to-chunker signal matching RAGFlow's `if pdf_parser` branch.
pub(crate) const RAGFLOW_POSITION_TAGS_METADATA: &str = "_rayrag_ragflow_position_tags";

/// Transient PDF outline metadata attached by pdf.rs (JSON array of
/// `{title, depth, page}`); consumed by TitleChunker and popped by the
/// chunk builder before persistence.
pub(crate) const OUTLINE_METADATA: &str = "__outline__";

/// Chunking strategy trait.
pub trait ChunkStrategy: Send + Sync {
    /// Split document content into chunks.
    fn chunk(&self, doc: &Document, config: &ParserConfig) -> Result<Vec<Chunk>>;
}

/// Get the default chunking strategy (naive token-based).
pub fn default_chunker() -> Box<dyn ChunkStrategy> {
    Box::new(NaiveChunker::new())
}

/// Select a chunking strategy from `config.chunk_method`
/// (naive | token | title | one | book | laws | manual | qa | tag | table |
/// presentation | resume; unknown methods fall back to naive).
pub fn chunker_for(config: &ParserConfig) -> Box<dyn ChunkStrategy> {
    let method = config.chunk_method.trim().to_ascii_lowercase();
    match method.as_str() {
        "token" => Box::new(TokenChunker::new()),
        "title" => Box::new(TitleChunker::new()),
        // RAGFlow rag/app/one.py: one file forms a single chunk.
        "one" => Box::new(SingleChunker::new()),
        "book" => Box::new(BookChunker::new()),
        "laws" => Box::new(LawsChunker::new()),
        "manual" => Box::new(ManualChunker::new()),
        "qa" => Box::new(QaChunker::new()),
        "tag" => Box::new(TagChunker::new()),
        "table" => Box::new(TableChunker::new()),
        "presentation" => Box::new(PresentationChunker::new()),
        "resume" => Box::new(ResumeChunker::new()),
        _ => Box::new(NaiveChunker::new()),
    }
}

/// Estimate token count using a simple heuristic:
/// ~4 characters per token for English, ~1.5 for CJK.
pub fn estimate_tokens(text: &str) -> usize {
    token_count(text)
}

/// Generate a chunk ID from document ID and position.
pub fn chunk_id(doc_id: &Uuid, position: usize) -> String {
    format!("{}_{}", doc_id, position)
}

/// Base chunk metadata: document metadata without transient parser keys.
fn base_metadata(doc: &Document) -> HashMap<String, String> {
    let mut metadata = doc.metadata.clone();
    metadata.remove(RAGFLOW_POSITION_TAGS_METADATA);
    metadata.remove("__resume__");
    metadata.insert("file_name".to_string(), doc.name.clone());
    metadata
}

fn build_domain_chunk(
    doc: &Document,
    position: usize,
    content: String,
    content_type: &str,
    metadata: HashMap<String, String>,
) -> Chunk {
    let token_count = token_count(&content);
    Chunk {
        id: chunk_id(&doc.id, position),
        content,
        content_type: content_type.to_string(),
        doc_id: doc.id,
        position,
        token_count,
        embedding: None,
        metadata,
    }
}

fn rich_chunk_metadata(
    doc: &Document,
    d: &crate::naive::ChunkDoc,
) -> HashMap<String, String> {
    let mut metadata = base_metadata(doc);
    metadata.insert("docnm_kwd".to_string(), d.docnm_kwd.clone());
    metadata.insert("title_tks".to_string(), d.title_tks.join(" "));
    metadata.insert("content_ltks".to_string(), d.content_ltks.join(" "));
    if let Some(page) = &d.page_num_int {
        metadata.insert(
            "page_num_int".to_string(),
            serde_json::to_string(page).unwrap_or_default(),
        );
    }
    if let Some(positions) = &d.position_int {
        metadata.insert(
            "position_int".to_string(),
            serde_json::to_string(positions).unwrap_or_default(),
        );
    }
    if let Some(tops) = &d.top_int {
        metadata.insert("top_int".to_string(), serde_json::to_string(tops).unwrap_or_default());
    }
    if let Some(doc_type) = &d.doc_type_kwd {
        metadata.insert("doc_type_kwd".to_string(), doc_type.clone());
    }
    metadata
}

/// `rag/app/table.py`: one chunk per data row from the extracted markdown
/// grid (xlsx/docx), a delimited grid for `.txt`, or CSV. Falls back to the
/// naive chunker for non-tabular inputs.
pub struct TableChunker;
impl TableChunker {
    pub fn new() -> Self {
        Self
    }
}
impl Default for TableChunker {
    fn default() -> Self {
        Self::new()
    }
}
impl ChunkStrategy for TableChunker {
    fn chunk(&self, doc: &Document, config: &ParserConfig) -> Result<Vec<Chunk>> {
        let lower = doc.name.to_ascii_lowercase();
        // Parsed Office/PDF/CSV content already carries markdown grids (the
        // CSV fast path converts to markdown through ExcelParser); prefer
        // those before treating the text as a raw delimited table.
        let mut grids = crate::table::markdown_grids(&doc.content);
        if grids.is_empty()
            && (lower.ends_with(".csv") || lower.ends_with(".txt") || lower.ends_with(".tsv"))
        {
            let delimiter = if lower.ends_with(".csv") {
                ','
            } else if doc.content.contains('\t') {
                '\t'
            } else {
                ','
            };
            grids.push(crate::table::delimited_grid(&doc.content, delimiter));
        }
        let lang = crate::resume::detect_language(&doc.content);
        let mut chunks = Vec::new();
        for grid in grids {
            if grid.len() < 2 {
                continue;
            }
            match crate::table::chunk_table(&doc.name, &grid, &[], lang, 0, usize::MAX) {
                Ok((docs, _headers, _count)) => {
                    for d in docs {
                        let metadata = rich_chunk_metadata(doc, &d);
                        let position = chunks.len();
                        chunks.push(build_domain_chunk(
                            doc,
                            position,
                            d.content_with_weight.clone(),
                            "text",
                            metadata,
                        ));
                    }
                }
                Err(error) => tracing::warn!(
                    document = %doc.name,
                    %error,
                    "table parser failed; falling back to naive chunking"
                ),
            }
        }
        if chunks.is_empty() {
            tracing::debug!(
                document = %doc.name,
                "table chunker found no tabular rows; falling back to naive chunking"
            );
            return NaiveChunker::new().chunk(doc, config);
        }
        Ok(chunks)
    }
}

/// `rag/app/presentation.py`: one chunk per slide with image doc_type and
/// page metadata, using the slide markers emitted by the PPT/PDF extraction.
/// Falls back to the naive chunker when no slide boundaries are present.
pub struct PresentationChunker;
impl PresentationChunker {
    pub fn new() -> Self {
        Self
    }
}
impl Default for PresentationChunker {
    fn default() -> Self {
        Self::new()
    }
}
impl ChunkStrategy for PresentationChunker {
    fn chunk(&self, doc: &Document, config: &ParserConfig) -> Result<Vec<Chunk>> {
        let has_slide_markers =
            doc.content.contains("<!-- Slide ") || doc.content.contains('\u{000c}');
        if !has_slide_markers {
            tracing::debug!(
                document = %doc.name,
                "presentation chunker found no slide boundaries; falling back to naive chunking"
            );
            return NaiveChunker::new().chunk(doc, config);
        }
        let slides = crate::presentation::split_slides_numbered(&doc.content);
        if slides.is_empty() {
            tracing::debug!(
                document = %doc.name,
                "presentation chunker produced no slides; falling back to naive chunking"
            );
            return NaiveChunker::new().chunk(doc, config);
        }
        let mut chunks = Vec::new();
        for (page, slide) in slides {
            let mut metadata = base_metadata(doc);
            metadata.insert("doc_type_kwd".to_string(), "image".to_string());
            metadata.insert("page_num_int".to_string(), format!("[{page}]"));
            metadata.insert("top_int".to_string(), "[0]".to_string());
            metadata.insert(
                "position_int".to_string(),
                format!("[[{page},0,0,0,0]]"),
            );
            chunks.push(build_domain_chunk(
                doc,
                chunks.len(),
                slide,
                "image",
                metadata,
            ));
        }
        Ok(chunks)
    }
}

/// `rag/app/qa.py`: one chunk per Q&A pair for txt/csv/markdown inputs.
/// Falls back to the naive chunker for binary-extracted formats.
pub struct QaChunker;
impl QaChunker {
    pub fn new() -> Self {
        Self
    }
}
impl Default for QaChunker {
    fn default() -> Self {
        Self::new()
    }
}
impl ChunkStrategy for QaChunker {
    fn chunk(&self, doc: &Document, config: &ParserConfig) -> Result<Vec<Chunk>> {
        let lower = doc.name.to_ascii_lowercase();
        let text_like = [".txt", ".csv", ".md", ".markdown", ".mdx"]
            .iter()
            .any(|ext| lower.ends_with(ext));
        if !text_like {
            tracing::debug!(
                document = %doc.name,
                "QA chunker only parses text formats; falling back to naive chunking"
            );
            return NaiveChunker::new().chunk(doc, config);
        }
        match crate::qa::parse_qa_file(&doc.name, &doc.content) {
            Ok(pairs) if !pairs.is_empty() => {
                let mut chunks = Vec::new();
                for (content, ltks, row_num) in pairs {
                    let mut metadata = base_metadata(doc);
                    metadata.insert("docnm_kwd".to_string(), doc.name.clone());
                    metadata.insert("content_ltks".to_string(), ltks.join(" "));
                    metadata.insert("row_num".to_string(), row_num.to_string());
                    let position = chunks.len();
                    chunks.push(build_domain_chunk(
                        doc,
                        position,
                        content,
                        "text",
                        metadata,
                    ));
                }
                Ok(chunks)
            }
            Ok(_) => {
                tracing::debug!(
                    document = %doc.name,
                    "QA parser produced no pairs; falling back to naive chunking"
                );
                NaiveChunker::new().chunk(doc, config)
            }
            Err(error) => {
                tracing::warn!(document = %doc.name, %error, "QA parser failed; falling back to naive chunking");
                NaiveChunker::new().chunk(doc, config)
            }
        }
    }
}

/// `rag/app/tag.py`: one chunk per content/tag pair for txt/csv inputs.
pub struct TagChunker;
impl TagChunker {
    pub fn new() -> Self {
        Self
    }
}
impl Default for TagChunker {
    fn default() -> Self {
        Self::new()
    }
}
impl ChunkStrategy for TagChunker {
    fn chunk(&self, doc: &Document, config: &ParserConfig) -> Result<Vec<Chunk>> {
        let lower = doc.name.to_ascii_lowercase();
        if !(lower.ends_with(".txt") || lower.ends_with(".csv")) {
            tracing::debug!(
                document = %doc.name,
                "tag chunker only parses txt/csv; falling back to naive chunking"
            );
            return NaiveChunker::new().chunk(doc, config);
        }
        match crate::tag::parse_tag_file(&doc.name, &doc.content) {
            Ok(pairs) if !pairs.is_empty() => {
                let mut chunks = Vec::new();
                for pair in pairs {
                    let mut metadata = base_metadata(doc);
                    metadata.insert("docnm_kwd".to_string(), doc.name.clone());
                    metadata.insert("tag_kwd".to_string(), pair.tags.join(","));
                    metadata.insert("row_num".to_string(), pair.row_num.to_string());
                    let position = chunks.len();
                    chunks.push(build_domain_chunk(
                        doc,
                        position,
                        pair.content,
                        "text",
                        metadata,
                    ));
                }
                Ok(chunks)
            }
            Ok(_) => {
                tracing::debug!(
                    document = %doc.name,
                    "tag parser produced no pairs; falling back to naive chunking"
                );
                NaiveChunker::new().chunk(doc, config)
            }
            Err(error) => {
                tracing::warn!(document = %doc.name, %error, "tag parser failed; falling back to naive chunking");
                NaiveChunker::new().chunk(doc, config)
            }
        }
    }
}

/// `rag/app/book.py`: hierarchical section merge for txt-family inputs.
pub struct BookChunker;
impl BookChunker {
    pub fn new() -> Self {
        Self
    }
}
impl Default for BookChunker {
    fn default() -> Self {
        Self::new()
    }
}
impl ChunkStrategy for BookChunker {
    fn chunk(&self, doc: &Document, config: &ParserConfig) -> Result<Vec<Chunk>> {
        if !doc.name.to_ascii_lowercase().ends_with(".txt") {
            tracing::debug!(
                document = %doc.name,
                "book chunker only parses .txt; falling back to naive chunking"
            );
            return NaiveChunker::new().chunk(doc, config);
        }
        match crate::book::parse_book_text(&doc.name, &doc.content, config.chunk_token_num) {
            Ok(parts) if !parts.is_empty() => {
                let mut chunks = Vec::new();
                for part in parts {
                    if part.trim().is_empty() {
                        continue;
                    }
                    let mut metadata = base_metadata(doc);
                    metadata.insert("docnm_kwd".to_string(), doc.name.clone());
                    let position = chunks.len();
                    chunks.push(build_domain_chunk(
                        doc,
                        position,
                        part,
                        "text",
                        metadata,
                    ));
                }
                if chunks.is_empty() {
                    tracing::debug!(
                        document = %doc.name,
                        "book parser produced no chunks; falling back to naive chunking"
                    );
                    return NaiveChunker::new().chunk(doc, config);
                }
                Ok(chunks)
            }
            Ok(_) => {
                tracing::debug!(
                    document = %doc.name,
                    "book parser produced no chunks; falling back to naive chunking"
                );
                NaiveChunker::new().chunk(doc, config)
            }
            Err(error) => {
                tracing::warn!(document = %doc.name, %error, "book parser failed; falling back to naive chunking");
                NaiveChunker::new().chunk(doc, config)
            }
        }
    }
}

/// `rag/app/laws.py`: tree merge for txt/markdown regulation inputs.
pub struct LawsChunker;
impl LawsChunker {
    pub fn new() -> Self {
        Self
    }
}
impl Default for LawsChunker {
    fn default() -> Self {
        Self::new()
    }
}
impl ChunkStrategy for LawsChunker {
    fn chunk(&self, doc: &Document, config: &ParserConfig) -> Result<Vec<Chunk>> {
        let lower = doc.name.to_ascii_lowercase();
        let supported = lower.ends_with(".txt")
            || lower.ends_with(".md")
            || lower.ends_with(".markdown")
            || lower.ends_with(".mdx");
        if !supported {
            tracing::debug!(
                document = %doc.name,
                "laws chunker only parses text formats; falling back to naive chunking"
            );
            return NaiveChunker::new().chunk(doc, config);
        }
        match crate::laws::parse_laws_text(&doc.name, &doc.content, 3) {
            Ok(parts) if !parts.is_empty() => {
                let mut chunks = Vec::new();
                for part in parts {
                    if part.trim().is_empty() {
                        continue;
                    }
                    let mut metadata = base_metadata(doc);
                    metadata.insert("docnm_kwd".to_string(), doc.name.clone());
                    let position = chunks.len();
                    chunks.push(build_domain_chunk(
                        doc,
                        position,
                        part,
                        "text",
                        metadata,
                    ));
                }
                if chunks.is_empty() {
                    tracing::debug!(
                        document = %doc.name,
                        "laws parser produced no chunks; falling back to naive chunking"
                    );
                    return NaiveChunker::new().chunk(doc, config);
                }
                Ok(chunks)
            }
            Ok(_) => {
                tracing::debug!(
                    document = %doc.name,
                    "laws parser produced no chunks; falling back to naive chunking"
                );
                NaiveChunker::new().chunk(doc, config)
            }
            Err(error) => {
                tracing::warn!(document = %doc.name, %error, "laws parser failed; falling back to naive chunking");
                NaiveChunker::new().chunk(doc, config)
            }
        }
    }
}

/// `rag/app/manual.py`: section level detection + token-count merge loop.
pub struct ManualChunker;
impl ManualChunker {
    pub fn new() -> Self {
        Self
    }
}
impl Default for ManualChunker {
    fn default() -> Self {
        Self::new()
    }
}
impl ChunkStrategy for ManualChunker {
    fn chunk(&self, doc: &Document, config: &ParserConfig) -> Result<Vec<Chunk>> {
        let sections: Vec<crate::manual::Section3> = doc
            .content
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .filter_map(|line| {
                let layout = if crate::paper::not_title(line) {
                    "text"
                } else {
                    "title"
                };
                crate::manual::normalize_section(
                    line.to_string(),
                    Some(layout.to_string()),
                    Vec::new(),
                )
                .ok()
            })
            .collect();
        if sections.is_empty() {
            return NaiveChunker::new().chunk(doc, config);
        }
        let (most_level, levels) = crate::manual::section_levels(&sections, &[], true);
        let ids = crate::manual::sec_ids(&levels, most_level);
        let merged = crate::manual::merge_chunks(&sections, &ids, 32, 1024);
        let mut chunks = Vec::new();
        for text in merged {
            if text.trim().is_empty() {
                continue;
            }
            let mut metadata = base_metadata(doc);
            metadata.insert("docnm_kwd".to_string(), doc.name.clone());
            let position = chunks.len();
            chunks.push(build_domain_chunk(
                doc,
                position,
                text,
                "text",
                metadata,
            ));
        }
        if chunks.is_empty() {
            return NaiveChunker::new().chunk(doc, config);
        }
        Ok(chunks)
    }
}

/// `rag/app/resume.py`: regex fallback + structured field chunks. Consumes
/// the transient `__resume__` JSON written by the pipeline's LLM extraction.
pub struct ResumeChunker;
impl ResumeChunker {
    pub fn new() -> Self {
        Self
    }
}
impl Default for ResumeChunker {
    fn default() -> Self {
        Self::new()
    }
}
impl ChunkStrategy for ResumeChunker {
    fn chunk(&self, doc: &Document, config: &ParserConfig) -> Result<Vec<Chunk>> {
        let lang = crate::resume::detect_language(&doc.content);
        let mut resume = match doc.metadata.get("__resume__") {
            Some(json) => match serde_json::from_str::<serde_json::Value>(json) {
                Ok(value) => value,
                Err(error) => {
                    tracing::warn!(
                        document = %doc.name,
                        %error,
                        "Resume LLM metadata is not valid JSON; falling back to deterministic regex extraction"
                    );
                    crate::resume::parse_with_regex(&doc.content, lang)
                }
            },
            None => crate::resume::parse_with_regex(&doc.content, lang),
        };
        let lines: Vec<String> = doc
            .content
            .split('\n')
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
        crate::resume::postprocess_resume(&mut resume, &lines, lang);
        let rich_chunks = crate::resume::build_chunk_document(&doc.name, &resume, lang);
        let mut chunks = Vec::new();
        for rc in rich_chunks {
            if rc.content_with_weight.trim().is_empty() {
                continue;
            }
            let mut metadata = base_metadata(doc);
            for (key, value) in &rc.fields {
                let text = match value {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                metadata.insert(key.clone(), text);
            }
            metadata.insert("docnm_kwd".to_string(), rc.docnm_kwd.clone());
            metadata.insert("title_tks".to_string(), rc.title_tks.join(" "));
            metadata.insert("content_ltks".to_string(), rc.content_ltks.join(" "));
            metadata.insert(
                "page_num_int".to_string(),
                serde_json::to_string(&rc.page_num_int).unwrap_or_default(),
            );
            metadata.insert(
                "position_int".to_string(),
                serde_json::to_string(&rc.position_int).unwrap_or_default(),
            );
            metadata.insert(
                "top_int".to_string(),
                serde_json::to_string(&rc.top_int).unwrap_or_default(),
            );
            let position = chunks.len();
            chunks.push(build_domain_chunk(
                doc,
                position,
                rc.content_with_weight,
                "text",
                metadata,
            ));
        }
        if chunks.is_empty() {
            tracing::debug!(
                document = %doc.name,
                "resume chunker produced no structured chunks; falling back to naive chunking"
            );
            return NaiveChunker::new().chunk(doc, config);
        }
        Ok(chunks)
    }
}


