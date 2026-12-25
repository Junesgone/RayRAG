//! `POST /api/v1/chat/completions` — the API guide's conversation endpoint.
//!
//! The guide defines one endpoint with three modes and a stream of
//! `{"code":0,"message":"","data":{"answer":…,"reference":…,"final":…}}` frames. This project had the
//! path bound to its **OpenAI-shaped** handler (which stays available for OpenAI clients at
//! `/v1/chat/completions`), so a client written against the guide received `chat.completion.chunk`
//! objects and a `[DONE]` sentinel instead.
//!
//! Modes, as the guide describes them:
//!
//! | body | behaviour |
//! |---|---|
//! | no `chat_id`, no `session_id` | answer with the tenant's default chat model; `session_id` is `""` |
//! | `chat_id` only | use that assistant's datasets and model, and create a session for it |
//! | `chat_id` + `session_id` (or `session_id` alone) | continue that session |
//!
//! `legacy: true` keeps the v0.23.0 stream: the `answer` field carries everything generated so far
//! and thinking tags stay literal. Otherwise the tags are stripped and signalled with
//! `start_to_think` / `end_to_think`.

use axum::{
    Extension, Json,
    extract::State,
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
};
use serde::Deserialize;
use std::sync::Arc;

use crate::server::{AppState, AuthContext};

/// One message in the guide's `messages` list.
#[derive(Debug, Deserialize)]
pub struct RagChatMessage {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub content: serde_json::Value,
}

impl RagChatMessage {
    /// The text of this message, whether `content` is a string or the guide's list-of-parts form.
    fn text(&self) -> String {
        match &self.content {
            serde_json::Value::String(text) => text.clone(),
            serde_json::Value::Array(parts) => parts
                .iter()
                .filter_map(|part| part.get("text").and_then(|text| text.as_str()))
                .collect::<Vec<_>>()
                .join(""),
            _ => String::new(),
        }
    }
}

/// The guide's request body, with this project's own names accepted alongside.
#[derive(Debug, Default, Deserialize)]
pub struct RagChatRequest {
    #[serde(default)]
    pub messages: Option<Vec<RagChatMessage>>,
    #[serde(default)]
    pub question: Option<String>,
    /// The guide defaults this endpoint to streaming.
    #[serde(default)]
    pub stream: Option<bool>,
    #[serde(default)]
    pub chat_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub llm_id: Option<String>,
    #[serde(default)]
    pub pass_all_history_messages: Option<bool>,
    #[serde(default)]
    pub legacy: Option<bool>,
    // This project's own names, kept so existing callers do not have to change.
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub kb_ids: Option<Vec<String>>,
    #[serde(default)]
    pub chat_model: Option<String>,
    #[serde(default)]
    pub embedding_model: Option<String>,
    #[serde(flatten)]
    pub generation: crate::generation_params::GenerationParamsPatch,
}

/// The `data` object of one non-final stream frame.
fn frame(
    answer: &str,
    message_id: &str,
    session_id: &str,
    chat_id: Option<&str>,
    legacy_cumulative: Option<&str>,
) -> serde_json::Value {
    let mut data = serde_json::json!({
        "answer": legacy_cumulative.unwrap_or(answer),
        "reference": { "chunks": [] },
        "audio_binary": null,
        "prompt": "",
        "created_at": now_seconds(),
        "final": false,
        "id": message_id,
        "session_id": session_id,
    });
    if let Some(chat_id) = chat_id
        && let Some(object) = data.as_object_mut()
    {
        object.insert("chat_id".to_string(), serde_json::json!(chat_id));
    }
    data
}

fn now_seconds() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

/// Model selector for the guide's session-less mode: an explicit
/// `llm_id`/`chat_model` wins over the tenant's configured default chat model.
fn sessionless_chat_selector<'a>(
    requested: Option<&'a str>,
    tenant_default: Option<&'a str>,
) -> Option<&'a str> {
    requested
        .filter(|value| !value.trim().is_empty())
        .or(tenant_default)
}

/// Resolve the client for a session-less guide chat turn the same way the
/// session-backed path resolves its model: the explicit selector (or tenant
/// default) is looked up in the tenant model store before the deployment-wide
/// fallback. The old session-less branch called `state.llm` directly, so
/// `chat_model`/`llm_id` and the tenant default were silently ignored.
fn sessionless_chat_client(
    state: &AppState,
    auth: &AuthContext,
    chat_model: Option<&str>,
) -> anyhow::Result<Option<std::sync::Arc<crate::llm::LlmClient>>> {
    let tenant_default = state.tenant_models.default_chat_model(&auth.user_id);
    let selector = sessionless_chat_selector(chat_model, tenant_default.as_deref());
    let tenant_llm = state
        .tenant_models
        .resolve(
            &state.providers,
            &auth.user_id,
            crate::api::tenant_models::ModelCapability::Chat,
            selector,
        )?
        .map(|model| std::sync::Arc::new(model.llm_client()));
    Ok(tenant_llm.or_else(|| state.llm.clone()))
}

/// Answer one session-less chat turn (no `chat_id`/`session_id`). Mirrors the
/// session-backed answer shape so both modes produce the same
/// `GeneratedChatAnswer` and the same error when no chat model exists.
async fn sessionless_chat_answer(
    state: &AppState,
    auth: &AuthContext,
    chat_model: Option<&str>,
    history: &[crate::llm::ChatMessage],
    question: &str,
    generation: crate::generation_params::GenerationParamsPatch,
    on_chunk: Option<std::sync::Arc<dyn Fn(&str) + Send + Sync>>,
) -> anyhow::Result<crate::api::features::GeneratedChatAnswer> {
    let mut messages = vec![crate::llm::ChatMessage::new("user", question.to_string())];
    if let Some(previous) = history.last() {
        messages.insert(0, previous.clone());
    }
    let Some(client) = sessionless_chat_client(state, auth, chat_model)? else {
        return Err(anyhow::anyhow!(
            "No chat model is configured on this deployment"
        ));
    };
    let answer = crate::llm::with_llm_request_context(
        None,
        Some(auth.user_id.as_str()),
        client.chat_completion_with_generation(&messages, generation),
    )
    .await?;
    if let Some(on_chunk) = on_chunk {
        on_chunk(&answer.content);
    }
    Ok(crate::api::features::GeneratedChatAnswer {
        answer: answer.content,
        citations: Vec::new(),
        references: Vec::new(),
        usage: answer.usage,
    })
}

/// Persist one completed guide chat turn. The streaming and non-streaming frames
/// both expose `message_id`; storing the exchange under that id keeps regenerate
/// and feedback calls addressed to the id the client was given. A session-less
/// request (`session_id == ""`) has nowhere to persist and is a no-op.
#[allow(clippy::too_many_arguments)]
fn persist_guide_exchange(
    conversations: &crate::llm::ConvStore,
    session_id: &str,
    owner_id: &str,
    message_id: &str,
    question: &str,
    generated: &crate::api::features::GeneratedChatAnswer,
    settings: Option<(Vec<String>, Option<String>, Option<String>)>,
    duration_ms: u64,
) -> crate::Result<Option<String>> {
    if session_id.is_empty() {
        return Ok(None);
    }
    conversations.append_exchange_with_settings_id(
        session_id,
        owner_id,
        crate::llm::ConversationExchange {
            question: question.to_string(),
            answer: generated.answer.clone(),
            citations: generated.citations.clone(),
            references: generated.references.clone(),
            settings,
            duration_ms,
            usage: generated.usage,
        },
        message_id.to_string(),
    )
}

/// `POST /api/v1/chat/completions`.
pub async fn chat_completions(
    State(state): State<Arc<AppState>>,
    Extension(auth): Extension<AuthContext>,
    Json(body): Json<RagChatRequest>,
) -> Response {
    // "Either messages or question is required."
    let question = body
        .question
        .as_deref()
        .map(str::trim)
        .filter(|question| !question.is_empty())
        .map(str::to_string)
        .or_else(|| {
            body.messages
                .as_ref()?
                .iter()
                .rev()
                .find(|message| message.role == "user")
                .map(RagChatMessage::text)
                .filter(|text| !text.trim().is_empty())
        });
    let Some(question) = question else {
        return crate::server::api_error_code(
            axum::http::StatusCode::BAD_REQUEST,
            crate::server::code::INVALID_OR_MISSING_DATA,
            "Please input your question.",
        );
    };
    let stream = body.stream.unwrap_or(true);
    let legacy = body.legacy.unwrap_or(false);

    // Resolve the assistant and the session the guide's three modes describe.
    let requested_session = body
        .session_id
        .clone()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            body.conversation_id
                .clone()
                .filter(|value| !value.is_empty())
        });
    let assistant = match body.chat_id.as_deref().filter(|value| !value.is_empty()) {
        Some(chat_id) => match crate::api::features::chat_assistant_for(&state, &auth, chat_id) {
            Some(app) => Some(app),
            None => {
                return crate::server::api_error_code(
                    axum::http::StatusCode::NOT_FOUND,
                    crate::server::code::INVALID_OR_MISSING_DATA,
                    "no authorization",
                );
            }
        },
        None => None,
    };
    let (session_id, kb_ids, chat_model) = match requested_session {
        Some(session_id) => {
            let Some(session) = state.conversations.get_for(&session_id, &auth.user_id) else {
                return crate::server::api_error_code(
                    axum::http::StatusCode::NOT_FOUND,
                    crate::server::code::INVALID_OR_MISSING_DATA,
                    "Session not found!",
                );
            };
            (
                session_id,
                session.kb_ids.clone(),
                body.llm_id
                    .clone()
                    .or_else(|| body.chat_model.clone())
                    .or(session.chat_model.clone()),
            )
        }
        None => match &assistant {
            // "With chat_id but no session_id: use that chat's configuration and automatically
            // create a new session."
            Some(app) => {
                let name: String = question.chars().take(64).collect();
                let tenant_id = if app.tenant_id.is_empty() {
                    auth.user_id.clone()
                } else {
                    app.tenant_id.clone()
                };
                let created = state.conversations.create_for_tenant_settings(
                    &auth.user_id,
                    &tenant_id,
                    &name,
                    app.kb_ids.clone(),
                    body.llm_id.clone().or_else(|| app.llm_id.clone()),
                    body.embedding_model.clone(),
                );
                match created.and_then(|session| {
                    state
                        .conversations
                        .set_app_id(&session.id, &app.id)
                        .map(|_| session)
                }) {
                    Ok(session) => (
                        session.id,
                        session.kb_ids.clone(),
                        body.llm_id.clone().or_else(|| app.llm_id.clone()),
                    ),
                    Err(error) => {
                        let message = format!("Could not start a session: {error}");
                        return crate::server::api_error_code(
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            crate::server::code::OPERATION_ERROR,
                            &message,
                        );
                    }
                }
            }
            // "No chat_id: talk directly with the tenant's default chat model."
            None => (
                String::new(),
                body.kb_ids.clone().unwrap_or_default(),
                body.llm_id.clone().or_else(|| body.chat_model.clone()),
            ),
        },
    };
    let chat_id = assistant.as_ref().map(|app| app.id.clone());
    let message_id = format!("chatcmpl-{}", uuid::Uuid::new_v4());
    let started_at = std::time::Instant::now();

    if stream {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<Result<Event, std::convert::Infallible>>();
        let state = state.clone();
        let auth = auth.clone();
        let question = question.clone();
        let session_id = session_id.clone();
        let message_id = message_id.clone();
        let history = if session_id.is_empty() {
            Vec::new()
        } else {
            state
                .conversations
                .get_for(&session_id, &auth.user_id)
                .map(|session| session.messages)
                .unwrap_or_default()
        };
        let generation = body.generation;
        let persist_kb_ids = kb_ids.clone();
        let persist_chat_model = chat_model.clone();
        let persist_embedding_model = body.embedding_model.clone();
        let started_at_stream = started_at;
        tokio::spawn(async move {
            let sender = tx.clone();
            // `legacy` reports the whole answer so far; otherwise only the new text, with the
            // guide's thinking signals emitted when the model's own tags appear.
            let state_cell = std::sync::Mutex::new((String::new(), false, false));
            let on_chunk: Arc<dyn Fn(&str) + Send + Sync> = {
                let sender = sender.clone();
                let message_id = message_id.clone();
                let session_id = session_id.clone();
                let chat_id = chat_id.clone();
                Arc::new(move |chunk: &str| {
                    let mut guard = state_cell.lock().expect("chat stream state");
                    let (cumulative, started, ended) = &mut *guard;
                    cumulative.push_str(chunk);
                    let payload = if legacy {
                        frame(
                            chunk,
                            &message_id,
                            &session_id,
                            chat_id.as_deref(),
                            Some(cumulative),
                        )
                    } else {
                        let mut text = chunk.to_string();
                        let mut start = false;
                        let mut end = false;
                        if !*started && text.contains("<think>") {
                            text = text.replace("<think>", "");
                            *started = true;
                            start = true;
                        }
                        if text.contains("</think>") {
                            text = text.replace("</think>", "");
                            *ended = true;
                            end = true;
                        }
                        let mut payload =
                            frame(&text, &message_id, &session_id, chat_id.as_deref(), None);
                        if let Some(object) = payload.as_object_mut() {
                            if start {
                                object.insert("start_to_think".into(), serde_json::json!(true));
                            }
                            if end {
                                object.insert("end_to_think".into(), serde_json::json!(true));
                            }
                        }
                        payload
                    };
                    let event = serde_json::json!({ "code": 0, "message": "", "data": payload });
                    let _ = sender.send(Ok(Event::default().data(event.to_string())));
                })
            };
            let generated = if session_id.is_empty() {
                // No session means no dataset: answer with the tenant's default chat model.
                sessionless_chat_answer(
                    &state,
                    &auth,
                    chat_model.as_deref(),
                    &history,
                    &question,
                    generation,
                    Some(on_chunk),
                )
                .await
            } else {
                crate::api::features::generate_chat_answer(
                    &state,
                    &auth,
                    crate::api::features::ChatGenerationRequest {
                        question: &question,
                        kb_ids: &kb_ids,
                        chat_model: chat_model.as_deref(),
                        embedding_model: body.embedding_model.as_deref(),
                        history: &history,
                        generation,
                        metadata_condition: None,
                        session_id: Some(session_id.as_str()),
                    },
                    Some(on_chunk),
                )
                .await
            };
            match generated {
                Ok(generated) => {
                    // Streaming used to end after `data: true` without recording the turn,
                    // so continuing the same session never saw this question or answer.
                    if let Err(error) = persist_guide_exchange(
                        &state.conversations,
                        &session_id,
                        &auth.user_id,
                        &message_id,
                        &question,
                        &generated,
                        Some((persist_kb_ids, persist_chat_model, persist_embedding_model)),
                        started_at_stream.elapsed().as_millis() as u64,
                    ) {
                        tracing::error!(
                            %error,
                            session_id = %session_id,
                            "Failed to persist streamed chat exchange"
                        );
                    }
                    let mut payload = frame("", &message_id, &session_id, chat_id.as_deref(), None);
                    if let Some(object) = payload.as_object_mut() {
                        object.insert(
                            "reference".to_string(),
                            crate::api::features::reference_payload(&generated.references),
                        );
                        if legacy {
                            object
                                .insert("answer".to_string(), serde_json::json!(generated.answer));
                        }
                    }
                    let event = serde_json::json!({ "code": 0, "message": "", "data": payload });
                    let _ = sender.send(Ok(Event::default().data(event.to_string())));
                }
                Err(error) => {
                    // A failed generation that still ended with `data: true` would look like a
                    // successful empty answer; report it instead.
                    let message = error.to_string();
                    tracing::error!(%message, "chat completion failed");
                    let event =
                        serde_json::json!({ "code": 102, "message": message, "data": null });
                    let _ = sender.send(Ok(Event::default().data(event.to_string())));
                }
            }
            let done = serde_json::json!({ "code": 0, "message": "", "data": true });
            let _ = sender.send(Ok(Event::default().data(done.to_string())));
        });
        return Sse::new(tokio_stream::wrappers::UnboundedReceiverStream::new(rx))
            .keep_alive(KeepAlive::default())
            .into_response();
    }

    // Non-stream: the guide documents one complete object.
    let history = if session_id.is_empty() {
        Vec::new()
    } else {
        state
            .conversations
            .get_for(&session_id, &auth.user_id)
            .map(|session| session.messages)
            .unwrap_or_default()
    };
    let generated = if session_id.is_empty() {
        sessionless_chat_answer(
            &state,
            &auth,
            chat_model.as_deref(),
            &history,
            &question,
            body.generation,
            None,
        )
        .await
    } else {
        crate::api::features::generate_chat_answer(
            &state,
            &auth,
            crate::api::features::ChatGenerationRequest {
                question: &question,
                kb_ids: &kb_ids,
                chat_model: chat_model.as_deref(),
                embedding_model: body.embedding_model.as_deref(),
                history: &history,
                generation: body.generation,
                metadata_condition: None,
                session_id: Some(session_id.as_str()),
            },
            None,
        )
        .await
    };
    match generated {
        Ok(generated) => {
            let persisted = persist_guide_exchange(
                &state.conversations,
                &session_id,
                &auth.user_id,
                &message_id,
                &question,
                &generated,
                Some((
                    kb_ids.clone(),
                    chat_model.clone(),
                    body.embedding_model.clone(),
                )),
                started_at.elapsed().as_millis() as u64,
            );
            match persisted {
                Ok(Some(_)) => {}
                Ok(None) if !session_id.is_empty() => {
                    return crate::server::api_error_code(
                        axum::http::StatusCode::NOT_FOUND,
                        crate::server::code::INVALID_OR_MISSING_DATA,
                        "Session not found!",
                    );
                }
                Ok(None) => {}
                Err(error) => {
                    let message = error.to_string();
                    tracing::error!(%message, session_id = %session_id, "Failed to persist chat exchange");
                    return crate::server::api_error_code(
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        crate::server::code::CONNECTION_ERROR,
                        &message,
                    );
                }
            }
            let mut data = serde_json::json!({
                "answer": generated.answer,
                "reference": crate::api::features::reference_payload(&generated.references),
                "audio_binary": null,
                "id": message_id,
                "session_id": session_id,
            });
            if let Some(chat_id) = chat_id.as_deref()
                && let Some(object) = data.as_object_mut()
            {
                object.insert("chat_id".to_string(), serde_json::json!(chat_id));
            }
            Json(serde_json::json!({ "code": 0, "message": "", "data": data })).into_response()
        }
        Err(error) => {
            let message = error.to_string();
            tracing::error!(%message, "chat completion failed");
            crate::server::api_error_code(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                crate::server::code::CONNECTION_ERROR,
                &message,
            )
        }
    }
}


