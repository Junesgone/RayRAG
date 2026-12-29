//! Reranker module — re-rank search results using a reranking model.
//!
//! Supports:
//! - Remote HTTP reranker (mxbai-rerank, Cohere API compatible)
//! - Local Candle reranker (planned)
//!
//! API: POST /v1/rerank with JSON body:
//!   {"query": "…", "documents": ["…"], "top_k": N, "return_documents": true}

use crate::Result;
use crate::aws_sigv4::{
    AwsCredentials as BedrockCredentials, assume_role, env_credentials, sigv4_headers, valid_region,
};
use crate::llm::TokenUsage;
use crate::search::{HybridSearchResult, SearchResult};
use serde::{Deserialize, Serialize};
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

/// Ranking plus the provider-reported token usage (upstream
/// `Base.similarity()`'s `(rank, token_count)` pair).
#[derive(Debug, Clone, PartialEq)]
pub struct RerankOutcome {
    /// `(document index, relevance score)` sorted best-first and truncated to `top_k`.
    pub ranked: Vec<(usize, f32)>,
    /// Exact usage returned by the provider response; `None` when the response
    /// carried no usable count (the count is never fabricated locally).
    pub usage: Option<TokenUsage>,
}

impl RerankOutcome {
    /// Total tokens reported by the provider, if any.
    pub fn total_tokens(&self) -> Option<u64> {
        self.usage.map(|usage| usage.total_tokens)
    }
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

    /// Re-rank and also surface provider-reported token usage.
    ///
    /// Implementations that do not track usage fall back to `None` while the
    /// ranking itself stays identical to [`Reranker::rerank`].
    async fn rerank_with_usage(
        &self,
        query: &str,
        documents: &[String],
        top_k: usize,
    ) -> Result<RerankOutcome> {
        Ok(RerankOutcome {
            ranked: self.rerank(query, documents, top_k).await?,
            usage: None,
        })
    }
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
    // Validate RERANK_TOKEN_LIMIT_MODE up front like upstream's import-time
    // check so a typo surfaces instead of silently using a fallback policy.
    let _ = rerank_token_limit_mode()?;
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

/// Upstream `MAX_RERANK_TOKEN` default (rag/llm/rerank_model.py).
pub const MAX_RERANK_TOKEN: usize = 8196;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RerankTokenLimitMode {
    Truncate,
    Passthrough,
    RaiseError,
}

fn parse_rerank_token_limit_mode(value: Option<&str>) -> Result<RerankTokenLimitMode> {
    let mode = value.unwrap_or("truncate").trim().to_ascii_lowercase();
    match mode.as_str() {
        "" | "truncate" => Ok(RerankTokenLimitMode::Truncate),
        "passthrough" => Ok(RerankTokenLimitMode::Passthrough),
        "raise_error" => Ok(RerankTokenLimitMode::RaiseError),
        other => anyhow::bail!(
            "Invalid RERANK_TOKEN_LIMIT_MODE {other:?}; expected one of truncate, passthrough, raise_error. {RERANKER_GUIDANCE}"
        ),
    }
}

fn rerank_token_limit_mode() -> Result<RerankTokenLimitMode> {
    let value = std::env::var("RERANK_TOKEN_LIMIT_MODE").ok();
    parse_rerank_token_limit_mode(value.as_deref())
}

/// Approximate tiktoken truncation by binary-searching a character prefix whose
/// `token_count` fits the budget (upstream `truncate(text, budget)`).
fn truncate_to_token_budget(text: &str, budget: usize) -> String {
    if crate::chunk::tokenizer::token_count(text) <= budget {
        return text.to_string();
    }
    if budget == 0 {
        return String::new();
    }
    let mut low = 0usize;
    let mut high = text.chars().count();
    while low < high {
        let mid = (low + high).div_ceil(2);
        let prefix: String = text.chars().take(mid).collect();
        if crate::chunk::tokenizer::token_count(&prefix) <= budget {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    text.chars().take(low).collect()
}

/// Apply RAGFlow `Base.similarity`'s rerank token-limit policy before any
/// provider call: `truncate` (default) trims each document to
/// `MAX_RERANK_TOKEN - query_tokens`; `passthrough` leaves inputs untouched;
/// `raise_error` rejects any document whose query+document token count exceeds
/// the maximum with upstream's error message.
fn apply_rerank_token_limit(
    query: &str,
    documents: &[String],
    mode: RerankTokenLimitMode,
    max_token: usize,
) -> Result<Vec<String>> {
    match mode {
        RerankTokenLimitMode::Passthrough => Ok(documents.to_vec()),
        RerankTokenLimitMode::Truncate => {
            let query_tokens = crate::chunk::tokenizer::token_count(query);
            let budget = max_token.saturating_sub(query_tokens);
            Ok(documents
                .iter()
                .map(|text| truncate_to_token_budget(text, budget))
                .collect())
        }
        RerankTokenLimitMode::RaiseError => {
            let query_tokens = crate::chunk::tokenizer::token_count(query);
            for (index, text) in documents.iter().enumerate() {
                let input_tokens = query_tokens + crate::chunk::tokenizer::token_count(text);
                if input_tokens > max_token {
                    anyhow::bail!(
                        "Rerank input at document index {index} has {input_tokens} tokens, exceeding the configured maximum of {max_token}. {RERANKER_GUIDANCE}"
                    );
                }
            }
            Ok(documents.to_vec())
        }
    }
}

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
    /// BaiduYiyan/Wenxin Workshop rerank: AK/SK OAuth token or access token,
    /// POST `.../wenxinworkshop/reranker/{model}` with `results`.
    Baidu,
    /// SiliconFlow rerank: `/rerank` with upstream's extra payload fields
    /// (`return_documents`, `max_chunks_per_doc`, `overlap_tokens`).
    SiliconFlow,
    /// HuggingFace TEI rerank (upstream `HuggingfaceRerank`): `/rerank` with
    /// `{query, texts, raw_scores: false, truncate: false}` in batches of 8 and
    /// a bare `[{index, score}]` response array.
    HuggingFace,
    /// Cohere v1 rerank (upstream `CoHereRerank`): `/v1/rerank` with an
    /// explicit `return_documents: false` flag (the Cohere SDK always sends it).
    Cohere,
    /// Xinference rerank (upstream `XInferenceRerank`): `return_documents` /
    /// `return_len` flags instead of `top_n`, and no Authorization header when
    /// the key is empty or the placeholder `x`.
    Xinference,
}

/// Upstream `ensure_v1` version probe: a URL already carrying a `v<digit>`
/// path segment keeps its path and gets `/rerank` appended instead of a second
/// version prefix (e.g. Zhipu `/api/paas/v4`, Novita `/v3/openai`).
fn base_has_version_segment(base_url: &str) -> bool {
    reqwest::Url::parse(base_url).is_ok_and(|url| {
        url.path().split('/').any(|segment| {
            let mut chars = segment.chars();
            matches!(chars.next(), Some('v'))
                && chars.next().is_some_and(|c| c.is_ascii_digit())
        })
    })
}

/// Upstream HuggingfaceRerank: add `http://` when the base has no scheme and
/// append `/rerank` only when it is not already an endpoint.
fn huggingface_rerank_endpoint(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let base = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };
    if base.ends_with("/rerank") {
        base
    } else {
        format!("{base}/rerank")
    }
}

/// Upstream XInferenceRerank resolves any base without `/rerank` to the
/// origin's `/v1/rerank` (via `urljoin(base, "/v1/rerank")`).
fn xinference_rerank_endpoint(base_url: &str) -> String {
    if base_url.to_ascii_lowercase().contains("/rerank") {
        return base_url.to_string();
    }
    match base_url.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split(['/', '?', '#']).next().unwrap_or(rest);
            format!("{scheme}://{host}/v1/rerank")
        }
        None => format!("{}/v1/rerank", base_url.trim_end_matches('/')),
    }
}

/// Upstream LocalAIRerank keeps a full /rerank endpoint, otherwise
/// urljoin(base_url, "/rerank") replaces the base path with /rerank.
fn localai_rerank_endpoint(base_url: &str) -> String {
    if base_url.to_ascii_lowercase().contains("/rerank") {
        return base_url.to_string();
    }
    match base_url.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split('/').next().unwrap_or(rest);
            format!("{scheme}://{host}/rerank")
        }
        None => format!("{}/rerank", base_url.trim_end_matches('/')),
    }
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
    /// Optional RAGFlow provider/factory name (selects provider-native
    /// protocols such as HuggingFace TEI that are not distinguishable by URL).
    provider: Option<String>,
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
            provider: None,
            client: if crate::common::cmd_timeout::is_local_model_endpoint(base_url) {
                // A local reranker (llama.cpp / vLLM / a GPU box on the LAN) can be
                // slow; like local chat models it must not be cut off by a timeout.
                crate::common::cmd_timeout::model_client_for(base_url)
            } else {
                reqwest::Client::builder()
                    .connect_timeout(std::time::Duration::from_secs(5))
                    .timeout(std::time::Duration::from_secs(30))
                    .redirect(crate::common::cmd_timeout::safe_redirect_policy())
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
        let model = crate::model_meta::strip_model_instance_suffix(model.trim());
        self.model = (!model.is_empty()).then(|| model.to_string());
        self
    }

    /// Name the RAGFlow provider/factory so provider-native protocols (e.g.
    /// HuggingFace TEI) can be selected even when the base URL has no hint.
    pub fn with_provider(mut self, provider: &str) -> Self {
        let provider = provider.trim();
        self.provider = (!provider.is_empty()).then(|| provider.to_string());
        self
    }

    fn normalized_provider(&self) -> String {
        self.provider
            .as_deref()
            .map(crate::providers::normalize_provider_name)
            .unwrap_or_default()
    }

    /// Upstream provider classes that do not read a token count from the
    /// response compute one locally (`num_tokens_from_string` over the query
    /// and/or documents). Returns `Some(include_query)` when such a local
    /// fallback applies, or `None` when the provider reports usage itself
    /// (Voyage, SiliconFlow, BaiduYiyan, 302.AI, DashScope) and should report 0
    /// rather than a locally estimated count.
    fn local_usage_includes_query(&self, protocol: RerankProtocol) -> Option<bool> {
        let provider = self.normalized_provider();
        let base = self.base_url.to_ascii_lowercase();
        match protocol {
            RerankProtocol::Nvidia | RerankProtocol::Cohere | RerankProtocol::Mws => Some(true),
            RerankProtocol::OpenAi => {
                let jina_family = matches!(
                    provider.as_str(),
                    "jina" | "greenpt" | "novitaai" | "giteeai" | "jiekouai"
                ) || base.contains("jina.ai")
                    || base.contains("greenpt.ai")
                    || base.contains("novita.ai")
                    || base.contains("moark.com")
                    || base.contains("jiekou.ai");
                if jina_family {
                    Some(true)
                } else if provider == "302ai" || base.contains("302.ai") {
                    None
                } else {
                    Some(false)
                }
            }
            _ => None,
        }
    }

    fn protocol(&self) -> RerankProtocol {
        // A Bedrock JSON key is unambiguous: `auth_mode`/`bedrock_*` fields are
        // part of upstream `BedrockRerank`'s key protocol.
        if bedrock_rerank_key(self.api_key.as_deref()).is_some() {
            return RerankProtocol::Bedrock;
        }
        if baidu_rerank_key(self.api_key.as_deref())
            || self
                .base_url
                .to_ascii_lowercase()
                .contains("qianfan.baidubce.com")
            || self
                .base_url
                .to_ascii_lowercase()
                .contains("aip.baidubce.com")
            || self
                .base_url
                .to_ascii_lowercase()
                .contains("wenxinworkshop")
        {
            return RerankProtocol::Baidu;
        }
        let provider = self.normalized_provider();
        let base = self.base_url.to_ascii_lowercase();
        if base.contains("siliconflow") || provider.starts_with("siliconflow") {
            return RerankProtocol::SiliconFlow;
        }
        // An MWS project root (`/projects/<project>`) is unambiguous; upstream
        // `MWSRerank` addresses `/cohere/v2/rerank` under it.
        if provider == "mws"
            || crate::mws::normalize_mws_project_url(Some(&self.base_url)).is_ok()
        {
            return RerankProtocol::Mws;
        }
        // Upstream CoHereRerank always requests `return_documents=False`; Cohere
        // hosts (including the /compatibility/v1 base) and the Cohere factory use
        // that payload.
        if base.contains("cohere.com")
            || provider == "cohere"
            || provider == "vllm"
        {
            return RerankProtocol::Cohere;
        }
        // DashScope (Tongyi) rerank uses the native TextReRank REST API rather
        // than an OpenAI-compatible /rerank endpoint.
        if base.contains("dashscope")
            || base.contains("/services/rerank/")
            || provider == "tongyiqianwen"
            || provider == "dashscope"
        {
            return RerankProtocol::DashScope;
        }
        // Voyage AI names the coverage parameter `top_k`; `top_n` is ignored or
        // rejected, so it gets its own body shape.
        if base.contains("voyageai.com") || provider == "voyageai" {
            return RerankProtocol::Voyage;
        }
        if provider.contains("huggingface") {
            return RerankProtocol::HuggingFace;
        }
        if provider == "xinference" {
            return RerankProtocol::Xinference;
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
            || provider == "nvidia"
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
        if self.protocol() == RerankProtocol::Cohere
            && self.base_url.to_ascii_lowercase().contains("cohere.com")
        {
            // Upstream `CoHereRerank` uses the Cohere v1 rerank endpoint.
            let origin = match self.base_url.split_once("://") {
                Some((scheme, rest)) => {
                    let host = rest.split('/').next().unwrap_or(rest);
                    format!("{scheme}://{host}")
                }
                None => "https://api.cohere.com".to_string(),
            };
            return format!("{origin}/v1/rerank");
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
        if self.protocol() == RerankProtocol::HuggingFace {
            return huggingface_rerank_endpoint(&self.base_url);
        }
        if self.protocol() == RerankProtocol::Xinference {
            return xinference_rerank_endpoint(&self.base_url);
        }
        if self.protocol() == RerankProtocol::SiliconFlow {
            let base = self.base_url.trim().trim_end_matches('/');
            if base.is_empty() {
                return "https://api.siliconflow.cn/v1/rerank".to_string();
            }
            if base.to_ascii_lowercase().contains("/rerank") {
                return base.to_string();
            }
            return format!("{base}/rerank");
        }
        if self.base_url.ends_with("/rerank") {
            return self.base_url.clone();
        }
        let provider = self.normalized_provider();
        let lower_base = self.base_url.to_ascii_lowercase();
        // Upstream GiteeRerank defaults to the Moark endpoint while the
        // shared GiteeAI provider preset base still points at ai.gitee.com.
        if provider == "giteeai" && (lower_base.is_empty() || lower_base.contains("ai.gitee.com")) {
            return "https://api.moark.com/v1/rerank".to_string();
        }
        // Upstream LocalAIRerank uses urljoin(base_url, "/rerank"), which
        // resolves to the origin's /rerank path unless a full endpoint is given.
        if provider == "localai" {
            return localai_rerank_endpoint(&self.base_url);
        }
        // Upstream GreenPTRerank appends /rerank to the configured base.
        if (provider == "greenpt" || lower_base.contains("greenpt.ai"))
            && !lower_base.ends_with("/rerank")
        {
            return format!("{}/rerank", self.base_url.trim_end_matches('/'));
        }
        // Upstream NewAPIRerank builds `urljoin(base + "/", "rerank")`: a
        // bare-root base targets `/rerank` (no implicit `/v1`), while base
        // paths such as `/v1` are preserved (`/v1/rerank`).
        if provider == "newapi" {
            if lower_base.contains("/rerank") {
                return self.base_url.clone();
            }
            return format!("{}/rerank", self.base_url.trim_end_matches('/'));
        }
        // Upstream `OpenAI_APIRerank` joins the base with `rerank`: a bare-root
        // `OpenAI-API-Compatible` base targets `/rerank` (no implicit `/v1`),
        // versioned or custom bases keep their path (`/v1/rerank`), and a full
        // `/rerank` endpoint is kept as configured.
        if matches!(
            provider.as_str(),
            "openaiapicompatible" | "futurmix" | "ragcon"
        ) {
            if lower_base.contains("/rerank") {
                return self.base_url.clone();
            }
            return format!("{}/rerank", self.base_url.trim_end_matches('/'));
        }
        if self.base_url.ends_with("/v1") || base_has_version_segment(&self.base_url) {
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
        // Upstream NvidiaRerank defaults to NVIDIA's retrieval host; the shared
        // NVIDIA provider preset base points at integrate.api.nvidia.com (chat/embed).
        let configured = self.base_url.trim().trim_end_matches('/');
        let base = if configured.is_empty()
            || configured.to_ascii_lowercase().contains("integrate.api.nvidia.com")
        {
            "https://ai.api.nvidia.com/v1/retrieval/nvidia".to_string()
        } else {
            configured.to_string()
        };
        match self.model.as_deref() {
            Some("nvidia/nv-rerankqa-mistral-4b-v3") => {
                format!("{base}/nv-rerankqa-mistral-4b-v3/reranking")
            }
            _ => format!("{base}/reranking"),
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

    fn baidu_embed_root(base_url: &str) -> String {
        let base = base_url.trim().trim_end_matches('/');
        if base.is_empty()
            || base.contains("qianfan.baidubce.com")
            || base.contains("aip.baidubce.com")
        {
            "https://aip.baidubce.com".to_string()
        } else {
            base.to_string()
        }
    }

    /// HuggingFace TEI rerank (upstream `HuggingfaceRerank`): batches of 8,
    /// body `{query, texts, raw_scores: false, truncate: false}`, response is a
    /// bare array `[{index, score}]`; missing entries keep score 0.0.
    /// Upstream posts without an Authorization header, catches per-batch
    /// failures and raises the last one after every batch was attempted.
    async fn huggingface_rerank(
        &self,
        query: &str,
        documents: &[String],
        top_k: usize,
    ) -> Result<Vec<(usize, f32)>> {
        let url = self.endpoint();
        let mut scores = vec![0.0_f32; documents.len()];
        let mut last_error: Option<anyhow::Error> = None;
        for (offset, batch) in documents.chunks(8).enumerate() {
            let batch_number = offset / 8 + 1;
            match self
                .huggingface_rerank_batch(&url, query, batch, batch_number)
                .await
            {
                Ok(batch_scores) => {
                    for (index, score) in batch_scores.into_iter().enumerate() {
                        scores[offset + index] = score;
                    }
                }
                Err(error) => last_error = Some(error),
            }
        }
        if let Some(error) = last_error {
            return Err(error);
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

    async fn huggingface_rerank_batch(
        &self,
        url: &str,
        query: &str,
        batch: &[String],
        batch_number: usize,
    ) -> Result<Vec<f32>> {
        let body = serde_json::json!({
            "query": query,
            "texts": batch,
            "raw_scores": false,
            "truncate": false,
        });
        // Upstream `HuggingfaceRerank.post` sends only Content-Type.
        let resp = self.client.post(url).json(&body).send().await.map_err(|error| {
            anyhow::anyhow!(
                "HuggingFace rerank batch {batch_number} request failed: {}. {RERANKER_GUIDANCE}",
                error.without_url()
            )
        })?;
        let status = resp.status();
        let json: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
            resp,
            crate::common::cmd_timeout::body_limit_bytes(),
            "HuggingFace rerank",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "HuggingFace rerank batch {batch_number} response failed (HTTP {status}): {error}. {RERANKER_GUIDANCE}"
            )
        })?;
        if !status.is_success() {
            anyhow::bail!(
                "HuggingFace rerank batch {batch_number} returned HTTP {status}: {json}. {RERANKER_GUIDANCE}"
            );
        }
        parse_hf_rerank_batch(&json, batch.len())
    }

    async fn baidu_access_token(&self, root: &str) -> Result<String> {
        let raw = self
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("BaiduYiyan rerank requires a key. {RERANKER_GUIDANCE}")
            })?;
        if let Ok(serde_json::Value::Object(object)) =
            serde_json::from_str::<serde_json::Value>(raw)
        {
            let ak = object
                .get("yiyan_ak")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            let sk = object
                .get("yiyan_sk")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if ak.is_empty() || sk.is_empty() {
                anyhow::bail!(
                    "BaiduYiyan rerank key JSON must contain non-empty yiyan_ak and yiyan_sk. {RERANKER_GUIDANCE}"
                );
            }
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
                        "BaiduYiyan rerank OAuth token request failed: {}. {RERANKER_GUIDANCE}",
                        error.without_url()
                    )
                })?;
            let status = response.status();
            let body: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
                response,
                crate::common::cmd_timeout::body_limit_bytes(),
                "BaiduYiyan rerank OAuth",
            )
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "BaiduYiyan rerank OAuth response could not be read as JSON: {error}. {RERANKER_GUIDANCE}"
                )
            })?;
            if !status.is_success() {
                anyhow::bail!(
                    "BaiduYiyan rerank OAuth token request returned HTTP {status}. {RERANKER_GUIDANCE}"
                );
            }
            if let Some(error) = body.get("error").and_then(serde_json::Value::as_str) {
                let description = body
                    .get("error_description")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("");
                anyhow::bail!(
                    "BaiduYiyan rerank OAuth token request failed: {error} {description}. {RERANKER_GUIDANCE}"
                );
            }
            return body
                .get("access_token")
                .and_then(serde_json::Value::as_str)
                .filter(|token| !token.is_empty())
                .map(str::to_string)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "BaiduYiyan rerank OAuth response is missing access_token. {RERANKER_GUIDANCE}"
                    )
                });
        }
        if let Ok(serde_json::Value::String(token)) = serde_json::from_str::<serde_json::Value>(raw)
        {
            if !token.trim().is_empty() {
                return Ok(token);
            }
            anyhow::bail!("BaiduYiyan rerank requires a non-empty key. {RERANKER_GUIDANCE}");
        }
        Ok(raw.to_string())
    }

    /// BaiduYiyan/Wenxin Workshop rerank (upstream BaiduYiyanRerank via the
    /// qianfan SDK): AK/SK OAuth token or plain access token, then POST
    /// /rpc/2.0/ai_custom/v1/wenxinworkshop/reranker/{model}?access_token=...
    /// with query/documents/top_n and a results array. Upstream initializes all
    /// ranks to zero and ignores malformed result entries, so missing or
    /// invalid entries keep zero scores.
    async fn baidu_rerank(
        &self,
        query: &str,
        documents: &[String],
        top_k: usize,
    ) -> Result<RerankOutcome> {
        let model = self
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "BaiduYiyan rerank requires a model name (for example bce-reranker-base_v1). {RERANKER_GUIDANCE}"
                )
            })?;
        let root = Self::baidu_embed_root(&self.base_url);
        let token = self.baidu_access_token(&root).await?;
        let url = format!("{root}/rpc/2.0/ai_custom/v1/wenxinworkshop/reranker/{model}");
        let body = serde_json::json!({
            "query": query,
            "documents": documents,
            "top_n": documents.len(),
        });
        let response = self
            .client
            .post(&url)
            .query(&[("access_token", token.as_str())])
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "BaiduYiyan rerank request failed: {}. {RERANKER_GUIDANCE}",
                    error.without_url()
                )
            })?;
        let status = response.status();
        let json: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "BaiduYiyan rerank API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "BaiduYiyan rerank response could not be read as JSON (HTTP {status}): {error}. {RERANKER_GUIDANCE}"
            )
        })?;
        let api_error = json
            .get("error_code")
            .and_then(serde_json::Value::as_i64)
            .filter(|code| *code != 0);
        if api_error.is_some() || !status.is_success() {
            let message = json
                .get("error_msg")
                .and_then(serde_json::Value::as_str)
                .or_else(|| json.get("message").and_then(serde_json::Value::as_str))
                .unwrap_or("Unknown error");
            let code = api_error
                .map(|value| value.to_string())
                .unwrap_or_else(|| "none".into());
            anyhow::bail!(
                "BaiduYiyan rerank API error ({status}, error_code {code}): {message}. {RERANKER_GUIDANCE}"
            );
        }
        let mut scores = vec![0.0f32; documents.len()];
        if let Some(results) = json.get("results").and_then(serde_json::Value::as_array) {
            for result in results {
                let index = result.get("index").and_then(serde_json::Value::as_u64);
                let score = result
                    .get("relevance_score")
                    .and_then(serde_json::Value::as_f64);
                if let (Some(index), Some(score)) = (index, score) {
                    if let Some(slot) = scores.get_mut(index as usize) {
                        *slot = score as f32;
                    }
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
        Ok(RerankOutcome {
            ranked,
            usage: parse_rerank_usage(&json),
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
            "assume_role" => env_credentials(&fields.region, "assume_role")?,
            "iam_role" => {
                let role_arn = fields.role_arn.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("Bedrock aws_role_arn must be provided in the key")
                })?;
                assume_role(&fields.region, role_arn).await?
            }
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

impl RemoteReranker {
    /// Re-rank and surface provider-reported token usage when the endpoint
    /// returns it.
    pub async fn rerank_with_usage(
        &self,
        query: &str,
        documents: &[String],
        top_k: usize,
    ) -> Result<RerankOutcome> {
        if documents.is_empty() || top_k == 0 {
            return Ok(RerankOutcome {
                ranked: Vec::new(),
                usage: None,
            });
        }
        // Upstream `Base.similarity` short-circuits an empty query before any
        // token-limit or backend call and returns a zero score per document.
        if query.is_empty() {
            let count = top_k.min(documents.len());
            return Ok(RerankOutcome {
                ranked: (0..count).map(|index| (index, 0.0)).collect(),
                usage: None,
            });
        }
        let token_mode = rerank_token_limit_mode()?;
        let limited_documents =
            apply_rerank_token_limit(query, documents, token_mode, MAX_RERANK_TOKEN)?;
        let documents = limited_documents.as_slice();
        let protocol = self.protocol();
        if protocol == RerankProtocol::Bedrock {
            return Ok(RerankOutcome {
                ranked: self.bedrock_rerank(query, documents, top_k).await?,
                // Upstream BedrockRerank counts query + documents locally.
                usage: local_rerank_tokens(query, documents, true),
            });
        }
        if protocol == RerankProtocol::Baidu {
            return self.baidu_rerank(query, documents, top_k).await;
        }
        if protocol == RerankProtocol::HuggingFace {
            return Ok(RerankOutcome {
                ranked: self.huggingface_rerank(query, documents, top_k).await?,
                // Upstream HuggingfaceRerank counts documents locally.
                usage: local_rerank_tokens(query, documents, false),
            });
        }
        let url = if protocol == RerankProtocol::Mws {
            // Upstream MWSRerank validates the bearer token and resolves the
            // project root to `/cohere/v2/rerank` at construction time.
            crate::mws::require_mws_token(self.api_key.as_deref())?;
            crate::mws::mws_api_url(Some(&self.base_url), "cohere/v2/rerank")?
        } else {
            self.endpoint()
        };
        let mut body = match protocol {
            RerankProtocol::OpenAi | RerankProtocol::Mws => serde_json::json!({
                "query": query,
                "documents": documents,
                // RAGFlow asks every provider for scores covering all input
                // documents, then sorts and takes top-k locally.
                "top_n": documents.len(),
            }),
            RerankProtocol::Cohere => serde_json::json!({
                "query": query,
                "documents": documents,
                "top_n": documents.len(),
                // Upstream CoHereRerank always passes return_documents=False.
                "return_documents": false,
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
            RerankProtocol::DashScope => {
                // Upstream QWenRerank defaults an omitted/empty model to
                // `gte-rerank-v2`.
                let model = self
                    .model
                    .as_deref()
                    .map(str::trim)
                    .filter(|model| !model.is_empty())
                    .unwrap_or("gte-rerank-v2")
                    .to_string();
                // qwen3-rerank rejects `return_documents`; upstream omits it
                // for that model family and sends false for gte-rerank-v2.
                let mut parameters = serde_json::json!({"top_n": documents.len()});
                if !model.starts_with("qwen3-rerank") {
                    parameters["return_documents"] = serde_json::Value::Bool(false);
                }
                serde_json::json!({
                    "model": model,
                    "input": {"query": query, "documents": documents},
                    "parameters": parameters,
                })
            }
            RerankProtocol::Voyage => serde_json::json!({
                "query": query,
                "documents": documents,
                "top_k": documents.len(),
            }),
            RerankProtocol::SiliconFlow => serde_json::json!({
                "model": self.model.clone().unwrap_or_default(),
                "query": query,
                "documents": documents,
                "top_n": documents.len(),
                "return_documents": false,
                "max_chunks_per_doc": 1024,
                "overlap_tokens": 80,
            }),
            RerankProtocol::Xinference => serde_json::json!({
                "model": self.model.clone().unwrap_or_default(),
                "query": query,
                "return_documents": "true",
                "return_len": "true",
                "documents": documents,
            }),
            RerankProtocol::Bedrock
            | RerankProtocol::Baidu
            | RerankProtocol::HuggingFace => {
                unreachable!("Bedrock/Baidu/HuggingFace are dispatched before the HTTP body")
            }
        };
        if matches!(
            protocol,
            RerankProtocol::OpenAi
                | RerankProtocol::Cohere
                | RerankProtocol::Mws
                | RerankProtocol::Voyage
        ) && let Some(model) = &self.model
        {
            body["model"] = serde_json::Value::String(model.clone());
        }

        let mut req = self.client.post(&url).json(&body);
        if protocol == RerankProtocol::Xinference {
            req = req.header("accept", "application/json");
        }
        if let Some(ref key) = self.api_key {
            let omit_placeholder = protocol == RerankProtocol::Xinference
                && (key.trim().is_empty() || key.trim() == "x");
            if !omit_placeholder {
                req = req.bearer_auth(key);
            }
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

        let usage = parse_rerank_usage(&json).or_else(|| {
            self.local_usage_includes_query(protocol)
                .and_then(|include_query| local_rerank_tokens(query, documents, include_query))
        });
        let mut ranked = match protocol {
            RerankProtocol::OpenAi
            | RerankProtocol::Cohere
            | RerankProtocol::Voyage
            | RerankProtocol::SiliconFlow
            | RerankProtocol::Xinference => {
                parse_rerank_results(&json, documents.len())?
            }
            RerankProtocol::Nvidia => parse_nvidia_rankings(&json, documents.len())?,
            RerankProtocol::Mws => parse_mws_rerank_results(&json, documents.len())?,
            RerankProtocol::DashScope => parse_dashscope_rerank_results(&json, documents.len())?,
            RerankProtocol::Bedrock
            | RerankProtocol::Baidu
            | RerankProtocol::HuggingFace => {
                unreachable!("Bedrock/Baidu/HuggingFace are dispatched before the HTTP body")
            }
        };
        normalize_rerank_scores(&mut ranked);
        ranked.sort_by(|left, right| {
            right
                .1
                .partial_cmp(&left.1)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        ranked.truncate(top_k.min(documents.len()));
        Ok(RerankOutcome { ranked, usage })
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
        Ok(self.rerank_with_usage(query, documents, top_k).await?.ranked)
    }

    async fn rerank_with_usage(
        &self,
        query: &str,
        documents: &[String],
        top_k: usize,
    ) -> Result<RerankOutcome> {
        RemoteReranker::rerank_with_usage(self, query, documents, top_k).await
    }
}

/// BaiduYiyan rerank key detection: a JSON object carrying yiyan_ak/yiyan_sk.
fn baidu_rerank_key(api_key: Option<&str>) -> bool {
    let Some(raw) = api_key else {
        return false;
    };
    matches!(
        serde_json::from_str::<serde_json::Value>(raw.trim()),
        Ok(serde_json::Value::Object(object))
            if object.get("yiyan_ak").is_some() || object.get("yiyan_sk").is_some()
    )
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
    if !valid_region(&region) {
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

/// TEI rerank batch response: bare array of `{index, score}`. Missing entries
/// keep 0.0 (upstream zero-initializes the score array); invalid indices or
/// non-finite scores fail with actionable guidance.
fn parse_hf_rerank_batch(json: &serde_json::Value, batch_len: usize) -> Result<Vec<f32>> {
    let entries = json.as_array().ok_or_else(|| {
        anyhow::anyhow!(
            "Invalid HuggingFace rerank response: expected a JSON array of {{index, score}}. {RERANKER_GUIDANCE}"
        )
    })?;
    let mut scores = vec![0.0_f32; batch_len];
    for entry in entries {
        let index = entry
            .get("index")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Invalid HuggingFace rerank response: entry missing integer index. {RERANKER_GUIDANCE}"
                )
            })? as usize;
        let score = entry
            .get("score")
            .and_then(serde_json::Value::as_f64)
            .filter(|value| value.is_finite())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Invalid HuggingFace rerank response: entry {index} missing finite score. {RERANKER_GUIDANCE}"
                )
            })? as f32;
        if index >= batch_len {
            anyhow::bail!(
                "Invalid HuggingFace rerank response: index {index} out of range for {batch_len} texts. {RERANKER_GUIDANCE}"
            );
        }
        scores[index] = score;
    }
    Ok(scores)
}

fn rerank_usage_u64(value: Option<&serde_json::Value>) -> u64 {
    match value {
        Some(serde_json::Value::Number(number)) => number
            .as_u64()
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|value| value.is_finite() && *value >= 0.0)
                    .map(|value| value.trunc() as u64)
            })
            .unwrap_or_default(),
        Some(serde_json::Value::String(text)) => text
            .trim()
            .parse::<u64>()
            .or_else(|_| {
                text.trim()
                    .parse::<f64>()
                    .map(|value| value.max(0.0).trunc() as u64)
            })
            .unwrap_or_default(),
        _ => 0,
    }
}

fn rerank_usage_field(object: &serde_json::Value, names: &[&str]) -> u64 {
    names
        .iter()
        .map(|name| rerank_usage_u64(object.get(*name)))
        .find(|value| *value > 0)
        .unwrap_or_default()
}

fn rerank_usage_fields(object: &serde_json::Value) -> (u64, u64, u64) {
    (
        rerank_usage_field(
            object,
            &["prompt_tokens", "input_tokens", "promptTokens", "inputTokens"],
        ),
        rerank_usage_field(
            object,
            &[
                "completion_tokens",
                "output_tokens",
                "completionTokens",
                "outputTokens",
            ],
        ),
        rerank_usage_field(object, &["total_tokens", "totalTokens"]),
    )
}

/// Extract provider-reported token usage from a rerank response.
///
/// Mirrors upstream `usage_from_response` (OpenAI/OpenRouter/Moark `usage`,
/// snake_case or camelCase) and `total_token_count_from_response`'s Cohere v2
/// `meta.tokens` / `meta.billed_units.input_tokens` layouts. Returns `None` when
/// the response carries no usable count instead of reporting a zero-token
/// rerank.
fn parse_rerank_usage(json: &serde_json::Value) -> Option<TokenUsage> {
    let (mut prompt, mut completion, mut total) = (0, 0, 0);
    if let Some(usage) = json.get("usage").filter(|value| value.is_object()) {
        (prompt, completion, total) = rerank_usage_fields(usage);
    }
    if prompt == 0 && completion == 0 && total == 0 {
        if let Some(tokens) = json.pointer("/meta/tokens").filter(|value| value.is_object()) {
            (prompt, completion, total) = rerank_usage_fields(tokens);
        }
    }
    if prompt == 0
        && completion == 0
        && total == 0
        && let Some(metadata) = json
            .get("usage_metadata")
            .or_else(|| json.get("usageMetadata"))
            .filter(|value| value.is_object())
    {
        (prompt, completion, total) = rerank_usage_fields(metadata);
    }
    if prompt == 0
        && completion == 0
        && total == 0
        && let Some(billed) = json
            .pointer("/meta/billed_units")
            .filter(|value| value.is_object())
    {
        (prompt, completion, total) = rerank_usage_fields(billed);
    }
    TokenUsage {
        prompt_tokens: prompt,
        completion_tokens: completion,
        total_tokens: total,
    }
    .normalized()
}

/// Local token estimate matching upstream `num_tokens_from_string` fallbacks.
/// `include_query` mirrors providers that count query + documents (Jina family,
/// Cohere, MWS, NVIDIA, Bedrock) vs documents only (OpenAI-compatible/local
/// adapters, HuggingFace, RAGcon, New API, GPUStack, XInference, LocalAI).
fn local_rerank_tokens(
    query: &str,
    documents: &[String],
    include_query: bool,
) -> Option<TokenUsage> {
    let mut total = if include_query {
        crate::chunk::tokenizer::token_count(query) as u64
    } else {
        0
    };
    for document in documents {
        total += crate::chunk::tokenizer::token_count(document) as u64;
    }
    if total == 0 {
        return None;
    }
    Some(TokenUsage {
        prompt_tokens: total,
        completion_tokens: 0,
        total_tokens: total,
    })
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


