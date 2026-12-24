//! OpenAI-compatible embedding API client.
//!
//! Supports any OpenAI-compatible endpoint (OpenAI, MiniMax, local vLLM,
//! llama.cpp, etc.). Ported from RAGFlow's `rag/llm/embedding_model.py`.
//!
//! Two response shapes are accepted so a base URL with or without the `/v1`
//! prefix works against llama.cpp / vLLM / TEI-style servers:
//! 1. Standard OpenAI: `{"object":"list","data":[{"embedding":[f32,...]}]}`
//! 2. llama.cpp bare `/embeddings`: `[{"index":0,"embedding":[[f32,...]]}]`

use super::Embedder;
use crate::Result;
use base64::Engine as _;
use reqwest::Client;
use serde::Serialize;
use serde_json::Value;

const GUIDANCE: &str = "Check the embedding provider API URL, API key and model in Models and dataset Configuration, then retry.";

/// Upstream `GeminiEmbed` sends up to 16 inputs per native
/// `:batchEmbedContents` request.
const GEMINI_EMBED_BATCH_SIZE: usize = 16;
/// Upstream `MistralEmbed` batches 16 inputs per embeddings request.
const MISTRAL_EMBED_BATCH_SIZE: usize = 16;
/// Upstream `MistralEmbed` retries a failed request up to five times.
const MISTRAL_EMBED_MAX_ATTEMPTS: usize = 5;
/// First retry delay for transient Mistral failures. Upstream sleeps a random
/// 20-60 seconds; a bounded exponential backoff keeps ingestion responsive
/// while still retrying transient errors.
const MISTRAL_RETRY_BASE_DELAY: std::time::Duration = std::time::Duration::from_millis(500);
const MISTRAL_RETRY_MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(4);

pub struct OpenAIEmbedder {
    client: Client,
    api_base: String,
    api_key: String,
    model: String,
    /// RAGFlow provider name when known (e.g. Ollama, HuggingFace); selects
    /// provider-native embedding protocols before URL heuristics.
    provider: Option<String>,
    /// First delay before retrying a transient Mistral embedding failure;
    /// doubled per attempt (tests shorten it).
    mistral_retry_base_delay: std::time::Duration,
}

#[derive(Serialize)]
struct EmbedRequest {
    model: String,
    input: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    encoding_format: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    input_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    drop_params: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<Value>,
    /// OpenAI-standard end-user identifier from the LLM request context
    /// (upstream `openai_user_kwargs`); omitted when no context is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<String>,
}

impl OpenAIEmbedder {
    /// Ollama native embeddings (upstream `OllamaEmbed`): `POST /api/embed` with
    /// a batch `input`, `truncate: true`, `options.use_mmap` and a list response;
    /// the `<|endoftext|>` token is stripped like upstream.
    async fn embed_ollama(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        use anyhow::Context;
        let base = self.api_base.trim_end_matches('/');
        let origin = base.strip_suffix("/v1").unwrap_or(base);
        let url = format!("{origin}/api/embed");
        let cleaned: Vec<String> = texts
            .iter()
            .map(|text| text.replace("<|endoftext|>", ""))
            .collect();
        let keep_alive = ollama_keep_alive()?;
        let request = serde_json::json!({
            "model": self.model,
            "input": cleaned,
            "truncate": true,
            "options": {"use_mmap": true},
            "keep_alive": keep_alive,
        });
        let mut builder = self.client.post(&url).json(&request);
        if !self.api_key.trim().is_empty() && self.api_key.trim() != "x" {
            builder = builder.header("Authorization", format!("Bearer {}", self.api_key));
        }
        let response = builder.send().await.map_err(|error| {
            anyhow::anyhow!(
                "Ollama embedding request failed: {}. {GUIDANCE}",
                error.without_url()
            )
        })?;
        if !response.status().is_success() {
            anyhow::bail!(
                "Ollama embedding API returned HTTP {}. {GUIDANCE}",
                response.status()
            );
        }
        let body: Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Ollama embedding API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Ollama embedding API response could not be read as JSON: {error}. {GUIDANCE}"
            )
        })?;
        let items = body
            .get("embeddings")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                anyhow::anyhow!("Ollama embedding response is missing embeddings. {GUIDANCE}")
            })?;
        if items.len() != texts.len() {
            anyhow::bail!(
                "Ollama embedding API returned {} items for {} texts. {GUIDANCE}",
                items.len(),
                texts.len()
            );
        }
        let mut ordered = Vec::with_capacity(texts.len());
        let mut dimension = None;
        for (position, item) in items.iter().enumerate() {
            let vector = flatten_embedding(item).with_context(|| {
                format!("Ollama embedding item {position} has an invalid or empty vector")
            })?;
            if vector.len() != *dimension.get_or_insert(vector.len()) {
                anyhow::bail!(
                    "Ollama embedding API returned inconsistent vector dimensions at item {position}. {GUIDANCE}"
                );
            }
            ordered.push(vector);
        }
        Ok(ordered)
    }

    /// Jina AI embeddings (upstream `JinaMultiVecEmbed`): `{"input":[{"text":…}]}`
    /// with `task: retrieval.passage` / `truncate` for v3/v4 and
    /// `return_multivector: true` mean-pooled for v4.
    async fn embed_jina(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        self.embed_jina_with(texts, jina_task_for(false)).await
    }

    /// Perplexity embeddings (upstream `PerplexityEmbed`): the standard and
    /// contextualized endpoints both request `encoding_format: base64_int8`,
    /// whose response carries signed int8 bytes in base64 instead of floats.
    async fn embed_perplexity(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        let contextualized = self.model.contains("context");
        let url = perplexity_endpoint(&self.api_base, contextualized);
        let batches = texts.len().div_ceil(512);
        let mut ordered = Vec::with_capacity(texts.len());
        for (index, batch) in texts.chunks(512).enumerate() {
            let request = if contextualized {
                let input: Vec<Vec<&str>> = batch.iter().map(|text| vec![*text]).collect();
                serde_json::json!({
                    "model": self.model.as_str(),
                    "input": input,
                    "encoding_format": "base64_int8",
                })
            } else {
                serde_json::json!({
                    "model": self.model.as_str(),
                    "input": batch,
                    "encoding_format": "base64_int8",
                })
            };
            let response = self
                .client
                .post(&url)
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {}", self.api_key))
                .json(&request)
                .send()
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "Perplexity embedding request for batch {}/{batches} failed: {}. {GUIDANCE}",
                        index + 1,
                        error.without_url()
                    )
                })?;
            let status = response.status();
            let body: Value = crate::common::cmd_timeout::read_json_limited(
                response,
                crate::common::cmd_timeout::body_limit_bytes(),
                "Perplexity embedding API",
            )
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Perplexity embedding API response could not be read as JSON (HTTP {status}): {error}. {GUIDANCE}"
                )
            })?;
            if !status.is_success() {
                let message = body
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .or_else(|| body.get("message").and_then(Value::as_str))
                    .unwrap_or("Unknown error");
                anyhow::bail!("Perplexity embedding API error ({status}): {message}. {GUIDANCE}");
            }
            let vectors = if contextualized {
                parse_perplexity_contextualized_embeddings(&body, batch.len())
            } else {
                parse_perplexity_embeddings(&body, batch.len())
            }
            .map_err(|error| anyhow::anyhow!("{error}. {GUIDANCE}"))?;
            ordered.extend(vectors);
        }
        Ok(ordered)
    }

    /// NVIDIA NIM embeddings (upstream `NvidiaEmbed`): `input_type` is
    /// `passage` for documents and `query` for retrieval queries, inputs are
    /// sent in batches of 16 with `encoding_format: float` and
    /// `truncate: END`, and two legacy model names address dedicated NVIDIA
    /// retrieval endpoints with a remapped model name.
    async fn embed_nvidia_with(
        &self,
        texts: &[&str],
        input_type: &'static str,
    ) -> Result<Vec<Vec<f32>>> {
        let (url, model) = self.nvidia_embed_target();
        let batches = texts.len().div_ceil(16);
        let mut ordered = Vec::with_capacity(texts.len());
        for (index, batch) in texts.chunks(16).enumerate() {
            let request = serde_json::json!({
                "input": batch,
                "input_type": input_type,
                "model": model.as_str(),
                "encoding_format": "float",
                "truncate": "END",
            });
            let response = self
                .client
                .post(&url)
                .header("accept", "application/json")
                .header("Content-Type", "application/json")
                .header("authorization", format!("Bearer {}", self.api_key))
                .json(&request)
                .send()
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "NVIDIA embedding request for batch {}/{batches} failed: {}. {GUIDANCE}",
                        index + 1,
                        error.without_url()
                    )
                })?;
            let status = response.status();
            let body: Value = crate::common::cmd_timeout::read_json_limited(
                response,
                crate::common::cmd_timeout::body_limit_bytes(),
                "NVIDIA embedding API",
            )
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "NVIDIA embedding API response could not be read as JSON (HTTP {status}): {error}. {GUIDANCE}"
                )
            })?;
            if !status.is_success() {
                let message = body
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .or_else(|| body.get("message").and_then(Value::as_str))
                    .unwrap_or("Unknown error");
                anyhow::bail!("NVIDIA embedding API error ({status}): {message}. {GUIDANCE}");
            }
            let vectors = parse_embeddings(&body, batch.len())
                .map_err(|error| anyhow::anyhow!("{error}. {GUIDANCE}"))?;
            ordered.extend(vectors);
        }
        Ok(ordered)
    }

    /// Endpoint/model pair for NVIDIA embeddings. Official NVIDIA hosts route
    /// the two legacy model names to their dedicated retrieval endpoints like
    /// upstream; any other configured base (including a local test/proxy URL)
    /// is kept and normalized to `{version}/embeddings`.
    fn nvidia_embed_target(&self) -> (String, String) {
        let base = self.api_base.trim().trim_end_matches('/');
        let official = base.is_empty() || host_matches(base, "nvidia.com");
        if official {
            match self.model.as_str() {
                "nvidia/embed-qa-4" => {
                    return (
                        "https://ai.api.nvidia.com/v1/retrieval/nvidia/embeddings".to_string(),
                        "NV-Embed-QA".to_string(),
                    );
                }
                "snowflake/arctic-embed-l" => {
                    return (
                        "https://ai.api.nvidia.com/v1/retrieval/snowflake/arctic-embed-l/embeddings"
                            .to_string(),
                        self.model.clone(),
                    );
                }
                _ => {}
            }
        }
        let base = if base.is_empty() {
            "https://integrate.api.nvidia.com/v1"
        } else {
            base
        };
        (ensure_versioned_embeddings_endpoint(base), self.model.clone())
    }

    async fn embed_jina_with(&self, texts: &[&str], task: &'static str) -> Result<Vec<Vec<f32>>> {
        let url = embeddings_endpoint(&self.api_base);
        let multivector = self.model.contains("v4");
        let task_supported = multivector || self.model.contains("v3");
        let request = JinaEmbedRequest {
            model: self.model.clone(),
            input: texts
                .iter()
                .map(|text| JinaInput {
                    text: (*text).to_string(),
                })
                .collect(),
            task: task_supported.then_some(task),
            truncate: task_supported.then_some(true),
            return_multivector: multivector.then_some(true),
        };
        let response = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .json(&request)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Jina embedding request failed: {}. {GUIDANCE}",
                    error.without_url()
                )
            })?;
        if !response.status().is_success() {
            anyhow::bail!(
                "Jina embedding API returned HTTP {}. {GUIDANCE}",
                response.status()
            );
        }
        let body: Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Jina embedding API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Jina embedding API response could not be read as JSON: {error}. {GUIDANCE}"
            )
        })?;
        parse_jina_embeddings(&body, texts.len(), multivector)
            .map_err(|error| anyhow::anyhow!("{error}. {GUIDANCE}"))
    }

    /// Azure OpenAI embeddings (upstream `AzureEmbed`): `api-key` header, a
    /// deployment path and `api-version` from the JSON key or the default.
    async fn embed_azure(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        let (url, header, value) =
            crate::azure_openai::embeddings_endpoint(&self.api_base, &self.model, &self.api_key);
        let req = EmbedRequest {
            model: self.model.clone(),
            input: texts
                .iter()
                .map(|text| truncate_embedding_tokens(text, 8191))
                .collect(),
            encoding_format: Some("float"),
            input_type: None,
            drop_params: None,
            provider: None,
            user: crate::llm::current_llm_user(),
        };
        let mut builder = self.client.post(&url);
        if !value.is_empty() {
            builder = builder.header(header, value);
        }
        let resp = builder.json(&req).send().await.map_err(|error| {
            anyhow::anyhow!(
                "Azure embedding request failed: {}. {GUIDANCE}",
                error.without_url()
            )
        })?;
        if !resp.status().is_success() {
            anyhow::bail!(
                "Azure embedding API returned HTTP {}. {GUIDANCE}",
                resp.status()
            );
        }
        let body: Value = crate::common::cmd_timeout::read_json_limited(
            resp,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Azure embedding API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Azure embedding API response could not be read as JSON: {error}. {GUIDANCE}"
            )
        })?;
        parse_embeddings(&body, texts.len()).map_err(|error| anyhow::anyhow!("{error}. {GUIDANCE}"))
    }

    /// HuggingFace TEI `/embed` (upstream `HuggingFaceEmbed`): a batch
    /// `{"inputs": [...]}` request answered by an array of vectors.
    async fn embed_tei(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        let url = self.api_base.clone();
        self.embed_tei_at(&url, texts).await
    }

    async fn embed_tei_at(&self, url: &str, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        let request = TeiEmbedRequest {
            inputs: texts.iter().map(|text| text.to_string()).collect(),
        };
        let mut builder = self
            .client
            .post(url)
            .header("Content-Type", "application/json");
        if !self.api_key.trim().is_empty() {
            builder = builder.header("Authorization", format!("Bearer {}", self.api_key));
        }
        let response = builder.json(&request).send().await.map_err(|error| {
            anyhow::anyhow!(
                "TEI embedding request failed: {}. {GUIDANCE}",
                error.without_url()
            )
        })?;
        if !response.status().is_success() {
            anyhow::bail!(
                "TEI embedding API returned HTTP {}. {GUIDANCE}",
                response.status()
            );
        }
        let body: Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "TEI embedding API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "TEI embedding API response could not be read as JSON: {error}. {GUIDANCE}"
            )
        })?;
        parse_tei_embeddings(&body, texts.len())
            .map_err(|error| anyhow::anyhow!("{error}. {GUIDANCE}"))
    }

    /// Bedrock embedding (upstream `BedrockEmbed`): one text per `invoke_model`
    /// call; Titan uses `inputText` and `embedding`, Cohere uses `texts`/
    /// `input_type` and `embeddings[0]`.
    async fn embed_bedrock(&self, texts: &[&str], key: BedrockEmbedKey) -> Result<Vec<Vec<f32>>> {
        self.embed_bedrock_with(texts, key, "search_document").await
    }

    async fn embed_bedrock_with(
        &self,
        texts: &[&str],
        key: BedrockEmbedKey,
        input_type: &'static str,
    ) -> Result<Vec<Vec<f32>>> {
        let is_amazon = self.model.starts_with("amazon.");
        let is_cohere = self.model.starts_with("cohere.");
        if !is_amazon && !is_cohere {
            anyhow::bail!(
                "Bedrock embedding does not support model '{}' (expected an 'amazon.' or 'cohere.' model). {GUIDANCE}",
                self.model
            );
        }
        let (credentials, bearer) = match key.mode.as_str() {
            "access_key_secret" => (
                Some(crate::aws_sigv4::AwsCredentials {
                    region: key.region.clone(),
                    access_key: key.access_key.clone().unwrap_or_default(),
                    secret_key: key.secret_key.clone().unwrap_or_default(),
                    session_token: None,
                }),
                None,
            ),
            "assume_role" => (
                Some(crate::aws_sigv4::env_credentials(
                    &key.region,
                    "assume_role",
                )?),
                None,
            ),
            "iam_role" => {
                let role_arn = key.role_arn.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("Bedrock aws_role_arn must be provided in the key")
                })?;
                (
                    Some(crate::aws_sigv4::assume_role(&key.region, role_arn).await?),
                    None,
                )
            }
            "bedrock_api_key" => (None, Some(key.bearer_token.clone().unwrap_or_default())),
            other => anyhow::bail!("Unsupported Bedrock auth_mode: {other}"),
        };
        let url = format!(
            "https://bedrock-runtime.{}.amazonaws.com/model/{}/invoke",
            key.region, self.model
        );
        let client = crate::common::cmd_timeout::model_client_for(&url);
        let mut ordered = Vec::with_capacity(texts.len());
        let mut dimension = None;
        for text in texts {
            // Upstream BedrockEmbed truncates every input to DEFAULT_MAX_TOKENS
            // (8192) before invoking the model.
            let text = truncate_embedding_tokens(text, 8192);
            let body = if is_amazon {
                serde_json::json!({"inputText": text})
            } else {
                serde_json::json!({"texts": [text], "input_type": input_type})
            };
            let payload = serde_json::to_vec(&body)?;
            let mut request = client.post(&url);
            if let Some(token) = &bearer {
                request = request.header("Authorization", format!("Bearer {token}"));
            } else if let Some(credentials) = &credentials {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs())
                    .unwrap_or_default();
                let headers = crate::aws_sigv4::sigv4_headers(
                    "POST",
                    &url,
                    &key.region,
                    "bedrock-runtime",
                    credentials,
                    &payload,
                    now,
                    "application/json",
                )?;
                for (name, value) in &headers {
                    request = request.header(name, value);
                }
            }
            let response = request.body(payload).send().await.map_err(|error| {
                anyhow::anyhow!(
                    "Bedrock embedding request failed: {}. {GUIDANCE}",
                    error.without_url()
                )
            })?;
            let status = response.status();
            if !status.is_success() {
                let text = response.text().await.unwrap_or_default();
                let message = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("message")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                    .unwrap_or_else(|| text.chars().take(200).collect());
                anyhow::bail!("Bedrock embedding API error ({status}): {message}. {GUIDANCE}");
            }
            let body: Value = crate::common::cmd_timeout::read_json_limited(
                response,
                crate::common::cmd_timeout::body_limit_bytes(),
                "Bedrock embedding API",
            )
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Bedrock embedding API response could not be read as JSON: {error}. {GUIDANCE}"
                )
            })?;
            let vector = if is_cohere {
                body.get("embeddings")
                    .and_then(Value::as_array)
                    .and_then(|items| items.first())
                    .and_then(flatten_embedding)
            } else {
                body.get("embedding").and_then(flatten_embedding)
            }
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Bedrock embedding response for model '{}' has no usable vector. {GUIDANCE}",
                    self.model
                )
            })?;
            if vector.len() != *dimension.get_or_insert(vector.len()) {
                anyhow::bail!(
                    "Bedrock embedding API returned inconsistent vector dimensions. {GUIDANCE}"
                );
            }
            ordered.push(vector);
        }
        Ok(ordered)
    }

    /// Replicate embedding (upstream `ReplicateEmbed`): one `client.run` per
    /// batch of 16 texts with `input.texts`; the prediction output is an array
    /// of vectors.
    async fn embed_replicate(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        let base = self.api_base.trim().trim_end_matches('/');
        let (url, version) = crate::llm::replicate_predictions_endpoint(base, &self.model);
        let mut ordered: Vec<Vec<f32>> = Vec::with_capacity(texts.len());
        for batch in texts.chunks(16) {
            let mut body = serde_json::json!({"input": {"texts": batch}});
            if let Some(version) = &version {
                body["version"] = serde_json::Value::String(version.clone());
            }
            let mut request = self.client.post(&url).json(&body);
            if !self.api_key.trim().is_empty() {
                request = request.bearer_auth(self.api_key.trim());
            }
            let response = request.send().await.map_err(|error| {
                anyhow::anyhow!(
                    "Replicate embedding request failed: {}. {GUIDANCE}",
                    error.without_url()
                )
            })?;
            let status = response.status();
            if !status.is_success() {
                let text = response.text().await.unwrap_or_default();
                return Err(crate::llm::replicate_error_message(status, &text));
            }
            let prediction: Value = crate::common::cmd_timeout::read_json_limited(
                response,
                crate::common::cmd_timeout::body_limit_bytes(),
                "Replicate embedding API",
            )
            .await
            .map_err(|error| {
                anyhow::anyhow!("Replicate embedding API response failed: {error}. {GUIDANCE}")
            })?;
            let prediction =
                if prediction.get("status").and_then(Value::as_str) == Some("succeeded") {
                    prediction
                } else {
                    crate::llm::wait_replicate_prediction(
                        &self.client,
                        base,
                        self.api_key.trim(),
                        prediction,
                    )
                    .await?
                };
            let output = prediction.get("output").cloned().unwrap_or(Value::Null);
            let vectors = parse_replicate_embedding_output(&output).map_err(|error| {
                anyhow::anyhow!("Replicate embedding for '{}': {error}", self.model)
            })?;
            ordered.extend(vectors);
        }
        if ordered.len() != texts.len() {
            anyhow::bail!(
                "Replicate embedding API returned {} vectors for {} texts. {GUIDANCE}",
                ordered.len(),
                texts.len()
            );
        }
        Ok(ordered)
    }

    /// Cohere embedding (upstream `CoHereEmbed`): `/v2/embed` in batches of
    /// 16 with `input_type: search_document`, `embedding_types: ["float"]`
    /// and `truncate: END`.
    async fn embed_cohere(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        self.embed_cohere_with(texts, "search_document").await
    }

    async fn embed_cohere_with(
        &self,
        texts: &[&str],
        input_type: &'static str,
    ) -> Result<Vec<Vec<f32>>> {
        let url = cohere_endpoint(&self.api_base);
        let batches = texts.len().div_ceil(16);
        let mut ordered = Vec::with_capacity(texts.len());
        for (index, batch) in texts.chunks(16).enumerate() {
            let request = CohereEmbedRequest {
                model: self.model.clone(),
                texts: batch.iter().map(|text| text.to_string()).collect(),
                input_type,
                embedding_types: vec!["float"],
                truncate: "END",
            };
            let response = self
                .client
                .post(&url)
                .header("Authorization", format!("Bearer {}", self.api_key))
                .json(&request)
                .send()
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "Cohere embedding request for batch {}/{batches} failed: {}. {GUIDANCE}",
                        index + 1,
                        error.without_url()
                    )
                })?;
            if !response.status().is_success() {
                anyhow::bail!(
                    "Cohere embedding API returned HTTP {}. {GUIDANCE}",
                    response.status()
                );
            }
            let body: Value = crate::common::cmd_timeout::read_json_limited(
                response,
                crate::common::cmd_timeout::body_limit_bytes(),
                "Cohere embedding API",
            )
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Cohere embedding API response could not be read as JSON: {error}. {GUIDANCE}"
                )
            })?;
            let vectors = parse_cohere_embeddings(&body, batch.len())
                .map_err(|error| anyhow::anyhow!("{error}. {GUIDANCE}"))?;
            ordered.extend(vectors);
        }
        Ok(ordered)
    }

    fn is_qwen_provider(provider: Option<&str>) -> bool {
        provider.is_some_and(|name| {
            name.eq_ignore_ascii_case("Tongyi-Qianwen")
                || name.eq_ignore_ascii_case("Tongyi")
                || name.eq_ignore_ascii_case("QWen")
        })
    }

    fn is_siliconflow_provider(provider: Option<&str>, api_base: &str) -> bool {
        // Upstream NovitaEmbed/GiteeEmbed inherit SILICONFLOWEmbed's request
        // shape (blank-input whitelist, encoding_format float, bge truncation);
        // siliconflow_intl is the international host variant.
        let provider_match = provider.is_some_and(|name| {
            let lower = name.to_ascii_lowercase();
            lower.contains("siliconflow") || lower == "giteeai" || lower == "novitaai"
        });
        let base = api_base.to_ascii_lowercase();
        provider_match
            || base.contains("siliconflow")
            || base.contains("ai.gitee.com")
            || base.contains("api.novita.ai")
    }

    fn uses_dashscope_embed(&self) -> bool {
        Self::is_qwen_provider(self.provider.as_deref())
            || self
                .api_base
                .ends_with("/services/embeddings/text-embedding/text-embedding")
            || is_dashscope_embed_base(&self.api_base)
    }

    fn uses_baidu_embed(&self) -> bool {
        Self::is_baidu_provider(self.provider.as_deref())
            || is_baidu_embed_base(&self.api_base)
    }

    fn uses_perplexity_embed(&self) -> bool {
        is_perplexity_embed_base(&self.api_base, self.provider.as_deref())
    }

    fn uses_volcengine_embed(&self) -> bool {
        self.provider
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case("VolcEngine"))
            || is_volcengine_embed_base(&self.api_base)
    }

    fn uses_nvidia_embed(&self) -> bool {
        is_nvidia_embed_base(&self.api_base, self.provider.as_deref())
    }

    /// Google Gemini's native embedding protocol (upstream `GeminiEmbed`):
    /// `models/{model}:batchEmbedContents` with `taskType` and `title`.
    fn uses_gemini_native_embed(&self) -> bool {
        self.provider
            .as_deref()
            .is_some_and(|name| name.trim().eq_ignore_ascii_case("Gemini"))
            || is_gemini_embed_base(&self.api_base)
    }

    /// Mistral's embedding protocol (upstream `MistralEmbed`): batches of 16
    /// with row-level retries.
    fn uses_mistral_embed(&self) -> bool {
        self.provider
            .as_deref()
            .is_some_and(|name| name.trim().eq_ignore_ascii_case("Mistral"))
            || is_mistral_embed_base(&self.api_base)
    }

    /// Google Cloud Vertex AI embeddings: the same service-account OAuth key
    /// protocol as the native Vertex chat client.
    fn uses_vertex_embed(&self) -> bool {
        super::vertex_embed::is_vertex_endpoint(
            self.provider.as_deref(),
            &self.api_base,
            &self.api_key,
        )
    }

    /// Whether an OpenAI-compatible embeddings request forwards the
    /// request-context `user` field (upstream `openai_user_kwargs`). Local
    /// engines, MWS, Voyage and Zhipu use their own request bodies upstream
    /// and omit it; OpenAI-compatible gateways (including this client's
    /// Mistral /v1/embeddings path) forward it when a context is active.
    fn forwards_embed_user(&self) -> bool {
        let provider = self
            .provider
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if matches!(
            provider.as_str(),
            "localai" | "lm-studio" | "xinference" | "llmman" | "mws" | "zhipu-ai"
        ) || provider.contains("voyage")
            || is_voyage_embed_base(&self.api_base)
            || is_zhipu_embed_base(&self.api_base)
            || crate::mws::normalize_mws_project_url(Some(&self.api_base)).is_ok()
        {
            return false;
        }
        !(self.provider.is_none()
            && crate::common::cmd_timeout::is_local_model_endpoint(&self.api_base))
    }

    /// Token budget applied to each input before an OpenAI-compatible
    /// embeddings request, mirroring upstream per-provider truncation.
    /// Local servers (LocalAI/LM-Studio/Xinference, and local bases without a
    /// provider hint) are left untouched because upstream local classes do
    /// not truncate client-side.
    fn embed_truncate_limit(&self) -> Option<usize> {
        let provider = self
            .provider
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if provider == "zhipu-ai" || is_zhipu_embed_base(&self.api_base) {
            return Some(match self.model.trim().to_ascii_lowercase().as_str() {
                "embedding-2" => 512,
                "embedding-3" => 3072,
                _ => 8192,
            });
        }
        if provider == "gemini" || is_gemini_embed_base(&self.api_base) {
            return Some(2048);
        }
        if self.uses_vertex_embed() {
            return Some(2048);
        }
        if provider == "mistral" || is_mistral_embed_base(&self.api_base) {
            return Some(8192);
        }
        // Upstream VoyageEmbed never truncates client-side (32k models).
        if provider.contains("voyage") || is_voyage_embed_base(&self.api_base) {
            return None;
        }
        if matches!(
            provider.as_str(),
            "localai" | "lm-studio" | "xinference" | "llmman"
        )
            || (self.provider.is_none()
                && crate::common::cmd_timeout::is_local_model_endpoint(&self.api_base))
        {
            return None;
        }
        Some(8191)
    }

    /// Whether the configured provider accepts upstream's explicit
    /// encoding_format float field. Local engines and Zhipu/Mistral use SDK
    /// shapes that omit the field upstream.
    fn sends_encoding_format(&self) -> bool {
        let provider = self
            .provider
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        if matches!(
            provider.as_str(),
            "zhipu-ai" | "mistral" | "gemini" | "localai" | "lm-studio" | "xinference" | "llmman"
        ) || is_zhipu_embed_base(&self.api_base)
            || is_mistral_embed_base(&self.api_base)
            || is_gemini_embed_base(&self.api_base)
            || self.uses_vertex_embed()
            || provider.contains("voyage")
            || is_voyage_embed_base(&self.api_base)
            || provider == "mws"
            || crate::mws::normalize_mws_project_url(Some(&self.api_base)).is_ok()
        {
            return false;
        }
        if self.provider.is_none()
            && crate::common::cmd_timeout::is_local_model_endpoint(&self.api_base)
        {
            return false;
        }
        true
    }

    /// Model id sent on the wire: Gemini native SDK receives embedding model
    /// ids without the models/ prefix (upstream GeminiEmbed).
    fn embed_request_model(&self) -> String {
        if self.uses_vertex_embed() {
            let trimmed = self.model.trim();
            return trimmed
                .strip_prefix("publishers/google/models/")
                .or_else(|| trimmed.strip_prefix("models/"))
                .unwrap_or(trimmed)
                .to_string();
        }
        let provider = self.provider.as_deref().unwrap_or_default();
        if provider.eq_ignore_ascii_case("Gemini") || is_gemini_embed_base(&self.api_base) {
            return self
                .model
                .strip_prefix("models/")
                .unwrap_or(&self.model)
                .to_string();
        }
        self.model.clone()
    }

    /// Resolve the DashScope native text-embedding endpoint from the configured
    /// base. Known DashScope hosts map to their native /api/v1 root (intl vs
    /// CN); an explicit native endpoint is preserved; any other base falls back
    /// to the CN native root, matching the dashscope SDK default.
    fn dashscope_embed_url(api_base: &str) -> String {
        let base = api_base.trim().trim_end_matches('/');
        if base.ends_with("/services/embeddings/text-embedding/text-embedding") {
            return base.to_string();
        }
        if host_matches(base, "dashscope-intl.aliyuncs.com") {
            return "https://dashscope-intl.aliyuncs.com/api/v1/services/embeddings/text-embedding/text-embedding".to_string();
        }
        "https://dashscope.aliyuncs.com/api/v1/services/embeddings/text-embedding/text-embedding"
            .to_string()
    }

    fn truncate_embedding_text(input: &str, max_chars: usize) -> String {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return " ".to_string();
        }
        if input.chars().count() > max_chars {
            input.chars().take(max_chars).collect()
        } else {
            input.to_string()
        }
    }

    fn siliconflow_embed_url(api_base: &str) -> String {
        let base = api_base.trim().trim_end_matches('/');
        if base.contains("/embeddings") {
            base.to_string()
        } else {
            format!("{base}/embeddings")
        }
    }

    /// DashScope/QWen native text embedding (upstream QWenEmbed):
    /// POST {native}/services/embeddings/text-embedding/text-embedding in
    /// batches of four with input.texts and parameters.text_type, retrying
    /// 408/429/5xx up to three times and ordering results by text_index.
    async fn embed_dashscope(
        &self,
        texts: &[&str],
        text_type: &'static str,
    ) -> Result<Vec<Vec<f32>>> {
        let url = Self::dashscope_embed_url(&self.api_base);
        let mut vectors = Vec::with_capacity(texts.len());
        for batch in texts.chunks(4) {
            let request = DashScopeEmbedRequest {
                model: self.model.clone(),
                input: DashScopeEmbedInput {
                    texts: batch
                        .iter()
                        .map(|text| {
                            let cleaned = if text.trim().is_empty() {
                                " ".to_string()
                            } else {
                                (*text).to_string()
                            };
                            if text_type == "query" {
                                // Upstream encode_queries slices the query text to
                                // 2048 characters, while encode() token-truncates.
                                Self::truncate_embedding_text(&cleaned, 2048)
                            } else {
                                truncate_embedding_tokens(&cleaned, 2048)
                            }
                        })
                        .collect(),
                },
                parameters: DashScopeEmbedParameters { text_type },
            };
            let mut last_error = None;
            let mut response = None;
            for attempt in 0..3 {
                match self
                    .client
                    .post(&url)
                    .header("Authorization", format!("Bearer {}", self.api_key))
                    .json(&request)
                    .send()
                    .await
                {
                    Ok(value) => {
                        let status = value.status();
                        if status.as_u16() == 408
                            || status.as_u16() == 429
                            || status.is_server_error()
                        {
                            last_error = Some(format!(
                                "DashScope embedding API returned HTTP {status}. {GUIDANCE}"
                            ));
                            if attempt < 2 {
                                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                                continue;
                            }
                            anyhow::bail!("{}", last_error.unwrap_or_default());
                        }
                        response = Some(value);
                        break;
                    }
                    Err(error) => {
                        last_error = Some(format!(
                            "DashScope embedding request failed: {}. {GUIDANCE}",
                            error.without_url()
                        ));
                        if attempt < 2 {
                            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                            continue;
                        }
                        anyhow::bail!("{}", last_error.unwrap_or_default());
                    }
                }
            }
            let Some(response) = response else {
                anyhow::bail!(
                    "{}",
                    last_error.unwrap_or_else(|| "DashScope embedding request failed".into())
                );
            };
            let status = response.status();
            let body: Value = crate::common::cmd_timeout::read_json_limited(
                response,
                crate::common::cmd_timeout::body_limit_bytes(),
                "DashScope embedding API",
            )
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "DashScope embedding API response could not be read as JSON: {error}. {GUIDANCE}"
                )
            })?;
            if !status.is_success() {
                let message = body
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| body.get("code").and_then(Value::as_str))
                    .unwrap_or("unknown error");
                anyhow::bail!(
                    "DashScope embedding API returned HTTP {status}: {message}. {GUIDANCE}"
                );
            }
            vectors.extend(
                parse_dashscope_embeddings(&body, batch.len())
                    .map_err(|error| anyhow::anyhow!("{error}. {GUIDANCE}"))?,
            );
        }
        Ok(vectors)
    }

    /// SiliconFlow embeddings (upstream SILICONFLOWEmbed): normalize the base
    /// to /embeddings, whitelist blank inputs to a single space, truncate
    /// BAAI bge-large (256 tokens) / bge-m3 (4096 tokens) by token count and
    /// send encoding_format float.
    async fn embed_siliconflow(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        let url = Self::siliconflow_embed_url(&self.api_base);
        let max_tokens = if self.model.ends_with("bge-large-zh-v1.5")
            || self.model.ends_with("bge-large-en-v1.5")
        {
            256
        } else if self.model == "BAAI/bge-m3" || self.model == "Pro/BAAI/bge-m3" {
            4096
        } else {
            usize::MAX
        };
        let request = SiliconFlowEmbedRequest {
            model: self.model.clone(),
            input: texts
                .iter()
                .map(|text| {
                    let cleaned = if text.trim().is_empty() {
                        " ".to_string()
                    } else {
                        (*text).to_string()
                    };
                    if max_tokens == usize::MAX {
                        cleaned
                    } else {
                        truncate_embedding_tokens(&cleaned, max_tokens)
                    }
                })
                .collect(),
            encoding_format: "float",
        };
        let response = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .json(&request)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "SiliconFlow embedding request failed: {}. {GUIDANCE}",
                    error.without_url()
                )
            })?;
        let status = response.status();
        let body: Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "SiliconFlow embedding API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "SiliconFlow embedding API response could not be read as JSON: {error}. {GUIDANCE}"
            )
        })?;
        if !status.is_success() {
            anyhow::bail!("SiliconFlow embedding API returned HTTP {status}. {GUIDANCE}");
        }
        parse_embeddings(&body, texts.len()).map_err(|error| anyhow::anyhow!("{error}. {GUIDANCE}"))
    }

    fn is_baidu_provider(provider: Option<&str>) -> bool {
        provider.is_some_and(|name| name.eq_ignore_ascii_case("BaiduYiyan"))
    }

    /// Resolve the Wenxin Workshop API root for BaiduYiyan embeddings. Known
    /// Qianfan/aip hosts use the default aip.baidubce.com root (the qianfan SDK
    /// default for the legacy TextEmbedding endpoint); any other configured base
    /// (custom proxy or a test endpoint) is used as-is.
    fn baidu_embed_root(api_base: &str) -> String {
        let base = api_base.trim().trim_end_matches('/');
        if base.is_empty()
            || base.contains("qianfan.baidubce.com")
            || base.contains("aip.baidubce.com")
        {
            "https://aip.baidubce.com".to_string()
        } else {
            base.to_string()
        }
    }

    /// Parse the BaiduYiyan key: either a JSON object with yiyan_ak/yiyan_sk
    /// (OAuth client-credentials token exchange, matching the qianfan SDK) or a
    /// plain access token.
    fn baidu_credentials(api_key: &str) -> Result<(Option<(String, String)>, Option<String>)> {
        let trimmed = api_key.trim();
        if trimmed.is_empty() {
            anyhow::bail!("BaiduYiyan embedding requires a key. {GUIDANCE}");
        }
        if let Ok(Value::Object(object)) = serde_json::from_str::<Value>(trimmed) {
            let ak = object
                .get("yiyan_ak")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            let sk = object
                .get("yiyan_sk")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if ak.is_empty() || sk.is_empty() {
                anyhow::bail!(
                    "BaiduYiyan key JSON must contain non-empty yiyan_ak and yiyan_sk. {GUIDANCE}"
                );
            }
            return Ok((Some((ak, sk)), None));
        }
        if let Ok(Value::String(token)) = serde_json::from_str::<Value>(trimmed) {
            if !token.trim().is_empty() {
                return Ok((None, Some(token)));
            }
            anyhow::bail!("BaiduYiyan embedding requires a non-empty key. {GUIDANCE}");
        }
        Ok((None, Some(trimmed.to_string())))
    }

    fn parse_baidu_token(body: &Value) -> Result<String> {
        if let Some(error) = body.get("error").and_then(Value::as_str) {
            let description = body
                .get("error_description")
                .and_then(Value::as_str)
                .unwrap_or("");
            anyhow::bail!(
                "BaiduYiyan OAuth token request failed: {error} {description}. {GUIDANCE}"
            );
        }
        body.get("access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                anyhow::anyhow!("BaiduYiyan OAuth response is missing access_token. {GUIDANCE}")
            })
    }

    async fn baidu_access_token(&self, root: &str) -> Result<String> {
        let (pairs, plain) = Self::baidu_credentials(&self.api_key)?;
        if let Some(token) = plain {
            return Ok(token);
        }
        let Some((ak, sk)) = pairs else {
            anyhow::bail!("BaiduYiyan embedding requires credentials. {GUIDANCE}");
        };
        let response = self
            .client
            .get(format!("{root}/oauth/2.0/token"))
            .query(&[
                ("grant_type", "client_credentials"),
                ("client_id", ak.as_str()),
                ("client_secret", sk.as_str()),
            ])
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "BaiduYiyan OAuth token request failed: {}. {GUIDANCE}",
                    error.without_url()
                )
            })?;
        let status = response.status();
        let body: Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "BaiduYiyan OAuth token",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "BaiduYiyan OAuth response could not be read as JSON: {error}. {GUIDANCE}"
            )
        })?;
        if !status.is_success() {
            anyhow::bail!("BaiduYiyan OAuth token request returned HTTP {status}. {GUIDANCE}");
        }
        Self::parse_baidu_token(&body)
    }

    /// BaiduYiyan/Wenxin Workshop embeddings (upstream BaiduYiyanEmbed via the
    /// qianfan SDK): AK/SK OAuth token exchange or plain access token, then
    /// POST /rpc/2.0/ai_custom/v1/wenxinworkshop/embeddings/{model}?access_token=...
    /// with {"input": [...]} in batches of 16 and data[].embedding responses.
    async fn embed_baidu(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        let root = Self::baidu_embed_root(&self.api_base);
        let token = self.baidu_access_token(&root).await?;
        let url = format!(
            "{root}/rpc/2.0/ai_custom/v1/wenxinworkshop/embeddings/{}",
            self.model
        );
        let mut vectors = Vec::with_capacity(texts.len());
        for batch in texts.chunks(16) {
            let request = serde_json::json!({"input": batch});
            let response = self
                .client
                .post(&url)
                .query(&[("access_token", token.as_str())])
                .json(&request)
                .send()
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "BaiduYiyan embedding request failed: {}. {GUIDANCE}",
                        error.without_url()
                    )
                })?;
            let status = response.status();
            let body: Value = crate::common::cmd_timeout::read_json_limited(
                response,
                crate::common::cmd_timeout::body_limit_bytes(),
                "BaiduYiyan embedding API",
            )
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "BaiduYiyan embedding response could not be read as JSON: {error}. {GUIDANCE}"
                )
            })?;
            let api_error = body
                .get("error_code")
                .and_then(Value::as_i64)
                .filter(|code| *code != 0);
            if api_error.is_some() || !status.is_success() {
                let message = body
                    .get("error_msg")
                    .and_then(Value::as_str)
                    .or_else(|| body.get("message").and_then(Value::as_str))
                    .unwrap_or("unknown error");
                let code = api_error
                    .map(|value| value.to_string())
                    .unwrap_or_else(|| "none".into());
                anyhow::bail!(
                    "BaiduYiyan embedding API returned HTTP {status} (error_code {code}): {message}. {GUIDANCE}"
                );
            }
            vectors.extend(
                parse_baidu_embeddings(&body, batch.len())
                    .map_err(|error| anyhow::anyhow!("{error}. {GUIDANCE}"))?,
            );
        }
        Ok(vectors)
    }

    /// VolcEngine/Doubao embeddings (upstream VolcEngineEmbed): the Ark
    /// multimodal endpoint accepts one text item per request at
    /// {base}/embeddings/multimodal; the key is either a JSON object with
    /// ark_api_key or a plain API key.
    async fn embed_volcengine(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        let url = volcengine_embed_url(&self.api_base);
        let key = volcengine_api_key(&self.api_key);
        let mut ordered = Vec::with_capacity(texts.len());
        let mut dimension = None;
        for (index, text) in texts.iter().enumerate() {
            let request = serde_json::json!({
                "model": self.model.as_str(),
                "input": [{"type": "text", "text": text}],
            });
            let response = self
                .client
                .post(&url)
                .header("Content-Type", "application/json")
                .header("Authorization", format!("Bearer {key}"))
                .json(&request)
                .send()
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "VolcEngine embedding request for input {index} failed: {}. {GUIDANCE}",
                        error.without_url()
                    )
                })?;
            let status = response.status();
            let body: Value = crate::common::cmd_timeout::read_json_limited(
                response,
                crate::common::cmd_timeout::body_limit_bytes(),
                "VolcEngine embedding API",
            )
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "VolcEngine embedding API response could not be read as JSON (HTTP {status}): {error}. {GUIDANCE}"
                )
            })?;
            if !status.is_success() {
                let message = body
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .or_else(|| body.get("error").and_then(Value::as_str))
                    .or_else(|| body.get("message").and_then(Value::as_str))
                    .unwrap_or("Unknown error");
                anyhow::bail!("VolcEngine embedding API error ({status}): {message}. {GUIDANCE}");
            }
            let vector = parse_volcengine_embedding(&body)
                .map_err(|error| anyhow::anyhow!("{error}. {GUIDANCE}"))?;
            if vector.len() != *dimension.get_or_insert(vector.len()) {
                anyhow::bail!(
                    "VolcEngine embedding API returned inconsistent vector dimensions at input {index}. {GUIDANCE}"
                );
            }
            ordered.push(vector);
        }
        Ok(ordered)
    }

    pub fn new(api_base: &str, api_key: &str, model: &str) -> Self {
        Self {
            // Model calls get a short, explicit timeout instead of the process-wide
            // command budget: a stalled embedding server must not hold a request (and
            // its buffer) for two hours.
            client: crate::common::cmd_timeout::model_client_for(api_base),
            api_base: api_base.trim_end_matches('/').to_string(),
            api_key: api_key.to_string(),
            model: crate::model_meta::strip_model_instance_suffix(model).to_string(),
            provider: None,
            mistral_retry_base_delay: MISTRAL_RETRY_BASE_DELAY,
        }
    }

    /// Name the RAGFlow provider so provider-native embedding protocols can be
    /// selected even when the base URL was normalized (e.g. Ollama `/v1`).
    pub fn with_provider(mut self, provider: &str) -> Self {
        let provider = provider.trim();
        self.provider = (!provider.is_empty()).then(|| provider.to_string());
        self
    }
}

/// Normalize one `embedding` field into a flat `Vec<f32>`.
///
/// The standard OpenAI shape is a flat array `[f32, ...]`; llama.cpp's bare
/// `/embeddings` endpoint wraps each vector in a one-element outer array
/// (`[[f32, ...]]`) for backwards compatibility with its old Python client.
fn flatten_embedding(value: &Value) -> Option<Vec<f32>> {
    let outer = value.as_array()?;
    let values = if outer.len() == 1 && outer[0].is_array() {
        outer[0].as_array()?
    } else {
        outer
    };
    if values.is_empty() {
        return None;
    }
    values
        .iter()
        .map(|value| {
            let number = value.as_f64()? as f32;
            number.is_finite().then_some(number)
        })
        .collect()
}

fn parse_embeddings(body: &Value, count: usize) -> Result<Vec<Vec<f32>>> {
    use anyhow::{Context, bail};
    let items = body
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| body.as_array())
        .context("Embedding API response has unexpected shape")?;
    if items.len() != count {
        bail!(
            "Embedding API returned {} items for {count} texts",
            items.len()
        );
    }
    // Positional mode is only unambiguous when every item omits its index.
    let indexed = items.iter().any(|item| item.get("index").is_some());
    let mut ordered = vec![Vec::new(); count];
    let mut dimension = None;
    for (position, item) in items.iter().enumerate() {
        let index = if indexed {
            item.get("index")
                .and_then(Value::as_u64)
                .and_then(|index| usize::try_from(index).ok())
                .with_context(|| {
                    format!("Embedding API item {position} has a missing or invalid index")
                })?
        } else {
            position
        };
        let slot = ordered
            .get_mut(index)
            .with_context(|| format!("Embedding API index {index} is out of range"))?;
        if !slot.is_empty() {
            bail!("Embedding API returned duplicate index {index}");
        }
        let vector = item
            .get("embedding")
            .and_then(flatten_embedding)
            .with_context(|| {
                format!("Embedding API item {position} has an invalid or empty vector")
            })?;
        if vector.len() != *dimension.get_or_insert(vector.len()) {
            bail!("Embedding API returned inconsistent vector dimensions at item {position}");
        }
        *slot = vector;
    }
    Ok(ordered)
}

/// Cohere's native `/v2/embed` endpoint returns
/// `{"embeddings": {"float": [[f32, ...], ...]}}`.
pub(crate) fn cohere_endpoint(api_base: &str) -> String {
    if api_base.ends_with("/embed") {
        return api_base.to_string();
    }
    let origin = match api_base.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split('/').next().unwrap_or(rest);
            format!("{scheme}://{host}")
        }
        None => "https://api.cohere.com".to_string(),
    };
    format!("{origin}/v2/embed")
}

pub(crate) fn is_cohere_embed_base(api_base: &str) -> bool {
    let lower = api_base.to_ascii_lowercase();
    lower.contains("cohere.com") || lower.ends_with("/v2/embed")
}

fn parse_cohere_embeddings(body: &Value, count: usize) -> Result<Vec<Vec<f32>>> {
    use anyhow::{Context, bail};
    let items = body
        .pointer("/embeddings/float")
        .and_then(Value::as_array)
        .context("Cohere embedding response is missing embeddings.float")?;
    if items.len() != count {
        bail!(
            "Cohere embedding API returned {} items for {count} texts",
            items.len()
        );
    }
    let mut dimension = None;
    let mut ordered = Vec::with_capacity(count);
    for (position, item) in items.iter().enumerate() {
        let vector = flatten_embedding(item).with_context(|| {
            format!("Cohere embedding item {position} has an invalid or empty vector")
        })?;
        if vector.len() != *dimension.get_or_insert(vector.len()) {
            bail!(
                "Cohere embedding API returned inconsistent vector dimensions at item {position}"
            );
        }
        ordered.push(vector);
    }
    Ok(ordered)
}

/// Jina v3/v4 task names: passages/documents vs queries.
fn jina_task_for(query: bool) -> &'static str {
    if query {
        "retrieval.query"
    } else {
        "retrieval.passage"
    }
}

/// Jina AI hosts use the native multimodal `/embeddings` request shape and
/// return multi-vector `embeddings` for v4 models.
fn is_jina_embed_base(api_base: &str) -> bool {
    api_base.to_ascii_lowercase().contains("jina.ai")
}

#[derive(Serialize)]
struct JinaInput {
    text: String,
}

#[derive(Serialize)]
struct JinaEmbedRequest {
    model: String,
    input: Vec<JinaInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    truncate: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    return_multivector: Option<bool>,
}

/// Jina `/embeddings` response: `data[].embedding` for v2/v3 and
/// `data[].embeddings` (token vectors, mean-pooled like upstream) for v4.
fn parse_jina_embeddings(
    body: &Value,
    expected: usize,
    multivector: bool,
) -> Result<Vec<Vec<f32>>> {
    use anyhow::{Context, bail};
    let items = body
        .get("data")
        .and_then(Value::as_array)
        .context("Jina embedding response is missing the data array")?;
    if items.len() != expected {
        bail!(
            "Jina embedding API returned {} items for {expected} texts",
            items.len()
        );
    }
    let mut ordered = Vec::with_capacity(expected);
    let mut dimension = None;
    for (position, item) in items.iter().enumerate() {
        let vector = if multivector {
            let rows = item
                .get("embeddings")
                .and_then(Value::as_array)
                .with_context(|| {
                    format!("Jina embedding item {position} has no multivector embeddings")
                })?;
            let mut sum: Vec<f32> = Vec::new();
            for row in rows {
                let vector = flatten_embedding(row).with_context(|| {
                    format!("Jina embedding item {position} has an invalid token vector")
                })?;
                if sum.is_empty() {
                    sum = vec![0.0; vector.len()];
                }
                if sum.len() != vector.len() {
                    bail!(
                        "Jina embedding item {position} returned inconsistent token vector dimensions"
                    );
                }
                for (slot, value) in sum.iter_mut().zip(vector.iter()) {
                    *slot += value;
                }
            }
            if sum.is_empty() {
                bail!("Jina embedding item {position} returned an empty multivector");
            }
            let count = rows.len() as f32;
            for slot in &mut sum {
                *slot /= count;
            }
            sum
        } else {
            item.get("embedding")
                .and_then(flatten_embedding)
                .with_context(|| {
                    format!("Jina embedding item {position} has an invalid or empty vector")
                })?
        };
        if vector.len() != *dimension.get_or_insert(vector.len()) {
            bail!("Jina embedding API returned inconsistent vector dimensions at item {position}");
        }
        ordered.push(vector);
    }
    Ok(ordered)
}

/// Lowercased host for a configured API base (scheme optional), when it parses.
fn api_base_host(api_base: &str) -> Option<String> {
    let trimmed = api_base.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    };
    reqwest::Url::parse(&candidate)
        .ok()
        .and_then(|url| url.host_str().map(|host| host.to_ascii_lowercase()))
}

fn host_matches(api_base: &str, domain: &str) -> bool {
    api_base_host(api_base).is_some_and(|host| {
        host == domain.to_ascii_lowercase()
            || host.ends_with(&format!(".{}", domain.to_ascii_lowercase()))
    })
}

fn is_volcengine_embed_base(api_base: &str) -> bool {
    host_matches(api_base, "volces.com")
}

/// Approximate tiktoken truncation for embedding inputs (upstream
/// `common.token_utils.truncate`): binary-search the longest character prefix
/// whose token count fits the budget.
pub(crate) fn truncate_embedding_tokens(input: &str, max_tokens: usize) -> String {
    if crate::chunk::tokenizer::token_count(input) <= max_tokens {
        return input.to_string();
    }
    if max_tokens == 0 {
        return String::new();
    }
    let mut low = 0usize;
    let mut high = input.chars().count();
    while low < high {
        let mid = (low + high).div_ceil(2);
        let prefix: String = input.chars().take(mid).collect();
        if crate::chunk::tokenizer::token_count(&prefix) <= max_tokens {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    input.chars().take(low).collect()
}

fn is_zhipu_embed_base(api_base: &str) -> bool {
    host_matches(api_base, "bigmodel.cn")
}

fn is_gemini_embed_base(api_base: &str) -> bool {
    host_matches(api_base, "generativelanguage.googleapis.com")
}

fn is_mistral_embed_base(api_base: &str) -> bool {
    host_matches(api_base, "mistral.ai")
}

/// Native Gemini REST root for embeddings. The provider preset and legacy
/// saved instances carry the OpenAI-compatible `/v1beta/openai` base; native
/// calls strip `/openai`, keep an explicit API version, and default to
/// `/v1beta` for a bare host (upstream google-genai's Gemini Developer API).
fn gemini_native_api_root(api_base: &str) -> String {
    let trimmed = api_base.trim().trim_end_matches('/');
    let stripped = match trimmed.len().checked_sub("/openai".len()) {
        Some(index) if trimmed[index..].eq_ignore_ascii_case("/openai") => {
            trimmed[..index].trim_end_matches('/')
        }
        _ => trimmed,
    };
    if stripped.is_empty() {
        return "https://generativelanguage.googleapis.com/v1beta".to_string();
    }
    let has_version = reqwest::Url::parse(stripped).is_ok_and(|url| {
        url.path().split('/').any(|segment| {
            let mut chars = segment.chars();
            matches!(chars.next(), Some('v')) && chars.next().is_some_and(|c| c.is_ascii_digit())
        })
    });
    if has_version {
        stripped.to_string()
    } else {
        format!("{stripped}/v1beta")
    }
}

/// One Google embedding payload: `{"values": [...]}` (native REST) or
/// `{"embedding": [...]}` / `{"embedding": {"values": [...]}}` (SDK field
/// names accepted upstream by `GeminiEmbed._parse_embedding_vector`).
fn gemini_embedding_values(item: &Value) -> Option<Vec<f32>> {
    let direct = item.get("values").or_else(|| item.get("embedding"))?;
    if direct.is_array() {
        return flatten_embedding(direct);
    }
    let nested = direct.get("values").or_else(|| direct.get("embedding"))?;
    flatten_embedding(nested)
}

/// Native Gemini embeddings response: `{"embeddings": [{"values": [...]}]}`,
/// plus the single-embedding object shape accepted upstream.
fn parse_gemini_embeddings(body: &Value, count: usize) -> Result<Vec<Vec<f32>>> {
    use anyhow::{Context, bail};
    let items: Vec<&Value> = match body.get("embeddings") {
        Some(Value::Array(items)) => items.iter().collect(),
        Some(Value::Object(_)) => vec![body.get("embeddings").unwrap()],
        _ if body.get("values").is_some() || body.get("embedding").is_some() => vec![body],
        _ => bail!("Gemini embedding response is missing the embeddings array"),
    };
    if items.len() != count {
        bail!(
            "Gemini embedding API returned {} items for {count} texts",
            items.len()
        );
    }
    let mut dimension = None;
    let mut ordered = Vec::with_capacity(count);
    for (position, item) in items.iter().enumerate() {
        let vector = gemini_embedding_values(item).with_context(|| {
            format!("Gemini embedding item {position} has an invalid or empty vector")
        })?;
        if vector.len() != *dimension.get_or_insert(vector.len()) {
            bail!("Gemini embedding API returned inconsistent vector dimensions at item {position}");
        }
        ordered.push(vector);
    }
    Ok(ordered)
}

fn is_dashscope_embed_base(api_base: &str) -> bool {
    host_matches(api_base, "dashscope.aliyuncs.com")
        || host_matches(api_base, "dashscope-intl.aliyuncs.com")
}

fn is_baidu_embed_base(api_base: &str) -> bool {
    host_matches(api_base, "qianfan.baidubce.com")
        || host_matches(api_base, "aip.baidubce.com")
        || api_base.to_ascii_lowercase().contains("wenxinworkshop")
}

fn is_perplexity_embed_base(api_base: &str, provider: Option<&str>) -> bool {
    provider.is_some_and(|name| name.eq_ignore_ascii_case("Perplexity"))
        || host_matches(api_base, "perplexity.ai")
}

fn is_nvidia_embed_base(api_base: &str, provider: Option<&str>) -> bool {
    provider.is_some_and(|name| name.eq_ignore_ascii_case("NVIDIA"))
        || host_matches(api_base, "nvidia.com")
}

fn is_aimlapi_embed_base(api_base: &str, provider: Option<&str>) -> bool {
    provider.is_some_and(|name| name.eq_ignore_ascii_case("aimlapi.com"))
        || host_matches(api_base, "aimlapi.com")
}

fn is_openrouter_embed_base(api_base: &str, provider: Option<&str>) -> bool {
    provider.is_some_and(|name| name.to_ascii_lowercase().contains("openrouter"))
        || api_base.to_ascii_lowercase().contains("openrouter")
}

/// OpenRouter stores `{api_key, provider_order}` as a JSON credential object
/// (upstream `OpenRouterEmbed`): the bearer token comes from `api_key` and a
/// non-empty `provider_order` becomes `provider: {order, allow_fallbacks:
/// false}` alongside `drop_params: true`.
fn openrouter_embed_credentials(
    api_base: &str,
    provider: Option<&str>,
    api_key: &str,
) -> (String, Option<Vec<String>>) {
    if !is_openrouter_embed_base(api_base, provider) {
        return (api_key.to_string(), None);
    }
    let Ok(Value::Object(object)) = serde_json::from_str::<Value>(api_key.trim()) else {
        return (api_key.to_string(), None);
    };
    let token = object
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| api_key.to_string());
    let order = match object.get("provider_order") {
        Some(Value::String(text)) => text
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    };
    let order = (!order.is_empty()).then_some(order);
    (token, order)
}

/// Perplexity endpoint path: upstream always targets `{base}/v1/embeddings`
/// (or `/v1/contextualizedembeddings`), while tolerating a base that already
/// carries `/v1` or the full endpoint path.
fn perplexity_endpoint(api_base: &str, contextualized: bool) -> String {
    let base = api_base.trim().trim_end_matches('/');
    let base = if base.is_empty() {
        "https://api.perplexity.ai"
    } else {
        base
    };
    let path = if contextualized {
        "contextualizedembeddings"
    } else {
        "embeddings"
    };
    if base.ends_with(&format!("/{path}")) {
        return base.to_string();
    }
    if base.ends_with("/v1") {
        format!("{base}/{path}")
    } else {
        format!("{base}/v1/{path}")
    }
}

fn decode_base64_int8(encoded: &str) -> Result<Vec<f32>> {
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .map_err(|error| {
            anyhow::anyhow!("Invalid Perplexity base64_int8 embedding: {error}. {GUIDANCE}")
        })?;
    Ok(bytes.into_iter().map(|byte| (byte as i8) as f32).collect())
}

fn parse_perplexity_embeddings(body: &Value, count: usize) -> Result<Vec<Vec<f32>>> {
    use anyhow::{Context, bail};
    let items = body
        .get("data")
        .and_then(Value::as_array)
        .context("Perplexity embedding response is missing the data array")?;
    if items.len() != count {
        bail!("Perplexity embedding API returned {} items for {count} texts", items.len());
    }
    let indexed = items.iter().any(|item| item.get("index").is_some());
    let mut ordered = vec![Vec::new(); count];
    let mut dimension: Option<usize> = None;
    for (position, item) in items.iter().enumerate() {
        let index = if indexed {
            item.get("index")
                .and_then(Value::as_u64)
                .map(|value| value as usize)
                .ok_or_else(|| {
                    anyhow::anyhow!("Perplexity embedding item {position} has a missing or invalid index")
                })?
        } else {
            position
        };
        if index >= count {
            bail!("Perplexity embedding index {index} is out of range");
        }
        if !ordered[index].is_empty() {
            bail!("Perplexity embedding response has duplicate index {index}");
        }
        let encoded = item
            .get("embedding")
            .and_then(Value::as_str)
            .with_context(|| format!("Perplexity embedding item {position} has no base64 string"))?;
        let vector = decode_base64_int8(encoded)?;
        if vector.is_empty() {
            bail!("Perplexity embedding item {position} has an empty vector");
        }
        if vector.len() != *dimension.get_or_insert(vector.len()) {
            bail!("Perplexity embedding API returned inconsistent vector dimensions at item {position}");
        }
        ordered[index] = vector;
    }
    if ordered.iter().any(Vec::is_empty) {
        bail!("Perplexity embedding response is missing one or more entries");
    }
    Ok(ordered)
}

fn parse_perplexity_contextualized_embeddings(
    body: &Value,
    count: usize,
) -> Result<Vec<Vec<f32>>> {
    use anyhow::{Context, bail};
    let documents = body
        .get("data")
        .and_then(Value::as_array)
        .context("Perplexity contextualized embedding response is missing the data array")?;
    if documents.len() != count {
        bail!(
            "Perplexity contextualized embedding API returned {} documents for {count} texts",
            documents.len()
        );
    }
    let indexed = documents.iter().any(|doc| doc.get("index").is_some());
    let mut ordered: Vec<Option<&Value>> = vec![None; count];
    for (position, doc) in documents.iter().enumerate() {
        let index = if indexed {
            doc.get("index")
                .and_then(Value::as_u64)
                .map(|value| value as usize)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "Perplexity contextualized embedding item {position} has a missing or invalid index"
                    )
                })?
        } else {
            position
        };
        if index >= count {
            bail!("Perplexity contextualized embedding index {index} is out of range");
        }
        if ordered[index].is_some() {
            bail!("Perplexity contextualized embedding response has duplicate index {index}");
        }
        ordered[index] = Some(doc);
    }
    let mut vectors = Vec::with_capacity(count);
    let mut dimension: Option<usize> = None;
    for (position, doc) in ordered.into_iter().enumerate() {
        let doc = doc.with_context(|| {
            format!("Perplexity contextualized embedding response is missing document {position}")
        })?;
        let chunks = doc
            .get("data")
            .and_then(Value::as_array)
            .with_context(|| {
                format!("Perplexity contextualized embedding document {position} is missing data")
            })?;
        if chunks.len() != 1 {
            bail!(
                "Perplexity contextualized embedding document {position} returned {} chunk embeddings for 1 chunk",
                chunks.len()
            );
        }
        let encoded = chunks[0]
            .get("embedding")
            .and_then(Value::as_str)
            .with_context(|| {
                format!("Perplexity contextualized embedding document {position} has no base64 string")
            })?;
        let vector = decode_base64_int8(encoded)?;
        if vector.is_empty() {
            bail!("Perplexity contextualized embedding document {position} has an empty vector");
        }
        if vector.len() != *dimension.get_or_insert(vector.len()) {
            bail!(
                "Perplexity contextualized embedding API returned inconsistent vector dimensions at document {position}"
            );
        }
        vectors.push(vector);
    }
    Ok(vectors)
}

/// Normalize an NVIDIA API base like upstream `append_api_path(ensure_v1(base),
/// "embeddings")`: add `/v1` only when no path segment starts with `v<digit>`,
/// then append `/embeddings` exactly once.
fn ensure_versioned_embeddings_endpoint(api_base: &str) -> String {
    let base = api_base.trim().trim_end_matches('/');
    let Ok(mut url) = reqwest::Url::parse(base) else {
        return if base.ends_with("/embeddings") {
            base.to_string()
        } else {
            format!("{base}/embeddings")
        };
    };
    let mut path = url.path().trim_end_matches('/').to_string();
    let has_version = path.split('/').any(|segment| {
        let mut chars = segment.chars();
        matches!(chars.next(), Some('v')) && chars.next().is_some_and(|c| c.is_ascii_digit())
    });
    if !has_version {
        path.push_str("/v1");
    }
    if !path.ends_with("/embeddings") {
        path.push_str("/embeddings");
    }
    url.set_path(&path);
    url.to_string().trim_end_matches('/').to_string()
}

/// Voyage AI hosts expect `input_type` on `/v1/embeddings`.
fn is_voyage_embed_base(api_base: &str) -> bool {
    api_base.to_ascii_lowercase().contains("voyageai.com")
}

/// True for Replicate provider instances or the default Replicate base.
fn is_replicate_embed_base(api_base: &str, provider: Option<&str>) -> bool {
    provider.is_some_and(|name| name.eq_ignore_ascii_case("Replicate"))
        || api_base.to_ascii_lowercase().contains("api.replicate.com")
}

fn parse_replicate_embedding_output(output: &Value) -> Result<Vec<Vec<f32>>> {
    use anyhow::bail;
    let Some(items) = output.as_array() else {
        bail!("Replicate embedding output is not an array. {GUIDANCE}");
    };
    let mut vectors = Vec::with_capacity(items.len());
    let mut dimension: Option<usize> = None;
    for item in items {
        let Some(values) = item.as_array() else {
            bail!("Replicate embedding item is not an array of numbers. {GUIDANCE}");
        };
        let mut vector = Vec::with_capacity(values.len());
        for value in values {
            let Some(number) = value.as_f64() else {
                bail!("Replicate embedding vector contains a non-numeric value. {GUIDANCE}");
            };
            let number = number as f32;
            if !number.is_finite() {
                bail!("Replicate embedding vector contains a non-finite value. {GUIDANCE}");
            }
            vector.push(number);
        }
        if vector.is_empty() {
            bail!("Replicate embedding API returned an empty vector. {GUIDANCE}");
        }
        match dimension {
            Some(expected) if expected != vector.len() => {
                bail!("Replicate embedding API returned inconsistent vector dimensions. {GUIDANCE}")
            }
            None => dimension = Some(vector.len()),
            _ => {}
        }
        vectors.push(vector);
    }
    Ok(vectors)
}

/// Append `/embeddings` unless the configured base URL already points at the
/// embeddings endpoint (upstream provider bases often include it).
fn embeddings_endpoint(api_base: &str) -> String {
    embeddings_endpoint_for(None, api_base)
}

/// Build the embeddings URL like upstream's OpenAI-compatible classes:
/// Gemini bases move onto `/v1beta/openai`, a base already ending in
/// `/embeddings` is kept as-is, and `ensure_v1` applies to known providers or
/// remote bases (local bases without a provider hint keep the bare
/// `/embeddings` path used by llama.cpp and existing local deployments).
fn embeddings_endpoint_for(provider: Option<&str>, api_base: &str) -> String {
    let normalized = crate::url_utils::normalize_gemini_openai_base(api_base.trim().trim_end_matches('/'));
    if normalized.ends_with("/embeddings") {
        return normalized;
    }
    // Upstream NewAPIEmbed hands the configured base straight to the OpenAI
    // client without ensure_v1: a bare-root base posts to {base}/embeddings
    // instead of {base}/v1/embeddings.
    if provider.is_some_and(|name| crate::providers::normalize_provider_name(name) == "newapi") {
        return format!("{}/embeddings", normalized.trim_end_matches('/'));
    }
    let ensure_version = provider.is_some()
        || !crate::common::cmd_timeout::is_local_model_endpoint(&normalized);
    let base = if ensure_version {
        crate::url_utils::ensure_v1(&normalized)
    } else {
        normalized
    };
    if base.ends_with("/embeddings") {
        base
    } else {
        format!("{base}/embeddings")
    }
}

/// HuggingFace TEI `/embed` response: an array of vectors (or, for a single
/// input, one flat vector).
fn parse_tei_embeddings(body: &Value, count: usize) -> Result<Vec<Vec<f32>>> {
    use anyhow::{Context, bail};
    let items = body
        .as_array()
        .context("TEI embedding response is not a JSON array")?;
    if count == 1 && items.first().is_some_and(Value::is_number) {
        let vector =
            flatten_embedding(body).context("TEI embedding response has an invalid vector")?;
        return Ok(vec![vector]);
    }
    if items.len() != count {
        bail!(
            "TEI embedding API returned {} items for {count} texts",
            items.len()
        );
    }
    let mut dimension = None;
    let mut ordered = Vec::with_capacity(count);
    for (position, item) in items.iter().enumerate() {
        let vector = flatten_embedding(item).with_context(|| {
            format!("TEI embedding item {position} has an invalid or empty vector")
        })?;
        if vector.len() != *dimension.get_or_insert(vector.len()) {
            bail!("TEI embedding API returned inconsistent vector dimensions at item {position}");
        }
        ordered.push(vector);
    }
    Ok(ordered)
}

#[derive(Serialize)]
struct TeiEmbedRequest {
    inputs: Vec<String>,
}

#[derive(Serialize)]
struct CohereEmbedRequest {
    model: String,
    texts: Vec<String>,
    input_type: &'static str,
    embedding_types: Vec<&'static str>,
    truncate: &'static str,
}

/// Bedrock embedding key parsed from a Bedrock JSON provider key.
#[derive(Debug)]
struct BedrockEmbedKey {
    mode: String,
    region: String,
    access_key: Option<String>,
    secret_key: Option<String>,
    role_arn: Option<String>,
    bearer_token: Option<String>,
}

/// Detect and validate a Bedrock JSON key. `None` means the key is not
/// Bedrock-shaped and the OpenAI-compatible path applies.
fn bedrock_embed_key(api_key: &str) -> Option<Result<BedrockEmbedKey>> {
    let value: Value = serde_json::from_str(api_key.trim()).ok()?;
    let object = value.as_object()?;
    if !object.contains_key("auth_mode") && !object.contains_key("bedrock_region") {
        return None;
    }
    Some(parse_bedrock_embed_key(object))
}

fn parse_bedrock_embed_key(object: &serde_json::Map<String, Value>) -> Result<BedrockEmbedKey> {
    use anyhow::bail;
    let field = |name: &str| -> Option<String> {
        object
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let Some(mode) = field("auth_mode") else {
        bail!("Bedrock auth_mode must be provided in the key");
    };
    let Some(region) = field("bedrock_region") else {
        bail!("Bedrock region must be provided in the key");
    };
    if !crate::aws_sigv4::valid_region(&region) {
        bail!("Provided region_name '{region}' doesn't match a supported format.");
    }
    match mode.as_str() {
        "access_key_secret" => {
            let Some(access_key) = field("bedrock_ak") else {
                bail!("Bedrock access key must be provided in the key");
            };
            let Some(secret_key) = field("bedrock_sk") else {
                bail!("Bedrock secret key must be provided in the key");
            };
            Ok(BedrockEmbedKey {
                mode,
                region,
                access_key: Some(access_key),
                secret_key: Some(secret_key),
                role_arn: None,
                bearer_token: None,
            })
        }
        "iam_role" => {
            let Some(role_arn) = field("aws_role_arn") else {
                bail!("Bedrock aws_role_arn must be provided in the key");
            };
            Ok(BedrockEmbedKey {
                mode,
                region,
                access_key: None,
                secret_key: None,
                role_arn: Some(role_arn),
                bearer_token: None,
            })
        }
        "assume_role" => Ok(BedrockEmbedKey {
            mode,
            region,
            access_key: None,
            secret_key: None,
            role_arn: None,
            bearer_token: None,
        }),
        "bedrock_api_key" => {
            let Some(token) = field("bedrock_api_key") else {
                bail!("Bedrock API key must be provided");
            };
            Ok(BedrockEmbedKey {
                mode,
                region,
                access_key: None,
                secret_key: None,
                role_arn: None,
                bearer_token: Some(token),
            })
        }
        other => bail!("Unsupported Bedrock auth_mode: {other}"),
    }
}

#[async_trait::async_trait]
impl Embedder for OpenAIEmbedder {
    fn batch_size(&self) -> usize {
        if self.uses_mistral_embed() || self.uses_gemini_native_embed() || self.uses_vertex_embed()
        {
            super::embedding_batch_size_for(16)
        } else {
            super::embedding_batch_size()
        }
    }

    fn uses_local_embedding_limiter(&self) -> bool {
        crate::common::cmd_timeout::is_local_model_endpoint(&self.api_base)
    }

    async fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(key) = bedrock_embed_key(&self.api_key) {
            return self.embed_bedrock(texts, key?).await;
        }
        if self.uses_vertex_embed() {
            return super::vertex_embed::embed_texts(
                &self.client,
                &self.api_base,
                &self.api_key,
                &self.model,
                texts,
            )
            .await;
        }
        if let Some(provider) = self.provider.as_deref() {
            if provider.eq_ignore_ascii_case("Ollama") {
                return self.embed_ollama(texts).await;
            }
            if provider.eq_ignore_ascii_case("HuggingFace") && !self.api_base.ends_with("/embed") {
                let url = format!("{}/embed", self.api_base.trim_end_matches('/'));
                return self.embed_tei_at(&url, texts).await;
            }
        }
        if self.uses_volcengine_embed() {
            return self.embed_volcengine(texts).await;
        }
        if self.uses_dashscope_embed() {
            return self.embed_dashscope(texts, "document").await;
        }
        if Self::is_siliconflow_provider(self.provider.as_deref(), &self.api_base) {
            return self.embed_siliconflow(texts).await;
        }
        if self.uses_baidu_embed() {
            return self.embed_baidu(texts).await;
        }
        if self.uses_perplexity_embed() {
            return self.embed_perplexity(texts).await;
        }
        if is_replicate_embed_base(&self.api_base, self.provider.as_deref()) {
            return self.embed_replicate(texts).await;
        }
        if is_cohere_embed_base(&self.api_base) {
            return self.embed_cohere(texts).await;
        }
        if self.uses_nvidia_embed() {
            return self.embed_nvidia_with(texts, "passage").await;
        }
        if self.api_base.ends_with("/embed") {
            return self.embed_tei(texts).await;
        }
        if crate::azure_openai::is_azure_base(&self.api_base) {
            return self.embed_azure(texts).await;
        }
        if is_jina_embed_base(&self.api_base) {
            return self.embed_jina(texts).await;
        }
        if self.uses_mistral_embed() {
            return self.embed_mistral_with(texts, None).await;
        }
        if self.uses_gemini_native_embed() {
            return self.embed_gemini(texts).await;
        }
        self.embed_openai_with(
            texts,
            is_voyage_embed_base(&self.api_base).then_some("document"),
        )
        .await
    }

    async fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        if let Some(key) = bedrock_embed_key(&self.api_key) {
            let key = key?;
            let input_type = if self.model.starts_with("cohere.") {
                "search_query"
            } else {
                "search_document"
            };
            let mut vectors = self.embed_bedrock_with(&[text], key, input_type).await?;
            return Ok(vectors.drain(..).next().unwrap_or_default());
        }
        if self.uses_dashscope_embed() {
            let mut vectors = self.embed_dashscope(&[text], "query").await?;
            return Ok(vectors.drain(..).next().unwrap_or_default());
        }
        if Self::is_siliconflow_provider(self.provider.as_deref(), &self.api_base) {
            let mut vectors = self.embed_siliconflow(&[text]).await?;
            return Ok(vectors.drain(..).next().unwrap_or_default());
        }
        if self.uses_baidu_embed() {
            let mut vectors = self.embed_baidu(&[text]).await?;
            return Ok(vectors.drain(..).next().unwrap_or_default());
        }
        if self.uses_nvidia_embed() {
            let mut vectors = self.embed_nvidia_with(&[text], "query").await?;
            return Ok(vectors.drain(..).next().unwrap_or_default());
        }
        if is_cohere_embed_base(&self.api_base) {
            let mut vectors = self.embed_cohere_with(&[text], "search_query").await?;
            return Ok(vectors.drain(..).next().unwrap_or_default());
        }
        if is_voyage_embed_base(&self.api_base) {
            let mut vectors = self.embed_openai_with(&[text], Some("query")).await?;
            return Ok(vectors.drain(..).next().unwrap_or_default());
        }
        if is_jina_embed_base(&self.api_base) {
            let mut vectors = self.embed_jina_with(&[text], jina_task_for(true)).await?;
            return Ok(vectors.drain(..).next().unwrap_or_default());
        }
        let mut vectors = self.embed(&[text]).await?;
        Ok(vectors.drain(..).next().unwrap_or_default())
    }
}

impl OpenAIEmbedder {
    /// First retry delay for a failed Mistral attempt: exponential from the
    /// configured base, capped at four seconds.
    fn mistral_retry_delay(&self, failed_attempt: usize) -> std::time::Duration {
        let exponent = failed_attempt.saturating_sub(1).min(8) as u32;
        self.mistral_retry_base_delay
            .saturating_mul(1u32 << exponent)
            .min(MISTRAL_RETRY_MAX_DELAY)
    }

    /// Mistral embeddings (upstream `MistralEmbed`): inputs are truncated to
    /// 8192 tokens, sent in batches of 16, and each batch is retried up to five
    /// times on transient failures (transport errors, 408/429/5xx).
    async fn embed_mistral_with(
        &self,
        texts: &[&str],
        input_type: Option<&'static str>,
    ) -> Result<Vec<Vec<f32>>> {
        let batches = texts.len().div_ceil(MISTRAL_EMBED_BATCH_SIZE);
        let mut ordered = Vec::with_capacity(texts.len());
        for (index, batch) in texts.chunks(MISTRAL_EMBED_BATCH_SIZE).enumerate() {
            let mut attempt = 0usize;
            loop {
                attempt += 1;
                match self.embed_openai_once(batch, input_type).await {
                    Ok(vectors) => {
                        ordered.extend(vectors);
                        break;
                    }
                    Err(failure) => {
                        if !failure.retryable || attempt >= MISTRAL_EMBED_MAX_ATTEMPTS {
                            anyhow::bail!(
                                "MistralEmbed embedding request failed after {attempt} attempt(s) (batch {}/{batches}): {}",
                                index + 1,
                                failure.error
                            );
                        }
                        let delay = self.mistral_retry_delay(attempt);
                        tracing::warn!(
                            attempt,
                            max_attempts = MISTRAL_EMBED_MAX_ATTEMPTS,
                            delay_ms = delay.as_millis() as u64,
                            batch = index + 1,
                            batches,
                            "Mistral embedding request failed; retrying"
                        );
                        tokio::time::sleep(delay).await;
                    }
                }
            }
        }
        Ok(ordered)
    }

    /// Native Gemini embeddings (upstream `GeminiEmbed`): POST
    /// `{root}/models/{model}:batchEmbedContents` with `x-goog-api-key`, up to
    /// 16 inputs per request, 2048-token input truncation, and upstream's
    /// `EmbedContentConfig`: `taskType: RETRIEVAL_DOCUMENT` plus the fixed
    /// `title: "Embedding of single string"` for both documents and queries.
    async fn embed_gemini(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        let root = gemini_native_api_root(&self.api_base);
        let model = self
            .model
            .strip_prefix("models/")
            .unwrap_or(&self.model)
            .to_string();
        let url = format!("{root}/models/{model}:batchEmbedContents");
        let request_model = format!("models/{model}");
        let batches = texts.len().div_ceil(GEMINI_EMBED_BATCH_SIZE);
        let mut ordered = Vec::with_capacity(texts.len());
        for (index, batch) in texts.chunks(GEMINI_EMBED_BATCH_SIZE).enumerate() {
            let requests: Vec<Value> = batch
                .iter()
                .map(|text| {
                    serde_json::json!({
                        "model": request_model.as_str(),
                        "content": {"parts": [{"text": truncate_embedding_tokens(text, 2048)}]},
                        "taskType": "RETRIEVAL_DOCUMENT",
                        "title": "Embedding of single string",
                    })
                })
                .collect();
            let mut request = self
                .client
                .post(&url)
                .json(&serde_json::json!({"requests": requests}));
            if !self.api_key.trim().is_empty() {
                request = request.header("x-goog-api-key", self.api_key.trim());
            }
            let response = request.send().await.map_err(|error| {
                anyhow::anyhow!(
                    "Gemini embedding request for batch {}/{batches} failed: {}. {GUIDANCE}",
                    index + 1,
                    error.without_url()
                )
            })?;
            let status = response.status();
            let body: Value = crate::common::cmd_timeout::read_json_limited(
                response,
                crate::common::cmd_timeout::body_limit_bytes(),
                "Gemini embedding API",
            )
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Gemini embedding API response could not be read as JSON (HTTP {status}): {error}. {GUIDANCE}"
                )
            })?;
            if !status.is_success() {
                let message = body
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .or_else(|| body.get("message").and_then(Value::as_str))
                    .unwrap_or("Unknown error");
                anyhow::bail!("Gemini embedding API error ({status}): {message}. {GUIDANCE}");
            }
            ordered.extend(
                parse_gemini_embeddings(&body, batch.len())
                    .map_err(|error| anyhow::anyhow!("{error}. {GUIDANCE}"))?,
            );
        }
        Ok(ordered)
    }

    /// Shared OpenAI-compatible `/embeddings` request (MWS gateway, Voyage
    /// `input_type`, bounded response read and shape validation).
    async fn embed_openai_with(
        &self,
        texts: &[&str],
        input_type: Option<&'static str>,
    ) -> Result<Vec<Vec<f32>>> {
        self.embed_openai_once(texts, input_type)
            .await
            .map_err(|failure| failure.error)
    }

    /// One OpenAI-compatible `/embeddings` request. Failures carry whether a
    /// provider retry loop (Mistral) may repeat them: transport errors,
    /// 408/429 and 5xx are transient; configuration and payload errors are not.
    async fn embed_openai_once(
        &self,
        texts: &[&str],
        input_type: Option<&'static str>,
    ) -> std::result::Result<Vec<Vec<f32>>, EmbedAttemptError> {
        let fail = |error: anyhow::Error, retryable: bool| EmbedAttemptError { error, retryable };
        // An MWS project root routes through the provider's `/openai/v1` gateway.
        let url = crate::mws::mws_endpoint_if_project(&self.api_base, "openai/v1/embeddings")
            .unwrap_or_else(|| embeddings_endpoint_for(self.provider.as_deref(), &self.api_base));
        if crate::mws::mws_endpoint_if_project(&self.api_base, "openai/v1").is_some() {
            crate::mws::require_mws_token(Some(&self.api_key)).map_err(|error| fail(error, false))?;
        }
        let openrouter = is_openrouter_embed_base(&self.api_base, self.provider.as_deref());
        let (bearer, provider_order) = openrouter_embed_credentials(
            &self.api_base,
            self.provider.as_deref(),
            &self.api_key,
        );
        let truncate_limit = self.embed_truncate_limit();
        let input: Vec<String> = texts
            .iter()
            .map(|text| match truncate_limit {
                Some(max_tokens) => truncate_embedding_tokens(text, max_tokens),
                None => (*text).to_string(),
            })
            .collect();
        let user = if self.forwards_embed_user() {
            crate::llm::current_llm_user()
        } else {
            None
        };
        let req = EmbedRequest {
            model: self.embed_request_model(),
            input,
            encoding_format: self.sends_encoding_format().then_some("float"),
            input_type,
            drop_params: openrouter.then_some(true),
            provider: provider_order.map(|order| {
                serde_json::json!({"order": order, "allow_fallbacks": false})
            }),
            user,
        };

        let mut request = self
            .client
            .post(&url)
            .header("Authorization", format!("Bearer {bearer}"))
            .json(&req);
        if is_aimlapi_embed_base(&self.api_base, self.provider.as_deref()) {
            for (name, value) in crate::aimlapi::attribution_headers() {
                request = request.header(name, value);
            }
        }
        let resp = request
            .send()
            .await
            .map_err(|error| {
                fail(
                    anyhow::anyhow!(
                        "Embedding API request failed: {}. {GUIDANCE}",
                        error.without_url()
                    ),
                    true,
                )
            })?;

        if !resp.status().is_success() {
            let status = resp.status();
            let retryable = status.as_u16() == 408
                || status.as_u16() == 429
                || status.is_server_error();
            return Err(fail(
                anyhow::anyhow!("Embedding API returned HTTP {status}. {GUIDANCE}"),
                retryable,
            ));
        }

        // Bounded read: the endpoint decides how much it sends, the limit decides how
        // much this process ever holds.
        let body: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
            resp,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Embedding API",
        )
        .await
        .map_err(|error| {
            fail(
                anyhow::anyhow!(
                    "Embedding API response could not be read as JSON: {error}. {GUIDANCE}"
                ),
                false,
            )
        })?;
        parse_embeddings(&body, texts.len())
            .map_err(|error| fail(anyhow::anyhow!("{error}. {GUIDANCE}"), false))
    }
}

/// One failed embedding request plus whether retrying it can help.
struct EmbedAttemptError {
    error: anyhow::Error,
    retryable: bool,
}

/// Parse RAGFlow's `OLLAMA_KEEP_ALIVE` (default -1 = keep models loaded,
/// matching upstream `OllamaEmbed`/`OllamaCV`'s `int(os.environ.get(...))`).
fn parse_ollama_keep_alive(value: Option<&str>) -> Result<i64> {
    match value.map(str::trim).filter(|text| !text.is_empty()) {
        None => Ok(-1),
        Some(text) => text.parse::<i64>().map_err(|error| {
            anyhow::anyhow!(
                "Invalid OLLAMA_KEEP_ALIVE {text:?}: {error}. Expected an integer number of seconds or -1 to keep the model loaded."
            )
        }),
    }
}

fn ollama_keep_alive() -> Result<i64> {
    let value = std::env::var("OLLAMA_KEEP_ALIVE").ok();
    parse_ollama_keep_alive(value.as_deref())
}

#[derive(Serialize)]
struct DashScopeEmbedRequest {
    model: String,
    input: DashScopeEmbedInput,
    parameters: DashScopeEmbedParameters,
}

#[derive(Serialize)]
struct DashScopeEmbedInput {
    texts: Vec<String>,
}

#[derive(Serialize)]
struct DashScopeEmbedParameters {
    text_type: &'static str,
}

#[derive(Serialize)]
struct SiliconFlowEmbedRequest {
    model: String,
    input: Vec<String>,
    encoding_format: &'static str,
}

/// Ark multimodal embeddings endpoint: configured base is `.../api/v3`, so the
/// path is appended once (a full endpoint is preserved).
fn volcengine_embed_url(api_base: &str) -> String {
    let base = api_base.trim().trim_end_matches('/');
    if base.is_empty() {
        return "https://ark.cn-beijing.volces.com/api/v3/embeddings/multimodal".to_string();
    }
    if base.ends_with("/embeddings/multimodal") {
        return base.to_string();
    }
    format!("{base}/embeddings/multimodal")
}

/// VolcEngine credentials: JSON object with `ark_api_key` or a plain key.
fn volcengine_api_key(api_key: &str) -> String {
    let trimmed = api_key.trim();
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(object)) => object
            .get("ark_api_key")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string(),
        _ => trimmed.to_string(),
    }
}

/// Parse VolcEngine `data` (list or object) into its single embedding vector.
fn parse_volcengine_embedding(body: &Value) -> Result<Vec<f32>> {
    use anyhow::{Context, bail};
    let data = body
        .get("data")
        .context("VolcEngine embedding response is missing data")?;
    let item = match data {
        Value::Array(items) => items
            .first()
            .context("VolcEngine embedding response has empty data")?,
        Value::Object(_) => data,
        _ => bail!("VolcEngine embedding response data has an unexpected type"),
    };
    let embedding = item
        .get("embedding")
        .context("VolcEngine embedding response item is missing embedding")?;
    flatten_embedding(embedding)
        .context("VolcEngine embedding response has an invalid or empty vector")
}

/// Parse DashScope output.embeddings into vectors ordered by text_index.
fn parse_dashscope_embeddings(body: &Value, count: usize) -> Result<Vec<Vec<f32>>> {
    use anyhow::bail;
    let items = body
        .pointer("/output/embeddings")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            anyhow::anyhow!("DashScope embedding response is missing output.embeddings")
        })?;
    if items.len() != count {
        bail!(
            "DashScope embedding API returned {} items for {count} texts",
            items.len()
        );
    }
    let mut ordered = vec![Vec::new(); count];
    let mut dimension = None;
    for (position, item) in items.iter().enumerate() {
        let index = item
            .get("text_index")
            .and_then(Value::as_u64)
            .map(|value| value as usize)
            .unwrap_or(position);
        if index >= count {
            bail!("DashScope embedding item has an out-of-range text_index {index}");
        }
        let Some(values) = item.get("embedding").and_then(Value::as_array) else {
            bail!("DashScope embedding item {position} has an invalid embedding");
        };
        let mut vector = Vec::with_capacity(values.len());
        for value in values {
            let Some(number) = value.as_f64() else {
                bail!("DashScope embedding item {position} has a non-numeric value");
            };
            vector.push(number as f32);
        }
        if vector.is_empty() {
            bail!("DashScope embedding item {position} has an empty vector");
        }
        if let Some(expected) = dimension {
            if vector.len() != expected {
                bail!(
                    "DashScope embedding API returned inconsistent vector dimensions at item {position}"
                );
            }
        } else {
            dimension = Some(vector.len());
        }
        if !ordered[index].is_empty() {
            bail!("DashScope embedding response has duplicate text_index {index}");
        }
        ordered[index] = vector;
    }
    if ordered.iter().any(Vec::is_empty) {
        bail!("DashScope embedding response is missing one or more text_index entries");
    }
    Ok(ordered)
}

/// Parse BaiduYiyan data[].embedding vectors, ordering by optional index.
fn parse_baidu_embeddings(body: &Value, count: usize) -> Result<Vec<Vec<f32>>> {
    use anyhow::bail;
    let items = body
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("BaiduYiyan embedding response is missing data"))?;
    if items.len() != count {
        bail!(
            "BaiduYiyan embedding API returned {} items for {count} texts",
            items.len()
        );
    }
    let indexed = items.iter().any(|item| item.get("index").is_some());
    let mut ordered = vec![Vec::new(); count];
    let mut dimension = None;
    for (position, item) in items.iter().enumerate() {
        let index = if indexed {
            item.get("index")
                .and_then(Value::as_u64)
                .map(|value| value as usize)
                .ok_or_else(|| {
                    anyhow::anyhow!("BaiduYiyan embedding item {position} has an invalid index")
                })?
        } else {
            position
        };
        if index >= count {
            bail!("BaiduYiyan embedding item has an out-of-range index {index}");
        }
        let Some(values) = item.get("embedding").and_then(Value::as_array) else {
            bail!("BaiduYiyan embedding item {position} has an invalid embedding");
        };
        let mut vector = Vec::with_capacity(values.len());
        for value in values {
            let Some(number) = value.as_f64() else {
                bail!("BaiduYiyan embedding item {position} has a non-numeric value");
            };
            vector.push(number as f32);
        }
        if vector.is_empty() {
            bail!("BaiduYiyan embedding item {position} has an empty vector");
        }
        if let Some(expected) = dimension {
            if vector.len() != expected {
                bail!(
                    "BaiduYiyan embedding API returned inconsistent vector dimensions at item {position}"
                );
            }
        } else {
            dimension = Some(vector.len());
        }
        if !ordered[index].is_empty() {
            bail!("BaiduYiyan embedding response has duplicate index {index}");
        }
        ordered[index] = vector;
    }
    if ordered.iter().any(Vec::is_empty) {
        bail!("BaiduYiyan embedding response is missing one or more index entries");
    }
    Ok(ordered)
}


