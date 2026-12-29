//! QQBot channel adapter (RAGFlow `api/channels/qqbot/channel.py`).
//!
//! Keeps the upstream REST contract: `getAppAccessToken` -> `QQBot <token>`
//! auth, target prefixes (`qqbot:group:`, `qqbot:channel:`, `qqbot:dm:`,
//! `qqbot:c2c:`) and the v2 message endpoints. Inbound gateway events
//! (`C2C_MESSAGE_CREATE`, `GROUP_AT_MESSAGE_CREATE`, `DIRECT_MESSAGE_CREATE`,
//! `AT_MESSAGE_CREATE`) are normalized and dispatched through the events
//! endpoint; the gateway WebSocket client itself is not bundled in this build.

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
use ring::signature::KeyPair as _;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{error, info};

const DEFAULT_BASE_URL: &str = "https://api.sgroup.qq.com";
const DEFAULT_TOKEN_URL: &str = "https://bots.qq.com/app/getAppAccessToken";
const TOKEN_TTL_SECS: u64 = 7_000;

pub struct QQBotChannel {
    account_id: String,
    app_id: String,
    client_secret: String,
    /// Ed25519 public key derived from the bot secret as specified by the
    /// QQ Open Platform callback signature guide.
    inbound_public_key: Option<[u8; 32]>,
    base_url: String,
    token_url: String,
    attempts: u32,
    client: reqwest::Client,
    slot: HandlerSlot,
    started: AtomicBool,
    token_cache: Mutex<Option<(String, Instant)>>,
}

fn id_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        _ => String::new(),
    }
}

fn derive_inbound_public_key(secret: &str) -> Option<[u8; 32]> {
    let bytes = secret.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut seed = [0u8; 32];
    for (index, byte) in seed.iter_mut().enumerate() {
        *byte = bytes[index % bytes.len()];
    }
    let pair = ring::signature::Ed25519KeyPair::from_seed_unchecked(&seed).ok()?;
    pair.public_key().as_ref().try_into().ok()
}

/// Split an outbound chat id into `(chat_type, peer_id)`
/// (RAGFlow `_normalize_target`).
pub fn normalize_target(chat_id: &str) -> (String, String) {
    let mut raw = chat_id.trim();
    if let Some(rest) = raw.strip_prefix("qqbot:") {
        raw = rest;
    }
    if let Some(rest) = raw.strip_prefix("group:") {
        return ("group".to_string(), rest.to_string());
    }
    if let Some(rest) = raw.strip_prefix("channel:") {
        return ("channel".to_string(), rest.to_string());
    }
    if let Some(rest) = raw.strip_prefix("dm:") {
        return ("dm".to_string(), rest.to_string());
    }
    if let Some(rest) = raw.strip_prefix("c2c:") {
        return ("c2c".to_string(), rest.to_string());
    }
    ("c2c".to_string(), raw.to_string())
}

fn incoming_chat_id(chat_type: &str, peer_id: &str) -> String {
    match chat_type {
        "group" => format!("qqbot:group:{peer_id}"),
        "channel" => format!("qqbot:channel:{peer_id}"),
        "dm" => format!("qqbot:dm:{peer_id}"),
        _ => format!("qqbot:c2c:{peer_id}"),
    }
}

fn msg_seq() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(1);
    let seq = millis % 65_535;
    if seq == 0 { 1 } else { seq }
}

fn extract_mentions(data: &Value) -> Vec<Mention> {
    let mut mentions = Vec::new();
    if let Some(list) = data.get("mentions").and_then(|value| value.as_array()) {
        for mention in list {
            let id = id_string(mention.get("id").or_else(|| mention.get("user_openid")));
            if id.is_empty() {
                continue;
            }
            let name = mention
                .get("username")
                .or_else(|| mention.get("nickname"))
                .and_then(|value| value.as_str())
                .map(str::to_string);
            mentions.push(Mention { id, name });
        }
    }
    mentions
}

fn extract_media(data: &Value) -> Vec<MediaAttachment> {
    let mut media = Vec::new();
    if let Some(list) = data.get("attachments").and_then(|value| value.as_array()) {
        for attachment in list {
            media.push(MediaAttachment {
                kind: "attachment".to_string(),
                url: attachment
                    .get("url")
                    .and_then(|value| value.as_str())
                    .map(str::to_string),
                file_id: id_string(attachment.get("id").or_else(|| attachment.get("filename")))
                    .into_non_empty(),
                mime_type: attachment
                    .get("content_type")
                    .and_then(|value| value.as_str())
                    .map(str::to_string),
                caption: None,
            });
        }
    }
    media
}

trait NonEmpty {
    fn into_non_empty(self) -> Option<String>;
}

impl NonEmpty for String {
    fn into_non_empty(self) -> Option<String> {
        (!self.is_empty()).then_some(self)
    }
}

/// Normalize a QQBot gateway event.
pub fn normalize_event(account_id: &str, event_type: &str, data: &Value) -> Option<IncomingMessage> {
    if !data.is_object() {
        return None;
    }
    let text = data
        .get("content")
        .and_then(|value| value.as_str())
        .unwrap_or("")
        .to_string();
    let message_id = id_string(data.get("id"));
    let mentions = extract_mentions(data);
    let media = extract_media(data);
    match event_type {
        "C2C_MESSAGE_CREATE" => {
            let author = data.get("author")?;
            let sender_id = id_string(author.get("user_openid"));
            if sender_id.is_empty() {
                return None;
            }
            Some(IncomingMessage {
                channel: "qqbot".to_string(),
                account_id: account_id.to_string(),
                chat_id: incoming_chat_id("c2c", &sender_id),
                chat_type: "p2p".to_string(),
                message_id,
                sender_id,
                text,
                mentions,
                media,
                raw: Some(data.clone()),
            })
        }
        "GROUP_AT_MESSAGE_CREATE" | "GROUP_MESSAGE_CREATE" => {
            let author = data.get("author")?;
            let group_openid = id_string(data.get("group_openid"));
            let sender_id = id_string(author.get("member_openid"));
            if group_openid.is_empty() || sender_id.is_empty() {
                return None;
            }
            Some(IncomingMessage {
                channel: "qqbot".to_string(),
                account_id: account_id.to_string(),
                chat_id: incoming_chat_id("group", &group_openid),
                chat_type: "group".to_string(),
                message_id,
                sender_id,
                text,
                mentions,
                media,
                raw: Some(data.clone()),
            })
        }
        "DIRECT_MESSAGE_CREATE" => {
            let author = data.get("author")?;
            let sender_id = id_string(author.get("id"));
            if sender_id.is_empty() {
                return None;
            }
            let guild_id = id_string(data.get("guild_id"));
            let target = if guild_id.is_empty() { sender_id.clone() } else { guild_id };
            Some(IncomingMessage {
                channel: "qqbot".to_string(),
                account_id: account_id.to_string(),
                chat_id: incoming_chat_id("dm", &target),
                chat_type: "dm".to_string(),
                message_id,
                sender_id,
                text,
                mentions,
                media,
                raw: Some(data.clone()),
            })
        }
        "AT_MESSAGE_CREATE" => {
            let author = data.get("author")?;
            let sender_id = id_string(author.get("id"));
            let channel_id = id_string(data.get("channel_id"));
            if sender_id.is_empty() || channel_id.is_empty() {
                return None;
            }
            Some(IncomingMessage {
                channel: "qqbot".to_string(),
                account_id: account_id.to_string(),
                chat_id: incoming_chat_id("channel", &channel_id),
                chat_type: "channel".to_string(),
                message_id,
                sender_id,
                text,
                mentions,
                media,
                raw: Some(data.clone()),
            })
        }
        _ => None,
    }
}

impl QQBotChannel {
    pub fn new(account_id: &str, cfg: &Value) -> anyhow::Result<Self> {
        let app_id = credential_str(cfg, &["app_id", "appId"])
            .ok_or_else(|| anyhow::anyhow!("qqbot account '{account_id}' is missing app_id"))?;
        let client_secret = credential_str(cfg, &["client_secret", "clientSecret", "secret"])
            .ok_or_else(|| anyhow::anyhow!("qqbot account '{account_id}' is missing client_secret"))?;
        let base_url = credential_str(cfg, &["base_url", "api_base_url"])
            .unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        let token_url = credential_str(cfg, &["token_url", "token_api_url"])
            .unwrap_or_else(|| DEFAULT_TOKEN_URL.to_string());
        let timeout = timeout_secs(cfg, 60);
        let inbound_public_key = derive_inbound_public_key(&client_secret);
        Ok(Self {
            account_id: account_id.to_string(),
            app_id,
            client_secret,
            inbound_public_key,
            base_url,
            token_url,
            attempts: retry_attempts(cfg),
            client: http_client(timeout),
            slot: HandlerSlot::default(),
            started: AtomicBool::new(false),
            token_cache: Mutex::new(None),
        })
    }

    async fn request_json(
        &self,
        method: reqwest::Method,
        url: &str,
        token: Option<&str>,
        body: Option<Value>,
    ) -> anyhow::Result<Value> {
        let mut request = self.client.request(method, url);
        if let Some(token) = token {
            request = request.header("Authorization", format!("QQBot {token}"));
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.context("qqbot request transport error")?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!(
                "qqbot request {url} failed: HTTP {status} {}",
                text.chars().take(200).collect::<String>()
            );
        }
        if text.trim().is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_str::<Value>(&text).context("qqbot invalid JSON response")
    }

    async fn access_token(&self) -> anyhow::Result<String> {
        if let Ok(cache) = self.token_cache.lock()
            && let Some((token, issued_at)) = &*cache
            && issued_at.elapsed() < Duration::from_secs(TOKEN_TTL_SECS)
        {
            return Ok(token.clone());
        }
        let body = json!({
            "appId": self.app_id,
            "clientSecret": self.client_secret,
        });
        let client = self.client.clone();
        let token_url = self.token_url.clone();
        let attempts = self.attempts;
        let data: Value = with_retry(attempts, 200, || {
            let client = client.clone();
            let token_url = token_url.clone();
            let body = body.clone();
            async move {
                let response = client
                    .post(&token_url)
                    .json(&body)
                    .send()
                    .await
                    .context("qqbot token request transport error")?;
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                if !status.is_success() {
                    anyhow::bail!("qqbot token request failed: HTTP {status} {text}");
                }
                serde_json::from_str::<Value>(&text).context("qqbot token response invalid JSON")
            }
        })
        .await?;
        let token = data
            .get("access_token")
            .or_else(|| data.get("accessToken"))
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .to_string();
        if token.is_empty() {
            anyhow::bail!("qqbot token response missing access_token: {data}");
        }
        if let Ok(mut cache) = self.token_cache.lock() {
            *cache = Some((token.clone(), Instant::now()));
        }
        Ok(token)
    }
}

#[async_trait]
impl Channel for QQBotChannel {
    fn channel_id(&self) -> &str {
        "qqbot"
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
            "[qqbot:{}] started (app_id={}, base_url={}, inbound=events endpoint)",
            self.account_id, self.app_id, self.base_url
        );
        Ok(())
    }

    async fn stop(&self) -> anyhow::Result<()> {
        self.started.store(false, Ordering::SeqCst);
        if let Ok(mut cache) = self.token_cache.lock() {
            *cache = None;
        }
        info!("[qqbot:{}] stopped", self.account_id);
        Ok(())
    }

    async fn send_text(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        self.send_message(message).await
    }

    async fn send_markdown(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        // QQBot v2 text content accepts markdown-like text; upstream sends plain content.
        self.send_message(message).await
    }

    async fn handle_raw(&self, payload: &Value) -> anyhow::Result<Option<Value>> {
        let event_type = payload
            .get("t")
            .or_else(|| payload.get("event_type"))
            .and_then(|value| value.as_str())
            .unwrap_or("");
        let data = payload
            .get("d")
            .or_else(|| payload.get("data"))
            .unwrap_or(payload);
        if let Some(incoming) = normalize_event(&self.account_id, event_type, data) {
            self.dispatch(incoming).await;
        }
        Ok(None)
    }

    async fn handle_inbound(&self, request: &InboundHttp) -> anyhow::Result<InboundReply> {
        let Some(public_key) = self.inbound_public_key.as_ref() else {
            return Err(super::common::inbound_error(
                axum::http::StatusCode::FORBIDDEN,
                "qqbot inbound webhook is disabled: client_secret is missing or cannot derive a verification key",
            ));
        };
        let signature = request.header("x-signature-ed25519").unwrap_or_default();
        let timestamp = request.header("x-signature-timestamp").unwrap_or_default();
        if signature.is_empty() || timestamp.is_empty() {
            return Err(super::common::inbound_error(
                axum::http::StatusCode::UNAUTHORIZED,
                "qqbot signature verification failed: missing X-Signature-Ed25519/X-Signature-Timestamp",
            ));
        }
        let mut message = Vec::with_capacity(timestamp.len() + request.body.len());
        message.extend_from_slice(timestamp.as_bytes());
        message.extend_from_slice(&request.body);
        if !super::common::verify_ed25519(public_key, &message, &signature) {
            tracing::warn!("[qqbot:{}] rejected inbound with invalid Ed25519 signature", self.account_id);
            return Err(super::common::inbound_error(
                axum::http::StatusCode::UNAUTHORIZED,
                "qqbot signature verification failed",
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

impl QQBotChannel {
    async fn send_message(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        if message.chat_id.trim().is_empty() {
            anyhow::bail!("qqbot account '{}' missing chat_id; cannot send", self.account_id);
        }
        let (chat_type, peer_id) = normalize_target(&message.chat_id);
        if peer_id.is_empty() {
            anyhow::bail!("qqbot account '{}' invalid chat_id: {}", self.account_id, message.chat_id);
        }
        let path = match chat_type.as_str() {
            "c2c" => format!("/v2/users/{peer_id}/messages"),
            "group" => format!("/v2/groups/{peer_id}/messages"),
            "dm" => format!("/dms/{peer_id}/messages"),
            "channel" => format!("/channels/{peer_id}/messages"),
            other => anyhow::bail!("qqbot unsupported outbound chat_type={other}"),
        };
        let mut body = json!({
            "content": message.text,
            "msg_type": 0,
            "msg_seq": msg_seq(),
        });
        if let Some(reply_to) = &message.reply_to_message_id {
            body["msg_id"] = json!(reply_to);
        }
        let url = format!("{}{}", self.base_url.trim_end_matches('/'), path);
        let result: anyhow::Result<()> = async {
            let token = self.access_token().await?;
            let client = self.client.clone();
            let attempts = self.attempts;
            with_retry(attempts, 200, || {
                let client = client.clone();
                let url = url.clone();
                let token = token.clone();
                let body = body.clone();
                async move {
                    let response = client
                        .post(&url)
                        .header("Authorization", format!("QQBot {token}"))
                        .json(&body)
                        .send()
                        .await
                        .context("qqbot send transport error")?;
                    let status = response.status();
                    let text = response.text().await.unwrap_or_default();
                    if !status.is_success() {
                        anyhow::bail!(
                            "qqbot send failed: HTTP {status} {}",
                            text.chars().take(200).collect::<String>()
                        );
                    }
                    Ok(())
                }
            })
            .await
        }
        .await;
        if let Err(error) = &result {
            error!(
                "[qqbot:{}] send failed chat_id={}: {error:#}",
                self.account_id, message.chat_id
            );
        }
        result
    }
}
