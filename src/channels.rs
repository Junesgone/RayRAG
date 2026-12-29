//! Chat channel framework — Rust port of RAGFlow `api/channels`.
//!
//! Mirrors the RAGFlow abstraction:
//!
//! - [`Channel`]: one bot identity on one messaging platform with `start`/`stop`
//!   lifecycle and `send_text`/`send_markdown` outbound (RAGFlow
//!   `Channel.start` / `Channel.stop` / `Channel.send(OutgoingMessage)`).
//! - [`IncomingMessage`] / [`OutgoingMessage`]: the RAGFlow message contracts.
//! - [`ChannelRegistry`]: builder registry + running-instance table with
//!   RAGFlow `registry.py` semantics (`register_channel`, `registered_channel_ids`,
//!   `build_channels` walking `channels.<name>.accounts.<id>` config, `enabled`
//!   flags, shared + account config merge) and `bootstrap.py` semantics
//!   (`start_all`/`stop_all` start/stop hooks, per-channel error isolation).
//!
//! Bundled channels (plain HTTP, no external SDK; parameter contracts aligned
//! with the RAGFlow channel implementations):
//!
//! - `webhook`: generic webhook callback channel — outbound POSTs the
//!   `OutgoingMessage` contract to a configured `callback_url`, inbound is fed
//!   by `POST /api/v1/channels/webhook/{account_id}/inbound`.
//! - `feishu`: Feishu Open Platform channel — `tenant_access_token` auth +
//!   `im/v1/messages` send (the contract RAGFlow's `FeishuChannel.send` uses),
//!   inbound fed by `POST /api/v1/channels/feishu/{account_id}/event`
//!   (event + URL-verification challenge). This is the channel the Boss
//!   environment actually uses.

pub mod common;
pub mod dingtalk;
pub mod discord;
pub mod gateway;
pub mod line;
pub mod qqbot;
pub mod telegram;
pub mod wecom;
pub mod whatsapp;



use async_trait::async_trait;
use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::RwLock;
use tracing::{error, info, warn};

/// Inbound message — RAGFlow `IncomingMessage` contract.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncomingMessage {
    /// Platform name, e.g. `"feishu"`.
    pub channel: String,
    /// Bot identity (RAGFlow `account_id`, == chat_channel.id).
    pub account_id: String,
    /// Chat / conversation id on the platform.
    pub chat_id: String,
    /// `"p2p"` | `"group"` (RAGFlow `chat_type`).
    pub chat_type: String,
    /// Platform message id (used for reply_to).
    pub message_id: String,
    /// Platform sender id (e.g. Feishu open_id).
    pub sender_id: String,
    /// Message text.
    pub text: String,
    /// Raw platform payload (RAGFlow `raw`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<serde_json::Value>,
    /// Mentioned users normalized across platforms.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mentions: Vec<Mention>,
    /// Media attachments normalized across platforms (image/audio/video/file).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<MediaAttachment>,
}

/// One user mentioned in an inbound message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Mention {
    /// Platform user id (open_id / user_id / username handle).
    pub id: String,
    /// Display name / handle when the platform exposes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// One media attachment on an inbound message (RAGFlow normalizes text only;
/// RayRAG additionally keeps file references so handlers can fetch media).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MediaAttachment {
    /// `image` | `audio` | `video` | `file` | `document` | ...
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
}

/// Outbound message — RAGFlow `OutgoingMessage` contract.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutgoingMessage {
    /// Chat / conversation id to deliver to.
    pub chat_id: String,
    /// Message text.
    pub text: String,
    /// When set, deliver as a reply to this platform message id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<String>,
}

/// Inbound message handler (RAGFlow `MessageHandler`). Errors are contained by
/// the framework boundary (`Channel::dispatch`), never the caller.
pub type MessageHandler = Arc<dyn Fn(IncomingMessage) -> BoxFuture<'static, ()> + Send + Sync>;

/// Channel builder (RAGFlow `ChannelBuilder`): `(account_id, config) -> Channel`.
pub type ChannelBuilder =
    Arc<dyn Fn(&str, &serde_json::Value) -> anyhow::Result<Arc<dyn Channel>> + Send + Sync>;

/// Interior handler slot shared by every channel implementation
/// (RAGFlow `Channel._handler`).
#[derive(Default)]
pub struct HandlerSlot(Mutex<Option<MessageHandler>>);

impl HandlerSlot {
    pub fn set(&self, handler: MessageHandler) {
        *self.0.lock().unwrap() = Some(handler);
    }

    pub fn get(&self) -> Option<MessageHandler> {
        self.0.lock().unwrap().clone()
    }

    /// Framework boundary: run one inbound message through the handler,
    /// isolating handler failures (RAGFlow `Channel._dispatch`).
    pub async fn dispatch(&self, message: IncomingMessage) {
        let Some(handler) = self.get() else {
            warn!(
                channel = %message.channel,
                account_id = %message.account_id,
                message_id = %message.message_id,
                "dropping inbound message: no message handler is registered"
            );
            return;
        };
        if let Err(error) = await_message_handler(handler, message).await {
            error!("channel handler error: {error:#}");
        }
    }
}

/// Invoke `handler` and await the returned future to completion on the runtime.
/// Panics inside the handler closure or in its future are captured through the
/// JoinHandle and turned into an error for the caller to log.
async fn await_message_handler(
    handler: MessageHandler,
    message: IncomingMessage,
) -> anyhow::Result<()> {
    match tokio::spawn(async move { handler(message).await }).await {
        Ok(()) => Ok(()),
        Err(join) if join.is_panic() => {
            Err(anyhow::anyhow!("handler task panicked: {join}"))
        }
        Err(join) => Err(anyhow::anyhow!("handler task failed: {join}")),
    }
}

/// One configured bot identity on one messaging platform (RAGFlow `Channel`).
#[async_trait]
pub trait Channel: Send + Sync {
    /// Platform name, e.g. `"feishu"` (RAGFlow `channel_id` ClassVar).
    fn channel_id(&self) -> &str;
    /// Bot identity (RAGFlow `account_id`).
    fn account_id(&self) -> &str;

    /// Set the inbound message handler (RAGFlow `set_message_handler`).
    fn set_message_handler(&self, handler: MessageHandler);
    /// Current handler slot (used by the default `dispatch`).
    fn handler(&self) -> Option<MessageHandler>;

    /// Start receiving / connecting (RAGFlow `start`).
    async fn start(&self) -> anyhow::Result<()>;
    /// Stop receiving / disconnect (RAGFlow `stop`).
    async fn stop(&self) -> anyhow::Result<()>;

    /// Send plain text (RAGFlow `send(OutgoingMessage)` with msg_type text).
    async fn send_text(&self, message: &OutgoingMessage) -> anyhow::Result<()>;
    /// Send markdown-formatted text.
    async fn send_markdown(&self, message: &OutgoingMessage) -> anyhow::Result<()>;

    /// Framework boundary: deliver one inbound message to the handler,
    /// isolating handler failures (RAGFlow `Channel._dispatch`).
    async fn dispatch(&self, message: IncomingMessage) {
        let Some(handler) = self.handler() else {
            warn!(
                channel = %self.channel_id(),
                account_id = %self.account_id(),
                message_id = %message.message_id,
                "dropping inbound message: channel has no message handler"
            );
            return;
        };
        if let Err(error) = await_message_handler(handler, message).await {
            error!(
                "[{}:{}] handler error: {error:#}",
                self.channel_id(),
                self.account_id()
            );
        }
    }

    /// Normalize a platform-specific raw inbound payload and dispatch it.
    /// Returns an optional synchronous response (e.g. the Feishu URL
    /// verification challenge). The default implementation handles the generic
    /// webhook callback contract; channels override it for their own event
    /// shapes (RAGFlow `_normalize` + `_dispatch`).
    async fn handle_raw(
        &self,
        payload: &serde_json::Value,
    ) -> anyhow::Result<Option<serde_json::Value>> {
        let incoming = IncomingMessage {
            channel: self.channel_id().to_string(),
            account_id: self.account_id().to_string(),
            chat_id: payload
                .get("chat_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            chat_type: payload
                .get("chat_type")
                .and_then(|v| v.as_str())
                .unwrap_or("p2p")
                .to_string(),
            message_id: payload
                .get("message_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            sender_id: payload
                .get("sender_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            text: payload
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            raw: Some(payload.clone()),
            mentions: Vec::new(),
            media: Vec::new(),
        };
        self.dispatch(incoming).await;
        Ok(None)
    }

    /// Raw platform webhook handling with headers / query / raw body available
    /// for signature verification (LINE, WeCom, ...). The default parses JSON and
    /// delegates to [`Channel::handle_raw`].
    async fn handle_inbound(
        &self,
        request: &common::InboundHttp,
    ) -> anyhow::Result<common::InboundReply> {
        // Fail closed: a platform webhook endpoint must not dispatch unsigned
        // JSON into the agent pipeline. Adapters that implement a platform
        // signature check override this method; everything else is reachable
        // only through an authenticated outbound/gateway/polling path.
        let _ = request;
        Err(common::inbound_error(
            StatusCode::FORBIDDEN,
            format!(
                "inbound webhooks are disabled for channel '{}' because no request signature verification is implemented; use polling/gateway delivery instead",
                self.channel_id()
            ),
        ))
    }

    /// Runtime status snapshot for platforms with live state (WhatsApp).
    fn runtime_snapshot(&self) -> Option<serde_json::Value> {
        None
    }
}

// ── Registry ────────────────────────────────────────────────────
//
// RAGFlow `api/channels/core/registry.py` + `bootstrap.py` port: builders are
// registered by platform name, instances are built from `channels.<name>.
// accounts.<id>` config and tracked while running so start/stop hooks and
// inbound endpoints can find them by account id.

/// Channel registry with RAGFlow `registry.py` / `bootstrap.py` semantics.
#[derive(Default)]
pub struct ChannelRegistry {
    builders: RwLock<HashMap<String, ChannelBuilder>>,
    running: RwLock<HashMap<String, Arc<dyn Channel>>>,
    handler: RwLock<Option<MessageHandler>>,
    /// Fingerprints of the last `chat_channel` record configuration applied by
    /// the periodic reconciler (platform + credential).
    record_fingerprints: RwLock<HashMap<String, String>>,
    /// Accounts this registry started from persisted `chat_channel` records, so
    /// removing a record can stop exactly the accounts it owns.
    record_accounts: RwLock<HashSet<String>>,
}

fn channel_record_fingerprint(platform: &str, credential: &serde_json::Value) -> String {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    hasher.update(platform.as_bytes());
    hasher.update([0u8]);
    hasher.update(credential.to_string().as_bytes());
    hex::encode(hasher.finalize())
}

impl ChannelRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register the inbound message handler for the whole registry: it is
    /// applied to channels already running and to every channel started later
    /// (server bootstrap installs the chat/agent dispatcher here before
    /// `start_all`/`start_from_records`).
    pub async fn set_message_handler(&self, handler: MessageHandler) {
        *self.handler.write().await = Some(handler.clone());
        let running: Vec<Arc<dyn Channel>> =
            self.running.read().await.values().cloned().collect();
        for channel in running {
            channel.set_message_handler(handler.clone());
        }
    }

    /// Register a channel builder by platform name (RAGFlow `register_channel`).
    pub async fn register(&self, name: &str, builder: ChannelBuilder) {
        self.builders
            .write()
            .await
            .insert(name.to_string(), builder);
    }

    /// Sorted platform names with a registered builder
    /// (RAGFlow `registered_channel_ids`).
    pub async fn registered_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.builders.read().await.keys().cloned().collect();
        ids.sort();
        ids
    }

    /// Whether a builder is registered for `name`.
    pub async fn has(&self, name: &str) -> bool {
        self.builders.read().await.contains_key(name)
    }

    /// Walk `config.channels.<name>.accounts.<id>` and construct one Channel per
    /// enabled account (RAGFlow `build_channels`). Shared (non-`accounts`,
    /// non-`default_account`) keys are merged into each account config; a flat
    /// single-account config without an `accounts:` block is allowed.
    pub async fn build_channels(&self, config: &serde_json::Value) -> Vec<Arc<dyn Channel>> {
        let mut instances: Vec<Arc<dyn Channel>> = Vec::new();
        let Some(channels_cfg) = config.get("channels").and_then(|v| v.as_object()) else {
            return instances;
        };
        for (name, raw) in channels_cfg {
            let Some(raw_obj) = raw.as_object() else {
                continue;
            };
            if raw_obj.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
                continue;
            }
            let Some(builder) = self.builders.read().await.get(name).cloned() else {
                warn!("no builder registered for channel '{name}'; skipping");
                continue;
            };
            let mut accounts: HashMap<String, serde_json::Value> = raw_obj
                .get("accounts")
                .and_then(|v| v.as_object())
                .map(|map| {
                    map.iter()
                        .map(|(id, cfg)| (id.clone(), cfg.clone()))
                        .collect()
                })
                .unwrap_or_default();
            if accounts.is_empty() {
                // Allow a flat single-account config without an `accounts:` block.
                let mut flat = raw_obj.clone();
                flat.remove("accounts");
                flat.remove("default_account");
                accounts.insert("default".to_string(), serde_json::Value::Object(flat));
            }
            let shared: serde_json::Map<String, serde_json::Value> = raw_obj
                .iter()
                .filter(|(key, _)| *key != "accounts" && *key != "default_account")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            for (account_id, account_cfg) in accounts {
                let Some(account_obj) = account_cfg.as_object() else {
                    continue;
                };
                if account_obj.get("enabled").and_then(|v| v.as_bool()) == Some(false) {
                    continue;
                }
                let mut merged = shared.clone();
                for (key, value) in account_obj {
                    merged.insert(key.clone(), value.clone());
                }
                match builder(&account_id, &serde_json::Value::Object(merged)) {
                    Ok(channel) => {
                        if let Some(handler) = self.handler.read().await.clone() {
                            channel.set_message_handler(handler);
                        }
                        instances.push(channel);
                    }
                    Err(error) => {
                        error!("failed to build channel '{name}' account '{account_id}': {error:#}")
                    }
                }
            }
        }
        instances
    }

    /// Running instance by account id (bootstrap bookkeeping).
    pub async fn get_running(&self, account_id: &str) -> Option<Arc<dyn Channel>> {
        self.running.read().await.get(account_id).cloned()
    }

    /// Start one channel directly from a credential object (RAGFlow
    /// `bootstrap._build_one` + `_start_channel`: `account_id == chat_channel.id`
    /// and the account config is `config.credential`). Any failure is contained
    /// and logged so one bad bot never aborts the bootstrap pass.
    pub async fn start_account(
        &self,
        account_id: &str,
        platform: &str,
        credential: &serde_json::Value,
    ) -> bool {
        let Some(builder) = self.builders.read().await.get(platform).cloned() else {
            warn!(
                "no builder registered for channel '{platform}'; skipping account '{account_id}'"
            );
            return false;
        };
        let channel = match builder(account_id, credential) {
            Ok(channel) => channel,
            Err(error) => {
                error!(
                    "failed to build chat channel '{platform}' account '{account_id}'; check its credentials: {error:#}"
                );
                return false;
            }
        };
        if let Some(existing) = self.running.write().await.remove(account_id) {
            let _ = existing.stop().await;
        }
        if let Some(handler) = self.handler.read().await.clone() {
            channel.set_message_handler(handler);
        }
        match channel.start().await {
            Ok(()) => {
                self.running
                    .write()
                    .await
                    .insert(account_id.to_string(), channel);
                info!("started chat channel {platform}:{account_id}");
                true
            }
            Err(error) => {
                error!("failed to start chat channel {platform}:{account_id}: {error:#}");
                false
            }
        }
    }

    /// Start channels persisted in the chat_channel table (RAGFlow bootstrap
    /// reconciles `chat_channel` rows): `account_id == chat_channel.id` and the
    /// credential object is `config.credential` (falling back to `config`).
    pub async fn start_from_records(
        &self,
        records: &[crate::api::chat_channel_mgr::ChatChannelRecord],
    ) -> Vec<(String, String)> {
        let mut started = Vec::new();
        for record in records {
            let credential = record
                .config
                .get("credential")
                .cloned()
                .unwrap_or_else(|| record.config.clone());
            if self
                .start_account(&record.id, &record.channel, &credential)
                .await
            {
                started.push((record.channel.clone(), record.id.clone()));
            }
        }
        started
    }

    /// Reconcile persisted `chat_channel` rows with the running set, mirroring
    /// RAGFlow `bootstrap.py`'s periodic check: unchanged credentials keep
    /// their live channel, changed credentials restart only that account, and
    /// removed rows stop the account they previously started. Returns
    /// `(started, stopped)` `(platform, account_id)` pairs.
    pub async fn reconcile_records(
        &self,
        records: &[crate::api::chat_channel_mgr::ChatChannelRecord],
    ) -> (Vec<(String, String)>, Vec<(String, String)>) {
        let mut desired: HashMap<String, (String, serde_json::Value)> = HashMap::new();
        for record in records {
            let credential = record
                .config
                .get("credential")
                .cloned()
                .unwrap_or_else(|| record.config.clone());
            desired.insert(record.id.clone(), (record.channel.clone(), credential));
        }
        let mut started = Vec::new();
        let mut stopped = Vec::new();

        // Stop accounts that were started from a record which no longer exists.
        let removed: Vec<String> = {
            let managed = self.record_accounts.read().await;
            managed
                .iter()
                .filter(|account_id| !desired.contains_key(*account_id))
                .cloned()
                .collect()
        };
        for account_id in removed {
            if let Some(channel) = self.running.write().await.remove(&account_id) {
                let platform = channel.channel_id().to_string();
                match channel.stop().await {
                    Ok(()) => {
                        info!("stopped chat channel {platform}:{account_id} after its record was removed");
                        stopped.push((platform, account_id.clone()));
                    }
                    Err(error) => error!("failed to stop removed chat channel {platform}:{account_id}: {error:#}"),
                }
            }
            self.record_accounts.write().await.remove(&account_id);
            self.record_fingerprints.write().await.remove(&account_id);
        }
        // Forget failed/stale fingerprints for rows that also disappeared.
        {
            let mut fingerprints = self.record_fingerprints.write().await;
            fingerprints.retain(|account_id, _| desired.contains_key(account_id));
        }

        for (account_id, (platform, credential)) in desired {
            let fingerprint = channel_record_fingerprint(&platform, &credential);
            let already_applied = self
                .record_fingerprints
                .read()
                .await
                .get(&account_id)
                .is_some_and(|previous| previous == &fingerprint);
            if already_applied {
                // Either still running, or the last attempt failed and the
                // configuration has not changed; retry only when it changes.
                continue;
            }
            let running = self.get_running(&account_id).await.is_some();
            let ok = self.start_account(&account_id, &platform, &credential).await;
            self.record_fingerprints
                .write()
                .await
                .insert(account_id.clone(), fingerprint);
            if ok {
                self.record_accounts.write().await.insert(account_id.clone());
                started.push((platform, account_id));
            } else if running {
                // A previous channel kept running after a failed rebuild; make
                // sure a later record removal can still stop it.
                self.record_accounts.write().await.insert(account_id);
            }
        }
        (started, stopped)
    }

    /// Whether any running channel belongs to `platform` (used to sync the
    /// managed WhatsApp gateway after reconciles).
    pub async fn has_running_platform(&self, platform: &str) -> bool {
        self.running
            .read()
            .await
            .values()
            .any(|channel| channel.channel_id() == platform)
    }

    /// Runtime status snapshot for `account_id` when the platform exposes one.
    pub async fn runtime_snapshot(&self, account_id: &str) -> Option<serde_json::Value> {
        self.get_running(account_id)
            .await
            .and_then(|channel| channel.runtime_snapshot())
    }

    /// Bootstrap start hook: build + start every enabled channel from config.
    /// Errors are contained per channel so one bad bot never aborts the rest
    /// (RAGFlow `_start_channel`). Returns `(platform, account_id)` pairs.
    pub async fn start_all(&self, config: &serde_json::Value) -> Vec<(String, String)> {
        let mut started = Vec::new();
        for channel in self.build_channels(config).await {
            let platform = channel.channel_id().to_string();
            let account = channel.account_id().to_string();
            if let Some(handler) = self.handler.read().await.clone() {
                channel.set_message_handler(handler);
            }
            match channel.start().await {
                Ok(()) => {
                    self.running
                        .write()
                        .await
                        .insert(account.clone(), channel.clone());
                    info!("started chat channel {platform}:{account}");
                    started.push((platform, account));
                }
                Err(error) => {
                    error!("failed to start chat channel {platform}:{account}: {error:#}")
                }
            }
        }
        started
    }

    /// Bootstrap stop hook: stop every running channel (RAGFlow `_stop_channel`).
    pub async fn stop_all(&self) {
        let running: Vec<Arc<dyn Channel>> = self
            .running
            .write()
            .await
            .drain()
            .map(|(_, channel)| channel)
            .collect();
        for channel in running {
            let platform = channel.channel_id().to_string();
            let account = channel.account_id().to_string();
            match channel.stop().await {
                Ok(()) => info!("stopped chat channel {platform}:{account}"),
                Err(error) => error!("failed to stop chat channel {account}: {error:#}"),
            }
        }
    }

    /// Dispatch an inbound message to the running channel for `account_id`.
    /// Returns `false` when no channel is running for that account
    /// (RAGFlow `_dispatch` routing by account_id).
    pub async fn dispatch_inbound(&self, account_id: &str, message: IncomingMessage) -> bool {
        match self.get_running(account_id).await {
            Some(channel) => {
                channel.dispatch(message).await;
                true
            }
            None => {
                warn!("no running channel for account '{account_id}'");
                false
            }
        }
    }
}

// ── Bootstrap ───────────────────────────────────────────────────

/// Bootstrap the bundled channel builders (RAGFlow `_register_channels`).
/// Each bundled channel registers itself here; a missing channel only disables
/// that one channel instead of taking down the registry.
pub async fn bootstrap_registry() -> Arc<ChannelRegistry> {
    let registry = Arc::new(ChannelRegistry::new());
    registry
        .register(
            "webhook",
            Arc::new(|account_id, cfg| {
                Ok(Arc::new(WebhookChannel::new(account_id, cfg)?) as Arc<dyn Channel>)
            }),
        )
        .await;
    registry
        .register(
            "feishu",
            Arc::new(|account_id, cfg| {
                Ok(Arc::new(FeishuChannel::new(account_id, cfg)?) as Arc<dyn Channel>)
            }),
        )
        .await;
    registry
        .register(
            "dingtalk",
            Arc::new(|account_id, cfg| {
                Ok(Arc::new(dingtalk::DingTalkChannel::new(account_id, cfg)?) as Arc<dyn Channel>)
            }),
        )
        .await;
    registry
        .register(
            "discord",
            Arc::new(|account_id, cfg| {
                Ok(Arc::new(discord::DiscordChannel::new(account_id, cfg)?) as Arc<dyn Channel>)
            }),
        )
        .await;
    registry
        .register(
            "line",
            Arc::new(|account_id, cfg| {
                Ok(Arc::new(line::LineChannel::new(account_id, cfg)?) as Arc<dyn Channel>)
            }),
        )
        .await;
    registry
        .register(
            "qqbot",
            Arc::new(|account_id, cfg| {
                Ok(Arc::new(qqbot::QQBotChannel::new(account_id, cfg)?) as Arc<dyn Channel>)
            }),
        )
        .await;
    registry
        .register(
            "telegram",
            Arc::new(|account_id, cfg| {
                Ok(Arc::new(telegram::TelegramChannel::new(account_id, cfg)?) as Arc<dyn Channel>)
            }),
        )
        .await;
    registry
        .register(
            "wecom",
            Arc::new(|account_id, cfg| {
                Ok(Arc::new(wecom::WeComChannel::new(account_id, cfg)?) as Arc<dyn Channel>)
            }),
        )
        .await;
    registry
        .register(
            "whatsapp",
            Arc::new(|account_id, cfg| {
                Ok(Arc::new(whatsapp::WhatsAppChannel::new(account_id, cfg)?) as Arc<dyn Channel>)
            }),
        )
        .await;
    registry
}

/// Read the channel config from the environment, mirroring the RAGFlow
/// `config.channels` shape:
///
/// - `RAYRAG_CHANNELS_CONFIG`: full JSON config, e.g.
///   `{"channels": {"feishu": {"enabled": true, "app_id": "...", "app_secret": "..."}}}`
/// - fallback: per-channel env vars (`RAYRAG_FEISHU_APP_ID`,
///   `RAYRAG_FEISHU_APP_SECRET`, `RAYRAG_WEBHOOK_CALLBACK_URL`, ...).
pub fn channels_config_from_env() -> serde_json::Value {
    if let Ok(raw) = std::env::var("RAYRAG_CHANNELS_CONFIG") {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) {
            return value;
        }
        warn!("invalid RAYRAG_CHANNELS_CONFIG JSON; falling back to per-channel env vars");
    }
    let mut channels = serde_json::Map::new();

    // webhook channel: outbound callback url (+ optional bearer token).
    if let Ok(url) = std::env::var("RAYRAG_WEBHOOK_CALLBACK_URL")
        && !url.trim().is_empty()
    {
        let mut cfg = serde_json::Map::new();
        cfg.insert("enabled".into(), serde_json::json!(true));
        cfg.insert("callback_url".into(), serde_json::json!(url));
        if let Ok(token) = std::env::var("RAYRAG_WEBHOOK_TOKEN")
            && !token.is_empty()
        {
            cfg.insert("token".into(), serde_json::json!(token));
        }
        channels.insert("webhook".into(), serde_json::Value::Object(cfg));
    }

    // feishu channel: app credentials (Boss environment's actual channel).
    let app_id = std::env::var("RAYRAG_FEISHU_APP_ID").ok();
    let app_secret = std::env::var("RAYRAG_FEISHU_APP_SECRET").ok();
    if let (Some(app_id), Some(app_secret)) = (app_id, app_secret)
        && !app_id.trim().is_empty()
        && !app_secret.trim().is_empty()
    {
        let mut cfg = serde_json::Map::new();
        cfg.insert("enabled".into(), serde_json::json!(true));
        cfg.insert("app_id".into(), serde_json::json!(app_id));
        cfg.insert("app_secret".into(), serde_json::json!(app_secret));
        if let Ok(domain) = std::env::var("RAYRAG_FEISHU_DOMAIN")
            && !domain.is_empty()
        {
            cfg.insert("domain".into(), serde_json::json!(domain));
        }
        channels.insert("feishu".into(), serde_json::Value::Object(cfg));
    }

    // dingtalk: client credentials (+ optional cached session webhook / sign secret).
    let dingtalk_id = std::env::var("RAYRAG_DINGTALK_CLIENT_ID").ok();
    let dingtalk_secret = std::env::var("RAYRAG_DINGTALK_CLIENT_SECRET").ok();
    if let (Some(id), Some(secret)) = (dingtalk_id, dingtalk_secret)
        && !id.trim().is_empty()
        && !secret.trim().is_empty()
    {
        let mut cfg = serde_json::Map::new();
        cfg.insert("enabled".into(), serde_json::json!(true));
        cfg.insert("client_id".into(), serde_json::json!(id));
        cfg.insert("client_secret".into(), serde_json::json!(secret));
        for (key, env_name) in [
            ("session_webhook", "RAYRAG_DINGTALK_SESSION_WEBHOOK"),
            ("sign_secret", "RAYRAG_DINGTALK_SIGN_SECRET"),
        ] {
            if let Ok(value) = std::env::var(env_name)
                && !value.trim().is_empty()
            {
                cfg.insert(key.into(), serde_json::json!(value));
            }
        }
        channels.insert("dingtalk".into(), serde_json::Value::Object(cfg));
    }

    // discord: bot token (+ optional REST base url).
    if let Ok(token) = std::env::var("RAYRAG_DISCORD_BOT_TOKEN")
        && !token.trim().is_empty()
    {
        let mut cfg = serde_json::Map::new();
        cfg.insert("enabled".into(), serde_json::json!(true));
        cfg.insert("token".into(), serde_json::json!(token));
        if let Ok(base) = std::env::var("RAYRAG_DISCORD_BASE_URL")
            && !base.trim().is_empty()
        {
            cfg.insert("base_url".into(), serde_json::json!(base));
        }
        channels.insert("discord".into(), serde_json::Value::Object(cfg));
    }

    // line: channel secret + channel access token.
    let line_secret = std::env::var("RAYRAG_LINE_CHANNEL_SECRET").ok();
    let line_token = std::env::var("RAYRAG_LINE_CHANNEL_ACCESS_TOKEN").ok();
    if let (Some(secret), Some(token)) = (line_secret, line_token)
        && !secret.trim().is_empty()
        && !token.trim().is_empty()
    {
        let mut cfg = serde_json::Map::new();
        cfg.insert("enabled".into(), serde_json::json!(true));
        cfg.insert("channel_secret".into(), serde_json::json!(secret));
        cfg.insert("channel_access_token".into(), serde_json::json!(token));
        channels.insert("line".into(), serde_json::Value::Object(cfg));
    }

    // qqbot: app id + client secret.
    let qqbot_app = std::env::var("RAYRAG_QQBOT_APP_ID").ok();
    let qqbot_secret = std::env::var("RAYRAG_QQBOT_CLIENT_SECRET").ok();
    if let (Some(app_id), Some(secret)) = (qqbot_app, qqbot_secret)
        && !app_id.trim().is_empty()
        && !secret.trim().is_empty()
    {
        let mut cfg = serde_json::Map::new();
        cfg.insert("enabled".into(), serde_json::json!(true));
        cfg.insert("app_id".into(), serde_json::json!(app_id));
        cfg.insert("client_secret".into(), serde_json::json!(secret));
        if let Ok(base) = std::env::var("RAYRAG_QQBOT_BASE_URL")
            && !base.trim().is_empty()
        {
            cfg.insert("base_url".into(), serde_json::json!(base));
        }
        channels.insert("qqbot".into(), serde_json::Value::Object(cfg));
    }

    // telegram: bot token (+ optional base url / polling switch).
    if let Ok(token) = std::env::var("RAYRAG_TELEGRAM_BOT_TOKEN")
        && !token.trim().is_empty()
    {
        let mut cfg = serde_json::Map::new();
        cfg.insert("enabled".into(), serde_json::json!(true));
        cfg.insert("token".into(), serde_json::json!(token));
        if let Ok(base) = std::env::var("RAYRAG_TELEGRAM_BASE_URL")
            && !base.trim().is_empty()
        {
            cfg.insert("base_url".into(), serde_json::json!(base));
        }
        channels.insert("telegram".into(), serde_json::Value::Object(cfg));
    }

    // wecom: webhook mode (corp_id/agent_id/secret/token/aes_key) or AI-bot
    // websocket mode (bot_id + secret).
    let wecom_corp = std::env::var("RAYRAG_WECOM_CORP_ID").ok();
    let wecom_agent = std::env::var("RAYRAG_WECOM_AGENT_ID").ok();
    let wecom_secret = std::env::var("RAYRAG_WECOM_SECRET").ok();
    let wecom_token = std::env::var("RAYRAG_WECOM_TOKEN").ok();
    let wecom_aes = std::env::var("RAYRAG_WECOM_AES_KEY").ok();
    let wecom_bot = std::env::var("RAYRAG_WECOM_BOT_ID").ok();
    let wecom_nonempty = |value: &Option<String>| {
        value.as_deref().is_some_and(|value| !value.trim().is_empty())
    };
    if wecom_nonempty(&wecom_corp)
        && wecom_nonempty(&wecom_agent)
        && wecom_nonempty(&wecom_secret)
        && wecom_nonempty(&wecom_token)
        && wecom_nonempty(&wecom_aes)
    {
        let mut cfg = serde_json::Map::new();
        cfg.insert("enabled".into(), serde_json::json!(true));
        cfg.insert("connection_type".into(), serde_json::json!("webhook"));
        cfg.insert("corp_id".into(), serde_json::json!(wecom_corp.unwrap_or_default()));
        cfg.insert("agent_id".into(), serde_json::json!(wecom_agent.unwrap_or_default()));
        cfg.insert("secret".into(), serde_json::json!(wecom_secret.unwrap_or_default()));
        cfg.insert("token".into(), serde_json::json!(wecom_token.unwrap_or_default()));
        cfg.insert("aes_key".into(), serde_json::json!(wecom_aes.unwrap_or_default()));
        channels.insert("wecom".into(), serde_json::Value::Object(cfg));
    } else if wecom_nonempty(&wecom_bot) && wecom_nonempty(&wecom_secret) {
        let mut cfg = serde_json::Map::new();
        cfg.insert("enabled".into(), serde_json::json!(true));
        cfg.insert("connection_type".into(), serde_json::json!("websocket"));
        cfg.insert("bot_id".into(), serde_json::json!(wecom_bot.unwrap_or_default()));
        cfg.insert("secret".into(), serde_json::json!(wecom_secret.unwrap_or_default()));
        channels.insert("wecom".into(), serde_json::Value::Object(cfg));
    }

    // whatsapp: external gateway (base url + optional bearer token).
    let whatsapp_base = std::env::var("RAYRAG_WHATSAPP_GATEWAY_BASE_URL")
        .or_else(|_| std::env::var("RAYRAG_WHATSAPP_GATEWAY_URL"))
        .ok();
    if let Some(base) = whatsapp_base
        && !base.trim().is_empty()
    {
        let mut cfg = serde_json::Map::new();
        cfg.insert("enabled".into(), serde_json::json!(true));
        cfg.insert("gateway_base_url".into(), serde_json::json!(base));
        if let Ok(token) = std::env::var("RAYRAG_WHATSAPP_GATEWAY_TOKEN")
            && !token.trim().is_empty()
        {
            cfg.insert("gateway_token".into(), serde_json::json!(token));
        }
        channels.insert("whatsapp".into(), serde_json::Value::Object(cfg));
    }
    serde_json::json!({ "channels": channels })
}

// ── Webhook channel ─────────────────────────────────────────────

/// Generic webhook callback channel.
///
/// Outbound: POSTs the RAGFlow `OutgoingMessage` contract
/// (`{chat_id, text, reply_to_message_id, msg_type}`) to the configured
/// `callback_url` (with an optional `Authorization: Bearer <token>` header).
/// Inbound: fed by `POST /api/v1/channels/webhook/{account_id}/inbound`
/// via the default [`Channel::handle_raw`] (platform-agnostic callback shape).
pub struct WebhookChannel {
    account_id: String,
    callback_url: String,
    token: Option<String>,
    slot: HandlerSlot,
    started: AtomicBool,
}

impl WebhookChannel {
    pub fn new(account_id: &str, cfg: &serde_json::Value) -> anyhow::Result<Self> {
        let callback_url = cfg
            .get("callback_url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if callback_url.is_empty() {
            anyhow::bail!("webhook account '{account_id}' is missing callback_url");
        }
        let token = cfg
            .get("token")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        Ok(Self {
            account_id: account_id.to_string(),
            callback_url,
            token,
            slot: HandlerSlot::default(),
            started: AtomicBool::new(false),
        })
    }

    async fn post(&self, msg_type: &str, message: &OutgoingMessage) -> anyhow::Result<()> {
        let mut body = serde_json::json!({
            "chat_id": message.chat_id,
            "text": message.text,
            "msg_type": msg_type,
        });
        if let Some(reply_to) = &message.reply_to_message_id {
            body["reply_to_message_id"] = serde_json::json!(reply_to);
        }
        let mut request = crate::common::cmd_timeout::model_client()
            .post(&self.callback_url)
            .json(&body);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await?;
        if !response.status().is_success() {
            anyhow::bail!(
                "webhook callback {} -> HTTP {}",
                self.callback_url,
                response.status()
            );
        }
        Ok(())
    }
}

#[async_trait]
impl Channel for WebhookChannel {
    fn channel_id(&self) -> &str {
        "webhook"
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
            "[webhook:{}] started (callback_url={})",
            self.account_id, self.callback_url
        );
        Ok(())
    }

    async fn stop(&self) -> anyhow::Result<()> {
        self.started.store(false, Ordering::SeqCst);
        info!("[webhook:{}] stopped", self.account_id);
        Ok(())
    }

    async fn send_text(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        self.post("text", message).await
    }

    async fn send_markdown(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        self.post("markdown", message).await
    }
}

// ── Feishu channel ──────────────────────────────────────────────

/// Feishu Open Platform channel (plain HTTP, no `lark_oapi` SDK).
///
/// Outbound contract matches RAGFlow's `FeishuChannel.send`:
/// `im/v1/messages?receive_id_type=chat_id` with
/// `{"receive_id": chat_id, "msg_type": "text", "content": "{\"text\": ...}"}`;
/// replies go to `im/v1/messages/{message_id}/reply`. Auth uses the
/// `tenant_access_token` from `auth/v3/tenant_access_token/internal`
/// (`app_id` + `app_secret`), cached for its ~2h validity. Markdown is sent as
/// an interactive card (Feishu's markdown-capable message type).
pub struct FeishuChannel {
    account_id: String,
    app_id: String,
    app_secret: String,
    verification_token: Option<String>,
    encrypt_key: Option<String>,
    base_url: String,
    token_cache: Mutex<Option<(String, std::time::Instant)>>,
    slot: HandlerSlot,
    started: AtomicBool,
}

/// Refresh the cached tenant_access_token slightly before Feishu's 2h expiry.
const FEISHU_TOKEN_TTL: std::time::Duration = std::time::Duration::from_secs(7_000);

/// Check the verification token carried either by a v1/challenge payload or by
/// a v2 event header.
fn feishu_payload_token(payload: &serde_json::Value) -> &str {
    payload
        .get("token")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            payload
                .get("header")
                .and_then(|header| header.get("token"))
                .and_then(serde_json::Value::as_str)
        })
        .unwrap_or_default()
}

/// Decrypt a Feishu `encrypt` field: base64(AES-256-CBC(key=SHA256(encrypt_key),
/// iv=first 16 bytes, PKCS#7)). Mirrors the official Python/Java examples.
fn feishu_decrypt_payload(
    encrypt_key: &str,
    encrypted: &str,
) -> anyhow::Result<serde_json::Value> {
    use aes::Aes256;
    use aes::cipher::{BlockDecrypt, KeyInit, generic_array::GenericArray};
    use base64::Engine as _;
    use sha2::Digest as _;
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(encrypted.trim())
        .map_err(|error| anyhow::anyhow!("invalid base64: {error}"))?;
    if decoded.len() < 32 || !(decoded.len() - 16).is_multiple_of(16) {
        anyhow::bail!("invalid encrypted payload length");
    }
    let key = sha2::Sha256::digest(encrypt_key.as_bytes());
    let cipher = Aes256::new(GenericArray::from_slice(&key));
    let mut previous = [0u8; 16];
    previous.copy_from_slice(&decoded[..16]);
    let mut plaintext = Vec::with_capacity(decoded.len() - 16);
    for chunk in decoded[16..].chunks_exact(16) {
        let mut block = GenericArray::clone_from_slice(chunk);
        cipher.decrypt_block(&mut block);
        for (index, byte) in block.iter_mut().enumerate() {
            *byte ^= previous[index];
        }
        plaintext.extend_from_slice(&block);
        previous.copy_from_slice(chunk);
    }
    let Some(&padding) = plaintext.last() else {
        anyhow::bail!("empty decrypted payload");
    };
    let padding = padding as usize;
    if padding == 0
        || padding > 16
        || padding > plaintext.len()
        || !plaintext[plaintext.len() - padding..]
            .iter()
            .all(|byte| *byte as usize == padding)
    {
        anyhow::bail!("invalid PKCS#7 padding");
    }
    let plain = &plaintext[..plaintext.len() - padding];
    serde_json::from_slice(plain).map_err(|error| anyhow::anyhow!("invalid JSON: {error}"))
}

impl FeishuChannel {
    pub fn new(account_id: &str, cfg: &serde_json::Value) -> anyhow::Result<Self> {
        let app_id = cfg
            .get("app_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let app_secret = cfg
            .get("app_secret")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if app_id.is_empty() || app_secret.is_empty() {
            anyhow::bail!("feishu account '{account_id}' is missing app_id or app_secret");
        }
        let domain = cfg
            .get("domain")
            .and_then(|v| v.as_str())
            .unwrap_or("feishu");
        let verification_token =
            common::credential_str(cfg, &["verification_token", "verificationToken"]);
        let encrypt_key = common::credential_str(cfg, &["encrypt_key", "encryptKey"]);
        let base_url = if domain == "lark" {
            "https://open.larksuite.com"
        } else {
            "https://open.feishu.cn"
        }
        .to_string();
        Ok(Self {
            account_id: account_id.to_string(),
            app_id,
            app_secret,
            verification_token,
            encrypt_key,
            base_url,
            token_cache: Mutex::new(None),
            slot: HandlerSlot::default(),
            started: AtomicBool::new(false),
        })
    }

    async fn tenant_access_token(&self) -> anyhow::Result<String> {
        {
            let cache = self.token_cache.lock().unwrap();
            if let Some((token, issued_at)) = &*cache
                && issued_at.elapsed() < FEISHU_TOKEN_TTL
            {
                return Ok(token.clone());
            }
        }
        let response: serde_json::Value = crate::common::cmd_timeout::model_client()
            .post(format!(
                "{}/open-apis/auth/v3/tenant_access_token/internal",
                self.base_url
            ))
            .json(&serde_json::json!({
                "app_id": self.app_id,
                "app_secret": self.app_secret,
            }))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let code = response.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
        if code != 0 {
            anyhow::bail!(
                "feishu token error: code={code} msg={}",
                response
                    .get("msg")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
            );
        }
        let token = response
            .get("tenant_access_token")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if token.is_empty() {
            anyhow::bail!("feishu returned an empty tenant_access_token");
        }
        *self.token_cache.lock().unwrap() = Some((token.clone(), std::time::Instant::now()));
        Ok(token)
    }

    /// One send call: reply path when `reply_to_message_id` is set, otherwise
    /// create-message to `chat_id` (both match RAGFlow's Feishu send contract).
    async fn send_content(
        &self,
        msg_type: &str,
        content: &str,
        message: &OutgoingMessage,
    ) -> anyhow::Result<()> {
        let token = self.tenant_access_token().await?;
        let client = crate::common::cmd_timeout::model_client();
        let response: serde_json::Value = if let Some(reply_to) = &message.reply_to_message_id {
            client
                .post(format!(
                    "{}/open-apis/im/v1/messages/{}/reply",
                    self.base_url, reply_to
                ))
                .bearer_auth(&token)
                .json(&serde_json::json!({ "msg_type": msg_type, "content": content }))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?
        } else {
            client
                .post(format!(
                    "{}/open-apis/im/v1/messages?receive_id_type=chat_id",
                    self.base_url
                ))
                .bearer_auth(&token)
                .json(&serde_json::json!({
                    "receive_id": message.chat_id,
                    "msg_type": msg_type,
                    "content": content,
                }))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?
        };
        let code = response.get("code").and_then(|v| v.as_i64()).unwrap_or(-1);
        if code != 0 {
            anyhow::bail!(
                "feishu send failed: code={code} msg={}",
                response
                    .get("msg")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown")
            );
        }
        Ok(())
    }

    /// Build the Feishu `content` JSON string for a text message.
    fn text_content(text: &str) -> String {
        serde_json::json!({ "text": text }).to_string()
    }

    /// Build the Feishu `content` JSON string for a markdown interactive card.
    fn markdown_content(text: &str) -> String {
        serde_json::json!({
            "config": { "wide_screen_mode": true },
            "elements": [ { "tag": "markdown", "content": text } ],
        })
        .to_string()
    }
}

#[async_trait]
impl Channel for FeishuChannel {
    fn channel_id(&self) -> &str {
        "feishu"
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
            "[feishu:{}] started (app_id={}, domain={})",
            self.account_id, self.app_id, self.base_url
        );
        Ok(())
    }

    async fn stop(&self) -> anyhow::Result<()> {
        self.started.store(false, Ordering::SeqCst);
        *self.token_cache.lock().unwrap() = None;
        info!("[feishu:{}] stopped", self.account_id);
        Ok(())
    }

    async fn send_text(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        self.send_content("text", &Self::text_content(&message.text), message)
            .await
    }

    async fn send_markdown(&self, message: &OutgoingMessage) -> anyhow::Result<()> {
        self.send_content(
            "interactive",
            &Self::markdown_content(&message.text),
            message,
        )
        .await
    }

    /// Verify Feishu event callbacks before dispatching. The Encrypt Key
    /// signature is preferred when configured; otherwise the Verification
    /// Token from the request body is compared in constant time. With neither
    /// configured the endpoint fails closed.
    async fn handle_inbound(
        &self,
        request: &common::InboundHttp,
    ) -> anyhow::Result<common::InboundReply> {
        let mut payload: serde_json::Value = request.body_json()?;
        if let Some(encrypt_key) = &self.encrypt_key {
            let timestamp = request.header("x-lark-request-timestamp").unwrap_or_default();
            let nonce = request.header("x-lark-request-nonce").unwrap_or_default();
            let signature = request.header("x-lark-signature").unwrap_or_default();
            if timestamp.is_empty() || nonce.is_empty() || signature.is_empty() {
                return Err(common::inbound_error(
                    StatusCode::UNAUTHORIZED,
                    "missing X-Lark-Signature verification headers",
                ));
            }
            use sha2::Digest as _;
            let mut hasher = sha2::Sha256::new();
            hasher.update(timestamp.as_bytes());
            hasher.update(nonce.as_bytes());
            hasher.update(encrypt_key.as_bytes());
            hasher.update(&request.body);
            let expected = hex::encode(hasher.finalize());
            if !common::constant_time_eq(signature.as_bytes(), expected.as_bytes()) {
                warn!(
                    "[feishu:{}] rejected inbound with invalid signature",
                    self.account_id
                );
                return Err(common::inbound_error(
                    StatusCode::UNAUTHORIZED,
                    "feishu signature verification failed",
                ));
            }
            if let Some(encrypted) = payload.get("encrypt").and_then(serde_json::Value::as_str) {
                payload = feishu_decrypt_payload(encrypt_key, encrypted).map_err(|error| {
                    common::inbound_error(
                        StatusCode::BAD_REQUEST,
                        format!("feishu encrypted event could not be decrypted: {error}"),
                    )
                })?;
            }
            if let Some(token) = &self.verification_token {
                let supplied = feishu_payload_token(&payload);
                if supplied.is_empty()
                    || !common::constant_time_eq(supplied.as_bytes(), token.as_bytes())
                {
                    warn!(
                        "[feishu:{}] rejected inbound with invalid verification token",
                        self.account_id
                    );
                    return Err(common::inbound_error(
                        StatusCode::UNAUTHORIZED,
                        "feishu verification token check failed",
                    ));
                }
            }
        } else if let Some(token) = &self.verification_token {
            if payload.get("encrypt").is_some() {
                return Err(common::inbound_error(
                    StatusCode::FORBIDDEN,
                    "feishu encrypted events require encrypt_key to be configured",
                ));
            }
            let supplied = feishu_payload_token(&payload);
            if supplied.is_empty()
                || !common::constant_time_eq(supplied.as_bytes(), token.as_bytes())
            {
                warn!(
                    "[feishu:{}] rejected inbound with invalid verification token",
                    self.account_id
                );
                return Err(common::inbound_error(
                    StatusCode::UNAUTHORIZED,
                    "feishu verification token check failed",
                ));
            }
        } else {
            return Err(common::inbound_error(
                StatusCode::FORBIDDEN,
                "feishu webhook is disabled: configure verification_token or encrypt_key",
            ));
        }
        match self.handle_raw(&payload).await? {
            Some(reply) => Ok(common::InboundReply::Json(reply)),
            None => Ok(common::InboundReply::Json(
                serde_json::json!({ "code": 0, "message": "ok" }),
            )),
        }
    }

    /// Feishu inbound: URL-verification challenge + v2.0 message event
    /// normalization (RAGFlow `FeishuChannel._normalize`).
    async fn handle_raw(
        &self,
        payload: &serde_json::Value,
    ) -> anyhow::Result<Option<serde_json::Value>> {
        // URL verification: `{"challenge": "...", "token": "..."}` → echo.
        if let Some(challenge) = payload.get("challenge").and_then(|v| v.as_str()) {
            return Ok(Some(serde_json::json!({ "challenge": challenge })));
        }
        let Some(event) = payload.get("event") else {
            return Ok(None);
        };
        let message = event.get("message");
        let text = message
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_str())
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
            .and_then(|content| {
                content
                    .get("text")
                    .and_then(|t| t.as_str())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        let incoming = IncomingMessage {
            channel: self.channel_id().to_string(),
            account_id: self.account_id.clone(),
            chat_id: message
                .and_then(|m| m.get("chat_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            chat_type: message
                .and_then(|m| m.get("chat_type"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            message_id: message
                .and_then(|m| m.get("message_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            sender_id: event
                .get("sender")
                .and_then(|s| s.get("sender_id"))
                .and_then(|s| s.get("open_id"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            text,
            raw: Some(payload.clone()),
            mentions: Vec::new(),
            media: Vec::new(),
        };
        self.dispatch(incoming).await;
        Ok(None)
    }
}

// ── Inbound HTTP endpoints ──────────────────────────────────────
//
// New routes only — the existing route table is untouched. The endpoints feed
// raw platform payloads into the running channel instances (RAGFlow wires
// inbound via WS/webhook servers per channel; here the axum router plays that
// role). Paths are whitelisted in `server::public_api_path` so platform
// callbacks do not need the RayRAG API token.

/// Router fragment exposing the bundled channels' inbound endpoints.
pub fn channel_router() -> axum::Router<Arc<crate::server::AppState>> {
    axum::Router::new()
        .route(
            "/api/v1/channels/webhook/{account_id}/inbound",
            axum::routing::post(webhook_inbound),
        )
        .route(
            "/api/v1/channels/feishu/{account_id}/event",
            axum::routing::post(feishu_event),
        )
        .route(
            "/api/v1/channels/{platform}/{account_id}/inbound",
            axum::routing::post(platform_inbound),
        )
        .route(
            "/api/v1/channels/{platform}/{account_id}/callback",
            axum::routing::get(platform_inbound).post(platform_inbound),
        )
        .route(
            "/api/v1/channels/{platform}/{account_id}/webhook",
            axum::routing::post(platform_inbound),
        )
        .route(
            "/api/v1/channels/{platform}/{account_id}/events",
            axum::routing::post(platform_inbound),
        )
        .route(
            "/api/v1/channels/{platform}/{account_id}/event",
            axum::routing::post(platform_inbound),
        )
}

/// Generic inbound endpoint for the platform adapters:
/// `POST /api/v1/channels/{platform}/{account_id}/{inbound|callback|webhook|events|event}`
/// (WeCom also uses `GET .../callback` for URL verification). Feeds the raw
/// headers/query/body into the running channel so it can verify signatures and
/// normalize its own payload shape.
async fn platform_inbound(
    State(state): State<Arc<crate::server::AppState>>,
    axum::extract::Path((platform, account_id)): axum::extract::Path<(String, String)>,
    request: axum::extract::Request,
) -> Response {
    let Some(channel) = state.channels.get_running(&account_id).await else {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "code": 404,
                "message": format!("no running channel for account '{account_id}'")
            })),
        )
            .into_response();
    };
    if channel.channel_id() != platform {
        return (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "code": 404,
                "message": format!(
                    "channel '{platform}' has no running account '{account_id}'"
                )
            })),
        )
            .into_response();
    }
    let (parts, body) = request.into_parts();
    let body = match axum::body::to_bytes(body, 8 * 1024 * 1024).await {
        Ok(bytes) => bytes.to_vec(),
        Err(error) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({
                    "code": 400,
                    "message": format!("failed to read inbound body: {error}")
                })),
            )
                .into_response();
        }
    };
    let query: Vec<(String, String)> = parts
        .uri
        .query()
        .map(|query| {
            url::form_urlencoded::parse(query.as_bytes())
                .into_owned()
                .collect()
        })
        .unwrap_or_default();
    let inbound = common::InboundHttp {
        method: parts.method.as_str().to_ascii_uppercase(),
        headers: parts.headers,
        query,
        body,
    };
    match channel.handle_inbound(&inbound).await {
        Ok(common::InboundReply::Json(value)) => (StatusCode::OK, Json(value)).into_response(),
        Ok(common::InboundReply::Text(text)) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")],
            text,
        )
            .into_response(),
        Ok(common::InboundReply::Empty) => (StatusCode::OK, "").into_response(),
        Err(error) => {
            if let Some(status_error) = error.downcast_ref::<common::HttpStatusError>() {
                (
                    status_error.status,
                    Json(serde_json::json!({
                        "code": status_error.status.as_u16(),
                        "message": status_error.message
                    })),
                )
                    .into_response()
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    Json(serde_json::json!({
                        "code": 400,
                        "message": error.to_string()
                    })),
                )
                    .into_response()
            }
        }
    }
}

/// `POST /api/v1/channels/webhook/{account_id}/inbound`
async fn webhook_inbound(
    State(state): State<Arc<crate::server::AppState>>,
    axum::extract::Path(account_id): axum::extract::Path<String>,
    Json(payload): Json<serde_json::Value>,
) -> Response {
    match state.channels.get_running(&account_id).await {
        Some(channel) => match channel.handle_raw(&payload).await {
            Ok(_) => (
                StatusCode::OK,
                Json(serde_json::json!({ "code": 0, "message": "ok" })),
            )
                .into_response(),
            Err(error) => (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "code": 400, "message": error.to_string() })),
            )
                .into_response(),
        },
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "code": 404,
                "message": format!("no running channel for account '{account_id}'")
            })),
        )
            .into_response(),
    }
}

/// `POST /api/v1/channels/feishu/{account_id}/event`
/// Handles the Feishu URL-verification challenge and v2.0 message events.
async fn feishu_event(
    State(state): State<Arc<crate::server::AppState>>,
    axum::extract::Path(account_id): axum::extract::Path<String>,
    Json(payload): Json<serde_json::Value>,
) -> Response {
    match state.channels.get_running(&account_id).await {
        Some(channel) => match channel.handle_raw(&payload).await {
            Ok(Some(reply)) => Json(reply).into_response(),
            Ok(None) => (
                StatusCode::OK,
                Json(serde_json::json!({ "code": 0, "message": "ok" })),
            )
                .into_response(),
            Err(error) => (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({ "code": 400, "message": error.to_string() })),
            )
                .into_response(),
        },
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "code": 404,
                "message": format!("no running channel for account '{account_id}'")
            })),
        )
            .into_response(),
    }
}

// ── Tests ───────────────────────────────────────────────────────


