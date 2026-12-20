//! MinerU PDF parsers.
//!
//! The remote client follows both fixed RAGFlow v0.26.4 protocols: the Python
//! parser's synchronous ZIP/content-list response and the Go parser's
//! submit/task-result Markdown response. The legacy local parser remains a
//! lightweight, dependency-free fallback for direct PDF text extraction.

use crate::parser::{Parse, new_document};
use crate::{Document, Result};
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
}

impl Default for MinerURequestOptions {
    fn default() -> Self {
        Self {
            language: "English".to_owned(),
            method: "auto".to_owned(),
            formula_enable: true,
            table_enable: true,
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
        };
        options.validate()?;
        Ok(options)
    }

    fn validate(&self) -> Result<()> {
        if !MINERU_PARSE_METHODS.contains(&self.method.as_str()) {
            anyhow::bail!(
                "Invalid MinerU parse method '{}'; expected auto, txt, or ocr",
                self.method
            );
        }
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
    pub block_count: usize,
    /// Image/chart resources aligned with the image markers in `content`.
    pub images: Vec<MinerUImage>,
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
            .text("start_page_id", "0")
            .text("end_page_id", "99999");
        if let Some(server_url) = self.config.server_url.as_deref() {
            form = form.text("server_url", server_url.to_owned());
        }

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
            return output_from_zip(&body, &upload_name, options.table_enable, &page_sizes);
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
            && selected.is_none_or(|(best_rank, _)| rank < best_rank)
        {
            selected = Some((rank, index));
        }
    }
    let (_, index) =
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
    let outputs: Value = serde_json::from_str(&json)
        .map_err(|error| anyhow::anyhow!("MinerU content-list decode: {error}"))?;
    let outputs = outputs
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("MinerU content-list root must be an array"))?;
    let mut needed: std::collections::HashSet<String> = std::collections::HashSet::new();
    for output in outputs {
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
    convert_content_list_with_images_sized(outputs, table_enable, &images, page_sizes)
}

fn convert_content_list(outputs: &[Value], table_enable: bool) -> Result<MinerUOutput> {
    convert_content_list_with_images(outputs, table_enable, &HashMap::new())
}

fn convert_content_list_with_images(
    outputs: &[Value],
    table_enable: bool,
    image_bytes: &HashMap<String, Vec<u8>>,
) -> Result<MinerUOutput> {
    convert_content_list_with_images_sized(outputs, table_enable, image_bytes, &[])
}

fn convert_content_list_with_images_sized(
    outputs: &[Value],
    table_enable: bool,
    image_bytes: &HashMap<String, Vec<u8>>,
    page_sizes: &[Option<(f64, f64)>],
) -> Result<MinerUOutput> {
    let mut blocks = Vec::new();
    let mut images = Vec::new();
    let mut image_markers = 0usize;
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
        if section.is_empty() && existing_image.is_none() {
            continue;
        }
        // Upstream `_transfer_to_sections` appends `_line_tag(output)` to every
        // emitted section. MinerU content-list boxes are normalized to 0..1000,
        // rescaled into the 72-DPI PDF page box when the page was rendered (or
        // its PDF page box is known), and left raw otherwise.
        let tag = mineru_line_tag(output, page_sizes).unwrap_or_default();
        match marker {
            Some("table") => {
                blocks.push(format!(
                    "<!--TABLE_START-->\n{section}{tag}\n<!--TABLE_END-->"
                ))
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
                blocks.push(format!("<!--IMAGE_START-->\n{content}\n<!--IMAGE_END-->"));
            }
            _ => blocks.push(format!("{section}{tag}")),
        }
    }
    if blocks.is_empty() {
        anyhow::bail!("MinerU returned no usable content blocks");
    }
    Ok(MinerUOutput {
        block_count: blocks.len(),
        content: blocks.join("\n\n"),
        structured: true,
        images,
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

/// Upstream `_line_tag`: `@@page\tx0\tx1\ttop\tbott##` (1-based page).
/// Content-list `bbox` is normalized to 0..1000 and rescaled to the rendered
/// 72-DPI page image size when available (`_content_bbox_to_page_space`), which
/// matches the PDF page box used by the other layout providers.
fn mineru_line_tag(output: &Value, page_sizes: &[Option<(f64, f64)>]) -> Option<String> {
    let page_idx = match output.get("page_idx") {
        None | Some(Value::Null) => return None,
        Some(value) => value
            .as_i64()
            .or_else(|| value.as_u64().and_then(|value| i64::try_from(value).ok()))
            .or_else(|| {
                value
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .map(|value| value as i64)
            })?,
    };
    let mut coordinates = [0.0_f64; 4];
    if let Some(bbox) = output.get("bbox").and_then(Value::as_array)
        && bbox.len() >= 4
    {
        for (target, value) in coordinates.iter_mut().zip(bbox.iter().take(4)) {
            *target = value
                .as_f64()
                .or_else(|| {
                    value
                        .as_str()
                        .and_then(|text| text.trim().parse::<f64>().ok())
                })
                .filter(|value| value.is_finite())
                .unwrap_or(0.0);
        }
    }
    let [mut x0, mut top, mut x1, mut bott] = coordinates;
    if x0 > x1 {
        std::mem::swap(&mut x0, &mut x1);
    }
    if top > bott {
        std::mem::swap(&mut top, &mut bott);
    }
    if page_idx >= 0
        && let Some(Some((page_width, page_height))) = page_sizes.get(page_idx as usize)
        && *page_width > 0.0
        && *page_height > 0.0
    {
        x0 = x0 / 1000.0 * page_width;
        x1 = x1 / 1000.0 * page_width;
        top = top / 1000.0 * page_height;
        bott = bott / 1000.0 * page_height;
    }
    Some(format!(
        "@@{}\t{x0:.1}\t{x1:.1}\t{top:.1}\t{bott:.1}##",
        page_idx + 1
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


