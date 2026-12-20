//! Google Cloud Vertex AI native embeddings.
//!
//! Upstream RAGFlow's GeminiEmbed uses the Gemini Developer API
//! (x-goog-api-key); the Google Cloud factory authenticates through
//! service-account OAuth in GoogleChat. RayRAG's chat client already speaks
//! that Vertex OAuth flow; embeddings for the same provider use Vertex's
//! :predict endpoint here with the same credential protocol.

use crate::Result;
use base64::Engine as _;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const GUIDANCE: &str = "Check the Google Cloud project id, region, service account key permissions (Vertex AI User / aiplatform.endpoints.predict) and network access, then retry.";
/// Upstream GeminiEmbed sends up to 16 inputs per batch.
const EMBED_BATCH_SIZE: usize = 16;
/// Upstream GeminiEmbed truncates inputs to 2048 tokens.
const MAX_INPUT_TOKENS: usize = 2048;

#[derive(Debug, Clone)]
struct VertexEmbedKey {
    project: String,
    region: String,
    service_account: Option<Value>,
}

/// True for Google Cloud's native Vertex AI embedding protocol. Gemini on
/// Google AI Studio keeps x-goog-api-key and the native batch endpoint.
pub(crate) fn is_vertex_endpoint(provider: Option<&str>, api_base: &str, api_key: &str) -> bool {
    let provider_lower = provider.unwrap_or_default().trim().to_ascii_lowercase();
    let base_lower = api_base.trim().to_ascii_lowercase();
    if provider_lower.contains("google cloud")
        || provider_lower.contains("googlecloud")
        || provider_lower.contains("vertex")
        || base_lower.contains("aiplatform.googleapis.com")
    {
        return true;
    }
    matches!(
        serde_json::from_str::<Value>(api_key.trim()),
        Ok(Value::Object(object))
            if object.contains_key("google_project_id")
                || object.contains_key("google_service_account_key")
    )
}

/// Parse the Google Cloud credential JSON stored by the provider modal:
/// google_project_id, google_region and google_service_account_key (base64
/// service-account JSON, raw service-account JSON, or blank to use
/// GOOGLE_APPLICATION_CREDENTIALS).
fn parse_key(api_key: &str) -> Result<VertexEmbedKey> {
    let value: Value = serde_json::from_str(api_key.trim()).map_err(|error| {
        anyhow::anyhow!(
            "Google Cloud key must be a JSON object with google_project_id, google_region and google_service_account_key: {error}. {GUIDANCE}"
        )
    })?;
    let object = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("Google Cloud key must be a JSON object. {GUIDANCE}"))?;
    let field = |name: &str| {
        object
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string()
    };
    let project = field("google_project_id");
    if project.is_empty() {
        anyhow::bail!("Google Cloud key is missing google_project_id. {GUIDANCE}");
    }
    let region = field("google_region");
    if region.is_empty() {
        anyhow::bail!("Google Cloud key is missing google_region. {GUIDANCE}");
    }
    let raw_service_account = field("google_service_account_key");
    let service_account = if raw_service_account.is_empty() {
        adc_service_account()?
    } else {
        Some(parse_service_account(&raw_service_account)?)
    };
    Ok(VertexEmbedKey {
        project,
        region,
        service_account,
    })
}

/// Upstream falls back to Google Application Default Credentials when the
/// service-account field is blank. Only the local GOOGLE_APPLICATION_CREDENTIALS
/// service-account file is handled (no GCE metadata-server probe).
fn adc_service_account() -> Result<Option<Value>> {
    let Some(path) = std::env::var("GOOGLE_APPLICATION_CREDENTIALS")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let raw = std::fs::read_to_string(&path).map_err(|error| {
        anyhow::anyhow!(
            "Google Cloud application default credentials file {path:?} could not be read: {error}. {GUIDANCE}"
        )
    })?;
    let service: Value = serde_json::from_str(&raw).map_err(|error| {
        anyhow::anyhow!(
            "Google Cloud application default credentials file {path:?} is not valid JSON: {error}. {GUIDANCE}"
        )
    })?;
    Ok(Some(service))
}

fn parse_service_account(raw: &str) -> Result<Value> {
    let trimmed = raw.trim();
    if trimmed.starts_with('{')
        && let Ok(value) = serde_json::from_str::<Value>(trimmed)
        && value.is_object()
    {
        return Ok(value);
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(trimmed)
        .or_else(|_| {
            base64::engine::general_purpose::STANDARD_NO_PAD
                .decode(trimmed.trim_end_matches('='))
        })
        .map_err(|error| {
            anyhow::anyhow!(
                "Google Cloud google_service_account_key must be base64-encoded service account JSON: {error}. {GUIDANCE}"
            )
        })?;
    let value: Value = serde_json::from_slice(&decoded).map_err(|error| {
        anyhow::anyhow!(
            "Google Cloud google_service_account_key is not valid service account JSON: {error}. {GUIDANCE}"
        )
    })?;
    if !value.is_object() {
        anyhow::bail!(
            "Google Cloud google_service_account_key must decode to a service account JSON object. {GUIDANCE}"
        );
    }
    Ok(value)
}

fn percent_encode_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(byte as char)
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

fn model_segment(model: &str) -> String {
    let trimmed = model.trim();
    let trimmed = trimmed
        .strip_prefix("publishers/google/models/")
        .or_else(|| trimmed.strip_prefix("models/"))
        .unwrap_or(trimmed);
    percent_encode_segment(trimmed)
}

fn predict_url(api_base: &str, key: &VertexEmbedKey, model: &str) -> String {
    let region = key.region.trim();
    let region_lower = region.to_ascii_lowercase();
    let base = api_base.trim().trim_end_matches('/');
    let base_lower = base.to_ascii_lowercase();
    let root = if base.is_empty() || base_lower.contains("aiplatform.googleapis.com") {
        match region_lower.as_str() {
            "eu" => "https://aiplatform.eu.rep.googleapis.com/v1".to_string(),
            "us" => "https://aiplatform.us.rep.googleapis.com/v1".to_string(),
            _ => format!("https://{region}-aiplatform.googleapis.com/v1"),
        }
    } else {
        base.to_string()
    };
    format!(
        "{root}/projects/{}/locations/{}/publishers/google/models/{}:predict",
        percent_encode_segment(&key.project),
        percent_encode_segment(region),
        model_segment(model)
    )
}

/// Build the RS256 service-account assertion and return it with the OAuth
/// token endpoint. Mirrors the Vertex chat client's cloud-platform scope.
fn service_account_jwt(service: &Value) -> Result<(String, String)> {
    use rsa::pkcs1::DecodeRsaPrivateKey;
    use rsa::pkcs1v15::SigningKey;
    use rsa::pkcs8::DecodePrivateKey;
    use rsa::signature::{SignatureEncoding, Signer};
    use sha2::Sha256;
    let field = |name: &str| -> Result<&str> {
        service
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("Google Cloud service account JSON is missing {name}. {GUIDANCE}")
            })
    };
    let email = field("client_email")?;
    let key_pem = field("private_key")?;
    let token_uri = service
        .get("token_uri")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("https://oauth2.googleapis.com/token")
        .to_string();
    let private_key = rsa::RsaPrivateKey::from_pkcs8_pem(key_pem)
        .or_else(|_| rsa::RsaPrivateKey::from_pkcs1_pem(key_pem))
        .map_err(|error| {
            anyhow::anyhow!(
                "Google Cloud service account private_key could not be parsed: {error}. {GUIDANCE}"
            )
        })?;
    let now = chrono::Utc::now().timestamp();
    let header = json!({"alg": "RS256", "typ": "JWT"});
    let claims = json!({
        "iss": email,
        "scope": "https://www.googleapis.com/auth/cloud-platform",
        "aud": token_uri,
        "iat": now,
        "exp": now + 3600,
    });
    let encode = |value: &Value| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string().as_bytes())
    };
    let signing_input = format!("{}.{}", encode(&header), encode(&claims));
    let signing_key = SigningKey::<Sha256>::new(private_key);
    let signature = signing_key.sign(signing_input.as_bytes());
    let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signature.to_bytes());
    Ok((format!("{signing_input}.{signature}"), token_uri))
}

struct CachedToken {
    token: String,
    expires_at: Instant,
}

fn token_cache() -> &'static Mutex<HashMap<String, CachedToken>> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<String, CachedToken>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

async fn access_token(client: &reqwest::Client, service: &Value) -> Result<String> {
    let email = service
        .get("client_email")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let token_uri = service
        .get("token_uri")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("https://oauth2.googleapis.com/token");
    let cache_key = format!("{email}|{token_uri}");
    if let Ok(cache) = token_cache().lock()
        && let Some(cached) = cache.get(&cache_key)
        && cached.expires_at > Instant::now()
    {
        return Ok(cached.token.clone());
    }
    let (assertion, token_uri) = service_account_jwt(service)?;
    let response = client
        .post(&token_uri)
        .form(&[
            (
                "grant_type",
                "urn:ietf:params:oauth:grant-type:jwt-bearer",
            ),
            ("assertion", assertion.as_str()),
        ])
        .send()
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Google Cloud token request failed: {}. {GUIDANCE}",
                error.without_url()
            )
        })?;
    let status = response.status();
    let body = crate::common::cmd_timeout::read_body_limited(
        response,
        crate::common::cmd_timeout::connector_body_limit_bytes(),
        "Google Cloud token",
    )
    .await
    .map_err(|error| {
        anyhow::anyhow!("Google Cloud token response failed: {error}. {GUIDANCE}")
    })?;
    if !status.is_success() {
        anyhow::bail!(
            "Google Cloud token endpoint returned {status}: {}. {GUIDANCE}",
            String::from_utf8_lossy(&body)
                .chars()
                .take(300)
                .collect::<String>()
        );
    }
    let value: Value = serde_json::from_slice(&body).map_err(|error| {
        anyhow::anyhow!("Google Cloud token response is not valid JSON: {error}. {GUIDANCE}")
    })?;
    let token = value
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("Google Cloud token response is missing access_token. {GUIDANCE}")
        })?
        .to_string();
    let expires_in = value
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(3600)
        .max(1);
    let ttl = expires_in.saturating_sub(60).max(1);
    if let Ok(mut cache) = token_cache().lock() {
        cache.insert(
            cache_key,
            CachedToken {
                token: token.clone(),
                expires_at: Instant::now() + Duration::from_secs(ttl),
            },
        );
    }
    Ok(token)
}

fn parse_predictions(body: &Value, count: usize) -> Result<Vec<Vec<f32>>> {
    let items = body
        .get("predictions")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            anyhow::anyhow!("Vertex AI embedding response is missing the predictions array")
        })?;
    if items.len() != count {
        anyhow::bail!(
            "Vertex AI embedding API returned {} items for {count} texts",
            items.len()
        );
    }
    let mut vectors = Vec::with_capacity(count);
    let mut dimension: Option<usize> = None;
    for (position, item) in items.iter().enumerate() {
        let values = item
            .get("embeddings")
            .and_then(|embeddings| {
                embeddings
                    .get("values")
                    .or_else(|| embeddings.get("embedding"))
            })
            .or_else(|| item.get("values"))
            .and_then(Value::as_array)
            .ok_or_else(|| {
                anyhow::anyhow!("Vertex AI embedding item {position} is missing embeddings.values")
            })?;
        let mut vector = Vec::with_capacity(values.len());
        for value in values {
            let number = value
                .as_f64()
                .map(|value| value as f32)
                .filter(|value| value.is_finite())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Vertex AI embedding item {position} has an invalid or non-finite value"
                    )
                })?;
            vector.push(number);
        }
        if vector.is_empty() {
            anyhow::bail!("Vertex AI embedding item {position} has an empty vector");
        }
        if vector.len() != *dimension.get_or_insert(vector.len()) {
            anyhow::bail!(
                "Vertex AI embedding API returned inconsistent vector dimensions at item {position}"
            );
        }
        vectors.push(vector);
    }
    Ok(vectors)
}

pub(crate) async fn embed_texts(
    client: &reqwest::Client,
    api_base: &str,
    api_key: &str,
    model: &str,
    texts: &[&str],
) -> Result<Vec<Vec<f32>>> {
    let key = parse_key(api_key)?;
    let service = key.service_account.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "Google Cloud Application Default Credentials are not available: provide google_service_account_key (base64 service account JSON) or set GOOGLE_APPLICATION_CREDENTIALS to a service account file. {GUIDANCE}"
        )
    })?;
    let token = access_token(client, service).await?;
    let url = predict_url(api_base, &key, model);
    let batches = texts.len().div_ceil(EMBED_BATCH_SIZE);
    let mut ordered = Vec::with_capacity(texts.len());
    for (index, batch) in texts.chunks(EMBED_BATCH_SIZE).enumerate() {
        let instances: Vec<Value> = batch
            .iter()
            .map(|text| {
                json!({
                    "content": super::openai::truncate_embedding_tokens(text, MAX_INPUT_TOKENS),
                    "task_type": "RETRIEVAL_DOCUMENT",
                    "title": "Embedding of single string",
                })
            })
            .collect();
        let response = client
            .post(&url)
            .bearer_auth(&token)
            .json(&json!({"instances": instances}))
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Vertex AI embedding request for batch {}/{batches} failed: {}. {GUIDANCE}",
                    index + 1,
                    error.without_url()
                )
            })?;
        let status = response.status();
        let body: Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Vertex AI embedding API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Vertex AI embedding API response could not be read as JSON (HTTP {status}): {error}. {GUIDANCE}"
            )
        })?;
        if !status.is_success() {
            let message = body
                .pointer("/error/message")
                .and_then(Value::as_str)
                .or_else(|| body.get("message").and_then(Value::as_str))
                .unwrap_or("Unknown error");
            anyhow::bail!("Vertex AI embedding API error ({status}): {message}. {GUIDANCE}");
        }
        ordered.extend(
            parse_predictions(&body, batch.len())
                .map_err(|error| anyhow::anyhow!("{error}. {GUIDANCE}"))?,
        );
    }
    Ok(ordered)
}


