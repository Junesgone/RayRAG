//! Reranker module — re-rank search results using a reranking model.
//!
//! Supports:
//! - Remote HTTP reranker (mxbai-rerank, Cohere API compatible)
//! - Local Candle reranker (planned)
//!
//! API: POST /v1/rerank with JSON body:
//!   {"query": "…", "documents": ["…"], "top_k": N, "return_documents": true}

use crate::Result;
use crate::search::{HybridSearchResult, SearchResult};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// Re-ranked search result.
#[derive(Debug, Clone)]
pub struct RerankedResult {
    /// Cosine similarity score (pre-rerank)
    pub score: f32,
    /// Reranker relevance score (0.0–1.0)
    pub rerank_score: f32,
    /// Combined score (weighted average)
    pub combined_score: f32,
    /// The matched chunk text
    pub content: String,
    /// Document name
    pub doc_name: String,
    /// Chunk ID
    pub chunk_id: String,
    /// Rank position (0-based, post-rerank)
    pub rank: usize,
}

/// Reranker trait — compute relevance scores for (query, document) pairs.
#[async_trait::async_trait]
pub trait Reranker: Send + Sync {
    /// Re-rank a list of candidate documents against a query.
    /// Returns indices into `documents` sorted by relevance (most relevant first),
    /// along with relevance scores.
    async fn rerank(
        &self,
        query: &str,
        documents: &[String],
        top_k: usize,
    ) -> Result<Vec<(usize, f32)>>;
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RerankerConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub api_base: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Model the endpoint should rerank with (`RERANK_MODEL`).
    ///
    /// The field was documented but never sent: an operator who set `RERANK_MODEL`
    /// (as the README instructs) got a silently different model, and endpoints that
    /// require a model name — TEI with several models loaded, vLLM, Xinference —
    /// answered with an error the user could not connect to their configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PublicRerankerConfig {
    pub enabled: bool,
    pub api_base: String,
    pub api_key_configured: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

pub struct RerankerManager {
    path: Option<PathBuf>,
    config: RwLock<RerankerConfig>,
    current: RwLock<Option<Arc<dyn Reranker>>>,
}

impl RerankerManager {
    pub fn new(path: impl AsRef<Path>, fallback: RerankerConfig) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let config = if path.exists() {
            serde_json::from_slice(&std::fs::read(&path)?)?
        } else {
            fallback
        };
        let current = build_reranker(&config)?;
        Ok(Self {
            path: Some(path),
            config: RwLock::new(config),
            current: RwLock::new(current),
        })
    }

    pub fn in_memory(current: Option<Arc<dyn Reranker>>) -> Self {
        Self {
            path: None,
            config: RwLock::new(RerankerConfig {
                enabled: current.is_some(),
                ..RerankerConfig::default()
            }),
            current: RwLock::new(current),
        }
    }

    pub fn current(&self) -> Option<Arc<dyn Reranker>> {
        self.current.read().unwrap().clone()
    }

    pub fn public_config(&self) -> PublicRerankerConfig {
        let config = self.config.read().unwrap();
        PublicRerankerConfig {
            enabled: config.enabled,
            api_base: config.api_base.clone(),
            api_key_configured: config.api_key.as_ref().is_some_and(|key| !key.is_empty()),
            model: config
                .model
                .clone()
                .filter(|model| !model.trim().is_empty()),
        }
    }

    pub fn update(&self, config: RerankerConfig) -> Result<PublicRerankerConfig> {
        let next = build_reranker(&config)?;
        if let Some(path) = &self.path {
            let data = serde_json::to_vec_pretty(&config)?;
            crate::persistence::atomic_write(path, &data)?;
            restrict_config_permissions(path)?;
        }
        *self.config.write().unwrap() = config;
        *self.current.write().unwrap() = next;
        Ok(self.public_config())
    }

    pub fn patch(
        &self,
        enabled: bool,
        api_base: String,
        api_key: Option<String>,
        clear_api_key: bool,
    ) -> Result<PublicRerankerConfig> {
        let current = self.config.read().unwrap().clone();
        let api_key = if clear_api_key {
            None
        } else {
            api_key.filter(|key| !key.is_empty()).or(current.api_key)
        };
        self.update(RerankerConfig {
            enabled,
            api_base,
            api_key,
            // The settings form does not edit the model, so a patch must not drop it.
            model: current.model,
        })
    }
}

#[cfg(unix)]
fn restrict_config_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(())
}

#[cfg(not(unix))]
fn restrict_config_permissions(_path: &Path) -> Result<()> {
    Ok(())
}

fn build_reranker(config: &RerankerConfig) -> Result<Option<Arc<dyn Reranker>>> {
    if !config.enabled {
        return Ok(None);
    }
    let api_base = config.api_base.trim();
    let url = reqwest::Url::parse(api_base)?;
    if !matches!(url.scheme(), "http" | "https") {
        anyhow::bail!("Reranker API base must use http or https");
    }
    let reranker = RemoteReranker::new(api_base);
    let reranker = match config.api_key.as_deref().filter(|key| !key.is_empty()) {
        Some(key) => reranker.with_api_key(key),
        None => reranker,
    };
    let reranker = match config
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        Some(model) => reranker.with_model(model),
        None => reranker,
    };
    Ok(Some(Arc::new(reranker)))
}

const RERANKER_GUIDANCE: &str = "Check the reranker API base URL, credentials, model name and service status, then retry retrieval. 请检查重排服务地址、凭据、模型和运行状态后重试检索。";

/// Remote HTTP reranker (mxbai-rerank / Cohere API compatible).
///
/// Provider protocol shaping the request and response. RAGFlow proxies every
/// provider through `similarity()`: it asks for `top_n = len(documents)`,
/// normalizes out-of-range scores, sorts and only then applies top-k.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RerankProtocol {
    /// OpenAI-compatible rerank (TEI, vLLM, Xinference, Cohere, Jina, MWS, ...):
    /// POST with `query`/`documents`/`top_n` and a `results` array.
    OpenAi,
    /// NVIDIA retrieval reranking: `query: {text}`, `passages: [{text}]`,
    /// response `rankings: [{index, logit}]`.
    Nvidia,
    /// MWS GPT Model Hub Cohere-compatible reranker: a project root in
    /// `base_url` routes to `/cohere/v2/rerank` with strict result validation.
    Mws,
    /// AWS Bedrock `bedrock-agent-runtime` Rerank: JSON key carries
    /// `auth_mode`/`bedrock_region`/`bedrock_ak`/`bedrock_sk`; signed with SigV4.
    Bedrock,
    /// DashScope/Tongyi native TextReRank REST API (upstream `QWenRerank`):
    /// POST `.../api/v1/services/rerank/text-rerank/text-rerank`.
    DashScope,
    /// Voyage AI rerank: `/v1/rerank` with `top_k` (not `top_n`) for full coverage.
    Voyage,
}

/// Sends POST to the provider endpoint, asking it to score **every** document
/// with `top_n = documents.len()`; the caller sorts and truncates to top-k.
/// Out-of-range scores (NVIDIA logits, raw cosine similarities) are min-max
/// normalized exactly like RAGFlow's `Base._normalize_rank`.
pub struct RemoteReranker {
    /// Reranker API base URL (e.g., http://127.0.0.1:8899)
    base_url: String,
    /// Optional API key
    api_key: Option<String>,
    /// Optional model name sent as `model` in the request body
    model: Option<String>,
    /// HTTP client
    client: reqwest::Client,
}

impl RemoteReranker {
    /// Create a new remote reranker.
    pub fn new(base_url: &str) -> Self {
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key: None,
            model: None,
            client: if crate::common::cmd_timeout::is_local_model_endpoint(base_url) {
                // A local reranker (llama.cpp / vLLM / a GPU box on the LAN) can be
                // slow; like local chat models it must not be cut off by a timeout.
                crate::common::cmd_timeout::model_client_for(base_url)
            } else {
                reqwest::Client::builder()
                    .connect_timeout(std::time::Duration::from_secs(5))
                    .timeout(std::time::Duration::from_secs(30))
                    .build()
                    .expect("valid reranker HTTP client configuration")
            },
        }
    }

    /// Set an API key for the reranker.
    pub fn with_api_key(mut self, key: &str) -> Self {
        self.api_key = Some(key.to_string());
        self
    }

    /// Name the model the endpoint should rerank with (`RERANK_MODEL`).
    pub fn with_model(mut self, model: &str) -> Self {
        let model = model.trim();
        self.model = (!model.is_empty()).then(|| model.to_string());
        self
    }

    fn protocol(&self) -> RerankProtocol {
        // A Bedrock JSON key is unambiguous: `auth_mode`/`bedrock_*` fields are
        // part of upstream `BedrockRerank`'s key protocol.
        if bedrock_rerank_key(self.api_key.as_deref()).is_some() {
            return RerankProtocol::Bedrock;
        }
        // An MWS project root (`/projects/<project>`) is unambiguous; upstream
        // `MWSRerank` addresses `/cohere/v2/rerank` under it.
        if crate::mws::normalize_mws_project_url(Some(&self.base_url)).is_ok() {
            return RerankProtocol::Mws;
        }
        let base = self.base_url.to_ascii_lowercase();
        // DashScope (Tongyi) rerank uses the native TextReRank REST API rather
        // than an OpenAI-compatible /rerank endpoint.
        if base.contains("dashscope") || base.contains("/services/rerank/") {
            return RerankProtocol::DashScope;
        }
        // Voyage AI names the coverage parameter `top_k`; `top_n` is ignored or
        // rejected, so it gets its own body shape.
        if base.contains("voyageai.com") {
            return RerankProtocol::Voyage;
        }
        let model = self
            .model
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if base.contains("ai.api.nvidia.com")
            || base.contains("/retrieval/nvidia")
            || model.starts_with("nvidia/")
            || model.starts_with("nv-")
        {
            RerankProtocol::Nvidia
        } else {
            RerankProtocol::OpenAi
        }
    }

    fn endpoint(&self) -> String {
        if self.protocol() == RerankProtocol::Nvidia {
            return self.nvidia_endpoint();
        }
        if self.protocol() == RerankProtocol::Mws {
            return crate::mws::mws_endpoint_if_project(&self.base_url, "cohere/v2/rerank")
                .unwrap_or_default();
        }
        if self.protocol() == RerankProtocol::DashScope {
            if self.base_url.contains("/services/rerank/") {
                return self.base_url.clone();
            }
            let origin = match self.base_url.split_once("://") {
                Some((scheme, rest)) => {
                    let host = rest.split('/').next().unwrap_or(rest);
                    format!("{scheme}://{host}")
                }
                None => "https://dashscope.aliyuncs.com".to_string(),
            };
            return format!("{origin}/api/v1/services/rerank/text-rerank/text-rerank");
        }
        if self.protocol() == RerankProtocol::Bedrock {
            let region = bedrock_rerank_key(self.api_key.as_deref()).and_then(|object| {
                object
                    .get("bedrock_region")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            });
            return match region {
                Some(region) => {
                    format!("https://bedrock-agent-runtime.{region}.amazonaws.com/rerank")
                }
                None => String::new(),
            };
        }
        if self.base_url.ends_with("/rerank") {
            return self.base_url.clone();
        }
        if self.base_url.ends_with("/v1") {
            format!("{}/rerank", self.base_url)
        } else {
            format!("{}/v1/rerank", self.base_url)
        }
    }

    /// Mirrors RAGFlow `NvidiaRerank.__init__`: a full `/reranking` endpoint is
    /// kept, otherwise the model-specific path is appended to the base URL.
    fn nvidia_endpoint(&self) -> String {
        if self.base_url.ends_with("/reranking") || self.base_url.ends_with("/rerank") {
            return self.base_url.clone();
        }
        let base = if self.base_url.is_empty() {
            "https://ai.api.nvidia.com/v1/retrieval/nvidia/".to_string()
        } else {
            format!("{}/", self.base_url.trim_end_matches('/'))
        };
        match self.model.as_deref() {
            Some("nvidia/nv-rerankqa-mistral-4b-v3") => {
                format!("{base}nv-rerankqa-mistral-4b-v3/reranking")
            }
            _ => format!("{base}reranking"),
        }
    }

    fn nvidia_model(&self) -> Option<String> {
        self.model.as_deref().map(|model| {
            if model == "nvidia/rerank-qa-mistral-4b" {
                "nv-rerank-qa-mistral-4b:1".to_string()
            } else {
                model.to_string()
            }
        })
    }

    /// AWS Bedrock `bedrock-agent-runtime` Rerank (upstream `BedrockRerank`):
    /// batches of 1,000 sources, SigV4-signed and paginated by `nextToken`.
    async fn bedrock_rerank(
        &self,
        query: &str,
        documents: &[String],
        top_k: usize,
    ) -> Result<Vec<(usize, f32)>> {
        let fields = bedrock_key_fields(self.api_key.as_deref())?;
        let credentials = match fields.mode.as_str() {
            "access_key_secret" => BedrockCredentials {
                region: fields.region.clone(),
                access_key: fields.access_key.clone().unwrap_or_default(),
                secret_key: fields.secret_key.clone().unwrap_or_default(),
                session_token: None,
            },
            "assume_role" => bedrock_env_credentials(&fields.region, "assume_role")?,
            "iam_role" => assume_bedrock_role(&fields).await?,
            other => anyhow::bail!("Unsupported Bedrock auth_mode: {other}"),
        };
        let model = self
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Bedrock rerank requires a model name such as amazon.rerank-v1:0 or cohere.rerank-v3-5:0"
                )
            })?;
        let region = credentials.region.clone();
        let model_arn = format!("arn:aws:bedrock:{region}::foundation-model/{model}");
        let url = format!("https://bedrock-agent-runtime.{region}.amazonaws.com/rerank");
        let client = crate::common::cmd_timeout::model_client_for(&url);
        let mut scores = vec![0f32; documents.len()];
        for (offset, batch) in documents.chunks(1000).enumerate() {
            let sources: Vec<serde_json::Value> = batch
                .iter()
                .map(|text| {
                    serde_json::json!({
                        "type": "INLINE",
                        "inlineDocumentSource": {"type": "TEXT", "textDocument": {"text": text}}
                    })
                })
                .collect();
            let configuration = serde_json::json!({
                "type": "BEDROCK_RERANKING_MODEL",
                "bedrockRerankingConfiguration": {
                    "numberOfResults": batch.len(),
                    "modelConfiguration": {"modelArn": model_arn},
                }
            });
            let mut next_token: Option<String> = None;
            let mut pages = 0usize;
            loop {
                pages += 1;
                anyhow::ensure!(pages <= 1000, "Bedrock rerank pagination did not terminate");
                let mut body = serde_json::json!({
                    "queries": [{"type": "TEXT", "textQuery": {"text": query}}],
                    "sources": sources,
                    "rerankingConfiguration": configuration,
                });
                if let Some(token) = &next_token {
                    body["nextToken"] = serde_json::Value::String(token.clone());
                }
                let payload = serde_json::to_vec(&body)?;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|duration| duration.as_secs())
                    .unwrap_or_default();
                let headers = sigv4_headers(
                    "POST",
                    &url,
                    &region,
                    "bedrock-agent-runtime",
                    &credentials,
                    &payload,
                    now,
                    "application/json",
                )?;
                let mut request = client.post(&url);
                for (name, value) in &headers {
                    request = request.header(name, value);
                }
                let response = request.body(payload).send().await.map_err(|error| {
                    anyhow::anyhow!(
                        "Bedrock rerank request failed: {}. {RERANKER_GUIDANCE}",
                        error.without_url()
                    )
                })?;
                let status = response.status();
                let json: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
                    response,
                    crate::common::cmd_timeout::body_limit_bytes(),
                    "Bedrock rerank",
                )
                .await
                .map_err(|error| {
                    anyhow::anyhow!(
                        "Bedrock rerank response failed (HTTP {status}): {error}. {RERANKER_GUIDANCE}"
                    )
                })?;
                if !status.is_success() {
                    let message = json
                        .get("message")
                        .and_then(serde_json::Value::as_str)
                        .or_else(|| json.get("Message").and_then(serde_json::Value::as_str))
                        .unwrap_or("Unknown error");
                    anyhow::bail!(
                        "Bedrock rerank error ({status}): {message}. {RERANKER_GUIDANCE}"
                    );
                }
                parse_bedrock_results_into(&json, offset, &mut scores);
                next_token = json
                    .get("nextToken")
                    .and_then(serde_json::Value::as_str)
                    .filter(|token| !token.is_empty())
                    .map(str::to_string);
                if next_token.is_none() {
                    break;
                }
            }
        }
        let mut ranked: Vec<(usize, f32)> = scores.into_iter().enumerate().collect();
        normalize_rerank_scores(&mut ranked);
        ranked.sort_by(|left, right| {
            right
                .1
                .partial_cmp(&left.1)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        ranked.truncate(top_k.min(documents.len()));
        Ok(ranked)
    }
}

#[async_trait::async_trait]
impl Reranker for RemoteReranker {
    async fn rerank(
        &self,
        query: &str,
        documents: &[String],
        top_k: usize,
    ) -> Result<Vec<(usize, f32)>> {
        if documents.is_empty() || top_k == 0 {
            return Ok(Vec::new());
        }
        let protocol = self.protocol();
        if protocol == RerankProtocol::Bedrock {
            return self.bedrock_rerank(query, documents, top_k).await;
        }
        let url = self.endpoint();
        if protocol == RerankProtocol::Mws {
            crate::mws::require_mws_token(self.api_key.as_deref())?;
        }
        if protocol == RerankProtocol::DashScope
            && self
                .model
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
        {
            anyhow::bail!(
                "DashScope/Tongyi rerank requires a model name (for example gte-rerank-v2 or qwen3-rerank). {RERANKER_GUIDANCE}"
            );
        }
        let mut body = match protocol {
            RerankProtocol::OpenAi | RerankProtocol::Mws => serde_json::json!({
                "query": query,
                "documents": documents,
                // RAGFlow asks every provider for scores covering all input
                // documents, then sorts and takes top-k locally.
                "top_n": documents.len(),
            }),
            RerankProtocol::Nvidia => serde_json::json!({
                "model": self.nvidia_model().unwrap_or_default(),
                "query": {"text": query},
                "passages": documents
                    .iter()
                    .map(|text| serde_json::json!({"text": text}))
                    .collect::<Vec<_>>(),
                "top_n": documents.len(),
            }),
            RerankProtocol::DashScope => serde_json::json!({
                "model": self.model.clone().unwrap_or_default(),
                "input": {"query": query, "documents": documents},
                "parameters": {"top_n": documents.len(), "return_documents": false},
            }),
            RerankProtocol::Voyage => serde_json::json!({
                "query": query,
                "documents": documents,
                "top_k": documents.len(),
            }),
            RerankProtocol::Bedrock => unreachable!("Bedrock is dispatched before the HTTP body"),
        };
        if matches!(
            protocol,
            RerankProtocol::OpenAi | RerankProtocol::Mws | RerankProtocol::Voyage
        ) && let Some(model) = &self.model
        {
            body["model"] = serde_json::Value::String(model.clone());
        }

        let mut req = self.client.post(&url).json(&body);
        if let Some(ref key) = self.api_key {
            req = req.bearer_auth(key);
        }

        let resp = req.send().await.map_err(|error| {
            anyhow::anyhow!(
                "Reranker API request failed: {}. {RERANKER_GUIDANCE}",
                error.without_url()
            )
        })?;
        let status = resp.status();
        let json: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
            resp,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Reranker API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Reranker API response failed (HTTP {status}): {error}. {RERANKER_GUIDANCE}"
            )
        })?;

        if !status.is_success() {
            let err_msg = json
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .or_else(|| json.get("message").and_then(|m| m.as_str()))
                .unwrap_or("Unknown error");
            anyhow::bail!("Reranker API error ({status}): {err_msg}. {RERANKER_GUIDANCE}");
        }

        let mut ranked = match protocol {
            RerankProtocol::OpenAi | RerankProtocol::Voyage => {
                parse_rerank_results(&json, documents.len())?
            }
            RerankProtocol::Nvidia => parse_nvidia_rankings(&json, documents.len())?,
            RerankProtocol::Mws => parse_mws_rerank_results(&json, documents.len())?,
            RerankProtocol::DashScope => parse_dashscope_rerank_results(&json, documents.len())?,
            RerankProtocol::Bedrock => unreachable!("Bedrock is dispatched before the HTTP body"),
        };
        normalize_rerank_scores(&mut ranked);
        ranked.sort_by(|left, right| {
            right
                .1
                .partial_cmp(&left.1)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        ranked.truncate(top_k.min(documents.len()));
        Ok(ranked)
    }
}

/// AWS credentials resolved from a Bedrock JSON API key (upstream `BedrockRerank`).
#[derive(Debug, Clone)]
struct BedrockCredentials {
    region: String,
    access_key: String,
    secret_key: String,
    session_token: Option<String>,
}

/// The `auth_mode`/`bedrock_*` key fields identify a Bedrock credential object.
fn bedrock_rerank_key(api_key: Option<&str>) -> Option<serde_json::Map<String, serde_json::Value>> {
    let value: serde_json::Value = serde_json::from_str(api_key?).ok()?;
    let object = value.as_object()?.clone();
    [
        "auth_mode",
        "bedrock_region",
        "bedrock_ak",
        "bedrock_sk",
        "aws_role_arn",
    ]
    .iter()
    .any(|field| object.contains_key(*field))
    .then_some(object)
}

/// Key-protocol fields for Bedrock rerank (`auth_mode`/`bedrock_region`/keys).
#[derive(Debug, Clone)]
struct BedrockKeyFields {
    mode: String,
    region: String,
    access_key: Option<String>,
    secret_key: Option<String>,
    role_arn: Option<String>,
}

fn bedrock_key_fields(api_key: Option<&str>) -> Result<BedrockKeyFields> {
    let object = bedrock_rerank_key(api_key)
        .ok_or_else(|| anyhow::anyhow!("Bedrock auth_mode must be provided in the key"))?;
    let field = |name: &str| -> Option<String> {
        object
            .get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let mode = field("auth_mode")
        .ok_or_else(|| anyhow::anyhow!("Bedrock auth_mode must be provided in the key"))?;
    let region = field("bedrock_region")
        .ok_or_else(|| anyhow::anyhow!("Bedrock region must be provided in the key"))?;
    if !valid_bedrock_region(&region) {
        anyhow::bail!("Provided region_name '{region}' doesn't match a supported format.");
    }
    match mode.as_str() {
        "access_key_secret" => {
            let access_key = field("bedrock_ak")
                .ok_or_else(|| anyhow::anyhow!("Bedrock access key must be provided in the key"))?;
            let secret_key = field("bedrock_sk")
                .ok_or_else(|| anyhow::anyhow!("Bedrock secret key must be provided in the key"))?;
            Ok(BedrockKeyFields {
                mode,
                region,
                access_key: Some(access_key),
                secret_key: Some(secret_key),
                role_arn: None,
            })
        }
        "iam_role" => {
            let role_arn = field("aws_role_arn").ok_or_else(|| {
                anyhow::anyhow!("Bedrock aws_role_arn must be provided in the key")
            })?;
            Ok(BedrockKeyFields {
                mode,
                region,
                access_key: None,
                secret_key: None,
                role_arn: Some(role_arn),
            })
        }
        "assume_role" => Ok(BedrockKeyFields {
            mode,
            region,
            access_key: None,
            secret_key: None,
            role_arn: None,
        }),
        "bedrock_api_key" => {
            anyhow::bail!("Bedrock API key authentication is not supported for rerank")
        }
        other => anyhow::bail!("Unsupported Bedrock auth_mode: {other}"),
    }
}

fn bedrock_env_credentials(region: &str, mode: &str) -> Result<BedrockCredentials> {
    let access_key = std::env::var("AWS_ACCESS_KEY_ID")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("Bedrock {mode} requires AWS_ACCESS_KEY_ID in the environment")
        })?;
    let secret_key = std::env::var("AWS_SECRET_ACCESS_KEY")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("Bedrock {mode} requires AWS_SECRET_ACCESS_KEY in the environment")
        })?;
    let session_token = std::env::var("AWS_SESSION_TOKEN")
        .ok()
        .filter(|value| !value.trim().is_empty());
    Ok(BedrockCredentials {
        region: region.to_string(),
        access_key,
        secret_key,
        session_token,
    })
}

/// Exchange ambient AWS credentials for temporary role credentials through
/// STS `AssumeRole` (upstream `BedrockRerank` mode `iam_role`).
async fn assume_bedrock_role(fields: &BedrockKeyFields) -> Result<BedrockCredentials> {
    let role_arn = fields
        .role_arn
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("Bedrock aws_role_arn must be provided in the key"))?;
    let base = bedrock_env_credentials(&fields.region, "iam_role")?;
    let body = format!(
        "Action=AssumeRole&Version=2011-06-15&RoleArn={}&RoleSessionName=BedrockSession",
        percent_encode(role_arn)
    );
    let url = format!("https://sts.{}.amazonaws.com/", fields.region);
    let client = crate::common::cmd_timeout::model_client_for(&url);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();
    let headers = sigv4_headers(
        "POST",
        &url,
        &fields.region,
        "sts",
        &base,
        body.as_bytes(),
        now,
        "application/x-www-form-urlencoded",
    )?;
    let mut request = client.post(&url);
    for (name, value) in &headers {
        request = request.header(name, value);
    }
    let response = request.body(body).send().await.map_err(|error| {
        anyhow::anyhow!(
            "Bedrock STS AssumeRole request failed: {}. {RERANKER_GUIDANCE}",
            error.without_url()
        )
    })?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!(
            "Bedrock STS AssumeRole error ({status}): {}. {RERANKER_GUIDANCE}",
            sts_error_message(&text)
        );
    }
    let access_key = xml_tag_value(&text, "AccessKeyId").ok_or_else(|| {
        anyhow::anyhow!(
            "Bedrock STS AssumeRole response is missing AccessKeyId. {RERANKER_GUIDANCE}"
        )
    })?;
    let secret_key = xml_tag_value(&text, "SecretAccessKey").ok_or_else(|| {
        anyhow::anyhow!(
            "Bedrock STS AssumeRole response is missing SecretAccessKey. {RERANKER_GUIDANCE}"
        )
    })?;
    let session_token = xml_tag_value(&text, "SessionToken").ok_or_else(|| {
        anyhow::anyhow!(
            "Bedrock STS AssumeRole response is missing SessionToken. {RERANKER_GUIDANCE}"
        )
    })?;
    Ok(BedrockCredentials {
        region: fields.region.clone(),
        access_key,
        secret_key,
        session_token: Some(session_token),
    })
}

/// botocore `validate_region_name`: `[a-z]{2}(-gov)?-[a-z]+-\d`.
fn valid_bedrock_region(region: &str) -> bool {
    let parts: Vec<&str> = region.split('-').collect();
    let okay = |prefix: &str, middle: &str, digit: &str| {
        prefix.len() == 2
            && prefix.chars().all(|c| c.is_ascii_lowercase())
            && !middle.is_empty()
            && middle.chars().all(|c| c.is_ascii_lowercase())
            && digit.len() == 1
            && digit.chars().all(|c| c.is_ascii_digit())
    };
    match parts.as_slice() {
        [prefix, middle, digit] => okay(prefix, middle, digit),
        [prefix, gov, middle, digit] => *gov == "gov" && okay(prefix, middle, digit),
        _ => false,
    }
}

/// AWS SigV4 headers for one JSON POST (the Bedrock Agent Runtime service).
fn sigv4_headers(
    method: &str,
    url: &str,
    region: &str,
    service: &str,
    credentials: &BedrockCredentials,
    body: &[u8],
    now_secs: u64,
    content_type: &str,
) -> Result<Vec<(String, String)>> {
    let parsed = url::Url::parse(url)
        .map_err(|error| anyhow::anyhow!("invalid Bedrock rerank URL {url}: {error}"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow::anyhow!("no host in Bedrock rerank URL {url}"))?;
    let host = match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    };
    let amz_date = amz_date_utc(now_secs);
    let date = &amz_date[..8];
    let mut headers: Vec<(String, String)> = vec![
        ("content-type".to_string(), content_type.to_string()),
        ("host".to_string(), host),
        ("x-amz-date".to_string(), amz_date.clone()),
    ];
    if let Some(token) = &credentials.session_token {
        headers.push(("x-amz-security-token".to_string(), token.clone()));
    }
    headers.sort_by(|left, right| left.0.cmp(&right.0));
    let canonical_headers: String = headers
        .iter()
        .map(|(name, value)| format!("{name}:{}\n", value.trim()))
        .collect();
    let signed_headers: String = headers
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let payload_hash = hex::encode(Sha256::digest(body));
    // Bedrock rerank URLs carry no query string; the canonical query is empty.
    let canonical_query = parsed.query().unwrap_or_default();
    let canonical_request = format!(
        "{method}\n{}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
        parsed.path()
    );
    let scope = format!("{date}/{region}/{service}/aws4_request");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex::encode(Sha256::digest(canonical_request.as_bytes()))
    );
    let k_date = hmac_sha256(
        format!("AWS4{}", credentials.secret_key).as_bytes(),
        date.as_bytes(),
    )?;
    let k_region = hmac_sha256(&k_date, region.as_bytes())?;
    let k_service = hmac_sha256(&k_region, service.as_bytes())?;
    let k_signing = hmac_sha256(&k_service, b"aws4_request")?;
    let signature = hex::encode(hmac_sha256(&k_signing, string_to_sign.as_bytes())?);
    headers.push((
        "authorization".to_string(),
        format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
            credentials.access_key
        ),
    ));
    Ok(headers)
}

/// Percent-encode a form value per RFC 3986 (unreserved characters pass through).
fn percent_encode(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Read one XML element's text (STS AssumeRole response).
fn xml_tag_value(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    let raw = &xml[start..end];
    let text = quick_xml::escape::unescape(raw).ok()?;
    Some(text.into_owned())
}

/// STS errors answer XML (`<Error><Code>..</Code><Message>..</Message></Error>`);
/// fall back to a bounded plain-text snippet when the body is not that shape.
fn sts_error_message(body: &str) -> String {
    if let Some(message) = xml_tag_value(body, "Message") {
        return message;
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        "Unknown error".to_string()
    } else {
        trimmed.chars().take(200).collect()
    }
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Result<Vec<u8>> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key)
        .map_err(|_| anyhow::anyhow!("invalid HMAC key for Bedrock signing"))?;
    mac.update(data);
    Ok(mac.finalize().into_bytes().to_vec())
}

/// Format UTC as `YYYYMMDD'T'HHMMSS'Z'` without chrono.
fn amz_date_utc(secs: u64) -> String {
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}Z")
}

/// Howard Hinnant's civil-from-days algorithm (proleptic Gregorian).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m as u32, d as u32)
}

/// Bedrock returns `results: [{index, relevanceScore}]`; scores map back to the
/// batch's global positions. Malformed entries are skipped (upstream logs and continues).
fn parse_bedrock_results_into(json: &serde_json::Value, offset: usize, scores: &mut [f32]) {
    let Some(results) = json.get("results").and_then(serde_json::Value::as_array) else {
        return;
    };
    for item in results {
        let Some(index) = item.get("index").and_then(serde_json::Value::as_u64) else {
            tracing::warn!("Bedrock rerank result without an index; skipping");
            continue;
        };
        let Some(score) = item
            .get("relevanceScore")
            .and_then(serde_json::Value::as_f64)
            .filter(|value| value.is_finite())
        else {
            tracing::warn!(
                index,
                "Bedrock rerank result without a finite score; skipping"
            );
            continue;
        };
        let position = offset + index as usize;
        if position < scores.len() {
            scores[position] = score as f32;
        }
    }
}

/// DashScope TextReRank response: `output.results = [{index, relevance_score}]`.
fn parse_dashscope_rerank_results(
    json: &serde_json::Value,
    expected: usize,
) -> Result<Vec<(usize, f32)>> {
    let results = json
        .pointer("/output/results")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid DashScope rerank response: missing 'output.results' array. {RERANKER_GUIDANCE}"
            )
        })?;
    let mut ranked = Vec::with_capacity(results.len());
    let mut seen = HashSet::new();
    for entry in results {
        let index = entry
            .get("index")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Invalid DashScope rerank response: missing index in 'output.results'"
                )
            })? as usize;
        let score = entry
            .get("relevance_score")
            .and_then(serde_json::Value::as_f64)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Invalid DashScope rerank response: missing relevance_score in 'output.results'"
                )
            })? as f32;
        if index >= expected || !score.is_finite() || !seen.insert(index) {
            anyhow::bail!(
                "Invalid DashScope rerank response entry: index={index}, score={score}. {RERANKER_GUIDANCE}"
            );
        }
        ranked.push((index, score));
    }
    if ranked.len() != expected {
        anyhow::bail!(
            "Invalid DashScope rerank response: expected {expected} scores, got {}. {RERANKER_GUIDANCE}",
            ranked.len()
        );
    }
    Ok(ranked)
}

fn parse_rerank_results(json: &serde_json::Value, expected: usize) -> Result<Vec<(usize, f32)>> {
    let results = json["results"].as_array().ok_or_else(|| {
        anyhow::anyhow!("Invalid reranker response: missing 'results' array. {RERANKER_GUIDANCE}")
    })?;
    parse_ranked_entries(results, expected, "relevance_score", "results")
}

fn parse_nvidia_rankings(json: &serde_json::Value, expected: usize) -> Result<Vec<(usize, f32)>> {
    let rankings = json["rankings"].as_array().ok_or_else(|| {
        anyhow::anyhow!(
            "Invalid NVIDIA reranker response: missing 'rankings' array. {RERANKER_GUIDANCE}"
        )
    })?;
    parse_ranked_entries(rankings, expected, "logit", "rankings")
}

/// Upstream `MWSRerank._compute_rank` validation: exactly one result per input
/// document, unique in-range indices and finite relevance scores.
fn parse_mws_rerank_results(
    json: &serde_json::Value,
    expected: usize,
) -> Result<Vec<(usize, f32)>> {
    let Some(results) = json.get("results").and_then(serde_json::Value::as_array) else {
        anyhow::bail!("MWS returned 0 rerank results for {expected} documents");
    };
    let count = results.len();
    if count != expected {
        anyhow::bail!("MWS returned {count} rerank results for {expected} documents");
    }
    let mut rank = vec![0f32; expected];
    let mut seen = HashSet::new();
    for item in results {
        let index_value = item
            .get("index")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let index = match index_value.as_i64() {
            Some(value)
                if value >= 0 && (value as usize) < expected && seen.insert(value as usize) =>
            {
                value as usize
            }
            _ => anyhow::bail!(
                "unexpected MWS rerank index: {}",
                mws_debug_value(&index_value)
            ),
        };
        let score_value = item
            .get("relevance_score")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let score = match score_value.as_f64() {
            Some(value) if value.is_finite() => value as f32,
            _ => anyhow::bail!(
                "unexpected MWS rerank relevance_score at index {index}: {}",
                mws_debug_value(&score_value)
            ),
        };
        rank[index] = score;
    }
    Ok(rank.into_iter().enumerate().collect())
}

/// Python-style rendering for the MWS validation messages (`None`, `True`, `'x'`).
fn mws_debug_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "None".to_string(),
        serde_json::Value::Bool(true) => "True".to_string(),
        serde_json::Value::Bool(false) => "False".to_string(),
        serde_json::Value::String(text) => format!("'{text}'"),
        other => other.to_string(),
    }
}

fn parse_ranked_entries(
    entries: &[serde_json::Value],
    expected: usize,
    score_field: &str,
    label: &str,
) -> Result<Vec<(usize, f32)>> {
    if entries.len() != expected {
        anyhow::bail!(
            "Invalid reranker response: expected {expected} scores in '{label}', got {}. Ask the endpoint to score every submitted document (top_n), or check the model/provider configuration. {RERANKER_GUIDANCE}",
            entries.len()
        );
    }
    let mut ranked = Vec::with_capacity(entries.len());
    let mut seen = HashSet::new();
    for entry in entries {
        let index = entry["index"].as_u64().ok_or_else(|| {
            anyhow::anyhow!("Invalid reranker response: missing index in '{label}'")
        })? as usize;
        let score = entry[score_field].as_f64().ok_or_else(|| {
            anyhow::anyhow!("Invalid reranker response: missing {score_field} in '{label}'")
        })? as f32;
        if index >= expected || !score.is_finite() || !seen.insert(index) {
            anyhow::bail!(
                "Invalid reranker response entry in '{label}': index={index}, score={score}. {RERANKER_GUIDANCE}"
            );
        }
        ranked.push((index, score));
    }
    Ok(ranked)
}

/// RAGFlow \`Base._normalize_rank\`: calibrated [0,1] scores are preserved, while
/// out-of-range provider output (NVIDIA logits, raw cosine similarities) is
/// min-max mapped. A spreadless batch is clamped instead of being zeroed.
fn normalize_rerank_scores(ranked: &mut [(usize, f32)]) {
    if ranked.is_empty() {
        return;
    }
    let min = ranked
        .iter()
        .map(|entry| entry.1)
        .fold(f32::INFINITY, f32::min);
    let max = ranked
        .iter()
        .map(|entry| entry.1)
        .fold(f32::NEG_INFINITY, f32::max);
    if min >= 0.0 && max <= 1.0 {
        return;
    }
    let span = max - min;
    if span < 1e-3 {
        for entry in ranked.iter_mut() {
            entry.1 = entry.1.clamp(0.0, 1.0);
        }
    } else {
        for entry in ranked.iter_mut() {
            entry.1 = (entry.1 - min) / span;
        }
    }
}

/// Blend model relevance with lexical similarity using RAGFlow's formula.
pub fn apply_hybrid_rerank(
    candidates: Vec<HybridSearchResult>,
    reranked: &[(usize, f32)],
    vector_weight: f32,
) -> Result<Vec<HybridSearchResult>> {
    let vector_weight = vector_weight.clamp(0.0, 1.0);
    let term_weight = 1.0 - vector_weight;
    let mut seen = HashSet::new();
    let mut output = Vec::with_capacity(reranked.len());

    for &(index, model_score) in reranked {
        if index >= candidates.len() || !model_score.is_finite() || !seen.insert(index) {
            anyhow::bail!("Invalid reranker result: index={index}, score={model_score}");
        }
        let mut result = candidates[index].clone();
        result.term_score = result.model_term_score;
        result.vector_score = model_score.clamp(0.0, 1.0);
        result.score = term_weight * result.term_score
            + vector_weight * result.vector_score
            + result.rank_feature_score;
        output.push(result);
    }

    output.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.chunk.id.cmp(&b.chunk.id))
    });
    for (rank, result) in output.iter_mut().enumerate() {
        result.rank = rank;
    }
    Ok(output)
}

/// Candidate window used for stable block-based pagination.
pub fn rerank_window(page_size: usize, top: Option<usize>) -> usize {
    if page_size <= 1 {
        return top.map_or(30, |limit| limit.min(30)).max(1);
    }
    let mut window = 64_usize.div_ceil(page_size) * page_size;
    if let Some(limit) = top.filter(|limit| *limit > 0) {
        window = window.min(limit.div_ceil(page_size) * page_size);
    }
    window.max(page_size)
}

/// Convenience: create the default reranker (mxbai-rerank on localhost:8899).
pub fn default_reranker() -> RemoteReranker {
    RemoteReranker::new("http://127.0.0.1:8899")
}

/// Re-rank search results (sync wrapper — use in CLI for now).
pub fn apply_rerank(results: Vec<SearchResult>, reranked: &[(usize, f32)]) -> Vec<RerankedResult> {
    let alpha = 0.3; // Weight for cosine similarity vs rerank score

    let mut output = Vec::with_capacity(reranked.len());
    let mut seen = HashSet::new();
    for (idx, rerank_score) in reranked {
        if *idx >= results.len() || !rerank_score.is_finite() || !seen.insert(*idx) {
            continue;
        }
        let sr = &results[*idx];
        let combined = alpha * sr.score + (1.0 - alpha) * rerank_score;
        output.push(RerankedResult {
            score: sr.score,
            rerank_score: *rerank_score,
            combined_score: combined,
            content: sr.chunk.content.clone(),
            doc_name: sr.chunk.doc_name.clone(),
            chunk_id: sr.chunk.id.clone(),
            rank: 0,
        });
    }
    // Sort by combined score descending
    output.sort_by(|a, b| {
        b.combined_score
            .partial_cmp(&a.combined_score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    for (i, r) in output.iter_mut().enumerate() {
        r.rank = i;
    }
    output
}


