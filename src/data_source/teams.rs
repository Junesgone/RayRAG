//! Microsoft Teams channel conversations connector — mirrors RAGFlow
//! `teams_connector.py`.
//!
//! Acquires a Microsoft Graph application token, enumerates teams and
//! channels, reads each channel's top-level posts with their replies and
//! flattens every post+replies thread into one connector document.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::HashMap;

use super::{ConnectorDoc, DocumentSource, SourceOptions};

/// Minimal Microsoft Graph Teams client.
pub struct TeamsConnector {
    client: reqwest::Client,
}

impl Default for TeamsConnector {
    fn default() -> Self {
        Self::new()
    }
}

impl TeamsConnector {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(120))
                .build()
                .expect("reqwest client"),
        }
    }

    fn custom_base(options: &SourceOptions) -> Option<String> {
        let raw = options.url.trim().trim_end_matches('/');
        if raw.is_empty() {
            None
        } else {
            Some(raw.to_string())
        }
    }

    fn graph_base(&self, options: &SourceOptions) -> String {
        let raw = match Self::custom_base(options) {
            Some(raw) => raw,
            None => "https://graph.microsoft.com".to_string(),
        };
        if raw.ends_with("/v1.0") {
            raw
        } else {
            format!("{raw}/v1.0")
        }
    }

    fn token_url(&self, options: &SourceOptions, tenant: &str) -> String {
        match Self::custom_base(options) {
            Some(raw) => {
                let origin = raw.trim_end_matches("/v1.0");
                format!("{origin}/oauth2/v2.0/token")
            }
            None => format!("https://login.microsoftonline.com/{tenant}/oauth2/v2.0/token"),
        }
    }

    fn credentials(&self, options: &SourceOptions) -> Result<(String, String, String)> {
        let get = |key: &str| {
            options
                .extra
                .get(key)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        match (
            get("config.credentials.tenant_id"),
            get("config.credentials.client_id"),
            get("config.credentials.client_secret"),
        ) {
            (Some(tenant), Some(client_id), Some(secret)) => Ok((tenant, client_id, secret)),
            _ => bail!(
                "teams: tenant_id, client_id and client_secret are required (config.credentials.*)"
            ),
        }
    }

    async fn token(&self, options: &SourceOptions) -> Result<String> {
        let (tenant, client_id, client_secret) = self.credentials(options)?;
        let url = self.token_url(options, &tenant);
        let response = self
            .client
            .post(&url)
            .form(&[
                ("client_id", client_id.as_str()),
                ("client_secret", client_secret.as_str()),
                ("scope", "https://graph.microsoft.com/.default"),
                ("grant_type", "client_credentials"),
            ])
            .send()
            .await
            .context("teams: token request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "teams",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "teams: token endpoint returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        let value: Value =
            serde_json::from_slice(&body).context("teams: invalid token response")?;
        value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("teams: token response is missing access_token"))
    }

    async fn get_json(&self, token: &str, url: &str) -> Result<Value> {
        let response = self
            .client
            .get(url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json")
            .send()
            .await
            .context("teams: request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "teams",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "teams: upstream returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        serde_json::from_slice(&body).context("teams: invalid JSON response")
    }

    async fn paged(&self, token: &str, first_url: String) -> Result<Vec<Value>> {
        let mut all = Vec::new();
        let mut url = first_url;
        let mut guard = 0usize;
        while !url.is_empty() && guard < 100 {
            guard += 1;
            let value = self.get_json(token, &url).await?;
            all.extend(
                value
                    .get("value")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
            url = value
                .get("@odata.nextLink")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
        }
        Ok(all)
    }

    fn message_body(message: &Value) -> (String, String) {
        let body = message.get("body").cloned().unwrap_or(Value::Null);
        let content = body
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let content_type = body
            .get("contentType")
            .and_then(Value::as_str)
            .unwrap_or("text")
            .to_ascii_lowercase();
        (content, content_type)
    }

    fn thread_doc(
        team_id: &str,
        team_name: &str,
        channel_id: &str,
        channel_name: &str,
        message: &Value,
        replies: &[Value],
    ) -> ConnectorDoc {
        let mut contents = Vec::new();
        let mut content_type = "text".to_string();
        let mut latest = String::new();
        for item in std::iter::once(message).chain(replies.iter()) {
            let (text, kind) = Self::message_body(item);
            if !text.is_empty() {
                contents.push(text);
            }
            if kind == "html" {
                content_type = "html".into();
            }
            let when = item
                .get("lastModifiedDateTime")
                .and_then(Value::as_str)
                .or_else(|| item.get("createdDateTime").and_then(Value::as_str))
                .unwrap_or_default();
            if when > latest.as_str() {
                latest = when.to_string();
            }
        }
        let joined = contents.join("\n\n");
        let snippet_source = joined.trim().replace('\n', " ");
        let snippet: String = if snippet_source.chars().count() > 50 {
            let prefix: String = snippet_source.chars().take(50).collect();
            format!("{}...", prefix.trim_end())
        } else {
            snippet_source
        };
        let semantic_identifier = if snippet.is_empty() {
            format!("{channel_name} message")
        } else {
            format!("{channel_name}: {snippet}")
        };
        let message_id = message
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut metadata = HashMap::new();
        metadata.insert("team".into(), team_name.to_string());
        metadata.insert("channel".into(), channel_name.to_string());
        if let Some(url) = message
            .get("webUrl")
            .or_else(|| message.get("web_url"))
            .and_then(Value::as_str)
        {
            metadata.insert("web_url".into(), url.to_string());
        }
        ConnectorDoc {
            id: format!("{team_id}__{channel_id}__{message_id}"),
            size_bytes: joined.len(),
            blob: joined,
            source: DocumentSource::Teams,
            semantic_identifier,
            extension: if content_type == "html" {
                ".html"
            } else {
                ".txt"
            }
            .into(),
            doc_updated_at: latest,
            metadata,
            raw_bytes: None,
        }
    }

    async fn collect(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let token = self.token(options).await?;
        let base = self.graph_base(options);
        let teams = self.paged(&token, format!("{base}/teams")).await?;
        let mut docs = Vec::new();
        for team in teams {
            if docs.len() >= options.max_items.max(1) {
                break;
            }
            let team_id = team.get("id").and_then(Value::as_str).unwrap_or_default();
            let team_name = team
                .get("displayName")
                .and_then(Value::as_str)
                .unwrap_or(team_id);
            if team_id.is_empty() {
                continue;
            }
            let channels = self
                .paged(&token, format!("{base}/teams/{team_id}/channels"))
                .await?;
            for channel in channels {
                if docs.len() >= options.max_items.max(1) {
                    break;
                }
                let channel_id = channel
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let channel_name = channel
                    .get("displayName")
                    .and_then(Value::as_str)
                    .unwrap_or(channel_id);
                if channel_id.is_empty() {
                    continue;
                }
                let messages = self
                    .paged(
                        &token,
                        format!("{base}/teams/{team_id}/channels/{channel_id}/messages"),
                    )
                    .await?;
                for message in messages {
                    if docs.len() >= options.max_items.max(1) {
                        break;
                    }
                    if message.get("deletedDateTime").is_some() {
                        continue;
                    }
                    let message_id = message
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let replies = if message_id.is_empty() {
                        Vec::new()
                    } else {
                        self.paged(
                            &token,
                            format!(
                                "{base}/teams/{team_id}/channels/{channel_id}/messages/{message_id}/replies"
                            ),
                        )
                        .await
                        .unwrap_or_default()
                    };
                    let doc = Self::thread_doc(
                        team_id,
                        team_name,
                        channel_id,
                        channel_name,
                        &message,
                        &replies,
                    );
                    if !doc.blob.trim().is_empty() {
                        docs.push(doc);
                    }
                }
            }
        }
        Ok(docs)
    }

    /// Validate credentials by listing teams.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        let token = self.token(options).await?;
        let base = self.graph_base(options);
        let value = self
            .get_json(&token, &format!("{base}/teams?$top=1"))
            .await?;
        if value.get("value").is_none() {
            bail!("teams: teams response is missing value");
        }
        Ok(())
    }

    /// List flattened posts as remote entries for preview.
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let mut files = Vec::new();
        for doc in self.collect(options).await? {
            let mut metadata = doc.metadata;
            metadata.insert("type".into(), "ChannelPost".into());
            files.push(crate::connectors::RemoteFile {
                id: doc.id,
                name: doc.semantic_identifier,
                path: format!(
                    "{}/{}",
                    metadata.get("team").cloned().unwrap_or_default(),
                    metadata.get("channel").cloned().unwrap_or_default()
                ),
                extension: doc.extension,
                size_bytes: doc.size_bytes as u64,
                updated_at: doc.doc_updated_at.clone(),
                fingerprint: doc.doc_updated_at,
                metadata,
            });
        }
        Ok(files)
    }

    /// Fetch flattened posts as connector documents.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        self.collect(options).await
    }
}


