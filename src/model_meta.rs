//! Provider-aware model discovery and credential normalization.
//!
//! This module follows the observable model-list behavior of RAGFlow
//! `rag/llm/model_meta.py` while keeping inference clients in Rust. Providers
//! without a special discovery dialect use the OpenAI-compatible `/v1/models`
//! contract, which covers hosted gateways and self-hosted vLLM-style servers.

use crate::Result;
use crate::api::tenant_models::ModelCapability;
use reqwest::{Client, Url};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

const DEFAULT_MAX_TOKENS: u64 = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderDialect {
    VolcEngine,
    Ollama,
    LocalAi,
    Xinference,
    OpenRouter,
    Vllm,
    LmStudio,
    NewApi,
    Replicate,
    HuggingFace,
    GreenPt,
    Synthorai,
    AimlApi,
    Nvidia,
    Mws,
    FunAsr,
    Hubris,
    Bedrock,
    BaiduYiyan,
    OpenAiCompatible,
}

impl ProviderDialect {
    pub fn from_provider(provider_id: &str, provider_name: &str) -> Self {
        // Provider-specific discovery formats (RAGFlow's per-provider
        // `ModelMeta` subclasses) take precedence over the generic preset
        // dialect: their catalogue endpoints and parsers are distinct from the
        // OpenAI-compatible contract.
        if let Some(dialect) = Self::provider_specific(provider_id, provider_name) {
            return dialect;
        }
        // The provider catalog (mirroring RAGFlow conf/llm_factories.json) knows
        // the exact dialect of every factory; fall back to name/id heuristics.
        if let Some(preset) = crate::providers::provider_preset(provider_id) {
            return preset.dialect;
        }
        if let Some(preset) = crate::providers::provider_preset_by_name(provider_name) {
            return preset.dialect;
        }
        Self::from_provider_heuristic(provider_id, provider_name)
    }

    /// Map providers that implement a dedicated `ModelMeta` subclass in
    /// RAGFlow `rag/llm/model_meta.py` onto their discovery dialect.
    fn provider_specific(provider_id: &str, provider_name: &str) -> Option<Self> {
        let id = normalize_provider_name(provider_id);
        let name = normalize_provider_name(provider_name);
        let matches = |aliases: &[&str]| {
            aliases
                .iter()
                .any(|alias| id == *alias || name == *alias)
        };
        if matches(&["huggingface"]) {
            return Some(Self::HuggingFace);
        }
        if matches(&["greenpt"]) {
            return Some(Self::GreenPt);
        }
        if matches(&["synthorai"]) {
            return Some(Self::Synthorai);
        }
        if matches(&["aimlapi", "aimlapicom"]) {
            return Some(Self::AimlApi);
        }
        if matches(&["nvidia"]) {
            return Some(Self::Nvidia);
        }
        if matches(&["mws"]) {
            return Some(Self::Mws);
        }
        if matches(&["funasr"]) {
            return Some(Self::FunAsr);
        }
        if matches(&["hubris"]) {
            return Some(Self::Hubris);
        }
        if matches(&["bedrock"]) {
            return Some(Self::Bedrock);
        }
        if matches(&["baiduyiyan", "qianfan", "baidu"]) {
            return Some(Self::BaiduYiyan);
        }
        None
    }

    /// Legacy heuristic path, kept for providers outside the catalog.
    fn from_provider_heuristic(provider_id: &str, provider_name: &str) -> Self {
        let normalized_id = normalize_provider_name(provider_id);
        let normalized_name = normalize_provider_name(provider_name);
        match normalized_id.as_str() {
            "volcengine" | "doubao" => Self::VolcEngine,
            "ollama" => Self::Ollama,
            "localai" => Self::LocalAi,
            "xinference" => Self::Xinference,
            "openrouter" => Self::OpenRouter,
            "vllm" => Self::Vllm,
            "lmstudio" => Self::LmStudio,
            "newapi" => Self::NewApi,
            "replicate" => Self::Replicate,
            "bedrock" => Self::Bedrock,
            "baiduyiyan" | "qianfan" | "baidu" => Self::BaiduYiyan,
            _ => match normalized_name.as_str() {
                "volcengine" | "doubao" => Self::VolcEngine,
                "ollama" => Self::Ollama,
                "localai" => Self::LocalAi,
                "xinference" => Self::Xinference,
                "openrouter" => Self::OpenRouter,
                "vllm" => Self::Vllm,
                "lmstudio" => Self::LmStudio,
                "newapi" => Self::NewApi,
                "replicate" => Self::Replicate,
                "bedrock" => Self::Bedrock,
                "baiduyiyan" | "qianfan" | "baidu" => Self::BaiduYiyan,
                _ => Self::OpenAiCompatible,
            },
        }
    }

    /// Append `/v1` to an origin-style base for dialects whose compatible
    /// routes live under `/v1`. Preserves explicit paths (e.g. VolcEngine's
    /// `/api/v3` or an OpenAI-compatible base that already ends in `/v1`).
    pub fn apply_v1_suffix(self, base: &str) -> String {
        let trimmed = base.trim().trim_end_matches('/');
        if trimmed.is_empty() {
            return String::new();
        }
        match self {
            Self::Ollama
            | Self::LocalAi
            | Self::Xinference
            | Self::Vllm
            | Self::LmStudio
            | Self::OpenAiCompatible => {
                let Ok(mut url) = reqwest::Url::parse(trimmed) else {
                    return trimmed.to_string();
                };
                if matches!(url.path(), "" | "/") {
                    url.set_path("/v1");
                    url.to_string().trim_end_matches('/').to_string()
                } else if !url.path().ends_with("/v1") && !url.path().contains("/v1/") {
                    // OpenAI-compatible aggregate bases may carry their own path
                    // (e.g. Azure deployments); leave those untouched.
                    trimmed.to_string()
                } else {
                    trimmed.to_string()
                }
            }
            _ => trimmed.to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiscoveredModel {
    pub name: String,
    pub model_types: Vec<ModelCapability>,
    pub features: Vec<String>,
    pub max_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

impl DiscoveredModel {
    fn inferred(name: String) -> Self {
        Self {
            model_types: infer_openai_model_types(&name),
            name,
            features: Vec::new(),
            max_tokens: DEFAULT_MAX_TOKENS,
            status: None,
        }
    }
}

pub fn normalize_provider_api_key(
    provider_id: &str,
    provider_name: &str,
    api_key: Option<&str>,
) -> Option<String> {
    // Explicitly configured key wins; otherwise consult the provider's
    // recommended environment variable (e.g. ZHIPU_API_KEY, DEEPSEEK_API_KEY).
    let key = raw_provider_api_key(provider_id, provider_name, api_key)?;
    let dialect = ProviderDialect::from_provider(provider_id, provider_name);
    let field = match dialect {
        ProviderDialect::VolcEngine => "ark_api_key",
        // OpenRouter JSON keys also carry optional provider_order routing; keep
        // the object intact so LlmClient can extract both values.
        ProviderDialect::OpenRouter => return Some(key),
        ProviderDialect::NewApi | ProviderDialect::Replicate => "api_key",
        _ => return Some(key),
    };
    normalize_json_secret(&key, field)
}

/// Resolve the configured or environment-provided credential before any
/// provider-specific JSON field extraction. Mirrors the common preamble of
/// RAGFlow's provider model discovery (`Base._get_api_key` overrides).
fn raw_provider_api_key(
    provider_id: &str,
    provider_name: &str,
    api_key: Option<&str>,
) -> Option<String> {
    match api_key {
        Some(key) if !key.trim().is_empty() => Some(key.to_string()),
        _ => {
            let env_name = crate::providers::provider_api_key_env(provider_id, provider_name)?;
            std::env::var(env_name)
                .ok()
                .filter(|key| !key.trim().is_empty())
        }
    }
}

/// Resolve a model-discovery credential the way `rag/llm/model_meta.py`
/// subclasses do (Base._get_api_key, VolcEngine, OpenRouter, New API,
/// Ollama/LocalAI). Inference keeps using `normalize_provider_api_key`, which
/// deliberately preserves OpenRouter's full JSON object for provider_order
/// routing and Google Cloud service-account payloads.
fn resolve_discovery_api_key(dialect: ProviderDialect, raw: Option<&str>) -> Option<String> {
    let raw = raw.filter(|key| !key.trim().is_empty())?;
    match dialect {
        ProviderDialect::Bedrock => return Some(raw.to_string()),
        ProviderDialect::BaiduYiyan => return None,
        ProviderDialect::OpenRouter => {
            let Ok(value) = serde_json::from_str::<Value>(raw) else {
                return Some(raw.to_string());
            };
            let Some(object) = value.as_object() else {
                return Some(raw.to_string());
            };
            return match object.get("api_key") {
                Some(Value::String(key)) if !key.is_empty() => Some(key.clone()),
                Some(value) if json_truthy(value) => Some(value.to_string()),
                _ => Some(raw.to_string()),
            };
        }
        ProviderDialect::NewApi | ProviderDialect::Replicate => {
            return normalize_json_secret(raw, "api_key").filter(|key| !key.is_empty());
        }
        ProviderDialect::VolcEngine => {
            let Ok(value) = serde_json::from_str::<Value>(raw) else {
                return Some(raw.to_string());
            };
            let Some(object) = value.as_object() else {
                return Some(raw.to_string());
            };
            return match object.get("ark_api_key") {
                None | Some(Value::Null) => None,
                Some(Value::String(key)) => (!key.is_empty()).then(|| key.clone()),
                Some(value) => Some(value.to_string()),
            };
        }
        _ => {}
    }
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return Some(raw.to_string());
    };
    let Some(object) = value.as_object() else {
        return Some(raw.to_string());
    };
    match object.get("api_key") {
        Some(Value::String(key)) if !key.is_empty() => Some(key.clone()),
        Some(value) if json_truthy(value) => Some(value.to_string()),
        _ => None,
    }
}

pub fn deserialize_optional_api_key<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        Some(Value::Object(value)) => serde_json::to_string(&value)
            .map(Some)
            .map_err(serde::de::Error::custom),
        Some(_) => Err(serde::de::Error::custom(
            "API key must be a string, object, or null",
        )),
    }
}

/// Normalize a provider base for the OpenAI-compatible inference clients.
///
/// Ollama, LocalAI, Xinference, vLLM and LM Studio publish their compatible
/// inference routes under `/v1` when the configured base is only an origin.
/// When the configured base is empty, the provider catalog preset supplies a
/// domestic-first default endpoint.
pub fn normalize_inference_base(provider_id: &str, provider_name: &str, api_base: &str) -> String {
    let trimmed = api_base.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        if let Some(default) = crate::providers::provider_default_base(provider_id, provider_name) {
            return crate::providers::provider_dialect(provider_id, provider_name)
                .apply_v1_suffix(&default)
                .to_string();
        }
        return String::new();
    }
    let dialect = ProviderDialect::from_provider(provider_id, provider_name);
    if !matches!(
        dialect,
        ProviderDialect::Ollama
            | ProviderDialect::LocalAi
            | ProviderDialect::Xinference
            | ProviderDialect::Vllm
            | ProviderDialect::LmStudio
    ) {
        return trimmed.to_string();
    }
    let Ok(mut url) = Url::parse(trimmed) else {
        return trimmed.to_string();
    };
    if !matches!(url.path(), "" | "/") {
        return trimmed.to_string();
    }
    url.set_path("/v1");
    url.to_string().trim_end_matches('/').to_string()
}

/// XunFei Spark's OpenAI-compatible endpoint expects its version identifiers
/// (`generalv3.5`, `max-32k`, `lite`, `generalv3`, `pro-128k`, `4.0Ultra`),
/// while RAGFlow's catalog exposes display names such as `Spark-Max`.
/// Mirrors `rag/llm/chat_model.py::SparkChat.__init__`.
/// RAGFlow model ids may carry an instance suffix separated by `___`
/// (e.g. `BAAI/bge-m3___default`); upstream provider classes call
/// `model_name.split("___")[0]` before sending the model to the endpoint.
pub fn strip_model_instance_suffix(model: &str) -> &str {
    model.split("___").next().unwrap_or(model)
}

pub fn normalize_chat_model_name(provider: Option<&str>, api_base: &str, model: &str) -> String {
    let model = strip_model_instance_suffix(model);
    let provider = provider.unwrap_or_default().to_ascii_lowercase();
    let base = api_base.to_ascii_lowercase();
    let is_spark = provider.contains("spark")
        || provider.contains("xunfei")
        || base.contains("xf-yun.com")
        || base.contains("spark-api-open");
    if provider.contains("baiduyiyan")
        || provider.contains("yiyan")
        || base.contains("qianfan")
        || base.contains("baidubce")
    {
        // Upstream BaiduYiyanChat lowercases the model name.
        return model.trim().to_ascii_lowercase();
    }
    if !is_spark {
        return model.to_string();
    }
    let trimmed = model.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "spark-max" => "generalv3.5".to_string(),
        "spark-max-32k" => "max-32k".to_string(),
        "spark-lite" => "lite".to_string(),
        "spark-pro" => "generalv3".to_string(),
        "spark-pro-128k" => "pro-128k".to_string(),
        "spark-4.0-ultra" | "spark-4.0ultra" => "4.0Ultra".to_string(),
        _ => trimmed.to_string(),
    }
}

pub async fn discover_provider_models(
    provider_id: &str,
    provider_name: &str,
    api_base: &str,
    api_key: Option<&str>,
    static_models: &[String],
) -> Result<Vec<DiscoveredModel>> {
    let dialect = ProviderDialect::from_provider(provider_id, provider_name);
    let raw_key = raw_provider_api_key(provider_id, provider_name, api_key);
    let normalized_key = resolve_discovery_api_key(dialect, raw_key.as_deref());
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .build()?;

    if dialect == ProviderDialect::Bedrock {
        // Upstream `provider_api_service.list_provider_models`: Bedrock only
        // fetches foundation models when the credential is a Bedrock API key
        // JSON config; other auth modes fall back to configured static models.
        return discover_bedrock_provider_models(
            &client,
            raw_key.as_deref(),
            static_models,
        )
        .await;
    }

    let remote = match dialect {
        ProviderDialect::BaiduYiyan => qianfan_discovered_models(),
        ProviderDialect::Ollama | ProviderDialect::LocalAi => {
            discover_ollama_models(
                &client,
                api_base,
                normalized_key.as_deref(),
                dialect == ProviderDialect::LocalAi,
            )
            .await?
        }
        ProviderDialect::Replicate => Vec::new(),
        ProviderDialect::Bedrock => Vec::new(),
        _ => discover_http_models(&client, dialect, api_base, normalized_key.as_deref()).await?,
    };

    let mut merged = BTreeMap::new();
    for name in static_models {
        let name = name.trim();
        if !name.is_empty() {
            merged.insert(
                name.to_string(),
                DiscoveredModel::inferred(name.to_string()),
            );
        }
    }
    for model in remote {
        merged.insert(model.name.clone(), model);
    }
    Ok(merged.into_values().collect())
}

const BEDROCK_FOUNDATION_MODELS: &str = "foundation-models?byInferenceType=ON_DEMAND";

fn bedrock_foundation_models_url(region: &str) -> String {
    format!("https://bedrock.{region}.amazonaws.com/{BEDROCK_FOUNDATION_MODELS}")
}

fn bedrock_api_key_config(raw: Option<&str>) -> Option<serde_json::Map<String, Value>> {
    let raw = raw?;
    let value: Value = serde_json::from_str(raw.trim()).ok()?;
    let object = value.as_object()?;
    if object.get("auth_mode").and_then(Value::as_str) != Some("bedrock_api_key") {
        return None;
    }
    Some(object.clone())
}

fn validate_bedrock_discovery_config(
    object: &serde_json::Map<String, Value>,
) -> Result<(String, String)> {
    let field = |name: &str| -> Option<String> {
        object
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
    };
    let Some(api_key) = field("bedrock_api_key") else {
        anyhow::bail!("Bedrock API key must be provided");
    };
    let Some(region) = field("bedrock_region") else {
        anyhow::bail!("Bedrock region must be provided in the key");
    };
    if !crate::aws_sigv4::valid_region(&region) {
        anyhow::bail!("Provided region_name '{region}' doesn't match a supported format.");
    }
    Ok((api_key, region))
}

fn parse_bedrock_models(raw: &Value) -> Vec<DiscoveredModel> {
    let Some(summaries) = raw.get("modelSummaries").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut models = Vec::new();
    for summary in summaries {
        let Some(summary) = summary.as_object() else {
            continue;
        };
        let Some(model_id) = summary
            .get("modelId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let input_modalities = string_array(summary.get("inputModalities"));
        let output_modalities = string_array(summary.get("outputModalities"));
        let inference_types = string_array(summary.get("inferenceTypesSupported"));
        let lifecycle_status = summary
            .get("modelLifecycle")
            .and_then(Value::as_object)
            .and_then(|lifecycle| lifecycle.get("status"))
            .and_then(Value::as_str);
        if !input_modalities.contains(&"TEXT") || model_id.to_lowercase().contains("rerank") {
            continue;
        }
        if !inference_types.is_empty() && !inference_types.contains(&"ON_DEMAND") {
            continue;
        }
        if let Some(status) = lifecycle_status {
            if !status.is_empty() && status != "ACTIVE" {
                continue;
            }
        }
        let model_types = if output_modalities.contains(&"EMBEDDING")
            && (model_id.starts_with("amazon.titan-embed-text")
                || model_id.starts_with("cohere.embed-"))
        {
            vec![ModelCapability::Embedding]
        } else if output_modalities.contains(&"TEXT") {
            let mut types = vec![ModelCapability::Chat];
            if input_modalities.contains(&"IMAGE") {
                types.push(ModelCapability::ImageToText);
            }
            types
        } else {
            continue;
        };
        models.push(DiscoveredModel {
            name: model_id.to_string(),
            model_types,
            features: Vec::new(),
            max_tokens: DEFAULT_MAX_TOKENS,
            status: None,
        });
    }
    models
}

async fn discover_bedrock_models(
    client: &Client,
    endpoint: &str,
    region: &str,
    api_key: &str,
) -> Result<Vec<DiscoveredModel>> {
    let response = client
        .get(endpoint)
        .timeout(Duration::from_secs(10))
        .header("Authorization", format!("Bearer {api_key}"))
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Failed to list models from Amazon Bedrock"))?;
    if !response.status().is_success() {
        anyhow::bail!("Failed to list models from Amazon Bedrock in region '{region}'");
    }
    let raw: Value = response
        .json()
        .await
        .map_err(|_| anyhow::anyhow!("Failed to list models from Amazon Bedrock"))?;
    let models = parse_bedrock_models(&raw);
    if models.is_empty() {
        anyhow::bail!("No Bedrock models were discovered");
    }
    Ok(models)
}

async fn discover_bedrock_provider_models(
    client: &Client,
    raw_key: Option<&str>,
    static_models: &[String],
) -> Result<Vec<DiscoveredModel>> {
    let Some(config) = bedrock_api_key_config(raw_key) else {
        let mut merged = BTreeMap::new();
        for name in static_models {
            let name = name.trim();
            if !name.is_empty() {
                merged.insert(
                    name.to_string(),
                    DiscoveredModel::inferred(name.to_string()),
                );
            }
        }
        return Ok(merged.into_values().collect());
    };
    let (api_key, region) = validate_bedrock_discovery_config(&config)?;
    let endpoint = bedrock_foundation_models_url(&region);
    discover_bedrock_models(client, &endpoint, &region, &api_key).await
}

/// Qianfan SDK v0.4.6 static catalog used by upstream `BaiduYiyan` discovery
/// (`qianfan.ChatCompletion._real_base("1").models()` plus
/// `qianfan.Embedding.models()`). Chat `max_input_tokens` come from
/// `get_model_info`; absent values fall back to 8192 like the upstream loop.
const QIANFAN_CHAT_MODELS: &[(&str, u64)] = &[
    ("ERNIE-4.0-8K-Latest", 5120),
    ("ERNIE-4.0-8K-0613", 5120),
    ("ERNIE-4.0-Turbo-8K", 5120),
    ("ERNIE-Lite-AppBuilder-8K-0614", 7168),
    ("ERNIE-3.5-8K-0701", 5120),
    ("ERNIE-3.5-8K-0613", 5120),
    ("ERNIE-Lite-8K-0922", 7168),
    ("ERNIE-Lite-8K-0308", 7168),
    ("ERNIE-Lite-V", 7168),
    ("ERNIE-3.5-8K", 5120),
    ("ERNIE-4.0-8K", 5120),
    ("ERNIE-4.0-8K-0329", 5120),
    ("ERNIE-4.0-8K-0104", 5120),
    ("ERNIE-4.0-8K-Preview-0518", 5120),
    ("ERNIE-4.0-8K-preview", 5120),
    ("ERNIE-3.5-128K", 126976),
    ("ERNIE-3.5-8K-preview", 5120),
    ("ERNIE-3.5-8K-0205", 5120),
    ("ERNIE-3.5-8K-0329", 2048),
    ("ERNIE-Speed-8K", 7168),
    ("ERNIE-Speed-128K", 126976),
    ("ERNIE Speed-AppBuilder", 7168),
    ("ERNIE-Tiny-8K", 6144),
    ("ERNIE-Novel-8K", 6144),
    ("ERNIE-Function-8K", 6144),
    ("ERNIE-Character-8K", 6144),
    ("ERNIE-Character-Fiction-8K", 6144),
    ("BLOOMZ-7B", DEFAULT_MAX_TOKENS),
    ("Llama-2-7B-Chat", DEFAULT_MAX_TOKENS),
    ("Llama-2-13B-Chat", DEFAULT_MAX_TOKENS),
    ("Llama-2-70B-Chat", DEFAULT_MAX_TOKENS),
    ("Meta-Llama-3-8B", DEFAULT_MAX_TOKENS),
    ("Meta-Llama-3-70B", DEFAULT_MAX_TOKENS),
    ("Qianfan-BLOOMZ-7B-compressed", DEFAULT_MAX_TOKENS),
    ("Qianfan-Chinese-Llama-2-7B", DEFAULT_MAX_TOKENS),
    ("ChatGLM2-6B-32K", DEFAULT_MAX_TOKENS),
    ("AquilaChat-7B", DEFAULT_MAX_TOKENS),
    ("XuanYuan-70B-Chat-4bit", DEFAULT_MAX_TOKENS),
    ("Qianfan-Chinese-Llama-2-13B", DEFAULT_MAX_TOKENS),
    ("Qianfan-Chinese-Llama-2-70B", DEFAULT_MAX_TOKENS),
    ("ChatLaw", DEFAULT_MAX_TOKENS),
    ("Yi-34B-Chat", DEFAULT_MAX_TOKENS),
    ("Mixtral-8x7B-Instruct", DEFAULT_MAX_TOKENS),
    ("Gemma-7B-it", DEFAULT_MAX_TOKENS),
];

const QIANFAN_EMBEDDING_MODELS: &[&str] = &[
    "Embedding-V1",
    "bge-large-en",
    "bge-large-zh",
    "tao-8k",
];

fn qianfan_discovered_models() -> Vec<DiscoveredModel> {
    let mut models: Vec<DiscoveredModel> = QIANFAN_CHAT_MODELS
        .iter()
        .map(|(name, max_tokens)| DiscoveredModel {
            name: (*name).to_string(),
            model_types: vec![ModelCapability::Chat],
            features: Vec::new(),
            max_tokens: *max_tokens,
            status: None,
        })
        .collect();
    models.extend(QIANFAN_EMBEDDING_MODELS.iter().map(|name| DiscoveredModel {
        name: (*name).to_string(),
        model_types: vec![ModelCapability::Embedding],
        features: Vec::new(),
        max_tokens: DEFAULT_MAX_TOKENS,
        status: None,
    }));
    models
}

fn is_azure_provider(provider_id: &str, provider_name: &str, api_base: &str) -> bool {
    provider_id.eq_ignore_ascii_case("Azure-OpenAI")
        || provider_id.eq_ignore_ascii_case("Azure OpenAI")
        || provider_name.eq_ignore_ascii_case("Azure-OpenAI")
        || provider_name.eq_ignore_ascii_case("Azure OpenAI")
        || crate::azure_openai::is_azure_base(api_base)
}

fn azure_error_detail(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|value| {
            value
                .pointer("/error/message")
                .or_else(|| value.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| text.chars().take(200).collect())
}

async fn verify_azure_capabilities(
    api_base: &str,
    api_key: Option<&str>,
    models: &[(String, Vec<ModelCapability>)],
) -> Result<()> {
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .build()?;
    let raw_key = api_key.unwrap_or_default();
    let mut errors = Vec::new();
    for (model_name, capabilities) in models {
        let wants_chat = capabilities.iter().any(|capability| {
            matches!(
                capability,
                ModelCapability::Chat | ModelCapability::ImageToText
            )
        });
        if wants_chat {
            let (url, header, key) =
                crate::azure_openai::chat_endpoint(api_base, model_name, raw_key);
            let request = client
                .post(url)
                .header(header, key)
                .json(&serde_json::json!({
                    "messages": [{"role": "user", "content": "Hi"}],
                    "max_tokens": 8,
                    "stream": false
                }));
            match request.send().await {
                Ok(response) => {
                    let status = response.status();
                    if !status.is_success() {
                        let text = response.text().await.unwrap_or_default();
                        errors.push(format!(
                            "Fail to access model({model_name}): Azure OpenAI chat probe returned HTTP {status}: {}",
                            azure_error_detail(&text)
                        ));
                    } else {
                        let parsed: std::result::Result<Value, reqwest::Error> =
                            response.json().await;
                        if let Err(error) = parsed {
                            errors.push(format!(
                                "Fail to access model({model_name}): Azure OpenAI chat probe returned invalid JSON: {error}"
                            ));
                        }
                    }
                }
                Err(error) => errors.push(format!(
                    "Fail to access model({model_name}): {}",
                    error.without_url()
                )),
            }
        }
        let wants_embedding = capabilities
            .iter()
            .any(|capability| matches!(capability, ModelCapability::Embedding));
        if wants_embedding {
            let (url, header, key) =
                crate::azure_openai::embeddings_endpoint(api_base, model_name, raw_key);
            let request = client
                .post(url)
                .header(header, key)
                .json(&serde_json::json!({
                    "input": ["Test if the api key is available"]
                }));
            match request.send().await {
                Ok(response) => {
                    let status = response.status();
                    if !status.is_success() {
                        let text = response.text().await.unwrap_or_default();
                        errors.push(format!(
                            "Fail to access model({model_name}): Azure OpenAI embedding probe returned HTTP {status}: {}",
                            azure_error_detail(&text)
                        ));
                    } else {
                        let parsed: std::result::Result<Value, reqwest::Error> =
                            response.json().await;
                        match parsed {
                            Ok(payload) => {
                                let non_empty = payload
                                    .get("data")
                                    .and_then(Value::as_array)
                                    .and_then(|rows| rows.first())
                                    .and_then(|row| row.get("embedding"))
                                    .and_then(Value::as_array)
                                    .is_some_and(|embedding| !embedding.is_empty());
                                if !non_empty {
                                    errors.push(format!(
                                        "Fail to access model({model_name}): Azure OpenAI embedding probe returned an empty vector"
                                    ));
                                }
                            }
                            Err(error) => errors.push(format!(
                                "Fail to access model({model_name}): Azure OpenAI embedding probe returned invalid JSON: {error}"
                            )),
                        }
                    }
                }
                Err(error) => errors.push(format!(
                    "Fail to access model({model_name}): {}",
                    error.without_url()
                )),
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("{}", errors.join("\n"))
    }
}

fn is_anthropic_provider(provider_id: &str, provider_name: &str, api_base: &str) -> bool {
    provider_id.eq_ignore_ascii_case("Anthropic")
        || provider_name.eq_ignore_ascii_case("Anthropic")
        || crate::llm::is_anthropic_endpoint(api_base)
}

async fn verify_anthropic_capabilities(
    api_base: &str,
    api_key: Option<&str>,
    models: &[(String, Vec<ModelCapability>)],
) -> Result<()> {
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .build()?;
    let key = api_key.unwrap_or_default().trim();
    let url = crate::llm::anthropic_endpoint(api_base);
    let mut errors = Vec::new();
    for (model_name, capabilities) in models {
        let wants_chat = capabilities.iter().any(|capability| {
            matches!(
                capability,
                ModelCapability::Chat | ModelCapability::ImageToText
            )
        });
        if !wants_chat {
            continue;
        }
        let mut request = client
            .post(&url)
            .header("anthropic-version", "2023-06-01")
            .json(&serde_json::json!({
                "model": model_name,
                "max_tokens": 1,
                "messages": [{"role": "user", "content": "Hi"}]
            }));
        if !key.is_empty() {
            request = request.header("x-api-key", key);
        }
        match request.send().await {
            Ok(response) => {
                let status = response.status();
                if !status.is_success() {
                    let text = response.text().await.unwrap_or_default();
                    let message = serde_json::from_str::<Value>(&text)
                        .ok()
                        .and_then(|value| {
                            value
                                .pointer("/error/message")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .unwrap_or_else(|| text.chars().take(200).collect());
                    errors.push(format!(
                        "Fail to access model({model_name}): Anthropic Messages probe returned HTTP {status}: {message}"
                    ));
                } else {
                    let parsed: std::result::Result<Value, reqwest::Error> = response.json().await;
                    if let Err(error) = parsed {
                        errors.push(format!(
                            "Fail to access model({model_name}): Anthropic probe returned invalid JSON: {error}"
                        ));
                    }
                }
            }
            Err(error) => errors.push(format!(
                "Fail to access model({model_name}): {}",
                error.without_url()
            )),
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("{}", errors.join("\n"))
    }
}

fn is_bedrock_provider(provider_id: &str, provider_name: &str) -> bool {
    provider_id.eq_ignore_ascii_case("Bedrock") || provider_name.eq_ignore_ascii_case("Bedrock")
}

/// Probe Bedrock credentials by issuing one minimal Converse call per chat
/// model and one `invoke_model` call per embedding model, matching the
/// capability probe contract used for OpenAI-compatible providers.
async fn verify_bedrock_capabilities(
    api_base: &str,
    api_key: Option<&str>,
    models: &[(String, Vec<ModelCapability>)],
) -> Result<()> {
    let (region, auth) = crate::llm::resolve_bedrock_chat_auth(api_key.unwrap_or_default()).await?;
    let base = api_base.trim();
    let lower = base.to_ascii_lowercase();
    let custom_base = if base.is_empty()
        || lower.contains("bedrock-runtime")
        || lower.contains("amazonaws.com")
    {
        None
    } else {
        Some(base)
    };
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30))
        .build()?;
    let mut errors = Vec::new();
    for (model_name, capabilities) in models {
        let wants_chat = capabilities.iter().any(|capability| {
            matches!(
                capability,
                ModelCapability::Chat | ModelCapability::ImageToText
            )
        });
        let wants_embedding = capabilities
            .iter()
            .any(|capability| matches!(capability, ModelCapability::Embedding));
        if wants_chat {
            let url = crate::llm::bedrock_converse_url_for(model_name, custom_base, &region, false);
            let body = serde_json::json!({
                "messages": [{"role": "user", "content": [{"text": "ping"}]}],
                "inferenceConfig": {"maxTokens": 1}
            });
            let payload = serde_json::to_vec(&body)?;
            match crate::llm::send_bedrock_request(&client, &url, &region, &auth, &payload).await {
                Ok(response) => {
                    let status = response.status();
                    if !status.is_success() {
                        let text = response.text().await.unwrap_or_default();
                        errors.push(format!(
                            "Fail to access model({model_name}): {}",
                            crate::llm::bedrock_http_error(status, &text)
                        ));
                    } else {
                        let parsed: std::result::Result<serde_json::Value, anyhow::Error> =
                            crate::common::cmd_timeout::read_json_limited(
                                response,
                                crate::common::cmd_timeout::body_limit_bytes(),
                                "Bedrock verification",
                            )
                            .await;
                        if let Err(error) = parsed {
                            errors.push(format!(
                                "Fail to access model({model_name}): {error}. Check the Bedrock response format and model availability."
                            ));
                        }
                    }
                }
                Err(error) => errors.push(format!("Fail to access model({model_name}): {error}")),
            }
        }
        if wants_embedding {
            let endpoint_base = custom_base
                .map(str::to_string)
                .unwrap_or_else(|| format!("https://bedrock-runtime.{region}.amazonaws.com"));
            let url = format!(
                "{}/model/{model_name}/invoke",
                endpoint_base.trim_end_matches('/')
            );
            let body = if model_name.starts_with("amazon.") {
                serde_json::json!({"inputText": "ping"})
            } else {
                serde_json::json!({"texts": ["ping"], "input_type": "search_document"})
            };
            let payload = serde_json::to_vec(&body)?;
            match crate::llm::send_bedrock_request(&client, &url, &region, &auth, &payload).await {
                Ok(response) => {
                    let status = response.status();
                    if !status.is_success() {
                        let text = response.text().await.unwrap_or_default();
                        errors.push(format!(
                            "Fail to access model({model_name}): {}",
                            crate::llm::bedrock_http_error(status, &text)
                        ));
                    }
                }
                Err(error) => errors.push(format!("Fail to access model({model_name}): {error}")),
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("{}", errors.join("\n"))
    }
}

/// Probe the provider's authenticated model-list endpoint for the Model
/// providers `Verify` button. RAGFlow probes one live model per capability;
/// this Rust slice uses the provider-native catalog endpoint so verification
/// is read-only while still rejecting bad credentials and unreachable bases.
pub async fn verify_provider_connection(
    provider_id: &str,
    provider_name: &str,
    api_base: &str,
    api_key: Option<&str>,
) -> Result<()> {
    if is_bedrock_provider(provider_id, provider_name) {
        let _ = crate::llm::resolve_bedrock_chat_auth(api_key.unwrap_or_default()).await?;
        return Ok(());
    }
    if is_anthropic_provider(provider_id, provider_name, api_base) {
        let base = normalize_inference_base(provider_id, provider_name, api_base);
        let base = base.trim_end_matches('/');
        let root = base
            .strip_suffix("/v1/messages")
            .or_else(|| base.strip_suffix("/messages"))
            .unwrap_or(base);
        let url = if root.ends_with("/v1") {
            format!("{root}/models")
        } else {
            format!("{root}/v1/models")
        };
        let timeout = std::env::var("LLM_TIMEOUT_SECONDS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(10)
            .clamp(1, 120);
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(5.min(timeout)))
            .timeout(Duration::from_secs(timeout))
            .build()?;
        let mut request = client.get(url).header("anthropic-version", "2023-06-01");
        if let Some(key) = normalize_provider_api_key(provider_id, provider_name, api_key)
            .as_deref()
            .filter(|key| !key.is_empty())
        {
            request = request.header("x-api-key", key);
        }
        let response = request.send().await?;
        if !response.status().is_success() {
            anyhow::bail!("Provider verification returned HTTP {}", response.status());
        }
        let _: Value = response.json().await?;
        return Ok(());
    }
    if is_azure_provider(provider_id, provider_name, api_base) {
        anyhow::bail!(
            "Azure-OpenAI verification requires a selected deployment model; choose at least one model in the provider form"
        );
    }
    let dialect = ProviderDialect::from_provider(provider_id, provider_name);
    let base = normalize_inference_base(provider_id, provider_name, api_base);
    let url = if dialect == ProviderDialect::Replicate {
        parse_http_base(&base)?.join("account")?
    } else if matches!(dialect, ProviderDialect::Ollama | ProviderDialect::LocalAi) {
        parse_http_base(&base)?.join("api/tags")?
    } else {
        model_list_url(dialect, &base)?
    };
    let timeout = std::env::var("LLM_TIMEOUT_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(10)
        .clamp(1, 120);
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(5.min(timeout)))
        .timeout(Duration::from_secs(timeout))
        .build()?;
    let normalized_key = normalize_provider_api_key(provider_id, provider_name, api_key);
    let mut request = client.get(url);
    if let Some(key) = normalized_key.as_deref().filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = request.send().await?;
    if !response.status().is_success() {
        anyhow::bail!("Provider verification returned HTTP {}", response.status());
    }
    let _: Value = response.json().await?;
    Ok(())
}

/// Upstream `verify_api_key` capability inference: probe real chat /
/// embedding / rerank requests for the selected models instead of relying on
/// a model-list GET. Only OpenAI-compatible-style transports can be probed
/// generically; provider-specific REST protocols (Baidu/Tencent/XunFei/Google
/// and OCR/TTS/ASR models) are intentionally skipped and documented as
/// partial. An empty `models` slice falls back to the model-list probe.
pub async fn verify_provider_capabilities(
    provider_id: &str,
    provider_name: &str,
    api_base: &str,
    api_key: Option<&str>,
    models: &[(String, Vec<ModelCapability>)],
) -> Result<()> {
    if models.is_empty() {
        return verify_provider_connection(provider_id, provider_name, api_base, api_key).await;
    }
    if is_bedrock_provider(provider_id, provider_name) {
        return verify_bedrock_capabilities(api_base, api_key, models).await;
    }
    if is_anthropic_provider(provider_id, provider_name, api_base) {
        return verify_anthropic_capabilities(api_base, api_key, models).await;
    }
    if is_azure_provider(provider_id, provider_name, api_base) {
        return verify_azure_capabilities(api_base, api_key, models).await;
    }
    let dialect = ProviderDialect::from_provider(provider_id, provider_name);
    let chat_ok = matches!(
        dialect,
        ProviderDialect::OpenAiCompatible
            | ProviderDialect::Vllm
            | ProviderDialect::LmStudio
            | ProviderDialect::NewApi
            | ProviderDialect::Xinference
            | ProviderDialect::OpenRouter
            | ProviderDialect::VolcEngine
            | ProviderDialect::Ollama
            | ProviderDialect::LocalAi
            | ProviderDialect::HuggingFace
            | ProviderDialect::GreenPt
            | ProviderDialect::Synthorai
            | ProviderDialect::AimlApi
            | ProviderDialect::Nvidia
            | ProviderDialect::Mws
            | ProviderDialect::FunAsr
            | ProviderDialect::Hubris
            | ProviderDialect::BaiduYiyan
    );
    let embed_ok = matches!(
        dialect,
        ProviderDialect::OpenAiCompatible
            | ProviderDialect::Vllm
            | ProviderDialect::LmStudio
            | ProviderDialect::NewApi
            | ProviderDialect::Xinference
            | ProviderDialect::OpenRouter
            | ProviderDialect::Ollama
            | ProviderDialect::LocalAi
            | ProviderDialect::VolcEngine
            | ProviderDialect::HuggingFace
            | ProviderDialect::GreenPt
            | ProviderDialect::Synthorai
            | ProviderDialect::AimlApi
            | ProviderDialect::Nvidia
            | ProviderDialect::Mws
            | ProviderDialect::FunAsr
            | ProviderDialect::Hubris
            | ProviderDialect::BaiduYiyan
    );
    let rerank_ok = matches!(
        dialect,
        ProviderDialect::OpenAiCompatible
            | ProviderDialect::Vllm
            | ProviderDialect::LmStudio
            | ProviderDialect::NewApi
            | ProviderDialect::Xinference
            | ProviderDialect::HuggingFace
            | ProviderDialect::GreenPt
            | ProviderDialect::Synthorai
            | ProviderDialect::AimlApi
            | ProviderDialect::Nvidia
            | ProviderDialect::Mws
            | ProviderDialect::FunAsr
            | ProviderDialect::Hubris
            | ProviderDialect::BaiduYiyan
    );
    if dialect == ProviderDialect::Replicate {
        return verify_provider_connection(provider_id, provider_name, api_base, api_key).await;
    }
    if !chat_ok {
        return Ok(());
    }
    let base = normalize_inference_base(provider_id, provider_name, api_base);
    let timeout = std::env::var("LLM_TIMEOUT_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(10)
        .clamp(1, 120);
    let client = Client::builder()
        .connect_timeout(Duration::from_secs(5.min(timeout)))
        .timeout(Duration::from_secs(timeout))
        .build()?;
    let normalized_key = normalize_provider_api_key(provider_id, provider_name, api_key);
    let bearer = normalized_key.as_deref().filter(|key| !key.is_empty());
    let mut probed = false;
    let mut errors = Vec::new();
    for (model_name, capabilities) in models {
        for capability in capabilities {
            let result = match capability {
                ModelCapability::Chat | ModelCapability::ImageToText => {
                    probed = true;
                    // XunFei Spark expects its endpoint version identifiers; the
                    // catalog exposes display names, so probe the mapped name.
                    let probe_model =
                        normalize_chat_model_name(Some(provider_name), &base, model_name);
                    probe_chat_model(&client, dialect, &base, &probe_model, bearer).await
                }
                ModelCapability::Embedding if embed_ok => {
                    probed = true;
                    if dialect == ProviderDialect::Ollama {
                        probe_ollama_embedding(&client, &base, model_name, bearer).await
                    } else {
                        probe_embedding_model(&client, dialect, &base, model_name, bearer).await
                    }
                }
                ModelCapability::Rerank if rerank_ok => {
                    probed = true;
                    probe_rerank_model(
                        &client,
                        provider_id,
                        provider_name,
                        &base,
                        model_name,
                        bearer,
                    )
                    .await
                }
                ModelCapability::Embedding | ModelCapability::Rerank => Ok(()),
                ModelCapability::Ocr
                | ModelCapability::SpeechToText
                | ModelCapability::TextToSpeech => Ok(()),
            };
            if let Err(error) = result {
                errors.push(format!(
                    "Fail to access model({provider_name}/{model_name}): {error}"
                ));
            }
        }
    }
    if !probed {
        return Ok(());
    }
    if errors.is_empty() {
        Ok(())
    } else {
        anyhow::bail!("{}", errors.join("\n"))
    }
}

async fn probe_cohere_embedding(
    client: &Client,
    api_base: &str,
    model: &str,
    api_key: Option<&str>,
) -> Result<()> {
    let url = crate::embed::openai::cohere_endpoint(api_base);
    let mut request = client.post(url).json(&serde_json::json!({
        "model": model,
        "texts": ["Test if the api key is available"],
        "input_type": "search_document",
        "embedding_types": ["float"],
        "truncate": "END",
    }));
    if let Some(key) = api_key.filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = request.send().await?;
    if !response.status().is_success() {
        anyhow::bail!("embedding probe returned HTTP {}", response.status());
    }
    let payload: Value = response.json().await?;
    let non_empty = payload
        .pointer("/embeddings/float")
        .and_then(Value::as_array)
        .and_then(|rows| rows.first())
        .and_then(Value::as_array)
        .is_some_and(|embedding| !embedding.is_empty());
    if !non_empty {
        anyhow::bail!("embedding probe returned an empty vector");
    }
    Ok(())
}

async fn probe_ollama_embedding(
    client: &Client,
    api_base: &str,
    model: &str,
    api_key: Option<&str>,
) -> Result<()> {
    let base = api_base.trim_end_matches('/');
    let origin = base.strip_suffix("/v1").unwrap_or(base);
    let url = format!("{origin}/api/embed");
    let mut request = client.post(url).json(&serde_json::json!({
        "model": model,
        "input": ["Test if the api key is available"],
        "truncate": true,
        "options": {"use_mmap": true},
        "keep_alive": -1,
    }));
    if let Some(key) = api_key.filter(|key| !key.is_empty() && *key != "x") {
        request = request.bearer_auth(key);
    }
    let response = request.send().await?;
    if !response.status().is_success() {
        anyhow::bail!("embedding probe returned HTTP {}", response.status());
    }
    let payload: Value = response.json().await?;
    let non_empty = payload
        .get("embeddings")
        .and_then(Value::as_array)
        .and_then(|rows| rows.first())
        .and_then(Value::as_array)
        .is_some_and(|embedding| !embedding.is_empty());
    if !non_empty {
        anyhow::bail!("embedding probe returned an empty vector");
    }
    Ok(())
}

async fn probe_chat_model(
    client: &Client,
    dialect: ProviderDialect,
    api_base: &str,
    model: &str,
    api_key: Option<&str>,
) -> Result<()> {
    let url = match dialect {
        ProviderDialect::VolcEngine => {
            let mut origin = parse_http_base(api_base)?;
            origin.set_path("/api/v3/chat/completions");
            origin.set_query(None);
            origin
        }
        ProviderDialect::OpenRouter => {
            let mut origin = parse_http_base(api_base)?;
            origin.set_path("/api/v1/chat/completions");
            origin.set_query(None);
            origin
        }
        _ => openai_v1_base(parse_http_base(api_base)?).join("chat/completions")?,
    };
    let mut request = client.post(url).json(&serde_json::json!({
        "model": model,
        "messages": [{ "role": "user", "content": "Hi" }],
        "max_tokens": 8,
        "stream": false,
    }));
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let response = request.send().await?;
    if !response.status().is_success() {
        anyhow::bail!("chat probe returned HTTP {}", response.status());
    }
    let _: Value = response.json().await?;
    Ok(())
}

async fn probe_embedding_model(
    client: &Client,
    dialect: ProviderDialect,
    api_base: &str,
    model: &str,
    api_key: Option<&str>,
) -> Result<()> {
    if crate::embed::openai::is_cohere_embed_base(api_base) {
        return probe_cohere_embedding(client, api_base, model, api_key).await;
    }
    let url = if dialect == ProviderDialect::VolcEngine {
        let mut origin = parse_http_base(api_base)?;
        origin.set_path("/api/v3/embeddings");
        origin.set_query(None);
        origin
    } else {
        openai_v1_base(parse_http_base(api_base)?).join("embeddings")?
    };
    let mut request = client.post(url).json(&serde_json::json!({
        "model": model,
        "input": ["Test if the api key is available"],
    }));
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let response = request.send().await?;
    if !response.status().is_success() {
        anyhow::bail!("embedding probe returned HTTP {}", response.status());
    }
    let payload: Value = response.json().await?;
    let non_empty = payload
        .get("data")
        .and_then(Value::as_array)
        .and_then(|rows| rows.first())
        .and_then(|row| row.get("embedding"))
        .and_then(Value::as_array)
        .is_some_and(|embedding| !embedding.is_empty());
    if !non_empty {
        anyhow::bail!("embedding probe returned an empty vector");
    }
    Ok(())
}

fn rerank_probe_origin(api_base: &str, default_host: &str) -> String {
    match api_base.split_once("://") {
        Some((scheme, rest)) => {
            let host = rest.split('/').next().unwrap_or(rest);
            format!("{scheme}://{host}")
        }
        None => default_host.to_string(),
    }
}

async fn probe_rerank_model(
    client: &Client,
    provider_id: &str,
    provider_name: &str,
    api_base: &str,
    model: &str,
    api_key: Option<&str>,
) -> Result<()> {
    let provider = format!("{provider_id} {provider_name}").to_ascii_lowercase();
    let base_lower = api_base.to_ascii_lowercase();
    let cohere = provider.contains("cohere") || base_lower.contains("cohere.com");
    let dashscope = provider.contains("tongyi")
        || provider.contains("qianwen")
        || provider.contains("dashscope")
        || base_lower.contains("dashscope")
        || base_lower.contains("/services/rerank/");
    let (url, body) = if cohere {
        (
            format!(
                "{}/v1/rerank",
                rerank_probe_origin(api_base, "https://api.cohere.com")
            ),
            serde_json::json!({
                "model": model,
                "query": "What's the weather?",
                "documents": ["Is it sunny today?"],
                "top_n": 1,
            }),
        )
    } else if dashscope {
        let url = if base_lower.contains("/services/rerank/") {
            api_base.trim_end_matches('/').to_string()
        } else {
            format!(
                "{}/api/v1/services/rerank/text-rerank/text-rerank",
                rerank_probe_origin(api_base, "https://dashscope.aliyuncs.com")
            )
        };
        (
            url,
            serde_json::json!({
                "model": model,
                "input": {
                    "query": "What's the weather?",
                    "documents": ["Is it sunny today?"],
                },
                "parameters": {"top_n": 1, "return_documents": false},
            }),
        )
    } else {
        (
            openai_v1_base(parse_http_base(api_base)?)
                .join("rerank")?
                .to_string(),
            serde_json::json!({
                "model": model,
                "query": "What's the weather?",
                "documents": ["Is it sunny today?"],
            }),
        )
    };
    let mut request = client.post(&url).json(&body);
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let response = request.send().await?;
    if !response.status().is_success() {
        anyhow::bail!("rerank probe returned HTTP {}", response.status());
    }
    let payload: Value = response.json().await?;
    let results = if dashscope {
        payload.pointer("/output/results").and_then(Value::as_array)
    } else {
        payload.get("results").and_then(Value::as_array)
    };
    let non_empty = results.is_some_and(|results| !results.is_empty());
    if !non_empty {
        anyhow::bail!("rerank probe returned no results");
    }
    Ok(())
}

async fn discover_http_models(
    client: &Client,
    dialect: ProviderDialect,
    api_base: &str,
    api_key: Option<&str>,
) -> Result<Vec<DiscoveredModel>> {
    match dialect {
        ProviderDialect::HuggingFace => {
            return discover_huggingface_models(client, api_base, api_key).await;
        }
        ProviderDialect::Mws => {
            let token = crate::mws::require_mws_token(api_key)?;
            return discover_mws_models(client, api_base, &token).await;
        }
        ProviderDialect::Nvidia => {
            return discover_nvidia_models(client, api_base, api_key, NVIDIA_CATALOG_URL).await;
        }
        _ => {}
    }
    let url = model_list_url(dialect, api_base)?;
    let mut request = client.get(url);
    if dialect == ProviderDialect::AimlApi {
        // AIMLAPI aggregates 700+ models and expects attribution headers on
        // every request; upstream allows up to 60s for the catalogue.
        request = request.timeout(Duration::from_secs(60));
        for (name, value) in crate::aimlapi::attribution_headers() {
            request = request.header(name, value);
        }
    }
    if let Some(key) = api_key.filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = request.send().await?;
    if !response.status().is_success() {
        return Ok(Vec::new());
    }
    let raw: Value = response.json().await?;
    Ok(match dialect {
        ProviderDialect::VolcEngine => parse_volcengine_models(&raw),
        ProviderDialect::OpenRouter => parse_openrouter_models(&raw),
        ProviderDialect::Xinference => parse_xinference_models(&raw),
        ProviderDialect::GreenPt => parse_greenpt_models(&raw),
        ProviderDialect::Synthorai => parse_synthorai_models(&raw),
        ProviderDialect::AimlApi => parse_aimlapi_models(&raw),
        ProviderDialect::Nvidia => parse_nvidia_models(&raw),
        ProviderDialect::FunAsr => parse_funasr_models(&raw),
        _ => parse_openai_compatible_models(&raw),
    })
}

async fn discover_ollama_models(
    client: &Client,
    api_base: &str,
    api_key: Option<&str>,
    local_ai: bool,
) -> Result<Vec<DiscoveredModel>> {
    let base = parse_http_base(api_base)?;
    let tags_url = base.join("api/tags")?;
    let show_url = base.join("api/show")?;
    let mut request = client.get(tags_url);
    if let Some(key) = api_key.filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = request.send().await?;
    if !response.status().is_success() {
        return Ok(Vec::new());
    }
    let tags: Value = response.json().await?;
    let Some(models) = tags.get("models").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };

    let mut discovered = Vec::new();
    for model in models {
        let Some(name) = model.get("name").and_then(Value::as_str) else {
            continue;
        };
        let mut request = client.post(show_url.clone()).json(&serde_json::json!({
            "model": name
        }));
        if let Some(key) = api_key.filter(|key| !key.is_empty()) {
            request = request.bearer_auth(key);
        }
        let response = request.send().await?;
        if !response.status().is_success() {
            continue;
        }
        let detail: Value = response.json().await?;
        if let Some(model) = parse_ollama_detail(name, &detail, local_ai) {
            discovered.push(model);
        }
    }
    Ok(discovered)
}

const NVIDIA_HOSTED_API_HOST: &str = "integrate.api.nvidia.com";
const NVIDIA_CATALOG_URL: &str =
    "https://api.ngc.nvidia.com/v2/search/catalog/resources/ENDPOINT";
const NVIDIA_CATALOG_PAGE_SIZE: usize = 500;

async fn discover_huggingface_models(
    client: &Client,
    api_base: &str,
    api_key: Option<&str>,
) -> Result<Vec<DiscoveredModel>> {
    let url = model_list_url(ProviderDialect::HuggingFace, api_base)?;
    let mut request = client.get(url);
    if let Some(key) = api_key.filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = request.send().await?;
    if !response.status().is_success() {
        return Ok(Vec::new());
    }
    let raw: Value = response.json().await?;
    Ok(parse_huggingface_info(&raw))
}

async fn discover_mws_models(
    client: &Client,
    api_base: &str,
    token: &str,
) -> Result<Vec<DiscoveredModel>> {
    let url = model_list_url(ProviderDialect::Mws, api_base)?;
    let response = client.get(url).bearer_auth(token).send().await?;
    if !response.status().is_success() {
        return Ok(Vec::new());
    }
    let raw: Value = response.json().await?;
    Ok(parse_mws_models(&raw))
}

async fn discover_nvidia_models(
    client: &Client,
    api_base: &str,
    api_key: Option<&str>,
    catalog_url: &str,
) -> Result<Vec<DiscoveredModel>> {
    let url = model_list_url(ProviderDialect::Nvidia, api_base)?;
    let hosted = url.host_str() == Some(NVIDIA_HOSTED_API_HOST);
    let mut request = client.get(url);
    if let Some(key) = api_key.filter(|key| !key.is_empty()) {
        request = request.bearer_auth(key);
    }
    let response = request.send().await?;
    if !response.status().is_success() {
        if hosted {
            anyhow::bail!("NVIDIA model list returned HTTP {}", response.status());
        }
        return Ok(Vec::new());
    }
    let raw: Value = response.json().await?;
    let models = parse_nvidia_models(&raw);
    if !hosted {
        return Ok(models);
    }
    // Hosted NIM only serves endpoints the NGC catalogue marks as active free
    // endpoints; other rows in `/v1/models` are not callable with an API key.
    let catalog_pages = fetch_nvidia_catalog(client, catalog_url).await?;
    if nvidia_catalog_resources(&catalog_pages).is_none() {
        anyhow::bail!("NVIDIA endpoint catalog response is incomplete");
    }
    Ok(filter_nvidia_hosted_models(
        &models,
        &catalog_pages,
        chrono::Utc::now().date_naive(),
    ))
}

async fn fetch_nvidia_catalog(client: &Client, catalog_url: &str) -> Result<Vec<Value>> {
    let mut pages = Vec::new();
    let mut resource_count = 0usize;
    let mut total_count: Option<usize> = None;
    let mut page = 0usize;
    while total_count.is_none_or(|total| resource_count < total) {
        let query = serde_json::json!({
            "page": page,
            "pageSize": NVIDIA_CATALOG_PAGE_SIZE,
        });
        let response = client
            .get(catalog_url)
            .query(&[
                ("q".to_string(), serde_json::to_string(&query)?),
                ("group-labels-by-labelset".to_string(), "true".to_string()),
            ])
            .send()
            .await?;
        if !response.status().is_success() {
            anyhow::bail!(
                "NVIDIA endpoint catalog returned HTTP {}",
                response.status()
            );
        }
        let catalog_page: Value = response.json().await?;
        let (page_len, page_total_count) = {
            let Some((resources, total_count)) = nvidia_catalog_page(&catalog_page) else {
                anyhow::bail!(
                    "NVIDIA endpoint catalog response is missing a valid ENDPOINT group"
                );
            };
            (resources.len(), total_count)
        };
        match total_count {
            None => total_count = Some(page_total_count),
            Some(existing) if existing != page_total_count => {
                anyhow::bail!(
                    "NVIDIA endpoint catalog total count changed from {existing} to {page_total_count}"
                );
            }
            _ => {}
        }
        pages.push(catalog_page);
        resource_count += page_len;
        if let Some(total) = total_count {
            if resource_count < total && page_len < NVIDIA_CATALOG_PAGE_SIZE {
                anyhow::bail!(
                    "NVIDIA endpoint catalog returned {resource_count} of {total} resources"
                );
            }
        }
        page += 1;
    }
    Ok(pages)
}

fn model_list_url(dialect: ProviderDialect, api_base: &str) -> Result<Url> {
    match dialect {
        ProviderDialect::Mws => {
            let url = crate::mws::mws_api_url(Some(api_base), "openai/v1/models")?;
            return Url::parse(&url)
                .map_err(|error| anyhow::anyhow!("invalid MWS API URL {url}: {error}"));
        }
        ProviderDialect::Hubris => {
            // Upstream pins the Hubris catalogue to its own gateway, never a
            // tenant-supplied host.
            return Url::parse("https://api.hubris.pw/v1/models")
                .map_err(|error| anyhow::anyhow!("invalid Hubris API URL: {error}"));
        }
        _ => {}
    }
    // An MWS project root exposes its model list under `/openai/v1/models`.
    if let Some(url) = crate::mws::mws_endpoint_if_project(api_base, "openai/v1/models") {
        return Url::parse(&url)
            .map_err(|error| anyhow::anyhow!("invalid MWS API URL {url}: {error}"));
    }
    let base = parse_http_base(api_base)?;
    match dialect {
        ProviderDialect::HuggingFace => {
            // TEI and TGI both expose `GET /info` directly under the base.
            let mut info = base;
            let path = format!("{}/info", info.path().trim_end_matches('/'));
            info.set_path(&path);
            Ok(info)
        }
        ProviderDialect::VolcEngine => {
            let mut origin = base;
            origin.set_path("/api/v3/models");
            origin.set_query(None);
            Ok(origin)
        }
        ProviderDialect::OpenRouter => {
            let mut origin = base;
            origin.set_path("/api/v1/models");
            origin.set_query(Some("output_modalities=all"));
            Ok(origin)
        }
        ProviderDialect::Vllm => {
            let base = ensure_v1_url(base);
            Ok(base.join("models")?)
        }
        _ => {
            let base = openai_v1_base(base);
            Ok(base.join("models")?)
        }
    }
}

fn parse_http_base(api_base: &str) -> Result<Url> {
    let trimmed = api_base.trim();
    if trimmed.is_empty() {
        anyhow::bail!("Provider API base is required for model discovery");
    }
    let mut url = Url::parse(trimmed)?;
    if !matches!(url.scheme(), "http" | "https") {
        anyhow::bail!("Provider API base must use http or https");
    }
    url.set_query(None);
    url.set_fragment(None);
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(url)
}

fn ensure_v1_url(mut url: Url) -> Url {
    let path = url.path().trim_end_matches('/');
    if !path.ends_with("/v1") {
        url.set_path(&format!("{path}/v1/"));
    }
    url
}

fn openai_v1_base(mut url: Url) -> Url {
    let path = url.path().to_string();
    let trimmed = path.trim_end_matches('/');
    // Provider-specific OpenAI compatibility bases such as Gemini's
    // `/v1beta/openai` already include the full API prefix; appending the
    // operation path directly is required instead of truncating at `/v1`.
    if trimmed.ends_with("/openai") || trimmed.contains("/v1beta/openai") {
        url.set_path(&format!("{trimmed}/"));
        return url;
    }
    if let Some(offset) = path.find("/v1") {
        url.set_path(&format!("{}/", &path[..offset + 3]));
    } else {
        url.set_path(&format!("{trimmed}/v1/"));
    }
    url
}

fn parse_openai_compatible_models(raw: &Value) -> Vec<DiscoveredModel> {
    let Some(models) = model_array(raw) else {
        return Vec::new();
    };
    models
        .iter()
        .filter_map(|model| {
            let name = model
                .get("id")
                .or_else(|| model.get("name"))
                .and_then(Value::as_str)?
                .to_string();
            Some(DiscoveredModel {
                model_types: infer_openai_model_types(&name),
                max_tokens: first_u64(
                    model,
                    &[
                        "max_tokens",
                        "max_completion_tokens",
                        "context_length",
                        "max_model_len",
                    ],
                )
                .unwrap_or(DEFAULT_MAX_TOKENS),
                name,
                features: Vec::new(),
                status: None,
            })
        })
        .collect()
}

fn parse_xinference_models(raw: &Value) -> Vec<DiscoveredModel> {
    let Some(models) = raw.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    models
        .iter()
        .filter_map(|model| {
            let name = model.get("id").and_then(Value::as_str)?.to_string();
            let model_type = match model
                .get("model_type")
                .and_then(Value::as_str)
                .unwrap_or_default()
            {
                "embedding" => ModelCapability::Embedding,
                "rerank" => ModelCapability::Rerank,
                "image" => ModelCapability::ImageToText,
                "TTS" => ModelCapability::TextToSpeech,
                "asr" | "speech2text" => ModelCapability::SpeechToText,
                "ocr" => ModelCapability::Ocr,
                _ => ModelCapability::Chat,
            };
            Some(DiscoveredModel {
                name,
                model_types: vec![model_type],
                features: Vec::new(),
                max_tokens: first_u64(model, &["context_length", "max_tokens"])
                    .unwrap_or(DEFAULT_MAX_TOKENS),
                status: None,
            })
        })
        .collect()
}

fn parse_volcengine_models(raw: &Value) -> Vec<DiscoveredModel> {
    let Some(models) = raw.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    models
        .iter()
        .filter_map(|model| {
            let status = model
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if status == "Shutdown" {
                return None;
            }
            let name = model.get("id").and_then(Value::as_str)?.to_string();
            let mut model_types = Vec::new();
            if model.get("domain").and_then(Value::as_str) == Some("Embedding")
                || string_array(model.get("task_type"))
                    .iter()
                    .any(|value| matches!(*value, "TextEmbedding" | "ImageEmbedding"))
            {
                model_types.push(ModelCapability::Embedding);
            } else {
                let modalities = model.get("modalities").unwrap_or(&Value::Null);
                let input = string_array(modalities.get("input_modalities"));
                let output = string_array(modalities.get("output_modalities"));
                if output.contains(&"text") {
                    model_types.push(ModelCapability::Chat);
                }
                if output.contains(&"embeddings") {
                    model_types.push(ModelCapability::Embedding);
                }
                if input.contains(&"image") && output.contains(&"text") {
                    model_types.push(ModelCapability::ImageToText);
                }
                if input.contains(&"audio") && output.contains(&"text") {
                    model_types.push(ModelCapability::SpeechToText);
                }
                if output.contains(&"audio") {
                    model_types.push(ModelCapability::TextToSpeech);
                }
            }
            deduplicate_capabilities(&mut model_types);
            if model_types.is_empty() {
                return None;
            }
            let mut features = Vec::new();
            if model
                .pointer("/features/tools/function_calling")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                features.push("is_tools".to_string());
            }
            if model
                .pointer("/token_limits/max_reasoning_token_length")
                .and_then(Value::as_u64)
                .unwrap_or_default()
                > 0
            {
                features.push("thinking".to_string());
            }
            Some(DiscoveredModel {
                name,
                model_types,
                features,
                max_tokens: model
                    .pointer("/token_limits/max_input_token_length")
                    .and_then(Value::as_u64)
                    .unwrap_or(DEFAULT_MAX_TOKENS),
                status: (!status.is_empty()).then(|| status.to_string()),
            })
        })
        .collect()
}

fn parse_openrouter_models(raw: &Value) -> Vec<DiscoveredModel> {
    let Some(models) = model_array(raw) else {
        return Vec::new();
    };
    models
        .iter()
        .filter_map(|model| {
            let name = model
                .get("id")
                .or_else(|| model.get("name"))
                .or_else(|| model.get("canonical_slug"))
                .and_then(Value::as_str)?
                .to_string();
            let architecture = model.get("architecture").unwrap_or(&Value::Null);
            let input = string_array(architecture.get("input_modalities"));
            let output = string_array(architecture.get("output_modalities"));
            let parameters = string_array(model.get("supported_parameters"));
            let mut model_types = Vec::new();
            if output.contains(&"text") {
                model_types.push(ModelCapability::Chat);
            }
            if output.contains(&"embeddings") {
                model_types.push(ModelCapability::Embedding);
            }
            if input.contains(&"image") && output.contains(&"text") {
                model_types.push(ModelCapability::ImageToText);
            }
            if input.contains(&"audio") && output.contains(&"text") {
                model_types.push(ModelCapability::SpeechToText);
            }
            if output.contains(&"audio") {
                model_types.push(ModelCapability::TextToSpeech);
            }
            deduplicate_capabilities(&mut model_types);
            let mut features = Vec::new();
            if parameters.contains(&"tools") {
                features.push("is_tools".to_string());
            }
            if parameters
                .iter()
                .any(|value| matches!(*value, "reasoning" | "include_reasoning"))
            {
                features.push("thinking".to_string());
            }
            Some(DiscoveredModel {
                name,
                model_types,
                features,
                max_tokens: model
                    .pointer("/top_provider/max_completion_tokens")
                    .and_then(Value::as_u64)
                    .filter(|value| *value > 0)
                    .or_else(|| model.get("context_length").and_then(Value::as_u64))
                    .filter(|value| *value > 0)
                    .or_else(|| {
                        model
                            .pointer("/top_provider/context_length")
                            .and_then(Value::as_u64)
                            .filter(|value| *value > 0)
                    })
                    .unwrap_or(DEFAULT_MAX_TOKENS),
                status: None,
            })
        })
        .collect()
}

fn parse_huggingface_info(raw: &Value) -> Vec<DiscoveredModel> {
    if !raw.is_object() {
        return Vec::new();
    }
    let Some(model_id) = raw
        .get("model_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return Vec::new();
    };
    let model_types = match raw.get("model_type") {
        // TEI format: {"embedding": {"pooling": "cls"}} / {"reranker": {...}}
        Some(Value::Object(model_type)) => {
            if model_type.contains_key("embedding") {
                vec![ModelCapability::Embedding]
            } else if model_type.contains_key("reranker") {
                vec![ModelCapability::Rerank]
            } else {
                Vec::new()
            }
        }
        // TGI format: "text-generation" / "text2text-generation"
        Some(Value::String(model_type)) => {
            if model_type.to_lowercase().contains("embedding") {
                vec![ModelCapability::Embedding]
            } else {
                vec![ModelCapability::Chat]
            }
        }
        _ => Vec::new(),
    };
    if model_types.is_empty() {
        return Vec::new();
    }
    let max_tokens = first_u64(raw, &["max_input_length", "max_total_tokens"])
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_MAX_TOKENS);
    vec![DiscoveredModel {
        name: model_id.to_string(),
        model_types,
        features: Vec::new(),
        max_tokens,
        status: None,
    }]
}

fn parse_greenpt_models(raw: &Value) -> Vec<DiscoveredModel> {
    parse_openai_compatible_models(raw)
        .into_iter()
        .map(|mut model| {
            match model.name.as_str() {
                "green-embedding" | "qwen3-embedding-8b" => {
                    model.model_types = vec![ModelCapability::Embedding];
                }
                "green-rerank" => {
                    model.model_types = vec![ModelCapability::Rerank];
                }
                "green-s" | "green-s-pro" => {
                    model.model_types = vec![ModelCapability::SpeechToText];
                }
                _ => {}
            }
            match model.name.as_str() {
                "glm-5.2" => model.max_tokens = 1_000_000,
                "kimi-k2.7-code" => model.max_tokens = 262_144,
                "green-embedding" | "qwen3-embedding-8b" | "green-rerank" => {
                    model.max_tokens = 32_768;
                }
                _ => {}
            }
            if model.model_types == vec![ModelCapability::Chat] {
                model.features = vec!["is_tools".to_string()];
            }
            model
        })
        .collect()
}

const SYNTHORAI_MODELS_FIXTURE: &str = include_str!("api/fixtures/models/synthorai.json");

fn synthorai_allowed_chat_models() -> Vec<String> {
    let Ok(config) = serde_json::from_str::<Value>(SYNTHORAI_MODELS_FIXTURE) else {
        return Vec::new();
    };
    config
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|model| {
            let name = model
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())?;
            let model_types = string_array(model.get("model_types"));
            model_types.contains(&"chat").then(|| name.to_string())
        })
        .collect()
}

fn parse_synthorai_models(raw: &Value) -> Vec<DiscoveredModel> {
    let models = parse_openai_compatible_models(raw);
    let allowed = synthorai_allowed_chat_models();
    if allowed.is_empty() {
        return models;
    }
    models
        .into_iter()
        .filter(|model| allowed.iter().any(|name| name == &model.name))
        .collect()
}

const AIMLAPI_VISION_HINTS: &[&str] = &[
    "gpt-4o",
    "gpt-4.1",
    "gpt-4-turbo",
    "gpt-5",
    "chatgpt-4o",
    "claude-3",
    "claude-opus-4",
    "claude-sonnet-4",
    "claude-haiku-4",
    "gemini",
    "qwen-vl",
    "qwen2-vl",
    "qwen2.5-vl",
    "qwen3-vl",
    "internvl",
    "llava",
    "pixtral",
    "minicpm-v",
    "glm-4v",
    "glm-4.1v",
    "llama-3.2",
    "llama-4",
    "grok-2-vision",
    "grok-4",
    "vision",
    "-vl",
];

fn aimlapi_model_type(value: &str) -> Option<ModelCapability> {
    match value {
        "openai/chat-completions" | "openai/responses/submit" | "anthropic/messages" => {
            Some(ModelCapability::Chat)
        }
        "openai/embeddings" => Some(ModelCapability::Embedding),
        "internal/text-to-speech" => Some(ModelCapability::TextToSpeech),
        "internal/speech-to-text/submit" => Some(ModelCapability::SpeechToText),
        _ => None,
    }
}

fn parse_aimlapi_models(raw: &Value) -> Vec<DiscoveredModel> {
    let Some(models) = model_array(raw) else {
        return Vec::new();
    };
    let mut merged: Vec<DiscoveredModel> = Vec::new();
    let mut index: BTreeMap<String, usize> = BTreeMap::new();
    for model in models {
        let Some(object) = model.as_object() else {
            continue;
        };
        let Some(model_id) = object
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let Some(model_type) = object
            .get("type")
            .and_then(Value::as_str)
            .and_then(aimlapi_model_type)
        else {
            continue;
        };
        let position = match index.get(model_id) {
            Some(position) => *position,
            None => {
                let max_tokens = object
                    .get("info")
                    .and_then(|info| info.get("contextLength"))
                    .and_then(Value::as_u64)
                    .filter(|value| *value > 0)
                    .unwrap_or(DEFAULT_MAX_TOKENS);
                merged.push(DiscoveredModel {
                    name: model_id.to_string(),
                    model_types: Vec::new(),
                    features: Vec::new(),
                    max_tokens,
                    status: None,
                });
                index.insert(model_id.to_string(), merged.len() - 1);
                merged.len() - 1
            }
        };
        let entry = &mut merged[position];
        if !entry.model_types.contains(&model_type) {
            entry.model_types.push(model_type);
        }
        if model_type == ModelCapability::Chat
            && !entry.model_types.contains(&ModelCapability::ImageToText)
            && contains_hint(&model_id.to_lowercase(), AIMLAPI_VISION_HINTS)
        {
            entry.model_types.push(ModelCapability::ImageToText);
        }
    }
    merged
}

fn parse_nvidia_models(raw: &Value) -> Vec<DiscoveredModel> {
    let mut unique: BTreeMap<String, DiscoveredModel> = BTreeMap::new();
    for mut model in parse_openai_compatible_models(raw) {
        let name = model.name.trim().to_string();
        if name.is_empty() || unique.contains_key(&name) {
            continue;
        }
        model.name = name.clone();
        unique.insert(name, model);
    }
    unique.into_values().collect()
}

fn nvidia_catalog_page(catalog: &Value) -> Option<(&[Value], usize)> {
    let results = catalog.get("results")?.as_array()?;
    for group in results {
        let Some(group) = group.as_object() else {
            continue;
        };
        if group.get("groupValue").and_then(Value::as_str) != Some("ENDPOINT") {
            continue;
        }
        let resources = group.get("resources")?.as_array()?;
        let total_count = group.get("totalCount")?.as_i64()?;
        if total_count < 0 {
            return None;
        }
        return Some((resources.as_slice(), total_count as usize));
    }
    None
}

fn nvidia_catalog_resources(catalogs: &[Value]) -> Option<Vec<&Value>> {
    let mut resources = Vec::new();
    let mut total_count: Option<usize> = None;
    for catalog in catalogs {
        let (page_resources, page_total_count) = nvidia_catalog_page(catalog)?;
        match total_count {
            None => total_count = Some(page_total_count),
            Some(existing) if existing != page_total_count => return None,
            _ => {}
        }
        resources.extend(page_resources.iter());
    }
    let total_count = total_count?;
    if resources.len() < total_count {
        return None;
    }
    Some(resources)
}

fn nvidia_label_values<'a>(resource: &'a Value, key: &str, field: &str) -> Vec<&'a str> {
    let Some(labels) = resource.get("labels").and_then(Value::as_array) else {
        return Vec::new();
    };
    for label in labels {
        let Some(label) = label.as_object() else {
            continue;
        };
        if label.get("key").and_then(Value::as_str) != Some(key) {
            continue;
        }
        return label
            .get(field)
            .and_then(Value::as_array)
            .map(|values| values.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
    }
    Vec::new()
}

fn nvidia_attribute_value<'a>(resource: &'a Value, key: &str) -> Option<&'a Value> {
    let attributes = resource.get("attributes").and_then(Value::as_array)?;
    for attribute in attributes {
        let Some(attribute) = attribute.as_object() else {
            continue;
        };
        if attribute.get("key").and_then(Value::as_str) == Some(key) {
            return attribute.get("value");
        }
    }
    None
}

fn json_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn nvidia_is_active_free_endpoint(resource: &Value, now: chrono::NaiveDate) -> bool {
    if !nvidia_label_values(resource, "nimType", "values").contains(&"Free Endpoint") {
        return false;
    }
    let deprecation = match nvidia_attribute_value(resource, "DEPRECATION") {
        None => return true,
        Some(value) if !json_truthy(value) => return true,
        Some(value) => value,
    };
    let Some(text) = deprecation.as_str() else {
        return false;
    };
    let Ok(cutoff) = chrono::NaiveDate::parse_from_str(text, "%m/%d/%Y") else {
        return false;
    };
    cutoff > now
}

fn nvidia_normalized_publisher(value: &str) -> String {
    value.trim().to_lowercase().replace('_', "-")
}

fn nvidia_display_name(resource: &Value) -> Option<&str> {
    for field in ["displayName", "name"] {
        match resource.get(field) {
            Some(value) if json_truthy(value) => {
                return value.as_str().filter(|name| !name.is_empty());
            }
            _ => {}
        }
    }
    None
}

fn nvidia_active_endpoint_keys(
    resources: &[&Value],
    now: chrono::NaiveDate,
) -> BTreeSet<(String, String)> {
    let mut active = BTreeSet::new();
    for resource in resources {
        if !resource.is_object() || !nvidia_is_active_free_endpoint(resource, now) {
            continue;
        }
        let publishers = nvidia_label_values(resource, "publisher", "unresolvedValues");
        let Some(publisher) = publishers.first() else {
            continue;
        };
        let Some(display_name) = nvidia_display_name(resource) else {
            continue;
        };
        active.insert((
            nvidia_normalized_publisher(publisher),
            display_name.to_string(),
        ));
    }
    active
}

fn filter_nvidia_hosted_models(
    models: &[DiscoveredModel],
    catalogs: &[Value],
    now: chrono::NaiveDate,
) -> Vec<DiscoveredModel> {
    let Some(resources) = nvidia_catalog_resources(catalogs) else {
        return Vec::new();
    };
    let active = nvidia_active_endpoint_keys(&resources, now);
    models
        .iter()
        .filter(|model| {
            let Some((publisher, model_name)) = model.name.split_once('/') else {
                return false;
            };
            active.contains(&(
                nvidia_normalized_publisher(publisher),
                model_name.to_string(),
            ))
        })
        .cloned()
        .collect()
}

fn parse_mws_models(raw: &Value) -> Vec<DiscoveredModel> {
    parse_openai_compatible_models(raw)
        .into_iter()
        .filter(|model| {
            model.model_types.len() == 1
                && matches!(
                    model.model_types[0],
                    ModelCapability::Chat | ModelCapability::Embedding | ModelCapability::Rerank
                )
        })
        .collect()
}

fn parse_funasr_models(raw: &Value) -> Vec<DiscoveredModel> {
    let Some(models) = raw.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    models
        .iter()
        .filter_map(|model| {
            let name = model
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())?;
            Some(DiscoveredModel {
                name: name.to_string(),
                model_types: vec![ModelCapability::SpeechToText],
                features: Vec::new(),
                max_tokens: DEFAULT_MAX_TOKENS,
                status: None,
            })
        })
        .collect()
}

fn parse_ollama_detail(name: &str, detail: &Value, local_ai: bool) -> Option<DiscoveredModel> {
    let capabilities = string_array(detail.get("capabilities"));
    let mut model_types = Vec::new();
    if capabilities.contains(&"completion") {
        model_types.push(ModelCapability::Chat);
    }
    if capabilities.contains(&"vision") {
        model_types.push(ModelCapability::ImageToText);
    }
    if capabilities.contains(&"embedding") {
        model_types.push(ModelCapability::Embedding);
    }
    deduplicate_capabilities(&mut model_types);
    let mut features = Vec::new();
    if capabilities.contains(&"thinking") {
        features.push("thinking".to_string());
    }
    if capabilities.contains(&"tools") {
        features.push("is_tools".to_string());
    }
    let model_info = detail.get("model_info")?;
    let max_tokens = if local_ai {
        model_info
            .get("general.context_length")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
    } else {
        let family = detail
            .pointer("/details/family")
            .and_then(Value::as_str)
            .unwrap_or_default();
        model_info
            .get(format!("{family}.context_length"))
            .and_then(Value::as_u64)
    }
    .unwrap_or(DEFAULT_MAX_TOKENS);
    let name = if local_ai {
        name.rsplit_once(':').map_or(name, |(base, _)| base)
    } else {
        name
    };
    Some(DiscoveredModel {
        name: name.to_string(),
        model_types,
        features,
        max_tokens,
        status: None,
    })
}

fn infer_openai_model_types(name: &str) -> Vec<ModelCapability> {
    let name = name.to_ascii_lowercase();
    if contains_hint(&name, &["ocr"]) {
        return vec![ModelCapability::Ocr, ModelCapability::ImageToText];
    }
    if contains_hint(&name, &["rerank", "reranker"]) {
        return vec![ModelCapability::Rerank];
    }
    if contains_hint(&name, &["embed", "embedding", "bge"]) {
        return vec![ModelCapability::Embedding];
    }
    if contains_hint(
        &name,
        &["asr", "stt", "transcribe", "transcriber", "whisper"],
    ) {
        return vec![ModelCapability::SpeechToText];
    }
    if contains_hint(&name, &["tts", "text-to-speech"]) {
        return vec![ModelCapability::TextToSpeech];
    }
    let mut model_types = vec![ModelCapability::Chat];
    if contains_hint(
        &name,
        &[
            "vl",
            "vision",
            "llava",
            "internvl",
            "minicpm-v",
            "gpt-4o",
            "glm-4v",
            "qvq",
            "qwen-vl",
            "pixtral",
        ],
    ) {
        model_types.push(ModelCapability::ImageToText);
    }
    model_types
}

fn normalize_provider_name(value: &str) -> String {
    value
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn normalize_json_secret(raw: &str, field: &str) -> Option<String> {
    let Ok(value) = serde_json::from_str::<Value>(raw) else {
        return Some(raw.to_string());
    };
    let Some(value) = value.as_object().and_then(|object| object.get(field)) else {
        return Some(raw.to_string());
    };
    match value {
        Value::Null => None,
        Value::String(value) => Some(value.clone()),
        value => Some(value.to_string()),
    }
}

fn contains_hint(value: &str, hints: &[&str]) -> bool {
    hints.iter().any(|hint| value.contains(hint))
}

fn model_array(raw: &Value) -> Option<&Vec<Value>> {
    raw.get("data")
        .and_then(Value::as_array)
        .or_else(|| raw.as_array())
}

fn string_array(value: Option<&Value>) -> Vec<&str> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect()
}

fn first_u64(value: &Value, fields: &[&str]) -> Option<u64> {
    fields
        .iter()
        .find_map(|field| {
            value
                .get(*field)
                .and_then(Value::as_u64)
                .filter(|value| *value > 0)
        })
}

fn deduplicate_capabilities(capabilities: &mut Vec<ModelCapability>) {
    let mut seen = Vec::new();
    capabilities.retain(|capability| {
        if seen.contains(capability) {
            false
        } else {
            seen.push(*capability);
            true
        }
    });
}

// ── Provider model catalog (seeded from RAGFlow conf/models/*.json) ────────
//
// The 20 provider fixtures under `src/api/fixtures/models/` mirror RAGFlow's
// `conf/models/<factory>.json` verbatim (name / url{default,singapore,us,global}
// / url_suffix{chat,embedding,rerank,...} / models / features). They are embedded
// at compile time and exposed for the providers page model browser and for
// callers that need the static catalog of a factory without a live API call.

/// One model entry from a provider catalog fixture.
#[derive(Debug, Clone, Serialize)]
pub struct ModelInfo {
    pub name: String,
    pub max_tokens: u64,
    /// Canonical capability tags: `chat` / `embedding` / `rerank` /
    /// `image2text` / `speech2text` / `tts` / `ocr` (RAGFlow's `vision` and
    /// `asr` are normalized onto the RayRAG capability names).
    pub model_types: Vec<String>,
    /// True when the fixture marks this model as thinking-capable.
    pub thinking: bool,
}

/// A seeded provider catalog fixture (mirrors RAGFlow conf/models/<factory>.json).
#[derive(Debug, Clone, Serialize)]
pub struct ProviderModels {
    /// Fixture key, e.g. `"deepseek"`, `"openai"`, `"zhipu-ai"`.
    pub factory: String,
    /// Display name, e.g. `"DeepSeek"`.
    pub name: String,
    /// Region -> base URL (`default` / `singapore` / `us` / `global` ...).
    pub url: BTreeMap<String, String>,
    /// Endpoint kind -> URL suffix (`chat` / `embedding` / `rerank` / ...).
    pub url_suffix: BTreeMap<String, String>,
    /// Seeded model list (empty for dynamic providers such as Ollama/vLLM).
    pub models: Vec<ModelInfo>,
    /// Free-form `features` object preserved verbatim from the fixture.
    pub features: Option<Value>,
}

/// All 61 RAGFlow provider fixtures, embedded at compile time.
const PROVIDER_MODEL_FIXTURES: &[(&str, &str)] = &[
    ("aliyun", include_str!("api/fixtures/models/aliyun.json")),
    ("baidu", include_str!("api/fixtures/models/baidu.json")),
    ("cohere", include_str!("api/fixtures/models/cohere.json")),
    (
        "deepseek",
        include_str!("api/fixtures/models/deepseek.json"),
    ),
    ("deerapi", include_str!("api/fixtures/models/deerapi.json")),
    (
        "fishaudio",
        include_str!("api/fixtures/models/fishaudio.json"),
    ),
    ("gitee", include_str!("api/fixtures/models/gitee.json")),
    ("google", include_str!("api/fixtures/models/google.json")),
    (
        "huggingface",
        include_str!("api/fixtures/models/huggingface.json"),
    ),
    (
        "lmstudio",
        include_str!("api/fixtures/models/lmstudio.json"),
    ),
    ("minimax", include_str!("api/fixtures/models/minimax.json")),
    (
        "moonshot",
        include_str!("api/fixtures/models/moonshot.json"),
    ),
    ("nvidia", include_str!("api/fixtures/models/nvidia.json")),
    ("ollama", include_str!("api/fixtures/models/ollama.json")),
    ("openai", include_str!("api/fixtures/models/openai.json")),
    (
        "openrouter",
        include_str!("api/fixtures/models/openrouter.json"),
    ),
    (
        "siliconflow",
        include_str!("api/fixtures/models/siliconflow.json"),
    ),
    ("vllm", include_str!("api/fixtures/models/vllm.json")),
    (
        "volcengine",
        include_str!("api/fixtures/models/volcengine.json"),
    ),
    ("xai", include_str!("api/fixtures/models/xai.json")),
    (
        "zhipu-ai",
        include_str!("api/fixtures/models/zhipu-ai.json"),
    ),
    ("302ai", include_str!("api/fixtures/models/302ai.json")),
    (
        "anthropic",
        include_str!("api/fixtures/models/anthropic.json"),
    ),
    (
        "astraflow",
        include_str!("api/fixtures/models/astraflow.json"),
    ),
    ("avian", include_str!("api/fixtures/models/avian.json")),
    (
        "azure-openai",
        include_str!("api/fixtures/models/azure-openai.json"),
    ),
    (
        "baichuan",
        include_str!("api/fixtures/models/baichuan.json"),
    ),
    ("bedrock", include_str!("api/fixtures/models/bedrock.json")),
    (
        "cometapi",
        include_str!("api/fixtures/models/cometapi.json"),
    ),
    (
        "deepinfra",
        include_str!("api/fixtures/models/deepinfra.json"),
    ),
    (
        "futurmix",
        include_str!("api/fixtures/models/futurmix.json"),
    ),
    (
        "gpustack",
        include_str!("api/fixtures/models/gpustack.json"),
    ),
    ("groq", include_str!("api/fixtures/models/groq.json")),
    (
        "huaweicloud",
        include_str!("api/fixtures/models/huaweicloud.json"),
    ),
    ("hunyuan", include_str!("api/fixtures/models/hunyuan.json")),
    (
        "jiekouai",
        include_str!("api/fixtures/models/jiekouai.json"),
    ),
    ("jina", include_str!("api/fixtures/models/jina.json")),
    ("localai", include_str!("api/fixtures/models/localai.json")),
    ("longcat", include_str!("api/fixtures/models/longcat.json")),
    ("mineru", include_str!("api/fixtures/models/mineru.json")),
    (
        "mineru_local",
        include_str!("api/fixtures/models/mineru_local.json"),
    ),
    ("mistral", include_str!("api/fixtures/models/mistral.json")),
    (
        "modelscope",
        include_str!("api/fixtures/models/modelscope.json"),
    ),
    ("n1n", include_str!("api/fixtures/models/n1n.json")),
    ("novita", include_str!("api/fixtures/models/novita.json")),
    (
        "orcarouter",
        include_str!("api/fixtures/models/orcarouter.json"),
    ),
    (
        "paddleocr",
        include_str!("api/fixtures/models/paddleocr.json"),
    ),
    (
        "paddleocr_local",
        include_str!("api/fixtures/models/paddleocr_local.json"),
    ),
    (
        "perplexity",
        include_str!("api/fixtures/models/perplexity.json"),
    ),
    ("ppio", include_str!("api/fixtures/models/ppio.json")),
    ("qiniu", include_str!("api/fixtures/models/qiniu.json")),
    (
        "replicate",
        include_str!("api/fixtures/models/replicate.json"),
    ),
    ("stepfun", include_str!("api/fixtures/models/stepfun.json")),
    (
        "togetherai",
        include_str!("api/fixtures/models/togetherai.json"),
    ),
    (
        "tokenhub",
        include_str!("api/fixtures/models/tokenhub.json"),
    ),
    (
        "tokenpony",
        include_str!("api/fixtures/models/tokenpony.json"),
    ),
    ("upstage", include_str!("api/fixtures/models/upstage.json")),
    ("voyage", include_str!("api/fixtures/models/voyage.json")),
    ("xiaomi", include_str!("api/fixtures/models/xiaomi.json")),
    (
        "xinference",
        include_str!("api/fixtures/models/xinference.json"),
    ),
    ("xunfei", include_str!("api/fixtures/models/xunfei.json")),
];

/// Parse every embedded fixture into a `ProviderModels` entry.
pub fn provider_model_catalog() -> Vec<ProviderModels> {
    PROVIDER_MODEL_FIXTURES
        .iter()
        .filter_map(|(factory, raw)| parse_provider_models(factory, raw))
        .collect()
}

/// Static model list for a factory key (e.g. `"deepseek"`, `"zhipu-ai"`).
///
/// Returns an empty vector when the factory is unknown or carries no static
/// model list (dynamic providers like Ollama/vLLM discover models at runtime).
pub fn list_models_for(factory: &str) -> Vec<ModelInfo> {
    provider_model_catalog()
        .into_iter()
        .find(|provider| provider.factory == factory)
        .map(|provider| provider.models)
        .unwrap_or_default()
}

/// Resolve a RayRAG provider (id + display name) onto a catalog fixture key.
pub fn resolve_model_factory(provider_id: &str, provider_name: &str) -> Option<String> {
    let normalized_id = normalize_provider_name(provider_id);
    let normalized_name = normalize_provider_name(provider_name);
    let aliases: &[(&str, &str)] = &[
        ("zhipu", "zhipu-ai"),
        ("zhipuai", "zhipu-ai"),
        ("bigmodel", "zhipu-ai"),
        ("glm", "zhipu-ai"),
        ("qwen", "aliyun"),
        ("dashscope", "aliyun"),
        ("tongyiqianwen", "aliyun"),
        ("kimi", "moonshot"),
        ("doubao", "volcengine"),
        ("ark", "volcengine"),
        ("grok", "xai"),
        ("gemini", "google"),
        ("qianfan", "baidu"),
        ("baiduyiyan", "baidu"),
        ("claude", "anthropic"),
        ("anthropic", "anthropic"),
        ("hunyuan", "hunyuan"),
        ("tencent", "hunyuan"),
        ("tencenthunyuan", "hunyuan"),
        ("xunfei", "xunfei"),
        ("spark", "xunfei"),
        ("xunfeispark", "xunfei"),
        ("baichuan", "baichuan"),
        ("stepfun", "stepfun"),
        ("together", "togetherai"),
        ("togetherai", "togetherai"),
        ("voyage", "voyage"),
        ("voyageai", "voyage"),
        ("jina", "jina"),
        ("perplexity", "perplexity"),
        ("modelscope", "modelscope"),
        ("localai", "localai"),
        ("novita", "novita"),
        ("novitaai", "novita"),
        ("upstage", "upstage"),
        ("replicate", "replicate"),
        ("azure", "azure-openai"),
        ("azureopenai", "azure-openai"),
        ("bedrock", "bedrock"),
        ("gpustack", "gpustack"),
        ("deepinfra", "deepinfra"),
        ("ppio", "ppio"),
        ("qiniu", "qiniu"),
        ("xiaomi", "xiaomi"),
        ("n1n", "n1n"),
        ("302ai", "302ai"),
        ("tokenpony", "tokenpony"),
        ("cometapi", "cometapi"),
        ("longcat", "longcat"),
        ("jiekouai", "jiekouai"),
        ("astraflow", "astraflow"),
        ("astraflowcn", "astraflow"),
        ("deerapi", "deerapi"),
        ("avian", "avian"),
        ("futurmix", "futurmix"),
        ("orcarouter", "orcarouter"),
        ("tokenhub", "tokenhub"),
        ("huawei", "huaweicloud"),
        ("huaweicloud", "huaweicloud"),
        ("xinference", "xinference"),
        ("mineru", "mineru"),
        ("paddleocr", "paddleocr"),
        ("gitee", "gitee"),
        ("giteeai", "gitee"),
        ("googlecloud", "google"),
        ("siliconflowintl", "siliconflow"),
    ];
    for (needle, factory) in aliases {
        if normalized_id == *needle || normalized_name == *needle {
            return Some((*factory).to_string());
        }
    }
    for (factory, _) in PROVIDER_MODEL_FIXTURES {
        let key = normalize_provider_name(factory);
        if normalized_id == key || normalized_name == key {
            return Some((*factory).to_string());
        }
    }
    None
}

/// Compact payload for the providers page model browser:
/// `{ "<factory>": {"name": "...", "models": [{"n": "...", "t": ["chat", ...]}]} }`.
pub fn provider_models_payload() -> Value {
    let mut catalog = serde_json::Map::new();
    for provider in provider_model_catalog() {
        let models = provider
            .models
            .iter()
            .map(|model| {
                let mut tags = model.model_types.clone();
                if model.thinking && !tags.iter().any(|tag| tag == "thinking") {
                    tags.push("thinking".to_string());
                }
                serde_json::json!({ "n": model.name, "t": tags })
            })
            .collect::<Vec<_>>();
        catalog.insert(
            provider.factory.clone(),
            serde_json::json!({ "name": provider.name, "models": models }),
        );
    }
    Value::Object(catalog)
}

/// `(factory, display name, static model count)` for every seeded provider.
pub fn provider_catalog_summary() -> Vec<(String, String, usize)> {
    provider_model_catalog()
        .into_iter()
        .map(|provider| (provider.factory, provider.name, provider.models.len()))
        .collect()
}

// ═══════════════════════════════════════════════════════════════════════════
// RAGFlow conf/ coverage — llm_factories.json factory mapping.
//
// RAGFlow keeps two overlapping catalogs under `conf/`:
//   - `conf/models/<factory>.json`  — the "all models" catalog (name / url
//     regions / url_suffix / models[{name, max_tokens, model_types}]).
//     These 20 files are embedded verbatim in [`PROVIDER_MODEL_FIXTURES`].
//   - `conf/llm_factories.json`     — `{"factory_llm_infos": [...]}`, the
//     factory registry used by `common/settings.py` to build
//     `FACTORY_LLM_INFOS` / `LLM_FACTORIES` (factory name → endpoint +
//     hoisted `llm` model rows stamped with `fid`).
//
// The fixtures below rebuild the `factory_llm_infos` shape from the embedded
// conf/models catalog: every factory exposes its default endpoint and its
// model list with `llm_name` / `model_type` / `max_tokens` / `is_tools`.
// Per-model `is_tools` nuances of llm_factories.json are approximated by
// `model_types.contains("chat")` — the conf/models catalog does not carry a
// per-model tools flag. The DB-level `init_llm_factory()` normalization of
// llm_factories.json lives in `api::joint_services` (LlmFactoryRecord /
// `normalize_factory_llm_infos`).
// ═══════════════════════════════════════════════════════════════════════════

/// One model row of the factory mapping (llm_factories.json `llm` entry).
#[derive(Debug, Clone, Serialize)]
pub struct FactoryModelInfo {
    pub llm_name: String,
    /// Canonical capability: `chat` / `embedding` / `rerank` / `image2text`
    /// / `speech2text` / `tts` / `ocr` (normalized like [`ModelInfo`]).
    pub model_type: String,
    pub max_tokens: u64,
    /// True when the model carries the `chat` capability (best-effort
    /// approximation of llm_factories.json `is_tools`).
    pub is_tools: bool,
}

/// One factory mapping row (llm_factories.json `factory_llm_infos` entry):
/// factory name → default endpoint + model list.
#[derive(Debug, Clone, Serialize)]
pub struct FactoryLlmInfo {
    pub name: String,
    /// Default endpoint: fixture `url.default` wins, then the provider
    /// catalog preset base, then the empty string (self-hosted engines).
    pub url: String,
    pub llm: Vec<FactoryModelInfo>,
}

/// Rebuild the `factory_llm_infos` mapping for every embedded fixture.
pub fn factory_llm_infos() -> Vec<FactoryLlmInfo> {
    provider_model_catalog()
        .into_iter()
        .map(|provider| FactoryLlmInfo {
            name: provider.name,
            url: factory_endpoint(&provider.factory).unwrap_or_default(),
            llm: provider
                .models
                .iter()
                .map(|model| FactoryModelInfo {
                    llm_name: model.name.clone(),
                    model_type: model
                        .model_types
                        .first()
                        .cloned()
                        .unwrap_or_else(|| "chat".to_string()),
                    max_tokens: model.max_tokens,
                    is_tools: model.model_types.iter().any(|t| t == "chat"),
                })
                .collect(),
        })
        .collect()
}

/// Default endpoint for a factory key (e.g. `"deepseek"`):
/// fixture `url.default` → provider-catalog preset base → `None`.
pub fn factory_endpoint(factory: &str) -> Option<String> {
    provider_model_catalog()
        .into_iter()
        .find(|provider| provider.factory == factory)
        .and_then(|provider| provider.url.get("default").cloned())
        .or_else(|| crate::providers::provider_default_base(factory, factory))
}

/// `(factory, default endpoint, static model count)` — compact summary of the
/// llm_factories.json mapping for the providers page / diagnostics.
pub fn factory_mapping_summary() -> Vec<(String, String, usize)> {
    factory_llm_infos()
        .into_iter()
        .map(|info| (info.name, info.url, info.llm.len()))
        .collect()
}

fn parse_provider_models(factory: &str, raw: &str) -> Option<ProviderModels> {
    let value: Value = serde_json::from_str(raw).ok()?;
    let name = fixture_str(&value, &["name", "Name"])
        .unwrap_or(factory)
        .to_string();
    let url = fixture_object(&value, &["url"])
        .map(|object| {
            object
                .iter()
                .filter_map(|(region, url)| {
                    url.as_str().map(|url| (region.clone(), url.to_string()))
                })
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    let url_suffix = fixture_object(&value, &["url_suffix", "url-suffix"])
        .map(|object| {
            object
                .iter()
                .filter_map(|(kind, suffix)| {
                    suffix
                        .as_str()
                        .map(|suffix| (kind.clone(), suffix.to_string()))
                })
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();
    let models = value
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(parse_model_info)
        .collect();
    let features = value.get("features").cloned();
    Some(ProviderModels {
        factory: factory.to_string(),
        name,
        url,
        url_suffix,
        models,
        features,
    })
}

fn parse_model_info(model: &Value) -> Option<ModelInfo> {
    let name = fixture_str(model, &["name", "Name"])?.to_string();
    let max_tokens = model
        .get("max_tokens")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_MAX_TOKENS);
    let model_types = model
        .get("model_types")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(normalize_model_type)
        .collect::<Vec<_>>();
    let thinking = model
        .pointer("/thinking/default_value")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(ModelInfo {
        name,
        max_tokens,
        model_types,
        thinking,
    })
}

/// Map RAGFlow model_type labels onto RayRAG capability names.
fn normalize_model_type(raw: &str) -> String {
    match raw {
        "vision" | "image2text" | "image_to_text" => "image2text".to_string(),
        "asr" | "speech2text" | "speech_to_text" => "speech2text".to_string(),
        "tts" | "text_to_speech" => "tts".to_string(),
        "embedding" | "embeddings" => "embedding".to_string(),
        other => other.to_string(),
    }
}

fn fixture_str<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
}

fn fixture_object<'a>(
    value: &'a Value,
    keys: &[&str],
) -> Option<&'a serde_json::Map<String, Value>> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_object))
}

// ═══════════════════════════════════════════════════════════════════════════
// RAGFlow conf/all_models.json — flat model alias index. The internal Go SDK
// (internal/entity/models/model.go ProviderManager) builds `alias2ModelIndex`
// from this file (name + display aliases → canonical entry); the Python API
// and the React UI do not consume it. RayRAG ports the same alias-resolution
// semantics plus a UI-autocomplete search.
// ═══════════════════════════════════════════════════════════════════════════

/// One entry of the flat all-models catalog (`name` + display `alias` list).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AllModelEntry {
    pub name: String,
    #[serde(default)]
    pub alias: Vec<String>,
    #[serde(default)]
    pub model_types: Vec<String>,
}

static ALL_MODELS: std::sync::OnceLock<Vec<AllModelEntry>> = std::sync::OnceLock::new();
static ALL_MODEL_ALIASES: std::sync::OnceLock<BTreeMap<String, usize>> = std::sync::OnceLock::new();

fn all_models() -> &'static Vec<AllModelEntry> {
    ALL_MODELS.get_or_init(|| {
        serde_json::from_str::<serde_json::Value>(include_str!(
            "api/fixtures/models/all_models.json"
        ))
        .ok()
        .and_then(|value| value.get("models").cloned())
        .and_then(|models| serde_json::from_value::<Vec<AllModelEntry>>(models).ok())
        .unwrap_or_default()
    })
}

/// Lowercased alias → entry index. The Go SDK rejects duplicate aliases across
/// models; RayRAG keeps the first occurrence deterministically instead.
fn alias_index() -> &'static BTreeMap<String, usize> {
    ALL_MODEL_ALIASES.get_or_init(|| {
        let mut map = BTreeMap::new();
        for (idx, model) in all_models().iter().enumerate() {
            for alias in std::iter::once(&model.name).chain(model.alias.iter()) {
                let alias = alias.trim();
                if alias.is_empty() {
                    continue;
                }
                map.entry(alias.to_lowercase()).or_insert(idx);
            }
        }
        map
    })
}

/// Resolve a model name or display alias (case-insensitive) onto its canonical
/// flat-catalog entry, mirroring the Go SDK `alias2ModelIndex`.
pub fn resolve_model_alias(name: &str) -> Option<&'static AllModelEntry> {
    let idx = *alias_index().get(&name.trim().to_lowercase())?;
    all_models().get(idx)
}

/// Case-insensitive substring search over model names + aliases for the
/// Add-model autocomplete. Returns at most `limit` distinct entries.
pub fn search_model_aliases(query: &str, limit: usize) -> Vec<&'static AllModelEntry> {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return Vec::new();
    }
    let mut seen: BTreeMap<usize, &'static AllModelEntry> = BTreeMap::new();
    for (idx, model) in all_models().iter().enumerate() {
        let matched = std::iter::once(&model.name)
            .chain(model.alias.iter())
            .any(|alias| alias.to_lowercase().contains(&query));
        if matched {
            seen.entry(idx).or_insert(model);
        }
        if seen.len() >= limit {
            break;
        }
    }
    seen.into_values().collect()
}


