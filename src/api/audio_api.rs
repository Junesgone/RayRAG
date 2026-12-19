//! The two audio endpoints of the chat surface, `POST /api/v1/chat/audio/speech` (text to speech) and
//! `POST /api/v1/chat/audio/transcription` (speech to text).
//!
//! Both are thin over the OpenAI-compatible clients in [`crate::audio`], which is exactly what
//! upstream does through `LLMBundle`: the endpoint only decides *which* model to use, so a deployment
//! that has configured no speech model must say so rather than silently return nothing.
//!
//! The failure wording is upstream's, because clients match on it:
//!
//! | situation | answer |
//! |---|---|
//! | no TTS endpoint configured | `102 No default TTS model is set` |
//! | no ASR endpoint configured | `102 No default ASR model is set` |
//! | no `file` part | `102 Missing 'file' in multipart form-data` |
//! | a suffix outside the allowlist | `102 Unsupported audio format: .mp4. Allowed: .aac, .flac, .m4a, .mp3, .ogg, .opus, .wav, .webm, .wma` |
//!
//! Two deliberate differences from upstream, both in the direction of not hiding failures:
//!
//! * speech synthesizes before answering, so a provider error becomes an explicit `105` with the
//!   provider's message instead of a truncated audio stream whose headers already said `200 OK`;
//! * transcription's `stream=true` emits one `partial` event carrying the whole transcript and then
//!   `[DONE]`, because the transcription call underneath is not itself streaming. A client that reads
//!   partial events still gets the text, and the deviation is documented rather than faked with
//!   invented partials.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{FromRequest, Multipart, Request, State};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;

use crate::server::{AppState, AuthContext, api_error_code, code};

/// The suffixes upstream accepts for transcription, sorted the way upstream sorts them in the message.
pub(crate) const ALLOWED_AUDIO_EXTENSIONS: [&str; 9] = [
    ".aac", ".flac", ".m4a", ".mp3", ".ogg", ".opus", ".wav", ".webm", ".wma",
];

/// The suffix of `filename`, lowercased, or an empty string when it has none.
pub(crate) fn audio_extension(filename: &str) -> String {
    match filename.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => format!(".{}", extension.to_lowercase()),
        _ => String::new(),
    }
}

/// The documented refusal for a suffix outside the allowlist.
pub(crate) fn unsupported_format_message(suffix: &str) -> String {
    format!(
        "Unsupported audio format: {suffix}. Allowed: {}",
        ALLOWED_AUDIO_EXTENSIONS.join(", ")
    )
}

/// Upstream answers these through `get_data_error_result`, i.e. HTTP 200 carrying the business code.
fn data_error(message: &str) -> Response {
    Json(serde_json::json!({ "code": code::INVALID_OR_MISSING_DATA, "data": null, "message": message }))
        .into_response()
}

/// Upstream `RAGFLOW_TTS_CACHE_TTL_SECONDS` default (7 days).
const DEFAULT_TTS_CACHE_TTL_SECONDS: i64 = 7 * 24 * 60 * 60;

/// Parse `RAGFLOW_TTS_CACHE_TTL_SECONDS` like upstream `_ttl_seconds`:
/// unset/blank → default; `<= 0` disables caching; invalid text logs a warning
/// and falls back to the default.
fn parse_tts_cache_ttl(value: Option<&str>) -> Option<i64> {
    let raw = value.map(str::trim).filter(|text| !text.is_empty())?;
    match raw.parse::<i64>() {
        Ok(seconds) if seconds > 0 => Some(seconds),
        Ok(_) => Some(0),
        Err(error) => {
            tracing::warn!(
                "Invalid RAGFLOW_TTS_CACHE_TTL_SECONDS={raw:?}: {error}; using default {DEFAULT_TTS_CACHE_TTL_SECONDS}"
            );
            Some(DEFAULT_TTS_CACHE_TTL_SECONDS)
        }
    }
}

fn tts_cache_ttl() -> i64 {
    let raw = std::env::var("RAGFLOW_TTS_CACHE_TTL_SECONDS").ok();
    parse_tts_cache_ttl(raw.as_deref()).unwrap_or(DEFAULT_TTS_CACHE_TTL_SECONDS)
}

/// Upstream key shape: `tts:cache:<model_id>:<sha256(text)>`; RayRAG also
/// separates by API base and voice so different providers/voices never collide.
fn tts_cache_key(api_base: &str, model: &str, voice: &str, text: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(text.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    format!(
        "tts:cache:{}:{}:{}:{hex}",
        api_base.trim_end_matches('/'),
        model,
        voice
    )
}

struct TtsCacheEntry {
    bytes: Vec<u8>,
    content_type: String,
    expires_at: Instant,
}

static TTS_CACHE: LazyLock<Mutex<HashMap<String, TtsCacheEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn tts_cache_get(key: &str) -> Option<(Vec<u8>, String)> {
    let now = Instant::now();
    let mut cache = TTS_CACHE.lock().unwrap();
    cache.retain(|_, entry| entry.expires_at > now);
    cache
        .get(key)
        .map(|entry| (entry.bytes.clone(), entry.content_type.clone()))
}

/// Hard limits for the in-process TTS cache so long-running deployments never
/// grow without bound (upstream stores this in Redis instead of process memory).
const MAX_TTS_CACHE_ENTRIES: usize = 256;
const MAX_TTS_CACHE_BYTES: usize = 64 * 1024 * 1024;

fn tts_cache_put(key: &str, bytes: &[u8], content_type: &str, ttl_seconds: i64) {
    if ttl_seconds <= 0 || bytes.is_empty() || bytes.len() > MAX_TTS_CACHE_BYTES {
        return;
    }
    let mut cache = TTS_CACHE.lock().unwrap();
    let now = Instant::now();
    cache.retain(|_, entry| entry.expires_at > now);
    cache.remove(key);
    let mut total_bytes: usize = cache.values().map(|entry| entry.bytes.len()).sum();
    while cache.len() >= MAX_TTS_CACHE_ENTRIES
        || total_bytes.saturating_add(bytes.len()) > MAX_TTS_CACHE_BYTES
    {
        let Some((oldest_key, oldest_bytes)) = cache
            .iter()
            .min_by_key(|(_, entry)| entry.expires_at)
            .map(|(key, entry)| (key.clone(), entry.bytes.len()))
        else {
            break;
        };
        cache.remove(&oldest_key);
        total_bytes = total_bytes.saturating_sub(oldest_bytes);
    }
    total_bytes = total_bytes.saturating_add(bytes.len());
    if total_bytes > MAX_TTS_CACHE_BYTES {
        return;
    }
    cache.insert(
        key.to_string(),
        TtsCacheEntry {
            bytes: bytes.to_vec(),
            content_type: content_type.to_string(),
            expires_at: now + Duration::from_secs(ttl_seconds as u64),
        },
    );
}

fn tts_audio_response(content_type: &str, bytes: Vec<u8>) -> Response {
    Response::builder()
        .status(axum::http::StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, content_type)
        .header(axum::http::header::CACHE_CONTROL, "no-cache")
        .header(axum::http::header::CONNECTION, "keep-alive")
        .header("X-Accel-Buffering", "no")
        .body(Body::from(bytes))
        .unwrap_or_else(|error| {
            api_error_code(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                code::OPERATION_ERROR,
                &error.to_string(),
            )
        })
}

#[derive(Debug, Deserialize)]
pub struct SpeechRequest {
    #[serde(default)]
    pub text: String,
}

/// `POST /api/v1/chat/audio/speech`.
pub async fn speech(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    Json(body): Json<SpeechRequest>,
) -> Response {
    let text = body.text.trim();
    if text.is_empty() {
        // Upstream indexes `req["text"]` and would raise; naming the field is more useful and is the
        // same choice the rest of RayRAG makes for a missing argument.
        return api_error_code(
            axum::http::StatusCode::BAD_REQUEST,
            code::INVALID_ARGUMENT,
            "required argument are missing: text",
        );
    }
    let tenant_client = match state.tenant_models.resolve_default_capability(
        &state.providers,
        &auth.user_id,
        crate::api::tenant_models::ModelCapability::TextToSpeech,
    ) {
        Ok(model) => model.map(|model| model.tts_client()),
        Err(error) => return data_error(&error.to_string()),
    };
    let client = match tenant_client {
        Some(client) => client,
        None => match crate::audio::tts_from_env() {
            Ok(Some(client)) => client,
            Ok(None) => return data_error("No default TTS model is set"),
            Err(error) => return data_error(&error.to_string()),
        },
    };
    let cache_key = tts_cache_key(
        &client.config.api_base,
        &client.config.model,
        &client.default_voice,
        text,
    );
    if let Some((bytes, content_type)) = tts_cache_get(&cache_key) {
        return tts_audio_response(&content_type, bytes);
    }
    match client.synthesize(text).await {
        Ok(bytes) if !bytes.is_empty() => {
            let content_type = client.content_type();
            tts_cache_put(&cache_key, &bytes, content_type, tts_cache_ttl());
            tts_audio_response(content_type, bytes)
        }
        Ok(_) => data_error("The TTS provider returned an empty response"),
        Err(error) => api_error_code(
            axum::http::StatusCode::BAD_GATEWAY,
            code::CONNECTION_ERROR,
            &error.to_string(),
        ),
    }
}

/// `POST /api/v1/chat/audio/transcription`.
pub async fn transcription(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    request: Request,
) -> Response {
    // A raw request rather than an extractor argument: axum refuses a multipart body on a route
    // whose extractor set does not itself announce it, and the failure mode is opaque.
    let multipart = match Multipart::from_request(request, &state).await {
        Ok(multipart) => multipart,
        Err(error) => {
            return data_error(&format!("Missing 'file' in multipart form-data ({error})"));
        }
    };
    let (audio, filename, stream) = match read_multipart(multipart).await {
        Ok(parsed) => parsed,
        Err(message) => return data_error(&message),
    };
    let suffix = audio_extension(&filename);
    if !ALLOWED_AUDIO_EXTENSIONS.contains(&suffix.as_str()) {
        return data_error(&unsupported_format_message(&suffix));
    }
    let tenant_client = match state.tenant_models.resolve_default_capability(
        &state.providers,
        &auth.user_id,
        crate::api::tenant_models::ModelCapability::SpeechToText,
    ) {
        Ok(model) => model.map(|model| model.asr_client()),
        Err(error) => return data_error(&error.to_string()),
    };
    let client = match tenant_client {
        Some(client) => client,
        None => match crate::audio::asr_from_env() {
            Ok(Some(client)) => client,
            Ok(None) => return data_error("No default ASR model is set"),
            Err(error) => return data_error(&error.to_string()),
        },
    };
    // The provider is given a name carrying the suffix it must see: the extension is how these APIs
    // tell a wav from an mp3.
    let name = if filename.is_empty() {
        format!("audio{suffix}")
    } else {
        filename.clone()
    };
    let transcription = match client.transcribe(&audio, &name).await {
        Ok(transcription) => transcription,
        Err(error) => {
            return api_error_code(
                axum::http::StatusCode::BAD_GATEWAY,
                code::CONNECTION_ERROR,
                &error.to_string(),
            );
        }
    };
    if stream {
        let event = serde_json::json!({ "event": "partial", "text": transcription.text });
        let body = format!("data: {event}\n\ndata: [DONE]\n\n");
        return Response::builder()
            .status(axum::http::StatusCode::OK)
            .header(axum::http::header::CONTENT_TYPE, "text/event-stream")
            .header(axum::http::header::CACHE_CONTROL, "no-cache")
            .header("X-Accel-Buffering", "no")
            .body(Body::from(body))
            .unwrap_or_else(|error| {
                api_error_code(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    code::OPERATION_ERROR,
                    &error.to_string(),
                )
            });
    }
    Json(serde_json::json!({
        "code": 0,
        "data": { "text": transcription.text, "tokens": transcription.tokens },
        "message": "success",
    }))
    .into_response()
}

/// Pull `file` and `stream` out of the multipart body.
#[allow(clippy::type_complexity)]
async fn read_multipart(mut multipart: Multipart) -> Result<(Vec<u8>, String, bool), String> {
    let mut audio: Option<Vec<u8>> = None;
    let mut filename = String::new();
    let mut stream = false;
    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| format!("Missing 'file' in multipart form-data ({error})"))?
    {
        match field.name().unwrap_or_default() {
            "file" => {
                filename = field.file_name().unwrap_or_default().to_string();
                let bytes = field
                    .bytes()
                    .await
                    .map_err(|error| format!("Could not read the uploaded audio: {error}"))?;
                audio = Some(bytes.to_vec());
            }
            "stream" => {
                let value = field.text().await.unwrap_or_default();
                stream = value.trim().eq_ignore_ascii_case("true");
            }
            _ => {}
        }
    }
    match audio {
        Some(bytes) if !bytes.is_empty() => Ok((bytes, filename, stream)),
        Some(_) => Err("The uploaded audio is empty".to_string()),
        None => Err("Missing 'file' in multipart form-data".to_string()),
    }
}


