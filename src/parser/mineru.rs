//! MinerU PDF parsers.
//!
//! The remote client follows both fixed RAGFlow v0.26.4 protocols: the Python
//! parser's synchronous ZIP/content-list response and the Go parser's
//! submit/task-result Markdown response. The legacy local parser remains a
//! lightweight, dependency-free fallback for direct PDF text extraction.

use crate::parser::{Parse, new_document};
use crate::{Document, Result};
use crate::common::constants::ParseMethod;
use crate::parser::pdf_render::{CROP_RENDER_DPI, POINTS_PER_INCH, PdfRenderer, TagPosition};
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::io::{Cursor, Read};
use std::time::{Duration, Instant};

const MINERU_BACKENDS: [&str; 10] = [
    "pipeline",
    "vlm-engine",
    "hybrid-engine",
    "hybrid-http-client",
    "vlm-http-client",
    "vlm-transformers",
    "vlm-vllm-engine",
    "vlm-mlx-engine",
    "vlm-vllm-async-engine",
    "vlm-lmdeploy-engine",
];
const MINERU_PARSE_METHODS: [&str; 3] = ["auto", "txt", "ocr"];
const MINERU_ZIP_JSON_LIMIT: u64 = 64 * 1024 * 1024;
const MINERU_ZIP_IMAGE_LIMIT: u64 = 20 * 1024 * 1024;

/// RAGFlow-compatible configuration for the local MinerU HTTP service.
#[derive(Clone)]
pub struct MinerUConfig {
    api_url: String,
    api_key: Option<String>,
    output_dir: Option<String>,
    backend: String,
    server_url: Option<String>,
    delete_output: bool,
    request_timeout: Duration,
    poll_timeout: Duration,
}

impl fmt::Debug for MinerUConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MinerUConfig")
            .field("api_url", &self.api_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("output_dir", &self.output_dir)
            .field("backend", &self.backend)
            .field("server_url", &self.server_url)
            .field("delete_output", &self.delete_output)
            .field("request_timeout", &self.request_timeout)
            .field("poll_timeout", &self.poll_timeout)
            .finish()
    }
}

impl MinerUConfig {
    /// Resolve the fixed wrapper's nested/flat key JSON and environment aliases.
    pub fn from_ragflow_key(key: &str, fallback_api_url: Option<&str>) -> Result<Self> {
        let root: Value =
            serde_json::from_str(key).unwrap_or_else(|_| Value::Object(Default::default()));
        let empty_provider = Value::Object(Default::default());
        let provider = match root.get("api_key") {
            Some(value) if value.is_object() => value,
            Some(_) => &empty_provider,
            None if root.is_object() => &root,
            None => &empty_provider,
        };

        let api_url = resolve_mineru_value(provider, "mineru_apiserver", "MINERU_APISERVER")
            .or_else(|| fallback_api_url.map(str::to_owned))
            .unwrap_or_default()
            .trim()
            .trim_end_matches('/')
            .to_owned();
        let api_key = resolve_mineru_value(provider, "mineru_api_key", "MINERU_API_KEY")
            .and_then(non_empty_trimmed);
        let output_dir = resolve_mineru_value(provider, "mineru_output_dir", "MINERU_OUTPUT_DIR")
            .and_then(non_empty_trimmed);
        let backend = resolve_mineru_value(provider, "mineru_backend", "MINERU_BACKEND")
            .and_then(non_empty_trimmed)
            .unwrap_or_else(|| "pipeline".to_owned());
        if !MINERU_BACKENDS.contains(&backend.as_str()) {
            anyhow::bail!(
                "Invalid MinerU backend '{backend}'; expected one of {}",
                MINERU_BACKENDS.join(", ")
            );
        }
        let server_url = resolve_mineru_value(provider, "mineru_server_url", "MINERU_SERVER_URL")
            .and_then(non_empty_trimmed)
            .map(|url| url.trim_end_matches('/').to_owned());
        let delete_output =
            resolve_mineru_value(provider, "mineru_delete_output", "MINERU_DELETE_OUTPUT")
                .map(|value| parse_mineru_bool(&value))
                .transpose()?
                .unwrap_or(true);
        let request_timeout = resolve_mineru_value(
            provider,
            "mineru_request_timeout_seconds",
            "MINERU_REQUEST_TIMEOUT_SECONDS",
        )
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .unwrap_or(1800);
        let poll_timeout =
            resolve_mineru_value(provider, "mineru_timeout_seconds", "MINERU_TIMEOUT_SECONDS")
                .or_else(|| {
                    std::env::var("MINERU_POLL_TIMEOUT_SECONDS")
                        .ok()
                        .and_then(non_empty_trimmed)
                })
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|seconds| *seconds > 0)
                .unwrap_or(30);

        Ok(Self {
            api_url,
            api_key,
            output_dir,
            backend,
            server_url,
            delete_output,
            request_timeout: Duration::from_secs(request_timeout),
            poll_timeout: Duration::from_secs(poll_timeout),
        })
    }

    pub fn from_env() -> Result<Option<Self>> {
        let config = Self::from_ragflow_key("", None)?;
        if config.api_url.is_empty() {
            return Ok(None);
        }
        Ok(Some(config))
    }

    pub fn api_url(&self) -> &str {
        &self.api_url
    }

    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    pub fn output_dir(&self) -> Option<&str> {
        self.output_dir.as_deref()
    }

    pub fn backend(&self) -> &str {
        &self.backend
    }

    pub fn server_url(&self) -> Option<&str> {
        self.server_url.as_deref()
    }

    pub fn delete_output(&self) -> bool {
        self.delete_output
    }

    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    pub fn poll_timeout(&self) -> Duration {
        self.poll_timeout
    }
}

fn resolve_mineru_value(provider: &Value, lower: &str, upper: &str) -> Option<String> {
    if let Some(value) = provider.get(lower) {
        return mineru_value_string(value);
    }
    if let Some(value) = provider.get(upper) {
        return mineru_value_string(value);
    }
    std::env::var(upper).ok()
}

fn mineru_value_string(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        Value::Bool(value) => Some(if *value { "1" } else { "0" }.to_owned()),
        _ => None,
    }
}

fn non_empty_trimmed(value: impl AsRef<str>) -> Option<String> {
    let value = value.as_ref().trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn parse_mineru_bool(value: &str) -> Result<bool> {
    let value = value
        .trim()
        .parse::<i64>()
        .map_err(|_| anyhow::anyhow!("MINERU_DELETE_OUTPUT must be an integer boolean"))?;
    Ok(value != 0)
}

/// Per-document MinerU options stored in RAGFlow's parser configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinerURequestOptions {
    pub language: String,
    pub method: String,
    pub formula_enable: bool,
    pub table_enable: bool,
    /// 0-based first page to parse (RAGFlow task `from_page`), sent as
    /// `start_page_id`. Pages reported by MinerU are relative to this slice.
    pub page_from: usize,
    /// Exclusive end page (RAGFlow task `to_page`). MinerU's `end_page_id` is
    /// an inclusive 0-based page id, so it is translated at the API boundary;
    /// `MAXIMUM_PAGE_NUMBER` keeps the whole-document sentinel `99999`.
    pub page_to: usize,
}

impl Default for MinerURequestOptions {
    fn default() -> Self {
        Self {
            language: "English".to_owned(),
            method: "auto".to_owned(),
            formula_enable: true,
            table_enable: true,
            page_from: 0,
            page_to: crate::common::constants::MAXIMUM_PAGE_NUMBER as usize,
        }
    }
}

impl MinerURequestOptions {
    pub fn from_parser_config(config: &crate::ParserConfig) -> Result<Self> {
        let options = Self {
            language: config.mineru_lang.clone(),
            method: config.mineru_parse_method.clone(),
            formula_enable: config.mineru_formula_enable,
            table_enable: config.mineru_table_enable,
            page_from: 0,
            page_to: crate::common::constants::MAXIMUM_PAGE_NUMBER as usize,
        };
        options.validate()?;
        Ok(options)
    }

    /// Restrict the request to the 0-based, half-open page range
    /// `[from_page, to_page)`, mirroring RAGFlow's task `from_page`/`to_page`
    /// translation in `_run_mineru_api`.
    pub fn with_page_range(mut self, from_page: usize, to_page: usize) -> Self {
        self.page_from = from_page;
        self.page_to = to_page;
        self
    }

    fn effective_page_to(&self) -> usize {
        self.page_to
            .min(crate::common::constants::MAXIMUM_PAGE_NUMBER as usize)
    }

    fn end_page_id(&self) -> usize {
        let end = self.effective_page_to();
        if end >= crate::common::constants::MAXIMUM_PAGE_NUMBER as usize {
            99_999
        } else {
            end.saturating_sub(1)
        }
    }

    fn validate(&self) -> Result<()> {
        if !MINERU_PARSE_METHODS.contains(&self.method.as_str()) {
            anyhow::bail!(
                "Invalid MinerU parse method '{}'; expected auto, txt, or ocr",
                self.method
            );
        }
        anyhow::ensure!(
            self.page_from < self.effective_page_to(),
            "Invalid MinerU page range: start page {} must be before end page {} (end page is exclusive)",
            self.page_from,
            self.page_to
        );
        Ok(())
    }

    fn language_code(&self) -> &'static str {
        match self.language.as_str() {
            "English" => "en",
            "Chinese" => "ch",
            "Traditional Chinese" => "chinese_cht",
            "Russian" | "Ukrainian" => "east_slavic",
            "Indonesian" | "Spanish" | "Vietnamese" | "Portuguese BR" | "German" | "French"
            | "Italian" | "Turkish" => "latin",
            "Japanese" => "japan",
            "Korean" => "korean",
            "Tamil" => "ta",
            "Telugu" => "te",
            "Kannada" => "ka",
            "Thai" => "th",
            "Greek" => "el",
            "Hindi" => "devanagari",
            "Bulgarian" => "cyrillic",
            _ => "ch",
        }
    }
}

/// One image/chart resource extracted from a MinerU ZIP archive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinerUImage {
    /// 0-based index of the `<!--IMAGE_START-->` marker in the converted content.
    pub marker_index: usize,
    pub bytes: Vec<u8>,
}

/// MinerU result normalized for RayRAG's marker-aware parser pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MinerUOutput {
    pub content: String,
    pub structured: bool,
    /// Number of text sections emitted by `_transfer_to_sections`.
    pub block_count: usize,
    /// Image/chart resources aligned with the image markers in `content`.
    pub images: Vec<MinerUImage>,
    /// Media sections routed through the `_transfer_to_tables` equivalent
    /// when `parse_method` is `naive`/`manual`/`paper` (tables when
    /// `table_enable`, plus every image/chart). `raw`/`pipeline` keep media in
    /// `content` in source order and leave this empty. `content` always
    /// contains the text sections followed by these media sections so image
    /// marker indices and position tags stay aligned.
    pub tables: Vec<String>,
}

/// HTTP client supporting both fixed RAGFlow MinerU service protocols.
#[derive(Clone)]
pub struct MinerUClient {
    config: MinerUConfig,
    client: reqwest::Client,
}

impl MinerUClient {
    pub fn new(config: MinerUConfig) -> Result<Self> {
        if config.api_url.is_empty() {
            anyhow::bail!("MinerU requires mineru_apiserver or MINERU_APISERVER");
        }
        let client = reqwest::Client::builder()
            .timeout(config.request_timeout)
            .build()
            .map_err(|error| anyhow::anyhow!("MinerU HTTP client: {error}"))?;
        Ok(Self { config, client })
    }

    pub fn from_env() -> Result<Option<Self>> {
        MinerUConfig::from_env()?.map(Self::new).transpose()
    }

    /// Probe the Python service's fixed OpenAPI endpoint.
    pub async fn check_installation(&self) -> Result<()> {
        let mut request = self
            .client
            .head(format!("{}/openapi.json", self.config.api_url))
            .timeout(Duration::from_secs(5));
        if let Some(api_key) = self.config.api_key() {
            request = request.bearer_auth(api_key);
        }
        let response = request
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("MinerU API check failed: {error}"))?;
        if !matches!(response.status().as_u16(), 200 | 301 | 302 | 307 | 308) {
            anyhow::bail!(
                "MinerU API not accessible: {}/openapi.json returned {}",
                self.config.api_url,
                response.status()
            );
        }

        if matches!(
            self.config.backend.as_str(),
            "vlm-http-client" | "hybrid-http-client"
        ) {
            let server_url = self.config.server_url.as_deref().ok_or_else(|| {
                anyhow::anyhow!(
                    "MINERU_SERVER_URL is required for {} backend; configure the model server URL and retry",
                    self.config.backend
                )
            })?;
            // The fixed Python parser treats this probe as informational once a
            // non-empty URL exists.
            let _ = self
                .client
                .head(server_url)
                .timeout(Duration::from_secs(5))
                .send()
                .await;
        }
        Ok(())
    }

    pub async fn parse_pdf(
        &self,
        file_name: &str,
        data: &[u8],
        options: &MinerURequestOptions,
    ) -> Result<MinerUOutput> {
        self.parse_pdf_with_method(file_name, data, options, ParseMethod::Raw)
            .await
    }

    /// Parse one PDF with RAGFlow's `parse_method` section contract. The
    /// `naive`/`manual`/`paper` callers exclude images/charts and tables
    /// (when `table_enable`) from text sections and receive them separately in
    /// [`MinerUOutput::tables`]; `manual`/`pipeline`/`paper` also carry layout
    /// types.
    pub async fn parse_pdf_with_method(
        &self,
        file_name: &str,
        data: &[u8],
        options: &MinerURequestOptions,
        parse_method: ParseMethod,
    ) -> Result<MinerUOutput> {
        if data.is_empty() {
            anyhow::bail!("MinerU PDF content is empty");
        }
        options.validate()?;

        let upload_name = mineru_upload_name(file_name);
        let part = reqwest::multipart::Part::bytes(data.to_vec())
            .file_name(upload_name.clone())
            .mime_str("application/pdf")
            .map_err(|error| anyhow::anyhow!("MinerU PDF multipart: {error}"))?;
        let mut form = reqwest::multipart::Form::new()
            .part("files", part)
            .text("output_dir", "./output")
            .text("lang_list", options.language_code().to_owned())
            .text("backend", self.config.backend.clone())
            .text("parse_method", options.method.clone())
            .text("formula_enable", python_bool(options.formula_enable))
            .text("table_enable", python_bool(options.table_enable))
            .text("return_md", "True")
            .text("return_middle_json", "True")
            .text("return_model_output", "True")
            .text("return_content_list", "True")
            .text("return_images", "True")
            .text("response_format_zip", "True")
            .text("start_page_id", options.page_from.to_string())
            .text("end_page_id", options.end_page_id().to_string());
        if let Some(server_url) = self.config.server_url.as_deref() {
            form = form.text("server_url", server_url.to_owned());
        }
        tracing::info!(
            file = file_name,
            page_from = options.page_from,
            page_to = options.page_to,
            start_page_id = options.page_from,
            end_page_id = options.end_page_id(),
            "MinerU resolved page range"
        );

        let mut request = self
            .client
            .post(format!("{}/file_parse", self.config.api_url))
            .header(reqwest::header::ACCEPT, "application/json")
            .multipart(form);
        if let Some(api_key) = self.config.api_key() {
            request = request.bearer_auth(api_key);
        }
        let response = request
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("MinerU submit: {error}"))?;
        let status = response.status();
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let body = response
            .bytes()
            .await
            .map_err(|error| anyhow::anyhow!("MinerU response read: {error}"))?;
        if !status.is_success() {
            anyhow::bail!("MinerU HTTP {status}: {}", String::from_utf8_lossy(&body));
        }

        if content_type.starts_with("application/zip") {
            let page_sizes = super::pdf_text::pdf_page_sizes(data);
            let mut output = output_from_zip_with_method(
                &body,
                &upload_name,
                options.table_enable,
                &page_sizes,
                options.page_from,
                parse_method,
            )?;
            // Upstream `__images__` renders every page at 72 DPI so image
            // blocks can be cropped even when the ZIP carries no readable
            // `img_path` resource. Reuse the local renderer as a best-effort
            // fallback; failures keep the caption/marker and let the existing
            // vision step describe whatever resource is available.
            let renderer = PdfRenderer::from_env();
            let cropped = fill_missing_image_crops(data, &output.content, &mut output.images, &renderer);
            if cropped > 0 {
                tracing::info!(
                    cropped,
                    file = %file_name,
                    "Rendered PDF pages locally to crop MinerU image blocks missing ZIP resources"
                );
            }
            return Ok(output);
        }

        let payload: Value = serde_json::from_slice(&body)
            .map_err(|error| anyhow::anyhow!("MinerU submit response decode: {error}"))?;
        let task_id = payload
            .pointer("/data/task_id")
            .or_else(|| payload.get("task_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|task_id| !task_id.is_empty())
            .ok_or_else(|| anyhow::anyhow!("MinerU submit response has no task_id: {payload}"))?;
        let markdown = self.poll_task(task_id).await?;
        Ok(MinerUOutput {
            content: markdown,
            structured: false,
            block_count: 0,
            images: Vec::new(),
            tables: Vec::new(),
        })
    }

    async fn poll_task(&self, task_id: &str) -> Result<String> {
        let deadline = Instant::now() + self.config.poll_timeout;
        let mut last_error = anyhow::anyhow!("empty MinerU task content");
        loop {
            match self.poll_task_once(task_id).await {
                Ok(content) if !content.trim().is_empty() => return Ok(content),
                Ok(_) => last_error = anyhow::anyhow!("empty MinerU task content"),
                Err(error) => last_error = error,
            }
            let now = Instant::now();
            if now >= deadline {
                anyhow::bail!("timed out waiting for MinerU task {task_id}: {last_error}");
            }
            tokio::time::sleep(
                Duration::from_millis(200).min(deadline.saturating_duration_since(now)),
            )
            .await;
        }
    }

    async fn poll_task_once(&self, task_id: &str) -> Result<String> {
        let url = mineru_task_result_url(&self.config.api_url, task_id)?;
        let mut request = self.client.get(url);
        if let Some(api_key) = self.config.api_key() {
            request = request.bearer_auth(api_key);
        }
        let response = request
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("MinerU result request: {error}"))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|error| anyhow::anyhow!("MinerU result read: {error}"))?;
        if !matches!(status.as_u16(), 200 | 202) {
            anyhow::bail!("MinerU result HTTP {status}: {body}");
        }
        let payload: Value = serde_json::from_str(&body)
            .map_err(|error| anyhow::anyhow!("MinerU result decode: {error}"))?;
        let results = payload
            .get("results")
            .and_then(Value::as_object)
            .ok_or_else(|| anyhow::anyhow!("MinerU result is missing results"))?;
        results
            .values()
            .filter_map(Value::as_object)
            .find_map(|file| file.get("md_content").and_then(Value::as_str))
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("MinerU result has no md_content"))
    }
}

fn mineru_upload_name(file_name: &str) -> String {
    let stem = std::path::Path::new(file_name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("document")
        .replace(' ', "");
    format!("{}.pdf", if stem.is_empty() { "document" } else { &stem })
}

fn python_bool(value: bool) -> String {
    (if value { "True" } else { "False" }).to_owned()
}

fn mineru_task_result_url(base_url: &str, task_id: &str) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(&format!("{}/", base_url.trim_end_matches('/')))
        .map_err(|error| anyhow::anyhow!("Invalid MinerU API URL: {error}"))?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("MinerU API URL cannot be a base URL"))?;
        segments.pop_if_empty();
        segments.push("tasks");
        segments.push(task_id);
        segments.push("result");
    }
    Ok(url)
}

fn output_from_zip(
    body: &[u8],
    upload_name: &str,
    table_enable: bool,
    page_sizes: &[Option<(f64, f64)>],
    page_from: usize,
) -> Result<MinerUOutput> {
    output_from_zip_with_method(
        body,
        upload_name,
        table_enable,
        page_sizes,
        page_from,
        ParseMethod::Raw,
    )
}

fn output_from_zip_with_method(
    body: &[u8],
    upload_name: &str,
    table_enable: bool,
    page_sizes: &[Option<(f64, f64)>],
    page_from: usize,
    parse_method: ParseMethod,
) -> Result<MinerUOutput> {
    let mut archive = zip::ZipArchive::new(Cursor::new(body))
        .map_err(|error| anyhow::anyhow!("MinerU ZIP decode: {error}"))?;
    let stem = std::path::Path::new(upload_name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let expected = format!("{stem}_content_list.json");
    let mut selected = None;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| anyhow::anyhow!("MinerU ZIP entry: {error}"))?;
        let name = entry.name().replace('\\', "/");
        let base_name = name.rsplit('/').next().unwrap_or_default();
        let rank = if base_name == expected {
            Some(0)
        } else if base_name == "content_list.json" {
            Some(1)
        } else if base_name.ends_with("_content_list.json") {
            Some(2)
        } else {
            None
        };
        if let Some(rank) = rank
            && selected
                .as_ref()
                .is_none_or(|(best_rank, _, _)| rank < *best_rank)
        {
            selected = Some((rank, index, name));
        }
    }
    let (_, index, content_name) =
        selected.ok_or_else(|| anyhow::anyhow!("MinerU ZIP has no content_list JSON"))?;
    let mut entry = archive
        .by_index(index)
        .map_err(|error| anyhow::anyhow!("MinerU ZIP content-list entry: {error}"))?;
    if entry.size() > MINERU_ZIP_JSON_LIMIT {
        anyhow::bail!(
            "MinerU content-list JSON exceeds {} bytes",
            MINERU_ZIP_JSON_LIMIT
        );
    }
    let mut json = String::new();
    entry
        .read_to_string(&mut json)
        .map_err(|error| anyhow::anyhow!("MinerU content-list read: {error}"))?;
    drop(entry);
    let mut outputs_json: Value = serde_json::from_str(&json)
        .map_err(|error| anyhow::anyhow!("MinerU content-list decode: {error}"))?;
    let outputs = outputs_json
        .as_array_mut()
        .ok_or_else(|| anyhow::anyhow!("MinerU content-list root must be an array"))?;
    // Upstream `_read_output` enriches table outputs with every middle-json
    // table block that belongs to the same cross-page table before sections
    // are built. Missing or malformed middle JSON is best-effort: keep the
    // content-list position instead of failing the parse.
    let safe_stem = mineru_safe_stem(stem);
    if let Some(middle_index) =
        find_middle_json_entry(&mut archive, &content_name, stem, &safe_stem)
    {
        match read_mineru_zip_json(&mut archive, middle_index, "MinerU middle JSON") {
            Ok(middle) => {
                enrich_outputs_with_middle_positions(outputs, &middle, page_sizes, page_from);
            }
            Err(error) => {
                tracing::warn!(
                    %error,
                    "MinerU middle JSON could not be read; keeping content-list positions"
                );
            }
        }
    }
    let mut needed: std::collections::HashSet<String> = std::collections::HashSet::new();
    for output in outputs.iter() {
        let kind = output
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if matches!(kind, "image" | "chart")
            && let Some(path) = output.get("img_path").and_then(Value::as_str)
        {
            needed.insert(normalize_image_key(path));
        }
    }
    let mut images: HashMap<String, Vec<u8>> = HashMap::new();
    if !needed.is_empty() {
        for index in 0..archive.len() {
            let Ok(mut entry) = archive.by_index(index) else {
                continue;
            };
            if entry.is_dir() {
                continue;
            }
            let name = entry.name().replace('\\', "/");
            let base_name = name.rsplit('/').next().unwrap_or_default();
            if !needed.contains(base_name) || images.contains_key(base_name) {
                continue;
            }
            if entry.size() > MINERU_ZIP_IMAGE_LIMIT {
                tracing::warn!(
                    image = base_name,
                    size = entry.size(),
                    "MinerU ZIP image exceeds limit; skipping VLM enrichment"
                );
                continue;
            }
            let mut bytes = Vec::new();
            if entry.read_to_end(&mut bytes).is_err() {
                tracing::warn!(image = base_name, "MinerU ZIP image could not be read");
                continue;
            }
            images.insert(base_name.to_owned(), bytes);
        }
    }
    convert_content_list_with_images_sized_and_method(
        outputs,
        table_enable,
        &images,
        page_sizes,
        page_from,
        parse_method,
    )
}

fn convert_content_list(outputs: &[Value], table_enable: bool) -> Result<MinerUOutput> {
    convert_content_list_with_images_sized_and_method(
        outputs,
        table_enable,
        &HashMap::new(),
        &[],
        0,
        ParseMethod::Raw,
    )
}

/// Position tags attached to `<!--IMAGE_START-->...<!--IMAGE_END-->` sections,
/// keyed by the 0-based marker index aligned with [`MinerUImage::marker_index`].
fn mineru_image_section_positions(content: &str) -> Vec<(usize, TagPosition)> {
    let mut positions = Vec::new();
    let mut rest = content;
    let mut marker_index = 0usize;
    while let Some(start) = rest.find("<!--IMAGE_START-->") {
        let after_start = &rest[start + "<!--IMAGE_START-->".len()..];
        let Some(end_offset) = after_start.find("<!--IMAGE_END-->") else {
            break;
        };
        let block = &after_start[..end_offset];
        if let Some(position) = crate::parser::pdf_render::extract_positions(block)
            .into_iter()
            .next()
        {
            positions.push((marker_index, position));
        }
        marker_index += 1;
        rest = &after_start[end_offset + "<!--IMAGE_END-->".len()..];
    }
    positions
}

/// Crop image/chart blocks that have no readable ZIP resource from locally
/// rendered PDF pages (upstream `MinerU.__images__` + `crop` at 72 DPI).
/// Returns the number of cropped images appended to `images`.
pub(crate) fn fill_missing_image_crops(
    pdf: &[u8],
    content: &str,
    images: &mut Vec<MinerUImage>,
    renderer: &PdfRenderer,
) -> usize {
    images.retain(|image| !image.bytes.is_empty());
    let existing: std::collections::HashSet<usize> =
        images.iter().map(|image| image.marker_index).collect();
    let missing: Vec<(usize, TagPosition)> = mineru_image_section_positions(content)
        .into_iter()
        .filter(|(marker_index, position)| {
            !existing.contains(marker_index)
                && position.bbox.x1 > position.bbox.x0
                && position.bbox.bottom > position.bbox.top
        })
        .collect();
    if missing.is_empty() {
        return 0;
    }
    if let Err(error) = renderer.check() {
        tracing::warn!(
            %error,
            "MinerU image resources are missing and local PDF page rendering is unavailable; keeping captions/markers without crops. Install Ghostscript (`gs`) or set RAYRAG_GS_BIN, then reparse."
        );
        return 0;
    }
    let page_count = match crate::parser::pdf_render::page_count(pdf) {
        Ok(page_count) => page_count,
        Err(error) => {
            tracing::warn!(
                %error,
                "Cannot read the PDF page count for MinerU image fallback; keeping captions/markers without crops"
            );
            return 0;
        }
    };
    let mut valid = Vec::new();
    for (marker_index, position) in missing {
        let Some(page_index) = position.first_page() else {
            continue;
        };
        if page_index >= page_count {
            tracing::warn!(
                page = page_index + 1,
                marker_index,
                page_count,
                "MinerU image position is outside the PDF; keeping caption/marker without a crop"
            );
            continue;
        }
        valid.push((marker_index, page_index, position));
    }
    if valid.is_empty() {
        return 0;
    }
    let mut page_indices: Vec<usize> = valid.iter().map(|(_, page, _)| *page).collect();
    page_indices.sort_unstable();
    page_indices.dedup();
    let rendered = match renderer.render_pages(pdf, &page_indices, CROP_RENDER_DPI) {
        Ok(rendered) => rendered,
        Err(error) => {
            tracing::warn!(
                %error,
                "Rendering PDF pages for MinerU image fallback failed; keeping captions/markers without crops"
            );
            return 0;
        }
    };
    let pages: HashMap<usize, crate::parser::pdf_render::RenderedPage> =
        rendered.into_iter().map(|page| (page.page_index, page)).collect();
    let zoom = f64::from(CROP_RENDER_DPI) / POINTS_PER_INCH;
    let mut cropped = 0usize;
    for (marker_index, page_index, position) in valid {
        let Some(page) = pages.get(&page_index) else {
            tracing::warn!(
                page = page_index + 1,
                marker_index,
                "Rendered PDF page is missing for MinerU image fallback"
            );
            continue;
        };
        match page.crop(&position.bbox, zoom) {
            Ok(bytes) => {
                images.push(MinerUImage { marker_index, bytes });
                cropped += 1;
            }
            Err(error) => tracing::warn!(
                %error,
                page = page_index + 1,
                marker_index,
                "MinerU image crop failed; keeping caption/marker without a crop"
            ),
        }
    }
    images.sort_by_key(|image| image.marker_index);
    cropped
}

fn convert_content_list_with_images(
    outputs: &[Value],
    table_enable: bool,
    image_bytes: &HashMap<String, Vec<u8>>,
) -> Result<MinerUOutput> {
    convert_content_list_with_images_sized_and_method(
        outputs,
        table_enable,
        image_bytes,
        &[],
        0,
        ParseMethod::Raw,
    )
}

fn convert_content_list_with_images_sized(
    outputs: &[Value],
    table_enable: bool,
    image_bytes: &HashMap<String, Vec<u8>>,
    page_sizes: &[Option<(f64, f64)>],
    page_from: usize,
) -> Result<MinerUOutput> {
    convert_content_list_with_images_sized_and_method(
        outputs,
        table_enable,
        image_bytes,
        page_sizes,
        page_from,
        ParseMethod::Raw,
    )
}

/// Typed-section prefix for `manual`/`pipeline`/`paper` callers, mirroring
/// upstream `_transfer_to_sections`: `manual`/`pipeline` emit
/// `(section, type, tag)` and `paper` emits `(section + tag, type)`; all three
/// carry the layout type, which RayRAG serializes as a `[type] ` prefix.
fn mineru_typed_prefix(parse_method: ParseMethod, layout_type: &str) -> String {
    match parse_method {
        ParseMethod::Manual | ParseMethod::Pipeline | ParseMethod::Paper => {
            format!("[{layout_type}] ")
        }
        _ => String::new(),
    }
}

fn convert_content_list_with_images_sized_and_method(
    outputs: &[Value],
    table_enable: bool,
    image_bytes: &HashMap<String, Vec<u8>>,
    page_sizes: &[Option<(f64, f64)>],
    page_from: usize,
    parse_method: ParseMethod,
) -> Result<MinerUOutput> {
    let mut blocks = Vec::new();
    let mut tables = Vec::new();
    let mut images = Vec::new();
    let mut image_markers = 0usize;
    // `_transfer_to_sections` routes image/chart blocks and table blocks (when
    // table extraction is enabled) through `_transfer_to_tables` for the
    // naive/manual/paper callers instead of the text-section list.
    let excludes_media = parse_method.excludes_media();
    for output in outputs {
        let content_type = output
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let (section, marker) = match content_type {
            "text" | "equation" => (
                output
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                None,
            ),
            "table" => {
                let mut section = output
                    .get("table_body")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                section.push_str(&mineru_string_list(output.get("table_caption")).join("\n"));
                section.push_str(&mineru_string_list(output.get("table_footnote")).join("\n"));
                if section.trim().is_empty() {
                    section = "FAILED TO PARSE TABLE".to_owned();
                }
                (section, Some("table"))
            }
            "image" => {
                let mut section = mineru_string_list(output.get("image_caption")).join("");
                section.push('\n');
                section.push_str(&mineru_string_list(output.get("image_footnote")).join(""));
                append_vlm_description(&mut section, output);
                (section, Some("image"))
            }
            // MinerU 3.4.x VLM backends emit chart blocks for figures; upstream
            // routes them through the same image pipeline with chart_* fields.
            "chart" => {
                let mut section = mineru_string_list(output.get("chart_caption")).join("");
                section.push('\n');
                section.push_str(&mineru_string_list(output.get("chart_footnote")).join(""));
                append_vlm_description(&mut section, output);
                (section, Some("image"))
            }
            "code" => {
                let code_body = output
                    .get("code_body")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let caption = mineru_string_list(output.get("code_caption")).join("\n");
                let section = if caption.is_empty() {
                    code_body.to_owned()
                } else {
                    format!("```{caption}\n{}\n```", strip_outer_fence(code_body))
                };
                (section, None)
            }
            "list" => (
                mineru_string_list(output.get("list_items")).join("\n"),
                None,
            ),
            "header" | "footer" | "page_number" | "discarded" => continue,
            _ => continue,
        };
        // Upstream only flattens table HTML when table extraction is disabled;
        // sanitizing text/code/equation blocks would corrupt valid content.
        let section = if content_type == "table" && !table_enable {
            sanitize_section_text(&section)?
        } else {
            section.trim().to_owned()
        };
        let image_key = output
            .get("img_path")
            .and_then(Value::as_str)
            .map(normalize_image_key);
        let existing_image = match marker {
            Some("image") => image_key.as_deref().and_then(|key| image_bytes.get(key)),
            _ => None,
        };
        // Upstream `_transfer_to_sections` appends `_line_tag(output)` to every
        // emitted section. MinerU content-list boxes are normalized to 0..1000,
        // rescaled into the 72-DPI PDF page box when the page was rendered (or
        // its PDF page box is known), and left raw otherwise.
        let tag = mineru_line_tag(output, page_sizes, page_from).unwrap_or_default();
        // A captionless image whose ZIP resource is missing can still be
        // recovered by cropping its position tag from a locally rendered page;
        // keep the marker when the tag has a real box so the fallback and VLM
        // enrichment can run.
        let tag_has_area = crate::parser::pdf_render::extract_positions(&tag)
            .iter()
            .any(|position| {
                position.bbox.x1 > position.bbox.x0 && position.bbox.bottom > position.bbox.top
            });
        // Upstream `_transfer_to_tables` skips image/chart blocks without a
        // readable resource; for the naive/manual/paper callers those media
        // blocks are excluded from sections too, so a caption-only block with
        // no geometry to crop is not emitted anywhere.
        if excludes_media
            && marker == Some("image")
            && existing_image.is_none()
            && !tag_has_area
        {
            continue;
        }
        if section.is_empty()
            && existing_image.is_none()
            && !(marker == Some("image") && tag_has_area)
        {
            continue;
        }
        let media_excluded = excludes_media
            && (matches!(content_type, "image" | "chart")
                || (content_type == "table" && table_enable));
        match marker {
            Some("table") => {
                if media_excluded {
                    tables.push(format!(
                        "<!--TABLE_START-->\n{section}{tag}\n<!--TABLE_END-->"
                    ));
                } else {
                    blocks.push(format!(
                        "<!--TABLE_START-->\n{}{section}{tag}\n<!--TABLE_END-->",
                        mineru_typed_prefix(parse_method, "table")
                    ));
                }
            }
            Some("image") => {
                let marker_index = image_markers;
                image_markers += 1;
                if let Some(bytes) = existing_image {
                    images.push(MinerUImage {
                        marker_index,
                        bytes: bytes.clone(),
                    });
                }
                let content = if section.is_empty() {
                    tag
                } else {
                    format!("{section}{tag}")
                };
                let block = if media_excluded {
                    format!("<!--IMAGE_START-->\n{content}\n<!--IMAGE_END-->")
                } else {
                    let layout_type = if content_type == "chart" {
                        "chart"
                    } else {
                        "image"
                    };
                    format!(
                        "<!--IMAGE_START-->\n{}{content}\n<!--IMAGE_END-->",
                        mineru_typed_prefix(parse_method, layout_type)
                    )
                };
                if media_excluded {
                    tables.push(block);
                } else {
                    blocks.push(block);
                }
            }
            _ => blocks.push(format!(
                "{}{section}{tag}",
                mineru_typed_prefix(
                    parse_method,
                    if content_type.is_empty() {
                        "text"
                    } else {
                        content_type
                    }
                )
            )),
        }
    }
    if blocks.is_empty() && tables.is_empty() {
        anyhow::bail!("MinerU returned no usable content blocks");
    }
    let text_section_count = blocks.len();
    let content_blocks: Vec<String> = blocks.into_iter().chain(tables.iter().cloned()).collect();
    Ok(MinerUOutput {
        block_count: text_section_count,
        content: content_blocks.join("\n\n"),
        structured: true,
        images,
        tables,
    })
}

/// Basename key shared by content-list `img_path` values and ZIP entries.
fn normalize_image_key(path: &str) -> String {
    path.replace('\\', "/")
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// Mirror MinerU's `_sanitize_filename` used for ZIP output names.
fn mineru_safe_stem(stem: &str) -> String {
    let chars: Vec<char> = stem.chars().collect();
    let mut stripped = String::with_capacity(stem.len());
    let mut index = 0;
    while index < chars.len() {
        if matches!(chars[index], '/' | '\\' | '.') {
            let start = index;
            while index < chars.len() && matches!(chars[index], '/' | '\\' | '.') {
                index += 1;
            }
            if index - start == 1 && chars[start] == '.' {
                stripped.push('.');
            }
            continue;
        }
        stripped.push(chars[index]);
        index += 1;
    }
    let mut mapped = String::with_capacity(stripped.len());
    for character in stripped.chars() {
        if character.is_alphanumeric() || matches!(character, '_' | '.' | '-') {
            mapped.push(character);
        } else {
            mapped.push('_');
        }
    }
    if let Some(rest) = mapped.strip_prefix('.') {
        mapped = format!("_{rest}");
    }
    if mapped.is_empty() {
        "unnamed".to_owned()
    } else {
        mapped
    }
}

/// Locate the optional middle JSON that belongs to the selected content list,
/// mirroring upstream `_find_middle_json` (same directory first, then the
/// output root, then stem-matched fallbacks in sorted order).
fn find_middle_json_entry(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    content_path: &str,
    stem: &str,
    safe_stem: &str,
) -> Option<usize> {
    let mut entries: Vec<(usize, String)> = Vec::new();
    for index in 0..archive.len() {
        if let Ok(entry) = archive.by_index(index) {
            entries.push((index, entry.name().replace('\\', "/")));
        }
    }
    let mut middle_names: Vec<String> = Vec::new();
    for name in [
        format!("{stem}_middle.json"),
        format!("{safe_stem}_middle.json"),
        "middle.json".to_owned(),
    ] {
        if !middle_names.contains(&name) {
            middle_names.push(name);
        }
    }
    let content_dir = content_path
        .rsplit_once('/')
        .map(|(dir, _)| dir)
        .unwrap_or("");
    let mut dirs: Vec<&str> = Vec::new();
    if !content_dir.is_empty() {
        dirs.push(content_dir);
    }
    dirs.push("");
    for dir in dirs {
        for name in &middle_names {
            let candidate = if dir.is_empty() {
                name.clone()
            } else {
                format!("{dir}/{name}")
            };
            if let Some((index, _)) = entries.iter().find(|(_, path)| *path == candidate) {
                return Some(*index);
            }
        }
    }
    entries.sort_by(|left, right| left.1.cmp(&right.1));
    for (index, path) in entries {
        let base_name = path.rsplit('/').next().unwrap_or_default();
        let matches_name = middle_names.iter().any(|name| name == base_name);
        let in_stem_dir = path
            .split('/')
            .any(|component| component == stem || component == safe_stem);
        let middle_name = base_name == "middle.json" || base_name.ends_with("_middle.json");
        if middle_name && (matches_name || in_stem_dir) {
            return Some(index);
        }
    }
    None
}

fn read_mineru_zip_json(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    index: usize,
    what: &str,
) -> Result<Value> {
    let mut entry = archive
        .by_index(index)
        .map_err(|error| anyhow::anyhow!("{what} ZIP entry: {error}"))?;
    if entry.size() > MINERU_ZIP_JSON_LIMIT {
        anyhow::bail!("{what} exceeds {MINERU_ZIP_JSON_LIMIT} bytes");
    }
    let mut json = String::new();
    entry
        .read_to_string(&mut json)
        .map_err(|error| anyhow::anyhow!("{what} read: {error}"))?;
    serde_json::from_str(&json).map_err(|error| anyhow::anyhow!("{what} decode: {error}"))
}

struct MinerUMiddleBlock {
    page_idx: i64,
    /// Page-space box in `[x0, top, x1, bott]` order.
    bbox: [f64; 4],
    text: String,
}

fn json_i64(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_u64().and_then(|value| i64::try_from(value).ok()))
        .or_else(|| {
            value
                .as_f64()
                .filter(|value| value.is_finite())
                .map(|value| value as i64)
        })
        .or_else(|| value.as_str().and_then(|text| text.trim().parse::<i64>().ok()))
}

fn json_f64(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse::<f64>().ok()))
        .filter(|value| value.is_finite())
}

fn json_bbox(value: Option<&Value>) -> Option<[f64; 4]> {
    let values = value?.as_array()?;
    if values.len() < 4 {
        return None;
    }
    let mut bbox = [0.0_f64; 4];
    for (target, value) in bbox.iter_mut().zip(values.iter().take(4)) {
        *target = json_f64(value)?;
    }
    Some(bbox)
}

fn normalize_bbox(mut bbox: [f64; 4]) -> [f64; 4] {
    if bbox[0] > bbox[2] {
        bbox.swap(0, 2);
    }
    if bbox[1] > bbox[3] {
        bbox.swap(1, 3);
    }
    bbox
}

fn global_page_index(page_idx: i64, page_from: usize) -> Option<usize> {
    usize::try_from(page_idx).ok()?.checked_add(page_from)
}

/// Upstream `_content_bbox_to_page_space`: content-list boxes use 0..1000
/// normalization; rescale into the selected PDF page box when it is known.
fn content_bbox_to_page_space(
    page_idx: i64,
    bbox: [f64; 4],
    page_sizes: &[Option<(f64, f64)>],
    page_from: usize,
) -> [f64; 4] {
    let [mut x0, mut top, mut x1, mut bott] = normalize_bbox(bbox);
    if let Some(Some((page_width, page_height))) =
        global_page_index(page_idx, page_from).and_then(|index| page_sizes.get(index).copied())
        && page_width > 0.0
        && page_height > 0.0
    {
        x0 = x0 / 1000.0 * page_width;
        x1 = x1 / 1000.0 * page_width;
        top = top / 1000.0 * page_height;
        bott = bott / 1000.0 * page_height;
    }
    [x0, top, x1, bott]
}

/// Upstream `_middle_bbox_to_page_space`: middle-json boxes may be normalized
/// 0..1, express page_size-scaled coordinates, or (without page metadata)
/// already live in the rendered page space.
fn middle_bbox_to_page_space(
    page_idx: i64,
    bbox: [f64; 4],
    source_size: Option<(f64, f64)>,
    page_sizes: &[Option<(f64, f64)>],
    page_from: usize,
) -> [f64; 4] {
    let [mut x0, mut top, mut x1, mut bott] = normalize_bbox(bbox);
    let target = global_page_index(page_idx, page_from)
        .and_then(|index| page_sizes.get(index).copied())
        .flatten()
        .filter(|(width, height)| *width > 0.0 && *height > 0.0);
    let Some((page_width, page_height)) = target else {
        return [x0, top, x1, bott];
    };
    if [x0, top, x1, bott]
        .iter()
        .all(|value| value.abs() <= 1.0)
    {
        x0 *= page_width;
        x1 *= page_width;
        top *= page_height;
        bott *= page_height;
    } else if let Some((source_width, source_height)) =
        source_size.filter(|(width, height)| *width > 0.0 && *height > 0.0)
    {
        x0 = x0 / source_width * page_width;
        x1 = x1 / source_width * page_width;
        top = top / source_height * page_height;
        bott = bott / source_height * page_height;
    }
    [x0, top, x1, bott]
}

fn decode_html_entity(entity: &str) -> Option<String> {
    if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
        .filter(|hex| !hex.is_empty() && hex.len() <= 6)
    {
        let value = u32::from_str_radix(hex, 16).ok()?;
        return Some(
            char::from_u32(value)
                .unwrap_or(char::REPLACEMENT_CHARACTER)
                .to_string(),
        );
    }
    if let Some(decimal) = entity
        .strip_prefix('#')
        .filter(|decimal| !decimal.is_empty() && decimal.len() <= 7)
    {
        let value = decimal.parse::<u32>().ok()?;
        return Some(
            char::from_u32(value)
                .unwrap_or(char::REPLACEMENT_CHARACTER)
                .to_string(),
        );
    }
    let decoded = match entity {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" | "ensp" | "emsp" | "thinsp" => " ",
        "mdash" => "—",
        "ndash" => "–",
        "hellip" => "…",
        "lsquo" => "‘",
        "rsquo" => "’",
        "ldquo" => "“",
        "rdquo" => "”",
        "middot" => "·",
        "bull" => "•",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "deg" => "°",
        "plusmn" => "±",
        "times" => "×",
        "divide" => "÷",
        "sect" => "§",
        "para" => "¶",
        "euro" => "€",
        "pound" => "£",
        "yen" => "¥",
        "cent" => "¢",
        "laquo" => "«",
        "raquo" => "»",
        _ => return None,
    };
    Some(decoded.to_owned())
}

fn unescape_html_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp + 1..];
        let Some(semi) = rest.find(';').filter(|semi| *semi <= 32) else {
            out.push('&');
            continue;
        };
        if let Some(decoded) = decode_html_entity(&rest[..semi]) {
            out.push_str(&decoded);
            rest = &rest[semi + 1..];
        } else {
            out.push('&');
        }
    }
    out.push_str(rest);
    out
}

/// Upstream `_normalize_match_text`: HTML-unescape, drop tags, remove all
/// whitespace, lowercase.
fn normalize_match_text(text: &str) -> String {
    static TAGS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let tags = TAGS.get_or_init(|| regex::Regex::new(r"(?is)<[^>]+>").expect("valid tag regex"));
    let unescaped = unescape_html_entities(text);
    let stripped = tags.replace_all(&unescaped, "");
    let mut out = String::with_capacity(stripped.len());
    for character in stripped.chars() {
        if !character.is_whitespace() {
            for lowered in character.to_lowercase() {
                out.push(lowered);
            }
        }
    }
    out
}

fn mineru_table_match_text(output: &Value) -> String {
    let mut combined = String::new();
    combined.push_str(
        output
            .get("table_body")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    combined.push('\n');
    combined.push_str(&mineru_string_list(output.get("table_caption")).join("\n"));
    combined.push('\n');
    combined.push_str(&mineru_string_list(output.get("table_footnote")).join("\n"));
    normalize_match_text(&combined)
}

/// Upstream `_middle_block_text`: recursively collect strings, skipping
/// structural keys, then normalize for matching.
fn middle_block_text(value: &Value) -> String {
    fn collect(node: &Value, parts: &mut Vec<String>) {
        match node {
            Value::String(text) => parts.push(text.clone()),
            Value::Array(items) => {
                for item in items {
                    collect(item, parts);
                }
            }
            Value::Object(map) => {
                for (key, child) in map {
                    if matches!(key.as_str(), "type" | "bbox" | "page_idx" | "page_size") {
                        continue;
                    }
                    collect(child, parts);
                }
            }
            _ => {}
        }
    }
    let mut parts = Vec::new();
    collect(value, &mut parts);
    normalize_match_text(&parts.join(" "))
}

fn middle_table_blocks(
    middle: &Value,
    page_sizes: &[Option<(f64, f64)>],
    page_from: usize,
) -> Vec<MinerUMiddleBlock> {
    let mut blocks = Vec::new();
    let Some(pages) = middle.get("pdf_info").and_then(Value::as_array) else {
        return blocks;
    };
    for (default_page_index, page) in pages.iter().enumerate() {
        let Some(page) = page.as_object() else {
            continue;
        };
        let page_idx = page
            .get("page_idx")
            .and_then(json_i64)
            .unwrap_or(default_page_index as i64);
        let source_size = page.get("page_size").and_then(|size| {
            let sizes = size.as_array()?;
            Some((json_f64(sizes.first()?)?, json_f64(sizes.get(1)?)?))
        });
        for key in ["para_blocks", "preproc_blocks"] {
            let Some(entries) = page.get(key).and_then(Value::as_array) else {
                continue;
            };
            for block in entries {
                let Some(block) = block.as_object() else {
                    continue;
                };
                if block.get("type").and_then(Value::as_str) != Some("table") {
                    continue;
                }
                let Some(raw_bbox) = json_bbox(block.get("bbox")) else {
                    continue;
                };
                let value = Value::Object(block.clone());
                blocks.push(MinerUMiddleBlock {
                    page_idx,
                    bbox: middle_bbox_to_page_space(
                        page_idx,
                        raw_bbox,
                        source_size,
                        page_sizes,
                        page_from,
                    ),
                    text: middle_block_text(&value),
                });
            }
        }
    }
    blocks
}

fn overlap_ratio(a: [f64; 4], b: [f64; 4]) -> f64 {
    let x0 = a[0].max(b[0]);
    let x1 = a[2].min(b[2]);
    let top = a[1].max(b[1]);
    let bott = a[3].min(b[3]);
    if x1 <= x0 || bott <= top {
        return 0.0;
    }
    let area = (x1 - x0) * (bott - top);
    let base = ((a[2] - a[0]) * (a[3] - a[1])).max(1.0);
    area / base
}

fn rounded_bbox_key(bbox: [f64; 4]) -> (i64, i64, i64, i64) {
    (
        (bbox[0] * 1000.0).round() as i64,
        (bbox[1] * 1000.0).round() as i64,
        (bbox[2] * 1000.0).round() as i64,
        (bbox[3] * 1000.0).round() as i64,
    )
}

/// Upstream `_middle_positions_for_output`: anchors a content-list table to
/// the overlapping middle-json table and collects contiguous cross-page table
/// blocks whose text also matches.
fn middle_positions_for_output(
    output: &Value,
    middle_blocks: &[MinerUMiddleBlock],
    page_sizes: &[Option<(f64, f64)>],
    page_from: usize,
) -> Vec<(i64, [f64; 4])> {
    if output.get("type").and_then(Value::as_str) != Some("table") {
        return Vec::new();
    }
    let Some(page_idx) = output.get("page_idx").and_then(json_i64) else {
        return Vec::new();
    };
    let Some(raw_bbox) = json_bbox(output.get("bbox")) else {
        return Vec::new();
    };
    let target_text = mineru_table_match_text(output);
    let anchor_bbox = content_bbox_to_page_space(page_idx, raw_bbox, page_sizes, page_from);
    let mut matches = Vec::new();
    for (index, block) in middle_blocks.iter().enumerate() {
        let is_anchor = block.page_idx == page_idx && overlap_ratio(anchor_bbox, block.bbox) >= 0.5;
        let block_chars = block.text.chars().count();
        let is_text_match = block_chars >= 4
            && !target_text.is_empty()
            && (target_text.contains(&block.text) || block.text.contains(&target_text));
        if is_anchor || is_text_match {
            matches.push((index, block, is_anchor, is_text_match));
        }
    }
    let Some(first_anchor_idx) = matches
        .iter()
        .filter(|(_, _, is_anchor, _)| *is_anchor)
        .map(|(index, _, _, _)| *index)
        .min()
    else {
        return Vec::new();
    };
    let mut positions = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (index, block, is_anchor, is_text_match) in matches {
        if !(is_anchor || (index >= first_anchor_idx && is_text_match)) {
            continue;
        }
        if !seen.insert((block.page_idx, rounded_bbox_key(block.bbox))) {
            continue;
        }
        positions.push((block.page_idx, block.bbox));
    }
    positions.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1[1].total_cmp(&right.1[1]))
            .then_with(|| left.1[0].total_cmp(&right.1[0]))
    });
    positions
}

fn enrich_outputs_with_middle_positions(
    outputs: &mut [Value],
    middle: &Value,
    page_sizes: &[Option<(f64, f64)>],
    page_from: usize,
) {
    let blocks = middle_table_blocks(middle, page_sizes, page_from);
    if blocks.is_empty() {
        tracing::info!(
            "MinerU middle JSON has no table blocks; skipping cross-page position enrichment"
        );
        return;
    }
    let mut enriched = 0usize;
    for output in outputs.iter_mut() {
        let positions = middle_positions_for_output(output, &blocks, page_sizes, page_from);
        if positions.len() <= 1 {
            continue;
        }
        let value = positions
            .into_iter()
            .map(|(page_idx, bbox)| {
                serde_json::json!({
                    "page_idx": page_idx,
                    "bbox": [bbox[0], bbox[1], bbox[2], bbox[3]],
                })
            })
            .collect();
        if let Some(object) = output.as_object_mut() {
            object.insert("_mineru_positions".to_owned(), Value::Array(value));
            enriched += 1;
        }
    }
    tracing::info!(
        enriched,
        "MinerU enriched table outputs with cross-page positions from middle JSON"
    );
}

fn format_line_tag(global_page_idx: i64, bbox: [f64; 4]) -> String {
    let [x0, top, x1, bott] = normalize_bbox(bbox);
    format!(
        "@@{}\t{x0:.1}\t{x1:.1}\t{top:.1}\t{bott:.1}##",
        global_page_idx + 1
    )
}

/// Upstream `_line_tag`: 1-based page position tags in
/// `@@page\\tx0\\tx1\\ttop\\tbott##` form. Content-list boxes are
/// normalized to 0..1000 and rescaled into the PDF page box when known;
/// cross-page tables use the middle-json positions (`_mineru_positions`) when
/// present. MinerU reports pages relative to the requested slice, so
/// `page_from` moves both the page-box lookup and the emitted page number
/// back into the document-global page domain.
fn mineru_line_tag(
    output: &Value,
    page_sizes: &[Option<(f64, f64)>],
    page_from: usize,
) -> Option<String> {
    if let Some(positions) = output.get("_mineru_positions").and_then(Value::as_array)
        && !positions.is_empty()
    {
        let mut tags = String::new();
        for position in positions {
            let Some(page_idx) = position.get("page_idx").and_then(json_i64) else {
                continue;
            };
            let Some(bbox) = json_bbox(position.get("bbox")) else {
                continue;
            };
            let Some(global_page) = global_page_index(page_idx, page_from) else {
                continue;
            };
            tags.push_str(&format_line_tag(global_page as i64, bbox));
        }
        if !tags.is_empty() {
            return Some(tags);
        }
    }
    let page_idx = match output.get("page_idx") {
        None | Some(Value::Null) => return None,
        Some(value) => json_i64(value)?,
    };
    let raw_bbox = json_bbox(output.get("bbox")).unwrap_or([0.0; 4]);
    let [x0, top, x1, bott] =
        content_bbox_to_page_space(page_idx, raw_bbox, page_sizes, page_from);
    Some(format!(
        "@@{}\t{x0:.1}\t{x1:.1}\t{top:.1}\t{bott:.1}##",
        page_idx + page_from as i64 + 1
    ))
}

fn mineru_string_list(value: Option<&Value>) -> Vec<&str> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

/// Append a VLM-generated image description (upstream `vlm_description`).
fn append_vlm_description(section: &mut String, output: &Value) {
    let description = output
        .get("vlm_description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let Some(description) = description else {
        return;
    };
    if section.trim().is_empty() {
        *section = description.to_string();
    } else {
        *section = format!("{}\n{description}", section.trim_end_matches('\n'));
    }
}

/// Strip one complete outer Markdown fence when a code block carries a caption,
/// matching upstream `_transfer_to_sections`'s outer-fence removal.
fn strip_outer_fence(code: &str) -> &str {
    let Some(rest) = code.strip_prefix("```") else {
        return code;
    };
    let Some(first_line_end) = rest.find('\n') else {
        return code;
    };
    let info = &rest[..first_line_end];
    if info.contains('`') || info.contains('\r') {
        return code;
    }
    let Some(body) = rest[first_line_end + 1..].strip_suffix("```") else {
        return code;
    };
    let Some(body) = body.strip_suffix('\n') else {
        return code;
    };
    body.strip_suffix('\r').unwrap_or(body)
}

fn sanitize_section_text(section: &str) -> Result<String> {
    if section.is_empty() {
        return Ok(String::new());
    }
    let section = quick_xml::escape::unescape(section)
        .map(|value| value.into_owned())
        .unwrap_or_else(|_| section.to_owned());
    let section = regex::Regex::new(r"(?is)<\s*br\s*/?\s*>")?.replace_all(&section, "\n");
    let section = regex::Regex::new(r"(?is)</\s*(p|div|li|tr|h[1-6]|table|caption)\s*>")?
        .replace_all(&section, "\n");
    let section = regex::Regex::new(r"(?is)<[^>]+>")?.replace_all(&section, "");
    let section = regex::Regex::new(r"[ \t]+\n")?.replace_all(&section, "\n");
    let section = regex::Regex::new(r"\n{3,}")?.replace_all(&section, "\n\n");
    let section = regex::Regex::new(r"[ \t]{2,}")?.replace_all(&section, " ");
    Ok(section.trim().to_owned())
}

/// Lightweight local fallback that reads PDF text without a MinerU service.
#[derive(Default)]
pub struct MinerUParser;

impl MinerUParser {
    pub fn new() -> Self {
        Self
    }

    fn extract_text(&self, data: &[u8]) -> Result<String> {
        let doc = super::pdf_stream::load_document(data)?;
        let mut text = String::new();

        // Extract with structure detection
        for (page_num, &page_id) in &doc.get_pages() {
            let decoded = super::pdf_stream::page_content_limited(
                &doc,
                page_id,
                super::pdf_stream::stream_limit_bytes(),
                &format!("PDF page {page_num} content"),
            )
            .and_then(|bytes| {
                let (stripped, _) = super::pdf_inline::strip_inline_images(
                    &bytes,
                    &format!("PDF page {page_num} content"),
                )?;
                lopdf::content::Content::decode(&stripped)
                    .map_err(|error| anyhow::anyhow!("PDF page {page_num}: {error}"))
            });
            match decoded {
                Ok(content) => {
                    let page_text = super::pdf::content_to_text_page(&content);
                    if !page_text.trim().is_empty() {
                        text.push_str(&format!("# Page {}\n", page_num));
                        text.push_str(&detect_structure(&page_text));
                        text.push('\n');
                    }
                }
                // A capped refusal must be visible, not an empty page.
                Err(error) => {
                    tracing::warn!(%error, page = page_num, "Skipping PDF page content");
                }
            }
        }

        Ok(text)
    }
}

impl Parse for MinerUParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        let content = self.extract_text(data)?;
        Ok(new_document(name, content, "application/pdf", data.len()))
    }
}

/// Detect document structure: headings, paragraphs, lists.
fn detect_structure(text: &str) -> String {
    let mut result = String::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Heading detection: short lines with title case or numbers
        if trimmed.len() < 80
            && (trimmed.chars().next().is_some_and(|c| c.is_numeric())
                || trimmed == trimmed.to_uppercase()
                || trimmed.ends_with(':'))
        {
            result.push_str(&format!("## {}\n", trimmed));
        } else if trimmed.starts_with("•") || trimmed.starts_with("-") || trimmed.starts_with("*")
        {
            result.push_str(&format!("- {}\n", trimmed[1..].trim()));
        } else if trimmed.chars().next().is_some_and(|c| c.is_numeric())
            && trimmed.chars().nth(1).is_some_and(|c| c == '.')
        {
            result.push_str(&format!("- {}\n", trimmed));
        } else {
            result.push_str(&format!("{}\n", trimmed));
        }
    }
    result
}


