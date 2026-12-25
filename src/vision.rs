//! Vision (image-to-text) model client — OpenAI-compatible VLM endpoints plus
//! native Anthropic Messages, OpenAI Responses and AWS Bedrock Converse shapes.
//!
//! Mirrors RAGFlow's `rag/llm/cv_model.py` (GptV4 and its subclasses):
//! every vision provider is an OpenAI-compatible chat completion with an
//! `image_url` content part, so a single client covers OpenAI GPT-4o,
//! xAI grok-vision, Qwen-VL, Hunyuan-Vision, Zhipu 4V, StepFun, VolcEngine,
//! LM Studio, Together AI, Yi-VL, SiliconFlow and local llama.cpp servers
//! (e.g. a Qwen3-VL GGUF with `--mmproj`).
//!
//! The default `describe()` prompt is RAGFlow's
//! `vision_llm_describe_prompt.md` (PDF page image -> clean Markdown).

use crate::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use reqwest::Client;
use serde_json::{Value, json};

/// Default transcription prompt, ported from
/// `rag/prompts/vision_llm_describe_prompt.md`.
pub const VISION_LLM_DESCRIBE_PROMPT: &str = r#"## INSTRUCTION
Transcribe the content from the provided PDF page image into clean Markdown format.

- Only output the content transcribed from the image.
- Do NOT output this instruction or any other explanation.
- If the content is missing or you do not understand the input, return an empty string.

## RULES
1. Do NOT generate examples, demonstrations, or templates.
2. Do NOT output any extra text such as 'Example', 'Example Output', or similar.
3. Do NOT generate any tables, headings, or content that is not explicitly present in the image.
4. Transcribe content word-for-word. Do NOT modify, translate, or omit any content.
5. Do NOT explain Markdown or mention that you are using Markdown.
6. Do NOT wrap the output in ```markdown or ``` blocks.
7. Only apply Markdown structure to headings, paragraphs, lists, and tables, strictly based on the layout of the image. Do NOT create tables unless an actual table exists in the image.
8. Preserve the original language, information, and order exactly as shown in the image.

> If you do not detect valid content in the image, return an empty string.
"#;

/// Frames preamble added by upstream CV `_describe_video_frame`.
pub const VIDEO_FRAMES_PREFIX: &str = "The attached images are representative frames sampled from a video in chronological order. Summarize the visible video content based on these frames.";

/// Upstream `_resolve_video_prompt` fallback when no video prompt is configured.
pub const DEFAULT_VIDEO_PROMPT: &str = "Please summarize this video in proper sentences.";

fn video_frame_prompt(prompt: &str) -> String {
    let prompt = prompt.trim();
    let prompt = if prompt.is_empty() { DEFAULT_VIDEO_PROMPT } else { prompt };
    format!("{VIDEO_FRAMES_PREFIX}\n\n{prompt}")
}

/// Vision model client configuration.
#[derive(Debug, Clone)]
pub struct VisionConfig {
    /// API base URL (OpenAI-compatible, e.g. http://127.0.0.1:8088/v1).
    pub api_base: String,
    /// API key (may be empty for local servers).
    pub api_key: String,
    /// Model name (e.g. "Qwen3.5-9B-Q4_K_M.gguf" or "gpt-4o").
    pub model: String,
    /// Response language hint used by some providers (default "Chinese").
    pub lang: String,
}

impl Default for VisionConfig {
    fn default() -> Self {
        Self {
            api_base: "https://api.openai.com/v1".into(),
            api_key: String::new(),
            model: "gpt-4o".into(),
            lang: "Chinese".into(),
        }
    }
}

/// OpenAI-compatible vision (image-to-text) client.
pub struct VisionClient {
    config: VisionConfig,
    client: Client,
}

/// Result of a vision describe call: the model's text plus token usage.
#[derive(Debug, Clone, PartialEq)]
pub struct VisionDescription {
    pub content: String,
    pub total_tokens: u64,
}

impl VisionClient {
    /// Create a new vision client.
    pub fn new(config: VisionConfig) -> Self {
        let client = crate::common::cmd_timeout::model_client_for(&config.api_base);
        Self { config, client }
    }

    /// Normalize an image input into a base64 data URL.
    ///
    /// Accepts (mirroring RAGFlow `Base._normalize_image` / `image2base64`):
    /// - a local file path
    /// - raw bytes
    /// - an already-encoded `data:image/...;base64,...` URL (passed through)
    /// - a plain base64 string (wrapped as image/png data URL)
    pub fn normalize_image(image: &[u8], mime: &str) -> String {
        format!("data:{};base64,{}", mime, BASE64.encode(image))
    }

    /// Build the messages payload for an image with an optional custom prompt.
    ///
    /// Mirrors RAGFlow `Base._image_prompt` + `GptV4.describe_with_prompt`:
    /// content is an array of `{type:"text"}` and `{type:"image_url"}` parts.
    fn vision_messages(&self, image: &str, prompt: Option<&str>) -> Value {
        Self::vision_messages_for(&[image.to_string()], prompt)
    }

    fn vision_messages_for(images: &[String], prompt: Option<&str>) -> Value {
        let mut content = vec![json!({
            "type": "text",
            "text": prompt.unwrap_or(VISION_LLM_DESCRIBE_PROMPT)
        })];
        content.extend(
            images
                .iter()
                .map(|image| json!({"type": "image_url", "image_url": {"url": image}})),
        );
        json!([{"role": "user", "content": content}])
    }

    async fn describe_inner(&self, image: &str, prompt: Option<&str>) -> Result<VisionDescription> {
        let system_prompt = prompt.unwrap_or(VISION_LLM_DESCRIBE_PROMPT);
        if crate::llm::is_bedrock_chat_endpoint(&self.config.api_base, &self.config.api_key) {
            return self.post_bedrock(&[image.to_string()], system_prompt).await;
        }
        if crate::llm::is_responses_endpoint(&self.config.api_base) {
            let content = Self::responses_content(&[image.to_string()], system_prompt);
            return self.post_responses(content).await;
        }
        if crate::llm::is_anthropic_endpoint(&self.config.api_base) {
            let content = Self::anthropic_content(&[image.to_string()], system_prompt);
            return self.post_anthropic(content).await;
        }
        let messages = self.vision_messages(image, prompt);
        self.post_openai(messages).await
    }

    /// Describe several images in one request (representative video frames).
    ///
    /// Mirrors upstream CV `_describe_video_frame`: one message carrying the
    /// frames in chronological order plus the summarization prompt.
    pub async fn describe_images(
        &self,
        images: &[String],
        prompt: &str,
    ) -> Result<VisionDescription> {
        if images.is_empty() {
            anyhow::bail!("Vision request needs at least one image");
        }
        let prompt = video_frame_prompt(prompt);
        let prompt = prompt.as_str();
        if crate::llm::is_bedrock_chat_endpoint(&self.config.api_base, &self.config.api_key) {
            return self.post_bedrock(images, prompt).await;
        }
        if crate::llm::is_responses_endpoint(&self.config.api_base) {
            let content = Self::responses_content(images, prompt);
            return self.post_responses(content).await;
        }
        if crate::llm::is_anthropic_endpoint(&self.config.api_base) {
            let content = Self::anthropic_content(images, prompt);
            return self.post_anthropic(content).await;
        }
        let messages = Self::vision_messages_for(images, Some(prompt));
        self.post_openai(messages).await
    }

    async fn post_openai(&self, messages: Value) -> Result<VisionDescription> {
        if crate::mws::mws_endpoint_if_project(&self.config.api_base, "openai/v1").is_some() {
            crate::mws::require_mws_token(Some(&self.config.api_key))?;
        }
        let (url, azure_auth) = crate::llm::chat_endpoint_for(
            &self.config.api_base,
            &self.config.model,
            &self.config.api_key,
        );
        let body = json!({
            "model": self.config.model,
            "messages": messages,
            "max_tokens": 2048,
        });

        let mut req = self.client.post(&url).json(&body);
        if let Some((header, value)) = azure_auth {
            if !value.is_empty() {
                req = req.header(header, value);
            }
        } else if !self.config.api_key.is_empty() {
            req = req.bearer_auth(&self.config.api_key);
        }

        let resp = req.send().await.map_err(|error| {
            anyhow::anyhow!(
                "Vision request failed: {}. Check the image-to-text model's API base URL, connectivity and API key", error.without_url()
            )
        })?;
        let status = resp.status();
        let json: Value = crate::common::cmd_timeout::read_json_limited(
            resp,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Vision API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "{error}. Check the image-to-text model's API base URL and OpenAI-compatible response format"
            )
        })?;

        if !status.is_success() {
            let err_msg = json
                .pointer("/error/message")
                .and_then(Value::as_str)
                .or_else(|| json["error"].as_str())
                .or_else(|| json["message"].as_str())
                .unwrap_or("Unknown error");
            anyhow::bail!(
                "Vision API error ({}): {}. Check the image-to-text model's API base URL, API key and vision support",
                status,
                err_msg
            );
        }

        if json["choices"].as_array().is_none_or(Vec::is_empty) {
            anyhow::bail!(
                "Vision API returned HTTP {status} with an empty response (no choices). Check the image-to-text model's API base URL and OpenAI-compatible response format"
            );
        }
        if !json["choices"][0]["message"]["content"].is_string() {
            anyhow::bail!(
                "Vision API returned HTTP {status} without text content. Check the image-to-text model's API base URL, vision support and OpenAI-compatible response format"
            );
        }
        let content = json["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or_default()
            .trim()
            .to_string();
        let total_tokens = json["usage"]["total_tokens"].as_u64().unwrap_or(0);

        Ok(VisionDescription {
            content,
            total_tokens,
        })
    }

    /// Anthropic Messages image content block: a base64 source for `data:` URLs,
    /// otherwise a URL source.
    fn anthropic_image_block(image: &str) -> Value {
        if let Some(rest) = image.strip_prefix("data:")
            && let Some((meta, data)) = rest.split_once(',')
            && let Some(media_type) = meta.strip_suffix(";base64")
        {
            return json!({
                "type": "image",
                "source": {"type": "base64", "media_type": media_type, "data": data}
            });
        }
        json!({"type": "image", "source": {"type": "url", "url": image}})
    }

    fn anthropic_content(images: &[String], prompt: &str) -> Vec<Value> {
        let mut content: Vec<Value> = images
            .iter()
            .map(|image| Self::anthropic_image_block(image))
            .collect();
        content.push(json!({"type": "text", "text": prompt}));
        content
    }

    fn responses_content(images: &[String], prompt: &str) -> Vec<Value> {
        let mut content = vec![json!({"type": "input_text", "text": prompt})];
        content.extend(
            images
                .iter()
                .map(|image| json!({"type": "input_image", "image_url": image})),
        );
        content
    }

    /// Anthropic Messages vision call (`/v1/messages`, `x-api-key`,
    /// `anthropic-version`, base64 image source blocks).
    async fn post_anthropic(&self, content: Vec<Value>) -> Result<VisionDescription> {
        let url = crate::llm::anthropic_endpoint(&self.config.api_base);
        let body = json!({
            "model": self.config.model,
            "max_tokens": 2048,
            "messages": [{
                "role": "user",
                "content": content,
            }]
        });
        let mut request = self
            .client
            .post(&url)
            .header("anthropic-version", "2023-06-01")
            .json(&body);
        if !self.config.api_key.is_empty() {
            request = request.header("x-api-key", &self.config.api_key);
        }
        let resp = request.send().await.map_err(|error| {
            anyhow::anyhow!(
                "Vision request failed: {}. Check the image-to-text model's API base URL, connectivity and API key",
                error.without_url()
            )
        })?;
        let status = resp.status();
        let json: Value = crate::common::cmd_timeout::read_json_limited(
            resp,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Vision API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "{error}. Check the image-to-text model's API base URL and Anthropic Messages response format"
            )
        })?;
        if !status.is_success() {
            let err_msg = json
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("Unknown error");
            anyhow::bail!(
                "Vision API error ({status}): {err_msg}. Check the image-to-text model's API base URL, API key and vision support"
            );
        }
        Self::vision_description_from_completion(
            status,
            crate::llm::parse_anthropic_chat_completion(&json)?,
        )
    }

    /// OpenAI Responses vision call (`/responses`, `input_image` with a data URL).
    async fn post_responses(&self, content: Vec<Value>) -> Result<VisionDescription> {
        let url = crate::llm::responses_endpoint(&self.config.api_base);
        let body = json!({
            "model": self.config.model,
            "max_output_tokens": 2048,
            "input": [{
                "role": "user",
                "content": content,
            }]
        });
        let mut request = self.client.post(&url).json(&body);
        if !self.config.api_key.is_empty() {
            request = request.bearer_auth(&self.config.api_key);
        }
        let resp = request.send().await.map_err(|error| {
            anyhow::anyhow!(
                "Vision request failed: {}. Check the image-to-text model's API base URL, connectivity and API key",
                error.without_url()
            )
        })?;
        let status = resp.status();
        let json: Value = crate::common::cmd_timeout::read_json_limited(
            resp,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Vision API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "{error}. Check the image-to-text model's API base URL and Responses API response format"
            )
        })?;
        if !status.is_success() {
            let err_msg = json
                .pointer("/error/message")
                .and_then(Value::as_str)
                .or_else(|| json.get("message").and_then(Value::as_str))
                .unwrap_or("Unknown error");
            anyhow::bail!(
                "Vision API error ({status}): {err_msg}. Check the image-to-text model's API base URL, API key and vision support"
            );
        }
        Self::vision_description_from_completion(
            status,
            crate::llm::parse_responses_chat_completion(&json)?,
        )
    }

    /// Convert one image input into a Bedrock Converse image content block.
    /// Data URLs keep their MIME type; a bare base64 string is treated as PNG.
    fn bedrock_image_block(image: &str) -> Result<Value> {
        let trimmed = image.trim();
        if trimmed.is_empty() {
            anyhow::bail!("Bedrock vision image is empty");
        }
        if let Some(rest) = trimmed.strip_prefix("data:") {
            let Some((meta, data)) = rest.split_once(',') else {
                anyhow::bail!("Bedrock vision image data URL is missing its comma separator");
            };
            let mime = meta
                .split(';')
                .next()
                .unwrap_or("image/png")
                .trim()
                .to_ascii_lowercase();
            let format = match mime.as_str() {
                "image/jpeg" | "image/jpg" => "jpeg",
                "image/png" => "png",
                "image/gif" => "gif",
                "image/webp" => "webp",
                other => anyhow::bail!(
                    "Bedrock vision does not support image type '{other}' (use PNG, JPEG, GIF or WebP)"
                ),
            };
            let data = data.trim();
            if data.is_empty() {
                anyhow::bail!("Bedrock vision image data URL has no base64 payload");
            }
            return Ok(json!({
                "image": {"format": format, "source": {"bytes": data}}
            }));
        }
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            anyhow::bail!(
                "Bedrock vision requires an inline base64/data-URL image; remote image URLs are not supported. Fetch the image first or use an OpenAI-compatible vision endpoint."
            );
        }
        Ok(json!({
            "image": {"format": "png", "source": {"bytes": trimmed}}
        }))
    }

    fn bedrock_vision_body(images: &[String], prompt: &str) -> Result<Value> {
        let mut content = vec![json!({"text": prompt})];
        for image in images {
            content.push(Self::bedrock_image_block(image)?);
        }
        Ok(json!({
            "messages": [{"role": "user", "content": content}],
            "inferenceConfig": {"maxTokens": 2048},
        }))
    }

    /// Bedrock Converse vision call: inline base64 image blocks, signed with
    /// SigV4 (or a Bedrock API key) exactly like the text client.
    async fn post_bedrock(&self, images: &[String], prompt: &str) -> Result<VisionDescription> {
        let (region, auth) = crate::llm::resolve_bedrock_chat_auth(&self.config.api_key).await?;
        let base = self.config.api_base.trim();
        let lower = base.to_ascii_lowercase();
        // A configured custom gateway is honored; the provider preset
        // (bedrock-runtime.*.amazonaws.com) is rebuilt from the key region.
        let custom_base = if base.is_empty()
            || lower.contains("bedrock-runtime")
            || lower.contains("amazonaws.com")
        {
            None
        } else {
            Some(base)
        };
        let url =
            crate::llm::bedrock_converse_url_for(&self.config.model, custom_base, &region, false);
        let body = Self::bedrock_vision_body(images, prompt)?;
        let payload = serde_json::to_vec(&body)?;
        let response =
            crate::llm::send_bedrock_request(&self.client, &url, &region, &auth, &payload).await?;
        let status = response.status();
        if !status.is_success() {
            // Read the error body through the shared bounded reader: a misbehaving
            // endpoint (or proxy) must not be able to buffer an unbounded body just
            // because the request failed.
            let text = crate::common::cmd_timeout::read_text_limited(
                response,
                crate::common::cmd_timeout::body_limit_bytes(),
                "Bedrock vision API error",
            )
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(
                    "Bedrock vision API error body could not be read within the response limit: {error}"
                );
                String::new()
            });
            return Err(crate::llm::bedrock_http_error(status, &text));
        }
        let json: Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Bedrock vision API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Bedrock vision response could not be read as JSON: {error}. Check the image-to-text model's API base URL and Bedrock Converse response format"
            )
        })?;
        Self::vision_description_from_completion(status, crate::llm::parse_bedrock_converse(&json)?)
    }

    fn vision_description_from_completion(
        status: reqwest::StatusCode,
        completion: crate::llm::ChatCompletion,
    ) -> Result<VisionDescription> {
        let content = completion.content.trim().to_string();
        if content.is_empty() || content == "(empty response)" {
            anyhow::bail!(
                "Vision API returned HTTP {status} without text content. Check the image-to-text model's API base URL, vision support and response format"
            );
        }
        Ok(VisionDescription {
            content,
            total_tokens: completion
                .usage
                .map(|usage| usage.total_tokens)
                .unwrap_or(0),
        })
    }

    /// Describe an image with the default PDF-transcription prompt.
    ///
    /// Mirrors RAGFlow `GptV4.describe(image)`.
    pub async fn describe(&self, image: &str) -> Result<VisionDescription> {
        self.describe_inner(image, None).await
    }

    /// Describe an image with a custom prompt.
    ///
    /// Mirrors RAGFlow `GptV4.describe_with_prompt(image, prompt)`.
    pub async fn describe_with_prompt(
        &self,
        image: &str,
        prompt: &str,
    ) -> Result<VisionDescription> {
        self.describe_inner(image, Some(prompt)).await
    }
}

/// Whether a provider/base should be constructed through [`VisionClient`]
/// instead of the generic OpenAI-compatible `OpenAiCvModel`.  These protocols
/// need provider-specific endpoints and auth (Anthropic Messages, OpenAI
/// Responses, Bedrock Converse, Azure deployment routing).
pub fn vision_client_supports(api_base: &str, api_key: &str, provider: &str) -> bool {
    let provider = provider.trim().to_ascii_lowercase();
    provider == "anthropic"
        || provider == "bedrock"
        || provider == "azure-openai"
        || crate::llm::is_anthropic_endpoint(api_base)
        || crate::llm::is_responses_endpoint(api_base)
        || crate::llm::is_bedrock_chat_endpoint(api_base, api_key)
}

#[async_trait::async_trait]
impl crate::llm::CvModel for VisionClient {
    fn model_name(&self) -> &str {
        &self.config.model
    }

    async fn describe(&self, image: &[u8]) -> Result<String> {
        let data = Self::normalize_image(image, "image/png");
        Ok(VisionClient::describe(self, &data).await?.content)
    }

    async fn describe_with_prompt(&self, image: &[u8], prompt: &str) -> Result<String> {
        let data = Self::normalize_image(image, "image/png");
        Ok(VisionClient::describe_with_prompt(self, &data, prompt).await?.content)
    }

    async fn describe_images(&self, images: &[Vec<u8>], prompt: &str) -> Result<String> {
        let images: Vec<String> = images
            .iter()
            .map(|image| Self::normalize_image(image, "image/png"))
            .collect();
        Ok(VisionClient::describe_images(self, &images, prompt).await?.content)
    }

    async fn describe_video_frames(&self, frames: &[Vec<u8>], prompt: &str) -> Result<String> {
        // The inherent `describe_images` applies the video-frame preamble once;
        // avoid the trait default prefixing it a second time.
        let images: Vec<String> = frames
            .iter()
            .map(|frame| Self::normalize_image(frame, "image/png"))
            .collect();
        if images.is_empty() {
            anyhow::bail!("video frame description requires at least one frame");
        }
        Ok(VisionClient::describe_images(self, &images, prompt).await?.content)
    }
}


