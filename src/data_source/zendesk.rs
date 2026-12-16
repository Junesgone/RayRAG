//! Zendesk data source connector — mirrors RAGFlow `zendesk_connector.py`.
//!
//! Supports Help Center articles (cursor pagination) and Support tickets with
//! comments (incremental timestamp pagination), authenticating with the
//! Zendesk API token Basic scheme (`email/token:token`).

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use serde_json::Value;
use std::collections::HashMap;

use super::{ConnectorDoc, DocumentSource, SourceOptions};

/// Minimal Zendesk REST client.
pub struct ZendeskConnector {
    client: reqwest::Client,
}

impl Default for ZendeskConnector {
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
    let decoded = text
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'");
    decoded.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl ZendeskConnector {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(60))
                .build()
                .expect("reqwest client"),
        }
    }

    fn base(&self, options: &SourceOptions) -> Result<String> {
        let raw = options.url.trim().trim_end_matches('/');
        if raw.is_empty() {
            bail!("zendesk: subdomain/url is required (config.credentials.zendesk_subdomain)");
        }
        if raw.ends_with("/api/v2") {
            Ok(raw.to_string())
        } else {
            Ok(format!("{raw}/api/v2"))
        }
    }

    fn auth_header(&self, options: &SourceOptions) -> Result<String> {
        let token = options.token.trim();
        if token.is_empty() {
            bail!(
                "zendesk: email and API token are required (config.credentials.zendesk_email / zendesk_token)"
            );
        }
        if !token.contains(':') {
            bail!("zendesk: credentials must be email/token:api_token");
        }
        Ok(format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(token.as_bytes())
        ))
    }

    fn content_type(options: &SourceOptions) -> String {
        options
            .extra
            .get("config.zendesk_content_type")
            .map(|value| value.trim().to_ascii_lowercase())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "articles".into())
    }

    async fn get_json(&self, options: &SourceOptions, url: &str) -> Result<Value> {
        let auth = self.auth_header(options)?;
        let response = self
            .client
            .get(url)
            .header("Authorization", auth)
            .header("Accept", "application/json")
            .send()
            .await
            .context("zendesk: request failed")?;
        let status = response.status();
        let body = crate::common::cmd_timeout::read_body_limited(
            response,
            crate::common::cmd_timeout::connector_body_limit_bytes(),
            "zendesk",
        )
        .await?;
        if !status.is_success() {
            bail!(
                "zendesk: upstream returned {}: {}",
                status.as_u16(),
                String::from_utf8_lossy(&body)
                    .chars()
                    .take(200)
                    .collect::<String>()
            );
        }
        serde_json::from_slice(&body).context("zendesk: invalid JSON response")
    }

    async fn articles(&self, options: &SourceOptions) -> Result<Vec<Value>> {
        let base = self.base(options)?;
        let mut url = format!("{base}/help_center/articles?page[size]=100");
        let mut articles = Vec::new();
        let mut guard = 0usize;
        while guard < 100 {
            guard += 1;
            let value = self.get_json(options, &url).await?;
            articles.extend(
                value
                    .get("articles")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
            if articles.len() >= options.max_items.max(1) {
                break;
            }
            let has_more = value
                .pointer("/meta/has_more")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let next = value
                .pointer("/links/next")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if !has_more || next.is_empty() {
                break;
            }
            url = next;
        }
        Ok(articles)
    }

    async fn tickets(&self, options: &SourceOptions) -> Result<Vec<Value>> {
        let base = self.base(options)?;
        let mut url = format!("{base}/incremental/tickets.json?start_time=0&page[size]=100");
        let mut tickets = Vec::new();
        let mut guard = 0usize;
        while guard < 100 {
            guard += 1;
            let value = self.get_json(options, &url).await?;
            tickets.extend(
                value
                    .get("tickets")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            );
            if tickets.len() >= options.max_items.max(1) {
                break;
            }
            let done = value
                .get("end_of_stream")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let next = value
                .get("next_page")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            if done || next.is_empty() {
                break;
            }
            url = next;
        }
        Ok(tickets)
    }

    async fn comments(&self, options: &SourceOptions, ticket_id: &str) -> Result<Vec<Value>> {
        let base = self.base(options)?;
        let value = self
            .get_json(
                options,
                &format!("{base}/tickets/{ticket_id}/comments.json"),
            )
            .await?;
        Ok(value
            .get("comments")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    /// Validate credentials against the selected content endpoint.
    pub async fn validate(&self, options: &SourceOptions) -> Result<()> {
        let base = self.base(options)?;
        let _ = self.auth_header(options)?;
        match Self::content_type(options).as_str() {
            "tickets" => {
                let _ = self
                    .get_json(
                        options,
                        &format!("{base}/incremental/tickets.json?start_time=0&page[size]=1"),
                    )
                    .await?;
            }
            _ => {
                let _ = self
                    .get_json(
                        options,
                        &format!("{base}/help_center/articles?page[size]=1"),
                    )
                    .await?;
            }
        }
        Ok(())
    }

    /// List articles or tickets as remote entries for preview.
    pub async fn list_files(
        &self,
        options: &SourceOptions,
    ) -> Result<Vec<crate::connectors::RemoteFile>> {
        let mut files = Vec::new();
        if Self::content_type(options) == "tickets" {
            for ticket in self.tickets(options).await? {
                if files.len() >= options.max_items.max(1) {
                    break;
                }
                let id = ticket.get("id").and_then(Value::as_u64).unwrap_or_default();
                let subject = ticket
                    .get("subject")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let updated = ticket
                    .get("updated_at")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let mut metadata = HashMap::new();
                metadata.insert("type".into(), "Ticket".into());
                metadata.insert("id".into(), id.to_string());
                files.push(crate::connectors::RemoteFile {
                    id: format!("zendesk:ticket:{id}"),
                    name: format!("Ticket #{id}: {subject}"),
                    path: format!("tickets/{id}"),
                    extension: ".md".into(),
                    size_bytes: 0,
                    updated_at: updated.clone(),
                    fingerprint: updated,
                    metadata,
                });
            }
        } else {
            for article in self.articles(options).await? {
                if files.len() >= options.max_items.max(1) {
                    break;
                }
                let id = article
                    .get("id")
                    .and_then(Value::as_u64)
                    .unwrap_or_default();
                let title = article
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let updated = article
                    .get("updated_at")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let mut metadata = HashMap::new();
                metadata.insert("type".into(), "Article".into());
                metadata.insert("id".into(), id.to_string());
                files.push(crate::connectors::RemoteFile {
                    id: format!("zendesk:article:{id}"),
                    name: title.to_string(),
                    path: format!("articles/{id}"),
                    extension: ".md".into(),
                    size_bytes: 0,
                    updated_at: updated.clone(),
                    fingerprint: updated,
                    metadata,
                });
            }
        }
        Ok(files)
    }

    /// Fetch articles or tickets (with comments) as connector documents.
    pub async fn fetch(&self, options: &SourceOptions) -> Result<Vec<ConnectorDoc>> {
        let max = options.max_items.max(1);
        let mut docs = Vec::new();
        if Self::content_type(options) == "tickets" {
            for ticket in self.tickets(options).await? {
                if docs.len() >= max {
                    break;
                }
                let id = ticket.get("id").and_then(Value::as_u64).unwrap_or_default();
                let subject = ticket
                    .get("subject")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Ticket {id}"));
                let description = html_to_text(
                    ticket
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                );
                let status = ticket
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let priority = ticket
                    .get("priority")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let updated = ticket
                    .get("updated_at")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let created = ticket
                    .get("created_at")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mut blob = format!("# {subject}\n\n{description}");
                let mut comment_count = 0usize;
                if let Ok(comments) = self.comments(options, &id.to_string()).await {
                    for comment in comments {
                        let body = html_to_text(
                            comment
                                .get("body")
                                .and_then(Value::as_str)
                                .unwrap_or_default(),
                        );
                        if body.is_empty() {
                            continue;
                        }
                        comment_count += 1;
                        let author = comment
                            .get("author_id")
                            .map(|value| value.to_string())
                            .unwrap_or_else(|| "unknown".into());
                        let when = comment
                            .get("created_at")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        blob.push_str(&format!("\n\n**{author}** ({when}): {body}"));
                    }
                }
                let mut metadata = HashMap::new();
                metadata.insert("object_type".into(), "Ticket".into());
                metadata.insert("id".into(), id.to_string());
                metadata.insert("subject".into(), subject.clone());
                metadata.insert("status".into(), status.to_string());
                metadata.insert("priority".into(), priority.to_string());
                metadata.insert("created_at".into(), created.to_string());
                metadata.insert("updated_at".into(), updated.to_string());
                metadata.insert("comment_count".into(), comment_count.to_string());
                docs.push(ConnectorDoc {
                    id: format!("zendesk:ticket:{id}"),
                    size_bytes: blob.len(),
                    blob,
                    source: DocumentSource::Zendesk,
                    semantic_identifier: format!("Ticket #{id}: {subject}"),
                    extension: ".md".into(),
                    doc_updated_at: updated.to_string(),
                    metadata,
                    raw_bytes: None,
                });
            }
        } else {
            for article in self.articles(options).await? {
                if docs.len() >= max {
                    break;
                }
                let id = article
                    .get("id")
                    .and_then(Value::as_u64)
                    .unwrap_or_default();
                let title = article
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("Article {id}"));
                let body = html_to_text(
                    article
                        .get("body")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                );
                let blob = format!("# {title}\n\n{body}");
                let link = article
                    .get("html_url")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let updated = article
                    .get("updated_at")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let created = article
                    .get("created_at")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let author_id = article
                    .get("author_id")
                    .map(|value| value.to_string())
                    .unwrap_or_default();
                let section_id = article
                    .get("section_id")
                    .map(|value| value.to_string())
                    .unwrap_or_default();
                let mut metadata = HashMap::new();
                metadata.insert("object_type".into(), "Article".into());
                metadata.insert("id".into(), id.to_string());
                metadata.insert("title".into(), title.clone());
                metadata.insert("link".into(), link.to_string());
                metadata.insert("author_id".into(), author_id);
                metadata.insert("section_id".into(), section_id);
                metadata.insert("created_at".into(), created.to_string());
                metadata.insert("updated_at".into(), updated.to_string());
                docs.push(ConnectorDoc {
                    id: format!("zendesk:article:{id}"),
                    size_bytes: blob.len(),
                    blob,
                    source: DocumentSource::Zendesk,
                    semantic_identifier: title,
                    extension: ".md".into(),
                    doc_updated_at: updated.to_string(),
                    metadata,
                    raw_bytes: None,
                });
            }
        }
        Ok(docs)
    }
}


