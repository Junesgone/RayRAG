//! Discord data source connector — mirrors RAGFlow `discord_connector.py`.
//!
//! Uses a bot token (`Authorization: Bot ...`), enumerates the bot's guilds
//! and text channels, reads channel message history with cursor pagination and
//! maps each message to a connector document.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::HashMap;

use super::{ConnectorDoc, DocumentSource, SourceOptions};

/// Minimal Discord REST client.
pub struct DiscordConnector {
    client: reqwest::Client,
}

impl Default for DiscordConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl DiscordConnector {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(60))
                .build()
                .expect("reqwest client"),
        }
    }

    fn base(&self, options: &SourceOptions) -> String {
        let raw = options.url.trim().trim_end_matches('/');
        if raw.is_empty() || raw.eq_ignore_ascii_case("https://discord.com") {
            "https://discord.com/api/v10".to_string()
        } else if raw.ends_with("/api/v10") {
            raw.to_string()
        } else {
            format!("{raw}/api/v10")
        }
    }

    fn token(&self, options: &SourceOptions) -> Result<String> {
        let token = options.token.trim();
        if token.is_empty() {
            bail!("discord: bot token is required (config.credentials.discord_bot_token)");
        }
        Ok(token.to_string())
    }

    async fn get_json(&self, options: &SourceOptions, path: &str) -> Result<Value> {
        let token = self.token(options)?;
        let response = self
            .client
            .get(format!("{}{path}", self.base(options)))
            .header("Authorization", format!("Bot {token}"))
            .header("Accept", "application/json")
            .send()
            .await
            .with_context(|| format!("discord: request {path} failed"))?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "discord",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "discord: upstream returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        serde_json::from_slice(&body).context("discord: invalid JSON response")
    }

    async fn guilds(&self, options: &SourceOptions) -> Result<Vec<(String, String)>> {
        let mut guilds = Vec::new();
        let mut after: Option<String> = None;
        let mut guard = 0usize;
        while guard < 100 {
            guard += 1;
            let mut path = "/users/@me/guilds?limit=200".to_string();
            if let Some(after) = &after {
                path.push_str(&format!("&after={after}"));
            }
            let value = self.get_json(options, &path).await?;
            let rows = value.as_array().cloned().unwrap_or_default();
            if rows.is_empty() {
                break;
            }
            for guild in &rows {
                if let Some(id) = guild.get("id").and_then(Value::as_str) {
                    let name = guild.get("name").and_then(Value::as_str).unwrap_or(id);
                    guilds.push((id.to_string(), name.to_string()));
                }
            }
            if rows.len() < 200 {
                break;
            }
            after = rows
                .last()
                .and_then(|guild| guild.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string);
            if after.is_none() {
                break;
            }
        }
        Ok(guilds)
    }

    async fn channels(
        &self,
        options: &SourceOptions,
        guild_id: &str,
    ) -> Result<Vec<(String, String)>> {
        let value = self
            .get_json(options, &format!("/guilds/{guild_id}/channels"))
            .await?;
        let mut channels = Vec::new();
        for channel in value.as_array().cloned().unwrap_or_default() {
            let kind = channel
                .get("type")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            // 0 = text, 5 = announcement, 15 = forum
            if !matches!(kind, 0 | 5 | 15) {
                continue;
            }
            if let Some(id) = channel.get("id").and_then(Value::as_str) {
                let name = channel.get("name").and_then(Value::as_str).unwrap_or(id);
                channels.push((id.to_string(), name.to_string()));
            }
        }
        Ok(channels)
    }

    async fn messages(&self, options: &SourceOptions, channel_id: &str) -> Result<Vec<Value>> {
        let mut messages = Vec::new();
        let mut before: Option<String> = None;
        let mut guard = 0usize;
        while guard < 100 {
            guard += 1;
            let mut path = format!("/channels/{channel_id}/messages?limit=100");
            if let Some(before) = &before {
                path.push_str(&format!("&before={before}"));
            }
            let value = self.get_json(options, &path).await?;
            let rows = value.as_array().cloned().unwrap_or_default();
            let fetched = rows.len();
            messages.extend(rows.clone());
            if messages.len() >= options.max_items.max(1) {
                break;
            }
            if fetched < 100 {
                break;
            }
            before = rows
                .last()
                .and_then(|message| message.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string);
            if before.is_none() {
                break;
            }
        }
        Ok(messages)
    }

    fn message_doc(
        guild_id: &str,
        guild_name: &str,
        channel_id: &str,
        channel_name: &str,
        message: &Value,
    ) -> ConnectorDoc {
        let id = message
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let author = message
            .pointer("/author/global_name")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .or_else(|| message.pointer("/author/username").and_then(Value::as_str))
            .unwrap_or("unknown");
        let content = message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim();
        let timestamp = message
            .get("timestamp")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let snippet: String = content.chars().take(30).collect();
        let semantic_identifier = format!("{author} said in Channel: #{channel_name}: {snippet}");
        let link = format!("https://discord.com/channels/{guild_id}/{channel_id}/{id}");
        let mut blob =
            format!("**{author}** ({timestamp}) in #{channel_name} ({guild_name}):\n\n{content}");
        let attachments = message
            .get("attachments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut attachment_urls = Vec::new();
        for attachment in attachments {
            if let Some(url) = attachment.get("url").and_then(Value::as_str) {
                attachment_urls.push(url.to_string());
                blob.push_str(&format!("\n\nAttachment: {url}"));
            }
        }
        let mut metadata = HashMap::new();
        metadata.insert("guild_id".into(), guild_id.to_string());
        metadata.insert("guild_name".into(), guild_name.to_string());
        metadata.insert("channel_id".into(), channel_id.to_string());
        metadata.insert("channel_name".into(), channel_name.to_string());
        metadata.insert("author".into(), author.to_string());
        metadata.insert("timestamp".into(), timestamp.clone());
        metadata.insert("web_link".into(), link);
        if !attachment_urls.is_empty() {
            metadata.insert("attachments".into(), attachment_urls.join(","));
        }
        ConnectorDoc {
            id: format!("discord:{channel_id}:{id}"),
            size_bytes: blob.len(),
            blob,
            source: DocumentSource::Discord,
            semantic_identifier,
            extension: ".md".into(),
            doc_updated_at: timestamp,
            metadata,
            raw_bytes: None,
        }
    }

    async fn collect(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let mut docs = Vec::new();
        for (guild_id, guild_name) in self.guilds(options).await? {
            if docs.len() >= options.max_items.max(1) {
                break;
            }
            for (channel_id, channel_name) in self.channels(options, &guild_id).await? {
                if docs.len() >= options.max_items.max(1) {
                    break;
                }
                let messages = self.messages(options, &channel_id).await?;
                let mut channel_docs: Vec<ConnectorDoc> = messages
                    .iter()
                    .map(|message| {
                        Self::message_doc(
                            &guild_id,
                            &guild_name,
                            &channel_id,
                            &channel_name,
                            message,
                        )
                    })
                    .filter(|doc| doc.blob.lines().count() > 2)
                    .collect();
                channel_docs.sort_by(|a, b| a.doc_updated_at.cmp(&b.doc_updated_at));
                docs.extend(channel_docs);
            }
        }
        docs.truncate(options.max_items.max(1));
        Ok(docs)
    }

    /// Validate the bot token via `GET /users/@me`.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        let value = self.get_json(options, "/users/@me").await?;
        if value.get("id").and_then(Value::as_str).is_none() {
            bail!("discord: users/@me response is missing id");
        }
        Ok(())
    }

    /// List messages as remote entries for preview.
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let mut files = Vec::new();
        for doc in self.collect(options).await? {
            let mut metadata = doc.metadata;
            metadata.insert("type".into(), "Message".into());
            files.push(crate::connectors::RemoteFile {
                id: doc.id,
                name: doc.semantic_identifier,
                path: format!(
                    "{}/{}",
                    metadata.get("guild_name").cloned().unwrap_or_default(),
                    metadata.get("channel_name").cloned().unwrap_or_default()
                ),
                extension: ".md".into(),
                size_bytes: doc.size_bytes as u64,
                updated_at: doc.doc_updated_at.clone(),
                fingerprint: doc.doc_updated_at,
                metadata,
            });
        }
        Ok(files)
    }

    /// Fetch messages as connector documents.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        self.collect(options).await
    }
}


