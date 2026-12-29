//! DingTalk channel adapter (RAGFlow `api/channels/dingtalk/channel.py`).
//!
//! The upstream implementation uses DingTalk's Stream WebSocket protocol; this
//! port keeps the same message contract and reply path (sessionWebhook cache +
//! markdown/text replies, dedup by msgId, callback ack) and exposes the inbound
//! callback at `POST /api/v1/channels/dingtalk/{account_id}/callback` so a
//! stream gateway / webhook forwarder can feed the raw callback payload.
//! Outgoing robot/webhook URLs can be signed with `sign_secret` (DingTalk
//! `timestamp + "\n" + secret` HMAC-SHA256 scheme).

use super::common::{
    InboundHttp, InboundReply, constant_time_eq, credential_str, hmac_sha256_base64, http_client,
    inbound_error, percent_encode_component, retry_attempts, timeout_secs, with_retry,
};
use crate::channels::{
    Channel, HandlerSlot, IncomingMessage, MediaAttachment, Mention, MessageHandler,
    OutgoingMessage,
};
use anyhow::Context;
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{debug, error, info, warn};

const MESSAGE_TTL: Duration = Duration::from_secs(3600);

pub struct DingTalkChannel {
    account_id: String,
    client_id: String,
    client_secret: String,
    api_base: String,
    default_session_webhook: Option<String>,
    sign_secret: Option<String>,
    timeout_secs: u64,
    attempts: u32,
    client: reqwest::Client,
    slot: HandlerSlot,
    started: AtomicBool,
    session_webhooks: Mutex<HashMap<String, String>>,
    processed: Mutex<HashMap<String, Instant>>,
    inflight: Mutex<HashMap<String, Instant>>,
}

/// Mask a secret for logs (RAGFlow `DingTalkChannel._mask`).
fn mask(value: &str) -> String {
    if value.len() <= 8 {
        return "***".to_string();
    }
    format!("{}...{}", &value[..4], &value[value.len() - 4..])
}

/// Extract message text from DingTalk's text/content variants
/// (RAGFlow `DingTalkChannel._extract_text`).
pub fn extract_text(data: &Value) -> String {
    if let Some(text) = data.get("text") {
        if let Some(content) = text.get("content").and_then(|value| value.as_str()) {
            return content.to_string();
        }
        if let Some(content) = text.as_str() {
            return content.to_string();
        }
    }
    if let Some(content) = data.get("content") {
        if content.is_object() {
            for key in ["text", "content", "recognition"] {
                if let Some(value) = content.get(key).and_then(|value| value.as_str())
                    && !value.trim().is_empty()
                {
                    return value.to_string();
                }
            }
        }
        if let Some(value) = content.as_str() {
            return value.to_string();
        }
    }
    String::new()
}

fn normalize_chat_type(conversation_type: &str) -> String {
    match conversation_type.trim() {
        "2" | "group" | "GROUP" => "group".to_string(),
        _ => "p2p".to_string(),
    }
}

fn extract_mentions(data: &Value) -> Vec<Mention> {
    let mut mentions = Vec::new();
    if let Some(users) = data.get("atUsers").and_then(|value| value.as_array()) {
        for user in users {
            let id = user
                .get("staffId")
                .or_else(|| user.get("dedicatedStaffId"))
                .or_else(|| user.get("userId"))
                .and_then(|value| value.as_str())
                .unwrap_or("");
            if id.is_empty() {
                continue;
            }
            let name = user
                .get("nick")
                .or_else(|| user.get("name"))
                .and_then(|value| value.as_str())
                .map(str::to_string);
            mentions.push(Mention {
                id: id.to_string(),
                name,
            });
        }
    }
    mentions
}

fn extract_media(data: &Value) -> Vec<MediaAttachment> {
    let mut media = Vec::new();
    let msgtype = data
        .get("msgtype")
        .or_else(|| data.get("msgType"))
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let download_code = data
        .get("content")
        .and_then(|content| {
            content
                .get("pictureDownloadCode")
                .or_else(|| content.get("downloadCode"))
        })
        .and_then(|value| value.as_str());
    if matches!(msgtype, "picture" | "audio" | "video" | "file") || download_code.is_some() {
        let kind = match msgtype {
            "picture" => "image",
            "audio" => "audio",
            "video" => "video",
            "file" => "file",
            _ => "image",
        };
        media.push(MediaAttachment {
            kind: kind.to_string(),
            url: None,
            file_id: download_code.map(str::to_string),
            mime_type: None,
            caption: None,
        });
    }
    media
}

impl DingTalkChannel {
    pub fn new(account_id: &str, cfg: &Value) -> anyhow::Result<Self> {
        let client_id = credential_str(cfg, &["client_id", "clientId", "app_key", "appKey"])
            .ok_or_else(|| anyhow::anyhow!("dingtalk account '{account_id}' is missing client_id"))?;
        let client_secret =
            credential_str(cfg, &["client_secret", "clientSecret", "app_secret", "appSecret"])
                .ok_or_else(|| {
                    anyhow::anyhow!("dingtalk account '{account_id}' is missing client_secret")
                })?;
        let api_base = credential_str(cfg, &["api_base", "api_base_url"])
            .unwrap_or_else(|| "https://api.dingtalk.com".to_string());
        let default_session_webhook =
            credential_str(cfg, &["session_webhook", "sessionWebhook", "webhook_url", "webhook"]);
        let sign_secret = credential_str(cfg, &["sign_secret", "signSecret", "secret"]);
        let timeout = timeout_secs(cfg, 30);
        Ok(Self {
            account_id: account_id.to_string(),
            client_id,
            client_secret,
            api_base,
            default_session_webhook,
            sign_secret,
            timeout_secs: timeout,
            attempts: retry_attempts(cfg),
            client: http_client(timeout),
            slot: HandlerSlot::default(),
            started: AtomicBool::new(false),
            session_webhooks: Mutex::new(HashMap::new()),
            processed: Mutex::new(HashMap::new()),
            inflight: Mutex::new(HashMap::new()),
        })
    }

    /// Sign an outbound robot webhook URL (DingTalk `timestamp + "\n" + secret`).
    pub fn signed_webhook_url(&self, webhook: &str) -> String {
        let Some(secret) = &self.sign_secret else {
            return webhook.to_string();
        };
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0);
        let string_to_sign = format!("{timestamp}\n{secret}");
        let sign = hmac_sha256_base64(secret.as_bytes(), string_to_sign.as_bytes());
        let separator = if webhook.contains('?') { '&' } else { '?' };
        format!(
            "{webhook}{separator}timestamp={timestamp}&sign={}",
            percent_encode_component(&sign)
        )
    }

    fn prune_cache(&self) {
        let cutoff = Instant::now() - MESSAGE_TTL;
        let prune = |cache: &Mutex<HashMap<String, Instant>>| {
            if let Ok(mut map) = cache.lock() {
                map.retain(|_, seen| *seen > cutoff);
            }
        };
        prune(&self.processed);
        prune(&self.inflight);
    }

    fn build_dedup_key(data: &Value, envelope: &Value) -> String {
        if let Some(message_id) = data
            .get("msgId")
            .or_else(|| envelope.get("msgId"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return format!("msg:{message_id}");
        }
        if let Some(callback_id) = envelope
            .get("headers")
            .and_then(|headers| headers.get("messageId"))
            .or_else(|| envelope.get("messageId"))
            .or_else(|| data.get("messageId"))
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return format!("callback:{callback_id}");
        }
        let conversation_id = data
            .get("conversationId")
            .or_else(|| data.get("chatId"))
            .or_else(|| data.get("openConversationId"))
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let sender_id = data
            .get("senderId")
            .or_else(|| data.get("senderStaffId"))
            .or_else(|| data.get("userId"))
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let text = extract_text(data);
        let event_ts = data
            .get("eventTime")
            .or_else(|| envelope.get("eventTime"))
            .or_else(|| data.get("timestamp"))
            .or_else(|| envelope.get("timestamp"))
            .and_then(|value| value.as_str())
            .unwrap_or("");
        if !conversation_id.is_empty() && !sender_id.is_empty() && !text.trim().is_empty() {
            let digest = &super::common::sha256_hex(text.trim().as_bytes())[..16];
            let suffix = if event_ts.is_empty() {
                String::new()
            } else {
                format!(":{event_ts}")
            };
            return format!("fallback:{conversation_id}:{sender_id}{suffix}:{digest}");
        }
        String::new()
    }

    fn normalize(&self, payload: &Value) -> Option<(IncomingMessage, String)> {
        let envelope = payload;
        let data: Value = match payload.get("data") {
            Some(Value::String(raw)) => {
                serde_json::from_str::<Value>(raw).unwrap_or(Value::Null)
            }
            Some(other) => other.clone(),
            None => payload.clone(),
        };
        if !data.is_object() {
            return None;
        }
        let session_webhook = data
            .get("sessionWebhook")
            .or_else(|| envelope.get("sessionWebhook"))
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let chat_id = data
            .get("conversationId")
            .or_else(|| data.get("chatId"))
            .or_else(|| data.get("openConversationId"))
            .or_else(|| data.get("msgId"))
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let sender_id = data
            .get("senderId")
            .or_else(|| data.get("senderStaffId"))
            .or_else(|| data.get("userId"))
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let message_id = data
            .get("msgId")
            .or_else(|| envelope.get("msgId"))
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let chat_type = normalize_chat_type(
            data.get("conversationType")
                .and_then(|value| value.as_str())
                .unwrap_or(""),
        );
        let text = extract_text(&data);
        let dedup_key = Self::build_dedup_key(&data, envelope);
        if !session_webhook.is_empty() && !chat_id.is_empty()
            && let Ok(mut cache) = self.session_webhooks.lock()
        {
            cache.insert(chat_id.clone(), session_webhook);
        }
        if text.trim().is_empty() || chat_id.is_empty() || sender_id.is_empty() {
            return None;
        }
        let incoming = IncomingMessage {
            channel: "dingtalk".to_string(),
            account_id: self.account_id.clone(),
            chat_id,
            chat_type,
            message_id: if message_id.is_empty() {
                dedup_key.clone()
            } else {
                message_id
            },
            sender_id,
            text,
            mentions: extract_mentions(&data),
            media: extract_media(&data),
            raw: Some(data),
        };
        Some((incoming, dedup_key))
    }

    async fn send_payload(&self, message: &OutgoingMessage, payload: Value) -> anyhow::Result<()> {
        let cached = self
            .session_webhooks
            .lock()
            .ok()
            .and_then(|cache| cache.get(&message.chat_id).cloned());
        let Some(webhook) = cached.or_else(|| self.default_session_webhook.clone()) else {
            anyhow::bail!(
                "dingtalk account '{}' has no sessionWebhook cached for chat_id '{}'",
                self.account_id,
                message.chat_id
            );
        };
        let url = self.signed_webhook_url(&webhook);
        let client = self.client.clone();
        let attempts = self.attempts;
        let result = with_retry(attempts, 200, || {
            let client = client.clone();
            let url = url.clone();
            let payload = payload.clone();
            async move {
                let response = client
                    .post(&url)
                    .json(&payload)
                    .send()
                    .await
                    .context("dingtalk webhook request failed")?;
                let status = response.status();
                let body = response.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!(
                        "dingtalk reply -> HTTP {status} body={}",
                        body.chars().take(200).collect::<String>()
                    );
                }
                let value: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
                if let Some(errcode) = value.get("errcode").and_then(|value| value.as_i64())
                    && errcode != 0
                {
                    anyhow::bail!(
                        "dingtalk reply error errcode={errcode} errmsg={}",
                        value
                            .get("errmsg")
                            .and_then(|value| value.as_str())
                            .unwrap_or("unknown")
                    );
                }
                Ok(())
            }
        })
        .await;
        if let Err(error) = &result {
            error!(
                "[dingtalk:{}] send failed chat_id={}: {error:#}",
                self.account_id, message.chat_id
            );
        }
        result
    }
}

#[async_trait]
impl Channel for DingTalkChannel {
    fn channel_id(&self) -> &str {
        "dingtalk"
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
            "[dingtalk:{}] started (client_id={}, api_base={})",
            self.account_id,
            mask(&self.client_id),
            self.api_base
        );
        Ok(())
    }

    async fn stop(&self) -> anyhow::Result<()> {
        self.started.store(false, Ordering::SeqCst);
        if let Ok(mut cache) = self.session_webhooks.lock() {
            cache.clear();
        }
        if let Ok(mut cache) = self.processed.lock() {
            cache.clear();
        }
        if let Ok(mut cache) = self.inflight.lock() {
            cache.clear();
        }
        info!("[dingtalk:{}] stopped", self.account_id);
        Ok(())
    }

    async fn send_text(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        let payload = json!({
            "msgtype": "text",
            "text": { "content": message.text },
        });
        self.send_payload(message, payload).await
    }

    async fn send_markdown(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        let payload = json!({
            "msgtype": "markdown",
            "markdown": { "title": "RayRAG", "text": message.text },
        });
        self.send_payload(message, payload).await
    }

    async fn handle_raw(&self, payload: &Value) -> anyhow::Result<Option<Value>> {
        let Some((incoming, dedup_key)) = self.normalize(payload) else {
            return Ok(None);
        };
        self.prune_cache();
        if !dedup_key.is_empty() {
            let now = Instant::now();
            if let Ok(processed) = self.processed.lock()
                && processed.contains_key(&dedup_key)
            {
                debug!(
                    "[dingtalk:{}] skipping duplicate message={dedup_key}",
                    self.account_id
                );
                return Ok(None);
            }
            if let Ok(mut inflight) = self.inflight.lock() {
                if inflight.contains_key(&dedup_key) {
                    debug!(
                        "[dingtalk:{}] skipping inflight duplicate message={dedup_key}",
                        self.account_id
                    );
                    return Ok(None);
                }
                inflight.insert(dedup_key.clone(), now);
            }
        }
        self.dispatch(incoming).await;
        if !dedup_key.is_empty() {
            if let Ok(mut inflight) = self.inflight.lock() {
                inflight.remove(&dedup_key);
            }
            if let Ok(mut processed) = self.processed.lock() {
                processed.insert(dedup_key, Instant::now());
            }
        }
        Ok(None)
    }

    async fn handle_inbound(&self, request: &InboundHttp) -> anyhow::Result<InboundReply> {
        // DingTalk callback signature: base64(HMAC-SHA256(client_secret,
        // timestamp + "\n" + client_secret)), with a one-hour clock window.
        let timestamp = request.header("timestamp").unwrap_or_default();
        let signature = request.header("sign").unwrap_or_default();
        let parsed_timestamp = timestamp.trim().parse::<i64>().ok();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis() as i64)
            .unwrap_or(0);
        if timestamp.is_empty()
            || signature.is_empty()
            || parsed_timestamp.is_none_or(|value| (now_ms - value).abs() > 3_600_000)
        {
            warn!("[dingtalk:{}] rejected inbound with missing or stale timestamp/sign", self.account_id);
            return Err(inbound_error(
                axum::http::StatusCode::UNAUTHORIZED,
                "dingtalk callback timestamp/sign verification failed",
            ));
        }
        let mut candidates = vec![self.client_secret.as_str()];
        if let Some(secret) = self.sign_secret.as_deref() {
            candidates.push(secret);
        }
        let valid = candidates.iter().any(|secret| {
            let expected = hmac_sha256_base64(
                secret.as_bytes(),
                format!("{timestamp}\n{secret}").as_bytes(),
            );
            constant_time_eq(signature.as_bytes(), expected.as_bytes())
        });
        if !valid {
            warn!("[dingtalk:{}] rejected inbound with invalid sign", self.account_id);
            return Err(inbound_error(
                axum::http::StatusCode::UNAUTHORIZED,
                "dingtalk callback signature verification failed",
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
