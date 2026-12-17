//! Slack data source connector — mirrors RAGFlow `slack_connector.py`.
//!
//! Uses a Slack bot token (`Authorization: Bearer`) to enumerate channels,
//! read channel history, expand threaded replies and map each thread (or
//! standalone message) to a Markdown document.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

use super::{ConnectorDoc, DocumentSource, SourceOptions};

/// Minimal Slack Web API client.
pub struct SlackConnector {
    client: reqwest::Client,
}

impl Default for SlackConnector {
    fn default() -> Self {
        Self::new()
    }
}

fn clean_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '<' {
            let mut inner = String::new();
            for next in chars.by_ref() {
                if next == '>' {
                    break;
                }
                inner.push(next);
            }
            if let Some(rest) = inner.strip_prefix('@') {
                out.push('@');
                out.push_str(rest);
            } else if let Some((url, label)) = inner.split_once('|') {
                if url.starts_with("http") {
                    out.push_str(label);
                } else {
                    out.push_str(&inner);
                }
            } else if inner.starts_with("http") {
                out.push_str(&inner);
            } else {
                out.push_str(&inner);
            }
        } else {
            out.push(ch);
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn ts_to_rfc3339(ts: &str) -> String {
    let seconds = ts
        .split('.')
        .next()
        .and_then(|value| value.parse::<i64>().ok());
    seconds
        .and_then(|seconds| chrono::DateTime::from_timestamp(seconds, 0))
        .map(|time| time.to_rfc3339())
        .unwrap_or_default()
}

fn slack_link(channel_id: &str, ts: &str) -> String {
    format!(
        "https://slack.com/archives/{channel_id}/p{}",
        ts.replace('.', "")
    )
}

impl SlackConnector {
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
        if raw.is_empty() || raw.eq_ignore_ascii_case("https://slack.com") {
            "https://slack.com/api".to_string()
        } else if raw.ends_with("/api") {
            raw.to_string()
        } else {
            format!("{raw}/api")
        }
    }

    fn token(&self, options: &SourceOptions) -> Result<String> {
        let token = options.token.trim();
        if token.is_empty() {
            bail!("slack: bot token is required (config.credentials.slack_bot_token)");
        }
        Ok(token.to_string())
    }

    async fn call(
        &self,
        options: &SourceOptions,
        method: &str,
        query: &[(&str, &str)],
    ) -> Result<Value> {
        let token = self.token(options)?;
        let response = self
            .client
            .get(format!("{}/{method}", self.base(options)))
            .query(query)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json")
            .send()
            .await
            .with_context(|| format!("slack: {method} request failed"))?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "slack",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "slack: {method} returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        let value: Value = serde_json::from_slice(&body)
            .with_context(|| format!("slack: invalid {method} JSON"))?;
        if value.get("ok").and_then(Value::as_bool) == Some(false) {
            let error = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown_error");
            bail!("slack: {method} failed: {error}");
        }
        Ok(value)
    }

    async fn channels(&self, options: &SourceOptions) -> Result<Vec<(String, String)>> {
        let mut channels = Vec::new();
        let mut cursor = String::new();
        let mut guard = 0usize;
        while guard < 100 {
            guard += 1;
            let mut query = vec![
                ("types", "public_channel,private_channel"),
                ("exclude_archived", "true"),
                ("limit", "200"),
            ];
            if !cursor.is_empty() {
                query.push(("cursor", cursor.as_str()));
            }
            let value = self.call(options, "conversations.list", &query).await?;
            for channel in value
                .get("channels")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                let id = channel
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if id.is_empty() {
                    continue;
                }
                let name = channel.get("name").and_then(Value::as_str).unwrap_or(id);
                channels.push((id.to_string(), name.to_string()));
            }
            cursor = value
                .pointer("/response_metadata/next_cursor")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if cursor.is_empty() || channels.len() >= options.max_items.max(1) {
                break;
            }
        }
        Ok(channels)
    }

    async fn history(&self, options: &SourceOptions, channel: &str) -> Result<Vec<Value>> {
        let mut messages = Vec::new();
        let mut cursor = String::new();
        let mut guard = 0usize;
        while guard < 100 {
            guard += 1;
            let mut query = vec![("channel", channel), ("limit", "200")];
            if !cursor.is_empty() {
                query.push(("cursor", cursor.as_str()));
            }
            let value = self.call(options, "conversations.history", &query).await?;
            messages.extend(
                value
                    .get("messages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
            if messages.len() >= options.max_items.max(1) {
                break;
            }
            cursor = value
                .pointer("/response_metadata/next_cursor")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if cursor.is_empty() {
                break;
            }
        }
        Ok(messages)
    }

    async fn replies(
        &self,
        options: &SourceOptions,
        channel: &str,
        ts: &str,
    ) -> Result<Vec<Value>> {
        let value = self
            .call(
                options,
                "conversations.replies",
                &[("channel", channel), ("ts", ts), ("limit", "200")],
            )
            .await?;
        Ok(value
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    fn thread_doc(
        channel_id: &str,
        channel_name: &str,
        thread_ts: &str,
        messages: &[Value],
    ) -> ConnectorDoc {
        let mut lines = Vec::new();
        let mut last_ts = thread_ts.to_string();
        let mut first_text = String::new();
        let mut users = Vec::new();
        let mut message_count = 0usize;
        for message in messages {
            let subtype = message
                .get("subtype")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if matches!(
                subtype,
                "channel_join" | "channel_leave" | "channel_archive" | "channel_unarchive"
            ) {
                continue;
            }
            let ts = message
                .get("ts")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if !ts.is_empty() && ts > last_ts.as_str() {
                last_ts = ts.to_string();
            }
            let text = clean_text(
                message
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
            );
            if text.is_empty() {
                continue;
            }
            message_count += 1;
            let user = message
                .get("user")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            if !users.contains(&user.to_string()) {
                users.push(user.to_string());
            }
            if first_text.is_empty() {
                first_text = text.clone();
            }
            lines.push(format!("- {user} ({ts}): {text}"));
        }
        let title: String = first_text.chars().take(80).collect();
        let title = if title.is_empty() {
            format!("#{channel_name} thread {thread_ts}")
        } else {
            format!("#{channel_name}: {title}")
        };
        let blob = format!("# {title}\n\n{}", lines.join("\n"));
        let link = slack_link(channel_id, thread_ts);
        let mut metadata = HashMap::new();
        metadata.insert("channel_id".into(), channel_id.to_string());
        metadata.insert("channel_name".into(), channel_name.to_string());
        metadata.insert("thread_ts".into(), thread_ts.to_string());
        metadata.insert("message_count".into(), message_count.to_string());
        metadata.insert("users".into(), users.join(", "));
        metadata.insert("web_link".into(), link);
        ConnectorDoc {
            id: format!("slack:{channel_id}:{thread_ts}"),
            size_bytes: blob.len(),
            blob,
            source: DocumentSource::Slack,
            semantic_identifier: title,
            extension: ".md".into(),
            doc_updated_at: ts_to_rfc3339(&last_ts),
            metadata,
            raw_bytes: None,
        }
    }

    async fn channel_threads(
        &self,
        options: &SourceOptions,
        channel_id: &str,
        channel_name: &str,
    ) -> Result<Vec<ConnectorDoc>> {
        // Best effort: join public channels before reading history.
        let _ = self
            .call(options, "conversations.join", &[("channel", channel_id)])
            .await;
        let history = self.history(options, channel_id).await?;
        let mut threads: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for message in history {
            if message.get("subtype").and_then(Value::as_str) == Some("channel_join") {
                continue;
            }
            let ts = message
                .get("ts")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let thread_ts = message
                .get("thread_ts")
                .and_then(Value::as_str)
                .unwrap_or(ts);
            if ts.is_empty() || thread_ts.is_empty() {
                continue;
            }
            threads
                .entry(thread_ts.to_string())
                .or_default()
                .push(message);
        }
        let mut docs = Vec::new();
        for (thread_ts, messages) in threads {
            if docs.len() >= options.max_items.max(1) {
                break;
            }
            let mut all = messages.clone();
            let has_replies = messages.iter().any(|message| {
                message
                    .get("reply_count")
                    .and_then(Value::as_u64)
                    .unwrap_or_default()
                    > 0
            });
            if has_replies {
                if let Ok(replies) = self.replies(options, channel_id, &thread_ts).await {
                    let mut seen: Vec<String> = all
                        .iter()
                        .filter_map(|message| {
                            message
                                .get("ts")
                                .and_then(Value::as_str)
                                .map(str::to_string)
                        })
                        .collect();
                    for reply in replies {
                        let ts = reply
                            .get("ts")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if !seen.contains(&ts) {
                            all.push(reply);
                        }
                    }
                }
            }
            all.sort_by(|a, b| {
                a.get("ts")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .cmp(b.get("ts").and_then(Value::as_str).unwrap_or_default())
            });
            let doc = Self::thread_doc(channel_id, channel_name, &thread_ts, &all);
            if doc.blob.lines().count() > 2 {
                docs.push(doc);
            }
        }
        Ok(docs)
    }

    /// Validate the bot token via `auth.test`.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        let value = self.call(options, "auth.test", &[]).await?;
        if value.get("ok").and_then(Value::as_bool) != Some(true) {
            bail!("slack: auth.test did not confirm the bot token");
        }
        Ok(())
    }

    /// List Slack threads as remote entries for preview.
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let mut files = Vec::new();
        for (channel_id, channel_name) in self.channels(options).await? {
            if files.len() >= options.max_items.max(1) {
                break;
            }
            for doc in self
                .channel_threads(options, &channel_id, &channel_name)
                .await?
            {
                if files.len() >= options.max_items.max(1) {
                    break;
                }
                let thread_ts = doc.metadata.get("thread_ts").cloned().unwrap_or_default();
                let mut metadata = doc.metadata;
                metadata.insert("type".into(), "Thread".into());
                files.push(crate::connectors::RemoteFile {
                    id: doc.id,
                    name: doc.semantic_identifier,
                    path: format!("{channel_name}/{thread_ts}"),
                    extension: ".md".into(),
                    size_bytes: doc.size_bytes as u64,
                    updated_at: doc.doc_updated_at.clone(),
                    fingerprint: doc.doc_updated_at,
                    metadata,
                });
            }
        }
        Ok(files)
    }

    /// Fetch Slack threads as connector documents.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let mut docs = Vec::new();
        for (channel_id, channel_name) in self.channels(options).await? {
            if docs.len() >= options.max_items.max(1) {
                break;
            }
            docs.extend(
                self.channel_threads(options, &channel_id, &channel_name)
                    .await?,
            );
        }
        docs.truncate(options.max_items.max(1));
        Ok(docs)
    }
}


