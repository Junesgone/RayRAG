//! LLM integration — RAG-enhanced chat with OpenAI-compatible APIs.
//!
//! Replaces RAGFlow's `rag/llm/` and `api/db/services/conversation_service.py`.
//! Supports:
//! - RAG chat (retrieve → build prompt → LLM answer)
//! - Multi-turn conversations (JSON persistence)
//! - Multiple LLM backends (MiniMax, OpenAI, local Qwen, etc.)

use crate::Result;
use crate::generation_params::{GenerationParams, GenerationParamsPatch};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, RwLock};

mod ocr_models;
mod speech_models;
mod tool_decorator;

pub use ocr_models::{
    MinerUOcrModel, MistralOcrOcrModel, OpenDataLoaderOcrModel, PaddleOcrOcrModel, SoMarkOcrModel,
};
pub use speech_models::{
    AsrProtocol, CompatAsrModel, FishAudioTtsModel, GreenPtAsrModel, HttpTtsModel, QwenAsrModel,
    QwenTtsModel, TencentCloudAsrModel, TtsProtocol, ZhipuAsrModel, ZhipuTtsModel,
};
pub use tool_decorator::{
    FunctionTool, FunctionToolSession, JsonType, ToolArgs, ToolFuture, ToolHandler, ToolParam,
    build_openai_schema, is_tool, parse_param_docs,
};

tokio::task_local! {
    static LLM_REQUEST_CONTEXT: Option<LlmRequestContext>;
}

/// Per-request identifiers forwarded to upstream LLM providers as the
/// OpenAI-standard `user` request field (upstream
/// `common/llm_request_context.py`). A chat turn, agent run, or parse/ingest
/// flow scopes the originating session/user with [`with_llm_request_context`];
/// chat completions read the value through [`current_llm_user`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LlmRequestContext {
    pub session_id: Option<String>,
    pub user_id: Option<String>,
}

impl LlmRequestContext {
    pub fn new(session_id: Option<&str>, user_id: Option<&str>) -> Self {
        let session_id = session_id
            .filter(|value| !value.is_empty())
            .map(|value| value.chars().take(128).collect());
        let user_id = user_id.and_then(normalize_llm_user_id);
        Self {
            session_id,
            user_id,
        }
    }

    /// Upstream `current_llm_user`: prefer the session id, fall back to the
    /// user id.
    pub fn user(&self) -> Option<&str> {
        self.session_id.as_deref().or(self.user_id.as_deref())
    }

    fn is_empty(&self) -> bool {
        self.session_id.is_none() && self.user_id.is_none()
    }
}

/// Sanitize an optional end-user id (upstream `normalize_llm_user_id`):
/// trim whitespace, reject blanks and cap at 128 characters.
pub fn normalize_llm_user_id(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(128).collect())
}

/// Identifier to forward as the provider `user` field, or `None` when no
/// request context is active. Prefers `session_id` over `user_id`.
pub fn current_llm_user() -> Option<String> {
    LLM_REQUEST_CONTEXT
        .try_with(|context| {
            context
                .as_ref()
                .and_then(|context| context.user().map(str::to_string))
        })
        .ok()
        .flatten()
}

/// Install the current request identifiers for the duration of `future`
/// (upstream `set_llm_request_context` / `reset_llm_request_context`). The
/// scope restores the previous context when the future completes.
pub async fn with_llm_request_context<F>(
    session_id: Option<&str>,
    user_id: Option<&str>,
    future: F,
) -> F::Output
where
    F: std::future::Future,
{
    let context = LlmRequestContext::new(session_id, user_id);
    let value = (!context.is_empty()).then_some(context);
    LLM_REQUEST_CONTEXT.scope(value, future).await
}

/// Add the request-context user field unless the caller already supplied a
/// `user` key (an explicit empty string suppresses forwarding, matching
/// upstream's key-presence check).
fn inject_current_llm_user(body: &mut serde_json::Value) {
    let Some(object) = body.as_object_mut() else {
        return;
    };
    if object.contains_key("user") {
        return;
    }
    if let Some(user) = current_llm_user() {
        object.insert("user".into(), serde_json::Value::String(user));
    }
}

/// A single message in a conversation (OpenAI format).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    #[serde(default = "new_message_id")]
    pub id: String,
    pub role: String, // "system", "user", "assistant"
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citations: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub references: Vec<ChunkReference>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbup: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
    /// Provider-reported usage for the completion that produced this message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    #[serde(default = "now_ms")]
    pub created_at: u64,
}

/// Token accounting returned by an upstream chat provider.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

impl TokenUsage {
    pub(crate) fn normalized(self) -> Option<Self> {
        let inferred_total = self.prompt_tokens.saturating_add(self.completion_tokens);
        let total_tokens = if self.total_tokens == 0 {
            inferred_total
        } else {
            self.total_tokens
        };
        (total_tokens > 0).then_some(Self {
            total_tokens,
            ..self
        })
    }
}

/// Content plus optional exact provider token usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatCompletion {
    pub content: String,
    pub usage: Option<TokenUsage>,
}

/// OpenAI-compatible function payload embedded in an assistant tool call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolFunctionCall {
    pub name: String,
    pub arguments: String,
}

/// A single model-requested function call.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolCall {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ToolFunctionCall,
}

/// The richer message envelope required by the OpenAI tool-calling protocol.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolChatMessage {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
}

impl ToolChatMessage {
    pub fn from_chat(message: &ChatMessage) -> Self {
        Self {
            role: message.role.clone(),
            content: Some(message.content.clone()),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    pub fn assistant(tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: "assistant".into(),
            content: None,
            tool_calls,
            tool_call_id: None,
        }
    }

    pub fn tool(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".into(),
            content: Some(content.into()),
            tool_calls: Vec::new(),
            tool_call_id: Some(tool_call_id.into()),
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: Some(content.into()),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }
}

/// Assistant text, requested function calls and exact per-request usage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolChatCompletion {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Option<TokenUsage>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChunkReference {
    /// The document this chunk came from, when the caller knows it. The guide's reference objects
    /// carry it (`document_id`, `document_name`), and `doc_aggs` is aggregated from the names.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_name: Option<String>,

    #[serde(alias = "chunk_id")]
    pub id: String,
    #[serde(alias = "dataset_id")]
    pub kb_id: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub similarity: Option<f32>,
    #[serde(default)]
    pub vector_similarity: Option<f32>,
    #[serde(default)]
    pub term_similarity: Option<f32>,
    /// The metadata of the document this chunk belongs to, when the caller asked for it.
    /// `extra_body.reference_metadata` in the OpenAI-compatible API is what populates it, so it is
    /// absent unless requested rather than always carried around.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub document_metadata: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Clone)]
pub struct MessageFeedbackTarget {
    pub prior_thumb: Option<bool>,
    pub prior_feedback: Option<String>,
    pub references: Vec<ChunkReference>,
}

#[derive(Debug, Clone)]
pub struct RegenerationTarget {
    pub question: String,
    pub prior_answer: String,
    pub history: Vec<ChatMessage>,
    pub kb_ids: Vec<String>,
    pub chat_model: Option<String>,
    pub embedding_model: Option<String>,
}

pub struct AssistantMessageReplacement {
    pub expected_prior_answer: String,
    pub answer: String,
    pub citations: Vec<String>,
    pub references: Vec<ChunkReference>,
    pub kb_ids: Vec<String>,
    pub chat_model: Option<String>,
    pub embedding_model: Option<String>,
    pub usage: Option<TokenUsage>,
}

pub struct ConversationExchange {
    pub question: String,
    pub answer: String,
    pub citations: Vec<String>,
    pub references: Vec<ChunkReference>,
    pub settings: Option<(Vec<String>, Option<String>, Option<String>)>,
    pub duration_ms: u64,
    pub usage: Option<TokenUsage>,
}

impl ChatMessage {
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            id: new_message_id(),
            role: role.into(),
            content: content.into(),
            citations: None,
            references: Vec::new(),
            thumbup: None,
            feedback: None,
            usage: None,
            created_at: now_ms(),
        }
    }
}

/// A conversation (multi-turn chat session).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Conversation {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub owner_id: String,
    /// Tenant that owns this session. Legacy records are migrated to owner_id.
    #[serde(default)]
    pub tenant_id: String,
    /// Session origin. Legacy records predate this field and are normal chats.
    #[serde(default = "default_conversation_source")]
    pub source: String,
    /// Agent/canvas identifier for agent-originated sessions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canvas_id: Option<String>,
    /// Chat app this conversation belongs to (RAGFlow 0.26.4 chat-app model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(default)]
    pub kb_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedding_model: Option<String>,
    pub messages: Vec<ChatMessage>,
    /// Cumulative generation time for completed assistant rounds.
    #[serde(default)]
    pub duration_ms: u64,
    /// Canvas DSL snapshot: captured when an agent session is created and
    /// refreshed after every agent run (RAGFlow `API4Conversation.dsl`,
    /// written by `conv.dsl = str(canvas)` in `Completion.save`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dsl: Option<serde_json::Value>,
    /// Error raised by the latest agent run (RAGFlow
    /// `API4Conversation.errors` / `conv.errors = canvas.error`). `None` means
    /// the last run finished cleanly, which is the log page's green status dot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errors: Option<String>,
    /// Canvas version title captured at session creation (RAGFlow
    /// `API4Conversation.version_title`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_title: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
}

fn default_conversation_source() -> String {
    "chat".into()
}

/// Everything `create_agent_session` needs to persist a new agent session.
/// Borrowed so the handler can pass request strings straight through; `dsl` and
/// `version_title` are owned because both come from other stores.
pub struct NewAgentSession<'a> {
    pub owner_id: &'a str,
    pub tenant_id: &'a str,
    pub canvas_id: &'a str,
    pub name: &'a str,
    pub kb_ids: Vec<String>,
    pub prologue: &'a str,
    pub dsl: Option<serde_json::Value>,
    pub version_title: Option<String>,
}

/// LLM client configuration.
#[derive(Debug, Clone)]
pub struct LlmConfig {
    /// Provider name when known (e.g. Replicate); some protocols cannot be
    /// inferred from the base URL alone.
    pub provider: Option<String>,
    /// API base URL (OpenAI-compatible)
    pub api_base: String,
    /// Optional Bedrock runtime base URL override (custom endpoint or tests);
    /// when empty the regional AWS endpoint is derived from `bedrock_region`.
    pub bedrock_endpoint: Option<String>,
    /// API key
    pub api_key: String,
    /// Model name
    pub model: String,
    /// Generation defaults overridden by supported request fields.
    pub generation: GenerationParams,
    /// System prompt prefix
    pub system_prompt: String,
    /// DeepSeek application-API switches (deepseek-flash only).
    pub deepseek: DeepSeekOptions,
}

/// DeepSeek's built-in application tools and safety switch.
///
/// deepseek-flash (V4.1-Flash) accepts server-side tools in the ordinary
/// Chat Completions request: deepseek_web_search runs web/image search,
/// deepseek_read_url reads links in the user message, and safety_check
/// enables input/output moderation. They are service-side, so the client
/// declares them but never executes a tool round itself.
///
/// All values are opt-in environment switches; None means "omit the field".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeepSeekOptions {
    pub web_search: bool,
    pub read_url: bool,
    pub safety_check: Option<String>,
    pub thinking: Option<String>,
}

impl DeepSeekOptions {
    /// Read the DeepSeek switches from the process environment.
    ///
    /// DEEPSEEK_WEB_SEARCH / DEEPSEEK_READ_URL accept the usual truthy
    /// spellings; DEEPSEEK_SAFETY_CHECK accepts low/high; and
    /// DEEPSEEK_THINKING accepts enabled/disabled. Unknown values are
    /// ignored rather than forwarded (DeepSeek answers 400 for an invalid
    /// safety_check.level).
    pub fn from_env() -> Self {
        fn flag(name: &str) -> bool {
            std::env::var(name)
                .map(|value| {
                    matches!(
                        value.trim().to_ascii_lowercase().as_str(),
                        "1" | "true" | "yes" | "on"
                    )
                })
                .unwrap_or(false)
        }
        fn choice(name: &str, allowed: &[&str]) -> Option<String> {
            std::env::var(name)
                .ok()
                .map(|value| value.trim().to_ascii_lowercase())
                .filter(|value| allowed.contains(&value.as_str()))
        }
        Self {
            web_search: flag("DEEPSEEK_WEB_SEARCH"),
            read_url: flag("DEEPSEEK_READ_URL"),
            safety_check: choice("DEEPSEEK_SAFETY_CHECK", &["low", "high"]),
            thinking: choice("DEEPSEEK_THINKING", &["enabled", "disabled"]),
        }
    }
}

/// True for DeepSeek's OpenAI-compatible endpoints.
fn is_deepseek_endpoint(api_base: &str) -> bool {
    api_base.to_ascii_lowercase().contains("api.deepseek.com")
}

/// True when a chat request targets DeepSeek (the upstream LiteLLM provider
/// `DeepSeek`): the configured provider names DeepSeek, or the base URL is
/// DeepSeek's endpoint. Upstream keys both the `max_tokens` mapping and the
/// provider-wide `thinking` payload on the provider, not on the model name.
fn is_deepseek_chat_provider(provider: Option<&str>, api_base: &str) -> bool {
    provider
        .unwrap_or_default()
        .to_ascii_lowercase()
        .contains("deepseek")
        || is_deepseek_endpoint(api_base)
}

/// Whether a native protocol builder keeps the RAGFlow generation
/// `max_tokens` as its protocol token limit. Upstream `LiteLLMBase._clean_conf`
/// drops `max_tokens` for every provider except DeepSeek (which maps a
/// positive `max_completion_tokens`/`max_tokens` back to legacy `max_tokens`).
/// The Anthropic Messages, OpenAI Responses, Bedrock Converse and Vertex
/// builders translate the same generation setting, so they apply the same
/// provider policy instead of always sending `max_tokens`/`max_output_tokens`/
/// `maxTokens`/`maxOutputTokens`.
fn native_keeps_max_tokens(config: &LlmConfig) -> bool {
    is_deepseek_chat_provider(config.provider.as_deref(), &config.api_base)
        || config.model.to_ascii_lowercase().contains("deepseek")
}

/// The application API (server tools, safety) is documented for deepseek-flash;
/// the V4 aliases are the same family. The legacy deepseek-chat /
/// deepseek-reasoner names do not accept these application fields. The
/// provider-wide `thinking` switch is handled separately, matching upstream.
fn is_deepseek_app_model(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    model == "deepseek-flash"
        || model.starts_with("deepseek-v4")
        || model.starts_with("deepseek-flash-")
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            provider: None,
            api_base: "https://api.minimaxi.com/v1".into(),
            bedrock_endpoint: None,
            api_key: String::new(),
            model: "MiniMax-M3".into(),
            generation: GenerationParams::default(),
            system_prompt:
                "You are a helpful AI assistant. Answer questions based on the provided context."
                    .into(),
            deepseek: DeepSeekOptions::default(),
        }
    }
}

/// Provider protocol used by the chat client. Most providers are
/// OpenAI-compatible; Anthropic's Messages API and the OpenAI Responses API
/// have different endpoints, request bodies and streaming event shapes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChatProtocol {
    OpenAi,
    Anthropic,
    Responses,
    Bedrock,
    Vertex,
    Replicate,
    BaiduYiyan,
    LocalLlm,
}

pub(crate) fn is_anthropic_endpoint(api_base: &str) -> bool {
    let base = api_base.trim_end_matches('/').to_ascii_lowercase();
    base.contains("api.anthropic.com")
        || base.ends_with("/v1/messages")
        || base.ends_with("/messages")
        // DeepSeek exposes an Anthropic-compatible base at
        // https://api.deepseek.com/anthropic (its SDK appends /v1/messages).
        || base.ends_with("/anthropic")
        || base.contains("api.deepseek.com/anthropic")
}

pub(crate) fn is_responses_endpoint(api_base: &str) -> bool {
    api_base
        .trim_end_matches('/')
        .to_ascii_lowercase()
        .ends_with("/responses")
}

pub(crate) fn responses_endpoint(api_base: &str) -> String {
    let base = api_base.trim_end_matches('/');
    if base.ends_with("/responses") {
        base.to_string()
    } else {
        format!("{base}/responses")
    }
}

pub(crate) fn anthropic_endpoint(api_base: &str) -> String {
    let base = api_base.trim_end_matches('/');
    if base.ends_with("/v1/messages") || base.ends_with("/messages") {
        return base.to_string();
    }
    if base.ends_with("/v1") {
        return format!("{base}/messages");
    }
    format!("{base}/v1/messages")
}

const BEDROCK_GUIDANCE: &str =
    "Check the AWS region, auth mode, credentials/role permissions and network access, then retry.";

/// Bedrock provider key parsed from the JSON API key the Bedrock modal stores
/// (`auth_mode`, `bedrock_region`, credentials/role/API key).
#[derive(Debug, Clone)]
pub(crate) struct BedrockChatKey {
    mode: String,
    region: String,
    access_key: Option<String>,
    secret_key: Option<String>,
    role_arn: Option<String>,
    bearer_token: Option<String>,
}

/// Detect and validate a Bedrock JSON key. `None` means the key is not
/// Bedrock-shaped and another chat protocol applies.
pub(crate) fn bedrock_chat_key(api_key: &str) -> Option<Result<BedrockChatKey>> {
    let value: serde_json::Value = serde_json::from_str(api_key.trim()).ok()?;
    let object = value.as_object()?;
    if !object.contains_key("auth_mode") && !object.contains_key("bedrock_region") {
        return None;
    }
    Some(parse_bedrock_chat_key(object))
}

fn parse_bedrock_chat_key(
    object: &serde_json::Map<String, serde_json::Value>,
) -> Result<BedrockChatKey> {
    use anyhow::bail;
    let field = |name: &str| -> Option<String> {
        object
            .get(name)
            .and_then(serde_json::Value::as_str)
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
    let mut key = BedrockChatKey {
        mode: mode.clone(),
        region,
        access_key: None,
        secret_key: None,
        role_arn: None,
        bearer_token: None,
    };
    match mode.as_str() {
        "access_key_secret" => {
            let Some(access_key) = field("bedrock_ak") else {
                bail!("Bedrock access key must be provided in the key");
            };
            let Some(secret_key) = field("bedrock_sk") else {
                bail!("Bedrock secret key must be provided in the key");
            };
            key.access_key = Some(access_key);
            key.secret_key = Some(secret_key);
        }
        "iam_role" => {
            let Some(role_arn) = field("aws_role_arn") else {
                bail!("Bedrock aws_role_arn must be provided in the key");
            };
            key.role_arn = Some(role_arn);
        }
        "assume_role" => {}
        "bedrock_api_key" => {
            let Some(token) = field("bedrock_api_key") else {
                bail!("Bedrock API key must be provided");
            };
            key.bearer_token = Some(token);
        }
        other => bail!("Unsupported Bedrock auth_mode: {other}"),
    }
    Ok(key)
}

/// True for AWS Bedrock runtime bases or Bedrock-shaped JSON keys.
pub(crate) fn is_bedrock_chat_endpoint(api_base: &str, api_key: &str) -> bool {
    let base = api_base.trim().to_ascii_lowercase();
    base.contains("bedrock-runtime.") || bedrock_chat_key(api_key).is_some()
}

fn percent_encode_path_segment(value: &str) -> String {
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

/// True for MiniMax's OpenAI-compatible endpoints or provider name.
fn is_minimax_chat(provider: Option<&str>, api_base: &str) -> bool {
    let provider = provider.unwrap_or_default().to_ascii_lowercase();
    provider.contains("minimax") || api_base.to_ascii_lowercase().contains("minimax")
}

/// True for OpenRouter endpoints or provider name.
fn is_openrouter_chat(provider: Option<&str>, api_base: &str) -> bool {
    let provider = provider.unwrap_or_default().to_ascii_lowercase();
    provider.contains("openrouter") || api_base.to_ascii_lowercase().contains("openrouter")
}

/// Upstream `rag/llm/key_utils.py::_normalize_replicate_key`: Replicate
/// credentials may be stored as a JSON object `{"api_key": "r8_..."}` by the
/// provider modal. Plain tokens and non-object JSON are returned unchanged.
fn normalize_replicate_key(api_key: &str) -> String {
    if let Ok(serde_json::Value::Object(object)) =
        serde_json::from_str::<serde_json::Value>(api_key.trim())
        && let Some(token) = object.get("api_key").and_then(serde_json::Value::as_str)
    {
        return token.to_string();
    }
    api_key.to_string()
}

/// Parse a provider instance key stored as a JSON credential object by
/// RAGFlow's provider modal (MiniMax `{api_key, group_id}`, OpenRouter
/// `{api_key, provider_order}`). Plain string keys return `None`.
fn provider_key_object(api_key: &str) -> Option<serde_json::Map<String, serde_json::Value>> {
    match serde_json::from_str::<serde_json::Value>(api_key.trim()) {
        Ok(serde_json::Value::Object(object)) => Some(object),
        _ => None,
    }
}

fn provider_key_string(api_key: &str, field: &str) -> Option<String> {
    provider_key_object(api_key)?
        .get(field)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

/// Bearer token for OpenAI-compatible providers whose key is a JSON credential
/// object. Plain string keys are returned unchanged.
fn provider_bearer_token(provider: Option<&str>, api_base: &str, api_key: &str) -> String {
    // Upstream local adapters ignore the tenant key and pass a fixed placeholder
    // to the OpenAI SDK: `LocalAIChat` uses "empty", `LmStudioChat` uses
    // "lm-studio" and `LlmmanChat` uses "llmman".
    let provider_normalized: String = provider
        .unwrap_or_default()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    match provider_normalized.as_str() {
        "localai" => return "empty".to_string(),
        "lmstudio" => return "lm-studio".to_string(),
        "llmman" => return "llmman".to_string(),
        _ => {}
    }
    if is_minimax_chat(provider, api_base) || is_openrouter_chat(provider, api_base) {
        if let Some(token) = provider_key_string(api_key, "api_key") {
            return token;
        }
    }
    api_key.to_string()
}

const BAIDU_CHAT_GUIDANCE: &str =
    "Check the BaiduYiyan API key (yiyan_ak/yiyan_sk or access token), model name and network access, then retry.";

/// True for AIMLAPI hosts or provider name (upstream `AIMLAPIChat` attaches
/// attribution headers to every request).
fn is_aimlapi_chat(provider: Option<&str>, api_base: &str) -> bool {
    provider.is_some_and(|name| name.eq_ignore_ascii_case("aimlapi.com"))
        || api_base.to_ascii_lowercase().contains("aimlapi.com")
}

fn has_yiyan_ak_sk(api_key: &str) -> bool {
    provider_key_object(api_key)
        .is_some_and(|object| object.contains_key("yiyan_ak") || object.contains_key("yiyan_sk"))
}

/// True for BaiduYiyan's native WenxinWorkshop chat protocol (upstream
/// `BaiduYiyanChat`). Qianfan's OpenAI-compatible V2 base stays on the OpenAI
/// path unless the credential carries yiyan_ak/yiyan_sk.
fn is_baiduyiyan_chat(provider: Option<&str>, api_base: &str, api_key: &str) -> bool {
    let provider = provider.unwrap_or_default().to_ascii_lowercase();
    let base = api_base.to_ascii_lowercase();
    if base.contains("aip.baidubce.com") || base.contains("wenxinworkshop") {
        return true;
    }
    let named = provider.contains("baiduyiyan")
        || provider.contains("yiyan")
        || provider.contains("wenxin");
    named && !(base.contains("qianfan.baidubce.com") && !has_yiyan_ak_sk(api_key))
}

/// WenxinWorkshop API root: known Qianfan/aip hosts use the default
/// aip.baidubce.com root; a custom base (proxy or test endpoint) is kept.
fn baidu_chat_root(api_base: &str) -> String {
    let base = api_base.trim().trim_end_matches('/');
    if base.is_empty()
        || base.contains("aip.baidubce.com")
        || base.contains("qianfan.baidubce.com")
    {
        "https://aip.baidubce.com".to_string()
    } else {
        base.to_string()
    }
}

/// Map model names to the WenxinWorkshop chat path suffix like qianfan's
/// `ChatCompletion._supported_models`; newer models use `/chat/{model}`.
fn baidu_chat_endpoint_suffix(model: &str) -> String {
    let lower = model.trim().to_ascii_lowercase();
    match lower.as_str() {
        "ernie-bot" => "completions".to_string(),
        "ernie-bot-turbo" => "eb-instant".to_string(),
        "ernie-bot-4" => "completions_pro".to_string(),
        "ernie-bot-8k" => "ernie_bot_8k".to_string(),
        "ernie-speed" => "ernie_speed".to_string(),
        _ => lower,
    }
}

fn baidu_chat_url(root: &str, model: &str) -> String {
    format!(
        "{root}/rpc/2.0/ai_custom/v1/wenxinworkshop/chat/{}",
        baidu_chat_endpoint_suffix(model)
    )
}

/// Generated fallback ids for BaiduYiyan `function_call` responses must stay
/// unique across tool rounds so history mapping never confuses two calls.
fn next_baidu_call_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "baidu_call_{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

/// Convert OpenAI-style function tool definitions to WenxinWorkshop `functions`
/// entries (`{name, description, parameters}` without the `function` wrapper).
fn baidu_tool_functions(tools: &[serde_json::Value]) -> Vec<serde_json::Value> {
    tools
        .iter()
        .filter_map(|tool| {
            let function = tool.get("function").unwrap_or(tool);
            let name = function
                .get("name")
                .and_then(serde_json::Value::as_str)?
                .trim();
            if name.is_empty() {
                return None;
            }
            let description = function
                .get("description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let parameters = function
                .get("parameters")
                .cloned()
                .filter(serde_json::Value::is_object)
                .unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}}));
            Some(serde_json::json!({
                "name": name,
                "description": description,
                "parameters": parameters,
            }))
        })
        .collect()
}

/// Build WenxinWorkshop `messages` for a tool round. Assistant `tool_calls`
/// become the `function_call` history entry ERNIE expects, and `tool` results
/// become `role: "function"` messages named after the called function.
fn baidu_tool_messages(messages: &[ToolChatMessage]) -> (String, Vec<serde_json::Value>) {
    let mut system = String::new();
    let mut chat_messages = Vec::new();
    let mut call_names: HashMap<String, String> = HashMap::new();
    for message in messages {
        let role = message.role.trim().to_ascii_lowercase();
        let content = message.content.as_deref().unwrap_or_default();
        match role.as_str() {
            "system" | "developer" => {
                if system.is_empty() && !content.trim().is_empty() {
                    system = content.to_string();
                }
            }
            "assistant" | "model" => {
                if message.tool_calls.is_empty() {
                    chat_messages.push(serde_json::json!({
                        "role": "assistant",
                        "content": content,
                    }));
                    continue;
                }
                let mut first = true;
                for call in &message.tool_calls {
                    if !call.id.is_empty() {
                        call_names.insert(call.id.clone(), call.function.name.clone());
                    }
                    let call_content = if first && !content.is_empty() {
                        serde_json::Value::String(content.to_string())
                    } else {
                        serde_json::Value::Null
                    };
                    first = false;
                    chat_messages.push(serde_json::json!({
                        "role": "assistant",
                        "content": call_content,
                        "function_call": {
                            "name": call.function.name,
                            "arguments": call.function.arguments,
                        },
                    }));
                }
            }
            "tool" | "function" => {
                let call_id = message.tool_call_id.clone().unwrap_or_default();
                let name = call_names
                    .get(&call_id)
                    .cloned()
                    .or_else(|| (!call_id.is_empty()).then(|| call_id.clone()))
                    .unwrap_or_else(|| "function".to_string());
                chat_messages.push(serde_json::json!({
                    "role": "function",
                    "name": name,
                    "content": content,
                }));
            }
            _ => {
                chat_messages.push(serde_json::json!({
                    "role": "user",
                    "content": content,
                }));
            }
        }
    }
    (system, chat_messages)
}

/// WenxinWorkshop native function-calling request body. Mirrors
/// `baidu_chat_request_body` (system hoisted, `max_tokens` removed, penalty
/// merged into `penalty_score`) and adds `functions` when tools are supplied.
fn build_baidu_tool_request_body(
    messages: &[ToolChatMessage],
    tools: &[serde_json::Value],
    generation: GenerationParams,
) -> serde_json::Value {
    let (system, chat_messages) = baidu_tool_messages(messages);
    let mut body = serde_json::json!({
        "messages": chat_messages,
        "temperature": generation.temperature,
        "top_p": generation.top_p,
        "penalty_score": ((generation.presence_penalty + generation.frequency_penalty) / 2.0) + 1.0,
    });
    if !system.is_empty() {
        body["system"] = serde_json::Value::String(system);
    }
    let functions = baidu_tool_functions(tools);
    if !functions.is_empty() {
        body["functions"] = serde_json::Value::Array(functions);
    }
    body
}

/// Parse a WenxinWorkshop function-calling response: `function_call`
/// (`name`/`arguments`/`thoughts`) becomes a single OpenAI-style tool call, and
/// `usage` is forwarded as exact provider token accounting.
fn parse_baidu_tool_chat_completion(json: &serde_json::Value) -> Result<ToolChatCompletion> {
    let result_present = json.get("result").is_some_and(|value| value.is_string());
    let content = json
        .get("result")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut tool_calls = Vec::new();
    if let Some(function_call) = json
        .get("function_call")
        .and_then(serde_json::Value::as_object)
    {
        let name = function_call
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .trim();
        if !name.is_empty() {
            let arguments = match function_call.get("arguments") {
                Some(serde_json::Value::String(arguments)) => arguments.clone(),
                Some(serde_json::Value::Null) | None => "{}".to_string(),
                Some(arguments) => arguments.to_string(),
            };
            tool_calls.push(ToolCall {
                id: next_baidu_call_id(),
                kind: "function".into(),
                function: ToolFunctionCall {
                    name: name.to_string(),
                    arguments,
                },
            });
        }
    }
    if !result_present && tool_calls.is_empty() {
        anyhow::bail!(
            "BaiduYiyan chat response does not contain result or function_call. {BAIDU_CHAT_GUIDANCE}"
        );
    }
    Ok(ToolChatCompletion {
        content,
        tool_calls,
        usage: parse_token_usage(json),
    })
}

const VERTEX_CHAT_GUIDANCE: &str =
    "Check the Google Cloud project id, region, service account key permissions (Vertex AI User / aiplatform.endpoints.predict) and network access, then retry.";

/// True for Google Cloud's native Vertex AI chat protocol (upstream
/// `GoogleChat`, provider "Google Cloud"). Gemini on Google AI Studio keeps
/// the OpenAI-compatible `/v1beta/openai` path.
fn is_vertex_chat_endpoint(provider: Option<&str>, api_base: &str, api_key: &str) -> bool {
    let provider_lower = provider.unwrap_or_default().trim().to_ascii_lowercase();
    let base_lower = api_base.trim().to_ascii_lowercase();
    if provider_lower.contains("google cloud")
        || provider_lower.contains("googlecloud")
        || provider_lower.contains("vertex")
        || base_lower.contains("aiplatform.googleapis.com")
    {
        return true;
    }
    provider_key_object(api_key).is_some_and(|object| {
        object.contains_key("google_project_id")
            || object.contains_key("google_service_account_key")
    })
}

/// Google Cloud provider key parsed from the JSON credential the Google Cloud
/// modal stores (`google_project_id`, `google_region`,
/// `google_service_account_key`).
#[derive(Debug, Clone)]
pub(crate) struct VertexChatKey {
    project: String,
    region: String,
    service_account: Option<serde_json::Value>,
}

fn parse_vertex_chat_key(api_key: &str) -> Result<VertexChatKey> {
    let value: serde_json::Value = serde_json::from_str(api_key.trim()).map_err(|error| {
        anyhow::anyhow!(
            "Google Cloud key must be a JSON object with google_project_id, google_region and google_service_account_key: {error}. {VERTEX_CHAT_GUIDANCE}"
        )
    })?;
    let object = value.as_object().ok_or_else(|| {
        anyhow::anyhow!("Google Cloud key must be a JSON object. {VERTEX_CHAT_GUIDANCE}")
    })?;
    let field = |name: &str| {
        object
            .get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_string()
    };
    let project = field("google_project_id");
    if project.is_empty() {
        anyhow::bail!("Google Cloud key is missing google_project_id. {VERTEX_CHAT_GUIDANCE}");
    }
    let region = field("google_region");
    if region.is_empty() {
        anyhow::bail!("Google Cloud key is missing google_region. {VERTEX_CHAT_GUIDANCE}");
    }
    let raw_service_account = field("google_service_account_key");
    let service_account = if raw_service_account.is_empty() {
        vertex_adc_service_account()?
    } else {
        Some(parse_vertex_service_account(&raw_service_account)?)
    };
    Ok(VertexChatKey {
        project,
        region,
        service_account,
    })
}

/// Upstream falls back to Google Application Default Credentials when the
/// service-account field is blank. The local
/// `GOOGLE_APPLICATION_CREDENTIALS` service-account file is read here; the GCE
/// metadata-server fallback is probed lazily by `vertex_access_token`.
fn vertex_adc_service_account() -> Result<Option<serde_json::Value>> {
    let Some(path) = std::env::var("GOOGLE_APPLICATION_CREDENTIALS")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    else {
        return Ok(None);
    };
    let raw = std::fs::read_to_string(&path).map_err(|error| {
        anyhow::anyhow!(
            "Google Cloud application default credentials file {path:?} could not be read: {error}. {VERTEX_CHAT_GUIDANCE}"
        )
    })?;
    let service: serde_json::Value = serde_json::from_str(&raw).map_err(|error| {
        anyhow::anyhow!(
            "Google Cloud application default credentials file {path:?} is not valid JSON: {error}. {VERTEX_CHAT_GUIDANCE}"
        )
    })?;
    Ok(Some(service))
}

fn parse_vertex_service_account(raw: &str) -> Result<serde_json::Value> {
    use base64::Engine as _;
    let trimmed = raw.trim();
    if trimmed.starts_with('{')
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed)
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
                "Google Cloud google_service_account_key must be base64-encoded service account JSON: {error}. {VERTEX_CHAT_GUIDANCE}"
            )
        })?;
    let value: serde_json::Value = serde_json::from_slice(&decoded).map_err(|error| {
        anyhow::anyhow!(
            "Google Cloud google_service_account_key is not valid service account JSON: {error}. {VERTEX_CHAT_GUIDANCE}"
        )
    })?;
    if !value.is_object() {
        anyhow::bail!(
            "Google Cloud google_service_account_key must decode to a service account JSON object. {VERTEX_CHAT_GUIDANCE}"
        );
    }
    Ok(value)
}

fn vertex_model_segment(model: &str) -> String {
    let trimmed = model.trim();
    let trimmed = trimmed
        .strip_prefix("publishers/google/models/")
        .or_else(|| trimmed.strip_prefix("models/"))
        .unwrap_or(trimmed);
    percent_encode_path_segment(trimmed)
}

fn vertex_chat_url(api_base: &str, key: &VertexChatKey, model: &str, stream: bool) -> String {
    let region = key.region.trim();
    let region_lower = region.to_ascii_lowercase();
    let base = api_base.trim().trim_end_matches('/');
    let base_lower = base.to_ascii_lowercase();
    let root = if base.is_empty()
        || base_lower.contains("aiplatform.googleapis.com")
        || base_lower.contains("minimaxi.com")
    {
        match region_lower.as_str() {
            "eu" => "https://aiplatform.eu.rep.googleapis.com/v1".to_string(),
            "us" => "https://aiplatform.us.rep.googleapis.com/v1".to_string(),
            _ => format!("https://{region}-aiplatform.googleapis.com/v1"),
        }
    } else {
        base.to_string()
    };
    let action = if stream {
        ":streamGenerateContent?alt=sse"
    } else {
        ":generateContent"
    };
    format!(
        "{root}/projects/{}/locations/{}/publishers/google/models/{}{action}",
        percent_encode_path_segment(&key.project),
        percent_encode_path_segment(region),
        vertex_model_segment(model)
    )
}

/// Build the RS256 service-account assertion and return it with the OAuth
/// token endpoint (`token_uri`). Same flow as the BigQuery connector, with
/// the `cloud-platform` scope upstream `GoogleChat` requests.
fn vertex_service_account_jwt(service: &serde_json::Value) -> Result<(String, String)> {
    use base64::Engine as _;
    use rsa::pkcs1::DecodeRsaPrivateKey;
    use rsa::pkcs1v15::SigningKey;
    use rsa::pkcs8::DecodePrivateKey;
    use rsa::signature::{SignatureEncoding, Signer};
    use sha2::Sha256;
    let field = |name: &str| -> Result<&str> {
        service
            .get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Google Cloud service account JSON is missing {name}. {VERTEX_CHAT_GUIDANCE}"
                )
            })
    };
    let email = field("client_email")?;
    let key_pem = field("private_key")?;
    let token_uri = service
        .get("token_uri")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("https://oauth2.googleapis.com/token")
        .to_string();
    let private_key = rsa::RsaPrivateKey::from_pkcs8_pem(key_pem)
        .or_else(|_| rsa::RsaPrivateKey::from_pkcs1_pem(key_pem))
        .map_err(|error| {
            anyhow::anyhow!(
                "Google Cloud service account private_key could not be parsed: {error}. {VERTEX_CHAT_GUIDANCE}"
            )
        })?;
    let now = chrono::Utc::now().timestamp();
    let header = serde_json::json!({"alg": "RS256", "typ": "JWT"});
    let claims = serde_json::json!({
        "iss": email,
        "scope": "https://www.googleapis.com/auth/cloud-platform",
        "aud": token_uri,
        "iat": now,
        "exp": now + 3600,
    });
    let encode = |value: &serde_json::Value| {
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.to_string().as_bytes())
    };
    let signing_input = format!("{}.{}", encode(&header), encode(&claims));
    let signing_key = SigningKey::<Sha256>::new(private_key);
    let signature = signing_key.sign(signing_input.as_bytes());
    let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signature.to_bytes());
    Ok((format!("{signing_input}.{signature}"), token_uri))
}

struct CachedVertexToken {
    token: String,
    expires_at: std::time::Instant,
}

fn vertex_token_cache() -> &'static Mutex<HashMap<String, CachedVertexToken>> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<String, CachedVertexToken>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Documented escape hatch for function calls that lack a Gemini thought
/// signature (for example history rebuilt from storage or imported from a
/// different provider). It must be sent as this literal string, never
/// base64-encoded. Gemini 3+ rejects a current-turn `functionCall` without a
/// signature.
const GEMINI_SKIP_THOUGHT_SIGNATURE: &str = "skip_thought_signature_validator";
const THOUGHT_SIGNATURE_CACHE_LIMIT: usize = 8192;
const TOOL_REASONING_CACHE_LIMIT: usize = 8192;

/// `ToolCall` is shared with every provider and with callers that construct it
/// directly, so the provider-specific signature is kept beside the response
/// instead of changing the OpenAI-shaped tool-call type. Entries are keyed by
/// the call identity plus function payload so a stale id reuse cannot attach a
/// signature to a different invocation.
#[derive(Default)]
struct ThoughtSignatureCache {
    values: HashMap<String, String>,
    order: VecDeque<String>,
}

fn thought_signature_cache() -> &'static Mutex<ThoughtSignatureCache> {
    static CACHE: std::sync::OnceLock<Mutex<ThoughtSignatureCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ThoughtSignatureCache::default()))
}

fn tool_call_cache_key(id: &str, name: &str, arguments: &str) -> String {
    format!("{id}\u{0}{name}\u{0}{arguments}")
}

fn remember_thought_signature(id: &str, name: &str, arguments: &str, signature: &str) {
    if id.is_empty() || name.is_empty() || signature.is_empty() {
        return;
    }
    let key = tool_call_cache_key(id, name, arguments);
    if let Ok(mut cache) = thought_signature_cache().lock() {
        if cache
            .values
            .insert(key.clone(), signature.to_string())
            .is_none()
        {
            cache.order.push_back(key);
            while cache.order.len() > THOUGHT_SIGNATURE_CACHE_LIMIT {
                if let Some(expired) = cache.order.pop_front() {
                    cache.values.remove(&expired);
                }
            }
        }
    }
}

fn thought_signature_for_call(call: &ToolCall) -> Option<String> {
    if call.id.is_empty() || call.function.name.is_empty() {
        return None;
    }
    let key = tool_call_cache_key(&call.id, &call.function.name, &call.function.arguments);
    thought_signature_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.values.get(&key).cloned())
}

/// DeepSeek thinking mode with tool calls requires the assistant
/// `reasoning_content` to be replayed in later tool rounds (upstream
/// `LiteLLMBase._need_reasoning_content_back`). `ToolChatMessage` is shared
/// with every provider and constructed by callers that do not carry provider
/// metadata, so the reasoning is cached beside the response keyed by the call
/// identity plus function payload, like the Gemini thought signature.
#[derive(Default)]
struct ToolReasoningCache {
    values: HashMap<String, String>,
    order: VecDeque<String>,
}

fn tool_reasoning_cache() -> &'static Mutex<ToolReasoningCache> {
    static CACHE: std::sync::OnceLock<Mutex<ToolReasoningCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ToolReasoningCache::default()))
}

fn remember_tool_reasoning(id: &str, name: &str, arguments: &str, reasoning: &str) {
    if id.is_empty() || reasoning.is_empty() {
        return;
    }
    let key = tool_call_cache_key(id, name, arguments);
    if let Ok(mut cache) = tool_reasoning_cache().lock() {
        if cache
            .values
            .insert(key.clone(), reasoning.to_string())
            .is_none()
        {
            cache.order.push_back(key);
            while cache.order.len() > TOOL_REASONING_CACHE_LIMIT {
                if let Some(expired) = cache.order.pop_front() {
                    cache.values.remove(&expired);
                }
            }
        }
    }
}

fn tool_reasoning_for_call(call: &ToolCall) -> Option<String> {
    if call.id.is_empty() {
        return None;
    }
    let key = tool_call_cache_key(&call.id, &call.function.name, &call.function.arguments);
    tool_reasoning_cache()
        .lock()
        .ok()
        .and_then(|cache| cache.values.get(&key).cloned())
}

/// Gemini 3+ enforces thought signatures on function-call turns. Model ids can
/// arrive as `gemini-3-pro-preview`, `models/gemini-3-pro` or
/// `publishers/google/models/gemini-3-pro`, so inspect the final path segment
/// and compare the major version.
fn gemini_requires_thought_signature(model: &str) -> bool {
    let segment = model
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let Some(rest) = segment.strip_prefix("gemini-") else {
        return false;
    };
    let version: String = rest.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    matches!(version.parse::<u32>(), Ok(major) if major >= 3)
}

fn thought_signature_from_part(part: &serde_json::Value) -> Option<&str> {
    part.get("thoughtSignature")
        .or_else(|| part.get("thought_signature"))
        .and_then(serde_json::Value::as_str)
        .filter(|signature| !signature.is_empty())
}

/// Generated fallback ids must stay unique across responses: sequential tool
/// steps can otherwise reuse `vertex_call_0`, collide in the signature cache
/// and overwrite the earlier turn's function name when history is rebuilt.
fn next_vertex_call_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "vertex_call_{}",
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

fn vertex_messages(messages: &[ChatMessage]) -> (Option<String>, Vec<serde_json::Value>) {
    let system = messages
        .first()
        .filter(|message| message.role.trim().eq_ignore_ascii_case("system"))
        .map(|message| message.content.clone())
        .filter(|content| !content.trim().is_empty());
    let mut contents = Vec::new();
    for message in messages {
        let role = message.role.trim().to_ascii_lowercase();
        if role == "system" || role == "developer" {
            continue;
        }
        if message.content.trim().is_empty() {
            continue;
        }
        let role = if role == "assistant" || role == "model" {
            "model"
        } else {
            "user"
        };
        contents.push(serde_json::json!({
            "role": role,
            "parts": [{"text": message.content}],
        }));
    }
    (system, contents)
}

fn build_vertex_chat_body(
    messages: &[ChatMessage],
    generation: GenerationParams,
) -> Result<serde_json::Value> {
    let (system, contents) = vertex_messages(messages);
    if contents.is_empty() {
        anyhow::bail!(
            "Google Cloud Vertex AI chat requires at least one non-system message. {VERTEX_CHAT_GUIDANCE}"
        );
    }
    let mut body = serde_json::json!({
        "contents": contents,
        "generationConfig": {
            "temperature": generation.temperature,
            "topP": generation.top_p,
            "thinkingConfig": {"thinkingBudget": 0},
        },
    });
    // Upstream `GoogleChat._clean_conf` maps `max_tokens` to `max_output_tokens`
    // for Gemini models (Claude models take the separate AnthropicVertex path).
    if generation.max_tokens > 0 {
        body["generationConfig"]["maxOutputTokens"] = serde_json::json!(generation.max_tokens);
    }
    if let Some(system) = system {
        body["systemInstruction"] = serde_json::json!({"parts": [{"text": system}]});
    }
    Ok(body)
}

fn vertex_response_text(json: &serde_json::Value) -> Option<String> {
    let parts = json.pointer("/candidates/0/content/parts")?.as_array()?;
    let mut text = String::new();
    for part in parts {
        if part.get("thought").and_then(serde_json::Value::as_bool) == Some(true) {
            continue;
        }
        if let Some(value) = part.get("text").and_then(serde_json::Value::as_str) {
            text.push_str(value);
        }
    }
    Some(text)
}

fn vertex_token_usage(json: &serde_json::Value) -> Option<TokenUsage> {
    let usage = json.get("usageMetadata")?;
    TokenUsage {
        prompt_tokens: usage
            .get("promptTokenCount")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default(),
        completion_tokens: usage
            .get("candidatesTokenCount")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default(),
        total_tokens: usage
            .get("totalTokenCount")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default(),
    }
    .normalized()
}

fn vertex_stream_error_message(json: &serde_json::Value) -> Option<String> {
    if let Some(error) = json.get("error").filter(|value| !value.is_null()) {
        return Some(
            error
                .get("message")
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| error.to_string()),
        );
    }
    json.pointer("/promptFeedback/blockReason")
        .and_then(serde_json::Value::as_str)
        .map(|reason| format!("request blocked ({reason})"))
}

fn parse_vertex_chat_completion(json: &serde_json::Value) -> Result<ChatCompletion> {
    if let Some(reason) = json
        .pointer("/promptFeedback/blockReason")
        .and_then(serde_json::Value::as_str)
    {
        anyhow::bail!(
            "Google Cloud Vertex AI blocked the request: {reason}. {VERTEX_CHAT_GUIDANCE}"
        );
    }
    let content = vertex_response_text(json).unwrap_or_default();
    let content = if content.is_empty() {
        if let Some(finish) = json
            .pointer("/candidates/0/finishReason")
            .and_then(serde_json::Value::as_str)
            .filter(|finish| {
                matches!(
                    *finish,
                    "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII"
                )
            })
        {
            anyhow::bail!(
                "Google Cloud Vertex AI blocked the response: {finish}. {VERTEX_CHAT_GUIDANCE}"
            );
        }
        "(empty response)".to_string()
    } else {
        content
    };
    Ok(ChatCompletion {
        content,
        usage: vertex_token_usage(json),
    })
}

fn is_vertex_claude_model(model: &str) -> bool {
    model.to_ascii_lowercase().contains("claude")
}

/// Vertex Claude model ids keep their `@version` suffix in the rawPredict
/// path; strip a publisher prefix, then percent-encode everything except
/// URL-safe characters and `@`.
fn vertex_claude_model_segment(model: &str) -> String {
    let trimmed = model.trim();
    let trimmed = trimmed
        .strip_prefix("publishers/anthropic/models/")
        .or_else(|| trimmed.strip_prefix("models/"))
        .unwrap_or(trimmed);
    let mut encoded = String::new();
    for byte in trimmed.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'@') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// Anthropic Messages API on Vertex AI (`publishers/anthropic/models`):
/// `:rawPredict` for one-shot completions and `:streamRawPredict` for SSE.
fn vertex_claude_url(api_base: &str, key: &VertexChatKey, model: &str, stream: bool) -> String {
    let region = key.region.trim();
    let region_lower = region.to_ascii_lowercase();
    let base = api_base.trim().trim_end_matches('/');
    let base_lower = base.to_ascii_lowercase();
    let root = if base.is_empty()
        || base_lower.contains("aiplatform.googleapis.com")
        || base_lower.contains("minimaxi.com")
    {
        match region_lower.as_str() {
            "global" => "https://aiplatform.googleapis.com/v1".to_string(),
            "eu" => "https://aiplatform.eu.rep.googleapis.com/v1".to_string(),
            "us" => "https://aiplatform.us.rep.googleapis.com/v1".to_string(),
            _ => format!("https://{region}-aiplatform.googleapis.com/v1"),
        }
    } else {
        base.to_string()
    };
    let action = if stream {
        ":streamRawPredict"
    } else {
        ":rawPredict"
    };
    format!(
        "{root}/projects/{}/locations/{}/publishers/anthropic/models/{}{action}",
        percent_encode_path_segment(&key.project),
        percent_encode_path_segment(region),
        vertex_claude_model_segment(model)
    )
}

/// Convert an Anthropic Messages request body into the Vertex rawPredict
/// shape: the model moves to the URL and the body carries `anthropic_version`.
fn vertex_claude_body(mut body: serde_json::Value) -> serde_json::Value {
    if let Some(object) = body.as_object_mut() {
        object.remove("model");
        object.insert(
            "anthropic_version".into(),
            serde_json::Value::String("vertex-2023-10-16".into()),
        );
    }
    body
}

/// GCE/GKE metadata host (google-auth honours `GCE_METADATA_HOST` and the
/// legacy `GCE_METADATA_IP` override).
fn gce_metadata_host() -> String {
    for name in ["GCE_METADATA_HOST", "GCE_METADATA_IP"] {
        if let Ok(value) = std::env::var(name) {
            let value = value.trim().trim_end_matches('/');
            if !value.is_empty() {
                return value.to_string();
            }
        }
    }
    "metadata.google.internal".to_string()
}

fn vertex_metadata_token_url(host: &str) -> String {
    let host = host.trim().trim_end_matches('/');
    let root = if host.starts_with("http://") || host.starts_with("https://") {
        host.to_string()
    } else {
        format!("http://{host}")
    };
    format!("{root}/computeMetadata/v1/instance/service-accounts/default/token")
}

fn push_vertex_content(
    output: &mut Vec<(String, Vec<serde_json::Value>)>,
    role: &str,
    mut parts: Vec<serde_json::Value>,
) {
    if parts.is_empty() {
        return;
    }
    if let Some((last_role, last_parts)) = output.last_mut()
        && last_role == role
    {
        last_parts.append(&mut parts);
        return;
    }
    output.push((role.to_string(), parts));
}

fn vertex_function_response(content: &str) -> serde_json::Value {
    match serde_json::from_str::<serde_json::Value>(content) {
        Ok(serde_json::Value::Object(object)) => serde_json::Value::Object(object),
        Ok(other) => serde_json::json!({"result": other}),
        Err(_) => serde_json::json!({"result": content}),
    }
}

/// Map the tool-calling conversation onto Gemini `contents`: assistant tool
/// calls become `functionCall` parts and tool results become `functionResponse`
/// parts on the user turn. Call ids are matched back to function names because
/// Gemini correlates responses by name.
///
/// Gemini 3+ requires the `thoughtSignature` returned with a function-call part
/// to be echoed back on that same part in later requests. For parallel calls in
/// one response only the first part carries the signature, so the cache records
/// it per call and rebuilding attaches it to exactly the same part. If a
/// current-turn function-call turn has no signature at all (for example legacy
/// or imported history), the documented dummy signature keeps the request valid
/// instead of failing with HTTP 400; older turns are left untouched so their
/// history is not rewritten.
fn vertex_tool_messages(
    messages: &[ToolChatMessage],
    model: &str,
) -> (Option<String>, Vec<serde_json::Value>) {
    let require_signature = gemini_requires_thought_signature(model);
    let current_turn_start = messages
        .iter()
        .rposition(|message| {
            message.role.trim().eq_ignore_ascii_case("user")
                && message
                    .content
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|content| !content.is_empty())
        })
        .unwrap_or(0);
    let mut system_parts: Vec<String> = Vec::new();
    let mut output: Vec<(String, Vec<serde_json::Value>)> = Vec::new();
    let mut call_names: HashMap<String, String> = HashMap::new();
    for (index, message) in messages.iter().enumerate() {
        let role = message.role.trim().to_ascii_lowercase();
        let content = message
            .content
            .as_deref()
            .map(str::trim)
            .unwrap_or_default();
        match role.as_str() {
            "system" | "developer" => {
                if !content.is_empty() {
                    system_parts.push(content.to_string());
                }
            }
            "assistant" | "model" => {
                let mut parts = Vec::new();
                if !content.is_empty() {
                    parts.push(serde_json::json!({"text": content}));
                }
                let mut first_call_part = None;
                let mut has_call_signature = false;
                for call in &message.tool_calls {
                    if !call.id.is_empty() {
                        call_names.insert(call.id.clone(), call.function.name.clone());
                    }
                    let args = serde_json::from_str::<serde_json::Value>(&call.function.arguments)
                        .ok()
                        .filter(serde_json::Value::is_object)
                        .unwrap_or_else(|| serde_json::json!({}));
                    let mut part = serde_json::json!({
                        "functionCall": {
                            "name": call.function.name,
                            "args": args,
                        }
                    });
                    if let Some(signature) = thought_signature_for_call(call) {
                        part["thoughtSignature"] = serde_json::Value::String(signature);
                        has_call_signature = true;
                    }
                    if first_call_part.is_none() {
                        first_call_part = Some(parts.len());
                    }
                    parts.push(part);
                }
                if require_signature
                    && !has_call_signature
                    && index >= current_turn_start
                    && let Some(position) = first_call_part
                {
                    parts[position]["thoughtSignature"] =
                        serde_json::Value::String(GEMINI_SKIP_THOUGHT_SIGNATURE.to_string());
                }
                push_vertex_content(&mut output, "model", parts);
            }
            "tool" => {
                let call_id = message.tool_call_id.clone().unwrap_or_default();
                let name = call_names
                    .get(&call_id)
                    .cloned()
                    .or_else(|| (!call_id.is_empty()).then(|| call_id.clone()))
                    .unwrap_or_else(|| "function".to_string());
                let part = serde_json::json!({
                    "functionResponse": {
                        "name": name,
                        "response": vertex_function_response(content),
                    }
                });
                push_vertex_content(&mut output, "user", vec![part]);
            }
            _ => {
                if !content.is_empty() {
                    push_vertex_content(
                        &mut output,
                        "user",
                        vec![serde_json::json!({"text": content})],
                    );
                }
            }
        }
    }
    let messages = output
        .into_iter()
        .map(|(role, parts)| serde_json::json!({"role": role, "parts": parts}))
        .collect();
    let system = (!system_parts.is_empty()).then(|| system_parts.join("\n\n"));
    (system, messages)
}

/// Gemini's `Schema` rejects a few JSON Schema keywords OpenAI tool builders
/// emit (`additionalProperties`, `$schema`, `strict`, definitions). Strip those
/// recursively while preserving the rest of the schema.
fn vertex_tool_parameter_schema(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(object) => {
            let mut mapped = serde_json::Map::new();
            for (key, item) in object {
                if matches!(
                    key.as_str(),
                    "additionalProperties"
                        | "$schema"
                        | "$id"
                        | "$defs"
                        | "definitions"
                        | "strict"
                        | "examples"
                        | "$comment"
                ) {
                    continue;
                }
                let mapped_item = match key.as_str() {
                    "properties" => match item.as_object() {
                        Some(properties) => serde_json::Value::Object(
                            properties
                                .iter()
                                .map(|(name, schema)| {
                                    (name.clone(), vertex_tool_parameter_schema(schema))
                                })
                                .collect(),
                        ),
                        None => item.clone(),
                    },
                    "items" => match item {
                        serde_json::Value::Array(items) => serde_json::Value::Array(
                            items.iter().map(vertex_tool_parameter_schema).collect(),
                        ),
                        _ => vertex_tool_parameter_schema(item),
                    },
                    "anyOf" | "oneOf" | "allOf" | "prefixItems" => match item.as_array() {
                        Some(items) => serde_json::Value::Array(
                            items.iter().map(vertex_tool_parameter_schema).collect(),
                        ),
                        None => item.clone(),
                    },
                    _ => vertex_tool_parameter_schema(item),
                };
                mapped.insert(key.clone(), mapped_item);
            }
            serde_json::Value::Object(mapped)
        }
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(vertex_tool_parameter_schema).collect())
        }
        other => other.clone(),
    }
}

fn vertex_function_declarations(tools: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut declarations = Vec::new();
    for tool in tools {
        let function = tool.get("function").unwrap_or(tool);
        let Some(name) = function.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let mut declaration = serde_json::json!({"name": name});
        if let Some(description) = function
            .get("description")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
        {
            declaration["description"] = serde_json::Value::String(description.to_string());
        }
        let parameters = function
            .get("parameters")
            .filter(|value| value.is_object())
            .map(vertex_tool_parameter_schema)
            .unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}}));
        declaration["parameters"] = parameters;
        declarations.push(declaration);
    }
    declarations
}

fn build_vertex_tool_body(
    messages: &[ToolChatMessage],
    tools: &[serde_json::Value],
    generation: GenerationParams,
    model: &str,
) -> Result<serde_json::Value> {
    let (system, contents) = vertex_tool_messages(messages, model);
    if contents.is_empty() {
        anyhow::bail!(
            "Google Cloud Vertex AI chat requires at least one non-system message. {VERTEX_CHAT_GUIDANCE}"
        );
    }
    let mut body = serde_json::json!({
        "contents": contents,
        "generationConfig": {
            "temperature": generation.temperature,
            "topP": generation.top_p,
            "thinkingConfig": {"thinkingBudget": 0},
        },
    });
    if generation.max_tokens > 0 {
        body["generationConfig"]["maxOutputTokens"] = serde_json::json!(generation.max_tokens);
    }
    if let Some(system) = system {
        body["systemInstruction"] = serde_json::json!({"parts": [{"text": system}]});
    }
    let declarations = vertex_function_declarations(tools);
    if !declarations.is_empty() {
        body["tools"] = serde_json::json!([{"functionDeclarations": declarations}]);
        body["toolConfig"] = serde_json::json!({"functionCallingConfig": {"mode": "AUTO"}});
    }
    Ok(body)
}

fn parse_vertex_tool_chat_completion(json: &serde_json::Value) -> Result<ToolChatCompletion> {
    if let Some(reason) = json
        .pointer("/promptFeedback/blockReason")
        .and_then(serde_json::Value::as_str)
    {
        anyhow::bail!(
            "Google Cloud Vertex AI blocked the request: {reason}. {VERTEX_CHAT_GUIDANCE}"
        );
    }
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    let mut pending_signature: Option<String> = None;
    if let Some(parts) = json
        .pointer("/candidates/0/content/parts")
        .and_then(serde_json::Value::as_array)
    {
        for part in parts {
            let own_signature = thought_signature_from_part(part).map(str::to_string);
            if part.get("thought").and_then(serde_json::Value::as_bool) == Some(true) {
                // Thought text is not surfaced as answer text, but a signature
                // attached to one still applies to the first functionCall that
                // follows it in this model response.
                if own_signature.is_some() {
                    pending_signature = own_signature;
                }
                continue;
            }
            if let Some(text) = part.get("text").and_then(serde_json::Value::as_str) {
                content.push_str(text);
            }
            let Some(call) = part.get("functionCall") else {
                if own_signature.is_some() {
                    pending_signature = own_signature;
                }
                continue;
            };
            let name = call
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if name.is_empty() {
                if own_signature.is_some() {
                    pending_signature = own_signature;
                }
                continue;
            }
            let arguments = match call.get("args") {
                Some(serde_json::Value::String(value)) => value.clone(),
                Some(serde_json::Value::Null) | None => "{}".to_string(),
                Some(value) => value.to_string(),
            };
            let id = call
                .get("id")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
                .unwrap_or_else(next_vertex_call_id);
            let signature = match own_signature {
                Some(signature) => {
                    pending_signature = None;
                    Some(signature)
                }
                None => pending_signature.take(),
            };
            if let Some(signature) = signature.as_deref() {
                remember_thought_signature(&id, name, &arguments, signature);
            }
            tool_calls.push(ToolCall {
                id,
                kind: "function".to_string(),
                function: ToolFunctionCall {
                    name: name.to_string(),
                    arguments,
                },
            });
        }
    }
    if tool_calls.is_empty() {
        let finish = json
            .pointer("/candidates/0/finishReason")
            .and_then(serde_json::Value::as_str);
        if content.is_empty() {
            if let Some(finish) = finish.filter(|finish| {
                matches!(
                    *finish,
                    "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII"
                )
            }) {
                anyhow::bail!(
                    "Google Cloud Vertex AI blocked the response: {finish}. {VERTEX_CHAT_GUIDANCE}"
                );
            }
        } else if finish == Some("MAX_TOKENS") {
            append_truncation_notice(&mut content);
        }
    }
    Ok(ToolChatCompletion {
        content,
        tool_calls,
        usage: vertex_token_usage(json),
    })
}


/// Resolve provider-fixed/default chat bases that upstream adapter classes
/// ignore or transform: Hubris/Synthorai fixed endpoints, LeptonAI's
/// per-model subdomain, and GPUStack's `urljoin(base, "v1")`.
fn normalize_chat_api_base(provider: Option<&str>, model: &str, api_base: &str) -> String {
    let provider = provider.unwrap_or_default().trim().to_ascii_lowercase();
    let trimmed = api_base.trim().trim_end_matches('/');
    if provider == "hubris" {
        return "https://api.hubris.pw/v1".to_string();
    }
    if provider == "synthorai" {
        return "https://synthorai.io/v1".to_string();
    }
    if provider.contains("lepton")
        && (trimmed.is_empty() || trimmed.contains("<model>") || trimmed.contains("{model}"))
    {
        return format!("https://{}.lepton.run/api/v1", model.trim());
    }
    if provider.contains("gpustack") && !trimmed.is_empty() {
        if let Ok(url) = reqwest::Url::parse(trimmed) {
            if let Ok(joined) = url.join("v1") {
                return joined.to_string().trim_end_matches('/').to_string();
            }
        }
    }
    // Upstream long-tail provider classes fall back to their preset hosted base
    // when an instance has no base URL (`TokenPonyChat`, `N1nChat`, `AvianChat`,
    // `AstraflowChat`, `FuturMixChat`, `GreenPTChat`, `RAGconChat`, `Xiaomi`,
    // `BaiChuanChat`, `AIMLAPIChat`, ...). `provider_default_base` also honours
    // `AIMLAPI_API_URL` for aimlapi.com.
    if trimmed.is_empty()
        && let Some(base) = crate::providers::provider_default_base(&provider, &provider)
    {
        return base;
    }
    api_base.to_string()
}

/// Add AIMLAPI's attribution headers (`attribution_headers`) to a chat request.
fn apply_aimlapi_attribution(
    mut request: reqwest::RequestBuilder,
    provider: Option<&str>,
    api_base: &str,
) -> reqwest::RequestBuilder {
    if is_aimlapi_chat(provider, api_base) {
        for (name, value) in crate::aimlapi::attribution_headers() {
            request = request.header(name, value);
        }
    }
    request
}

/// `MWSChat._request_body`: only system/user/assistant messages with string
/// content are accepted, and at least one message is required.
fn validate_mws_chat_messages(messages: &[serde_json::Value]) -> Result<()> {
    if messages.is_empty() {
        anyhow::bail!("MWS chat messages are required");
    }
    for message in messages {
        let role = message
            .get("role")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let content = message.get("content").and_then(serde_json::Value::as_str);
        if !matches!(role, "system" | "user" | "assistant") || content.is_none() {
            anyhow::bail!(
                "MWS chat messages must contain only a system, user, or assistant role and string content"
            );
        }
    }
    Ok(())
}

/// OpenRouter routing order from the credential JSON (`provider_order` as a
/// comma-separated string or array of provider names).
fn openrouter_provider_order(api_key: &str) -> Option<Vec<String>> {
    let value = provider_key_object(api_key)?.get("provider_order")?.clone();
    let order = match value {
        serde_json::Value::String(text) => text
            .split(',')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>(),
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect::<Vec<_>>(),
        _ => return None,
    };
    (!order.is_empty()).then_some(order)
}

/// MiniMax requires its GroupId as a `GroupId` query parameter; RAGFlow stores
/// it together with the API key in the provider instance's JSON key.
fn minimax_group_id(api_key: &str) -> Option<String> {
    provider_key_string(api_key, "group_id")
}

#[derive(Debug, Clone)]
pub(crate) enum BedrockAuth {
    SigV4(crate::aws_sigv4::AwsCredentials),
    Bearer(String),
}

/// Resolve the AWS region and credentials/auth method from a Bedrock JSON key.
pub(crate) async fn resolve_bedrock_chat_auth(api_key: &str) -> Result<(String, BedrockAuth)> {
    let key = match bedrock_chat_key(api_key) {
        Some(key) => key?,
        None => anyhow::bail!(
            "Bedrock auth_mode must be provided in the key (expected a JSON object with auth_mode and bedrock_region)"
        ),
    };
    let region = key.region.clone();
    let auth = match key.mode.as_str() {
        "access_key_secret" => BedrockAuth::SigV4(crate::aws_sigv4::AwsCredentials {
            region: region.clone(),
            access_key: key.access_key.clone().unwrap_or_default(),
            secret_key: key.secret_key.clone().unwrap_or_default(),
            session_token: None,
        }),
        "assume_role" => {
            BedrockAuth::SigV4(crate::aws_sigv4::env_credentials(&region, "assume_role")?)
        }
        "iam_role" => {
            let role_arn = key.role_arn.as_deref().ok_or_else(|| {
                anyhow::anyhow!("Bedrock aws_role_arn must be provided in the key")
            })?;
            BedrockAuth::SigV4(crate::aws_sigv4::assume_role(&region, role_arn).await?)
        }
        "bedrock_api_key" => BedrockAuth::Bearer(key.bearer_token.clone().unwrap_or_default()),
        other => anyhow::bail!("Unsupported Bedrock auth_mode: {other}"),
    };
    Ok((region, auth))
}

/// Build a Converse endpoint URL. base_override (custom endpoint or test
/// server) wins over the regional https://bedrock-runtime.{region}.amazonaws.com.
pub(crate) fn bedrock_converse_url_for(
    model: &str,
    base_override: Option<&str>,
    region: &str,
    stream: bool,
) -> String {
    let action = if stream {
        "converse-stream"
    } else {
        "converse"
    };
    let model = percent_encode_path_segment(model);
    let base = base_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("https://bedrock-runtime.{region}.amazonaws.com"));
    format!("{}/model/{model}/{action}", base.trim_end_matches('/'))
}

fn bedrock_converse_url(config: &LlmConfig, region: &str, stream: bool) -> String {
    bedrock_converse_url_for(
        &config.model,
        config.bedrock_endpoint.as_deref(),
        region,
        stream,
    )
}

/// Send one JSON request to a Bedrock Converse endpoint with SigV4 or a
/// Bedrock API key (Authorization: Bearer ...).
pub(crate) async fn send_bedrock_request(
    client: &reqwest::Client,
    url: &str,
    region: &str,
    auth: &BedrockAuth,
    payload: &[u8],
) -> Result<reqwest::Response> {
    let mut request = client.post(url);
    match auth {
        BedrockAuth::Bearer(token) => {
            request = request
                .header("Authorization", format!("Bearer {token}"))
                .header("Content-Type", "application/json");
        }
        BedrockAuth::SigV4(credentials) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or_default();
            let headers = crate::aws_sigv4::sigv4_headers(
                "POST",
                url,
                region,
                "bedrock-runtime",
                credentials,
                payload,
                now,
                "application/json",
            )?;
            for (name, value) in &headers {
                request = request.header(name, value);
            }
        }
    }
    request
        .body(payload.to_vec())
        .send()
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Bedrock API request failed: {}. {BEDROCK_GUIDANCE}",
                error.without_url()
            )
        })
}

/// Format an AWS Bedrock HTTP error body (message JSON or plain text).
pub(crate) fn bedrock_http_error(status: reqwest::StatusCode, raw: &str) -> anyhow::Error {
    let message = serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|value| {
            value
                .get("message")
                .and_then(serde_json::Value::as_str)
                .or_else(|| value.get("Message").and_then(serde_json::Value::as_str))
                .map(str::to_string)
        })
        .unwrap_or_else(|| raw.chars().take(200).collect());
    anyhow::anyhow!("Bedrock API error ({status}): {message}. {BEDROCK_GUIDANCE}")
}

fn bedrock_messages(messages: &[ChatMessage]) -> (Option<String>, Vec<serde_json::Value>) {
    let mut system_parts: Vec<String> = Vec::new();
    let mut output: Vec<(String, String)> = Vec::new();
    for message in messages {
        let role = message.role.trim().to_ascii_lowercase();
        let content = message.content.trim();
        if content.is_empty() {
            continue;
        }
        if role == "system" || role == "developer" {
            system_parts.push(content.to_string());
            continue;
        }
        let role = if role == "assistant" {
            "assistant"
        } else {
            "user"
        };
        if let Some((last_role, last_content)) = output.last_mut()
            && last_role == role
        {
            last_content.push_str("\n\n");
            last_content.push_str(content);
            continue;
        }
        output.push((role.to_string(), content.to_string()));
    }
    let messages = output
        .into_iter()
        .map(|(role, content)| serde_json::json!({"role": role, "content": [{"text": content}]}))
        .collect();
    let system = (!system_parts.is_empty()).then(|| system_parts.join("\n\n"));
    (system, messages)
}

fn bedrock_inference_config(generation: GenerationParams) -> serde_json::Value {
    serde_json::json!({
        "temperature": generation.temperature,
        "topP": generation.top_p,
    })
}

fn build_bedrock_converse_body(
    messages: &[ChatMessage],
    generation: GenerationParams,
) -> serde_json::Value {
    let (system, messages) = bedrock_messages(messages);
    let mut body = serde_json::json!({
        "messages": messages,
        "inferenceConfig": bedrock_inference_config(generation),
    });
    if let Some(system) = system {
        body["system"] = serde_json::json!([{"text": system}]);
    }
    body
}

fn push_bedrock_message(
    output: &mut Vec<(String, Vec<serde_json::Value>)>,
    role: &str,
    blocks: Vec<serde_json::Value>,
) {
    if blocks.is_empty() {
        return;
    }
    if let Some((last_role, last_blocks)) = output.last_mut()
        && last_role == role
    {
        last_blocks.extend(blocks);
        return;
    }
    output.push((role.to_string(), blocks));
}

fn bedrock_tool_messages(messages: &[ToolChatMessage]) -> (Option<String>, Vec<serde_json::Value>) {
    let mut system_parts: Vec<String> = Vec::new();
    let mut output: Vec<(String, Vec<serde_json::Value>)> = Vec::new();
    for message in messages {
        let role = message.role.trim().to_ascii_lowercase();
        let content = message
            .content
            .as_deref()
            .map(str::trim)
            .unwrap_or_default();
        match role.as_str() {
            "system" | "developer" => {
                if !content.is_empty() {
                    system_parts.push(content.to_string());
                }
            }
            "assistant" => {
                let mut blocks = Vec::new();
                if !content.is_empty() {
                    blocks.push(serde_json::json!({"text": content}));
                }
                for call in &message.tool_calls {
                    let input = serde_json::from_str::<serde_json::Value>(&call.function.arguments)
                        .ok()
                        .filter(serde_json::Value::is_object)
                        .unwrap_or_else(|| serde_json::json!({}));
                    blocks.push(serde_json::json!({
                        "toolUse": {
                            "toolUseId": call.id,
                            "name": call.function.name,
                            "input": input,
                        }
                    }));
                }
                push_bedrock_message(&mut output, "assistant", blocks);
            }
            "tool" => {
                let block = serde_json::json!({
                    "toolResult": {
                        "toolUseId": message.tool_call_id.clone().unwrap_or_default(),
                        "content": [{"text": content}],
                    }
                });
                push_bedrock_message(&mut output, "user", vec![block]);
            }
            _ => {
                if !content.is_empty() {
                    push_bedrock_message(
                        &mut output,
                        "user",
                        vec![serde_json::json!({"text": content})],
                    );
                }
            }
        }
    }
    let messages = output
        .into_iter()
        .map(|(role, blocks)| serde_json::json!({"role": role, "content": blocks}))
        .collect();
    let system = (!system_parts.is_empty()).then(|| system_parts.join("\n\n"));
    (system, messages)
}

fn bedrock_tool_config(tools: &[serde_json::Value]) -> Option<serde_json::Value> {
    let mut mapped: Vec<serde_json::Value> = Vec::new();
    for tool in tools {
        let function = tool.get("function").unwrap_or(tool);
        let Some(name) = function.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let mut spec = serde_json::json!({"name": name});
        if let Some(description) = function
            .get("description")
            .and_then(serde_json::Value::as_str)
            .filter(|value| !value.is_empty())
        {
            spec["description"] = serde_json::Value::String(description.to_string());
        }
        let schema = function
            .get("parameters")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}}));
        spec["inputSchema"] = serde_json::json!({"json": schema});
        mapped.push(serde_json::json!({"toolSpec": spec}));
    }
    (!mapped.is_empty()).then(|| serde_json::json!({"tools": mapped, "toolChoice": {"auto": {}}}))
}

fn build_bedrock_tool_request_body(
    messages: &[ToolChatMessage],
    tools: &[serde_json::Value],
    generation: GenerationParams,
) -> serde_json::Value {
    let (system, messages) = bedrock_tool_messages(messages);
    let mut body = serde_json::json!({
        "messages": messages,
        "inferenceConfig": bedrock_inference_config(generation),
    });
    if let Some(system) = system {
        body["system"] = serde_json::json!([{"text": system}]);
    }
    if let Some(tool_config) = bedrock_tool_config(tools) {
        body["toolConfig"] = tool_config;
    }
    body
}

fn bedrock_token_usage(usage: &serde_json::Value) -> Option<TokenUsage> {
    TokenUsage {
        prompt_tokens: usage
            .get("inputTokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default(),
        completion_tokens: usage
            .get("outputTokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default(),
        total_tokens: usage
            .get("totalTokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default(),
    }
    .normalized()
}

fn bedrock_stop_reason_is_filtered(json: &serde_json::Value) -> bool {
    matches!(
        json.get("stopReason").and_then(serde_json::Value::as_str),
        Some("content_filtered" | "guardrail_intervened")
    )
}

pub(crate) fn parse_bedrock_converse(json: &serde_json::Value) -> Result<ChatCompletion> {
    let mut content = String::new();
    if let Some(blocks) = json
        .pointer("/output/message/content")
        .and_then(serde_json::Value::as_array)
    {
        for block in blocks {
            if let Some(text) = block.get("text").and_then(serde_json::Value::as_str) {
                content.push_str(text);
            }
        }
    }
    if content.is_empty() {
        content = if bedrock_stop_reason_is_filtered(json) {
            CONTENT_REFUSAL_MESSAGE.to_string()
        } else {
            "(empty response)".to_string()
        };
    }
    if json.get("stopReason").and_then(serde_json::Value::as_str) == Some("max_tokens") {
        append_truncation_notice(&mut content);
    }
    let usage = json.get("usage").and_then(bedrock_token_usage);
    Ok(ChatCompletion { content, usage })
}

fn parse_bedrock_tool_chat_completion(json: &serde_json::Value) -> Result<ToolChatCompletion> {
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    if let Some(blocks) = json
        .pointer("/output/message/content")
        .and_then(serde_json::Value::as_array)
    {
        for block in blocks {
            if let Some(text) = block.get("text").and_then(serde_json::Value::as_str) {
                content.push_str(text);
            }
            if let Some(tool_use) = block.get("toolUse") {
                let id = tool_use
                    .get("toolUseId")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let name = tool_use
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let input = tool_use
                    .get("input")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));
                tool_calls.push(ToolCall {
                    id: id.to_string(),
                    kind: "function".to_string(),
                    function: ToolFunctionCall {
                        name: name.to_string(),
                        arguments: input.to_string(),
                    },
                });
            }
        }
    }
    if tool_calls.is_empty()
        && json.get("stopReason").and_then(serde_json::Value::as_str) == Some("max_tokens")
    {
        append_truncation_notice(&mut content);
    }
    Ok(ToolChatCompletion {
        content,
        tool_calls,
        usage: json.get("usage").and_then(bedrock_token_usage),
    })
}

/// Parse the headers of one AWS EventStream frame; only string headers are
/// kept (`:event-type`, `:message-type`, `:exception-type`).
fn parse_bedrock_event_headers(bytes: &[u8]) -> Vec<(String, String)> {
    let mut headers = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        let name_len = bytes[index] as usize;
        index += 1;
        if index + name_len + 1 > bytes.len() {
            break;
        }
        let name = String::from_utf8_lossy(&bytes[index..index + name_len]).to_string();
        index += name_len;
        let kind = bytes[index];
        index += 1;
        let value = match kind {
            0 => "true".to_string(),
            1 => "false".to_string(),
            2 if index < bytes.len() => {
                index += 1;
                String::new()
            }
            3 if index + 2 <= bytes.len() => {
                index += 2;
                String::new()
            }
            4 if index + 4 <= bytes.len() => {
                index += 4;
                String::new()
            }
            5 if index + 8 <= bytes.len() => {
                index += 8;
                String::new()
            }
            6 => {
                if index + 2 > bytes.len() {
                    break;
                }
                let len = u16::from_be_bytes([bytes[index], bytes[index + 1]]) as usize;
                index += 2;
                if index + len > bytes.len() {
                    break;
                }
                index += len;
                String::new()
            }
            7 => {
                if index + 2 > bytes.len() {
                    break;
                }
                let len = u16::from_be_bytes([bytes[index], bytes[index + 1]]) as usize;
                index += 2;
                if index + len > bytes.len() {
                    break;
                }
                let text = String::from_utf8_lossy(&bytes[index..index + len]).to_string();
                index += len;
                text
            }
            8 if index + 8 <= bytes.len() => {
                index += 8;
                String::new()
            }
            9 if index + 16 <= bytes.len() => {
                index += 16;
                String::new()
            }
            _ => break,
        };
        headers.push((name, value));
    }
    headers
}

/// Take one complete AWS EventStream frame off `buffer` and return its JSON
/// payload; `Ok(None)` means more bytes are needed. Exception frames become an
/// error naming the exception type (Bedrock throttling/validation failures).
fn next_bedrock_event(buffer: &mut Vec<u8>) -> Result<Option<serde_json::Value>> {
    if buffer.len() < 12 {
        return Ok(None);
    }
    let total_len = u32::from_be_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) as usize;
    let headers_len = u32::from_be_bytes([buffer[4], buffer[5], buffer[6], buffer[7]]) as usize;
    if total_len < 16 || total_len > 16 * 1024 * 1024 || headers_len > total_len - 16 {
        anyhow::bail!(
            "invalid Bedrock event stream frame (length {total_len}, headers {headers_len})"
        );
    }
    if buffer.len() < total_len {
        return Ok(None);
    }
    let frame: Vec<u8> = buffer.drain(..total_len).collect();
    let headers = parse_bedrock_event_headers(&frame[12..12 + headers_len]);
    let payload = &frame[12 + headers_len..total_len - 4];
    let payload: serde_json::Value =
        serde_json::from_slice(payload).unwrap_or(serde_json::Value::Null);
    let message_type = headers
        .iter()
        .find(|(name, _)| name == ":message-type")
        .map(|(_, value)| value.as_str())
        .unwrap_or_default();
    if message_type == "exception" {
        let exception_type = headers
            .iter()
            .find(|(name, _)| name == ":exception-type")
            .map(|(_, value)| value.as_str())
            .unwrap_or("exception");
        let message = payload
            .get("message")
            .and_then(serde_json::Value::as_str)
            .or_else(|| payload.get("Message").and_then(serde_json::Value::as_str))
            .unwrap_or("unknown Bedrock stream error");
        anyhow::bail!("Bedrock stream error ({exception_type}): {message}. {BEDROCK_GUIDANCE}");
    }
    Ok(Some(payload))
}

const REPLICATE_GUIDANCE: &str =
    "Check the Replicate API token, model name, model input schema and network access, then retry.";

// ---------------------------------------------------------------------------
// LocalLLM (upstream `rag/llm/chat_model.py::LocalLLM`): RAGFlow talks to a
// locally deployed Jina gRPC server (default port 12345) running
// `rag/svr/jina_server.py`. The wire protocol is Jina's unary→server-streaming
// `JinaSingleDocumentRequestRPC/stream_doc` RPC carrying docarray v2 docs:
//   Prompt     { message: list[dict], gen_conf: dict }
//   Generation { text: str }
// ---------------------------------------------------------------------------

const LOCAL_LLM_GRPC_PATH: &str = "/jina.JinaSingleDocumentRequestRPC/stream_doc";
const LOCAL_LLM_DEFAULT_PORT: u16 = 12345;
const LOCAL_LLM_MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;
const LOCAL_LLM_CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// True for the upstream `LocalLLM` provider (Jina gRPC). An explicit `grpc://`
/// base URL also selects this protocol.
pub(crate) fn is_local_llm_endpoint(provider: Option<&str>, api_base: &str) -> bool {
    let provider: String = provider
        .unwrap_or_default()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    provider.starts_with("localllm")
        || api_base.trim().to_ascii_lowercase().starts_with("grpc://")
}

/// Resolve the `host:port` authority for the Jina gRPC server. Upstream always
/// connects to the local port 12345 and ignores `base_url`; RayRAG keeps that
/// default for an empty base and otherwise honours an explicit host/port
/// (`grpc://host:port`, `http://host:port` or bare `host:port`).
fn local_llm_grpc_authority(api_base: &str) -> Result<String> {
    let base = api_base.trim();
    if base.is_empty() {
        return Ok(format!("127.0.0.1:{LOCAL_LLM_DEFAULT_PORT}"));
    }
    let lower = base.to_ascii_lowercase();
    if lower.starts_with("grpcs://") || lower.starts_with("https://") {
        anyhow::bail!(
            "LocalLLM Jina gRPC only supports plaintext h2c endpoints (grpc://host:port); TLS base {base:?} is not supported"
        );
    }
    let rest = if lower.starts_with("grpc://") || lower.starts_with("http://") {
        &base[7..]
    } else {
        base
    };
    let url = reqwest::Url::parse(&format!("http://{rest}"))
        .map_err(|error| anyhow::anyhow!("invalid LocalLLM gRPC endpoint {base:?}: {error}"))?;
    let host = url
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| anyhow::anyhow!("LocalLLM gRPC endpoint {base:?} is missing a host"))?;
    let port = url.port().unwrap_or(LOCAL_LLM_DEFAULT_PORT);
    Ok(if host.starts_with('[') || !host.contains(':') {
        format!("{host}:{port}")
    } else {
        format!("[{host}]:{port}")
    })
}

fn pb_key(out: &mut Vec<u8>, field: u32, wire_type: u8) {
    pb_varint(out, u64::from((field << 3) | u32::from(wire_type)));
}

fn pb_varint(out: &mut Vec<u8>, mut value: u64) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn pb_bytes_field(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
    pb_key(out, field, 2);
    pb_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn pb_string_field(out: &mut Vec<u8>, field: u32, value: &str) {
    pb_bytes_field(out, field, value.as_bytes());
}

fn pb_message_field(out: &mut Vec<u8>, field: u32, message: &[u8]) {
    pb_bytes_field(out, field, message);
}

fn pb_int32_field(out: &mut Vec<u8>, field: u32, value: i32) {
    pb_key(out, field, 0);
    // int32 negative values are sign-extended to 64 bits on the wire.
    pb_varint(out, value as i64 as u64);
}

fn pb_double_field(out: &mut Vec<u8>, field: u32, value: f64) {
    pb_key(out, field, 1);
    out.extend_from_slice(&value.to_le_bytes());
}

fn pb_bool_field(out: &mut Vec<u8>, field: u32, value: bool) {
    pb_key(out, field, 0);
    pb_varint(out, u64::from(value));
}

/// docarray v2 `NodeProto` (docarray/proto/docarray.proto) oneof content:
/// text=1, integer=2, float=3, boolean=4, list=9, dict=12. This mirrors
/// docarray's `_type_to_protobuf` for the JSON-shaped Prompt fields.
fn local_llm_node_proto(value: &serde_json::Value) -> Vec<u8> {
    let mut out = Vec::new();
    match value {
        serde_json::Value::Null => {}
        serde_json::Value::Bool(value) => pb_bool_field(&mut out, 4, *value),
        serde_json::Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                match i32::try_from(value) {
                    Ok(value) => pb_int32_field(&mut out, 2, value),
                    Err(_) => pb_double_field(&mut out, 3, value as f64),
                }
            } else if let Some(value) = number.as_u64() {
                match i32::try_from(value) {
                    Ok(value) => pb_int32_field(&mut out, 2, value),
                    Err(_) => pb_double_field(&mut out, 3, value as f64),
                }
            } else if let Some(value) = number.as_f64() {
                pb_double_field(&mut out, 3, value);
            }
        }
        serde_json::Value::String(value) => pb_string_field(&mut out, 1, value),
        serde_json::Value::Array(items) => {
            let mut list = Vec::new();
            for item in items {
                let node = local_llm_node_proto(item);
                pb_message_field(&mut list, 1, &node);
            }
            pb_message_field(&mut out, 9, &list);
        }
        serde_json::Value::Object(map) => {
            let mut dict = Vec::new();
            for (key, value) in map {
                let node = local_llm_node_proto(value);
                let mut entry = Vec::new();
                pb_string_field(&mut entry, 1, key);
                pb_message_field(&mut entry, 2, &node);
                pb_message_field(&mut dict, 1, &entry);
            }
            pb_message_field(&mut out, 12, &dict);
        }
    }
    out
}

fn local_llm_doc_proto(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
    let mut doc = Vec::new();
    for (key, node) in entries {
        let mut entry = Vec::new();
        pb_string_field(&mut entry, 1, key);
        pb_message_field(&mut entry, 2, node);
        pb_message_field(&mut doc, 1, &entry);
    }
    doc
}

/// Encode `Prompt(message=history, gen_conf=...)` as a docarray v2 `DocProto`.
fn local_llm_prompt_document(messages: &[ChatMessage], generation: GenerationParams) -> Vec<u8> {
    let history: Vec<serde_json::Value> = messages
        .iter()
        .map(|message| {
            serde_json::json!({
                "role": message.role,
                "content": message.content,
            })
        })
        .collect();
    // Upstream `LocalLLM.chat` deletes `max_tokens` before sending `gen_conf`;
    // the Jina server's `/stream` endpoint instead reads `max_new_tokens`.
    let gen_conf = serde_json::json!({
        "temperature": generation.temperature,
        "top_p": generation.top_p,
        "presence_penalty": generation.presence_penalty,
        "frequency_penalty": generation.frequency_penalty,
    });
    local_llm_doc_proto(&[
        (
            "message",
            local_llm_node_proto(&serde_json::Value::Array(history)),
        ),
        ("gen_conf", local_llm_node_proto(&gen_conf)),
    ])
}

/// `SingleDocumentRequestProto { header: { exec_endpoint }, document }`.
fn local_llm_request_message(endpoint: &str, document: &[u8]) -> Vec<u8> {
    let mut header = Vec::new();
    pb_string_field(&mut header, 3, endpoint);
    let mut request = Vec::new();
    pb_message_field(&mut request, 1, &header);
    pb_message_field(&mut request, 4, document);
    request
}

fn local_llm_grpc_frame(message: &[u8]) -> Result<Vec<u8>> {
    let length = u32::try_from(message.len())
        .map_err(|_| anyhow::anyhow!("LocalLLM gRPC request exceeds the 4 GiB frame limit"))?;
    let mut frame = Vec::with_capacity(5 + message.len());
    frame.push(0); // compression flag: uncompressed
    frame.extend_from_slice(&length.to_be_bytes());
    frame.extend_from_slice(message);
    Ok(frame)
}

/// Minimal protobuf reader for the Jina response messages.
struct PbReader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> PbReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, position: 0 }
    }

    fn is_empty(&self) -> bool {
        self.position >= self.data.len()
    }

    fn read_varint(&mut self) -> Result<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *self
                .data
                .get(self.position)
                .ok_or_else(|| anyhow::anyhow!("truncated protobuf varint"))?;
            self.position += 1;
            if shift == 63 && byte > 1 {
                anyhow::bail!("protobuf varint overflows 64 bits");
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        anyhow::bail!("protobuf varint is too long")
    }

    fn read_key(&mut self) -> Result<(u32, u8)> {
        let key = self.read_varint()?;
        let field = u32::try_from(key >> 3)
            .map_err(|_| anyhow::anyhow!("protobuf field number is too large"))?;
        let wire_type = (key & 0x7) as u8;
        if field == 0 {
            anyhow::bail!("protobuf field number 0 is invalid");
        }
        Ok((field, wire_type))
    }

    fn read_bytes(&mut self) -> Result<&'a [u8]> {
        let length = usize::try_from(self.read_varint()?)
            .map_err(|_| anyhow::anyhow!("protobuf length exceeds address space"))?;
        let end = self
            .position
            .checked_add(length)
            .filter(|end| *end <= self.data.len())
            .ok_or_else(|| anyhow::anyhow!("truncated protobuf length-delimited field"))?;
        let bytes = &self.data[self.position..end];
        self.position = end;
        Ok(bytes)
    }

    fn skip(&mut self, wire_type: u8) -> Result<()> {
        match wire_type {
            0 => {
                self.read_varint()?;
            }
            1 => {
                self.position = self
                    .position
                    .checked_add(8)
                    .filter(|end| *end <= self.data.len())
                    .ok_or_else(|| anyhow::anyhow!("truncated protobuf fixed64 field"))?;
            }
            2 => {
                self.read_bytes()?;
            }
            5 => {
                self.position = self
                    .position
                    .checked_add(4)
                    .filter(|end| *end <= self.data.len())
                    .ok_or_else(|| anyhow::anyhow!("truncated protobuf fixed32 field"))?;
            }
            other => anyhow::bail!("unsupported protobuf wire type {other}"),
        }
        Ok(())
    }
}

/// Check `HeaderProto.status`; Jina reports executor failures as an in-band
/// `StatusProto { code: ERROR, description, exception }`.
fn local_llm_check_response_header(header: &[u8]) -> Result<()> {
    let mut reader = PbReader::new(header);
    let mut status: Option<&[u8]> = None;
    while !reader.is_empty() {
        let (field, wire_type) = reader.read_key()?;
        if field == 2 && wire_type == 2 {
            status = Some(reader.read_bytes()?);
        } else {
            reader.skip(wire_type)?;
        }
    }
    let Some(status) = status else {
        return Ok(());
    };
    let mut reader = PbReader::new(status);
    let mut code = 0u64;
    let mut description = String::new();
    let mut exception_name = String::new();
    let mut exception_args: Vec<String> = Vec::new();
    while !reader.is_empty() {
        let (field, wire_type) = reader.read_key()?;
        match (field, wire_type) {
            (1, 0) => code = reader.read_varint()?,
            (2, 2) => {
                description = String::from_utf8_lossy(reader.read_bytes()?).into_owned();
            }
            (3, 2) => {
                let mut ex_reader = PbReader::new(reader.read_bytes()?);
                while !ex_reader.is_empty() {
                    let (ex_field, ex_wire) = ex_reader.read_key()?;
                    match (ex_field, ex_wire) {
                        (1, 2) => {
                            exception_name =
                                String::from_utf8_lossy(ex_reader.read_bytes()?).into_owned();
                        }
                        (2, 2) => exception_args.push(
                            String::from_utf8_lossy(ex_reader.read_bytes()?).into_owned(),
                        ),
                        _ => ex_reader.skip(ex_wire)?,
                    }
                }
            }
            _ => reader.skip(wire_type)?,
        }
    }
    if code == 0 {
        return Ok(());
    }
    let mut detail = description.trim().to_string();
    let mut context = exception_name;
    if !exception_args.is_empty() {
        if !context.is_empty() {
            context.push_str(": ");
        }
        context.push_str(&exception_args.join(", "));
    }
    if !context.is_empty() {
        if detail.is_empty() {
            detail = context;
        } else {
            detail = format!("{detail} ({context})");
        }
    }
    if detail.is_empty() {
        detail = format!("Jina status code {code}");
    }
    anyhow::bail!("LocalLLM gRPC error: {detail}")
}

/// Extract the `Generation.text` string from a response `DocProto`.
fn local_llm_doc_text(document: &[u8]) -> Result<String> {
    let mut reader = PbReader::new(document);
    let mut text = String::new();
    while !reader.is_empty() {
        let (field, wire_type) = reader.read_key()?;
        if field != 1 || wire_type != 2 {
            reader.skip(wire_type)?;
            continue;
        }
        let entry = reader.read_bytes()?;
        let mut entry_reader = PbReader::new(entry);
        let mut key = String::new();
        let mut value: Option<&[u8]> = None;
        while !entry_reader.is_empty() {
            let (entry_field, entry_wire) = entry_reader.read_key()?;
            match (entry_field, entry_wire) {
                (1, 2) => {
                    key = String::from_utf8_lossy(entry_reader.read_bytes()?).into_owned();
                }
                (2, 2) => value = Some(entry_reader.read_bytes()?),
                _ => entry_reader.skip(entry_wire)?,
            }
        }
        if key == "text" {
            let mut node_reader = PbReader::new(value.unwrap_or(&[]));
            let mut node_text = String::new();
            while !node_reader.is_empty() {
                let (node_field, node_wire) = node_reader.read_key()?;
                match (node_field, node_wire) {
                    (1, 2) => {
                        node_text =
                            String::from_utf8_lossy(node_reader.read_bytes()?).into_owned();
                    }
                    _ => node_reader.skip(node_wire)?,
                }
            }
            text = node_text;
        }
    }
    Ok(text)
}

/// Decode one `SingleDocumentRequestProto` response: validate the in-band
/// Jina status and return `Generation.text`.
fn local_llm_parse_response(message: &[u8]) -> Result<String> {
    let mut reader = PbReader::new(message);
    let mut header: Option<&[u8]> = None;
    let mut document: Option<&[u8]> = None;
    while !reader.is_empty() {
        let (field, wire_type) = reader.read_key()?;
        match (field, wire_type) {
            (1, 2) => header = Some(reader.read_bytes()?),
            (4, 2) => document = Some(reader.read_bytes()?),
            _ => reader.skip(wire_type)?,
        }
    }
    if let Some(header) = header {
        local_llm_check_response_header(header)?;
    }
    match document {
        Some(document) => local_llm_doc_text(document),
        None => Ok(String::new()),
    }
}

/// Take one length-prefixed gRPC message off the front of `buffer` when a full
/// frame is available; DATA frames may split gRPC messages arbitrarily.
fn local_llm_take_grpc_message(buffer: &mut Vec<u8>) -> Result<Option<Vec<u8>>> {
    if buffer.len() < 5 {
        return Ok(None);
    }
    if buffer[0] != 0 {
        anyhow::bail!("LocalLLM gRPC response uses an unsupported compressed frame");
    }
    let length = u32::from_be_bytes([buffer[1], buffer[2], buffer[3], buffer[4]]) as usize;
    if length > LOCAL_LLM_MAX_MESSAGE_BYTES {
        anyhow::bail!(
            "LocalLLM gRPC response message of {length} bytes exceeds the {LOCAL_LLM_MAX_MESSAGE_BYTES}-byte limit"
        );
    }
    let total = 5usize
        .checked_add(length)
        .ok_or_else(|| anyhow::anyhow!("LocalLLM gRPC frame length overflow"))?;
    if buffer.len() < total {
        return Ok(None);
    }
    let message = buffer[5..total].to_vec();
    buffer.drain(..total);
    Ok(Some(message))
}

fn local_llm_percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let high = (bytes[index + 1] as char).to_digit(16);
            let low = (bytes[index + 2] as char).to_digit(16);
            if let (Some(high), Some(low)) = (high, low) {
                decoded.push(((high << 4) | low) as u8);
                index += 3;
                continue;
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn local_llm_grpc_status_error(status: &str, message: Option<&str>) -> anyhow::Error {
    let detail = message
        .map(local_llm_percent_decode)
        .filter(|message| !message.trim().is_empty());
    match detail {
        Some(detail) => {
            anyhow::anyhow!("LocalLLM gRPC error (status {status}): {}", detail.trim())
        }
        None => anyhow::anyhow!("LocalLLM gRPC error (status {status})"),
    }
}

/// True for Replicate's Predictions API (provider name or default base).
pub(crate) fn is_replicate_endpoint(api_base: &str, provider: Option<&str>) -> bool {
    provider.is_some_and(|name| name.eq_ignore_ascii_case("Replicate"))
        || api_base.to_ascii_lowercase().contains("api.replicate.com")
}

/// Replicate prediction target: a `owner/name` model posts to
/// `/models/{owner}/{name}/predictions`; a version hash or `owner/name:hash`
/// posts to `/predictions` with a `version` field.
pub(crate) fn replicate_predictions_endpoint(base: &str, model: &str) -> (String, Option<String>) {
    let base = base.trim().trim_end_matches('/');
    if let Some((slug, version)) = model.split_once(':')
        && slug.contains('/')
        && !version.trim().is_empty()
    {
        return (
            format!("{base}/predictions"),
            Some(version.trim().to_string()),
        );
    }
    if model.contains('/') {
        return (format!("{base}/models/{model}/predictions"), None);
    }
    (
        format!("{base}/predictions"),
        Some(model.trim().to_string()),
    )
}

/// RAGFlow `ReplicateChat` input shape: the first system message becomes
/// `system_prompt`, the last five non-system turns become `role:content` lines
/// in `prompt`, plus the generation parameters. Both upstream streaming
/// methods delete `max_tokens` from `gen_conf` before posting the prediction,
/// so `stream` omits it while non-streaming keeps it.
fn build_replicate_input(
    messages: &[ChatMessage],
    generation: GenerationParams,
    stream: bool,
) -> serde_json::Value {
    let mut system_parts: Vec<String> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    for message in messages {
        let role = message.role.trim().to_ascii_lowercase();
        let content = message.content.trim();
        if content.is_empty() {
            continue;
        }
        if role == "system" || role == "developer" {
            system_parts.push(content.to_string());
            continue;
        }
        let role = if role == "assistant" {
            "assistant"
        } else {
            "user"
        };
        lines.push(format!("{role}:{content}"));
    }
    let skip = lines.len().saturating_sub(5);
    let prompt = lines[skip..].join("\n");
    let mut input = serde_json::json!({
        "system_prompt": system_parts.join("\n\n"),
        "prompt": prompt,
        "temperature": generation.temperature,
        "top_p": generation.top_p,
    });
    if !stream {
        input["max_tokens"] = serde_json::json!(generation.max_tokens);
    }
    input
}

pub(crate) fn replicate_error_message(status: reqwest::StatusCode, raw: &str) -> anyhow::Error {
    let message = serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|value| {
            value
                .get("detail")
                .and_then(serde_json::Value::as_str)
                .or_else(|| value.get("title").and_then(serde_json::Value::as_str))
                .or_else(|| value.get("error").and_then(serde_json::Value::as_str))
                .or_else(|| value.get("message").and_then(serde_json::Value::as_str))
                .map(str::to_string)
        })
        .unwrap_or_else(|| raw.chars().take(200).collect());
    anyhow::anyhow!("Replicate API error ({status}): {message}. {REPLICATE_GUIDANCE}")
}

fn replicate_output_text(prediction: &serde_json::Value) -> Result<String> {
    match prediction.get("output") {
        Some(serde_json::Value::String(text)) => Ok(text.clone()),
        Some(serde_json::Value::Array(items)) => {
            let mut text = String::new();
            for item in items {
                match item {
                    serde_json::Value::String(part) => text.push_str(part),
                    serde_json::Value::Object(object) => {
                        let part = object
                            .get("text")
                            .and_then(serde_json::Value::as_str)
                            .or_else(|| object.get("content").and_then(serde_json::Value::as_str));
                        match part {
                            Some(part) => text.push_str(part),
                            None => anyhow::bail!(
                                "Replicate output item is not text. {REPLICATE_GUIDANCE}"
                            ),
                        }
                    }
                    serde_json::Value::Null => {}
                    _ => anyhow::bail!("Replicate output item is not text. {REPLICATE_GUIDANCE}"),
                }
            }
            Ok(text)
        }
        Some(serde_json::Value::Null) | None => {
            anyhow::bail!("Replicate prediction returned no output. {REPLICATE_GUIDANCE}")
        }
        Some(_) => anyhow::bail!("Replicate output is not text. {REPLICATE_GUIDANCE}"),
    }
}

/// OpenAI-compatible chat completions URL; an MWS project root routes through
/// the provider's `/openai/v1` gateway (upstream `MWS` chat model).
pub(crate) fn chat_completions_url(api_base: &str) -> String {
    if let Some(endpoint) =
        crate::mws::mws_endpoint_if_project(api_base, "openai/v1/chat/completions")
    {
        return endpoint;
    }
    let normalized = crate::url_utils::normalize_gemini_openai_base(api_base);
    let base = normalized.trim_end_matches('/');
    // A full `/chat/completions` endpoint is accepted as-is (same rule as the
    // Anthropic and Responses base URLs).
    if base.ends_with("/chat/completions") {
        return base.to_string();
    }
    // Upstream `Base.__init__` runs `ensure_v1` on every OpenAI-compatible
    // base before appending the completion route.
    let base = crate::url_utils::ensure_v1(base);
    let base = base.trim_end_matches('/');
    format!("{base}/chat/completions")
}

/// Chat endpoint and optional auth header for OpenAI-compatible bases; Azure
/// OpenAI bases use a deployment path, `api-version` query and `api-key` header.
pub(crate) fn chat_endpoint_for(
    api_base: &str,
    model: &str,
    api_key: &str,
) -> (String, Option<(&'static str, String)>) {
    chat_endpoint_for_provider(api_base, model, api_key, None)
}

/// [`chat_endpoint_for`] with provider context. MiniMax appends its `GroupId`
/// query parameter whenever the provider is MiniMax, even when the instance
/// uses a custom proxy base that does not contain "minimax" (upstream
/// `LiteLLMBase._construct_completion_args`).
fn chat_endpoint_for_provider(
    api_base: &str,
    model: &str,
    api_key: &str,
    provider: Option<&str>,
) -> (String, Option<(&'static str, String)>) {
    if crate::azure_openai::is_azure_base(api_base) {
        let (url, header, value) = crate::azure_openai::chat_endpoint(api_base, model, api_key);
        return (url, Some((header, value)));
    }
    let lower = api_base.to_ascii_lowercase();
    // Cohere's OpenAI-compatible chat lives under `/compatibility/v1`; the
    // provider's `/v1` base still resolves there (upstream uses LiteLLM's
    // Cohere provider for chat).
    if lower.contains("cohere.com") && !lower.contains("/compatibility/") {
        let base = api_base.trim().trim_end_matches('/');
        let origin = base.strip_suffix("/v1").unwrap_or(base);
        return (format!("{origin}/compatibility/v1/chat/completions"), None);
    }
    let mut url = chat_completions_url(api_base);
    let provider_is_minimax = provider
        .unwrap_or_default()
        .to_ascii_lowercase()
        .contains("minimax");
    if (lower.contains("minimax") || provider_is_minimax)
        && let Some(group_id) = minimax_group_id(api_key)
    {
        let separator = if url.contains('?') { '&' } else { '?' };
        url.push_str(&format!(
            "{separator}GroupId={}",
            percent_encode_path_segment(&group_id)
        ));
    }
    (url, None)
}

/// MWS calls require their bearer token; reject an empty one before the request
/// so the failure names the missing token instead of an opaque HTTP 401.
fn ensure_mws_token(api_base: &str, api_key: &str) -> Result<()> {
    if crate::mws::mws_endpoint_if_project(api_base, "openai/v1").is_some() {
        crate::mws::require_mws_token(Some(api_key))?;
    }
    Ok(())
}

/// Split system messages out and coalesce consecutive same-role messages;
/// Anthropic requires the system prompt in its own top-level field and rejects
/// some adjacent role patterns.
fn anthropic_messages(messages: &[ChatMessage]) -> (Option<String>, Vec<serde_json::Value>) {
    let mut system_parts: Vec<String> = Vec::new();
    let mut output: Vec<(String, String)> = Vec::new();
    for message in messages {
        let role = message.role.trim().to_ascii_lowercase();
        let content = message.content.trim();
        if content.is_empty() {
            continue;
        }
        if role == "system" || role == "developer" {
            system_parts.push(content.to_string());
            continue;
        }
        let role = if role == "assistant" {
            "assistant"
        } else {
            "user"
        };
        if let Some((last_role, last_content)) = output.last_mut()
            && last_role == role
        {
            last_content.push_str("\n\n");
            last_content.push_str(content);
            continue;
        }
        output.push((role.to_string(), content.to_string()));
    }
    let messages = output
        .into_iter()
        .map(|(role, content)| serde_json::json!({"role": role, "content": content}))
        .collect();
    let system = (!system_parts.is_empty()).then(|| system_parts.join("\n\n"));
    (system, messages)
}

/// Claude generations reject sampling combinations: 4.1+ rejects temperature
/// and top_p together (upstream drops top_p), while Opus 4.7+/Sonnet 5/
/// Fable/Mythos reject every sampling parameter. Mirrors
/// `_apply_claude_sampling_policy` for Anthropic Messages and Bedrock Converse.
fn is_openai_reasoning_model(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    let leaf = lower.rsplit('/').next().unwrap_or(&lower);
    lower.contains("gpt-5")
        || leaf.starts_with("o1")
        || leaf.starts_with("o3")
        || leaf.starts_with("o4")
}

fn apply_responses_sampling_policy(model: &str, body: &mut serde_json::Value) {
    if is_openai_reasoning_model(model)
        && let Some(object) = body.as_object_mut()
    {
        object.remove("temperature");
        object.remove("top_p");
    }
}

fn parse_claude_version(lower: &str) -> Option<(i64, i64)> {
    fn leading_digits(text: &str) -> (usize, Option<i64>) {
        let count = text
            .as_bytes()
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if count == 0 {
            return (0, None);
        }
        (count, text[..count].parse().ok())
    }
    for (index, _) in lower.match_indices("claude-") {
        let rest = &lower[index + "claude-".len()..];
        for kind in ["opus", "sonnet", "haiku", "fable", "mythos"] {
            if let Some(tail) = rest
                .strip_prefix(kind)
                .and_then(|value| value.strip_prefix('-'))
            {
                let (count, major) = leading_digits(tail);
                let Some(major) = major else { continue };
                let mut minor = 0;
                let after_major = &tail[count..];
                if let Some(after_dash) = after_major.strip_prefix('-') {
                    let (minor_count, parsed) = leading_digits(after_dash);
                    if (1..=2).contains(&minor_count)
                        && after_dash
                            .as_bytes()
                            .get(minor_count)
                            .is_none_or(|byte| !byte.is_ascii_digit())
                        && let Some(parsed) = parsed
                    {
                        minor = parsed;
                    }
                }
                return Some((major, minor));
            }
        }
        // Legacy names: claude-3-5-sonnet-..., claude-3-opus, claude-4-sonnet.
        let (count, major) = leading_digits(rest);
        if count == 1
            && let Some(major) = major
        {
            let mut tail = &rest[1..];
            let mut minor = 0;
            if let Some(after_dash) = tail.strip_prefix('-') {
                let (minor_count, parsed) = leading_digits(after_dash);
                if minor_count == 1
                    && after_dash
                        .as_bytes()
                        .get(1)
                        .is_none_or(|byte| !byte.is_ascii_digit())
                {
                    let after_minor = &after_dash[1..];
                    if ["opus", "sonnet", "haiku"]
                        .iter()
                        .any(|kind| after_minor.starts_with(&format!("-{kind}")))
                    {
                        if let Some(parsed) = parsed {
                            minor = parsed;
                        }
                        tail = after_minor;
                    }
                }
            }
            if ["opus", "sonnet", "haiku"]
                .iter()
                .any(|kind| tail.starts_with(&format!("-{kind}")))
            {
                return Some((major, minor));
            }
        }
    }
    None
}

fn apply_claude_sampling_policy(model: &str, body: &mut serde_json::Value) {
    let lower = model.to_ascii_lowercase();
    if !lower.contains("claude") {
        return;
    }
    let no_sampling = [
        "claude-opus-4-7",
        "claude-opus-4-8",
        "claude-opus-5",
        "claude-sonnet-5",
        "claude-fable",
        "claude-mythos",
    ]
    .iter()
    .any(|marker| lower.contains(marker));
    let Some(object) = body.as_object_mut() else {
        return;
    };
    if no_sampling {
        for key in ["temperature", "top_p", "top_k"] {
            object.remove(key);
        }
        if let Some(config) = object
            .get_mut("inferenceConfig")
            .and_then(serde_json::Value::as_object_mut)
        {
            for key in ["temperature", "topP", "topK"] {
                config.remove(key);
            }
        }
        return;
    }
    let drop_top_p = parse_claude_version(&lower).is_none_or(|version| version >= (4, 1));
    if !drop_top_p {
        return;
    }
    if object.contains_key("temperature") && object.contains_key("top_p") {
        object.remove("top_p");
        tracing::warn!(
            "Claude sampling policy: dropped top_p for model {model} (temperature and top_p cannot both be specified)"
        );
    }
    if let Some(config) = object
        .get_mut("inferenceConfig")
        .and_then(serde_json::Value::as_object_mut)
        && config.contains_key("temperature")
        && config.contains_key("topP")
    {
        config.remove("topP");
        tracing::warn!(
            "Claude sampling policy: dropped topP for model {model} (temperature and top_p cannot both be specified)"
        );
    }
}

fn build_anthropic_request_body(
    config: &LlmConfig,
    messages: &[ChatMessage],
    generation: GenerationParams,
    stream: bool,
) -> serde_json::Value {
    let (system, messages) = anthropic_messages(messages);
    let mut body = serde_json::json!({
        "model": config.model,
        "messages": messages,
        "temperature": generation.temperature,
        "top_p": generation.top_p,
    });
    // The native Messages protocol requires `max_tokens` on every request.
    // Upstream LiteLLM drops the caller value for non-DeepSeek providers and
    // the transport supplies its protocol default; do the same explicitly here.
    body["max_tokens"] = serde_json::json!(if generation.max_tokens > 0 {
        generation.max_tokens
    } else {
        4096
    });
    apply_claude_sampling_policy(&config.model, &mut body);
    if let Some(system) = system {
        body["system"] = serde_json::Value::String(system);
    }
    if stream {
        body["stream"] = serde_json::Value::Bool(true);
    }
    body
}

/// Split system messages into the Responses API top-level instructions field
/// and the remaining conversation into input message items.
fn responses_input(messages: &[ChatMessage]) -> (Option<String>, Vec<serde_json::Value>) {
    let mut instructions: Vec<String> = Vec::new();
    let mut input: Vec<serde_json::Value> = Vec::new();
    for message in messages {
        let role = message.role.trim().to_ascii_lowercase();
        let content = message.content.trim();
        if content.is_empty() {
            continue;
        }
        if role == "system" || role == "developer" {
            instructions.push(content.to_string());
            continue;
        }
        let role = if role == "assistant" {
            "assistant"
        } else {
            "user"
        };
        input.push(serde_json::json!({"role": role, "content": content}));
    }
    let instructions = (!instructions.is_empty()).then(|| instructions.join("\n\n"));
    (instructions, input)
}

fn build_responses_request_body(
    config: &LlmConfig,
    messages: &[ChatMessage],
    generation: GenerationParams,
    stream: bool,
) -> serde_json::Value {
    let (instructions, input) = responses_input(messages);
    let mut body = serde_json::json!({
        "model": config.model,
        "input": input,
        "temperature": generation.temperature,
        "top_p": generation.top_p,
    });
    if native_keeps_max_tokens(config) && generation.max_tokens > 0 {
        body["max_output_tokens"] = serde_json::json!(generation.max_tokens);
    }
    apply_responses_sampling_policy(&config.model, &mut body);
    if let Some(instructions) = instructions {
        body["instructions"] = serde_json::Value::String(instructions);
    }
    // DeepSeek's server tools are declared by type only in the Responses API.
    if is_deepseek_endpoint(&config.api_base) {
        let mut tools = Vec::new();
        if config.deepseek.web_search {
            tools.push(serde_json::json!({"type": "deepseek_web_search"}));
        }
        if config.deepseek.read_url {
            tools.push(serde_json::json!({"type": "deepseek_read_url"}));
        }
        if !tools.is_empty() {
            body["tools"] = serde_json::Value::Array(tools);
        }
    }
    if stream {
        body["stream"] = serde_json::Value::Bool(true);
    }
    inject_current_llm_user(&mut body);
    body
}

pub(crate) fn parse_responses_chat_completion(json: &serde_json::Value) -> Result<ChatCompletion> {
    let mut content = String::new();
    if let Some(output) = json.get("output").and_then(serde_json::Value::as_array) {
        for item in output {
            if item.get("type").and_then(serde_json::Value::as_str) != Some("message") {
                continue;
            }
            let Some(parts) = item.get("content").and_then(serde_json::Value::as_array) else {
                continue;
            };
            for part in parts {
                if matches!(
                    part.get("type").and_then(serde_json::Value::as_str),
                    Some("output_text" | "text")
                ) && let Some(text) = part.get("text").and_then(serde_json::Value::as_str)
                {
                    content.push_str(text);
                }
            }
        }
    }
    if content.is_empty()
        && let Some(text) = json.get("output_text").and_then(serde_json::Value::as_str)
    {
        content = text.to_string();
    }
    let content = if content.is_empty() {
        "(empty response)".to_string()
    } else {
        let mut content = content;
        if responses_is_incomplete(json) {
            append_truncation_notice(&mut content);
        }
        content
    };
    let usage = json.get("usage").and_then(|usage| {
        TokenUsage {
            prompt_tokens: usage
                .get("input_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
            completion_tokens: usage
                .get("output_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
            total_tokens: usage
                .get("total_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
        }
        .normalized()
    });
    Ok(ChatCompletion { content, usage })
}

fn parse_responses_stream_text(json: &serde_json::Value) -> Option<&str> {
    if json.get("type").and_then(serde_json::Value::as_str) == Some("response.output_text.delta") {
        return json.get("delta").and_then(serde_json::Value::as_str);
    }
    None
}

fn response_failure_message(json: &serde_json::Value) -> Option<String> {
    let kind = json.get("type").and_then(serde_json::Value::as_str)?;
    if kind == "error" {
        return Some(
            json.pointer("/error/message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("Responses API error")
                .to_string(),
        );
    }
    if kind == "response.failed" {
        return Some(
            json.pointer("/response/error/message")
                .and_then(serde_json::Value::as_str)
                .or_else(|| json.get("message").and_then(serde_json::Value::as_str))
                .unwrap_or("Responses API failed")
                .to_string(),
        );
    }
    None
}

pub(crate) fn parse_anthropic_chat_completion(json: &serde_json::Value) -> Result<ChatCompletion> {
    let content = json["content"]
        .as_array()
        .map(|blocks| {
            blocks
                .iter()
                .filter(|block| block["type"].as_str() == Some("text"))
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default();
    let content = if content.is_empty() {
        "(empty response)".to_string()
    } else {
        let mut content = content;
        if json.get("stop_reason").and_then(serde_json::Value::as_str) == Some("max_tokens") {
            content.push_str(if is_chinese_ratio(&content) {
                "······\n由于长度的原因，回答被截断了，要继续吗？"
            } else {
                "...\nFor the content length reason, it stopped, continue?"
            });
        }
        content
    };
    let usage = json.get("usage").and_then(|usage| {
        TokenUsage {
            prompt_tokens: usage
                .get("input_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
            completion_tokens: usage
                .get("output_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
            total_tokens: 0,
        }
        .normalized()
    });
    Ok(ChatCompletion { content, usage })
}

/// Convert OpenAI-style function tool definitions into Anthropic Messages API tools.
fn anthropic_tools(tools: &[serde_json::Value]) -> Vec<serde_json::Value> {
    tools
        .iter()
        .filter_map(|tool| {
            let function = tool.get("function").unwrap_or(tool);
            let name = function.get("name").and_then(serde_json::Value::as_str)?;
            let input_schema = function
                .get("parameters")
                .cloned()
                .filter(|value| value.is_object())
                .unwrap_or_else(|| serde_json::json!({"type": "object", "properties": {}}));
            let mut mapped = serde_json::json!({
                "name": name,
                "input_schema": input_schema,
            });
            if let Some(description) = function
                .get("description")
                .and_then(serde_json::Value::as_str)
                && !description.is_empty()
            {
                mapped["description"] = serde_json::Value::String(description.to_string());
            }
            Some(mapped)
        })
        .collect()
}

fn push_anthropic_blocks(
    output: &mut Vec<(String, Vec<serde_json::Value>)>,
    role: &str,
    mut blocks: Vec<serde_json::Value>,
) {
    if blocks.is_empty() {
        return;
    }
    if let Some((last_role, last_blocks)) = output.last_mut()
        && last_role == role
    {
        last_blocks.append(&mut blocks);
        return;
    }
    output.push((role.to_string(), blocks));
}

/// Map the tool-calling conversation onto Anthropic content blocks: assistant
/// `tool_use` blocks and user `tool_result` blocks, with adjacent same-role
/// messages merged the way the Messages API expects.
fn anthropic_tool_messages(
    messages: &[ToolChatMessage],
) -> (Option<String>, Vec<serde_json::Value>) {
    let mut system_parts: Vec<String> = Vec::new();
    let mut output: Vec<(String, Vec<serde_json::Value>)> = Vec::new();
    for message in messages {
        let role = message.role.trim().to_ascii_lowercase();
        let content = message
            .content
            .as_deref()
            .map(str::trim)
            .unwrap_or_default();
        match role.as_str() {
            "system" | "developer" => {
                if !content.is_empty() {
                    system_parts.push(content.to_string());
                }
            }
            "assistant" => {
                let mut blocks = Vec::new();
                if !content.is_empty() {
                    blocks.push(serde_json::json!({"type": "text", "text": content}));
                }
                for call in &message.tool_calls {
                    let input = serde_json::from_str::<serde_json::Value>(&call.function.arguments)
                        .ok()
                        .filter(serde_json::Value::is_object)
                        .unwrap_or_else(|| serde_json::json!({}));
                    blocks.push(serde_json::json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.function.name,
                        "input": input,
                    }));
                }
                push_anthropic_blocks(&mut output, "assistant", blocks);
            }
            "tool" => {
                let block = serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": message.tool_call_id.clone().unwrap_or_default(),
                    "content": content,
                });
                push_anthropic_blocks(&mut output, "user", vec![block]);
            }
            _ => {
                if !content.is_empty() {
                    push_anthropic_blocks(
                        &mut output,
                        "user",
                        vec![serde_json::json!({"type": "text", "text": content})],
                    );
                }
            }
        }
    }
    let messages = output
        .into_iter()
        .map(|(role, blocks)| serde_json::json!({"role": role, "content": blocks}))
        .collect();
    let system = (!system_parts.is_empty()).then(|| system_parts.join("\n\n"));
    (system, messages)
}

fn build_anthropic_tool_request_body(
    config: &LlmConfig,
    messages: &[ToolChatMessage],
    tools: &[serde_json::Value],
    generation: GenerationParams,
) -> serde_json::Value {
    let (system, messages) = anthropic_tool_messages(messages);
    let mut body = serde_json::json!({
        "model": config.model,
        "messages": messages,
        "temperature": generation.temperature,
        "top_p": generation.top_p,
    });
    body["max_tokens"] = serde_json::json!(if generation.max_tokens > 0 {
        generation.max_tokens
    } else {
        4096
    });
    apply_claude_sampling_policy(&config.model, &mut body);
    if let Some(system) = system {
        body["system"] = serde_json::Value::String(system);
    }
    let mapped = anthropic_tools(tools);
    if !mapped.is_empty() {
        body["tools"] = serde_json::Value::Array(mapped);
        body["tool_choice"] = serde_json::json!({"type": "auto"});
    }
    body
}

fn parse_anthropic_tool_chat_completion(json: &serde_json::Value) -> Result<ToolChatCompletion> {
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    if let Some(blocks) = json.get("content").and_then(serde_json::Value::as_array) {
        for block in blocks {
            match block.get("type").and_then(serde_json::Value::as_str) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(serde_json::Value::as_str) {
                        content.push_str(text);
                    }
                }
                Some("tool_use") => {
                    let id = block
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let name = block
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let input = block
                        .get("input")
                        .cloned()
                        .unwrap_or_else(|| serde_json::json!({}));
                    tool_calls.push(ToolCall {
                        id: id.to_string(),
                        kind: "function".to_string(),
                        function: ToolFunctionCall {
                            name: name.to_string(),
                            arguments: input.to_string(),
                        },
                    });
                }
                _ => {}
            }
        }
    }
    if tool_calls.is_empty()
        && json.get("stop_reason").and_then(serde_json::Value::as_str) == Some("max_tokens")
        && !content.is_empty()
    {
        content.push_str(if is_chinese_ratio(&content) {
            "······\n由于长度的原因，回答被截断了，要继续吗？"
        } else {
            "...\nFor the content length reason, it stopped, continue?"
        });
    }
    let usage = json.get("usage").and_then(|usage| {
        TokenUsage {
            prompt_tokens: usage
                .get("input_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
            completion_tokens: usage
                .get("output_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
            total_tokens: 0,
        }
        .normalized()
    });
    Ok(ToolChatCompletion {
        content,
        tool_calls,
        usage,
    })
}

/// Split the tool-calling conversation into Responses API input items: plain
/// messages, assistant `function_call` items and `function_call_output` results.
fn responses_tool_input(messages: &[ToolChatMessage]) -> (Option<String>, Vec<serde_json::Value>) {
    let mut instructions: Vec<String> = Vec::new();
    let mut input: Vec<serde_json::Value> = Vec::new();
    for message in messages {
        let role = message.role.trim().to_ascii_lowercase();
        let content = message
            .content
            .as_deref()
            .map(str::trim)
            .unwrap_or_default();
        match role.as_str() {
            "system" | "developer" => {
                if !content.is_empty() {
                    instructions.push(content.to_string());
                }
            }
            "assistant" => {
                if !content.is_empty() {
                    input.push(serde_json::json!({"role": "assistant", "content": content}));
                }
                for call in &message.tool_calls {
                    input.push(serde_json::json!({
                        "type": "function_call",
                        "call_id": call.id,
                        "name": call.function.name,
                        "arguments": call.function.arguments,
                    }));
                }
            }
            "tool" => {
                input.push(serde_json::json!({
                    "type": "function_call_output",
                    "call_id": message.tool_call_id.clone().unwrap_or_default(),
                    "output": content,
                }));
            }
            _ => {
                if !content.is_empty() {
                    input.push(serde_json::json!({"role": "user", "content": content}));
                }
            }
        }
    }
    let instructions = (!instructions.is_empty()).then(|| instructions.join("\n\n"));
    (instructions, input)
}

fn build_responses_tool_request_body(
    config: &LlmConfig,
    messages: &[ToolChatMessage],
    tools: &[serde_json::Value],
    generation: GenerationParams,
) -> serde_json::Value {
    let (instructions, input) = responses_tool_input(messages);
    let mut body = serde_json::json!({
        "model": config.model,
        "input": input,
        "temperature": generation.temperature,
        "top_p": generation.top_p,
    });
    if native_keeps_max_tokens(config) && generation.max_tokens > 0 {
        body["max_output_tokens"] = serde_json::json!(generation.max_tokens);
    }
    apply_responses_sampling_policy(&config.model, &mut body);
    if let Some(instructions) = instructions {
        body["instructions"] = serde_json::Value::String(instructions);
    }
    let mut mapped: Vec<serde_json::Value> = Vec::new();
    if is_deepseek_endpoint(&config.api_base) {
        if config.deepseek.web_search {
            mapped.push(serde_json::json!({"type": "deepseek_web_search"}));
        }
        if config.deepseek.read_url {
            mapped.push(serde_json::json!({"type": "deepseek_read_url"}));
        }
    }
    for tool in tools {
        let function = tool.get("function").unwrap_or(tool);
        let Some(name) = function.get("name").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let mut mapped_tool = serde_json::json!({"type": "function", "name": name});
        if let Some(description) = function
            .get("description")
            .and_then(serde_json::Value::as_str)
            && !description.is_empty()
        {
            mapped_tool["description"] = serde_json::Value::String(description.to_string());
        }
        if let Some(parameters) = function.get("parameters").filter(|value| value.is_object()) {
            mapped_tool["parameters"] = parameters.clone();
        }
        mapped.push(mapped_tool);
    }
    if !mapped.is_empty() {
        body["tools"] = serde_json::Value::Array(mapped);
        body["tool_choice"] = serde_json::Value::String("auto".into());
    }
    body
}

fn parse_responses_tool_chat_completion(json: &serde_json::Value) -> Result<ToolChatCompletion> {
    let mut content = String::new();
    let mut tool_calls = Vec::new();
    if let Some(output) = json.get("output").and_then(serde_json::Value::as_array) {
        for item in output {
            match item.get("type").and_then(serde_json::Value::as_str) {
                Some("message") => {
                    if let Some(parts) = item.get("content").and_then(serde_json::Value::as_array) {
                        for part in parts {
                            if matches!(
                                part.get("type").and_then(serde_json::Value::as_str),
                                Some("output_text" | "text")
                            ) && let Some(text) =
                                part.get("text").and_then(serde_json::Value::as_str)
                            {
                                content.push_str(text);
                            }
                        }
                    }
                }
                Some("function_call") => {
                    let call_id = item
                        .get("call_id")
                        .and_then(serde_json::Value::as_str)
                        .or_else(|| item.get("id").and_then(serde_json::Value::as_str))
                        .unwrap_or_default();
                    let name = item
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let arguments = item
                        .get("arguments")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("{}");
                    tool_calls.push(ToolCall {
                        id: call_id.to_string(),
                        kind: "function".to_string(),
                        function: ToolFunctionCall {
                            name: name.to_string(),
                            arguments: arguments.to_string(),
                        },
                    });
                }
                _ => {}
            }
        }
    }
    if content.is_empty()
        && let Some(text) = json.get("output_text").and_then(serde_json::Value::as_str)
    {
        content = text.to_string();
    }
    if tool_calls.is_empty() && responses_is_incomplete(json) {
        append_truncation_notice(&mut content);
    }
    let usage = json.get("usage").and_then(|usage| {
        TokenUsage {
            prompt_tokens: usage
                .get("input_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
            completion_tokens: usage
                .get("output_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
            total_tokens: usage
                .get("total_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
        }
        .normalized()
    });
    Ok(ToolChatCompletion {
        content,
        tool_calls,
        usage,
    })
}

/// LLM client for OpenAI-compatible APIs.
#[derive(Clone)]
pub struct LlmClient {
    config: LlmConfig,
    client: reqwest::Client,
}

pub(crate) async fn wait_replicate_prediction(
    client: &reqwest::Client,
    base: &str,
    api_key: &str,
    mut prediction: serde_json::Value,
) -> Result<serde_json::Value> {
    for _ in 0..1200 {
        match prediction
            .get("status")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
        {
            "succeeded" => return Ok(prediction),
            "failed" | "canceled" => {
                let status = prediction
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("failed");
                let message = prediction
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("prediction did not succeed");
                anyhow::bail!("Replicate prediction {status}: {message}. {REPLICATE_GUIDANCE}");
            }
            _ => {}
        }
        let url = prediction
            .pointer("/urls/get")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                prediction
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .map(|id| format!("{base}/predictions/{id}"))
            })
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Replicate prediction has no id or polling URL. {REPLICATE_GUIDANCE}"
                )
            })?;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let mut request = client.get(&url);
        if !api_key.is_empty() {
            request = request.bearer_auth(api_key);
        }
        let response = request.send().await.map_err(|error| {
            anyhow::anyhow!(
                "Replicate polling request failed: {}. {REPLICATE_GUIDANCE}",
                error.without_url()
            )
        })?;
        let status_code = response.status();
        if !status_code.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(replicate_error_message(status_code, &text));
        }
        prediction = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Replicate API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!("Replicate polling response failed: {error}. {REPLICATE_GUIDANCE}")
        })?;
    }
    anyhow::bail!("Replicate prediction did not finish within 10 minutes. {REPLICATE_GUIDANCE}")
}

#[derive(Debug, Clone, Copy)]
struct LlmRetrySettings {
    max_retries: usize,
    base_delay: f64,
}

fn parse_llm_retry_settings(
    max_retries_env: Option<&str>,
    base_delay_env: Option<&str>,
) -> Result<LlmRetrySettings> {
    let max_retries = match max_retries_env.map(str::trim).filter(|value| !value.is_empty()) {
        None => 5,
        Some(value) => value.parse::<usize>().map_err(|error| {
            anyhow::anyhow!(
                "Invalid LLM_MAX_RETRIES {value:?}: {error}. Expected a non-negative integer (default 5)."
            )
        })?,
    };
    let base_delay = match base_delay_env
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        None => 2.0,
        Some(value) => {
            let parsed = value.parse::<f64>().map_err(|error| {
                anyhow::anyhow!(
                    "Invalid LLM_BASE_DELAY {value:?}: {error}. Expected a non-negative number of seconds (default 2.0)."
                )
            })?;
            if !parsed.is_finite() || parsed < 0.0 {
                anyhow::bail!(
                    "Invalid LLM_BASE_DELAY {value:?}: expected a finite non-negative number of seconds (default 2.0)."
                );
            }
            parsed
        }
    };
    Ok(LlmRetrySettings {
        max_retries,
        base_delay,
    })
}

fn llm_retry_settings() -> Result<LlmRetrySettings> {
    let max_retries = std::env::var("LLM_MAX_RETRIES").ok();
    let base_delay = std::env::var("LLM_BASE_DELAY").ok();
    parse_llm_retry_settings(max_retries.as_deref(), base_delay.as_deref())
}

/// RAGFlow retries only RATE_LIMIT (429) and SERVER_ERROR (5xx) responses.
fn llm_should_retry_status(status: reqwest::StatusCode) -> bool {
    status.as_u16() == 429 || status.is_server_error()
}

/// Upstream `LLMErrorCode` (`rag/llm/chat_model.py`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LlmErrorCode {
    QuotaExceeded,
    RateLimitExceeded,
    Authentication,
    InvalidRequest,
    ServerError,
    Timeout,
    ConnectionError,
    ContentFiltered,
    ModelError,
    MaxRetriesExceeded,
    Generic,
}

impl LlmErrorCode {
    fn as_str(self) -> &'static str {
        match self {
            Self::QuotaExceeded => "QUOTA_EXCEEDED",
            Self::RateLimitExceeded => "RATE_LIMIT_EXCEEDED",
            Self::Authentication => "AUTH_ERROR",
            Self::InvalidRequest => "INVALID_REQUEST",
            Self::ServerError => "SERVER_ERROR",
            Self::Timeout => "TIMEOUT",
            Self::ConnectionError => "CONNECTION_ERROR",
            Self::ContentFiltered => "CONTENT_FILTERED",
            Self::ModelError => "MODEL_ERROR",
            Self::MaxRetriesExceeded => "MAX_RETRIES_EXCEEDED",
            Self::Generic => "GENERIC_ERROR",
        }
    }

    fn is_retryable(self) -> bool {
        matches!(self, Self::RateLimitExceeded | Self::ServerError)
    }
}

const LLM_ERROR_PREFIX: &str = "**ERROR**";

/// Upstream `Base._classify_error`: ordered substring checks over the error
/// text. The first match wins; `max rounds` maps to `MODEL_ERROR` as upstream.
fn classify_llm_error(error: &str) -> LlmErrorCode {
    let error = error.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| error.contains(word));
    if has(&["quota", "capacity", "credit", "billing", "balance", "欠费"]) {
        return LlmErrorCode::QuotaExceeded;
    }
    if has(&[
        "rate limit",
        "429",
        "tpm limit",
        "too many requests",
        "requests per minute",
    ]) {
        return LlmErrorCode::RateLimitExceeded;
    }
    if has(&[
        "auth",
        "key",
        "apikey",
        "401",
        "forbidden",
        "permission",
    ]) {
        return LlmErrorCode::Authentication;
    }
    if has(&[
        "invalid",
        "bad request",
        "400",
        "format",
        "malformed",
        "parameter",
    ]) {
        return LlmErrorCode::InvalidRequest;
    }
    if has(&["server", "503", "502", "504", "500", "unavailable"]) {
        return LlmErrorCode::ServerError;
    }
    if has(&["timeout", "timed out"]) {
        return LlmErrorCode::Timeout;
    }
    if has(&["connect", "network", "unreachable", "dns"]) {
        return LlmErrorCode::ConnectionError;
    }
    if has(&[
        "filter",
        "content",
        "policy",
        "blocked",
        "safety",
        "inappropriate",
    ]) {
        return LlmErrorCode::ContentFiltered;
    }
    if has(&["model", "not found", "does not exist", "not available"]) {
        return LlmErrorCode::ModelError;
    }
    if has(&["max rounds"]) {
        return LlmErrorCode::ModelError;
    }
    LlmErrorCode::Generic
}

fn format_llm_error(code: LlmErrorCode, detail: &str) -> String {
    format!("{LLM_ERROR_PREFIX}: {} - {detail}", code.as_str())
}

/// Format a reqwest failure with its source chain so connection/DNS/TLS
/// failures carry the tokens upstream `_classify_error` matches on.
fn reqwest_error_detail(error: reqwest::Error) -> String {
    use std::error::Error as _;
    let mut causes: Vec<String> = Vec::new();
    let mut source = error.source();
    while let Some(cause) = source {
        let text = cause.to_string();
        if !text.is_empty() && !causes.iter().any(|existing| existing == &text) {
            causes.push(text);
        }
        source = cause.source();
    }
    let mut detail = error.without_url().to_string();
    for cause in causes {
        if !detail.contains(&cause) {
            detail.push_str(": ");
            detail.push_str(&cause);
        }
    }
    detail
}

fn is_nvidia_chat(provider: Option<&str>, api_base: &str) -> bool {
    provider
        .unwrap_or_default()
        .to_ascii_lowercase()
        .contains("nvidia")
        || api_base.to_ascii_lowercase().contains("nvidia")
}

/// Upstream `LiteLLMBase._exceptions_async` NVIDIA endpoint hint.
fn llm_error_detail(provider: Option<&str>, api_base: &str, model: &str, detail: &str) -> String {
    let lower = detail.to_ascii_lowercase();
    if is_nvidia_chat(provider, api_base)
        && lower.contains("function")
        && lower.contains("not found for account")
    {
        return format!(
            "NVIDIA hosted endpoint '{model}' is unavailable or deprecated; refresh the provider model list and select an active Free Endpoint. Original error: {detail}"
        );
    }
    detail.to_string()
}

enum LlmRetryDecision {
    Retry { code: LlmErrorCode },
    GiveUp(String),
}

/// Upstream `_exceptions_async`: classify the failure, retry only
/// `RATE_LIMIT_EXCEEDED` and `SERVER_ERROR`, and on the final attempt report
/// `MAX_RETRIES_EXCEEDED` behind the visible `**ERROR**` prefix.
fn decide_llm_retry(
    provider: Option<&str>,
    api_base: &str,
    model: &str,
    raw_detail: &str,
    attempt: usize,
    settings: LlmRetrySettings,
) -> LlmRetryDecision {
    let detail = llm_error_detail(provider, api_base, model, raw_detail);
    let classified = classify_llm_error(&detail);
    if attempt == settings.max_retries {
        let detail = if classified.is_retryable() && !detail.contains("attempts") {
            format!("{detail} (after {} attempts)", attempt + 1)
        } else {
            detail
        };
        return LlmRetryDecision::GiveUp(format_llm_error(
            LlmErrorCode::MaxRetriesExceeded,
            &detail,
        ));
    }
    if classified.is_retryable() {
        return LlmRetryDecision::Retry { code: classified };
    }
    LlmRetryDecision::GiveUp(format_llm_error(classified, &detail))
}

async fn sleep_llm_retry(settings: LlmRetrySettings, code: LlmErrorCode, attempt: usize) {
    use rand::Rng;
    let delay = settings.base_delay * rand::rng().random_range(10.0..150.0);
    tracing::warn!(
        "Error: {}. Retrying in {delay:.2} seconds... (Attempt {}/{})",
        code.as_str(),
        attempt + 1,
        settings.max_retries
    );
    if delay > 0.0 {
        tokio::time::sleep(std::time::Duration::from_secs_f64(delay)).await;
    }
}

impl LlmClient {
    /// Create a new LLM client.
    ///
    /// The HTTP budget follows the endpoint: a local OpenAI-API-Compatible model
    /// (loopback / LAN / single-label host names) gets no total timeout because slow
    /// local GPUs are normal, while remote providers keep RAYRAG_MODEL_TIMEOUT
    /// instead of the two-hour command budget.
    pub fn new(config: LlmConfig) -> Self {
        let mut config = config;
        // DeepSeek's application-API switches are process-wide environment
        // settings, like the rest of the OpenAI-compatible endpoint config.
        // Only fill them in when the caller did not set them explicitly.
        if is_deepseek_endpoint(&config.api_base) && config.deepseek == DeepSeekOptions::default() {
            config.deepseek = DeepSeekOptions::from_env();
        }
        // Upstream VolcEngineChat accepts a JSON key carrying ark_api_key plus
        // ep_id/endpoint_id; the endpoint id becomes the wire model name.
        let provider_lower = config
            .provider
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let base_lower = config.api_base.to_ascii_lowercase();
        if provider_lower.contains("volcengine")
            || provider_lower.contains("volc")
            || base_lower.contains("volces.com")
            || base_lower.contains("volcengine")
        {
            if let Ok(serde_json::Value::Object(object)) =
                serde_json::from_str::<serde_json::Value>(config.api_key.trim())
            {
                if let Some(ark) = object
                    .get("ark_api_key")
                    .and_then(serde_json::Value::as_str)
                {
                    config.api_key = ark.to_string();
                }
                let ep = object
                    .get("ep_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                let endpoint = object
                    .get("endpoint_id")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                if !ep.is_empty() || !endpoint.is_empty() {
                    config.model = format!("{ep}{endpoint}");
                }
            }
        }
        config.model = crate::model_meta::normalize_chat_model_name(
            config.provider.as_deref(),
            &config.api_base,
            &config.model,
        );
        config.api_base = normalize_chat_api_base(
            config.provider.as_deref(),
            &config.model,
            &config.api_base,
        );
        if is_replicate_endpoint(&config.api_base, config.provider.as_deref()) {
            config.api_key = normalize_replicate_key(&config.api_key);
        }
        let client = crate::common::cmd_timeout::model_client_for(&config.api_base);
        Self { config, client }
    }

    fn chat_protocol(&self) -> ChatProtocol {
        if is_local_llm_endpoint(self.config.provider.as_deref(), &self.config.api_base) {
            ChatProtocol::LocalLlm
        } else if is_baiduyiyan_chat(
            self.config.provider.as_deref(),
            &self.config.api_base,
            &self.config.api_key,
        ) {
            ChatProtocol::BaiduYiyan
        } else if is_replicate_endpoint(&self.config.api_base, self.config.provider.as_deref()) {
            ChatProtocol::Replicate
        } else if is_bedrock_chat_endpoint(&self.config.api_base, &self.config.api_key) {
            ChatProtocol::Bedrock
        } else if is_vertex_chat_endpoint(
            self.config.provider.as_deref(),
            &self.config.api_base,
            &self.config.api_key,
        ) {
            ChatProtocol::Vertex
        } else if is_responses_endpoint(&self.config.api_base) {
            ChatProtocol::Responses
        } else if is_anthropic_endpoint(&self.config.api_base)
            || self
                .config
                .provider
                .as_deref()
                .is_some_and(|provider| provider.trim().eq_ignore_ascii_case("anthropic"))
        {
            ChatProtocol::Anthropic
        } else {
            ChatProtocol::OpenAi
        }
    }

    /// LocalLLM (Jina gRPC) transport: one unary-request/server-streaming
    /// `stream_doc` RPC. `on_text` receives each `Generation.text` document;
    /// the RPC is only considered successful after a clean `grpc-status: 0`
    /// and a clean Jina status in every response header.
    async fn local_llm_stream_doc<G: FnMut(&str) + ?Sized>(
        &self,
        endpoint: &str,
        messages: &[ChatMessage],
        generation: GenerationParams,
        on_text: &mut G,
    ) -> Result<()> {
        use axum::body::Bytes;
        use axum::http::Request;

        let authority = local_llm_grpc_authority(&self.config.api_base)?;
        let document = local_llm_prompt_document(messages, generation);
        let message = local_llm_request_message(endpoint, &document);
        let frame = local_llm_grpc_frame(&message)?;
        let uri = format!("http://{authority}{LOCAL_LLM_GRPC_PATH}");
        let request = Request::builder()
            .method("POST")
            .uri(uri.as_str())
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .header("user-agent", "rayrag-local-llm-grpc/1.0")
            .body(())
            .map_err(|error| anyhow::anyhow!("LocalLLM gRPC request failed: {error}"))?;
        let tcp = tokio::time::timeout(
            LOCAL_LLM_CONNECT_TIMEOUT,
            tokio::net::TcpStream::connect(authority.as_str()),
        )
        .await
        .map_err(|_| anyhow::anyhow!("LocalLLM gRPC connect to {authority} timed out"))?
        .map_err(|error| {
            anyhow::anyhow!("LocalLLM gRPC connect to {authority} failed: {error}")
        })?;
        let _ = tcp.set_nodelay(true);
        let (mut send_request, connection) = h2::client::handshake(tcp)
            .await
            .map_err(|error| {
                anyhow::anyhow!("LocalLLM gRPC handshake with {authority} failed: {error}")
            })?;
        let connection_authority = authority.clone();
        let connection_task = tokio::spawn(async move {
            if let Err(error) = connection.await {
                tracing::debug!(
                    "LocalLLM gRPC connection to {connection_authority} closed: {error}"
                );
            }
        });
        let outcome = async {
            let (response_future, mut send_stream) = send_request
                .send_request(request, false)
                .map_err(|error| anyhow::anyhow!("LocalLLM gRPC request failed: {error}"))?;
            send_stream.reserve_capacity(frame.len());
            send_stream
                .send_data(Bytes::from(frame), true)
                .map_err(|error| anyhow::anyhow!("LocalLLM gRPC request send failed: {error}"))?;
            let response = response_future
                .await
                .map_err(|error| anyhow::anyhow!("LocalLLM gRPC request failed: {error}"))?;
            let status = response.status();
            if status != axum::http::StatusCode::OK {
                anyhow::bail!("LocalLLM gRPC request returned HTTP status {status}");
            }
            let mut grpc_status = response
                .headers()
                .get("grpc-status")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let mut grpc_message = response
                .headers()
                .get("grpc-message")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let mut body = response.into_body();
            let mut buffer: Vec<u8> = Vec::new();
            loop {
                while let Some(chunk) = body.data().await {
                    let chunk = chunk.map_err(|error| {
                        anyhow::anyhow!("LocalLLM gRPC stream failed: {error}")
                    })?;
                    let chunk_len = chunk.len();
                    if let Err(error) = body.flow_control().release_capacity(chunk_len) {
                        tracing::debug!("LocalLLM gRPC flow-control release failed: {error}");
                    }
                    buffer.extend_from_slice(&chunk);
                    while let Some(message) = local_llm_take_grpc_message(&mut buffer)? {
                        let text = local_llm_parse_response(&message)?;
                        on_text(&text);
                    }
                }
                if let Some(trailers) = body.trailers().await.map_err(|error| {
                    anyhow::anyhow!("LocalLLM gRPC trailers failed: {error}")
                })? {
                    if let Some(value) = trailers.get("grpc-status") {
                        grpc_status = Some(value.to_str().unwrap_or_default().to_string());
                    }
                    if let Some(value) = trailers.get("grpc-message") {
                        grpc_message = Some(value.to_str().unwrap_or_default().to_string());
                    }
                }
                break;
            }
            if !buffer.is_empty() {
                anyhow::bail!("LocalLLM gRPC stream ended with a truncated message frame");
            }
            match grpc_status.as_deref() {
                Some("0") => Ok(()),
                Some(status) => Err(local_llm_grpc_status_error(status, grpc_message.as_deref())),
                None => anyhow::bail!(
                    "LocalLLM gRPC stream ended without a grpc-status trailer"
                ),
            }
        }
        .await;
        connection_task.abort();
        outcome
    }

    async fn local_llm_chat_completion(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
    ) -> Result<ChatCompletion> {
        let mut answer: Option<String> = None;
        self.local_llm_stream_doc("/chat", messages, generation, &mut |text: &str| {
            if answer.is_none() {
                answer = Some(text.to_string());
            }
        })
        .await?;
        let content = answer.ok_or_else(|| {
            anyhow::anyhow!("LocalLLM /chat returned no Generation response")
        })?;
        // Upstream `LocalLLM.chat` reports a locally counted token total, not
        // provider usage; RayRAG leaves usage unset instead of guessing.
        Ok(ChatCompletion {
            content,
            usage: None,
        })
    }

    async fn local_llm_chat_stream<F: FnMut(&str) + ?Sized>(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
        on_chunk: &mut F,
    ) -> Result<String> {
        let mut full = String::new();
        self.local_llm_stream_doc("/stream", messages, generation, &mut |text: &str| {
            if text.is_empty() {
                return;
            }
            // `jina_server.py` decodes the generated prefix on every token, so
            // each Generation is cumulative. Emit only the new suffix; a server
            // that sends true deltas is also accepted by appending the chunk.
            let delta = match text.strip_prefix(full.as_str()) {
                Some(rest) => rest,
                None => text,
            };
            if delta.is_empty() {
                return;
            }
            full.push_str(delta);
            on_chunk(delta);
        })
        .await?;
        Ok(full)
    }

    async fn bedrock_post(
        &self,
        body: &serde_json::Value,
        stream: bool,
    ) -> Result<reqwest::Response> {
        let (region, auth) = resolve_bedrock_chat_auth(&self.config.api_key).await?;
        let url = bedrock_converse_url(&self.config, &region, stream);
        let payload = serde_json::to_vec(body)?;
        send_bedrock_request(&self.client, &url, &region, &auth, &payload).await
    }

    fn bedrock_error(status: reqwest::StatusCode, raw: &str) -> anyhow::Error {
        bedrock_http_error(status, raw)
    }

    async fn replicate_create_prediction(
        &self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let base = self.config.api_base.trim().trim_end_matches('/');
        let (url, version) = replicate_predictions_endpoint(base, &self.config.model);
        let mut body = serde_json::json!({"input": input});
        if let Some(version) = version {
            body["version"] = serde_json::Value::String(version);
        }
        let mut request = self.client.post(&url).json(&body);
        if !self.config.api_key.trim().is_empty() {
            request = request.bearer_auth(self.config.api_key.trim());
        }
        let response = request.send().await.map_err(|error| {
            anyhow::anyhow!(
                "Replicate request failed: {}. {REPLICATE_GUIDANCE}",
                error.without_url()
            )
        })?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(replicate_error_message(status, &text));
        }
        crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Replicate API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!("Replicate API response failed: {error}. {REPLICATE_GUIDANCE}")
        })
    }

    async fn replicate_wait_prediction(
        &self,
        prediction: serde_json::Value,
    ) -> Result<serde_json::Value> {
        wait_replicate_prediction(
            &self.client,
            self.config.api_base.trim().trim_end_matches('/'),
            self.config.api_key.trim(),
            prediction,
        )
        .await
    }

    async fn replicate_chat_completion(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
    ) -> Result<ChatCompletion> {
        let input = build_replicate_input(messages, generation, false);
        let prediction = self.replicate_create_prediction(&input).await?;
        let prediction = self.replicate_wait_prediction(prediction).await?;
        let content = replicate_output_text(&prediction)?;
        if content.is_empty() {
            anyhow::bail!("Replicate prediction returned empty output. {REPLICATE_GUIDANCE}");
        }
        Ok(ChatCompletion {
            content,
            usage: None,
        })
    }

    async fn replicate_chat_stream<F: FnMut(&str) + ?Sized>(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
        on_chunk: &mut F,
    ) -> Result<String> {
        use futures_util::StreamExt;
        let input = build_replicate_input(messages, generation, true);
        let prediction = self.replicate_create_prediction(&input).await?;
        if prediction.get("status").and_then(serde_json::Value::as_str) == Some("succeeded") {
            let text = replicate_output_text(&prediction)?;
            if !text.is_empty() {
                on_chunk(&text);
            }
            return Ok(text);
        }
        let stream_url = prediction
            .pointer("/urls/stream")
            .and_then(serde_json::Value::as_str)
            .filter(|url| !url.is_empty())
            .map(str::to_string);
        let Some(stream_url) = stream_url else {
            let prediction = self.replicate_wait_prediction(prediction).await?;
            let text = replicate_output_text(&prediction)?;
            if !text.is_empty() {
                on_chunk(&text);
            }
            return Ok(text);
        };
        let mut request = self
            .client
            .get(&stream_url)
            .header("Accept", "text/event-stream");
        if !self.config.api_key.trim().is_empty() {
            request = request.bearer_auth(self.config.api_key.trim());
        }
        let response = request.send().await.map_err(|error| {
            anyhow::anyhow!(
                "Replicate stream request failed: {}. {REPLICATE_GUIDANCE}",
                error.without_url()
            )
        })?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            anyhow::bail!("Replicate stream error ({status}): {text}. {REPLICATE_GUIDANCE}");
        }
        let mut full = String::new();
        let mut buffer = String::new();
        let mut event_name = String::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(newline) = buffer.find('\n') {
                let line: String = buffer.drain(..=newline).collect();
                let line = line.trim_end_matches(['\r', '\n']).trim();
                if let Some(event) = line.strip_prefix("event:") {
                    event_name = event.trim().to_string();
                    continue;
                }
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data.is_empty() {
                    continue;
                }
                let value = serde_json::from_str::<serde_json::Value>(data)
                    .unwrap_or_else(|_| serde_json::Value::String(data.to_string()));
                match event_name.as_str() {
                    "error" => {
                        let message = value
                            .get("detail")
                            .and_then(serde_json::Value::as_str)
                            .or_else(|| value.get("error").and_then(serde_json::Value::as_str))
                            .or_else(|| value.as_str())
                            .unwrap_or("stream error");
                        anyhow::bail!("Replicate stream error: {message}. {REPLICATE_GUIDANCE}");
                    }
                    "done" => {}
                    _ => {
                        if let Some(text) = value.as_str() {
                            if !text.is_empty() {
                                full.push_str(text);
                                on_chunk(text);
                            }
                        } else if let Some(text) =
                            value.get("output").and_then(serde_json::Value::as_str)
                        {
                            if !text.is_empty() && !full.ends_with(text) {
                                full.push_str(text);
                                on_chunk(text);
                            }
                        }
                    }
                }
                event_name.clear();
            }
        }
        if full.is_empty() {
            let prediction = self.replicate_wait_prediction(prediction).await?;
            let text = replicate_output_text(&prediction)?;
            if !text.is_empty() {
                on_chunk(&text);
            }
            return Ok(text);
        }
        Ok(full)
    }

    async fn replicate_tool_completion(
        &self,
        _messages: &[ToolChatMessage],
        _tools: &[serde_json::Value],
        _generation: GenerationParams,
    ) -> Result<ToolChatCompletion> {
        anyhow::bail!(
            "Replicate chat models do not support native tool calling. Use an OpenAI-compatible, Anthropic, OpenAI Responses or AWS Bedrock provider for tools. {REPLICATE_GUIDANCE}"
        )
    }

    async fn bedrock_chat_completion(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
    ) -> Result<ChatCompletion> {
        let mut body = build_bedrock_converse_body(messages, generation);
        apply_claude_sampling_policy(&self.config.model, &mut body);
        let response = self.bedrock_post(&body, false).await?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(Self::bedrock_error(status, &text));
        }
        let json: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Bedrock API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!("Bedrock API response failed: {error}. {BEDROCK_GUIDANCE}")
        })?;
        parse_bedrock_converse(&json)
    }

    async fn bedrock_chat_stream<F: FnMut(&str) + ?Sized>(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
        on_chunk: &mut F,
    ) -> Result<String> {
        use futures_util::StreamExt;
        let mut body = build_bedrock_converse_body(messages, generation);
        apply_claude_sampling_policy(&self.config.model, &mut body);
        let response = self.bedrock_post(&body, true).await?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(Self::bedrock_error(status, &text));
        }
        let mut full = String::new();
        let mut stop_reason: Option<String> = None;
        let mut buffer: Vec<u8> = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            buffer.extend_from_slice(&chunk);
            while let Some(payload) = next_bedrock_event(&mut buffer)? {
                if let Some(delta) = payload
                    .pointer("/contentBlockDelta/delta/text")
                    .and_then(serde_json::Value::as_str)
                {
                    full.push_str(delta);
                    on_chunk(delta);
                }
                if let Some(reason) = payload
                    .pointer("/messageStop/stopReason")
                    .and_then(serde_json::Value::as_str)
                {
                    stop_reason = Some(reason.to_string());
                }
            }
        }
        if stop_reason.as_deref() == Some("max_tokens") && !full.is_empty() {
            let notice = if is_chinese_ratio(&full) {
                LENGTH_NOTIFICATION_CN
            } else {
                LENGTH_NOTIFICATION_EN
            };
            full.push_str(notice);
            on_chunk(notice);
        }
        if full.is_empty() {
            anyhow::bail!("Bedrock stream returned no text");
        }
        Ok(full)
    }

    async fn bedrock_tool_completion(
        &self,
        messages: &[ToolChatMessage],
        tools: &[serde_json::Value],
        generation: GenerationParams,
    ) -> Result<ToolChatCompletion> {
        let mut body = build_bedrock_tool_request_body(messages, tools, generation);
        apply_claude_sampling_policy(&self.config.model, &mut body);
        let response = self.bedrock_post(&body, false).await?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(Self::bedrock_error(status, &text));
        }
        let json: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Bedrock API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!("Bedrock API response failed: {error}. {BEDROCK_GUIDANCE}")
        })?;
        parse_bedrock_tool_chat_completion(&json)
    }

    fn baidu_chat_request_body(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
        stream: bool,
    ) -> Result<serde_json::Value> {
        let mut system = String::new();
        let mut chat_messages = Vec::new();
        for message in messages {
            let role = message.role.trim().to_ascii_lowercase();
            if role == "system" {
                if system.is_empty() {
                    system = message.content.clone();
                }
                continue;
            }
            chat_messages.push(serde_json::json!({
                "role": role,
                "content": message.content,
            }));
        }
        let mut body = serde_json::json!({
            "messages": chat_messages,
            "temperature": generation.temperature,
            "top_p": generation.top_p,
            "penalty_score": ((generation.presence_penalty + generation.frequency_penalty) / 2.0) + 1.0,
        });
        if !system.is_empty() {
            body["system"] = serde_json::Value::String(system);
        }
        if stream {
            body["stream"] = serde_json::Value::Bool(true);
        }
        Ok(body)
    }

    fn baidu_chat_credentials(api_key: &str) -> Result<(Option<(String, String)>, Option<String>)> {
        let trimmed = api_key.trim();
        if trimmed.is_empty() {
            anyhow::bail!("BaiduYiyan chat requires a key. {BAIDU_CHAT_GUIDANCE}");
        }
        if let Ok(serde_json::Value::Object(object)) =
            serde_json::from_str::<serde_json::Value>(trimmed)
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
                    "BaiduYiyan chat key JSON must contain non-empty yiyan_ak and yiyan_sk. {BAIDU_CHAT_GUIDANCE}"
                );
            }
            return Ok((Some((ak, sk)), None));
        }
        if let Ok(serde_json::Value::String(token)) =
            serde_json::from_str::<serde_json::Value>(trimmed)
        {
            if !token.trim().is_empty() {
                return Ok((None, Some(token)));
            }
            anyhow::bail!("BaiduYiyan chat requires a non-empty key. {BAIDU_CHAT_GUIDANCE}");
        }
        Ok((None, Some(trimmed.to_string())))
    }

    async fn baidu_chat_access_token(&self, root: &str) -> Result<String> {
        let (pairs, plain) = Self::baidu_chat_credentials(&self.config.api_key)?;
        if let Some(token) = plain {
            return Ok(token);
        }
        let Some((ak, sk)) = pairs else {
            anyhow::bail!("BaiduYiyan chat requires credentials. {BAIDU_CHAT_GUIDANCE}");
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
                    "BaiduYiyan chat OAuth token request failed: {}. {BAIDU_CHAT_GUIDANCE}",
                    error.without_url()
                )
            })?;
        let status = response.status();
        let body: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "BaiduYiyan chat OAuth token",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "BaiduYiyan chat OAuth response could not be read as JSON: {error}. {BAIDU_CHAT_GUIDANCE}"
            )
        })?;
        if !status.is_success() {
            anyhow::bail!(
                "BaiduYiyan chat OAuth token request returned HTTP {status}. {BAIDU_CHAT_GUIDANCE}"
            );
        }
        if let Some(error) = body.get("error").and_then(serde_json::Value::as_str) {
            let description = body
                .get("error_description")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            anyhow::bail!(
                "BaiduYiyan chat OAuth token request failed: {error} {description}. {BAIDU_CHAT_GUIDANCE}"
            );
        }
        body.get("access_token")
            .and_then(serde_json::Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "BaiduYiyan chat OAuth response is missing access_token. {BAIDU_CHAT_GUIDANCE}"
                )
            })
    }

    fn baidu_chat_api_error(status: reqwest::StatusCode, body: &serde_json::Value) -> Option<String> {
        let api_error = body
            .get("error_code")
            .and_then(serde_json::Value::as_i64)
            .filter(|code| *code != 0);
        if api_error.is_none() && status.is_success() {
            return None;
        }
        let message = body
            .get("error_msg")
            .and_then(serde_json::Value::as_str)
            .or_else(|| body.get("message").and_then(serde_json::Value::as_str))
            .unwrap_or("unknown error");
        let code = api_error
            .map(|value| value.to_string())
            .unwrap_or_else(|| "none".into());
        Some(format!(
            "BaiduYiyan chat API error (HTTP {status}, error_code {code}): {message}. {BAIDU_CHAT_GUIDANCE}"
        ))
    }

    /// BaiduYiyan native chat completion via WenxinWorkshop (upstream
    /// `BaiduYiyanChat` using the qianfan SDK): AK/SK OAuth token or plain
    /// access token, POST `/rpc/2.0/ai_custom/v1/wenxinworkshop/chat/{model}`.
    async fn baidu_chat_completion(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
    ) -> Result<ChatCompletion> {
        let root = baidu_chat_root(&self.config.api_base);
        let token = self.baidu_chat_access_token(&root).await?;
        let url = baidu_chat_url(&root, &self.config.model);
        let body = self.baidu_chat_request_body(messages, generation, false)?;
        let response = self
            .client
            .post(&url)
            .query(&[("access_token", token.as_str())])
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "BaiduYiyan chat request failed: {}. {BAIDU_CHAT_GUIDANCE}",
                    error.without_url()
                )
            })?;
        let status = response.status();
        let json: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "BaiduYiyan chat API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "BaiduYiyan chat response could not be read as JSON (HTTP {status}): {error}. {BAIDU_CHAT_GUIDANCE}"
            )
        })?;
        if let Some(error) = Self::baidu_chat_api_error(status, &json) {
            anyhow::bail!("{error}");
        }
        let content = json
            .get("result")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "BaiduYiyan chat response does not contain result. {BAIDU_CHAT_GUIDANCE}"
                )
            })?
            .to_string();
        Ok(ChatCompletion {
            content,
            usage: parse_token_usage(&json),
        })
    }

    async fn baidu_chat_stream<F: FnMut(&str) + ?Sized>(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
        on_chunk: &mut F,
    ) -> Result<String> {
        use futures_util::StreamExt;
        let root = baidu_chat_root(&self.config.api_base);
        let token = self.baidu_chat_access_token(&root).await?;
        let url = baidu_chat_url(&root, &self.config.model);
        let body = self.baidu_chat_request_body(messages, generation, true)?;
        let response = self
            .client
            .post(&url)
            .query(&[("access_token", token.as_str())])
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "BaiduYiyan chat stream request failed: {}. {BAIDU_CHAT_GUIDANCE}",
                    error.without_url()
                )
            })?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            anyhow::bail!(
                "BaiduYiyan chat stream error (HTTP {status}): {text}. {BAIDU_CHAT_GUIDANCE}"
            );
        }
        let mut full = String::new();
        let mut buffer = String::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(newline) = buffer.find('\n') {
                let line: String = buffer.drain(..=newline).collect();
                let line = line.trim();
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                let value = match serde_json::from_str::<serde_json::Value>(data) {
                    Ok(value) => value,
                    Err(error) => {
                        tracing::warn!(
                            %error,
                            frame = %data.chars().take(200).collect::<String>(),
                            "Skipping an unparsable BaiduYiyan stream frame"
                        );
                        continue;
                    }
                };
                if let Some(error) =
                    Self::baidu_chat_api_error(reqwest::StatusCode::OK, &value)
                {
                    anyhow::bail!("{error}");
                }
                if let Some(result) = value.get("result").and_then(serde_json::Value::as_str)
                    && !result.is_empty()
                {
                    full.push_str(result);
                    on_chunk(result);
                }
            }
        }
        Ok(full)
    }

    /// BaiduYiyan native function calling via WenxinWorkshop (qianfan
    /// `ChatCompletion.do(..., functions=...)`): AK/SK OAuth token or plain
    /// access token, POST `/rpc/2.0/ai_custom/v1/wenxinworkshop/chat/{model}`.
    /// The response carries `function_call: {name, arguments, thoughts}` plus
    /// `result`/`usage`; follow-up turns send the assistant `function_call` entry
    /// and a `function` message named after the called function, as ERNIE expects.
    async fn baidu_tool_completion(
        &self,
        messages: &[ToolChatMessage],
        tools: &[serde_json::Value],
        generation: GenerationParams,
    ) -> Result<ToolChatCompletion> {
        let root = baidu_chat_root(&self.config.api_base);
        let token = self.baidu_chat_access_token(&root).await?;
        let url = baidu_chat_url(&root, &self.config.model);
        let body = build_baidu_tool_request_body(messages, tools, generation);
        let response = self
            .client
            .post(&url)
            .query(&[("access_token", token.as_str())])
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "BaiduYiyan chat request failed: {}. {BAIDU_CHAT_GUIDANCE}",
                    error.without_url()
                )
            })?;
        let status = response.status();
        let json: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "BaiduYiyan chat API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "BaiduYiyan chat response could not be read as JSON (HTTP {status}): {error}. {BAIDU_CHAT_GUIDANCE}"
            )
        })?;
        if let Some(error) = Self::baidu_chat_api_error(status, &json) {
            anyhow::bail!("{error}");
        }
        parse_baidu_tool_chat_completion(&json)
    }

    async fn vertex_access_token(&self, key: &VertexChatKey) -> Result<String> {
        if let Some(service) = key.service_account.as_ref() {
            return self.vertex_service_account_access_token(service).await;
        }
        // Upstream `google.auth.default()` falls back to the GCE/GKE metadata
        // server when no service-account JSON is configured.
        self.vertex_metadata_access_token().await
    }

    async fn vertex_service_account_access_token(
        &self,
        service: &serde_json::Value,
    ) -> Result<String> {
        let email = service
            .get("client_email")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let token_uri = service
            .get("token_uri")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("https://oauth2.googleapis.com/token");
        let cache_key = format!("{email}|{token_uri}");
        if let Ok(cache) = vertex_token_cache().lock()
            && let Some(cached) = cache.get(&cache_key)
            && cached.expires_at > std::time::Instant::now()
        {
            return Ok(cached.token.clone());
        }
        let (assertion, token_uri) = vertex_service_account_jwt(service)?;
        let response = self
            .client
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
                    "Google Cloud token request failed: {}. {VERTEX_CHAT_GUIDANCE}",
                    reqwest_error_detail(error)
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
            anyhow::anyhow!(
                "Google Cloud token response failed: {error}. {VERTEX_CHAT_GUIDANCE}"
            )
        })?;
        if !status.is_success() {
            anyhow::bail!(
                "Google Cloud token endpoint returned {status}: {}. {VERTEX_CHAT_GUIDANCE}",
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(300)
                    .collect::<String>()
            );
        }
        let value: serde_json::Value = serde_json::from_slice(&body).map_err(|error| {
            anyhow::anyhow!(
                "Google Cloud token response is not valid JSON: {error}. {VERTEX_CHAT_GUIDANCE}"
            )
        })?;
        let token = value
            .get("access_token")
            .and_then(serde_json::Value::as_str)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Google Cloud token response is missing access_token. {VERTEX_CHAT_GUIDANCE}"
                )
            })?
            .to_string();
        let expires_in = value
            .get("expires_in")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(3600)
            .max(1);
        let ttl = expires_in.saturating_sub(60).max(1);
        if let Ok(mut cache) = vertex_token_cache().lock() {
            cache.insert(
                cache_key,
                CachedVertexToken {
                    token: token.clone(),
                    expires_at: std::time::Instant::now() + std::time::Duration::from_secs(ttl),
                },
            );
        }
        Ok(token)
    }

    async fn vertex_metadata_access_token(&self) -> Result<String> {
        let host = gce_metadata_host();
        self.vertex_metadata_access_token_for_host(&host).await
    }

    async fn vertex_metadata_access_token_for_host(&self, host: &str) -> Result<String> {
        let url = vertex_metadata_token_url(host);
        let cache_key = format!("gce-metadata|{host}");
        if let Ok(cache) = vertex_token_cache().lock()
            && let Some(cached) = cache.get(&cache_key)
            && cached.expires_at > std::time::Instant::now()
        {
            return Ok(cached.token.clone());
        }
        let response = self
            .client
            .get(&url)
            .header("Metadata-Flavor", "Google")
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Google Cloud Application Default Credentials are not available: the GCE metadata server could not be reached ({url}): {}. Provide google_service_account_key (base64 service account JSON), set GOOGLE_APPLICATION_CREDENTIALS to a service account file, or run with GCE/GKE metadata access. {VERTEX_CHAT_GUIDANCE}",
                    reqwest_error_detail(error)
                )
            })?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "Google Cloud metadata",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Google Cloud metadata token response failed: {error}. {VERTEX_CHAT_GUIDANCE}"
            )
        })?;
        if !status.is_success() {
            anyhow::bail!(
                "Google Cloud metadata token endpoint returned {status}: {}. {VERTEX_CHAT_GUIDANCE}",
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(300)
                    .collect::<String>()
            );
        }
        let value: serde_json::Value = serde_json::from_slice(&body).map_err(|error| {
            anyhow::anyhow!(
                "Google Cloud metadata token response is not valid JSON: {error}. {VERTEX_CHAT_GUIDANCE}"
            )
        })?;
        let token = value
            .get("access_token")
            .and_then(serde_json::Value::as_str)
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Google Cloud metadata token response is missing access_token. {VERTEX_CHAT_GUIDANCE}"
                )
            })?
            .to_string();
        let expires_in = value
            .get("expires_in")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(3600)
            .max(1);
        let ttl = expires_in.saturating_sub(60).max(1);
        if let Ok(mut cache) = vertex_token_cache().lock() {
            cache.insert(
                cache_key,
                CachedVertexToken {
                    token: token.clone(),
                    expires_at: std::time::Instant::now() + std::time::Duration::from_secs(ttl),
                },
            );
        }
        Ok(token)
    }

    async fn vertex_chat_completion(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
    ) -> Result<ChatCompletion> {
        if is_vertex_claude_model(&self.config.model) {
            return self
                .vertex_claude_chat_completion(messages, generation)
                .await;
        }
        let key = parse_vertex_chat_key(&self.config.api_key)?;
        let token = self.vertex_access_token(&key).await?;
        let body = build_vertex_chat_body(messages, generation)?;
        let url = vertex_chat_url(&self.config.api_base, &key, &self.config.model, false);
        let response = self
            .client
            .post(&url)
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Google Cloud Vertex AI request failed: {}. {VERTEX_CHAT_GUIDANCE}",
                    reqwest_error_detail(error)
                )
            })?;
        let status = response.status();
        let json: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Google Cloud Vertex AI",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Google Cloud Vertex AI response failed (HTTP {status}): {error}. {VERTEX_CHAT_GUIDANCE}"
            )
        })?;
        if !status.is_success() {
            let message = json
                .pointer("/error/message")
                .and_then(serde_json::Value::as_str)
                .or_else(|| json.get("message").and_then(serde_json::Value::as_str))
                .unwrap_or("Unknown error");
            anyhow::bail!(
                "Google Cloud Vertex AI error ({status}): {message}. {VERTEX_CHAT_GUIDANCE}"
            );
        }
        parse_vertex_chat_completion(&json)
    }

    async fn vertex_chat_stream<F: FnMut(&str) + ?Sized>(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
        on_chunk: &mut F,
    ) -> Result<String> {
        use futures_util::StreamExt;
        if is_vertex_claude_model(&self.config.model) {
            return self
                .vertex_claude_chat_stream(messages, generation, on_chunk)
                .await;
        }
        let key = parse_vertex_chat_key(&self.config.api_key)?;
        let token = self.vertex_access_token(&key).await?;
        let body = build_vertex_chat_body(messages, generation)?;
        let url = vertex_chat_url(&self.config.api_base, &key, &self.config.model, true);
        let response = self
            .client
            .post(&url)
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Google Cloud Vertex AI stream request failed: {}. {VERTEX_CHAT_GUIDANCE}",
                    reqwest_error_detail(error)
                )
            })?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            anyhow::bail!(
                "Google Cloud Vertex AI stream error ({status}): {text}. {VERTEX_CHAT_GUIDANCE}"
            );
        }
        let mut full = String::new();
        let mut buffer = String::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                anyhow::anyhow!(
                    "Google Cloud Vertex AI stream interrupted: {}. {VERTEX_CHAT_GUIDANCE}",
                    reqwest_error_detail(error)
                )
            })?;
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(newline) = buffer.find('\n') {
                let line: String = buffer.drain(..=newline).collect();
                let line = line.trim();
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                let value: serde_json::Value = serde_json::from_str(data).map_err(|error| {
                    anyhow::anyhow!(
                        "Google Cloud Vertex AI stream returned an invalid JSON frame: {error}. {VERTEX_CHAT_GUIDANCE}"
                    )
                })?;
                if let Some(message) = vertex_stream_error_message(&value) {
                    anyhow::bail!(
                        "Google Cloud Vertex AI stream error: {message}. {VERTEX_CHAT_GUIDANCE}"
                    );
                }
                if let Some(text) = vertex_response_text(&value)
                    && !text.is_empty()
                {
                    full.push_str(&text);
                    on_chunk(&text);
                }
            }
        }
        if full.is_empty() {
            anyhow::bail!(
                "Google Cloud Vertex AI stream returned no text. {VERTEX_CHAT_GUIDANCE}"
            );
        }
        Ok(full)
    }

    async fn vertex_claude_raw_predict(
        &self,
        url: &str,
        token: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let response = self
            .client
            .post(url)
            .bearer_auth(token)
            .json(body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Google Cloud Vertex AI Claude request failed: {}. {VERTEX_CHAT_GUIDANCE}",
                    reqwest_error_detail(error)
                )
            })?;
        let status = response.status();
        let json: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Google Cloud Vertex AI Claude",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Google Cloud Vertex AI Claude response failed (HTTP {status}): {error}. {VERTEX_CHAT_GUIDANCE}"
            )
        })?;
        if !status.is_success() {
            let message = json
                .pointer("/error/message")
                .and_then(serde_json::Value::as_str)
                .or_else(|| json.get("message").and_then(serde_json::Value::as_str))
                .or_else(|| json.get("error").and_then(serde_json::Value::as_str))
                .unwrap_or("Unknown error");
            anyhow::bail!(
                "Google Cloud Vertex AI Claude error ({status}): {message}. {VERTEX_CHAT_GUIDANCE}"
            );
        }
        Ok(json)
    }

    async fn vertex_claude_chat_completion(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
    ) -> Result<ChatCompletion> {
        let key = parse_vertex_chat_key(&self.config.api_key)?;
        let token = self.vertex_access_token(&key).await?;
        let body = vertex_claude_body(build_anthropic_request_body(
            &self.config,
            messages,
            generation,
            false,
        ));
        let url = vertex_claude_url(&self.config.api_base, &key, &self.config.model, false);
        let json = self.vertex_claude_raw_predict(&url, &token, &body).await?;
        parse_anthropic_chat_completion(&json)
    }

    async fn vertex_claude_chat_stream<F: FnMut(&str) + ?Sized>(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
        on_chunk: &mut F,
    ) -> Result<String> {
        let key = parse_vertex_chat_key(&self.config.api_key)?;
        let token = self.vertex_access_token(&key).await?;
        let body = vertex_claude_body(build_anthropic_request_body(
            &self.config,
            messages,
            generation,
            true,
        ));
        let url = vertex_claude_url(&self.config.api_base, &key, &self.config.model, true);
        let response = self
            .client
            .post(&url)
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Google Cloud Vertex AI Claude stream request failed: {}. {VERTEX_CHAT_GUIDANCE}",
                    reqwest_error_detail(error)
                )
            })?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            let message = serde_json::from_str::<serde_json::Value>(&text)
                .ok()
                .and_then(|json| {
                    json.pointer("/error/message")
                        .or_else(|| json.get("message"))
                        .or_else(|| json.get("error"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or(text);
            anyhow::bail!(
                "Google Cloud Vertex AI Claude stream error ({status}): {message}. {VERTEX_CHAT_GUIDANCE}"
            );
        }
        self.anthropic_stream_response(response, on_chunk).await
    }

    async fn vertex_tool_completion(
        &self,
        messages: &[ToolChatMessage],
        tools: &[serde_json::Value],
        generation: GenerationParams,
    ) -> Result<ToolChatCompletion> {
        if is_vertex_claude_model(&self.config.model) {
            return self
                .vertex_claude_tool_completion(messages, tools, generation)
                .await;
        }
        let key = parse_vertex_chat_key(&self.config.api_key)?;
        let token = self.vertex_access_token(&key).await?;
        let body = build_vertex_tool_body(messages, tools, generation, &self.config.model)?;
        let url = vertex_chat_url(&self.config.api_base, &key, &self.config.model, false);
        let response = self
            .client
            .post(&url)
            .bearer_auth(&token)
            .json(&body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!(
                    "Google Cloud Vertex AI request failed: {}. {VERTEX_CHAT_GUIDANCE}",
                    reqwest_error_detail(error)
                )
            })?;
        let status = response.status();
        let json: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Google Cloud Vertex AI",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "Google Cloud Vertex AI response failed (HTTP {status}): {error}. {VERTEX_CHAT_GUIDANCE}"
            )
        })?;
        if !status.is_success() {
            let message = json
                .pointer("/error/message")
                .and_then(serde_json::Value::as_str)
                .or_else(|| json.get("message").and_then(serde_json::Value::as_str))
                .unwrap_or("Unknown error");
            anyhow::bail!(
                "Google Cloud Vertex AI error ({status}): {message}. {VERTEX_CHAT_GUIDANCE}"
            );
        }
        parse_vertex_tool_chat_completion(&json)
    }

    async fn vertex_claude_tool_completion(
        &self,
        messages: &[ToolChatMessage],
        tools: &[serde_json::Value],
        generation: GenerationParams,
    ) -> Result<ToolChatCompletion> {
        let key = parse_vertex_chat_key(&self.config.api_key)?;
        let token = self.vertex_access_token(&key).await?;
        let body = vertex_claude_body(build_anthropic_tool_request_body(
            &self.config,
            messages,
            tools,
            generation,
        ));
        let url = vertex_claude_url(&self.config.api_base, &key, &self.config.model, false);
        let json = self.vertex_claude_raw_predict(&url, &token, &body).await?;
        parse_anthropic_tool_chat_completion(&json)
    }

    fn anthropic_request(&self, body: &serde_json::Value) -> reqwest::RequestBuilder {
        let mut request = self
            .client
            .post(anthropic_endpoint(&self.config.api_base))
            .header("anthropic-version", "2023-06-01")
            .json(body);
        if !self.config.api_key.is_empty() {
            request = request.header("x-api-key", &self.config.api_key);
        }
        request
    }

    async fn anthropic_chat_completion(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
    ) -> Result<ChatCompletion> {
        let body = build_anthropic_request_body(&self.config, messages, generation, false);
        let response = self
            .anthropic_request(&body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!("Anthropic API request failed: {}", error.without_url())
            })?;
        let status = response.status();
        let json: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Anthropic API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!("Anthropic API response failed (HTTP {status}): {error}")
        })?;
        if !status.is_success() {
            let message = json
                .pointer("/error/message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("Unknown error");
            anyhow::bail!("Anthropic API error ({status}): {message}");
        }
        parse_anthropic_chat_completion(&json)
    }

    async fn anthropic_chat_stream<F: FnMut(&str) + ?Sized>(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
        on_chunk: &mut F,
    ) -> Result<String> {
        let body = build_anthropic_request_body(&self.config, messages, generation, true);
        let response = self
            .anthropic_request(&body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!("Anthropic stream request failed: {}", error.without_url())
            })?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            anyhow::bail!("Anthropic stream error ({status}): {text}");
        }
        self.anthropic_stream_response(response, on_chunk).await
    }

    /// Consume Anthropic Messages SSE frames (`content_block_delta` text and
    /// `message_delta` stop reasons). Shared by the Anthropic provider and
    /// Vertex AI Claude `:streamRawPredict`.
    async fn anthropic_stream_response<F: FnMut(&str) + ?Sized>(
        &self,
        response: reqwest::Response,
        on_chunk: &mut F,
    ) -> Result<String> {
        use futures_util::StreamExt;
        let mut full = String::new();
        let mut stop_reason: Option<String> = None;
        let mut buffer = String::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(newline) = buffer.find('\n') {
                let line: String = buffer.drain(..=newline).collect();
                let line = line.trim();
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data.is_empty() {
                    continue;
                }
                let Ok(value) = serde_json::from_str::<serde_json::Value>(data) else {
                    continue;
                };
                if value["type"].as_str() == Some("error") {
                    let message = value
                        .pointer("/error/message")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("stream error");
                    anyhow::bail!("Anthropic stream error: {message}");
                }
                if value["type"].as_str() == Some("content_block_delta")
                    && let Some(delta) = value
                        .pointer("/delta/text")
                        .and_then(serde_json::Value::as_str)
                {
                    full.push_str(delta);
                    on_chunk(delta);
                }
                if value["type"].as_str() == Some("message_delta")
                    && let Some(reason) = value
                        .pointer("/delta/stop_reason")
                        .and_then(serde_json::Value::as_str)
                {
                    stop_reason = Some(reason.to_string());
                }
            }
        }
        if stop_reason.as_deref() == Some("max_tokens") && !full.is_empty() {
            let notice = if is_chinese_ratio(&full) {
                "······\n由于长度的原因，回答被截断了，要继续吗？"
            } else {
                "...\nFor the content length reason, it stopped, continue?"
            };
            full.push_str(notice);
            on_chunk(notice);
        }
        if full.is_empty() {
            anyhow::bail!("Anthropic stream returned no text");
        }
        Ok(full)
    }

    fn responses_request(&self, body: &serde_json::Value) -> reqwest::RequestBuilder {
        let mut request = self
            .client
            .post(responses_endpoint(&self.config.api_base))
            .json(body);
        let token = provider_bearer_token(
            self.config.provider.as_deref(),
            &self.config.api_base,
            &self.config.api_key,
        );
        if !token.is_empty() {
            request = request.bearer_auth(token);
        }
        request
    }

    async fn anthropic_tool_completion(
        &self,
        messages: &[ToolChatMessage],
        tools: &[serde_json::Value],
        tool_choice: Option<&serde_json::Value>,
        generation: GenerationParams,
    ) -> Result<ToolChatCompletion> {
        let mut body =
            build_anthropic_tool_request_body(&self.config, messages, tools, generation);
        apply_anthropic_tool_choice(&mut body, tools, tool_choice);
        let response = self
            .anthropic_request(&body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!("Anthropic API request failed: {}", error.without_url())
            })?;
        let status = response.status();
        let json: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Anthropic API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!("Anthropic API response failed (HTTP {status}): {error}")
        })?;
        if !status.is_success() {
            let message = json
                .pointer("/error/message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("Unknown error");
            anyhow::bail!("Anthropic API error ({status}): {message}");
        }
        parse_anthropic_tool_chat_completion(&json)
    }

    async fn responses_tool_completion(
        &self,
        messages: &[ToolChatMessage],
        tools: &[serde_json::Value],
        tool_choice: Option<&serde_json::Value>,
        generation: GenerationParams,
    ) -> Result<ToolChatCompletion> {
        let mut body =
            build_responses_tool_request_body(&self.config, messages, tools, generation);
        apply_responses_tool_choice(&mut body, tools, tool_choice);
        let response = self
            .responses_request(&body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!("Responses API request failed: {}", error.without_url())
            })?;
        let status = response.status();
        let json: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Responses API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!("Responses API response failed (HTTP {status}): {error}")
        })?;
        if !status.is_success() {
            let message = json
                .pointer("/error/message")
                .and_then(serde_json::Value::as_str)
                .or_else(|| json.get("message").and_then(serde_json::Value::as_str))
                .unwrap_or("Unknown error");
            anyhow::bail!("Responses API error ({status}): {message}");
        }
        parse_responses_tool_chat_completion(&json)
    }

    async fn responses_chat_completion(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
    ) -> Result<ChatCompletion> {
        let body = build_responses_request_body(&self.config, messages, generation, false);
        let response = self
            .responses_request(&body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!("Responses API request failed: {}", error.without_url())
            })?;
        let status = response.status();
        let json: serde_json::Value = crate::common::cmd_timeout::read_json_limited(
            response,
            crate::common::cmd_timeout::body_limit_bytes(),
            "Responses API",
        )
        .await
        .map_err(|error| {
            anyhow::anyhow!("Responses API response failed (HTTP {status}): {error}")
        })?;
        if !status.is_success() {
            let message = json
                .pointer("/error/message")
                .and_then(serde_json::Value::as_str)
                .or_else(|| json.get("message").and_then(serde_json::Value::as_str))
                .unwrap_or("Unknown error");
            anyhow::bail!("Responses API error ({status}): {message}");
        }
        parse_responses_chat_completion(&json)
    }

    async fn responses_chat_stream<F: FnMut(&str) + ?Sized>(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
        on_chunk: &mut F,
    ) -> Result<String> {
        use futures_util::StreamExt;
        let body = build_responses_request_body(&self.config, messages, generation, true);
        let response = self
            .responses_request(&body)
            .send()
            .await
            .map_err(|error| {
                anyhow::anyhow!("Responses stream request failed: {}", error.without_url())
            })?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            anyhow::bail!("Responses stream error ({status}): {text}");
        }
        let mut full = String::new();
        let mut buffer = String::new();
        let mut completed: Option<serde_json::Value> = None;
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(newline) = buffer.find('\n') {
                let line: String = buffer.drain(..=newline).collect();
                let line = line.trim();
                let Some(data) = line.strip_prefix("data:") else {
                    continue;
                };
                let data = data.trim();
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                let Ok(value) = serde_json::from_str::<serde_json::Value>(data) else {
                    continue;
                };
                if let Some(message) = response_failure_message(&value) {
                    anyhow::bail!("Responses API error: {message}");
                }
                if let Some(delta) = parse_responses_stream_text(&value) {
                    full.push_str(delta);
                    on_chunk(delta);
                }
                if matches!(
                    value.get("type").and_then(serde_json::Value::as_str),
                    Some("response.completed" | "response.incomplete")
                ) {
                    completed = value.get("response").cloned();
                }
            }
        }
        if let Some(completed) = &completed
            && responses_is_incomplete(completed)
            && !full.is_empty()
        {
            let notice = if is_chinese_ratio(&full) {
                LENGTH_NOTIFICATION_CN
            } else {
                LENGTH_NOTIFICATION_EN
            };
            full.push_str(notice);
            on_chunk(notice);
        }
        if full.is_empty()
            && let Some(completed) = completed
            && let Ok(parsed) = parse_responses_chat_completion(&completed)
            && parsed.content != "(empty response)"
        {
            full = parsed.content;
            on_chunk(&full);
        }
        if full.is_empty() {
            anyhow::bail!("Responses stream returned no text");
        }
        Ok(full)
    }

    /// Simple chat completion (single turn), preserving provider usage when present.
    pub async fn chat_completion(&self, messages: &[ChatMessage]) -> Result<ChatCompletion> {
        self.chat_completion_with_generation(messages, GenerationParamsPatch::default())
            .await
    }

    pub async fn chat_completion_with_generation(
        &self,
        messages: &[ChatMessage],
        patch: GenerationParamsPatch,
    ) -> Result<ChatCompletion> {
        let generation = self.config.generation.merged(patch);
        match self.chat_protocol() {
            ChatProtocol::Replicate => {
                return self.replicate_chat_completion(messages, generation).await;
            }
            ChatProtocol::Bedrock => {
                return self.bedrock_chat_completion(messages, generation).await;
            }
            ChatProtocol::Anthropic => {
                return self.anthropic_chat_completion(messages, generation).await;
            }
            ChatProtocol::Responses => {
                return self.responses_chat_completion(messages, generation).await;
            }
            ChatProtocol::BaiduYiyan => {
                return self.baidu_chat_completion(messages, generation).await;
            }
            ChatProtocol::Vertex => {
                return self.vertex_chat_completion(messages, generation).await;
            }
            ChatProtocol::LocalLlm => {
                return self.local_llm_chat_completion(messages, generation).await;
            }
            ChatProtocol::OpenAi => {}
        }
        // Upstream `Base._async_chat` routes QwQ models through the streaming
        // path with reasoning hidden, because their non-streaming responses
        // omit the answer.
        if self.config.model.to_ascii_lowercase().contains("qwq") {
            let mut final_ans = String::new();
            self.openai_chat_stream(messages, generation, false, &mut |delta| {
                if delta.starts_with("<think>") || delta.ends_with("</think>") {
                    return;
                }
                final_ans.push_str(delta);
            })
            .await?;
            let final_ans = final_ans.trim().to_string();
            let content = if final_ans.is_empty() {
                "**ERROR**: Empty response from reasoning model".to_string()
            } else {
                final_ans
            };
            return Ok(ChatCompletion {
                content,
                usage: None,
            });
        }
        let public_messages: Vec<_> = messages
            .iter()
            .map(|message| {
                serde_json::json!({
                    "role": message.role,
                    "content": message.content,
                })
            })
            .collect();
        if crate::mws::mws_endpoint_if_project(&self.config.api_base, "openai/v1").is_some() {
            validate_mws_chat_messages(&public_messages)?;
        }
        let body = build_chat_request_body(&self.config, public_messages, generation);

        let json = self.send_chat_request(&body).await?;
        let mut completion = parse_openai_chat_completion(&json)?;
        if is_minimax_chat(self.config.provider.as_deref(), &self.config.api_base) {
            completion.content = strip_minimax_control_tokens(&completion.content);
        }
        Ok(completion)
    }

    /// Run one tool-calling round: OpenAI-compatible, Anthropic Messages or the
    /// OpenAI Responses API depending on the configured base URL.
    ///
    /// Passing an empty tool list deliberately omits `tools` and `tool_choice`;
    /// Agent uses that shape for the fixed max-round fallback request while
    /// preserving prior assistant/tool messages.
    /// 流式聊天（OpenAI 兼容 stream=true）。逐块回调 `on_chunk`，返回完整文本。
    pub async fn chat_stream<F>(
        &self,
        messages: &[ChatMessage],
        patch: crate::generation_params::GenerationParamsPatch,
        on_chunk: F,
    ) -> Result<String>
    where
        F: FnMut(&str),
    {
        let mut on_chunk = on_chunk;
        self.chat_stream_impl(messages, patch, &mut on_chunk).await
    }

    /// Non-generic SSE loop shared by [`Self::chat_stream`] and the
    /// [`ChatModel`] trait implementation (which receives a boxed closure).
    async fn chat_stream_impl<F: FnMut(&str) + ?Sized>(
        &self,
        messages: &[ChatMessage],
        patch: crate::generation_params::GenerationParamsPatch,
        on_chunk: &mut F,
    ) -> Result<String> {
        let generation = self.config.generation.merged(patch);
        match self.chat_protocol() {
            ChatProtocol::Replicate => {
                return self
                    .replicate_chat_stream(messages, generation, on_chunk)
                    .await;
            }
            ChatProtocol::Bedrock => {
                return self
                    .bedrock_chat_stream(messages, generation, on_chunk)
                    .await;
            }
            ChatProtocol::Anthropic => {
                return self
                    .anthropic_chat_stream(messages, generation, on_chunk)
                    .await;
            }
            ChatProtocol::Responses => {
                return self
                    .responses_chat_stream(messages, generation, on_chunk)
                    .await;
            }
            ChatProtocol::BaiduYiyan => {
                return self
                    .baidu_chat_stream(messages, generation, on_chunk)
                    .await;
            }
            ChatProtocol::Vertex => {
                return self
                    .vertex_chat_stream(messages, generation, on_chunk)
                    .await;
            }
            ChatProtocol::LocalLlm => {
                return self
                    .local_llm_chat_stream(messages, generation, on_chunk)
                    .await;
            }
            ChatProtocol::OpenAi => {
                return self
                    .openai_chat_stream(messages, generation, true, on_chunk)
                    .await;
            }
        }
    }

    /// OpenAI-compatible SSE loop. `include_reasoning=false` hides
    /// reasoning_content/reasoning deltas (upstream `with_reasoning=False`,
    /// used by the QwQ non-streaming fallback).
    async fn openai_chat_stream<F: FnMut(&str) + ?Sized>(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
        include_reasoning: bool,
        on_chunk: &mut F,
    ) -> Result<String> {
        let settings = llm_retry_settings()?;
        self.openai_chat_stream_with_retry(
            messages,
            generation,
            include_reasoning,
            on_chunk,
            settings,
        )
        .await
    }

    /// OpenAI-compatible streaming request with RAGFlow's retry policy:
    /// `RATE_LIMIT_EXCEEDED` and `SERVER_ERROR` failures retry the whole stream
    /// (upstream `LiteLLMBase.async_chat_streamly` wraps the request and the
    /// stream iteration in the same retry loop); every other failure gives up
    /// immediately behind the upstream `**ERROR**: CODE - detail` prefix.
    async fn openai_chat_stream_with_retry<F: FnMut(&str) + ?Sized>(
        &self,
        messages: &[ChatMessage],
        generation: GenerationParams,
        include_reasoning: bool,
        on_chunk: &mut F,
        settings: LlmRetrySettings,
    ) -> Result<String> {
        let public_messages = messages
            .iter()
            .map(|m| serde_json::json!({"role": m.role, "content": m.content}))
            .collect::<Vec<_>>();
        if crate::mws::mws_endpoint_if_project(&self.config.api_base, "openai/v1").is_some() {
            validate_mws_chat_messages(&public_messages)?;
        }
        let mut body = build_chat_request_body(&self.config, public_messages, generation);
        body["stream"] = serde_json::json!(true);
        if crate::mws::mws_endpoint_if_project(&self.config.api_base, "openai/v1").is_some() {
            body["stream_options"] = serde_json::json!({"include_usage": true});
        }
        ensure_mws_token(&self.config.api_base, &self.config.api_key)?;
        let (url, azure_auth) = chat_endpoint_for_provider(
            &self.config.api_base,
            &self.config.model,
            &self.config.api_key,
            self.config.provider.as_deref(),
        );
        let token = provider_bearer_token(
            self.config.provider.as_deref(),
            &self.config.api_base,
            &self.config.api_key,
        );
        let provider = self.config.provider.as_deref();
        let api_base = self.config.api_base.as_str();
        let model = self.config.model.as_str();
        for attempt in 0..=settings.max_retries {
            let outcome = self
                .openai_chat_stream_once(
                    &url,
                    &azure_auth,
                    &token,
                    &body,
                    include_reasoning,
                    on_chunk,
                )
                .await;
            let detail = match outcome {
                Ok(full) => return Ok(full),
                Err(detail) => detail,
            };
            match decide_llm_retry(provider, api_base, model, &detail, attempt, settings) {
                LlmRetryDecision::Retry { code } => {
                    sleep_llm_retry(settings, code, attempt).await
                }
                LlmRetryDecision::GiveUp(message) => {
                    return Err(anyhow::anyhow!(message));
                }
            }
        }
        anyhow::bail!("LLM stream request failed")
    }

    async fn openai_chat_stream_once<F: FnMut(&str) + ?Sized>(
        &self,
        url: &str,
        azure_auth: &Option<(&'static str, String)>,
        token: &str,
        body: &serde_json::Value,
        include_reasoning: bool,
        on_chunk: &mut F,
    ) -> std::result::Result<String, String> {
        let mut request = self.client.post(url).json(body);
        if let Some((header, value)) = azure_auth {
            if !value.is_empty() {
                request = request.header(*header, value.as_str());
            }
        } else if !token.is_empty() {
            request = request.bearer_auth(token);
        }
        request = apply_aimlapi_attribution(
            request,
            self.config.provider.as_deref(),
            &self.config.api_base,
        );
        let response = request.send().await.map_err(|error| {
            format!("LLM stream request failed: {}", reqwest_error_detail(error))
        })?;
        if !response.status().is_success() {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            return Err(format!("LLM stream error ({status}): {text}"));
        }
        let mut full = String::new();
        let mut stream = response.bytes_stream();
        use futures_util::StreamExt;
        let mut buffer = String::new();
        let mut filtered = false;
        let mut refusal = String::new();
        let mut reasoning_start = false;
        let mut answer = String::new();
        let mut generated_text = String::new();
        let mut length_notified = false;
        let mut minimax_sanitizer =
            is_minimax_chat(self.config.provider.as_deref(), &self.config.api_base)
                .then(MinimaxStreamSanitizer::new);
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                format!("LLM stream interrupted: {}", reqwest_error_detail(error))
            })?;
            buffer.push_str(&String::from_utf8_lossy(&chunk));
            // 逐行解析 SSE
            while let Some(newline) = buffer.find('\n') {
                let line: String = buffer.drain(..=newline).collect();
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                if let Some(data) = line.strip_prefix("data:") {
                    let data = data.trim();
                    if data == "[DONE]" {
                        break;
                    }
                    match serde_json::from_str::<serde_json::Value>(data) {
                        Ok(value) => {
                            // An in-stream error frame is part of the OpenAI SSE contract;
                            // fail the attempt (so the retry/classifier handles it) instead
                            // of turning a provider failure into a silently truncated answer.
                            if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
                                let message = error
                                    .get("message")
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_string)
                                    .unwrap_or_else(|| error.to_string());
                                return Err(format!("LLM stream error: {message}"));
                            }
                            let finish_reason = value
                                .pointer("/choices/0/finish_reason")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default();
                            if finish_reason == "content_filter" {
                                filtered = true;
                            }
                            if let Some(text) = value
                                .pointer("/choices/0/delta/refusal")
                                .and_then(serde_json::Value::as_str)
                            {
                                refusal.push_str(text);
                            }
                            let reasoning = value
                                .pointer("/choices/0/delta/reasoning_content")
                                .and_then(serde_json::Value::as_str)
                                .or_else(|| {
                                    value
                                        .pointer("/choices/0/delta/reasoning")
                                        .and_then(serde_json::Value::as_str)
                                })
                                .filter(|text| !text.is_empty());
                            let content = value
                                .pointer("/choices/0/delta/content")
                                .and_then(serde_json::Value::as_str)
                                .unwrap_or_default();
                            if let Some(reasoning) = reasoning {
                                if include_reasoning {
                                    if !reasoning_start {
                                        reasoning_start = true;
                                        full.push_str("<think>");
                                        on_chunk("<think>");
                                    }
                                    full.push_str(reasoning);
                                    on_chunk(reasoning);
                                    generated_text.push_str(reasoning);
                                    if !content.is_empty() {
                                        reasoning_start = false;
                                        full.push_str("</think>");
                                        on_chunk("</think>");
                                    }
                                }
                            } else if include_reasoning && reasoning_start && !content.is_empty() {
                                reasoning_start = false;
                                full.push_str("</think>");
                                on_chunk("</think>");
                            }
                            if !content.is_empty() {
                                answer.push_str(content);
                                generated_text.push_str(content);
                                let emitted = match minimax_sanitizer.as_mut() {
                                    Some(sanitizer) => sanitizer.feed(content),
                                    None => content.to_string(),
                                };
                                if !emitted.is_empty() {
                                    full.push_str(&emitted);
                                    on_chunk(&emitted);
                                }
                            }
                            if finish_reason == "length" && !length_notified {
                                if include_reasoning && reasoning_start {
                                    reasoning_start = false;
                                    full.push_str("</think>");
                                    on_chunk("</think>");
                                }
                                length_notified = true;
                                let notice = if is_chinese_ratio(if answer.is_empty() {
                                    &generated_text
                                } else {
                                    &answer
                                }) {
                                    LENGTH_NOTIFICATION_CN
                                } else {
                                    LENGTH_NOTIFICATION_EN
                                };
                                full.push_str(notice);
                                on_chunk(notice);
                            }
                        }
                        Err(error) => {
                            tracing::warn!(
                                %error,
                                frame = %data.chars().take(200).collect::<String>(),
                                "Skipping an unparsable model stream frame"
                            );
                        }
                    }
                }
            }
        }
        if include_reasoning && reasoning_start {
            full.push_str("</think>");
            on_chunk("</think>");
        }
        if let Some(sanitizer) = minimax_sanitizer.as_mut() {
            let tail = sanitizer.flush();
            if !tail.is_empty() {
                full.push_str(&tail);
                on_chunk(&tail);
            }
        }
        if filtered || !refusal.is_empty() {
            let text = if refusal.is_empty() {
                CONTENT_REFUSAL_MESSAGE.to_string()
            } else {
                format!("{CONTENT_REFUSAL_MESSAGE} {refusal}")
            };
            if full.is_empty() {
                full.push_str(&text);
                on_chunk(&text);
            } else {
                full.push('\n');
                full.push_str(&text);
                on_chunk(&format!("\n{text}"));
            }
        }
        Ok(full)
    }

    pub async fn tool_chat_completion_with_generation(
        &self,
        messages: &[ToolChatMessage],
        tools: &[serde_json::Value],
        patch: GenerationParamsPatch,
    ) -> Result<ToolChatCompletion> {
        self.tool_chat_completion_with_choice(messages, tools, None, patch)
            .await
    }

    /// Tool-calling round with an explicit OpenAI-style `tool_choice`.
    ///
    /// `tool_choice` uses the OpenAI Chat Completions shape (`"auto"`,
    /// `"none"`, `"required"` or
    /// `{"type":"function","function":{"name":"..."}}`) and is translated to
    /// the active protocol. `None` keeps the upstream RAGFlow default
    /// `"auto"`. `"none"` removes `tools` and `tool_choice` entirely,
    /// including DeepSeek server tools.
    pub async fn tool_chat_completion_with_choice(
        &self,
        messages: &[ToolChatMessage],
        tools: &[serde_json::Value],
        tool_choice: Option<&serde_json::Value>,
        patch: GenerationParamsPatch,
    ) -> Result<ToolChatCompletion> {
        let generation = self.config.generation.merged(patch);
        match self.chat_protocol() {
            ChatProtocol::Replicate => {
                return self
                    .replicate_tool_completion(messages, tools, generation)
                    .await;
            }
            ChatProtocol::Bedrock => {
                return self
                    .bedrock_tool_completion(messages, tools, generation)
                    .await;
            }
            ChatProtocol::Anthropic => {
                return self
                    .anthropic_tool_completion(messages, tools, tool_choice, generation)
                    .await;
            }
            ChatProtocol::Responses => {
                return self
                    .responses_tool_completion(messages, tools, tool_choice, generation)
                    .await;
            }
            ChatProtocol::BaiduYiyan => {
                return self
                    .baidu_tool_completion(messages, tools, generation)
                    .await;
            }
            ChatProtocol::Vertex => {
                return self
                    .vertex_tool_completion(messages, tools, generation)
                    .await;
            }
            ChatProtocol::LocalLlm => {
                anyhow::bail!(
                    "LocalLLM (Jina gRPC) chat models do not support native tool calling. Use an OpenAI-compatible, Anthropic, OpenAI Responses or AWS Bedrock provider for tools."
                );
            }
            ChatProtocol::OpenAi => {}
        }
        let mut public_messages = messages
            .iter()
            .map(|message| openai_tool_history_message_for_config(&self.config, message))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if is_gemini_openai_endpoint(self.config.provider.as_deref(), &self.config.api_base)
            && gemini_requires_thought_signature(&self.config.model)
        {
            apply_openai_gemini_thought_signature_fallback(&mut public_messages);
        }
        if crate::mws::mws_endpoint_if_project(&self.config.api_base, "openai/v1").is_some() {
            validate_mws_chat_messages(&public_messages)?;
        }
        let mut body = build_chat_request_body(&self.config, public_messages, generation);
        apply_openai_tool_choice(&mut body, tools, tool_choice);
        let json = self.send_chat_request(&body).await?;
        let mut completion = parse_openai_tool_chat_completion(&json)?;
        if is_minimax_chat(self.config.provider.as_deref(), &self.config.api_base) {
            completion.content = strip_minimax_control_tokens(&completion.content);
        }
        Ok(completion)
    }

    async fn send_chat_request(&self, body: &serde_json::Value) -> Result<serde_json::Value> {
        let settings = llm_retry_settings()?;
        self.send_chat_request_with_retry(body, settings).await
    }

    /// OpenAI-compatible chat request with RAGFlow's retry policy
    /// (`LLM_MAX_RETRIES`, default 5; `LLM_BASE_DELAY`, default 2.0): rate-limit
    /// (429) and 5xx responses are retried with the upstream delay
    /// `base_delay * uniform(10, 150)`; other errors fail immediately.
    async fn send_chat_request_with_retry(
        &self,
        body: &serde_json::Value,
        settings: LlmRetrySettings,
    ) -> Result<serde_json::Value> {
        ensure_mws_token(&self.config.api_base, &self.config.api_key)?;
        let (url, azure_auth) = chat_endpoint_for_provider(
            &self.config.api_base,
            &self.config.model,
            &self.config.api_key,
            self.config.provider.as_deref(),
        );
        let provider = self.config.provider.as_deref();
        let api_base = self.config.api_base.as_str();
        let model = self.config.model.as_str();
        for attempt in 0..=settings.max_retries {
            let mut request = self.client.post(url.clone()).json(body);
            if let Some((header, value)) = &azure_auth {
                if !value.is_empty() {
                    request = request.header(*header, value.as_str());
                }
            } else {
                request = request.bearer_auth(provider_bearer_token(
                    provider,
                    api_base,
                    &self.config.api_key,
                ));
            }
            request = apply_aimlapi_attribution(request, provider, api_base);
            let outcome: std::result::Result<serde_json::Value, String> = async {
                let response = request.send().await.map_err(|error| {
                    format!("LLM API request failed: {}", reqwest_error_detail(error))
                })?;
                let status = response.status();
                if status.is_success() {
                    return response.json().await.map_err(|error| {
                        format!(
                            "LLM API response could not be parsed as JSON: {}",
                            reqwest_error_detail(error)
                        )
                    });
                }
                let text = response.text().await.unwrap_or_default();
                if attempt == settings.max_retries && llm_should_retry_status(status) {
                    Err(format!(
                        "LLM API error ({status}) after {} attempts: {text}",
                        attempt + 1
                    ))
                } else {
                    Err(format!("LLM API error ({status}): {text}"))
                }
            }
            .await;
            let detail = match outcome {
                Ok(json) => return Ok(json),
                Err(detail) => detail,
            };
            match decide_llm_retry(provider, api_base, model, &detail, attempt, settings) {
                LlmRetryDecision::Retry { code } => {
                    sleep_llm_retry(settings, code, attempt).await
                }
                LlmRetryDecision::GiveUp(message) => anyhow::bail!("{message}"),
            }
        }
        anyhow::bail!("LLM API request failed")
    }

    /// Model name of this client (RAGFlow `Base.model_name`).
    pub fn model_name(&self) -> &str {
        &self.config.model
    }

    /// API base URL of this client.
    pub fn api_base(&self) -> &str {
        &self.config.api_base
    }

    /// Raw OpenAI-compatible chat request — used by vision (cv) models that
    /// need structured `content` parts (text + image_url).
    pub async fn chat_raw(&self, mut body: serde_json::Value) -> Result<serde_json::Value> {
        if self.chat_protocol() != ChatProtocol::OpenAi {
            anyhow::bail!(
                "Native {:?} chat_raw requests are not supported; use the typed chat API or an OpenAI-compatible gateway",
                self.chat_protocol()
            );
        }
        inject_current_llm_user(&mut body);
        self.send_chat_request(&body).await
    }

    /// Raw multipart POST returning JSON — used by audio transcription
    /// (`/audio/transcriptions`).
    pub async fn raw_post_multipart(
        &self,
        url: &str,
        form: reqwest::multipart::Form,
    ) -> Result<serde_json::Value> {
        let mut request = self.client.post(url).multipart(form);
        let token = provider_bearer_token(
            self.config.provider.as_deref(),
            &self.config.api_base,
            &self.config.api_key,
        );
        if !token.is_empty() {
            request = request.bearer_auth(token);
        }
        let resp = request.send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("LLM API error ({}): {}", status, text);
        }
        Ok(resp.json().await?)
    }

    /// Raw JSON POST returning bytes — used by TTS (`/audio/speech`).
    pub async fn raw_post_bytes(&self, url: &str, body: &serde_json::Value) -> Result<Vec<u8>> {
        let mut request = self.client.post(url).json(body);
        let token = provider_bearer_token(
            self.config.provider.as_deref(),
            &self.config.api_base,
            &self.config.api_key,
        );
        if !token.is_empty() {
            request = request.bearer_auth(token);
        }
        let resp = request.send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("LLM API error ({}): {}", status, text);
        }
        crate::common::cmd_timeout::read_body_limited(
            resp,
            crate::common::cmd_timeout::body_limit_bytes(),
            "LLM",
        )
        .await
    }

    /// Backward-compatible content-only adapter.
    /// `{model}@{provider}` style selector, for diagnostics.
    pub fn model_selector(&self) -> String {
        self.config.model.clone()
    }

    /// The context window the harness uses to trim history (`HarnessChat::max_length`).
    pub fn max_context_tokens(&self) -> usize {
        self.config.generation.max_tokens.max(1024) as usize
    }

    pub async fn chat(&self, messages: &[ChatMessage]) -> Result<String> {
        Ok(self.chat_completion(messages).await?.content)
    }

    /// RAG-enhanced chat, preserving provider usage when present.
    pub async fn rag_chat_completion(
        &self,
        question: &str,
        contexts: &[String],
        history: &[ChatMessage],
    ) -> Result<ChatCompletion> {
        // Build context block
        let context_text = if contexts.is_empty() {
            String::new()
        } else {
            let mut ctx = String::from("Relevant document context:\n\n");
            for (i, c) in contexts.iter().enumerate() {
                ctx.push_str(&format!("[{}] {}\n\n", i + 1, c));
            }
            ctx
        };

        // Build messages: system + history + context + question
        let mut messages: Vec<ChatMessage> = vec![ChatMessage::new(
            "system",
            format!(
                "{}\n\n{}If the context does not contain the answer, say 'I don't have enough information to answer this question.'.",
                self.config.system_prompt, context_text
            ),
        )];

        // Add conversation history (last 10 messages to stay within limits)
        let recent = if history.len() > 10 {
            &history[history.len() - 10..]
        } else {
            history
        };
        messages.extend(recent.iter().cloned());

        // Add current question
        messages.push(ChatMessage::new("user", question));

        self.chat_completion(&messages).await
    }

    pub async fn rag_chat_completion_with_generation(
        &self,
        question: &str,
        contexts: &[String],
        history: &[ChatMessage],
        patch: GenerationParamsPatch,
    ) -> Result<ChatCompletion> {
        let context_text = if contexts.is_empty() {
            String::new()
        } else {
            let mut context = String::from("Relevant document context:\n\n");
            for (index, value) in contexts.iter().enumerate() {
                context.push_str(&format!("[{}] {}\n\n", index + 1, value));
            }
            context
        };
        let mut messages = vec![ChatMessage::new(
            "system",
            format!(
                "{}\n\n{}If the context does not contain the answer, say 'I don't have enough information to answer this question.'.",
                self.config.system_prompt, context_text
            ),
        )];
        let recent = if history.len() > 10 {
            &history[history.len() - 10..]
        } else {
            history
        };
        messages.extend(recent.iter().cloned());
        messages.push(ChatMessage::new("user", question));
        self.chat_completion_with_generation(&messages, patch).await
    }

    /// RAG 流式版本：检索上下文 + 历史组装后以 SSE 逐块输出。
    pub async fn rag_chat_stream<F>(
        &self,
        question: &str,
        contexts: &[String],
        history: &[ChatMessage],
        patch: GenerationParamsPatch,
        on_chunk: F,
    ) -> Result<String>
    where
        F: FnMut(&str),
    {
        let context_text = if contexts.is_empty() {
            String::new()
        } else {
            let mut context = String::from("Relevant document context:\n\n");
            for (index, value) in contexts.iter().enumerate() {
                context.push_str(&format!("[{}] {}\n\n", index + 1, value));
            }
            context
        };
        let mut messages = vec![ChatMessage::new(
            "system",
            format!(
                "{}\n\n{}If the context does not contain the answer, say 'I don't have enough information to answer this question.'.",
                self.config.system_prompt, context_text
            ),
        )];
        let recent = if history.len() > 10 {
            &history[history.len() - 10..]
        } else {
            history
        };
        messages.extend(recent.iter().cloned());
        messages.push(ChatMessage::new("user", question));
        self.chat_stream(&messages, patch, on_chunk).await
    }

    /// Backward-compatible content-only RAG adapter.
    pub async fn rag_chat(
        &self,
        question: &str,
        contexts: &[String],
        history: &[ChatMessage],
    ) -> Result<String> {
        Ok(self
            .rag_chat_completion(question, contexts, history)
            .await?
            .content)
    }
}

/// True when an OpenAI-style `tool_choice` disables tools entirely
/// (`"none"`, or an Anthropic-style `{"type":"none"}`).
fn tool_choice_is_none(tool_choice: Option<&serde_json::Value>) -> bool {
    match tool_choice {
        Some(serde_json::Value::String(choice)) => choice == "none",
        Some(serde_json::Value::Object(object)) => {
            object.get("type").and_then(serde_json::Value::as_str) == Some("none")
        }
        _ => false,
    }
}

/// Function name from an OpenAI-style named choice
/// (`{"type":"function","function":{"name":"..."}}`).
fn named_tool_choice(tool_choice: Option<&serde_json::Value>) -> Option<&str> {
    let object = tool_choice?.as_object()?;
    if object.get("type").and_then(serde_json::Value::as_str) != Some("function") {
        return None;
    }
    object
        .get("function")
        .and_then(serde_json::Value::as_object)
        .and_then(|function| function.get("name"))
        .and_then(serde_json::Value::as_str)
        .filter(|name| !name.is_empty())
}

/// Apply an OpenAI-style `tool_choice` to an OpenAI-compatible request body.
/// `None` keeps the upstream default `"auto"`; `"none"` removes `tools`
/// (including DeepSeek server tools) and `tool_choice` entirely.
fn apply_openai_tool_choice(
    body: &mut serde_json::Value,
    tools: &[serde_json::Value],
    tool_choice: Option<&serde_json::Value>,
) {
    let object = body
        .as_object_mut()
        .expect("the static chat request body is an object");
    if tool_choice_is_none(tool_choice) {
        object.remove("tools");
        object.remove("tool_choice");
        return;
    }
    if tools.is_empty() {
        return;
    }
    // Keep any DeepSeek server tools the builder already declared; the
    // function tools an agent supplies must not erase them.
    let mut merged = match object.remove("tools") {
        Some(serde_json::Value::Array(existing)) => existing,
        _ => Vec::new(),
    };
    merged.extend(tools.iter().cloned());
    object.insert("tools".into(), serde_json::Value::Array(merged));
    object.insert(
        "tool_choice".into(),
        tool_choice
            .cloned()
            .unwrap_or_else(|| serde_json::Value::String("auto".into())),
    );
}

/// Translate an OpenAI-style `tool_choice` to the Anthropic Messages shape.
/// `None` means tools must be omitted (`"none"`); the default is
/// `{"type":"auto"}`.
fn anthropic_tool_choice(tool_choice: Option<&serde_json::Value>) -> Option<serde_json::Value> {
    if tool_choice_is_none(tool_choice) {
        return None;
    }
    if let Some(name) = named_tool_choice(tool_choice) {
        return Some(serde_json::json!({"type": "tool", "name": name}));
    }
    match tool_choice.and_then(serde_json::Value::as_str) {
        Some("required") => Some(serde_json::json!({"type": "any"})),
        _ => Some(serde_json::json!({"type": "auto"})),
    }
}

/// Translate an OpenAI-style `tool_choice` to the Responses API shape.
/// `None` means tools must be omitted (`"none"`); the default is `"auto"`.
fn responses_tool_choice(tool_choice: Option<&serde_json::Value>) -> Option<serde_json::Value> {
    if tool_choice_is_none(tool_choice) {
        return None;
    }
    if let Some(name) = named_tool_choice(tool_choice) {
        return Some(serde_json::json!({"type": "function", "name": name}));
    }
    match tool_choice.and_then(serde_json::Value::as_str) {
        Some("required") => Some(serde_json::Value::String("required".into())),
        _ => Some(serde_json::Value::String("auto".into())),
    }
}

fn apply_anthropic_tool_choice(
    body: &mut serde_json::Value,
    tools: &[serde_json::Value],
    tool_choice: Option<&serde_json::Value>,
) {
    match anthropic_tool_choice(tool_choice) {
        Some(choice) if !tools.is_empty() => {
            body["tool_choice"] = choice;
        }
        None => {
            if let Some(object) = body.as_object_mut() {
                object.remove("tools");
                object.remove("tool_choice");
            }
        }
        _ => {}
    }
}

fn apply_responses_tool_choice(
    body: &mut serde_json::Value,
    tools: &[serde_json::Value],
    tool_choice: Option<&serde_json::Value>,
) {
    match responses_tool_choice(tool_choice) {
        Some(choice) if !tools.is_empty() || body.get("tools").is_some() => {
            body["tool_choice"] = choice;
        }
        None => {
            if let Some(object) = body.as_object_mut() {
                object.remove("tools");
                object.remove("tool_choice");
            }
        }
        _ => {}
    }
}

fn build_chat_request_body(
    config: &LlmConfig,
    messages: Vec<serde_json::Value>,
    generation: GenerationParams,
) -> serde_json::Value {
    // Upstream `MWSChat._request_body`: the documented request carries only
    // model/messages plus temperature and `max_completion_tokens`. It does not
    // run the shared model-family policy or request-context `user` injection,
    // so return that strict envelope before any of those fields are added.
    if crate::mws::mws_endpoint_if_project(&config.api_base, "openai/v1").is_some() {
        return serde_json::json!({
            "model": config.model,
            "messages": messages,
            "temperature": generation.temperature,
            "max_completion_tokens": generation.max_tokens,
        });
    }
    let model = config.model.as_str();
    let model_lower = model.to_ascii_lowercase();
    let provider_lower = config
        .provider
        .as_deref()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let base_lower = config.api_base.to_ascii_lowercase();
    // Upstream `Base._clean_conf` drops `max_tokens` on every provider, and
    // `LiteLLMBase._clean_conf` keeps it only for DeepSeek (mapping
    // `max_completion_tokens`/`max_tokens` back to a positive `max_tokens`).
    // MistralChat's own whitelist also keeps `max_tokens`. GPT-5/o-series,
    // MWS and the Anthropic/Responses/Bedrock/Vertex builders below use their
    // protocol-specific token fields instead.
    let deepseek = is_deepseek_chat_provider(config.provider.as_deref(), &config.api_base);
    let mistral_provider =
        provider_lower.contains("mistral") || base_lower.contains("mistral.ai");
    let mistral = mistral_provider
        || model_lower.starts_with("mistral")
        || model_lower.starts_with("codestral");
    let mut body = serde_json::json!({
        "model": model,
        "messages": messages,
        "temperature": generation.temperature,
        "top_p": generation.top_p,
        "frequency_penalty": generation.frequency_penalty,
        "presence_penalty": generation.presence_penalty,
    });
    if generation.max_tokens > 0 && (deepseek || mistral_provider) {
        body["max_tokens"] = serde_json::json!(generation.max_tokens);
    }
    // RAGFlow `_apply_model_family_policies`: the Qwen3 family disables
    // thinking via extra_body on non-stream chat requests so the raw
    // reasoning_content thinking chain is not emitted inline.
    //
    // llama.cpp (the local GPU backend) does not understand `extra_body`;
    // it honors `chat_template_kwargs.enable_thinking` instead. Sending both
    // forms keeps every endpoint working: DashScope/OpenAI-compatible APIs
    // merge extra_body into the request, llama.cpp applies the chat template
    // kwarg, and endpoints that ignore unknown fields simply keep thinking
    // on (content still arrives; only the chain differs).
    //
    // RAGFlow 0.26.4 prompt_config.reasoning toggle: when true, thinking is
    // explicitly enabled for the Qwen3 family; for any other model the
    // chat_template_kwargs form is emitted so llama.cpp-served reasoning
    // models (DeepSeek-R1 style) honor the switch too.
    // Reasoning models (OpenAI o-series and GPT-5) accept
    // `max_completion_tokens` instead of the deprecated `max_tokens`.
    let model_leaf = model_lower.rsplit('/').next().unwrap_or(&model_lower);
    let openai_reasoning = model_leaf.starts_with("o1")
        || model_leaf.starts_with("o3")
        || model_leaf.starts_with("o4");
    if model_lower.contains("gpt-5") || openai_reasoning {
        if let Some(object) = body.as_object_mut() {
            object.remove("max_tokens");
        }
        body["max_completion_tokens"] = serde_json::json!(generation.max_tokens);
    }
    // OpenAI o-series does not accept sampling or penalty fields.
    if openai_reasoning {
        if let Some(object) = body.as_object_mut() {
            for key in [
                "temperature",
                "top_p",
                "presence_penalty",
                "frequency_penalty",
            ] {
                object.remove(key);
            }
        }
    }
    if model_lower.contains("qwen3") {
        // -preview variants and the flagship reasoning model qwen3.8-2.4t-a95b
        // only accept enable_thinking=True (upstream _apply_model_family_policies).
        let enable_thinking =
            if model_lower.contains("-preview") || model_lower.contains("2.4t-a95b") {
                true
            } else {
                generation.reasoning
            };
        // Upstream LiteLLM's DashScope/Qwen providers send the native
        // `enable_thinking` root field; every other endpoint receives the
        // `chat_template_kwargs.enable_thinking` form (which the OpenAI SDK's
        // extra_body would flatten to the request root). A literal `extra_body`
        // key is a client-side transport detail and must never reach the wire.
        let dashscope = provider_lower.contains("dashscope")
            || provider_lower.contains("tongyi")
            || provider_lower.contains("qianwen")
            || base_lower.contains("dashscope");
        if dashscope {
            body["enable_thinking"] = serde_json::json!(enable_thinking);
        } else {
            body["chat_template_kwargs"] = serde_json::json!({"enable_thinking": enable_thinking});
        }
    } else if generation.reasoning {
        body["chat_template_kwargs"] = serde_json::json!({"enable_thinking": true});
    }
    apply_deepseek_options(&mut body, config, generation);
    // Upstream OpenRouter reads its optional routing order from the JSON key
    // and forwards it as the request's `provider` field. The OpenAI SDK's
    // extra_body flattens that field to the root, which is what raw HTTP needs.
    if is_openrouter_chat(config.provider.as_deref(), &config.api_base)
        && let Some(order) = openrouter_provider_order(&config.api_key)
    {
        body["provider"] = serde_json::json!({
            "order": order,
            "allow_fallbacks": false,
        });
    }
    // Upstream `_apply_model_family_policies`: OpenAI/Azure GPT-5 models do not
    // accept temperature/top_p; Moonshot thinking/Kimi K2.5/K2.6 requests use
    // top_p=0.95 without temperature and with penalties disabled.
    if model_lower.contains("gpt-5") {
        if let Some(object) = body.as_object_mut() {
            object.remove("temperature");
            object.remove("top_p");
        }
    }
    // Upstream MistralChat only sends temperature/top_p/max_tokens.
    if mistral {
        if let Some(object) = body.as_object_mut() {
            object.remove("presence_penalty");
            object.remove("frequency_penalty");
        }
    }
    // Upstream HunYuan provider rejects presence_penalty/frequency_penalty.
    if provider_lower.contains("hunyuan")
        || base_lower.contains("hunyuan")
        || base_lower.contains("tencent")
    {
        if let Some(object) = body.as_object_mut() {
            object.remove("presence_penalty");
            object.remove("frequency_penalty");
        }
    }
    let moonshot = provider_lower.contains("moonshot")
        || base_lower.contains("moonshot")
        || base_lower.contains("api.moonshot");
    if (moonshot && generation.reasoning)
        || model_lower.contains("kimi-k2.5")
        || model_lower.contains("kimi-k2.6")
    {
        if let Some(object) = body.as_object_mut() {
            object.remove("temperature");
            object.remove("top_p");
        }
        body["top_p"] = serde_json::json!(0.95);
        body["n"] = serde_json::json!(1);
        body["presence_penalty"] = serde_json::json!(0.0);
        body["frequency_penalty"] = serde_json::json!(0.0);
    }
    // Upstream moves the thinking toggle into provider-native fields for
    // Moonshot and Zhipu GLM when reasoning is explicitly enabled.
    if generation.reasoning && moonshot {
        body["thinking"] = serde_json::json!({"type": "enabled"});
    }
    let zhipu = provider_lower.contains("zhipu")
        || provider_lower.contains("bigmodel")
        || base_lower.contains("bigmodel")
        || model_lower.contains("glm");
    if generation.reasoning && zhipu {
        body["thinking"] = serde_json::json!({"type": "enabled"});
    }
    // Upstream BaiChuanChat enables server-side web search via an extra tool
    // and sends only temperature/top_p plus messages/tools (no max_tokens or
    // penalty fields).
    if provider_lower.contains("baichuan") || base_lower.contains("baichuan") {
        if let Some(object) = body.as_object_mut() {
            object.remove("max_tokens");
            object.remove("max_completion_tokens");
            object.remove("presence_penalty");
            object.remove("frequency_penalty");
            object.remove("n");
        }
        let tool = serde_json::json!({
            "type": "web_search",
            "web_search": {"enable": true, "search_mode": "performance_first"},
        });
        match body.get_mut("tools") {
            Some(serde_json::Value::Array(existing)) => existing.push(tool),
            _ => body["tools"] = serde_json::Value::Array(vec![tool]),
        }
    }
    inject_current_llm_user(&mut body);
    body
}

/// Add DeepSeek's server tools and safety/thinking switches.
///
/// These fields only exist on the DeepSeek application models; forwarding them
/// to another provider (or the legacy DeepSeek names) would be an unknown-field
/// error. The tools are service-side: the model runs the search/fetch itself and
/// returns the answer (with citations in annotations/server_tool_calls), so no
/// client tool round follows.
fn apply_deepseek_options(
    body: &mut serde_json::Value,
    config: &LlmConfig,
    generation: GenerationParams,
) {
    if !is_deepseek_chat_provider(config.provider.as_deref(), &config.api_base) {
        return;
    }
    let options = &config.deepseek;
    // Server tools and the safety switch belong to the DeepSeek application
    // models on api.deepseek.com. Forwarding them to another provider (or the
    // legacy DeepSeek names) would be an unknown-field error.
    if is_deepseek_endpoint(&config.api_base) && is_deepseek_app_model(&config.model) {
        let mut server_tools = Vec::new();
        if options.web_search {
            server_tools.push(serde_json::json!({"type": "deepseek_web_search"}));
        }
        if options.read_url {
            server_tools.push(serde_json::json!({"type": "deepseek_read_url"}));
        }
        if !server_tools.is_empty() {
            let object = body
                .as_object_mut()
                .expect("the static chat request body is an object");
            // tool_choice=none means "no tools at all", including URL reading.
            let tool_choice_is_none = object
                .get("tool_choice")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|value| value == "none");
            if !tool_choice_is_none {
                match object.get_mut("tools") {
                    Some(serde_json::Value::Array(existing)) => existing.extend(server_tools),
                    _ => {
                        object.insert("tools".into(), serde_json::Value::Array(server_tools));
                    }
                }
            }
        }
        if let Some(level) = &options.safety_check {
            body["safety_check"] = serde_json::json!({"level": level});
        }
    }
    // Upstream `_apply_model_family_policies` sends the `thinking` switch on
    // every DeepSeek-provider LiteLLM call (ordinary, streaming and tool
    // rounds), defaulting to disabled. RAGFlow's reasoning toggle maps onto
    // it; an explicit DEEPSEEK_THINKING value wins.
    let thinking = options.thinking.clone().unwrap_or_else(|| {
        if generation.reasoning {
            "enabled".to_string()
        } else {
            "disabled".to_string()
        }
    });
    body["thinking"] = serde_json::json!({"type": thinking});
}

/// Shown when DeepSeek's safety check refuses a request. The provider returns
/// an empty content string with finish_reason=content_filter, so without this
/// the UI would display "(empty response)" and the refusal would be silent.
const CONTENT_REFUSAL_MESSAGE: &str =
    "The model declined this request because it did not pass the provider's content safety check.";

/// RAGFlow's streaming truncation notices (Chinese when the answer is mostly CJK).
const LENGTH_NOTIFICATION_CN: &str =
    "······\n由于大模型的上下文窗口大小限制，回答已经被大模型截断。";
const LENGTH_NOTIFICATION_EN: &str =
    "...\nThe answer is truncated by your chosen LLM due to its limitation on context length.";

/// MiniMax models sometimes emit their bracket-delimited control tokens (for
/// example `]<]minimax[>[`) into content instead of as structured control.
/// Upstream `_MINIMAX_CONTROL_TOKEN_RE = r"[\[\]<>]+\s*minimax\s*[\[\]<>]+"`
/// only matches the vendor name wrapped in bracket noise on both sides, so
/// ordinary prose mentioning MiniMax is left untouched.
fn strip_minimax_control_tokens(input: &str) -> String {
    if input.len() < 7 || !input.to_ascii_lowercase().contains("minimax") {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let lower = bytes
        .iter()
        .map(|byte| byte.to_ascii_lowercase())
        .collect::<Vec<_>>();
    let is_bracket = |byte: u8| matches!(byte, b'[' | b']' | b'<' | b'>');
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    while search + 7 <= lower.len() {
        let Some(offset) = lower[search..]
            .windows(7)
            .position(|window| window == b"minimax".as_slice())
        else {
            break;
        };
        let start = search + offset;
        let end = start + 7;
        let mut left = start;
        while left > 0 && bytes[left - 1].is_ascii_whitespace() {
            left -= 1;
        }
        let after_leading_whitespace = left;
        while left > 0 && is_bracket(bytes[left - 1]) {
            left -= 1;
        }
        let has_left_brackets = left < after_leading_whitespace;
        let mut right = end;
        while right < bytes.len() && bytes[right].is_ascii_whitespace() {
            right += 1;
        }
        let before_trailing_whitespace = right;
        while right < bytes.len() && is_bracket(bytes[right]) {
            right += 1;
        }
        let has_right_brackets = right > before_trailing_whitespace;
        if has_left_brackets && has_right_brackets {
            if left >= cursor {
                output.push_str(&input[cursor..left]);
            }
            cursor = right;
            search = right;
        } else {
            search = end;
        }
    }
    output.push_str(&input[cursor..]);
    output
}

/// Upstream `_StreamSanitizer`: holds back the trailing run of bracket/letter
/// characters so a MiniMax control token split across SSE deltas is still
/// matched as one token. `keep` caps the hold so a very long separator-less
/// word cannot stall the stream forever.
struct MinimaxStreamSanitizer {
    buffer: String,
}

impl MinimaxStreamSanitizer {
    const KEEP: usize = 64;

    fn new() -> Self {
        Self {
            buffer: String::new(),
        }
    }

    fn feed(&mut self, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        self.buffer.push_str(text);
        let bytes = self.buffer.as_bytes();
        let mut hold_start = bytes.len();
        while hold_start > 0 {
            let byte = bytes[hold_start - 1];
            if matches!(byte, b'[' | b']' | b'<' | b'>') || byte.is_ascii_alphabetic() {
                hold_start -= 1;
            } else {
                break;
            }
        }
        if bytes.len() - hold_start > Self::KEEP {
            hold_start = bytes.len() - Self::KEEP;
        }
        let emit_source = self.buffer[..hold_start].to_string();
        self.buffer = self.buffer[hold_start..].to_string();
        strip_minimax_control_tokens(&emit_source)
    }

    fn flush(&mut self) -> String {
        let remainder = std::mem::take(&mut self.buffer);
        strip_minimax_control_tokens(&remainder)
    }
}

/// Approximate upstream `rag.nlp.is_chinese`: more than 20% CJK ideographs.
fn is_chinese_ratio(text: &str) -> bool {
    let mut chinese = 0usize;
    let mut total = 0usize;
    for ch in text.chars() {
        total += 1;
        if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            chinese += 1;
        }
    }
    total > 0 && (chinese as f64 / total as f64) > 0.2
}

fn finish_reason_is_content_filter(json: &serde_json::Value) -> bool {
    json.pointer("/choices/0/finish_reason")
        .and_then(serde_json::Value::as_str)
        == Some("content_filter")
}

fn message_refusal(json: &serde_json::Value) -> Option<String> {
    json.pointer("/choices/0/message/refusal")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn append_truncation_notice(content: &mut String) {
    if content.is_empty() || content == "(empty response)" {
        return;
    }
    content.push_str(if is_chinese_ratio(content) {
        LENGTH_NOTIFICATION_CN
    } else {
        LENGTH_NOTIFICATION_EN
    });
}

fn responses_is_incomplete(json: &serde_json::Value) -> bool {
    json.get("status").and_then(serde_json::Value::as_str) == Some("incomplete")
        && json
            .pointer("/incomplete_details/reason")
            .and_then(serde_json::Value::as_str)
            == Some("max_output_tokens")
}

fn append_length_notice_if_needed(content: &mut String, json: &serde_json::Value) {
    if json
        .pointer("/choices/0/finish_reason")
        .and_then(serde_json::Value::as_str)
        == Some("length")
        && !content.is_empty()
        && content != "(empty response)"
    {
        append_truncation_notice(content);
    }
}

fn parse_openai_chat_completion(json: &serde_json::Value) -> Result<ChatCompletion> {
    let mut content = json["choices"][0]["message"]["content"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    if let Some(refusal) = message_refusal(json) {
        content = format!("{CONTENT_REFUSAL_MESSAGE} {refusal}");
    } else if finish_reason_is_content_filter(json) && content.is_empty() {
        content = CONTENT_REFUSAL_MESSAGE.to_string();
    }
    if content.is_empty() {
        content = "(empty response)".to_string();
    }
    // RAGFlow async_chat / _async_chat: reasoning_content (or its alias
    // `reasoning`) from thinking-capable models is surfaced as a
    // <think>...</think> prefix, matching Qwen3 / DeepSeek-R1 / Kimi-K2.5.
    if let Some(reasoning) = json["choices"][0]["message"]["reasoning_content"]
        .as_str()
        .or_else(|| json["choices"][0]["message"]["reasoning"].as_str())
        .filter(|value| !value.is_empty())
    {
        content = format!("<think>{reasoning}</think>") + &content;
    }
    append_length_notice_if_needed(&mut content, json);
    let usage = parse_token_usage(json);
    Ok(ChatCompletion { content, usage })
}

/// OpenAI-compatible tool history mirrors upstream
/// `LiteLLMBase._append_history_batch`: strip `</think>` from tool results and
/// re-close a dangling `<think>` so a tool result cannot break the reasoning
/// envelope sent back to the model.
fn openai_tool_history_message(message: &ToolChatMessage) -> Result<serde_json::Value> {
    let mut value = serde_json::to_value(message)?;
    attach_openai_thought_signatures(message, &mut value);
    if message.role.trim().eq_ignore_ascii_case("tool")
        && let Some(content) = message.content.as_deref()
        && (content.contains("<think>") || content.contains("</think>"))
    {
        let mut sanitized = content.replace("</think>", "");
        if content.contains("<think>") {
            sanitized.push_str("</think>");
        }
        value["content"] = serde_json::Value::String(sanitized);
    }
    Ok(value)
}

/// Upstream `LiteLLMBase._need_reasoning_content_back`: only DeepSeek's
/// thinking mode requires the assistant `reasoning_content` back in the next
/// tool round. Other providers must not receive the extra field.
fn provider_replays_reasoning_content(config: &LlmConfig) -> bool {
    config
        .provider
        .as_deref()
        .is_some_and(|provider| provider.to_ascii_lowercase().contains("deepseek"))
        || is_deepseek_endpoint(&config.api_base)
}

/// Re-attach the cached DeepSeek reasoning to an assistant tool-call message
/// when building the next tool round's history.
fn openai_tool_history_message_for_config(
    config: &LlmConfig,
    message: &ToolChatMessage,
) -> Result<serde_json::Value> {
    let mut value = openai_tool_history_message(message)?;
    if provider_replays_reasoning_content(config)
        && message.role.trim().eq_ignore_ascii_case("assistant")
        && !message.tool_calls.is_empty()
        && value.get("reasoning_content").is_none()
        && let Some(reasoning) = message.tool_calls.iter().find_map(tool_reasoning_for_call)
    {
        value["reasoning_content"] = serde_json::Value::String(reasoning);
    }
    Ok(value)
}

fn remember_openai_tool_reasoning(tool_calls: &[ToolCall], reasoning: Option<&str>) {
    let Some(reasoning) = reasoning.filter(|value| !value.is_empty()) else {
        return;
    };
    for call in tool_calls {
        remember_tool_reasoning(
            &call.id,
            &call.function.name,
            &call.function.arguments,
            reasoning,
        );
    }
}

fn remember_openai_tool_thought_signatures(
    raw_tool_calls: Option<&serde_json::Value>,
    tool_calls: &[ToolCall],
) {
    let Some(raw_calls) = raw_tool_calls.and_then(serde_json::Value::as_array) else {
        return;
    };
    for (raw, call) in raw_calls.iter().zip(tool_calls.iter()) {
        let signature = raw
            .pointer("/extra_content/google/thought_signature")
            .or_else(|| raw.pointer("/extra_content/google/thoughtSignature"))
            .and_then(serde_json::Value::as_str)
            .filter(|signature| !signature.is_empty());
        if let Some(signature) = signature {
            remember_thought_signature(
                &call.id,
                &call.function.name,
                &call.function.arguments,
                signature,
            );
        }
    }
}

/// Re-attach Gemini's OpenAI-compatibility thought signature metadata to
/// assistant tool calls when they are replayed in a later request. Only calls
/// whose response carried the metadata receive `extra_content`, leaving every
/// other provider's payload unchanged.
fn attach_openai_thought_signatures(message: &ToolChatMessage, value: &mut serde_json::Value) {
    if !message.role.trim().eq_ignore_ascii_case("assistant") {
        return;
    }
    let Some(encoded_calls) = value
        .get_mut("tool_calls")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return;
    };
    for (encoded, call) in encoded_calls.iter_mut().zip(message.tool_calls.iter()) {
        if let Some(signature) = thought_signature_for_call(call) {
            encoded["extra_content"] = serde_json::json!({
                "google": {"thought_signature": signature}
            });
        }
    }
}

fn gemini_thought_signature_extra_content(call: &serde_json::Value) -> bool {
    call.pointer("/extra_content/google/thought_signature")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|signature| !signature.is_empty())
        || call
            .pointer("/extra_content/google/thoughtSignature")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|signature| !signature.is_empty())
}

/// Gemini 3+ rejects a current-turn tool-call turn with no thought signature.
/// History rebuilt from storage or imported from another provider can lose the
/// provider metadata, so mark its first function call with the documented
/// dummy signature. Real signatures are preserved by
/// `attach_openai_thought_signatures`; older turns are left untouched.
fn apply_openai_gemini_thought_signature_fallback(messages: &mut [serde_json::Value]) {
    let current_turn_start = messages
        .iter()
        .rposition(|message| {
            message.get("role").and_then(serde_json::Value::as_str) == Some("user")
                && message
                    .get("content")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|content| !content.trim().is_empty())
        })
        .unwrap_or(0);
    for message in messages.iter_mut().skip(current_turn_start) {
        if message.get("role").and_then(serde_json::Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(calls) = message
            .get_mut("tool_calls")
            .and_then(serde_json::Value::as_array_mut)
        else {
            continue;
        };
        if calls.is_empty() || calls.iter().any(gemini_thought_signature_extra_content) {
            continue;
        }
        calls[0]["extra_content"] = serde_json::json!({
            "google": {"thought_signature": GEMINI_SKIP_THOUGHT_SIGNATURE}
        });
    }
}

fn is_gemini_openai_endpoint(provider: Option<&str>, api_base: &str) -> bool {
    let provider = provider.unwrap_or_default().to_ascii_lowercase();
    let base = api_base.to_ascii_lowercase();
    provider.contains("gemini")
        || provider.contains("google")
        || base.contains("generativelanguage.googleapis.com")
}

fn parse_openai_tool_chat_completion(json: &serde_json::Value) -> Result<ToolChatCompletion> {
    let message = json
        .pointer("/choices/0/message")
        .and_then(serde_json::Value::as_object)
        .ok_or_else(|| anyhow::anyhow!("LLM tool response has no choices[0].message object"))?;
    let mut content = message
        .get("content")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if let Some(refusal) = message
        .get("refusal")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        content = format!("{CONTENT_REFUSAL_MESSAGE} {refusal}");
    } else if finish_reason_is_content_filter(json) && content.is_empty() {
        content = CONTENT_REFUSAL_MESSAGE.to_string();
    }
    // Same <think> prefix contract as async_chat_with_tools: reasoning is only
    // attached to the answer when the model made no tool calls; with tool calls
    // it is replayed on the assistant tool-call history for DeepSeek instead.
    let reasoning = message
        .get("reasoning_content")
        .and_then(serde_json::Value::as_str)
        .or_else(|| message.get("reasoning").and_then(serde_json::Value::as_str))
        .filter(|value| !value.is_empty());
    let has_tool_calls = message
        .get("tool_calls")
        .filter(|value| !value.is_null())
        .is_some_and(|value| !value.as_array().is_none_or(|calls| calls.is_empty()));
    if !has_tool_calls
        && let Some(reasoning) = reasoning
    {
        content = format!("<think>{reasoning}</think>") + &content;
    }
    if !has_tool_calls {
        append_length_notice_if_needed(&mut content, json);
    }
    let raw_tool_calls = message
        .get("tool_calls")
        .filter(|value| !value.is_null());
    let tool_calls = raw_tool_calls
        .map(|value| {
            serde_json::from_value::<Vec<ToolCall>>(value.clone())
                .map_err(|error| anyhow::anyhow!("invalid LLM tool_calls payload: {error}"))
        })
        .transpose()?
        .unwrap_or_default();
    remember_openai_tool_thought_signatures(raw_tool_calls, &tool_calls);
    remember_openai_tool_reasoning(&tool_calls, reasoning);
    Ok(ToolChatCompletion {
        content,
        tool_calls,
        usage: parse_token_usage(json),
    })
}

fn parse_token_usage(json: &serde_json::Value) -> Option<TokenUsage> {
    json.get("usage").and_then(|usage| {
        TokenUsage {
            prompt_tokens: usage
                .get("prompt_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
            completion_tokens: usage
                .get("completion_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
            total_tokens: usage
                .get("total_tokens")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default(),
        }
        .normalized()
    })
}

/// Conversation manager with JSON persistence.
pub struct ConvStore {
    conversations: RwLock<HashMap<String, Conversation>>,
    file_path: String,
    save_lock: Mutex<()>,
}

impl ConvStore {
    /// Load or create conversation store.
    pub fn new(file_path: &str) -> Result<Self> {
        crate::persistence::restore_if_missing(std::path::Path::new(file_path))?;
        let conversations = if std::path::Path::new(file_path).exists() {
            let data = std::fs::read_to_string(file_path)?;
            let list: Vec<Conversation> = serde_json::from_str(&data)?;
            let list = list
                .into_iter()
                .map(|mut conversation| {
                    if conversation.tenant_id.is_empty() {
                        conversation.tenant_id = conversation.owner_id.clone();
                    }
                    if conversation.source.is_empty() {
                        conversation.source = default_conversation_source();
                    }
                    conversation
                })
                .collect::<Vec<_>>();
            list.into_iter().map(|c| (c.id.clone(), c)).collect()
        } else {
            HashMap::new()
        };

        let store = Self {
            conversations: RwLock::new(conversations),
            file_path: file_path.to_string(),
            save_lock: Mutex::new(()),
        };
        store.persist_current()?;
        Ok(store)
    }

    /// List all conversations.
    pub fn list(&self) -> Vec<Conversation> {
        self.conversations
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect()
    }

    /// List conversations owned by one user, newest first.
    pub fn list_for(&self, owner_id: &str) -> Vec<Conversation> {
        let mut conversations: Vec<Conversation> = self
            .conversations
            .read()
            .unwrap()
            .values()
            .filter(|conversation| {
                conversation.owner_id == owner_id && conversation.source == "chat"
            })
            .cloned()
            .collect();
        conversations.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        conversations
    }

    /// Count conversations owned by one user.
    pub fn count_for(&self, owner_id: &str) -> usize {
        self.conversations
            .read()
            .unwrap()
            .values()
            .filter(|conversation| {
                conversation.owner_id == owner_id && conversation.source == "chat"
            })
            .count()
    }

    /// List sessions belonging to a tenant, newest first.
    pub fn list_for_tenant(&self, tenant_id: &str) -> Vec<Conversation> {
        let mut conversations: Vec<Conversation> = self
            .conversations
            .read()
            .unwrap()
            .values()
            .filter(|conversation| conversation.tenant_id == tenant_id)
            .cloned()
            .collect();
        conversations.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        conversations
    }

    /// List one tenant's sessions for the requested source and optional canvas.
    pub fn list_for_tenant_source(
        &self,
        tenant_id: &str,
        source: &str,
        canvas_id: Option<&str>,
    ) -> Vec<Conversation> {
        let mut conversations: Vec<_> = self
            .conversations
            .read()
            .unwrap()
            .values()
            .filter(|conversation| {
                conversation.tenant_id == tenant_id
                    && conversation.source == source
                    && canvas_id.is_none_or(|id| conversation.canvas_id.as_deref() == Some(id))
            })
            .cloned()
            .collect();
        conversations.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        conversations
    }

    /// Create a new conversation.
    pub fn create(&self, name: &str) -> Result<Conversation> {
        self.create_for("", name)
    }

    /// Create a new conversation scoped to one owner.
    pub fn create_for(&self, owner_id: &str, name: &str) -> Result<Conversation> {
        self.create_for_tenant_settings(owner_id, owner_id, name, Vec::new(), None, None)
    }

    pub fn create_for_settings(
        &self,
        owner_id: &str,
        name: &str,
        kb_ids: Vec<String>,
        chat_model: Option<String>,
        embedding_model: Option<String>,
    ) -> Result<Conversation> {
        self.create_for_tenant_settings(
            owner_id,
            owner_id,
            name,
            kb_ids,
            chat_model,
            embedding_model,
        )
    }

    pub fn create_for_tenant_settings(
        &self,
        owner_id: &str,
        tenant_id: &str,
        name: &str,
        kb_ids: Vec<String>,
        chat_model: Option<String>,
        embedding_model: Option<String>,
    ) -> Result<Conversation> {
        let now = now_ms();
        let conv = Conversation {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            owner_id: owner_id.to_string(),
            tenant_id: tenant_id.to_string(),
            source: default_conversation_source(),
            canvas_id: None,
            app_id: None,
            kb_ids,
            chat_model,
            embedding_model,
            messages: vec![],
            duration_ms: 0,
            dsl: None,
            errors: None,
            version_title: None,
            created_at: now,
            updated_at: now,
        };
        self.mutate(|convs| {
            convs.insert(conv.id.clone(), conv.clone());
            Ok(conv)
        })
    }

    /// Bind a conversation to a chat app (RAGFlow 0.26.4 chat-app model).
    pub fn set_app_id(&self, id: &str, app_id: &str) -> Result<()> {
        self.mutate(|convs| {
            if let Some(c) = convs.get_mut(id) {
                c.app_id = Some(app_id.to_string());
            }
            Ok(())
        })
    }

    /// Agent sessions belonging to one canvas, in id order. The agent log list
    /// (`GET /api/v1/canvas/{id}/sessions`) sorts and paginates them itself,
    /// mirroring `API4ConversationService.get_list` filtering on `dialog_id`.
    pub fn list_agent_sessions(&self, canvas_id: &str) -> Vec<Conversation> {
        let mut sessions: Vec<Conversation> = self
            .conversations
            .read()
            .unwrap()
            .values()
            .filter(|conversation| {
                conversation.source == "agent"
                    && conversation.canvas_id.as_deref() == Some(canvas_id)
            })
            .cloned()
            .collect();
        sessions.sort_by(|left, right| left.id.cmp(&right.id));
        sessions
    }

    /// Record one agent run's DSL snapshot and error state (RAGFlow
    /// `Completion.save`: `conv.dsl = str(canvas)` and
    /// `conv.errors = canvas.error`). `errors` replaces the previous value, so
    /// a clean run clears an earlier failure.
    pub fn record_agent_run(
        &self,
        id: &str,
        dsl: &serde_json::Value,
        errors: Option<&str>,
    ) -> Result<()> {
        self.mutate(|conversations| {
            if let Some(conversation) = conversations.get_mut(id) {
                conversation.dsl = Some(dsl.clone());
                conversation.errors = errors.map(|error| error.to_string());
            }
            Ok(())
        })
    }

    /// Capture the canvas version title at session creation (RAGFlow
    /// `API4ConversationService.get_latest_version_title`).
    pub fn set_agent_version_title(&self, id: &str, title: &str) -> Result<()> {
        self.mutate(|conversations| {
            if let Some(conversation) = conversations.get_mut(id) {
                conversation.version_title = Some(title.to_string());
            }
            Ok(())
        })
    }

    /// Create a persisted agent session owned by the invoking user.
    pub fn create_agent_for(
        &self,
        owner_id: &str,
        tenant_id: &str,
        canvas_id: &str,
        name: &str,
        kb_ids: Vec<String>,
    ) -> Result<Conversation> {
        let now = now_ms();
        let conversation = Conversation {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.to_string(),
            owner_id: owner_id.to_string(),
            tenant_id: tenant_id.to_string(),
            source: "agent".into(),
            canvas_id: Some(canvas_id.to_string()),
            app_id: None,
            kb_ids,
            chat_model: None,
            embedding_model: None,
            messages: Vec::new(),
            duration_ms: 0,
            dsl: None,
            errors: None,
            version_title: None,
            created_at: now,
            updated_at: now,
        };
        self.mutate(|conversations| {
            conversations.insert(conversation.id.clone(), conversation.clone());
            Ok(conversation)
        })
    }

    /// Create the row that upstream `agent_api.py::create_agent_session` writes:
    /// the request's name, the canvas DSL snapshot, the canvas prologue seeded as
    /// the first assistant message and the latest version title.
    ///
    /// Upstream seeds `message: [{"role": "assistant", "content":
    /// canvas.get_prologue()}]` unconditionally, so an empty prologue still
    /// produces one empty assistant entry; `reference` starts empty and
    /// `source` is `agent`.
    pub fn create_agent_session(&self, seed: NewAgentSession<'_>) -> Result<Conversation> {
        let now = now_ms();
        let conversation = Conversation {
            id: uuid::Uuid::new_v4().to_string(),
            name: seed.name.to_string(),
            owner_id: seed.owner_id.to_string(),
            tenant_id: seed.tenant_id.to_string(),
            source: "agent".into(),
            canvas_id: Some(seed.canvas_id.to_string()),
            app_id: None,
            kb_ids: seed.kb_ids,
            chat_model: None,
            embedding_model: None,
            messages: vec![ChatMessage::new("assistant", seed.prologue)],
            duration_ms: 0,
            dsl: seed.dsl,
            errors: None,
            version_title: seed.version_title,
            created_at: now,
            updated_at: now,
        };
        self.mutate(|conversations| {
            conversations.insert(conversation.id.clone(), conversation.clone());
            Ok(conversation)
        })
    }

    /// Resume only the caller's agent session for exactly the same tenant/canvas.
    pub fn get_agent_for(
        &self,
        id: &str,
        owner_id: &str,
        tenant_id: &str,
        canvas_id: &str,
    ) -> Option<Conversation> {
        self.conversations
            .read()
            .unwrap()
            .get(id)
            .filter(|conversation| {
                conversation.owner_id == owner_id
                    && conversation.tenant_id == tenant_id
                    && conversation.source == "agent"
                    && conversation.canvas_id.as_deref() == Some(canvas_id)
            })
            .cloned()
    }

    /// Get a conversation by ID.
    pub fn get(&self, id: &str) -> Option<Conversation> {
        self.conversations.read().unwrap().get(id).cloned()
    }

    /// Get a conversation only when it belongs to the requested owner.
    pub fn get_for(&self, id: &str, owner_id: &str) -> Option<Conversation> {
        self.conversations
            .read()
            .unwrap()
            .get(id)
            .filter(|conversation| {
                conversation.owner_id == owner_id && conversation.source == "chat"
            })
            .cloned()
    }

    /// Add a message to a conversation.
    /// 清空会话消息。
    pub fn clear_messages(&self, id: &str) -> Result<bool> {
        self.mutate_if_changed(|conversations| {
            let Some(conversation) = conversations.get_mut(id) else {
                return Ok((false, false));
            };
            conversation.messages.clear();
            Ok((true, true))
        })
    }

    pub fn add_message(&self, id: &str, role: &str, content: &str) -> Result<()> {
        self.mutate_if_changed(|convs| {
            let Some(conv) = convs.get_mut(id) else {
                return Ok(((), false));
            };
            conv.messages.push(ChatMessage::new(role, content));
            conv.updated_at = now_ms();
            Ok(((), true))
        })
    }

    /// Atomically append a user/assistant exchange so persistence failure cannot
    /// leave half of a turn in conversation history.
    pub fn append_exchange(
        &self,
        id: &str,
        owner_id: &str,
        question: &str,
        answer: &str,
        citations: Vec<String>,
    ) -> Result<bool> {
        self.append_exchange_with_references(id, owner_id, question, answer, citations, Vec::new())
            .map(|message_id| message_id.is_some())
    }

    pub fn append_exchange_with_references(
        &self,
        id: &str,
        owner_id: &str,
        question: &str,
        answer: &str,
        citations: Vec<String>,
        references: Vec<ChunkReference>,
    ) -> Result<Option<String>> {
        self.append_exchange_with_settings(
            id,
            owner_id,
            ConversationExchange {
                question: question.into(),
                answer: answer.into(),
                citations,
                references,
                settings: None,
                duration_ms: 0,
                usage: None,
            },
        )
    }

    pub fn append_exchange_with_settings(
        &self,
        id: &str,
        owner_id: &str,
        exchange: ConversationExchange,
    ) -> Result<Option<String>> {
        self.append_exchange_with_settings_id(id, owner_id, exchange, new_message_id())
    }

    /// Persist an exchange using the run-scoped message id already exposed in
    /// Agent SSE frames.
    pub fn append_exchange_with_settings_id(
        &self,
        id: &str,
        owner_id: &str,
        exchange: ConversationExchange,
        message_id: String,
    ) -> Result<Option<String>> {
        let created_at = now_ms();
        self.mutate_if_changed(|conversations| {
            let Some(conversation) = conversations
                .get_mut(id)
                .filter(|conversation| conversation.owner_id == owner_id)
            else {
                return Ok((None, false));
            };
            let mut user_message = ChatMessage::new("user", exchange.question);
            user_message.id = message_id.clone();
            user_message.created_at = created_at;
            conversation.messages.push(user_message);
            let mut assistant_message = ChatMessage::new("assistant", exchange.answer);
            assistant_message.id = message_id.clone();
            assistant_message.citations = Some(exchange.citations);
            assistant_message.references = exchange.references;
            assistant_message.usage = exchange.usage.and_then(TokenUsage::normalized);
            assistant_message.created_at = created_at;
            conversation.messages.push(assistant_message);
            if let Some((kb_ids, chat_model, embedding_model)) = exchange.settings {
                conversation.kb_ids = kb_ids;
                conversation.chat_model = chat_model;
                conversation.embedding_model = embedding_model;
            }
            conversation.duration_ms = conversation
                .duration_ms
                .saturating_add(exchange.duration_ms);
            conversation.updated_at = now_ms();
            Ok((Some(message_id), true))
        })
    }

    pub fn feedback_target(
        &self,
        conversation_id: &str,
        owner_id: &str,
        message_id: &str,
    ) -> Option<MessageFeedbackTarget> {
        let conversations = self.conversations.read().unwrap();
        let conversation = conversations.get(conversation_id).filter(|conversation| {
            conversation.owner_id == owner_id && conversation.source == "chat"
        })?;
        let message = conversation
            .messages
            .iter()
            .find(|message| message.id == message_id && message.role == "assistant")?;
        Some(MessageFeedbackTarget {
            prior_thumb: message.thumbup,
            prior_feedback: message.feedback.clone(),
            references: message.references.clone(),
        })
    }

    pub fn update_message_feedback(
        &self,
        conversation_id: &str,
        owner_id: &str,
        message_id: &str,
        expected_prior: Option<bool>,
        thumbup: bool,
        feedback: Option<String>,
    ) -> Result<bool> {
        self.mutate_if_changed(|conversations| {
            let Some(conversation) =
                conversations
                    .get_mut(conversation_id)
                    .filter(|conversation| {
                        conversation.owner_id == owner_id && conversation.source == "chat"
                    })
            else {
                return Ok((false, false));
            };
            let Some(message) = conversation
                .messages
                .iter_mut()
                .find(|message| message.id == message_id && message.role == "assistant")
            else {
                return Ok((false, false));
            };
            if message.thumbup != expected_prior {
                anyhow::bail!("Message feedback changed concurrently");
            }
            let normalized_feedback = if thumbup {
                None
            } else {
                feedback.filter(|value| !value.trim().is_empty())
            };
            let changed =
                message.thumbup != Some(thumbup) || message.feedback != normalized_feedback;
            message.thumbup = Some(thumbup);
            message.feedback = normalized_feedback;
            if changed {
                conversation.updated_at = now_ms();
            }
            Ok((true, changed))
        })
    }

    pub fn rename_for(
        &self,
        conversation_id: &str,
        owner_id: &str,
        name: &str,
    ) -> Result<Option<Conversation>> {
        let name = name.trim();
        if name.is_empty() {
            anyhow::bail!("Conversation name cannot be empty");
        }
        let name: String = name.chars().take(255).collect();
        self.mutate_if_changed(|conversations| {
            let Some(conversation) =
                conversations
                    .get_mut(conversation_id)
                    .filter(|conversation| {
                        conversation.owner_id == owner_id && conversation.source == "chat"
                    })
            else {
                return Ok((None, false));
            };
            let changed = conversation.name != name;
            if changed {
                conversation.name = name;
                conversation.updated_at = now_ms();
            }
            Ok((Some(conversation.clone()), changed))
        })
    }

    pub fn bind_settings_for(
        &self,
        conversation_id: &str,
        owner_id: &str,
        kb_ids: Vec<String>,
        chat_model: Option<String>,
        embedding_model: Option<String>,
    ) -> Result<Option<Conversation>> {
        self.mutate_if_changed(|conversations| {
            let Some(conversation) =
                conversations
                    .get_mut(conversation_id)
                    .filter(|conversation| {
                        conversation.owner_id == owner_id && conversation.source == "chat"
                    })
            else {
                return Ok((None, false));
            };
            let changed = conversation.kb_ids != kb_ids
                || conversation.chat_model != chat_model
                || conversation.embedding_model != embedding_model;
            if changed {
                conversation.kb_ids = kb_ids;
                conversation.chat_model = chat_model;
                conversation.embedding_model = embedding_model;
                conversation.updated_at = now_ms();
            }
            Ok((Some(conversation.clone()), changed))
        })
    }

    pub fn regeneration_target(
        &self,
        conversation_id: &str,
        owner_id: &str,
        message_id: &str,
    ) -> Option<RegenerationTarget> {
        let conversations = self.conversations.read().unwrap();
        let conversation = conversations.get(conversation_id).filter(|conversation| {
            conversation.owner_id == owner_id && conversation.source == "chat"
        })?;
        let assistant_index = conversation
            .messages
            .iter()
            .position(|message| message.id == message_id && message.role == "assistant")?;
        if assistant_index == 0 {
            return None;
        }
        let question = &conversation.messages[assistant_index - 1];
        if question.role != "user" || question.id != message_id {
            return None;
        }
        Some(RegenerationTarget {
            question: question.content.clone(),
            prior_answer: conversation.messages[assistant_index].content.clone(),
            history: conversation.messages[..assistant_index - 1].to_vec(),
            kb_ids: conversation.kb_ids.clone(),
            chat_model: conversation.chat_model.clone(),
            embedding_model: conversation.embedding_model.clone(),
        })
    }

    pub fn replace_assistant_message(
        &self,
        conversation_id: &str,
        owner_id: &str,
        message_id: &str,
        replacement: AssistantMessageReplacement,
    ) -> Result<bool> {
        self.mutate_if_changed(|conversations| {
            let Some(conversation) =
                conversations
                    .get_mut(conversation_id)
                    .filter(|conversation| {
                        conversation.owner_id == owner_id && conversation.source == "chat"
                    })
            else {
                return Ok((false, false));
            };
            let Some(message) = conversation
                .messages
                .iter_mut()
                .find(|message| message.id == message_id && message.role == "assistant")
            else {
                return Ok((false, false));
            };
            if message.content != replacement.expected_prior_answer {
                anyhow::bail!("Assistant message changed concurrently");
            }
            message.content = replacement.answer;
            message.citations = Some(replacement.citations);
            message.references = replacement.references;
            message.thumbup = None;
            message.feedback = None;
            message.usage = replacement.usage.and_then(TokenUsage::normalized);
            message.created_at = now_ms();
            conversation.kb_ids = replacement.kb_ids;
            conversation.chat_model = replacement.chat_model;
            conversation.embedding_model = replacement.embedding_model;
            conversation.updated_at = now_ms();
            Ok((true, true))
        })
    }

    pub fn delete_message_pair_for(
        &self,
        conversation_id: &str,
        owner_id: &str,
        message_id: &str,
    ) -> Result<Option<Conversation>> {
        self.mutate_if_changed(|conversations| {
            let Some(conversation) =
                conversations
                    .get_mut(conversation_id)
                    .filter(|conversation| {
                        conversation.owner_id == owner_id && conversation.source == "chat"
                    })
            else {
                return Ok((None, false));
            };
            let Some(user_index) = conversation
                .messages
                .iter()
                .position(|message| message.id == message_id && message.role == "user")
            else {
                return Ok((None, false));
            };
            let assistant_index = user_index + 1;
            if conversation
                .messages
                .get(assistant_index)
                .is_none_or(|message| message.id != message_id || message.role != "assistant")
            {
                anyhow::bail!("Conversation message pair is inconsistent");
            }
            conversation.messages.drain(user_index..=assistant_index);
            conversation.updated_at = now_ms();
            Ok((Some(conversation.clone()), true))
        })
    }

    /// Delete an owned conversation atomically.
    pub fn delete_for(&self, id: &str, owner_id: &str) -> Result<bool> {
        self.mutate_if_changed(|convs| {
            let removed = convs.get(id).is_some_and(|conversation| {
                conversation.owner_id == owner_id
                    && matches!(conversation.source.as_str(), "chat" | "agent")
            });
            if removed {
                convs.remove(id);
            }
            Ok((removed, removed))
        })
    }

    fn mutate<T>(
        &self,
        mutation: impl FnOnce(&mut HashMap<String, Conversation>) -> Result<T>,
    ) -> Result<T> {
        self.mutate_if_changed(|conversations| mutation(conversations).map(|value| (value, true)))
    }

    fn mutate_if_changed<T>(
        &self,
        mutation: impl FnOnce(&mut HashMap<String, Conversation>) -> Result<(T, bool)>,
    ) -> Result<T> {
        let _save_guard = self.save_lock.lock().unwrap();
        let mut conversations = self.conversations.write().unwrap();
        let previous = conversations.clone();
        let (value, changed) = mutation(&mut conversations)?;
        if !changed {
            return Ok(value);
        }
        let snapshot: Vec<Conversation> = conversations.values().cloned().collect();
        if let Err(error) = self.persist(&snapshot) {
            *conversations = previous;
            return Err(error);
        }
        Ok(value)
    }

    fn persist_current(&self) -> Result<()> {
        let _save_guard = self.save_lock.lock().unwrap();
        let conversations: Vec<Conversation> = self
            .conversations
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect();
        self.persist(&conversations)
    }

    fn persist(&self, conversations: &[Conversation]) -> Result<()> {
        let data = serde_json::to_vec_pretty(conversations)?;
        crate::persistence::atomic_write(std::path::Path::new(&self.file_path), &data)
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn new_message_id() -> String {
    uuid::Uuid::new_v4().to_string()
}



// ── Model factory (rag/llm/__init__.py + module Base abstractions) ──

/// Model capability kinds — mirrors RAGFlow `MODULE_MAPPING` keys
/// (`chat_model`, `embedding_model`, `rerank_model`, `ocr_model`,
/// `cv_model`, `sequence2txt_model`, `tts_model`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelKind {
    Chat,
    Embedding,
    Rerank,
    Ocr,
    Cv,
    Seq2txt,
    Tts,
}

impl ModelKind {
    /// RAGFlow `MODULE_MAPPING` module name for this kind.
    pub const fn module_name(self) -> &'static str {
        match self {
            Self::Chat => "chat_model",
            Self::Embedding => "embedding_model",
            Self::Rerank => "rerank_model",
            Self::Ocr => "ocr_model",
            Self::Cv => "cv_model",
            Self::Seq2txt => "sequence2txt_model",
            Self::Tts => "tts_model",
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Embedding => "embedding",
            Self::Rerank => "rerank",
            Self::Ocr => "ocr",
            Self::Cv => "cv",
            Self::Seq2txt => "seq2txt",
            Self::Tts => "tts",
        }
    }
}

/// All model kinds, in RAGFlow module order.
pub const MODEL_KINDS: [ModelKind; 7] = [
    ModelKind::Chat,
    ModelKind::Embedding,
    ModelKind::Rerank,
    ModelKind::Seq2txt,
    ModelKind::Tts,
    ModelKind::Ocr,
    ModelKind::Cv,
];

/// Chat model abstraction — RAGFlow `chat_model.Base` (async_chat /
/// async_chat_streamly). RayRAG's chat backends are all OpenAI-compatible.
#[async_trait::async_trait]
pub trait ChatModel: Send + Sync {
    /// Model name (RAGFlow `Base.model_name`).
    fn model_name(&self) -> &str;
    /// Max context length in tokens (RAGFlow `Base.max_length`, default 8192).
    fn max_length(&self) -> usize {
        8192
    }
    /// One-shot chat: system prompt + history → answer text.
    async fn chat(&self, system: &str, history: &[ChatMessage]) -> Result<String>;
    /// One-shot chat with per-call generation overrides.
    ///
    /// The default deliberately delegates to [`ChatModel::chat`] and ignores
    /// the patch so existing non-OpenAI/fake implementations remain source
    /// compatible. Backends that support request-scoped generation settings
    /// override this method; [`LlmClient`] forwards the patch to its
    /// OpenAI-compatible completion request.
    async fn chat_with_generation(
        &self,
        system: &str,
        history: &[ChatMessage],
        _generation: GenerationParamsPatch,
    ) -> Result<String> {
        self.chat(system, history).await
    }
    /// Streaming chat, delivering each SSE delta to `on_chunk`.
    async fn chat_stream(
        &self,
        system: &str,
        history: &[ChatMessage],
        on_chunk: Box<dyn for<'a> FnMut(&'a str) + Send>,
    ) -> Result<String>;
}

#[async_trait::async_trait]
impl ChatModel for LlmClient {
    fn model_name(&self) -> &str {
        LlmClient::model_name(self)
    }

    async fn chat(&self, system: &str, history: &[ChatMessage]) -> Result<String> {
        let mut messages = Vec::with_capacity(history.len() + 1);
        messages.push(ChatMessage::new("system", system));
        messages.extend(history.iter().cloned());
        Ok(self.chat_completion(&messages).await?.content)
    }

    async fn chat_with_generation(
        &self,
        system: &str,
        history: &[ChatMessage],
        generation: GenerationParamsPatch,
    ) -> Result<String> {
        let mut messages = Vec::with_capacity(history.len() + 1);
        messages.push(ChatMessage::new("system", system));
        messages.extend(history.iter().cloned());
        Ok(self
            .chat_completion_with_generation(&messages, generation)
            .await?
            .content)
    }

    async fn chat_stream(
        &self,
        system: &str,
        history: &[ChatMessage],
        on_chunk: Box<dyn for<'a> FnMut(&'a str) + Send>,
    ) -> Result<String> {
        let mut messages = Vec::with_capacity(history.len() + 1);
        messages.push(ChatMessage::new("system", system));
        messages.extend(history.iter().cloned());
        let mut on_chunk = on_chunk;
        self.chat_stream_impl(&messages, GenerationParamsPatch::default(), &mut on_chunk)
            .await
    }
}

/// OCR model abstraction — RAGFlow `ocr_model.Base.parse_pdf`.
#[async_trait::async_trait]
pub trait OcrModel: Send + Sync {
    fn model_name(&self) -> &str;
    /// Parse a PDF file into extracted text.
    async fn parse_pdf(&self, filepath: &str) -> Result<String>;
}

/// Computer-vision model abstraction — RAGFlow `cv_model.Base`.
#[async_trait::async_trait]
pub trait CvModel: Send + Sync {
    fn model_name(&self) -> &str;
    /// Describe an image (raw bytes) in natural language.
    async fn describe(&self, image: &[u8]) -> Result<String>;
    /// Describe an image with a custom prompt.
    async fn describe_with_prompt(&self, image: &[u8], prompt: &str) -> Result<String>;
    /// Describe several images (e.g. representative video frames) in one
    /// request, mirroring RAGFlow `cv_model.Base._describe_video_frame`.
    async fn describe_images(&self, _images: &[Vec<u8>], _prompt: &str) -> Result<String> {
        anyhow::bail!(
            "model '{}' does not support multi-image description",
            self.model_name()
        )
    }
    /// Describe representative video frames; defaults to sending them as a
    /// multi-image request with the upstream video-frame preamble.
    async fn describe_video_frames(&self, frames: &[Vec<u8>], prompt: &str) -> Result<String> {
        if frames.is_empty() {
            anyhow::bail!("video frame description requires at least one frame");
        }
        let prompt = prompt.trim();
        let prompt = if prompt.is_empty() {
            crate::vision::DEFAULT_VIDEO_PROMPT
        } else {
            prompt
        };
        let prompt = format!("{}\n\n{prompt}", crate::vision::VIDEO_FRAMES_PREFIX);
        self.describe_images(frames, &prompt).await
    }
}

/// Speech-to-text model abstraction — RAGFlow `sequence2txt_model.Base`.
#[async_trait::async_trait]
pub trait Seq2txtModel: Send + Sync {
    fn model_name(&self) -> &str;
    /// Transcribe an audio file into text.
    async fn transcription(&self, audio_path: &str) -> Result<String>;
}

/// Text-to-speech model abstraction — RAGFlow `tts_model.Base`.
#[async_trait::async_trait]
pub trait TtsModel: Send + Sync {
    fn model_name(&self) -> &str;
    /// Synthesize speech; returns audio bytes.
    async fn tts(&self, text: &str) -> Result<Vec<u8>>;
}

/// OpenAI-compatible computer-vision model (chat completions with
/// image_url content parts) — mirrors `cv_model.GptV4` family.
pub struct OpenAiCvModel {
    client: LlmClient,
    lang: String,
}

/// `vision_llm_describe_prompt.md` — default PDF page transcription prompt
/// used by RAGFlow `cv_model.Base.describe` (GptV4 family). The
/// `deepdoc/vision` local-ONNX recognizers only produce raw text runs; this
/// LLM prompt is what turns a rendered page image into clean Markdown, and
/// is the CvModel counterpart of the same constant in `crate::vision`.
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

impl OpenAiCvModel {
    pub fn new(client: LlmClient, lang: &str) -> Self {
        Self {
            client,
            lang: lang.to_string(),
        }
    }

    fn vision_messages(&self, prompt: &str, image_b64: &str) -> serde_json::Value {
        serde_json::json!([{
            "role": "user",
            "content": [
                {"type": "text", "text": prompt},
                {"type": "image_url", "image_url": {
                    "url": format!("data:image/png;base64,{image_b64}")
                }}
            ]
        }])
    }

    async fn describe_images_raw(&self, images: &[Vec<u8>], prompt: &str) -> Result<String> {
        if images.is_empty() {
            anyhow::bail!("vision request requires at least one image");
        }
        let prompt = if prompt.trim().is_empty() {
            format!("Describe this image in {}.", self.lang)
        } else {
            prompt.to_string()
        };
        let mut content = Vec::with_capacity(images.len() + 1);
        content.push(serde_json::json!({"type": "text", "text": prompt}));
        for image in images {
            content.push(serde_json::json!({
                "type": "image_url",
                "image_url": {"url": format!("data:image/png;base64,{}", base64_encode(image))}
            }));
        }
        let body = serde_json::json!({
            "model": self.client.model_name(),
            "messages": [{"role": "user", "content": content}],
            "max_tokens": 512,
        });
        let json = self.client.chat_raw(body).await?;
        Ok(json["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or_default()
            .to_string())
    }

    /// Describe an image as a rendered document page — RAGFlow
    /// `cv_model.Base.describe` semantics with the full
    /// `vision_llm_describe_prompt.md` transcription prompt (the
    /// `deepdoc/vision` layout/OCR recognizers already extracted the text
    /// runs; this is the page-level Markdown pass).
    pub async fn describe_page(&self, image: &[u8]) -> Result<String> {
        self.describe_with_prompt(image, VISION_LLM_DESCRIBE_PROMPT)
            .await
    }

    /// Describe a figure (chart / screenshot) — RAGFlow
    /// `vision_llm_figure_describe_prompt.md`, the CvModel-side entry of
    /// the `deepdoc/vision` figure semantics (the figure parser routes
    /// cropped `figure` layout blocks through this prompt).
    pub async fn describe_figure(&self, image: &[u8]) -> Result<String> {
        let prompt = crate::parser::figure::figure_describe_prompt();
        self.describe_with_prompt(image, &prompt).await
    }

    /// Describe a figure with surrounding document context — RAGFlow
    /// `vision_llm_figure_describe_prompt_with_context.md`. Context is only
    /// used to disambiguate terms visible in the image; when both sides are
    /// empty this falls back to the plain figure prompt, mirroring
    /// `figure_parser.py VisionFigureParser.process`.
    pub async fn describe_figure_with_context(
        &self,
        image: &[u8],
        context_above: &str,
        context_below: &str,
    ) -> Result<String> {
        let prompt = if context_above.is_empty() && context_below.is_empty() {
            crate::parser::figure::figure_describe_prompt()
        } else {
            crate::parser::figure::figure_describe_prompt_with_context(context_above, context_below)
        };
        self.describe_with_prompt(image, &prompt).await
    }
}

#[async_trait::async_trait]
impl CvModel for OpenAiCvModel {
    fn model_name(&self) -> &str {
        self.client.model_name()
    }

    async fn describe(&self, image: &[u8]) -> Result<String> {
        self.describe_with_prompt(image, "").await
    }

    async fn describe_with_prompt(&self, image: &[u8], prompt: &str) -> Result<String> {
        let prompt = if prompt.trim().is_empty() {
            format!("Describe this image in {}.", self.lang)
        } else {
            prompt.to_string()
        };
        let body = serde_json::json!({
            "model": self.client.model_name(),
            "messages": self.vision_messages(&prompt, &base64_encode(image)),
            "max_tokens": 512,
        });
        let json = self.client.chat_raw(body).await?;
        Ok(json["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or_default()
            .to_string())
    }

    async fn describe_images(&self, images: &[Vec<u8>], prompt: &str) -> Result<String> {
        self.describe_images_raw(images, prompt).await
    }
}

/// OpenAI-compatible speech-to-text model (`/audio/transcriptions`) —
/// mirrors `sequence2txt_model.GPTSeq2txt` (whisper family).
pub struct OpenAiSeq2txtModel {
    client: LlmClient,
}

impl OpenAiSeq2txtModel {
    pub fn new(client: LlmClient) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl Seq2txtModel for OpenAiSeq2txtModel {
    fn model_name(&self) -> &str {
        self.client.model_name()
    }

    async fn transcription(&self, audio_path: &str) -> Result<String> {
        let bytes = std::fs::read(audio_path)?;
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name("audio.mp3")
            .mime_str("audio/mpeg")?;
        let form = reqwest::multipart::Form::new()
            .text("model", self.client.model_name().to_string())
            .part("file", part);
        let url = format!("{}/audio/transcriptions", self.client.api_base());
        let json = self.client.raw_post_multipart(&url, form).await?;
        Ok(json["text"].as_str().unwrap_or_default().to_string())
    }
}

/// OpenAI-compatible text-to-speech model (`/audio/speech`) — mirrors
/// `tts_model.OpenAITTS`.
pub struct OpenAiTtsModel {
    client: LlmClient,
    voice: String,
}

impl OpenAiTtsModel {
    pub fn new(client: LlmClient, voice: &str) -> Self {
        Self {
            client,
            voice: voice.to_string(),
        }
    }
}

#[async_trait::async_trait]
impl TtsModel for OpenAiTtsModel {
    fn model_name(&self) -> &str {
        self.client.model_name()
    }

    async fn tts(&self, text: &str) -> Result<Vec<u8>> {
        let body = serde_json::json!({
            "model": self.client.model_name(),
            "input": text,
            "voice": self.voice,
        });
        let url = format!("{}/audio/speech", self.client.api_base());
        self.client.raw_post_bytes(&url, &body).await
    }
}

/// Stub for model kinds with no Rust backend yet (OCR needs Python-side
/// MinerU/Paddle). Implements the remaining traits and fails with a clear
/// error, mirroring RAGFlow's factory returning no class for unknown kinds.
pub struct UnsupportedModel {
    kind: &'static str,
    model: String,
    detail: Option<String>,
}

impl UnsupportedModel {
    pub fn new(kind: &'static str, model: &str) -> Self {
        Self {
            kind,
            model: model.to_string(),
            detail: None,
        }
    }

    /// Stub that carries the factory/configuration error so it surfaces when
    /// the model is actually invoked (the factory itself returns a `Box`).
    pub fn with_detail(kind: &'static str, model: &str, detail: impl Into<String>) -> Self {
        Self {
            kind,
            model: model.to_string(),
            detail: Some(detail.into()),
        }
    }

    fn error(&self) -> anyhow::Error {
        match &self.detail {
            Some(detail) => anyhow::anyhow!(
                "model kind '{}' (model '{}') is not available: {}",
                self.kind,
                self.model,
                detail
            ),
            None => anyhow::anyhow!(
                "model kind '{}' (model '{}') has no Rust backend yet",
                self.kind,
                self.model
            ),
        }
    }
}

#[async_trait::async_trait]
impl OcrModel for UnsupportedModel {
    fn model_name(&self) -> &str {
        &self.model
    }
    async fn parse_pdf(&self, _filepath: &str) -> Result<String> {
        Err(self.error())
    }
}

#[async_trait::async_trait]
impl CvModel for UnsupportedModel {
    fn model_name(&self) -> &str {
        &self.model
    }
    async fn describe(&self, _image: &[u8]) -> Result<String> {
        Err(self.error())
    }
    async fn describe_with_prompt(&self, _image: &[u8], _prompt: &str) -> Result<String> {
        Err(self.error())
    }
}

#[async_trait::async_trait]
impl Seq2txtModel for UnsupportedModel {
    fn model_name(&self) -> &str {
        &self.model
    }
    async fn transcription(&self, _audio_path: &str) -> Result<String> {
        Err(self.error())
    }
}

#[async_trait::async_trait]
impl TtsModel for UnsupportedModel {
    fn model_name(&self) -> &str {
        &self.model
    }
    async fn tts(&self, _text: &str) -> Result<Vec<u8>> {
        Err(self.error())
    }
}

/// Resolve a model API base URL: explicit override > provider default
/// (RAGFlow `FACTORY_DEFAULT_BASE_URL`) > global fallback.
fn resolve_base_url(provider: &str, api_base: Option<&str>, fallback: &str) -> String {
    api_base
        .map(str::to_string)
        .or_else(|| crate::providers::provider_default_base(provider, provider))
        .unwrap_or_else(|| fallback.to_string())
}

/// Normalize a provider name/id for factory dispatch (`Fish Audio` /
/// `fish_audio` / `fish-audio` all match).
fn provider_key(provider: &str) -> String {
    provider.trim().to_ascii_lowercase().replace(['_', ' '], "-")
}

/// Explicit override or the provider preset base, when either is configured.
fn configured_provider_base(provider: &str, api_base: Option<&str>) -> Option<String> {
    api_base
        .map(str::to_string)
        .or_else(|| crate::providers::provider_default_base(provider, provider))
}

fn is_tongyi_provider(key: &str) -> bool {
    matches!(
        key,
        "tongyi-qianwen" | "tongyi" | "dashscope" | "qwen" | "qianwen"
    )
}

fn ocr_provider_supported(provider: &str) -> bool {
    matches!(
        provider_key(provider).as_str(),
        "mineru"
            | "paddleocr"
            | "paddle-ocr"
            | "opendataloader"
            | "opendata-loader"
            | "somark"
            | "so-mark"
            | "mistral"
            | "mistral-ocr"
    )
}

/// Create a chat model for a provider — RAGFlow `ChatModel[_FACTORY_NAME]`.
/// All RayRAG chat backends are OpenAI-compatible; the provider only selects
/// the default base URL when none is given.
pub fn chat_model_for(
    provider: &str,
    api_key: &str,
    model: &str,
    api_base: Option<&str>,
) -> Box<dyn ChatModel> {
    let config = LlmConfig {
        api_base: resolve_base_url(provider, api_base, "https://api.openai.com/v1"),
        api_key: api_key.to_string(),
        model: model.to_string(),
        ..LlmConfig::default()
    };
    Box::new(LlmClient::new(config))
}

/// Create an embedding model for a provider — RAGFlow
/// `EmbeddingModel[_FACTORY_NAME]` (OpenAI-compatible family).
pub fn embedding_model_for(
    provider: &str,
    api_key: &str,
    model: &str,
    api_base: Option<&str>,
) -> Result<Box<dyn crate::embed::Embedder>> {
    if provider.eq_ignore_ascii_case("builtin") {
        anyhow::bail!(
            "Builtin embedding requires a local model path; use embed::local_embedder() instead"
        );
    }
    let base = resolve_base_url(provider, api_base, "https://api.openai.com/v1");
    Ok(Box::new(
        crate::embed::OpenAIEmbedder::new(&base, api_key, model).with_provider(provider),
    ))
}

/// Create a rerank model for a provider — RAGFlow
/// `RerankModel[_FACTORY_NAME]` (Cohere-compatible `/v1/rerank` family).
pub fn rerank_model_for(
    provider: &str,
    api_key: &str,
    model: &str,
    api_base: Option<&str>,
) -> Result<Box<dyn crate::rerank::Reranker>> {
    // `model` used to be discarded (`let _ = model;`): the instance's rerank model
    // reached the endpoint only as a name the endpoint had to guess.
    let base = resolve_base_url(provider, api_base, "http://127.0.0.1:8899");
    let mut reranker = crate::rerank::RemoteReranker::new(&base).with_provider(provider);
    if !api_key.is_empty() {
        reranker = reranker.with_api_key(api_key);
    }
    if !model.trim().is_empty() {
        reranker = reranker.with_model(model);
    }
    Ok(Box::new(reranker))
}

/// Create a computer-vision model for a provider — RAGFlow
/// `CvModel[_FACTORY_NAME]` (GptV4 family).
pub fn cv_model_for(
    provider: &str,
    api_key: &str,
    model: &str,
    api_base: Option<&str>,
) -> Box<dyn CvModel> {
    let base = resolve_base_url(provider, api_base, "https://api.openai.com/v1");
    if crate::vision::vision_client_supports(&base, api_key, provider) {
        return Box::new(crate::vision::VisionClient::new(crate::vision::VisionConfig {
            api_base: base,
            api_key: api_key.to_string(),
            model: model.to_string(),
            lang: "Chinese".to_string(),
        }));
    }
    let client = LlmClient::new(LlmConfig {
        api_base: base,
        api_key: api_key.to_string(),
        model: model.to_string(),
        ..LlmConfig::default()
    });
    Box::new(OpenAiCvModel::new(client, "Chinese"))
}

/// Create a speech-to-text model for a provider — RAGFlow
/// `Seq2txtModel[_FACTORY_NAME]`: native GreenPT `/listen`, DashScope
/// Qwen/Fun-ASR-Flash, Zhipu WAV/MP3, Tencent Cloud TC3 and the
/// OpenAI-compatible `/audio/transcriptions` family.
pub fn seq2txt_model_for(
    provider: &str,
    api_key: &str,
    model: &str,
    api_base: Option<&str>,
) -> Box<dyn Seq2txtModel> {
    let key = provider_key(provider);
    let base = resolve_base_url(provider, api_base, "https://api.openai.com/v1");
    let provider_base = configured_provider_base(provider, api_base);
    let built: Result<Box<dyn Seq2txtModel>> = match key.as_str() {
        "greenpt" => GreenPtAsrModel::new(provider_base.as_deref(), api_key, model)
            .map(|model| Box::new(model) as Box<dyn Seq2txtModel>),
        "tencent-cloud" | "tencentcloud" => {
            // The Tencent Cloud preset base is the Hunyuan chat endpoint;
            // ASR must use its own asr.tencentcloudapi.com default unless the
            // caller passed an explicit api_base.
            TencentCloudAsrModel::from_key(api_key, model, api_base)
                .map(|model| Box::new(model) as Box<dyn Seq2txtModel>)
        }
        k if is_tongyi_provider(k) => Ok(Box::new(QwenAsrModel::new(
            provider_base.as_deref(),
            api_key,
            model,
        ))),
        "zhipu-ai" | "zhipu" | "zhipuai" | "glm" => Ok(Box::new(ZhipuAsrModel::new(
            provider_base.as_deref(),
            api_key,
            model,
        ))),
        "ragcon" => return Box::new(UnsupportedModel::new("seq2txt", model)),
        "azure-openai" => {
            return Box::new(UnsupportedModel::with_detail(
                "seq2txt",
                model,
                "Azure OpenAI ASR uses the Azure deployment endpoint, which is not implemented yet",
            ));
        }
        _ => {
            let protocol = match key.as_str() {
                "gpustack" => AsrProtocol::GpuStack,
                "xinference" => AsrProtocol::Xinference,
                "funasr" => AsrProtocol::FunAsr,
                "new-api" | "newapi" => AsrProtocol::NewApi,
                _ => AsrProtocol::OpenAi,
            };
            Ok(Box::new(CompatAsrModel::new(
                &base,
                api_key,
                model,
                None,
                protocol,
            )))
        }
    };
    match built {
        Ok(model) => model,
        Err(error) => Box::new(UnsupportedModel::with_detail(
            "seq2txt",
            model,
            format!("{error:#}"),
        )),
    }
}

/// Create a text-to-speech model for a provider — RAGFlow
/// `TTSModel[_FACTORY_NAME]`: Fish Audio, Qwen/DashScope, Zhipu and the
/// OpenAI-compatible `/audio/speech` family (StepFun / SiliconFlow /
/// GPUStack / Xinference / Ollama variants included).
pub fn tts_model_for(
    provider: &str,
    api_key: &str,
    model: &str,
    api_base: Option<&str>,
) -> Box<dyn TtsModel> {
    let key = provider_key(provider);
    let base = resolve_base_url(provider, api_base, "https://api.openai.com/v1");
    let explicit_voice = std::env::var("RAYRAG_TTS_VOICE")
        .ok()
        .map(|voice| voice.trim().to_string())
        .filter(|voice| !voice.is_empty());
    let voice = if is_tongyi_provider(&key)
        || matches!(key.as_str(), "siliconflow" | "siliconflow-intl" | "ollama")
    {
        explicit_voice.clone().unwrap_or_default()
    } else {
        crate::audio::tts_voice_for(&base, model)
    };
    let protocol = match key.as_str() {
        "stepfun" => TtsProtocol::StepFun,
        "siliconflow" | "siliconflow-intl" => TtsProtocol::SiliconFlow,
        "gpustack" => TtsProtocol::GpuStack,
        "xinference" => TtsProtocol::Xinference,
        "ollama" => TtsProtocol::Ollama,
        _ => TtsProtocol::OpenAi,
    };
    match key.as_str() {
        "fish-audio" | "fishaudio" => {
            let fish_base = configured_provider_base(provider, api_base);
            match FishAudioTtsModel::from_key(api_key, model, fish_base.as_deref()) {
                Ok(model) => Box::new(model),
                Err(error) => Box::new(UnsupportedModel::with_detail(
                    "tts",
                    model,
                    format!("{error:#}"),
                )),
            }
        }
        "zhipu-ai" | "zhipu" | "zhipuai" | "glm" => Box::new(ZhipuTtsModel::new(
            api_base,
            api_key,
            model,
            explicit_voice.as_deref(),
        )),
        "ragcon" | "xunfei-spark" | "xunfei" | "spark" => {
            Box::new(UnsupportedModel::new("tts", model))
        }
        k if is_tongyi_provider(k) => {
            let qwen_base = configured_provider_base(provider, api_base);
            Box::new(QwenTtsModel::new(
                qwen_base.as_deref(),
                api_key,
                model,
                &voice,
            ))
        }
        _ => Box::new(HttpTtsModel::new(&base, api_key, model, &voice, protocol)),
    }
}

/// Create an OCR model for a provider — RAGFlow `OcrModel[_FACTORY_NAME]`.
/// MinerU / PaddleOCR / OpenDataLoader / SoMark / Mistral OCR reuse the
/// production parser clients; a missing configuration or an unknown provider
/// returns a stub that reports the exact error when invoked.
pub fn ocr_model_for(
    provider: &str,
    api_key: &str,
    model: &str,
    api_base: Option<&str>,
) -> Box<dyn OcrModel> {
    let base = configured_provider_base(provider, api_base);
    let built: Result<Box<dyn OcrModel>> = match provider_key(provider).as_str() {
        "mineru" => MinerUOcrModel::from_key(api_key, model, base.as_deref())
            .map(|model| Box::new(model) as Box<dyn OcrModel>),
        "paddleocr" | "paddle-ocr" => {
            PaddleOcrOcrModel::from_key(api_key, model, base.as_deref())
                .map(|model| Box::new(model) as Box<dyn OcrModel>)
        }
        "opendataloader" | "opendata-loader" => {
            OpenDataLoaderOcrModel::from_key(api_key, model, base.as_deref())
                .map(|model| Box::new(model) as Box<dyn OcrModel>)
        }
        "somark" | "so-mark" => SoMarkOcrModel::from_key(api_key, model, base.as_deref())
            .map(|model| Box::new(model) as Box<dyn OcrModel>),
        "mistral" | "mistral-ocr" => {
            MistralOcrOcrModel::from_key(api_key, model, base.as_deref())
                .map(|model| Box::new(model) as Box<dyn OcrModel>)
        }
        _ => return Box::new(UnsupportedModel::new("ocr", model)),
    };
    match built {
        Ok(model) => model,
        Err(error) => Box::new(UnsupportedModel::with_detail(
            "ocr",
            model,
            format!("{error:#}"),
        )),
    }
}

/// Whether a factory can construct a working (non-stub) model of `kind` for
/// `provider`.
pub fn model_kind_supported(kind: ModelKind, provider: &str) -> bool {
    if provider.trim().is_empty() {
        return false;
    }
    let key = provider_key(provider);
    match kind {
        ModelKind::Ocr => ocr_provider_supported(provider),
        ModelKind::Tts => {
            !matches!(key.as_str(), "ragcon" | "xunfei-spark" | "xunfei" | "spark")
        }
        ModelKind::Seq2txt => !matches!(key.as_str(), "ragcon" | "azure-openai"),
        ModelKind::Chat | ModelKind::Embedding | ModelKind::Rerank | ModelKind::Cv => true,
    }
}

/// Minimal standard base64 encoder (RFC 4648, padded) — avoids pulling the
/// `base64` crate for image data URLs and audio payloads.
fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}





/// Block on an async future in a sync test (small local helper mirroring
/// tokio::test's runtime without the attribute).
fn tokio_test_block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("failed to build test runtime")
        .block_on(future)
}

/// The production [`crate::harness::HarnessChat`] over RayRAG's chat client.
///
/// The ported generators (dataset navigation, wiki/artifact compilation, structure
/// compilation) all drive `crate::harness::HarnessChat`, but until now the trait had **only
/// test doubles** — which is why those engines could be built and unit-tested yet never run
/// in production. This is the adapter that connects them to a real model.
///
/// OpenAI-shaped `history` entries (`{"role": …, "content": …}`) are mapped onto
/// [`ChatMessage`]s; an empty system prompt is omitted rather than sent as an empty message.
/// A failure is returned as `Err(String)` — never as an empty `Ok`, which would let a
/// generator "succeed" while producing nothing.
pub struct LlmHarnessChat {
    client: std::sync::Arc<LlmClient>,
}

impl LlmHarnessChat {
    pub fn new(client: std::sync::Arc<LlmClient>) -> Self {
        Self { client }
    }
}

#[async_trait::async_trait]
impl crate::harness::HarnessChat for LlmHarnessChat {
    async fn chat(
        &self,
        system: &str,
        history: &[serde_json::Value],
        gen_conf: &serde_json::Value,
    ) -> std::result::Result<String, String> {
        let mut messages: Vec<ChatMessage> = Vec::new();
        if !system.trim().is_empty() {
            messages.push(ChatMessage::new("system", system.trim()));
        }
        for entry in history {
            let role = entry
                .get("role")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("user");
            let content = entry
                .get("content")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if content.trim().is_empty() {
                continue;
            }
            messages.push(ChatMessage::new(role, content));
        }
        if messages.is_empty() {
            return Err("harness chat called with no system prompt and no history".to_string());
        }
        if gen_conf
            .as_object()
            .map(|object| !object.is_empty())
            .unwrap_or(false)
        {
            // Stated rather than silently dropped: generation parameters (temperature, top_p)
            // are not forwarded yet, so a caller that sets them gets the model defaults.
            tracing::debug!(
                model = %self.client.model_selector(),
                "HarnessChat generation parameters are not forwarded yet; using model defaults"
            );
        }
        self.client
            .chat(&messages)
            .await
            .map_err(|error| error.to_string())
    }

    /// `chat_mdl.max_length` — the ported generators use it to trim history.
    fn max_length(&self) -> usize {
        self.client.max_context_tokens()
    }

    fn model_name(&self) -> String {
        self.client.model_selector()
    }
}


