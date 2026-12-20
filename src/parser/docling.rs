//! Docling parser — IBM Docling-compatible document parsing.
//!
//! RayRAG keeps a lightweight Rust-native fallback (PDF text, DOCX tables,
//! generic text) for environments without a Docling service. The full Docling
//! pipeline is available through `docling-serve` and is selected with the
//! `Docling` layout recognizer plus `DOCLING_SERVER_URL`.

use crate::parser::{Parse, new_document};
use crate::{Document, Result};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

const DEFAULT_DOCLING_TIMEOUT_SECONDS: u64 = 600;

/// Configuration for a remote `docling-serve` instance.
#[derive(Clone)]
pub struct DoclingConfig {
    server_url: String,
    api_key: Option<String>,
    timeout: Duration,
    formula_enrichment: bool,
}

impl std::fmt::Debug for DoclingConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DoclingConfig")
            .field("server_url", &self.server_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("timeout", &self.timeout)
            .field("formula_enrichment", &self.formula_enrichment)
            .finish()
    }
}

/// Upstream `docling_parser.py` reads `DOCLING_FORMULA_ENRICHMENT` with
/// `strip().lower() in ("1", "true", "yes", "on")` (default off).
fn parse_formula_enrichment_flag(value: Option<&str>) -> bool {
    value
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"))
}

/// Whether `DOCLING_FORMULA_ENRICHMENT` asks for formula enrichment (the
/// CodeFormulaV2 pass / docling-serve `do_formula_enrichment` option).
pub fn formula_enrichment_enabled() -> bool {
    let value = std::env::var("DOCLING_FORMULA_ENRICHMENT").ok();
    parse_formula_enrichment_flag(value.as_deref())
}

impl DoclingConfig {
    pub fn from_env() -> Result<Option<Self>> {
        let server_url = std::env::var("DOCLING_SERVER_URL")
            .ok()
            .map(|value| value.trim().trim_end_matches('/').to_owned())
            .filter(|value| !value.is_empty());
        let Some(server_url) = server_url else {
            return Ok(None);
        };
        let api_key = std::env::var("DOCLING_API_KEY")
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());
        let timeout = std::env::var("DOCLING_TIMEOUT")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|seconds| *seconds > 0)
            .or_else(|| {
                std::env::var("RAYRAG_DOCLING_TIMEOUT")
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
                    .filter(|seconds| *seconds > 0)
            })
            .unwrap_or(DEFAULT_DOCLING_TIMEOUT_SECONDS);
        Ok(Some(Self {
            server_url,
            api_key,
            timeout: Duration::from_secs(timeout),
            formula_enrichment: formula_enrichment_enabled(),
        }))
    }

    pub fn server_url(&self) -> &str {
        &self.server_url
    }

    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn formula_enrichment(&self) -> bool {
        self.formula_enrichment
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoclingOutput {
    pub content: String,
}

/// Map a filename to the Docling input-format name. Only formats whose
/// structure Docling can preserve are routed through Docling; legacy binary
/// Office files stay on RayRAG's explicit "convert to DOCX" path.
pub fn source_format(name: &str) -> Option<&'static str> {
    match std::path::Path::new(name)
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "pdf" => Some("pdf"),
        "docx" => Some("docx"),
        "pptx" => Some("pptx"),
        "xlsx" => Some("xlsx"),
        // Docling's native HTML/Markdown readers keep headings and tables
        // better than the generic text fallback.
        "html" | "htm" => Some("html"),
        "md" | "markdown" | "mdx" => Some("md"),
        _ => None,
    }
}

/// Whether the embedded converter (or a remote service) can parse this file
/// without a lossy byte-to-text conversion.
pub fn is_supported_document(name: &str) -> bool {
    matches!(
        source_format(name),
        Some("pdf" | "docx" | "pptx" | "xlsx" | "html" | "md")
    )
}

#[derive(Clone)]
pub struct DoclingClient {
    config: DoclingConfig,
    client: reqwest::Client,
}

/// Rewrite the multipart source field for older docling-serve endpoints:
/// v1 accepts `sources`, v1alpha expects `file_sources` (upstream sends a
/// separate payload per endpoint).
fn payload_for_endpoint(payload: &Value, endpoint: &str) -> Value {
    if !endpoint.starts_with("/v1alpha/") {
        return payload.clone();
    }
    let mut rewritten = payload.clone();
    if let Some(object) = rewritten.as_object_mut() {
        if let Some(sources) = object.remove("sources") {
            object.insert("file_sources".to_string(), sources);
        }
    }
    rewritten
}

/// Build the shared `options` object. `do_formula_enrichment` is only sent
/// when `DOCLING_FORMULA_ENRICHMENT` is enabled so the default v1/v1alpha
/// payload stays byte-compatible with upstream `_parse_pdf_remote`.
fn convert_options(format: &str, chunking: bool, formula_enrichment: bool) -> Value {
    let mut options = json!({
        "from_formats": [format],
        // RAGFlow's docling client asks for json+md+text; some
        // docling-serve versions only populate json_content.md_content.
        "to_formats": ["json", "md", "text"],
        // OCR is only meaningful for scanned PDFs and images; running
        // it on DOCX/XLSX would waste CPU and distort embedded text.
        "do_ocr": format == "pdf",
        "force_ocr": false,
        "table_mode": "fast",
        "image_export_mode": "placeholder",
        "do_chunking": chunking,
    });
    if chunking {
        options["chunking_options"] = json!({
            "max_tokens": 512,
            "overlap": 50,
            "tokenizer": "sentencepiece",
        });
    }
    if formula_enrichment {
        // docling-serve v1/v1alpha `ConvertDocumentsRequestOptions` field for
        // docling's `do_formula_enrichment` (CodeFormulaV2); upstream's local
        // path uses the same flag through `PdfPipelineOptions`.
        options["do_formula_enrichment"] = json!(true);
    }
    options
}

fn convert_payload(
    file_name: &str,
    encoded: &str,
    format: &str,
    chunking: bool,
    formula_enrichment: bool,
) -> Value {
    json!({
        "sources": [{
            "kind": "file",
            "filename": file_name,
            "base64_string": encoded,
        }],
        "options": convert_options(format, chunking, formula_enrichment),
    })
}

impl DoclingClient {
    pub fn new(config: DoclingConfig) -> Result<Self> {
        if config.server_url().is_empty() {
            anyhow::bail!("Docling requires DOCLING_SERVER_URL");
        }
        let client = reqwest::Client::builder()
            .timeout(config.timeout())
            .build()
            .map_err(|error| anyhow::anyhow!("Docling HTTP client: {error}"))?;
        Ok(Self { config, client })
    }

    pub fn from_env() -> Result<Option<Self>> {
        DoclingConfig::from_env()?.map(Self::new).transpose()
    }

    pub async fn check_installation(&self) -> bool {
        if self
            .probe_endpoint("/health", reqwest::Method::GET)
            .await
            .is_ok_and(|response| response.status() == reqwest::StatusCode::OK)
        {
            return true;
        }
        // RAGFlow also supports Docling deployments that expose API/docs endpoints.
        for endpoint in ["/openapi.json", "/docs", "/v1/convert/source"] {
            let response = match self.probe_endpoint(endpoint, reqwest::Method::HEAD).await {
                Ok(response) => Ok(response),
                Err(_) => self.probe_endpoint(endpoint, reqwest::Method::GET).await,
            };
            if response.is_ok_and(|response| {
                matches!(
                    response.status(),
                    reqwest::StatusCode::OK
                        | reqwest::StatusCode::MOVED_PERMANENTLY
                        | reqwest::StatusCode::FOUND
                        | reqwest::StatusCode::TEMPORARY_REDIRECT
                        | reqwest::StatusCode::PERMANENT_REDIRECT
                )
            }) {
                return true;
            }
        }
        false
    }

    async fn probe_endpoint(
        &self,
        endpoint: &str,
        method: reqwest::Method,
    ) -> reqwest::Result<reqwest::Response> {
        let mut request = self
            .client
            .request(method, format!("{}{endpoint}", self.config.server_url()))
            .timeout(Duration::from_secs(5));
        if let Some(api_key) = self.config.api_key() {
            request = request.bearer_auth(api_key);
        }
        request.send().await
    }

    /// Convert one supported document through the stable `v1` API, with a
    /// `v1alpha` fallback for older docling-serve deployments.
    pub async fn parse_file(&self, file_name: &str, data: &[u8]) -> Result<DoclingOutput> {
        if data.is_empty() {
            anyhow::bail!("[Docling] file content is empty");
        }
        let format = source_format(file_name).ok_or_else(|| {
            anyhow::anyhow!(
                "[Docling] unsupported input format for {file_name}; supported formats are PDF, DOCX, PPTX, XLSX, HTML and Markdown"
            )
        })?;
        let encoded = BASE64.encode(data);
        let formula_enrichment = self.config.formula_enrichment();
        // Upstream `_parse_pdf_remote` asks for native Docling chunking first
        // (512-token chunks, 50 overlap, sentencepiece tokenizer) and falls
        // back to a standard conversion payload when the server rejects it or
        // ignores the chunking options.
        let chunked_payload = if format == "pdf" {
            Some(convert_payload(
                file_name,
                &encoded,
                format,
                true,
                formula_enrichment,
            ))
        } else {
            None
        };
        let standard_payload = convert_payload(
            file_name,
            &encoded,
            format,
            false,
            formula_enrichment,
        );
        let mut chunk_errors: Vec<String> = Vec::new();
        if let Some(payload) = &chunked_payload {
            for endpoint in ["/v1/convert/source", "/v1alpha/convert/source"] {
                let endpoint_payload = payload_for_endpoint(payload, endpoint);
                match self.post_convert(endpoint, &endpoint_payload).await {
                    Ok(body) => {
                        if let Some(chunks) = chunks_from_response(&body) {
                            return Ok(DoclingOutput { content: chunks });
                        }
                        // Server ignored the chunking request (or returned no
                        // usable chunks): parse the same body as a standard
                        // conversion before falling back to a full retry.
                        match output_from_response(&body) {
                            Ok(output) => return Ok(output),
                            Err(error) => {
                                chunk_errors.push(format!("{endpoint}: {error}"));
                                break;
                            }
                        }
                    }
                    Err(error) => {
                        chunk_errors.push(format!("{endpoint}: {error}"));
                    }
                }
            }
        }
        let mut last_error = None;
        for endpoint in ["/v1/convert/source", "/v1alpha/convert/source"] {
            let endpoint_payload = payload_for_endpoint(&standard_payload, endpoint);
            match self.post_convert(endpoint, &endpoint_payload).await {
                Ok(body) => match output_from_response(&body) {
                    Ok(output) => return Ok(output),
                    Err(error) => last_error = Some(error.to_string()),
                },
                Err(error) => last_error = Some(error.to_string()),
            }
        }
        let mut message = last_error.unwrap_or_else(|| "unknown error".to_owned());
        if !chunk_errors.is_empty() {
            message = format!(
                "{message} (native chunking attempts: {})",
                chunk_errors.join(" | ")
            );
        }
        anyhow::bail!("Docling conversion failed: {message}")
    }

    /// Backwards-compatible PDF entry point used by the CLI and tests.
    pub async fn parse_pdf(&self, file_name: &str, data: &[u8]) -> Result<DoclingOutput> {
        self.parse_file(file_name, data).await
    }

    async fn post_convert(&self, endpoint: &str, payload: &Value) -> Result<String> {
        let mut request = self
            .client
            .post(format!("{}{}", self.config.server_url(), endpoint))
            .json(payload);
        if let Some(api_key) = self.config.api_key() {
            request = request.bearer_auth(api_key);
        }
        let response = request
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("Docling submit: {error}"))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|error| anyhow::anyhow!("Docling response read: {error}"))?;
        if !status.is_success() {
            anyhow::bail!("Docling HTTP {status}: {body}");
        }
        Ok(body)
    }
}

/// Extract native Docling chunk text: a top-level array, `results[].text`, or
/// `results[].chunk.text` / `chunks[].text` (upstream `_parse_pdf_remote`).
fn chunks_from_response(body: &str) -> Option<String> {
    let payload: Value = serde_json::from_str(body).ok()?;
    let items: Vec<&Value> = if let Some(array) = payload.as_array() {
        array.iter().collect()
    } else if let Some(results) = payload.get("results").and_then(Value::as_array) {
        results.iter().collect()
    } else if let Some(chunks) = payload.get("chunks").and_then(Value::as_array) {
        chunks.iter().collect()
    } else {
        return None;
    };
    if items.is_empty() {
        return None;
    }
    let mut texts = Vec::new();
    for item in items {
        let text = item
            .get("text")
            .and_then(Value::as_str)
            .or_else(|| {
                item.get("chunk")
                    .and_then(|chunk| chunk.get("text"))
                    .and_then(Value::as_str)
            })
            .unwrap_or_default()
            .trim();
        if !text.is_empty() {
            texts.push(text.to_string());
        }
    }
    (!texts.is_empty()).then(|| texts.join("\n\n"))
}

fn output_from_response(body: &str) -> Result<DoclingOutput> {
    let payload = serde_json::from_str::<DoclingResponse>(body)
        .map_err(|error| anyhow::anyhow!("Docling response decode: {error}"))?;
    let content = payload.content();
    if content.trim().is_empty() {
        anyhow::bail!("Docling returned no usable document content");
    }
    Ok(DoclingOutput { content })
}

#[derive(Deserialize, Default)]
struct DoclingResponse {
    #[serde(default)]
    document: Option<ExportDocument>,
    #[serde(default)]
    documents: Vec<ExportDocument>,
    #[serde(default)]
    results: Vec<Value>,
}

impl DoclingResponse {
    fn content(&self) -> String {
        let mut docs = Vec::new();
        if let Some(document) = &self.document {
            docs.push(document.clone());
        }
        docs.extend(self.documents.clone());
        for result in &self.results {
            // Upstream `_extract_remote_document_entries` accepts `results[]`
            // carrying `document`, `result`, or the document fields directly.
            let candidate = result
                .get("document")
                .or_else(|| result.get("result"))
                .unwrap_or(result);
            if let Ok(document) = serde_json::from_value::<ExportDocument>(candidate.clone()) {
                docs.push(document);
            }
        }
        let mut parts = Vec::new();
        for document in docs {
            if let Some(markdown) = document.md_content.as_deref() {
                if !markdown.trim().is_empty() {
                    parts.push(markdown.to_owned());
                    continue;
                }
            }
            if let Some(text) = document.text_content.as_deref() {
                if !text.trim().is_empty() {
                    parts.push(text.to_owned());
                    continue;
                }
            }
            // Upstream only consults `json_content.md_content` while no
            // sections have been collected yet (global `not sections`).
            if parts.is_empty()
                && let Some(markdown) = document
                .json_content
                .as_ref()
                .and_then(|value| value.get("md_content"))
                .and_then(Value::as_str)
            {
                if !markdown.trim().is_empty() {
                    parts.push(markdown.to_owned());
                }
            }
        }
        parts.join("\n\n")
    }
}

#[derive(Deserialize, Clone, Default)]
struct ExportDocument {
    md_content: Option<String>,
    text_content: Option<String>,
    json_content: Option<Value>,
}

/// Convert one document with the embedded Rust port of Docling
/// (`docling-project/docling.rs`). This is the default layout engine and
/// needs no Python, service or model download for the declarative formats and
/// the PDF text layer.
pub fn convert_embedded(
    name: &str,
    data: &[u8],
    media_type: Option<&str>,
) -> Result<DoclingOutput> {
    convert_embedded_with_options(name, data, media_type, formula_enrichment_enabled())
}

fn convert_embedded_with_options(
    name: &str,
    data: &[u8],
    media_type: Option<&str>,
    formula_enrichment: bool,
) -> Result<DoclingOutput> {
    let source = ::docling::SourceDocument::from_named_bytes(name, data.to_vec(), media_type)
        .map_err(|error| {
            anyhow::anyhow!(
                "[Docling] cannot load {name}: {error}. Supported input formats include PDF, DOCX, PPTX, XLSX, HTML, Markdown, CSV and plain text."
            )
        })?;
    // `pdf-text` is the pure-Rust PDF path compiled into RayRAG by default:
    // text layer, line reconstruction and page structure without ONNX models.
    let converter = ::docling::DocumentConverter::new();
    #[cfg(feature = "docling-ml")]
    let converter = {
        // The optional `docling-ml` feature turns on the full layout,
        // TableFormer and OCR pipeline (requires the Docling model files);
        // `text_layer_only(false)` restores docling's default full conversion.
        converter.text_layer_only(false)
    };
    #[cfg(not(feature = "docling-ml"))]
    let converter = converter.text_layer_only(true);
    #[cfg(not(feature = "docling-ml"))]
    if formula_enrichment {
        tracing::warn!(
            %name,
            "DOCLING_FORMULA_ENRICHMENT is enabled but this build uses the text-layer-only Docling engine; build with `--features docling-ml` and install the CodeFormulaV2 models for local formula decoding"
        );
    }
    let converter = converter.do_formula_enrichment(formula_enrichment);
    let result = converter.convert(source).map_err(|error| {
        anyhow::anyhow!(
            "[Docling] conversion failed for {name}: {error}. Check that the file is a valid, unencrypted document; scanned PDFs need the optional docling-ml build with OCR models."
        )
    })?;
    let content = render_typed_markdown(&result.document);
    if content.trim().is_empty() {
        anyhow::bail!(
            "[Docling] produced no text for {name}. The file may be a scanned/image-only PDF; build RayRAG with the `docling-ml` feature and install the Docling OCR models, or upload a text-based PDF/DOCX."
        );
    }
    Ok(DoclingOutput { content })
}

/// True when a node (or a rendered child) is a table, picture or chart that
/// RayRAG types with `<!--TABLE_START-->` / `<!--IMAGE_START-->` markers.
fn node_has_typed_markup(node: &::docling::Node) -> bool {
    use ::docling::Node;
    match node {
        Node::Table(_) | Node::Picture { .. } | Node::Chart { .. } => true,
        Node::Group { children, .. }
        | Node::TrackItem { children, .. }
        | Node::PictureChildren(children) => children.iter().any(node_has_typed_markup),
        Node::ScriptText { inner, .. }
        | Node::Commented { inner, .. }
        | Node::Located { inner, .. }
        | Node::Prov { inner, .. }
        | Node::Track { inner, .. } => node_has_typed_markup(inner),
        // Furniture, doclang-only and invisible markers are omitted from the
        // Markdown export, so they do not trigger the typed renderer.
        _ => false,
    }
}

fn empty_like_document(template: &::docling::DoclingDocument) -> ::docling::DoclingDocument {
    let mut document = ::docling::DoclingDocument::new(template.name.clone());
    document.strict_markdown = template.strict_markdown;
    document.compact_tables = template.compact_tables;
    document.picture_alt_text = template.picture_alt_text;
    document
}

/// Serialize one node through docling's own Markdown serializer so headings,
/// lists, code, formulas and tables keep Docling's exact spelling.
fn node_markdown(node: &::docling::Node, template: &::docling::DoclingDocument) -> String {
    let mut document = empty_like_document(template);
    document.push(node.clone());
    document.export_to_markdown()
}

/// Render embedded Docling output, wrapping tables and pictures in RayRAG's
/// typed content markers (matching upstream `_transfer_to_tables`: tables as
/// HTML/markdown table sections, pictures as their caption or image label).
/// Pure-text documents keep Docling's Markdown export unchanged.
fn render_typed_markdown(document: &::docling::DoclingDocument) -> String {
    if !document.nodes.iter().any(node_has_typed_markup) {
        return document.export_to_markdown();
    }
    let mut blocks = Vec::new();
    collect_markdown_blocks(&document.nodes, document, &mut blocks);
    blocks.join("\n\n")
}

fn collect_markdown_blocks(
    nodes: &[::docling::Node],
    document: &::docling::DoclingDocument,
    blocks: &mut Vec<String>,
) {
    use ::docling::Node;
    let mut index = 0;
    while index < nodes.len() {
        match &nodes[index] {
            Node::Table(table) => {
                let markdown = node_markdown(&Node::Table(table.clone()), document);
                let markdown = markdown.trim();
                if !markdown.is_empty() {
                    blocks.push(format!(
                        "<!--TABLE_START-->\n{markdown}\n<!--TABLE_END-->"
                    ));
                }
                index += 1;
            }
            Node::Picture {
                caption,
                description,
                ..
            } => {
                let label = caption
                    .as_deref()
                    .map(str::trim)
                    .filter(|caption| !caption.is_empty())
                    .map(str::to_owned)
                    .or_else(|| {
                        description
                            .as_ref()
                            .map(|description| description.text.trim().to_owned())
                            .filter(|text| !text.is_empty())
                    })
                    .unwrap_or_else(|| "[Image]".to_owned());
                blocks.push(format!("<!--IMAGE_START-->\n{label}\n<!--IMAGE_END-->"));
                index += 1;
            }
            Node::Chart { kind, caption, .. } => {
                let label = caption
                    .as_deref()
                    .map(str::trim)
                    .filter(|caption| !caption.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("[Chart: {kind}]"));
                blocks.push(format!("<!--IMAGE_START-->\n{label}\n<!--IMAGE_END-->"));
                index += 1;
            }
            Node::Group { children, .. } => {
                collect_markdown_blocks(children, document, blocks);
                index += 1;
            }
            Node::TrackItem {
                caption, children, ..
            } => {
                if let Some(caption) = caption
                    .as_deref()
                    .map(str::trim)
                    .filter(|caption| !caption.is_empty())
                {
                    blocks.push(caption.to_owned());
                }
                collect_markdown_blocks(children, document, blocks);
                index += 1;
            }
            Node::Commented { inner, .. }
            | Node::Located { inner, .. }
            | Node::Prov { inner, .. }
            | Node::Track { inner, .. }
            | Node::ScriptText { inner, .. } => {
                collect_markdown_blocks(std::slice::from_ref(inner), document, blocks);
                index += 1;
            }
            Node::ListItem { .. } => {
                // Keep consecutive list items in one serializer pass so
                // Markdown list grouping matches Docling's own output.
                let start = index;
                index += 1;
                while index < nodes.len() && matches!(nodes[index], Node::ListItem { .. }) {
                    index += 1;
                }
                let mut list_document = empty_like_document(document);
                for node in &nodes[start..index] {
                    list_document.push(node.clone());
                }
                let markdown = list_document.export_to_markdown();
                if !markdown.trim().is_empty() {
                    blocks.push(markdown.trim().to_owned());
                }
            }
            // Matches Docling's default Markdown export: furniture, notes,
            // page markers, anchors and picture-child text are omitted.
            Node::Furniture { .. }
            | Node::PageFurniture { .. }
            | Node::FurnitureText { .. }
            | Node::DoclangOnly(_)
            | Node::PictureChildren(_)
            | Node::PageBreak
            | Node::PageInfo { .. }
            | Node::Anchor { .. }
            | Node::ProvContinuation { .. } => {
                index += 1;
            }
            node => {
                let markdown = node_markdown(node, document);
                if !markdown.trim().is_empty() {
                    blocks.push(markdown.trim().to_owned());
                }
                index += 1;
            }
        }
    }
}

/// Attach the PDF outline tree (upstream `extract_pdf_outlines`) as the
/// transient `__outline__` metadata consumed by RayRAG's title chunker.
pub fn attach_pdf_outline(document: &mut Document, name: &str, data: &[u8]) {
    if source_format(name) != Some("pdf") {
        return;
    }
    if let Ok(outlines) = crate::parser::pdf::PdfParser::extract_outlines(data) {
        if !outlines.is_empty() {
            if let Ok(encoded) = serde_json::to_string(&outlines) {
                document
                    .metadata
                    .insert(crate::chunk::OUTLINE_METADATA.to_string(), encoded);
            }
        }
    }
}

/// Embedded Docling converter used when no remote `docling-serve` is configured.
#[derive(Default)]
pub struct DoclingParser;

impl DoclingParser {
    pub fn new() -> Self {
        Self
    }
}

impl Parse for DoclingParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        let mime = super::mime_from_extension(name).unwrap_or("application/octet-stream");
        let output = convert_embedded(name, data, Some(mime))?;
        let mut document = new_document(name, output.content, mime, data.len());
        attach_pdf_outline(&mut document, name, data);
        Ok(document)
    }
}


