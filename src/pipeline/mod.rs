//! Parsing pipeline — orchestration of parse → chunk → embed → store.
//!
//! Ported from RAGFlow's `rag/app/naive.py` `chunk()` function.
//! This is the main entry point for document processing.

use crate::chunk::{self, ChunkStrategy};
use crate::common::constants::ParseMethod;
use crate::embed::Embedder;
use crate::parser;
use crate::parser::Parse;
use crate::store::ZvecStore;
use crate::{Chunk, ParserConfig, Result};

/// `rag/flow` component data contracts — ProcessBase output map, the
/// chunker/extractor/tokenizer upstream payload schema (+ `_check_payloads`),
/// the pipeline progress trace, and the REST chunk contract (`ChunkDoc`).
pub mod flow;

/// v0.27.2 Go backend built-in ingestion pipeline registry.
pub mod builtin;

struct SharedEmbedderAdapter(crate::embed::SharedEmbedder);

#[async_trait::async_trait]
impl Embedder for SharedEmbedderAdapter {
    async fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        self.0.embed(texts).await
    }
}

/// One executed stage of a parse run, reported for the ingestion log
/// (`api/apps/services/dataset_api_service.py::get_ingestion_log` serves the
/// `PipelineOperationLog` row whose `dsl` carries one component per executed
/// step, and `pages/dataflow-result` rebuilds its timeline from that DSL).
///
/// RayRAG's parsing is a fixed sequence rather than a canvas, so the timeline is
/// synthesized from the stages this run actually executed together with their
/// measured elapsed time and the outputs they produced.
#[derive(Debug, Clone, PartialEq)]
pub struct StageReport {
    /// Component key inside the synthesized DSL (`parser`, `tokenChunker`, …).
    pub id: &'static str,
    /// RAGFlow component name (`Parser`, `TokenChunker`, …).
    pub component: &'static str,
    /// Timeline title (`graph.nodes[].data.name` upstream).
    pub title: &'static str,
    /// Wall-clock time of the stage in seconds.
    pub elapsed_seconds: f64,
    /// `obj.params.outputs`-shaped payload for the dataflow-result right panel.
    pub outputs: serde_json::Value,
}

/// Result of one parse run: the chunks plus the executed stages.
#[derive(Debug, Clone, PartialEq)]
pub struct PipelineReport {
    pub stages: Vec<StageReport>,
}

impl PipelineReport {
    /// The `_elapsed_time` of a stage, defaulting to zero like upstream's
    /// `node.params?.outputs?._elapsed_time?.value || 0`.
    pub fn stage(&self, id: &str) -> Option<&StageReport> {
        self.stages.iter().find(|stage| stage.id == id)
    }

    /// Total wall-clock time of every reported stage.
    pub fn total_seconds(&self) -> f64 {
        self.stages.iter().map(|stage| stage.elapsed_seconds).sum()
    }
}

/// Preview bounds for the ingestion-log `StageReport.outputs` embedded in the
/// dataflow-result DSL. The log is a status/UI record, not a second copy of
/// the parsed document: the parser text and chunk contents are stored as
/// bounded previews while the counts and status fields stay exact.
pub const STAGE_TEXT_PREVIEW_BYTES: usize = 64 * 1024;
pub const STAGE_CHUNK_CONTENT_PREVIEW_BYTES: usize = 4 * 1024;
pub const STAGE_CHUNK_PREVIEW_COUNT: usize = 20;

/// UTF-8-safe preview of at most `max_bytes` bytes and whether `text` was
/// truncated. Reuses the character-boundary-safe prefix helper so multi-byte
/// text (Chinese, emoji, …) can never panic or be split mid-character.
pub(crate) fn preview_text(text: &str, max_bytes: usize) -> (&str, bool) {
    let preview = head_context(text, max_bytes);
    (preview, preview.len() < text.len())
}

/// The full RayRAG parsing pipeline.
pub struct Pipeline {
    config: ParserConfig,
    /// 0-based half-open PDF parse range `[from_page, to_page)` matching
    /// RAGFlow task `from_page`/`to_page`; `MAXIMUM_PAGE_NUMBER` is whole doc.
    page_range: (usize, usize),
    /// Explicit RAGFlow `parse_method` override for the external PDF adapters.
    /// `None` derives the value from `config.chunk_method`.
    parse_method: Option<ParseMethod>,
    chunker: Box<dyn ChunkStrategy>,
    embedder: Option<Box<dyn Embedder>>,
    store: Option<ZvecStore>,
    ocr: Option<crate::ocr::OcrClient>,
    opendataloader: Option<crate::parser::opendataloader::OpenDataLoaderClient>,
    docling: Option<crate::parser::docling::DoclingClient>,
    oxr: Option<crate::parser::oxr::OxrClient>,
    mineru: Option<crate::parser::mineru::MinerUClient>,
    somark: Option<crate::parser::somark::SoMarkClient>,
    monkeyocrv2: Option<crate::parser::monkeyocrv2::MonkeyOcrV2Client>,
    mistral_ocr: Option<crate::parser::mistral_ocr::MistralOcrClient>,
    stt: Option<crate::audio::AsrClient>,
    vision: Option<crate::vision::VisionClient>,
    vision_config_error: Option<String>,
    /// Optional chat model for LLM-backed resume extraction (`resume` mode).
    /// When absent or failing, the deterministic regex path is used.
    llm: Option<crate::llm::LlmClient>,
}

/// Domain parser wrapper comments (e.g. `<!--PAPER_START-->`) are pipeline
/// bookkeeping and must never appear in user-visible chunk content.
fn strip_domain_markers(content: &str) -> String {
    let mut text = content.to_string();
    for marker in [
        "<!--EMAIL_START-->",
        "<!--EMAIL_END-->",
        "<!--EMAIL_ATTACHMENTS-->",
        "<!--PAPER_START-->",
        "<!--PAPER_END-->",
        "<!--LAWS_START-->",
        "<!--LAWS_END-->",
        "<!--BOOK_START-->",
        "<!--BOOK_END-->",
        "<!--TAG_START-->",
        "<!--TAG_END-->",
        "<!--QA_START-->",
        "<!--QA_END-->",
        "<!--PRESENTATION_START-->",
        "<!--PRESENTATION_END-->",
    ] {
        if text.contains(marker) {
            text = text.replace(marker, "");
        }
    }
    text
}

impl Pipeline {
    /// Create a new pipeline, selecting the chunking strategy from
    /// `config.chunk_method` (naive | token | title).
    pub fn new(config: ParserConfig) -> Self {
        Self {
            chunker: chunk::chunker_for(&config),
            config,
            page_range: (0, crate::common::constants::MAXIMUM_PAGE_NUMBER as usize),
            parse_method: None,
            embedder: None,
            store: None,
            ocr: None,
            opendataloader: None,
            docling: None,
            oxr: None,
            mineru: None,
            somark: None,
            monkeyocrv2: None,
            mistral_ocr: None,
            stt: None,
            vision: None,
            vision_config_error: None,
            llm: None,
        }
    }

    /// Set a custom chunking strategy.
    pub fn with_chunker(mut self, chunker: Box<dyn ChunkStrategy>) -> Self {
        self.chunker = chunker;
        self
    }

    /// Restrict page-addressed PDF providers (MinerU, Mistral OCR) to the
    /// 0-based, half-open page range `[from_page, to_page)`, mirroring
    /// RAGFlow's task `from_page`/`to_page` values. The default reads the
    /// whole document; pass `MAXIMUM_PAGE_NUMBER` as the exclusive end for an
    /// open-ended range. Position tags emitted by providers are moved back to
    /// document-global page numbers.
    pub fn with_page_range(mut self, from_page: usize, to_page: usize) -> Self {
        self.page_range = (from_page, to_page);
        self
    }

    /// Override the RAGFlow `parse_method` passed to the external PDF
    /// adapters (Docling / MinerU / Mistral OCR / SoMark / OpenDataLoader).
    /// By default it follows `config.chunk_method`: `manual` -> `manual`,
    /// `paper` -> `paper`, MinerU with `naive` -> `naive`, otherwise `raw`.
    /// Pass [`ParseMethod::Pipeline`] for the flow `Parser` contract.
    pub fn with_parse_method(mut self, parse_method: ParseMethod) -> Self {
        self.parse_method = Some(parse_method);
        self
    }

    /// Set an embedder for generating embeddings.
    pub fn with_embedder(mut self, embedder: Box<dyn Embedder>) -> Self {
        self.embedder = Some(embedder);
        self
    }

    /// Set a shared runtime embedder without introducing a second model instance.
    pub fn with_shared_embedder(mut self, embedder: crate::embed::SharedEmbedder) -> Self {
        self.embedder = Some(Box::new(SharedEmbedderAdapter(embedder)));
        self
    }

    /// Set a zvec store for persisting chunks.
    pub fn with_store(mut self, store: ZvecStore) -> Self {
        self.store = Some(store);
        self
    }

    /// Set an OCR provider used when `layout_recognize` selects PaddleOCR.
    pub fn with_ocr_client(mut self, ocr: crate::ocr::OcrClient) -> Self {
        self.ocr = Some(ocr);
        self
    }

    /// Resolve the optional Linux/Docker OCR provider from environment.
    pub fn with_ocr_from_env(mut self) -> Result<Self> {
        self.ocr = crate::ocr::OcrClient::from_env()?;
        Ok(self)
    }

    /// Set the remote PDF provider used by an OpenDataLoader layout selector.
    pub fn with_opendataloader_client(
        mut self,
        client: crate::parser::opendataloader::OpenDataLoaderClient,
    ) -> Self {
        self.opendataloader = Some(client);
        self
    }

    /// Resolve the optional OpenDataLoader PDF provider from environment.
    pub fn with_opendataloader_from_env(mut self) -> Result<Self> {
        self.opendataloader = crate::parser::opendataloader::OpenDataLoaderClient::from_env()?;
        Ok(self)
    }

    /// Set the remote Docling provider used by a Docling layout selector.
    pub fn with_docling_client(mut self, client: crate::parser::docling::DoclingClient) -> Self {
        self.docling = Some(client);
        self
    }

    /// Resolve the optional Docling service from environment.
    pub fn with_docling_from_env(mut self) -> Result<Self> {
        self.docling = crate::parser::docling::DoclingClient::from_env()?;
        Ok(self)
    }

    /// Set the remote OXR provider used by an OXR layout selector.
    pub fn with_oxr_client(mut self, client: crate::parser::oxr::OxrClient) -> Self {
        self.oxr = Some(client);
        self
    }

    /// Resolve the optional OXR service from environment.
    pub fn with_oxr_from_env(mut self) -> Result<Self> {
        self.oxr = crate::parser::oxr::OxrClient::from_env()?;
        Ok(self)
    }

    /// Set the remote PDF provider used by a MinerU layout selector.
    pub fn with_mineru_client(mut self, client: crate::parser::mineru::MinerUClient) -> Self {
        self.mineru = Some(client);
        self
    }

    /// Resolve the optional MinerU PDF provider from environment.
    pub fn with_mineru_from_env(mut self) -> Result<Self> {
        self.mineru = crate::parser::mineru::MinerUClient::from_env()?;
        Ok(self)
    }

    /// Set the remote PDF provider used by a SoMark layout selector.
    pub fn with_somark_client(mut self, client: crate::parser::somark::SoMarkClient) -> Self {
        self.somark = Some(client);
        self
    }

    /// Resolve the optional SoMark PDF provider from environment.
    pub fn with_somark_from_env(mut self) -> Result<Self> {
        self.somark = crate::parser::somark::SoMarkClient::from_env()?;
        Ok(self)
    }

    /// Set the remote PDF provider used by a MonkeyOCRv2 layout selector.
    pub fn with_monkeyocrv2_client(
        mut self,
        client: crate::parser::monkeyocrv2::MonkeyOcrV2Client,
    ) -> Self {
        self.monkeyocrv2 = Some(client);
        self
    }

    /// Resolve the optional MonkeyOCRv2 PDF provider from environment.
    pub fn with_monkeyocrv2_from_env(mut self) -> Result<Self> {
        self.monkeyocrv2 = crate::parser::monkeyocrv2::MonkeyOcrV2Client::from_env()?;
        Ok(self)
    }

    /// Set the remote PDF provider used by a Mistral OCR layout selector.
    pub fn with_mistral_ocr_client(
        mut self,
        client: crate::parser::mistral_ocr::MistralOcrClient,
    ) -> Self {
        self.mistral_ocr = Some(client);
        self
    }

    /// Resolve the optional Mistral OCR PDF provider from environment.
    pub fn with_mistral_ocr_from_env(mut self) -> Result<Self> {
        self.mistral_ocr = crate::parser::mistral_ocr::MistralOcrClient::from_env()?;
        Ok(self)
    }

    /// Resolve the optional ASR (speech-to-text) client from environment.
    pub fn with_asr_from_env(mut self) -> Result<Self> {
        self.stt = crate::audio::asr_from_env()?;
        Ok(self)
    }

    /// Attach an OpenAI-compatible vision (image-to-text) client for raster
    /// image parsing — mirrors RAGFlow `picture.py` / `naive.py` resolving the
    /// tenant default IMAGE2TEXT model and handing it to `VisionFigureParser`.
    pub fn with_vision_client(mut self, vision: crate::vision::VisionClient) -> Self {
        self.vision = Some(vision);
        self.vision_config_error = None;
        self
    }

    pub(crate) fn with_vision_config_error(mut self, error: String) -> Self {
        self.vision_config_error = Some(error);
        self
    }

    /// Attach a chat model for the `resume` domain parser's LLM extraction
    /// subtasks. Failures are logged and fall back to regex extraction.
    pub fn with_llm_client(mut self, llm: crate::llm::LlmClient) -> Self {
        self.llm = Some(llm);
        self
    }

    /// True when the selected domain chunker consumes raw text for this file
    /// extension (book/laws/qa/tag chunkers call the rich module directly), so
    /// the pipeline must not organize the content a second time.
    fn domain_parser_handles_raw_text(method: &str, name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        match method {
            "book" => lower.ends_with(".txt"),
            "laws" => [".txt", ".md", ".markdown", ".mdx"]
                .iter()
                .any(|ext| lower.ends_with(ext)),
            "qa" => [".txt", ".csv", ".md", ".markdown", ".mdx"]
                .iter()
                .any(|ext| lower.ends_with(ext)),
            "tag" => lower.ends_with(".txt") || lower.ends_with(".csv"),
            _ => false,
        }
    }

    /// Resolve all optional HTTP-backed document providers from environment.
    pub fn with_document_parsers_from_env(self) -> Result<Self> {
        self.with_ocr_from_env()?
            .with_opendataloader_from_env()?
            .with_docling_from_env()?
            .with_oxr_from_env()?
            .with_mineru_from_env()?
            .with_somark_from_env()?
            .with_monkeyocrv2_from_env()?
            .with_mistral_ocr_from_env()?
            .with_asr_from_env()
    }

    /// Run the full pipeline on a file: parse → chunk → embed → store.
    pub async fn process(&self, file_path: &str) -> Result<Vec<Chunk>> {
        Ok(self.process_with_report(file_path).await?.0)
    }

    /// `process` plus the per-stage report the ingestion log stores.
    pub async fn process_with_report(
        &self,
        file_path: &str,
    ) -> Result<(Vec<Chunk>, PipelineReport)> {
        let mut stages: Vec<StageReport> = Vec::new();
        let name = std::path::Path::new(file_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(file_path);

        // 1. Detect MIME type and parse
        let mime = parser::mime_from_extension(name).ok_or_else(|| {
            let extension = std::path::Path::new(name)
                .extension()
                .and_then(|value| value.to_str())
                .unwrap_or("");
            let hint = match extension.to_ascii_lowercase().as_str() {
                "doc" => "Open the file in Word, WPS or LibreOffice and save it as DOCX (.docx), then upload it again. 旧版 Word 请另存为 DOCX 后重新上传。",
                "xls" => "Open the file in Excel, WPS or LibreOffice and save it as XLSX (.xlsx), then upload it again. 旧版 Excel 请另存为 XLSX 后重新上传。",
                "ppt" => "Open the file in PowerPoint, WPS or LibreOffice and save it as PPTX (.pptx), then upload it again. 旧版演示文稿请另存为 PPTX 后重新上传。",
                "" => "The file has no extension, so its format cannot be detected. Add the correct extension (for example .pdf, .docx, .md or .txt) and upload it again. 文件没有扩展名，无法识别格式，请补全扩展名后重新上传。",
                _ => "Convert the file to a supported format such as PDF, DOCX, XLSX, PPTX, MD or TXT, then upload it again. 请转换为支持的文档格式后重新上传。",
            };
            anyhow::anyhow!("Unsupported file type: {name}. {hint}")
        })?;

        let data = std::fs::read(file_path)?;
        let parse_started = std::time::Instant::now();
        let mut doc = self.parse_document(name, mime, &data).await.map_err(|error| {
            match mime {
                "application/pdf" => anyhow::anyhow!(
                    "Cannot parse {name}: {error}. Open the PDF to check for damage or password protection, export an unencrypted PDF and upload it again. If an OCR layout is selected, check its client URL, credentials and model configuration. PDF 解析失败，请检查文件是否损坏或加密，重新导出后上传；使用 OCR 时请检查解析客户端地址、密钥和模型配置。"
                ),
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
                | "application/vnd.ms-excel"
                | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                | "application/vnd.openxmlformats-officedocument.presentationml.presentation" => anyhow::anyhow!(
                    "Cannot parse {name}: {error}. Open the document in Office or LibreOffice, repair it if necessary, save an unencrypted DOCX/XLSX/PPTX file and upload it again. Office 文档解析失败，请修复文件并另存为未加密的 DOCX/XLSX/PPTX 后重新上传。"
                ),
                _ => error,
            }
        })?;
        if doc.content.trim().is_empty() {
            anyhow::bail!(
                "No text extracted from {name}. For a scanned PDF, select and configure an OCR document layout backend (for example PaddleOCR) with a reachable API URL and valid credentials; the built-in PDF parser reads the text layer only. For other documents check whether the file is empty, damaged or encrypted. 未提取到内容：扫描 PDF 请配置 OCR 解析客户端，其他文档请检查是否为空、损坏或加密。"
            );
        }
        // Domain parsers organize extracted text, never compressed PDF/Office bytes.
        let method = self.config.chunk_method.trim().to_ascii_lowercase();
        // book/laws/qa/tag chunkers parse the uploaded text formats themselves;
        // pass the raw decoded file so MIME parsers (e.g. CSV -> markdown
        // table) do not change the delimiters those rich modules expect.
        if Self::domain_parser_handles_raw_text(&method, name) {
            match crate::parser::txt::decode_text(&data) {
                Ok(text) => doc.content = text,
                Err(error) => tracing::warn!(
                    document = %name,
                    %error,
                    "Cannot decode raw text for the domain chunker; keeping extracted text"
                ),
            }
        }
        let domain_method = matches!(
            method.as_str(),
            "paper"
                | "book"
                | "laws"
                | "table"
                | "qa"
                | "tag"
                | "presentation"
                | "resume"
                | "email"
        );
        // `.eml` was already decoded by EmailParser in parse_document.
        let email_already_parsed = method == "email" && mime == "message/rfc822";
        if domain_method
            && !email_already_parsed
            && !crate::ocr::supports_ocr(mime)
            && !mime.starts_with("audio/")
        {
            if Self::domain_parser_handles_raw_text(&method, name) {
                // The selected domain chunker parses raw text with the rich
                // module itself; running the regex organizer first would hand
                // it its own formatted output (double parse + marker leakage).
                tracing::debug!(
                    document = %name,
                    method = %method,
                    "Domain chunker parses raw text; skipping pre-chunk parser"
                );
            } else if let Some(domain_parser) = crate::app_parsers::parser_for_method(&method) {
                let organized = domain_parser
                    .parse(name, doc.content.as_bytes())
                    .map_err(|error| {
                        anyhow::anyhow!("Domain parser {method} failed for {name}: {error}")
                    })?;
                tracing::debug!(document = %name, method = %method, "Applied domain parser");
                doc.content = organized.content;
            }
        }
        // Resume LLM extraction (rag/app/resume.py parse_with_llm): run the
        // four parallel subtasks through the configured chat model and attach
        // the structured JSON for the resume chunker. Explicit warn log on
        // failure keeps the deterministic regex fallback observable.
        if method == "resume" {
            if let Some(llm) = &self.llm {
                let lang = crate::resume::detect_language(&doc.content);
                match crate::resume::parse_resume_with_llm(llm, &doc.content, lang).await {
                    Some(resume) => match serde_json::to_string(&resume) {
                        Ok(json) => {
                            tracing::info!(document = %name, "Resume LLM extraction succeeded");
                            doc.metadata.insert("__resume__".to_string(), json);
                        }
                        Err(error) => tracing::warn!(
                            document = %name,
                            %error,
                            "Resume LLM result serialization failed; falling back to regex extraction"
                        ),
                    },
                    None => tracing::warn!(
                        document = %name,
                        "Resume LLM extraction failed for all subtasks; falling back to deterministic regex extraction"
                    ),
                }
            } else {
                tracing::debug!(
                    document = %name,
                    "resume mode without a configured LLM client; using deterministic regex extraction"
                );
            }
        }
        tracing::info!("Parsed: {} ({} bytes)", doc.name, doc.size);
        let (parser_preview, parser_truncated) =
            preview_text(&doc.content, STAGE_TEXT_PREVIEW_BYTES);
        let parser_text_bytes = doc.content.len();
        stages.push(StageReport {
            id: "parser",
            component: "Parser",
            title: "Parser",
            elapsed_seconds: parse_started.elapsed().as_secs_f64(),
            outputs: serde_json::json!({
                "output_format": {"type": "string", "value": "text"},
                "text": {
                    "type": "string",
                    "value": parser_preview,
                    "truncated": parser_truncated,
                    "original_bytes": parser_text_bytes
                },
                "_elapsed_time": {
                    "type": "number",
                    "value": parse_started.elapsed().as_secs_f64()
                }
            }),
        });

        // 2. Chunk
        let chunk_started = std::time::Instant::now();
        let mut chunks = self.chunker.chunk(&doc, &self.config)?;
        tracing::info!("Chunked: {} chunks", chunks.len());
        let chunk_preview_count = chunks.len().min(STAGE_CHUNK_PREVIEW_COUNT);
        let mut chunk_content_truncated = false;
        let chunk_previews: Vec<serde_json::Value> = chunks
            .iter()
            .take(chunk_preview_count)
            .map(|chunk| {
                let (content_preview, content_truncated) =
                    preview_text(&chunk.content, STAGE_CHUNK_CONTENT_PREVIEW_BYTES);
                chunk_content_truncated |= content_truncated;
                serde_json::json!({
                    "content": content_preview,
                    "content_bytes": chunk.content.len(),
                    "content_truncated": content_truncated,
                    "docnm_kwd": chunk.metadata.get("docnm_kwd").cloned().unwrap_or_default(),
                    "important_kwd": chunk
                        .metadata
                        .get("important_kwd")
                        .cloned()
                        .unwrap_or_default(),
                })
            })
            .collect();
        let chunk_outputs = serde_json::json!({
            "output_format": {"type": "string", "value": "chunks"},
            "chunks": {
                "type": "array",
                "value": chunk_previews,
                "total": chunks.len(),
                "preview_count": chunk_preview_count,
                "truncated": chunks.len() > chunk_preview_count,
                "content_truncated": chunk_content_truncated
            },
            "chunk_count": {"type": "number", "value": chunks.len()},
            "token_count": {
                "type": "number",
                "value": chunks.iter().map(|chunk| chunk.token_count).sum::<usize>()
            },
            "_elapsed_time": {
                "type": "number",
                "value": chunk_started.elapsed().as_secs_f64()
            }
        });
        stages.push(StageReport {
            id: "tokenChunker",
            component: "TokenChunker",
            title: "Token chunker",
            elapsed_seconds: chunk_started.elapsed().as_secs_f64(),
            outputs: chunk_outputs,
        });

        // 2.5 Annotate content type + add context for tables/images
        Self::annotate_chunks(&mut chunks, &self.config);

        // 2.6 Normalize transient document metadata onto the first chunk
        // only. Mirrors RAGFlow naive.py: the PDF outline travels as a
        // transient `__outline__` on chunks[0] and is popped by
        // chunk_builder.extract_outline before persistence.
        Self::normalize_first_chunk_metadata(&mut chunks);

        // 2.7 Optional key-term extraction (RAGFlow auto_keywords): runs
        // after chunking, before embedding, and stores per-chunk keywords in
        // the `important_kwd` metadata consumed by hybrid retrieval.
        if self.config.auto_keywords > 0 {
            crate::extractor::Extractor::with_top_n(self.config.auto_keywords)
                .extract_chunks(&mut chunks);
            tracing::info!("Keywords: {} chunks annotated", chunks.len());
        }

        // 3. Embed (if embedder is configured)
        if let Some(ref embedder) = self.embedder {
            let embed_started = std::time::Instant::now();
            embedder.embed_chunks(&mut chunks).await?;
            tracing::info!("Embedded: {} vectors", chunks.len());
            stages.push(StageReport {
                id: "tokenizer",
                component: "Tokenizer",
                title: "Tokenizer",
                elapsed_seconds: embed_started.elapsed().as_secs_f64(),
                outputs: serde_json::json!({
                    "output_format": {"type": "string", "value": "json"},
                    "json": {
                        "type": "object",
                        "value": {
                            "vector_count": chunks.len(),
                            "dimension": chunks
                                .iter()
                                .find_map(|chunk| chunk.embedding.as_ref().map(Vec::len))
                                .unwrap_or_default(),
                        }
                    },
                    "_elapsed_time": {
                        "type": "number",
                        "value": embed_started.elapsed().as_secs_f64()
                    }
                }),
            });
        }

        // 4. Store (if store is configured)
        if let Some(ref store) = self.store {
            store.insert(&chunks)?;
            tracing::info!("Stored: {} chunks", chunks.len());
        }

        Ok((chunks, PipelineReport { stages }))
    }

    async fn parse_document(&self, name: &str, mime: &str, data: &[u8]) -> Result<crate::Document> {
        let parse_method = self.parse_method.unwrap_or_else(|| {
            crate::parser_config::parse_method_for_chunk_method(&self.config.chunk_method)
        });
        // `rag/app/naive.py` passes `parse_method="naive"` only to MinerU.
        let mineru_parse_method = self.parse_method.unwrap_or_else(|| {
            crate::parser_config::mineru_parse_method_for_chunk_method(&self.config.chunk_method)
        });
        // Email has its own wire format; other domain transforms run after extraction.
        if mime == "message/rfc822" {
            return crate::app_parsers::EmailParser::new().parse(name, data);
        }

        if is_somark_layout(&self.config.layout_recognize) && mime == "application/pdf" {
            let guidance = "Check the SoMark provider's somark_base_url and somark_api_key or SOMARK_BASE_URL and SOMARK_API_KEY (if authentication is required), verify the parsing service and its models are available, then reparse. 请检查 SoMark 客户端地址、认证和模型服务，修复后重新解析。";
            let client = self.somark.as_ref().ok_or_else(|| {
                anyhow::anyhow!("SoMark layout requested but no client is configured. {guidance}")
            })?;
            client.check_installation().await.map_err(|error| {
                anyhow::anyhow!("SoMark availability check failed for {name}: {error}. {guidance}")
            })?;
            let options =
                crate::parser::somark::SoMarkRequestOptions::from_parser_config(&self.config);
            let output = client
                .parse_pdf_with_method(name, data, Some(&options), parse_method)
                .await
                .map_err(|error| {
                    anyhow::anyhow!("SoMark parsing failed for {name}: {error}. {guidance}")
                })?;
            let content = self
                .enrich_pdf_image_sections(name, data, output.content)
                .await;
            let mut document = parser::new_document(name, content, mime, data.len());
            document.metadata.insert(
                crate::chunk::RAGFLOW_POSITION_TAGS_METADATA.to_string(),
                "true".to_string(),
            );
            crate::parser::docling::attach_pdf_outline(&mut document, name, data);
            return Ok(document);
        }

        if is_mistral_ocr_layout(&self.config.layout_recognize) && mime == "application/pdf" {
            let guidance = "Check the Mistral OCR provider's API key, mistral_ocr_base_url and mistral_ocr_model or MISTRAL_OCR_API_KEY, MISTRAL_OCR_BASE_URL and MISTRAL_OCR_MODEL, verify access to /models and /ocr and model availability, then reparse. 请检查 Mistral OCR 客户端地址、密钥和 OCR 模型权限，修复后重新解析。";
            let client = self.mistral_ocr.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "Mistral OCR layout requested but no client is configured. {guidance}"
                )
            })?;
            client.check_installation().await.map_err(|error| {
                anyhow::anyhow!(
                    "Mistral OCR availability check failed for {name}: {error}. {guidance}"
                )
            })?;
            let output = client
                .parse_pdf_with_method(
                    name,
                    data,
                    self.page_range
                        .0
                        .min(crate::parser::mistral_ocr::MAXIMUM_PAGE_NUMBER as usize)
                        as u32,
                    self.page_range
                        .1
                        .min(crate::parser::mistral_ocr::MAXIMUM_PAGE_NUMBER as usize)
                        as u32,
                    parse_method,
                )
                .await
                .map_err(|error| {
                    anyhow::anyhow!("Mistral OCR parsing failed for {name}: {error}. {guidance}")
                })?;
            let content = self
                .enrich_pdf_image_sections(name, data, output.content)
                .await;
            let mut document = parser::new_document(name, content, mime, data.len());
            document.metadata.insert(
                crate::chunk::RAGFLOW_POSITION_TAGS_METADATA.to_string(),
                "true".to_string(),
            );
            crate::parser::docling::attach_pdf_outline(&mut document, name, data);
            return Ok(document);
        }

        if is_monkeyocrv2_layout(&self.config.layout_recognize) && mime == "application/pdf" {
            let guidance = "Check parser_config.monkeyocrv2_server_url or MONKEYOCRV2_SERVER_URL, verify access to /health and /parse from RayRAG and that the OCR models are loaded, then reparse. 请检查 MonkeyOCRv2 客户端地址、服务连接和模型加载状态，修复后重新解析。";
            let override_url = self
                .config
                .monkeyocrv2_server_url
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let client = match (override_url, self.monkeyocrv2.as_ref()) {
                (Some(url), _) => crate::parser::monkeyocrv2::MonkeyOcrV2Client::new(
                    crate::parser::monkeyocrv2::MonkeyOcrV2Config::new(url)?,
                )?,
                (None, Some(client)) => client.clone(),
                (None, None) => anyhow::bail!(
                    "MonkeyOCRv2 layout requested but no client is configured. {guidance}"
                ),
            };
            if !client.check_installation().await? {
                anyhow::bail!(
                    "MonkeyOCRv2 health check failed. Check parser_config.monkeyocrv2_server_url or MONKEYOCRV2_SERVER_URL and verify the service's /health endpoint is reachable from RayRAG, then reparse. 请检查 MonkeyOCRv2 客户端地址和服务连接，修复后重新解析。"
                );
            }
            let output = client
                .parse_pdf(name, data, 0, 99999)
                .await
                .map_err(|error| {
                    anyhow::anyhow!("MonkeyOCRv2 parsing failed for {name}: {error}. {guidance}")
                })?;
            let mut document = parser::new_document(name, output.content, mime, data.len());
            document.metadata.insert(
                crate::chunk::RAGFLOW_POSITION_TAGS_METADATA.to_string(),
                "true".to_string(),
            );
            return Ok(document);
        }

        if is_mineru_layout(&self.config.layout_recognize) && mime == "application/pdf" {
            let guidance = "Check the MinerU provider's mineru_apiserver, mineru_api_key and mineru_backend or MINERU_APISERVER, MINERU_API_KEY (if authentication is required) and MINERU_BACKEND. Verify access to /openapi.json and /file_parse and that the selected backend's models are loaded; set MINERU_SERVER_URL for an HTTP model backend, then reparse. 请检查 MinerU 客户端地址、认证和解析后端，确认模型服务已加载，修复后重新解析。";
            let client = self.mineru.as_ref().ok_or_else(|| {
                anyhow::anyhow!("MinerU layout requested but no client is configured. {guidance}")
            })?;
            client.check_installation().await.map_err(|error| {
                anyhow::anyhow!("MinerU availability check failed for {name}: {error}. {guidance}")
            })?;
            let options =
                crate::parser::mineru::MinerURequestOptions::from_parser_config(&self.config)
                    .map(|options| {
                        options.with_page_range(self.page_range.0, self.page_range.1)
                    })
                    .map_err(|error| {
                        anyhow::anyhow!(
                            "MinerU parser settings are invalid for {name}: {error}. {guidance}"
                        )
                    })?;
            let mut output = client
                .parse_pdf_with_method(name, data, &options, mineru_parse_method)
                .await
                .map_err(|error| {
                    anyhow::anyhow!("MinerU parsing failed for {name}: {error}. {guidance}")
                })?;
            // Upstream `_enhance_images_with_vlm`: describe MinerU figure/chart
            // resources with the tenant vision model and fold the description
            // into the matching image section. Failures keep the caption only.
            if let Some(vision) = &self.vision
                && !output.images.is_empty()
            {
                let prompt = crate::parser::figure::figure_describe_prompt_for_language(
                    &self.config.ocr_lang,
                );
                let mut descriptions = Vec::new();
                for image in &output.images {
                    let image_mime = mineru_image_mime(&image.bytes);
                    match crate::parser::figure::describe_image_bytes(
                        vision,
                        &image.bytes,
                        image_mime,
                        Some(&prompt),
                    )
                    .await
                    {
                        Ok(description) if !description.trim().is_empty() => {
                            descriptions.push((image.marker_index, description.trim().to_string()));
                        }
                        Ok(_) => tracing::warn!(
                            %name,
                            marker_index = image.marker_index,
                            "MinerU image VLM returned an empty description; keeping caption only"
                        ),
                        Err(error) => tracing::warn!(
                            %error,
                            %name,
                            marker_index = image.marker_index,
                            "MinerU image VLM description failed; keeping caption only"
                        ),
                    }
                }
                if !descriptions.is_empty() {
                    output.content = append_image_descriptions(&output.content, &descriptions);
                }
            }
            let mut document = parser::new_document(name, output.content, mime, data.len());
            document.metadata.insert(
                crate::chunk::RAGFLOW_POSITION_TAGS_METADATA.to_string(),
                "true".to_string(),
            );
            crate::parser::docling::attach_pdf_outline(&mut document, name, data);
            return Ok(document);
        }

        if is_opendataloader_layout(&self.config.layout_recognize) && mime == "application/pdf" {
            let guidance = "Check the OpenDataLoader provider's opendataloader_apiserver and opendataloader_api_key or OPENDATALOADER_APISERVER and OPENDATALOADER_API_KEY (if authentication is required). Verify access to /health and /v1/convert/file (or /file_parse on legacy services) and that the selected parsing models are loaded, then reparse. 请检查 OpenDataLoader 客户端地址、密钥、服务连接和模型加载状态，修复后重新解析。";
            let client = self.opendataloader.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "OpenDataLoader layout requested but no client is configured. {guidance}"
                )
            })?;
            if !client.check_installation().await {
                anyhow::bail!(
                    "OpenDataLoader health check failed. Check OPENDATALOADER_APISERVER, OPENDATALOADER_API_KEY (if authentication is required), and access to the service's /health endpoint from RayRAG, then reparse. 请检查 OpenDataLoader 客户端地址、密钥及服务连接，修复后重新解析。"
                );
            }
            let output = client
                .parse_pdf_with_method(
                    name,
                    data,
                    &crate::parser::opendataloader::OpenDataLoaderOptions {
                        hybrid: self.config.opendataloader_hybrid.clone(),
                        image_output: self.config.opendataloader_image_output.clone(),
                        sanitize: self.config.opendataloader_sanitize,
                    },
                    parse_method,
                )
                .await
                .map_err(|error| {
                    anyhow::anyhow!("OpenDataLoader parsing failed for {name}: {error}. {guidance}")
                })?;
            // Render-page crops + tenant vision descriptions for image blocks
            // and empty tables (the OpenDataLoader adapter emits `[Table]`
            // placeholders for tables with no extracted HTML/text). Missing
            // Ghostscript or a vision model keeps the caption/placeholder.
            let content = self
                .enrich_pdf_image_sections(name, data, output.content)
                .await;
            let mut document = parser::new_document(name, content, mime, data.len());
            document.metadata.insert(
                crate::chunk::RAGFLOW_POSITION_TAGS_METADATA.to_string(),
                "true".to_string(),
            );
            crate::parser::docling::attach_pdf_outline(&mut document, name, data);
            return Ok(document);
        }

        if is_docling_layout(&self.config.layout_recognize)
            && crate::parser::docling::is_supported_document(name)
        {
            let guidance = "Check DOCLING_SERVER_URL and DOCLING_API_KEY (if authentication is required), verify access to /v1/convert/source and that the Docling parsing models are loaded, then reparse. 请检查 Docling 客户端地址、密钥、服务连接和模型加载状态，修复后重新解析。";
            if let Some(client) = self.docling.as_ref() {
                if !client.check_installation().await {
                    anyhow::bail!(
                        "Docling availability check failed. Check DOCLING_SERVER_URL, DOCLING_API_KEY (if authentication is required), and access to /health, /openapi.json, /docs or /v1/convert/source from RayRAG, then reparse. 请检查 Docling 客户端地址、密钥及服务连接，修复后重新解析。"
                    );
                }
                let mut output = client
                    .parse_file_with_method(name, data, parse_method)
                    .await
                    .map_err(|error| {
                        anyhow::anyhow!("Docling parsing failed for {name}: {error}. {guidance}")
                    })?;
                if mime == "application/pdf" {
                    output.content = self
                        .enrich_pdf_image_sections(name, data, output.content)
                        .await;
                }
                let mut document = parser::new_document(name, output.content, mime, data.len());
                if !crate::parser::pdf_render::extract_positions(&document.content).is_empty() {
                    document.metadata.insert(
                        crate::chunk::RAGFLOW_POSITION_TAGS_METADATA.to_string(),
                        "true".to_string(),
                    );
                }
                // Upstream `DoclingParser.parse_pdf` extracts the PDF outline
                // before dispatching to the remote service as well; keep the
                // transient `__outline__` metadata identical to the local path.
                crate::parser::docling::attach_pdf_outline(&mut document, name, data);
                return Ok(document);
            }
            // No remote service: use the embedded Rust port of Docling. It
            // handles the PDF text layer and every declarative format (DOCX,
            // PPTX, XLSX, HTML, Markdown) without Python, ONNX or network access.
            tracing::info!(
                %name,
                %mime,
                "Docling layout: using the embedded Rust Docling converter"
            );
            match crate::parser::docling::DoclingParser::new().parse_with_method(
                name,
                data,
                parse_method,
            ) {
                Ok(mut document) => {
                    if mime == "application/pdf" {
                        document.content = self
                            .enrich_pdf_image_sections(name, data, document.content)
                            .await;
                        if !crate::parser::pdf_render::extract_positions(&document.content).is_empty() {
                            document.metadata.insert(
                                crate::chunk::RAGFLOW_POSITION_TAGS_METADATA.to_string(),
                                "true".to_string(),
                            );
                        }
                    }
                    return Ok(document);
                }
                Err(error) => {
                    // Fall through to the normal native/OCR pipeline instead of
                    // returning a plain PDF or DOCX parser result: a scanned PDF
                    // with an OCR provider configured must still be OCR'd.
                    tracing::warn!(
                        %name,
                        %mime,
                        error = %error,
                        "embedded Docling could not parse this document; continuing with the native parser/OCR pipeline"
                    );
                }
            }
        }

        if is_oxr_layout(&self.config.layout_recognize)
            && (mime == "application/pdf" || crate::ocr::supports_ocr(mime))
        {
            let guidance = "Configure OXR_BASE_URL and OXR_API_KEY (if required), verify the OXR parsing service is reachable and its model is loaded, then reparse. 请配置 OXR 客户端地址和密钥，检查解析服务连接与模型加载状态后重新解析。";
            let client = self.oxr.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "OXR layout requested but OXR_BASE_URL is not configured. {guidance}"
                )
            })?;
            let output = client.parse_file(name, data).await.map_err(|error| {
                anyhow::anyhow!("OXR parsing failed for {name}: {error}. {guidance}")
            })?;
            let mut document = parser::new_document(name, output.content, mime, data.len());
            document.metadata.insert(
                crate::chunk::RAGFLOW_POSITION_TAGS_METADATA.to_string(),
                "true".to_string(),
            );
            return Ok(document);
        }

        if is_paddleocr_layout(&self.config.layout_recognize)
            && mime == "application/pdf"
        {
            let ocr = self.ocr.as_ref().ok_or_else(|| {
                anyhow::anyhow!(
                    "PaddleOCR layout requested but RAYRAG_OCR_PROVIDER=paddleocr is not configured. {PADDLEOCR_LAYOUT_GUIDANCE}"
                )
            })?;
            if ocr.is_paddleocr() {
                // The RAGFlow PaddleOCR backend returns layout blocks
                // (`title`/`text`/`table`/`figure`) with bboxes; the PDF
                // parser renders the pages and emits upstream-typed sections
                // with position tags, falling back to the text layer with a
                // warning when layout recognition is unavailable.
                let mut document = crate::parser::pdf::PdfParser::with_ocr(ocr.clone())
                    .with_layout_parse_method(paddleocr_layout_method(parse_method))
                    .parse(name, data)
                    .map_err(|error| {
                        anyhow::anyhow!(
                            "PaddleOCR parsing failed for {name}: {error}. {PADDLEOCR_LAYOUT_GUIDANCE}"
                        )
                    })?;
                if document.content.trim().is_empty() {
                    anyhow::bail!(
                        "PaddleOCR returned no text for {name}. {PADDLEOCR_LAYOUT_GUIDANCE}"
                    );
                }
                document = self.enrich_pdf_media(name, data, document).await;
                crate::parser::docling::attach_pdf_outline(&mut document, name, data);
                return Ok(document);
            }
            let text = ocr.ocr_file(name, data).await.map_err(|error| {
                anyhow::anyhow!("PaddleOCR parsing failed for {name}: {error}. {PADDLEOCR_LAYOUT_GUIDANCE}")
            })?;
            if text.trim().is_empty() {
                anyhow::bail!("PaddleOCR returned no text for {name}. {PADDLEOCR_LAYOUT_GUIDANCE}");
            }
            return Ok(parser::new_document(name, text, mime, data.len()));
        }

        // 视频（上游 `rag/app/picture.py` VIDEO_EXTS）：ffmpeg 抽帧 + 视觉模型
        // 汇总（CV `_describe_video_frame` 语义），chunk 携带 doc_type_kwd=video。
        let is_video = mime.starts_with("video/")
            || (self.config.chunk_method.eq_ignore_ascii_case("picture")
                && crate::parser::video::is_video_name(name));
        if is_video {
            let guidance = "Configure the default vision (image-to-text) model in Models and make sure `ffmpeg` and `ffprobe` are on PATH (the Docker image ships them; on a host or FPK run `apt-get install ffmpeg`), then parse the video again.";
            let vision = self.vision.as_ref().ok_or_else(|| {
                anyhow::anyhow!("Video {name}: no vision model configured. {guidance}")
            })?;
            let frames = crate::parser::video::extract_video_frames(data, name)
                .map_err(|error| anyhow::anyhow!("Video {name}: {error}. {guidance}"))?;
            let images: Vec<String> = frames
                .iter()
                .map(|frame| crate::vision::VisionClient::normalize_image(frame, "image/jpeg"))
                .collect();
            let prompt = if self.config.video_prompt.trim().is_empty() {
                crate::parser::video::DEFAULT_VIDEO_PROMPT
            } else {
                self.config.video_prompt.trim()
            };
            let description = vision
                .describe_images(&images, prompt)
                .await
                .map_err(|error| {
                    anyhow::anyhow!("Video {name}: vision request failed: {error}. {guidance}")
                })?;
            let content = description.content.trim();
            if content.is_empty() {
                anyhow::bail!("Video {name}: vision model returned no description. {guidance}");
            }
            let mut document = parser::new_document(
                name,
                format!(
                    "<!--VIDEO_START-->\n[DOCUMENT_LAYOUT: VisionLLM]\n{content}\n<!--VIDEO_END-->\n"
                ),
                mime,
                data.len(),
            );
            document
                .metadata
                .insert("doc_type_kwd".to_string(), "video".to_string());
            return Ok(document);
        }

        // 图片（对齐上游 `rag/app/picture.py`）：OCR 优先；OCR 文本超过阈值
        // （英文 >32 词，其他语言 >32 字符）时直接使用并跳过视觉调用；短文本
        // 由视觉模型补充描述后按 `ocr + "\n" + description` 合并。只有单一
        // 客户端时退化为该客户端的结果。没有任何可用提取结果时必须报错，
        // 不能将元数据占位当成正文入库。
        let mut vision_failure = if crate::ocr::supports_ocr(mime) {
            self.vision_config_error.clone()
        } else {
            None
        };
        if crate::ocr::supports_ocr(mime) {
            let paddleocr_layout = is_paddleocr_layout(&self.config.layout_recognize);
            let mut ocr_text: Option<String> = None;
            let mut ocr_failure: Option<String> = None;
            if paddleocr_layout {
                // Upstream `picture.py _try_paddleocr_image` attempts
                // PaddleOCR for images first and falls back to local OCR / CV
                // when it is unconfigured, fails or returns no text. RayRAG's
                // fallback continues in this branch, never failing before the
                // vision model/configuration guidance has been tried.
                match self.ocr.as_ref() {
                    Some(ocr) => match ocr.ocr_file(name, data).await {
                        Ok(text) if !text.trim().is_empty() => {
                            ocr_text = Some(text.trim().to_string());
                        }
                        Ok(_) => {
                            ocr_failure = Some(format!(
                                "PaddleOCR returned no text for {name}. {PADDLEOCR_LAYOUT_GUIDANCE}"
                            ));
                        }
                        Err(error) => {
                            ocr_failure = Some(format!(
                                "PaddleOCR parsing failed for {name}: {error}. {PADDLEOCR_LAYOUT_GUIDANCE}"
                            ));
                        }
                    },
                    None => {
                        ocr_failure = Some(format!(
                            "PaddleOCR layout requested but RAYRAG_OCR_PROVIDER=paddleocr is not configured. {PADDLEOCR_LAYOUT_GUIDANCE}"
                        ));
                    }
                }
            } else if let Some(ocr) = &self.ocr {
                match ocr.ocr(data).await {
                    Ok(text) if !text.trim().is_empty() => {
                        ocr_text = Some(text.trim().to_string());
                    }
                    Ok(_) => ocr_failure = Some("OCR returned no text".to_string()),
                    Err(error) => ocr_failure = Some(format!("OCR request failed: {error}")),
                }
            }
            let long_enough = ocr_text
                .as_deref()
                .is_some_and(crate::parser::figure::ocr_text_is_long_enough);
            let ocr_layout = if paddleocr_layout {
                "PaddleOCR"
            } else {
                "VisionLLM"
            };
            if let Some(text) = ocr_text.as_deref()
                && long_enough
            {
                let content = if paddleocr_layout {
                    format!(
                        "<!--IMAGE_START-->\n[DOCUMENT_LAYOUT: PaddleOCR]\n{text}\n<!--IMAGE_END-->\n"
                    )
                } else {
                    format!("<!--IMAGE_START-->\n{text}\n<!--IMAGE_END-->\n")
                };
                return Ok(parser::new_document(name, content, mime, data.len()));
            }
            let mut vision_text: Option<String> = None;
            if let Some(vision) = &self.vision {
                let prompt = crate::parser::figure::figure_describe_prompt_for_language(
                    &self.config.ocr_lang,
                );
                match crate::parser::figure::describe_image_bytes(vision, data, mime, Some(&prompt))
                    .await
                {
                    Ok(description) if !description.trim().is_empty() => {
                        vision_text = Some(description.trim().to_string());
                    }
                    Ok(_) => {
                        tracing::warn!(
                            %name,
                            "Vision model returned empty description; falling back to figure parser"
                        );
                        vision_failure =
                            Some("image-to-text model returned no content".to_string());
                    }
                    Err(error) => {
                        tracing::warn!(%error, %name, "Vision description failed; falling back to figure parser");
                        vision_failure = Some(format!("image-to-text request failed: {error}"));
                    }
                }
            }
            if let Some(vision) = vision_text {
                let content = match ocr_text {
                    Some(ocr) => format!(
                        "<!--IMAGE_START-->\n[DOCUMENT_LAYOUT: {ocr_layout}]\n{ocr}\n{vision}\n<!--IMAGE_END-->\n"
                    ),
                    None => format!(
                        "<!--IMAGE_START-->\n[DOCUMENT_LAYOUT: VisionLLM]\n{vision}\n<!--IMAGE_END-->\n"
                    ),
                };
                return Ok(parser::new_document(name, content, mime, data.len()));
            }
            if let Some(ocr) = ocr_text {
                let content = if paddleocr_layout {
                    format!(
                        "<!--IMAGE_START-->\n[DOCUMENT_LAYOUT: PaddleOCR]\n{ocr}\n<!--IMAGE_END-->\n"
                    )
                } else {
                    format!("<!--IMAGE_START-->\n{ocr}\n<!--IMAGE_END-->\n")
                };
                return Ok(parser::new_document(name, content, mime, data.len()));
            }
            if let Some(ocr_failure) = ocr_failure {
                let vision_detail = vision_failure.as_deref().map_or(String::new(), |failure| {
                    format!(" Vision model failure: {failure}.")
                });
                anyhow::bail!(
                    "Image {name}: {ocr_failure}.{vision_detail} Check RAYRAG_OCR_PROVIDER, RAYRAG_OCR_BASE_URL and provider credentials, or configure a working tenant image-to-text model. 图片解析失败，请检查 OCR 客户端地址、密钥和服务状态，或配置图像转文本模型。"
                );
            }
            // Neither a working OCR client nor a vision description: fall through
            // to the figure parser so its configuration/decode guidance is reported.
        }

        // Audio must yield a transcription before it can enter the text index.
        if mime.starts_with("audio/") || mime == "application/ogg" {
            let guidance = "Configure RAYRAG_ASR_API_BASE, RAYRAG_ASR_MODEL and RAYRAG_ASR_API_KEY (if required), verify the client can reach /audio/transcriptions and that the model supports speech-to-text; then reparse. 请配置语音转文本客户端地址、模型和密钥，检查服务连接后重新解析。";
            let stt = self.stt.as_ref().ok_or_else(|| {
                anyhow::anyhow!("Audio {name}: no ASR client configured. {guidance}")
            })?;
            let transcription = stt.transcribe(data, name).await.map_err(|error| {
                anyhow::anyhow!("Audio {name}: ASR request failed: {error:#}. {guidance}")
            })?;
            if transcription.text.trim().is_empty() {
                anyhow::bail!(
                    "Audio {name}: ASR returned no text. Check whether the recording contains audible speech. {guidance}"
                );
            }
            return Ok(parser::new_document(
                name,
                format!(
                    "<!--AUDIO_START-->\n{}\n<!--AUDIO_END-->\n",
                    transcription.text.trim()
                ),
                mime,
                data.len(),
            ));
        }
        let result = if mime == "application/pdf" {
            let parsed = match self.ocr.as_ref().filter(|ocr| !ocr.is_opendataloader()) {
                Some(ocr) => {
                    crate::parser::pdf::PdfParser::with_ocr(ocr.clone()).parse(name, data)
                }
                None => crate::parser::pdf::PdfParser::new().parse(name, data),
            };
            match parsed {
                Ok(document) => {
                    let document = self.enrich_pdf_media(name, data, document).await;
                    Ok(document)
                }
                Err(error) => Err(error),
            }
        } else {
            parser::get_parser(mime)
                .ok_or_else(|| anyhow::anyhow!("No parser for MIME: {}", mime))?
                .parse(name, data)
        };
        result.map_err(|error| {
            if let Some(failure) = vision_failure {
                anyhow::anyhow!("{failure}. Check the tenant image-to-text model's vision support, API base URL and API key; OCR fallback also failed: {error}")
            } else {
                error
            }
        })
    }

    /// Normalize transient document metadata onto the first chunk only.
    ///
    /// Mirrors RAGFlow `naive.py` + `chunk_builder.py`: the PDF outline is
    /// attached to the parsed document as transient `__outline__` and must
    /// travel on `chunks[0]` only (where `extract_outline` pops it before
    /// persistence). The naive chunker clones document metadata onto every
    /// chunk, so strip the transient key from all but the first.
    fn normalize_first_chunk_metadata(chunks: &mut [Chunk]) {
        // `__outline__` travels on chunks[0] only (extract_outline pops it);
        // `__resume__` is transient LLM extraction input and never persists,
        // not even on the first chunk.
        for (index, chunk) in chunks.iter_mut().enumerate() {
            chunk.metadata.remove("__resume__");
            if index > 0 {
                chunk.metadata.remove("__outline__");
            }
        }
    }

    /// Apply PDF figure/table crop + vision enrichment when the parsed content
    /// carries typed marker sections (`<!--TABLE_START-->` /
    /// `<!--IMAGE_START-->`), keeping position-tag metadata in sync.
    ///
    /// Plain text-layer output (the default when no layout recognizer is
    /// configured) has no marker sections and passes through untouched, so
    /// this never changes the historical built-in PDF parser output.
    async fn enrich_pdf_media(
        &self,
        name: &str,
        data: &[u8],
        mut document: crate::Document,
    ) -> crate::Document {
        if document.content.contains("<!--TABLE_START-->")
            || document.content.contains("<!--IMAGE_START-->")
        {
            document.content = self
                .enrich_pdf_image_sections(name, data, document.content)
                .await;
            if !crate::parser::pdf_render::extract_positions(&document.content).is_empty() {
                document.metadata.insert(
                    crate::chunk::RAGFLOW_POSITION_TAGS_METADATA.to_string(),
                    "true".to_string(),
                );
            }
        }
        document
    }

    /// Crop image/figure blocks out of locally rendered PDF pages and describe
    /// them with the tenant vision model.
    ///
    /// Upstream Mistral OCR and SoMark parsers render pages at 72 DPI
    /// (`__images__`, zoomin=1) and crop figure blocks (`crop`). RayRAG's
    /// remote backends emit `<!--IMAGE_START-->` sections carrying position
    /// tags; this fills in the crop + description step. Local rendering needs
    /// Ghostscript (`gs`). It is best-effort: a missing renderer, a failed
    /// render, a missing tenant vision model or a vision error logs a warning
    /// and keeps the caption-only section, mirroring upstream `_describe_image`.
    async fn enrich_pdf_image_sections(&self, name: &str, pdf: &[u8], content: String) -> String {
        let renderer = crate::parser::pdf_render::PdfRenderer::from_env();
        self.enrich_pdf_image_sections_with(name, pdf, content, &renderer)
            .await
    }

    async fn enrich_pdf_image_sections_with(
        &self,
        name: &str,
        pdf: &[u8],
        content: String,
        renderer: &crate::parser::pdf_render::PdfRenderer,
    ) -> String {
        // Images always need local cropping + description. Empty table
        // sections (Docling `cropout_docling_table` fallback; OpenDataLoader
        // `[Table]` placeholders) use the same rendered-page crop so an
        // unreadable table still yields retrievable text instead of being
        // dropped.
        let mut sections: Vec<(PdfMediaKind, usize, crate::parser::pdf_render::TagPosition)> =
            image_section_positions(&content)
                .into_iter()
                .map(|(marker_index, position)| {
                    (PdfMediaKind::Image, marker_index, position)
                })
                .collect();
        for (marker_index, block, position) in tagged_section_entries(
            &content,
            "<!--TABLE_START-->",
            "<!--TABLE_END-->",
        ) {
            let Some(position) = position else {
                continue;
            };
            let body = strip_position_tags(block);
            let body = body.trim();
            if body.is_empty() || body.eq_ignore_ascii_case("[Table]") {
                sections.push((PdfMediaKind::Table, marker_index, position));
            }
        }
        if sections.is_empty() {
            return content;
        }
        let Some(vision) = self.vision.as_ref() else {
            tracing::warn!(
                %name,
                "No tenant vision (image-to-text) model is configured; keeping PDF image captions and table placeholders without crops or descriptions. Configure the default vision model in Models to enable PDF figure/empty-table descriptions."
            );
            return content;
        };
        let page_count = match crate::parser::pdf_render::page_count(pdf) {
            Ok(page_count) => page_count,
            Err(error) => {
                tracing::warn!(
                    %name,
                    %error,
                    "Cannot read the PDF page count; keeping image captions without crops"
                );
                return content;
            }
        };
        let mut valid = Vec::new();
        for (kind, marker_index, position) in sections {
            let Some(page_index) = position.first_page() else {
                continue;
            };
            if page_index >= page_count {
                tracing::warn!(
                    %name,
                    page = page_index + 1,
                    marker_index,
                    page_count,
                    "PDF media position is outside the document; keeping caption only"
                );
                continue;
            }
            valid.push((kind, marker_index, position));
        }
        if valid.is_empty() {
            return content;
        }
        if let Err(error) = renderer.check() {
            tracing::warn!(
                %name,
                %error,
                "PDF page rendering is unavailable; keeping image captions without crops. Install Ghostscript (`gs`, for example `apt-get install ghostscript`; the Docker image ships it) or set RAYRAG_GS_BIN to enable local figure crops."
            );
            return content;
        }
        let mut page_indices: Vec<usize> = valid
            .iter()
            .filter_map(|(_, _, position)| position.first_page())
            .collect();
        page_indices.sort_unstable();
        page_indices.dedup();
        let rendered = match renderer.render_pages(
            pdf,
            &page_indices,
            crate::parser::pdf_render::CROP_RENDER_DPI,
        ) {
            Ok(rendered) => rendered,
            Err(error) => {
                tracing::warn!(
                    %name,
                    %error,
                    "PDF page rendering failed; keeping image captions without crops"
                );
                return content;
            }
        };
        let pages: std::collections::HashMap<usize, crate::parser::pdf_render::RenderedPage> =
            rendered
                .into_iter()
                .map(|page| (page.page_index, page))
                .collect();
        let zoom = f64::from(crate::parser::pdf_render::CROP_RENDER_DPI)
            / crate::parser::pdf_render::POINTS_PER_INCH;
        let prompt = crate::parser::figure::figure_describe_prompt_for_language(&self.config.ocr_lang);
        let mut image_descriptions = Vec::new();
        let mut table_descriptions = Vec::new();
        for (kind, marker_index, position) in valid {
            let Some(page_index) = position.first_page() else {
                continue;
            };
            let Some(page) = pages.get(&page_index) else {
                tracing::warn!(
                    %name,
                    page = page_index + 1,
                    marker_index,
                    "Rendered PDF page is missing; keeping caption only"
                );
                continue;
            };
            let crop = match page.crop(&position.bbox, zoom) {
                Ok(crop) => crop,
                Err(error) => {
                    tracing::warn!(
                        %name,
                        %error,
                        page = page_index + 1,
                        marker_index,
                        "PDF figure crop failed; keeping caption only"
                    );
                    continue;
                }
            };
            match crate::parser::figure::describe_image_bytes(
                vision,
                &crop,
                "image/png",
                Some(&prompt),
            )
            .await
            {
                Ok(description) if !description.trim().is_empty() => {
                    let description = description.trim().to_string();
                    match kind {
                        PdfMediaKind::Image => image_descriptions.push((marker_index, description)),
                        PdfMediaKind::Table => table_descriptions.push((marker_index, description)),
                    }
                }
                Ok(_) => tracing::warn!(
                    %name,
                    marker_index,
                    "Vision model returned an empty description for the cropped PDF media; keeping caption only"
                ),
                Err(error) => tracing::warn!(
                    %error,
                    %name,
                    marker_index,
                    "Vision description failed for the cropped PDF media; keeping caption only"
                ),
            }
        }
        let mut updated = content;
        if !image_descriptions.is_empty() {
            updated = append_image_descriptions(&updated, &image_descriptions);
        }
        if !table_descriptions.is_empty() {
            updated = append_section_descriptions(
                &updated,
                "<!--TABLE_START-->",
                "<!--TABLE_END-->",
                &table_descriptions,
            );
        }
        updated
    }

    /// Scan chunks for content-type markers and add surrounding context.
    fn annotate_chunks(chunks: &mut [Chunk], config: &ParserConfig) {
        for chunk in chunks.iter_mut() {
            if chunk.content.contains("<!--TABLE_START-->") {
                chunk.content_type = "table".into();
                // Clean up markers
                chunk.content = chunk
                    .content
                    .replace("<!--TABLE_START-->", "")
                    .replace("<!--TABLE_END-->", "");
            } else if chunk.content.contains("<!--IMAGE_START-->") {
                chunk.content_type = "image".into();
                chunk.content = chunk
                    .content
                    .replace("<!--IMAGE_START-->", "")
                    .replace("<!--IMAGE_END-->", "");
            } else if chunk.content_type.is_empty() {
                chunk.content_type = "text".into();
            }
            // Domain parser wrapper comments are pipeline bookkeeping, never
            // user-visible chunk content.
            chunk.content = strip_domain_markers(&chunk.content);
        }

        // Pass 2: add surrounding context for table/image chunks
        let chunk_count = chunks.len();
        for i in 0..chunk_count {
            if chunks[i].content_type == "table" || chunks[i].content_type == "image" {
                let context_size = if chunks[i].content_type == "table" {
                    config.table_context_size
                } else {
                    config.image_context_size
                };

                let mut context = String::new();

                // Pre-context: text from previous chunks
                let pre_start = i.saturating_sub(3);
                for chunk in &chunks[pre_start..i] {
                    if chunk.content_type == "text" {
                        let snippet = &chunk.content;
                        context.push_str(tail_context(snippet, context_size));
                        context.push(' ');
                    }
                }

                // Post-context: text from next chunks
                let before = if context.trim().is_empty() {
                    "(no preceding text)".to_string()
                } else {
                    context.clone()
                };

                let mut after = String::new();
                for chunk in &chunks[(i + 1)..(i + 4).min(chunk_count)] {
                    if chunk.content_type == "text" {
                        let snippet = &chunk.content;
                        after.push_str(head_context(snippet, context_size));
                        after.push(' ');
                        break;
                    }
                }

                if after.trim().is_empty() {
                    after = "(no following text)".into();
                }

                chunks[i]
                    .metadata
                    .insert("context_before".into(), before.trim().to_string());
                chunks[i]
                    .metadata
                    .insert("context_after".into(), after.trim().to_string());
            }
        }
    }
}

fn is_docling_layout(layout_recognize: &str) -> bool {
    let normalized = layout_recognize.trim().to_ascii_lowercase();
    normalized == "docling" || normalized.ends_with("@docling")
}

fn is_oxr_layout(layout_recognize: &str) -> bool {
    let normalized = layout_recognize.trim().to_ascii_lowercase();
    normalized == "oxr" || normalized.ends_with("@oxr")
}

fn is_paddleocr_layout(layout_recognize: &str) -> bool {
    let normalized = layout_recognize.trim().to_ascii_lowercase();
    normalized == "paddleocr" || normalized.ends_with("@paddleocr")
}

/// Map the pipeline `parse_method` to the typed-section shape used by the
/// PaddleOCR layout renderer (`manual`/`pipeline` keep `[label] ` prefixes and
/// `paper` concatenates content and position tag; `naive`/`raw` stay bare).
fn paddleocr_layout_method(
    method: ParseMethod,
) -> crate::parser::paddleocr_layout::ParseMethod {
    match method {
        ParseMethod::Manual => crate::parser::paddleocr_layout::ParseMethod::Manual,
        ParseMethod::Paper => crate::parser::paddleocr_layout::ParseMethod::Paper,
        ParseMethod::Pipeline => crate::parser::paddleocr_layout::ParseMethod::Pipeline,
        ParseMethod::Raw | ParseMethod::Naive => {
            crate::parser::paddleocr_layout::ParseMethod::Raw
        }
    }
}

/// Last at most `max_bytes` bytes of `text`, snapped to a UTF-8 character
/// boundary so multi-byte text (Chinese, emoji, …) can never panic on slicing.
fn tail_context(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// First at most `max_bytes` bytes of `text`, snapped to a UTF-8 character
/// boundary so multi-byte text (Chinese, emoji, …) can never panic on slicing.
fn head_context(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

const PADDLEOCR_LAYOUT_GUIDANCE: &str = "Configure RAYRAG_OCR_PROVIDER=paddleocr, PADDLEOCR_BASE_URL, PADDLEOCR_ACCESS_TOKEN (if required) and PADDLEOCR_ALGORITHM, verify the client connection and model availability, then reparse. 请配置 PaddleOCR 客户端地址、访问令牌和算法模型，检查服务连接后重新解析。";

fn is_opendataloader_layout(layout_recognize: &str) -> bool {
    let normalized = layout_recognize.trim().to_ascii_lowercase();
    normalized == "opendataloader" || normalized.ends_with("@opendataloader")
}

fn is_mineru_layout(layout_recognize: &str) -> bool {
    let normalized = layout_recognize.trim().to_ascii_lowercase();
    normalized == "mineru" || normalized.ends_with("@mineru")
}

fn is_somark_layout(layout_recognize: &str) -> bool {
    let normalized = layout_recognize.trim().to_ascii_lowercase();
    normalized == "somark" || normalized.ends_with("@somark")
}

fn is_monkeyocrv2_layout(layout_recognize: &str) -> bool {
    let normalized = layout_recognize.trim().to_ascii_lowercase();
    normalized == "monkeyocrv2" || normalized.ends_with("@monkeyocrv2")
}

fn is_mistral_ocr_layout(layout_recognize: &str) -> bool {
    let normalized = layout_recognize.trim().to_ascii_lowercase();
    normalized == "mistral ocr" || normalized.ends_with("@mistral ocr")
}

/// MIME type from image magic bytes for MinerU figure resources.
fn mineru_image_mime(data: &[u8]) -> &'static str {
    match data {
        [0x89, b'P', b'N', b'G', ..] => "image/png",
        [0xFF, 0xD8, 0xFF, ..] => "image/jpeg",
        [b'G', b'I', b'F', b'8', ..] => "image/gif",
        [b'R', b'I', b'F', b'F', ..] if data.get(8..12) == Some(b"WEBP") => "image/webp",
        [b'R', b'I', b'F', b'F', ..] => "image/tiff",
        [b'B', b'M', ..] => "image/bmp",
        _ => "image/png",
    }
}

/// Append VLM descriptions to the selected `<!--IMAGE_START-->` sections of a
/// MinerU content string (descriptions are `(marker_index, text)` pairs).
fn append_image_descriptions(content: &str, descriptions: &[(usize, String)]) -> String {
    append_section_descriptions(
        content,
        "<!--IMAGE_START-->",
        "<!--IMAGE_END-->",
        descriptions,
    )
}

/// Append text to the selected marked sections of `content` (descriptions are
/// `(marker_index, text)` pairs keyed by the 0-based occurrence of `start_marker`).
fn append_section_descriptions(
    content: &str,
    start_marker: &str,
    end_marker: &str,
    descriptions: &[(usize, String)],
) -> String {
    let mut result = String::with_capacity(content.len());
    let mut rest = content;
    let mut marker_index = 0usize;
    while let Some(start) = rest.find(start_marker) {
        let (before, after_start) = rest.split_at(start);
        result.push_str(before);
        let Some(end_offset) = after_start.find(end_marker) else {
            result.push_str(after_start);
            return result;
        };
        let block = &after_start[..end_offset];
        if let Some((_, description)) = descriptions
            .iter()
            .find(|(index, _)| *index == marker_index)
        {
            result.push_str(block.trim_end_matches('\n'));
            result.push('\n');
            result.push_str(description);
            result.push('\n');
        } else {
            result.push_str(block);
        }
        result.push_str(end_marker);
        rest = &after_start[end_offset + end_marker.len()..];
        marker_index += 1;
    }
    result.push_str(rest);
    result
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PdfMediaKind {
    Image,
    Table,
}

/// Split `content` into the blocks wrapped by `start_marker`/`end_marker`,
/// returning `(marker_index, block, first_position_tag)` for every complete
/// section (including sections without a position tag).
fn tagged_section_entries<'a>(
    content: &'a str,
    start_marker: &str,
    end_marker: &str,
) -> Vec<(usize, &'a str, Option<crate::parser::pdf_render::TagPosition>)> {
    let mut entries = Vec::new();
    let mut rest = content;
    let mut marker_index = 0usize;
    while let Some(start) = rest.find(start_marker) {
        let after_start = &rest[start + start_marker.len()..];
        let Some(end_offset) = after_start.find(end_marker) else {
            break;
        };
        let block = &after_start[..end_offset];
        let position = crate::parser::pdf_render::extract_positions(block)
            .into_iter()
            .next();
        entries.push((marker_index, block, position));
        marker_index += 1;
        rest = &after_start[end_offset + end_marker.len()..];
    }
    entries
}

/// Remove `@@page\tx0\tx1\ttop\tbott##` position tags from a section body.
fn strip_position_tags(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("@@") {
        output.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find("##") {
            let inner = &after[..end];
            if !inner.is_empty()
                && inner
                    .chars()
                    .all(|character| character.is_ascii_digit() || matches!(character, '.' | '-' | '\t'))
            {
                rest = &after[end + 2..];
                continue;
            }
        }
        output.push_str("@@");
        rest = after;
    }
    output.push_str(rest);
    output
}

/// Position tags attached to `<!--IMAGE_START-->...<!--IMAGE_END-->` sections,
/// keyed by the 0-based marker index used by [`append_image_descriptions`].
fn image_section_positions(
    content: &str,
) -> Vec<(usize, crate::parser::pdf_render::TagPosition)> {
    tagged_section_entries(content, "<!--IMAGE_START-->", "<!--IMAGE_END-->")
        .into_iter()
        .filter_map(|(marker_index, _, position)| position.map(|position| (marker_index, position)))
        .collect()
}




