//! Telegram channel adapter (RAGFlow `api/channels/telegram/channel.py`).
//!
//! Upstream uses `python-telegram-bot` long polling; this port implements the
//! same behaviour directly over the Bot HTTP API (`getUpdates` long-poll loop
//! started by `start()`, `sendMessage` outbound with `reply_parameters`),
//! plus a webhook inbound endpoint for deployments that prefer webhooks.
//! Chat type mapping mirrors upstream (`private` -> p2p, `group`/`supergroup`
//! -> group, `channel` -> channel).

use super::common::{
    InboundHttp, InboundReply, constant_time_eq, credential_bool, credential_str, credential_u64,
    http_client, inbound_error, retry_attempts, timeout_secs, with_retry,
};
use crate::channels::{
    Channel, HandlerSlot, IncomingMessage, MediaAttachment, Mention, MessageHandler,
    OutgoingMessage,
};
use anyhow::Context;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;
use tracing::{error, info, warn};

const DEFAULT_BASE_URL: &str = "https://api.telegram.org";

struct TelegramInner {
    account_id: String,
    token: String,
    base_url: String,
    client: reqwest::Client,
    attempts: u32,
    slot: HandlerSlot,
    offset: Mutex<i64>,
}

impl TelegramInner {
    fn api_url(&self, method: &str) -> String {
        format!(
            "{}/bot{}/{}",
            self.base_url.trim_end_matches('/'),
            self.token,
            method
        )
    }
}

pub struct TelegramChannel {
    inner: Arc<TelegramInner>,
    polling: bool,
    poll_interval_ms: u64,
    poll_timeout_secs: u64,
    /// Secret token configured both in Telegram's setWebhook call and here;
    /// every webhook request must echo it in the header below.
    webhook_secret: Option<String>,
    started: AtomicBool,
    stop: Arc<AtomicBool>,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

fn mask_token(token: &str) -> String {
    if token.len() <= 8 {
        return "***".to_string();
    }
    format!("{}...{}", &token[..4], &token[token.len() - 4..])
}

fn chat_type_of(chat_type: &str) -> String {
    match chat_type {
        "private" => "p2p".to_string(),
        "group" | "supergroup" => "group".to_string(),
        "channel" => "channel".to_string(),
        other if !other.is_empty() => other.to_string(),
        _ => "unknown".to_string(),
    }
}

fn extract_mentions(text: &str, entities: &Value) -> Vec<Mention> {
    let mut mentions = Vec::new();
    let Some(entities) = entities.as_array() else {
        return mentions;
    };
    let chars: Vec<char> = text.chars().collect();
    for entity in entities {
        let entity_type = entity.get("type").and_then(|value| value.as_str()).unwrap_or("");
        match entity_type {
            "text_mention" => {
                let user = entity.get("user");
                let id = user
                    .and_then(|user| user.get("id"))
                    .map(|value| value.to_string())
                    .unwrap_or_default();
                let name = user
                    .and_then(|user| {
                        user.get("username")
                            .or_else(|| user.get("first_name"))
                    })
                    .and_then(|value| value.as_str())
                    .map(str::to_string);
                if !id.is_empty() {
                    mentions.push(Mention { id, name });
                }
            }
            "mention" => {
                let offset = entity.get("offset").and_then(|value| value.as_u64()).unwrap_or(0) as usize;
                let length = entity.get("length").and_then(|value| value.as_u64()).unwrap_or(0) as usize;
                if length > 0 && offset < chars.len() {
                    let end = (offset + length).min(chars.len());
                    let handle: String = chars[offset..end].iter().collect();
                    mentions.push(Mention {
                        id: handle.trim_start_matches('@').to_string(),
                        name: Some(handle),
                    });
                }
            }
            _ => {}
        }
    }
    mentions
}

fn extract_media(message: &Value) -> Vec<MediaAttachment> {
    let mut media = Vec::new();
    let caption = message
        .get("caption")
        .and_then(|value| value.as_str())
        .map(str::to_string);
    if let Some(photos) = message.get("photo").and_then(|value| value.as_array()) {
        if let Some(file_id) = photos
            .last()
            .and_then(|photo| photo.get("file_id"))
            .and_then(|value| value.as_str())
        {
            media.push(MediaAttachment {
                kind: "image".to_string(),
                url: None,
                file_id: Some(file_id.to_string()),
                mime_type: None,
                caption: caption.clone(),
            });
        }
    }
    for (field, kind) in [
        ("document", "document"),
        ("audio", "audio"),
        ("video", "video"),
        ("voice", "voice"),
        ("video_note", "video_note"),
        ("sticker", "sticker"),
        ("animation", "animation"),
    ] {
        if let Some(object) = message.get(field).filter(|value| value.is_object())
            && let Some(file_id) = object.get("file_id").and_then(|value| value.as_str())
        {
            media.push(MediaAttachment {
                kind: kind.to_string(),
                url: None,
                file_id: Some(file_id.to_string()),
                mime_type: object
                    .get("mime_type")
                    .and_then(|value| value.as_str())
                    .map(str::to_string),
                caption: caption.clone(),
            });
        }
    }
    media
}

/// Normalize one Telegram `Update` (RAGFlow `TelegramChannel._on_update`).
pub fn normalize_update(account_id: &str, update: &Value) -> Option<IncomingMessage> {
    let message = update
        .get("message")
        .or_else(|| update.get("edited_message"))
        .or_else(|| update.get("channel_post"))
        .or_else(|| update.get("edited_channel_post"))
        .or_else(|| update.get("callback_query").and_then(|query| query.get("message")))?;
    let from = message.get("from").filter(|value| value.is_object())?;
    if from.get("is_bot").and_then(|value| value.as_bool()) == Some(true) {
        return None;
    }
    let sender_id = from
        .get("id")
        .map(|value| value.to_string())
        .unwrap_or_default();
    if sender_id.is_empty() || sender_id == "null" {
        return None;
    }
    let chat = message.get("chat")?;
    let chat_id = chat
        .get("id")
        .map(|value| value.to_string())
        .unwrap_or_default();
    if chat_id.is_empty() {
        return None;
    }
    let chat_type = chat_type_of(
        chat.get("type")
            .and_then(|value| value.as_str())
            .unwrap_or(""),
    );
    let text = message
        .get("text")
        .or_else(|| message.get("caption"))
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    let entities = message
        .get("entities")
        .or_else(|| message.get("caption_entities"))
        .cloned()
        .unwrap_or(Value::Null);
    let message_id = message
        .get("message_id")
        .map(|value| value.to_string())
        .unwrap_or_default();
    Some(IncomingMessage {
        channel: "telegram".to_string(),
        account_id: account_id.to_string(),
        chat_id,
        chat_type,
        message_id,
        sender_id,
        text,
        mentions: extract_mentions(
            message
                .get("text")
                .and_then(|value| value.as_str())
                .unwrap_or(""),
            &entities,
        ),
        media: extract_media(message),
        raw: Some(update.clone()),
    })
}

impl TelegramChannel {
    pub fn new(account_id: &str, cfg: &Value) -> anyhow::Result<Self> {
        let token = credential_str(cfg, &["token", "bot_token"])
            .ok_or_else(|| anyhow::anyhow!("telegram account '{account_id}' is missing token"))?;
        let base_url = credential_str(cfg, &["base_url", "api_base_url", "api_base"])
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let poll_interval_ms = credential_u64(cfg, &["poll_interval_ms"]).unwrap_or(500).max(1);
        let poll_timeout_secs = credential_u64(cfg, &["poll_timeout_secs"]).unwrap_or(25);
        let webhook_secret =
            credential_str(cfg, &["webhook_secret", "webhookSecret", "secret_token"]);
        let timeout = timeout_secs(cfg, 35).max(poll_timeout_secs + 5);
        Ok(Self {
            inner: Arc::new(TelegramInner {
                account_id: account_id.to_string(),
                token,
                base_url,
                client: http_client(timeout),
                attempts: retry_attempts(cfg),
                slot: HandlerSlot::default(),
                offset: Mutex::new(0),
            }),
            polling: credential_bool(cfg, &["polling"], true),
            poll_interval_ms,
            poll_timeout_secs,
            webhook_secret,
            started: AtomicBool::new(false),
            stop: Arc::new(AtomicBool::new(false)),
            task: Mutex::new(None),
        })
    }

    async fn send_message(&self, message: &OutgoingMessage, parse_mode: Option<&str>) -> anyhow::Result<()> {
        let mut body = json!({
            "chat_id": message.chat_id,
            "text": message.text,
        });
        if let Ok(chat_id) = message.chat_id.trim().parse::<i64>() {
            body["chat_id"] = json!(chat_id);
        }
        if let Some(mode) = parse_mode {
            body["parse_mode"] = json!(mode);
        }
        if let Some(reply_to) = &message.reply_to_message_id
            && let Ok(message_id) = reply_to.trim().parse::<i64>()
        {
            body["reply_parameters"] = json!({
                "message_id": message_id,
                "allow_sending_without_reply": true,
            });
        }
        let inner = self.inner.clone();
        let attempts = inner.attempts;
        let url = inner.api_url("sendMessage");
        let result = with_retry(attempts, 200, || {
            let client = inner.client.clone();
            let url = url.clone();
            let body = body.clone();
            async move {
                let response = client
                    .post(&url)
                    .json(&body)
                    .send()
                    .await
                    .context("telegram sendMessage transport error")?;
                let status = response.status();
                let value: Value = response.json().await.unwrap_or(Value::Null);
                if !status.is_success() || value.get("ok").and_then(|value| value.as_bool()) != Some(true) {
                    anyhow::bail!(
                        "telegram sendMessage failed: HTTP {status} {}",
                        value
                            .get("description")
                            .and_then(|value| value.as_str())
                            .unwrap_or("unknown error")
                    );
                }
                Ok(())
            }
        })
        .await;
        if let Err(error) = &result {
            error!(
                "[telegram:{}] send failed chat_id={}: {error:#}",
                inner.account_id, message.chat_id
            );
        }
        result
    }
}

async fn run_polling(
    inner: Arc<TelegramInner>,
    interval_ms: u64,
    poll_timeout_secs: u64,
    stop: Arc<AtomicBool>,
) {
    let url = inner.api_url("getUpdates");
    while !stop.load(Ordering::SeqCst) {
        let offset = inner
            .offset
            .lock()
            .map(|offset| *offset)
            .unwrap_or(0);
        let response = inner
            .client
            .get(&url)
            .query(&[
                ("offset", offset.to_string()),
                ("timeout", poll_timeout_secs.to_string()),
            ])
            .send()
            .await;
        let value: Value = match response {
            Ok(response) => match response.json().await {
                Ok(value) => value,
                Err(error) => {
                    warn!("[telegram:{}] getUpdates invalid JSON: {error}", inner.account_id);
                    tokio::time::sleep(Duration::from_millis(interval_ms.max(500) * 4)).await;
                    continue;
                }
            },
            Err(error) => {
                warn!("[telegram:{}] getUpdates transport error: {error}", inner.account_id);
                tokio::time::sleep(Duration::from_millis(interval_ms.max(500) * 4)).await;
                continue;
            }
        };
        if value.get("ok").and_then(|value| value.as_bool()) != Some(true) {
            warn!(
                "[telegram:{}] getUpdates failed: {}",
                inner.account_id,
                value
                    .get("description")
                    .and_then(|value| value.as_str())
                    .unwrap_or("unknown error")
            );
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        }
        let updates = value
            .get("result")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        if updates.is_empty() {
            tokio::time::sleep(Duration::from_millis(interval_ms)).await;
            continue;
        }
        for update in updates {
            if let Some(update_id) = update.get("update_id").and_then(|value| value.as_i64())
                && let Ok(mut offset) = inner.offset.lock()
            {
                *offset = (*offset).max(update_id + 1);
            }
            if let Some(incoming) = normalize_update(&inner.account_id, &update) {
                inner.slot.dispatch(incoming).await;
            }
        }
    }
}

#[async_trait]
impl Channel for TelegramChannel {
    fn channel_id(&self) -> &str {
        "telegram"
    }

    fn account_id(&self) -> &str {
        &self.inner.account_id
    }

    fn set_message_handler(&self, handler: MessageHandler) {
        self.inner.slot.set(handler);
    }

    fn handler(&self) -> Option<MessageHandler> {
        self.inner.slot.get()
    }

    async fn start(&self) -> anyhow::Result<()> {
        self.started.store(true, Ordering::SeqCst);
        info!(
            "[telegram:{}] started (token={}, polling={}, base_url={})",
            self.inner.account_id,
            mask_token(&self.inner.token),
            self.polling,
            self.inner.base_url
        );
        if self.polling {
            let mut task = self.task.lock().unwrap();
            let already_running = task.as_ref().is_some_and(|handle| !handle.is_finished());
            if !already_running {
                self.stop.store(false, Ordering::SeqCst);
                let inner = self.inner.clone();
                let stop = self.stop.clone();
                let interval = self.poll_interval_ms;
                let poll_timeout = self.poll_timeout_secs;
                *task = Some(tokio::spawn(run_polling(inner, interval, poll_timeout, stop)));
            }
        }
        Ok(())
    }

    async fn stop(&self) -> anyhow::Result<()> {
        self.started.store(false, Ordering::SeqCst);
        self.stop.store(true, Ordering::SeqCst);
        let handle = self.task.lock().unwrap().take();
        if let Some(handle) = handle {
            handle.abort();
            let _ = handle.await;
        }
        if let Ok(mut offset) = self.inner.offset.lock() {
            *offset = 0;
        }
        info!("[telegram:{}] stopped", self.inner.account_id);
        Ok(())
    }

    async fn send_text(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        self.send_message(message, None).await
    }

    async fn send_markdown(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        self.send_message(message, Some("Markdown")).await
    }

    async fn handle_raw(&self, payload: &Value) -> anyhow::Result<Option<Value>> {
        if let Some(incoming) = normalize_update(&self.inner.account_id, payload) {
            self.dispatch(incoming).await;
        }
        Ok(None)
    }

    async fn handle_inbound(&self, request: &InboundHttp) -> anyhow::Result<InboundReply> {
        let Some(secret) = self.webhook_secret.as_deref() else {
            return Err(inbound_error(
                axum::http::StatusCode::FORBIDDEN,
                "telegram webhook is disabled: configure webhook_secret and register the same secret_token with setWebhook",
            ));
        };
        let supplied = request
            .header("x-telegram-bot-api-secret-token")
            .unwrap_or_default();
        if supplied.is_empty() || !constant_time_eq(supplied.as_bytes(), secret.as_bytes()) {
            warn!("[telegram:{}] rejected inbound with invalid secret token", self.inner.account_id);
            return Err(inbound_error(
                axum::http::StatusCode::UNAUTHORIZED,
                "telegram secret token verification failed",
            ));
        }
        let payload = request.body_json()?;
        let reply = self.handle_raw(&payload).await?;
        Ok(match reply {
            Some(reply) => InboundReply::Json(reply),
            None => InboundReply::Json(json!({ "ok": true })),
        })
    }
}
