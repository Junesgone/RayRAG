//! Speech-to-text (ASR) and text-to-speech (TTS) clients — OpenAI-compatible.
//!
//! Mirrors RAGFlow's `rag/llm/sequence2txt_model.py` (GPTSeq2txt and its
//! subclasses: StepFun / FuturMix / DeepInfra / Gitee / CometAPI / DeerAPI /
//! GPUStack / Xinference — all OpenAI-compatible `/audio/transcriptions`
//! multipart endpoints) and `rag/llm/tts_model.py` (HTTPBasedTTS and its
//! subclasses: OpenAI / Xinference / Ollama / GPUStack / SILICONFLOW /
//! DeepInfra — all POST `{base_url}/audio/speech` with a JSON payload of
//! `{"model", "voice", "input"}` and a raw audio byte response).
//!
//! A single OpenAI-compatible surface therefore covers every provider that
//! exposes either endpoint, including domestic (China) deployments such as
//! StepFun, SiliconFlow, Xinference and Ollama.

use anyhow::{Context, Result, anyhow, bail};

/// Configuration shared by the ASR and TTS clients.
#[derive(Debug, Clone)]
pub struct AudioConfig {
    /// Base URL, e.g. `https://api.openai.com/v1` or `http://127.0.0.1:8088/v1`.
    pub api_base: String,
    /// API key; may be empty for local endpoints without auth.
    pub api_key: String,
    /// Model name, e.g. `whisper-1`, `step-asr`, `qwen-audio-asr`.
    pub model: String,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            api_base: "https://api.openai.com/v1".into(),
            api_key: String::new(),
            model: "whisper-1".into(),
        }
    }
}

/// Output of a transcription call.
#[derive(Debug, Clone, PartialEq)]
pub struct Transcription {
    /// The recognized text (stripped).
    pub text: String,
    /// Approximate token count of the text (mirrors RAGFlow's
    /// `num_tokens_from_string` return in `transcription()`).
    pub tokens: usize,
}

/// Resolve the TTS default voice: explicit `RAYRAG_TTS_VOICE` first, then
/// RAGFlow's provider defaults (`STEPFUN_TTS_VOICE` -> "cixingnansheng" for
/// StepFun hosts/models, `GPUSTACK_TTS_VOICE` -> "aiden" for GPUStack
/// hosts/models), otherwise OpenAI's "alloy".
fn default_tts_voice(
    api_base: &str,
    model: &str,
    explicit: Option<&str>,
    stepfun_voice: Option<&str>,
    gpustack_voice: Option<&str>,
) -> String {
    let pick = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_string)
    };
    if let Some(voice) = pick(explicit) {
        return voice;
    }
    let host = api_base.trim().to_ascii_lowercase();
    let model = model.trim().to_ascii_lowercase();
    if host.contains("stepfun") || model.starts_with("step-") || model.starts_with("stepfun") {
        return pick(stepfun_voice).unwrap_or_else(|| "cixingnansheng".to_string());
    }
    if host.contains("gpustack") || model.starts_with("gpustack") {
        return pick(gpustack_voice).unwrap_or_else(|| "aiden".to_string());
    }
    "alloy".to_string()
}

/// Build an optional TTS client from environment (`RAYRAG_TTS_API_BASE` +
/// `RAYRAG_TTS_API_KEY` + `RAYRAG_TTS_MODEL` + `RAYRAG_TTS_VOICE`). Returns `Ok(None)` when the base
/// URL is unset or blank, which is what makes `POST /api/v1/chat/audio/speech` answer
/// "No default TTS model is set" instead of guessing an endpoint.
/// Resolve the default TTS voice for a provider endpoint/model using the
/// explicit voice and provider-specific environment defaults.
pub fn tts_voice_for(api_base: &str, model: &str) -> String {
    let explicit_voice = std::env::var("RAYRAG_TTS_VOICE").ok();
    let stepfun_voice = std::env::var("STEPFUN_TTS_VOICE").ok();
    let gpustack_voice = std::env::var("GPUSTACK_TTS_VOICE").ok();
    default_tts_voice(
        api_base,
        model,
        explicit_voice.as_deref(),
        stepfun_voice.as_deref(),
        gpustack_voice.as_deref(),
    )
}

pub fn tts_from_env() -> Result<Option<TtsClient>> {
    let Some(api_base) = std::env::var("RAYRAG_TTS_API_BASE")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let api_key = std::env::var("RAYRAG_TTS_API_KEY").unwrap_or_default();
    let model = std::env::var("RAYRAG_TTS_MODEL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "tts-1".to_string());
    let explicit_voice = std::env::var("RAYRAG_TTS_VOICE").ok();
    let stepfun_voice = std::env::var("STEPFUN_TTS_VOICE").ok();
    let gpustack_voice = std::env::var("GPUSTACK_TTS_VOICE").ok();
    let voice = default_tts_voice(
        &api_base,
        &model,
        explicit_voice.as_deref(),
        stepfun_voice.as_deref(),
        gpustack_voice.as_deref(),
    );
    Ok(Some(TtsClient::with_voice(
        AudioConfig {
            api_base,
            api_key,
            model,
        },
        voice,
    )))
}

/// Speech-to-text client (OpenAI-compatible `/audio/transcriptions`).
#[derive(Debug, Clone)]
pub struct AsrClient {
    pub config: AudioConfig,
    client: reqwest::Client,
}

/// Build an optional ASR client from environment (`RAYRAG_ASR_API_BASE` +
/// `RAYRAG_ASR_API_KEY` + `RAYRAG_ASR_MODEL`). Returns `Ok(None)` when the
/// base URL is unset (audio ingestion then returns configuration guidance).
pub fn asr_from_env() -> Result<Option<AsrClient>> {
    let Some(api_base) = std::env::var("RAYRAG_ASR_API_BASE")
        .ok()
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(None);
    };
    let api_key = std::env::var("RAYRAG_ASR_API_KEY").unwrap_or_default();
    let model = std::env::var("RAYRAG_ASR_MODEL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| "whisper-1".to_string());
    Ok(Some(AsrClient::new(AudioConfig {
        api_base,
        api_key,
        model,
    })))
}

impl AsrClient {
    pub fn new(mut config: AudioConfig) -> Self {
        // Local/LAN speech servers can be slow; use the same timeout policy as
        // chat/embedding/rerank clients (no total timeout for local endpoints).
        let client = crate::common::cmd_timeout::model_client_for(&config.api_base);
        config.model = crate::model_meta::strip_model_instance_suffix(&config.model).to_string();
        Self { config, client }
    }

    /// Transcribe an in-memory audio file.
    ///
    /// `audio` is the raw audio bytes (wav/mp3/ogg/flac...), `filename` is
    /// passed through to the multipart `file` part (e.g. `audio.wav`) so
    /// servers can sniff the container format.
    pub async fn transcribe(&self, audio: &[u8], filename: &str) -> Result<Transcription> {
        if crate::deepseek::is_deepseek_base(&self.config.api_base) {
            let api_key = if self.config.api_key.trim().is_empty() {
                std::env::var("DEEPSEEK_API_KEY").unwrap_or_default()
            } else {
                self.config.api_key.clone()
            };
            let text = crate::deepseek::asr(&self.config.api_base, &api_key, filename, audio)
                .await?
                .trim()
                .to_string();
            return Ok(Transcription {
                tokens: crate::chunk::token_count(&text),
                text,
            });
        }
        let url = format!(
            "{}/audio/transcriptions",
            self.config.api_base.trim_end_matches('/')
        );
        let form = reqwest::multipart::Form::new()
            .part(
                "file",
                reqwest::multipart::Part::bytes(audio.to_vec()).file_name(filename.to_string()),
            )
            .text("model", self.config.model.clone());
        let mut request = self
            .client
            .post(&url)
            .multipart(form)
            .header(reqwest::header::ACCEPT, "application/json");
        if !self.config.api_key.is_empty() {
            request = request.bearer_auth(&self.config.api_key);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("ASR request failed: {url}"))?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .with_context(|| "ASR response body read failed")?;
        if !status.is_success() {
            bail!(
                "ASR API error ({status}): {}",
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(300)
                    .collect::<String>()
            );
        }
        let value: serde_json::Value =
            serde_json::from_slice(&body).with_context(|| "ASR response is not JSON")?;
        let text = value
            .get("text")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow!("ASR response missing `text` field: {value}"))?
            .trim()
            .to_string();
        let tokens = crate::chunk::token_count(&text);
        Ok(Transcription { text, tokens })
    }
}

/// Text-to-speech client (OpenAI-compatible `/audio/speech`).
#[derive(Debug, Clone)]
pub struct TtsClient {
    pub config: AudioConfig,
    /// Default voice name when none is supplied.
    pub default_voice: String,
    client: reqwest::Client,
}

impl TtsClient {
    pub fn new(config: AudioConfig) -> Self {
        Self::with_voice(config, "alloy")
    }

    pub fn with_voice(mut config: AudioConfig, default_voice: impl Into<String>) -> Self {
        // Local/LAN speech servers can be slow; use the same timeout policy as
        // chat/embedding/rerank clients (no total timeout for local endpoints).
        let client = crate::common::cmd_timeout::model_client_for(&config.api_base);
        config.model = crate::model_meta::strip_model_instance_suffix(&config.model).to_string();
        Self {
            config,
            default_voice: default_voice.into(),
            client,
        }
    }

    /// Response content type for the synthesized bytes. DeepSeek returns WAV;
    /// every OpenAI-compatible provider used by RayRAG returns MP3.
    pub fn content_type(&self) -> &'static str {
        if crate::deepseek::is_deepseek_base(&self.config.api_base) {
            "audio/wav"
        } else {
            "audio/mpeg"
        }
    }

    /// Synthesize speech; returns the raw audio bytes (typically MP3).
    pub async fn synthesize(&self, text: &str) -> Result<Vec<u8>> {
        self.synthesize_with_voice(text, &self.default_voice).await
    }

    /// Synthesize speech with an explicit voice (mirrors RAGFlow
    /// `HTTPBasedTTS.tts(text, voice="alloy")` with the same JSON payload
    /// shape `{"model", "voice", "input"}`).
    pub async fn synthesize_with_voice(&self, text: &str, voice: &str) -> Result<Vec<u8>> {
        if crate::deepseek::is_deepseek_base(&self.config.api_base) {
            let api_key = if self.config.api_key.trim().is_empty() {
                std::env::var("DEEPSEEK_API_KEY").unwrap_or_default()
            } else {
                self.config.api_key.clone()
            };
            return crate::deepseek::tts(&self.config.api_base, &api_key, text, voice).await;
        }
        let url = format!(
            "{}/audio/speech",
            self.config.api_base.trim_end_matches('/')
        );
        let payload = serde_json::json!({
            "model": self.config.model,
            "voice": voice,
            "input": text,
        });
        let mut request = self.client.post(&url).json(&payload);
        if !self.config.api_key.is_empty() {
            request = request.bearer_auth(&self.config.api_key);
        }
        let response = request
            .send()
            .await
            .with_context(|| format!("TTS request failed: {url}"))?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .with_context(|| "TTS response body read failed")?;
        if !status.is_success() {
            bail!(
                "TTS API error ({status}): {}",
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(300)
                    .collect::<String>()
            );
        }
        if body.is_empty() {
            bail!("TTS API returned an empty audio body");
        }
        Ok(body.to_vec())
    }
}


