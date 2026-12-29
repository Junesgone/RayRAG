//! Shared helpers for the chat-channel adapters (RAGFlow `api/channels`).
//!
//! Keeps signature verification, credential parsing, bounded retries and the
//! inbound-HTTP request/response contract in one place so each platform module
//! stays focused on its own payload shapes and REST endpoints.

use anyhow::{Context, Result, anyhow};
use axum::http::{HeaderMap, StatusCode};
use base64::Engine as _;
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::time::Duration;
use tracing::warn;

type HmacSha256 = Hmac<Sha256>;
type HmacSha1 = Hmac<Sha1>;

/// HMAC-SHA256 digest (used by LINE and DingTalk robot signing).
pub fn hmac_sha256(secret: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(secret).expect("HMAC accepts any key size");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// Base64-encoded HMAC-SHA256 (LINE `x-line-signature`, DingTalk `sign`).
pub fn hmac_sha256_base64(secret: &[u8], data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(hmac_sha256(secret, data))
}

/// Hex-encoded HMAC-SHA256.
pub fn hmac_sha256_hex(secret: &[u8], data: &[u8]) -> String {
    hex::encode(hmac_sha256(secret, data))
}

/// Hex-encoded HMAC-SHA1 (WeCom callback signature).
pub fn hmac_sha1_hex(secret: &[u8], data: &[u8]) -> String {
    let mut mac = <HmacSha1 as Mac>::new_from_slice(secret).expect("HMAC accepts any key size");
    mac.update(data);
    hex::encode(mac.finalize().into_bytes())
}

/// Hex-encoded SHA-1 digest (WeCom `msg_signature` = sha1(sorted token/timestamp/nonce/encrypt)).
pub fn sha1_hex(data: &[u8]) -> String {
    hex::encode(Sha1::digest(data))
}

/// Hex-encoded SHA-256 digest.
pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

/// Constant-time byte comparison so signature checks do not leak timing.
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Verify an Ed25519 signature represented as lowercase/uppercase hex over
/// `message`. Returns false for malformed keys/signatures.
pub fn verify_ed25519(public_key: &[u8], message: &[u8], signature_hex: &str) -> bool {
    let Ok(signature) = hex::decode(signature_hex.trim()) else {
        return false;
    };
    let Ok(public_key) = <[u8; 32]>::try_from(public_key) else {
        return false;
    };
    let Ok(signature) = <[u8; 64]>::try_from(signature) else {
        return false;
    };
    ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, public_key)
        .verify(message, &signature)
        .is_ok()
}

/// Percent-encode a single URL component (RFC 3986 unreserved set).
pub fn percent_encode_component(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Build a bounded-timeout HTTP client for outbound channel calls.
pub fn http_client(timeout_secs: u64) -> reqwest::Client {
    let timeout = Duration::from_secs(timeout_secs.max(1));
    reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(10))
        .redirect(crate::common::cmd_timeout::safe_redirect_policy())
        .build()
        .unwrap_or_else(|error| {
            warn!("chat channel HTTP client build failed ({error}); using default client");
            reqwest::Client::new()
        })
}

/// Run `op` up to `attempts` times, sleeping `base_delay_ms * attempt` between
/// failures. Only used for idempotent / retry-safe channel operations.
pub async fn with_retry<T, F, Fut>(attempts: u32, base_delay_ms: u64, mut op: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let attempts = attempts.clamp(1, 6);
    let mut last_error = None;
    for attempt in 1..=attempts {
        match op().await {
            Ok(value) => return Ok(value),
            Err(error) => {
                if attempt < attempts {
                    warn!("chat channel request failed (attempt {attempt}/{attempts}): {error:#}");
                    tokio::time::sleep(Duration::from_millis(base_delay_ms * u64::from(attempt))).await;
                } else {
                    last_error = Some(error);
                }
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("chat channel request failed")))
}

/// Look up a credential field under `cfg.credential.<key>` (the chat_channel
/// table shape) or flat at `cfg.<key>` (the `accounts.` config shape).
pub fn credential_value<'a>(cfg: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    let nested = cfg.get("credential");
    for key in keys {
        if let Some(value) = nested.and_then(|node| node.get(*key)).filter(|value| !value.is_null()) {
            return Some(value);
        }
    }
    for key in keys {
        if let Some(value) = cfg.get(*key).filter(|value| !value.is_null()) {
            return Some(value);
        }
    }
    None
}

fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// Read a trimmed non-empty credential string.
pub fn credential_str(cfg: &Value, keys: &[&str]) -> Option<String> {
    credential_value(cfg, keys)
        .and_then(value_to_string)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Read a numeric credential / option (numbers and numeric strings accepted).
pub fn credential_u64(cfg: &Value, keys: &[&str]) -> Option<u64> {
    credential_value(cfg, keys).and_then(|value| match value {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    })
}

/// Read a boolean option, defaulting when absent or malformed.
pub fn credential_bool(cfg: &Value, keys: &[&str], default: bool) -> bool {
    credential_value(cfg, keys)
        .and_then(|value| match value {
            Value::Bool(flag) => Some(*flag),
            Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Some(true),
                "0" | "false" | "no" | "off" => Some(false),
                _ => None,
            },
            Value::Number(number) => Some(number.as_i64().unwrap_or(1) != 0),
            _ => None,
        })
        .unwrap_or(default)
}

/// Per-channel HTTP timeout in seconds, clamped to 1..=300.
pub fn timeout_secs(cfg: &Value, default: u64) -> u64 {
    credential_u64(cfg, &["timeout_secs", "timeout"])
        .unwrap_or(default)
        .clamp(1, 300)
}

/// Send retry attempts (default 3, clamped to 1..=6).
pub fn retry_attempts(cfg: &Value) -> u32 {
    credential_u64(cfg, &["retry_attempts", "max_retries"])
        .map(|value| value as u32 + 1)
        .unwrap_or(3)
        .clamp(1, 6)
}

/// Raw inbound HTTP request handed to a channel's `handle_inbound`.
#[derive(Debug, Clone)]
pub struct InboundHttp {
    /// Uppercase HTTP method (`GET`, `POST`, ...).
    pub method: String,
    pub headers: HeaderMap,
    /// Decoded query-string pairs.
    pub query: Vec<(String, String)>,
    /// Raw request body (signature checks must run over these exact bytes).
    pub body: Vec<u8>,
}

impl InboundHttp {
    /// Case-insensitive header lookup.
    pub fn header(&self, name: &str) -> Option<String> {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    }

    pub fn query_param(&self, name: &str) -> Option<String> {
        self.query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
    }

    pub fn body_text(&self) -> Result<String> {
        String::from_utf8(self.body.clone()).context("inbound body is not valid UTF-8")
    }

    pub fn body_json(&self) -> Result<Value> {
        serde_json::from_slice(&self.body).context("inbound body is not valid JSON")
    }
}

/// Synchronous response returned to the platform webhook caller.
#[derive(Debug, Clone)]
pub enum InboundReply {
    Json(Value),
    Text(String),
    Empty,
}

/// Error carrying the HTTP status the inbound endpoint should return
/// (e.g. `403` for a bad signature).
#[derive(Debug, Clone)]
pub struct HttpStatusError {
    pub status: StatusCode,
    pub message: String,
}

impl std::fmt::Display for HttpStatusError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

impl std::error::Error for HttpStatusError {}

/// Build a typed inbound error so the router can map it to a status code.
pub fn inbound_error(status: StatusCode, message: impl Into<String>) -> anyhow::Error {
    HttpStatusError {
        status,
        message: message.into(),
    }
    .into()
}
