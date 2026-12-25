//! Native speech models ported from RAGFlow `tts_model.py` and
//! `sequence2txt_model.py` — plus the HTTP wire contracts used by the
//! v0.27.2 Go drivers (`internal/entity/models/{aliyun,fishaudio,greenpt,
//! zhipu-ai}.go`).  Everything is plain HTTP + JSON/multipart so the
//! protocols stay testable without vendor SDKs.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use super::{Seq2txtModel, TtsModel, base64_encode};

const TEXT_LIMIT: usize = 300;
const TTS_NORMALIZE_RE: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"(\*\*|##\d+\$\$|#)").expect("valid TTS normalize regex"));
const TENCENT_TIMESTAMP_RE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\[\d+:\d+\.\d+,\d+:\d+\.\d+\]\s*").expect("valid timestamp regex")
});

fn snippet(text: &str) -> String {
    text.chars().take(TEXT_LIMIT).collect()
}

/// `Base.normalize_text`: strip Markdown emphasis/hash noise before TTS.
pub fn normalize_tts_text(text: &str) -> String {
    TTS_NORMALIZE_RE.replace_all(text, "").to_string()
}

/// RAGFlow `ensure_v1`: leave an explicit versioned path alone, otherwise
/// append `/v1` to an origin/base.
pub fn ensure_v1(base: &str) -> String {
    let trimmed = base.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.ends_with("/v1") || lower.contains("/v1/") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1")
    }
}

fn parse_key_object(key: &str) -> Option<serde_json::Map<String, Value>> {
    let trimmed = key.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(object)) => {
            // UI keys are often nested as {"api_key": {...}}; accept both.
            match object.get("api_key") {
                Some(Value::Object(inner)) => Some(inner.clone()),
                _ => Some(object),
            }
        }
        _ => None,
    }
}

fn key_field(key: &str, names: &[&str]) -> Option<String> {
    let object = parse_key_object(key)?;
    for name in names {
        if let Some(value) = object.get(*name) {
            let text = match value {
                Value::String(text) => text.clone(),
                Value::Number(number) => number.to_string(),
                Value::Bool(boolean) => boolean.to_string(),
                _ => continue,
            };
            if !text.trim().is_empty() {
                return Some(text.trim().to_string());
            }
        }
    }
    None
}

fn plain_secret(key: &str) -> Option<String> {
    let trimmed = key.trim();
    if trimmed.is_empty() || trimmed.starts_with('{') {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn read_audio_path(audio_path: &str) -> Result<(String, Vec<u8>)> {
    let data = std::fs::read(audio_path)
        .with_context(|| format!("Audio file cannot be read: {audio_path}"))?;
    if data.is_empty() {
        bail!("Audio file is empty: {audio_path}");
    }
    let filename = Path::new(audio_path)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("audio.wav")
        .to_string();
    Ok((filename, data))
}

async fn response_bytes(response: reqwest::Response, provider: &str) -> Result<Vec<u8>> {
    let status = response.status();
    let bytes = crate::common::cmd_timeout::read_body_limited(
        response,
        crate::common::cmd_timeout::body_limit_bytes(),
        provider,
    )
    .await?;
    if !status.is_success() {
        bail!(
            "{provider} API error ({status}): {}",
            snippet(&String::from_utf8_lossy(&bytes))
        );
    }
    Ok(bytes)
}

async fn response_json(response: reqwest::Response, provider: &str) -> Result<Value> {
    let status = response.status();
    let text = response
        .text()
        .await
        .with_context(|| format!("{provider} response body read failed"))?;
    if !status.is_success() {
        bail!("{provider} API error ({status}): {}", snippet(&text));
    }
    serde_json::from_str(&text)
        .with_context(|| format!("{provider} response is not JSON: {}", snippet(&text)))
}

// ── DashScope / Qwen base helpers ───────────────────────────────────────

fn dashscope_root(api_base: Option<&str>, default_root: &str) -> String {
    let Some(base) = api_base.map(str::trim).filter(|base| !base.is_empty()) else {
        return default_root.trim_end_matches('/').to_string();
    };
    let mut base = base.trim_end_matches('/').to_string();
    for suffix in ["/compatible-mode/v1", "/api/v1", "/v1"] {
        if let Some(stripped) = base.strip_suffix(suffix) {
            base = stripped.trim_end_matches('/').to_string();
            break;
        }
    }
    if base.is_empty() {
        default_root.trim_end_matches('/').to_string()
    } else {
        base
    }
}

/// DashScope native `api/v1` root for Fun-ASR-Flash / qwen-audio-asr.
fn dashscope_api_v1(api_base: Option<&str>) -> String {
    let base = api_base.map(str::trim).filter(|base| !base.is_empty());
    let Some(base) = base else {
        return "https://dashscope.aliyuncs.com/api/v1".to_string();
    };
    let base = base.trim_end_matches('/');
    if let Some(root) = base.strip_suffix("/compatible-mode/v1") {
        return format!("{}/api/v1", root.trim_end_matches('/'));
    }
    if base.ends_with("/api/v1") {
        return base.to_string();
    }
    format!("{}/api/v1", dashscope_root(Some(base), "https://dashscope.aliyuncs.com"))
}

// ── OpenAI-compatible HTTP TTS family ───────────────────────────────────

/// Per-provider TTS payload quirks from `tts_model.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtsProtocol {
    /// `HTTPBasedTTS`: `POST {base}/audio/speech` with model/voice/input.
    OpenAi,
    /// `StepFunTTS`: adds `response_format`. 
    StepFun,
    /// `SILICONFLOWTTS`: nested voice/response_format/sample_rate/stream/...
    SiliconFlow,
    /// `GPUStackTTS`: voice aliases resolve to the provider default.
    GpuStack,
    /// `XinferenceTTS`: `/audio/speech` (base is normalized to `/v1`).
    Xinference,
    /// `OllamaTTS`: `POST {base}/audio/tts`.
    Ollama,
}

/// `HTTPBasedTTS` + provider subclasses other than Fish Audio / Qwen / Zhipu.
pub struct HttpTtsModel {
    base_url: String,
    api_key: String,
    model: String,
    voice: String,
    protocol: TtsProtocol,
    response_format: String,
    client: reqwest::Client,
}

impl HttpTtsModel {
    pub fn new(
        base_url: &str,
        api_key: &str,
        model: &str,
        voice: &str,
        protocol: TtsProtocol,
    ) -> Self {
        let client = crate::common::cmd_timeout::model_client_for(base_url);
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            model: crate::model_meta::strip_model_instance_suffix(model).to_string(),
            voice: voice.to_string(),
            protocol,
            response_format: "mp3".to_string(),
            client,
        }
    }

    pub fn with_response_format(mut self, format: &str) -> Self {
        self.response_format = format.to_string();
        self
    }

    fn effective_voice(&self) -> String {
        match self.protocol {
            TtsProtocol::GpuStack => {
                let lower = self.voice.trim().to_ascii_lowercase();
                if matches!(lower.as_str(), "chinese female" | "chinese_female" | "alloy") {
                    return "aiden".to_string();
                }
                self.voice.trim().to_string()
            }
            TtsProtocol::SiliconFlow => {
                let voice = if self.voice.trim().is_empty() {
                    "anna"
                } else {
                    self.voice.trim()
                };
                if voice.starts_with(&format!("{}:", self.model)) {
                    voice.to_string()
                } else {
                    format!("{}:{voice}", self.model)
                }
            }
            TtsProtocol::Ollama => {
                if self.voice.trim().is_empty() {
                    "standard-voice".to_string()
                } else {
                    self.voice.trim().to_string()
                }
            }
            _ => self.voice.trim().to_string(),
        }
    }

    fn payload(&self, text: &str) -> Value {
        let voice = self.effective_voice();
        match self.protocol {
            TtsProtocol::OpenAi | TtsProtocol::Xinference => json!({
                "model": self.model,
                "voice": voice,
                "input": text,
            }),
            TtsProtocol::StepFun => json!({
                "model": self.model,
                "voice": voice,
                "input": text,
                "response_format": self.response_format,
            }),
            TtsProtocol::SiliconFlow => json!({
                "model": self.model,
                "input": text,
                "voice": voice,
                "response_format": self.response_format,
                "sample_rate": 32000,
                "stream": true,
                "speed": 1,
                "gain": 0,
            }),
            TtsProtocol::GpuStack => json!({
                "model": self.model,
                "voice": voice,
                "input": text,
            }),
            TtsProtocol::Ollama => json!({
                "model": self.model,
                "voice": voice,
                "input": text,
            }),
        }
    }

    fn endpoint(&self) -> String {
        match self.protocol {
            TtsProtocol::Ollama => format!("{}/audio/tts", ensure_v1(&self.base_url)),
            _ => format!("{}/audio/speech", ensure_v1(&self.base_url)),
        }
    }
}

#[async_trait::async_trait]
impl TtsModel for HttpTtsModel {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn tts(&self, text: &str) -> Result<Vec<u8>> {
        if self.protocol == TtsProtocol::StepFun
            && !matches!(
                self.response_format.as_str(),
                "wav" | "mp3" | "flac" | "opus" | "pcm"
            )
        {
            bail!(
                "Unsupported response_format={:?}. Supported: [\"flac\", \"mp3\", \"opus\", \"pcm\", \"wav\"]",
                self.response_format
            );
        }
        let text = normalize_tts_text(text);
        let payload = self.payload(&text);
        let url = self.endpoint();
        let mut request = self.client.post(&url).json(&payload);
        if !self.api_key.is_empty() {
            request = request.bearer_auth(&self.api_key);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("TTS request failed: {url}"))?;
        let bytes = response_bytes(response, "TTS").await?;
        if bytes.is_empty() {
            bail!("TTS API returned an empty audio body");
        }
        Ok(bytes)
    }
}

// ── Fish Audio TTS ──────────────────────────────────────────────────────

pub struct FishAudioTtsModel {
    endpoint: String,
    api_key: String,
    reference_id: Option<String>,
    model: String,
    client: reqwest::Client,
}

impl FishAudioTtsModel {
    pub fn from_key(key: &str, model: &str, api_base: Option<&str>) -> Result<Self> {
        let api_key = key_field(key, &["fish_audio_ak"])
            .or_else(|| plain_secret(key))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "[Fish Audio] fish_audio_ak is not configured in the provider key"
                )
            })?;
        let reference_id = key_field(key, &["fish_audio_refid"]);
        let endpoint = match api_base.map(str::trim).filter(|base| !base.is_empty()) {
            Some(base) if base.ends_with("/tts") => base.to_string(),
            Some(base) if base.ends_with("/v1") => format!("{}/tts", base.trim_end_matches('/')),
            Some(base) => format!("{}/v1/tts", base.trim_end_matches('/')),
            None => "https://api.fish.audio/v1/tts".to_string(),
        };
        let client = crate::common::cmd_timeout::model_client_for(&endpoint);
        Ok(Self {
            endpoint,
            api_key,
            reference_id,
            model: model.to_string(),
            client,
        })
    }
}

#[async_trait::async_trait]
impl TtsModel for FishAudioTtsModel {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn tts(&self, text: &str) -> Result<Vec<u8>> {
        let mut payload = json!({
            "text": normalize_tts_text(text),
            "format": "mp3",
            "chunk_length": 200,
            "mp3_bitrate": 128,
            "normalize": true,
            "latency": "normal",
        });
        if let Some(reference_id) = &self.reference_id {
            payload["reference_id"] = Value::String(reference_id.clone());
        }
        let response = self
            .client
            .post(&self.endpoint)
            .header("api-key", &self.api_key)
            .header("model", &self.model)
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("Fish Audio TTS request failed: {}", self.endpoint))?;
        let bytes = response_bytes(response, "Fish Audio TTS").await?;
        if bytes.is_empty() {
            bail!("Fish Audio TTS returned an empty audio body");
        }
        Ok(bytes)
    }
}

// ── DashScope / Qwen TTS ────────────────────────────────────────────────

/// Qwen TTS via DashScope's native HTTP multimodal-generation endpoint (the
/// v0.27.2 Go driver contract; the Python SDK uses the same service over a
/// WebSocket).  The response carries `output.audio.url`, which is downloaded
/// separately (WAV).
pub struct QwenTtsModel {
    endpoint: String,
    api_key: String,
    model: String,
    voice: String,
    client: reqwest::Client,
}

impl QwenTtsModel {
    pub fn new(api_base: Option<&str>, api_key: &str, model: &str, voice: &str) -> Self {
        let root = dashscope_root(api_base, "https://dashscope.aliyuncs.com");
        let endpoint = format!(
            "{root}/api/v1/services/aigc/multimodal-generation/generation"
        );
        let client = crate::common::cmd_timeout::model_client_for(&endpoint);
        Self {
            endpoint,
            api_key: api_key.to_string(),
            model: model.to_string(),
            voice: if voice.trim().is_empty() {
                "Cherry".to_string()
            } else {
                voice.trim().to_string()
            },
            client,
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
}

#[async_trait::async_trait]
impl TtsModel for QwenTtsModel {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn tts(&self, text: &str) -> Result<Vec<u8>> {
        if self.model.trim().is_empty() {
            bail!("Qwen TTS requires a model name");
        }
        let payload = json!({
            "model": self.model,
            "input": {
                "text": normalize_tts_text(text),
                "voice": self.voice,
            }
        });
        let mut request = self.client.post(&self.endpoint).json(&payload);
        if !self.api_key.is_empty() {
            request = request.bearer_auth(&self.api_key);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("Qwen TTS request failed: {}", self.endpoint))?;
        let json = response_json(response, "Qwen TTS").await?;
        if let Some(code) = json.get("code").and_then(Value::as_str).filter(|code| !code.is_empty()) {
            let message = json
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default();
            bail!("Qwen TTS API error: {code}: {message}");
        }
        let audio_url = json
            .pointer("/output/audio/url")
            .and_then(Value::as_str)
            .filter(|url| !url.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("Qwen TTS response has no audio url: {json}"))?;
        let response = self
            .client
            .get(audio_url)
            .send()
            .await
            .with_context(|| format!("Qwen TTS audio download failed: {audio_url}"))?;
        let bytes = response_bytes(response, "Qwen TTS audio").await?;
        if bytes.is_empty() {
            bail!("Qwen TTS audio download is empty");
        }
        Ok(bytes)
    }
}

// ── Zhipu TTS ───────────────────────────────────────────────────────────

/// Zhipu `glm-tts` via `POST {base}/audio/speech` (v0.27.2 Go driver).
pub struct ZhipuTtsModel {
    endpoint: String,
    api_key: String,
    model: String,
    voice: Option<String>,
    client: reqwest::Client,
}

impl ZhipuTtsModel {
    pub fn new(api_base: Option<&str>, api_key: &str, model: &str, voice: Option<&str>) -> Self {
        let base = api_base
            .map(str::trim)
            .filter(|base| !base.is_empty())
            .unwrap_or("https://open.bigmodel.cn/api/paas/v4")
            .trim_end_matches('/');
        let endpoint = format!("{base}/audio/speech");
        let client = crate::common::cmd_timeout::model_client_for(&endpoint);
        Self {
            endpoint,
            api_key: api_key.to_string(),
            model: if model.trim().is_empty() {
                "glm-tts".to_string()
            } else {
                model.to_string()
            },
            voice: voice.map(str::to_string),
            client,
        }
    }
}

#[async_trait::async_trait]
impl TtsModel for ZhipuTtsModel {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn tts(&self, text: &str) -> Result<Vec<u8>> {
        let mut payload = json!({
            "model": self.model,
            "input": normalize_tts_text(text),
            "stream": false,
        });
        if let Some(voice) = &self.voice {
            payload["voice"] = Value::String(voice.clone());
        }
        let mut request = self.client.post(&self.endpoint).json(&payload);
        if !self.api_key.is_empty() {
            request = request.bearer_auth(&self.api_key);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("Zhipu TTS request failed: {}", self.endpoint))?;
        let bytes = response_bytes(response, "Zhipu TTS").await?;
        if bytes.is_empty() {
            bail!("Zhipu TTS returned an empty audio body");
        }
        Ok(bytes)
    }
}

// ── OpenAI-compatible ASR family ────────────────────────────────────────

/// Per-provider multipart quirks from `sequence2txt_model.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsrProtocol {
    /// `GPTSeq2txt`: model + file.
    OpenAi,
    /// `GPUStackSeq2txt`: language aliases + prompt/response_format.
    GpuStack,
    /// `XinferenceSeq2txt`: language/prompt/response_format.
    Xinference,
    /// `FunASRSeq2txt`: OpenAI-compatible local server.
    FunAsr,
    /// `NewAPISeq2txt`: strips the `___` instance suffix.
    NewApi,
}

pub struct CompatAsrModel {
    base_url: String,
    api_key: String,
    model: String,
    language: Option<String>,
    protocol: AsrProtocol,
    client: reqwest::Client,
}

impl CompatAsrModel {
    pub fn new(
        base_url: &str,
        api_key: &str,
        model: &str,
        language: Option<&str>,
        protocol: AsrProtocol,
    ) -> Self {
        let base_url = ensure_v1(base_url);
        let client = crate::common::cmd_timeout::model_client_for(&base_url);
        let model = match protocol {
            AsrProtocol::NewApi => model.split("___").next().unwrap_or(model),
            _ => model,
        };
        Self {
            base_url,
            api_key: api_key.to_string(),
            model: model.to_string(),
            language: language.map(str::to_string),
            protocol,
            client,
        }
    }

    fn normalized_language(&self) -> Option<String> {
        let language = self.language.as_deref()?.trim();
        if language.is_empty() {
            return None;
        }
        match self.protocol {
            AsrProtocol::GpuStack => {
                let mapped = match language.to_ascii_lowercase().as_str() {
                    "chinese" | "中文" | "zh_cn" | "zh-cn" => "zh",
                    "english" | "英语" | "en-us" | "en_us" => "en",
                    _ => language,
                };
                Some(mapped.to_string())
            }
            _ => Some(language.to_string()),
        }
    }
}

#[async_trait::async_trait]
impl Seq2txtModel for CompatAsrModel {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn transcription(&self, audio_path: &str) -> Result<String> {
        let (filename, data) = read_audio_path(audio_path)?;
        let mime = match Path::new(&filename)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("mp3") => "audio/mpeg",
            Some("wav") => "audio/wav",
            Some("ogg") => "audio/ogg",
            Some("flac") => "audio/flac",
            _ => "application/octet-stream",
        };
        let part = reqwest::multipart::Part::bytes(data)
            .file_name(filename.clone())
            .mime_str(mime)?;
        let mut form = reqwest::multipart::Form::new()
            .text("model", self.model.clone())
            .part("file", part);
        match self.protocol {
            AsrProtocol::GpuStack => {
                form = form.text("response_format", "json");
                if let Some(language) = self.normalized_language() {
                    form = form.text("language", language);
                }
            }
            AsrProtocol::Xinference => {
                form = form
                    .text("response_format", "json")
                    .text(
                        "language",
                        self.normalized_language().unwrap_or_else(|| "Chinese".to_string()),
                    );
            }
            AsrProtocol::OpenAi | AsrProtocol::FunAsr | AsrProtocol::NewApi => {}
        }
        let url = format!("{}/audio/transcriptions", self.base_url);
        let mut request = self.client.post(&url).multipart(form);
        if !self.api_key.is_empty() {
            request = request.bearer_auth(&self.api_key);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("ASR request failed: {url}"))?;
        let json = response_json(response, "ASR").await?;
        if !json.is_object() {
            bail!("Invalid transcription response: expected an object");
        }
        let text = json
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| anyhow::anyhow!("ASR response missing `text` field: {json}"))?;
        Ok(text.to_string())
    }
}

// ── GreenPT ASR ─────────────────────────────────────────────────────────

/// `GreenPTSeq2txt`: Deepgram-compatible `POST {base}/listen` with `Token`
/// auth and `results.channels[0].alternatives[0].transcript`.
pub struct GreenPtAsrModel {
    base_url: String,
    api_key: String,
    model: String,
    language: Option<String>,
    client: reqwest::Client,
}

impl GreenPtAsrModel {
    pub fn new(api_base: Option<&str>, api_key: &str, model: &str) -> Result<Self> {
        if api_key.trim().is_empty() {
            bail!("[GreenPT] API key is not configured");
        }
        let base = api_base
            .map(str::trim)
            .filter(|base| !base.is_empty())
            .unwrap_or("https://api.greenpt.ai/v1");
        let base = base.trim_end_matches('/');
        let base_url = if base.ends_with("/listen") {
            base.to_string()
        } else {
            format!("{base}/listen")
        };
        let client = crate::common::cmd_timeout::model_client_for(&base_url);
        Ok(Self {
            base_url,
            api_key: api_key.to_string(),
            model: if model.trim().is_empty() {
                "green-s".to_string()
            } else {
                model.to_string()
            },
            language: None,
            client,
        })
    }
}

#[async_trait::async_trait]
impl Seq2txtModel for GreenPtAsrModel {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn transcription(&self, audio_path: &str) -> Result<String> {
        let (filename, data) = read_audio_path(audio_path)?;
        let content_type = match Path::new(&filename)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("wav") => "audio/wav",
            Some("mp3") => "audio/mpeg",
            Some("ogg") => "audio/ogg",
            Some("flac") => "audio/flac",
            Some("m4a") => "audio/mp4",
            _ => "application/octet-stream",
        };
        let mut query: Vec<(&str, String)> = vec![("model", self.model.clone())];
        if let Some(language) = &self.language {
            query.push(("language", language.clone()));
        }
        let response = self
            .client
            .post(&self.base_url)
            .header("Authorization", format!("Token {}", self.api_key))
            .header("Content-Type", content_type)
            .query(&query)
            .body(data)
            .send()
            .await
            .with_context(|| format!("GreenPT ASR request failed: {}", self.base_url))?;
        let json = response_json(response, "GreenPT ASR").await?;
        let transcript = json
            .pointer("/results/channels/0/alternatives/0/transcript")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|transcript| !transcript.is_empty())
            .ok_or_else(|| anyhow::anyhow!("GreenPT speech response contains no valid transcript"))?;
        Ok(transcript.to_string())
    }
}

// ── Zhipu ASR ───────────────────────────────────────────────────────────

/// `ZhipuSeq2txt`: multipart `/audio/transcriptions` with `model`,
/// `temperature` and `stream=false`; upstream converts non-wav/mp3 audio
/// with ffmpeg first, which this port reports explicitly instead.
pub struct ZhipuAsrModel {
    endpoint: String,
    api_key: String,
    model: String,
    temperature: f32,
    client: reqwest::Client,
}

impl ZhipuAsrModel {
    pub fn new(api_base: Option<&str>, api_key: &str, model: &str) -> Self {
        let base = api_base
            .map(str::trim)
            .filter(|base| !base.is_empty())
            .unwrap_or("https://open.bigmodel.cn/api/paas/v4")
            .trim_end_matches('/');
        let endpoint = format!("{base}/audio/transcriptions");
        let client = crate::common::cmd_timeout::model_client_for(&endpoint);
        Self {
            endpoint,
            api_key: api_key.to_string(),
            model: if model.trim().is_empty() {
                "glm-asr".to_string()
            } else {
                model.to_string()
            },
            temperature: 0.75,
            client,
        }
    }
}

#[async_trait::async_trait]
impl Seq2txtModel for ZhipuAsrModel {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn transcription(&self, audio_path: &str) -> Result<String> {
        let extension = Path::new(audio_path)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if !matches!(extension.as_str(), "wav" | "mp3") {
            bail!(
                "Zhipu ASR requires WAV or MP3 audio; automatic ffmpeg conversion is not available in RayRAG (got .{extension})"
            );
        }
        let (filename, data) = read_audio_path(audio_path)?;
        let part = reqwest::multipart::Part::bytes(data).file_name(filename);
        let form = reqwest::multipart::Form::new()
            .text("model", self.model.clone())
            .text("temperature", self.temperature.to_string())
            .text("stream", "false")
            .part("file", part);
        let mut request = self.client.post(&self.endpoint).multipart(form);
        if !self.api_key.is_empty() {
            request = request.bearer_auth(&self.api_key);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("Zhipu ASR request failed: {}", self.endpoint))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        let json: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !status.is_success() {
            if let Some(error) = json.get("error") {
                let code = error.get("code").and_then(Value::as_str).unwrap_or_default();
                let message = error.get("message").and_then(Value::as_str).unwrap_or_default();
                bail!("Zhipu ASR API error: code: {code}, message: {message}");
            }
            bail!("Zhipu ASR API error ({status}): {}", snippet(&text));
        }
        let content = json
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| anyhow::anyhow!("Zhipu ASR response missing `text` field: {}", snippet(&text)))?;
        Ok(content.to_string())
    }
}

// ── Qwen / DashScope ASR ────────────────────────────────────────────────

const FUN_ASR_FLASH_PREFIX: &str = "fun-asr-flash";
const FUN_ASR_BASE64_MAX_SIZE: usize = 10 * 1024 * 1024;

fn fun_asr_audio_format(audio_path: &str) -> Result<String> {
    let mut format = if let Some(rest) = audio_path.strip_prefix("data:") {
        let mime = rest
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if !mime.starts_with("audio/") {
            bail!(
                "Unsupported audio data URI MIME type: {}",
                if mime.is_empty() { "missing" } else { &mime }
            );
        }
        match mime.as_str() {
            "audio/mpeg" | "audio/mp3" => "mp3".to_string(),
            "audio/wav" | "audio/wave" | "audio/x-wav" => "wav".to_string(),
            other => other
                .split_once('/')
                .map(|(_, subtype)| subtype.trim_start_matches("x-").to_string())
                .unwrap_or_default(),
        }
    } else {
        let path = if audio_path.starts_with("http://") || audio_path.starts_with("https://") {
            reqwest::Url::parse(audio_path)
                .map(|url| url.path().to_string())
                .unwrap_or_else(|_| audio_path.to_string())
        } else {
            audio_path.to_string()
        };
        Path::new(&path)
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .unwrap_or_default()
    };
    if format == "wave" {
        format = "wav".to_string();
    }
    if format.is_empty() {
        bail!(
            "Cannot determine audio format; use a URL/path extension or an audio data URI MIME type"
        );
    }
    Ok(format)
}

fn validate_fun_asr_base64_size(encoded_size: usize) -> Result<()> {
    if encoded_size > FUN_ASR_BASE64_MAX_SIZE {
        bail!(
            "Fun-ASR-Flash Base64 audio exceeds the 10 MB encoded-input limit; provide a publicly accessible URL (for example, OSS) instead"
        );
    }
    Ok(())
}

fn fun_asr_request(
    audio_path: &str,
) -> Result<(String, Value)> {
    let audio_format = fun_asr_audio_format(audio_path)?;
    let audio_input = if audio_path.starts_with("http://") || audio_path.starts_with("https://") {
        audio_path.to_string()
    } else if audio_path.starts_with("data:") {
        let (_, encoded) = audio_path
            .split_once(',')
            .ok_or_else(|| anyhow::anyhow!("Invalid audio data URI: missing Base64 payload"))?;
        validate_fun_asr_base64_size(encoded.len())?;
        audio_path.to_string()
    } else {
        let file_size = std::fs::metadata(audio_path)
            .with_context(|| format!("Audio file cannot be read: {audio_path}"))?
            .len() as usize;
        let encoded_size = 4 * file_size.div_ceil(3);
        validate_fun_asr_base64_size(encoded_size)?;
        let data = std::fs::read(audio_path)
            .with_context(|| format!("Audio file cannot be read: {audio_path}"))?;
        let mime_type = if audio_format == "mp3" {
            "audio/mpeg".to_string()
        } else {
            format!("audio/{audio_format}")
        };
        format!("data:{mime_type};base64,{}", BASE64.encode(data))
    };
    let payload = json!({
        "model": Value::Null,
        "input": {
            "messages": [{
                "role": "user",
                "content": [{"type": "input_audio", "input_audio": {"data": audio_input}}],
            }]
        },
        "parameters": {"format": audio_format},
    });
    Ok((audio_format, payload))
}

pub struct QwenAsrModel {
    endpoint: String,
    api_key: String,
    model: String,
    client: reqwest::Client,
}

impl QwenAsrModel {
    pub fn new(api_base: Option<&str>, api_key: &str, model: &str) -> Self {
        let root = dashscope_api_v1(api_base);
        let endpoint = format!(
            "{root}/services/aigc/multimodal-generation/generation"
        );
        let client = crate::common::cmd_timeout::model_client_for(&endpoint);
        let model = if model.trim().is_empty() {
            "qwen-audio-asr".to_string()
        } else {
            model.to_string()
        };
        Self {
            endpoint,
            api_key: api_key.to_string(),
            model,
            client,
        }
    }

    fn is_fun_asr_flash(&self) -> bool {
        self.model.starts_with(FUN_ASR_FLASH_PREFIX)
    }

    fn headers(&self, stream: bool) -> reqwest::header::HeaderMap {
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );
        if let Ok(value) = reqwest::header::HeaderValue::from_str(&format!("Bearer {}", self.api_key)) {
            headers.insert(reqwest::header::AUTHORIZATION, value);
        }
        headers.insert(
            "X-DashScope-SSE",
            reqwest::header::HeaderValue::from_static(if stream { "enable" } else { "disable" }),
        );
        headers
    }

    async fn transcribe_fun_asr_flash(&self, audio_path: &str) -> Result<String> {
        let (_, mut payload) = fun_asr_request(audio_path)?;
        payload["model"] = Value::String(self.model.clone());
        let response = self
            .client
            .post(&self.endpoint)
            .headers(self.headers(false))
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("Fun-ASR-Flash request failed: {}", self.endpoint))?;
        let json = response_json(response, "Fun-ASR-Flash").await?;
        let text = json
            .get("text")
            .and_then(Value::as_str)
            .or_else(|| json.pointer("/output/text").and_then(Value::as_str))
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| anyhow::anyhow!("Missing transcription text in Fun-ASR-Flash response"))?;
        Ok(text.to_string())
    }

    async fn transcribe_qwen_audio(&self, audio_path: &str) -> Result<String> {
        let audio_input = if audio_path.starts_with("http://") || audio_path.starts_with("https://") {
            audio_path.to_string()
        } else {
            format!("file://{audio_path}")
        };
        let payload = json!({
            "model": self.model,
            "input": {
                "messages": [
                    {"role": "system", "content": [{"text": ""}]},
                    {"role": "user", "content": [{"audio": audio_input}]},
                ]
            },
            "parameters": {
                "result_format": "message",
                "asr_options": {"enable_lid": true, "enable_itn": false},
            },
        });
        let response = self
            .client
            .post(&self.endpoint)
            .headers(self.headers(false))
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("Qwen ASR request failed: {}", self.endpoint))?;
        let json = response_json(response, "Qwen ASR").await?;
        let text = json
            .pointer("/output/choices/0/message/content/0/text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| anyhow::anyhow!("no speech text in response: {json}"))?;
        Ok(text.to_string())
    }
}

#[async_trait::async_trait]
impl Seq2txtModel for QwenAsrModel {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn transcription(&self, audio_path: &str) -> Result<String> {
        if self.is_fun_asr_flash() {
            self.transcribe_fun_asr_flash(audio_path).await
        } else {
            self.transcribe_qwen_audio(audio_path).await
        }
    }
}

// ── Tencent Cloud ASR (TC3-HMAC-SHA256) ─────────────────────────────────

fn hmac_sha256(key: &[u8], message: &[u8]) -> Vec<u8> {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(message);
    mac.finalize().into_bytes().to_vec()
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

pub struct TencentCloudAsrModel {
    endpoint: String,
    host: String,
    secret_id: String,
    secret_key: String,
    region: String,
    model: String,
    max_retries: usize,
    retry_interval: Duration,
    client: reqwest::Client,
}

impl TencentCloudAsrModel {
    pub fn from_key(key: &str, model: &str, api_base: Option<&str>) -> Result<Self> {
        let secret_id = key_field(key, &["tencent_cloud_sid"])
            .or_else(|| plain_secret(key))
            .ok_or_else(|| {
                anyhow::anyhow!("[Tencent Cloud] tencent_cloud_sid is not configured in the provider key")
            })?;
        let secret_key = key_field(key, &["tencent_cloud_sk"])
            .ok_or_else(|| {
                anyhow::anyhow!("[Tencent Cloud] tencent_cloud_sk is not configured in the provider key")
            })?;
        let base = api_base
            .map(str::trim)
            .filter(|base| !base.is_empty())
            .unwrap_or("https://asr.tencentcloudapi.com")
            .trim_end_matches('/');
        let url = reqwest::Url::parse(base)
            .map_err(|error| anyhow::anyhow!("[Tencent Cloud] invalid base URL: {error}"))?;
        let host = url
            .host_str()
            .ok_or_else(|| anyhow::anyhow!("[Tencent Cloud] base URL has no host"))?
            .to_string();
        let authority = match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host,
        };
        let endpoint = if url.path().is_empty() || url.path() == "/" {
            format!("{}://{authority}/", url.scheme())
        } else {
            format!("{}://{authority}{}", url.scheme(), url.path())
        };
        let client = crate::common::cmd_timeout::model_client_for(&endpoint);
        Ok(Self {
            endpoint,
            host: authority,
            secret_id,
            secret_key,
            region: String::new(),
            model: if model.trim().is_empty() {
                "16k_zh".to_string()
            } else {
                model.to_string()
            },
            max_retries: 60,
            retry_interval: Duration::from_secs(5),
            client,
        })
    }

    /// Test hook: shorten the polling cadence for mocked tasks.
    pub fn with_poll_settings(mut self, max_retries: usize, retry_interval: Duration) -> Self {
        self.max_retries = max_retries;
        self.retry_interval = retry_interval;
        self
    }

    async fn call_action(&self, action: &str, payload: &Value) -> Result<Value> {
        let body = serde_json::to_string(payload)?;
        let timestamp = chrono::Utc::now().timestamp();
        let date = chrono::DateTime::<chrono::Utc>::from_timestamp(timestamp, 0)
            .map(|datetime| datetime.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| "1970-01-01".to_string());
        let content_type = "application/json; charset=utf-8";
        let canonical_headers = format!(
            "content-type:{content_type}\nhost:{}\n",
            self.host
        );
        let signed_headers = "content-type;host";
        let canonical_request = format!(
            "POST\n/\n\n{canonical_headers}\n{signed_headers}\n{}",
            sha256_hex(body.as_bytes())
        );
        let credential_scope = format!("{date}/asr/tc3_request");
        let string_to_sign = format!(
            "TC3-HMAC-SHA256\n{timestamp}\n{credential_scope}\n{}",
            sha256_hex(canonical_request.as_bytes())
        );
        let secret_date = hmac_sha256(format!("TC3{}", self.secret_key).as_bytes(), date.as_bytes());
        let secret_service = hmac_sha256(&secret_date, b"asr");
        let secret_signing = hmac_sha256(&secret_service, b"tc3_request");
        let signature = hex::encode(hmac_sha256(&secret_signing, string_to_sign.as_bytes()));
        let authorization = format!(
            "TC3-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
            self.secret_id
        );
        let mut request = self
            .client
            .post(&self.endpoint)
            .header(reqwest::header::AUTHORIZATION, authorization)
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .header("X-TC-Action", action)
            .header("X-TC-Version", "2019-06-14")
            .header("X-TC-Timestamp", timestamp.to_string())
            .header("Host", &self.host);
        if !self.region.is_empty() {
            request = request.header("X-TC-Region", &self.region);
        }
        let response = request
            .body(body)
            .send()
            .await
            .with_context(|| format!("Tencent Cloud ASR {action} request failed"))?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        let json: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !status.is_success() {
            bail!("Tencent Cloud ASR {action} error ({status}): {}", snippet(&text));
        }
        if let Some(error) = json.pointer("/Response/Error") {
            let code = error.get("Code").and_then(Value::as_str).unwrap_or_default();
            let message = error.get("Message").and_then(Value::as_str).unwrap_or_default();
            bail!("Tencent Cloud ASR {action} error: {code}: {message}");
        }
        Ok(json)
    }
}

#[async_trait::async_trait]
impl Seq2txtModel for TencentCloudAsrModel {
    fn model_name(&self) -> &str {
        &self.model
    }

    async fn transcription(&self, audio_path: &str) -> Result<String> {
        let (_, data) = read_audio_path(audio_path)?;
        let b64 = BASE64.encode(&data);
        let create = self
            .call_action(
                "CreateRecTask",
                &json!({
                    "EngineModelType": self.model,
                    "ChannelNum": 1,
                    "ResTextFormat": 0,
                    "SourceType": 1,
                    "Data": b64,
                }),
            )
            .await?;
        let task_id = create
            .pointer("/Response/Data/TaskId")
            .and_then(Value::as_i64)
            .or_else(|| create.pointer("/Response/Data/TaskId").and_then(Value::as_u64).map(|v| v as i64))
            .ok_or_else(|| anyhow::anyhow!("Tencent Cloud ASR CreateRecTask response has no TaskId"))?;
        for attempt in 0..self.max_retries {
            let status = self
                .call_action("DescribeTaskStatus", &json!({"TaskId": task_id}))
                .await?;
            let status_str = status
                .pointer("/Response/Data/StatusStr")
                .and_then(Value::as_str)
                .unwrap_or_default();
            match status_str {
                "success" => {
                    let result = status
                        .pointer("/Response/Data/Result")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let text = TENCENT_TIMESTAMP_RE.replace_all(result, "").trim().to_string();
                    return Ok(text);
                }
                "failed" => {
                    return Err(anyhow::anyhow!(
                        "Tencent Cloud ASR task failed: {}",
                        status
                            .pointer("/Response/Data/ErrorMsg")
                            .and_then(Value::as_str)
                            .unwrap_or("Failed to retrieve speech recognition results.")
                    ));
                }
                _ => {
                    if attempt + 1 >= self.max_retries {
                        break;
                    }
                    tokio::time::sleep(self.retry_interval).await;
                }
            }
        }
        Err(anyhow::anyhow!(
            "Tencent Cloud ASR task {task_id} did not finish within {} polls",
            self.max_retries
        ))
    }
}

// ── tests ───────────────────────────────────────────────────────────────


