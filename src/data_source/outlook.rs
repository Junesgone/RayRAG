//! Outlook / Microsoft 365 mail data source connector — mirrors RAGFlow
//! `outlook_connector.py`.
//!
//! Acquires a Microsoft Graph application token, enumerates mailbox users (or
//! uses the configured `user_ids`), walks the selected mail folder with delta
//! queries and maps messages to Markdown/text documents.

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::collections::HashMap;

use super::{ConnectorDoc, DocumentSource, SourceOptions};

/// Minimal Microsoft Graph mail client.
pub struct OutlookConnector {
    client: reqwest::Client,
}

impl Default for OutlookConnector {
    fn default() -> Self {
        Self::new()
    }
}

fn html_to_text(input: &str) -> String {
    let mut text = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                text.push(' ');
            }
            _ if !in_tag => text.push(ch),
            _ => {}
        }
    }
    text.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

impl OutlookConnector {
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
                "outlook: tenant_id, client_id and client_secret are required (config.credentials.*)"
            ),
        }
    }

    fn folder(options: &SourceOptions) -> String {
        options
            .extra
            .get("config.folder")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "inbox".into())
    }

    fn configured_users(options: &SourceOptions) -> Vec<String> {
        options
            .extra
            .get("config.user_ids")
            .map(|value| {
                value
                    .split(',')
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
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
            .context("outlook: token request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "outlook",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "outlook: token endpoint returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        let value: Value =
            serde_json::from_slice(&body).context("outlook: invalid token response")?;
        value
            .get("access_token")
            .and_then(Value::as_str)
            .filter(|token| !token.is_empty())
            .map(str::to_string)
            .ok_or_else(|| anyhow::anyhow!("outlook: token response is missing access_token"))
    }

    async fn get_json(&self, token: &str, url: &str) -> Result<Value> {
        let response = self
            .client
            .get(url)
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json")
            .send()
            .await
            .context("outlook: request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "outlook",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "outlook: upstream returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        serde_json::from_slice(&body).context("outlook: invalid JSON response")
    }

    async fn user_ids(&self, token: &str, options: &SourceOptions) -> Result<Vec<String>> {
        let configured = Self::configured_users(options);
        if !configured.is_empty() {
            return Ok(configured);
        }
        let base = self.graph_base(options);
        let mut url = format!("{base}/users?$select=id,userPrincipalName,mail");
        let mut ids = Vec::new();
        let mut guard = 0usize;
        while guard < 100 {
            guard += 1;
            let value = self.get_json(token, &url).await?;
            for user in value
                .get("value")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                if user.get("mail").and_then(Value::as_str).is_some()
                    || user
                        .get("userPrincipalName")
                        .and_then(Value::as_str)
                        .is_some()
                {
                    if let Some(id) = user.get("id").and_then(Value::as_str) {
                        ids.push(id.to_string());
                    }
                }
            }
            let next = value
                .get("@odata.nextLink")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if next.is_empty() {
                break;
            }
            url = next;
        }
        Ok(ids)
    }

    async fn messages(
        &self,
        token: &str,
        options: &SourceOptions,
        user_id: &str,
    ) -> Result<Vec<Value>> {
        let base = self.graph_base(options);
        let folder = Self::folder(options);
        let mut url = format!("{base}/users/{user_id}/mailFolders/{folder}/messages/delta");
        let mut messages = Vec::new();
        let mut guard = 0usize;
        while guard < 100 {
            guard += 1;
            let value = self.get_json(token, &url).await?;
            for message in value
                .get("value")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                if message.get("@removed").is_some() {
                    continue;
                }
                messages.push(message);
                if messages.len() >= options.max_items.max(1) {
                    return Ok(messages);
                }
            }
            let next = value
                .get("@odata.nextLink")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if next.is_empty() {
                break;
            }
            url = next;
        }
        Ok(messages)
    }

    fn message_fields(message: &Value, user_id: &str, folder: &str) -> ConnectorDoc {
        let subject = message
            .get("subject")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("(no subject)")
            .to_string();
        let body = message.get("body").cloned().unwrap_or(Value::Null);
        let content_type = body
            .get("contentType")
            .and_then(Value::as_str)
            .unwrap_or("text")
            .to_ascii_lowercase();
        let raw_content = body
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let body_text = if content_type == "html" {
            html_to_text(raw_content)
        } else {
            raw_content.trim().to_string()
        };
        let from_name = message
            .pointer("/from/emailAddress/name")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let from_address = message
            .pointer("/from/emailAddress/address")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let recipients = |field: &str| -> String {
            message
                .get(field)
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| {
                            item.pointer("/emailAddress/address")
                                .and_then(Value::as_str)
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default()
        };
        let to = recipients("toRecipients");
        let cc = recipients("ccRecipients");
        let received = message
            .get("receivedDateTime")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mut header = format!("From: {from_name} <{from_address}>\nTo: {to}\n");
        if !cc.is_empty() {
            header.push_str(&format!("Cc: {cc}\n"));
        }
        header.push_str(&format!("Subject: {subject}"));
        let blob = format!("{header}\n\n{body_text}");
        let id = message
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let mut metadata = HashMap::new();
        metadata.insert("user_id".into(), user_id.to_string());
        metadata.insert("folder".into(), folder.to_string());
        metadata.insert("from".into(), from_address.to_string());
        metadata.insert("to".into(), to);
        metadata.insert("cc".into(), cc);
        metadata.insert(
            "has_attachments".into(),
            message
                .get("hasAttachments")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                .to_string(),
        );
        metadata.insert(
            "conversation_id".into(),
            message
                .get("conversationId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        );
        metadata.insert(
            "web_link".into(),
            message
                .get("webLink")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        );
        ConnectorDoc {
            id: id.clone(),
            blob: blob.clone(),
            size_bytes: blob.len(),
            source: DocumentSource::Outlook,
            semantic_identifier: subject,
            extension: if content_type == "html" {
                ".html"
            } else {
                ".txt"
            }
            .into(),
            doc_updated_at: received,
            metadata,
            raw_bytes: None,
        }
    }

    /// Validate credentials and mailbox access.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        let token = self.token(options).await?;
        let base = self.graph_base(options);
        let users = Self::configured_users(options);
        if let Some(user) = users.first() {
            let value = self
                .get_json(&token, &format!("{base}/users/{user}?$select=id"))
                .await?;
            if value.get("id").is_none() {
                bail!("outlook: user response is missing id");
            }
        } else {
            let value = self
                .get_json(&token, &format!("{base}/users?$top=1"))
                .await?;
            if value.get("value").is_none() {
                bail!("outlook: users response is missing value");
            }
        }
        Ok(())
    }

    /// List messages as remote entries for preview.
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let token = self.token(options).await?;
        let folder = Self::folder(options);
        let mut files = Vec::new();
        for user_id in self.user_ids(&token, options).await? {
            for message in self.messages(&token, options, &user_id).await? {
                if files.len() >= options.max_items.max(1) {
                    break;
                }
                let doc = Self::message_fields(&message, &user_id, &folder);
                let mut metadata = doc.metadata;
                metadata.insert("type".into(), "Email".into());
                files.push(crate::connectors::RemoteFile {
                    id: doc.id.clone(),
                    name: doc.semantic_identifier.clone(),
                    path: format!("{user_id}/{folder}/{}", doc.id),
                    extension: doc.extension.clone(),
                    size_bytes: doc.size_bytes as u64,
                    updated_at: doc.doc_updated_at.clone(),
                    fingerprint: doc.doc_updated_at,
                    metadata,
                });
            }
        }
        Ok(files)
    }

    /// Fetch messages as connector documents.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let token = self.token(options).await?;
        let folder = Self::folder(options);
        let mut docs = Vec::new();
        for user_id in self.user_ids(&token, options).await? {
            for message in self.messages(&token, options, &user_id).await? {
                if docs.len() >= options.max_items.max(1) {
                    break;
                }
                docs.push(Self::message_fields(&message, &user_id, &folder));
            }
        }
        Ok(docs)
    }
}


