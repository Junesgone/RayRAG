//! Docling parser — IBM Docling-compatible document parsing.
//!
//! RayRAG keeps a lightweight Rust-native fallback (PDF text, DOCX tables,
//! generic text) for environments without a Docling service. The full Docling
//! pipeline is available through `docling-serve` and is selected with the
//! `Docling` layout recognizer plus `DOCLING_SERVER_URL`.
//!
//! The embedded converter (`docling` crate) always handles DOCX/XLSX/PPTX/
//! HTML/Markdown/email and the PDF text layer (`pdf-text`: no models, no
//! native runtime). Building with `--features docling-ml` swaps in the full
//! PDF/image pipeline from `docling/pdf` (layout model, TableFormer, OCR and
//! optional CodeFormula). At runtime the models are resolved from `.models/`
//! (working directory), the `DOCLING_RS_MODELS_DIR` directory override, or
//! next to the executable; per-model env overrides such as
//! `DOCLING_LAYOUT_ONNX` win over all of those. When the layout model is
//! missing, conversion safely falls back to the PDF text layer with a warning.

use crate::parser::{Parse, new_document};
use crate::{Document, Result};
use crate::common::constants::ParseMethod;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde_json::{Value, json};
use std::collections::HashMap;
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
        tracing::warn!(
            server_url = %self.config.server_url(),
            "Docling external server not reachable"
        );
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
        self.parse_file_with_method(file_name, data, ParseMethod::Raw)
            .await
    }

    /// Remote conversion honoring RAGFlow's `parse_method` section shape
    /// (`docling_parser.py::_parse_pdf_remote` -> `_sections_from_remote_text`).
    pub async fn parse_file_with_method(
        &self,
        file_name: &str,
        data: &[u8],
        parse_method: ParseMethod,
    ) -> Result<DoclingOutput> {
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
                        if let Some(chunks) = chunk_texts_from_response(&body) {
                            return Ok(DoclingOutput {
                                content: render_remote_sections(&chunks, parse_method),
                            });
                        }
                        tracing::warn!(
                            endpoint,
                            "Docling server ignored the native chunking request; treating the response as a standard conversion"
                        );
                        // Server ignored the chunking request (or returned no
                        // usable chunks): parse the same body as a standard
                        // conversion before falling back to a full retry.
                        match output_from_response_with_method(&body, parse_method) {
                            Ok(output) => return Ok(output),
                            Err(error) => {
                                chunk_errors.push(format!("{endpoint}: {error}"));
                                break;
                            }
                        }
                    }
                    Err(error) => {
                        tracing::warn!(
                            endpoint,
                            %error,
                            "Docling server rejected native chunking parameters; falling back"
                        );
                        chunk_errors.push(format!("{endpoint}: {error}"));
                    }
                }
            }
        }
        let mut last_error = None;
        for endpoint in ["/v1/convert/source", "/v1alpha/convert/source"] {
            let endpoint_payload = payload_for_endpoint(&standard_payload, endpoint);
            match self.post_convert(endpoint, &endpoint_payload).await {
                Ok(body) => match output_from_response_with_method(&body, parse_method) {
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

    /// PDF entry point carrying the RAGFlow `parse_method` section shape.
    pub async fn parse_pdf_with_method(
        &self,
        file_name: &str,
        data: &[u8],
        parse_method: ParseMethod,
    ) -> Result<DoclingOutput> {
        self.parse_file_with_method(file_name, data, parse_method)
            .await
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
fn chunk_texts_from_response(body: &str) -> Option<Vec<String>> {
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
    (!texts.is_empty()).then_some(texts)
}

fn chunks_from_response(body: &str) -> Option<String> {
    chunk_texts_from_response(body).map(|texts| texts.join("\n\n"))
}

/// Serialize one remote Docling text entry as a section for `parse_method`,
/// mirroring `_sections_from_remote_text`: `manual`/`pipeline` produce
/// `(text, "text", "")`, `paper` produces `(text, "text")`, and every other
/// caller keeps the plain `(text, "")` 2-tuple. RayRAG encodes the section
/// layout type as a `[type] ` prefix, like its other typed-section adapters.
fn render_remote_section(text: &str, parse_method: ParseMethod) -> String {
    let text = text.trim();
    match parse_method {
        ParseMethod::Manual | ParseMethod::Pipeline | ParseMethod::Paper => {
            format!("[text] {text}")
        }
        _ => text.to_owned(),
    }
}

fn render_remote_sections(parts: &[String], parse_method: ParseMethod) -> String {
    parts
        .iter()
        .map(|part| render_remote_section(part, parse_method))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn output_from_response(body: &str) -> Result<DoclingOutput> {
    output_from_response_with_method(body, ParseMethod::Raw)
}

fn output_from_response_with_method(
    body: &str,
    parse_method: ParseMethod,
) -> Result<DoclingOutput> {
    let payload = serde_json::from_str::<Value>(body)
        .map_err(|error| anyhow::anyhow!("Docling response decode: {error}"))?;
    let content = content_from_response(&payload, parse_method);
    if content.trim().is_empty() {
        anyhow::bail!("Docling returned no usable document content");
    }
    Ok(DoclingOutput { content })
}

fn content_from_response(payload: &Value, parse_method: ParseMethod) -> String {
    let mut parts = Vec::new();
    for document in extract_remote_document_entries(payload) {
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
    render_remote_sections(&parts, parse_method)
}

/// Upstream `_extract_remote_document_entries`: one response shape wins in
/// priority order (`document`, then `documents`, then `results`); entries from
/// different branches are not merged.
fn extract_remote_document_entries(payload: &Value) -> Vec<ExportDocument> {
    if !payload.is_object() {
        return Vec::new();
    }
    if let Some(document) = payload.get("document").filter(|value| value.is_object()) {
        return vec![export_document(document)];
    }
    if let Some(documents) = payload.get("documents").and_then(Value::as_array) {
        return documents
            .iter()
            .filter(|value| value.is_object())
            .map(export_document)
            .collect();
    }
    if let Some(results) = payload.get("results").and_then(Value::as_array) {
        let mut documents = Vec::new();
        for item in results {
            if !item.is_object() {
                continue;
            }
            // Upstream `_extract_remote_document_entries` accepts `results[]`
            // carrying `document`, `result`, or the document fields directly.
            let candidate = item
                .get("document")
                .filter(|value| value.is_object())
                .or_else(|| item.get("result").filter(|value| value.is_object()))
                .unwrap_or(item);
            documents.push(export_document(candidate));
        }
        return documents;
    }
    Vec::new()
}

#[derive(Clone, Default)]
struct ExportDocument {
    md_content: Option<String>,
    text_content: Option<String>,
    json_content: Option<Value>,
}

fn export_document(value: &Value) -> ExportDocument {
    ExportDocument {
        md_content: value
            .get("md_content")
            .and_then(Value::as_str)
            .map(str::to_owned),
        text_content: value
            .get("text_content")
            .and_then(Value::as_str)
            .map(str::to_owned),
        json_content: value
            .get("json_content")
            .filter(|value| value.is_object())
            .cloned(),
    }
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
    convert_embedded_with_method(
        name,
        data,
        media_type,
        formula_enrichment,
        ParseMethod::Raw,
    )
}

/// Model directory override understood by the embedded Docling engine
/// (`docling-core`'s asset resolver also checks the working directory's
/// `.models/` and the executable directory, one level up).
#[cfg(feature = "docling-ml")]
const DOCLING_MODELS_DIR_ENV: &str = "DOCLING_RS_MODELS_DIR";

/// Human-readable summary of where the embedded engine looks for models.
#[cfg(feature = "docling-ml")]
fn embedded_model_dir_hint() -> String {
    model_dir_hint_from(std::env::var(DOCLING_MODELS_DIR_ENV).ok().as_deref())
}

#[cfg(feature = "docling-ml")]
fn model_dir_hint_from(value: Option<&str>) -> String {
    match value.map(str::trim).filter(|dir| !dir.is_empty()) {
        Some(dir) => format!("{DOCLING_MODELS_DIR_ENV}={dir}"),
        _ => ".models/ under the working directory (or set DOCLING_RS_MODELS_DIR)".to_string(),
    }
}

/// ML stages beyond the layout model. A missing file degrades just that stage
/// (tables fall back to geometry, OCR is skipped) instead of failing the
/// whole conversion; the tuple is `(inventory stage, per-model env override)`.
#[cfg(feature = "docling-ml")]
const EMBEDDED_ML_DEGRADABLE_STAGES: &[(&str, &str)] = &[
    ("tableformer.encoder", "DOCLING_TABLEFORMER_ENCODER"),
    ("tableformer.decoder", "DOCLING_TABLEFORMER_DECODER"),
    ("tableformer.bbox", "DOCLING_TABLEFORMER_BBOX"),
    ("ocr.rec", "DOCLING_OCR_REC_ONNX"),
    ("ocr.dict", "DOCLING_OCR_DICT"),
    ("ocr.textline_ori", "DOCLING_OCR_TEXTLINE_ORI_ONNX"),
];

/// Resolve a `.models/...` asset with the same order as `docling-core`'s asset
/// resolver: working directory, `DOCLING_RS_MODELS_DIR`, then the executable
/// directory and its parent. `None` when no candidate exists.
#[cfg(feature = "docling-ml")]
fn resolve_model_asset_in(
    rel: &str,
    cwd: &std::path::Path,
    models_dir: Option<&std::path::Path>,
    exe_dir: Option<&std::path::Path>,
) -> Option<std::path::PathBuf> {
    if cwd.join(rel).exists() {
        return Some(std::path::PathBuf::from(rel));
    }
    if let Some(stripped) = rel.strip_prefix(".models/")
        && let Some(dir) = models_dir
    {
        let candidate = dir.join(stripped);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    if let Some(dir) = exe_dir {
        for base in [Some(dir), dir.parent()].into_iter().flatten() {
            let candidate = base.join(rel);
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Resolve the OCR text detector (`DOCLING_OCR_DET_ONNX` or
/// `.models/ocr_det.onnx`). `docling::model_inventory()` does not list the
/// detector stage, so the RayRAG preflight checks it explicitly to report a
/// missing detector alongside the inventory-backed stages.
#[cfg(feature = "docling-ml")]
fn ocr_det_model_path() -> String {
    if let Some(path) = std::env::var("DOCLING_OCR_DET_ONNX")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return path;
    }
    const REL: &str = ".models/ocr_det.onnx";
    let cwd = std::env::current_dir().unwrap_or_default();
    let models_dir = std::env::var(DOCLING_MODELS_DIR_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from);
    let exe = std::env::current_exe()
        .ok()
        .and_then(|path| path.canonicalize().ok());
    let exe_dir = exe.as_deref().and_then(std::path::Path::parent);
    resolve_model_asset_in(REL, &cwd, models_dir.as_deref(), exe_dir)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_else(|| REL.to_string())
}

/// Runtime state of the embedded ML model files (`docling-ml` builds).
#[cfg(feature = "docling-ml")]
#[derive(Debug, Clone)]
struct EmbeddedMlModelState {
    /// The layout model is the pipeline's hard requirement; everything else
    /// degrades gracefully inside `docling-pdf`.
    layout_found: bool,
    layout_path: String,
    missing_stages: Vec<(&'static str, &'static str)>,
    /// `DOCLING_OCR_DET_ONNX` or `.models/ocr_det.onnx` when the detector is
    /// missing (the engine's `model_inventory()` does not list this stage).
    ocr_det_missing: Option<String>,
}

#[cfg(feature = "docling-ml")]
impl EmbeddedMlModelState {
    /// Inspect the engine's own asset resolution (`docling::model_inventory`)
    /// without loading any ONNX session.
    fn detect() -> Self {
        let inventory = ::docling::model_inventory();
        let layout = inventory.iter().find(|entry| entry.stage == "layout");
        let missing_stages = EMBEDDED_ML_DEGRADABLE_STAGES
            .iter()
            .filter(|(stage, _)| {
                !inventory
                    .iter()
                    .any(|entry| entry.stage == *stage && entry.found)
            })
            .copied()
            .collect();
        let ocr_det = ocr_det_model_path();
        let ocr_det_missing =
            (!std::path::Path::new(&ocr_det).exists()).then_some(ocr_det);
        Self {
            layout_found: layout.is_some_and(|entry| entry.found),
            layout_path: layout
                .map(|entry| entry.path.clone())
                .unwrap_or_else(|| ".models/layout_heron.onnx".to_string()),
            missing_stages,
            ocr_det_missing,
        }
    }

    /// Missing stages with their per-model env override, for the warning.
    fn degraded_hint(&self) -> String {
        let mut hints: Vec<String> = self
            .missing_stages
            .iter()
            .map(|(stage, env_key)| format!("{stage} ({env_key})"))
            .collect();
        if self.ocr_det_missing.is_some() {
            hints.push("ocr.det (DOCLING_OCR_DET_ONNX)".to_string());
        }
        hints.join(", ")
    }
}

/// Log the ML model diagnostics once per process so batch ingestion of scanned
/// PDFs does not repeat the same warning for every document.
#[cfg(feature = "docling-ml")]
fn warn_embedded_ml_models_once(state: &EmbeddedMlModelState) {
    use std::sync::OnceLock;
    static LAYOUT_WARNED: OnceLock<()> = OnceLock::new();
    static DEGRADED_WARNED: OnceLock<()> = OnceLock::new();
    if !state.layout_found {
        if LAYOUT_WARNED.set(()).is_ok() {
            tracing::warn!(
                layout_model = %state.layout_path,
                models = %embedded_model_dir_hint(),
                "Docling ML layout model not found; falling back to the text-layer-only PDF path. Digital PDFs still parse; scanned PDFs need the Docling ONNX models (layout, TableFormer, OCR) under .models/ or DOCLING_RS_MODELS_DIR (fetch with scripts/fetch-docling-models.sh, verify with its --verify-only flag), with per-model overrides such as DOCLING_LAYOUT_ONNX"
            );
        }
    } else if (!state.missing_stages.is_empty() || state.ocr_det_missing.is_some())
        && DEGRADED_WARNED.set(()).is_ok()
    {
        tracing::warn!(
            missing = %state.degraded_hint(),
            models = %embedded_model_dir_hint(),
            "Docling ML models are only partially installed; table regions without TableFormer fall back to geometry and OCR stages without their models are skipped. Inspect the set with scripts/fetch-docling-models.sh --models-dir <dir> --verify-only"
        );
    }
}

/// Whether a CodeFormula model graph (`vision*.onnx`) exists in `dir`.
#[cfg(feature = "docling-ml")]
fn dir_has_code_formula_models(dir: &std::path::Path) -> bool {
    ["vision.onnx", "vision_int8.onnx"]
        .iter()
        .any(|file| dir.join(file).exists())
}

/// Whether the CodeFormula graphs are discoverable through the same chain the
/// engine uses: `DOCLING_CODE_FORMULA_DIR`, else `.models/code_formula`
/// under the working directory, `DOCLING_RS_MODELS_DIR`, or the executable.
#[cfg(feature = "docling-ml")]
fn code_formula_models_present() -> bool {
    if let Ok(dir) = std::env::var("DOCLING_CODE_FORMULA_DIR") {
        let dir = dir.trim();
        if !dir.is_empty() {
            return dir_has_code_formula_models(std::path::Path::new(dir));
        }
    }
    if dir_has_code_formula_models(std::path::Path::new(".models/code_formula")) {
        return true;
    }
    if let Ok(dir) = std::env::var(DOCLING_MODELS_DIR_ENV) {
        let dir = dir.trim();
        if !dir.is_empty()
            && dir_has_code_formula_models(&std::path::Path::new(dir).join("code_formula"))
        {
            return true;
        }
    }
    if let Ok(exe) = std::env::current_exe().and_then(|path| path.canonicalize()) {
        if let Some(dir) = exe.parent() {
            if dir_has_code_formula_models(&dir.join(".models/code_formula")) {
                return true;
            }
            if let Some(parent) = dir.parent()
                && dir_has_code_formula_models(&parent.join(".models/code_formula"))
            {
                return true;
            }
        }
    }
    false
}

/// Embedded conversion with RAGFlow's `parse_method` section shape. Typed
/// callers (`manual`/`pipeline`/`paper`) get each text/equation block prefixed
/// with its layout type (`[text] ` / `[equation] `); tables and pictures stay
/// typed marker sections, matching upstream `_transfer_to_tables`.
#[cfg(feature = "docling-ml")]
const EMBEDDED_SCANNED_GUIDANCE: &str =
    "install the Docling ONNX models with scripts/fetch-docling-models.sh (layout, TableFormer, OCR) under .models/ or DOCLING_RS_MODELS_DIR, or upload a text-based document";
#[cfg(not(feature = "docling-ml"))]
const EMBEDDED_SCANNED_GUIDANCE: &str =
    "build RayRAG with `--features docling-ml`, fetch the Docling ONNX models with scripts/fetch-docling-models.sh under .models/ or DOCLING_RS_MODELS_DIR, or upload a text-based PDF/DOCX";

pub fn convert_embedded_with_method(
    name: &str,
    data: &[u8],
    media_type: Option<&str>,
    formula_enrichment: bool,
    parse_method: ParseMethod,
) -> Result<DoclingOutput> {
    let source = ::docling::SourceDocument::from_named_bytes(name, data.to_vec(), media_type)
        .map_err(|error| {
            anyhow::anyhow!(
                "[Docling] cannot load {name}: {error}. Supported input formats include PDF, DOCX, PPTX, XLSX, HTML, Markdown, CSV and plain text."
            )
        })?;
    // `pdf-text` is the pure-Rust PDF path compiled into RayRAG by default:
    // text layer, line reconstruction and page structure without ONNX models.
    let is_pdf = source_format(name) == Some("pdf");
    #[cfg(feature = "docling-ml")]
    let (converter, layout_fallback) = {
        // The optional `docling-ml` feature turns on the full layout,
        // TableFormer and OCR pipeline. It needs the Docling model files:
        // without the layout model the engine would fail every PDF, so fall
        // back to the safe text-layer-only path and say why.
        let state = EmbeddedMlModelState::detect();
        if is_pdf {
            warn_embedded_ml_models_once(&state);
        }
        let layout_found = state.layout_found;
        if layout_found {
            (
                ::docling::DocumentConverter::new().text_layer_only(false),
                false,
            )
        } else {
            (
                ::docling::DocumentConverter::new().text_layer_only(true),
                is_pdf,
            )
        }
    };
    #[cfg(not(feature = "docling-ml"))]
    let (converter, layout_fallback) = (
        ::docling::DocumentConverter::new().text_layer_only(true),
        false,
    );
    #[cfg(not(feature = "docling-ml"))]
    if formula_enrichment {
        tracing::warn!(
            %name,
            "DOCLING_FORMULA_ENRICHMENT is enabled but this build uses the text-layer-only Docling engine; build with `--features docling-ml` and install the CodeFormulaV2 models for local formula decoding"
        );
    }
    #[cfg(feature = "docling-ml")]
    if formula_enrichment && !layout_fallback {
        use std::sync::OnceLock;
        static FORMULA_WARNED: OnceLock<()> = OnceLock::new();
        if !code_formula_models_present() && FORMULA_WARNED.set(()).is_ok() {
            tracing::warn!(
                %name,
                models = %embedded_model_dir_hint(),
                "DOCLING_FORMULA_ENRICHMENT is enabled but the CodeFormula models (.models/code_formula/vision*.onnx) were not found; formula enrichment will be skipped (set DOCLING_CODE_FORMULA_DIR to the model directory)"
            );
        }
    }
    let converter = converter.do_formula_enrichment(formula_enrichment);
    let result = converter.convert(source).map_err(|error| {
        anyhow::anyhow!(
            "[Docling] conversion failed for {name}: {error}. Check that the file is a valid, unencrypted document; scanned PDFs need the full Docling pipeline ({EMBEDDED_SCANNED_GUIDANCE})."
        )
    })?;
    // docling 2.127 records unreadable PDF pages as PageSkipped notices and
    // returns PartialSuccess with the remaining pages. RayRAG must not hide a
    // skipped page: fail the embedded path so the caller's PDF parser can
    // report the exact page and repair guidance (or fall back to OCR).
    if result.status != ::docling::ConversionStatus::Success {
        let details = result
            .errors
            .iter()
            .map(|error| error.describe())
            .collect::<Vec<_>>()
            .join("; ");
        let details = if details.is_empty() {
            "conversion reported partial success".to_string()
        } else {
            details
        };
        if is_pdf || result.status == ::docling::ConversionStatus::Failure {
            anyhow::bail!(
                "[Docling] conversion did not complete for {name}: {details}. Repair or export the PDF with embedded fonts and a ToUnicode map, upload it again, or select a configured OCR parser."
            );
        }
        tracing::warn!(
            %name,
            details = %details,
            "Docling conversion completed partially; continuing with the parsed content"
        );
    }
    // Docling 2.127's text-layer PDF path keeps sparse/broken pages instead of
    // failing: damaged page streams, broken `/ToUnicode` maps and image-only
    // pages are silently dropped or approximated. Validate those conditions
    // with RayRAG's native PDF checker so the pipeline can fall back to the
    // native parser and surface its exact repair guidance.
    if is_pdf {
        let allow_visual_pages = cfg!(feature = "docling-ml") && !layout_fallback;
        crate::parser::pdf::validate_embedded_docling_pdf(
            name,
            data,
            allow_visual_pages,
            &result.empty_pages(),
        )?;
    }
    // PDF pages carry page boxes and element provenance; pass the PDF page
    // sizes so position tags can be emitted even when a document walks items
    // before its `PageInfo` marker. Other formats declare no geometry.
    let page_sizes = if is_pdf {
        crate::parser::pdf_text::pdf_page_sizes(data)
    } else {
        Vec::new()
    };
    let content =
        render_typed_markdown_with_method(&result.document, &page_sizes, parse_method);
    if content.trim().is_empty() {
        let fallback_note = if layout_fallback {
            " The Docling layout model was not found; install the ONNX models under .models/ or set DOCLING_RS_MODELS_DIR."
        } else {
            ""
        };
        anyhow::bail!(
            "[Docling] produced no text for {name}. The file may be a scanned/image-only PDF or contain no typed sections for this parse method; {EMBEDDED_SCANNED_GUIDANCE}.{fallback_note}"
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
        Node::Group {
            layer, children, ..
        } => layer.is_none() && children.iter().any(node_has_typed_markup),
        Node::TrackItem { children, .. } | Node::PictureChildren(children) => {
            children.iter().any(node_has_typed_markup)
        }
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
    render_typed_markdown_with_method(document, &[], ParseMethod::Raw)
}

/// Docling's layout provenance uses a 0–511 grid relative to the current
/// page (upstream docling-core's `MarkdownParams.location_resolution`).
const DOCLING_LOCATION_GRID: f64 = 512.0;

/// Page geometry collected while walking a Docling document, used to project
/// Docling provenance into RayRAG's top-left PDF-point position tags.
#[derive(Default)]
struct DoclingLayout {
    page_sizes: HashMap<usize, (f64, f64)>,
    current_page: usize,
    next_page: usize,
}

impl DoclingLayout {
    fn with_page_sizes(page_sizes: &[Option<(f64, f64)>]) -> Self {
        let mut layout = Self::default();
        for (index, size) in page_sizes.iter().enumerate() {
            if let Some((width, height)) = size
                && *width > 0.0
                && *height > 0.0
            {
                layout.page_sizes.insert(index + 1, (*width, *height));
            }
        }
        layout
    }

    fn observe_page_info(&mut self, page_no: usize, width: f32, height: f32) {
        let page = if page_no > 0 {
            page_no
        } else {
            self.next_page.max(1)
        };
        self.current_page = page;
        self.next_page = page + 1;
        if width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0 {
            self.page_sizes
                .insert(page, (f64::from(width), f64::from(height)));
        }
    }

    fn format_tag(&self, page_no: usize, bbox: [f64; 4]) -> Option<String> {
        if page_no == 0 || !bbox.iter().all(|value| value.is_finite()) {
            return None;
        }
        let (x0, x1) = if bbox[0] <= bbox[2] {
            (bbox[0], bbox[2])
        } else {
            (bbox[2], bbox[0])
        };
        let (top, bottom) = if bbox[1] <= bbox[3] {
            (bbox[1], bbox[3])
        } else {
            (bbox[3], bbox[1])
        };
        if x1 <= x0 || bottom <= top {
            return None;
        }
        Some(format!(
            "@@{page_no}\t{x0:.1}\t{x1:.1}\t{top:.1}\t{bottom:.1}##"
        ))
    }

    /// Project a `Node::Located` 0–511 grid box on the current page into PDF
    /// points (top-left origin), matching upstream `_make_line_tag` flipping
    /// the page-height grid back to top-down coordinates.
    fn located_tag(&self, location: [u16; 4]) -> Option<String> {
        if location == [0, 0, 0, 0] || self.current_page == 0 {
            return None;
        }
        let (width, height) = *self.page_sizes.get(&self.current_page)?;
        if width <= 0.0 || height <= 0.0 {
            return None;
        }
        let [x0, y0, x1, y1] = location.map(f64::from);
        let bbox = [
            x0 * width / DOCLING_LOCATION_GRID,
            y0 * height / DOCLING_LOCATION_GRID,
            x1 * width / DOCLING_LOCATION_GRID,
            y1 * height / DOCLING_LOCATION_GRID,
        ];
        self.format_tag(self.current_page, bbox)
    }

    /// Project exact `Node::Prov` geometry. Docling JSON PDF provenance is
    /// bottom-left (`bottom_left=true`) and needs the page height to become
    /// top-down; XLSX/PPTX boxes are already top-left.
    fn prov_tag(&self, page_no: usize, bbox: [f32; 4], bottom_left: bool) -> Option<String> {
        if page_no == 0 {
            return None;
        }
        let [left, top, right, bottom] = bbox.map(f64::from);
        let (top, bottom) = if bottom_left {
            let (_, height) = *self.page_sizes.get(&page_no)?;
            (height - top, height - bottom)
        } else {
            (top, bottom)
        };
        self.format_tag(page_no, [left, top, right, bottom])
    }
}

/// Whether a node (or a rendered child) carries Docling layout provenance.
fn node_has_layout_provenance(node: &::docling::Node) -> bool {
    use ::docling::Node;
    match node {
        Node::PageInfo { .. } | Node::Located { .. } | Node::Prov { .. } => true,
        Node::Table(table) => table.location.is_some(),
        Node::Chart { location, .. } => location.is_some(),
        Node::Picture {
            caption_location, ..
        } => caption_location.is_some(),
        Node::ListItem { location, layer, .. } => layer.is_none() && location.is_some(),
        Node::Group {
            layer, children, ..
        } => layer.is_none() && children.iter().any(node_has_layout_provenance),
        Node::TrackItem { children, .. } | Node::PictureChildren(children) => {
            children.iter().any(node_has_layout_provenance)
        }
        Node::ScriptText { inner, .. }
        | Node::Commented { inner, .. }
        | Node::Track { inner, .. } => node_has_layout_provenance(inner),
        _ => false,
    }
}

fn render_typed_markdown_with_page_sizes(
    document: &::docling::DoclingDocument,
    page_sizes: &[Option<(f64, f64)>],
) -> String {
    render_typed_markdown_with_method(document, page_sizes, ParseMethod::Raw)
}

/// Serialize a text/equation block with the upstream layout type when the
/// caller expects typed sections. Docling's `_iter_doc_items` labels every
/// non-formula text item `text` and formula items `equation`; tables and
/// pictures travel through the separate marker sections above.
fn typed_section_prefix(parse_method: ParseMethod, layout_type: &str) -> String {
    match parse_method {
        ParseMethod::Manual | ParseMethod::Pipeline | ParseMethod::Paper => {
            format!("[{layout_type}] ")
        }
        _ => String::new(),
    }
}

fn render_typed_markdown_with_method(
    document: &::docling::DoclingDocument,
    page_sizes: &[Option<(f64, f64)>],
    parse_method: ParseMethod,
) -> String {
    let typed_sections = matches!(
        parse_method,
        ParseMethod::Manual | ParseMethod::Pipeline | ParseMethod::Paper
    );
    let typed = document.nodes().iter().any(node_has_typed_markup);
    let located = document.nodes().iter().any(node_has_layout_provenance);
    if !typed && !located && !typed_sections {
        return document.export_to_markdown();
    }
    let mut layout = DoclingLayout::with_page_sizes(page_sizes);
    let mut blocks = Vec::new();
    collect_markdown_blocks(
        document.nodes(),
        document,
        &mut layout,
        None,
        parse_method,
        &mut blocks,
    );
    // Typed callers use upstream `_transfer_to_sections`, which emits only
    // the selected text/equation labels; falling back to the full Markdown
    // export here would leak excluded code/caption/footnote blocks untyped.
    if blocks.is_empty() && !typed_sections {
        document.export_to_markdown()
    } else {
        blocks.join("\n\n")
    }
}

/// Upstream `_iter_doc_items` keeps only body text (`section_header`/`text`),
/// list items and `formula` (as `equation`); code, captions, footnotes,
/// checkbox items and other labels are excluded from sections.
fn typed_layout_type(node: &::docling::Node) -> Option<&'static str> {
    use ::docling::Node;
    match node {
        Node::Formula { .. } => Some("equation"),
        Node::Heading { .. }
        | Node::Paragraph { .. }
        | Node::ListItem { .. }
        | Node::InlineGroup { .. }
        | Node::ListText { .. }
        | Node::TextDump(_) => Some("text"),
        Node::LabeledText { label, .. }
            if matches!(label.as_str(), "text" | "section_header" | "list_item") =>
        {
            Some("text")
        }
        _ => None,
    }
}

fn collect_markdown_blocks(
    nodes: &[::docling::Node],
    document: &::docling::DoclingDocument,
    layout: &mut DoclingLayout,
    inherited_tag: Option<&str>,
    parse_method: ParseMethod,
    blocks: &mut Vec<String>,
) {
    use ::docling::Node;
    let typed_sections = matches!(
        parse_method,
        ParseMethod::Manual | ParseMethod::Pipeline | ParseMethod::Paper
    );
    let mut index = 0;
    while index < nodes.len() {
        match &nodes[index] {
            Node::PageInfo {
                page_no,
                width,
                height,
            } => {
                layout.observe_page_info(*page_no, *width, *height);
                index += 1;
            }
            Node::Table(table) => {
                let markdown = node_markdown(&Node::Table(table.clone()), document);
                let markdown = markdown.trim();
                if !markdown.is_empty() {
                    let tag = inherited_tag
                        .map(str::to_owned)
                        .or_else(|| table.location.and_then(|location| layout.located_tag(location)))
                        .unwrap_or_default();
                    blocks.push(format!(
                        "<!--TABLE_START-->\n{markdown}{tag}\n<!--TABLE_END-->"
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
                let tag = inherited_tag.unwrap_or_default();
                blocks.push(format!("<!--IMAGE_START-->\n{label}{tag}\n<!--IMAGE_END-->"));
                index += 1;
            }
            Node::Chart {
                kind,
                caption,
                location,
                ..
            } => {
                let label = caption
                    .as_deref()
                    .map(str::trim)
                    .filter(|caption| !caption.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("[Chart: {kind}]"));
                let tag = inherited_tag
                    .map(str::to_owned)
                    .or_else(|| location.and_then(|location| layout.located_tag(location)))
                    .unwrap_or_default();
                blocks.push(format!("<!--IMAGE_START-->\n{label}{tag}\n<!--IMAGE_END-->"));
                index += 1;
            }
            Node::Group {
                layer, children, ..
            } => {
                // Non-body layers (hidden spreadsheet sheets, site chrome)
                // are omitted from Docling's Markdown export and from the
                // upstream typed sections.
                if layer.is_none() {
                    collect_markdown_blocks(
                        children,
                        document,
                        layout,
                        inherited_tag,
                        parse_method,
                        blocks,
                    );
                }
                index += 1;
            }
            Node::TrackItem {
                caption, children, ..
            } => {
                if !typed_sections
                    && let Some(caption) = caption
                    .as_deref()
                    .map(str::trim)
                    .filter(|caption| !caption.is_empty())
                {
                    blocks.push(format!(
                        "{}{}",
                        typed_section_prefix(parse_method, "text"),
                        caption
                    ));
                }
                collect_markdown_blocks(
                    children,
                    document,
                    layout,
                    inherited_tag,
                    parse_method,
                    blocks,
                );
                index += 1;
            }
            Node::Located { location, inner } => {
                let tag = inherited_tag
                    .map(str::to_owned)
                    .or_else(|| layout.located_tag(*location));
                collect_markdown_blocks(
                    std::slice::from_ref(inner),
                    document,
                    layout,
                    tag.as_deref(),
                    parse_method,
                    blocks,
                );
                index += 1;
            }
            Node::Prov {
                page_no,
                bbox,
                bottom_left,
                inner,
                ..
            } => {
                let tag = layout
                    .prov_tag(*page_no, *bbox, *bottom_left)
                    .or_else(|| inherited_tag.map(str::to_owned));
                collect_markdown_blocks(
                    std::slice::from_ref(inner),
                    document,
                    layout,
                    tag.as_deref(),
                    parse_method,
                    blocks,
                );
                index += 1;
            }
            Node::Commented { inner, .. }
            | Node::Track { inner, .. }
            | Node::ScriptText { inner, .. } => {
                collect_markdown_blocks(
                    std::slice::from_ref(inner),
                    document,
                    layout,
                    inherited_tag,
                    parse_method,
                    blocks,
                );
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
                let visible_items: Vec<&Node> = nodes[start..index]
                    .iter()
                    .filter(|node| matches!(node, Node::ListItem { layer: None, .. }))
                    .collect();
                if visible_items.is_empty() {
                    continue;
                }
                let mut list_document = empty_like_document(document);
                for node in visible_items.iter().copied() {
                    list_document.push(node.clone());
                }
                let markdown = list_document.export_to_markdown();
                if !markdown.trim().is_empty() {
                    let mut tag = inherited_tag.unwrap_or_default().to_owned();
                    for node in visible_items.iter().copied() {
                        if let Node::ListItem {
                            location: Some(location),
                            ..
                        } = node
                            && let Some(item_tag) = layout.located_tag(*location)
                            && !tag.contains(&item_tag)
                        {
                            tag.push_str(&item_tag);
                        }
                    }
                    blocks.push(format!(
                        "{}{}{tag}",
                        typed_section_prefix(parse_method, "text"),
                        markdown.trim()
                    ));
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
            | Node::Anchor { .. }
            | Node::ProvContinuation { .. } => {
                index += 1;
            }
            node => {
                let layout_type = typed_layout_type(node);
                if typed_sections && layout_type.is_none() {
                    index += 1;
                    continue;
                }
                let markdown = node_markdown(node, document);
                if !markdown.trim().is_empty() {
                    let tag = inherited_tag
                        .map(str::to_owned)
                        .or_else(|| match node {
                            Node::Formula { location, .. } => {
                                location.and_then(|location| layout.located_tag(location))
                            }
                            _ => None,
                        })
                        .unwrap_or_default();
                    blocks.push(format!(
                        "{}{}{tag}",
                        typed_section_prefix(parse_method, layout_type.unwrap_or("text")),
                        markdown.trim()
                    ));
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

/// Mark layout-parsed content so the chunker projects Docling position tags
/// into `position_int`/`page_num_int`/`top_int` metadata. Returns whether any
/// position tag was found.
pub(crate) fn mark_position_tags(document: &mut Document) -> bool {
    if crate::parser::pdf_render::extract_positions(&document.content).is_empty() {
        return false;
    }
    document.metadata.insert(
        crate::chunk::RAGFLOW_POSITION_TAGS_METADATA.to_string(),
        "true".to_string(),
    );
    true
}

/// Embedded Docling converter used when no remote `docling-serve` is configured.
#[derive(Default)]
pub struct DoclingParser;

impl DoclingParser {
    pub fn new() -> Self {
        Self
    }

    /// Embedded conversion with an explicit RAGFlow `parse_method`. The
    /// embedded converter's PDF outline and position-tag metadata stay the
    /// same across parse methods; only the section layout typing changes.
    pub fn parse_with_method(
        &self,
        name: &str,
        data: &[u8],
        parse_method: ParseMethod,
    ) -> Result<Document> {
        let mime = super::mime_from_extension(name).unwrap_or("application/octet-stream");
        let output = convert_embedded_with_method(
            name,
            data,
            Some(mime),
            formula_enrichment_enabled(),
            parse_method,
        )?;
        let mut document = new_document(name, output.content, mime, data.len());
        mark_position_tags(&mut document);
        attach_pdf_outline(&mut document, name, data);
        Ok(document)
    }
}

impl Parse for DoclingParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        self.parse_with_method(name, data, ParseMethod::Raw)
    }
}


