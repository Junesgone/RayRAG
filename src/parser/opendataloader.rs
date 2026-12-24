//! OpenDataLoader + TCADP parsers.
//!
//! OpenDataLoader includes RAGFlow's remote PDF parsing provider as well as the
//! legacy local generic data loader for XML, YAML, TOML, and log files.
//! TCADP: domain-specific template parser (placeholder).

use crate::parser::{Parse, new_document};
use crate::{Document, Result};
use crate::common::constants::ParseMethod;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

// ── OpenDataLoader ──────────────────────────────────────────────

/// RAGFlow-compatible OpenDataLoader HTTP provider configuration.
#[derive(Clone)]
pub struct OpenDataLoaderConfig {
    api_url: String,
    api_key: Option<String>,
    timeout: Duration,
}

impl fmt::Debug for OpenDataLoaderConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenDataLoaderConfig")
            .field("api_url", &self.api_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl OpenDataLoaderConfig {
    /// Resolve RAGFlow's nested or flat provider credential JSON.
    ///
    /// Invalid JSON behaves like an empty provider object, matching the Python
    /// wrapper. Lowercase keys take precedence over uppercase keys and then
    /// process environment variables.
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

        let api_url = resolve_provider_value(
            provider,
            "opendataloader_apiserver",
            "OPENDATALOADER_APISERVER",
        )
        .or_else(|| fallback_api_url.map(str::to_owned))
        .unwrap_or_default()
        .trim()
        .trim_end_matches('/')
        .to_owned();
        let api_key =
            resolve_provider_value(provider, "opendataloader_api_key", "OPENDATALOADER_API_KEY")
                .and_then(non_empty_trimmed);
        let timeout =
            resolve_provider_value(provider, "opendataloader_timeout", "OPENDATALOADER_TIMEOUT")
                .and_then(|value| value.parse::<u64>().ok())
                .filter(|seconds| *seconds > 0)
                .unwrap_or(600);

        Ok(Self {
            api_url,
            api_key,
            timeout: Duration::from_secs(timeout),
        })
    }

    /// Resolve provider configuration from RAGFlow's deployment variables.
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

    pub fn timeout(&self) -> Duration {
        self.timeout
    }
}

fn resolve_provider_value(provider: &Value, lower: &str, upper: &str) -> Option<String> {
    if let Some(value) = provider.get(lower) {
        return value_string(value);
    }
    if let Some(value) = provider.get(upper) {
        return value_string(value);
    }
    std::env::var(upper).ok()
}

fn value_string(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn non_empty_trimmed(value: impl AsRef<str>) -> Option<String> {
    let value = value.as_ref().trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// Optional multipart fields accepted by OpenDataLoader's convert endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenDataLoaderOptions {
    pub hybrid: Option<String>,
    pub image_output: Option<String>,
    pub sanitize: Option<bool>,
}

/// OpenDataLoader output adapted to RayRAG's marker-aware document pipeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenDataLoaderOutput {
    pub content: String,
    pub structured: bool,
    pub section_count: usize,
    pub table_count: usize,
    pub image_count: usize,
}

/// HTTP client for RAGFlow's OpenDataLoader PDF provider.
#[derive(Clone)]
pub struct OpenDataLoaderClient {
    config: OpenDataLoaderConfig,
    client: reqwest::Client,
}

impl OpenDataLoaderClient {
    pub fn new(config: OpenDataLoaderConfig) -> Result<Self> {
        if config.api_url.is_empty() {
            anyhow::bail!(
                "OpenDataLoader requires OPENDATALOADER_APISERVER or opendataloader_apiserver"
            );
        }
        let client = reqwest::Client::builder()
            .timeout(config.timeout)
            .build()
            .map_err(|error| anyhow::anyhow!("OpenDataLoader HTTP client: {error}"))?;
        Ok(Self { config, client })
    }

    /// Construct the client only when `OPENDATALOADER_APISERVER` is present.
    pub fn from_env() -> Result<Option<Self>> {
        OpenDataLoaderConfig::from_env()?.map(Self::new).transpose()
    }

    /// Probe the exact `/health` endpoint with RAGFlow's fixed five-second timeout.
    pub async fn check_installation(&self) -> bool {
        let mut request = self
            .client
            .get(format!("{}/health", self.config.api_url))
            .timeout(Duration::from_secs(5));
        if let Some(api_key) = self.config.api_key() {
            request = request.bearer_auth(api_key);
        }
        request
            .send()
            .await
            .is_ok_and(|response| response.status() == reqwest::StatusCode::OK)
    }

    /// Submit PDF bytes to the Docling Fast Server endpoint (`/v1/convert/file`,
    /// the Python parser's target), falling back to the legacy `/file_parse`
    /// endpoint used by the Go driver when the service only exposes that route.
    /// RAGFlow retries the request immediately up to three times.
    pub async fn parse_pdf(
        &self,
        file_name: &str,
        data: &[u8],
        options: &OpenDataLoaderOptions,
    ) -> Result<OpenDataLoaderOutput> {
        self.parse_pdf_with_method(file_name, data, options, ParseMethod::Raw)
            .await
    }

    /// Submit PDF bytes with RAGFlow's `parse_method` section contract.
    pub async fn parse_pdf_with_method(
        &self,
        file_name: &str,
        data: &[u8],
        options: &OpenDataLoaderOptions,
        parse_method: ParseMethod,
    ) -> Result<OpenDataLoaderOutput> {
        let mut legacy_endpoint = false;
        let mut attempt = 0usize;
        let mut last_error = None;
        // 72-DPI rendered page boxes: upstream converts Docling TOPLEFT
        // coordinates and legacy bottom-left boxes into image-space tags using
        // the locally rendered page heights.
        let page_sizes = super::pdf_text::pdf_page_sizes(data);
        while attempt < 3 {
            match self.submit_once(file_name, data, options, legacy_endpoint).await {
                Ok((status, body)) => {
                    // Servers running the older `/file_parse` contract return
                    // 404/405 for `/v1/convert/file`; switch routes without
                    // consuming one of the three retry attempts.
                    if !legacy_endpoint && matches!(status.as_u16(), 404 | 405) {
                        legacy_endpoint = true;
                        continue;
                    }
                    let result = if !status.is_success() {
                        Err(anyhow::anyhow!("OpenDataLoader HTTP {status}: {body}"))
                    } else {
                        convert_response_body_with_sizes_and_method(
                            &body,
                            &page_sizes,
                            parse_method,
                        )
                    };
                    match result {
                        Ok(output) => return Ok(output),
                        Err(error) => {
                            last_error = Some(error);
                            attempt += 1;
                        }
                    }
                }
                Err(error) => {
                    last_error = Some(error);
                    attempt += 1;
                }
            }
        }
        let error = last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "unknown error".to_owned());
        anyhow::bail!("OpenDataLoader service call failed after 3 attempts: {error}")
    }

    async fn submit_once(
        &self,
        file_name: &str,
        data: &[u8],
        options: &OpenDataLoaderOptions,
        legacy_endpoint: bool,
    ) -> Result<(reqwest::StatusCode, String)> {
        let part = reqwest::multipart::Part::bytes(data.to_vec())
            .file_name(file_name.to_owned())
            .mime_str("application/pdf")
            .map_err(|error| anyhow::anyhow!("OpenDataLoader PDF multipart: {error}"))?;
        let field_name = if legacy_endpoint { "file" } else { "files" };
        let mut form = reqwest::multipart::Form::new().part(field_name, part);
        if !legacy_endpoint {
            // Upstream Python always requests Docling JSON + Markdown output.
            form = form.text("to_formats", "[\"json\", \"md\"]");
        }
        if let Some(hybrid) = options.hybrid.as_deref() {
            form = form.text("hybrid", hybrid.to_owned());
        }
        if let Some(image_output) = options.image_output.as_deref() {
            form = form.text("image_output", image_output.to_owned());
        }
        if let Some(sanitize) = options.sanitize {
            form = form.text(
                "sanitize",
                if sanitize { "true" } else { "false" }.to_owned(),
            );
        }

        let endpoint = if legacy_endpoint {
            "/file_parse"
        } else {
            "/v1/convert/file"
        };
        let mut request = self
            .client
            .post(format!("{}{endpoint}", self.config.api_url))
            .multipart(form);
        if let Some(api_key) = self.config.api_key() {
            request = request.bearer_auth(api_key);
        }
        let response = request
            .send()
            .await
            .map_err(|error| anyhow::anyhow!("OpenDataLoader submit: {error}"))?;
        let status = response.status();
        let body = response
            .text()
            .await
            .map_err(|error| anyhow::anyhow!("OpenDataLoader response read: {error}"))?;
        Ok((status, body))
    }
}

#[derive(Default)]
struct ConvertedElements {
    blocks: Vec<String>,
    sections: usize,
    tables: usize,
    images: usize,
}

fn response_to_output(
    json_doc: Option<Value>,
    md_text: Option<&str>,
) -> Result<OpenDataLoaderOutput> {
    response_to_output_with_sizes(json_doc, md_text, &[])
}

fn response_to_output_with_sizes(
    json_doc: Option<Value>,
    md_text: Option<&str>,
    page_sizes: &[Option<(f64, f64)>],
) -> Result<OpenDataLoaderOutput> {
    response_to_output_with_sizes_and_method(json_doc, md_text, page_sizes, ParseMethod::Raw)
}

fn response_to_output_with_sizes_and_method(
    json_doc: Option<Value>,
    md_text: Option<&str>,
    page_sizes: &[Option<(f64, f64)>],
    parse_method: ParseMethod,
) -> Result<OpenDataLoaderOutput> {
    let mut converted = ConvertedElements::default();
    if let Some(root) = json_doc.as_ref() {
        walk_elements(root, &mut converted, page_sizes, parse_method);
    }
    finish_output(converted, md_text, parse_method)
}

fn convert_response_body(body: &str) -> Result<OpenDataLoaderOutput> {
    convert_response_body_with_sizes(body, &[])
}

fn convert_response_body_with_sizes(
    body: &str,
    page_sizes: &[Option<(f64, f64)>],
) -> Result<OpenDataLoaderOutput> {
    convert_response_body_with_sizes_and_method(body, page_sizes, ParseMethod::Raw)
}

fn convert_response_body_with_sizes_and_method(
    body: &str,
    page_sizes: &[Option<(f64, f64)>],
    parse_method: ParseMethod,
) -> Result<OpenDataLoaderOutput> {
    let payload: Value = serde_json::from_str(body)
        .map_err(|error| anyhow::anyhow!("OpenDataLoader response decode: {error}"))?;
    let mut converted = ConvertedElements::default();
    let mut md_text: Option<String> = None;
    match &payload {
        Value::String(text) => md_text = Some(text.clone()),
        Value::Object(result) => {
            let parsed_inner = result
                .get("document")
                .and_then(Value::as_object)
                .and_then(|doc| doc.get("json_content"))
                .and_then(|value| match value {
                    Value::String(text) => serde_json::from_str::<Value>(text).ok(),
                    Value::Object(_) => Some(value.clone()),
                    _ => None,
            });
            if let Some(inner) = parsed_inner.as_ref().filter(|value| is_docling_document(value)) {
                walk_elements(
                    &docling_elements(inner, page_sizes),
                    &mut converted,
                    page_sizes,
                    parse_method,
                );
            } else if let Some(doc) = result
                .get("document")
                .filter(|value| is_docling_document(value))
            {
                walk_elements(
                    &docling_elements(doc, page_sizes),
                    &mut converted,
                    page_sizes,
                    parse_method,
                );
            } else if is_docling_document(&payload) {
                walk_elements(
                    &docling_elements(&payload, page_sizes),
                    &mut converted,
                    page_sizes,
                    parse_method,
                );
            } else {
                if let Some(root) = result.get("json_doc").filter(|value| !value.is_null()) {
                    walk_elements(root, &mut converted, page_sizes, parse_method);
                }
                md_text = result
                    .get("md_text")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        }
        _ => {}
    }
    finish_output(converted, md_text.as_deref(), parse_method)
}

fn finish_output(
    mut converted: ConvertedElements,
    md_text: Option<&str>,
    parse_method: ParseMethod,
) -> Result<OpenDataLoaderOutput> {

    let structured = !converted.blocks.is_empty();
    if converted.sections == 0
        && let Some(markdown) = md_text.map(str::trim).filter(|text| !text.is_empty())
    {
        // `_sections_from_markdown`: manual/pipeline -> (text, "text", ""),
        // paper -> (text, "text"), raw/naive -> (text, "").
        let block = match parse_method {
            ParseMethod::Manual | ParseMethod::Pipeline | ParseMethod::Paper => {
                format!("[text] {markdown}")
            }
            _ => markdown.to_owned(),
        };
        converted.blocks.push(block);
    }
    if converted.blocks.is_empty() {
        anyhow::bail!("OpenDataLoader returned no parsed content");
    }

    Ok(OpenDataLoaderOutput {
        content: converted.blocks.join("\n\n"),
        structured,
        section_count: converted.sections,
        table_count: converted.tables,
        image_count: converted.images,
    })
}

/// A DoclingDocument carries `texts`/`tables`/`pictures` collections. The
/// opendataloader-pdf-hybrid service returns this shape nested under
/// `document.json_content`; legacy endpoints return a flat `json_doc`.
fn is_docling_document(value: &Value) -> bool {
    value.as_object().is_some_and(|object| {
        object.contains_key("texts")
            || object.contains_key("tables")
            || object.contains_key("pictures")
    })
}

/// Normalize a DoclingDocument into the intermediate element list consumed by
/// [`walk_elements`], mirroring upstream `_normalize_docling_response`.
fn docling_elements(doc: &Value, page_sizes: &[Option<(f64, f64)>]) -> Value {
    let mut elements: Vec<Value> = Vec::new();
    if let Some(texts) = doc.get("texts").and_then(Value::as_array) {
        for item in texts {
            let Some(item) = item.as_object() else {
                continue;
            };
            let label = item
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_ascii_lowercase();
            if matches!(label.as_str(), "page_header" | "page_footer") {
                continue;
            }
            let mut element = serde_json::Map::new();
            element.insert("type".to_owned(), Value::String(label));
            element.insert(
                "text".to_owned(),
                item.get("text").cloned().unwrap_or(Value::String(String::new())),
            );
            apply_docling_provenance(item, &mut element, page_sizes);
            elements.push(Value::Object(element));
        }
    }
    if let Some(tables) = doc.get("tables").and_then(Value::as_array) {
        for item in tables {
            let Some(item) = item.as_object() else {
                continue;
            };
            let mut element = serde_json::Map::new();
            element.insert("type".to_owned(), Value::String("table".to_owned()));
            element.insert(
                "table_cells".to_owned(),
                item.get("table_cells")
                    .cloned()
                    .unwrap_or(Value::Array(Vec::new())),
            );
            element.insert(
                "num_rows".to_owned(),
                item.get("num_rows").cloned().unwrap_or(Value::from(0)),
            );
            element.insert(
                "num_cols".to_owned(),
                item.get("num_cols").cloned().unwrap_or(Value::from(0)),
            );
            apply_docling_provenance(item, &mut element, page_sizes);
            elements.push(Value::Object(element));
        }
    }
    if let Some(pictures) = doc.get("pictures").and_then(Value::as_array) {
        for item in pictures {
            let Some(item) = item.as_object() else {
                continue;
            };
            let caption = item
                .get("data")
                .and_then(Value::as_object)
                .and_then(|data| data.get("description"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let mut element = serde_json::Map::new();
            element.insert("type".to_owned(), Value::String("picture".to_owned()));
            element.insert("content".to_owned(), Value::String(caption));
            apply_docling_provenance(item, &mut element, page_sizes);
            elements.push(Value::Object(element));
        }
    }
    Value::Array(elements)
}

fn walk_elements(
    node: &Value,
    converted: &mut ConvertedElements,
    page_sizes: &[Option<(f64, f64)>],
    parse_method: ParseMethod,
) {
    match node {
        Value::Object(object) => {
            if object.get("type").and_then(Value::as_str).is_some()
                && (object.get("content").is_some()
                    || object.get("text").is_some()
                    || object.get("cells").is_some()
                    || object.get("table_cells").is_some()
                    || object.get("html").is_some()
                    || object.get("html_content").is_some())
            {
                convert_element(node, converted, page_sizes, parse_method);
            }
            for child in object.values() {
                walk_elements(child, converted, page_sizes, parse_method);
            }
        }
        Value::Array(items) => {
            for item in items {
                walk_elements(item, converted, page_sizes, parse_method);
            }
        }
        _ => {}
    }
}

fn convert_element(
    element: &Value,
    converted: &mut ConvertedElements,
    page_sizes: &[Option<(f64, f64)>],
    parse_method: ParseMethod,
) {
    let element_type = element
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let text = element_text(element).trim().to_owned();
    let tag = element_line_tag(element, page_sizes);
    match element_type.as_str() {
        "table" => {
            let table = element
                .get("html")
                .or_else(|| element.get("html_content"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .or_else(|| table_cells_html(element))
                .unwrap_or_else(|| text.clone());
            if !table.is_empty() {
                converted
                    .blocks
                    .push(format!("<!--TABLE_START-->\n{table}{tag}\n<!--TABLE_END-->"));
                converted.tables += 1;
            } else if !tag.is_empty() {
                // Upstream `_transfer_from_json` keeps a table entry even when
                // both HTML and text extraction are empty, carrying the
                // cropped page region as its image. Keep a typed table
                // section with the position tag and a `[Table]` placeholder
                // (recognized by the pipeline's empty-table fallback) so the
                // pipeline can crop the region from the rendered page and
                // describe it with the tenant vision model. Without geometry
                // there is no region to crop, so the empty table is skipped.
                converted.blocks.push(format!(
                    "<!--TABLE_START-->\n[Table]{tag}\n<!--TABLE_END-->"
                ));
                converted.tables += 1;
            }
        }
        "image" | "picture" | "figure" => {
            let caption = if text.is_empty() { "[Image]" } else { &text };
            converted
                .blocks
                .push(format!("<!--IMAGE_START-->\n{caption}{tag}\n<!--IMAGE_END-->"));
            converted.images += 1;
        }
        "formula" | "equation" => {
            if !text.is_empty() {
                converted.blocks.push(format!(
                    "{}{text}{tag}",
                    typed_element_prefix(parse_method, "equation")
                ));
                converted.sections += 1;
            }
        }
        _ => {
            if !text.is_empty() {
                let layout_type = if element_type.is_empty() {
                    "text"
                } else {
                    element_type.as_str()
                };
                converted.blocks.push(format!(
                    "{}{text}{tag}",
                    typed_element_prefix(parse_method, layout_type)
                ));
                converted.sections += 1;
            }
        }
    }
}

/// `_transfer_from_json` / `_sections_from_markdown` typed tuples: the
/// layout type is the second element for `manual`/`pipeline`/`paper` callers.
/// RayRAG serializes it as a `[type] ` prefix; tables/images stay in their
/// separate typed marker sections (`_transfer_to_tables` equivalent).
fn typed_element_prefix(parse_method: ParseMethod, layout_type: &str) -> String {
    match parse_method {
        ParseMethod::Manual | ParseMethod::Pipeline | ParseMethod::Paper => {
            format!("[{layout_type}] ")
        }
        _ => String::new(),
    }
}

/// Upstream `_normalize_docling_response` → `_extract_docling_prov`: attach
/// 1-based page number and bottom-left bounding box from the first provenance
/// entry. Docling's TOPLEFT `t`/`b` are flipped through the page height when a
/// page box is known, matching the rendered-page height upstream uses.
fn apply_docling_provenance(
    item: &serde_json::Map<String, Value>,
    element: &mut serde_json::Map<String, Value>,
    page_sizes: &[Option<(f64, f64)>],
) {
    let Some(prov) = item
        .get("prov")
        .and_then(Value::as_array)
        .and_then(|list| list.first())
        .and_then(Value::as_object)
    else {
        return;
    };
    let Some(page_no) = prov.get("page_no").and_then(|value| json_index(Some(value))) else {
        return;
    };
    if page_no <= 0 {
        return;
    }
    let Some(bbox) = prov.get("bbox").and_then(Value::as_object) else {
        return;
    };
    let (Some(left), Some(top), Some(right), Some(bottom)) = (
        bbox.get("l").and_then(json_float),
        bbox.get("t").and_then(json_float),
        bbox.get("r").and_then(json_float),
        bbox.get("b").and_then(json_float),
    ) else {
        return;
    };
    let page_height = page_sizes
        .get((page_no - 1) as usize)
        .copied()
        .flatten()
        .map(|(_, height)| height);
    let (bottom_to_bottom, top_to_bottom) = match page_height {
        Some(height) => (height - bottom, height - top),
        None => (bottom, top),
    };
    element.insert("page_number".to_owned(), Value::from(page_no));
    element.insert(
        "bounding_box".to_owned(),
        serde_json::json!([left, bottom_to_bottom, right, top_to_bottom]),
    );
}

/// Upstream `_make_line_tag`: emit a position tag only when the page was
/// rendered (here: its PDF page box is known). Legacy OpenDataLoader boxes use
/// bottom-left PDF points; normalized Docling boxes were flipped above, so the
/// subtraction below returns Docling's original top-left `t`/`b` values.
fn element_line_tag(element: &Value, page_sizes: &[Option<(f64, f64)>]) -> String {
    let Some(object) = element.as_object() else {
        return String::new();
    };
    let Some(page_number) = object
        .get("page number")
        .or_else(|| object.get("page_number"))
        .or_else(|| object.get("page"))
        .and_then(|value| json_index(Some(value)))
        .filter(|page| *page > 0)
    else {
        return String::new();
    };
    let Some((_, page_height)) = page_sizes
        .get((page_number - 1) as usize)
        .copied()
        .flatten()
    else {
        return String::new();
    };
    if page_height <= 0.0 {
        return String::new();
    }
    let Some(bbox) = object
        .get("bounding box")
        .or_else(|| object.get("bounding_box"))
        .or_else(|| object.get("bbox"))
        .and_then(Value::as_array)
        .filter(|bbox| bbox.len() >= 4)
    else {
        return String::new();
    };
    let mut coords = [0.0_f64; 4];
    for (target, value) in coords.iter_mut().zip(bbox.iter().take(4)) {
        let Some(value) = json_float(value).filter(|value| value.is_finite()) else {
            return String::new();
        };
        *target = value;
    }
    let [left, bottom, right, top] = coords;
    let x0 = left.min(right);
    let x1 = left.max(right);
    let y0 = bottom.min(top);
    let y1 = bottom.max(top);
    format!(
        "@@{page_number}\t{x0:.1}\t{x1:.1}\t{:.1}\t{:.1}##",
        page_height - y1,
        page_height - y0
    )
}

fn json_float(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn element_text(element: &Value) -> String {
    // Upstream `_element_text`: content wins even when empty, then text, then
    // row-wise `cells`; callers strip the returned value.
    if let Some(content) = element.get("content").and_then(Value::as_str) {
        return content.to_owned();
    }
    if let Some(text) = element.get("text").and_then(Value::as_str) {
        return text.to_owned();
    }
    cells_text(element.get("cells"))
}

/// Docling/OpenDataLoader `table_cells` → HTML table (mirrors upstream
/// `_element_html`): position by `start_row_offset_idx`/`start_col_offset_idx`,
/// honour spans, skip spanned/invalid cells and escape cell text.
fn table_cells_html(element: &Value) -> Option<String> {
    let cells = element.get("table_cells").and_then(Value::as_array)?;
    if cells.is_empty() {
        return None;
    }
    let num_rows = json_index(element.get("num_rows")).unwrap_or(0);
    let num_cols = json_index(element.get("num_cols")).unwrap_or(0);
    if num_rows <= 0 || num_cols <= 0 {
        return None;
    }
    let num_rows = usize::try_from(num_rows).ok()?;
    let num_cols = usize::try_from(num_cols).ok()?;
    // Keep HTML construction bounded; the remote service should never send a
    // table larger than this (protects memory on hostile/buggy responses).
    if num_rows.saturating_mul(num_cols) > 2_000_000 {
        return None;
    }
    #[derive(Clone, Default)]
    struct Cell {
        text: String,
        row_span: usize,
        col_span: usize,
        skip: bool,
    }
    let mut grid = vec![vec![Cell::default(); num_cols]; num_rows];
    for cell in cells {
        let Some(cell) = cell.as_object() else {
            continue;
        };
        let Some(row) = cell_offset(cell.get("start_row_offset_idx")) else {
            continue;
        };
        let Some(col) = cell_offset(cell.get("start_col_offset_idx")) else {
            continue;
        };
        let Some(row_span) = cell_span(cell.get("row_span")) else {
            continue;
        };
        let Some(col_span) = cell_span(cell.get("col_span")) else {
            continue;
        };
        if row < 0 || col < 0 {
            continue;
        }
        let (row, col) = (row as usize, col as usize);
        if row >= num_rows || col >= num_cols {
            continue;
        }
        let text = python_cell_string(cell.get("text")).unwrap_or_default();
        grid[row][col] = Cell {
            text: escape_html(&text),
            row_span,
            col_span,
            skip: false,
        };
        let row_end = row.saturating_add(row_span).min(num_rows);
        let col_end = col.saturating_add(col_span).min(num_cols);
        for rr in row..row_end {
            for cc in col..col_end {
                if rr == row && cc == col {
                    continue;
                }
                grid[rr][cc] = Cell {
                    skip: true,
                    ..Cell::default()
                };
            }
        }
    }
    let mut html = String::from("<table>");
    for row in grid {
        html.push_str("<tr>");
        for cell in row {
            if cell.skip {
                continue;
            }
            html.push_str("<td");
            if cell.row_span > 1 {
                html.push_str(&format!(" rowspan=\"{}\"", cell.row_span));
            }
            if cell.col_span > 1 {
                html.push_str(&format!(" colspan=\"{}\"", cell.col_span));
            }
            html.push('>');
            html.push_str(&cell.text);
            html.push_str("</td>");
        }
        html.push_str("</tr>");
    }
    html.push_str("</table>");
    Some(html)
}

fn json_index(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().filter(|value| value.is_finite()).map(|value| value as i64)),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Upstream `int(c.get(offset) or 0)`: missing/null become 0, non-numeric
/// values skip the cell (`continue`).
fn cell_offset(value: Option<&Value>) -> Option<i64> {
    match value {
        None | Some(Value::Null) => Some(0),
        other => json_index(other),
    }
}

/// Upstream `max(1, int(c.get(span) or 1))`; missing/null/zero become 1.
fn cell_span(value: Option<&Value>) -> Option<usize> {
    let raw = match value {
        None | Some(Value::Null) => 1,
        Some(Value::Number(number)) if number.as_f64() == Some(0.0) => 1,
        other => json_index(other)?,
    };
    Some(raw.max(1) as usize)
}

/// Python `str(value or "")` for cell payloads: None/false/0/empty map to
/// `None` so callers can fall back to the next field; numbers/true stringify.
fn python_cell_string(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::Bool(false) => None,
        Value::Bool(true) => Some("True".to_owned()),
        Value::Number(number) if number.as_f64() == Some(0.0) => None,
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) if text.is_empty() => None,
        Value::String(text) => Some(text.clone()),
        other => Some(other.to_string()),
    }
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#x27;"),
            _ => out.push(ch),
        }
    }
    out
}

fn cells_text(cells: Option<&Value>) -> String {
    let Some(cells) = cells.and_then(Value::as_array) else {
        return String::new();
    };
    let mut rows: BTreeMap<i64, Vec<String>> = BTreeMap::new();
    for cell in cells {
        let Some(cell) = cell.as_object() else {
            continue;
        };
        // Upstream treats row 0 as a real index (no `or`-chain fallback) and
        // only consults `row_index` when `row` is absent/null.
        let raw_row = cell
            .get("row")
            .filter(|value| !value.is_null())
            .or_else(|| cell.get("row_index").filter(|value| !value.is_null()));
        let row = raw_row.and_then(|value| json_index(Some(value))).unwrap_or(0);
        let content = python_cell_string(cell.get("content"))
            .or_else(|| python_cell_string(cell.get("text")))
            .unwrap_or_default();
        rows.entry(row).or_default().push(content);
    }
    rows.into_values()
        .map(|columns| columns.join(" | "))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Legacy local structured-text parser. It remains registered for XML and
/// related formats; remote PDF parsing is handled by `OpenDataLoaderClient`.
#[derive(Default)]
pub struct OpenDataLoaderParser;

impl OpenDataLoaderParser {
    pub fn new() -> Self {
        Self
    }

    fn extract_text(&self, name: &str, data: &[u8]) -> Result<String> {
        let ext = std::path::Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();

        match ext.as_str() {
            "xml" => extract_xml(data),
            "yaml" | "yml" => extract_yaml(data),
            "toml" => Ok(extract_toml(data)),
            "log" | "txt" => Ok(String::from_utf8_lossy(data).to_string()),
            _ => Ok(String::from_utf8_lossy(data).to_string()),
        }
    }
}

impl Parse for OpenDataLoaderParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        let content = self.extract_text(name, data)?;
        let mime = match std::path::Path::new(name)
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "xml" => "text/xml",
            "yaml" | "yml" => "application/x-yaml",
            "toml" => "application/toml",
            "log" | "txt" => "text/plain",
            _ => "application/octet-stream",
        };
        Ok(new_document(name, content, mime, data.len()))
    }
}

fn extract_xml(data: &[u8]) -> Result<String> {
    let xml = String::from_utf8_lossy(data);
    let re = regex::Regex::new(r"<([a-zA-Z_][^>\s/]*)[^>]*>([^<]*)</([a-zA-Z_][^>\s/]*)>")?;
    let mut text = String::new();
    for cap in re.captures_iter(&xml) {
        if cap[1] != cap[3] {
            continue;
        }
        let tag = &cap[1];
        let value = cap[2].trim();
        if !value.is_empty() {
            text.push_str(&format!("{}: {}\n", tag, value));
        }
    }
    Ok(text)
}

fn extract_yaml(data: &[u8]) -> Result<String> {
    let content = String::from_utf8_lossy(data);
    let mut text = String::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("---") {
            continue;
        }
        // Convert "key: value" to structured text
        if let Some((k, v)) = trimmed.split_once(':') {
            text.push_str(&format!("{}: {} \n", k.trim(), v.trim()));
        } else {
            text.push_str(&format!("{}\n", trimmed));
        }
    }
    Ok(text)
}

fn extract_toml(data: &[u8]) -> String {
    let content = String::from_utf8_lossy(data);
    let mut text = String::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') {
            text.push_str(&format!("Section: {}\n", trimmed));
        } else if let Some((k, v)) = trimmed.split_once('=') {
            text.push_str(&format!("{}: {}\n", k.trim(), v.trim().trim_matches('"')));
        } else {
            text.push_str(&format!("{}\n", trimmed));
        }
    }
    text
}


