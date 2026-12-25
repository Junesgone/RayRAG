//! LINE Messaging API channel adapter (RAGFlow `api/channels/line/channel.py`).
//!
//! Verifies the `X-Line-Signature` header (HMAC-SHA256 over the raw request
//! body, base64), normalizes text/media message events with group/room/user
//! sources, caches single-use reply tokens by message id, and replies through
//! `/v2/bot/message/reply` (falling back to `/push` when the token expired or
//! no `reply_to_message_id` was given).

use super::common::{
    InboundHttp, InboundReply, constant_time_eq, credential_str, hmac_sha256_base64, http_client,
    inbound_error, retry_attempts, timeout_secs, with_retry,
};
use crate::channels::{
    Channel, HandlerSlot, IncomingMessage, MediaAttachment, Mention, MessageHandler,
    OutgoingMessage,
};
use anyhow::Context;
use async_trait::async_trait;
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use tracing::{error, info, warn};

const DEFAULT_BASE_URL: &str = "https://api.line.me";

pub struct LineChannel {
    account_id: String,
    channel_secret: String,
    channel_access_token: String,
    base_url: String,
    attempts: u32,
    client: reqwest::Client,
    slot: HandlerSlot,
    started: AtomicBool,
    reply_tokens: Mutex<HashMap<String, String>>,
}

fn source_chat(source: &Value) -> (String, String) {
    let kind = source.get("type").and_then(|value| value.as_str()).unwrap_or("");
    match kind {
        "group" => (
            "group".to_string(),
            source
                .get("groupId")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
        ),
        "room" => (
            "group".to_string(),
            source
                .get("roomId")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
        ),
        "user" => (
            "p2p".to_string(),
            source
                .get("userId")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
        ),
        other => (
            if other.is_empty() {
                "unknown".to_string()
            } else {
                other.to_string()
            },
            source
                .get("userId")
                .or_else(|| source.get("groupId"))
                .or_else(|| source.get("roomId"))
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
        ),
    }
}

fn extract_mentions(message: &Value) -> Vec<Mention> {
    let mut mentions = Vec::new();
    let mentionees = message
        .get("mention")
        .and_then(|mention| mention.get("mentionees"))
        .and_then(|value| value.as_array());
    if let Some(mentionees) = mentionees {
        for mentionee in mentionees {
            let id = mentionee
                .get("userId")
                .and_then(|value| value.as_str())
                .map(str::to_string)
                .or_else(|| {
                    (mentionee.get("isSelf").and_then(|value| value.as_bool()) == Some(true))
                        .then(|| "self".to_string())
                })
                .unwrap_or_default();
            if id.is_empty() {
                continue;
            }
            mentions.push(Mention { id, name: None });
        }
    }
    mentions
}

fn extract_media(message: &Value) -> Vec<MediaAttachment> {
    let kind = message
        .get("type")
        .and_then(|value| value.as_str())
        .unwrap_or("");
    match kind {
        "image" | "video" | "audio" | "file" => {
            let file_id = message
                .get("id")
                .and_then(|value| value.as_str())
                .map(str::to_string);
            let caption = message
                .get("fileName")
                .or_else(|| message.get("text"))
                .and_then(|value| value.as_str())
                .map(str::to_string);
            vec![MediaAttachment {
                kind: kind.to_string(),
                url: None,
                file_id,
                mime_type: None,
                caption,
            }]
        }
        _ => Vec::new(),
    }
}

/// Normalize one LINE webhook event, returning the message and its single-use
/// reply token (RAGFlow `LineChannel.handle_event`).
pub fn normalize_event(
    account_id: &str,
    event: &Value,
) -> Option<(IncomingMessage, Option<String>)> {
    if event.get("type").and_then(|value| value.as_str()) != Some("message") {
        return None;
    }
    let message = event.get("message")?;
    let message_type = message.get("type").and_then(|value| value.as_str()).unwrap_or("");
    let supported = matches!(message_type, "text" | "image" | "video" | "audio" | "file");
    if !supported {
        return None;
    }
    let source = event.get("source").cloned().unwrap_or(Value::Null);
    let (chat_type, chat_id) = source_chat(&source);
    let sender_id = source
        .get("userId")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    let message_id = message
        .get("id")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    if message_id.is_empty() {
        return None;
    }
    let text = if message_type == "text" {
        message
            .get("text")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string()
    } else {
        message
            .get("text")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string()
    };
    let reply_token = event
        .get("replyToken")
        .and_then(|value| value.as_str())
        .filter(|token| !token.is_empty())
        .map(str::to_string);
    Some((
        IncomingMessage {
            channel: "line".to_string(),
            account_id: account_id.to_string(),
            chat_id,
            chat_type,
            message_id,
            sender_id,
            text,
            mentions: extract_mentions(message),
            media: extract_media(message),
            raw: Some(event.clone()),
        },
        reply_token,
    ))
}

impl LineChannel {
    pub fn new(account_id: &str, cfg: &Value) -> anyhow::Result<Self> {
        let channel_secret = credential_str(cfg, &["channel_secret", "channelSecret"])
            .ok_or_else(|| anyhow::anyhow!("line account '{account_id}' is missing channel_secret"))?;
        let channel_access_token =
            credential_str(cfg, &["channel_access_token", "channelAccessToken"]).ok_or_else(
                || anyhow::anyhow!("line account '{account_id}' is missing channel_access_token"),
            )?;
        let base_url = credential_str(cfg, &["base_url", "api_base_url"])
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let timeout = timeout_secs(cfg, 30);
        Ok(Self {
            account_id: account_id.to_string(),
            channel_secret,
            channel_access_token,
            base_url,
            attempts: retry_attempts(cfg),
            client: http_client(timeout),
            slot: HandlerSlot::default(),
            started: AtomicBool::new(false),
            reply_tokens: Mutex::new(HashMap::new()),
        })
    }

    async fn post_messages(&self, url: String, body: Value) -> anyhow::Result<()> {
        let client = self.client.clone();
        let token = self.channel_access_token.clone();
        let attempts = self.attempts;
        with_retry(attempts, 200, || {
            let client = client.clone();
            let url = url.clone();
            let token = token.clone();
            let body = body.clone();
            async move {
                let response = client
                    .post(&url)
                    .bearer_auth(&token)
                    .json(&body)
                    .send()
                    .await
                    .context("line message send transport error")?;
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(
                        "line send failed: HTTP {status} {}",
                        text.chars().take(200).collect::<String>()
                    );
                }
                Ok(())
            }
        })
        .await
    }

    async fn send_messages(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        let base = self.base_url.trim_end_matches('/');
        let reply_token = if let Some(reply_to) = &message.reply_to_message_id {
            self.reply_tokens
                .lock()
                .ok()
                .and_then(|mut tokens| tokens.remove(reply_to))
        } else {
            None
        };
        let result: anyhow::Result<()> = async {
            if let Some(token) = reply_token {
                let reply = self
                    .post_messages(
                        format!("{base}/v2/bot/message/reply"),
                        json!({
                            "replyToken": token,
                            "messages": [ { "type": "text", "text": message.text } ],
                        }),
                    )
                    .await;
                match reply {
                    Ok(()) => return Ok(()),
                    Err(error) => {
                        // Reply tokens are single-use and expire quickly; fall back
                        // to a push so a late reply is still delivered.
                        warn!(
                            "[line:{}] reply token failed, falling back to push: {error:#}",
                            self.account_id
                        );
                        if message.chat_id.trim().is_empty() {
                            return Err(error);
                        }
                    }
                }
            }
            if message.chat_id.trim().is_empty() {
                anyhow::bail!("line account '{}' has no chat_id for push send", self.account_id);
            }
            self.post_messages(
                format!("{base}/v2/bot/message/push"),
                json!({
                    "to": message.chat_id,
                    "messages": [ { "type": "text", "text": message.text } ],
                }),
            )
            .await
        }
        .await;
        if let Err(error) = &result {
            error!(
                "[line:{}] send failed chat_id={}: {error:#}",
                self.account_id, message.chat_id
            );
        }
        result
    }
}

#[async_trait]
impl Channel for LineChannel {
    fn channel_id(&self) -> &str {
        "line"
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
            "[line:{}] started (inbound=webhook endpoint, base_url={})",
            self.account_id, self.base_url
        );
        Ok(())
    }

    async fn stop(&self) -> anyhow::Result<()> {
        self.started.store(false, Ordering::SeqCst);
        if let Ok(mut tokens) = self.reply_tokens.lock() {
            tokens.clear();
        }
        info!("[line:{}] stopped", self.account_id);
        Ok(())
    }

    async fn send_text(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        self.send_messages(message).await
    }

    async fn send_markdown(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        // LINE text messages render plain text; markdown falls back to text.
        self.send_messages(message).await
    }

    async fn handle_raw(&self, payload: &Value) -> anyhow::Result<Option<Value>> {
        let events = payload
            .get("events")
            .and_then(|value| value.as_array())
            .cloned()
            .unwrap_or_default();
        for event in events {
            let Some((incoming, reply_token)) = normalize_event(&self.account_id, &event) else {
                continue;
            };
            if let Some(token) = reply_token
                && let Ok(mut tokens) = self.reply_tokens.lock()
            {
                tokens.insert(incoming.message_id.clone(), token);
            }
            self.dispatch(incoming).await;
        }
        Ok(None)
    }

    async fn handle_inbound(&self, request: &InboundHttp) -> anyhow::Result<InboundReply> {
        let signature = request.header("x-line-signature").unwrap_or_default();
        let expected = hmac_sha256_base64(self.channel_secret.as_bytes(), &request.body);
        if signature.is_empty()
            || !constant_time_eq(signature.as_bytes(), expected.as_bytes())
        {
            warn!(
                "[line:{}] rejected inbound with invalid signature",
                self.account_id
            );
            return Err(inbound_error(
                StatusCode::UNAUTHORIZED,
                "line signature verification failed",
            ));
        }
        let payload = request.body_json()?;
        let reply = self.handle_raw(&payload).await?;
        Ok(match reply {
            Some(reply) => InboundReply::Json(reply),
            None => InboundReply::Json(json!({ "code": 0, "message": "ok" })),
        })
    }
}
