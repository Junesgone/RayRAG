//! Discord channel adapter (RAGFlow `api/channels/discord/channel.py`).
//!
//! Uses Discord's REST API for outbound messages (the same `channel.send` /
//! `MessageReference` contract the upstream `discord.py` client produces) and
//! exposes an event endpoint for `MESSAGE_CREATE` gateway events. The upstream
//! implementation also opens a gateway WebSocket; this build has no WebSocket
//! client dependency, so inbound events are fed through
//! `POST /api/v1/channels/discord/{account_id}/events` by a gateway forwarder.
//! Bot-authored messages are ignored, matching upstream.

use super::common::{
    InboundHttp, InboundReply, credential_str, http_client, retry_attempts, timeout_secs,
    with_retry,
};
use crate::channels::{
    Channel, HandlerSlot, IncomingMessage, MediaAttachment, Mention, MessageHandler,
    OutgoingMessage,
};
use anyhow::Context;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::{
    atomic::{AtomicBool, Ordering},
};
use tracing::{error, info, warn};

const DEFAULT_BASE_URL: &str = "https://discord.com/api/v10";

pub struct DiscordChannel {
    account_id: String,
    token: String,
    /// Discord application public key (Ed25519, 32 bytes) used to verify
    /// interaction callbacks.
    public_key: Option<[u8; 32]>,
    base_url: String,
    attempts: u32,
    client: reqwest::Client,
    slot: HandlerSlot,
    started: AtomicBool,
}

fn id_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

fn chat_type_of(data: &Value) -> String {
    if data.get("thread").is_some_and(|value| !value.is_null())
        || data.get("channel_type").and_then(|value| value.as_u64()) == Some(11)
    {
        return "thread".to_string();
    }
    match data.get("guild_id") {
        Some(Value::Null) | None => "p2p".to_string(),
        _ => "group".to_string(),
    }
}

fn extract_mentions(data: &Value) -> Vec<Mention> {
    let mut mentions = Vec::new();
    if let Some(list) = data.get("mentions").and_then(|value| value.as_array()) {
        for mention in list {
            let id = id_string(mention.get("id"));
            if id.is_empty() {
                continue;
            }
            let name = mention
                .get("global_name")
                .or_else(|| mention.get("username"))
                .and_then(|value| value.as_str())
                .map(str::to_string);
            mentions.push(Mention { id, name });
        }
    }
    mentions
}

fn extract_media(data: &Value) -> Vec<MediaAttachment> {
    let mut media = Vec::new();
    if let Some(attachments) = data.get("attachments").and_then(|value| value.as_array()) {
        for attachment in attachments {
            let url = attachment
                .get("url")
                .and_then(|value| value.as_str())
                .map(str::to_string);
            let file_id = id_string(attachment.get("id"));
            media.push(MediaAttachment {
                kind: "attachment".to_string(),
                url,
                file_id: if file_id.is_empty() { None } else { Some(file_id) },
                mime_type: attachment
                    .get("content_type")
                    .and_then(|value| value.as_str())
                    .map(str::to_string),
                caption: attachment
                    .get("filename")
                    .and_then(|value| value.as_str())
                    .map(str::to_string),
            });
        }
    }
    media
}

/// Normalize a Discord gateway event (`{t: "MESSAGE_CREATE", d: {...}}`) or a
/// bare message object (RAGFlow `DiscordChannel.on_message`).
pub fn normalize_message(account_id: &str, payload: &Value) -> Option<IncomingMessage> {
    let (event_type, data) = match payload.get("t").and_then(|value| value.as_str()) {
        Some(event_type) => (Some(event_type), payload.get("d")?),
        None => (
            payload.get("event_type").and_then(|value| value.as_str()),
            payload,
        ),
    };
    if let Some(event_type) = event_type
        && event_type != "MESSAGE_CREATE"
    {
        return None;
    }
    let author = data.get("author")?;
    if author.get("bot").and_then(|value| value.as_bool()) == Some(true) {
        return None;
    }
    let sender_id = id_string(author.get("id"));
    let chat_id = id_string(data.get("channel_id"));
    if sender_id.is_empty() || chat_id.is_empty() {
        return None;
    }
    let text = data
        .get("content")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    Some(IncomingMessage {
        channel: "discord".to_string(),
        account_id: account_id.to_string(),
        chat_id,
        chat_type: chat_type_of(data),
        message_id: id_string(data.get("id")),
        sender_id,
        text,
        mentions: extract_mentions(data),
        media: extract_media(data),
        raw: Some(data.clone()),
    })
}

impl DiscordChannel {
    pub fn new(account_id: &str, cfg: &Value) -> anyhow::Result<Self> {
        let token = credential_str(cfg, &["token", "bot_token"])
            .ok_or_else(|| anyhow::anyhow!("discord account '{account_id}' is missing token"))?;
        let base_url = credential_str(cfg, &["base_url", "api_base_url"])
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let public_key = match credential_str(
            cfg,
            &["public_key", "publicKey", "application_public_key"],
        ) {
            None => None,
            Some(value) => {
                let decoded = hex::decode(value.trim()).map_err(|_| {
                    anyhow::anyhow!(
                        "discord account '{account_id}' public_key must be a 64-character hex Ed25519 key"
                    )
                })?;
                Some(<[u8; 32]>::try_from(decoded).map_err(|_| {
                    anyhow::anyhow!(
                        "discord account '{account_id}' public_key must be a 64-character hex Ed25519 key"
                    )
                })?)
            }
        };
        let timeout = timeout_secs(cfg, 30);
        Ok(Self {
            account_id: account_id.to_string(),
            token,
            public_key,
            base_url,
            attempts: retry_attempts(cfg),
            client: http_client(timeout),
            slot: HandlerSlot::default(),
            started: AtomicBool::new(false),
        })
    }

    async fn send_message(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        if message.chat_id.trim().is_empty() {
            anyhow::bail!("discord account '{}' has no chat_id", self.account_id);
        }
        let mut body = json!({ "content": message.text });
        if let Some(reply_to) = &message.reply_to_message_id {
            body["message_reference"] = json!({
                "message_id": reply_to,
                "channel_id": message.chat_id,
                "fail_if_not_exists": false,
            });
        }
        let url = format!(
            "{}/channels/{}/messages",
            self.base_url.trim_end_matches('/'),
            message.chat_id
        );
        let client = self.client.clone();
        let token = self.token.clone();
        let attempts = self.attempts;
        let result = with_retry(attempts, 200, || {
            let client = client.clone();
            let url = url.clone();
            let token = token.clone();
            let body = body.clone();
            async move {
                let response = client
                    .post(&url)
                    .header("Authorization", format!("Bot {token}"))
                    .json(&body)
                    .send()
                    .await
                    .context("discord create-message transport error")?;
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(
                        "discord create-message failed: HTTP {status} {}",
                        text.chars().take(200).collect::<String>()
                    );
                }
                Ok(())
            }
        })
        .await;
        if let Err(error) = &result {
            error!(
                "[discord:{}] send failed chat_id={}: {error:#}",
                self.account_id, message.chat_id
            );
        }
        result
    }
}

#[async_trait]
impl Channel for DiscordChannel {
    fn channel_id(&self) -> &str {
        "discord"
    }

    fn account_id(&self) -> &str {
        &self.account_id
    }

    fn set_message_handler(&self, handler: MessageHandler) {
        self.slot.set(handler);
    }

    fn handler(&self) -> Option<MessageHandler> {
        self.slot.get()
    }

    async fn start(&self) -> anyhow::Result<()> {
        self.started.store(true, Ordering::SeqCst);
        info!(
            "[discord:{}] started (base_url={}, inbound=events endpoint)",
            self.account_id, self.base_url
        );
        Ok(())
    }

    async fn stop(&self) -> anyhow::Result<()> {
        self.started.store(false, Ordering::SeqCst);
        info!("[discord:{}] stopped", self.account_id);
        Ok(())
    }

    async fn send_text(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        self.send_message(message).await
    }

    async fn send_markdown(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        // Discord message content is natively markdown.
        self.send_message(message).await
    }

    async fn handle_raw(&self, payload: &Value) -> anyhow::Result<Option<Value>> {
        if let Some(incoming) = normalize_message(&self.account_id, payload) {
            self.dispatch(incoming).await;
        }
        Ok(None)
    }

    async fn handle_inbound(&self, request: &InboundHttp) -> anyhow::Result<InboundReply> {
        let Some(public_key) = self.public_key.as_ref() else {
            return Err(super::common::inbound_error(
                axum::http::StatusCode::FORBIDDEN,
                "discord inbound webhooks are disabled: configure the application public_key (Ed25519, 64 hex characters) from the Discord Developer Portal",
            ));
        };
        let signature = request.header("x-signature-ed25519").unwrap_or_default();
        let timestamp = request.header("x-signature-timestamp").unwrap_or_default();
        if signature.is_empty() || timestamp.is_empty() {
            return Err(super::common::inbound_error(
                axum::http::StatusCode::UNAUTHORIZED,
                "discord signature verification failed: missing X-Signature-Ed25519/X-Signature-Timestamp",
            ));
        }
        let mut message = Vec::with_capacity(timestamp.len() + request.body.len());
        message.extend_from_slice(timestamp.as_bytes());
        message.extend_from_slice(&request.body);
        if !super::common::verify_ed25519(public_key, &message, &signature) {
            warn!("[discord:{}] rejected inbound with invalid Ed25519 signature", self.account_id);
            return Err(super::common::inbound_error(
                axum::http::StatusCode::UNAUTHORIZED,
                "discord signature verification failed",
            ));
        }
        let payload = request.body_json()?;
        // Interaction PING must be answered with the same type.
        if payload.get("type").and_then(Value::as_u64) == Some(1) {
            return Ok(InboundReply::Json(json!({ "type": 1 })));
        }
        let reply = self.handle_raw(&payload).await?;
        Ok(match reply {
            Some(reply) => InboundReply::Json(reply),
            None => InboundReply::Json(json!({ "code": 0, "message": "ok" })),
        })
    }
}
