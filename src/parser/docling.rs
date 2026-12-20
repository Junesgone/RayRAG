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
}

impl std::fmt::Debug for DoclingConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DoclingConfig")
            .field("server_url", &self.server_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("timeout", &self.timeout)
            .finish()
    }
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
        });
        let sources = json!([{
            "kind": "file",
            "filename": file_name,
            "base64_string": encoded,
        }]);
        // Upstream `_parse_pdf_remote` asks for native Docling chunking first
        // (512-token chunks, 50 overlap, sentencepiece tokenizer) and falls
        // back to a standard conversion payload when the server rejects it or
        // ignores the chunking options.
        let chunked_payload = if format == "pdf" {
            let mut chunk_options = options.clone();
            chunk_options["do_chunking"] = json!(true);
            chunk_options["chunking_options"] = json!({
                "max_tokens": 512,
                "overlap": 50,
                "tokenizer": "sentencepiece",
            });
            Some(json!({"sources": sources, "options": chunk_options}))
        } else {
            None
        };
        options["do_chunking"] = json!(false);
        let standard_payload = json!({"sources": sources, "options": options});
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
    let result = converter.convert(source).map_err(|error| {
        anyhow::anyhow!(
            "[Docling] conversion failed for {name}: {error}. Check that the file is a valid, unencrypted document; scanned PDFs need the optional docling-ml build with OCR models."
        )
    })?;
    let content = result.document.export_to_markdown();
    if content.trim().is_empty() {
        anyhow::bail!(
            "[Docling] produced no text for {name}. The file may be a scanned/image-only PDF; build RayRAG with the `docling-ml` feature and install the Docling OCR models, or upload a text-based PDF/DOCX."
        );
    }
    Ok(DoclingOutput { content })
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
        Ok(new_document(name, output.content, mime, data.len()))
    }
}


