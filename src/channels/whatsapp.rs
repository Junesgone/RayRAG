//! WhatsApp channel adapter (RAGFlow `api/channels/whatsapp/channel.py`).
//!
//! Talks to the external WhatsApp gateway over HTTP: `start` (retried for the
//! configured start window), status polling, `send`, and `stop`. The upstream
//! gateway pushes snapshots/events over a WebSocket; this build exposes the same
//! payload contract at `POST /api/v1/channels/whatsapp/{account_id}/events`
//! (accepting `{type:"snapshot"|"event", data:...}` envelopes or bare message
//! events) because no WebSocket client dependency is bundled. Snapshot state is
//! shared with the runtime endpoint (`GET /api/v1/chat-channels/{id}/runtime`).

use super::common::{
    InboundHttp, InboundReply, constant_time_eq, credential_str, credential_u64, hmac_sha256_hex,
    http_client, inbound_error, retry_attempts, timeout_secs, with_retry,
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

const DEFAULT_GATEWAY_BASE_URL: &str = "http://127.0.0.1:3005";
const DEFAULT_SESSION_KEY: &str = "default";
const MESSAGE_TTL: Duration = Duration::from_secs(3600);

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Default)]
struct WhatsAppState {
    status: String,
    last_error: String,
    qr_data_url: String,
    qr_updated_at: f64,
    connected_at: f64,
    last_snapshot_at: f64,
    session_id: String,
    event_cursor: u64,
    seen_message_ids: HashMap<String, Instant>,
}

struct WhatsAppInner {
    account_id: String,
    gateway_base_url: String,
    gateway_token: String,
    session_key: String,
    start_retry_secs: u64,
    status_poll_secs: u64,
    attempts: u32,
    client: reqwest::Client,
    slot: HandlerSlot,
    stop: AtomicBool,
    state: Mutex<WhatsAppState>,
}

impl WhatsAppInner {
    fn gateway_url(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.gateway_base_url.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    fn headers(&self) -> Option<(String, String)> {
        let token = self.gateway_token.trim();
        if token.is_empty() {
            return None;
        }
        if token.to_ascii_lowercase().starts_with("bearer ") {
            Some(("Authorization".to_string(), token.to_string()))
        } else {
            Some(("Authorization".to_string(), format!("Bearer {token}")))
        }
    }

    async fn request_json(&self, method: &str, path: &str, payload: Option<Value>) -> anyhow::Result<Value> {
        let url = self.gateway_url(path);
        let mut request = self.client.request(
            reqwest::Method::from_bytes(method.as_bytes()).context("invalid HTTP method")?,
            &url,
        );
        if let Some((name, value)) = self.headers() {
            request = request.header(name, value);
        }
        if let Some(payload) = payload {
            request = request.json(&payload);
        }
        let response = request.send().await.context("whatsapp gateway transport error")?;
        let status = response.status();
        let text = response.text().await.unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!(
                "whatsapp gateway {method} {path} failed: HTTP {status} {}",
                text.chars().take(200).collect::<String>()
            );
        }
        if text.trim().is_empty() {
            return Ok(json!({}));
        }
        serde_json::from_str::<Value>(&text).context("whatsapp gateway invalid JSON response")
    }

    async fn request_json_with_retry(
        &self,
        method: &str,
        path: &str,
        payload: Option<Value>,
    ) -> anyhow::Result<Value> {
        let deadline = Instant::now() + Duration::from_secs(self.start_retry_secs);
        let mut last_error = None;
        loop {
            match self.request_json(method, path, payload.clone()).await {
                Ok(value) => return Ok(value),
                Err(error) => {
                    last_error = Some(error);
                    if self.stop.load(Ordering::SeqCst) || Instant::now() >= deadline {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        }
        match last_error {
            Some(error) => Err(error),
            None => self.request_json(method, path, payload).await,
        }
    }

    fn apply_snapshot(&self, snapshot: &Value) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        state.last_snapshot_at = now_secs();
        if let Some(status) = snapshot.get("status").and_then(|value| value.as_str()) {
            state.status = status.to_string();
        }
        if let Some(last_error) = snapshot.get("last_error").and_then(|value| value.as_str()) {
            state.last_error = last_error.to_string();
        }
        if let Some(qr) = snapshot.get("qr_data_url").and_then(|value| value.as_str()) {
            state.qr_data_url = qr.to_string();
        }
        state.qr_updated_at = snapshot
            .get("qr_updated_at")
            .and_then(|value| value.as_f64())
            .unwrap_or(state.qr_updated_at);
        state.connected_at = snapshot
            .get("connected_at")
            .and_then(|value| value.as_f64())
            .unwrap_or(state.connected_at);
        if let Some(session_id) = snapshot.get("session_id").and_then(|value| value.as_str()) {
            if !session_id.is_empty() {
                state.session_id = session_id.to_string();
            }
        }
        if let Some(cursor) = snapshot.get("event_cursor").and_then(|value| value.as_u64()) {
            state.event_cursor = state.event_cursor.max(cursor);
        }
        if state.status == "connected" {
            state.last_error.clear();
        }
    }

    fn prune_seen(&self, state: &mut WhatsAppState) {
        let cutoff = Instant::now() - MESSAGE_TTL;
        state.seen_message_ids.retain(|_, seen| *seen > cutoff);
    }

    async fn handle_event_item(&self, item: &Value) {
        let seq = item.get("seq").and_then(|value| value.as_u64()).unwrap_or(0);
        {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            if seq > state.event_cursor {
                state.event_cursor = seq;
            }
        }
        if item.get("kind").and_then(|value| value.as_str()) != Some("message") {
            return;
        }
        let message_id = item
            .get("message_id")
            .and_then(|value| value.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if message_id.is_empty() {
            return;
        }
        {
            let Ok(mut state) = self.state.lock() else {
                return;
            };
            self.prune_seen(&mut state);
            if state.seen_message_ids.contains_key(&message_id) {
                debug!(
                    "[whatsapp:{}] skipping duplicate message_id={message_id}",
                    self.account_id
                );
                return;
            }
            state.seen_message_ids.insert(message_id.clone(), Instant::now());
        }
        let raw = item.get("raw").cloned().unwrap_or(Value::Null);
        let mentions = raw
            .get("mentions")
            .and_then(|value| value.as_array())
            .map(|list| {
                list.iter()
                    .filter_map(|mention| {
                        let id = mention
                            .get("id")
                            .and_then(|value| value.as_str())
                            .unwrap_or("")
                            .to_string();
                        if id.is_empty() {
                            None
                        } else {
                            Some(Mention {
                                id,
                                name: mention
                                    .get("name")
                                    .and_then(|value| value.as_str())
                                    .map(str::to_string),
                            })
                        }
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let media = raw
            .get("media")
            .and_then(|value| value.as_array())
            .map(|list| {
                list.iter()
                    .filter_map(|entry| {
                        let kind = entry.get("kind").and_then(|value| value.as_str())?;
                        Some(MediaAttachment {
                            kind: kind.to_string(),
                            url: entry.get("url").and_then(|value| value.as_str()).map(str::to_string),
                            file_id: entry.get("file_id").and_then(|value| value.as_str()).map(str::to_string),
                            mime_type: entry.get("mime_type").and_then(|value| value.as_str()).map(str::to_string),
                            caption: entry.get("caption").and_then(|value| value.as_str()).map(str::to_string),
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let incoming = IncomingMessage {
            channel: "whatsapp".to_string(),
            account_id: self.account_id.clone(),
            chat_id: item
                .get("chat_id")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
            chat_type: item
                .get("chat_type")
                .and_then(|value| value.as_str())
                .unwrap_or("p2p")
                .to_string(),
            message_id: message_id.clone(),
            sender_id: item
                .get("sender_id")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
            text: item
                .get("text")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .to_string(),
            mentions,
            media,
            raw: item.get("raw").cloned(),
        };
        info!(
            "[whatsapp:{}] inbound message_id={} chat_id={}",
            self.account_id, incoming.message_id, incoming.chat_id
        );
        self.slot.dispatch(incoming).await;
    }

    async fn handle_payload(&self, payload: &Value) -> anyhow::Result<()> {
        let kind = payload.get("type").and_then(|value| value.as_str()).unwrap_or("");
        match kind {
            "snapshot" => {
                if let Some(data) = payload.get("data") {
                    self.apply_snapshot(data);
                }
                Ok(())
            }
            "event" => {
                if let Some(data) = payload.get("data") {
                    self.handle_event_item(data).await;
                }
                Ok(())
            }
            "" => {
                if payload.get("kind").is_some() {
                    self.handle_event_item(payload).await;
                }
                Ok(())
            }
            other => {
                debug!(
                    "[whatsapp:{}] ignoring gateway payload type={other}",
                    self.account_id
                );
                Ok(())
            }
        }
    }

    fn snapshot(&self) -> Value {
        let state = self.state.lock().ok();
        let state = state.as_deref();
        let status = state
            .map(|state| state.status.clone())
            .filter(|status| !status.is_empty())
            .unwrap_or_else(|| "stopped".to_string());
        let last_error = state.map(|state| state.last_error.clone()).unwrap_or_default();
        let qr_data_url = state.map(|state| state.qr_data_url.clone()).unwrap_or_default();
        let session_id = state.map(|state| state.session_id.clone()).unwrap_or_default();
        let event_cursor = state.map(|state| state.event_cursor).unwrap_or(0);
        json!({
            "account_id": self.account_id,
            "session_key": self.session_key,
            "status": status,
            "connected_at": state.map(|s| s.connected_at).filter(|v| *v > 0.0),
            "qr_updated_at": state.map(|s| s.qr_updated_at).filter(|v| *v > 0.0),
            "qr_data_url": (!qr_data_url.is_empty()).then_some(qr_data_url),
            "last_error": (!last_error.is_empty()).then_some(last_error),
            "session_id": (!session_id.is_empty()).then_some(session_id),
            "last_snapshot_at": state.map(|s| s.last_snapshot_at).filter(|v| *v > 0.0),
            "gateway_base_url": self.gateway_base_url,
            "event_cursor": event_cursor,
        })
    }

    async fn send_message(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        if message.chat_id.trim().is_empty() {
            anyhow::bail!("whatsapp account '{}' missing chat_id; cannot send", self.account_id);
        }
        let path = format!("whatsapp/{}/send", self.session_key);
        let payload = json!({
            "account_id": self.account_id,
            "session_key": self.session_key,
            "chat_id": message.chat_id,
            "text": message.text,
            "reply_to_message_id": message.reply_to_message_id,
        });
        info!(
            "[whatsapp:{}] sending reply chat_id={} reply_to={:?}",
            self.account_id, message.chat_id, message.reply_to_message_id
        );
        let attempts = self.attempts;
        let result: anyhow::Result<()> = with_retry(attempts, 200, || {
            let path = path.clone();
            let payload = payload.clone();
            async move {
                self.request_json("POST", &path, Some(payload)).await?;
                Ok(())
            }
        })
        .await;
        if let Err(error) = &result {
            error!(
                "[whatsapp:{}] send failed chat_id={}: {error:#}",
                self.account_id, message.chat_id
            );
        }
        result
    }

    async fn poll_loop(self: Arc<Self>) {
        {
            if let Ok(mut state) = self.state.lock() {
                state.status = "connecting".to_string();
                state.last_error.clear();
            }
        }
        let start_path = format!("whatsapp/{}/start", self.session_key);
        let start_payload = json!({
            "account_id": self.account_id,
            "session_key": self.session_key,
            "gateway_base_url": self.gateway_base_url,
        });
        match self
            .request_json_with_retry("POST", &start_path, Some(start_payload))
            .await
        {
            Ok(response) => {
                if let Some(data) = response.get("data").filter(|value| value.is_object()) {
                    self.apply_snapshot(data);
                } else if response.get("status").is_some() {
                    self.apply_snapshot(&response);
                }
            }
            Err(error) => {
                if let Ok(mut state) = self.state.lock() {
                    state.status = "error".to_string();
                    state.last_error = error.to_string();
                    state.last_snapshot_at = now_secs();
                }
                error!(
                    "[whatsapp:{}] gateway start failed: {error:#}",
                    self.account_id
                );
                return;
            }
        }
        let status_path = format!("whatsapp/{}/status", self.session_key);
        while !self.stop.load(Ordering::SeqCst) {
            if self.status_poll_secs == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_secs(self.status_poll_secs)).await;
            if self.stop.load(Ordering::SeqCst) {
                break;
            }
            match self.request_json("GET", &status_path, None).await {
                Ok(response) => {
                    if let Some(data) = response.get("data").filter(|value| value.is_object()) {
                        self.apply_snapshot(data);
                    } else if response.get("status").is_some() {
                        self.apply_snapshot(&response);
                    }
                }
                Err(error) => {
                    if let Ok(mut state) = self.state.lock() {
                        state.status = "error".to_string();
                        state.last_error = error.to_string();
                    }
                    warn!(
                        "[whatsapp:{}] gateway status poll error: {error:#}",
                        self.account_id
                    );
                    tokio::time::sleep(Duration::from_secs(3)).await;
                }
            }
        }
    }

    fn reset_state(&self) {
        if let Ok(mut state) = self.state.lock() {
            *state = WhatsAppState::default();
        }
    }
}

pub struct WhatsAppChannel {
    inner: Arc<WhatsAppInner>,
    /// Optional Meta app secret used to verify `X-Hub-Signature-256` on
    /// gateway event callbacks.
    app_secret: Option<String>,
    started: AtomicBool,
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl WhatsAppChannel {
    pub fn new(account_id: &str, cfg: &Value) -> anyhow::Result<Self> {
        let gateway_base_url = credential_str(
            cfg,
            &["gateway_base_url", "gateway_url", "control_url"],
        )
        .unwrap_or_else(|| DEFAULT_GATEWAY_BASE_URL.to_string());
        let gateway_token = credential_str(cfg, &["gateway_token", "token"]).unwrap_or_default();
        let session_key = credential_str(cfg, &["session_key", "session_id"])
            .unwrap_or_else(|| account_id.to_string());
        let session_key = if session_key.trim().is_empty() {
            DEFAULT_SESSION_KEY.to_string()
        } else {
            session_key.trim().to_string()
        };
        let timeout = timeout_secs(cfg, 30);
        let app_secret = credential_str(cfg, &["app_secret", "webhook_secret"]);
        Ok(Self {
            inner: Arc::new(WhatsAppInner {
                account_id: account_id.to_string(),
                gateway_base_url,
                gateway_token,
                session_key,
                start_retry_secs: credential_u64(cfg, &["gateway_start_retry_secs"])
                    .unwrap_or(30),
                status_poll_secs: credential_u64(cfg, &["status_poll_secs"]).unwrap_or(5),
                attempts: retry_attempts(cfg),
                client: http_client(timeout),
                slot: HandlerSlot::default(),
                stop: AtomicBool::new(false),
                state: Mutex::new(WhatsAppState::default()),
            }),
            app_secret,
            started: AtomicBool::new(false),
            task: Mutex::new(None),
        })
    }

    /// Fetch `GET whatsapp/{session}/status` once and apply the snapshot.
    pub async fn fetch_status_once(&self) -> anyhow::Result<Value> {
        let path = format!("whatsapp/{}/status", self.inner.session_key);
        let response = self.inner.request_json("GET", &path, None).await?;
        if let Some(data) = response.get("data").filter(|value| value.is_object()) {
            self.inner.apply_snapshot(data);
        } else if response.get("status").is_some() {
            self.inner.apply_snapshot(&response);
        }
        Ok(self.inner.snapshot())
    }
}

#[async_trait]
impl Channel for WhatsAppChannel {
    fn channel_id(&self) -> &str {
        "whatsapp"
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
        let mut task = self.task.lock().unwrap();
        if task.as_ref().is_some_and(|handle| !handle.is_finished()) {
            return Ok(());
        }
        self.inner.stop.store(false, Ordering::SeqCst);
        let inner = self.inner.clone();
        *task = Some(tokio::spawn(inner.clone().poll_loop()));
        info!(
            "[whatsapp:{}] starting gateway client (session_key={}, gateway={})",
            self.inner.account_id, self.inner.session_key, self.inner.gateway_base_url
        );
        Ok(())
    }

    async fn stop(&self) -> anyhow::Result<()> {
        self.started.store(false, Ordering::SeqCst);
        self.inner.stop.store(true, Ordering::SeqCst);
        let handle = self.task.lock().unwrap().take();
        if let Some(handle) = handle {
            handle.abort();
            let _ = handle.await;
        }
        let stop_path = format!("whatsapp/{}/stop", self.inner.session_key);
        let payload = json!({
            "account_id": self.inner.account_id,
            "session_key": self.inner.session_key,
        });
        if let Err(error) = self.inner.request_json("POST", &stop_path, Some(payload)).await {
            debug!(
                "[whatsapp:{}] gateway stop failed: {error:#}",
                self.inner.account_id
            );
        }
        self.inner.reset_state();
        info!("[whatsapp:{}] stopped", self.inner.account_id);
        Ok(())
    }

    async fn send_text(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        self.inner.send_message(message).await
    }

    async fn send_markdown(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        // WhatsApp text supports lightweight formatting; markdown is sent as text.
        self.inner.send_message(message).await
    }

    async fn handle_raw(&self, payload: &Value) -> anyhow::Result<Option<Value>> {
        self.inner.handle_payload(payload).await?;
        Ok(None)
    }

    async fn handle_inbound(&self, request: &InboundHttp) -> anyhow::Result<InboundReply> {
        let Some(secret) = self.app_secret.as_deref() else {
            return Err(inbound_error(
                axum::http::StatusCode::FORBIDDEN,
                "whatsapp event webhook is disabled: configure app_secret to verify X-Hub-Signature-256",
            ));
        };
        let header = request.header("x-hub-signature-256").unwrap_or_default();
        let supplied = header.strip_prefix("sha256=").unwrap_or_default();
        let expected = hmac_sha256_hex(secret.as_bytes(), &request.body);
        if supplied.is_empty() || !constant_time_eq(supplied.as_bytes(), expected.as_bytes()) {
            warn!("[whatsapp:{}] rejected inbound with invalid X-Hub-Signature-256", self.inner.account_id);
            return Err(inbound_error(
                axum::http::StatusCode::UNAUTHORIZED,
                "whatsapp signature verification failed",
            ));
        }
        let payload = request.body_json()?;
        self.inner.handle_payload(&payload).await?;
        Ok(InboundReply::Json(json!({ "code": 0, "message": "ok" })))
    }

    fn runtime_snapshot(&self) -> Option<Value> {
        Some(self.inner.snapshot())
    }
}
