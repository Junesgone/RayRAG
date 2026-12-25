//! OpenAI-compatible API proxy — exposes `/v1/chat/completions`.
//! Enables RayRAG to be used as a drop-in replacement for any OpenAI client.
//!
//! `/api/v1/openai/{chat_id}/chat/completions` is the RAGFlow-parity sibling: a
//! conversation-bound RAG answer with its own envelope, model and SSE contract.

use axum::{
    Extension, Json,
    extract::{Path, State, rejection::JsonRejection},
    http::{
        HeaderName, HeaderValue, StatusCode,
        header::{CACHE_CONTROL, CONNECTION, CONTENT_TYPE},
    },
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use futures_util::StreamExt as _;
use serde_json::{Value, json};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use crate::api::tenant_models::ModelCapability;
use crate::llm::{ChatMessage, ToolCall, ToolChatMessage, ToolFunctionCall};
use crate::server::{AppState, AuthContext};

const REFERENCE_ERROR_MESSAGE: &str =
    "messages[].content must be a string or an array of content parts.";

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn tokens(text: &str) -> u64 {
    crate::chunk::tokenizer::token_count(text) as u64
}

/// One OpenAI-style error body (`{error:{message,type,param,code}}`) with an HTTP status.
fn openai_error(
    status: StatusCode,
    message: impl Into<String>,
    kind: &str,
    code: Option<&str>,
    param: Option<&str>,
) -> Response {
    let payload = json!({
        "error": {
            "message": message.into(),
            "type": kind,
            "param": param,
            "code": code,
        }
    });
    (status, Json(payload)).into_response()
}

fn openai_error_payload(message: &str, kind: &str) -> Value {
    json!({"error": {"message": message, "type": kind, "param": null, "code": null}})
}

fn invalid_request(message: impl Into<String>, param: Option<&str>) -> Response {
    openai_error(
        StatusCode::BAD_REQUEST,
        message,
        "invalid_request_error",
        None,
        param,
    )
}

fn model_not_found(message: impl Into<String>) -> Response {
    openai_error(
        StatusCode::NOT_FOUND,
        message,
        "invalid_request_error",
        Some("model_not_found"),
        Some("model"),
    )
}

/// RAGFlow `get_error_data_result`: HTTP 200 with `{code,message}` (no `data` key).
fn rag_error(code: u32, message: impl Into<String>) -> Response {
    Json(json!({ "code": code, "message": message.into() })).into_response()
}

fn classify_llm_error(message: &str) -> (StatusCode, &'static str) {
    let upper = message.to_ascii_uppercase();
    if upper.contains("AUTH_ERROR") || upper.contains("UNAUTHORIZED") {
        (StatusCode::UNAUTHORIZED, "authentication_error")
    } else if upper.contains("RATE_LIMIT") || upper.contains("429") {
        (StatusCode::TOO_MANY_REQUESTS, "rate_limit_error")
    } else if upper.contains("INVALID_REQUEST") || upper.contains("BAD_REQUEST") {
        (StatusCode::BAD_REQUEST, "invalid_request_error")
    } else {
        (StatusCode::BAD_GATEWAY, "api_error")
    }
}

fn llm_error_response(error: &anyhow::Error) -> Response {
    let message = error.to_string();
    let (status, kind) = classify_llm_error(&message);
    openai_error(status, message, kind, None, None)
}

fn llm_error_from_message(message: String) -> Response {
    let (status, kind) = classify_llm_error(&message);
    openai_error(status, message, kind, None, None)
}

/// Parse an OpenAI endpoint body; JSON extraction failures keep their HTTP status
/// but are reported as an OpenAI error object instead of axum's plain text.
fn openai_body(body: Result<Json<Value>, JsonRejection>) -> Result<Value, Response> {
    match body {
        Ok(Json(Value::Object(map))) => Ok(Value::Object(map)),
        Ok(Json(_)) => Err(invalid_request("Request body must be a JSON object", None)),
        Err(rejection) => {
            let status = match rejection.status() {
                StatusCode::UNSUPPORTED_MEDIA_TYPE | StatusCode::PAYLOAD_TOO_LARGE => {
                    rejection.status()
                }
                _ => StatusCode::BAD_REQUEST,
            };
            Err(openai_error(
                status,
                rejection.body_text(),
                "invalid_request_error",
                None,
                None,
            ))
        }
    }
}

/// Parse the RAGFlow-parity endpoint body: a malformed body is a 101 envelope.
fn rag_body(body: Result<Json<Value>, JsonRejection>) -> Result<Value, Response> {
    match body {
        Ok(Json(Value::Object(map))) => Ok(Value::Object(map)),
        Ok(Json(_)) => Err(rag_error(101, "Request body must be a JSON object")),
        Err(rejection) => Err(rag_error(101, rejection.body_text())),
    }
}

/// OpenAI message content: string, null (empty), or an array of text parts.
pub(crate) fn normalize_message_content(value: Option<&Value>) -> Result<String, String> {
    match value {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(Value::Array(parts)) => {
            let mut texts = Vec::new();
            for part in parts {
                let Some(object) = part.as_object() else { continue };
                if object.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                match object.get("text") {
                    None | Some(Value::Null) => {}
                    Some(Value::String(text)) => texts.push(text.clone()),
                    Some(other) => texts.push(other.to_string()),
                }
            }
            Ok(texts.join("\n"))
        }
        Some(_) => Err(REFERENCE_ERROR_MESSAGE.to_string()),
    }
}

/// Upstream only filters retrieval when `extra_body.metadata_condition` carries
/// at least one condition; an empty object (or an empty condition list) means
/// "no filter" rather than "match nothing".
fn normalize_metadata_condition(value: Option<&Value>) -> Result<Option<Value>, &'static str> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(map)) => {
            let has_conditions = map
                .get("conditions")
                .and_then(Value::as_array)
                .is_some_and(|conditions| !conditions.is_empty());
            Ok(has_conditions.then(|| Value::Object(map.clone())))
        }
        Some(_) => Err("metadata_condition must be an object."),
    }
}

#[derive(Debug, Clone)]
pub(crate) struct NormalizedMessage {
    pub role: String,
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: Option<String>,
}

fn parse_tool_calls(value: Option<&Value>) -> Result<Vec<ToolCall>, String> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut calls = Vec::new();
            for (index, item) in items.iter().enumerate() {
                let Some(object) = item.as_object() else {
                    return Err("messages[].tool_calls must be an array of objects.".to_string());
                };
                let Some(function) = object.get("function").and_then(Value::as_object) else {
                    return Err("messages[].tool_calls[].function is required.".to_string());
                };
                let name = function
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| {
                        "messages[].tool_calls[].function.name is required.".to_string()
                    })?;
                let arguments = match function.get("arguments") {
                    None | Some(Value::Null) => String::new(),
                    Some(Value::String(arguments)) => arguments.clone(),
                    Some(other) => other.to_string(),
                };
                let id = object
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("call_{index}"));
                let kind = object
                    .get("type")
                    .and_then(Value::as_str)
                    .filter(|kind| !kind.is_empty())
                    .unwrap_or("function")
                    .to_string();
                calls.push(ToolCall {
                    id,
                    kind,
                    function: ToolFunctionCall {
                        name: name.to_string(),
                        arguments,
                    },
                });
            }
            Ok(calls)
        }
        Some(_) => Err("messages[].tool_calls must be an array.".to_string()),
    }
}

/// Normalize an OpenAI `messages` array. `null` content becomes an empty string and
/// text parts are joined with newlines; assistant `tool_calls` and `tool_call_id`
/// are preserved so tool histories survive the proxy.
pub(crate) fn parse_messages(value: Option<&Value>) -> Result<Vec<NormalizedMessage>, String> {
    let Some(value) = value else {
        return Err("messages is required".to_string());
    };
    let Some(items) = value.as_array() else {
        return Err("messages must be an array.".to_string());
    };
    let mut messages = Vec::with_capacity(items.len());
    for item in items {
        let Some(object) = item.as_object() else {
            return Err("Each message must be an object.".to_string());
        };
        let role = object
            .get("role")
            .and_then(Value::as_str)
            .filter(|role| !role.is_empty())
            .ok_or_else(|| "Each message must have a role.".to_string())?;
        let content = normalize_message_content(object.get("content"))?;
        let tool_calls = parse_tool_calls(object.get("tool_calls"))?;
        let tool_call_id = match object.get("tool_call_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) => Some(id.clone()),
            Some(_) => return Err("messages[].tool_call_id must be a string.".to_string()),
        };
        messages.push(NormalizedMessage {
            role: role.to_string(),
            content,
            tool_calls,
            tool_call_id,
        });
    }
    Ok(messages)
}

fn parse_tools(body: &Value) -> Result<Vec<Value>, String> {
    match body.get("tools") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut normalized = Vec::with_capacity(items.len());
            for item in items {
                let Some(object) = item.as_object() else {
                    return Err("tools must be an array of objects.".to_string());
                };
                if let Some(kind) = object.get("type") {
                    match kind.as_str() {
                        Some("function") => {}
                        Some(other) => return Err(format!("Unsupported tool type: {other}")),
                        None => return Err("tools[].type must be a string.".to_string()),
                    }
                }
                if let Some(function) = object.get("function") {
                    let Some(function) = function.as_object() else {
                        return Err("tools[].function must be an object.".to_string());
                    };
                    match function.get("name").and_then(Value::as_str) {
                        Some(name) if !name.is_empty() => {}
                        _ => return Err("tools[].function.name is required.".to_string()),
                    }
                    let mut canonical = object.clone();
                    canonical
                        .entry("type".to_string())
                        .or_insert_with(|| Value::String("function".to_string()));
                    normalized.push(Value::Object(canonical));
                } else if object
                    .get("name")
                    .and_then(Value::as_str)
                    .is_none_or(|name| name.is_empty())
                {
                    return Err("tools[].function.name is required.".to_string());
                } else {
                    // Accept the flattened `{type,name,description,parameters}`
                    // convenience form but canonicalise it before forwarding:
                    // OpenAI-compatible providers require `function.name`.
                    let mut function = object.clone();
                    function.remove("type");
                    normalized.push(json!({
                        "type": "function",
                        "function": Value::Object(function),
                    }));
                }
            }
            Ok(normalized)
        }
        Some(_) => Err("tools must be an array.".to_string()),
    }
}

/// Validate `tool_choice` and apply the two request-shaping rules the proxy owns:
/// `required`/a named function need at least one tool definition, and `none`
/// clears the definitions so an upstream provider cannot call a tool anyway.
/// A named function must also be one of the offered tools: OpenAI answers a
/// request naming an undeclared tool with a 400, and forwarding it would surface
/// a provider-specific error instead of the local validation envelope.
fn parse_tool_choice(
    tools: &mut Vec<Value>,
    value: Option<&Value>,
) -> Result<Option<Value>, String> {
    let choice = match value {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(choice))
            if matches!(choice.as_str(), "auto" | "none" | "required") =>
        {
            Value::String(choice.clone())
        }
        Some(Value::String(_)) => {
            return Err(
                "tool_choice must be 'auto', 'none', 'required' or a function object."
                    .to_string(),
            );
        }
        Some(Value::Object(object)) => {
            if object.get("type").and_then(Value::as_str) != Some("function") {
                return Err("tool_choice object must use type 'function'.".to_string());
            }
            let name = object
                .get("function")
                .and_then(Value::as_object)
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if name.trim().is_empty() {
                return Err("tool_choice.function.name is required.".to_string());
            }
            Value::Object(object.clone())
        }
        Some(_) => {
            return Err(
                "tool_choice must be 'auto', 'none', 'required' or a function object."
                    .to_string(),
            );
        }
    };
    let requires_tools = matches!(&choice, Value::String(choice) if choice == "required")
        || choice.is_object();
    if requires_tools && tools.is_empty() {
        return Err("tool_choice requires at least one tool in `tools`.".to_string());
    }
    if let Value::Object(object) = &choice {
        let name = object
            .get("function")
            .and_then(Value::as_object)
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let offered = tools.iter().any(|tool| {
            tool.get("function")
                .and_then(Value::as_object)
                .and_then(|function| function.get("name"))
                .and_then(Value::as_str)
                == Some(name)
        });
        if !offered {
            return Err(format!("Tool choice '{name}' not found in 'tools' parameter."));
        }
    }
    if matches!(&choice, Value::String(choice) if choice == "none") {
        tools.clear();
    }
    Ok(Some(choice))
}

/// A `none` choice must still enter the tool protocol when the request carries
/// tool history: that path is where upstream providers are told to disable their
/// server-side tools, even though the local definitions were cleared.
fn tool_choice_is_none(tool_choice: Option<&Value>) -> bool {
    tool_choice.and_then(Value::as_str) == Some("none")
}

fn usage_json(usage: crate::llm::TokenUsage) -> Value {
    json!({
        "prompt_tokens": usage.prompt_tokens,
        "completion_tokens": usage.completion_tokens,
        "total_tokens": usage.total_tokens,
    })
}

fn chat_chunk(
    id: &str,
    created: u64,
    model: &str,
    delta: Value,
    finish_reason: Option<&str>,
    usage: Option<Value>,
) -> Value {
    json!({
        "id": id,
        "object": "chat.completion.chunk",
        "created": created,
        "model": model,
        "choices": [{
            "index": 0,
            "delta": delta,
            "finish_reason": finish_reason,
            "logprobs": null,
        }],
        "system_fingerprint": null,
        "usage": usage,
    })
}

fn sse_data(value: &Value) -> Event {
    Event::default().data(value.to_string())
}

/// Upstream `_build_sse_response` headers: explicitly disable buffering so
/// reverse proxies stream the chunks instead of holding the whole answer.
fn sse_response(response: Response) -> Response {
    let (mut parts, body) = response.into_parts();
    parts.headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    parts
        .headers
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    parts
        .headers
        .insert(CONNECTION, HeaderValue::from_static("keep-alive"));
    parts.headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    Response::from_parts(parts, body)
}

enum V1StreamMsg {
    Event(Event),
    Error(String),
}

/// POST /v1/chat/completions — OpenAI-compatible chat endpoint
pub async fn chat_completions(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let body = match openai_body(payload) {
        Ok(body) => body,
        Err(response) => return response,
    };

    let requested_model = match body.get("model") {
        Some(Value::String(model)) if !model.is_empty() => model.clone(),
        Some(Value::String(_)) | None | Some(Value::Null) => {
            return invalid_request("you must provide a model parameter", Some("model"));
        }
        Some(_) => return invalid_request("model must be a string", Some("model")),
    };
    let messages = match parse_messages(body.get("messages")) {
        Ok(messages) => messages,
        Err(error) => return invalid_request(error, Some("messages")),
    };
    if messages.is_empty() {
        return invalid_request("messages must be a non-empty array", Some("messages"));
    }
    let mut tools = match parse_tools(&body) {
        Ok(tools) => tools,
        Err(error) => return invalid_request(error, Some("tools")),
    };
    let tool_choice = match parse_tool_choice(&mut tools, body.get("tool_choice")) {
        Ok(tool_choice) => tool_choice,
        Err(error) => return invalid_request(error, Some("tool_choice")),
    };
    let generation = match crate::generation_params::GenerationParamsPatch::from_request(&body) {
        Ok(generation) => generation,
        Err(error) => return invalid_request(format!("Invalid generation parameter: {error}"), None),
    };
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let include_usage = body
        .get("stream_options")
        .and_then(|options| options.get("include_usage"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let default_selector = state.tenant_models.default_chat_model(&auth.user_id);
    let legacy_alias = requested_model == "model" || requested_model == "rayrag-v1";
    let requested_selector = (!legacy_alias).then_some(requested_model.as_str());
    let selector = requested_selector.or(default_selector.as_deref());
    let tenant_has_chat_models = !tenant_added_models(&state, &auth.user_id, "chat").is_empty();
    let tenant_llm = match state.tenant_models.resolve(
        &state.providers,
        &auth.user_id,
        ModelCapability::Chat,
        selector,
    ) {
        Ok(model) => model.map(|model| model.llm_client()),
        // A pure environment deployment (no tenant chat models at all) keeps
        // accepting arbitrary labels exactly like the legacy proxy did.
        Err(_) if state.llm.is_some() && default_selector.is_none() && !tenant_has_chat_models => {
            None
        }
        Err(error) => {
            return model_not_found(format!(
                "The model `{requested_model}` does not exist or you do not have access to it: {error}"
            ));
        }
    };
    let llm = tenant_llm.map(Arc::new).or_else(|| state.llm.clone());
    let Some(llm) = llm else {
        return openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "LLM not configured. Set LLM_API_KEY env var.",
            "server_error",
            None,
            None,
        );
    };

    let use_tool_protocol = tool_choice_is_none(tool_choice.as_ref())
        || !tools.is_empty()
        || messages
            .iter()
            .any(|message| message.role == "tool" || !message.tool_calls.is_empty());
    let id = format!("chatcmpl-{}", uuid::Uuid::new_v4());
    let created = unix_now();

    if use_tool_protocol {
        let tool_messages: Vec<ToolChatMessage> = messages
            .iter()
            .map(|message| ToolChatMessage {
                role: message.role.clone(),
                content: Some(message.content.clone()),
                tool_calls: message.tool_calls.clone(),
                tool_call_id: message.tool_call_id.clone(),
            })
            .collect();
        let completion = match crate::llm::with_llm_request_context(
            None,
            Some(auth.user_id.as_str()),
            llm.tool_chat_completion_with_choice(
                &tool_messages,
                &tools,
                tool_choice.as_ref(),
                generation,
            ),
        )
        .await
        {
            Ok(completion) => completion,
            Err(error) => return llm_error_response(&error),
        };
        let has_tool_calls = !completion.tool_calls.is_empty();
        if stream {
            let mut events: Vec<Event> = Vec::new();
            let mut first = true;
            let content = completion.content.clone();
            if !content.is_empty() {
                let mut delta = json!({ "content": content.clone() });
                if first {
                    delta["role"] = json!("assistant");
                    first = false;
                }
                events.push(sse_data(&chat_chunk(
                    &id,
                    created,
                    &requested_model,
                    delta,
                    None,
                    None,
                )));
            }
            if has_tool_calls {
                let calls: Vec<Value> = completion
                    .tool_calls
                    .iter()
                    .enumerate()
                    .map(|(index, call)| {
                        json!({
                            "index": index,
                            "id": call.id,
                            "type": if call.kind.is_empty() { "function" } else { call.kind.as_str() },
                            "function": { "name": call.function.name, "arguments": "" },
                        })
                    })
                    .collect();
                let mut delta = json!({ "tool_calls": calls });
                if first {
                    delta["role"] = json!("assistant");
                    delta["content"] = Value::Null;
                    first = false;
                }
                events.push(sse_data(&chat_chunk(
                    &id,
                    created,
                    &requested_model,
                    delta,
                    None,
                    None,
                )));
                let arguments: Vec<Value> = completion
                    .tool_calls
                    .iter()
                    .enumerate()
                    .map(|(index, call)| {
                        json!({
                            "index": index,
                            "function": { "arguments": call.function.arguments },
                        })
                    })
                    .collect();
                events.push(sse_data(&chat_chunk(
                    &id,
                    created,
                    &requested_model,
                    json!({ "tool_calls": arguments }),
                    None,
                    None,
                )));
            }
            if first {
                let delta = json!({ "role": "assistant", "content": content });
                events.push(sse_data(&chat_chunk(
                    &id,
                    created,
                    &requested_model,
                    delta,
                    None,
                    None,
                )));
            }
            let usage = if include_usage {
                completion.usage.map(usage_json)
            } else {
                None
            };
            let finish_reason = if has_tool_calls { "tool_calls" } else { "stop" };
            events.push(sse_data(&chat_chunk(
                &id,
                created,
                &requested_model,
                json!({}),
                Some(finish_reason),
                usage,
            )));
            events.push(Event::default().data("[DONE]"));
            return sse_response(
                Sse::new(futures_util::stream::iter(
                    events.into_iter().map(Ok::<Event, Infallible>),
                ))
                .keep_alive(KeepAlive::default())
                .into_response(),
            );
        }
        let mut message = json!({
            "role": "assistant",
            "content": if completion.content.is_empty() && has_tool_calls {
                Value::Null
            } else {
                json!(completion.content)
            },
        });
        if has_tool_calls {
            message["tool_calls"] = serde_json::to_value(&completion.tool_calls)
                .unwrap_or_else(|_| Value::Array(Vec::new()));
        }
        let response = json!({
            "id": id,
            "object": "chat.completion",
            "created": created,
            "model": requested_model,
            "choices": [{
                "index": 0,
                "message": message,
                "finish_reason": if has_tool_calls { "tool_calls" } else { "stop" },
            }],
            "usage": completion.usage.map(usage_json),
        });
        return Json(response).into_response();
    }

    let chat_messages: Vec<ChatMessage> = messages
        .iter()
        .map(|message| ChatMessage::new(message.role.clone(), message.content.clone()))
        .collect();
    if stream {
        let prompt_tokens: u64 = messages
            .iter()
            .map(|message| tokens(&message.content))
            .sum();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<V1StreamMsg>();
        let first = Arc::new(Mutex::new(true));
        let completion_tokens = Arc::new(Mutex::new(0u64));
        let callback_tx = tx.clone();
        let callback_first = first.clone();
        let callback_tokens = completion_tokens.clone();
        let callback_id = id.clone();
        let callback_model = requested_model.clone();
        let callback = move |delta: &str| {
            let mut first_guard = callback_first.lock().expect("stream first flag");
            let mut tokens_guard = callback_tokens.lock().expect("stream token count");
            *tokens_guard += tokens(delta);
            let mut delta_value = json!({ "content": delta });
            if *first_guard {
                delta_value["role"] = json!("assistant");
                *first_guard = false;
            }
            let chunk = chat_chunk(
                &callback_id,
                created,
                &callback_model,
                delta_value,
                None,
                None,
            );
            let _ = callback_tx.send(V1StreamMsg::Event(sse_data(&chunk)));
        };
        let llm_for_stream = llm.clone();
        let messages_for_stream = chat_messages.clone();
        let user_for_stream = auth.user_id.clone();
        let done_tx = tx.clone();
        let done_id = id.clone();
        let done_model = requested_model.clone();
        let done_tokens = completion_tokens.clone();
        tokio::spawn(async move {
            let result = crate::llm::with_llm_request_context(
                None,
                Some(user_for_stream.as_str()),
                llm_for_stream.chat_stream(&messages_for_stream, generation, callback),
            )
            .await;
            match result {
                Ok(_) => {
                    let completion_tokens = *done_tokens.lock().expect("stream token count");
                    let usage = include_usage.then(|| {
                        json!({
                            "prompt_tokens": prompt_tokens,
                            "completion_tokens": completion_tokens,
                            "total_tokens": prompt_tokens + completion_tokens,
                        })
                    });
                    let chunk = chat_chunk(
                        &done_id,
                        created,
                        &done_model,
                        json!({}),
                        Some("stop"),
                        usage,
                    );
                    let _ = done_tx.send(V1StreamMsg::Event(sse_data(&chunk)));
                    let _ = done_tx.send(V1StreamMsg::Event(Event::default().data("[DONE]")));
                }
                Err(error) => {
                    let _ = done_tx.send(V1StreamMsg::Error(error.to_string()));
                    let _ = done_tx.send(V1StreamMsg::Event(Event::default().data("[DONE]")));
                }
            }
        });
        drop(tx);
        return match rx.recv().await {
            Some(V1StreamMsg::Event(first_event)) => {
                let head = futures_util::stream::iter(vec![Ok::<Event, Infallible>(first_event)]);
                let tail = tokio_stream::wrappers::UnboundedReceiverStream::new(rx).map(|message| {
                    Ok::<Event, Infallible>(match message {
                        V1StreamMsg::Event(event) => event,
                        V1StreamMsg::Error(message) => {
                            sse_data(&openai_error_payload(&message, "api_error"))
                        }
                    })
                });
                sse_response(
                    Sse::new(head.chain(tail))
                        .keep_alive(KeepAlive::default())
                        .into_response(),
                )
            }
            Some(V1StreamMsg::Error(message)) => llm_error_from_message(message),
            None => openai_error(
                StatusCode::BAD_GATEWAY,
                "The model returned no output",
                "api_error",
                None,
                None,
            ),
        };
    }

    let completion = match crate::llm::with_llm_request_context(
        None,
        Some(auth.user_id.as_str()),
        llm.chat_completion_with_generation(&chat_messages, generation),
    )
    .await
    {
        Ok(completion) => completion,
        Err(error) => return llm_error_response(&error),
    };
    let response = json!({
        "id": id,
        "object": "chat.completion",
        "created": created,
        "model": requested_model,
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": completion.content },
            "finish_reason": "stop",
        }],
        "usage": completion.usage.map(usage_json),
    });
    Json(response).into_response()
}

/// Tenant-added models expanded through the same factory-catalog plan as
/// `/api/v1/models`. Instances created with an empty `model_info` list are
/// backed by the embedded factory catalog, so reading `instance.models`
/// directly would hide their models from `/v1/models`.
fn tenant_added_models(
    state: &AppState,
    tenant_id: &str,
    capability: &str,
) -> Vec<crate::api::tenant_models::AddedModelEntry> {
    let providers: Vec<_> = state
        .providers
        .list_configured()
        .into_iter()
        .filter(|provider| provider.enabled)
        .collect();
    let instances = state.tenant_models.list_configured(tenant_id);
    let compose_profiles = std::env::var("COMPOSE_PROFILES").unwrap_or_default();
    let tei_model = std::env::var("TEI_MODEL").unwrap_or_default();
    crate::api::tenant_models::plan_added_models(
        &providers,
        &instances,
        crate::api::tenant_models::factory_llm_entries(),
        &[capability.to_string()],
        &compose_profiles,
        &tei_model,
    )
}

/// GET /v1/models — list the tenant's chat models plus the virtual legacy id.
pub async fn list_models(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
) -> Response {
    let mut seen = std::collections::HashSet::new();
    let mut data = Vec::new();
    for entry in tenant_added_models(&state, &auth.user_id, "chat") {
        if !entry.model_type.iter().any(|kind| kind == "chat") {
            continue;
        }
        let id = format!(
            "{}@{}@{}",
            entry.name, entry.instance_name, entry.provider_name
        );
        if !seen.insert(id.clone()) {
            continue;
        }
        data.push(json!({
            "id": id,
            "object": "model",
            "created": 1752000000u64,
            "owned_by": entry.provider_name,
        }));
    }
    data.push(json!({
        "id": "rayrag-v1",
        "object": "model",
        "created": 1752000000u64,
        "owned_by": "rayrag",
    }));
    Json(json!({ "object": "list", "data": data })).into_response()
}

/// POST /v1/embeddings — OpenAI-compatible embedding endpoint.
pub async fn embeddings(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let body = match openai_body(payload) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let requested_model = match body.get("model") {
        None | Some(Value::Null) => None,
        Some(Value::String(model)) if model.trim().is_empty() => None,
        Some(Value::String(model)) => Some(model.trim().to_string()),
        Some(_) => return invalid_request("model must be a string", Some("model")),
    };
    let encoding_format = match body.get("encoding_format") {
        None | Some(Value::Null) => "float",
        Some(Value::String(format)) if format == "float" || format == "base64" => format.as_str(),
        Some(_) => {
            return invalid_request(
                "encoding_format must be 'float' or 'base64'",
                Some("encoding_format"),
            );
        }
    };
    let input = body.get("input");
    let texts: Vec<String> = match input {
        Some(Value::String(text)) => vec![text.clone()],
        Some(Value::Array(items)) => {
            let mut texts = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str() else {
                    return invalid_request(
                        "input must be a string or an array of strings",
                        Some("input"),
                    );
                };
                texts.push(text.to_string());
            }
            texts
        }
        _ => {
            return invalid_request(
                "input must be a string or an array of strings",
                Some("input"),
            );
        }
    };
    if texts.is_empty() {
        return invalid_request("input is empty", Some("input"));
    }
    let resolved = match requested_model.as_deref() {
        Some(model) => match state.tenant_models.resolve(
            &state.providers,
            &auth.user_id,
            ModelCapability::Embedding,
            Some(model),
        ) {
            Ok(Some(model)) => Some(model),
            Ok(None) => None,
            Err(error) => {
                return model_not_found(format!(
                    "The model `{model}` does not exist or you do not have access to it: {error}"
                ));
            }
        },
        None => state
            .tenant_models
            .resolve_saved_default(&state.providers, &auth.user_id, ModelCapability::Embedding)
            .ok()
            .flatten(),
    };
    let embedder = resolved
        .map(|model| model.embedder())
        .or_else(|| state.embedder.clone());
    let Some(embedder) = embedder else {
        return openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "No embedding model configured",
            "server_error",
            None,
            None,
        );
    };
    let text_refs: Vec<&str> = texts.iter().map(String::as_str).collect();
    let vectors = match embedder.embed_texts(&text_refs).await {
        Ok(vectors) => vectors,
        Err(error) => {
            return openai_error(
                StatusCode::BAD_GATEWAY,
                error.to_string(),
                "api_error",
                None,
                None,
            );
        }
    };
    let model = requested_model.as_deref().unwrap_or("default");
    let data: Vec<Value> = vectors
        .iter()
        .enumerate()
        .map(|(index, vector)| {
            let embedding = if encoding_format == "base64" {
                use base64::Engine as _;
                let bytes: Vec<u8> = vector
                    .iter()
                    .flat_map(|value| value.to_le_bytes())
                    .collect();
                Value::String(base64::engine::general_purpose::STANDARD.encode(bytes))
            } else {
                json!(vector)
            };
            json!({
                "object": "embedding",
                "index": index,
                "embedding": embedding,
            })
        })
        .collect();
    let prompt_tokens: u64 = texts.iter().map(|text| tokens(text)).sum();
    Json(json!({
        "object": "list",
        "data": data,
        "model": model,
        "usage": { "prompt_tokens": prompt_tokens, "total_tokens": prompt_tokens },
    }))
    .into_response()
}

/// POST /v1/rerank — OpenAI/Jina-compatible rerank endpoint.
pub async fn rerank(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let body = match openai_body(payload) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(object) = body.as_object() else {
        return invalid_request("query and documents are required", Some("query"));
    };
    let query = object
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("");
    let documents: Vec<String> = match object.get("documents") {
        Some(Value::Array(items)) => {
            let mut documents = Vec::with_capacity(items.len());
            for item in items {
                let Some(document) = item.as_str() else {
                    return invalid_request(
                        "query and documents are required",
                        Some("documents"),
                    );
                };
                documents.push(document.to_string());
            }
            documents
        }
        _ => Vec::new(),
    };
    if query.trim().is_empty() || documents.is_empty() {
        let param = if query.trim().is_empty() {
            Some("query")
        } else {
            Some("documents")
        };
        return invalid_request("query and documents are required", param);
    }
    let top_n = match object.get("top_n") {
        None | Some(Value::Null) => documents.len(),
        Some(value) => match value.as_u64() {
            Some(limit) if limit > 0 => {
                usize::try_from(limit).unwrap_or(usize::MAX).min(documents.len())
            }
            _ => return invalid_request("top_n must be a positive integer", Some("top_n")),
        },
    };
    let Some(reranker) = state.reranker.current() else {
        return openai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Reranker is not configured",
            "server_error",
            None,
            None,
        );
    };
    match reranker.rerank_with_usage(query, &documents, top_n).await {
        Ok(outcome) => {
            let results: Vec<Value> = outcome
                .ranked
                .iter()
                .map(|(index, score)| json!({"index": index, "relevance_score": score}))
                .collect();
            let model = object
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("rerank");
            let usage = match outcome.usage {
                Some(usage) => json!({
                    "prompt_tokens": usage.prompt_tokens,
                    "total_tokens": usage.total_tokens,
                }),
                None => json!({ "total_tokens": 0 }),
            };
            Json(json!({
                "object": "rerank",
                "model": model,
                "results": results,
                "usage": usage,
            }))
            .into_response()
        }
        Err(error) => openai_error(
            StatusCode::BAD_GATEWAY,
            error.to_string(),
            "api_error",
            None,
            None,
        ),
    }
}

#[derive(Default)]
struct ThinkSplitter {
    in_think: bool,
    pending: String,
}

fn longest_tag_prefix_suffix(text: &str, tag: &str) -> usize {
    let max = text.len().min(tag.len());
    for len in (1..=max).rev() {
        if text.is_char_boundary(text.len() - len) && tag.starts_with(&text[text.len() - len..]) {
            return len;
        }
    }
    0
}

/// Split streamed `<think>...</think>` runs into reasoning vs. answer text while
/// tolerating tags split across provider deltas.
impl ThinkSplitter {
    fn feed(&mut self, chunk: &str) -> Vec<(bool, String)> {
        let mut out = Vec::new();
        self.pending.push_str(chunk);
        loop {
            let tag = if self.in_think { "</think>" } else { "<think>" };
            if let Some(position) = self.pending.find(tag) {
                if position > 0 {
                    out.push((self.in_think, self.pending[..position].to_string()));
                }
                self.pending.drain(..position + tag.len());
                self.in_think = !self.in_think;
            } else {
                let keep = longest_tag_prefix_suffix(&self.pending, tag);
                let emit = self.pending.len() - keep;
                if emit > 0 {
                    out.push((self.in_think, self.pending[..emit].to_string()));
                    self.pending.drain(..emit);
                }
                break;
            }
        }
        out
    }

    fn flush(&mut self) -> Vec<(bool, String)> {
        let text = std::mem::take(&mut self.pending);
        if text.is_empty() {
            Vec::new()
        } else {
            vec![(self.in_think, text)]
        }
    }
}

#[derive(Default)]
struct RagStreamState {
    splitter: ThinkSplitter,
    completion_tokens: u64,
    full_content: String,
}

fn rag_chunk(id: &str, created: u64, model: &str, content: Value, reasoning: Value) -> Value {
    json!({
        "id": id,
        "choices": [{
            "delta": {
                "content": content,
                "role": "assistant",
                "function_call": null,
                "tool_calls": null,
                "reasoning_content": reasoning,
            },
            "finish_reason": null,
            "index": 0,
            "logprobs": null,
        }],
        "created": created,
        "model": model,
        "object": "chat.completion.chunk",
        "system_fingerprint": "",
        "usage": null,
    })
}

fn emit_rag_pieces(
    pieces: Vec<(bool, String)>,
    sender: &tokio::sync::mpsc::UnboundedSender<Result<Event, Infallible>>,
    id: &str,
    created: u64,
    model: &str,
    completion_tokens: &mut u64,
    full_content: &mut String,
) {
    for (is_reasoning, text) in pieces {
        if text.is_empty() {
            continue;
        }
        *completion_tokens += tokens(&text);
        let payload = if is_reasoning {
            rag_chunk(id, created, model, Value::Null, json!(text))
        } else {
            full_content.push_str(&text);
            rag_chunk(id, created, model, json!(text), Value::Null)
        };
        let _ = sender.send(Ok(Event::default().data(payload.to_string())));
    }
}

/// POST /api/v1/openai/{chat_id}/chat/completions — RAGFlow openai_api.py
/// parity: OpenAI-format completion bound to a conversation's knowledge
/// bases (retrieval-augmented), unlike the plain LLM proxy above.
pub async fn openai_rag_chat_completions(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    Path(chat_id): Path<String>,
    payload: Result<Json<Value>, JsonRejection>,
) -> Response {
    let body = match rag_body(payload) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let mut missing = Vec::new();
    if body.get("model").is_none() {
        missing.push("model");
    }
    if body.get("messages").is_none() {
        missing.push("messages");
    }
    if !missing.is_empty() {
        return rag_error(
            101,
            format!("required argument are missing: {}; ", missing.join(",")),
        );
    }
    let extra_body = match body.get("extra_body") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return rag_error(102, "extra_body must be an object."),
    };
    let need_reference = extra_body
        .get("reference")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reference_metadata = match extra_body.get("reference_metadata") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => Some(map.clone()),
        Some(_) => return rag_error(102, "reference_metadata must be an object."),
    };
    let include_reference_metadata = reference_metadata
        .as_ref()
        .and_then(|metadata| metadata.get("include"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let metadata_fields: Option<Vec<String>> = match reference_metadata
        .as_ref()
        .and_then(|metadata| metadata.get("fields"))
    {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect(),
        ),
        Some(_) => return rag_error(102, "reference_metadata.fields must be an array."),
    };
    if body.get("messages").and_then(Value::as_array).is_some_and(|items| items.is_empty()) {
        return rag_error(102, "You have to provide messages.");
    }
    let messages = match parse_messages(body.get("messages")) {
        Ok(messages) => messages,
        Err(error) => return rag_error(102, error),
    };
    if messages.last().map(|message| message.role.as_str()) != Some("user") {
        return rag_error(102, "The last content of this conversation is not from user.");
    }
    let Some(history) = state.conversations.get_for(&chat_id, &auth.user_id) else {
        return rag_error(102, format!("You don't own the chat {chat_id}"));
    };

    let requested_raw = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let using_placeholder = requested_raw == "model";
    let (response_model, generation_model) = if using_placeholder {
        let resolved = history
            .chat_model
            .clone()
            .or_else(|| state.tenant_models.default_chat_model(&auth.user_id));
        (
            resolved.clone().unwrap_or_else(|| "model".to_string()),
            history.chat_model.clone(),
        )
    } else {
        let valid = !requested_raw.trim().is_empty()
            && matches!(
                state.tenant_models.resolve(
                    &state.providers,
                    &auth.user_id,
                    ModelCapability::Chat,
                    Some(requested_raw),
                ),
                Ok(Some(_))
            );
        if !valid {
            return rag_error(101, format!("`llm_id` {requested_raw} doesn't exist"));
        }
        (requested_raw.to_string(), Some(requested_raw.to_string()))
    };
    let metadata_condition =
        match normalize_metadata_condition(extra_body.get("metadata_condition")) {
            Ok(condition) => condition,
            Err(message) => return rag_error(102, message),
        };
    let generation = match crate::generation_params::GenerationParamsPatch::from_request(&body) {
        Ok(generation) => generation,
        Err(error) => {
            return rag_error(101, format!("Invalid generation parameter: {error}"));
        }
    };

    let mut dialog_messages: Vec<NormalizedMessage> = Vec::new();
    for message in &messages {
        if message.role == "system" {
            continue;
        }
        if message.role == "assistant" && dialog_messages.is_empty() {
            continue;
        }
        dialog_messages.push(message.clone());
    }
    let Some(last_user) = dialog_messages.last() else {
        return rag_error(102, "You have to provide messages.");
    };
    let prompt = last_user.content.clone();
    let context_token_used: u64 = messages.iter().map(|message| tokens(&message.content)).sum();
    let prompt_tokens = tokens(&prompt);
    let history_messages: Vec<ChatMessage> = dialog_messages
        .iter()
        .take(dialog_messages.len().saturating_sub(1))
        .map(|message| ChatMessage::new(message.role.clone(), message.content.clone()))
        .collect();
    let kb_ids = history.kb_ids.clone();
    let embedding_model = history.embedding_model.clone();
    let completion_id = format!("chatcmpl-{chat_id}");
    let created = unix_now();
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);

    if stream {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<Event, Infallible>>();
        let state_clone = state.clone();
        let auth_clone = auth.clone();
        let chat_id_clone = chat_id.clone();
        let completion_id_clone = completion_id.clone();
        let response_model_clone = response_model.clone();
        let generation_model_clone = generation_model.clone();
        let metadata_condition_clone = metadata_condition.clone();
        let fields_clone = metadata_fields.clone();
        tokio::spawn(async move {
            let stream_state = Arc::new(Mutex::new(RagStreamState::default()));
            let sender = tx.clone();
            let callback_state = stream_state.clone();
            let callback_sender = sender.clone();
            let callback_id = completion_id_clone.clone();
            let callback_model = response_model_clone.clone();
            let on_chunk: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |chunk: &str| {
                let mut state = callback_state.lock().expect("rag stream state");
                let pieces = state.splitter.feed(chunk);
                let RagStreamState {
                    completion_tokens,
                    full_content,
                    ..
                } = &mut *state;
                emit_rag_pieces(
                    pieces,
                    &callback_sender,
                    &callback_id,
                    created,
                    &callback_model,
                    completion_tokens,
                    full_content,
                );
            });
            let generated = crate::api::features::generate_chat_answer(
                &state_clone,
                &auth_clone,
                crate::api::features::ChatGenerationRequest {
                    question: &prompt,
                    kb_ids: &kb_ids,
                    chat_model: generation_model_clone.as_deref(),
                    embedding_model: embedding_model.as_deref(),
                    history: &history_messages,
                    generation,
                    metadata_condition: metadata_condition_clone,
                    session_id: Some(chat_id_clone.as_str()),
                },
                Some(on_chunk),
            )
            .await;
            let mut state = stream_state.lock().expect("rag stream state");
            let pending = state.splitter.flush();
            let RagStreamState {
                completion_tokens,
                full_content,
                ..
            } = &mut *state;
            emit_rag_pieces(
                pending,
                &sender,
                &completion_id_clone,
                created,
                &response_model_clone,
                completion_tokens,
                full_content,
            );
            let completion_tokens = state.completion_tokens;
            let full_content = state.full_content.clone();
            let (answer, references) = match generated {
                Ok(generated) => (generated.answer, generated.references),
                Err(error) => {
                    let error_chunk = rag_chunk(
                        &completion_id_clone,
                        created,
                        &response_model_clone,
                        json!(format!("**ERROR**: {error}")),
                        Value::Null,
                    );
                    let _ = sender.send(Ok(Event::default().data(error_chunk.to_string())));
                    (full_content.clone(), Vec::new())
                }
            };
            let mut final_chunk = rag_chunk(
                &completion_id_clone,
                created,
                &response_model_clone,
                Value::Null,
                Value::Null,
            );
            final_chunk["choices"][0]["finish_reason"] = json!("stop");
            final_chunk["usage"] = json!({
                "prompt_tokens": prompt_tokens,
                "completion_tokens": completion_tokens,
                "total_tokens": prompt_tokens + completion_tokens,
            });
            if need_reference {
                let entries = reference_entries(
                    &references,
                    include_reference_metadata,
                    fields_clone.as_ref(),
                );
                final_chunk["choices"][0]["delta"]["reference"] =
                    serde_json::to_value(entries).unwrap_or_else(|_| json!([]));
                final_chunk["choices"][0]["delta"]["final_content"] = json!(answer);
            }
            let _ = sender.send(Ok(Event::default().data(final_chunk.to_string())));
            let _ = sender.send(Ok(Event::default().data("[DONE]")));
        });
        return sse_response(
            Sse::new(tokio_stream::wrappers::UnboundedReceiverStream::new(rx))
                .keep_alive(KeepAlive::default())
                .into_response(),
        );
    }

    let generated = match crate::api::features::generate_chat_answer(
        &state,
        &auth,
        crate::api::features::ChatGenerationRequest {
            question: &prompt,
            kb_ids: &kb_ids,
            chat_model: generation_model.as_deref(),
            embedding_model: embedding_model.as_deref(),
            history: &history_messages,
            generation,
            metadata_condition,
            session_id: Some(chat_id.as_str()),
        },
        None,
    )
    .await
    {
        Ok(generated) => generated,
        Err(error) => return rag_error(102, error.to_string()),
    };
    let completion_tokens = tokens(&generated.answer);
    let usage = json!({
        "prompt_tokens": prompt_tokens,
        "completion_tokens": completion_tokens,
        "total_tokens": prompt_tokens + completion_tokens,
        "completion_tokens_details": {
            "reasoning_tokens": context_token_used,
            "accepted_prediction_tokens": completion_tokens,
            "rejected_prediction_tokens": 0,
        },
    });
    let mut message = json!({ "role": "assistant", "content": generated.answer });
    if need_reference {
        let entries = reference_entries(
            &generated.references,
            include_reference_metadata,
            metadata_fields.as_ref(),
        );
        message["reference"] = serde_json::to_value(entries).unwrap_or_else(|_| json!([]));
    }
    Json(json!({
        "id": completion_id,
        "object": "chat.completion",
        "created": created,
        "model": response_model,
        "usage": usage,
        "choices": [{
            "message": message,
            "logprobs": null,
            "finish_reason": "stop",
            "index": 0,
        }],
    }))
    .into_response()
}

/// Shape citation entries for the OpenAI-compatible response. `fields` is
/// `extra_body.reference_metadata.fields`: `None` means every metadata key, `Some(empty)` means
/// none, and anything else is an allowlist. `include_metadata` mirrors
/// `reference_metadata.include`: metadata is only attached when it is true.
/// Kept pure so the contract can be tested directly.
pub(crate) fn reference_entries(
    references: &[crate::llm::ChunkReference],
    include_metadata: bool,
    fields: Option<&Vec<String>>,
) -> Vec<Value> {
    references
        .iter()
        .map(|reference| {
            let mut entry = json!({
                "chunk_id": reference.id,
                "id": reference.id,
                "kb_id": reference.kb_id,
                "dataset_id": reference.kb_id,
                "document_id": reference.document_id,
                "document_name": reference.document_name,
                "score": reference.similarity,
                "similarity": reference.similarity,
                "vector_similarity": reference.vector_similarity,
                "term_similarity": reference.term_similarity,
                "content": reference.content.chars().take(200).collect::<String>(),
            });
            if include_metadata && let Some(meta) = &reference.document_metadata {
                let filtered: serde_json::Map<String, Value> = match fields {
                    None => meta.clone(),
                    Some(allow) => meta
                        .iter()
                        .filter(|(key, _)| allow.contains(*key))
                        .map(|(key, value)| (key.clone(), value.clone()))
                        .collect(),
                };
                if let Some(object) = entry.as_object_mut() {
                    object.insert(
                        "document_metadata".to_string(),
                        Value::Object(filtered),
                    );
                }
            }
            entry
        })
        .collect()
}




