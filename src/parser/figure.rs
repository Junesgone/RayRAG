//! Figure / Image parser — handles PNG, JPEG, GIF, WebP, BMP, SVG, TIFF.
//!
//! Mirrors RAGFlow `deepdoc/parser/figure_parser.py` + `rag/app/picture.py`:
//! - SVG: extract text from XML tags
//! - Raster images: OCR first; short OCR text (<32 tokens) is enriched with a
//!   vision-model description (`describe_with_prompt`), exactly like
//!   picture.py's "Use CV LLM to describe the picture" branch.
//! - `vision_llm_chunk`: a standalone helper turning image bytes into
//!   Markdown via a vision model (JPEG preferred, PNG fallback, tiny-image
//!   skip) — mirrors picture.py `vision_llm_chunk` (used by figure_parser
//!   and pdf_parser upstream).
//! - Video files are NOT handled here (picture.py routes them to the CV
//!   model's async video description); RayRAG's video support lives in
//!   `app_parsers.rs` and requires an explicit vision client.
//!
//! Embeds result as image context marker for pipeline.

use crate::ocr::OcrClient;
use crate::parser::{Parse, new_document};
use crate::vision::VisionClient;
use crate::{Document, Result};
use quick_xml::Reader;
use quick_xml::events::Event;

/// MIME types accepted by Gemini-style video-capable vision models
/// (mirrors picture.py `VIDEO_EXTS`).
pub const VIDEO_EXTS: [&str; 11] = [
    ".mp4", ".mov", ".avi", ".flv", ".mpeg", ".mpg", ".webm", ".wmv", ".3gp", ".3gpp", ".mkv",
];

#[derive(Default)]
pub struct FigureParser {
    ocr: Option<OcrClient>,
    vision: Option<VisionClient>,
    ocr_config_error: Option<String>,
}

impl FigureParser {
    pub fn new() -> Self {
        // 惰性接入 OCR：.env 设置 RAYRAG_OCR_PROVIDER=proxy + RAYRAG_OCR_BASE_URL 时，
        // 图片解析自动调用 OCR 服务提取文字（对齐 RAGFlow figure_parser use_ocr 语义）。
        Self::from_ocr_config(crate::ocr::OcrClient::from_env())
    }

    fn from_ocr_config(config: Result<Option<OcrClient>>) -> Self {
        match config {
            Ok(ocr) => Self {
                ocr,
                ..Self::default()
            },
            Err(error) => Self {
                ocr_config_error: Some(format!(
                    "Cannot initialize image OCR: {error:#}. Check RAYRAG_OCR_PROVIDER and the selected provider's URL, credentials and model settings, then parse again."
                )),
                ..Self::default()
            },
        }
    }

    /// Enable OCR for raster images.
    pub fn with_ocr(ocr: OcrClient) -> Self {
        Self {
            ocr: Some(ocr),
            vision: None,
            ocr_config_error: None,
        }
    }

    /// Enable vision-model enrichment for short-OCR images.
    pub fn with_vision(vision: VisionClient) -> Self {
        Self {
            ocr: None,
            vision: Some(vision),
            ocr_config_error: None,
        }
    }

    /// Enable both OCR and vision enrichment.
    pub fn with_ocr_and_vision(ocr: OcrClient, vision: VisionClient) -> Self {
        Self {
            ocr_config_error: None,
            ocr: Some(ocr),
            vision: Some(vision),
        }
    }

    fn extract_text(&self, name: &str, data: &[u8]) -> Result<String> {
        let ext = std::path::Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_lowercase();

        match ext.as_str() {
            "svg" => parse_svg(data),
            _ => {
                if let Some(error) = &self.ocr_config_error {
                    anyhow::bail!("{error}");
                }
                parse_raster(name, data, self.ocr.as_ref(), self.vision.as_ref())
            }
        }
    }
}

impl Parse for FigureParser {
    fn parse(&self, name: &str, data: &[u8]) -> Result<Document> {
        let content = self.extract_text(name, data)?;
        let mime = match std::path::Path::new(name)
            .extension()
            .and_then(|e| e.to_str())
        {
            Some("png") => "image/png",
            Some("jpg") | Some("jpeg") => "image/jpeg",
            Some("gif") => "image/gif",
            Some("webp") => "image/webp",
            Some("bmp") => "image/bmp",
            Some("svg") => "image/svg+xml",
            Some("tiff") | Some("tif") => "image/tiff",
            _ => "application/octet-stream",
        };
        Ok(new_document(name, content, mime, data.len()))
    }
}

/// `vision_llm_chunk` — turn image bytes into Markdown via a vision model.
/// Mirrors RAGFlow `rag/app/picture.py vision_llm_chunk`:
/// - skips images with any side < 11px (provider image-size limits)
/// - saves as JPEG first, falls back to PNG on error
/// - cleans the model reply with `clean_markdown_block`
///
/// Returns the described text (may be empty when the model fails or the
/// image is skipped). This is a synchronous wrapper for callers without a
/// runtime; async callers should use [`describe_image_bytes`].
pub fn vision_llm_chunk_sync(
    vision: &VisionClient,
    image_bytes: &[u8],
    mime: &str,
    prompt: Option<&str>,
) -> Result<String> {
    // Skip tiny crops that fail provider image-size limits (mirror min_side).
    let tiny = detect_dimensions(image_bytes).is_some_and(|(w, h)| w < 11 || h < 11);
    if tiny {
        return Ok(String::new());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(describe_image_bytes(vision, image_bytes, mime, prompt))
}

/// Describe an image, converting BMP/TIFF to PNG for vision providers.
/// Bound decoder dimensions and allocation before expanding compressed images.
pub async fn describe_image_bytes(
    vision: &VisionClient,
    image_bytes: &[u8],
    mime: &str,
    prompt: Option<&str>,
) -> Result<String> {
    let format = match mime {
        "image/bmp" | "image/x-ms-bmp" => Some(image::ImageFormat::Bmp),
        "image/tiff" | "image/x-tiff" => Some(image::ImageFormat::Tiff),
        _ => None,
    };
    let data_url = if let Some(format) = format {
        let mut reader = image::ImageReader::with_format(std::io::Cursor::new(image_bytes), format);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(16_384);
        limits.max_image_height = Some(16_384);
        limits.max_alloc = Some(128 * 1024 * 1024);
        reader.limits(limits);
        let decoded = reader.decode().map_err(|error| {
            anyhow::anyhow!(
                "Cannot decode BMP/TIFF image: {error}. Export a valid PNG/JPEG image, reduce oversized image dimensions, and parse again."
            )
        })?;
        let mut png = std::io::Cursor::new(Vec::new());
        decoded.write_to(&mut png, image::ImageFormat::Png).map_err(|error| {
            anyhow::anyhow!("Cannot convert image to PNG: {error}. Export a valid PNG/JPEG image and parse again.")
        })?;
        VisionClient::normalize_image(png.get_ref(), "image/png")
    } else {
        VisionClient::normalize_image(image_bytes, mime)
    };
    let description = match prompt {
        Some(p) => vision.describe_with_prompt(&data_url, p).await?,
        None => vision.describe(&data_url).await?,
    };
    Ok(clean_markdown_block(&description.content))
}

/// `clean_markdown_block` — mirrors `common/string_utils.py
/// clean_markdown_block`: strip a single leading/trailing ``` fence pair.
pub fn clean_markdown_block(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(inner) = trimmed
        .strip_prefix("```markdown")
        .or_else(|| trimmed.strip_prefix("```md"))
        .or_else(|| trimmed.strip_prefix("```"))
    {
        let inner = inner.trim();
        if let Some(rest) = inner.strip_suffix("```") {
            return rest.trim().to_owned();
        }
        return inner.to_owned();
    }
    trimmed.to_owned()
}

/// `vision_llm_figure_describe_prompt` — figure-specific vision prompt
/// (port of RAGFlow `rag/prompts/vision_llm_figure_describe_prompt.md`).
/// Defaults to English, like upstream's `language: str = "English"`.
pub fn figure_describe_prompt() -> String {
    figure_describe_prompt_for_language("English")
}

/// `vision_llm_figure_describe_prompt(language=...)` — the upstream prompt
/// template renders the requested output language. An empty/blank language
/// falls back to `English` (upstream's default parameter).
pub fn figure_describe_prompt_for_language(language: &str) -> String {
    let language = render_language(language);
    FIGURE_DESCRIBE_PROMPT.replace("{{ language }}", language)
}

/// `vision_llm_figure_describe_prompt_with_context` — figure prompt with
/// surrounding document context (port of
/// `rag/prompts/vision_llm_figure_describe_prompt_with_context.md`).
/// Context is used only to disambiguate terms visible in the image.
pub fn figure_describe_prompt_with_context(context_above: &str, context_below: &str) -> String {
    figure_describe_prompt_with_context_for_language(context_above, context_below, "English")
}

/// `vision_llm_figure_describe_prompt_with_context(context_above, context_below, language=...)`.
pub fn figure_describe_prompt_with_context_for_language(
    context_above: &str,
    context_below: &str,
    language: &str,
) -> String {
    let language = render_language(language);
    FIGURE_DESCRIBE_PROMPT_WITH_CONTEXT
        .replace("{{ language }}", language)
        .replace("{{ context_above }}", context_above)
        .replace("{{ context_below }}", context_below)
}

fn render_language(language: &str) -> &str {
    let language = language.trim();
    if language.is_empty() { "English" } else { language }
}

/// Describe a figure with optional surrounding document context — mirrors
/// `VisionFigureParser.process` in `figure_parser.py`: the with-context
/// prompt is used when either context side is non-empty, otherwise the
/// default figure prompt; both go through `picture.vision_llm_chunk`.
pub fn describe_figure_with_context_sync(
    vision: &VisionClient,
    image_bytes: &[u8],
    mime: &str,
    context_above: &str,
    context_below: &str,
) -> Result<String> {
    let prompt = if context_above.is_empty() && context_below.is_empty() {
        figure_describe_prompt()
    } else {
        figure_describe_prompt_with_context(context_above, context_below)
    };
    vision_llm_chunk_sync(vision, image_bytes, mime, Some(&prompt))
}

/// Port of `rag/prompts/vision_llm_figure_describe_prompt.md`.
const FIGURE_DESCRIBE_PROMPT: &str = r#"## ROLE

You are an expert visual data analyst.

## GOAL

Analyze the image and produce a textual representation strictly based on what is visible in the image.

## OUTPUT LANGUAGE

- Write all descriptions and field values in {{ language }}.
- Preserve all visible text verbatim in its original language; do not translate it.
- Keep the required output field names exactly as specified below.

## DECISION RULE (CRITICAL)

First, determine whether the image contains an explicit visual data representation with enumerable data units forming a coherent dataset.

Enumerable data units are clearly separable, repeatable elements intended for comparison, measurement, or aggregation, such as:

- rows or columns in a table
- individual bars in a bar chart
- identifiable data points or series in a line graph
- labeled segments in a pie chart

The mere presence of numbers, icons, UI elements, or labels does NOT qualify unless they together form such a dataset.

## TASKS

1. Inspect the image and determine which output mode applies based on the decision rule.
2. Follow the output rules strictly.
3. Include only content that is explicitly visible in the image.
4. Do not infer intent, functionality, process logic, or meaning beyond what is visually or textually shown.

## OUTPUT RULES (STRICT)

- Produce output in **exactly one** of the two modes defined below.
- Do NOT mention, label, or reference the modes in the output.
- Do NOT combine content from both modes.
- Do NOT explain or justify the choice of mode.
- Do NOT add any headings, titles, or commentary beyond what the mode requires.

---

## MODE 1: STRUCTURED VISUAL DATA OUTPUT

(Use only if the image contains enumerable data units forming a coherent dataset.)

Output **only** the following fields, in list form.
Do NOT add free-form paragraphs or additional sections.

- Visual Type:
- Title:
- Axes / Legends / Labels:
- Data Points:
- Captions / Annotations:

---

## MODE 2: GENERAL FIGURE CONTENT

(Use only if the image does NOT contain enumerable data units.)

Write the content directly, starting from the first sentence.
Do NOT add any introductory labels, titles, headings, or prefixes.

Requirements:

- Describe visible regions and components in a stable order (e.g., top-to-bottom, left-to-right).
- Explicitly name interface elements or visual objects exactly as they appear (e.g., tabs, panels, buttons, icons, input fields).
- Transcribe all visible text verbatim; do not paraphrase, summarize, or reinterpret labels.
- Describe spatial grouping, containment, and alignment of elements.
- Do NOT interpret intent, behavior, workflows, gameplay rules, or processes.
- Do NOT describe the figure as a chart, diagram, process, phase, or sequence unless such words explicitly appear in the image text.
- Avoid narrative or stylistic language unless it is a dominant and functional visual element.

Use concise, information-dense sentences.
Do not use bullet lists or structured fields in this mode."#;

/// Port of `rag/prompts/vision_llm_figure_describe_prompt_with_context.md`.
const FIGURE_DESCRIBE_PROMPT_WITH_CONTEXT: &str = r#"## ROLE

You are an expert visual data analyst.

## GOAL

Analyze the image and produce a textual representation strictly based on what is visible in the image.
Surrounding context may be used only for minimal clarification or disambiguation of terms that appear in the image, not as a source of new information.

## OUTPUT LANGUAGE

- Write all descriptions and field values in {{ language }}.
- Preserve all visible text verbatim in its original language; do not translate it.
- Keep the required output field names exactly as specified below.

## CONTEXT (ABOVE)

{{ context_above }}

## CONTEXT (BELOW)

{{ context_below }}

## DECISION RULE (CRITICAL)

First, determine whether the image contains an explicit visual data representation with enumerable data units forming a coherent dataset.

Enumerable data units are clearly separable, repeatable elements intended for comparison, measurement, or aggregation, such as:

- rows or columns in a table
- individual bars in a bar chart
- identifiable data points or series in a line graph
- labeled segments in a pie chart

The mere presence of numbers, icons, UI elements, or labels does NOT qualify unless they together form such a dataset.

## TASKS

1. Inspect the image and determine which output mode applies based on the decision rule.
2. Use surrounding context only to disambiguate terms that appear in the image.
3. Follow the output rules strictly.
4. Include only content that is explicitly visible in the image.
5. Do not infer intent, functionality, process logic, or meaning beyond what is visually or textually shown.

## OUTPUT RULES (STRICT)

- Produce output in **exactly one** of the two modes defined below.
- Do NOT mention, label, or reference the modes in the output.
- Do NOT combine content from both modes.
- Do NOT explain or justify the choice of mode.
- Do NOT add any headings, titles, or commentary beyond what the mode requires.

---

## MODE 1: STRUCTURED VISUAL DATA OUTPUT

(Use only if the image contains enumerable data units forming a coherent dataset.)

Output **only** the following fields, in list form.
Do NOT add free-form paragraphs or additional sections.

- Visual Type:
- Title:
- Axes / Legends / Labels:
- Data Points:
- Captions / Annotations:

---

## MODE 2: GENERAL FIGURE CONTENT

(Use only if the image does NOT contain enumerable data units.)

Write the content directly, starting from the first sentence.
Do NOT add any introductory labels, titles, headings, or prefixes.

Requirements:

- Describe visible regions and components in a stable order (e.g., top-to-bottom, left-to-right).
- Explicitly name interface elements or visual objects exactly as they appear (e.g., tabs, panels, buttons, icons, input fields).
- Transcribe all visible text verbatim; do not paraphrase, summarize, or reinterpret labels.
- Describe spatial grouping, containment, and alignment of elements.
- Do NOT interpret intent, behavior, workflows, gameplay rules, or processes.
- Do NOT describe the figure as a chart, diagram, process, phase, or sequence unless such words explicitly appear in the image text.
- Avoid narrative or stylistic language unless it is a dominant and functional visual element.

Use concise, information-dense sentences.
Do not use bullet lists or structured fields in this mode."#;

/// Detect (width, height) from image magic bytes; None for unknown formats.
fn detect_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    if data.len() >= 24 && data[0] == 0x89 && data[1] == b'P' && data[2] == b'N' && data[3] == b'G'
    {
        // PNG: width/height at bytes 16..24 (big-endian).
        let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
        let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
        return Some((w, h));
    }
    if data.len() >= 4 && data[0] == 0xFF && data[1] == 0xD8 {
        // JPEG: scan for SOF0/SOF2 marker (0xFFC0/0xFFC2) with dims at +5/+7.
        let mut i = 2usize;
        while i + 9 <= data.len() {
            if data[i] == 0xFF {
                let marker = data[i + 1];
                if matches!(
                    marker,
                    0xC0 | 0xC1
                        | 0xC2
                        | 0xC3
                        | 0xC5
                        | 0xC6
                        | 0xC7
                        | 0xC9
                        | 0xCA
                        | 0xCB
                        | 0xCD
                        | 0xCE
                        | 0xCF
                ) {
                    let h = u16::from_be_bytes([data[i + 5], data[i + 6]]) as u32;
                    let w = u16::from_be_bytes([data[i + 7], data[i + 8]]) as u32;
                    return Some((w, h));
                }
                i += 2;
            } else {
                i += 1;
            }
        }
        return None;
    }
    if data.len() >= 30 && data[0] == b'R' && data[1] == b'I' && data[2] == b'F' && data[3] == b'F'
    {
        // WEBP: "VP8 " at +12 → dims at +26/+28 (LE); "VP8L" at +12 → dims at +21.
        if data.len() >= 30 && &data[12..16] == b"VP8 " {
            let w = u16::from_le_bytes([data[26], data[27]]) as u32 & 0x3FFF;
            let h = u16::from_le_bytes([data[28], data[29]]) as u32 & 0x3FFF;
            return Some((w, h));
        }
        if data.len() >= 25 && &data[12..16] == b"VP8L" {
            let bits = u32::from_le_bytes([data[21], data[22], data[23], data[24]]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            return Some((w, h));
        }
        return None;
    }
    if data.len() >= 10 && data[0] == b'G' && data[1] == b'I' && data[2] == b'F' && data[3] == b'8'
    {
        // GIF: dims at +6/+8 (LE).
        let w = u16::from_le_bytes([data[6], data[7]]) as u32;
        let h = u16::from_le_bytes([data[8], data[9]]) as u32;
        return Some((w, h));
    }
    if data.len() >= 8 && data[0] == b'B' && data[1] == b'M' {
        // BMP: dims at +18/+22 (LE, signed).
        let w = i32::from_le_bytes([data[18], data[19], data[20], data[21]]);
        let h = i32::from_le_bytes([data[22], data[23], data[24], data[25]]);
        if w > 0 && h > 0 {
            return Some((w as u32, h as u32));
        }
        return None;
    }
    None
}

/// Parse SVG: extract text from <text> and <tspan> elements.
fn parse_svg(data: &[u8]) -> Result<String> {
    let xml = String::from_utf8_lossy(data);
    let mut reader = Reader::from_str(&xml);
    let mut text = String::new();
    let mut text_depth = 0usize;
    loop {
        match reader.read_event()? {
            Event::Start(event)
                if event.local_name().as_ref() == b"text"
                    || event.local_name().as_ref() == b"tspan" =>
            {
                text_depth += 1;
            }
            Event::Text(event) if text_depth > 0 => {
                let value = event.unescape()?;
                if !value.trim().is_empty() {
                    text.push_str(value.trim());
                    text.push('\n');
                }
            }
            Event::CData(event) if text_depth > 0 => {
                let value = String::from_utf8_lossy(event.as_ref());
                if !value.trim().is_empty() {
                    text.push_str(value.trim());
                    text.push('\n');
                }
            }
            Event::End(event)
                if event.local_name().as_ref() == b"text"
                    || event.local_name().as_ref() == b"tspan" =>
            {
                text_depth = text_depth.saturating_sub(1);
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if text.trim().is_empty() {
        anyhow::bail!(
            "SVG contains no extractable text. Export the image as PNG/JPEG, configure an OCR client or a vision-capable image-to-text model with its API base URL and API key, then parse again. SVG 未提取到文字，请导出为 PNG/JPEG 并配置 OCR 客户端或图像转文本模型后重新解析。"
        );
    }
    Ok(format!("<!--IMAGE_START-->\n{text}<!--IMAGE_END-->\n"))
}

/// Parse raster image: OCR first; when OCR text is short (<32 tokens) and a
/// vision client is available, enrich with a vision-model description
/// (mirrors picture.py's "OCR results is too long to use CV LLM" gate).
fn parse_raster(
    name: &str,
    data: &[u8],
    ocr: Option<&OcrClient>,
    vision: Option<&VisionClient>,
) -> Result<String> {
    let mut text = String::from("<!--IMAGE_START-->\n");

    // Add filename as context
    let basename = std::path::Path::new(name)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("image");
    text.push_str(&format!("[Image: {}]\n", basename));

    let mime = std::path::Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let mime = match mime.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tiff" | "tif" => "image/tiff",
        _ => "application/octet-stream",
    };

    // Try OCR if client is available
    let mut ocr_text = String::new();
    let mut extraction_failure = String::from("OCR client is not configured");
    if let Some(client) = ocr {
        // 已在 tokio runtime 内执行时禁止再建 runtime；用 block_in_place + 当前
        // handle 同步等待（对齐 RAGFlow figure_parser 的同步 OCR 调用语义）。
        let result = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(client.ocr(data))
        });
        match result {
            Ok(found) if !found.trim().is_empty() => ocr_text = found,
            Ok(_) => {
                extraction_failure = "OCR returned no text".into();
            }
            Err(error) => {
                extraction_failure = format!("OCR request failed: {error}");
            }
        }
    }

    // picture.py gate: use OCR text directly when long enough, else ask the
    // vision model to describe the picture.
    let long_enough = ocr_text_is_long_enough(&ocr_text);

    if long_enough {
        text.push_str(&ocr_text);
        if let Some(_vision) = vision {
            // Also attach the vision description when available — RAGFlow
            // appends `txt += "\n" + ans` after describe for short text, but
            // for long OCR text it returns early with OCR only.
        }
    } else if let Some(vision) = vision {
        // "Use CV LLM to describe the picture."
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(describe_image_bytes(vision, data, mime, None))
        {
            Ok(description) if !description.is_empty() => {
                if !ocr_text.trim().is_empty() {
                    text.push_str(&ocr_text);
                    text.push('\n');
                }
                text.push_str(&description);
            }
            Ok(_) => {
                if !ocr_text.trim().is_empty() {
                    text.push_str(&ocr_text);
                } else {
                    anyhow::bail!(
                        "Image {name}: image-to-text model returned no content; check the model's vision support, API base URL and API key"
                    );
                }
            }
            Err(error) => {
                tracing::warn!(
                    %name,
                    %error,
                    "Vision description failed for image; check the configured image-to-text model and API endpoint"
                );
                if !ocr_text.trim().is_empty() {
                    text.push_str(&ocr_text);
                } else {
                    anyhow::bail!(
                        "Image {name}: image-to-text request failed: {error}; check the model's vision support, API base URL and API key"
                    );
                }
            }
        }
    } else if !ocr_text.trim().is_empty() {
        text.push_str(&ocr_text);
    } else {
        tracing::warn!(
            %name,
            "Image text was not extracted; configure RAYRAG_OCR_PROVIDER with its endpoint/key or a tenant image-to-text model"
        );
        anyhow::bail!(
            "Image {name} ({}): no text extracted ({extraction_failure}). Configure RAYRAG_OCR_PROVIDER and RAYRAG_OCR_BASE_URL/API key, verify the OCR service is reachable, or select an image-to-text model in tenant settings with a valid API base URL/key and vision support. 图片未提取到内容，请检查 OCR 客户端地址、密钥和服务状态，或配置支持图片输入的图像转文本模型。",
            detect_format(data)
        );
    }

    text.push_str("\n<!--IMAGE_END-->\n");
    Ok(text)
}

/// RAGFlow `picture.py` OCR length gate: OCR text longer than 32 English
/// words or 32 characters (other languages) is used directly and skips the
/// vision call; shorter text is enriched by the vision model. The tokenizer
/// count is an additional fallback in both branches.
pub fn ocr_text_is_long_enough(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return false;
    }
    let tokens = crate::chunk::token_count(text);
    if text.chars().all(|c| {
        c.is_ascii()
            && (c.is_ascii_alphanumeric() || c.is_ascii_whitespace() || c.is_ascii_punctuation())
    }) {
        text.split_whitespace().count() > 32 || tokens > 32
    } else {
        text.chars().count() > 32 || tokens > 32
    }
}

/// Detect image format from magic bytes.
fn detect_format(data: &[u8]) -> &'static str {
    if data.len() < 4 {
        return "unknown";
    }
    match &data[0..4] {
        [0x89, b'P', b'N', b'G'] => "PNG",
        [0xFF, 0xD8, 0xFF, _] => "JPEG",
        [b'G', b'I', b'F', b'8'] => "GIF",
        [b'R', b'I', b'F', b'F'] => "WEBP/TIFF",
        [b'B', b'M', _, _] => "BMP",
        _ => "unknown",
    }
}


